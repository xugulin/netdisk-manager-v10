//! PikPak 分享。
//!
//! 真机验证（2026-12-31）：
//!
//! * 创建：`POST /drive/v1/share`
//!   `{"file_ids":[…],"share_to":"publiclink","expiration_days":<n>,
//!     "pass_code":"","title":"…"}`
//!   → `{"share_id":"VPA6…","share_url":"https://mypikpak.com/s/<id>","pass_code":"","share_text":"…"}`；
//!   **`share_to` 枚举是 `publiclink` / `encryptedlink`**（`PUBLIC`/`public` 等会 `invalid share_to`）；
//!   **`expiration_days`：`-1`=永久、`7`/`14`/`30`=天数、`0` 或缺省=立即过期**（真机踩坑：
//!   传 `expire_days` 会被忽略并立即过期）；`pass_code` 自定义提取码真机未生效（待验证）；
//! * 列表：`GET /drive/v1/share/list?limit=100&thumbnail_size=SIZE_LARGE` → `data[]`；
//! * 取消：`POST /drive/v1/share:batchDelete {"ids":[…]}`；
//! * 解析：`GET /drive/v1/share/detail?share_id=<id>&pass_code=&limit=100&thumbnail_size=SIZE_LARGE`
//!   → `{share_status, share_status_text, files[], pass_code_token, next_page_token}`；
//! * 转存：`POST /drive/v1/share/restore`
//!   `{"share_id","pass_code_token","file_ids":[…],"parent_id":"<目标目录id>"}`
//!   — 真机用自己账号的分享测试被服务端拒绝：`file_restore_own`（不允许转存自己的文件或文件夹），
//!   因此「转存成功」链路**未真机验证**；仅验证了错误映射，并观察到服务端会预建
//!   `Pack From Shared` 目录（测试后已清理）。

use crate::api::vstr;
use crate::files;
use crate::session;
use crate::PikPakDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::{Error, Result};

/// 分享链接的分享 ID 前缀形态（PikPak 分享 id 约 27 位 base64url 字符串）。
fn looks_like_share_id(s: &str) -> bool {
    let t = s.trim();
    t.len() >= 10
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 从分享链接/文本解析出 `(share_id, pass_code)`。
pub(crate) fn parse_share_input(input: &str) -> Result<(String, String)> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(Error::other("PikPak 分享：链接为空"));
    }
    // 纯 ID
    if looks_like_share_id(raw) && !raw.contains('/') && !raw.contains('.') {
        return Ok((raw.to_string(), String::new()));
    }
    let mut share_id = String::new();
    let mut pass = String::new();
    // 从文本里找第一个 URL
    let url_str = raw
        .split_whitespace()
        .find(|w| w.starts_with("http://") || w.starts_with("https://"))
        .unwrap_or(raw);
    if let Ok(u) = url::Url::parse(url_str) {
        let segs: Vec<&str> = u.path_segments().map(|s| s.collect()).unwrap_or_default();
        for (i, seg) in segs.iter().enumerate() {
            if *seg == "s" || *seg == "share" {
                if let Some(next) = segs.get(i + 1) {
                    share_id = next.trim().to_string();
                    break;
                }
            }
        }
        if share_id.is_empty() {
            if let Some(last) = segs.iter().rev().find(|s| !s.is_empty()) {
                if looks_like_share_id(last) {
                    share_id = last.trim().to_string();
                }
            }
        }
        for (k, v) in u.query_pairs() {
            let kl = k.to_ascii_lowercase();
            if matches!(kl.as_str(), "pwd" | "pass_code" | "passcode" | "password") {
                pass = v.to_string();
            }
        }
    }
    if share_id.is_empty() {
        // 文本里可能只带 share id（例如 "分享链接: VPA6…"）
        if let Some(tok) = raw.split_whitespace().find(|w| looks_like_share_id(w)) {
            share_id = tok.to_string();
        }
    }
    if share_id.is_empty() {
        return Err(Error::other(format!(
            "PikPak 分享：无法从输入里解析分享 ID（支持 https://mypikpak.com/s/<id> 或裸 ID）：{}",
            crate::api::snippet(raw)
        )));
    }
    Ok((share_id, pass))
}

/// 过期天数映射：`ShareOptions.expire_days`（0=永久）→ PikPak `expiration_days`（-1=永久）。
pub(crate) fn expiration_days(expire_days: u32) -> i64 {
    if expire_days == 0 {
        -1
    } else {
        expire_days as i64
    }
}

