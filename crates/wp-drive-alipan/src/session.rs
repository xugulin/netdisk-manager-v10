//! 阿里云盘登录态解析与持久化。
//!
//! 网页端（www.alipan.com）登录后，业务接口（`api.alipan.com`）使用：
//!
//! ```text
//! Authorization: Bearer <access_token>
//! ```
//!
//! `access_token` 不在 Cookie 里，而是网页登录后写入 `localStorage.token`（JSON）：
//!
//! ```json
//! {"access_token":"...","refresh_token":"...","token_type":"Bearer","expires_in":7200,
//!  "user_id":"...","default_drive_id":"...","expires_at":...}
//! ```
//!
//! 因此本适配器的登录输入支持：
//!
//! 1. 内置浏览器登录回传 JSON（`{"access_token":..., "refresh_token":..., "token_type":...,
//!    "user_id":..., "drive_id":..., "nick_name":..., "phone":..., "cookies":...}`）；
//! 2. `localStorage.token` 的原始 JSON（浏览器 DevTools 里 `copy(localStorage.token)` 即可）；
//! 3. `access_token=...; refresh_token=...` 形式（`;` / `&` / 换行分隔均可）；
//! 4. 单独的 `Bearer xxx` / `Authorization: Bearer xxx` 头（只带 access_token，过期后需重新登录）；
//! 5. `{"token": "..."}` 或整段 `localStorage` dump（含 `token` 字段）。
//!
//! Cookie 本身**不能**调用云盘 API（阿里云盘走 Bearer 头）；只给 Cookie 时会明确报错并提示
//! 使用内置浏览器登录（内置浏览器会同时采集 `localStorage.token`）。
//!
//! 解析结果统一为 [`Session`]，保存到 `data_dir/session.json`（仅本机、不提交仓库）。
//! `refresh_token` 用于 access_token 过期时自动刷新（`auth.alipan.com/v2/account/token`）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// 持久化的阿里云盘会话。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// OAuth access_token（`Authorization: Bearer`）。
    #[serde(default)]
    pub access_token: String,
    /// OAuth refresh_token（access_token 过期时换取新令牌）。
    #[serde(default)]
    pub refresh_token: String,
    /// 令牌类型（通常 `Bearer`）。
    #[serde(default)]
    pub token_type: String,
    /// 客户端设备 id（`x-device-id` 头；浏览器登录时一并采集，缺失时本地生成）。
    #[serde(default)]
    pub device_id: String,
    /// 用户 id（`user_id`）。
    #[serde(default)]
    pub user_id: String,
    /// 默认云盘 drive_id（个人盘）。
    #[serde(default)]
    pub drive_id: String,
    /// 资源盘 drive_id（备份盘）。
    #[serde(default)]
    pub resource_drive_id: String,
    /// 备份盘 drive_id（旧字段，兼容）。
    #[serde(default)]
    pub backup_drive_id: String,
    /// 登录账号（手机号）。
    #[serde(default)]
    pub user_name: String,
    /// 昵称。
    #[serde(default)]
    pub nick_name: String,
    /// 展示名（昵称或打码手机号）。
    #[serde(default)]
    pub display_name: String,
    /// 最近一次查询的已用/总容量（**字节**）。
    #[serde(default)]
    pub used_space: u64,
    #[serde(default)]
    pub total_space: u64,
    /// 浏览器登录回传的 Cookie 原文（仅留存备查，不用于 API 鉴权）。
    #[serde(default)]
    pub cookies: String,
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

/// 令牌打码（用于日志/错误信息）：只保留前 6 位与后 4 位。
pub(crate) fn mask_token(s: &str) -> String {
    let t = s.trim();
    let n = t.chars().count();
    if n <= 12 {
        return "***".to_string();
    }
    let head: String = t.chars().take(6).collect();
    let tail: String = t.chars().skip(n - 4).collect();
    format!("{head}…{tail}")
}

