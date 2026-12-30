//! 123云盘登录态解析与持久化。
//!
//! 网页端（yun.123pan.cn）登录后，业务接口唯一必需凭证是 **localStorage**
//! 里的 `authorToken`（Bearer JWT，约 560 字符）；请求头另外带 `LoginUuid`
//! （localStorage 里 64 位 hex）。两者都**不是 Cookie**，所以内置浏览器登录后
//! 由 `poll_pan123_credentials` 从 `localStorage` 采集并回传 JSON：
//!
//! ```json
//! {"authorToken":"eyJhbGciOi...","LoginUuid":"0123...","cookies":"...","username":"...","nickName":"..."}
//! ```
//!
//! 手动输入支持以下形态：
//!
//! 1. 上述浏览器回传 JSON（或含 `localStorage` 子对象的 dump）；
//! 2. Cookie 文本：`authorToken=...; sso-token=...; LoginUuid=...`（可带 `Cookie:` 前缀）；
//! 3. 单独的 `authorToken`（JWT，可带 `Bearer ` 前缀）；
//! 4. `token` 与 `LoginUuid` 以空白/换行分隔的两行文本。
//!
//! 解析结果统一为 [`Session`]，保存到 `data_dir/session.json`（仅本机、不提交仓库）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// 持久化的 123云盘会话。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// `authorToken`（Bearer JWT，请求头 `Authorization: Bearer <token>`）。
    #[serde(default)]
    pub author_token: String,
    /// `LoginUuid`（请求头 `LoginUuid`）。
    #[serde(default)]
    pub login_uuid: String,
    /// 登录账号（手机号/邮箱，来自 `user/info` 的 `Passport`/`Mail`）。
    #[serde(default)]
    pub account: String,
    /// 展示名（`Nickname`；为空时用打码账号）。
    #[serde(default)]
    pub display_name: String,
    /// 用户 ID（`UID`）。
    #[serde(default)]
    pub user_id: String,
    /// 最近一次账号接口返回的已用/总容量（**字节**）。
    #[serde(default)]
    pub used_space: u64,
    #[serde(default)]
    pub total_space: u64,
    #[serde(default)]
    pub saved_at: String,
}

impl Session {
    /// 是否有可用凭证（只要求 token；LoginUuid 缺失时部分接口可能被拒）。
    pub fn valid(&self) -> bool {
        !self.author_token.trim().is_empty()
    }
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

/// 账号打码：`13800001234` → `138****1234`；非纯数字/过短原样返回。
pub(crate) fn mask_phone(s: &str) -> String {
    let chars: Vec<char> = s.trim().chars().collect();
    if chars.len() >= 7 && chars.iter().all(|c| c.is_ascii_digit()) {
        let head: String = chars[..3].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}****{tail}")
    } else {
        s.trim().to_string()
    }
}

/// 去掉首尾引号与空白。
fn unquote(v: &str) -> String {
    v.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_string()
}

/// 去掉 `Bearer ` 前缀。
fn strip_bearer(v: &str) -> String {
    let t = v.trim();
    if t.len() > 7 && t[..7].eq_ignore_ascii_case("bearer ") {
        t[7..].trim().to_string()
    } else {
        t.to_string()
    }
}

/// 看起来像 JWT / 令牌（无空白、长度足够）。
fn looks_like_token(v: &str) -> bool {
    let t = v.trim();
    t.len() >= 20 && !t.chars().any(|c| c.is_whitespace() || c == ';' || c == '=')
}

fn pick_token(obj: &serde_json::Map<String, Value>) -> String {
    for k in [
        "authorToken",
        "author_token",
        "author-token",
        "accessToken",
        "access_token",
        "sso-token",
        "ssoToken",
        "token",
    ] {
        if let Some(v) = obj.get(k) {
            let s = unquote(&vstr_json(v));
            let s = strip_bearer(&s);
            if !s.is_empty() && s != "null" {
                return s;
            }
        }
    }
    // 嵌套：localStorage / storage / localStorageDump
    for k in ["localStorage", "storage", "localStorageDump", "local_storage"] {
        if let Some(Value::Object(inner)) = obj.get(k) {
            let t = pick_token(inner);
            if !t.is_empty() {
                return t;
            }
        }
    }
    String::new()
}

fn pick_uuid(obj: &serde_json::Map<String, Value>) -> String {
    for k in ["LoginUuid", "loginUuid", "login_uuid", "login-uuid"] {
        if let Some(v) = obj.get(k) {
            let s = unquote(&vstr_json(v));
            if !s.is_empty() && s != "null" {
                return s;
            }
        }
    }
    for k in ["localStorage", "storage", "localStorageDump", "local_storage"] {
        if let Some(Value::Object(inner)) = obj.get(k) {
            let u = pick_uuid(inner);
            if !u.is_empty() {
                return u;
            }
        }
    }
    String::new()
}

