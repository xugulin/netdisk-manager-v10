//! 阿里云盘分享：创建 / 列表 / 取消 / 解析 / 转存（**当前未接入**，仅保留逆向参考实现）。
//!
//! ⚠ 真机验证（2026-12-31，Bearer + X-Canary 直连、无 `x-signature`）：
//! `POST /adrive/v2/share_link/create` → `403 Forbidden`，`display_message`：
//! 「请升级至最新版本使用此功能」；`POST /adrive/v3/share_link/list` → `403 Forbidden`。
//! 网页端 bundle `enableSignature:true`，除 `ignoreSig` 接口外所有请求都会带
//! `x-signature`（secp256k1 设备会话，`genSignature`/`users/device/create_session`）。
//! 因此 `Drive::create_share/list_shares/cancel_shares/share_info/save_shared` 在
//! `lib.rs` 中返回 `Unsupported`，`caps.share*` 为 `false`。本文件的请求构造来自
//! bundle 逆向（`WY` 调用与参数），**尚未**在带签名的真机环境验证；保留供后续接入。
//!
//! 路由来自 drive 6.8.12 bundle（`WY` 调用）与真机复核：
//!
//! * 创建：`POST /adrive/v2/share_link/create`
//!   `{drive_id, file_id_list, expiration, share_pwd?, ud_message?}`
//!   → `{share_id, share_url, share_name, share_pwd, expiration, full_share_msg, ...}`；
//!   `expiration` 为空串 = 永久（网页端「永久有效」），否则为 ISO8601 到期时间；
//! * 列表：`POST /adrive/v3/share_link/list`（`{limit, order_by:"created_at",
//!   order_direction:"DESC", marker}`）→ `items[]`（`share_id/share_url/share_name/share_pwd/
//!   expiration/created_at/updated_at/status`）；网关侧需要用户身份（见 docs 风险说明）；
//! * 取消：`POST /adrive/v2/share_link/cancel {share_id}`；
//! * 提取码令牌：`POST /v2/share_link/get_share_token {share_id, share_pwd}` →
//!   `{share_token, expire_time}`；分享文件列表/转存请求带 `x-share-token` 头；
//! * 分享信息：`POST /adrive/v3/share_link/get_share_by_anonymous?share_id=...`
//!   （body 与 query 都带 `share_id`，bundle 里 `{params:r}`）；
//! * 分享文件列表：`POST /adrive/v2/file/list_by_share {share_id, parent_file_id:"root",
//!   limit, marker}`（带 `x-share-token`）；文件详情 `/adrive/v2/file/get_by_share`；
//! * 转存：`POST /v2/file/copy {share_id, file_id, to_drive_id, to_parent_file_id,
//!   auto_rename:true}`（带 `x-share-token`）。**同账号不能转存自己的分享**（服务端拒绝）。

#![allow(dead_code)]

use crate::api::{api_url, vstr, API_BASE};
use crate::files::{self, parse_time};
use crate::AlipanDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, RemoteEntry, ShareDetail, ShareInfo};
use wp_core::util::{join_path, norm_path, now_ts};
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

/// 从分享链接里解析 `share_id`。
///
/// 支持：`https://www.alipan.com/s/<id>`、`https://www.aliyundrive.com/s/<id>`、
/// `alipan.com/s/<id>?pwd=xxxx`、`/s/<id>`，以及裸 id。
pub(crate) fn parse_share_id(url: &str) -> Option<String> {
    let t = url.trim();
    if t.is_empty() {
        return None;
    }
    for marker in ["/s/", "/share/", "share_id="] {
        if let Some(pos) = t.find(marker) {
            let rest = &t[pos + marker.len()..];
            let id: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if !id.is_empty() {
                return Some(id);
            }
        }
    }
    // 裸 id（网页端 share_id 形如 11 位左右字母数字）
    if t.len() >= 8
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Some(t.to_string());
    }
    None
}

