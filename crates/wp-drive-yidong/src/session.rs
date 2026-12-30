//! 中国移动云盘登录态解析与持久化。
//!
//! 网页端（yun.139.com）登录后，所有业务接口只需要一个 `Authorization` 头：
//!
//! ```text
//! authorization = "Basic " + base64("pc:" + 手机号 + ":" + auth_token)
//! ```
//!
//! 该 Cookie 名为 `authorization`，**不是 HttpOnly**（`document.cookie` 可读）。
//! 其余字段（`skey`、`ud_id`、`auth_token`、`ORCHES-I-ACCOUNT-ENCRYPT`）用于
//! `mcloud-skey` 头、`userDomainId` 与账号显示。支持以下输入形态：
//!
//! 1. 内置浏览器登录回传 JSON：`{"authorization": "...", "auth_token": "...",
//!    "skey": "...", "ud_id": "...", "account": "...", "simplify": "...", "cookies": "..."}`；
//! 2. Cookie 文本：`authorization=Basic ...; skey=...; ud_id=...; ...`（可带 `Cookie:` 前缀）；
//! 3. 单独的 `authorization` 头（`Basic cGM6...`），从 base64 里解出手机号与 `auth_token`；
//! 4. `auth_token` + 手机号（Cookie/JSON 里带 `ORCHES-I-ACCOUNT-ENCRYPT`）时现场拼出 `authorization`。
//!
//! 解析结果统一为 [`Session`]，保存到 `data_dir/session.json`（仅本机、不提交仓库）。

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// 持久化的移动云盘会话。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// 请求头 `Authorization` 的原值（`Basic base64("pc:手机号:auth_token")`）。
    #[serde(default)]
    pub authorization: String,
    /// 登录 token（`auth_token`，形如 `xxx|1|RCS|<过期毫秒>|<签名>`）。
    #[serde(default)]
    pub auth_token: String,
    /// Cookie `skey`（`mcloud-skey` 请求头；可能含 `+` `/` `=`，原样保存）。
    #[serde(default)]
    pub skey: String,
    /// 用户 ID（`ud_id`，19 位数字，也是 `userDomainId`）。
    #[serde(default)]
    pub ud_id: String,
    /// 登录账号（手机号）。
    #[serde(default)]
    pub account: String,
    /// 展示名（如 `138****1234`）。
    #[serde(default)]
    pub display_name: String,
    /// 用户 id（与 `ud_id` 相同，保留统一字段）。
    #[serde(default)]
    pub user_id: String,
    /// 归属省份编码（cookie `userInfo.extMsg.provCode`）。
    #[serde(default)]
    pub prov_code: String,
    /// 最近一次账号接口返回的已用/总容量（**字节**）。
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

/// 手机号打码：`13800001234` → `138****1234`；非手机号原样返回。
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