fn vstr_json(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

/// 解析 Cookie 文本（`a=b; c=d`），返回 (token, uuid, 其它 cookie 名列表)。
fn parse_cookie_text(text: &str) -> (String, String) {
    let mut token = String::new();
    let mut uuid = String::new();
    let t = text.trim();
    let t = t.strip_prefix("Cookie:").unwrap_or(t);
    let t = t.strip_prefix("cookie:").unwrap_or(t);
    for part in t.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = unquote(v);
        let lower = k.to_ascii_lowercase();
        if token.is_empty()
            && matches!(
                lower.as_str(),
                "authortoken" | "author-token" | "author_token" | "sso-token" | "sso_token"
            )
        {
            token = strip_bearer(&v);
        } else if uuid.is_empty() && matches!(lower.as_str(), "loginuuid" | "login_uuid" | "login-uuid") {
            uuid = v;
        }
    }
    (token, uuid)
}

/// 从任意登录输入解析会话。`Err` 表示没有任何可用 token。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err(Error::auth("123云盘：登录输入为空"));
    }
    let mut s = Session::default();

    // 1) JSON（浏览器回传 / localStorage dump）
    if raw.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            if let Some(obj) = v.as_object() {
                s.author_token = pick_token(obj);
                s.login_uuid = pick_uuid(obj);
                // cookies 字段兜底
                for k in ["cookies", "cookie", "cookieText"] {
                    if let Some(Value::String(c)) = obj.get(k) {
                        let (t, u) = parse_cookie_text(c);
                        if s.author_token.is_empty() {
                            s.author_token = t;
                        }
                        if s.login_uuid.is_empty() {
                            s.login_uuid = u;
                        }
                    }
                }
                for k in ["account", "phone", "userName", "username", "passport"] {
                    if let Some(Value::String(a)) = obj.get(k) {
                        if !a.trim().is_empty() {
                            s.account = a.trim().to_string();
                            break;
                        }
                    }
                }
                for k in ["displayName", "display_name", "nickName", "nickname"] {
                    if let Some(Value::String(a)) = obj.get(k) {
                        if !a.trim().is_empty() {
                            s.display_name = unquote(a);
                            break;
                        }
                    }
                }
            }
        }
    }

    // 2) Cookie 文本
    if s.author_token.is_empty() && raw.contains('=') {
        let (t, u) = parse_cookie_text(raw);
        if !t.is_empty() {
            s.author_token = t;
            if s.login_uuid.is_empty() {
                s.login_uuid = u;
            }
        }
    }

    // 3) 纯令牌（可带 Bearer）/ 两行 token+uuid
    if s.author_token.is_empty() {
        let lines: Vec<&str> = raw.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if lines.len() == 1 {
            let t = strip_bearer(lines[0]);
            if looks_like_token(&t) {
                s.author_token = t;
            }
        } else if lines.len() == 2 {
            let t = strip_bearer(lines[0]);
            if looks_like_token(&t) && !lines[1].contains(' ') {
                s.author_token = t;
                s.login_uuid = unquote(lines[1]);
            }
        }
    }

    if s.author_token.is_empty() {
        return Err(Error::auth(
            "123云盘：未识别到 authorToken（请粘贴内置浏览器登录结果、`authorToken=...` Cookie 文本或 JWT 令牌）",
        ));
    }
    Ok(s)
}