/// 从分享链接 query 里取提取码（`pwd=` / `code=` / `passwd=`）。
pub(crate) fn extract_password_from_url(url: &str) -> Option<String> {
    for key in ["pwd=", "code=", "passwd=", "password="] {
        if let Some(pos) = url.find(key) {
            let rest = &url[pos + key.len()..];
            let v: String = rest
                .chars()
                .take_while(|c| *c != '&' && *c != '#' && *c != '/')
                .collect();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

/// 生成分享链接（服务端未返回 `share_url` 时按公开形态拼）。
pub(crate) fn share_url_of(share_id: &str, url: Option<&str>) -> String {
    if let Some(u) = url.map(str::trim).filter(|u| !u.is_empty()) {
        return u.to_string();
    }
    format!("https://www.alipan.com/s/{share_id}")
}

/// 解析到期时间（ISO8601 / 毫秒/秒时间戳 / 空 = 永久）。
pub(crate) fn parse_expire(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => {
            let x = n.as_i64()?;
            if x <= 0 {
                None
            } else {
                Some(if x > 100_000_000_000 { x / 1000 } else { x })
            }
        }
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            if let Ok(x) = t.parse::<i64>() {
                if x <= 0 {
                    return None;
                }
                return Some(if x > 100_000_000_000 { x / 1000 } else { x });
            }
            parse_time(t)
        }
        _ => None,
    }
}

fn pick_str<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return s;
            }
        }
    }
    ""
}

/// 分享列表项 → 统一 `ShareInfo`。
pub(crate) fn share_info_from_item(item: &Value) -> ShareInfo {
    let share_id = pick_str(item, &["share_id", "shareId"]).to_string();
    let url = share_url_of(&share_id, Some(pick_str(item, &["share_url", "shareUrl"])));
    let password = pick_str(item, &["share_pwd", "sharePwd", "password"]).to_string();
    let title = pick_str(item, &["share_name", "shareName", "title", "name"]).to_string();
    let expire_at = parse_expire(item.get("expiration").or_else(|| item.get("expire_at")));
    ShareInfo {
        share_id,
        url,
        password,
        expire_at,
        title,
    }
}

/// 解析分享文件列表项 → 条目（路径由调用方拼）。
fn share_entry_from_item(item: &Value, parent: &str) -> RemoteEntry {
    let mut e = files::entry_from_item(item, parent);
    // 分享文件项字段与普通列表一致（file_id/name/type/size/...）。
    if e.name.is_empty() {
        e.name = vstr(item.get("name"));
    }
    e
}

/// 创建分享。
pub(crate) async fn create_share(
    drive: &AlipanDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    if paths.is_empty() {
        return Err(Error::other("阿里云盘：请选择要分享的文件/目录"));
    }
    drive.ensure_identity().await?;
    let drive_id = drive.api.snapshot().drive_id;
    let mut file_ids = Vec::with_capacity(paths.len());
    for p in paths {
        let e = files::resolve(drive, p).await?;
        if e.id.is_empty() || e.id == files::ROOT_ID {
            return Err(Error::other("不能分享根目录"));
        }
        file_ids.push(e.id);
    }
    // 有效期：0 天 = 永久（空串）；>0 天 = ISO8601 到期时间。
    let expiration = if opts.expire_days == 0 {
        String::new()
    } else {
        let ts = now_ts() + opts.expire_days as i64 * 86400;
        chrono::DateTime::from_timestamp(ts, 0)
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S.000Z").to_string())
            .unwrap_or_default()
    };
    let mut body = json!({
        "drive_id": drive_id,
        "file_id_list": file_ids,
        "expiration": expiration,
    });
    if let Some(pw) = opts.password.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        body["share_pwd"] = json!(pw);
    }
    let data = drive
        .api
        .post(&format!("{API_BASE}/adrive/v2/share_link/create"), &body)
        .await?;
    let share_id = pick_str(&data, &["share_id", "shareId"]).to_string();
    if share_id.is_empty() {
        return Err(Error::other(format!(
            "阿里云盘创建分享未返回 share_id：{}",
            crate::api::snippet(&data.to_string())
        )));
    }
    let mut info = share_info_from_item(&data);
    info.share_id = share_id;
    if info.title.is_empty() {
        info.title = opts.title.clone();
    }
    if info.title.is_empty() {
        info.title = paths
            .first()
            .map(|p| wp_core::util::base_name(p))
            .unwrap_or_default();
    }
    Ok(info)
}

