//! 小飞机网盘登录态解析与持久化。
//!
//! 网页端（www.feijipan.com）登录后，业务接口只认一个凭证：`appToken`，保存在
//! **localStorage** 的 `disk-pc-vuex` 键里（`common.appToken`），**不是 Cookie**；
//! 所有请求把它作为 query 参数 `appToken` 携带（见 [`crate::api`]）。
//! 内置浏览器登录完成后，GUI 通过 CDP 读取 localStorage 并回传 JSON；也支持手工粘贴：
//!
//! 1. 内置浏览器回传 JSON：`{"appToken": "...", "uuid": "...", "cookies": "...", ...}`；
//! 2. 整段 `disk-pc-vuex` localStorage JSON：`{"common":{"appToken":"..."}, ...}`；
//! 3. Cookie / 参数文本：`appToken=...; ...`（可带 `Cookie:` 前缀）；
//! 4. 裸 `appToken`（单独一行粘贴）。
//!
//! 解析结果统一为 [`Session`]，保存到 `data_dir/session.json`（仅本机、不提交仓库）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// 持久化的小飞机网盘会话。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// 业务凭证 `appToken`（localStorage `disk-pc-vuex.common.appToken`）。
    #[serde(default)]
    pub app_token: String,
    /// 设备 UUID（`common.uuid`；公共 query `uuid` / `devCode`，不存在时自动生成并复用）。
    #[serde(default)]
    pub uuid: String,
    /// 用户 id（`accountInfo.userId` / `userInfo.userId`）。
    #[serde(default)]
    pub user_id: String,
    /// 登录账号（手机号，`accountInfo.account`；仅本机保存，用于显示与上传路径）。
    #[serde(default)]
    pub account: String,
    /// 展示名（`userInfo.userName`，缺省时用打码手机号/账号）。
    #[serde(default)]
    pub display_name: String,
    /// 昵称（`userInfo.nickname` / `userInfo.name`）。
    #[serde(default)]
    pub user_name: String,
    /// 最近一次账号接口返回的已用/总容量（**字节**）。
    #[serde(default)]
    pub used_space: u64,
    #[serde(default)]
    pub total_space: u64,
    #[serde(default)]
    pub saved_at: String,
}

impl Session {
    /// 是否已具备最小登录态（有 appToken 且安全字符）。
    pub fn valid(&self) -> bool {
        let t = self.app_token.trim();
        t.len() >= 8 && !t.chars().any(|c| c.is_whitespace() || c.is_control())
    }
}

/// 会话文件路径。
pub fn cred_path(data_dir: &Path) -> PathBuf {
    data_dir.join("session.json")
}

/// 读取已保存的会话；不存在/损坏 → 空会话。
pub fn load(data_dir: &Path) -> Session {
    let p = cred_path(data_dir);
    match std::fs::read_to_string(&p) {
        Ok(t) => serde_json::from_str::<Session>(&t).unwrap_or_default(),
        Err(_) => Session::default(),
    }
}

/// 保存会话（自动补 uuid）。
pub fn save(data_dir: &Path, s: &Session) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let mut s = s.clone();
    if s.uuid.trim().is_empty() {
        s.uuid = new_uuid();
    }
    let text = serde_json::to_string_pretty(&s)?;
    let p = cred_path(data_dir);
    // 先写临时文件再改名，避免半截文件。
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, text.as_bytes())?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}

/// 删除会话文件。
pub fn remove(data_dir: &Path) {
    let _ = std::fs::remove_file(cred_path(data_dir));
}

/// 生成 UUID v4（不引入 `uuid` crate，格式与网页端 `util.uuid()` 一致）。
pub fn new_uuid() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let mut b = [0u8; 16];
    rng.fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: Vec<String> = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}{}{}{}-{}{}-{}{}-{}{}-{}{}{}{}{}{}",
        h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7], h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]
    )
}

