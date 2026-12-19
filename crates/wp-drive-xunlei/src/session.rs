//! 迅雷云盘凭证：网页登录态解析、持久化、JWT 解析。
//!
//! 迅雷网页版把登录态写在浏览器 `localStorage` 的
//! `credentials_Xqp0kJBXWhwaTpB6`（子账号为 `...@<sub>`），形如
//! `{"access_token":"…","refresh_token":"…","sub":"…"}`。网页 token 与 App token
//! 不是同一套 OAuth 客户端：刷新必须用网页 `client_id`，走 JSON 且不带
//! `client_secret`。设备 ID 在 `deviceid` Cookie，验证码 token 在
//! `captcha_<client_id>`。

use crate::WEB_CLIENT_ID;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::path::Path;
use wp_core::util::now_ts;
use wp_core::{Error, Result};

/// 固定凭证文件名（位于 `DriveInit.data_dir`）。
pub const CRED_FILE: &str = "凭证.json";
/// access_token 未知有效期时的默认值（12 小时）。
pub const DEFAULT_TTL_SECS: i64 = 12 * 3600;
/// 提前刷新余量。
pub const EXPIRY_MARGIN_SECS: i64 = 60;

/// 落盘的迅雷凭证。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    pub schema: u32,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// 网页侧 device_id（`x-device-id` / `X-Device-Id`）
    #[serde(default)]
    pub device_id: String,
    /// 网页侧验证码 token（`x-captcha-token`）
    #[serde(default)]
    pub captcha_token: String,
    /// 验证码 token 过期时间（Unix 秒）
    #[serde(default)]
    pub captcha_expires_at: i64,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub phone: String,
    #[serde(default)]
    pub email: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub saved_at: i64,
    /// access_token 过期时间（Unix 秒；0 表示未知）
    #[serde(default)]
    pub expires_at: i64,
}

impl Session {
    /// access_token 是否在本地看起来仍有效。
    pub fn access_valid(&self) -> bool {
        if self.access_token.trim().is_empty() {
            return false;
        }
        if self.expires_at <= 0 {
            return true;
        }
        now_ts() + EXPIRY_MARGIN_SECS < self.expires_at
    }

}

pub fn cred_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join(CRED_FILE)
}

/// 读取凭证；不存在/损坏按未登录处理。
pub fn load_credentials(data_dir: &Path) -> Session {
    let path = cred_path(data_dir);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Session::default();
    };
    match serde_json::from_str::<Session>(&text) {
        Ok(s) => s,
        Err(e) => {
            wp_core::log_warn!("迅雷", "凭证文件解析失败，按未登录处理：{e}");
            Session::default()
        }
    }
}

/// 保存凭证：原子写 + Unix 上强制 0600。
pub fn save_credentials(data_dir: &Path, session: &Session) -> Result<()> {
    let mut s = session.clone();
    s.schema = 1;
    let path = cred_path(data_dir);
    let text = serde_json::to_string_pretty(&s)?;
    wp_core::paths::atomic_write(&path, text.as_bytes()).map_err(Error::Io)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn string_field(v: &serde_json::Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(x) = v.get(*k) {
            match x {
                serde_json::Value::String(s) => {
                    if !s.trim().is_empty() {
                        return s.trim().to_string();
                    }
                }
                serde_json::Value::Number(n) => return n.to_string(),
                _ => {}
            }
        }
    }
    String::new()
}

fn parse_time_value(v: &serde_json::Value) -> Option<i64> {
    match v {
        serde_json::Value::Number(n) => {
            let raw = n.as_i64()?;
            if raw > 10_000_000_000 {
                Some(raw / 1000)
            } else {
                Some(raw)
            }
        }
        serde_json::Value::String(s) => {
            let t = s.trim();
            if let Ok(n) = t.parse::<i64>() {
                return Some(if n > 10_000_000_000 { n / 1000 } else { n });
            }
            chrono::DateTime::parse_from_rfc3339(t)
                .ok()
                .map(|d| d.timestamp())
        }
        _ => None,
    }
}