/// 分享列表（分页）。
pub(crate) async fn list_shares(drive: &AlipanDrive) -> Result<Vec<ShareInfo>> {
    drive.ensure_identity().await?;
    let mut out = Vec::new();
    let mut marker: Option<String> = None;
    for _page in 0..20 {
        let mut body = json!({
            "limit": 100,
            "order_by": "created_at",
            "order_direction": "DESC",
        });
        if let Some(m) = &marker {
            body["marker"] = json!(m);
        }
        let data = drive
            .api
            .post(&format!("{API_BASE}/adrive/v3/share_link/list"), &body)
            .await?;
        // 兼容 items / share_list / list 三种包装。
        let items = data
            .get("items")
            .or_else(|| data.get("share_list"))
            .or_else(|| data.get("list"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let e = share_info_from_item(it);
            if !e.share_id.is_empty() {
                out.push(e);
            }
        }
        let next = vstr(data.get("next_marker"));
        if next.is_empty() || empty {
            break;
        }
        marker = Some(next);
    }
    Ok(out)
}

/// 取消分享（逐条）。
pub(crate) async fn cancel_shares(drive: &AlipanDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Ok(OpReport::default());
    }
    drive.ensure_identity().await?;
    let mut report = OpReport::default();
    for id in ids {
        let id = id.trim();
        if id.is_empty() {
            report.fail("空 share_id");
            continue;
        }
        let body = json!({"share_id": id});
        match drive
            .api
            .post(&format!("{API_BASE}/adrive/v2/share_link/cancel"), &body)
            .await
        {
            Ok(_) => report.success(),
            Err(e) => report.fail(format!("{id}：{e}")),
        }
    }
    Ok(report)
}

/// 取分享令牌（`x-share-token`）；返回 `(share_token, 过期时间)`。
async fn get_share_token(
    drive: &AlipanDrive,
    share_id: &str,
    password: &str,
) -> Result<(String, Option<i64>)> {
    let mut body = json!({"share_id": share_id});
    if !password.trim().is_empty() {
        body["share_pwd"] = json!(password.trim());
    }
    let data = drive
        .api
        .post_headers(
            &format!("{API_BASE}/v2/share_link/get_share_token"),
            &body,
            &[],
        )
        .await?;
    let token = pick_str(&data, &["share_token", "shareToken"]).to_string();
    if token.is_empty() {
        return Err(Error::other(format!(
            "阿里云盘未返回分享令牌（share_id={share_id}）：{}",
            crate::api::snippet(&data.to_string())
        )));
    }
    let expire = parse_time(pick_str(&data, &["expire_time", "expireTime", "expiration"]));
    Ok((token, expire))
}

/// 分享匿名信息（标题/创建者/到期等）。
async fn share_anonymous_info(drive: &AlipanDrive, share_id: &str) -> Result<Value> {
    let url = format!(
        "{API_BASE}/adrive/v3/share_link/get_share_by_anonymous?share_id={}",
        percent_encoding::utf8_percent_encode(share_id, percent_encoding::NON_ALPHANUMERIC)
    );
    drive.api.post_anonymous(&url, &json!({"share_id": share_id})).await
}

