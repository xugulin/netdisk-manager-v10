//! 123云盘下载直链与下载。
//!
//! * 直链：`POST v2/file/download_info`
//!   `{driveId:0, etag, fileId, s3keyFlag, type, fileName, size}`；
//!   响应 `data.dispatchList[{prefix, isp}]` + `data.downloadPath`，直链 =
//!   `dispatchList[0].prefix + downloadPath`（多线路取第一条；下载无需 Cookie/Bearer）；
//!   若 URL 带 `params` 查询参数，按网页端逻辑 base64 解码为真实地址；
//! * 真机验证：直链 GET 支持 `Range`（206）；普通 UA 即可下载，不需要额外请求头；
//! * 下载器复用 `wp-net` 的分段/断点/限速能力。

use crate::api::vstr;
use crate::files;
use crate::Pan123Drive;
use base64::Engine;
use serde_json::{json, Value};
use wp_core::model::{DirectLink, DownloadOptions, ProgressFn};
use wp_core::{Error, Result};

/// 下载直链请求体。
pub(crate) fn build_download_info_body(entry: &wp_core::model::RemoteEntry) -> Value {
    let raw = entry.raw.as_ref();
    let etag = raw.map(|r| vstr(r.get("Etag").or_else(|| r.get("etag")))).unwrap_or_default();
    let s3key = raw
        .map(|r| vstr(r.get("S3KeyFlag").or_else(|| r.get("s3keyFlag")).or_else(|| r.get("s3KeyFlag"))))
        .unwrap_or_default();
    let type_num = if entry.is_dir { 1 } else { 0 };
    json!({
        "driveId": 0,
        "etag": etag,
        "fileId": files::parse_id(&entry.id),
        "s3keyFlag": s3key,
        "type": type_num,
        "fileName": entry.name,
        "size": entry.size,
    })
}

/// 尝试把 `params` 查询参数 base64 解码为真实下载地址（网页端行为）。
pub(crate) fn decode_params_url(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let params: Vec<(String, String)> = u.query_pairs().into_owned().collect();
    let raw = params.iter().find(|(k, _)| k == "params").map(|(_, v)| v.clone())?;
    if raw.trim().is_empty() {
        return None;
    }
    let norm: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let pad = (4 - norm.len() % 4) % 4;
    let padded = format!("{norm}{}", "=".repeat(pad));
    let dec = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(padded.as_bytes()))
        .ok()?;
    let s = String::from_utf8(dec).ok()?;
    let s = s.trim().to_string();
    if s.starts_with("http://") || s.starts_with("https://") {
        Some(s)
    } else {
        None
    }
}

/// 从 `v2/file/download_info` 的 `data` 组装最终下载地址。
///
/// 兼容：`dispatchList[0].prefix + downloadPath`；直接 `downloadUrl`；`params` 解码。
pub(crate) fn assemble_download_url(data: &Value) -> Option<String> {
    let mut url = String::new();
    if let Some(list) = data.get("dispatchList").and_then(Value::as_array) {
        if let Some(first) = list.first() {
            let prefix = vstr(first.get("prefix"));
            let path = vstr(data.get("downloadPath"));
            if !prefix.is_empty() && !path.is_empty() {
                url = format!("{prefix}{path}");
            }
        }
    }
    if url.is_empty() {
        for ptr in ["/downloadUrl", "/downloadURL", "/url"] {
            if let Some(u) = data.pointer(ptr).and_then(Value::as_str) {
                if !u.trim().is_empty() {
                    url = u.trim().to_string();
                    break;
                }
            }
        }
    }
    if url.is_empty() {
        return None;
    }
    if let Some(real) = decode_params_url(&url) {
        return Some(real);
    }
    Some(url)
}

/// 直链错误提示（流量/会员限制给更明确文案）。
pub(crate) fn download_error_hint(code: i64, msg: &str) -> String {
    let m = if msg.trim().is_empty() { "获取下载地址失败" } else { msg.trim() };
    match code {
        5112 => "123云盘：请先登录后再获取下载地址".to_string(),
        5113 => format!("123云盘：本月免费流量不足或受限（{m}）"),
        11020 => format!("123云盘：该文件下载需要会员权益（{m}）"),
        _ => format!("123云盘：{m}（code {code}）"),
    }
}

/// 取单文件下载直链。
pub(crate) async fn direct_link_entry(
    drive: &Pan123Drive,
    entry: &wp_core::model::RemoteEntry,
) -> Result<DirectLink> {
    if entry.is_dir {
        return Err(Error::other(format!(
            "{} 是目录，不能取下载直链（目录由传输引擎展开为逐文件任务）",
            entry.path
        )));
    }
    if entry.id.trim().is_empty() {
        return Err(Error::other(format!("{} 缺少 fileId，请刷新目录后重试", entry.name)));
    }
    let body = build_download_info_body(entry);
    let data = match drive.api.post("v2/file/download_info", &body).await {
        Ok(d) => d,
        Err(e) => {
            // 保留结构化错误类型（auth 等），其它补上流量提示。
            return Err(e);
        }
    };
    let url = assemble_download_url(&data).ok_or_else(|| {
        Error::other(format!(
            "123云盘未返回下载链接：{}",
            crate::api::snippet(&data.to_string())
        ))
    })?;
    Ok(DirectLink {
        url,
        headers: Vec::new(),
        expire_at: None,
        size: entry.size,
        file_name: entry.name.clone(),
        is_hls: false,
    })
}

