//! 迅雷云盘 API 请求层。
//!
//! * 网页版 Bearer access_token + 网页 client_id 刷新（JSON，不带 secret）
//! * 请求头：`X-Device-Id` / `X-Client-Version` / `X-Captcha-Token` + `Authorization`
//! * `unauthenticated` / 401：刷新 token 后重试一次
//! * `captcha_invalid`：用网页 9 盐签名重新 init 后重试一次

use crate::session::{self, Session};
use crate::{
    AUTH_BASE, DESKTOP_SEC_CH_UA, DESKTOP_SEC_CH_UA_MOBILE, DESKTOP_SEC_CH_UA_PLATFORM, DESKTOP_UA,
    API_CLIENT_VERSION, PAN_BASE, WEB_CAPTCHA_SALTS, WEB_CLIENT_ID, WEB_CLIENT_VERSION,
    WEB_PACKAGE_NAME, WEB_UA, SEARCH_BASE,
};
use md5::{Digest, Md5};
use reqwest::{Client, Method};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use wp_core::util::now_ts;
use wp_core::{Error, Result};

#[derive(Clone)]
pub struct Api {
    pub http: Client,
    pub data_dir: Arc<PathBuf>,
    session: Arc<Mutex<Session>>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
    persist: bool,
}

impl Api {
    pub fn new(data_dir: PathBuf, http: Client) -> Self {
        let s = session::load_credentials(&data_dir);
        Self {
            http,
            data_dir: Arc::new(data_dir),
            session: Arc::new(Mutex::new(s)),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            persist: true,
        }
    }

    /// 用给定凭证构造临时 API（用于登录前验证；`persist=false` 不写盘）。
    pub fn clone_with_session(&self, s: Session, persist: bool) -> Self {
        Self {
            http: self.http.clone(),
            data_dir: self.data_dir.clone(),
            session: Arc::new(Mutex::new(s)),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
            persist,
        }
    }

    pub fn snapshot(&self) -> Session {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn update<F: FnOnce(&mut Session)>(&self, f: F) -> Result<Session> {
        let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard);
        if self.persist {
            session::save_credentials(&self.data_dir, &guard)?;
        }
        Ok(guard.clone())
    }

    /// 整份替换凭证（登录/退出时用）。
    pub fn replace_session(&self, s: Session) -> Result<()> {
        self.update(|cur| {
            *cur = s.clone();
        })?;
        Ok(())
    }

    pub fn clear(&self) -> Result<()> {
        self.replace_session(Session::default())
    }

    /// 确保拿到可用的 access_token（必要时用 refresh_token 刷新）。
    pub async fn ensure_access(&self) -> Result<String> {
        let s = self.snapshot();
        if s.access_valid() {
            return Ok(s.access_token);
        }
        self.refresh_access(None).await
    }

