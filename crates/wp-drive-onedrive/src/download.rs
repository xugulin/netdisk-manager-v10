//! OneDrive 下载直链与下载。
//!
//! 直链：`GET https://graph.microsoft.com/v1.0/me/drive/items/{id}/content`（带 Graph Bearer，
//! **不跟随重定向**）→ `302` 到 `my.microsoftpersonalcontent.com/personal/<cid>/_layouts/15/download.aspx?
//! UniqueId=…&tempauth=…`（约 1 小时有效，支持 `Range`/`206`，不需要再带 Authorization）。
//! 若服务端直接返回 200（未重定向），则回退为「API 地址 + Authorization 头」的直链。
//!
//! 下载器复用 `wp-net` 的分段/断点/进度/取消能力（`wp_net::download::download`）。

use crate::api::{self, GRAPH_BASE};
use crate::files;
use crate::session::{self, TokenKind};
use crate::OnedriveDrive;
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn, RemoteEntry};
use wp_core::{Error, Result};

/// 预签名下载地址的近似有效期（秒）。实测 `tempauth` 的 `exp` 约 1 小时。
pub const LINK_TTL_SECS: i64 = 3600;

/// 构造直链信息（纯函数，可单测）。
pub fn link_from_location(
    location: &str,
    entry: &RemoteEntry,
    now: i64,
) -> DirectLink {
    DirectLink {
        url: location.to_string(),
        headers: Vec::new(),
        expire_at: Some(now + LINK_TTL_SECS),
        size: entry.size,
        file_name: entry.name.clone(),
        is_hls: false,
    }
}

/// 单条目的下载直链。
pub(crate) async fn direct_link_entry(
    drive: &OnedriveDrive,
    entry: &RemoteEntry,
) -> Result<DirectLink> {
    if entry.is_dir {
        return Err(Error::unsupported(
            "OneDrive：不支持直接下载目录，请逐文件下载",
        ));
    }
    if entry.id.is_empty() {
        return Err(Error::other("OneDrive：条目缺少 id，无法取下载直链"));
    }
    let api_url = format!(
        "{GRAPH_BASE}/me/drive/items/{}/content",
        api::encode_path(&entry.id)
    );
    let (status, loc, text) = drive
        .api
        .raw(TokenKind::Graph, "GET", &api_url, None)
        .await?;
    if status >= 400 {
        return Err(api::map_error(status, &text));
    }
    if (300..400).contains(&status) {
        let Some(loc) = loc.filter(|s| !s.trim().is_empty()) else {
            return Err(Error::other("OneDrive：下载接口未返回重定向地址"));
        };
        return Ok(link_from_location(&loc, entry, session::current_ts()));
    }
    // 未重定向：用 API 地址 + Authorization 头兜底
    let token = drive.api.token(TokenKind::Graph).await?;
    let mut link = link_from_location(&api_url, entry, session::current_ts());
    link.headers = vec![("Authorization".to_string(), format!("Bearer {token}"))];
    Ok(link)
}

/// 按逻辑路径取直链。
pub(crate) async fn direct_link(drive: &OnedriveDrive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve(drive, path).await?;
    direct_link_entry(drive, &entry).await
}

/// 下载远端文件到本地（分段/断点/进度由 wp-net 提供）。
pub(crate) async fn download(
    drive: &OnedriveDrive,
    remote: &str,
    local: &std::path::Path,
    opts: &DownloadOptions,
    progress: ProgressFn,
) -> Result<u64> {
    let entry = files::resolve(drive, remote).await?;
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
    wp_net::download::download(&drive.api.dl_http, req, progress).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use wp_core::model::RemoteEntry;

    fn entry() -> RemoteEntry {
        RemoteEntry::file("a.txt", "/a.txt", 25).with_id("ID!1")
    }

    #[test]
    fn link_from_location_sets_fields() {
        let mut e = entry();
        e.modified = Some(100);
        let l = link_from_location("https://my.microsoftpersonalcontent.com/x?tempauth=abc", &e, 1000);
        assert_eq!(l.url, "https://my.microsoftpersonalcontent.com/x?tempauth=abc");
        assert!(l.headers.is_empty());
        assert_eq!(l.expire_at, Some(1000 + LINK_TTL_SECS));
        assert_eq!(l.size, 25);
        assert_eq!(l.file_name, "a.txt");
        assert!(!l.is_hls);
    }

    #[test]
    fn link_ttl_is_one_hour() {
        assert_eq!(LINK_TTL_SECS, 3600);
        let l = link_from_location("https://x", &entry(), 0);
        assert_eq!(l.expire_at, Some(3600));
    }
}