/// 令牌 + 可选 LoginUuid 直接构造会话（`login_token` 用）。
pub fn parse_token_and_uuid(token: &str, extra: &str) -> Result<Session> {
    let t = strip_bearer(token);
    if !looks_like_token(&t) {
        return Err(Error::auth("123云盘：令牌格式不正确"));
    }
    let mut s = Session {
        author_token: t,
        ..Default::default()
    };
    let e = extra.trim();
    if !e.is_empty() {
        if e.starts_with('{') {
            if let Ok(v) = serde_json::from_str::<Value>(e) {
                if let Some(obj) = v.as_object() {
                    s.login_uuid = pick_uuid(obj);
                    if s.login_uuid.is_empty() {
                        s.login_uuid = unquote(&vstr_json(obj.get("LoginUuid").unwrap_or(&Value::Null)));
                    }
                    // 允许额外字段里带 token（忽略）
                }
            }
        } else if !e.contains(' ') && !e.contains('=') && !e.contains(';') {
            s.login_uuid = unquote(e);
        } else {
            let (_, u) = parse_cookie_text(e);
            s.login_uuid = u;
        }
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_browser_json() {
        let text = r#"{"authorToken":"Bearer eyJhbGciOiJIUzI1NiJ9.aaaa.bbbb","LoginUuid":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","cookies":"sso-token=eyJhbGciOiJIUzI1NiJ9.cccc.dddd; LoginUuid=zzz","username":"002ed2db","nickName":"\"13800001234\""}"#;
        let s = parse_login_input(text).unwrap();
        assert_eq!(s.author_token, "eyJhbGciOiJIUzI1NiJ9.aaaa.bbbb");
        assert_eq!(s.login_uuid, "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
        assert_eq!(s.display_name, "13800001234");
    }

    #[test]
    fn parse_cookie_text_with_prefix() {
        let text = "Cookie: authorToken=eyJhbGciOiJIUzI1NiJ9.xxx.yyy; sso-token=ignored; LoginUuid=uuid-123; _pk_id=1";
        let s = parse_login_input(text).unwrap();
        assert_eq!(s.author_token, "eyJhbGciOiJIUzI1NiJ9.xxx.yyy");
        assert_eq!(s.login_uuid, "uuid-123");
    }

    #[test]
    fn parse_cookie_falls_back_to_sso_token() {
        let text = "sso-token=eyJhbGciOiJIUzI1NiJ9.sso.tok; remember=yes";
        let s = parse_login_input(text).unwrap();
        assert_eq!(s.author_token, "eyJhbGciOiJIUzI1NiJ9.sso.tok");
        assert!(s.login_uuid.is_empty());
    }

    #[test]
    fn parse_bare_jwt_and_bearer() {
        let tok = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpYXQiOjF9.c2ln";
        let s = parse_login_input(tok).unwrap();
        assert_eq!(s.author_token, tok);
        let s = parse_login_input(&format!("Bearer {tok}")).unwrap();
        assert_eq!(s.author_token, tok);
    }

    #[test]
    fn parse_two_lines_token_uuid() {
        let tok = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpYXQiOjF9.c2ln";
        let s = parse_login_input(&format!("{tok}\n  abcdef0123456789  ")).unwrap();
        assert_eq!(s.author_token, tok);
        assert_eq!(s.login_uuid, "abcdef0123456789");
    }

    #[test]
    fn parse_nested_localstorage_dump() {
        let text = r#"{"localStorage":{"authorToken":"eyJhbGciOiJIUzI1NiJ9.aa.bb","LoginUuid":"uuid-9"},"cookies":"a=b"}"#;
        let s = parse_login_input(text).unwrap();
        assert_eq!(s.author_token, "eyJhbGciOiJIUzI1NiJ9.aa.bb");
        assert_eq!(s.login_uuid, "uuid-9");
    }

    #[test]
    fn parse_token_and_uuid_helper() {
        let tok = "eyJhbGciOiJIUzI1NiJ9.aa.bb";
        let s = parse_token_and_uuid(tok, "uuid-1").unwrap();
        assert_eq!(s.login_uuid, "uuid-1");
        let s = parse_token_and_uuid(&format!("Bearer {tok}"), r#"{"LoginUuid":"u2"}"#).unwrap();
        assert_eq!(s.author_token, tok);
        assert_eq!(s.login_uuid, "u2");
        assert!(parse_token_and_uuid("bad token", "").is_err());
    }

    #[test]
    fn reject_garbage_and_empty() {
        assert!(parse_login_input("").is_err());
        assert!(parse_login_input("   ").is_err());
        assert!(parse_login_input("hello world").is_err());
        assert!(parse_login_input("not-a-token").is_err());
        assert!(parse_login_input("{\"foo\":\"bar\"}").is_err());
    }

    #[test]
    fn mask_phone_formats() {
        assert_eq!(mask_phone("13800001234"), "138****1234");
        assert_eq!(mask_phone(" 13800001234 "), "138****1234");
        assert_eq!(mask_phone("user@example.com"), "user@example.com");
        assert_eq!(mask_phone("12345"), "12345");
    }

    #[test]
    fn session_valid_and_persist_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "pan123_test_{}_{}",
            std::process::id(),
            now_nanos()
        ));
        let mut s = Session {
            author_token: "fake-token".into(),
            login_uuid: "fake-uuid".into(),
            account: "13800001234".into(),
            display_name: "138****1234".into(),
            user_id: "10001".into(),
            used_space: 1,
            total_space: 2,
            saved_at: "2026-01-01".into(),
        };
        assert!(s.valid());
        save(&dir, &s).unwrap();
        assert_eq!(load(&dir), s);
        s.used_space = 9;
        save(&dir, &s).unwrap();
        assert_eq!(load(&dir).used_space, 9);
        remove(&dir);
        assert_eq!(load(&dir), Session::default());
        assert!(!Session::default().valid());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn now_nanos() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    }
}
