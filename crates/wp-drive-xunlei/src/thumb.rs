//! 迅雷缩略图抓取。
//!
//! 缩略图在列表/详情响应里以 `thumbnail_link` 给出，落在迅雷 CDN 上；
//! 浏览器 UA 有时会被降级/403，下载客户端（APP UA）更稳。`XunleiDrive::http`
//! 已用 APP UA 构建，这里直接请求即可。

use crate::api::field_str;
use crate::XunleiDrive;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

pub async fn fetch(drive: &XunleiDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let mut urls: Vec<String> = Vec::new();
    if let Some(u) = entry.thumbnail.clone().filter(|s| !s.trim().is_empty()) {
        urls.push(u);
    }
    if let Some(raw) = entry.raw.as_ref() {
        for key in ["thumbnail_link", "thumbnailLink", "icon_link", "iconLink"] {
            if let Some(u) = field_str(raw, &[key]).filter(|s| !s.trim().is_empty()) {
                if !urls.iter().any(|x| x == &u) {
                    urls.push(u);
                }
            }
        }
    }
    if urls.is_empty() {
        return Err(Error::not_found("该条目没有缩略图"));
    }
    let mut last_err: Option<Error> = None;
    for url in urls {
        let resp = match drive
            .http
            .get(&url)
            .header(reqwest::header::REFERER, "https://pan.xunlei.com/")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(Error::network(format!("下载迅雷缩略图失败：{e}")));
                continue;
            }
        };
        let status = resp.status();
        if !status.is_success() {
            last_err = Some(Error::server(
                status.as_u16() as i64,
                format!("迅雷缩略图 HTTP {}", status.as_u16()),
            ));
            continue;
        }
        match resp.bytes().await {
            Ok(bytes) if !bytes.is_empty() => return Ok(bytes.to_vec()),
            Ok(_) => last_err = Some(Error::other("迅雷缩略图为空")),
            Err(e) => last_err = Some(Error::network(format!("读取迅雷缩略图失败：{e}"))),
        }
    }
    Err(last_err.unwrap_or_else(|| Error::not_found("该条目没有缩略图")))
}
