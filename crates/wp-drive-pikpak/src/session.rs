//! PikPak 登录态解析、验证码签名与持久化。
//!
//! 协议逆向自网页端 bundle（`pikcloud_D8SvsxCC.js` / `pikcloud_ApQfFgLk.js` /
//! `pikcloud_CjxBIcMY.js` 等，2026-12 版本）与内置浏览器真机抓包：
//!
//! * 网页端把登录凭据放在 `localStorage["credentials_YUMx5nI8ZU8Ap8pm"]`：
//!   `{"token_type":"Bearer","access_token":"...","refresh_token":"...",
//!     "expires_in":7200,"sub":"<用户ID>","expires_at":"2026-12-30T18:48:38.368Z"}`；
//! * 设备标识在 `localStorage["deviceid"]`，形如 `wdi10.<32位hex>xxxx…`；接口里的
//!   `x-device-id` 与验证码签名只用其中 32 位 hex（`split(".").pop()` 取前 32 位）；
//! * 业务接口（`api-drive.mypikpak.com`）必须带 `Authorization: Bearer <access_token>` +
//!   `x-captcha-token`；验证码走 `POST user.mypikpak.com/v1/shield/captcha/init`，
//!   其中 `meta.captcha_sign` 由 [`captcha_sign`] 计算（见 [`CAPTCHA_SALTS`]）；
//! * 刷新令牌：`POST user.mypikpak.com/v1/auth/token`
//!   `{client_id, grant_type:"refresh_token", refresh_token}`（无需 client_secret，真机验证）。
//!
//! 支持以下登录输入形态（`login_cookie` / `login_token` 统一解析）：
//!
//! 1. 内置浏览器回传 JSON：`{"credentials": {...}, "deviceid": "wdi10.…", "cookies": "…"}`，
//!    或 `credentials` 直接是 localStorage 里那段 JSON 字符串；
//! 2. 凭据 JSON 原文（`access_token` / `refresh_token` / `sub` / `expires_at` …）；
//! 3. `access_token=...; refresh_token=...; deviceid=...; pp_user_id=...` 形式的键值文本；
//! 4. 单个 access_token（`eyJ…`）或单个 refresh_token（`os.…`）；
//! 5. `Authorization: Bearer …` 头。
//!
//! 解析结果统一为 [`Session`]，保存到 `data_dir/session.json`（仅本机、不提交仓库）。

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// 网页端 OAuth client_id（`pikcloud_C0xrFKNk.js` 里 `OC="YUMx5nI8ZU8Ap8pm"`）。
pub(crate) const CLIENT_ID: &str = "YUMx5nI8ZU8Ap8pm";
/// 验证码签名里的 package_name（web 端 `drive.mypikpak.com`）。
pub(crate) const PACKAGE_NAME: &str = "drive.mypikpak.com";
/// 验证码签名里的 client_version：web 端 bundle 里就是字符串 `undefined`。
pub(crate) const CLIENT_VERSION: &str = "undefined";
/// 验证码签名里的 timestamp：web 端 bundle 里固化的构建期毫秒值（不是当前时间）。
pub(crate) const CAPTCHA_TIMESTAMP: &str = "1798632028566";
/// localStorage 里登录凭据的键名（`credentials_<client_id>`；GUI 内置浏览器采集用）。
#[allow(dead_code)]
pub(crate) const CREDENTIALS_LS_KEY: &str = "credentials_YUMx5nI8ZU8Ap8pm";
/// localStorage 里设备标识的键名（GUI 内置浏览器采集用）。
#[allow(dead_code)]
pub(crate) const DEVICE_ID_LS_KEY: &str = "deviceid";