fn apply_captcha_text(out: &mut Session, text: &str) {
    let t = text.trim().trim_matches('"');
    if t.is_empty() {
        return;
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(t) {
        let token = string_field(&v, &["token", "captcha_token", "captchaToken"]);
        if !token.is_empty() {
            out.captcha_token = token;
        }
        if let Some(x) = v.get("expires_at").and_then(parse_time_value) {
            out.captcha_expires_at = x;
        } else if let Some(ms) = v.get("expires_at_ms").and_then(|x| x.as_i64()) {
            out.captcha_expires_at = ms / 1000;
        } else if let Some(secs) = v.get("expires_in").and_then(|x| x.as_i64()) {
            out.captcha_expires_at = now_ts() + secs;
        }
    } else {
        out.captcha_token = t.to_string();
        if out.captcha_expires_at == 0 {
            out.captcha_expires_at = now_ts() + 270;
        }
    }
}

fn parse_cookie_device_id(cookies: &str) -> String {
    for part in cookies.split(';') {
        let p = part.trim();
        let Some(raw) = p.strip_prefix("deviceid=") else {
            continue;
        };
        let decoded = percent_encoding::percent_decode_str(raw)
            .decode_utf8_lossy()
            .to_string();
        let decoded = decoded.trim().trim_matches('"').to_string();
        if decoded.is_empty() {
            continue;
        }
        let d = if decoded.contains('.') && decoded.len() > 32 {
            decoded
                .split('.')
                .nth(1)
                .map(|s| s.chars().take(32).collect::<String>())
                .filter(|s| !s.is_empty())
                .unwrap_or(decoded)
        } else {
            decoded
        };
        return d;
    }
    String::new()
}

fn apply_jwt(out: &mut Session, token: &str) {
    let Some(claims) = decode_jwt_payload(token) else {
        return;
    };
    if out.user_id.is_empty() {
        out.user_id = string_field(&claims, &["sub", "user_id", "uid"]);
    }
    if out.nickname.is_empty() {
        out.nickname = string_field(
            &claims,
            &["nickname", "name", "user_name", "preferred_username", "uname"],
        );
    }
    if out.phone.is_empty() {
        out.phone = string_field(&claims, &["phone_number", "phone", "mobile"]);
    }
    if out.email.is_empty() {
        out.email = string_field(&claims, &["email"]);
    }
    if out.expires_at == 0 {
        out.expires_at = claims
            .get("exp")
            .and_then(parse_time_value)
            .unwrap_or(0);
    }
}

/// 从 JWT 中取 payload（不校验签名，只读元信息）。
pub fn decode_jwt_payload(token: &str) -> Option<serde_json::Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn apply_json(out: &mut Session, v: &serde_json::Value, depth: u32) {
    if depth > 8 {
        return;
    }
    match v {
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return;
            }
            // 可能是被序列化过的 JSON 字符串（localStorage value / 带引号 JSON）。
            if let Ok(inner) = serde_json::from_str::<serde_json::Value>(t) {
                if inner.is_object() || inner.is_array() || inner.is_string() {
                    apply_json(out, &inner, depth + 1);
                    return;
                }
            }
            let unquoted = t.trim_matches('"');
            if !unquoted.is_empty() && out.access_token.is_empty() && out.refresh_token.is_empty() {
                apply_bare_token(out, unquoted);
            }
        }
        serde_json::Value::Array(arr) => {
            for x in arr {
                apply_json(out, x, depth + 1);
            }
        }
        serde_json::Value::Object(map) => {
            // 直接 token 字段（注意 captcha_token 不是 access_token）。
            let access = string_field(v, &["access_token", "accessToken"]);
            if !access.is_empty() && out.access_token.is_empty() {
                out.access_token = access;
            }
            let refresh = string_field(v, &["refresh_token", "refreshToken"]);
            if !refresh.is_empty() && out.refresh_token.is_empty() {
                out.refresh_token = refresh;
            }
            let device = string_field(v, &["device_id", "deviceId", "deviceid"]);
            if !device.is_empty() && out.device_id.is_empty() {
                out.device_id = device;
            }
            let user = string_field(v, &["user_id", "userId", "sub", "uid"]);
            if !user.is_empty() && out.user_id.is_empty() {
                out.user_id = user;
            }
            if out.expires_at == 0 {
                if let Some(x) = map
                    .get("expires_at")
                    .or_else(|| map.get("expiresAt"))
                    .and_then(parse_time_value)
                {
                    out.expires_at = x;
                } else if let Some(secs) = map
                    .get("expires_in")
                    .or_else(|| map.get("expiresIn"))
                    .and_then(|x| x.as_i64())
                    .filter(|x| *x > 0)
                {
                    out.expires_at = now_ts() + secs;
                }
            }
            let nick = string_field(v, &["nickname", "nickName", "name", "username"]);
            if !nick.is_empty() && out.nickname.is_empty() {
                out.nickname = nick;
            }
            let phone = string_field(v, &["phone_number", "phone", "mobile"]);
            if !phone.is_empty() && out.phone.is_empty() {
                out.phone = phone;
            }
            let email = string_field(v, &["email"]);
            if !email.is_empty() && out.email.is_empty() {
                out.email = email;
            }
            if let Some(s) = map.get("cookies").or_else(|| map.get("__cookies")) {
                if let Some(text) = s.as_str() {
                    let d = parse_cookie_device_id(text);
                    if !d.is_empty() && out.device_id.is_empty() {
                        out.device_id = d;
                    }
                }
            }
            if let Some(s) = map.get("__deviceid") {
                if let Some(text) = s.as_str() {
                    let d = parse_cookie_device_id(&format!("deviceid={text}"));
                    if !d.is_empty() && out.device_id.is_empty() {
                        out.device_id = d;
                    }
                }
            }
            // 外层 captcha 映射（{captcha_Xqp...: "..."}）。
            if let Some(c) = map.get("captcha") {
                match c {
                    serde_json::Value::Object(cm) => {
                        for (k, cv) in cm {
                            if k.starts_with("captcha_") || k.starts_with(WEB_CLIENT_ID) {
                                if let Some(text) = cv.as_str() {
                                    apply_captcha_text(out, text);
                                } else {
                                    apply_captcha_text(out, &cv.to_string());
                                }
                            }
                        }
                    }
                    serde_json::Value::String(text) => apply_captcha_text(out, text),
                    _ => {}
                }
            }
            for (k, cv) in map {
                if k.starts_with("captcha_") {
                    if let Some(text) = cv.as_str() {
                        apply_captcha_text(out, text);
                    } else {
                        apply_captcha_text(out, &cv.to_string());
                    }
                } else if k.starts_with("credentials_") {
                    // 只认网页客户端 / 子账号的键；value 可能是 JSON 文本。
                    if k.contains(WEB_CLIENT_ID) {
                        apply_json(out, cv, depth + 1);
                    }
                } else if k == "credentials" {
                    apply_credentials_map(out, cv, depth + 1);
                }
            }
            // 以 JSON 字符串形式嵌套的 credentials。
            if let Some(inner) = map.get("data") {
                if out.access_token.is_empty() && out.refresh_token.is_empty() {
                    apply_json(out, inner, depth + 1);
                }
            }
        }
        _ => {}
    }
}

