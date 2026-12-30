//! 阿里云盘协议层（`api.alipan.com` / `auth.alipan.com`）。
//!
//! 逆向自网页端（www.alipan.com）真机抓包与 `localStorage.token`：
//!
//! * 鉴权：`Authorization: Bearer <access_token>`（**不是** Cookie）；access_token 由
//!   内置浏览器登录后从 `localStorage.token` 采集，或手工粘贴；
//! * 公共头：`x-canary: client=web,app=adrive,version=v6.0.0`、`x-device-id`、`Referer`
//!   `https://www.alipan.com/`（`X-Canary` 在取直链等接口被网页端使用）；
//! * 包络：**扁平 JSON**。成功响应通常没有 `code` 字段（或 `code` 为空/`200`/`0`）；
//!   失败响应 `{"code":"AccessTokenInvalid","message":"..."}`（HTTP 401/400/403/404/409…）。
//!   业务错误码见 [`map_biz_error`]；
//! * 令牌刷新：access_token 过期（`AccessTokenInvalid` / `AccessTokenExpired` / HTTP 401）时，
//!   用 `refresh_token` 调 `POST https://auth.alipan.com/v2/account/token`
//!   `{"refresh_token":"...","grant_type":"refresh_token"}`，换新后自动重试一次；
//! * 接口（全部 `POST` JSON，已用无鉴权探测确认路由存在）：
//!   `/v2/user/get`、`/v2/drive/get_default_drive`、`/v2/drive/get`、`/v2/file/list`、
//!   `/v2/file/get`、`/v2/file/get_by_path`、`/v2/file/create`、`/v2/file/update`、
//!   `/v2/file/move`、`/v2/file/copy`、`/v2/file/delete`、`/v2/file/search`、
//!   `/v2/file/get_download_url`、`/v2/file/complete`、`/v2/file/get_upload_url`、
//!   `/v2/recyclebin/list`、`/v2/recyclebin/restore`、`/v2/recyclebin/clear`；
//! * 不确定项（真机抓包复核，见 docs/阿里云盘适配器.md）：分享接口域名/路径、回收站彻底删除
//!   路径、分类接口。

use crate::session::{self, Session};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Mutex;
use wp_core::{Error, Result};

/// 云盘业务 API 基地址（网页端 `Global.pds_endpoint` 同款域名；`api.aliyundrive.com` 等价）。
pub(crate) const API_BASE: &str = "https://api.alipan.com";
/// 令牌刷新地址（网页端 `svEndpoint + "/token/refresh"`）。
pub(crate) const REFRESH_URL: &str = "https://api.alipan.com/token/refresh";
/// 网页端 UA（与内置 Chromium 一致）。
pub(crate) const WEB_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
/// 网页端 `x-canary` 头（drive 6.8.12 实抓：`client=web,app=adrive,version=v6.8.12`）。
pub(crate) const X_CANARY: &str = "client=web,app=adrive,version=v6.8.12";
/// 网页端 `Referer`。
pub(crate) const WEB_REFERER: &str = "https://www.alipan.com/";

/// 拼接 `API_BASE + path`；已是绝对 URL 时原样返回。
pub(crate) fn api_url(path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else if path.starts_with('/') {
        format!("{API_BASE}{path}")
    } else {
        format!("{API_BASE}/{path}")
    }
}

/// 截取响应文本用于报错（避免日志过长）。
pub(crate) fn snippet(text: &str) -> String {
    let t = text.trim();
    let n = t.chars().count();
    if n <= 240 {
        t.to_string()
    } else {
        let head: String = t.chars().take(240).collect();
        format!("{head}…")
    }
}