/// 验证码签名盐值链（`pikcloud_D8SvsxCC.js` 的 `W.algorithms[*].salt`，顺序不可换）。
pub(crate) const CAPTCHA_SALTS: [&str; 10] = [
    "fyZ4+p77W1U4zcWBUwefAIFhFxvADWtT1wzolCxhg9q7etmGUjXr",
    "uSUX02HYJ1IkyLdhINEFcCf7l2",
    "iWt97bqD/qvjIaPXB2Ja5rsBWtQtBZZmaHH2rMR41",
    "3binT1s/5a1pu3fGsN",
    "8YCCU+AIr7pg+yd7CkQEY16lDMwi8Rh4WNp5",
    "DYS3StqnAEKdGddRP8CJrxUSFh",
    "crquW+4",
    "ryKqvW9B9hly+JAymXCIfag5Z",
    "Hr08T/NDTX1oSJfHk90c",
    "i",
];

/// 持久化的 PikPak 会话。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// OAuth access_token（JWT，约 2 小时有效）。
    #[serde(default)]
    pub access_token: String,
    /// OAuth refresh_token（`os.` 开头，用于续期）。
    #[serde(default)]
    pub refresh_token: String,
    /// 令牌类型（固定 `Bearer`）。
    #[serde(default)]
    pub token_type: String,
    /// 用户 ID（JWT 的 `sub`，也是请求头 `x-user-id`；形如 `ap1FAKEUSER`）。
    #[serde(default)]
    pub user_id: String,
    /// 设备 ID（32 位 hex；请求头 `x-device-id` 与验证码签名用）。
    #[serde(default)]
    pub device_id: String,
    /// 设备签名原值（`wdi10.<32位hex>xxxx…`，网页端 `x-device-sign`，留档用）。
    #[serde(default)]
    pub device_sign: String,
    /// 登录账号（邮箱 / 手机号 / 用户名）。
    #[serde(default)]
    pub user_name: String,
    /// 展示名。
    #[serde(default)]
    pub display_name: String,
    /// access_token 过期时间（Unix 秒；0 = 未知）。
    #[serde(default)]
    pub expires_at: i64,
    /// 最近一次保存时间（本地时区文本）。
    #[serde(default)]
    pub saved_at: String,
}

impl Session {
    /// 是否有任意可用令牌。
    pub fn has_any_token(&self) -> bool {
        !self.access_token.trim().is_empty() || !self.refresh_token.trim().is_empty()
    }

