//! 谷歌云盘 HTTP 协议层（Drive REST API v3，双鉴权入口）。
//!
//! * Cookie 模式：`https://clients6.google.com/drive/v3` + `Authorization: SAPISIDHASH ...`
//!   （Drive 网页端同源内部 REST 入口，与 HAR 抓包一致）；上传走
//!   `https://clients6.google.com/upload/drive/v3`。
//! * Bearer 模式：`https://www.googleapis.com/drive/v3`（upload 同前缀 /upload），
//!   `Authorization: Bearer <access token>`。
//!
//! 所有接口都带 `supportsAllDrives=true`，兼容“共享云端硬盘”里的文件。

use crate::session::{self, Session};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Method;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use wp_core::{Error, Result};

pub(crate) const WEB_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";

pub(crate) const COOKIE_DRIVE_BASE: &str = "https://clients6.google.com/drive/v3";
pub(crate) const COOKIE_UPLOAD_BASE: &str = "https://clients6.google.com/upload/drive/v3";
pub(crate) const BEARER_DRIVE_BASE: &str = "https://www.googleapis.com/drive/v3";
pub(crate) const BEARER_UPLOAD_BASE: &str = "https://www.googleapis.com/upload/drive/v3";

pub(crate) const DRIVE_ORIGIN: &str = "https://drive.google.com";
pub(crate) const DRIVE_REFERER: &str = "https://drive.google.com/";

/// Drive 网页端公开的 API key（从已登录的 drive.google.com 首页 `__initData` 提取）。
///
/// 真机结论（2026-12-31）：`clients6.google.com/drive/v3/*` 必须带 `key=<API key>` +
/// Cookie + `Authorization: SAPISIDHASH`，否则返回 403
/// `Method doesn't allow unregistered callers`。这些 key 是浏览器端公开 key（非用户凭据），
/// 若谷歌轮换可用环境变量 `GDRIVE_API_KEY`（多个用逗号分隔）覆盖。
pub(crate) const DEFAULT_API_KEYS: &[&str] = &[
    "AIzaSyCIGHYEdm91p31HKyJSoU4at7IqhCViXuA",
    "AIzaSyD_InbmSFufIEps5UAt2NmB_3LvBH3Sz_8",
    "AIzaSyAWGrfCCr7albM3lmCc937gx4uIphbpeKQ",
    "AIzaSyBc1bLOZpOtg3-qgMjSQ6pmn6HbE2zjzJg",
];

/// 是否属于「API key 不可用」类错误（用于轮换备用 key）。
pub(crate) fn is_key_error(status: u16, body: &str) -> bool {
    if status != 400 && status != 403 {
        return false;
    }
    body.contains("API key not valid")
        || body.contains("unregistered callers")
        || body.contains("API key expired")
        || body.contains("API Key")
}

/// 对 query 的 key/value 做 RFC3986 百分号编码（空格 → `%20`，不产生 `+`）。
///
/// 保留 RFC3986 unreserved 字符（`A-Z a-z 0-9 - . _ ~`），其余（含 `/`、`'`、`(`、`,`、
/// 非 ASCII 字节）一律 `%XX`；这样 `mimeType=application/vnd...` 仍保持可读。
pub(crate) fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// 拼完整 URL（`base + path + ?query`）。
pub(crate) fn build_url(base: &str, path: &str, query: &[(&str, &str)]) -> String {
    let mut url = format!("{base}{path}");
    if !query.is_empty() {
        let q = query
            .iter()
            .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
            .collect::<Vec<_>>()
            .join("&");
        url.push('?');
        url.push_str(&q);
    }
    url
}

/// 从 URL 取 host（小写；失败返回空串）。
pub(crate) fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default()
}

/// 截断文本用于错误信息（避免把超长响应/敏感内容带进界面）。
pub(crate) fn snippet(text: &str) -> String {
    let t: String = text.chars().take(300).collect();
    if text.chars().count() > 300 {
        format!("{t}…")
    } else {
        t
    }
}