/// 生成一个随机设备 id（32 位十六进制，对齐网页端 `x-device-id` 形态）。
pub(crate) fn new_device_id() -> String {
    wp_core::util::random_hex(32)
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

fn pick_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<String> {
    for k in keys {
        match obj.get(*k) {
            Some(Value::String(s)) if !s.trim().is_empty() => return Some(s.trim().to_string()),
            Some(Value::Number(n)) => return Some(n.to_string()),
            _ => {}
        }
    }
    None
}

/// 从一个 JSON 对象里吸收 token 字段。
fn apply_token_object(obj: &serde_json::Map<String, Value>, s: &mut Session) -> bool {
    let mut any = false;
    if let Some(v) = pick_str(obj, &["access_token", "accessToken", "access-token"]) {
        s.access_token = v;
        any = true;
    }
    if let Some(v) = pick_str(obj, &["refresh_token", "refreshToken", "refresh-token"]) {
        s.refresh_token = v;
        any = true;
    }
    if let Some(v) = pick_str(obj, &["token_type", "tokenType", "token-type"]) {
        s.token_type = v;
    }
    if let Some(v) = pick_str(obj, &["device_id", "deviceId", "device-id"]) {
        if s.device_id.is_empty() {
            s.device_id = v;
        }
        any = true;
    }
    if let Some(v) = pick_str(obj, &["user_id", "userId", "uid"]) {
        if s.user_id.is_empty() {
            s.user_id = v;
        }
    }
    if let Some(v) = pick_str(obj, &["drive_id", "driveId", "default_drive_id", "defaultDriveId"]) {
        if s.drive_id.is_empty() {
            s.drive_id = v;
        }
        any = true;
    }
    if let Some(v) = pick_str(obj, &["resource_drive_id", "resourceDriveId"]) {
        if s.resource_drive_id.is_empty() {
            s.resource_drive_id = v;
        }
    }
    if let Some(v) = pick_str(obj, &["backup_drive_id", "backupDriveId"]) {
        if s.backup_drive_id.is_empty() {
            s.backup_drive_id = v;
        }
    }
    if let Some(v) = pick_str(obj, &["nick_name", "nickName", "nickname", "nick"]) {
        if s.nick_name.is_empty() {
            s.nick_name = v;
        }
    }
    if let Some(v) = pick_str(obj, &["user_name", "userName", "phone", "mobile", "account"]) {
        if s.user_name.is_empty() {
            s.user_name = v;
        }
    }
    if let Some(v) = pick_str(obj, &["display_name", "displayName"]) {
        if s.display_name.is_empty() {
            s.display_name = v;
        }
    }
    if let Some(v) = pick_str(obj, &["cookies", "cookie", "cookieText", "__cookies"]) {
        if s.cookies.is_empty() {
            s.cookies = v;
        }
    }
    any
}

/// 解析 JSON 登录文本：可能是 token 对象、浏览器回传 dump、或整段 localStorage dump。
fn apply_json_dump(v: &Value, s: &mut Session) -> bool {
    let mut any = false;
    let Some(obj) = v.as_object() else {
        // 整段是 JSON 字符串（localStorage.token 的字符串值）
        if let Some(t) = v.as_str() {
            let t = t.trim();
            if t.starts_with('{') {
                if let Ok(inner) = serde_json::from_str::<Value>(t) {
                    return apply_json_dump(&inner, s);
                }
            } else if t.to_ascii_lowercase().starts_with("bearer ") {
                s.access_token = t[7..].trim().to_string();
                return !s.access_token.is_empty();
            }
        }
        return false;
    };
    any |= apply_token_object(obj, s);
    // 常见包装：`{"token": {...}}` / `{"token": "json string"}` / `{"data": {...}}` / `{"user": {...}}`
    for key in ["token", "access", "auth", "data", "result", "userInfo", "user_info", "user", "extra"] {
        match obj.get(key) {
            Some(Value::Object(inner)) => any |= apply_token_object(inner, s),
            Some(Value::String(text)) => {
                let t = text.trim();
                if t.starts_with('{') {
                    if let Ok(inner) = serde_json::from_str::<Value>(t) {
                        any |= apply_json_dump(&inner, s);
                    }
                } else if key == "token" && !t.is_empty() && t.len() > 16 && !t.contains('=') {
                    // `{"token": "eyJ..."}`：日志/会话里常见的裸 access_token 包装
                    if s.access_token.is_empty() {
                        s.access_token = t.to_string();
                        any = true;
                    }
                }
            }
            _ => {}
        }
    }
    // localStorage dump：`{"token": "{\"access_token\":...}", ...}` 已在上面的 String 分支处理；
    // 也兼容 `{"localStorage": {"token": ...}}`。
    if let Some(Value::Object(ls)) = obj.get("localStorage") {
        if let Some(Value::String(text)) = ls.get("token") {
            if let Ok(inner) = serde_json::from_str::<Value>(text.trim()) {
                any |= apply_token_object(inner.as_object().unwrap_or(&serde_json::Map::new()), s);
            }
        }
    }
    any
}

/// 解析 `k=v` / `k: v` 文本（Cookie、`access_token=...; refresh_token=...`、请求头等）。
fn apply_kv_text(text: &str, s: &mut Session) -> bool {
    let mut any = false;
    let body = text
        .trim()
        .trim_start_matches("Cookie:")
        .trim_start_matches("cookie:")
        .trim();
    for part in body.split([';', '\n', '&']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = match part.split_once('=') {
            Some(x) => x,
            None => {
                if let Some((k, v)) = part.split_once(':') {
                    (k, v)
                } else {
                    continue;
                }
            }
        };
        let k = raw_k.trim().to_ascii_lowercase();
        let v = unquote(raw_v.trim());
        match k.as_str() {
            "authorization" => {
                let t = v.trim();
                if t.to_ascii_lowercase().starts_with("bearer ") {
                    s.access_token = t[7..].trim().to_string();
                    any = true;
                }
            }
            "access_token" | "accesstoken" | "access-token" => {
                if !v.is_empty() {
                    s.access_token = v;
                    any = true;
                }
            }
            "refresh_token" | "refreshtoken" | "refresh-token" => {
                if !v.is_empty() {
                    s.refresh_token = v;
                    any = true;
                }
            }
            "token_type" | "tokentype" | "token-type" => {
                if !v.is_empty() {
                    s.token_type = v;
                }
            }
            "device_id" | "deviceid" | "device-id" | "x-device-id" => {
                if !v.is_empty() && s.device_id.is_empty() {
                    s.device_id = v;
                    any = true;
                }
            }
            "user_id" | "userid" | "uid" => {
                if !v.is_empty() && s.user_id.is_empty() {
                    s.user_id = v;
                }
            }
            "drive_id" | "driveid" | "default_drive_id" | "defaultdriveid" => {
                if !v.is_empty() && s.drive_id.is_empty() {
                    s.drive_id = v;
                    any = true;
                }
            }
            "resource_drive_id" | "resourcedriveid" => {
                if !v.is_empty() && s.resource_drive_id.is_empty() {
                    s.resource_drive_id = v;
                }
            }
            "backup_drive_id" | "backupdriveid" => {
                if !v.is_empty() && s.backup_drive_id.is_empty() {
                    s.backup_drive_id = v;
                }
            }
            "nick_name" | "nickname" | "user_name" | "username" | "phone" => {
                if !v.is_empty() && s.user_name.is_empty() {
                    s.user_name = v;
                }
            }
            "cookie" | "cookies" => {
                if !v.is_empty() && s.cookies.is_empty() {
                    s.cookies = v;
                }
            }
            _ => {}
        }
    }
    any
}

/// 解析用户输入的登录文本（浏览器回传 JSON / localStorage.token / Bearer 头 / 键值对）。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err(Error::auth(
            "登录内容为空：请使用内置浏览器登录，或粘贴 localStorage.token（含 access_token）",
        ));
    }
    let mut s = Session::default();

    // 1) JSON（含整段 localStorage dump）
    if raw.starts_with('{') || raw.starts_with('"') {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            apply_json_dump(&v, &mut s);
        }
    }
    // 2) 键值对 / Cookie / 请求头文本
    if s.access_token.is_empty() || s.refresh_token.is_empty() {
        apply_kv_text(raw, &mut s);
    }
    // 3) 单独的 Bearer 令牌
    if s.access_token.is_empty() {
        let candidate = raw
            .trim_start_matches("Authorization:")
            .trim_start_matches("authorization:")
            .trim();
        if candidate.to_ascii_lowercase().starts_with("bearer ") {
            let line = candidate.lines().next().unwrap_or(candidate).trim();
            s.access_token = unquote(line[7..].trim());
        }
    }

    if s.access_token.trim().is_empty() {
        // 只给了 Cookie：阿里云盘 API 需要 Bearer 令牌，Cookie 不够。
        if raw.to_ascii_lowercase().contains("sessionid")
            || raw.to_ascii_lowercase().contains("_tb_token_")
            || raw.to_ascii_lowercase().contains("cookie")
        {
            return Err(Error::auth(
                "阿里云盘 API 需要 access_token（Cookie 不能直接调用云盘接口）：请使用内置浏览器登录自动采集 localStorage.token，或手动粘贴 localStorage.token / localStorage 里 token 的 JSON",
            ));
        }
        return Err(Error::auth(
            "无法解析阿里云盘登录态：需要 access_token（localStorage.token 的 JSON、Bearer 头，或内置浏览器登录）",
        ));
    }

    // 归一化 token_type：缺失时默认 Bearer。
    if s.token_type.trim().is_empty() {
        s.token_type = "Bearer".to_string();
    }
    // 网页端 `x-device-id` 取 Cookie `cna`；缺失时从回传 cookies 里找，再不行本地随机。
    if s.device_id.trim().is_empty() && !s.cookies.trim().is_empty() {
        for part in s.cookies.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim().eq_ignore_ascii_case("cna") && !v.trim().is_empty() {
                    s.device_id = v.trim().to_string();
                    break;
                }
            }
        }
    }
    if s.device_id.trim().is_empty() {
        s.device_id = new_device_id();
    }
    if s.drive_id.is_empty() {
        if !s.backup_drive_id.is_empty() {
            s.drive_id = s.backup_drive_id.clone();
        }
    }
    if s.display_name.trim().is_empty() {
        if !s.nick_name.trim().is_empty() {
            s.display_name = s.nick_name.clone();
        } else if !s.user_name.trim().is_empty() {
            s.display_name = mask_phone(&s.user_name);
        }
    }
    Ok(s)
}

