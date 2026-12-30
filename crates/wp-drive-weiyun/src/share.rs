//! 腾讯微云分享：创建 / 列表 / 取消。
//!
//! 已真机验证（2026-12）：
//! * 创建 `weiyunShare/WeiyunShareAddV2`（cmd 12100）：
//!   `{note_list, dir_list:[{pdir_key,dir_key}], file_list:[{pdir_key,file_id}], share_type:0, share_name}`；
//!   提取码/有效期放在 `weiyun_share_auth_info`：
//!   `{pass_word, auth_level, expired_time, limit_visit_count}` —— 带提取码必须 `auth_level=1` 且
//!   `pass_word` 为 6 位；只设有效期时 `auth_level=0`、`expired_time` 为 Unix 秒。
//!   注意：仅传顶层 `pass_word` **不会生效**（实测回执 `share_pwd:null` / `pass_word:""`）。
//!   对同一文件再次创建分享会复用同一个 `share_key` 并更新其设置。
//! * 列表 `weiyunShare/WeiyunShareList`（cmd 12008）：`{offset,size,order}` →
//!   `{item:[{share_key, short_url, share_name, share_pwd, create_time, file_count, dir_count,
//!   weiyun_share_auth_info:{auth_level,expired_time,limit_visit_count,pass_word}, ...}], total, done}`。
//! * 取消 `weiyunShare/WeiyunShareDelete`（cmd 12007）：`{share_key_list:[...]}` → `ret_item_list:[{share_key, ret}]`。
//!
//! 未实现：解析他人分享链接 / 转存（网页分享页是独立应用 `share.weiyun.com`，协议不同，
//! 本次未做真机验证，故 `caps.share_info=false`、`caps.share_save=false`，方法返回 `Unsupported`）。

use crate::api::{vint, vstr};
use crate::files;
use crate::WeiyunDrive;
use serde_json::{json, Value};
use wp_core::model::{OpReport, ShareInfo};
use wp_core::{Error, Result};
use wp_drive::ShareOptions;

/// 微云分享提取码校验：6 位字母或数字（真机验证 abc123 有效）。
pub(crate) fn validate_share_password(pw: &str) -> Result<()> {
    let p = pw.trim();
    if p.chars().count() != 6 || !p.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(Error::other("腾讯微云分享提取码必须为 6 位字母或数字"));
    }
    Ok(())
}

/// 构造 `weiyun_share_auth_info`；既无提取码也无有效期时返回 `None`（不传该字段）。
pub(crate) fn build_auth_info(opts: &ShareOptions, now: i64) -> Result<Option<Value>> {
    let pw = opts.password.as_deref().map(str::trim).unwrap_or("");
    let has_pw = !pw.is_empty();
    let has_exp = opts.expire_days > 0;
    if !has_pw && !has_exp {
        return Ok(None);
    }
    if has_pw {
        validate_share_password(pw)?;
    }
    let mut auth = json!({
        "pass_word": if has_pw { pw } else { "" },
        "auth_level": if has_pw { 1 } else { 0 },
        "expired_time": if has_exp { now + opts.expire_days as i64 * 86400 } else { 0 },
        "limit_visit_count": 0,
    });
    if !has_pw {
        auth["pass_word"] = Value::String(String::new());
    }
    Ok(Some(auth))
}

/// 分享标题：优先用户给定标题，否则取第一个条目名。
pub(crate) fn share_name_for(title: &str, names: &[String]) -> String {
    let t = title.trim();
    if !t.is_empty() {
        return t.to_string();
    }
    names
        .first()
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "微云分享".to_string())
}

/// 构造创建分享的请求体。
pub(crate) fn build_add_data(
    file_list: &[Value],
    dir_list: &[Value],
    share_name: &str,
    auth: Option<&Value>,
) -> Value {
    let mut d = json!({
        "note_list": [],
        "dir_list": dir_list,
        "file_list": file_list,
        "share_type": 0,
        "share_name": share_name,
    });
    if let Some(a) = auth {
        d["weiyun_share_auth_info"] = a.clone();
    }
    d
}

/// 从创建回执构造 `ShareInfo`。
pub(crate) fn parse_create_share(resp: &Value, opts: &ShareOptions) -> ShareInfo {
    let url = {
        let s = vstr(resp.get("short_url"));
        if s.is_empty() {
            vstr(resp.get("raw_url"))
        } else {
            s
        }
    };
    let auth = resp.get("weiyun_share_auth_info");
    let password = {
        let p = vstr(resp.get("share_pwd"));
        if !p.is_empty() {
            p
        } else {
            let a = vstr(auth.and_then(|a| a.get("pass_word")));
            if !a.is_empty() {
                a
            } else {
                opts.password.clone().unwrap_or_default()
            }
        }
    };
    let expire_at = auth
        .and_then(|a| a.get("expired_time"))
        .and_then(Value::as_i64)
        .filter(|t| *t > 0);
    ShareInfo {
        share_id: vstr(resp.get("share_key")),
        url,
        password,
        expire_at,
        title: {
            let t = vstr(resp.get("share_name"));
            if t.is_empty() {
                opts.title.clone()
            } else {
                t
            }
        },
    }
}

