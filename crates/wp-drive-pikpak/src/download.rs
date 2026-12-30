//! PikPak 下载直链与下载。
//!
//! 直链来自 `GET /drive/v1/files/<id>`（文件详情）：
//!
//! * `web_content_link`：带签名的 CDN 直链（真机验证，**无需 Authorization**，支持 Range/206；
//!   链接里 `/ttl/<unix秒>/` 是过期时间）；
//! * 兜底：`links["application/octet-stream"].url`、`medias[*].link.url`；
//! * 下载器复用 `wp-net` 的分段 / 断点 / 进度能力。
//!
//! 注：`medias` 是转码流（原画/高清等，部分需会员），统一接口的「直链」取原始文件
//! `web_content_link`，保证逐字节一致。

use crate::api::vstr;
use crate::files;
use crate::PikPakDrive;
use serde_json::Value;
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn};
use wp_core::{Error, Result};

/// 从文件详情里提取下载直链（`web_content_link` → `links` → `medias`）。
pub(crate) fn extract_download_url(v: &Value) -> Option<String> {
    if let Some(u) = v.get("web_content_link").and_then(Value::as_str) {
        if !u.trim().is_empty() {
            return Some(u.trim().to_string());
        }
    }
    if let Some(obj) = v.get("links").and_then(Value::as_object) {
        for key in ["application/octet-stream", "application/octet-stream; charset=utf-8"] {
            if let Some(u) = obj
                .get(key)
                .and_then(|l| l.get("url"))
                .and_then(Value::as_str)
            {
                if !u.trim().is_empty() {
                    return Some(u.trim().to_string());
                }
            }
        }
        for l in obj.values() {
            if let Some(u) = l.get("url").and_then(Value::as_str) {
                if !u.trim().is_empty() {
                    return Some(u.trim().to_string());
                }
            }
        }
    }
    if let Some(arr) = v.get("medias").and_then(Value::as_array) {
        for m in arr {
            for ptr in ["/link/url", "/link"] {
                if let Some(u) = m.pointer(ptr).and_then(Value::as_str) {
                    if !u.trim().is_empty() {
                        return Some(u.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

/// 从直链里解析 `/ttl/<unix秒>/` 过期时间。
pub(crate) fn parse_ttl(url: &str) -> Option<i64> {
    let idx = url.find("/ttl/")?;
    let rest = &url[idx + "/ttl/".len()..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse::<i64>().ok()
    }
}

/// 取单文件下载直链（文件详情 → `web_content_link`）。
pub(crate) async fn direct_link_entry(drive: &PikPakDrive, entry: &wp_core::model::RemoteEntry) -> Result<DirectLink> {
    if entry.is_dir {
        return Err(Error::other(format!(
            "{} 是目录，不能取下载直链（目录由传输引擎展开为逐文件任务）",
            entry.path
        )));
    }
    let file_id = entry.id.trim();
    if file_id.is_empty() {
        return Err(Error::other(format!(
            "{} 缺少 file id，请刷新目录后重试",
            entry.name
        )));
    }
    let detail = drive
        .api
        .drive_get(&format!("/files/{}", file_id))
        .await?;
    let url = extract_download_url(&detail).ok_or_else(|| {
        Error::other(format!(
            "PikPak 未返回下载链接（文件可能仍在处理中或受权限限制）：{}",
            crate::api::snippet(&detail.to_string())
        ))
    })?;
    let expire_at = parse_ttl(&url);
    let file_name = {
        let n = vstr(detail.get("name"));
        if n.is_empty() {
            entry.name.clone()
        } else {
            n
        }
    };
    let size = vstr(detail.get("size"))
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .unwrap_or(entry.size);
    Ok(DirectLink {
        url,
        headers: Vec::new(),
        expire_at,
        size,
        file_name,
        is_hls: false,
    })
}

/// 取下载直链（按逻辑路径）。
pub(crate) async fn direct_link(drive: &PikPakDrive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve(drive, path).await?;
    direct_link_entry(drive, &entry).await
}

/// 下载到本地（分段 / 断点 / 进度由 `wp-net` 负责）。
pub(crate) async fn download(
    drive: &PikPakDrive,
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

    fn sample_link() -> String {
        "https://dl.pikpak.site/v1/signature/abc/ttl/1798736069/filename/PikPak%20Tutorial.mkv/fext/mkv/pt/1/cid/YUMx5nI8ZU8Ap8pm/src/dl-z01a-0014.mypikpak.com/download/?fid=KO67vFM3".to_string()
    }

    #[test]
    fn extract_web_content_link_priority() {
        let v = serde_json::json!({
            "name": "PikPak Tutorial.mkv",
            "web_content_link": sample_link(),
            "links": {"application/octet-stream": {"url": "https://fallback/x"}},
            "medias": [{"link": {"url": "https://media/x"}}]
        });
        assert_eq!(extract_download_url(&v).unwrap(), sample_link());
    }

    #[test]
    fn extract_falls_back_to_links_then_medias() {
        let v = serde_json::json!({"web_content_link": "", "links": {"application/octet-stream": {"url": "https://fallback/x"}}});
        assert_eq!(extract_download_url(&v).unwrap(), "https://fallback/x");
        let v2 = serde_json::json!({"web_content_link": "", "links": {}, "medias": [{"link": {"url": "https://media/x"}}]});
        assert_eq!(extract_download_url(&v2).unwrap(), "https://media/x");
        assert!(extract_download_url(&serde_json::json!({"web_content_link": "", "links": {}, "medias": []})).is_none());
        assert!(extract_download_url(&Value::Null).is_none());
    }

    #[test]
    fn parse_ttl_from_url() {
        assert_eq!(parse_ttl(&sample_link()), Some(1798736069));
        assert_eq!(parse_ttl("https://x/ttl/12345/foo"), Some(12345));
        assert_eq!(parse_ttl("https://x/no-ttl/foo"), None);
        assert_eq!(parse_ttl("https://x/ttl//foo"), None);
    }

    #[test]
    fn direct_link_of_folder_rejected() {
        let dir = std::env::temp_dir().join(format!(
            "wp-pikpak-dl-{}-{}",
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
        let entry = wp_core::model::RemoteEntry::dir("My Pack", "/My Pack").with_id("VP0qFOLDER");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let e = rt.block_on(direct_link_entry(&drive, &entry)).unwrap_err();
        assert!(e.to_string().contains("目录"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
