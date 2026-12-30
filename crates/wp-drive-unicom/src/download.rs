//! 联通云盘下载直链与下载。
//!
//! 直链：`GetDownloadUrl {fidList:[fid], clientId:"1001000001", spaceType:"0"}`
//! → `DATA[0].downloadUrl`。返回的 `hydownload.pan.wo.cn/openapi/download?fid=...`
//! 可直接 GET（无需额外头），支持流式下载；下载器复用 `wp-net` 的分段/断点能力。

use crate::api::{field_str, DOWNLOAD_CLIENT_ID};
use crate::files;
use crate::UnicomDrive;
use serde_json::{json, Value};
use wp_core::model::{DirectLink, DownloadOptions, RemoteEntry};
use wp_core::{Error, Result};

/// 从 `GetDownloadUrl` 响应里取下载链接（兼容数组/对象两种形态）。
pub(crate) fn extract_download_url(data: &Value) -> Option<String> {
    if let Some(arr) = data.as_array() {
        for it in arr {
            if let Some(u) = it.get("downloadUrl").and_then(Value::as_str) {
                if !u.trim().is_empty() {
                    return Some(u.to_string());
                }
            }
        }
    }
    for key in ["downloadUrl", "url"] {
        if let Some(u) = data.get(key).and_then(Value::as_str) {
            if !u.trim().is_empty() {
                return Some(u.to_string());
            }
        }
    }
    None
}

/// 取条目长 `fid`（下载/分享接口用；文件管理用 `id`）。
pub(crate) fn entry_fid(entry: &RemoteEntry) -> Option<String> {
    entry
        .raw
        .as_ref()
        .and_then(|v| field_str(v, &["fid"]))
        .filter(|s| !s.trim().is_empty())
}

pub(crate) async fn direct_link_entry(drive: &UnicomDrive, entry: &RemoteEntry) -> Result<DirectLink> {
    if entry.is_dir {
        return Err(Error::other(format!("{} 是目录，不能取下载直链", entry.path)));
    }
    let fid = entry_fid(entry).ok_or_else(|| {
        Error::other(format!(
            "{} 缺少 fid（可能是搜索结果字段不全），请刷新目录后重试",
            entry.name
        ))
    })?;
    let data = drive
        .api
        .call_token(
            "GetDownloadUrl",
            json!({
                "fidList": [fid],
                "clientId": DOWNLOAD_CLIENT_ID,
                "spaceType": "0",
            }),
        )
        .await?;
    let url = extract_download_url(&data).ok_or_else(|| {
        Error::other(format!(
            "联通云盘未返回下载链接：{}",
            crate::api::snippet(&data.to_string())
        ))
    })?;
    Ok(DirectLink {
        url,
        headers: Vec::new(),
        expire_at: None,
        size: entry.size,
        file_name: entry.name.clone(),
        is_hls: false,
    })
}

pub(crate) async fn direct_link(drive: &UnicomDrive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve(drive, path).await?;
    direct_link_entry(drive, &entry).await
}

pub(crate) async fn download(
    drive: &UnicomDrive,
    remote: &str,
    local: &std::path::Path,
    opts: &DownloadOptions,
    progress: wp_core::model::ProgressFn,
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
    let max_range_span = 0u64;
    let req = wp_net::download::DownloadRequest {
        url: link.url,
        headers: link.headers,
        dest,
        expected_size: link.size,
        segments: opts.segments.max(1),
        segment_threshold: opts.segment_threshold,
        resume: opts.resume,
        limit_bps: opts.limit_bps,
        max_range_span,
    };
    wp_net::download::download(&drive.http, req, progress).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_array_and_object() {
        let v = json!([{"fid":"f1","downloadUrl":"https://dl/1"}]);
        assert_eq!(extract_download_url(&v).as_deref(), Some("https://dl/1"));
        let v = json!({"downloadUrl":"https://dl/2"});
        assert_eq!(extract_download_url(&v).as_deref(), Some("https://dl/2"));
        assert!(extract_download_url(&json!({})).is_none());
    }

    #[test]
    fn entry_fid_from_raw() {
        let e = RemoteEntry {
            id: "id1".into(),
            raw: Some(json!({"fid":"long-token"})),
            ..Default::default()
        };
        assert_eq!(entry_fid(&e).as_deref(), Some("long-token"));
        let e2 = RemoteEntry::default();
        assert!(entry_fid(&e2).is_none());
    }
}
