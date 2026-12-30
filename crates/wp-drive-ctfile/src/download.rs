//! 城通网盘下载直链与下载。
//!
//! 真机验证（2026-12-31）的取链流程（三步，前两步鉴权、后两步公开）：
//!
//! 1. `POST /home/file/browse/create-download-auth {workspace_id, ids:"f…"}`
//!    → `data.{download_signature, userid, downuid, expires_at, ids, workspace_id}`；
//! 2. `POST /home/file/browse/download-list {userid, downuid, ids, workspace_id, expires_at,
//!    download_signature, cursor:"", limit:500}`（**公开**，不带 Cookie/Bearer）
//!    → `data.results[]`，每个文件带 `download_sign`；
//! 3. `POST /home/file/browse/fetch-url-direct {download_sign, carrier:0}`（**公开**）
//!    → `data.download_url`（`ctcontents.com` CDN，支持 Range/206；`ctt` 参数约 6 小时有效）。
//!
//! 网页端的「直链交付」`/home/file/browse/direct-link`（`drfs.ctcontents.com`）对刚上传的
//! 文件真机返回 404「File does not exist」，因此适配器的 `direct_link` 使用上面验证可用的
//! 签名下载 URL（约 6 小时有效，Range 可用），而不是 `drfs` 链接。
//!
//! 下载器复用 `wp-net` 的分段/断点/进度能力（`DownloadRequest`）。

use crate::api;
use crate::files;
use crate::CtfileDrive;
use serde_json::{json, Value};
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn, RemoteEntry};
use wp_core::{Error, Result};

/// 从 `fetch-url-direct` 响应里取真实下载 URL。
pub(crate) fn extract_download_url(data: &Value) -> Option<String> {
    for ptr in ["/download_url", "/url", "/downloadUrl"] {
        let u = api::vstr(data.pointer(ptr));
        if u.starts_with("http") {
            return Some(u);
        }
    }
    None
}

/// 从下载 URL 的 `ctt` 查询参数取过期时间（Unix 秒）；缺失/非法 → None。
pub(crate) fn url_expire_at(url: &str) -> Option<i64> {
    let ctt = api::url_query_param(url, "ctt")?;
    let n = ctt.trim().parse::<i64>().ok()?;
    if n > 1_000_000_000 {
        Some(n)
    } else {
        None
    }
}

/// 从 `download-list` 的结果里挑出目标 fid 的 `download_sign`（兼容 `results`/`items`）。
pub(crate) fn pick_download_sign(root: &Value, fid: &str) -> Option<String> {
    let data = root.get("data").unwrap_or(root);
    let arr = data
        .get("results")
        .or_else(|| data.get("items"))
        .and_then(Value::as_array)?;
    let mut first: Option<String> = None;
    for it in arr {
        let sign = api::vstr(it.get("download_sign"));
        if sign.is_empty() {
            continue;
        }
        if api::vstr(it.get("fid")) == fid {
            return Some(sign);
        }
        if first.is_none() {
            first = Some(sign);
        }
    }
    first
}

/// 取单文件的签名下载 URL 与过期时间。
pub(crate) async fn signed_url(drive: &CtfileDrive, entry: &RemoteEntry) -> Result<(String, Option<i64>)> {
    let fid = entry.id.trim();
    if fid.is_empty() {
        return Err(Error::other(format!("{} 缺少条目 id，请刷新目录后重试", entry.name)));
    }
    let ws = files::workspace_id(drive).await?;
    let auth = drive
        .api
        .post(
            "/home/file/browse/create-download-auth",
            &json!({"workspace_id": ws, "ids": fid}),
        )
        .await?;
    let d = auth.get("data").cloned().unwrap_or(Value::Null);
    let signature = api::vstr(d.get("download_signature"));
    if signature.is_empty() {
        return Err(Error::server(
            502,
            format!("城通未返回 download_signature：{}", api::snippet(&auth.to_string())),
        ));
    }
    let ids = {
        let s = api::vstr(d.get("ids"));
        if s.is_empty() {
            fid.to_string()
        } else {
            s
        }
    };
    let list_body = json!({
        "userid": api::vuint(d.get("userid")),
        "downuid": api::vuint(d.get("downuid")),
        "ids": ids,
        "workspace_id": api::vuint(d.get("workspace_id")),
        "expires_at": api::vuint(d.get("expires_at")),
        "download_signature": signature,
        "cursor": "",
        "limit": 500,
    });
    let list = drive
        .api
        .post_public("/home/file/browse/download-list", &list_body)
        .await?;
    let sign = pick_download_sign(&list, fid).ok_or_else(|| {
        Error::other(format!(
            "城通 download-list 未返回可下载条目：{}",
            api::snippet(&list.to_string())
        ))
    })?;
    let fetched = drive
        .api
        .post_public(
            "/home/file/browse/fetch-url-direct",
            &json!({"download_sign": sign, "carrier": 0}),
        )
        .await?;
    let data = fetched.get("data").cloned().unwrap_or(Value::Null);
    let url = extract_download_url(&data).ok_or_else(|| {
        Error::other(format!(
            "城通未返回下载链接：{}",
            api::snippet(&fetched.to_string())
        ))
    })?;
    let expire = url_expire_at(&url).or_else(|| {
        let e = api::vint(d.get("expires_at"));
        if e > 1_000_000_000 {
            Some(e)
        } else {
            None
        }
    });
    Ok((url, expire))
}

