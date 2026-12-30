//! PikPak 协议层（`api-drive.mypikpak.com` / `user.mypikpak.com`）。
//!
//! 逆向自网页端 bundle（`drive_6863.b07ea06b.js`、`drive_3960.fe4778e6.js`、
//! `pikcloud_ApQfFgLk.js` 等，2026-12 版本）与内置浏览器真机抓包（2026-12-31）：
//!
//! * 基地址：
//!   - Drive API：`https://api-drive.mypikpak.com/drive/v1`（`E.Sc`）
//!   - 用户 API：`https://user.mypikpak.com`（`E.AS`，如 `/v1/user/me`）
//!   - 会员 API：`https://api-drive.mypikpak.com/vip/v1`（`E.v5`）
//! * 每个业务请求都要 `x-captcha-token`；按 **操作名** 申请：
//!   `POST user.mypikpak.com/v1/shield/captcha/init`
//!   `{"client_id","action":"<METHOD>:<pathname>","device_id":"<32位hex>",
//!     "meta":{"captcha_sign":"1.<签名>","client_version":"undefined",
//!             "package_name":"drive.mypikpak.com","user_id":"<sub>","timestamp":"1798632028566"}}`
//!   → `{"captcha_token":"ck0.…","expires_in":300}`（若返回 `url` 则是浏览器挑战，无法纯接口完成）。
//!   真机验证：`GET:/drive/v1/about`、`GET:/drive/v1/files`、`POST:/drive/v1/files`、
//!   `PATCH:/drive/v1/files/<id>`、`POST:/drive/v1/files:batch*`、`POST:/drive/v1/share` 等均可用；
//! * 请求头：`Authorization: Bearer <access_token>`、`x-user-id: <sub>`、`x-client-id: YUMx5nI8ZU8Ap8pm`、
//!   `x-device-id: <32位hex>`、`x-client-version: 1.0.0`、`x-captcha-token`；
//! * 错误包络：`{"error":"captcha_invalid","error_code":9,"error_description":"验证码无效",...}`；
//!   `error_code=9` / `captcha_invalid`/`captcha_required` → 刷新验证码重试；
//!   `error_code=16` / `unauthenticated` / HTTP 401 → 用 refresh_token 续期后重试一次；
//! * 刷新令牌：`POST user.mypikpak.com/v1/auth/token`
//!   `{"client_id":"YUMx5nI8ZU8Ap8pm","grant_type":"refresh_token","refresh_token":"..."}`
//!   → `{token_type, access_token, refresh_token, expires_in, sub}`（真机验证，无需 client_secret）。

use crate::session::{self, Session};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use wp_core::{Error, Result};

/// 网页端 UA（与内置浏览器一致）。
pub(crate) const WEB_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
/// 用户 API 基地址。
pub(crate) const USER_BASE: &str = "https://user.mypikpak.com";
/// Drive API 基地址（`/drive/v1` 前缀）。
pub(crate) const DRIVE_V1: &str = "https://api-drive.mypikpak.com/drive/v1";
/// 会员 API 基地址（当前会员查询走 `/drive/v1/privilege/vip`；保留常量供协议对照/单测）。
#[allow(dead_code)]
pub(crate) const VIP_V1: &str = "https://api-drive.mypikpak.com/vip/v1";
/// 请求头 `x-client-version`（网页端实际发送 `1.0.0`；与验证码 meta 里的 `undefined` 不同）。
pub(crate) const CLIENT_VERSION_HEADER: &str = "1.0.0";
/// 验证码提前失效的余量（秒）。
const CAPTCHA_SAFETY_SECS: i64 = 20;

