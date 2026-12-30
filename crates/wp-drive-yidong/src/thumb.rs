//! 移动云盘缩略图。
//!
//! 列表/搜索项的 `thumbnailUrls` 实测为 `[{"style":"Small","url":"..."},{"style":"Large","url":"..."}]`，
//! 适配器在 [`crate::files::entry_from_item`] 里取 Small（或 Large）地址存入
//! `RemoteEntry.thumbnail`。缩略图 CDN 地址**无需登录头**即可 GET（实测 200/206，PNG）。

use crate::YidongDrive;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

pub(crate) async fn fetch(drive: &YidongDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let url = entry
        .thumbnail
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| Error::unsupported(format!("{} 没有可用的缩略图", entry.name)))?;
    let resp = drive
        .http
        .get(url)
        .header("Accept", "image/avif,image/webp,image/apng,image/*,*/*;q=0.8")
        .header("Referer", "https://yun.139.com/")
        .send()
        .await
        .map_err(wp_net::net_err)?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let text = resp.text().await.unwrap_or_default();
        return Err(wp_net::http_status_error(status, &text));
    }
    let bytes = resp.bytes().await.map_err(wp_net::net_err)?.to_vec();
    if bytes.is_empty() {
        return Err(Error::other("移动云盘缩略图响应为空"));
    }
    Ok(bytes)
}
