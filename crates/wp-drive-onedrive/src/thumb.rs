//! OneDrive 缩略图。
//!
//! * 列目录 / stat 时 Graph `$expand=thumbnails` 已顺带返回 `thumbnails[{small,medium,large}]`
//!   URL（`eastus1-mediap.svc.ms/transform/thumbnail?...`），写入 `RemoteEntry.thumbnail`；
//! * `fetch_thumbnail` 优先用条目自带的 URL 下载；没有时调
//!   `GET /me/drive/items/{id}/thumbnails` 取 URL 再下载。
//! * 实测缩略图 URL 无需 Authorization（带签名参数，HTTP 200 `image/jpeg`）。

use crate::api;
use crate::files;
use crate::OnedriveDrive;
use serde_json::Value;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 从 `/thumbnails` 响应里挑一个 URL（`value` 数组，元素是 `{small,medium,large}` 集合）。
pub fn thumbnail_url_from_response(v: &Value) -> Option<String> {
    files::pick_thumbnail(v.get("value"))
}

/// 拉取条目缩略图字节。
pub(crate) async fn fetch_thumbnail(
    drive: &OnedriveDrive,
    entry: &RemoteEntry,
) -> Result<Vec<u8>> {
    let url = match entry.thumbnail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(u) => u.to_string(),
        None => {
            if entry.id.is_empty() || entry.id == "/" {
                return Err(Error::unsupported("OneDrive：该条目没有缩略图"));
            }
            let api_url = api::graph_item_action_url(&entry.id, "thumbnails");
            let v = drive.api.graph("GET", &api_url, None).await?;
            thumbnail_url_from_response(&v)
                .ok_or_else(|| Error::unsupported("OneDrive：该条目没有可用缩略图"))?
        }
    };
    let resp = drive
        .api
        .dl_http
        .get(&url)
        .header("Accept", "image/*,*/*;q=0.8")
        .send()
        .await
        .map_err(wp_net::client::net_err)?;
    let resp = wp_net::client::check_status(resp).await?;
    let bytes = resp.bytes().await.map_err(wp_net::client::net_err)?;
    if bytes.is_empty() {
        return Err(Error::other("OneDrive：缩略图响应为空"));
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn thumbnail_url_from_response_picks_large() {
        let v = json!({"value": [{"id": "0", "large": {"url": "https://x/large"}, "medium": {"url": "https://x/medium"}, "small": {"url": "https://x/small"}}]});
        assert_eq!(thumbnail_url_from_response(&v).as_deref(), Some("https://x/large"));
    }

    #[test]
    fn thumbnail_url_from_empty_response() {
        assert!(thumbnail_url_from_response(&json!({"value": []})).is_none());
        assert!(thumbnail_url_from_response(&json!({})).is_none());
        assert!(thumbnail_url_from_response(&json!({"value": [{}]})).is_none());
    }
}
