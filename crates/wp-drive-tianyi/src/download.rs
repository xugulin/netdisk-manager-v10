//! 天翼云盘下载直链与下载。
//!
//! 直链：`GET /api/open/file/getFileDownloadUrl.action?fileId=<id>`（业务签名头
//! `AccessToken`/`Timestamp`/`Signature`/`Sign-Type`）→ `{res_code:0, fileDownloadUrl}`；
//! 真机抓包得到的地址形如
//! `https://download.cloud.189.cn/file/downloadFile.action?dt=51&expired=<毫秒>&sk=<sessionKey>&ufi=<fileId>&zyc=5&token=cloud16&sig=<签名>'
//! 实测**无需 Cookie**，支持 `Range`（206），PDF 首字节 `%PDF-1.4` 校验通过。
//!
//! 下载器复用 `wp-net` 的分段/断点/进度/取消能力；目录由传输引擎展开为逐文件任务。
//! 过期时间取 URL 里的 `expired` 参数（毫秒 → 秒）。

use crate::files;
use crate::TianyiDrive;
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn};
use wp_core::{Error, Result};

/// 由 fileId + 原始直链构造 [`DirectLink`]（纯函数，便于单测）。
pub(crate) fn build_direct_link(file_id: &str, raw_url: &str, name: &str, size: u64) -> Result<DirectLink> {
    let url = raw_url.trim();
    if url.is_empty() {
        return Err(Error::other(format!(
            "天翼云盘未返回下载链接（fileId={file_id}）"
        )));
    }
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return Err(Error::other(format!(
            "天翼云盘返回的下载地址格式异常：{}",
            wp_core::util::ellipsis(url, 80)
        )));
    }
    let expire_at = crate::session::expire_from_download_url(url);
    Ok(DirectLink {
        url: url.to_string(),
        headers: Vec::new(),
        expire_at,
        size,
        file_name: name.to_string(),
        is_hls: false,
    })
}

/// 取单文件下载直链（不发下载请求）。
pub(crate) async fn direct_link(drive: &TianyiDrive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve(drive, path).await?;
    if entry.is_dir {
        return Err(Error::other(format!(
            "{} 是目录，不能取下载直链（目录由传输引擎展开为逐文件任务）",
            entry.path
        )));
    }
    let raw = drive.api.file_download_url(&entry.id).await?;
    build_direct_link(&entry.id, &raw, &entry.name, entry.size)
}

/// 下载远端文件到本地（分段/断点/进度/取消由 `wp-net` 实现）。
pub(crate) async fn download(
    drive: &TianyiDrive,
    remote: &str,
    local: &std::path::Path,
    opts: &DownloadOptions,
    progress: ProgressFn,
) -> Result<u64> {
    let entry = files::resolve(drive, remote).await?;
    if entry.is_dir {
        return Err(Error::other("目录下载由传输引擎展开为逐文件任务"));
    }
    let raw = drive.api.file_download_url(&entry.id).await?;
    let link = build_direct_link(&entry.id, &raw, &entry.name, entry.size)?;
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

    #[test]
    fn direct_link_parses_expired_and_headers() {
        let raw = "https://download.cloud.189.cn/file/downloadFile.action?dt=51&expired=1798650115862&sk=fake&ufi=42&zyc=5&token=cloud16&sig=abc";
        let l = build_direct_link("42", raw, "a.pdf", 123).unwrap();
        assert_eq!(l.url, raw);
        assert_eq!(l.expire_at, Some(1798650115));
        assert_eq!(l.size, 123);
        assert_eq!(l.file_name, "a.pdf");
        assert!(l.headers.is_empty());
        assert!(!l.is_hls);
    }

    #[test]
    fn direct_link_rejects_empty_or_non_http() {
        assert!(build_direct_link("42", "  ", "a", 0).is_err());
        assert!(build_direct_link("42", "javascript:alert(1)", "a", 0).is_err());
        // 无 expired 参数也能构造，只是无过期时间
        let l = build_direct_link("42", "https://download.cloud.189.cn/x", "a", 0).unwrap();
        assert_eq!(l.expire_at, None);
    }

    #[test]
    fn direct_link_accepts_http_legacy() {
        let l = build_direct_link("1", "http://download.cloud.189.cn/file/x?expired=1000", "x", 1).unwrap();
        assert_eq!(l.expire_at, Some(1));
    }
}
