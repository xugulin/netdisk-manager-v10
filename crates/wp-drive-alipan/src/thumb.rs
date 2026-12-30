//! 阿里云盘缩略图。
//!
//! 列表/搜索项的 `thumbnail` 字段是 CDN 直链（带 `x-oss-process=image/resize,...` 签名参数），
//! 适配器在 [`crate::files::entry_from_item`] 里存入 `RemoteEntry.thumbnail`。
//! 缩略图地址是预签名 URL，**无需**登录头即可 GET（实测若 403 则回退带 Referer）。

use crate::AlipanDrive;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

pub(crate) async fn fetch(drive: &AlipanDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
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
        .header("Referer", "https://www.alipan.com/")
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
        return Err(Error::other("阿里云盘缩略图响应为空"));
    }
    Ok(bytes)
}