    /// 刷新 access_token。`failed_access` 是刚被服务端拒绝的旧 token；
    /// 若进入锁后发现在此期间已被别的请求刷新，则直接复用，避免 refresh_token 被消费两次。
    pub async fn refresh_access(&self, failed_access: Option<&str>) -> Result<String> {
        let _guard = self.refresh_lock.lock().await;
        let s = self.snapshot();
        if let Some(failed) = failed_access {
            if !s.access_token.is_empty()
                && s.access_token != failed
                && s.access_valid()
            {
                return Ok(s.access_token);
            }
        } else if s.access_valid() {
            return Ok(s.access_token);
        }
        if s.refresh_token.trim().is_empty() {
            return Err(Error::auth(
                "迅雷登录凭据已过期且没有 refresh_token，请重新登录（或粘贴新的登录态 JSON）",
            ));
        }
        let device = if s.device_id.trim().is_empty() {
            wp_core::util::random_hex(32)
        } else {
            s.device_id.clone()
        };
        let body = json!({
            "grant_type": "refresh_token",
            "client_id": if s.client_id.trim().is_empty() { WEB_CLIENT_ID } else { s.client_id.as_str() },
            "refresh_token": s.refresh_token,
        });
        let resp = self
            .http
            .post(format!("{AUTH_BASE}/v1/auth/token"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("X-Device-Id", &device)
            .header("X-Client-Id", WEB_CLIENT_ID)
            .header("Origin", "https://pan.xunlei.com")
            .header("Referer", "https://pan.xunlei.com/")
            .header(reqwest::header::USER_AGENT, DESKTOP_UA)
            .header("Sec-Ch-Ua", DESKTOP_SEC_CH_UA)
            .header("Sec-Ch-Ua-Mobile", DESKTOP_SEC_CH_UA_MOBILE)
            .header("Sec-Ch-Ua-Platform", DESKTOP_SEC_CH_UA_PLATFORM)
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::network(format!("刷新迅雷令牌请求失败：{e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| Error::network(format!("读取刷新迅雷令牌响应失败：{e}")))?;
        let v: Option<Value> = serde_json::from_str(&text).ok();
        let access = v
            .as_ref()
            .and_then(|x| {
                field_str(x, &["access_token", "accessToken"])
            })
            .unwrap_or_default();
        let refresh = v
            .as_ref()
            .and_then(|x| field_str(x, &["refresh_token", "refreshToken"]))
            .unwrap_or_default();
        if !status.is_success() || access.is_empty() {
            let detail = response_detail(&v, &text);
            return Err(Error::auth(format!(
                "迅雷登录已过期，刷新令牌失败（HTTP {}）：{detail}",
                status.as_u16()
            )));
        }
        let expires_in = v
            .as_ref()
            .and_then(|x| x.get("expires_in").or_else(|| x.get("expiresIn")))
            .and_then(value_i64)
            .unwrap_or(session::DEFAULT_TTL_SECS)
            .max(60);
        let now = now_ts();
        let mut claims_user = String::new();
        let mut claims_nick = String::new();
        let mut claims_phone = String::new();
        let mut claims_email = String::new();
        if let Some(claims) = session::decode_jwt_payload(&access) {
            claims_user = field_str(&claims, &["sub", "user_id", "uid"]).unwrap_or_default();
            claims_nick = field_str(
                &claims,
                &["nickname", "name", "user_name", "preferred_username"],
            )
            .unwrap_or_default();
            claims_phone = field_str(&claims, &["phone_number", "phone", "mobile"]).unwrap_or_default();
            claims_email = field_str(&claims, &["email"]).unwrap_or_default();
        }
        let updated = self.update(|cur| {
            cur.access_token = access;
            if !refresh.is_empty() {
                cur.refresh_token = refresh;
            }
            cur.device_id = device.clone();
            cur.expires_at = now + expires_in;
            if cur.user_id.is_empty() && !claims_user.is_empty() {
                cur.user_id = claims_user;
            }
            if cur.nickname.is_empty() && !claims_nick.is_empty() {
                cur.nickname = claims_nick;
            }
            if cur.phone.is_empty() && !claims_phone.is_empty() {
                cur.phone = claims_phone;
            }
            if cur.email.is_empty() && !claims_email.is_empty() {
                cur.email = claims_email;
            }
            cur.saved_at = now;
            if cur.client_id.is_empty() {
                cur.client_id = WEB_CLIENT_ID.to_string();
            }
        })?;
        Ok(updated.access_token)
    }

    /// 已缓存的、看起来未过期的验证码 token。
    fn usable_captcha(&self) -> Option<String> {
        let s = self.snapshot();
        if s.captcha_token.trim().is_empty() {
            return None;
        }
        if s.captcha_expires_at > 0 && s.captcha_expires_at <= now_ts() + 5 {
            return None;
        }
        Some(s.captcha_token)
    }

    /// 用网页版 9 盐签名换取新的 captcha_token。
    pub async fn init_captcha(&self, action: &str) -> Result<String> {
        let s = self.snapshot();
        let device = if s.device_id.trim().is_empty() {
            wp_core::util::random_hex(32)
        } else {
            s.device_id.clone()
        };
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let sign = web_captcha_sign(&device, ts);
        let body = json!({
            "client_id": WEB_CLIENT_ID,
            "action": action,
            "device_id": device,
            "meta": {
                "username": "",
                "phone_number": "",
                "email": "",
                "package_name": WEB_PACKAGE_NAME,
                "client_version": WEB_CLIENT_VERSION,
                "captcha_sign": sign,
                "timestamp": ts.to_string(),
                "user_id": s.user_id,
            }
        });
        let resp = self
            .http
            .post(format!("{AUTH_BASE}/v1/shield/captcha/init"))
            .header(reqwest::header::ACCEPT, "*/*")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("Origin", "https://pan.xunlei.com")
            .header("Referer", "https://pan.xunlei.com/")
            .header(reqwest::header::USER_AGENT, WEB_UA)
            .header("X-Device-Id", &device)
            .header("X-Client-Id", WEB_CLIENT_ID)
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::network(format!("初始化迅雷验证码失败：{e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| Error::network(format!("读取迅雷验证码响应失败：{e}")))?;
        let v: Option<Value> = serde_json::from_str(&text).ok();
        let token = v
            .as_ref()
            .and_then(|x| field_str(x, &["captcha_token", "captchaToken", "token"]))
            .unwrap_or_default();
        if !status.is_success() || token.is_empty() {
            let detail = response_detail(&v, &text);
            return Err(Error::other(format!(
                "初始化迅雷验证码失败（HTTP {}）：{detail}",
                status.as_u16()
            )));
        }
        let ttl = v
            .as_ref()
            .and_then(|x| x.get("expires_in").and_then(value_i64))
            .unwrap_or(300)
            .max(60);
        // 与网页一致：提前 30 秒视为过期。
        let now = now_ts();
        self.update(|cur| {
            cur.captcha_token = token.clone();
            cur.captcha_expires_at = now + (ttl - 30).max(30);
            cur.device_id = device.clone();
            cur.saved_at = now;
        })?;
        Ok(token)
    }

    pub async fn get(
        &self,
        path: &str,
        query: &[(String, String)],
        action: &str,
    ) -> Result<Value> {
        self.request(Method::GET, path, query, None, action).await
    }

    pub async fn post(&self, path: &str, body: Value, action: &str) -> Result<Value> {
        self.request(Method::POST, path, &[], Some(body), action).await
    }

    pub async fn patch(&self, path: &str, body: Value, action: &str) -> Result<Value> {
        self.request(Method::PATCH, path, &[], Some(body), action).await
    }

    /// 取用户资料（昵称/手机号/邮箱/会员）。失败不影响主流程，由调用方 best-effort。
    pub async fn user_me(&self) -> Result<Value> {
        let access = self.ensure_access().await?;
        let s = self.snapshot();
        let resp = self
            .http
            .get(format!("{AUTH_BASE}/v1/user/me"))
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, WEB_UA)
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {access}"))
            .header("X-Device-Id", &s.device_id)
            .header("X-Client-Id", WEB_CLIENT_ID)
            .header("X-Client-Version", WEB_CLIENT_VERSION)
            .send()
            .await
            .map_err(|e| Error::network(format!("读取迅雷用户资料失败：{e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| Error::network(format!("读取迅雷用户资料响应失败：{e}")))?;
        if !status.is_success() {
            return Err(Error::server(
                status.as_u16() as i64,
                format!("迅雷用户资料接口 HTTP {}：{}", status.as_u16(), snippet(&text, 200)),
            ));
        }
        serde_json::from_str::<Value>(&text)
            .map_err(|e| Error::other(format!("迅雷用户资料不是合法 JSON：{e}")))
    }

    /// 全局搜索：`GET /xlppc.searcher.api/drive_file_search`。
    ///
    /// `keyword` 为空串可配合 `category` 做分类浏览；返回原始响应
    /// （`Files` / `NextPageToken` / `TotalCount`）。
    pub async fn search(
        &self,
        keyword: &str,
        category: Option<&str>,
        limit: usize,
        page_token: &str,
    ) -> Result<Value> {
        let mut access = self.ensure_access().await?;
        for attempt in 0..2 {
            let s = self.snapshot();
            let mut query: Vec<(&str, String)> = vec![
                ("keyword", keyword.to_string()),
                ("limit", limit.to_string()),
            ];
            if let Some(c) = category.filter(|c| !c.trim().is_empty()) {
                query.push(("category", c.to_string()));
            }
            if !page_token.trim().is_empty() {
                query.push(("page_token", page_token.to_string()));
            }
            let resp = self
                .http
                .get(format!("{SEARCH_BASE}/xlppc.searcher.api/drive_file_search"))
                .query(&query)
                .header(reqwest::header::ACCEPT, "application/json")
                .header(reqwest::header::USER_AGENT, WEB_UA)
                .header("Origin", "https://pan.xunlei.com")
                .header("Referer", "https://pan.xunlei.com/")
                .header(reqwest::header::AUTHORIZATION, format!("Bearer {access}"))
                .header("X-Device-Id", &s.device_id)
                .header("X-Client-Id", WEB_CLIENT_ID)
                .header("X-Client-Version", API_CLIENT_VERSION)
                .send()
                .await
                .map_err(|e| Error::network(format!("迅雷搜索请求失败：{e}")))?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .map_err(|e| Error::network(format!("读取迅雷搜索响应失败：{e}")))?;
            if status.as_u16() == 401 && attempt == 0 {
                access = self.refresh_access(Some(&access)).await?;
                continue;
            }
            if !status.is_success() {
                return Err(Error::server(
                    status.as_u16() as i64,
                    format!(
                        "迅雷搜索接口 HTTP {}：{}",
                        status.as_u16(),
                        snippet(&text, 200)
                    ),
                ));
            }
            return serde_json::from_str::<Value>(&text)
                .map_err(|e| Error::other(format!("迅雷搜索响应不是合法 JSON：{e}")));
        }
        Err(Error::auth("迅雷搜索鉴权失败：access_token 已失效"))
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        query: &[(String, String)],
        body: Option<Value>,
        action: &str,
    ) -> Result<Value> {
        let mut token_refreshed = false;
        let mut captcha_retried = false;
        loop {
            let access = self.ensure_access().await?;
            let s = self.snapshot();
            let mut url = reqwest::Url::parse(&format!("{PAN_BASE}{path}"))
                .map_err(|e| Error::other(format!("迅雷接口地址非法：{e}")))?;
            if !query.is_empty() {
                let mut pairs = url.query_pairs_mut();
                for (k, v) in query {
                    pairs.append_pair(k, v);
                }
            }
            let mut req = self
                .http
                .request(method.clone(), url)
                .header(reqwest::header::USER_AGENT, WEB_UA)
                .header("X-Device-Id", &s.device_id)
                .header("X-Client-Version", API_CLIENT_VERSION)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header("Origin", "https://pan.xunlei.com")
                .header("Referer", "https://pan.xunlei.com/")
                .header(reqwest::header::AUTHORIZATION, format!("Bearer {access}"));
            if let Some(c) = self.usable_captcha() {
                req = req.header("X-Captcha-Token", c);
            }
            if let Some(b) = body.as_ref() {
                req = req.json(b);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| Error::network(format!("迅雷请求失败：{e}")))?;
            let status = resp.status();
            let text = resp
                .text()
                .await
                .map_err(|e| Error::network(format!("读取迅雷响应失败：{e}")))?;
            let v: Option<Value> = serde_json::from_str(&text).ok();
            let err = v
                .as_ref()
                .and_then(|x| x.get("error").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            let code = v.as_ref().and_then(|x| {
                x.get("error_code")
                    .or_else(|| x.get("errorCode"))
                    .and_then(value_i64)
            });
            let auth_err = status == reqwest::StatusCode::UNAUTHORIZED
                || matches!(
                    err.as_str(),
                    "unauthenticated" | "invalid_token" | "token_expired" | "unauthorized"
                )
                || matches!(code, Some(4121 | 4122 | 10 | 16));
            if auth_err {
                if !token_refreshed {
                    token_refreshed = true;
                    let _ = self.refresh_access(Some(&access)).await?;
                    continue;
                }
                let detail = response_detail(&v, &text);
                return Err(Error::auth(format!("迅雷登录已失效：{detail}")));
            }
            // 注意：error_code=9 也被普通业务错误复用（file_already_in_recycle_bin 等），
            // 不能只看 error_code；必须按 error 名判断。
            if err == "captcha_invalid"
                || err == "captcha_required"
                || text.contains("\"captcha_invalid\"")
            {
                if !captcha_retried {
                    captcha_retried = true;
                    if let Err(e) = self.init_captcha(action).await {
                        return Err(Error::other(format!("迅雷验证码校验未通过：{e}")));
                    }
                    continue;
                }
                return Err(Error::auth(
                    "迅雷验证码校验未通过，请重新登录（如反复出现可能需要升级适配器）",
                ));
            }
            if !status.is_success() || (!err.is_empty() && err != "success") {
                let detail = response_detail(&v, &text);
                if status == reqwest::StatusCode::NOT_FOUND
                    || matches!(
                        err.as_str(),
                        "not_found" | "file_not_found" | "not_exist" | "not_exists"
                    )
                {
                    return Err(Error::not_found(format!("迅雷资源不存在：{detail}")));
                }
                return Err(Error::server(
                    status.as_u16() as i64,
                    format!("迅雷接口错误（HTTP {}）：{detail}", status.as_u16()),
                ));
            }
            return match v {
                Some(value) => Ok(value),
                None => Err(Error::server(
                    status.as_u16() as i64,
                    format!("迅雷接口返回非 JSON：{}", snippet(&text, 300)),
                )),
            };
        }
    }
}

/// 网页版 captcha_sign：`client_id + version + host + device_id + timestamp_ms`
/// 逐次拼接 9 条盐做 MD5，前缀 `1.`。
pub fn web_captcha_sign(device_id: &str, ts_ms: i64) -> String {
    let mut h = format!(
        "{WEB_CLIENT_ID}{WEB_CLIENT_VERSION}{WEB_PACKAGE_NAME}{device_id}{ts_ms}"
    );
    for salt in WEB_CAPTCHA_SALTS {
        h = md5_hex(&format!("{h}{salt}"));
    }
    format!("1.{h}")
}

pub fn md5_hex(text: &str) -> String {
    let digest = Md5::digest(text.as_bytes());
    let mut out = String::with_capacity(32);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub fn field_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(x) = v.get(*k) {
            match x {
                Value::String(s) if !s.trim().is_empty() => return Some(s.trim().to_string()),
                Value::Number(n) => return Some(n.to_string()),
                _ => {}
            }
        }
    }
    None
}

pub fn value_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|x| x as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok().or_else(|| {
            s.trim()
                .parse::<f64>()
                .ok()
                .map(|x| x as i64)
        }),
        _ => None,
    }
}

/// 接口响应可能是顶层字段，也可能包在 `data` 里。
pub fn data_of(v: &Value) -> &Value {
    v.get("data").filter(|d| d.is_object()).unwrap_or(v)
}

pub fn response_detail(v: &Option<Value>, text: &str) -> String {
    if let Some(v) = v {
        let root = data_of(v);
        for key in ["error_description", "message", "error_msg", "msg", "error"] {
            if let Some(s) = root.get(key).and_then(Value::as_str) {
                if !s.trim().is_empty() && s != "success" {
                    return s.trim().to_string();
                }
            }
            if let Some(s) = v.get(key).and_then(Value::as_str) {
                if !s.trim().is_empty() && s != "success" {
                    return s.trim().to_string();
                }
            }
        }
        if let Some(code) = v
            .get("error_code")
            .or_else(|| v.get("errorCode"))
            .and_then(value_i64)
        {
            return format!("error_code={code}");
        }
    }
    if text.trim().is_empty() {
        "（空响应）".to_string()
    } else {
        snippet(text, 300)
    }
}

pub fn snippet(text: &str, max: usize) -> String {
    let s = text.trim().replace(['\r', '\n'], " ");
    if s.chars().count() <= max {
        s
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captcha_sign_is_stable() {
        // 只验证纯算法的确定性与格式；盐/版本轮换时需要更新常量。
        let a = web_captcha_sign("0123456789abcdef0123456789abcdef", 1_700_000_000_000);
        let b = web_captcha_sign("0123456789abcdef0123456789abcdef", 1_700_000_000_000);
        assert_eq!(a, b);
        assert!(a.starts_with("1."));
        assert_eq!(a.len(), 2 + 32);
        assert_ne!(
            a,
            web_captcha_sign("0123456789abcdef0123456789abcdef", 1_700_000_000_001)
        );
    }
}
