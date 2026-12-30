//! 联通云盘登录态解析与持久化。
//!
//! 网页端（pan.wo.cn）登录后有几种可用的凭证形态，本模块全部兼容：
//!
//! 1. **纯 Token**：`WoCloud-Web-Token` Cookie 的值是带引号的 UUID
//!    （如 `"11111111-2222-4333-8444-555555555555"`），也是 `wocloudinfo.user.token`；
//! 2. **wocloudinfo**：localStorage 里的 base64（内层是 JSON 字符串，再内层是
//!    `{"user":{"token","clientId","userInfo","vipInfo","usageInfo","privilege"},"breadcrumbList"}`）；
//! 3. **Cookie 文本**：`a=b; WoCloud-Web-Token=...; WoCloud-Web-User-Info=...`；
//! 4. **浏览器登录回传 JSON**：`{"wocloudinfo": "...", "deviceId": "...", "__cookies": "..."}`。
//!
//! 解析结果统一为 [`Session`]，保存到 `data_dir/session.json`（仅本机、不提交仓库）。

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// 持久化的联通云盘会话。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// 登录 token（UUID），`accesstoken` 头与 AES key 的来源。
    #[serde(default)]
    pub token: String,
    /// `X-YP-Device-Id`（网页 localStorage 的 `deviceId`；缺失时本地生成并固定）。
    #[serde(default)]
    pub device_id: String,
    /// 展示名（`userInfo.userName`，如 `wo_testabc`）。
    #[serde(default)]
    pub display_name: String,
    /// 登录账号（`realUserId`，即手机号）。
    #[serde(default)]
    pub user_name: String,
    /// 用户 id（`userId` / `realUserId`）。
    #[serde(default)]
    pub user_id: String,
    /// 会员描述（`vipInfo.vipDesc`，如「普通会员」）。
    #[serde(default)]
    pub vip: String,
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

fn trim_token(raw: &str) -> String {
    let t = raw.trim();
    let t = t.trim_matches('"');
    let t = t.trim_matches('\'');
    t.trim().to_string()
}

fn looks_like_token(s: &str) -> bool {
    let s = s.trim();
    s.len() == 36 && s.chars().filter(|c| *c == '-').count() == 4
        && s.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn b64_decode_any(text: &str) -> Option<Vec<u8>> {
    let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let eng = base64::engine::general_purpose::STANDARD;
    if let Ok(v) = eng.decode(&cleaned) {
        return Some(v);
    }
    if let Ok(v) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(&cleaned) {
        return Some(v);
    }
    if let Ok(v) = base64::engine::general_purpose::URL_SAFE.decode(&cleaned) {
        return Some(v);
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&cleaned)
        .ok()
}

fn url_decode(text: &str) -> String {
    percent_encoding::percent_decode_str(text)
        .decode_utf8_lossy()
        .to_string()
}

/// 从 `wocloudinfo` 的 JSON 对象里提取会话。
fn apply_wocloudinfo(v: &Value, s: &mut Session) -> bool {
    let Some(user) = v.get("user") else {
        return false;
    };
    let mut any = false;
    if let Some(tok) = user.get("token").and_then(Value::as_str) {
        let tok = trim_token(tok);
        if !tok.is_empty() {
            s.token = tok;
            any = true;
        }
    }
    if let Some(ch) = v.get("deviceId").and_then(Value::as_str) {
        if !ch.trim().is_empty() {
            s.device_id = ch.trim().to_string();
        }
    }
    if let Some(ui) = user.get("userInfo") {
        let name = ui
            .get("userName")
            .or_else(|| ui.get("nickName"))
            .or_else(|| ui.get("nickname"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !name.trim().is_empty() {
            s.display_name = name.trim().to_string();
        }
        let real = ui
            .get("realUserId")
            .or_else(|| ui.get("userId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !real.trim().is_empty() {
            s.user_name = real.trim().to_string();
            if s.user_id.trim().is_empty() {
                s.user_id = real.trim().to_string();
            }
        }
    }
    if let Some(vip) = user.get("vipInfo") {
        let desc = vip
            .get("vipDesc")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if !desc.is_empty() {
            s.vip = desc.to_string();
        }
    }
    if let Some(usage) = user.get("usageInfo") {
        if let Some(u) = usage.get("usedSpace").and_then(Value::as_u64) {
            s.used_space = u;
        }
        if let Some(t) = usage.get("allSpace").and_then(Value::as_u64) {
            s.total_space = t;
        }
        if s.vip.trim().is_empty() {
            let name = usage.get("vipName").and_then(Value::as_str).unwrap_or("");
            let level = usage.get("vipLevel").and_then(Value::as_i64).unwrap_or(99999);
            if level == 99999 {
                s.vip = "普通会员".to_string();
            } else if !name.is_empty() {
                s.vip = name.to_string();
            } else if level > 0 {
                s.vip = format!("会员 Lv{level}");
            }
        }
    }
    if let Some(privv) = user.get("privilege") {
        if s.vip.trim().is_empty() {
            let desc = privv.get("vipDesc").and_then(Value::as_str).unwrap_or("");
            if !desc.is_empty() {
                s.vip = desc.to_string();
            }
        }
        if s.total_space == 0 {
            // capacity 单位 MB（如 61440 = 60GB）
            if let Some(cap) = privv.get("capacity").and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|x| x.parse::<u64>().ok()))
            }) {
                s.total_space = cap.saturating_mul(1024 * 1024);
            }
        }
    }
    if s.user_id.trim().is_empty() {
        s.user_id = s.user_name.clone();
    }
    any
}