/// 分享内某目录的子项（`x-share-token`）。
async fn list_share_children(
    drive: &AlipanDrive,
    share_id: &str,
    token: &str,
    parent_id: &str,
    parent_path: &str,
) -> Result<Vec<RemoteEntry>> {
    let mut out = Vec::new();
    let mut marker: Option<String> = None;
    for _page in 0..50 {
        let mut body = json!({
            "share_id": share_id,
            "parent_file_id": parent_id,
            "limit": 100,
            "order_by": "name",
            "order_direction": "ASC",
            "all": false,
        });
        if let Some(m) = &marker {
            body["marker"] = json!(m);
        }
        let data = drive
            .api
            .post_headers(
                &format!("{API_BASE}/adrive/v2/file/list_by_share"),
                &body,
                &[("x-share-token", token)],
            )
            .await?;
        let items = data
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let empty = items.is_empty();
        for it in &items {
            let e = share_entry_from_item(it, parent_path);
            if !e.name.is_empty() {
                out.push(e);
            }
        }
        let next = vstr(data.get("next_marker"));
        if next.is_empty() || empty {
            break;
        }
        marker = Some(next);
    }
    Ok(out)
}

/// 解析/校验分享链接（转存前预览）。
pub(crate) async fn share_info(
    drive: &AlipanDrive,
    url: &str,
    password: &str,
) -> Result<ShareDetail> {
    let share_id = parse_share_id(url)
        .ok_or_else(|| Error::other(format!("阿里云盘：无法从链接解析 share_id：{url}")))?;
    let pw = if !password.trim().is_empty() {
        password.trim().to_string()
    } else {
        extract_password_from_url(url).unwrap_or_default()
    };
    let (token, _) = get_share_token(drive, &share_id, &pw).await?;
    let info = share_anonymous_info(drive, &share_id).await.unwrap_or(Value::Null);
    let files = list_share_children(drive, &share_id, &token, "root", "/").await?;
    let title = {
        let t = pick_str(&info, &["share_name", "shareName", "title", "name"]).to_string();
        if t.is_empty() {
            files
                .first()
                .map(|f| f.name.clone())
                .unwrap_or_else(|| share_id.clone())
        } else {
            t
        }
    };
    let expire_at = parse_expire(info.get("expiration"));
    let mut note = String::new();
    let creator = pick_str(&info, &["creator_name", "creatorName", "creator_id", "creatorId"]);
    if !creator.is_empty() {
        note.push_str(&format!("分享者：{creator}；"));
    }
    if let Some(d) = expire_at {
        note.push_str(&format!("到期时间戳：{d}；"));
    }
    Ok(ShareDetail {
        title,
        url: url.trim().to_string(),
        password: pw,
        files,
        expire_at,
        note,
    })
}

/// 转存分享到自己的网盘目录（逐文件 `POST /v2/file/copy` + `x-share-token`）。
///
/// 注意：同账号无法转存自己的分享（服务端会拒绝，错误信息原样透出）。
pub(crate) async fn save_shared(
    drive: &AlipanDrive,
    url: &str,
    password: &str,
    dest_dir: &str,
) -> Result<OpReport> {
    let share_id = parse_share_id(url)
        .ok_or_else(|| Error::other(format!("阿里云盘：无法从链接解析 share_id：{url}")))?;
    let pw = if !password.trim().is_empty() {
        password.trim().to_string()
    } else {
        extract_password_from_url(url).unwrap_or_default()
    };
    drive.ensure_identity().await?;
    let drive_id = drive.api.snapshot().drive_id;
    let dir_path = norm_path(dest_dir);
    let dir_id = files::resolve_dir_id(drive, &dir_path).await?;
    let (token, _) = get_share_token(drive, &share_id, &pw).await?;
    let files = list_share_children(drive, &share_id, &token, "root", "/").await?;
    if files.is_empty() {
        return Err(Error::other("阿里云盘：分享内容为空或无法列出"));
    }
    let mut report = OpReport::default();
    for f in &files {
        if f.id.is_empty() {
            report.fail(format!("{}：缺少 file_id", f.name));
            continue;
        }
        let body = json!({
            "share_id": share_id,
            "file_id": f.id,
            "to_drive_id": drive_id,
            "to_parent_file_id": dir_id,
            "auto_rename": true,
        });
        match drive
            .api
            .post_headers(
                &format!("{API_BASE}/v2/file/copy"),
                &body,
                &[("x-share-token", token.as_str())],
            )
            .await
        {
            Ok(_) => report.success(),
            Err(e) => report.fail(format!("{}：{e}", f.name)),
        }
    }
    drive.clear_cache();
    Ok(report)
}

