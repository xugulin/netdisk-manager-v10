//! 联通云盘缩略图：条目自带 `thumbUrl`（CDN 直链），直接 GET 即可。

use crate::api::field_str;
use crate::UnicomDrive;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

pub(crate) async fn fetch(drive: &UnicomDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let url = entry
        .thumbnail
        .clone()
        .or_else(|| {
            entry
                .raw
                .as_ref()
                .and_then(|v| field_str(v, &["thumbUrl", "thumbnail"]))
        })
        .filter(|u| u.starts_with("http"))
        .ok_or_else(|| Error::unsupported("该条目没有缩略图"))?;
    let resp = drive
        .http
        .get(&url)
        .header("Referer", "https://pan.wo.cn/")
        .header("Accept", "image/avif,image/webp,image/apng,image/*,*/*;q=0.8")
        .send()
        .await
        .map_err(wp_net::net_err)?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(Error::other(format!("缩略图下载失败：HTTP {status}")));
    }
    let bytes = resp.bytes().await.map_err(wp_net::net_err)?;
    if bytes.is_empty() {
        return Err(Error::other("缩略图响应为空"));
    }
    Ok(bytes.to_vec())
}