/// 取单文件下载直链（仅取链接）。
pub(crate) async fn direct_link_entry(drive: &CtfileDrive, entry: &RemoteEntry) -> Result<DirectLink> {
    if entry.is_dir {
        return Err(Error::other(format!(
            "{} 是目录，不能取下载直链（目录由传输引擎展开为逐文件任务）",
            entry.path
        )));
    }
    let (url, expire_at) = signed_url(drive, entry).await?;
    Ok(DirectLink {
        url,
        headers: vec![
            ("User-Agent".to_string(), api::WEB_UA.to_string()),
            ("Referer".to_string(), "https://drive.ctfile.com/".to_string()),
        ],
        expire_at,
        size: entry.size,
        file_name: entry.name.clone(),
        is_hls: false,
    })
}

/// 按路径取直链。
pub(crate) async fn direct_link(drive: &CtfileDrive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve_entry(drive, path).await?;
    direct_link_entry(drive, &entry).await
}

/// 下载远端文件到本地。
pub(crate) async fn download(
    drive: &CtfileDrive,
    remote: &str,
    local: &std::path::Path,
    opts: &DownloadOptions,
    progress: ProgressFn,
) -> Result<u64> {
    let entry = files::resolve_entry(drive, remote).await?;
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

    #[test]
    fn extract_download_url_variants() {
        assert_eq!(
            extract_download_url(&json!({"download_url":"https://cdn/x?a=1"})).as_deref(),
            Some("https://cdn/x?a=1")
        );
        assert_eq!(
            extract_download_url(&json!({"url":"https://cdn/y"})).as_deref(),
            Some("https://cdn/y")
        );
        assert!(extract_download_url(&json!({"download_url":"/relative"})).is_none());
        assert!(extract_download_url(&json!({})).is_none());
    }

    #[test]
    fn expire_parsed_from_ctt() {
        let u = "https://94-cucc-data.ctcontents.com/down/abc/x.txt?chk=1&ctk=2&ctt=1798671269&fname=x";
        assert_eq!(url_expire_at(u), Some(1798671269));
        assert_eq!(url_expire_at("https://x/y?ctt=notnum"), None);
        assert_eq!(url_expire_at("https://x/y?ctt=5"), None);
        assert_eq!(url_expire_at("https://x/y"), None);
    }

    #[test]
    fn pick_sign_matches_fid() {
        let root = json!({"data":{"results":[
            {"fid":"f1","download_sign":"s1"},
            {"fid":"f2","download_sign":"s2"}
        ]}});
        assert_eq!(pick_download_sign(&root, "f2").as_deref(), Some("s2"));
        assert_eq!(pick_download_sign(&root, "f9").as_deref(), Some("s1"));
        assert_eq!(pick_download_sign(&json!({"data":{"results":[]}}), "f1"), None);
        assert_eq!(pick_download_sign(&json!({}), "f1"), None);
    }

    #[test]
    fn pick_sign_supports_items_key() {
        let root = json!({"items":[{"fid":"f1","download_sign":"s1"}]});
        assert_eq!(pick_download_sign(&root, "f1").as_deref(), Some("s1"));
        // 缺 download_sign 的条目被跳过
        let root = json!({"data":{"results":[{"fid":"f1"},{"fid":"f2","download_sign":"s2"}]}});
        assert_eq!(pick_download_sign(&root, "f1").as_deref(), Some("s2"));
    }
}