/// 从任意文本中抽取 appToken（找不到返回空串）。
///
/// 支持：JSON（含整段 `disk-pc-vuex` / 浏览器回传 JSON）、`k=v` 文本、裸 token。
pub fn extract_token(text: &str) -> String {
    let t = text.trim();
    if t.is_empty() {
        return String::new();
    }
    let mut token = String::new();
    // 1) JSON 形态
    if t.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            token = token_from_json(&v);
            if token.is_empty() {
                // 回传 JSON 里可能同时带 cookies 文本
                let cookies = v
                    .get("cookies")
                    .or_else(|| v.get("cookie"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !cookies.is_empty() {
                    token = token_from_pairs(cookies);
                }
            }
            if !token.is_empty() {
                return token;
            }
        }
    }
    // 2) k=v 文本 / Cookie 文本
    let pairs = token_from_pairs(t);
    if !pairs.is_empty() {
        return pairs;
    }
    // 3) 裸 token
    let bare = t
        .strip_prefix("Cookie:")
        .or_else(|| t.strip_prefix("cookie:"))
        .unwrap_or(t)
        .trim();
    if looks_like_token(bare) {
        return bare.to_string();
    }
    String::new()
}

/// 从 JSON 值里找 appToken（`appToken` / `app_token` / `token` / `common.appToken` / `data.appToken`）。
fn token_from_json(v: &Value) -> String {
    for ptr in [
        "/appToken",
        "/app_token",
        "/token",
        "/accessToken",
        "/access_token",
        "/common/appToken",
        "/data/appToken",
        "/data/token",
        "/data/accessToken",
    ] {
        if let Some(s) = v.pointer(ptr).and_then(Value::as_str) {
            let s = s.trim();
            if looks_like_token(s) {
                return s.to_string();
            }
        }
    }
    // `localStorage` 字段里可能是整段 JSON 字符串
    if let Some(ls) = v.get("localStorage").and_then(Value::as_str) {
        if let Ok(inner) = serde_json::from_str::<Value>(ls) {
            let t = token_from_json(&inner);
            if !t.is_empty() {
                return t;
            }
        }
    }
    String::new()
}

/// 从 `k=v; k2=v2` 文本里找 `appToken`（容忍 `Cookie:` 前缀、换行、多余空格、URL 编码）。
fn token_from_pairs(text: &str) -> String {
    let t = text.trim();
    let t = t
        .strip_prefix("Cookie:")
        .or_else(|| t.strip_prefix("cookie:"))
        .unwrap_or(t);
    for part in t.split(|c| c == ';' || c == '\n') {
        let mut kv = part.splitn(2, '=');
        let k = kv.next().unwrap_or("").trim();
        let v = kv.next().unwrap_or("").trim().trim_matches('"');
        if k == "appToken" || k == "app_token" {
            let decoded = percent_decode(v);
            if looks_like_token(&decoded) {
                return decoded;
            }
        }
    }
    String::new()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn looks_like_token(s: &str) -> bool {
    let t = s.trim();
    if t.len() < 8 || t.len() > 4096 {
        return false;
    }
    !t.chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == ';' || c == '"' || c == '=' || c == '&')
}