    /// access_token 是否已过期/即将过期（留 60 秒余量）。
    pub fn token_expired_soon(&self, now_unix: i64) -> bool {
        self.expires_at > 0 && now_unix + 60 >= self.expires_at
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

// ───────────────────────── 验证码签名 ─────────────────────────

fn md5_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

/// 从设备标识取出 32 位 hex（网页端 `split(".").pop().substring(0, 32)`）。
///
/// `wdi10.<32位hex>xxxx…`、`wdi10.<32位hex>`、裸 `<32位hex>` 都返回同一个 32 位 hex；
/// 取不到合法 32 位 hex 时返回空串。
pub fn device_uuid(device: &str) -> String {
    let t = device.trim();
    if t.is_empty() {
        return String::new();
    }
    let part = t.rsplit('.').next().unwrap_or(t);
    let cut: String = part.chars().take(32).collect();
    if cut.len() == 32 && cut.chars().all(|c| c.is_ascii_hexdigit()) {
        cut.to_ascii_lowercase()
    } else {
        String::new()
    }
}

/// 计算验证码签名（`pikcloud_D8SvsxCC.js` 的 `j(algorithms, S)`）：
///
/// ```text
/// acc = clientId + clientVersion + packageName + deviceUuid + timestamp
/// for salt in CAPTCHA_SALTS: acc = md5_hex(acc + salt)
/// captcha_sign = "1." + acc
/// ```
///
/// 已用本机浏览器缓存里的真实验证码记录比对：设备 `57f5d3d4ec1944119dd4cc625b9dfe87`
/// → `1.3d2a3c066c99d44f45b03e52183944b1`（见单测）。
pub fn captcha_sign(device: &str) -> String {
    let uuid = device_uuid(device);
    let device_part = if uuid.is_empty() {
        device.trim().to_string()
    } else {
        uuid
    };
    let mut acc = format!(
        "{}{}{}{}{}",
        CLIENT_ID, CLIENT_VERSION, PACKAGE_NAME, device_part, CAPTCHA_TIMESTAMP
    );
    for salt in CAPTCHA_SALTS {
        acc = md5_hex(format!("{acc}{salt}").as_bytes());
    }
    format!("1.{acc}")
}

/// 生成新的 32 位 hex 设备 ID（手动令牌登录、未提供设备标识时使用）。
pub fn gen_device_uuid() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// 把设备标识补全：`device_id` 固定为 32 位 hex；`device_sign` 固定为 `wdi10.<id>xxxx…` 形态。
pub(crate) fn normalize_device(s: &mut Session) {
    let uuid = device_uuid(&s.device_id);
    let uuid = if uuid.is_empty() {
        device_uuid(&s.device_sign)
    } else {
        uuid
    };
    let uuid = if uuid.is_empty() {
        gen_device_uuid()
    } else {
        uuid
    };
    s.device_id = uuid.clone();
    if s.device_sign.trim().is_empty() {
        s.device_sign = format!("wdi10.{}{}", uuid, "x".repeat(32));
    }
}

/// 归一化会话字段（登录解析/刷新后调用）。
pub(crate) fn normalize(s: &mut Session) {
    s.access_token = s.access_token.trim().to_string();
    s.refresh_token = s.refresh_token.trim().to_string();
    s.user_id = s.user_id.trim().to_string();
    s.user_name = s.user_name.trim().to_string();
    s.display_name = s.display_name.trim().to_string();
    if s.token_type.trim().is_empty() {
        s.token_type = "Bearer".to_string();
    }
    normalize_device(s);
}

// ───────────────────────── 时间与打码 ─────────────────────────

/// 当前 Unix 秒。
pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 解析时间：RFC3339（`2026-12-30T18:48:38.368Z` / `+08:00`）、常见日期格式、Unix 秒。
pub(crate) fn parse_time(s: &str) -> Option<i64> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
        return Some(dt.timestamp());
    }
    if let Ok(n) = t.parse::<i64>() {
        if n > 1_000_000_000 {
            return Some(n);
        }
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(t, fmt) {
            let off = chrono::FixedOffset::east_opt(8 * 3600)?;
            if let Some(dt) = naive.and_local_timezone(off).single() {
                return Some(dt.timestamp());
            }
        }
    }
    None
}

/// 账号打码：`13800001234@example.com` → `1***4@example.com`；`13800001234` → `138****1234`。
pub(crate) fn mask_account(s: &str) -> String {
    let t = s.trim();
    if let Some((local, domain)) = t.split_once('@') {
        let chars: Vec<char> = local.chars().collect();
        let masked = match chars.len() {
            0 => String::new(),
            1 | 2 => "*".repeat(chars.len()),
            n => format!("{}***{}", chars[0], chars[n - 1]),
        };
        return format!("{masked}@{domain}");
    }
    let chars: Vec<char> = t.chars().collect();
    if chars.len() >= 7 && chars.iter().all(|c| c.is_ascii_digit()) {
        let head: String = chars[..3].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        return format!("{head}****{tail}");
    }
    t.to_string()
}

// ───────────────────────── 登录输入解析 ─────────────────────────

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

fn set_device(s: &mut Session, raw: &str) {
    let t = raw.trim();
    if t.is_empty() {
        return;
    }
    let uuid = device_uuid(t);
    if !uuid.is_empty() {
        s.device_id = uuid;
    }
    if t.starts_with("wdi10.") || t.len() > 32 {
        s.device_sign = t.to_string();
    }
}