/// 解析 Cookie 文本或单个 Cookie 值。
fn apply_cookies(text: &str, s: &mut Session) -> bool {
    let mut any = false;
    for part in text.split(';') {
        let part = part.trim();
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let raw = v.trim();
        let decoded = url_decode(raw);
        match key {
            "WoCloud-Web-Token" => {
                let tok = trim_token(&decoded);
                if !tok.is_empty() {
                    s.token = tok;
                    any = true;
                }
            }
            "WoCloud-Web-User-Info" => {
                if let Ok(ui) = serde_json::from_str::<Value>(&decoded) {
                    let name = ui
                        .get("userName")
                        .or_else(|| ui.get("nickName"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !name.trim().is_empty() {
                        s.display_name = name.trim().to_string();
                    }
                    let real = ui
                        .get("realUserId")
                        .or_else(|| ui.get("userId"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !real.trim().is_empty() {
                        s.user_name = real.trim().to_string();
                        if s.user_id.trim().is_empty() {
                            s.user_id = real.trim().to_string();
                        }
                    }
                }
            }
            "WoCloud-Web-Vip-Info" => {
                if let Ok(vip) = serde_json::from_str::<Value>(&decoded) {
                    let desc = vip.get("vipDesc").and_then(Value::as_str).unwrap_or("");
                    if !desc.trim().is_empty() {
                        s.vip = desc.trim().to_string();
                    }
                }
            }
            "WoCloud-Web-Usage-Info" => {
                if let Ok(usage) = serde_json::from_str::<Value>(&decoded) {
                    if let Some(u) = usage.get("usedSpace").and_then(Value::as_u64) {
                        s.used_space = u;
                    }
                    if let Some(t) = usage.get("allSpace").and_then(Value::as_u64) {
                        s.total_space = t;
                    }
                }
            }
            "WoCloud-Web-User_Privilege-Info" => {
                if let Ok(p) = serde_json::from_str::<Value>(&decoded) {
                    if s.vip.trim().is_empty() {
                        let desc = p.get("vipDesc").and_then(Value::as_str).unwrap_or("");
                        if !desc.trim().is_empty() {
                            s.vip = desc.trim().to_string();
                        }
                    }
                    if s.total_space == 0 {
                        let cap = p.get("capacity").and_then(|v| {
                            v.as_u64()
                                .or_else(|| v.as_str().and_then(|x| x.parse::<u64>().ok()))
                        });
                        if let Some(c) = cap {
                            s.total_space = c.saturating_mul(1024 * 1024);
                        }
                    }
                }
            }
            "deviceId" => {
                if !decoded.trim().is_empty() {
                    s.device_id = decoded.trim().to_string();
                }
            }
            _ => {}
        }
    }
    if s.user_id.trim().is_empty() {
        s.user_id = s.user_name.clone();
    }
    any
}

/// wocloudinfo 可能是 base64(JSON 字符串(JSON 对象))，逐层剥开。
fn parse_wocloudinfo_str(raw: &str, s: &mut Session) -> bool {
    let text = raw.trim();
    let mut current: Option<Value> = None;
    if text.starts_with('{') {
        current = serde_json::from_str::<Value>(text).ok();
    } else if let Some(bytes) = b64_decode_any(text) {
        if let Ok(text2) = String::from_utf8(bytes) {
            let t2 = text2.trim();
            if let Ok(v) = serde_json::from_str::<Value>(t2) {
                match v {
                    Value::String(inner) => {
                        current = serde_json::from_str::<Value>(inner.trim()).ok();
                    }
                    other => current = Some(other),
                }
            }
        }
    }
    // 有些版本 base64 解出来直接就是 JSON 对象（单层）。
    if current.is_none() {
        if let Some(bytes) = b64_decode_any(text) {
            if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                current = Some(v);
            }
        }
    }
    match current {
        Some(Value::String(inner)) => {
            if let Ok(v) = serde_json::from_str::<Value>(inner.trim()) {
                apply_wocloudinfo(&v, s)
            } else {
                false
            }
        }
        Some(v) => apply_wocloudinfo(&v, s),
        None => false,
    }
}

fn apply_json_dump(v: &Value, s: &mut Session) -> bool {
    let mut any = false;
    if let Some(w) = v.get("wocloudinfo") {
        match w {
            Value::String(raw) => any |= parse_wocloudinfo_str(raw, s),
            other => any |= apply_wocloudinfo(other, s),
        }
    }
    if let Some(d) = v.get("deviceId").and_then(Value::as_str) {
        if !d.trim().is_empty() {
            s.device_id = d.trim().to_string();
        }
    }
    for key in ["__cookies", "cookies", "cookie"] {
        if let Some(c) = v.get(key).and_then(Value::as_str) {
            any |= apply_cookies(c, s);
        }
    }
    if let Some(t) = v.get("token").and_then(Value::as_str) {
        let tok = trim_token(t);
        if !tok.is_empty() {
            s.token = tok;
            any = true;
        }
    }
    if !any {
        // 可能整个对象就是 wocloudinfo
        any |= apply_wocloudinfo(v, s);
    }
    any
}

/// 解析用户输入的登录文本（Token / wocloudinfo / Cookie / 浏览器登录回传 JSON）。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err(Error::auth("登录令牌为空：请粘贴联通云盘 Token 或 Cookie"));
    }
    let mut s = Session::default();
    let mut ok = false;

    let trimmed = trim_token(raw);
    if looks_like_token(&trimmed) {
        s.token = trimmed;
        s.device_id = uuid::Uuid::new_v4().to_string();
        return Ok(s);
    }

    // JSON 文本
    if raw.starts_with('{') || raw.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            ok = apply_json_dump(&v, &mut s);
        }
    }
    // Cookie 文本
    if !ok && raw.contains("WoCloud-Web-Token") {
        ok = apply_cookies(raw, &mut s);
    }
    // wocloudinfo base64 / 内嵌 JSON 字符串
    if !ok && (raw.contains("wocloudinfo") || raw.starts_with("Intc")) {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            ok = apply_json_dump(&v, &mut s) || parse_wocloudinfo_str(raw, &mut s);
        } else {
            ok = parse_wocloudinfo_str(raw, &mut s);
        }
    }
    // 纯 base64 wocloudinfo
    if !ok {
        ok = parse_wocloudinfo_str(raw, &mut s);
    }
    // 兜底：文本里出现了 WoCloud-Web-Token=...（例如前面带别的字段）
    if !ok {
        if let Some(pos) = raw.find("WoCloud-Web-Token=") {
            let rest = &raw[pos..];
            ok = apply_cookies(rest, &mut s);
        }
    }

    if !ok || s.token.trim().is_empty() {
        return Err(Error::auth(
            "无法从输入中解析联通云盘登录态：请粘贴 Token（UUID）、wocloudinfo、Cookie 文本或浏览器登录回传内容",
        ));
    }
    if s.device_id.trim().is_empty() {
        s.device_id = uuid::Uuid::new_v4().to_string();
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_raw_uuid_token() {
        let s = parse_login_input("11111111-2222-4333-8444-555555555555").unwrap();
        assert_eq!(s.token, "11111111-2222-4333-8444-555555555555");
        assert!(!s.device_id.is_empty());
    }

    #[test]
    fn parse_quoted_cookie_token() {
        let s = parse_login_input("clientId=1001000021; WoCloud-Web-Token=%2211111111-2222-4333-8444-555555555555%22").unwrap();
        assert_eq!(s.token, "11111111-2222-4333-8444-555555555555");
    }

    #[test]
    fn parse_cookie_header_with_user_info() {
        let info = r#"{"realUserId":"13800001234","userName":"wo_testabc","userId":"13800001234"}"#;
        let enc = percent_encoding::utf8_percent_encode(info, percent_encoding::NON_ALPHANUMERIC);
        let text = format!(
            "WoCloud-Web-Token=%2211111111-2222-4333-8444-555555555555%22; WoCloud-Web-User-Info={enc}"
        );
        let s = parse_login_input(&text).unwrap();
        assert_eq!(s.display_name, "wo_testabc");
        assert_eq!(s.user_name, "13800001234");
        assert_eq!(s.user_id, "13800001234");
    }

    #[test]
    fn parse_wocloudinfo_base64_double() {
        let inner = r#"{"user":{"token":"11111111-2222-4333-8444-555555555555","clientId":"1001000021","userInfo":{"userName":"wo_testabc","realUserId":"13800001234","userId":"13800001234"},"vipInfo":{"vipDesc":"普通会员"},"usageInfo":{"usedSpace":100,"allSpace":200},"privilege":{"capacity":"61440","vipDesc":"非会员"}},"breadcrumbList":[]}"#;
        // 网页 localStorage 存的是 base64(JSON 字符串(JSON 对象))
        let quoted = serde_json::to_string(inner).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(quoted.as_bytes());
        let s = parse_login_input(&b64).unwrap();
        assert_eq!(s.token, "11111111-2222-4333-8444-555555555555");
        assert_eq!(s.display_name, "wo_testabc");
        assert_eq!(s.vip, "普通会员");
        assert_eq!(s.used_space, 100);
        assert_eq!(s.total_space, 200);
    }

    #[test]
    fn parse_browser_dump() {
        let dump = r#"{"wocloudinfo":"eyJ1c2VyIjp7InRva2VuIjoiMTExMTExMTEtMjIyMi00MzMzLTg0NDQtNTU1NTU1NTU1NTU1In19","deviceId":"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee","__cookies":"clientId=1001000021; WoCloud-Web-Token=%2211111111-2222-4333-8444-555555555555%22"}"#;
        let s = parse_login_input(dump).unwrap();
        assert_eq!(s.token, "11111111-2222-4333-8444-555555555555");
        assert_eq!(s.device_id, "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
    }

    #[test]
    fn reject_garbage() {
        assert!(parse_login_input("hello world").is_err());
        assert!(parse_login_input("").is_err());
    }
}