pub(crate) async fn direct_link(drive: &Pan123Drive, path: &str) -> Result<DirectLink> {
    let entry = files::resolve(drive, path).await?;
    direct_link_entry(drive, &entry).await
}

pub(crate) async fn download(
    drive: &Pan123Drive,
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

    #[test]
    fn body_shape_from_entry_raw() {
        let mut e = wp_core::model::RemoteEntry::file("a.bin", "/a.bin", 29).with_id("70903618");
        e.raw = Some(json!({"Etag": "c7f2", "S3KeyFlag": "1815742301-0"}));
        let b = build_download_info_body(&e);
        assert_eq!(b["driveId"], 0);
        assert_eq!(b["etag"], "c7f2");
        assert_eq!(b["fileId"], 70903618i64);
        assert_eq!(b["s3keyFlag"], "1815742301-0");
        assert_eq!(b["type"], 0);
        assert_eq!(b["fileName"], "a.bin");
        assert_eq!(b["size"], 29);
        // 没有 raw 时也能跑
        let e2 = wp_core::model::RemoteEntry::file("b.txt", "/b.txt", 1).with_id("5");
        let b2 = build_download_info_body(&e2);
        assert_eq!(b2["etag"], "");
        assert_eq!(b2["s3keyFlag"], "");
    }

    #[test]
    fn assemble_prefix_plus_path() {
        let d = json!({"dispatchList": [{"prefix": "https://cdn1.example.com", "isp": "线路一"}], "downloadPath": "/user-other/a/b?x=1"});
        assert_eq!(
            assemble_download_url(&d).as_deref(),
            Some("https://cdn1.example.com/user-other/a/b?x=1")
        );
    }

    #[test]
    fn assemble_multiple_dispatches_uses_first() {
        let d = json!({"dispatchList": [{"prefix": "https://cdn1"}, {"prefix": "https://cdn2"}], "downloadPath": "/p"});
        assert_eq!(assemble_download_url(&d).as_deref(), Some("https://cdn1/p"));
    }

    #[test]
    fn assemble_direct_fields_and_empty() {
        assert_eq!(
            assemble_download_url(&json!({"downloadUrl": "https://x/y"})).as_deref(),
            Some("https://x/y")
        );
        assert_eq!(
            assemble_download_url(&json!({"url": "https://x/z"})).as_deref(),
            Some("https://x/z")
        );
        assert_eq!(assemble_download_url(&json!({})), None);
        assert_eq!(assemble_download_url(&json!({"dispatchList": [], "downloadPath": "/p"})), None);
        assert_eq!(assemble_download_url(&json!({"dispatchList": [{"prefix": "https://a"}], "downloadPath": ""})), None);
    }

    #[test]
    fn params_base64_decodes_to_real_url() {
        let real = "https://real.example.com/file/abc?sign=1&t=2";
        let b64 = base64::engine::general_purpose::STANDARD.encode(real.as_bytes());
        let url = format!(
            "https://gateway.example.com/dl?params={}",
            url::form_urlencoded::byte_serialize(b64.as_bytes()).collect::<String>()
        );
        assert_eq!(decode_params_url(&url).as_deref(), Some(real));
        // 无 params / 非法 base64 / 解码不是 URL → None
        assert_eq!(decode_params_url("https://x/y?z=1"), None);
        assert_eq!(decode_params_url("https://x/y?params=!!!notb64"), None);
        let noturl = base64::engine::general_purpose::STANDARD.encode(b"hello");
        assert_eq!(decode_params_url(&format!("https://x/y?params={noturl}")), None);
    }

    #[test]
    fn assemble_applies_params_decode() {
        let real = "https://real.example.com/a?b=1";
        let b64 = base64::engine::general_purpose::STANDARD.encode(real.as_bytes());
        let d = json!({"dispatchList": [{"prefix": "https://cdn"}], "downloadPath": format!("/p?params={b64}")});
        assert_eq!(assemble_download_url(&d).as_deref(), Some(real));
    }

    #[test]
    fn error_hints_are_specific() {
        assert!(download_error_hint(5112, "x").contains("登录"));
        assert!(download_error_hint(5113, "x").contains("流量"));
        assert!(download_error_hint(11020, "x").contains("会员"));
        assert!(download_error_hint(9999, "boom").contains("boom"));
        assert!(download_error_hint(9999, "").contains("code 9999"));
    }
}
