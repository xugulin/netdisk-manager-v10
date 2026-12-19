//! 迅雷云盘下载直链与下载。

use crate::api::{data_of, value_i64};
use crate::files;
use crate::{DOWNLOAD_UA, XunleiDrive};
use serde_json::Value;
use wp_core::model::{DirectLink, DownloadOptions, RemoteEntry};
use wp_core::{Error, Result};

/// 从文件详情响应里取下载链接（优先 `links["application/octet-stream"].url`，
/// 其次 `web_content_link` / `medias[].link.url`）。
fn extract_download_url(v: &Value) -> Option<String> {
    let root = data_of(v);
    if let Some(links) = root.get("links") {
        if let Some(u) = links
            .get("application/octet-stream")
            .and_then(|x| x.get("url"))
            .and_then(Value::as_str)
        {
            if !u.trim().is_empty() {
                return Some(u.to_string());
            }
        }
        // 有些响应把 media link 放在 medias 里。
    }
    for key in ["web_content_link", "webContentLink", "original_url", "originalUrl"] {
        if let Some(u) = root.get(key).and_then(Value::as_str) {
            if !u.trim().is_empty() {
                return Some(u.to_string());
            }
        }
    }
    if let Some(arr) = root.get("medias").and_then(Value::as_array) {
        for m in arr {
            if let Some(u) = m
                .get("link")
                .and_then(|l| l.get("url"))
                .and_then(Value::as_str)
            {
                if !u.trim().is_empty() {
                    return Some(u.to_string());
                }
            }
        }
    }
    None
}

async fn detail(drive: &XunleiDrive, id: &str) -> Result<Value> {
    let query = vec![
        ("_magic".to_string(), "2021".to_string()),
        ("usage".to_string(), "PLAY".to_string()),
        ("thumbnail_size".to_string(), "SIZE_LARGE".to_string()),
        ("with".to_string(), "hdr10".to_string()),
        ("with".to_string(), "subtitle_files".to_string()),
        ("with".to_string(), "task".to_string()),
        ("with".to_string(), "public_share_tag".to_string()),
    ];
    drive
        .api
        .get(
            &format!("/drive/v1/files/{id}"),
            &query,
            &format!("GET:/drive/v1/files/{id}"),
        )
        .await
}

async fn direct_link_entry(drive: &XunleiDrive, entry: &RemoteEntry) -> Result<DirectLink> {
    if entry.is_dir {
        return Err(Error::other(format!("{} 是目录，不能取下载直链", entry.path)));
    }
    let v = detail(drive, &entry.id).await?;
    let root = data_of(&v);
    let url = extract_download_url(&v).ok_or_else(|| {
        Error::other(format!(
            "迅雷文件详情没有下载链接：{}",
            crate::api::snippet(&v.to_string(), 300)
        ))
    })?;
    let size = root
        .get("size")
        .and_then(value_i64)
        .map(|x| x.max(0) as u64)
        .unwrap_or(entry.size);
    let file_name = root
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| entry.name.clone());
    Ok(DirectLink {
        url,
        headers: vec![("User-Agent".to_string(), DOWNLOAD_UA.to_string())],
        expire_at: None,
        size,
        file_name,
        is_hls: false,
    })
}

pub async fn direct_link(drive: &XunleiDrive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve(drive, path).await?;
    direct_link_entry(drive, &entry).await
}

pub async fn download(
    drive: &XunleiDrive,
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

    #[test]
    fn prefer_octet_stream_link() {
        let v = json!({
            "links": {"application/octet-stream": {"url": "https://cdn/octet"}},
            "web_content_link": "https://cdn/web"
        });
        assert_eq!(extract_download_url(&v).as_deref(), Some("https://cdn/octet"));
        let v = json!({"web_content_link": "https://cdn/web"});
        assert_eq!(extract_download_url(&v).as_deref(), Some("https://cdn/web"));
        let v = json!({"medias": [{"link": {"url": "https://cdn/media"}}]});
        assert_eq!(extract_download_url(&v).as_deref(), Some("https://cdn/media"));
    }
}