/// 从 JSON 值取字符串（字符串原样；数字/布尔转文本；null/缺失 → 空串）。
pub(crate) fn vstr(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// 是否是「令牌过期/无效」类错误码（需要刷新令牌重试）。
pub(crate) fn is_auth_code(code: &str) -> bool {
    let c = code.trim().to_ascii_lowercase();
    matches!(
        c.as_str(),
        "accesstokeninvalid"
            | "accesstokenexpired"
            | "invalidparameter.refreshtoken"
            | "usernotlogin"
            | "notlogin"
            | "unauthorized"
            | "tokenexpired"
            | "invalidtoken"
    ) || c.contains("accesstoken")
}

/// 业务码 → 统一错误。
pub(crate) fn map_biz_error(code: &str, msg: &str) -> Error {
    let c = code.trim();
    let m = msg.trim();
    let cl = c.to_ascii_lowercase();
    if is_auth_code(c) {
        return Error::auth(format!(
            "阿里云盘鉴权失败（{c}）：{m}（登录态可能已过期，请重新用内置浏览器登录）"
        ));
    }
    if cl.starts_with("notfound") || cl.contains("notfound") || cl == "filenotexist" {
        return Error::not_found(format!("阿里云盘资源不存在（{c}）：{m}"));
    }
    match cl.as_str() {
        "alreadyexist.file" | "alreadyexist" => {
            Error::other(format!("阿里云盘目标已存在同名文件/目录（{c}）：{m}"))
        }
        "quotaexceeded" | "storagequotaexceeded" => {
            Error::other(format!("阿里云盘容量不足（{c}）：{m}"))
        }
        "forbidden" | "forbiddenfileupload" | "forbiddenaccess" => {
            Error::other(format!("阿里云盘无权限（{c}）：{m}"))
        }
        "toomanyrequests" | "ratelimit" | "throttled" => {
            Error::other(format!("阿里云盘请求过于频繁（{c}）：{m}，请稍后再试"))
        }
        "blockexception" => {
            // 真机：连续上传 21 片后紧接着复制触发 `BlockException`（rule:TooManyRequests）。
            Error::other(format!(
                "阿里云盘触发风控/限流（{c}）：{m}，请稍等片刻再试（建议降低并发/放慢批量操作）"
            ))
        }
        "invalidparameter" => Error::other(format!("阿里云盘请求参数不合法（{c}）：{m}")),
        "" => Error::other(format!("阿里云盘接口错误（未知错误码）：{m}")),
        _ => {
            if cl.starts_with("invalidparameter") {
                Error::other(format!("阿里云盘请求参数不合法（{c}）：{m}"))
            } else if cl.starts_with("forbidden") {
                Error::other(format!("阿里云盘无权限（{c}）：{m}"))
            } else if cl.starts_with("toomanyrequests") {
                Error::other(format!("阿里云盘请求过于频繁（{c}）：{m}，请稍后再试"))
            } else {
                Error::other(format!("阿里云盘接口错误（{c}）：{m}"))
            }
        }
    }
}

/// 校验响应：扁平 JSON，`code` 非空且不是成功码 → 业务错误；否则返回原值。
pub(crate) fn check_root(root: &Value) -> Result<Value> {
    let code = vstr(root.get("code"));
    let msg = {
        let m = vstr(root.get("message"));
        if m.is_empty() {
            vstr(root.get("msg"))
        } else {
            m
        }
    };
    let ok_code = code.is_empty()
        || code == "200"
        || code == "0"
        || code == "OK"
        || code.eq_ignore_ascii_case("success");
    let explicit_fail = root.get("success").and_then(Value::as_bool) == Some(false);
    if ok_code && !explicit_fail {
        return Ok(root.clone());
    }
    Err(map_biz_error(&code, &msg))
}

/// 把刷新令牌响应合并进会话；返回是否有新的 access_token。
pub(crate) fn apply_refresh_response(root: &Value, s: &mut Session) -> bool {
    let obj = match root.as_object() {
        Some(o) => o,
        None => return false,
    };
    let mut changed = false;
    let get = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(Value::String(v)) = obj.get(*k) {
                if !v.trim().is_empty() {
                    return Some(v.trim().to_string());
                }
            }
        }
        None
    };
    if let Some(v) = get(&["access_token", "accessToken"]) {
        s.access_token = v;
        changed = true;
    }
    if let Some(v) = get(&["refresh_token", "refreshToken"]) {
        s.refresh_token = v;
    }
    if let Some(v) = get(&["token_type", "tokenType"]) {
        s.token_type = v;
    }
    if let Some(v) = get(&["user_id", "userId"]) {
        if s.user_id.is_empty() {
            s.user_id = v;
        }
    }
    if let Some(v) = get(&["default_drive_id", "defaultDriveId", "drive_id", "driveId"]) {
        if s.drive_id.is_empty() {
            s.drive_id = v;
        }
    }
    if let Some(v) = get(&["resource_drive_id", "resourceDriveId"]) {
        if s.resource_drive_id.is_empty() {
            s.resource_drive_id = v;
        }
    }
    if let Some(v) = get(&["backup_drive_id", "backupDriveId"]) {
        if s.backup_drive_id.is_empty() {
            s.backup_drive_id = v;
        }
    }
    if let Some(v) = get(&["nick_name", "nickName"]) {
        if s.nick_name.is_empty() {
            s.nick_name = v;
        }
    }
    changed
}

