//! 迅雷缩略图抓取。
//!
//! 缩略图在列表/详情响应里以 `thumbnail_link` 给出，落在迅雷 CDN 上；
//! 浏览器 UA 有时会被降级/403，下载客户端（APP UA）更稳。`XunleiDrive::http`
//! 已用 APP UA 构建，这里直接请求即可。
//!
//! 防护：整次抓取（含 `thumbnail_link` → `icon_link` 回退）总超时 15 秒、
//! 响应上限 5 MB（先看 content-length，再流式累计），404 映射为 `not_found`，
//! 同一 URL 只请求一次。

use crate::api::{field_str, snippet};
use crate::XunleiDrive;
use std::time::Duration;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 整次缩略图抓取（含多候选回退）的总超时。
const THUMB_TIMEOUT: Duration = Duration::from_secs(15);
/// 单张缩略图最大字节数（5 MB）。
pub(crate) const MAX_THUMB_BYTES: u64 = 5 * 1024 * 1024;

/// 收集并去重候选缩略图 URL（`thumbnail_link` 优先，`icon_link` 兜底）。
fn thumbnail_candidates(entry: &RemoteEntry) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    if let Some(u) = entry.thumbnail.as_deref() {
        push_candidate(&mut urls, u);
    }
    if let Some(raw) = entry.raw.as_ref() {
        for key in ["thumbnail_link", "thumbnailLink", "icon_link", "iconLink"] {
            if let Some(u) = field_str(raw, &[key]) {
                push_candidate(&mut urls, &u);
            }
        }
    }
    urls
}

fn push_candidate(urls: &mut Vec<String>, raw: &str) {
    let u = raw.trim().replace("\\u0026", "&");
    if u.is_empty() {
        return;
    }
    if !urls.iter().any(|x| x == &u) {
        urls.push(u);
    }
}

/// 超过 5 MB 直接拒绝（响应头与流式累计共用）。
fn check_size(len: u64) -> Result<()> {
    if len > MAX_THUMB_BYTES {
        return Err(Error::other(format!(
            "迅雷缩略图过大：{len} 字节，超过上限 {} MB",
            MAX_THUMB_BYTES / 1024 / 1024
        )));
    }
    Ok(())
}

fn status_error(status: u16, body: &str) -> Error {
    let detail = if body.trim().is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}：{}", snippet(body, 200))
    };
    match status {
        // 401 才是登录/令牌失效；CDN 的 403 通常是该资源拒绝访问，不应把用户
        // 误判成“需要重新登录”。
        401 => Error::auth(format!("取迅雷缩略图失败：{detail}")),
        404 => Error::not_found(format!("迅雷缩略图不存在：{detail}")),
        _ => Error::server(status as i64, format!("取迅雷缩略图失败：{detail}")),
    }
}

pub async fn fetch(drive: &XunleiDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let urls = thumbnail_candidates(entry);
    if urls.is_empty() {
        return Err(Error::not_found("该条目没有缩略图"));
    }
    match tokio::time::timeout(THUMB_TIMEOUT, fetch_candidates(drive, &urls)).await {
        Ok(r) => r,
        Err(_) => Err(Error::network("下载迅雷缩略图超时（15 秒）")),
    }
}

async fn fetch_candidates(drive: &XunleiDrive, urls: &[String]) -> Result<Vec<u8>> {
    let mut last_err: Option<Error> = None;
    let mut not_found: Option<Error> = None;
    for url in urls {
        match fetch_one(drive, url).await {
            Ok(bytes) => return Ok(bytes),
            Err(e) if e.kind() == wp_core::ErrorKind::NotFound => {
                not_found = Some(e);
            }
            Err(e) => last_err = Some(e),
        }
    }
    // 只要所有候选里出现过 404 且没有成功，就按“缩略图不存在”返回，
    // 避免回退 URL 的 403/5xx 把 404 覆盖成登录/服务端错误。
    Err(not_found
        .or(last_err)
        .unwrap_or_else(|| Error::not_found("该条目没有缩略图")))
}

async fn fetch_one(drive: &XunleiDrive, url: &str) -> Result<Vec<u8>> {
    let mut resp = drive
        .http
        .get(url)
        .header(reqwest::header::REFERER, "https://pan.xunlei.com/")
        .header(
            reqwest::header::ACCEPT,
            "image/avif,image/webp,image/apng,image/*,*/*;q=0.8",
        )
        .send()
        .await
        .map_err(|e| Error::network(format!("下载迅雷缩略图失败：{e}")))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let body = resp.text().await.unwrap_or_default();
        return Err(status_error(status, &body));
    }
    if let Some(len) = resp.content_length() {
        check_size(len)?;
    }
    let mut out: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| Error::network(format!("读取迅雷缩略图失败：{e}")))?
    {
        check_size(out.len() as u64 + chunk.len() as u64)?;
        out.extend_from_slice(&chunk);
    }
    if out.is_empty() {
        return Err(Error::other("迅雷缩略图为空"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn candidates_dedupe_and_decode_escaped_amp() {
        let mut entry = RemoteEntry::file("a.jpg", "/a.jpg", 1);
        entry.thumbnail = Some(" https://cdn.example/t.jpg?a=1\\u0026b=2 ".into());
        entry.raw = Some(json!({
            "thumbnail_link": "https://cdn.example/t.jpg?a=1&b=2",
            "thumbnailLink": "https://cdn.example/t.jpg?a=1&b=2",
            "icon_link": "https://cdn.example/icon.png",
            "iconLink": "https://cdn.example/icon.png"
        }));
        let urls = thumbnail_candidates(&entry);
        assert_eq!(
            urls,
            vec![
                "https://cdn.example/t.jpg?a=1&b=2".to_string(),
                "https://cdn.example/icon.png".to_string()
            ]
        );
    }

    #[test]
    fn candidates_empty_when_no_thumbnail() {
        let entry = RemoteEntry::file("a.bin", "/a.bin", 1);
        assert!(thumbnail_candidates(&entry).is_empty());
        let mut entry = RemoteEntry::file("a.bin", "/a.bin", 1);
        entry.raw = Some(json!({"thumbnail_link": "   ", "icon_link": ""}));
        assert!(thumbnail_candidates(&entry).is_empty());
    }

    #[test]
    fn size_limit_is_5mb() {
        assert!(check_size(0).is_ok());
        assert!(check_size(MAX_THUMB_BYTES).is_ok());
        let err = check_size(MAX_THUMB_BYTES + 1).unwrap_err();
        assert!(err.to_string().contains("超过上限 5 MB"), "{err}");
    }

    #[test]
    fn maps_http_404_to_not_found() {
        let err = status_error(404, "");
        assert_eq!(err.kind(), wp_core::ErrorKind::NotFound, "{err}");
        let err = status_error(500, "boom");
        assert_eq!(err.kind(), wp_core::ErrorKind::Server, "{err}");
        assert!(err.to_string().contains("500"), "{err}");
    }
}