/// 从列表项构造 `ShareInfo`。
pub(crate) fn parse_share_item(item: &Value) -> Option<ShareInfo> {
    let key = vstr(item.get("share_key"));
    if key.is_empty() {
        return None;
    }
    let url = {
        let s = vstr(item.get("short_url"));
        if s.is_empty() {
            vstr(item.get("raw_url"))
        } else {
            s
        }
    };
    let auth = item.get("weiyun_share_auth_info");
    // 列表里带提取码的分享：`share_pwd` 可能是空串，此时回退 `weiyun_share_auth_info.pass_word`
    // （CLI 冒烟实测：仅通过 auth_info 设了密码时 `share_pwd` 为空，而 auth.pass_word 有值）。
    let mut password = vstr(item.get("share_pwd"));
    if password.is_empty() {
        password = vstr(auth.and_then(|a| a.get("pass_word")));
    }
    let expire_at = auth
        .and_then(|a| a.get("expired_time"))
        .and_then(Value::as_i64)
        .filter(|t| *t > 0);
    Some(ShareInfo {
        share_id: key,
        url,
        password,
        expire_at,
        title: vstr(item.get("share_name")),
    })
}

/// 创建分享。
pub(crate) async fn create_share(
    drive: &WeiyunDrive,
    paths: &[String],
    opts: &ShareOptions,
) -> Result<ShareInfo> {
    if paths.is_empty() {
        return Err(Error::other("没有要分享的条目"));
    }
    let mut file_list: Vec<Value> = Vec::new();
    let mut dir_list: Vec<Value> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for p in paths {
        let (entry, pdir, _) = files::resolve_ctx(drive, p).await?;
        if entry.path == "/" {
            return Err(Error::other("不支持分享根目录 /"));
        }
        names.push(entry.name.clone());
        if entry.is_dir {
            dir_list.push(json!({"pdir_key": pdir, "dir_key": entry.id}));
        } else {
            file_list.push(json!({"pdir_key": pdir, "file_id": entry.id}));
        }
    }
    let auth = build_auth_info(opts, crate::api::now_secs())?;
    let share_name = share_name_for(&opts.title, &names);
    let data = build_add_data(&file_list, &dir_list, &share_name, auth.as_ref());
    let resp = drive
        .api
        .post_cmd(
            "weiyunShare",
            "WeiyunShareAddV2",
            crate::api::CMD_SHARE_ADD,
            data,
        )
        .await?;
    let info = parse_create_share(&resp, opts);
    if info.share_id.is_empty() && info.url.is_empty() {
        return Err(Error::other(format!(
            "微云分享创建成功但未返回 share_key/short_url：{}",
            crate::api::snippet(&resp.to_string())
        )));
    }
    Ok(info)
}

/// 列出账号的分享（自动翻页）。
pub(crate) async fn list_shares(drive: &WeiyunDrive) -> Result<Vec<ShareInfo>> {
    const PAGE: i64 = 50;
    let mut out: Vec<ShareInfo> = Vec::new();
    let mut offset: i64 = 0;
    for _ in 0..10 {
        let data = drive
            .api
            .post_cmd(
                "weiyunShare",
                "WeiyunShareList",
                crate::api::CMD_SHARE_LIST,
                json!({"offset": offset, "size": PAGE, "order": 0}),
            )
            .await?;
        let items = data
            .get("item")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let got = items.len();
        for it in &items {
            if let Some(s) = parse_share_item(it) {
                out.push(s);
            }
        }
        let done = data.get("done").and_then(Value::as_bool).unwrap_or(got < PAGE as usize);
        if done || got < PAGE as usize {
            break;
        }
        offset += got as i64;
        if out.len() > 500 {
            break;
        }
    }
    Ok(out)
}

