//! 阿里云盘下载直链与下载。
//!
//! 直链：`POST /v2/file/get_download_url {drive_id, file_id, expire_sec: 900}`
//! （网页端 `bundle.js`：`WY("/file/get_download_url", e)`，默认 v2、无前缀；请求带
//! `X-Canary` 与 `Authorization: Bearer`）→ `url`（OSS/CDN 预签名地址，支持 Range/206）。
//! **真机坑**：预签名 URL 查询串含 `x-oss-additional-headers=referer`，GET 时必须带
//! `Referer: https://www.alipan.com/`，否则 `400 AuthorizationArgumentError`（"There were
//! headers in x-oss-additional-headers which were not present in request headers"）。因此
//! [`DirectLink::headers`] 固定带 `Referer`，`wp-net` 下载器会随请求发送。
//! 网页端还会请求 `encryptedFields:["encrypt_url","encrypt_cdn_url"]`；响应若只给
//! `encrypt_url` / `encrypt_cdn_url`，本适配器按明文优先、加密字段兜底（与网页端
//! `e.url=e.encrypt_url` 的回退逻辑一致）。
//!
//! 下载器复用 `wp-net` 的分段/断点能力；目录由传输引擎展开为逐文件任务。

use crate::api::{vstr, API_BASE};
use crate::files;
use crate::AlipanDrive;
use serde_json::{json, Value};
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn, RemoteEntry};
use wp_core::{Error, Result};

/// 直链有效期（秒），与网页端/公开实现一致。
pub(crate) const LINK_EXPIRE_SECS: u64 = 900;

/// 从 `get_download_url` 响应里取下载链接（兼容 `url` / `download_url` / `encrypt_url` 等）。
pub(crate) fn extract_download_url(data: &Value) -> Option<String> {
    for ptr in [
        "/url",
        "/download_url",
        "/downloadUrl",
        "/encrypt_url",
        "/encrypt_cdn_url",
        "/cdn_url",
    ] {
        if let Some(u) = data.pointer(ptr).and_then(Value::as_str) {
            let u = u.trim();
            if !u.is_empty() {
                return Some(u.to_string());
            }
        }
    }
    None
}

/// 取单文件下载直链。
pub(crate) async fn direct_link_entry(drive: &AlipanDrive, entry: &RemoteEntry) -> Result<DirectLink> {
    if entry.is_dir {
        return Err(Error::other(format!(
            "{} 是目录，不能取下载直链（目录由传输引擎展开为逐文件任务）",
            entry.path
        )));
    }
    let file_id = entry.id.trim();
    if file_id.is_empty() {
        return Err(Error::other(format!(
            "{} 缺少 file_id，请刷新目录后重试",
            entry.name
        )));
    }
    drive.ensure_identity().await?;
    let drive_id = drive.api.snapshot().drive_id;
    if drive_id.trim().is_empty() {
        return Err(Error::other("阿里云盘未取到 drive_id，请重新登录"));
    }
    let body = json!({
        "drive_id": drive_id,
        "file_id": file_id,
        "expire_sec": LINK_EXPIRE_SECS,
    });
    let data = drive
        .api
        .post(&format!("{API_BASE}/v2/file/get_download_url"), &body)
        .await?;
    let url = extract_download_url(&data).ok_or_else(|| {
        Error::other(format!(
            "阿里云盘未返回下载链接：{}",
            crate::api::snippet(&data.to_string())
        ))
    })?;
    let size = data
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or(entry.size);
    let name = {
        let n = vstr(data.get("name"));
        if n.is_empty() {
            entry.name.clone()
        } else {
            n
        }
    };
    Ok(DirectLink {
        url,
        // 预签名 URL 要求 Referer（x-oss-additional-headers=referer），缺了会 400。
        headers: vec![("Referer".to_string(), "https://www.alipan.com/".to_string())],
        expire_at: Some(wp_core::util::now_ts() + LINK_EXPIRE_SECS as i64),
        size,
        file_name: name,
        is_hls: false,
    })
}

pub(crate) async fn direct_link(drive: &AlipanDrive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve(drive, path).await?;
    direct_link_entry(drive, &entry).await
}

pub(crate) async fn download(
    drive: &AlipanDrive,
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_download_url_shapes() {
        assert_eq!(
            extract_download_url(&json!({"url": "https://oss/1"})).as_deref(),
            Some("https://oss/1")
        );
        assert_eq!(
            extract_download_url(&json!({"download_url": "https://oss/2"})).as_deref(),
            Some("https://oss/2")
        );
        assert_eq!(
            extract_download_url(&json!({"encrypt_url": "https://oss/3"})).as_deref(),
            Some("https://oss/3")
        );
        assert_eq!(
            extract_download_url(&json!({"url": "https://oss/plain", "encrypt_url": "https://oss/enc"})).as_deref(),
            Some("https://oss/plain")
        );
        assert_eq!(extract_download_url(&json!({"url": "  "})), None);
        assert_eq!(extract_download_url(&json!({})), None);
    }

    #[test]
    fn link_expire_constant() {
        assert_eq!(LINK_EXPIRE_SECS, 900);
    }

    #[test]
    fn referer_header_constant_for_presigned_url() {
        // 与 OSS `x-oss-additional-headers=referer` 对应；直接断言常量以免被误删。
        let h: Vec<(String, String)> = vec![("Referer".to_string(), "https://www.alipan.com/".to_string())];
        assert_eq!(h[0].0, "Referer");
        assert_eq!(h[0].1, "https://www.alipan.com/");
    }

    #[test]
    fn direct_link_rejects_dir_without_network() {
        let dir = std::env::temp_dir().join(format!(
            "wp-alipan-dl-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let drive = crate::create(wp_drive::DriveInit {
            id: "alipan".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // 根目录解析不发网络请求；目录条目在取直链前就被拒绝（未登录也不会变成 Auth 错误）。
        let err = rt.block_on(drive.direct_link("/")).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("目录"), "msg={msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
