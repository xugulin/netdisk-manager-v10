//! 城通网盘缩略图。
//!
//! 文件列表 / meta 的 `imgsrc` 字段给出缩略图地址，例如
//! `https://thumbnails.ctfile.com/pic/<hash>-<size>`（图片/视频等由服务端生成）。
//! 该 URL 是公开 CDN（真机验证：不带 Cookie 也不带 Bearer，GET 200 `image/jpeg`），
//! 适配器直接 GET 取字节。

use crate::api;
use crate::CtfileDrive;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 缩略图最大字节数（防止异常大响应）。
const MAX_THUMB_BYTES: usize = 8 * 1024 * 1024;

/// 校验缩略图 URL（http/https）。
pub(crate) fn thumb_url(entry: &RemoteEntry) -> Option<String> {
    let u = entry.thumbnail.as_deref().unwrap_or("").trim();
    if u.starts_with("https://") || u.starts_with("http://") {
        Some(u.to_string())
    } else {
        None
    }
}

/// 拉取缩略图字节。
pub(crate) async fn fetch(drive: &CtfileDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let url = thumb_url(entry).ok_or_else(|| {
        Error::unsupported(format!(
            "城通条目「{}」没有缩略图（列表未返回 imgsrc）",
            entry.name
        ))
    })?;
    let resp = drive
        .http
        .get(&url)
        .header("User-Agent", api::WEB_UA)
        .header("Referer", "https://drive.ctfile.com/")
        .send()
        .await
        .map_err(wp_net::net_err)?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(Error::other(format!(
            "城通缩略图获取失败（HTTP {status}）：{}",
            entry.name
        )));
    }
    let declared = resp.content_length().unwrap_or(0) as usize;
    if declared > MAX_THUMB_BYTES {
        return Err(Error::other(format!(
            "城通缩略图过大（{declared} 字节）：{}",
            entry.name
        )));
    }
    let bytes = resp.bytes().await.map_err(wp_net::net_err)?;
    if bytes.is_empty() {
        return Err(Error::other(format!("城通缩略图为空：{}", entry.name)));
    }
    if bytes.len() > MAX_THUMB_BYTES {
        return Err(Error::other(format!(
            "城通缩略图过大（{} 字节）：{}",
            bytes.len(),
            entry.name
        )));
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry_with(thumb: Option<&str>) -> RemoteEntry {
        RemoteEntry {
            name: "a.png".into(),
            thumbnail: thumb.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn thumb_url_accepts_http_and_https() {
        assert_eq!(
            thumb_url(&entry_with(Some("https://thumbnails.ctfile.com/pic/x-1"))).as_deref(),
            Some("https://thumbnails.ctfile.com/pic/x-1")
        );
        assert_eq!(
            thumb_url(&entry_with(Some("http://cdn/x"))).as_deref(),
            Some("http://cdn/x")
        );
    }

    #[test]
    fn thumb_url_rejects_missing_and_relative() {
        assert!(thumb_url(&entry_with(None)).is_none());
        assert!(thumb_url(&entry_with(Some(""))).is_none());
        assert!(thumb_url(&entry_with(Some("/pic/x"))).is_none());
        assert!(thumb_url(&entry_with(Some("javascript:alert(1)"))).is_none());
    }
}