fn apply_credentials_map(out: &mut Session, v: &serde_json::Value, depth: u32) {
    match v {
        serde_json::Value::Object(map) => {
            // 优先网页 client_id 键；子账号 key 为 credentials_<id>@<sub>。
            let mut chosen: Option<&serde_json::Value> = None;
            for (k, cv) in map {
                if k.starts_with("credentials_") && k.contains(WEB_CLIENT_ID) {
                    chosen = Some(cv);
                    break;
                }
            }
            if let Some(cv) = chosen {
                apply_json(out, cv, depth + 1);
            } else {
                for (_, cv) in map {
                    apply_json(out, cv, depth + 1);
                }
            }
        }
        _ => apply_json(out, v, depth),
    }
}

fn apply_bare_token(out: &mut Session, token: &str) {
    let t = token.trim();
    let t = t
        .strip_prefix("Bearer ")
        .or_else(|| t.strip_prefix("bearer "))
        .unwrap_or(t)
        .trim();
    if t.is_empty() || t == "null" || t == "undefined" {
        return;
    }
    // 刷新令牌常见以 a1. 开头；access_token 是 JWT（三段）。
    if t.starts_with("a1.") {
        if out.refresh_token.is_empty() {
            out.refresh_token = t.to_string();
        }
    } else if out.access_token.is_empty() {
        out.access_token = t.to_string();
    }
}