fn b64_decode_any(text: &str) -> Option<Vec<u8>> {
    let t = text.trim().trim_matches('"');
    if t.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD
        .decode(t)
        .ok()
        .or_else(|| {
            base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(t)
                .ok()
        })
        .or_else(|| base64::engine::general_purpose::URL_SAFE.decode(t).ok())
        .or_else(|| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(t)
                .ok()
        })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&text[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn unquote(v: &str) -> String {
    let t = v.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

/// 从 `Basic base64("pc:手机号:auth_token")` 里解出手机号与 auth_token。
pub(crate) fn decode_authorization(auth: &str) -> Option<(String, String)> {
    let a = auth.trim();
    let lower = a.to_ascii_lowercase();
    if !lower.starts_with("basic ") {
        return None;
    }
    let b64 = a[6..].trim();
    let raw = b64_decode_any(&percent_decode(b64))?;
    let inner = String::from_utf8(raw).ok()?;
    let rest = inner.trim().strip_prefix("pc:")?;
    let (phone, token) = rest.split_once(':')?;
    let phone = phone.trim();
    if phone.is_empty() || token.trim().is_empty() {
        return None;
    }
    Some((phone.to_string(), token.trim().to_string()))
}

/// 由手机号 + auth_token 构造 `Authorization` 头。
pub(crate) fn encode_authorization(account: &str, auth_token: &str) -> String {
    let raw = format!("pc:{}:{}", account.trim(), auth_token.trim());
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(raw.as_bytes())
    )
}

/// 解析 Cookie 文本 / `Cookie:` 请求头。
fn apply_cookies(text: &str, s: &mut Session) -> bool {
    let mut any = false;
    let body = text
        .trim()
        .trim_start_matches("Cookie:")
        .trim_start_matches("cookie:")
        .trim();
    for part in body.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = match part.split_once('=') {
            Some(x) => x,
            None => continue,
        };
        let k = raw_k.trim().to_ascii_lowercase();
        let mut v = unquote(raw_v);
        match k.as_str() {
            "authorization" => {
                if v.contains('%') {
                    v = percent_decode(&v);
                }
                s.authorization = unquote(&v);
                any = true;
            }
            "auth_token" => {
                if v.contains('%') {
                    v = percent_decode(&v);
                }
                s.auth_token = unquote(&v);
                any = true;
            }
            "skey" => {
                if !v.is_empty() {
                    s.skey = v;
                    any = true;
                }
            }
            "ud_id" | "udid" => {
                s.ud_id = v;
                any = true;
            }
            "orches-i-account-encrypt" => {
                let dec = percent_decode(&v);
                if let Some(bytes) = b64_decode_any(&dec) {
                    if let Ok(phone) = String::from_utf8(bytes) {
                        let phone = phone.trim().to_string();
                        if !phone.is_empty() && phone.chars().all(|c| c.is_ascii_digit()) {
                            if s.account.is_empty() {
                                s.account = phone;
                            }
                            any = true;
                        }
                    }
                }
            }
            "orches-i-account-simplify" => {
                let dec = percent_decode(&v);
                if !dec.is_empty() && s.display_name.is_empty() {
                    s.display_name = dec;
                }
            }
            "userinfo" => {
                let dec = percent_decode(&v);
                if let Ok(j) = serde_json::from_str::<Value>(&dec) {
                    if let Some(pc) = j.pointer("/extMsg/provCode").and_then(Value::as_str) {
                        if !pc.is_empty() {
                            s.prov_code = pc.to_string();
                        }
                    }
                }
            }
            _ => {}
        }
    }
    any
}

fn apply_json_dump(v: &Value, s: &mut Session) -> bool {
    let mut any = false;
    // 回传 JSON 里可能内嵌完整 Cookie 串（`cookies` / `__cookies` / `cookie`）。
    for key in ["cookies", "__cookies", "cookie", "Cookie", "cookieText"] {
        if let Some(t) = v.get(key).and_then(Value::as_str) {
            if apply_cookies(t, s) {
                any = true;
            }
        }
    }
    let Some(obj) = v.as_object() else {
        return any;
    };
    for (k, val) in obj {
        let key = k.to_ascii_lowercase();
        let text = val
            .as_str()
            .map(str::to_string)
            .or_else(|| val.as_i64().map(|n| n.to_string()));
        let Some(text) = text else { continue };
        let text = unquote(&text);
        match key.as_str() {
            "authorization" => {
                s.authorization = text;
                any = true;
            }
            "auth_token" | "authtoken" => {
                if !text.is_empty() {
                    s.auth_token = text;
                    any = true;
                }
            }
            "skey" => {
                if !text.is_empty() {
                    s.skey = text;
                    any = true;
                }
            }
            "ud_id" | "udid" | "userdomainid" => {
                if !text.is_empty() {
                    s.ud_id = text;
                    any = true;
                }
            }
            "account" | "phone" | "accountphone" => {
                if s.account.is_empty() && !text.is_empty() {
                    s.account = text;
                }
            }
            "simplify" | "simplifyaccount" => {
                if s.display_name.is_empty() && !text.is_empty() {
                    s.display_name = text;
                }
            }
            "encryptaccount" | "orches-i-account-encrypt" => {
                if s.account.is_empty() {
                    if let Some(bytes) = b64_decode_any(&percent_decode(&text)) {
                        if let Ok(phone) = String::from_utf8(bytes) {
                            let phone = phone.trim().to_string();
                            if !phone.is_empty() && phone.chars().all(|c| c.is_ascii_digit()) {
                                s.account = phone;
                                any = true;
                            }
                        }
                    }
                }
            }
            "provcode" => {
                if s.prov_code.is_empty() && !text.is_empty() {
                    s.prov_code = text;
                }
            }
            _ => {}
        }
    }
    any
}