// ───────────────────────── API 客户端 ─────────────────────────

/// 适配器共享的协议客户端：持有会话与 API HTTP client。
pub(crate) struct Api {
    pub(crate) data_dir: PathBuf,
    pub(crate) http: reqwest::Client,
    pub(crate) session: Mutex<Session>,
    /// 串行化令牌刷新，避免并发请求同时刷新把 refresh_token 用废。
    refresh_lock: tokio::sync::Mutex<()>,
}

impl Api {
    pub(crate) fn new(data_dir: PathBuf, http: reqwest::Client) -> Self {
        let mut session = session::load(&data_dir);
        if session.device_id.trim().is_empty() {
            session.device_id = session::new_device_id();
        }
        Self {
            data_dir,
            http,
            session: Mutex::new(session),
            refresh_lock: tokio::sync::Mutex::new(()),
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

    /// 只更新内存/磁盘里的容量缓存。
    pub(crate) fn update_usage(&self, used: u64, total: u64) {
        let mut g = self.session.lock().unwrap_or_else(|e| e.into_inner());
        g.used_space = used;
        g.total_space = total;
        let _ = session::save(&self.data_dir, &g);
    }

    /// 更新 drive_id / 用户信息并落盘（登录后从 `/v2/user/get` 补全）。
    pub(crate) fn update_identity(&self, user_id: &str, drive_id: &str, nick_name: &str, user_name: &str) {
        let mut g = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if !user_id.is_empty() {
            g.user_id = user_id.to_string();
        }
        if !drive_id.is_empty() {
            g.drive_id = drive_id.to_string();
        }
        if !nick_name.is_empty() && g.nick_name.is_empty() {
            g.nick_name = nick_name.to_string();
        }
        if !user_name.is_empty() && g.user_name.is_empty() {
            g.user_name = user_name.to_string();
        }
        if g.display_name.is_empty() {
            g.display_name = if !g.nick_name.is_empty() {
                g.nick_name.clone()
            } else if !g.user_name.is_empty() {
                session::mask_phone(&g.user_name)
            } else {
                String::new()
            };
        }
        let _ = session::save(&self.data_dir, &g);
    }

    /// 退出登录：清内存 + 删文件。
    pub(crate) fn clear(&self) -> Result<()> {
        // 保留 device_id，避免每次登录都换设备指纹。
        let device_id = self.snapshot().device_id;
        let mut s = Session::default();
        s.device_id = device_id;
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = s;
        session::remove(&self.data_dir);
        Ok(())
    }

    /// 用 refresh_token 换新令牌并落盘。
    pub(crate) async fn refresh(&self) -> Result<Session> {
        let _guard = self.refresh_lock.lock().await;
        // 双重检查：别的任务可能已经刷新过。
        let cur = self.snapshot();
        if cur.refresh_token.trim().is_empty() {
            return Err(Error::auth(
                "阿里云盘 access_token 已过期，且没有 refresh_token：请重新用内置浏览器登录",
            ));
        }
        // 网页端 `_refreshToken`：POST {svEndpoint}/token/refresh {refresh_token}
        // 头 `x-requested-with: XMLHttpRequest`；响应即新的 token 对象。
        let body = serde_json::json!({
            "client_id": null,
            "refresh_token": cur.refresh_token,
        });
        let body_text = serde_json::to_string(&body)?;
        let resp = self
            .http
            .post(REFRESH_URL)
            .header("Accept", "application/json, text/plain, */*")
            .header("Content-Type", "application/json;charset=UTF-8")
            .header("x-requested-with", "XMLHttpRequest")
            .header("x-canary", X_CANARY)
            .header("x-device-id", &cur.device_id)
            .header("Referer", WEB_REFERER)
            .header("Origin", "https://www.alipan.com")
            .header("User-Agent", WEB_UA)
            .body(body_text)
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(wp_net::net_err)?;
        let root: Value = serde_json::from_str(&text).map_err(|e| {
            if (200..300).contains(&status) {
                Error::other(format!(
                    "阿里云盘刷新令牌响应不是合法 JSON（HTTP {status}）：{e}（{}）",
                    snippet(&text)
                ))
            } else {
                wp_net::http_status_error(status, &text)
            }
        })?;
        let code = vstr(root.get("code"));
        if !(code.is_empty() || code == "200" || code == "0") {
            return Err(Error::auth(format!(
                "阿里云盘刷新令牌失败（{code}）：{}，请重新用内置浏览器登录",
                vstr(root.get("message"))
            )));
        }
        let mut next = cur.clone();
        let got = apply_refresh_response(&root, &mut next);
        if !got {
            return Err(Error::auth(
                "阿里云盘刷新令牌响应缺少 access_token：请重新用内置浏览器登录",
            ));
        }
        next.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.replace_session(next.clone())?;
        if s_debug() {
            wp_core::log_debug!(
                "阿里",
                "令牌已刷新：access_token={}",
                session::mask_token(&next.access_token)
            );
        }
        Ok(next)
    }

    /// 发送 POST（JSON body），带 Bearer 与公共头；返回已校验的响应根对象。
    pub(crate) async fn post(&self, url: &str, body: &Value) -> Result<Value> {
        self.post_headers(url, body, &[]).await
    }

    /// 带额外请求头的 POST（如分享文件列表的 `x-share-token`）。
    pub(crate) async fn post_headers(
        &self,
        url: &str,
        body: &Value,
        extra: &[(&str, &str)],
    ) -> Result<Value> {
        let s = self.snapshot();
        if s.access_token.trim().is_empty() {
            return Err(Error::auth(
                "阿里云盘未登录：请使用内置浏览器登录，或粘贴 localStorage.token（access_token）",
            ));
        }
        let url = api_url(url);
        match self.post_once(&url, body, &s, extra).await {
            Ok(root) => Ok(root),
            Err(FirstErr::Auth) => {
                // 令牌过期：刷新一次后重试。
                let next = self.refresh().await?;
                match self.post_once(&url, body, &next, extra).await {
                    Ok(root) => Ok(root),
                    Err(e) => Err(e.into_error()),
                }
            }
            Err(e) => Err(e.into_error()),
        }
    }

    /// 匿名 POST（分享匿名信息等，不带 Authorization）。
    pub(crate) async fn post_anonymous(&self, url: &str, body: &Value) -> Result<Value> {
        let s = self.snapshot();
        let url = api_url(url);
        let body_text = serde_json::to_string(body)?;
        let resp = self
            .http
            .post(&url)
            .header("Accept", "application/json, text/plain, */*")
            .header("Content-Type", "application/json;charset=UTF-8")
            .header("x-canary", X_CANARY)
            .header("x-device-id", &s.device_id)
            .header("Referer", WEB_REFERER)
            .header("Origin", "https://www.alipan.com")
            .header("User-Agent", WEB_UA)
            .body(body_text)
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(wp_net::net_err)?;
        let root = parse_response(status, &text)?;
        check_root(&root)
    }

    /// 发送一次 POST 并解析；错误区分为「需要刷新令牌」与普通错误。
    async fn post_once(
        &self,
        url: &str,
        body: &Value,
        s: &Session,
        extra: &[(&str, &str)],
    ) -> std::result::Result<Value, FirstErr> {
        let body_text = serde_json::to_string(body).map_err(|e| FirstErr::Other(Error::other(e.to_string())))?;
        let mut req = self
            .http
            .post(url)
            .header("Accept", "application/json, text/plain, */*")
            .header("Content-Type", "application/json;charset=UTF-8")
            .header("x-canary", X_CANARY)
            .header("x-device-id", &s.device_id)
            .header("Referer", WEB_REFERER)
            .header("Origin", "https://www.alipan.com")
            .header("User-Agent", WEB_UA)
            .header("Authorization", session::bearer(s));
        for (k, v) in extra {
            if !k.is_empty() && !v.is_empty() {
                req = req.header(*k, *v);
            }
        }
        let resp = req
            .body(body_text)
            .send()
            .await
            .map_err(|e| FirstErr::Other(wp_net::net_err(e)))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|e| FirstErr::Other(wp_net::net_err(e)))?;
        if status == 401 {
            return Err(FirstErr::Auth);
        }
        let root = parse_response(status, &text).map_err(FirstErr::Other)?;
        let code = vstr(root.get("code"));
        if is_auth_code(&code) {
            return Err(FirstErr::Auth);
        }
        check_root(&root).map_err(FirstErr::Other)
    }
}

fn s_debug() -> bool {
    std::env::var("WP_ALIPAN_DEBUG").ok().as_deref() == Some("1")
}

/// 请求失败的内部分类：需要刷新令牌 vs 最终错误。
enum FirstErr {
    Auth,
    Other(Error),
}

impl FirstErr {
    fn into_error(self) -> Error {
        match self {
            FirstErr::Auth => Error::auth("阿里云盘登录态已失效：请重新用内置浏览器登录"),
            FirstErr::Other(e) => e,
        }
    }
}

/// 解析响应体：**HTTP 2xx 空响应体（如 204）视为成功（`Value::Null`）**；非 JSON 时给出可读错误。
///
/// 真机：`/v2/recyclebin/trash`、`/v2/recyclebin/restore`、`/v3/file/delete` 成功都返回
/// `204 No Content`（空 body），必须按成功处理。
fn parse_response(status: u16, text: &str) -> Result<Value> {
    if text.trim().is_empty() && (200..300).contains(&status) {
        return Ok(Value::Null);
    }
    match serde_json::from_str::<Value>(text) {
        Ok(v) => Ok(v),
        Err(e) => {
            if (200..300).contains(&status) {
                Err(Error::other(format!(
                    "阿里云盘响应不是合法 JSON（HTTP {status}）：{e}（{}）",
                    snippet(text)
                )))
            } else {
                Err(wp_net::http_status_error(status, text))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn api_url_join() {
        assert_eq!(api_url("/v2/user/get"), "https://api.alipan.com/v2/user/get");
        assert_eq!(api_url("v2/file/list"), "https://api.alipan.com/v2/file/list");
        assert_eq!(api_url("https://x/y"), "https://x/y");
    }

    #[test]
    fn check_root_success_shapes() {
        // 典型成功响应：没有 code 字段
        assert_eq!(check_root(&json!({"user_id":"u1"})).unwrap()["user_id"], "u1");
        // code 为空串 / 200 / 0 / OK 均视为成功
        for c in ["", "200", "0", "OK", "success"] {
            assert!(check_root(&json!({"code": c, "items": []})).is_ok(), "code={c}");
        }
    }

    #[test]
    fn check_root_error_maps_auth() {
        let e = check_root(&json!({"code":"AccessTokenInvalid","message":"AccessToken is invalid."})).unwrap_err();
        assert!(e.is_auth(), "err={e}");
        assert!(format!("{e}").contains("AccessTokenInvalid"));
        let e = check_root(&json!({"code":"AccessTokenExpired","message":"expired"})).unwrap_err();
        assert!(e.is_auth());
    }

    #[test]
    fn check_root_maps_not_found_and_conflict() {
        let e = check_root(&json!({"code":"NotFound.File","message":"file not found"})).unwrap_err();
        assert_eq!(e.kind(), wp_core::error::ErrorKind::NotFound, "err={e}");
        let e = check_root(&json!({"code":"NotFound.FileId","message":"nf"})).unwrap_err();
        assert_eq!(e.kind(), wp_core::error::ErrorKind::NotFound);
        let e = check_root(&json!({"code":"AlreadyExist.File","message":"exist"})).unwrap_err();
        assert!(!e.is_auth());
        assert_ne!(e.kind(), wp_core::error::ErrorKind::NotFound);
        assert!(format!("{e}").contains("同名"));
    }

    #[test]
    fn check_root_maps_misc() {
        let e = check_root(&json!({"code":"QuotaExceeded","message":"quota"})).unwrap_err();
        assert!(format!("{e}").contains("容量不足"));
        let e = check_root(&json!({"code":"Forbidden","message":"no"})).unwrap_err();
        assert!(format!("{e}").contains("无权限"));
        let e = check_root(&json!({"code":"TooManyRequests","message":"slow"})).unwrap_err();
        assert!(format!("{e}").contains("频繁"));
        let e = check_root(&json!({"code":"InvalidParameter.ShareId","message":"bad"})).unwrap_err();
        assert!(format!("{e}").contains("参数不合法"));
        let e = check_root(&json!({"code":"SomeNewCode","message":"m"})).unwrap_err();
        assert!(format!("{e}").contains("SomeNewCode"));
        // 真机风控：BlockException → 明确提示限流
        let e = check_root(&json!({"code":"BlockException","message":"rule:TooManyRequests"})).unwrap_err();
        assert!(format!("{e}").contains("限流"), "err={e}");
        // success=false 即使 code 为空也报错
        let e = check_root(&json!({"success":false,"message":"nope"})).unwrap_err();
        assert!(format!("{e}").contains("nope"));
    }

    #[test]
    fn auth_code_detection() {
        for c in ["AccessTokenInvalid", "AccessTokenExpired", "UserNotLogin", "accessTokenInvalid"] {
            assert!(is_auth_code(c), "c={c}");
        }
        for c in ["NotFound.File", "InvalidParameter", "", "Forbidden"] {
            assert!(!is_auth_code(c), "c={c}");
        }
    }

    #[test]
    fn refresh_response_merge() {
        let mut s = Session::default();
        s.access_token = "old".into();
        s.device_id = "dev".into();
        let root = json!({"access_token":"new-a","refresh_token":"new-r","token_type":"Bearer","user_id":"u9","default_drive_id":"d9","expires_in":7200});
        assert!(apply_refresh_response(&root, &mut s));
        assert_eq!(s.access_token, "new-a");
        assert_eq!(s.refresh_token, "new-r");
        assert_eq!(s.token_type, "Bearer");
        assert_eq!(s.user_id, "u9");
        assert_eq!(s.drive_id, "d9");
        // 没有 access_token → false 且不改
        let mut s2 = Session::default();
        assert!(!apply_refresh_response(&json!({"expires_in":1}), &mut s2));
        assert!(s2.access_token.is_empty());
    }

    #[test]
    fn snippet_truncates() {
        let long = "a".repeat(300);
        let s = snippet(&long);
        assert!(s.ends_with('…'));
        assert_eq!(s.chars().count(), 241);
        assert_eq!(snippet("  hi  "), "hi");
    }

    #[test]
    fn vstr_shapes() {
        assert_eq!(vstr(Some(&json!("x"))), "x");
        assert_eq!(vstr(Some(&json!(12))), "12");
        assert_eq!(vstr(Some(&json!(null))), "");
        assert_eq!(vstr(None), "");
    }

    #[test]
    fn parse_response_non_json_and_empty() {
        assert!(parse_response(200, "<html>").is_err());
        assert!(parse_response(502, "<html>").is_err());
        assert_eq!(parse_response(200, "{\"ok\":1}").unwrap()["ok"], 1);
        // 真机：trash/restore/delete 成功为 204 空体 → 必须成功
        assert!(parse_response(204, "").unwrap().is_null());
        assert!(parse_response(200, "  \n").unwrap().is_null());
        // 空体但非 2xx → 仍报错
        assert!(parse_response(500, "").is_err());
        // 204 空体经 check_root 也视为成功
        assert!(check_root(&parse_response(204, "").unwrap()).is_ok());
    }
}
