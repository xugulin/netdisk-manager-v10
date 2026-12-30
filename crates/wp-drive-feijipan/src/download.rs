//! 小飞机网盘下载直链与下载。
//!
//! 网页端下载走 `GET /ws/file/redirect`：
//!
//! * `downloadId = AES-128-ECB(fileId + "|" + userId)`（服务端用它定位文件与鉴权）；
//! * 其余为公共 query（`appToken`、`timestamp`、`uuid`、`devType` 等）与 `enable=1`；
//! * 响应为文件字节流或 302 到 CDN（浏览器/axios 自动跟随重定向）；
//! * **必须**带 `auth = AES(fileId + "|" + 毫秒)`，且**不能带 `extra=2`**（否则「参数有误」）。
//!
//! 下载器复用 `wp-net` 的分段/断点能力（跟随重定向的 `dl_http` 客户端）。

use crate::api::{download_id, now_ms};
use crate::files;
use crate::FeijipanDrive;
use serde_json::Value;
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn, RemoteEntry};
use wp_core::{Error, Result};

/// 构造单文件下载 URL：`GET /ws/file/redirect`，**不带 `extra=2`**，
/// 带 `enable=1`、`downloadId = AES(fileId|userId)` 与 `auth = AES(fileId|毫秒)`。
///
/// 实测（真机）：缺 `auth` 或带 `extra=2` 都会返回「参数有误」；带 `auth` 且不带 `extra`
/// 时 302 到 CDN，跟随重定向后 200（大文件可用 `Range`，206 正常）。
pub(crate) fn download_url(
    app_token: &str,
    uuid: &str,
    user_id: &str,
    file_id: &str,
    now_ms: i64,
) -> String {
    let mut s = crate::session::Session::default();
    s.app_token = app_token.to_string();
    s.uuid = uuid.to_string();
    crate::api::build_download_url(
        "/ws/file/redirect",
        &s,
        &[
            ("enable", "1".to_string()),
            ("downloadId", download_id(file_id, user_id)),
            ("auth", crate::api::auth_param(file_id, now_ms)),
        ],
        now_ms,
    )
}

/// 从 `/ws/folder/download` 响应里取文件地址（兼容 `fileUrl` / `url`）。
#[allow(dead_code)]
pub(crate) fn extract_file_url(item: &Value) -> Option<String> {
    for ptr in ["/fileUrl", "/url", "/downloadUrl"] {
        if let Some(u) = item.pointer(ptr).and_then(Value::as_str) {
            if !u.trim().is_empty() {
                return Some(u.to_string());
            }
        }
    }
    None
}

/// 取单文件下载直链（`/ws/file/redirect` 完整 URL，内含 appToken）。
pub(crate) async fn direct_link_entry(
    drive: &FeijipanDrive,
    entry: &RemoteEntry,
) -> Result<DirectLink> {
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
    let s = drive.api.snapshot();
    if s.app_token.trim().is_empty() {
        return Err(Error::auth("小飞机网盘未登录，无法取下载直链"));
    }
    if s.user_id.trim().is_empty() {
        return Err(Error::auth(
            "小飞机网盘会话缺少 userId，请重新登录后再取下载直链",
        ));
    }
    let now = now_ms();
    let url = download_url(&s.app_token, &s.uuid, &s.user_id, file_id, now);
    // 实测列表里的 fileSize 是 KB 取整，真实字节数会有 ±1KB 偏差；用 HEAD（跟随 302）
    // 取 Content-Length 作为精确大小，避免分段下载按取整大小截断文件。
    let exact = match drive
        .http
        .head(&url)
        .header("Referer", "https://www.feijipan.com/")
        .header("Origin", "https://www.feijipan.com")
        .send()
        .await
    {
        // 注意：HEAD 响应没有 body，reqwest 的 `content_length()` 可能返回 None；
        // 直接读 `Content-Length` 响应头才可靠（实测小文件/大文件 HEAD 都带该头）。
        Ok(r) if r.status().is_success() => r
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok()),
        _ => None,
    };
    let size = exact.filter(|n| *n > 0).unwrap_or(entry.size);
    Ok(DirectLink {
        url,
        // 实测：`/ws/file/redirect` **校验 Referer/Origin**，两者都没有会返回 32 字节的
        // `{"msg":"参数有误","code":-1}`；下载器必须带上网页端来源头。
        headers: vec![
            ("Referer".to_string(), "https://www.feijipan.com/".to_string()),
            ("Origin".to_string(), "https://www.feijipan.com".to_string()),
        ],
        // `/ws/file/redirect` 无显式过期时间（过期由 appToken 会话决定），不编造
        expire_at: None,
        size,
        file_name: entry.name.clone(),
        is_hls: false,
    })
}

pub(crate) async fn direct_link(drive: &FeijipanDrive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve(drive, path).await?;
    direct_link_entry(drive, &entry).await
}

pub(crate) async fn download(
    drive: &FeijipanDrive,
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
    fn download_url_shape() {
        let u = download_url("fake-token-123", "uuid-abc", "U1", "F1", 1798649165901);
        assert!(u.starts_with("https://api.feijipan.com/ws/file/redirect?"));
        assert!(u.contains("enable=1"));
        assert!(u.contains("appToken=fake-token-123"));
        assert!(u.contains("devCode=uuid-abc"));
        assert!(u.contains("timestamp=15d016d50a01c565d5084a318b5c444f"));
        // downloadId = AES("F1|U1")
        assert!(u.contains("downloadId=c1c9f84ccc9fc16686930b10dc16da34"));
        // auth = AES("F1|1798649165901")
        assert!(u.contains("auth=9717ea57a57f9b8bcefb7c09afcd722029de3c08240dc9ceab77f7f656cbba23"));
        // 关键：该接口不能带 extra=2（实测会「参数有误」）
        assert!(!u.contains("extra="));
    }

    #[test]
    fn extract_file_url_shapes() {
        assert_eq!(
            extract_file_url(&json!({"fileUrl": "https://cdn/1"})).as_deref(),
            Some("https://cdn/1")
        );
        assert_eq!(
            extract_file_url(&json!({"url": "https://cdn/2"})).as_deref(),
            Some("https://cdn/2")
        );
        assert_eq!(extract_file_url(&json!({"fileUrl": "  "})), None);
        assert_eq!(extract_file_url(&json!({})), None);
    }
}