pub(crate) fn vstr(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

pub(crate) fn v_u64(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

/// 把 Google 错误响应（`{"error":{"code":..,"message":..,"errors":[{"reason":..,"message":..}]}}`）
/// 或任意文本映射为可读的 [`Error`]。
pub(crate) fn map_error(status: u16, body: &str, context: &str) -> Error {
    let mut message = String::new();
    let mut reason = String::new();
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(err) = v.get("error") {
            if let Some(s) = err.as_str() {
                message = s.to_string();
            } else {
                message = vstr(err.get("message"));
                if let Some(arr) = err.get("errors").and_then(Value::as_array) {
                    if let Some(first) = arr.first() {
                        reason = vstr(first.get("reason"));
                        if message.is_empty() {
                            message = vstr(first.get("message"));
                        }
                    }
                }
                if reason.is_empty() {
                    reason = vstr(err.get("status"));
                }
            }
        }
    }
    if message.is_empty() {
        message = snippet(body.trim());
    }
    let detail = if reason.is_empty() {
        format!("HTTP {status}：{message}")
    } else {
        format!("HTTP {status} / {reason}：{message}")
    };
    let ctx = if context.is_empty() {
        "谷歌云盘接口错误".to_string()
    } else {
        format!("谷歌云盘{context}")
    };
    match status {
        401 => Error::auth(format!(
            "{ctx}鉴权失败（{detail}）：登录态已失效或令牌过期，请重新登录 / 重新导入 Cookie 或令牌"
        )),
        403 => match reason.as_str() {
            "storageQuotaExceeded" => Error::other(format!(
                "{ctx}：账号容量不足（{detail}）。请清理云端硬盘或升级存储空间"
            )),
            "userRateLimitExceeded" | "rateLimitExceeded" | "dailyLimitExceeded" => {
                Error::other(format!("{ctx}：请求过于频繁/已达限额（{detail}），请稍后重试"))
            }
            "sharingRateLimitExceeded" => Error::other(format!(
                "{ctx}：分享操作过于频繁（{detail}），请稍后重试"
            )),
            "insufficientPermissions" | "authError" | "invalidCredentials" => Error::auth(format!(
                "{ctx}权限不足（{detail}）：登录态可能已失效，或该账号无权访问此资源"
            )),
            "appNotAuthorizedToFile" | "forbidden" => Error::other(format!(
                "{ctx}：无权访问该文件（{detail}）"
            )),
            _ => Error::other(format!("{ctx}被拒绝（{detail}）")),
        },
        404 => Error::not_found(format!(
            "{ctx}：资源不存在或不可见（{detail}）"
        )),
        429 => Error::other(format!(
            "{ctx}：触发谷歌限流（{detail}），请稍后重试"
        )),
        400 => Error::other(format!("{ctx}参数错误（{detail}）")),
        500..=599 => Error::network(format!("{ctx}服务端错误（{detail}），请稍后重试")),
        300..=399 => Error::auth(format!(
            "{ctx}被重定向（{detail}）：登录态可能已失效，请重新登录"
        )),
        _ => Error::other(format!("{ctx}失败（{detail}）")),
    }
}

/// 适配器共享的协议客户端：持有会话与 API HTTP client。
pub(crate) struct Api {
    pub(crate) data_dir: PathBuf,
    pub(crate) http: reqwest::Client,
    pub(crate) session: Mutex<Session>,
}

impl Api {
    pub(crate) fn new(data_dir: PathBuf, http: reqwest::Client) -> Self {
        let session = session::load(&data_dir);
        Self {
            data_dir,
            http,
            session: Mutex::new(session),
        }
    }

    pub(crate) fn snapshot(&self) -> Session {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 替换会话并落盘。
    pub(crate) fn replace_session(&self, s: Session) -> Result<()> {
        session::save(&self.data_dir, &s)?;
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = s;
        Ok(())
    }

    /// 回填账号信息（邮箱/展示名/用户 id）到会话并落盘。
    pub(crate) fn update_identity(&self, email: &str, display_name: &str, user_id: &str) {
        let mut g = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        if !email.is_empty() && g.email != email {
            g.email = email.to_string();
            changed = true;
        }
        if !display_name.is_empty() && g.display_name != display_name {
            g.display_name = display_name.to_string();
            changed = true;
        }
        if !user_id.is_empty() && g.user_id != user_id {
            g.user_id = user_id.to_string();
            changed = true;
        }
        if changed {
            let _ = session::save(&self.data_dir, &g);
        }
    }

    /// 退出登录：清内存 + 删会话文件。
    pub(crate) fn clear(&self) -> Result<()> {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Session::default();
        session::remove(&self.data_dir);
        Ok(())
    }

    /// 当前 session 对应的 Drive REST 根地址。
    pub(crate) fn drive_base(&self, s: &Session) -> &'static str {
        if s.has_bearer() {
            BEARER_DRIVE_BASE
        } else {
            COOKIE_DRIVE_BASE
        }
    }

    /// 当前 session 对应的上传根地址。
    pub(crate) fn upload_base(&self, s: &Session) -> &'static str {
        if s.has_bearer() {
            BEARER_UPLOAD_BASE
        } else {
            COOKIE_UPLOAD_BASE
        }
    }

    /// 当前可用的 API key 列表（`GDRIVE_API_KEY` 优先，否则用 Drive 网页端默认 key 轮换）；
    /// Bearer 模式不需要 key，返回空串占位。
    pub(crate) fn api_keys(&self, s: &Session) -> Vec<String> {
        if s.has_bearer() {
            return vec![String::new()];
        }
        if let Ok(v) = std::env::var("GDRIVE_API_KEY") {
            let keys: Vec<String> = v
                .split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect();
            if !keys.is_empty() {
                return keys;
            }
        }
        DEFAULT_API_KEYS.iter().map(|k| k.to_string()).collect()
    }

    /// 组装发往 `url` 的鉴权相关请求头。
    ///
    /// * Bearer 模式：`Authorization: Bearer <token>`；
    /// * Cookie 模式：按 host 匹配的 `Cookie`、`Origin`/`Referer`、
    ///   `X-Goog-Authuser`、`X-Same-Domain: 1` 与 `Authorization: SAPISIDHASH ...`。
    pub(crate) fn auth_headers(&self, s: &Session, url: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        let mut put = |name: &str, value: &str| {
            if let (Ok(n), Ok(v)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                h.insert(n, v);
            }
        };
        if s.has_bearer() {
            put("Authorization", &format!("Bearer {}", s.access_token.trim()));
        } else if s.has_cookie_auth() {
            let host = host_of(url);
            let cookie = s.cookie_header_for(&host);
            if !cookie.is_empty() {
                put("Cookie", &cookie);
            }
            put("Origin", DRIVE_ORIGIN);
            put("Referer", DRIVE_REFERER);
            put("X-Goog-Authuser", &s.authuser.to_string());
            put("X-Same-Domain", "1");
            if let Some(auth) = s.sapisid_authorization(wp_core::util::now_ts()) {
                put("Authorization", &auth);
            }
        }
        put("Accept", "*/*");
        h
    }

    /// 未登录时返回统一鉴权错误。
    pub(crate) fn require_session(&self) -> Result<Session> {
        let s = self.snapshot();
        if !s.is_valid() {
            return Err(Error::auth(
                "谷歌云盘未登录：请先通过内置浏览器登录，或粘贴 Cookie / OAuth 令牌",
            ));
        }
        Ok(s)
    }

    /// 发送请求（不校验状态码）。
    pub(crate) async fn send(
        &self,
        method: Method,
        url: &str,
        body: Option<Vec<u8>>,
        content_type: Option<&str>,
        extra_headers: &[(&str, &str)],
    ) -> Result<reqwest::Response> {
        let s = self.snapshot();
        if !s.is_valid() {
            return Err(Error::auth(
                "谷歌云盘未登录：请先通过内置浏览器登录，或粘贴 Cookie / OAuth 令牌",
            ));
        }
        let mut req = self
            .http
            .request(method, url)
            .headers(self.auth_headers(&s, url))
            .timeout(Duration::from_secs(60));
        if let Some(ct) = content_type {
            req = req.header("Content-Type", ct);
        }
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        if let Some(b) = body {
            req = req.body(b);
        }
        req.send().await.map_err(|e| {
            Error::network(format!(
                "谷歌云盘请求失败（{}）：{e}",
                url.split('?').next().unwrap_or(url)
            ))
        })
    }

    /// 读取响应并校验状态码；2xx 返回 JSON（204/空响应 → Null）。
    pub(crate) async fn read_json(
        &self,
        resp: reqwest::Response,
        context: &str,
    ) -> Result<Value> {
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| {
            Error::network(format!("谷歌云盘读取响应失败：{e}"))
        })?;
        if !(200..300).contains(&status) {
            return Err(map_error(status, &text, context));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str::<Value>(&text).map_err(|e| {
            Error::other(format!(
                "谷歌云盘响应不是合法 JSON（HTTP {status}）：{e}（{}）",
                snippet(&text)
            ))
        })
    }

    /// 发一个 JSON 请求；Cookie 模式下自动附 `key=<API key>` 并在 key 失效时轮换备用 key。
    async fn json_request(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<&Value>,
        context: &str,
    ) -> Result<Value> {
        let s = self.require_session()?;
        let base = self.drive_base(&s);
        let raw = match body {
            Some(b) => Some(serde_json::to_vec(b)?),
            None => None,
        };
        let ctype = if body.is_some() {
            Some("application/json; charset=UTF-8")
        } else {
            None
        };
        let keys = self.api_keys(&s);
        let mut last_key_err: Option<Error> = None;
        for key in keys {
            let mut q: Vec<(&str, &str)> = query.to_vec();
            if !key.is_empty() {
                q.push(("key", key.as_str()));
            }
            let url = build_url(base, path, &q);
            // 网络层瞬时错误重试 2 次（谷歌链路偶发 connect/DNS 抖动）
            let mut got: Option<reqwest::Response> = None;
            for attempt in 0..3u32 {
                match self
                    .send(method.clone(), &url, raw.clone(), ctype, &[])
                    .await
                {
                    Ok(r) => {
                        got = Some(r);
                        break;
                    }
                    Err(e) if attempt < 2 && e.retryable() => {
                        last_key_err = Some(e);
                        tokio::time::sleep(Duration::from_millis(500 + 500 * attempt as u64)).await;
                    }
                    Err(e) => return Err(e),
                }
            }
            let Some(resp) = got else {
                return Err(last_key_err.unwrap_or_else(|| {
                    Error::network(format!("谷歌云盘请求失败（网络重试耗尽）：{url}"))
                }));
            };
            let status = resp.status().as_u16();
            let text = resp
                .text()
                .await
                .map_err(|e| Error::network(format!("谷歌云盘读取响应失败：{e}")))?;
            if (200..300).contains(&status) {
                if text.trim().is_empty() {
                    return Ok(Value::Null);
                }
                return serde_json::from_str::<Value>(&text).map_err(|e| {
                    Error::other(format!(
                        "谷歌云盘响应不是合法 JSON（HTTP {status}）：{e}（{}）",
                        snippet(&text)
                    ))
                });
            }
            if !s.has_bearer() && is_key_error(status, &text) {
                wp_core::log_warn!(
                    "谷歌",
                    "API key 不可用（HTTP {status}），尝试下一个备用 key"
                );
                last_key_err = Some(map_error(status, &text, context));
                continue;
            }
            return Err(map_error(status, &text, context));
        }
        Err(last_key_err.unwrap_or_else(|| {
            Error::other(
                "谷歌云盘：没有可用的 API key（可在环境变量 GDRIVE_API_KEY 里指定 drive.google.com 页面中的 key）",
            )
        }))
    }

    /// GET 并解析 JSON。
    pub(crate) async fn get_json(
        &self,
        path: &str,
        query: &[(&str, &str)],
        context: &str,
    ) -> Result<Value> {
        self.json_request(Method::GET, path, query, None, context).await
    }

    /// POST JSON body。
    pub(crate) async fn post_json(
        &self,
        path: &str,
        query: &[(&str, &str)],
        body: &Value,
        context: &str,
    ) -> Result<Value> {
        self.json_request(Method::POST, path, query, Some(body), context)
            .await
    }

    /// PATCH JSON body。
    pub(crate) async fn patch_json(
        &self,
        path: &str,
        query: &[(&str, &str)],
        body: &Value,
        context: &str,
    ) -> Result<Value> {
        self.json_request(Method::PATCH, path, query, Some(body), context)
            .await
    }

    /// DELETE（2xx / 204 即成功）。
    pub(crate) async fn delete(
        &self,
        path: &str,
        query: &[(&str, &str)],
        context: &str,
    ) -> Result<Value> {
        self.json_request(Method::DELETE, path, query, None, context)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enc_encodes_space_and_quotes_without_plus() {
        assert_eq!(enc("a b"), "a%20b");
        assert_eq!(enc("'id' in parents"), "%27id%27%20in%20parents");
        assert_eq!(enc("files(id,name)"), "files%28id%2Cname%29");
        assert_eq!(enc("application/vnd.google-apps.document"), "application%2Fvnd.google-apps.document");
        assert_eq!(enc("a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(enc("中文"), "%E4%B8%AD%E6%96%87");
        assert!(!enc("a b").contains('+'));
    }

    #[test]
    fn build_url_appends_query() {
        let u = build_url(
            COOKIE_DRIVE_BASE,
            "/files",
            &[("q", "'root' in parents"), ("pageSize", "100")],
        );
        assert_eq!(
            u,
            "https://clients6.google.com/drive/v3/files?q=%27root%27%20in%20parents&pageSize=100"
        );
        assert_eq!(
            build_url(COOKIE_DRIVE_BASE, "/about", &[]),
            "https://clients6.google.com/drive/v3/about"
        );
    }

    #[test]
    fn host_of_parses_urls() {
        assert_eq!(host_of("https://clients6.google.com/drive/v3/files"), "clients6.google.com");
        assert_eq!(host_of("https://www.googleapis.com/drive/v3/about"), "www.googleapis.com");
        assert_eq!(host_of("not a url"), "");
    }

    #[test]
    fn vstr_and_vu64_tolerate_strings_and_numbers() {
        let v = serde_json::json!({"a": "123", "b": 456, "c": true});
        assert_eq!(v_u64(v.get("a")), 123);
        assert_eq!(v_u64(v.get("b")), 456);
        assert_eq!(v_u64(v.get("missing")), 0);
        assert_eq!(vstr(v.get("a")), "123");
        assert_eq!(vstr(v.get("b")), "456");
        assert_eq!(vstr(v.get("missing")), "");
    }

    #[test]
    fn map_error_quota_exceeded() {
        let body = r#"{"error":{"code":403,"message":"The user's Drive storage quota has been exceeded.","errors":[{"reason":"storageQuotaExceeded","message":"quota"}]}}"#;
        let e = map_error(403, body, "");
        let s = e.to_string();
        assert!(s.contains("容量不足"), "{s}");
        assert!(s.contains("storageQuotaExceeded"), "{s}");
    }

    #[test]
    fn map_error_rate_limit() {
        let body = r#"{"error":{"code":403,"message":"Rate Limit Exceeded","errors":[{"reason":"userRateLimitExceeded"}]}}"#;
        let s = map_error(403, body, "").to_string();
        assert!(s.contains("过于频繁") || s.contains("限额"), "{s}");
    }

    #[test]
    fn map_error_auth_401() {
        let body = r#"{"error":{"code":401,"message":"Invalid Credentials","errors":[{"reason":"authError"}]}}"#;
        let e = map_error(401, body, "");
        assert!(e.is_auth(), "{e}");
        let s = e.to_string();
        assert!(s.contains("鉴权失败") && s.contains("登录态"), "{s}");
        assert!(s.contains("Invalid Credentials"), "{s}");
    }

    #[test]
    fn map_error_not_found() {
        let body = r#"{"error":{"code":404,"message":"File not found: abc.","errors":[{"reason":"notFound"}]}}"#;
        let e = map_error(404, body, "");
        assert!(e.to_string().contains("资源不存在"), "{e}");
    }

    #[test]
    fn map_error_insufficient_permissions_is_auth() {
        let body = r#"{"error":{"code":403,"message":"The user does not have sufficient permissions for this file.","errors":[{"reason":"insufficientPermissions"}]}}"#;
        let e = map_error(403, body, "");
        assert!(e.is_auth(), "{e}");
        assert!(e.to_string().contains("权限不足"), "{e}");
    }

    #[test]
    fn map_error_redirect_is_auth() {
        let e = map_error(302, "<html>moved</html>", "");
        assert!(e.is_auth(), "{e}");
        assert!(e.to_string().contains("重定向"), "{e}");
    }

    #[test]
    fn map_error_plain_text_body() {
        let e = map_error(500, "internal boom", "");
        assert!(e.to_string().contains("服务端错误"), "{e}");
        assert!(e.to_string().contains("internal boom"), "{e}");
    }

    #[test]
    fn snippet_truncates_long_text() {
        let long = "x".repeat(400);
        let s = snippet(&long);
        assert_eq!(s.chars().count(), 301);
        assert!(s.ends_with('…'));
        assert_eq!(snippet("short"), "short");
    }
}