fn apply_text(text: &str, s: &mut Session) -> bool {
    let mut any = false;
    let raw = text.trim();
    if raw.is_empty() {
        return false;
    }
    // 单个 JWT / refresh token / Authorization 头
    if !raw.contains('=') && !raw.contains(';') && !raw.contains('\n') && !raw.contains(' ') {
        if raw.starts_with("eyJ") {
            s.access_token = raw.to_string();
            return true;
        }
        if raw.starts_with("os.") {
            s.refresh_token = raw.to_string();
            return true;
        }
    }
    // 去掉 `Cookie:` / `Authorization:` 前缀与 `Bearer ` 前缀（大小写不敏感）
    let mut body = raw.trim();
    for pref in ["cookie:", "authorization:"] {
        if body.len() >= pref.len() && body[..pref.len()].eq_ignore_ascii_case(pref) {
            body = body[pref.len()..].trim();
        }
    }
    if body.len() >= 7 && body[..7].eq_ignore_ascii_case("bearer ") {
        body = body[7..].trim();
    }
    if body.starts_with("eyJ") && !body.contains('=') && !body.contains(';') && !body.contains(' ') {
        s.access_token = body.to_string();
        return true;
    }
    for part in body.split([';', '\n', '&']) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        // 允许 "key: value" 与 "key=value"
        let (raw_k, raw_v) = match part.split_once('=') {
            Some(x) => x,
            None => match part.split_once(':') {
                Some(x) => x,
                None => continue,
            },
        };
        let k = raw_k.trim().to_ascii_lowercase();
        let mut v = unquote(raw_v);
        if v.starts_with("Bearer ") {
            v = v["Bearer ".len()..].trim().to_string();
        }
        if v.is_empty() {
            continue;
        }
        match k.as_str() {
            "access_token" | "accesstoken" | "token" => {
                s.access_token = v;
                any = true;
            }
            "refresh_token" | "refreshtoken" => {
                s.refresh_token = v;
                any = true;
            }
            "token_type" => s.token_type = v,
            "sub" | "user_id" | "userid" | "uid" | "pp_user_id" | "ppuserid" => {
                if s.user_id.is_empty() {
                    s.user_id = v;
                }
                any = true;
            }
            "deviceid" | "device_id" | "devicesign" | "device_sign" => {
                set_device(s, &v);
                any = true;
            }
            "expires_at" | "expiresat" => {
                if let Some(ts) = parse_time(&v) {
                    s.expires_at = ts;
                }
            }
            "expires_in" | "expiresin" => {
                if let Ok(n) = v.parse::<i64>() {
                    if s.expires_at == 0 {
                        s.expires_at = now_unix() + n;
                    }
                }
            }
            "email" | "mail" | "username" | "user_name" => {
                if s.user_name.is_empty() {
                    s.user_name = v;
                }
            }
            "name" | "display_name" | "displayname" | "nickname" => {
                if s.display_name.is_empty() {
                    s.display_name = v;
                }
            }
            _ => {}
        }
    }
    any
}

