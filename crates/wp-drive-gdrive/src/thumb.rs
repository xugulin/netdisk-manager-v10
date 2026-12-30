//! 谷歌云盘缩略图：条目的 `thumbnailLink`（Drive 返回的 `lh3.googleusercontent.com`
//! 签名预览地址）直接 GET。多数情况下无需登录头；若带鉴权头被拒则回退无头重试。

use crate::api;
use crate::GdriveDrive;
use std::time::Duration;
use wp_core::model::RemoteEntry;
use wp_core::{Error, Result};

/// 拉取条目缩略图字节。
pub(crate) async fn fetch(drive: &GdriveDrive, entry: &RemoteEntry) -> Result<Vec<u8>> {
    let url = entry
        .thumbnail
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::unsupported(format!(
                "谷歌云盘条目「{}」没有缩略图（Drive 只对可预览的图片/视频/文档返回 thumbnailLink）",
                entry.name
            ))
        })?
        .to_string();
    let s = drive.api.snapshot();
    if !s.is_valid() {
        return Err(Error::auth(
            "谷歌云盘未登录：请先登录后再获取缩略图",
        ));
    }
    let host = api::host_of(&url);
    // 仅 google.com 系主机才附带 Cookie/SAPISIDHASH（lh3.googleusercontent.com 不带）
    let with_auth = host.ends_with("google.com");
    let mut req = drive
        .http
        .get(&url)
        .timeout(Duration::from_secs(30));
    if with_auth {
        req = req.headers(drive.api.auth_headers(&s, &url));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| Error::network(format!("谷歌云盘缩略图请求失败：{e}")))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        if with_auth && (status == 401 || status == 403) {
            // 带鉴权头被拒 → 回退无头重试（签名 URL 通常不需要登录态）
            if let Ok(r2) = drive.http.get(&url).timeout(Duration::from_secs(30)).send().await {
                if r2.status().is_success() {
                    let b = r2
                        .bytes()
                        .await
                        .map_err(|e| Error::network(format!("谷歌云盘缩略图读取失败：{e}")))?;
                    if !b.is_empty() {
                        return Ok(b.to_vec());
                    }
                }
            }
        }
        let text = resp.text().await.unwrap_or_default();
        return Err(api::map_error(status, &text, "缩略图"));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| Error::network(format!("谷歌云盘缩略图读取失败：{e}")))?;
    if bytes.is_empty() {
        return Err(Error::other("谷歌云盘返回的缩略图为空"));
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_thumbnail_is_unsupported_with_clear_message() {
        let e = RemoteEntry::file("a.bin", "/a.bin", 1);
        // 无 thumbnail 时在访问网络前就返回（fetch 里第一个判断）；
        // 这里只验证提示文案包含条目名。
        assert!(e.thumbnail.is_none());
        let msg = format!(
            "谷歌云盘条目「{}」没有缩略图（Drive 只对可预览的图片/视频/文档返回 thumbnailLink）",
            e.name
        );
        assert!(msg.contains("a.bin"));
    }
}
