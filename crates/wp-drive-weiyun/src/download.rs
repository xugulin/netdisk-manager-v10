//! 腾讯微云下载：`DiskFileBatchDownload`（cmd 2402）→ 下载 URL + `FTN5K` Cookie。
//!
//! 真机结论（2026-12）：
//! * 响应 `file_list[i]` 含 `download_url`（可能是 `http://xxx-download.weiyun.com/ftn_handler/...`）、
//!   `cookie_name`（固定 `FTN5K`）、`cookie_value`；
//! * 下载请求**必须**带 `Cookie: FTN5K=<cookie_value>`，否则 403；
//! * URL 支持 Range（实测 `bytes=...` 返回 206），可断点/多段下载；
//! * 服务端没有下发明确的过期时间；按 1 小时保守估计写进 `expire_at`（仅作刷新提示）。

use crate::api::{snippet, vint, vstr};
use crate::files;
use crate::WeiyunDrive;
use serde_json::{json, Value};
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn};
use wp_core::{Error, Result};

/// 从单文件下载回执里解析直链与必要的请求头。
pub(crate) fn parse_download_item(item: &Value) -> Result<DirectLink> {
    let code = vint(item.get("retcode"));
    if code != 0 {
        return Err(crate::api::map_biz_error(
            code,
            &vstr(item.get("retmsg")),
        ));
    }
    let url = vstr(item.get("download_url"));
    if url.is_empty() {
        // 部分情况下字段叫 url
        let alt = vstr(item.get("url"));
        if alt.is_empty() {
            return Err(Error::other(format!(
                "微云未返回下载链接：{}",
                snippet(&item.to_string())
            )));
        }
        let mut headers = Vec::new();
        let cn = vstr(item.get("cookie_name"));
        let cv = vstr(item.get("cookie_value"));
        if !cn.is_empty() && !cv.is_empty() {
            headers.push(("Cookie".to_string(), format!("{cn}={cv}")));
        }
        return Ok(DirectLink {
            url: alt,
            headers,
            expire_at: Some(wp_core::util::now_ts() + 3600),
            size: vint(item.get("file_size")).max(0) as u64,
            file_name: vstr(item.get("filename")),
            is_hls: false,
        });
    }
    let mut headers = Vec::new();
    let cn = vstr(item.get("cookie_name"));
    let cv = vstr(item.get("cookie_value"));
    if !cn.is_empty() && !cv.is_empty() {
        headers.push(("Cookie".to_string(), format!("{cn}={cv}")));
    }
    Ok(DirectLink {
        url,
        headers,
        expire_at: Some(wp_core::util::now_ts() + 3600),
        size: vint(item.get("file_size")).max(0) as u64,
        file_name: vstr(item.get("filename")),
        is_hls: false,
    })
}

/// 取直链（需要文件所在目录的 `pdir_key`）。
pub(crate) async fn link_for(
    drive: &WeiyunDrive,
    file_id: &str,
    pdir_key: &str,
    entry: &wp_core::model::RemoteEntry,
) -> Result<DirectLink> {
    if entry.is_dir {
        return Err(Error::other(format!(
            "{} 是目录，不能取下载直链（目录由传输引擎展开为逐文件任务）",
            entry.path
        )));
    }
    if file_id.trim().is_empty() {
        return Err(Error::other(format!(
            "{} 缺少 file_id，请刷新目录后重试",
            entry.name
        )));
    }
    let data = drive
        .api
        .post_cmd(
            "weiyunQdiskClient",
            "DiskFileBatchDownload",
            crate::api::CMD_BATCH_DOWNLOAD,
            json!({
                "file_list": [{"file_id": file_id, "pdir_key": pdir_key}],
                "download_type": 0,
            }),
        )
        .await?;
    let item = data
        .get("file_list")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .cloned()
        .ok_or_else(|| {
            Error::other(format!(
                "微云下载接口未返回 file_list：{}",
                snippet(&data.to_string())
            ))
        })?;
    let mut link = parse_download_item(&item)?;
    if link.size == 0 {
        link.size = entry.size;
    }
    if link.file_name.is_empty() {
        link.file_name = entry.name.clone();
    }
    Ok(link)
}