fn apply_json(v: &Value, s: &mut Session) -> bool {
    let mut any = false;
    let Some(obj) = v.as_object() else {
        if let Value::String(t) = v {
            let t = t.trim();
            if t.starts_with('{') {
                if let Ok(j) = serde_json::from_str::<Value>(t) {
                    return apply_json(&j, s);
                }
            }
        }
        return false;
    };
    // 先展开嵌套容器（credentials 可能是对象，也可能是 JSON 字符串）
    for key in [
        "credentials",
        "credential",
        "login",
        "auth",
        "data",
        "result",
        "user",
        "profile",
    ] {
        if let Some(child) = obj.get(key) {
            match child {
                Value::Object(_) => {
                    if apply_json(child, s) {
                        any = true;
                    }
                }
                Value::String(t) if t.trim_start().starts_with('{') => {
                    if let Ok(j) = serde_json::from_str::<Value>(t.trim()) {
                        if apply_json(&j, s) {
                            any = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    for (k, val) in obj {
        let key = k.to_ascii_lowercase();
        let text = match val {
            Value::String(t) => t.clone(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        let t = unquote(&text);
        if t.is_empty() {
            continue;
        }
        match key.as_str() {
            "access_token" | "accesstoken" => {
                s.access_token = t;
                any = true;
            }
            "refresh_token" | "refreshtoken" => {
                s.refresh_token = t;
                any = true;
            }
            "token_type" => s.token_type = t,
            "sub" | "user_id" | "userid" | "uid" | "pp_user_id" | "ppuserid" => {
                if s.user_id.is_empty() {
                    s.user_id = t;
                }
                any = true;
            }
            "deviceid" | "device_id" | "devicesign" | "device_sign" => {
                set_device(s, &t);
                any = true;
            }
            "expires_at" | "expiresat" => {
                if let Some(ts) = parse_time(&t) {
                    s.expires_at = ts;
                }
            }
            "expires_in" | "expiresin" => {
                if let Ok(n) = t.parse::<i64>() {
                    if s.expires_at == 0 {
                        s.expires_at = now_unix() + n;
                    }
                }
            }
            "email" | "mail" | "username" | "user_name" => {
                if s.user_name.is_empty() {
                    s.user_name = t;
                }
            }
            "name" | "display_name" | "displayname" | "nickname" => {
                if s.display_name.is_empty() {
                    s.display_name = t;
                }
            }
            "cookies" | "__cookies" | "cookie" | "cookietext" => {
                if apply_text(&t, s) {
                    any = true;
                }
            }
            _ => {}
        }
    }
    any
}

/// 解析任意登录输入（见模块注释），返回归一化后的会话。
///
/// 没有 access_token 也没有 refresh_token 时返回 `Error::Auth`（不写半登录态）。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err(Error::auth(
            "PikPak 登录信息为空：请用内置浏览器登录，或粘贴登录态 JSON / access_token",
        ));
    }
    let mut s = Session::default();
    if raw.starts_with('{') || raw.starts_with('[') {
        let v: Value = serde_json::from_str(raw)
            .map_err(|e| Error::auth(format!("PikPak 登录信息不是合法 JSON：{e}")))?;
        apply_json(&v, &mut s);
    } else if raw.starts_with('"') {
        // 被序列化成 JSON 字符串的凭据（localStorage 偶尔会这样存）
        match serde_json::from_str::<String>(raw) {
            Ok(inner) => {
                let t = inner.trim();
                if t.starts_with('{') || t.starts_with('[') {
                    let v: Value = serde_json::from_str(t)
                        .map_err(|e| Error::auth(format!("PikPak 登录信息不是合法 JSON：{e}")))?;
                    apply_json(&v, &mut s);
                } else {
                    apply_text(t, &mut s);
                }
            }
            Err(_) => {
                apply_text(raw, &mut s);
            }
        }
    } else {
        apply_text(raw, &mut s);
    }
    normalize(&mut s);
    if !s.has_any_token() {
        return Err(Error::auth(
            "PikPak 登录信息里没有 access_token / refresh_token：请粘贴浏览器 localStorage 的 credentials_YUMx5nI8ZU8Ap8pm 整段 JSON，或带 access_token 的键值文本",
        ));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL_DEV: &str = "wdi10.57f5d3d4ec1944119dd4cc625b9dfe87xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
    const REAL_UUID: &str = "57f5d3d4ec1944119dd4cc625b9dfe87";
    /// 本机内置浏览器 localStorage 缓存里真实出现的 `captcha_sign`（2026-12-30 抓包比对）。
    const REAL_SIGN: &str = "1.3d2a3c066c99d44f45b03e52183944b1";

    #[test]
    fn captcha_sign_matches_browser_cache() {
        assert_eq!(captcha_sign(REAL_DEV), REAL_SIGN);
        assert_eq!(captcha_sign(REAL_UUID), REAL_SIGN);
        assert_eq!(captcha_sign(&format!("wdi10.{}", REAL_UUID)), REAL_SIGN);
    }

    #[test]
    fn captcha_sign_is_deterministic_and_prefixed() {
        let a = captcha_sign(REAL_UUID);
        let b = captcha_sign(REAL_UUID);
        assert_eq!(a, b);
        assert!(a.starts_with("1."));
        assert_eq!(a.len(), 34);
        assert!(a[2..].chars().all(|c| c.is_ascii_hexdigit()));
        // 换设备 ID 结果必须不同
        assert_ne!(captcha_sign("00000000000000000000000000000000"), a);
    }

    #[test]
    fn device_uuid_extracts_first_32_hex() {
        assert_eq!(device_uuid(REAL_DEV), REAL_UUID);
        assert_eq!(device_uuid(REAL_UUID), REAL_UUID);
        assert_eq!(device_uuid(&format!("wdi10.{}", REAL_UUID)), REAL_UUID);
        assert_eq!(device_uuid(&REAL_UUID.to_uppercase()), REAL_UUID);
        assert!(device_uuid("").is_empty());
        assert!(device_uuid("not-a-device").is_empty());
        assert!(device_uuid("12345").is_empty());
    }

    #[test]
    fn parse_flat_credentials_json() {
        let j = r#"{"token_type":"Bearer","access_token":"eyJfake.access.token","refresh_token":"os.fake-refresh","expires_in":7200,"sub":"ap1FAKEUSER","expires_at":"2026-12-30T18:48:38.368Z"}"#;
        let s = parse_login_input(j).unwrap();
        assert_eq!(s.access_token, "eyJfake.access.token");
        assert_eq!(s.refresh_token, "os.fake-refresh");
        assert_eq!(s.token_type, "Bearer");
        assert_eq!(s.user_id, "ap1FAKEUSER");
        assert_eq!(s.expires_at, 1798656518);
        // 没给设备 ID 时自动生成合法的 32 位 hex
        assert_eq!(s.device_id.len(), 32);
        assert!(s.device_id.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(s.device_sign.starts_with("wdi10."));
        assert!(s.device_sign.ends_with(&"x".repeat(32)));
    }

    #[test]
    fn parse_browser_dump_nested_credentials() {
        let j = r#"{"credentials":{"token_type":"Bearer","access_token":"eyJfake","refresh_token":"os.fake","sub":"ap1U"},"deviceid":"wdi10.57f5d3d4ec1944119dd4cc625b9dfe87xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx","cookies":"pp_user_id=ap1U; pp_locale=zh-CN"}"#;
        let s = parse_login_input(j).unwrap();
        assert_eq!(s.access_token, "eyJfake");
        assert_eq!(s.user_id, "ap1U");
        assert_eq!(s.device_id, REAL_UUID);
        assert!(s.device_sign.starts_with("wdi10."));
    }

    #[test]
    fn parse_credentials_as_json_string() {
        let inner = r#"{"access_token":"eyJinner","refresh_token":"os.inner","sub":"ap1S"}"#;
        let j = serde_json::to_string(inner).unwrap();
        let s = parse_login_input(&j).unwrap();
        assert_eq!(s.access_token, "eyJinner");
        assert_eq!(s.refresh_token, "os.inner");
        assert_eq!(s.user_id, "ap1S");
    }

    #[test]
    fn parse_key_value_text_with_device() {
        let text = "access_token=eyJkv; refresh_token=os.kv; pp_user_id=ap1KV; deviceid=wdi10.57f5d3d4ec1944119dd4cc625b9dfe87xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; email=fake@example.com";
        let s = parse_login_input(text).unwrap();
        assert_eq!(s.access_token, "eyJkv");
        assert_eq!(s.refresh_token, "os.kv");
        assert_eq!(s.user_id, "ap1KV");
        assert_eq!(s.device_id, REAL_UUID);
        assert_eq!(s.user_name, "fake@example.com");
    }

    #[test]
    fn parse_cookie_header_text() {
        // 纯 Cookie（PikPak 的 pp_user_id 等）里没有 OAuth 令牌 → 不算登录
        let text = "Cookie: pp_user_id=ap1C; deviceid=wdi10.57f5d3d4ec1944119dd4cc625b9dfe87xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; pp_locale=zh-CN";
        let e = parse_login_input(text).unwrap_err();
        assert!(e.is_auth(), "{e}");
        // 带令牌的 Cookie 文本 + 设备标识
        let text2 = "Cookie: pp_user_id=ap1C; deviceid=wdi10.57f5d3d4ec1944119dd4cc625b9dfe87xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx; access_token=eyJcookie; refresh_token=os.cookie";
        let s = parse_login_input(text2).unwrap();
        assert_eq!(s.user_id, "ap1C");
        assert_eq!(s.access_token, "eyJcookie");
        assert_eq!(s.refresh_token, "os.cookie");
        assert_eq!(s.device_id, REAL_UUID);
    }

    #[test]
    fn parse_bare_access_token() {
        let s = parse_login_input("eyJhbGciOiJSUzI1NiJ9.payload.sig").unwrap();
        assert_eq!(s.access_token, "eyJhbGciOiJSUzI1NiJ9.payload.sig");
        assert!(s.refresh_token.is_empty());
    }

    #[test]
    fn parse_bare_refresh_token() {
        let s = parse_login_input("os.Q6fakeRefreshToken").unwrap();
        assert_eq!(s.refresh_token, "os.Q6fakeRefreshToken");
        assert!(s.access_token.is_empty());
    }

    #[test]
    fn parse_authorization_header() {
        let s = parse_login_input("Authorization: Bearer eyJfromHeader.sig").unwrap();
        assert_eq!(s.access_token, "eyJfromHeader.sig");
    }

    #[test]
    fn parse_missing_token_is_auth_error() {
        let e = parse_login_input(r#"{"deviceid":"wdi10.57f5d3d4ec1944119dd4cc625b9dfe87xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"}"#).unwrap_err();
        assert!(e.is_auth(), "应返回 Auth 错误：{e}");
        let e = parse_login_input("pp_user_id=ap1C; pp_locale=zh-CN").unwrap_err();
        assert!(e.is_auth());
        let e = parse_login_input("   ").unwrap_err();
        assert!(e.is_auth());
    }

    #[test]
    fn parse_invalid_json_is_auth_error() {
        let e = parse_login_input("{not json").unwrap_err();
        assert!(e.is_auth());
    }

    #[test]
    fn expires_in_becomes_expires_at() {
        let before = now_unix();
        let s = parse_login_input(r#"{"access_token":"eyJx","expires_in":3600}"#).unwrap();
        assert!(s.expires_at >= before + 3600 - 5);
        assert!(s.expires_at <= now_unix() + 3600 + 5);
    }

    #[test]
    fn token_expiry_window() {
        let mut s = Session::default();
        s.expires_at = 1_000_000;
        assert!(!s.token_expired_soon(900_000));
        assert!(s.token_expired_soon(999_950));
        let s0 = Session::default();
        assert!(!s0.token_expired_soon(1_000_000));
    }

    #[test]
    fn mask_account_variants() {
        assert_eq!(mask_account("13800001234@example.com"), "1***4@example.com");
        assert_eq!(mask_account("13800001234"), "138****1234");
        assert_eq!(mask_account("ab@x.com"), "**@x.com");
        assert_eq!(mask_account("nickname"), "nickname");
    }

    #[test]
    fn parse_time_formats() {
        assert_eq!(parse_time("2026-12-30T18:48:38.368Z"), Some(1798656518));
        assert_eq!(parse_time("2026-12-31T00:57:45.791+08:00"), Some(1798649865));
        assert_eq!(parse_time("1798656518"), Some(1798656518));
        assert_eq!(parse_time(""), None);
        assert_eq!(parse_time("-1"), None);
    }

    #[test]
    fn session_save_load_remove_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "wp-pikpak-session-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = parse_login_input("eyJjwt.token").unwrap();
        s.device_id = REAL_UUID.to_string();
        s.user_id = "ap1SAVE".into();
        save(&dir, &s).unwrap();
        let back = load(&dir);
        assert_eq!(back, s);
        assert_eq!(back.user_id, "ap1SAVE");
        remove(&dir);
        assert_eq!(load(&dir), Session::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_fills_defaults() {
        let mut s = parse_login_input("eyJonly").unwrap();
        s.token_type.clear();
        s.device_id.clear();
        s.device_sign.clear();
        normalize(&mut s);
        assert_eq!(s.token_type, "Bearer");
        assert_eq!(s.device_id.len(), 32);
        assert!(s.device_sign.starts_with("wdi10."));
        assert_eq!(device_uuid(&s.device_sign), s.device_id);
    }

    #[test]
    fn gen_device_uuid_is_32_hex() {
        let a = gen_device_uuid();
        let b = gen_device_uuid();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