/// 取消分享（按 share_key 列表）。
pub(crate) async fn cancel_shares(drive: &WeiyunDrive, ids: &[String]) -> Result<OpReport> {
    if ids.is_empty() {
        return Err(Error::other("没有要取消的分享"));
    }
    let mut report = OpReport::default();
    let req_ids: Vec<String> = ids.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if req_ids.is_empty() {
        return Err(Error::other("没有有效的分享 key"));
    }
    let data = drive
        .api
        .post_cmd(
            "weiyunShare",
            "WeiyunShareDelete",
            crate::api::CMD_SHARE_DELETE,
            json!({"share_key_list": req_ids}),
        )
        .await?;
    let rets = data
        .get("ret_item_list")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if rets.is_empty() {
        // 服务端未回执：按全部成功处理（真机返回 ret:null）
        for _ in &req_ids {
            report.success();
        }
        return Ok(report);
    }
    for id in &req_ids {
        match rets.iter().find(|r| vstr(r.get("share_key")) == *id) {
            Some(r) => {
                let ret = vint(r.get("ret"));
                if ret == 0 || r.get("ret").map(|v| v.is_null()).unwrap_or(true) {
                    report.success();
                } else {
                    report.fail(format!(
                        "{id}：{}",
                        vstr(r.get("retmsg")).if_empty(ret.to_string())
                    ));
                }
            }
            // 回执里没出现：保守视为已取消
            None => report.success(),
        }
    }
    Ok(report)
}

/// 分享链接解析（转存前预览）：网页分享页协议不同，未实现。
pub(crate) fn share_info_unsupported() -> Error {
    Error::unsupported(
        "腾讯微云暂未接入他人分享链接解析：分享查看页是独立站点 share.weiyun.com（协议与盘内接口不同），本次未做真机验证；请在浏览器打开分享链接",
    )
}

/// 分享转存：未实现。
pub(crate) fn save_shared_unsupported() -> Error {
    Error::unsupported(
        "腾讯微云暂未接入分享转存：需要 share.weiyun.com 分享页协议（未做真机验证）；可在浏览器打开分享链接后手动保存到微云",
    )
}

