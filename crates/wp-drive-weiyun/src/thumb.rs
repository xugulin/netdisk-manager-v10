//! 缩略图：条目 `ext_info.https_url` / `ext_info.thumb_url`（图片/视频等）。
//!
//! 真机样例（分类库图片条目）：
//! `ext_info.https_url = https://picabstract-preview-ftn.weiyun.com/ftn_pic_abs_v3/...?pictype=scale&from=30013&version=...&fname=...`
//! 以及配套的 `thumb_url`（http）。微云 CDN 通常无需登录 Cookie，但带上也不影响；
//! 这里带登录 Cookie 与 Referer 请求，返回原始字节。

use crate::api::{snippet, WEB_UA};
use crate::WeiyunDrive;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 取出可用的缩略图 URL（只接受 http/https）。
pub(crate) fn thumb_url(entry: &RemoteEntry) -> Option<&str> {
    entry
        .thumbnail
        .as_deref()
        .map(str::trim)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
}

/// 拉取条目缩略图原始字节。
pub(crate) async fn fetch(drive: &WeiyunDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let Some(url) = thumb_url(entry) else {
        return Err(Error::unsupported(format!(
            "{} 没有缩略图地址（微云只为图片/视频等可预览类型生成 abstract）",
            entry.name
        )));
    };
    let s = drive.api.snapshot();
    let mut rb = drive
        .http
        .get(url)
        .header("User-Agent", WEB_UA)
        .header("Referer", "https://www.weiyun.com/disk");
    let ck = s.cookie_header();
    if !ck.is_empty() {
        rb = rb.header("Cookie", ck);
    }
    let resp = rb
        .send()
        .await
        .map_err(|e| Error::network(format!("获取微云缩略图失败：{e}")))?;
    let status = resp.status();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| Error::network(format!("读取微云缩略图失败：{e}")))?;
    if !status.is_success() {
        return Err(Error::network(format!(
            "微云缩略图返回 HTTP {}：{}",
            status.as_u16(),
            snippet(&String::from_utf8_lossy(&bytes[..bytes.len().min(200)]))
        )));
    }
    if bytes.is_empty() {
        return Err(Error::other("微云缩略图为空"));
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumb_url_accepts_http_and_https() {
        let mut e = RemoteEntry::file("a.jpg", "/a.jpg", 1);
        assert_eq!(thumb_url(&e), None);
        e.thumbnail = Some("https://pic.example/a.jpg?pictype=scale".to_string());
        assert_eq!(thumb_url(&e), Some("https://pic.example/a.jpg?pictype=scale"));
        e.thumbnail = Some("http://pic.example/b.jpg".to_string());
        assert_eq!(thumb_url(&e), Some("http://pic.example/b.jpg"));
    }

    #[test]
    fn thumb_url_rejects_non_http_and_blank() {
        let mut e = RemoteEntry::file("a.jpg", "/a.jpg", 1);
        for bad in ["", "   ", "data:image/png;base64,xx", "ftp://x/y", "/relative"] {
            e.thumbnail = Some(bad.to_string());
            assert_eq!(thumb_url(&e), None, "应拒绝 {bad:?}");
        }
    }
}
