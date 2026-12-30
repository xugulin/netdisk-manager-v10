//! 小飞机网盘缩略图。
//!
//! 网页端列表/搜索项没有统一的缩略图字段；图片/视频条目带 `fileUrl`（预览/下载地址），
//! 适配器在 [`crate::files::entry_from_item`] 里把它（或显式 `thumbnail`/`thumb` 字段）
//! 记入 `RemoteEntry.thumbnail`。缩略图/预览地址按原样 GET（带上网页 Referer 与 UA）。

use crate::FeijipanDrive;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

pub(crate) async fn fetch(drive: &FeijipanDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let url = entry
        .thumbnail
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| Error::unsupported(format!("{} 没有可用的缩略图地址", entry.name)))?;
    let resp = drive
        .http
        .get(url)
        .header("Accept", "image/avif,image/webp,image/apng,image/*,*/*;q=0.8")
        .header("Referer", "https://www.feijipan.com/")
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
        return Err(Error::other("小飞机网盘缩略图响应为空"));
    }
    Ok(bytes)
}