trait IfEmpty {
    fn if_empty(self, fallback: impl Into<String>) -> String;
}
impl IfEmpty for String {
    fn if_empty(self, fallback: impl Into<String>) -> String {
        if self.trim().is_empty() {
            fallback.into()
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(password: Option<&str>, expire_days: u32, title: &str) -> ShareOptions {
        ShareOptions {
            expire_days,
            password: password.map(|s| s.to_string()),
            title: title.to_string(),
        }
    }

    #[test]
    fn password_validation() {
        assert!(validate_share_password("abc123").is_ok());
        assert!(validate_share_password("A1B2C3").is_ok());
        assert!(validate_share_password("abc12").is_err());
        assert!(validate_share_password("abc1234").is_err());
        assert!(validate_share_password("abc-12").is_err());
        assert!(validate_share_password("中文密码").is_err());
    }

    #[test]
    fn auth_info_none_when_no_pw_no_expiry() {
        assert!(build_auth_info(&opts(None, 0, "t"), 1000).unwrap().is_none());
        // 空字符串密码等同未设置
        assert!(build_auth_info(&opts(Some("  "), 0, "t"), 1000).unwrap().is_none());
    }

    #[test]
    fn auth_info_password_only() {
        let a = build_auth_info(&opts(Some("abc123"), 0, "t"), 1000).unwrap().unwrap();
        assert_eq!(a["pass_word"], "abc123");
        assert_eq!(a["auth_level"], 1);
        assert_eq!(a["expired_time"], 0);
        assert_eq!(a["limit_visit_count"], 0);
    }

    #[test]
    fn auth_info_expiry_only() {
        let a = build_auth_info(&opts(None, 1, "t"), 1798650000).unwrap().unwrap();
        assert_eq!(a["pass_word"], "");
        assert_eq!(a["auth_level"], 0);
        assert_eq!(a["expired_time"], 1798650000 + 86400);
    }

    #[test]
    fn auth_info_password_and_expiry() {
        let a = build_auth_info(&opts(Some("abc123"), 7, "t"), 1798650000).unwrap().unwrap();
        assert_eq!(a["auth_level"], 1);
        assert_eq!(a["pass_word"], "abc123");
        assert_eq!(a["expired_time"], 1798650000 + 7 * 86400);
    }

    #[test]
    fn auth_info_bad_password_rejected() {
        let e = build_auth_info(&opts(Some("123"), 0, "t"), 0).unwrap_err();
        assert!(format!("{e}").contains("6 位"));
    }

    #[test]
    fn share_name_prefers_title_then_first_name() {
        assert_eq!(share_name_for("标题", &["a".into(), "b".into()]), "标题");
        assert_eq!(share_name_for("  ", &["a.bin".into()]), "a.bin");
        assert_eq!(share_name_for("", &[]), "微云分享");
    }

    #[test]
    fn add_data_without_auth_omits_field() {
        let d = build_add_data(
            &[json!({"pdir_key": "P", "file_id": "F"})],
            &[],
            "s",
            None,
        );
        assert!(d.get("weiyun_share_auth_info").is_none());
        assert_eq!(d["note_list"], json!([]));
        assert_eq!(d["share_type"], 0);
        assert_eq!(d["share_name"], "s");
        assert_eq!(d["file_list"][0]["file_id"], "F");
    }

    #[test]
    fn add_data_with_auth_includes_field() {
        let auth = json!({"pass_word": "abc123", "auth_level": 1, "expired_time": 0, "limit_visit_count": 0});
        let d = build_add_data(&[], &[json!({"pdir_key": "P", "dir_key": "D"})], "s", Some(&auth));
        assert_eq!(d["weiyun_share_auth_info"]["auth_level"], 1);
        assert_eq!(d["weiyun_share_auth_info"]["pass_word"], "abc123");
        assert_eq!(d["dir_list"][0]["dir_key"], "D");
    }

    #[test]
    fn parse_create_share_password_expiry() {
        // 真机回执样例（脱敏）
        let resp = json!({
            "raw_url": "https://share.weiyun.com/fakeKey1",
            "short_url": "https://share.weiyun.com/fakeKey1",
            "share_name": "my share",
            "share_cnt": 0,
            "share_pwd": null,
            "share_key": "fakeKey1",
            "weiyun_share_auth_info": {"auth_level": 1, "expired_time": 1798736913i64, "limit_visit_count": 0, "pass_word": "abc123"},
            "thumb_url": "",
            "icon": "package"
        });
        let info = parse_create_share(&resp, &opts(Some("abc123"), 1, "t"));
        assert_eq!(info.share_id, "fakeKey1");
        assert_eq!(info.url, "https://share.weiyun.com/fakeKey1");
        assert_eq!(info.password, "abc123");
        assert_eq!(info.expire_at, Some(1798736913));
        assert_eq!(info.title, "my share");
    }

    #[test]
    fn parse_create_share_plain() {
        let resp = json!({
            "raw_url": "https://share.weiyun.com/fakeKey2",
            "short_url": "https://share.weiyun.com/fakeKey2",
            "share_name": "plain",
            "share_pwd": null,
            "share_key": "fakeKey2",
            "weiyun_share_auth_info": {"auth_level": 0, "expired_time": 0, "limit_visit_count": 0, "pass_word": ""}
        });
        let info = parse_create_share(&resp, &opts(None, 0, ""));
        assert_eq!(info.share_id, "fakeKey2");
        assert_eq!(info.password, "");
        assert_eq!(info.expire_at, None);
    }

    #[test]
    fn parse_share_item_real_shape() {
        let item = json!({
            "create_time": 1798650515, "share_name": "s", "raw_url": "https://share.weiyun.com/k",
            "short_url": "https://share.weiyun.com/k", "share_key": "k", "share_pwd": "abc123",
            "weiyun_share_auth_info": {"auth_level": 1, "expired_time": 1798736913i64, "limit_visit_count": 0, "pass_word": "abc123"}
        });
        let s = parse_share_item(&item).unwrap();
        assert_eq!(s.share_id, "k");
        assert_eq!(s.url, "https://share.weiyun.com/k");
        assert_eq!(s.password, "abc123");
        assert_eq!(s.expire_at, Some(1798736913));
        assert_eq!(s.title, "s");
        assert!(parse_share_item(&json!({})).is_none());
    }

    #[test]
    fn parse_share_item_password_falls_back_to_auth_info() {
        // 真机列表形态：share_pwd 为空串，但 weiyun_share_auth_info.pass_word 有值
        let item = json!({"share_key": "k2", "short_url": "u", "share_pwd": "",
            "weiyun_share_auth_info": {"auth_level": 1, "expired_time": 1798736913i64, "pass_word": "abc123"}});
        let s = parse_share_item(&item).unwrap();
        assert_eq!(s.password, "abc123");
        assert_eq!(s.expire_at, Some(1798736913));
        // share_pwd 有值时优先 share_pwd
        let item = json!({"share_key": "k3", "short_url": "u", "share_pwd": "zzz999",
            "weiyun_share_auth_info": {"pass_word": "abc123"}});
        assert_eq!(parse_share_item(&item).unwrap().password, "zzz999");
    }

    #[test]
    fn parse_share_item_expired_time_zero_is_none() {
        let item = json!({"share_key": "k", "short_url": "u", "share_pwd": "",
            "weiyun_share_auth_info": {"expired_time": 0}});
        let s = parse_share_item(&item).unwrap();
        assert_eq!(s.expire_at, None);
    }

    #[test]
    fn unsupported_helpers_are_unsupported() {
        assert!(format!("{}", share_info_unsupported()).contains("share.weiyun.com"));
        assert!(format!("{}", save_shared_unsupported()).contains("转存"));
    }
}
