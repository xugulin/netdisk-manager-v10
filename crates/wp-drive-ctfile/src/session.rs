//! 城通网盘登录态解析与持久化。
//!
//! 网页端（`www.ctfile.com/login` → 登录后跳转 `drive.ctfile.com`）的登录态是
//! **Cookie 会话**：
//!
//! ```text
//! ctfile_session=...; ctfile_session_pref=...; ct_uid=...; ua_checkmutilogin=...
//! ```
//!
//! 其中 `ctfile_session`（HttpOnly，64 位 hex）是刷新令牌；网页端再调用
//! `POST https://api.ctfile.com/home/user/auth/refresh-token {"rotate_token":false}`
//! 换取 900 秒有效的 `Authorization: Bearer <token>`，业务接口（`/home/*`）用 Bearer
//! + Cookie 访问。内置浏览器通过 CDP `Network.getAllCookies` 读取 HttpOnly Cookie。
//!
//! 支持以下输入形态：
//!
//! 1. 内置浏览器回传的 Cookie 文本：`ctfile_session=...; ct_uid=...`（可带 `Cookie:` 前缀）；
//! 2. JSON：`{"cookie":"ctfile_session=...","ctfile_session":"...","token":"...",...}`；
//! 3. 单独的 `ctfile_session`（64 位 hex，视为刷新令牌）或 `Bearer <token>`（短期访问令牌）；
//! 4. `ctfile_session` + `ct_uid` 等任意子集，其余字段由适配器登录后补齐。
//!
//! 解析结果统一为 [`Session`]，保存到 `data_dir/session.json`（仅本机、不提交仓库）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// 持久化的城通网盘会话。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// 发给 `api.ctfile.com` 的 Cookie 头（`name=value; ...`）。
    #[serde(default)]
    pub cookie: String,
    /// 刷新令牌（Cookie `ctfile_session` 的值，64 位 hex）。
    #[serde(default)]
    pub refresh_token: String,
    /// 短期访问令牌（`Authorization: Bearer <token>`，约 900 秒）。
    #[serde(default)]
    pub access_token: String,
    /// 访问令牌过期时间（Unix 秒）。
    #[serde(default)]
    pub token_expires_at: i64,
    /// 城通用户 id（纯数字）。
    #[serde(default)]
    pub user_id: String,
    /// 登录账号（邮箱或手机号）。
    #[serde(default)]
    pub user_name: String,
    /// 展示名（脱敏后的账号或用户名）。
    #[serde(default)]
    pub display_name: String,
    /// 默认工作空间 id（网页端 `ctfile_basic_spaces.public`）。
    #[serde(default)]
    pub workspace_id: u64,
    /// 默认工作空间名称。
    #[serde(default)]
    pub workspace_name: String,
    /// 最近一次账号接口返回的已用/总容量（字节）。
    #[serde(default)]
    pub used_space: u64,
    #[serde(default)]
    pub total_space: u64,
    #[serde(default)]
    pub saved_at: String,
}

/// 会话文件路径。
pub fn cred_path(data_dir: &Path) -> PathBuf {
    data_dir.join("session.json")
}

/// 读取已保存的会话；不存在/损坏 → 空会话。
pub fn load(data_dir: &Path) -> Session {
    std::fs::read_to_string(cred_path(data_dir))
        .ok()
        .and_then(|text| serde_json::from_str::<Session>(&text).ok())
        .unwrap_or_default()
}

/// 保存会话（原子写）。
pub fn save(data_dir: &Path, session: &Session) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let path = cred_path(data_dir);
    let text = serde_json::to_string_pretty(session)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text.as_bytes())?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// 删除本地会话文件。
pub fn remove(data_dir: &Path) {
    let _ = std::fs::remove_file(cred_path(data_dir));
}

/// 账号脱敏：邮箱 `ab***@example.com`、手机号 `138****1234`；其它原样。
pub(crate) fn mask_account(s: &str) -> String {
    let t = s.trim();
    if let Some((local, domain)) = t.split_once('@') {
        let n = local.chars().count();
        if n <= 1 {
            return format!("***@{domain}");
        }
        let head: String = local.chars().take(2.min(n)).collect();
        return format!("{head}***@{domain}");
    }
    let chars: Vec<char> = t.chars().collect();
    if chars.len() >= 7 && chars.iter().all(|c| c.is_ascii_digit()) {
        let head: String = chars[..3].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        return format!("{head}****{tail}");
    }
    t.to_string()
}

