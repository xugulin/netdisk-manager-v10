//! 移动云盘下载直链与下载。
//!
//! 直链：`POST /hcy/file/getDownloadUrl {fileId}` → `data.url`（OBS/EOS 预签名 URL，
//! `X-Amz-Expires=900`，支持 Range/206，**不要用 HEAD 探测**，会 403）。
//! 下载器复用 `wp-net` 的分段/断点能力。
//!
//! 文件夹/多文件打包另走 `/hcy/file/archiveFiles` + 轮询 `/hcy/task/get`
//! （`taskType=7`，地址在 `taskInfo.extraData` 的 JSON 字符串里）；`Drive` 统一接口
//! 约定目录由传输引擎展开为逐文件任务，因此这里只做单文件直链。

use crate::api::{vstr, ReqOpts, PERSONAL_BASE};
use crate::files;
use crate::YidongDrive;
use serde_json::{json, Value};
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn, RemoteEntry};
use wp_core::{Error, Result};

/// 从 `getDownloadUrl` 响应里取下载链接（兼容 `data.url` / `url` / `downloadUrl`）。
pub(crate) fn extract_download_url(data: &Value) -> Option<String> {
    for ptr in ["/url", "/downloadUrl", "/downloadURL"] {
        if let Some(u) = data.pointer(ptr).and_then(Value::as_str) {
            if !u.trim().is_empty() {
                return Some(u.to_string());
            }
        }
    }
    None
}

/// 取单文件下载直链。
pub(crate) async fn direct_link_entry(drive: &YidongDrive, entry: &RemoteEntry) -> Result<DirectLink> {
    if entry.is_dir {
        return Err(Error::other(format!(
            "{} 是目录，不能取下载直链（目录由传输引擎展开为逐文件任务）",
            entry.path
        )));
    }
    let file_id = entry.id.trim();
    if file_id.is_empty() {
        return Err(Error::other(format!(
            "{} 缺少 fileId，请刷新目录后重试",
            entry.name
        )));
    }
    let data = drive
        .api
        .post(
            &format!("{PERSONAL_BASE}/file/getDownloadUrl"),
            &json!({"fileId": file_id}),
            ReqOpts::standard(),
        )
        .await?;
    let url = extract_download_url(&data).ok_or_else(|| {
        Error::other(format!(
            "移动云盘未返回下载链接：{}",
            crate::api::snippet(&data.to_string())
        ))
    })?;
    Ok(DirectLink {
        url,
        headers: Vec::new(),
        expire_at: Some(wp_core::util::now_ts() + 900),
        size: entry.size,
        file_name: entry.name.clone(),
        is_hls: false,
    })
}

pub(crate) async fn direct_link(drive: &YidongDrive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve(drive, path).await?;
    direct_link_entry(drive, &entry).await
}

pub(crate) async fn download(
    drive: &YidongDrive,
    remote: &str,
    local: &std::path::Path,
    opts: &DownloadOptions,
    progress: ProgressFn,
) -> Result<u64> {
    let entry = files::resolve(drive, remote).await?;
    if entry.is_dir {
        return Err(Error::other("目录下载由传输引擎展开为逐文件任务"));
    }
    let link = direct_link_entry(drive, &entry).await?;
    let dest = match &opts.save_as {
        Some(p) if p.is_dir() => p.join(&link.file_name),
        Some(p) => p.clone(),
        None => local.to_path_buf(),
    };
    let req = wp_net::download::DownloadRequest {
        url: link.url,
        headers: link.headers,
        dest,
        expected_size: link.size,
        segments: opts.segments.max(1),
        segment_threshold: opts.segment_threshold,
        resume: opts.resume,
        limit_bps: opts.limit_bps,
        max_range_span: 0,
    };
    wp_net::download::download(&drive.http, req, progress).await
}

/// 解析打包任务结果：`taskInfo.extraData` 是 JSON 字符串，里面有 `url`。
///
/// 目录/多文件打包（`archiveFiles` → 轮询 `task/get`，`taskType=7`）的真机流程已验证，
/// 但统一 `Drive` 接口约定目录由传输引擎展开为逐文件任务，暂未接入；保留解析函数供扩展。
#[allow(dead_code)]
pub(crate) fn extract_archive_url(extra_data: &str) -> Option<String> {
    let t = extra_data.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<Value>(t) {
        for ptr in ["/url", "/downloadUrl", "/downloadURL", "/data/url"] {
            if let Some(u) = v.pointer(ptr).and_then(Value::as_str) {
                if !u.trim().is_empty() {
                    return Some(u.to_string());
                }
            }
        }
    }
    None
}

/// 是否打包完成（`status` 取值 `Succeed`/`Failed`/`Running`）。
#[allow(dead_code)]
pub(crate) fn archive_status(data: &Value) -> String {
    let info = data.get("taskInfo").unwrap_or(data);
    vstr(info.get("status"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_download_url_shapes() {
        assert_eq!(
            extract_download_url(&json!({"url": "https://obs/1"})).as_deref(),
            Some("https://obs/1")
        );
        assert_eq!(
            extract_download_url(&json!({"downloadUrl": "https://obs/2"})).as_deref(),
            Some("https://obs/2")
        );
        assert_eq!(extract_download_url(&json!({"url": "  "})), None);
        assert_eq!(extract_download_url(&json!({})), None);
    }

    #[test]
    fn extract_archive_url_from_extra_data() {
        let extra = r#"{"url":"https://obs/zip?x=1","fileId":"F1"}"#;
        assert_eq!(
            extract_archive_url(extra).as_deref(),
            Some("https://obs/zip?x=1")
        );
        assert_eq!(extract_archive_url(""), None);
        assert_eq!(extract_archive_url("not json"), None);
    }

    #[test]
    fn archive_status_reads_task_info() {
        let v = json!({"taskInfo": {"status": "Succeed", "taskType": 7}});
        assert_eq!(archive_status(&v), "Succeed");
    }
}