// 供其他模块/测试使用的 URL 拼接（避免 dead_code 警告）。
#[allow(dead_code)]
pub(crate) fn absolute(path: &str) -> String {
    api_url(path)
}

#[allow(dead_code)]
fn _unused_join(dir: &str, name: &str) -> String {
    join_path(dir, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_share_ids() {
        assert_eq!(parse_share_id("https://www.alipan.com/s/AbC123xyz").as_deref(), Some("AbC123xyz"));
        assert_eq!(parse_share_id("https://www.aliyundrive.com/s/XyZ-9_8").as_deref(), Some("XyZ-9_8"));
        assert_eq!(parse_share_id("alipan.com/s/abc12345?pwd=1234").as_deref(), Some("abc12345"));
        assert_eq!(parse_share_id("https://www.alipan.com/share/abc123").as_deref(), Some("abc123"));
        assert_eq!(parse_share_id("abcdefgh").as_deref(), Some("abcdefgh"));
        assert_eq!(parse_share_id(""), None);
        assert_eq!(parse_share_id("not a link"), None);
        assert_eq!(parse_share_id("https://example.com/x"), None);
    }

    #[test]
    fn extract_pwd_from_url() {
        assert_eq!(extract_password_from_url("https://www.alipan.com/s/abc?pwd=1234").as_deref(), Some("1234"));
        assert_eq!(extract_password_from_url("https://www.alipan.com/s/abc?code=abcd&x=1").as_deref(), Some("abcd"));
        assert_eq!(extract_password_from_url("https://www.alipan.com/s/abc"), None);
    }

    #[test]
    fn share_url_fallback_and_expire() {
        assert_eq!(share_url_of("sid", None), "https://www.alipan.com/s/sid");
        assert_eq!(share_url_of("sid", Some("https://x/y")), "https://x/y");
        assert_eq!(share_url_of("sid", Some("  ")), "https://www.alipan.com/s/sid");
        assert_eq!(parse_expire(Some(&json!(""))), None);
        assert_eq!(parse_expire(Some(&json!(0))), None);
        assert_eq!(parse_expire(Some(&json!(1798624800u64))), Some(1798624800));
        assert_eq!(parse_expire(Some(&json!(1798624800000u64))), Some(1798624800));
        assert_eq!(parse_expire(Some(&json!("2026-12-30T10:00:00Z"))), Some(1798624800));
        assert_eq!(parse_expire(None), None);
    }

    #[test]
    fn share_info_from_item_shapes() {
        let it = json!({"share_id":"S1","share_url":"https://www.alipan.com/s/S1","share_name":"我的分享","share_pwd":"1234","expiration":"2027-01-01T00:00:00Z"});
        let s = share_info_from_item(&it);
        assert_eq!(s.share_id, "S1");
        assert_eq!(s.url, "https://www.alipan.com/s/S1");
        assert_eq!(s.password, "1234");
        assert_eq!(s.title, "我的分享");
        assert_eq!(s.expire_at, Some(1798761600));
        // 缺 share_url 时按约定拼；永久分享 expiration 空
        let it = json!({"share_id":"S2","share_name":"t2","expiration":""});
        let s = share_info_from_item(&it);
        assert_eq!(s.url, "https://www.alipan.com/s/S2");
        assert_eq!(s.expire_at, None);
        assert_eq!(s.password, "");
    }

    #[test]
    fn share_entry_from_item_keeps_fields() {
        let it = json!({"file_id":"F1","name":"a.txt","type":"file","size":9,"parent_file_id":"root"});
        let e = share_entry_from_item(&it, "/");
        assert_eq!(e.id, "F1");
        assert_eq!(e.path, "/a.txt");
        assert_eq!(e.size, 9);
        assert!(!e.is_dir);
    }

    #[test]
    fn absolute_uses_api_base() {
        assert_eq!(absolute("/v2/file/copy"), format!("{API_BASE}/v2/file/copy"));
    }
}