/// 创建分享的请求体。
pub(crate) fn build_create_body(file_ids: &[String], expire_days: u32, pass_code: &str, title: &str) -> Value {
    json!({
        "file_ids": file_ids,
        "share_to": "publiclink",
        "expiration_days": expiration_days(expire_days),
        "pass_code": pass_code,
        "title": title,
    })
}

/// 创建分享响应 → `ShareInfo`。
pub(crate) fn share_info_from_create(v: &Value, expire_days: u32, title: &str) -> ShareInfo {
    let share_id = vstr(v.get("share_id"));
    let url = {
        let u = vstr(v.get("share_url"));
        if u.is_empty() {
            format!("https://mypikpak.com/s/{share_id}")
        } else {
            u
        }
    };
    let expire_at = if expire_days == 0 {
        None
    } else {
        Some(session::now_unix() + expire_days as i64 * 86400)
    };
    ShareInfo {
        share_id,
        url,
        password: vstr(v.get("pass_code")),
        expire_at,
        title: title.to_string(),
    }
}

/// 分享列表条目（`/share/list` 的 `data[]`）→ `ShareInfo`。
pub(crate) fn share_info_from_list_item(it: &Value) -> ShareInfo {
    let share_id = vstr(it.get("share_id"));
    let url = {
        let u = vstr(it.get("share_url"));
        if u.is_empty() {
            format!("https://mypikpak.com/s/{share_id}")
        } else {
            u
        }
    };
    let expire_at = {
        let at = vstr(it.get("expiration_at"));
        if at.is_empty() || at == "-1" || at == "0" {
            None
        } else {
            session::parse_time(&at)
        }
    };
    ShareInfo {
        share_id,
        url,
        password: vstr(it.get("pass_code")),
        expire_at,
        title: vstr(it.get("title")),
    }
}

/// 创建分享。
pub(crate) async fn create_share(
    drive: &PikPakDrive,
    paths: &[String],
    opts: &wp_drive::ShareOptions,
) -> Result<ShareInfo> {
    let mut ids: Vec<String> = Vec::new();
    for p in paths {
        let e = files::resolve(drive, p).await?;
        if e.id.is_empty() || e.id == "/" {
            return Err(Error::other(format!("PikPak 分享：{p} 缺少 file id")));
        }
        ids.push(e.id);
    }
    if ids.is_empty() {
        return Err(Error::other("PikPak 分享：至少选择一个文件/目录"));
    }
    let title = {
        let t = opts.title.trim();
        if t.is_empty() {
            paths
                .first()
                .map(|p| wp_core::util::norm_path(p))
                .and_then(|p| {
                    p.trim_end_matches('/')
                        .rsplit('/')
                        .next()
                        .map(str::to_string)
                })
                .unwrap_or_default()
        } else {
            t.to_string()
        }
    };
    let pass = opts.password.clone().unwrap_or_default();
    let body = build_create_body(&ids, opts.expire_days, &pass, &title);
    let v = drive.api.drive_post("/share", &body).await?;
    if vstr(v.get("share_id")).is_empty() {
        return Err(Error::other(format!(
            "PikPak 创建分享未返回 share_id：{}",
            crate::api::snippet(&v.to_string())
        )));
    }
    Ok(share_info_from_create(&v, opts.expire_days, &title))
}

/// 我的分享列表。
pub(crate) async fn list_shares(drive: &PikPakDrive) -> Result<Vec<ShareInfo>> {
    let mut out = Vec::new();
    let mut token = String::new();
    for _ in 0..20 {
        let mut params: Vec<(&str, String)> = vec![
            ("limit", "100".to_string()),
            ("thumbnail_size", "SIZE_LARGE".to_string()),
        ];
        if !token.is_empty() {
            params.push(("page_token", token.clone()));
        }
        let url = {
            let mut u = url::Url::parse("https://api-drive.mypikpak.com/drive/v1/share/list")
                .map_err(|e| Error::other(format!("URL 错误：{e}")))?;
            {
                let mut qp = u.query_pairs_mut();
                for (k, v) in &params {
                    qp.append_pair(k, v);
                }
            }
            u.to_string()
        };
        let v = drive.api.get_abs(&url, "/drive/v1/share/list").await?;
        if let Some(arr) = v.get("data").and_then(Value::as_array) {
            for it in arr {
                out.push(share_info_from_list_item(it));
            }
        }
        token = vstr(v.get("next_page_token"));
        if token.is_empty() {
            break;
        }
    }
    Ok(out)
}

