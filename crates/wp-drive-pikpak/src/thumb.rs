//! PikPak 缩略图。
//!
//! 列表/详情里的 `thumbnail_link` 是 CDN 直链（如
//! `https://sg-thumbnail-drive.mypikpak.com/v0/thumbnails/…`），真机验证**无需登录头**即可 GET；
//! 条目没有 `thumbnail_link` 时再查一次文件详情兜底。没有缩略图返回 `Unsupported`。

use crate::api::vstr;
use crate::PikPakDrive;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 缩略图地址候选（优先条目自带，其次列表 raw 里的 thumbnail_link）。
pub(crate) fn thumbnail_url_of(entry: &RemoteEntry) -> Option<String> {
    if let Some(t) = entry.thumbnail.as_deref() {
        if !t.trim().is_empty() {
            return Some(t.trim().to_string());
        }
    }
    entry
        .raw
        .as_ref()
        .and_then(|r| r.get("thumbnail_link"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 拉取缩略图原始字节（PNG/JPEG 等，按服务端返回原样）。
pub(crate) async fn fetch(drive: &PikPakDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let url = match thumbnail_url_of(entry) {
        Some(u) => u,
        None => {
            // 兜底：查一次详情（条目 raw 可能没有缩略图）
            let id = entry.id.trim();
            if id.is_empty() || entry.is_dir {
                return Err(Error::unsupported("PikPak：该条目没有缩略图"));
            }
            let detail = drive.api.drive_get(&format!("/files/{}", id)).await?;
            let u = vstr(detail.get("thumbnail_link"));
            if u.trim().is_empty() {
                return Err(Error::unsupported("PikPak：该条目没有缩略图"));
            }
            u
        }
    };
    let resp = drive
        .http
        .get(&url)
        .send()
        .await
        .map_err(wp_net::net_err)?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let text = resp.text().await.unwrap_or_default();
        return Err(wp_net::http_status_error(status, &text));
    }
    let bytes = resp.bytes().await.map_err(wp_net::net_err)?;
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_url_prefers_entry_field() {
        let e = RemoteEntry {
            thumbnail: Some("https://cn-thumb/x".into()),
            raw: Some(serde_json::json!({"thumbnail_link": "https://raw/y"})),
            ..Default::default()
        };
        assert_eq!(thumbnail_url_of(&e).as_deref(), Some("https://cn-thumb/x"));
    }

    #[test]
    fn thumbnail_url_falls_back_to_raw_then_none() {
        let e = RemoteEntry {
            raw: Some(serde_json::json!({"thumbnail_link": "https://raw/y"})),
            ..Default::default()
        };
        assert_eq!(thumbnail_url_of(&e).as_deref(), Some("https://raw/y"));
        let e2 = RemoteEntry {
            thumbnail: Some("  ".into()),
            raw: Some(serde_json::json!({"thumbnail_link": ""})),
            ..Default::default()
        };
        assert_eq!(thumbnail_url_of(&e2), None);
        assert_eq!(thumbnail_url_of(&RemoteEntry::default()), None);
    }

    #[test]
    fn fetch_without_thumbnail_is_unsupported() {
        let dir = std::env::temp_dir().join(format!(
            "wp-pikpak-thumb-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let drive = crate::build(wp_drive::DriveInit {
            id: "pikpak".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let e = RemoteEntry::dir("My Pack", "/My Pack").with_id("VP0qFOLDER");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(fetch(&drive, &e)).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
