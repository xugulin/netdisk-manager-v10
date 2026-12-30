//! 天翼云盘缩略图。
//!
//! 列表接口 `iconOption=5` 时，文件条目带 `icon.smallUrl` / `icon.largeUrl`，形如
//! `https://preview.cloud.189.cn/image/imageAction?param=<服务端生成的长签名>`；
//! 实测**无需 Cookie**，直接 GET 返回 `image/jpg`（JPEG 字节，`FF D8 FF` 开头）。
//! 适配器用条目自带的 `thumbnail`（优先 largeUrl）取图，并校验是 http(s) 且返回非空。

use crate::TianyiDrive;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 判断是否为允许抓取的缩略图地址（只允许天翼 CDN 域名，避免把任意 URL 当缩略图抓）。
pub(crate) fn thumbnail_url_allowed(url: &str) -> bool {
    let u = url.trim();
    if !(u.starts_with("https://") || u.starts_with("http://")) {
        return false;
    }
    let host = u
        .split("://")
        .nth(1)
        .and_then(|r| r.split('/').next())
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "preview.cloud.189.cn"
        || host.ends_with(".cloud.189.cn")
        || host.ends_with(".189.cn")
        || host == "189.cn"
        || host.ends_with(".dlife.cn")
}

/// 抓取条目缩略图原始字节（JPEG/PNG）。
pub(crate) async fn fetch(drive: &TianyiDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let url = entry
        .thumbnail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::unsupported(format!(
                "{} 没有缩略图（该类型文件/目录不提供预览图）",
                entry.name
            ))
        })?;
    if !thumbnail_url_allowed(url) {
        return Err(Error::other(format!(
            "{} 的缩略图地址不在天翼云盘 CDN 域名内，已拒绝抓取",
            entry.name
        )));
    }
    let resp = drive
        .http
        .get(url)
        .header("Referer", "https://cloud.189.cn/")
        .send()
        .await
        .map_err(|e| wp_net::client::net_err(e))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(Error::other(format!(
            "天翼云盘缩略图下载失败（HTTP {}）",
            status.as_u16()
        )));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| Error::network(format!("读取缩略图失败：{e}")))?;
    if bytes.is_empty() {
        return Err(Error::other("天翼云盘返回了空缩略图"));
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_host_allowlist() {
        assert!(thumbnail_url_allowed(
            "https://preview.cloud.189.cn/image/imageAction?param=ABC"
        ));
        assert!(thumbnail_url_allowed("http://preview.cloud.189.cn/x.jpg"));
        assert!(thumbnail_url_allowed("https://foo.cloud.189.cn/x"));
        assert!(thumbnail_url_allowed("https://cloud.dlife.cn/x.png"));
        // 拒绝非天翼域名 / 非 http(s) / 伪后缀
        assert!(!thumbnail_url_allowed("https://evil.com/x.jpg"));
        assert!(!thumbnail_url_allowed("https://preview.cloud.189.cn.evil.com/x"));
        assert!(!thumbnail_url_allowed("https://evil189.cn/x"));
        assert!(!thumbnail_url_allowed("file:///etc/passwd"));
        assert!(!thumbnail_url_allowed("javascript:alert(1)"));
        assert!(!thumbnail_url_allowed(""));
    }

    #[test]
    fn fetch_without_thumbnail_is_unsupported() {
        let dir = std::env::temp_dir().join(format!(
            "wp-tianyi-thumb-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let drive = crate::create(wp_drive::DriveInit {
            id: "tianyi".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let e = RemoteEntry::file("a.bin", "/a.bin", 1);
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let err = rt.block_on(drive.fetch_thumbnail(&e)).unwrap_err();
        assert_eq!(err.kind(), wp_core::ErrorKind::Unsupported);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