/// 解析用户输入的登录文本（Cookie / authorization / 浏览器登录回传 JSON）。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err(Error::auth(
            "登录内容为空：请粘贴移动云盘 Cookie / authorization，或使用内置浏览器登录",
        ));
    }
    let mut s = Session::default();
    let mut seen = false;

    // 1) JSON（浏览器回传 / 整段登录态导出）
    if raw.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            seen = apply_json_dump(&v, &mut s);
        }
    }
    // 2) Cookie 文本 / 头
    if (!seen || s.authorization.is_empty()) && (raw.contains('=') || raw.contains(':')) {
        if apply_cookies(raw, &mut s) {
            seen = true;
        }
    }
    // 3) 单独的 Authorization 头（Basic ... / Authorization: Basic ...）
    if s.authorization.is_empty() {
        let candidate = raw
            .trim_start_matches("Authorization:")
            .trim_start_matches("authorization:")
            .trim();
        if candidate.to_ascii_lowercase().starts_with("basic ") {
            let line = candidate.lines().next().unwrap_or(candidate).trim();
            s.authorization = unquote(line);
            seen = true;
        }
    }
    // 4) 单独的 auth_token（xxx|1|RCS|...），需配合 Cookie/JSON 里的手机号
    if s.authorization.is_empty()
        && s.auth_token.is_empty()
        && (raw.contains("|1|RCS|") || raw.matches('|').count() >= 3)
    {
        s.auth_token = raw.lines().next().unwrap_or(raw).trim().to_string();
        seen = true;
    }

    // 归一化：从 authorization 反解手机号 / auth_token；或反过来拼 authorization。
    if !s.authorization.is_empty() {
        if let Some((phone, token)) = decode_authorization(&s.authorization) {
            if s.account.is_empty() {
                s.account = phone;
            }
            if s.auth_token.is_empty() {
                s.auth_token = token;
            }
        }
    } else if !s.auth_token.is_empty() && !s.account.is_empty() {
        s.authorization = encode_authorization(&s.account, &s.auth_token);
    }

    if s.authorization.trim().is_empty() {
        return Err(Error::auth(
            "无法从输入中解析移动云盘登录态：需要 Cookie（含 authorization / ud_id）或 Basic 开头的 authorization",
        ));
    }
    if !s.authorization.to_ascii_lowercase().starts_with("basic ") {
        return Err(Error::auth(
            "移动云盘 authorization 格式不正确：应为 `Basic ...`（可改用内置浏览器登录自动采集）",
        ));
    }
    // 兜底：authorization 存在但解不出手机号时，给出明确提示（无法拼 commonAccountInfo）。
    if s.account.is_empty() {
        return Err(Error::auth(
            "缺少登录手机号：请粘贴完整 Cookie（含 authorization 与 ORCHES-I-ACCOUNT-ENCRYPT），或使用内置浏览器登录",
        ));
    }
    if s.user_id.is_empty() && !s.ud_id.is_empty() {
        s.user_id = s.ud_id.clone();
    }
    if s.display_name.is_empty() {
        s.display_name = mask_phone(&s.account);
    }
    let _ = seen;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AUTH: &str = "Basic cGM6MTM4MDAwMDEyMzQ6ZmFrZS10b2tlbnwxfFJDU3wwfHNpZw==";

    #[test]
    fn decode_and_encode_authorization_roundtrip() {
        let (phone, token) = decode_authorization(AUTH).unwrap();
        assert_eq!(phone, "13800001234");
        assert_eq!(token, "fake-token|1|RCS|0|sig");
        assert_eq!(encode_authorization(&phone, &token), AUTH);
    }

    #[test]
    fn parse_bare_authorization_header() {
        let s = parse_login_input(AUTH).unwrap();
        assert_eq!(s.account, "13800001234");
        assert_eq!(s.auth_token, "fake-token|1|RCS|0|sig");
        assert_eq!(s.authorization, AUTH);
        assert_eq!(s.display_name, "138****1234");
    }

    #[test]
    fn parse_cookie_text_with_all_fields() {
        let enc = base64::engine::general_purpose::STANDARD.encode(b"13800001234");
        let text = format!(
            "Cookie: authorization={AUTH}; auth_token=fake-token%7C1%7CRCS%7C0%7Csig; skey=abc+def/ghi==; ud_id=1100000000000000001; ORCHES-I-ACCOUNT-ENCRYPT={enc}; ORCHES-I-ACCOUNT-SIMPLIFY=138%2A%2A%2A%2A1234; userInfo=%7B%22extMsg%22%3A%7B%22provCode%22%3A%2228%22%7D%7D"
        );
        let s = parse_login_input(&text).unwrap();
        assert_eq!(s.authorization, AUTH);
        assert_eq!(s.skey, "abc+def/ghi==");
        assert_eq!(s.ud_id, "1100000000000000001");
        assert_eq!(s.user_id, "1100000000000000001");
        assert_eq!(s.account, "13800001234");
        assert_eq!(s.display_name, "138****1234");
        assert_eq!(s.prov_code, "28");
        assert_eq!(s.auth_token, "fake-token|1|RCS|0|sig");
    }

    #[test]
    fn parse_browser_dump_json() {
        let dump = r#"{"authorization":"Basic cGM6MTM4MDAwMDEyMzQ6ZmFrZS10b2tlbnwxfFJDU3wwfHNpZw==","auth_token":"fake-token|1|RCS|0|sig","skey":"s/key+=","ud_id":"1100000000000000001","account":"13800001234","simplify":"138****1234","cookies":"authorization=Basic cGM6MTM4MDAwMDEyMzQ6ZmFrZS10b2tlbnwxfFJDU3wwfHNpZw==; ud_id=1100000000000000001; skey=s/key+="}"#;
        let s = parse_login_input(dump).unwrap();
        assert_eq!(s.authorization, AUTH);
        assert_eq!(s.skey, "s/key+=");
        assert_eq!(s.ud_id, "1100000000000000001");
        assert_eq!(s.account, "13800001234");
        assert_eq!(s.display_name, "138****1234");
    }

    #[test]
    fn build_authorization_from_token_and_encrypted_account() {
        let enc = base64::engine::general_purpose::STANDARD.encode(b"13800001234");
        let text = format!(
            "auth_token=fake-token|1|RCS|0|sig; ORCHES-I-ACCOUNT-ENCRYPT={enc}; ud_id=1100000000000000001"
        );
        let s = parse_login_input(&text).unwrap();
        assert_eq!(s.account, "13800001234");
        assert_eq!(s.authorization, AUTH);
    }

    #[test]
    fn reject_garbage() {
        assert!(parse_login_input("hello world").is_err());
        assert!(parse_login_input("").is_err());
        // 只有 auth_token 没有手机号 → 明确报错
        assert!(parse_login_input("fake-token|1|RCS|0|sig").is_err());
    }
}