/// 把会话拼成 `Authorization` 头原值（`Bearer <access_token>`）。
pub(crate) fn bearer(s: &Session) -> String {
    let t = if s.token_type.trim().is_empty() {
        "Bearer"
    } else {
        s.token_type.trim()
    };
    format!("{t} {}", s.access_token.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN_JSON: &str = r#"{"access_token":"fake-access-token-1234567890","refresh_token":"fake-refresh-token-0987654321","token_type":"Bearer","expires_in":7200,"user_id":"u12345","default_drive_id":"drive123","nick_name":"测试用户"}"#;

    #[test]
    fn parse_local_storage_token_json() {
        let s = parse_login_input(TOKEN_JSON).unwrap();
        assert_eq!(s.access_token, "fake-access-token-1234567890");
        assert_eq!(s.refresh_token, "fake-refresh-token-0987654321");
        assert_eq!(s.token_type, "Bearer");
        assert_eq!(s.user_id, "u12345");
        assert_eq!(s.drive_id, "drive123");
        assert_eq!(s.nick_name, "测试用户");
        assert_eq!(s.display_name, "测试用户");
    }

    #[test]
    fn parse_camel_case_token_json() {
        let t = r#"{"accessToken":"fake-a","refreshToken":"fake-r","tokenType":"Bearer","userId":"u1","defaultDriveId":"d1"}"#;
        let s = parse_login_input(t).unwrap();
        assert_eq!(s.access_token, "fake-a");
        assert_eq!(s.refresh_token, "fake-r");
        assert_eq!(s.user_id, "u1");
        assert_eq!(s.drive_id, "d1");
        assert_eq!(s.token_type, "Bearer");
    }

    #[test]
    fn parse_browser_dump_json_with_cookies() {
        let dump = r#"{"access_token":"fake-access","refresh_token":"fake-refresh","token_type":"Bearer","user_id":"u1","drive_id":"d1","nick_name":"昵称","phone":"13800001234","cookies":"SESSIONID=fake; _tb_token_=fake","device_id":"dev001"}"#;
        let s = parse_login_input(dump).unwrap();
        assert_eq!(s.access_token, "fake-access");
        assert_eq!(s.drive_id, "d1");
        assert_eq!(s.device_id, "dev001");
        assert_eq!(s.user_name, "13800001234");
        assert_eq!(s.cookies, "SESSIONID=fake; _tb_token_=fake");
        assert_eq!(s.display_name, "昵称");
    }

    #[test]
    fn device_id_falls_back_to_cna_cookie() {
        let dump = r#"{"access_token":"fake-access","refresh_token":"fake-refresh","token_type":"Bearer","user_id":"u1","cookies":"SESSIONID=fake; cna=JCO8I2W8HV8CAXWtUXO7n%2BwN; _tb_token_=fake"}"#;
        let s = parse_login_input(dump).unwrap();
        assert_eq!(s.device_id, "JCO8I2W8HV8CAXWtUXO7n%2BwN");
        // 显式 device_id 优先于 cna
        let dump2 = r#"{"access_token":"fake-access","token_type":"Bearer","device_id":"devtoken","cookies":"cna=fromcookie"}"#;
        let s = parse_login_input(dump2).unwrap();
        assert_eq!(s.device_id, "devtoken");
        // 两者都没有 → 随机生成 32 hex
        let s = parse_login_input(r#"{"access_token":"fake-access","token_type":"Bearer"}"#).unwrap();
        assert_eq!(s.device_id.len(), 32);
    }

    #[test]
    fn parse_nested_token_and_localstorage_dump() {
        let wrapped = r#"{"token":"{\"access_token\":\"fake-a\",\"refresh_token\":\"fake-r\",\"token_type\":\"Bearer\"}"}"#;
        let s = parse_login_input(wrapped).unwrap();
        assert_eq!(s.access_token, "fake-a");
        assert_eq!(s.refresh_token, "fake-r");
        let ls = r#"{"localStorage":{"token":"{\"access_token\":\"fake-a2\",\"refresh_token\":\"fake-r2\"}"}}"#;
        let s = parse_login_input(ls).unwrap();
        assert_eq!(s.access_token, "fake-a2");
        assert_eq!(s.refresh_token, "fake-r2");
    }

    #[test]
    fn parse_bearer_header_and_bare_token() {
        let s = parse_login_input("Authorization: Bearer fake-bearer-token").unwrap();
        assert_eq!(s.access_token, "fake-bearer-token");
        assert_eq!(s.token_type, "Bearer");
        let s = parse_login_input("Bearer fake-bearer-token-2").unwrap();
        assert_eq!(s.access_token, "fake-bearer-token-2");
    }

    #[test]
    fn parse_key_value_text() {
        let text = "access_token=fake-a; refresh_token=fake-r; token_type=Bearer; device_id=dev9; drive_id=d9; phone=13800001234";
        let s = parse_login_input(text).unwrap();
        assert_eq!(s.access_token, "fake-a");
        assert_eq!(s.refresh_token, "fake-r");
        assert_eq!(s.device_id, "dev9");
        assert_eq!(s.drive_id, "d9");
        assert_eq!(s.user_name, "13800001234");
        assert_eq!(s.display_name, "138****1234");
    }

    #[test]
    fn cookie_only_is_rejected_with_clear_hint() {
        let err = parse_login_input("SESSIONID=fake; _tb_token_=fake; cna=abc").unwrap_err();
        assert!(err.is_auth());
        let msg = format!("{err}");
        assert!(msg.contains("access_token"), "msg={msg}");
    }

    #[test]
    fn reject_garbage_and_empty() {
        assert!(parse_login_input("").is_err());
        assert!(parse_login_input("hello world").is_err());
        assert!(parse_login_input("{}").is_err());
        assert!(parse_login_input(r#"{"foo":"bar"}"#).is_err());
    }

    #[test]
    fn bearer_header_uses_token_type() {
        let mut s = Session::default();
        s.access_token = "abc".into();
        s.token_type = "Bearer".into();
        assert_eq!(bearer(&s), "Bearer abc");
        s.token_type = String::new();
        assert_eq!(bearer(&s), "Bearer abc");
        assert_eq!(mask_token("short"), "***");
        assert_eq!(mask_token("fake-access-token-1234567890"), "fake-a…7890");
    }

    #[test]
    fn mask_phone_variants() {
        assert_eq!(mask_phone("13800001234"), "138****1234");
        assert_eq!(mask_phone("not-a-phone"), "not-a-phone");
        assert_eq!(mask_phone("  "), "");
    }

    #[test]
    fn session_save_load_remove_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "wp-alipan-session-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = parse_login_input(TOKEN_JSON).unwrap();
        s.device_id = "dev123".into();
        save(&dir, &s).unwrap();
        let loaded = load(&dir);
        assert_eq!(loaded, s);
        remove(&dir);
        assert!(load(&dir).access_token.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_device_id_shape() {
        let a = new_device_id();
        let b = new_device_id();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