/// 当前 Unix 秒。
pub(crate) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 把 JSON 值转字符串（字符串原样、数字/布尔转文本、其余空串）。
pub(crate) fn vstr(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// 截断响应文本，便于报错（不泄露凭据）。
pub(crate) fn snippet(s: &str) -> String {
    let t: String = s.chars().take(200).collect();
    t.replace('\n', " ")
}

/// 构造「解析结果里的 captcha 操作名」：`<METHOD>:<pathname>`（不含 query）。
pub(crate) fn action_for(method: &str, path: &str) -> String {
    let clean = path.split('?').next().unwrap_or(path);
    format!("{}:{}", method.to_ascii_uppercase(), clean)
}

/// 把接口错误包络翻译成统一 `Error`。
pub(crate) fn map_api_error(status: u16, v: &Value, text: &str) -> Error {
    let err = v.get("error").and_then(Value::as_str).unwrap_or("");
    let code = v.get("error_code").and_then(Value::as_i64).unwrap_or(0);
    let desc = v
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or("");
    let detail = v
        .pointer("/details/0/detail")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_auth = status == 401
        || code == 16
        || matches!(
            err,
            "unauthenticated" | "unauthorized" | "invalid_token" | "expired_token"
        );
    if is_auth {
        let why = if desc.is_empty() { err } else { desc };
        return Error::auth(format!(
            "PikPak 登录态失效（{why}）；请重新用内置浏览器登录或更新登录态"
        ));
    }
    let mut msg = if !desc.is_empty() {
        desc.to_string()
    } else if !err.is_empty() {
        err.to_string()
    } else {
        snippet(text)
    };
    if !detail.is_empty() {
        msg.push_str(&format!("（{detail}）"));
    }
    if !err.is_empty() && !desc.is_empty() {
        msg.push_str(&format!(" [{err}]"));
    }
    if code != 0 {
        Error::server(code, format!("PikPak {msg}"))
    } else if status != 0 {
        Error::server(status as i64, format!("PikPak {msg}"))
    } else {
        Error::other(format!("PikPak {msg}"))
    }
}

/// 是否是验证码相关错误（需要刷新验证码重试）。
pub(crate) fn is_captcha_error(v: &Value) -> bool {
    let err = v.get("error").and_then(Value::as_str).unwrap_or("");
    let code = v.get("error_code").and_then(Value::as_i64).unwrap_or(0);
    code == 9 || matches!(err, "captcha_invalid" | "captcha_required")
}

/// `GET /drive/v1/about` 响应 → `(total, used)` 字节数。
pub(crate) fn parse_about_quota(v: &Value) -> Option<(u64, u64)> {
    let q = v.get("quota")?;
    let limit: u64 = vstr(q.get("limit")).parse().ok()?;
    let usage: u64 = vstr(q.get("usage")).parse().unwrap_or(0);
    if limit == 0 && usage == 0 {
        return None;
    }
    Some((limit, usage))
}

/// `GET /drive/v1/privilege/vip` 响应 → 会员文本（未知返回空串）。
pub(crate) fn parse_vip_text(v: &Value) -> String {
    let data = v.get("data").unwrap_or(v);
    let status = vstr(data.get("status"));
    let ty = vstr(data.get("type"));
    let expire = vstr(data.get("expire"));
    if status.eq_ignore_ascii_case("valid") || ty != "novip" && !ty.is_empty() {
        let mut s = "会员".to_string();
        if !ty.is_empty() {
            s.push_str(&format!("（{ty}）"));
        }
        if !expire.is_empty() {
            s.push_str(&format!(" 到期 {expire}"));
        }
        s
    } else if status.eq_ignore_ascii_case("invalid") || ty == "novip" {
        "普通用户".to_string()
    } else {
        String::new()
    }
}

/// PikPak API 客户端（会话 + 验证码缓存 + 自动续期）。
pub(crate) struct Api {
    pub data_dir: PathBuf,
    pub http: reqwest::Client,
    session: Mutex<Session>,
    /// 操作名 → (captcha_token, 过期 Unix 秒)。
    captcha: Mutex<HashMap<String, (String, i64)>>,
    /// 串行化 token 刷新，避免并发重复刷新。
    refresh_gate: tokio::sync::Mutex<()>,
}

impl Api {
    pub fn new(data_dir: PathBuf, http: reqwest::Client) -> Self {
        let s = session::load(&data_dir);
        Self {
            data_dir,
            http,
            session: Mutex::new(s),
            captcha: Mutex::new(HashMap::new()),
            refresh_gate: tokio::sync::Mutex::new(()),
        }
    }

    pub fn snapshot(&self) -> Session {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 替换会话并落盘（登录时调用）；清空验证码缓存。
    pub fn replace_session(&self, mut s: Session) -> Result<()> {
        session::normalize(&mut s);
        session::save(&self.data_dir, &s)?;
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = s;
        self.captcha
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(())
    }

    /// 回填用户 ID / 账号信息到会话（不触发验证码缓存清空）。
    ///
    /// 手工粘贴裸 access_token 时 `sub` 可能缺失；`/v1/user/me` 返回后补上，
    /// 保证后续 `x-user-id` 与验证码 `meta.user_id` 正确。
    pub fn update_identity(&self, user_id: &str, user_name: &str, display_name: &str) {
        let mut s = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        if !user_id.trim().is_empty() && s.user_id != user_id.trim() {
            s.user_id = user_id.trim().to_string();
            changed = true;
        }
        if !user_name.trim().is_empty() && s.user_name.trim().is_empty() {
            s.user_name = user_name.trim().to_string();
            changed = true;
        }
        if !display_name.trim().is_empty() && s.display_name.trim().is_empty() {
            s.display_name = display_name.trim().to_string();
            changed = true;
        }
        if changed {
            let _ = session::save(&self.data_dir, &s);
        }
    }

    /// 清空本地会话（退出登录只清本地）。
    pub fn clear(&self) -> Result<()> {
        session::remove(&self.data_dir);
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Session::default();
        self.captcha
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        Ok(())
    }

    fn device_uuid_of(s: &Session) -> String {
        let u = session::device_uuid(&s.device_id);
        if u.is_empty() {
            session::device_uuid(&s.device_sign)
        } else {
            u
        }
    }

    /// 取（或申请）某个操作名的验证码令牌。
    pub async fn ensure_captcha(&self, action: &str) -> Result<String> {
        let now = now_unix();
        {
            let cache = self.captcha.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((tok, exp)) = cache.get(action) {
                if *exp > now {
                    return Ok(tok.clone());
                }
            }
        }
        let s = self.snapshot();
        let duuid = Self::device_uuid_of(&s);
        if duuid.is_empty() {
            return Err(Error::auth(
                "PikPak 会话缺少设备 ID，请重新用内置浏览器登录",
            ));
        }
        let body = captcha_init_body(action, &duuid, &s.user_id);
        let url = format!("{USER_BASE}/v1/shield/captcha/init");
        let resp = self
            .http
            .post(&url)
            .header("x-client-id", session::CLIENT_ID)
            .header("x-device-id", &duuid)
            .header("x-client-version", CLIENT_VERSION_HEADER)
            .header("accept-language", "zh-CN")
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if let Some(tok) = v.get("captcha_token").and_then(Value::as_str) {
            if !tok.is_empty() {
                let ttl = v
                    .get("expires_in")
                    .and_then(Value::as_i64)
                    .unwrap_or(300)
                    .max(1);
                let exp = now_unix() + ttl - CAPTCHA_SAFETY_SECS;
                self.captcha
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(action.to_string(), (tok.to_string(), exp));
                return Ok(tok.to_string());
            }
        }
        if v.get("url")
            .and_then(Value::as_str)
            .map(|u| !u.is_empty())
            .unwrap_or(false)
        {
            return Err(Error::other(
                "PikPak 要求完成浏览器验证码挑战（shield 返回了 url）；请稍后重试，或在程序内用内置浏览器重新登录",
            ));
        }
        Err(map_api_error(status, &v, &text))
    }

    /// 用 refresh_token 续期；成功返回 `Ok(true)`。
    ///
    /// 令牌仍有效（>120 秒）且 access_token 非空时直接返回 `Ok(true)`（并发防抖）。
    pub async fn refresh(&self) -> Result<bool> {
        let _gate = self.refresh_gate.lock().await;
        let s = self.snapshot();
        if s.refresh_token.trim().is_empty() {
            return Ok(false);
        }
        if !s.access_token.trim().is_empty() && s.expires_at > now_unix() + 120 {
            return Ok(true);
        }
        let duuid = Self::device_uuid_of(&s);
        let body = refresh_body(&s.refresh_token);
        let url = format!("{USER_BASE}/v1/auth/token");
        let resp = self
            .http
            .post(&url)
            .header("x-client-id", session::CLIENT_ID)
            .header("x-device-id", &duuid)
            .header("x-client-version", CLIENT_VERSION_HEADER)
            .header("accept-language", "zh-CN")
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let new_tok = vstr(v.get("access_token"));
        if new_tok.is_empty() {
            return Err(map_api_error(status, &v, &text));
        }
        let mut ns = s.clone();
        apply_token_response(&mut ns, &v);
        session::normalize(&mut ns);
        session::save(&self.data_dir, &ns)?;
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = ns;
        Ok(true)
    }

    /// 发一个请求并处理错误/验证码/续期重试。
    ///
    /// * `url`：完整 URL（含 query）；
    /// * `action`：验证码操作名（空串 = 不需要验证码，如 `/v1/user/me`）；
    /// * `with_auth`：是否带 `Authorization` / `x-user-id`。
    pub async fn request_raw(
        &self,
        method: &str,
        url: &str,
        action: &str,
        body: Option<&Value>,
        with_auth: bool,
    ) -> Result<Value> {
        let mut refreshed = false;
        let mut captcha_retried = false;
        loop {
            if with_auth {
                let s0 = self.snapshot();
                if !s0.has_any_token() {
                    return Err(Error::auth(
                        "PikPak 未登录：请使用内置浏览器登录，或导入登录态 JSON / access_token",
                    ));
                }
                let need_refresh = s0.access_token.trim().is_empty()
                    || (s0.token_expired_soon(now_unix()) && !s0.refresh_token.trim().is_empty());
                if need_refresh && !s0.refresh_token.trim().is_empty() {
                    if !refreshed {
                        refreshed = true;
                        self.refresh().await?;
                    }
                }
            }
            let s = self.snapshot();
            let duuid = Self::device_uuid_of(&s);
            let captcha_tok = if action.is_empty() {
                String::new()
            } else {
                self.ensure_captcha(action).await?
            };
            let m = match method.to_ascii_uppercase().as_str() {
                "POST" => reqwest::Method::POST,
                "PATCH" => reqwest::Method::PATCH,
                "PUT" => reqwest::Method::PUT,
                "DELETE" => reqwest::Method::DELETE,
                _ => reqwest::Method::GET,
            };
            let mut rb = self
                .http
                .request(m, url)
                .header("accept-language", "zh-CN")
                .header("content-type", "application/json")
                .header("x-client-id", session::CLIENT_ID)
                .header("x-client-version", CLIENT_VERSION_HEADER);
            if !duuid.is_empty() {
                rb = rb.header("x-device-id", &duuid);
            }
            if with_auth {
                rb = rb
                    .header("authorization", format!("Bearer {}", s.access_token))
                    .header("x-user-id", &s.user_id);
            }
            if !captcha_tok.is_empty() {
                rb = rb.header("x-captcha-token", captcha_tok);
            }
            if let Some(b) = body {
                rb = rb.json(b);
            }
            let resp = rb.send().await.map_err(wp_net::net_err)?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if status == 204 || text.trim().is_empty() {
                if status >= 400 {
                    return Err(Error::server(status as i64, "PikPak 接口返回空响应"));
                }
                return Ok(Value::Null);
            }
            let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let has_err = v.get("error").is_some() || v.get("error_code").is_some();
            if has_err || status >= 400 {
                if !captcha_retried && is_captcha_error(&v) {
                    self.captcha
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(action);
                    captcha_retried = true;
                    continue;
                }
                let err = v.get("error").and_then(Value::as_str).unwrap_or("");
                let code = v.get("error_code").and_then(Value::as_i64).unwrap_or(0);
                let auth_fail = status == 401
                    || code == 16
                    || matches!(
                        err,
                        "unauthenticated" | "unauthorized" | "invalid_token" | "expired_token"
                    );
                if with_auth && !refreshed && auth_fail && !s.refresh_token.trim().is_empty() {
                    refreshed = true;
                    if self.refresh().await? {
                        continue;
                    }
                }
                return Err(map_api_error(status, &v, &text));
            }
            return Ok(v);
        }
    }

    /// Drive API GET：`path` 形如 `"/files?..."`（含 query）。
    pub async fn drive_get(&self, path: &str) -> Result<Value> {
        let url = format!("{DRIVE_V1}{path}");
        let action = action_for("GET", &format!("/drive/v1{path}"));
        self.request_raw("GET", &url, &action, None, true).await
    }

    /// Drive API POST。
    pub async fn drive_post(&self, path: &str, body: &Value) -> Result<Value> {
        let url = format!("{DRIVE_V1}{path}");
        let action = action_for("POST", &format!("/drive/v1{path}"));
        self.request_raw("POST", &url, &action, Some(body), true).await
    }

    /// Drive API PATCH。
    pub async fn drive_patch(&self, path: &str, body: &Value) -> Result<Value> {
        let url = format!("{DRIVE_V1}{path}");
        let action = action_for("PATCH", &format!("/drive/v1{path}"));
        self.request_raw("PATCH", &url, &action, Some(body), true).await
    }

    /// 任意绝对 URL 的 GET（带登录态；`action_path` 形如 `"/drive/v1/files"`）。
    pub async fn get_abs(&self, url: &str, action_path: &str) -> Result<Value> {
        let action = if action_path.is_empty() {
            String::new()
        } else {
            action_for("GET", action_path)
        };
        self.request_raw("GET", url, &action, None, true).await
    }

    /// 用户 API GET（`GET /v1/user/me` 不需要验证码，真机验证）。
    pub async fn user_get(&self, path: &str) -> Result<Value> {
        let url = format!("{USER_BASE}{path}");
        self.request_raw("GET", &url, "", None, true).await
    }
}

/// 构造 `POST /v1/shield/captcha/init` 的请求体。
pub(crate) fn captcha_init_body(action: &str, device_uuid: &str, user_id: &str) -> Value {
    serde_json::json!({
        "client_id": session::CLIENT_ID,
        "action": action,
        "device_id": device_uuid,
        "meta": {
            "captcha_sign": session::captcha_sign(device_uuid),
            "client_version": session::CLIENT_VERSION,
            "package_name": session::PACKAGE_NAME,
            "user_id": user_id,
            "timestamp": session::CAPTCHA_TIMESTAMP,
        }
    })
}

/// 构造 `POST /v1/auth/token`（refresh_token 模式）的请求体。
pub(crate) fn refresh_body(refresh_token: &str) -> Value {
    serde_json::json!({
        "client_id": session::CLIENT_ID,
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
    })
}

/// 把 `/v1/auth/token` 或 `/v1/auth/signin` 的响应合并进会话。
pub(crate) fn apply_token_response(s: &mut Session, v: &Value) {
    let at = vstr(v.get("access_token"));
    if !at.is_empty() {
        s.access_token = at;
    }
    let rt = vstr(v.get("refresh_token"));
    if !rt.is_empty() {
        s.refresh_token = rt;
    }
    let tt = vstr(v.get("token_type"));
    if !tt.is_empty() {
        s.token_type = tt;
    }
    let sub = vstr(v.get("sub"));
    if !sub.is_empty() {
        s.user_id = sub;
    }
    if let Some(exp) = v.get("expires_in").and_then(Value::as_i64) {
        s.expires_at = now_unix() + exp;
    }
    let exp_at = vstr(v.get("expires_at"));
    if !exp_at.is_empty() {
        if let Some(ts) = session::parse_time(&exp_at) {
            s.expires_at = ts;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_for_strips_query_and_normalises_method() {
        assert_eq!(
            action_for("get", "/drive/v1/files?parent_id=&limit=100"),
            "GET:/drive/v1/files"
        );
        assert_eq!(
            action_for("POST", "/drive/v1/files:batchTrash"),
            "POST:/drive/v1/files:batchTrash"
        );
        assert_eq!(
            action_for("PATCH", "/drive/v1/files/VPA6sAbc"),
            "PATCH:/drive/v1/files/VPA6sAbc"
        );
    }

    #[test]
    fn captcha_init_body_matches_captured_shape() {
        let b = captcha_init_body("GET:/drive/v1/about", "57f5d3d4ec1944119dd4cc625b9dfe87", "ap1FAKE");
        assert_eq!(b["client_id"], "YUMx5nI8ZU8Ap8pm");
        assert_eq!(b["action"], "GET:/drive/v1/about");
        assert_eq!(b["device_id"], "57f5d3d4ec1944119dd4cc625b9dfe87");
        assert_eq!(b["meta"]["captcha_sign"], "1.3d2a3c066c99d44f45b03e52183944b1");
        assert_eq!(b["meta"]["client_version"], "undefined");
        assert_eq!(b["meta"]["package_name"], "drive.mypikpak.com");
        assert_eq!(b["meta"]["user_id"], "ap1FAKE");
        assert_eq!(b["meta"]["timestamp"], "1798632028566");
    }

    #[test]
    fn refresh_body_shape() {
        let b = refresh_body("os.fake-refresh");
        assert_eq!(b["client_id"], "YUMx5nI8ZU8Ap8pm");
        assert_eq!(b["grant_type"], "refresh_token");
        assert_eq!(b["refresh_token"], "os.fake-refresh");
        assert!(b.get("client_secret").is_none());
    }

    #[test]
    fn map_error_auth_variants() {
        let v = serde_json::json!({"error":"unauthenticated","error_code":16,"error_description":"未登录"});
        assert!(map_api_error(401, &v, "").is_auth());
        let v2 = serde_json::json!({"error":"invalid_argument","error_code":3,"error_description":"请求参数错误","details":[{"@type":"x","detail":"upload type error"}]});
        let e = map_api_error(400, &v2, "");
        assert!(!e.is_auth());
        let s = e.to_string();
        assert!(s.contains("请求参数错误"), "{s}");
        assert!(s.contains("upload type error"), "{s}");
        assert!(s.contains("invalid_argument"), "{s}");
    }

    #[test]
    fn map_error_own_share_restore() {
        let v = serde_json::json!({"error":"file_restore_own","error_code":9,"error_description":"不允许转存自己的文件或文件夹"});
        let e = map_api_error(400, &v, "");
        assert!(e.to_string().contains("不允许转存自己的文件或文件夹"));
    }

    #[test]
    fn captcha_error_detection() {
        assert!(is_captcha_error(&serde_json::json!({"error":"captcha_invalid","error_code":9})));
        assert!(is_captcha_error(&serde_json::json!({"error":"captcha_required"})));
        assert!(!is_captcha_error(&serde_json::json!({"error":"file_not_found","error_code":5})));
        assert!(!is_captcha_error(&Value::Null));
    }

    #[test]
    fn parse_about_quota_bytes() {
        let v = serde_json::json!({"kind":"drive#about","quota":{"kind":"drive#quota","limit":"6442450944","usage":"12893054","usage_in_trash":"0","is_unlimited":false}});
        assert_eq!(parse_about_quota(&v), Some((6442450944, 12893054)));
        let empty = serde_json::json!({"quota":{"limit":"0","usage":"0"}});
        assert_eq!(parse_about_quota(&empty), None);
        assert_eq!(parse_about_quota(&serde_json::json!({})), None);
    }

    #[test]
    fn parse_vip_text_variants() {
        let novip = serde_json::json!({"data":{"status":"invalid","type":"novip","expire":"2026-10-07T18:39:02+08:00"}});
        assert_eq!(parse_vip_text(&novip), "普通用户");
        let vip = serde_json::json!({"data":{"status":"valid","type":"premium","expire":"2027-01-01T00:00:00+08:00"}});
        let t = parse_vip_text(&vip);
        assert!(t.contains("会员"), "{t}");
        assert!(t.contains("premium"), "{t}");
        assert_eq!(parse_vip_text(&serde_json::json!({})), "");
    }

    #[test]
    fn apply_token_response_merges_fields() {
        let mut s = Session::default();
        s.refresh_token = "os.old".into();
        let before = now_unix();
        apply_token_response(
            &mut s,
            &serde_json::json!({"token_type":"Bearer","access_token":"eyJnew","refresh_token":"os.new","expires_in":7200,"sub":"ap1NEW"}),
        );
        assert_eq!(s.access_token, "eyJnew");
        assert_eq!(s.refresh_token, "os.new");
        assert_eq!(s.token_type, "Bearer");
        assert_eq!(s.user_id, "ap1NEW");
        assert!(s.expires_at >= before + 7195);
        // 响应缺 refresh_token 时保留旧值
        let mut s2 = Session::default();
        s2.refresh_token = "os.keep".into();
        apply_token_response(&mut s2, &serde_json::json!({"access_token":"eyJ2","expires_in":60}));
        assert_eq!(s2.refresh_token, "os.keep");
    }

    #[test]
    fn vstr_and_snippet() {
        assert_eq!(vstr(Some(&Value::String("x".into()))), "x");
        assert_eq!(vstr(Some(&serde_json::json!(123))), "123");
        assert_eq!(vstr(Some(&Value::Bool(true))), "true");
        assert_eq!(vstr(None), "");
        let long = "a".repeat(500);
        let s = snippet(&long);
        assert_eq!(s.chars().count(), 200);
        assert!(!snippet("a\nb").contains('\n'));
    }
}