/// 解析任意登录输入为 [`Session`]。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err(Error::auth("小飞机网盘登录态为空：请粘贴 appToken 或完成内置浏览器登录"));
    }
    let app_token = extract_token(raw);
    if app_token.is_empty() {
        return Err(Error::auth(
            "无法识别小飞机网盘登录态：请粘贴 appToken（localStorage `disk-pc-vuex` 的 common.appToken），\
             或形如 appToken=...; 的文本，或内置浏览器回传 JSON",
        ));
    }
    let mut s = Session {
        app_token,
        ..Default::default()
    };
    // 尽量从输入里带出 uuid（整段 localStorage / 回传 JSON）
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        for ptr in ["/uuid", "/common/uuid", "/data/uuid"] {
            if let Some(u) = v.pointer(ptr).and_then(Value::as_str) {
                if looks_like_token(u) && u.len() <= 64 {
                    s.uuid = u.to_string();
                    break;
                }
            }
        }
    }
    if s.uuid.is_empty() {
        s.uuid = new_uuid();
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_browser_dump_json() {
        let text = r#"{"appToken":"fake-token-123456","uuid":"11111111-2222-4333-8444-555555555555","cookies":"x=1"}"#;
        let s = parse_login_input(text).unwrap();
        assert_eq!(s.app_token, "fake-token-123456");
        assert_eq!(s.uuid, "11111111-2222-4333-8444-555555555555");
        assert!(s.valid());
    }

    #[test]
    fn parse_whole_localstorage_json() {
        let text = r#"{"common":{"appToken":"fake-token-abcdef","uuid":"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee","userInfo":{}},"vip":{}}"#;
        let s = parse_login_input(text).unwrap();
        assert_eq!(s.app_token, "fake-token-abcdef");
        assert_eq!(s.uuid, "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
    }

    #[test]
    fn parse_json_with_embedded_cookie_text() {
        let text = r#"{"cookies":"foo=1; appToken=token-from-cookie; bar=2"}"#;
        let s = parse_login_input(text).unwrap();
        assert_eq!(s.app_token, "token-from-cookie");
    }

    #[test]
    fn parse_cookie_text_variants() {
        for t in [
            "appToken=fake-token-xyz",
            "Cookie: foo=1; appToken=fake-token-xyz; bar=2",
            "foo=1;\nappToken=fake-token-xyz;\nbar=2",
            "app_token=fake-token-xyz",
        ] {
            let s = parse_login_input(t).unwrap();
            assert_eq!(s.app_token, "fake-token-xyz", "input={t}");
        }
    }

    #[test]
    fn parse_percent_encoded_token() {
        let s = parse_login_input("appToken=fake%2Dtoken%5F1").unwrap();
        assert_eq!(s.app_token, "fake-token_1");
    }

    #[test]
    fn parse_bare_token() {
        let s = parse_login_input("abcdef0123456789abcdef0123456789").unwrap();
        assert_eq!(s.app_token, "abcdef0123456789abcdef0123456789");
        assert!(!s.uuid.is_empty());
    }

    #[test]
    fn reject_garbage_and_empty() {
        assert!(parse_login_input("").is_err());
        assert!(parse_login_input("   ").is_err());
        assert!(parse_login_input("hello world").is_err());
        assert!(parse_login_input("short").is_err());
        assert!(parse_login_input("appToken=").is_err());
        let e = parse_login_input("nope").unwrap_err();
        assert!(e.is_auth());
    }

    #[test]
    fn new_uuid_shape() {
        let u = new_uuid();
        assert_eq!(u.len(), 36);
        let parts: Vec<&str> = u.split('-').collect();
        assert_eq!(parts.len(), 5);
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(new_uuid(), new_uuid());
    }

    #[test]
    fn session_roundtrip_and_remove() {
        let dir = std::env::temp_dir().join(format!("wp_feijipan_sess_{}", new_uuid()));
        let s = Session {
            app_token: "fake-token-roundtrip".into(),
            uuid: new_uuid(),
            user_id: "U1".into(),
            account: "13800001234".into(),
            display_name: "小飞机测试".into(),
            ..Default::default()
        };
        save(&dir, &s).unwrap();
        let got = load(&dir);
        assert_eq!(got.app_token, s.app_token);
        assert_eq!(got.user_id, "U1");
        // 空 uuid 会自动补
        let mut s2 = s.clone();
        s2.uuid = String::new();
        save(&dir, &s2).unwrap();
        assert!(!load(&dir).uuid.is_empty());
        remove(&dir);
        assert_eq!(load(&dir), Session::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn valid_rejects_bad_tokens() {
        let mut s = Session::default();
        assert!(!s.valid());
        s.app_token = "short".into();
        assert!(!s.valid());
        s.app_token = "has space 123456".into();
        assert!(!s.valid());
        s.app_token = "fake-token-ok".into();
        assert!(s.valid());
    }
}