/// 解析用户粘贴/浏览器捕获的登录态文本。
///
/// 支持：
/// * 整段 localStorage JSON（`credentials_<clientId>` + `captcha_<clientId>` + `cookies`）；
/// * 单个 credentials JSON / 带引号的 JSON 字符串；
/// * 裸 access_token（JWT）或裸 refresh_token（`a1.` 开头）；
/// * `extra` 非空时作为 refresh_token 补充（GUI 当前不传）。
pub fn parse_token_input(text: &str, extra: &str) -> Result<Session> {
    let mut out = Session::default();
    let trimmed = text.trim().trim_start_matches('\u{feff}').trim();
    if !trimmed.is_empty() {
        // 先按 JSON 解析；失败时按带引号 JSON / 裸 token 处理。
        match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(v) => apply_json(&mut out, &v, 0),
            Err(_) => {
                // 可能是只用换行分隔的 key=value 文本，或裸 token。
                let unquoted = trimmed.trim_matches('"');
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(unquoted) {
                    apply_json(&mut out, &v, 0);
                } else {
                    apply_bare_token(&mut out, trimmed);
                }
            }
        }
    }
    if !extra.trim().is_empty() && out.refresh_token.is_empty() {
        apply_bare_token(&mut out, extra.trim());
    }

    if !out.access_token.is_empty() {
        let access = out.access_token.clone();
        apply_jwt(&mut out, &access);
    }
    if !out.refresh_token.is_empty() && out.access_token.is_empty() {
        // 只有 refresh_token 时，后续会先刷新换 access_token；user_id 暂时可能为空。
    }
    if out.client_id.is_empty() {
        out.client_id = WEB_CLIENT_ID.to_string();
    }
    if out.device_id.trim().is_empty() {
        out.device_id = wp_core::util::random_hex(32);
    }
    if out.access_token.is_empty() && out.refresh_token.is_empty() {
        return Err(Error::auth(
            "未在文本中找到迅雷 access_token / refresh_token。请粘贴浏览器 localStorage 中 \
             credentials_Xqp0kJBXWhwaTpB6 的整段 JSON，或内置登录窗口登录后自动导入",
        ));
    }
    out.saved_at = now_ts();
    if out.expires_at <= 0 && !out.access_token.is_empty() {
        out.expires_at = out.saved_at + DEFAULT_TTL_SECS;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn json_with_web(access: &str, refresh: &str) -> String {
        let cred = json!({"access_token": access, "refresh_token": refresh});
        json!({
            "credentials": {
                format!("credentials_{WEB_CLIENT_ID}"): cred.to_string()
            },
            "captcha": {
                format!("captcha_{WEB_CLIENT_ID}"): json!({"token":"cap","expires_at":"2099-01-01T00:00:00Z"}).to_string()
            },
            "cookies": format!("deviceid={}.abcdef", "x")
        })
        .to_string()
    }

    #[test]
    fn parse_full_localstorage_dump() {
        let text = json_with_web("eyJhbGciOiJub25lIn0.eyJzdWIiOiI0NTYifQ.", "a1.refresh");
        let s = parse_token_input(&text, "").expect("应解析成功");
        assert_eq!(s.access_token, "eyJhbGciOiJub25lIn0.eyJzdWIiOiI0NTYifQ.");
        assert_eq!(s.refresh_token, "a1.refresh");
        assert_eq!(s.captcha_token, "cap");
        assert!(s.captcha_expires_at > 0);
        assert_eq!(s.user_id, "456");
    }

    #[test]
    fn parse_bare_tokens() {
        let s = parse_token_input("a1.rawrefresh", "").expect("refresh token");
        assert_eq!(s.refresh_token, "a1.rawrefresh");
        assert!(s.access_token.is_empty());
        assert_eq!(s.device_id.len(), 32);

        let s = parse_token_input("Bearer eyJhbGciOiJub25lIn0.eyJzdWIiOiJ1MSJ9.sig", "")
            .expect("access token");
        assert!(s.access_token.starts_with("eyJ"));
        assert_eq!(s.user_id, "u1");
    }

    #[test]
    fn parse_quoted_json_and_device_cookie() {
        let inner = json!({"access_token":"tok","refresh_token":"rt"}).to_string();
        let quoted = serde_json::to_string(&inner).unwrap();
        let s = parse_token_input(&quoted, "").expect("quoted json");
        assert_eq!(s.access_token, "tok");
        assert_eq!(s.refresh_token, "rt");
        assert_eq!(parse_cookie_device_id("a=1; deviceid=abc.12345678901234567890123456789012"), "12345678901234567890123456789012");
    }

    #[test]
    fn parse_browser_capture_shape() {
        let access = "eyJhbGciOiJub25lIn0.eyJzdWIiOiI0NTYifQ.sig";
        let cred = json!({
            "access_token": access, "refresh_token": "a1.rt", "sub": "456",
            "user_id": "456", "expires_at": "2099-01-01T00:00:00.000Z", "expires_in": 43200
        });
        let text = json!({
            format!("credentials_{WEB_CLIENT_ID}"): cred.to_string(),
            "__cookies": "deviceid=wdi10.0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef; foo=bar"
        })
        .to_string();
        let s = parse_token_input(&text, "").expect("应解析浏览器捕获");
        assert_eq!(s.access_token, access);
        assert_eq!(s.refresh_token, "a1.rt");
        assert_eq!(s.user_id, "456");
        assert_eq!(s.device_id, "0123456789abcdef0123456789abcdef");
        assert_eq!(s.device_id.len(), 32);
        assert!(s.expires_at > now_ts());
    }

    #[test]
    fn empty_input_is_auth_error() {
        let e = parse_token_input("   ", "").unwrap_err();
        assert!(e.is_auth());
    }
}