/// 取单文件直链（按逻辑路径）。
pub(crate) async fn direct_link(drive: &WeiyunDrive, path: &str) -> Result<DirectLink> {
    let (entry, pdir, _) = files::resolve_ctx(drive, path).await?;
    link_for(drive, &entry.id, &pdir, &entry).await
}

/// 下载远端文件到本地（分段/断点/限速复用 `wp-net` 下载器）。
pub(crate) async fn download(
    drive: &WeiyunDrive,
    remote: &str,
    local: &std::path::Path,
    opts: &DownloadOptions,
    progress: ProgressFn,
) -> Result<u64> {
    let (entry, pdir, _) = files::resolve_ctx(drive, remote).await?;
    if entry.is_dir {
        return Err(Error::other("目录下载由传输引擎展开为逐文件任务"));
    }
    let link = link_for(drive, &entry.id, &pdir, &entry).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item() -> Value {
        json!({
            "retcode": 0,
            "download_url": "http://gzi-download.weiyun.com/ftn_handler/abc?fname=x.bin",
            "cookie_name": "FTN5K",
            "cookie_value": "fakeftn",
            "file_size": 1600000,
            "filename": "x.bin",
        })
    }

    #[test]
    fn parse_item_ok() {
        let l = parse_download_item(&item()).unwrap();
        assert_eq!(
            l.url,
            "http://gzi-download.weiyun.com/ftn_handler/abc?fname=x.bin"
        );
        assert_eq!(
            l.headers,
            vec![("Cookie".to_string(), "FTN5K=fakeftn".to_string())]
        );
        assert_eq!(l.size, 1600000);
        assert_eq!(l.file_name, "x.bin");
        assert!(!l.is_hls);
        assert!(l.expire_at.is_some());
    }

    #[test]
    fn parse_item_accepts_url_alias() {
        let mut it = item();
        it["download_url"] = json!("");
        it["url"] = json!("https://dl.example/y");
        let l = parse_download_item(&it).unwrap();
        assert_eq!(l.url, "https://dl.example/y");
        assert_eq!(l.headers.len(), 1);
    }

    #[test]
    fn parse_item_no_url_is_error() {
        let mut it = item();
        it["download_url"] = json!("");
        let e = parse_download_item(&it).unwrap_err();
        assert!(!e.is_auth());
        assert!(format!("{e}").contains("下载链接"));
    }

    #[test]
    fn parse_item_business_error() {
        let it = json!({"retcode": 1020, "retmsg": "(1020)文件不存在"});
        let e = parse_download_item(&it).unwrap_err();
        assert!(format!("{e}").contains("1020"));
        assert!(format!("{e}").contains("文件不存在"));
    }

    #[test]
    fn parse_item_auth_error() {
        let it = json!({"retcode": 1024, "retmsg": "登录态失效"});
        let e = parse_download_item(&it).unwrap_err();
        assert!(e.is_auth());
    }

    #[test]
    fn parse_item_without_cookie() {
        let mut it = item();
        it["cookie_name"] = json!("");
        it["cookie_value"] = json!("");
        let l = parse_download_item(&it).unwrap();
        assert!(l.headers.is_empty());
        assert_eq!(l.url, "http://gzi-download.weiyun.com/ftn_handler/abc?fname=x.bin");
    }

    #[test]
    fn parse_item_missing_size_ok() {
        let mut it = item();
        it.as_object_mut().unwrap().remove("file_size");
        it.as_object_mut().unwrap().remove("filename");
        let l = parse_download_item(&it).unwrap();
        assert_eq!(l.size, 0);
        assert_eq!(l.file_name, "");
    }
}