/// 取消分享（`POST /drive/v1/share:batchDelete`）。
pub(crate) async fn cancel_shares(drive: &PikPakDrive, ids: &[String]) -> Result<OpReport> {
    let mut rep = OpReport::default();
    let ids: Vec<String> = ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if ids.is_empty() {
        return Err(Error::other("PikPak 取消分享：缺少 share_id"));
    }
    match drive
        .api
        .drive_post("/share:batchDelete", &json!({"ids": ids}))
        .await
    {
        Ok(_) => rep.ok += ids.len(),
        Err(e) => {
            for _ in 0..ids.len() {
                rep.fail(format!("取消分享失败：{e}"));
            }
        }
    }
    Ok(rep)
}

/// 把 `/share/detail` 响应转成 `ShareDetail`（文件条目路径以 `/` 为父）。
pub(crate) fn share_detail_from_response(
    share_id: &str,
    url: &str,
    password: &str,
    v: &Value,
) -> Result<ShareDetail> {
    let status = vstr(v.get("share_status"));
    let status_text = vstr(v.get("share_status_text"));
    let files_arr = v
        .get("files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if status == "EXPIRED" {
        return Err(Error::other(format!(
            "PikPak 分享已过期{}",
            if status_text.is_empty() {
                String::new()
            } else {
                format!("（{status_text}）")
            }
        )));
    }
    if files_arr.is_empty() && !status.is_empty() && status != "OK" {
        return Err(Error::other(format!(
            "PikPak 分享不可用（status={status} {status_text}）"
        )));
    }
    let files: Vec<RemoteEntry> = files_arr
        .iter()
        .map(|it| files::entry_from_item(it, "/"))
        .collect();
    let title = files
        .first()
        .map(|e| e.name.clone())
        .unwrap_or_else(|| format!("PikPak 分享 {share_id}"));
    let expire_at = {
        // 分享详情不直接给过期时间（列表接口才有）；保留空
        None
    };
    Ok(ShareDetail {
        title,
        url: url.to_string(),
        password: password.to_string(),
        files,
        expire_at,
        note: String::new(),
    })
}

/// 解析分享链接（转存前预览）。
pub(crate) async fn share_info(drive: &PikPakDrive, url: &str, password: &str) -> Result<ShareDetail> {
    let (share_id, mut pass) = parse_share_input(url)?;
    if !password.trim().is_empty() {
        pass = password.trim().to_string();
    }
    let mut files: Vec<RemoteEntry> = Vec::new();
    let mut token = String::new();
    let mut status = String::new();
    let mut status_text = String::new();
    for _ in 0..20 {
        let mut u = url::Url::parse("https://api-drive.mypikpak.com/drive/v1/share/detail")
            .map_err(|e| Error::other(format!("URL 错误：{e}")))?;
        {
            let mut qp = u.query_pairs_mut();
            qp.append_pair("share_id", &share_id);
            qp.append_pair("pass_code", &pass);
            qp.append_pair("limit", "100");
            qp.append_pair("thumbnail_size", "SIZE_LARGE");
            if !token.is_empty() {
                qp.append_pair("page_token", &token);
            }
        }
        let v = drive
            .api
            .get_abs(&u.to_string(), "/drive/v1/share/detail")
            .await?;
        status = vstr(v.get("share_status"));
        status_text = vstr(v.get("share_status_text"));
        if let Some(arr) = v.get("files").and_then(Value::as_array) {
            files.extend(arr.iter().map(|it| files::entry_from_item(it, "/")));
        }
        token = vstr(v.get("next_page_token"));
        if token.is_empty() {
            break;
        }
    }
    let merged = json!({
        "share_status": status,
        "share_status_text": status_text,
        "files": files.iter().map(|e| e.raw.clone().unwrap_or(Value::Null)).collect::<Vec<_>>(),
    });
    share_detail_from_response(&share_id, url, &pass, &merged)
}