/// 是否为 64 位十六进制字符串（`ctfile_session` / 访问令牌的形态）。
pub(crate) fn is_hex64(s: &str) -> bool {
    let t = s.trim();
    t.len() == 64 && t.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 解析 Cookie 文本为有序键值对（按出现顺序，保留重复项）。
pub(crate) fn parse_cookie_pairs(text: &str) -> Vec<(String, String)> {
    let mut t = text.trim();
    // 去掉可选的 `Cookie:` 前缀
    if let Some(rest) = t
        .strip_prefix("Cookie:")
        .or_else(|| t.strip_prefix("cookie:"))
        .or_else(|| t.strip_prefix("COOKIE:"))
    {
        t = rest.trim();
    }
    let mut out: Vec<(String, String)> = Vec::new();
    for part in t.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() {
            continue;
        }
        let v = v.trim().trim_matches('"');
        out.push((k.to_string(), v.to_string()));
    }
    out
}

/// 取 Cookie 文本中某个键的值（不存在 → 空串）。
pub(crate) fn cookie_value(cookie: &str, key: &str) -> String {
    parse_cookie_pairs(cookie)
        .into_iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
        .unwrap_or_default()
}

/// 把 Cookie 文本里的某个键设为新值（不存在则追加）。
pub(crate) fn set_cookie_value(cookie: &str, key: &str, value: &str) -> String {
    let mut pairs = parse_cookie_pairs(cookie);
    let mut replaced = false;
    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in pairs.drain(..) {
        if k == key {
            if !replaced {
                out.push((k, value.to_string()));
                replaced = true;
            }
        } else {
            out.push((k, v));
        }
    }
    if !replaced {
        out.push((key.to_string(), value.to_string()));
    }
    out.into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// 归一化 Cookie 文本：去空项、按 `ctfile_session`/`ct_uid` 优先排序后重建。
/// 返回值与 `ctfile_session` 的当前值。
pub(crate) fn normalize_cookie(pairs: &[(String, String)]) -> (String, String) {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for (k, v) in pairs {
        if k.trim().is_empty() || v.is_empty() {
            continue;
        }
        if seen.iter().any(|x| x == k) {
            continue;
        }
        seen.push(k.clone());
        out.push((k.clone(), v.clone()));
    }
    // 稳定排序：关键键优先，其余按名字排序，便于单测与去重。
    let rank = |k: &str| -> u8 {
        match k {
            "ctfile_session" => 0,
            "ctfile_session_pref" => 1,
            "ct_uid" => 2,
            "ua_checkmutilogin" => 3,
            _ => 9,
        }
    };
    out.sort_by(|a, b| rank(&a.0).cmp(&rank(&b.0)).then_with(|| a.0.cmp(&b.0)));
    let session_val = out
        .iter()
        .find(|(k, _)| k == "ctfile_session")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    let cookie = out
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    (cookie, session_val)
}

fn session_from_cookie_text(text: &str) -> Result<Session> {
    let pairs = parse_cookie_pairs(text);
    let (cookie, refresh) = normalize_cookie(&pairs);
    if refresh.is_empty() {
        return Err(Error::auth(
            "城通 Cookie 缺少 ctfile_session（登录态主凭证）。请重新用内置浏览器登录，或在「Cookie」页粘贴完整 Cookie。",
        ));
    }
    let mut s = Session {
        cookie,
        refresh_token: refresh,
        ..Default::default()
    };
    let uid = cookie_value(&s.cookie, "ct_uid");
    if !uid.is_empty() {
        s.user_id = uid;
    }
    Ok(s)
}

fn session_from_json(v: &Value) -> Result<Session> {
    if !v.is_object() {
        return Err(Error::auth("城通登录 JSON 不是对象"));
    }
    let get = |k: &str| -> String {
        match v.get(k) {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        }
    };
    let mut s = Session::default();
    // 1) 完整 Cookie / cookies 字段
    let cookie_text = {
        let a = get("cookie");
        if a.is_empty() {
            get("cookies")
        } else {
            a
        }
    };
    let mut pairs = if cookie_text.is_empty() {
        Vec::new()
    } else {
        parse_cookie_pairs(&cookie_text)
    };
    // 2) 拆开的字段
    for k in [
        "ctfile_session",
        "ctfile_session_pref",
        "ct_uid",
        "ua_checkmutilogin",
    ] {
        let val = get(k);
        if !val.is_empty() {
            pairs.push((k.to_string(), val));
        }
    }
    if !pairs.is_empty() {
        let (cookie, sess) = normalize_cookie(&pairs);
        s.cookie = cookie;
        if !sess.is_empty() {
            s.refresh_token = sess;
        }
    }
    if s.refresh_token.is_empty() {
        let refresh = get("refresh_token");
        if !refresh.is_empty() {
            s.refresh_token = refresh;
        }
    }
    if s.cookie.is_empty() && !s.refresh_token.is_empty() {
        s.cookie = format!("ctfile_session={}", s.refresh_token);
    }
    if s.user_id.is_empty() {
        let uid = cookie_value(&s.cookie, "ct_uid");
        if !uid.is_empty() {
            s.user_id = uid;
        }
    }
    let access = {
        let a = get("access_token");
        let b = get("token");
        if a.is_empty() {
            b
        } else {
            a
        }
    };
    if !access.is_empty() && access != "null" {
        s.access_token = access;
        s.token_expires_at = crate::api::now_ts() + 600;
    }
    let user_id = {
        let a = get("user_id");
        let b = get("userid");
        if a.is_empty() {
            b
        } else {
            a
        }
    };
    if !user_id.is_empty() {
        s.user_id = user_id;
    }
    let ws = {
        let a = get("workspace_id");
        let b = get("space_id");
        if a.is_empty() { b } else { a }
    };
    if let Ok(n) = ws.parse::<u64>() {
        s.workspace_id = n;
    }
    s.user_name = get("user_name");
    s.display_name = get("display_name");
    if s.cookie.is_empty() && s.access_token.is_empty() {
        return Err(Error::auth(
            "城通登录输入无效：需要含 ctfile_session 的 Cookie，或 Bearer 访问令牌",
        ));
    }
    Ok(s)
}

/// 解析用户粘贴的登录输入（Cookie 文本 / JSON / 刷新令牌 / Bearer 令牌）。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let t = text.trim();
    if t.is_empty() {
        return Err(Error::auth(
            "登录输入为空：请粘贴 Cookie（含 ctfile_session）、ctfile_session 或访问令牌",
        ));
    }
    if t.starts_with('{') {
        let v: Value = serde_json::from_str(t)
            .map_err(|e| Error::auth(format!("城通登录 JSON 解析失败：{e}")))?;
        return session_from_json(&v);
    }
    // Bearer 访问令牌
    if let Some(rest) = t
        .strip_prefix("Bearer ")
        .or_else(|| t.strip_prefix("bearer "))
    {
        let tok = rest.trim();
        if tok.is_empty() {
            return Err(Error::auth("城通访问令牌为空"));
        }
        return Ok(Session {
            access_token: tok.to_string(),
            token_expires_at: crate::api::now_ts() + 600,
            ..Default::default()
        });
    }
    // Cookie 文本（含 '='）
    if t.contains('=') {
        return session_from_cookie_text(t);
    }
    // 裸的 64 位 hex → 视为 ctfile_session（刷新令牌；若实际是访问令牌也不妨碍先按刷新试）
    if is_hex64(t) {
        let mut s = session_from_cookie_text(&format!("ctfile_session={t}"))?;
        s.saved_at = String::new();
        return Ok(s);
    }
    Err(Error::auth(
        "无法识别城通登录输入：请粘贴含 ctfile_session 的 Cookie、ctfile_session 或 Bearer 令牌",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_text_parses_and_normalizes() {
        let s = parse_login_input(
            "Cookie: ua_checkmutilogin=abc; ct_uid=fakeuid; ctfile_session=fake_session_123; ctfile_session_pref=42",
        )
        .unwrap();
        assert_eq!(s.refresh_token, "fake_session_123");
        assert_eq!(s.user_id, "fakeuid");
        // 关键键排在前，其它按名排序
        assert!(s.cookie.starts_with("ctfile_session=fake_session_123; ctfile_session_pref=42; ct_uid=fakeuid;"));
        assert!(s.cookie.contains("ua_checkmutilogin=abc"));
        // ctfile_session_pref 不是工作空间 id（真机：pref=4377416，workspace=3885504），
        // 必须由登录后的 /home/workspace/manage/list 决定。
        assert_eq!(s.workspace_id, 0);
    }

    #[test]
    fn cookie_requires_ctfile_session() {
        assert!(parse_login_input("ct_uid=123; ua_checkmutilogin=x").is_err());
        assert!(parse_login_input("").is_err());
        assert!(parse_login_input("hello world").is_err());
    }

    #[test]
    fn quoted_and_empty_values_are_handled() {
        let s = parse_login_input("ctfile_session=\"fake_sess\"; empty=; ct_uid=7").unwrap();
        assert_eq!(s.refresh_token, "fake_sess");
        assert_eq!(s.cookie, "ctfile_session=fake_sess; ct_uid=7");
    }

    #[test]
    fn bare_hex64_is_refresh_token() {
        let hex = "a".repeat(64);
        let s = parse_login_input(&hex).unwrap();
        assert_eq!(s.refresh_token, hex);
        assert_eq!(s.cookie, format!("ctfile_session={hex}"));
    }

    #[test]
    fn bearer_token_is_access_token() {
        let s = parse_login_input("Bearer fake-bearer-token").unwrap();
        assert_eq!(s.access_token, "fake-bearer-token");
        assert!(s.refresh_token.is_empty());
    }

    #[test]
    fn json_input_builds_session() {
        let s = parse_login_input(
            r#"{"cookies":"ctfile_session=fakeS; ct_uid=u1","user_id":"u1","workspace_id":99}"#,
        )
        .unwrap();
        assert_eq!(s.refresh_token, "fakeS");
        assert_eq!(s.user_id, "u1");
        assert_eq!(s.workspace_id, 99);
        assert!(s.cookie.contains("ct_uid=u1"));
    }

    #[test]
    fn json_with_access_token_only() {
        let s = parse_login_input(r#"{"token":"fake-access","user_id":"9"}"#).unwrap();
        assert_eq!(s.access_token, "fake-access");
        assert_eq!(s.user_id, "9");
    }

    #[test]
    fn mask_account_masks_email_and_phone() {
        assert_eq!(mask_account("13800001234"), "138****1234");
        assert_eq!(mask_account("someone@example.com"), "so***@example.com");
        assert_eq!(mask_account("a@b.c"), "***@b.c");
        assert_eq!(mask_account("nick"), "nick");
    }

    #[test]
    fn cookie_value_and_set_value() {
        let c = "ctfile_session=old; ct_uid=7; ua_checkmutilogin=x";
        assert_eq!(cookie_value(c, "ct_uid"), "7");
        assert_eq!(cookie_value(c, "missing"), "");
        let c2 = set_cookie_value(c, "ctfile_session", "new");
        assert!(c2.contains("ctfile_session=new"));
        assert!(!c2.contains("ctfile_session=old"));
        assert!(c2.contains("ct_uid=7"));
        let c3 = set_cookie_value(c, "ct_uid", "8");
        assert_eq!(c3.matches("ct_uid=").count(), 1);
        assert!(c3.contains("ct_uid=8"));
    }

    #[test]
    fn normalize_dedups_first_wins() {
        let pairs = vec![
            ("ct_uid".into(), "a".into()),
            ("ctfile_session".into(), "s1".into()),
            ("ct_uid".into(), "b".into()),
            ("ctfile_session".into(), "s2".into()),
        ];
        let (cookie, sess) = normalize_cookie(&pairs);
        assert_eq!(sess, "s1");
        assert_eq!(cookie.matches("ct_uid=").count(), 1);
        assert!(cookie.contains("ct_uid=a"));
    }

    #[test]
    fn session_roundtrip_disk() {
        let dir = std::env::temp_dir().join(format!("ctfile_sess_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Session {
            cookie: "ctfile_session=fake; ct_uid=1".into(),
            refresh_token: "fake".into(),
            user_id: "1".into(),
            ..Default::default()
        };
        save(&dir, &s).unwrap();
        assert_eq!(load(&dir), s);
        remove(&dir);
        assert_eq!(load(&dir), Session::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
