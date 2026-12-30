//! 123云盘缩略图。
//!
//! 文件列表条目带 `Thumbnail` 字段（图片/视频等）；有值时是 CDN 地址，直接 GET 即可
//! （无需 Bearer，带网页 UA 更稳妥）。没有 `Thumbnail` 的条目（如文件夹/普通文档）返回
//! `Unsupported`。真机环境下账号根目录均为文件夹，未验证到带缩略图的具体条目；按字段
//! 抓包结构实现，能力如实置 `caps` 允许但实现按条目有无 URL 决定。

use crate::api::vstr;
use crate::Pan123Drive;
use std::time::Duration;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 单张缩略图大小上限（防御性）。
const MAX_THUMB_BYTES: usize = 8 * 1024 * 1024;

/// 取条目的缩略图地址（优先 `entry.thumbnail`，其次 raw 里的 `Thumbnail`/`thumbnail`）。
pub(crate) fn thumbnail_url(entry: &RemoteEntry) -> Option<String> {
    if let Some(u) = entry.thumbnail.as_ref() {
        if !u.trim().is_empty() {
            return Some(u.trim().to_string());
        }
    }
    if let Some(raw) = entry.raw.as_ref() {
        for k in ["Thumbnail", "thumbnail", "ThumbUrl", "thumbUrl"] {
            let u = vstr(raw.get(k));
            if !u.trim().is_empty() {
                return Some(u.trim().to_string());
            }
        }
    }
    None
}

/// 拉取缩略图原始字节。
pub(crate) async fn fetch(drive: &Pan123Drive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let Some(url) = thumbnail_url(entry) else {
        return Err(Error::unsupported(format!(
            "123云盘：条目 {} 没有缩略图地址",
            entry.name
        )));
    };
    let resp = drive
        .http
        .get(&url)
        .header("User-Agent", crate::api::WEB_UA)
        .header("Referer", format!("{}/", crate::api::WEB_ORIGIN))
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| Error::network(format!("123云盘缩略图请求失败：{e}")))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(Error::other(format!(
            "123云盘缩略图下载失败（HTTP {}）",
            status.as_u16()
        )));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| Error::network(format!("123云盘缩略图读取失败：{e}")))?;
    if bytes.is_empty() {
        return Err(Error::other("123云盘缩略图内容为空"));
    }
    if bytes.len() > MAX_THUMB_BYTES {
        return Err(Error::other(format!(
            "123云盘缩略图过大（{} 字节）",
            bytes.len()
        )));
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_from_entry_thumbnail() {
        let mut e = RemoteEntry::file("a.jpg", "/a.jpg", 10).with_thumbnail(Some("https://cdn/t.jpg".into()));
        assert_eq!(thumbnail_url(&e).as_deref(), Some("https://cdn/t.jpg"));
        e.thumbnail = Some("   ".into());
        assert_eq!(thumbnail_url(&e), None);
    }

    #[test]
    fn url_from_raw_thumbnail() {
        let mut e = RemoteEntry::file("v.mp4", "/v.mp4", 10);
        e.raw = Some(serde_json::json!({"Thumbnail": "https://cdn/x.jpg"}));
        assert_eq!(thumbnail_url(&e).as_deref(), Some("https://cdn/x.jpg"));
        e.raw = Some(serde_json::json!({"thumbnail": ""}));
        assert_eq!(thumbnail_url(&e), None);
        e.raw = None;
        assert_eq!(thumbnail_url(&e), None);
    }

    #[test]
    fn entry_without_url_is_unsupported_error() {
        let e = RemoteEntry::dir("d", "/d");
        let err = thumbnail_url(&e);
        assert!(err.is_none());
    }
}