/// 转存分享到自己的网盘目录（`POST /drive/v1/share/restore`）。
///
/// 说明：PikPak 不允许转存**自己账号**创建的分享（服务端 `file_restore_own`）；
/// 因此该接口在本机仅验证了错误映射，成功路径未真机验证（见文档「未验证清单」）。
pub(crate) async fn save_shared(
    drive: &PikPakDrive,
    url: &str,
    password: &str,
    dest_dir: &str,
) -> Result<OpReport> {
    let (share_id, mut pass) = parse_share_input(url)?;
    if !password.trim().is_empty() {
        pass = password.trim().to_string();
    }
    // 1) 取分享详情（含 pass_code_token 与顶层文件 id）
    let mut u = url::Url::parse("https://api-drive.mypikpak.com/drive/v1/share/detail")
        .map_err(|e| Error::other(format!("URL 错误：{e}")))?;
    {
        let mut qp = u.query_pairs_mut();
        qp.append_pair("share_id", &share_id);
        qp.append_pair("pass_code", &pass);
        qp.append_pair("limit", "100");
        qp.append_pair("thumbnail_size", "SIZE_LARGE");
    }
    let detail = drive
        .api
        .get_abs(&u.to_string(), "/drive/v1/share/detail")
        .await?;
    let status = vstr(detail.get("share_status"));
    if status == "EXPIRED" {
        return Err(Error::other("PikPak 分享已过期，无法转存"));
    }
    let file_ids: Vec<String> = detail
        .get("files")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|it| vstr(it.get("id")))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if file_ids.is_empty() {
        return Err(Error::other(format!(
            "PikPak 分享里没有可转存的文件（status={status}，可能需要提取码）"
        )));
    }
    let pass_code_token = vstr(detail.get("pass_code_token"));
    // 2) 目标目录（不存在则创建）
    let dest = files::ensure_dir(drive, dest_dir).await?;
    let dest_id = files::parent_param(&dest.id);
    let body = json!({
        "share_id": share_id,
        "pass_code_token": pass_code_token,
        "file_ids": file_ids,
        "parent_id": dest_id,
    });
    match drive.api.drive_post("/share/restore", &body).await {
        Ok(_) => {
            let mut rep = OpReport::default();
            rep.ok += file_ids.len();
            drive.clear_cache();
            Ok(rep)
        }
        Err(e) => {
            let s = e.to_string();
            if s.contains("file_restore_own") || s.contains("不允许转存自己的文件或文件夹") {
                Err(Error::other(
                    "PikPak 不允许转存自己账号分享的文件或文件夹（服务端 file_restore_own）；请使用其它账号的分享链接",
                ))
            } else {
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_share_url_variants() {
        let (id, pw) = parse_share_input("https://mypikpak.com/s/VPA6sK5wlJ-3yB8jd8H8_N_to2").unwrap();
        assert_eq!(id, "VPA6sK5wlJ-3yB8jd8H8_N_to2");
        assert_eq!(pw, "");
        let (id, pw) = parse_share_input("https://mypikpak.com/s/VPA6sK5wlJ-3yB8jd8H8_N_to2?pwd=ab12").unwrap();
        assert_eq!(id, "VPA6sK5wlJ-3yB8jd8H8_N_to2");
        assert_eq!(pw, "ab12");
        let (id, pw) = parse_share_input("https://mypikpak.net/s/VPA6xyz/").unwrap();
        assert_eq!(id, "VPA6xyz");
        assert_eq!(pw, "");
        let (id, _) = parse_share_input("VPA6sK5wlJ-3yB8jd8H8_N_to2").unwrap();
        assert_eq!(id, "VPA6sK5wlJ-3yB8jd8H8_N_to2");
        let (id, _) = parse_share_input("分享链接: https://mypikpak.com/s/VPA6sAbc123 提取码 ab12").unwrap();
        assert_eq!(id, "VPA6sAbc123");
    }

    #[test]
    fn parse_share_url_invalid() {
        assert!(parse_share_input("").is_err());
        assert!(parse_share_input("https://example.com/foo").is_err());
        assert!(parse_share_input("a b").is_err());
    }

    #[test]
    fn expiration_days_mapping() {
        assert_eq!(expiration_days(0), -1);
        assert_eq!(expiration_days(7), 7);
        assert_eq!(expiration_days(30), 30);
        assert_eq!(expiration_days(1), 1);
    }

    #[test]
    fn create_body_shape() {
        let ids = vec!["F1".to_string(), "F2".to_string()];
        let b = build_create_body(&ids, 7, "", "probe");
        assert_eq!(b["file_ids"][0], "F1");
        assert_eq!(b["share_to"], "publiclink");
        assert_eq!(b["expiration_days"], 7);
        assert_eq!(b["pass_code"], "");
        assert_eq!(b["title"], "probe");
        let b0 = build_create_body(&ids, 0, "ab12", "");
        assert_eq!(b0["expiration_days"], -1);
        assert_eq!(b0["pass_code"], "ab12");
    }

    #[test]
    fn share_info_from_create_response() {
        let v = serde_json::json!({
            "share_id": "VPA6sK5wlJ-3yB8jd8H8_N_to2",
            "share_url": "https://mypikpak.com/s/VPA6sK5wlJ-3yB8jd8H8_N_to2",
            "pass_code": "", "share_text": "https://mypikpak.com/s/VPA6sK5wlJ-3yB8jd8H8_N_to2"
        });
        let before = session::now_unix();
        let info = share_info_from_create(&v, 7, "probe");
        assert_eq!(info.share_id, "VPA6sK5wlJ-3yB8jd8H8_N_to2");
        assert_eq!(info.url, "https://mypikpak.com/s/VPA6sK5wlJ-3yB8jd8H8_N_to2");
        assert_eq!(info.title, "probe");
        let exp = info.expire_at.unwrap();
        assert!(exp >= before + 7 * 86400 - 5);
        // 永久分享 → None
        let info2 = share_info_from_create(&v, 0, "probe");
        assert!(info2.expire_at.is_none());
        // 缺 share_url 时按 share_id 拼
        let v3 = serde_json::json!({"share_id": "VPA6sXyz", "pass_code": "ab12"});
        let info3 = share_info_from_create(&v3, 0, "");
        assert_eq!(info3.url, "https://mypikpak.com/s/VPA6sXyz");
        assert_eq!(info3.password, "ab12");
    }

    #[test]
    fn share_info_from_list_item_variants() {
        let it = serde_json::json!({
            "share_id": "VPA6sK5wlJ-3yB8jd8H8_N_to2", "share_status": "OK",
            "title": "probe_forever", "pass_code": "", "share_to": "publiclink",
            "expiration_days": "-1", "expiration_at": "-1",
            "share_url": "https://mypikpak.com/s/VPA6sK5wlJ-3yB8jd8H8_N_to2"
        });
        let s = share_info_from_list_item(&it);
        assert_eq!(s.share_id, "VPA6sK5wlJ-3yB8jd8H8_N_to2");
        assert_eq!(s.title, "probe_forever");
        assert!(s.expire_at.is_none());
        let it2 = serde_json::json!({
            "share_id": "S2", "title": "t", "pass_code": "ab12",
            "expiration_at": "2027-01-07T00:56:34.962+08:00"
        });
        let s2 = share_info_from_list_item(&it2);
        assert_eq!(s2.password, "ab12");
        assert_eq!(s2.expire_at, Some(1799254594));
        assert_eq!(s2.url, "https://mypikpak.com/s/S2");
    }

    #[test]
    fn share_detail_ok_maps_files() {
        let v = serde_json::json!({
            "share_status": "OK", "files": [
                {"kind": "drive#folder", "id": "VPA6src", "name": "pikpak_e2e_src_0c37b", "size": "0"},
                {"kind": "drive#file", "id": "F2", "name": "a.txt", "size": "26"}
            ],
            "pass_code_token": "", "next_page_token": ""
        });
        let d = share_detail_from_response("S1", "https://mypikpak.com/s/S1", "", &v).unwrap();
        assert_eq!(d.title, "pikpak_e2e_src_0c37b");
        assert_eq!(d.files.len(), 2);
        assert_eq!(d.files[0].path, "/pikpak_e2e_src_0c37b");
        assert!(d.files[0].is_dir);
        assert_eq!(d.files[1].size, 26);
        assert_eq!(d.url, "https://mypikpak.com/s/S1");
    }

    #[test]
    fn share_detail_expired_is_error() {
        let v = serde_json::json!({"share_status": "EXPIRED", "share_status_text": "分享已过期", "files": []});
        let e = share_detail_from_response("S1", "u", "", &v).unwrap_err();
        assert!(e.to_string().contains("过期"));
        let v2 = serde_json::json!({"share_status": "DELETED", "share_status_text": "分享已删除", "files": []});
        let e2 = share_detail_from_response("S1", "u", "", &v2).unwrap_err();
        assert!(e2.to_string().contains("DELETED"));
    }
}
