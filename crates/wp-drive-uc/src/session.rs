//! 会话、Cookie 凭证持久化与统一 HTTP 请求层。
//!
//! UC的身份完全由 Cookie 承载（没有 OAuth refresh token）：
//! * 必需字段：`__kps`、`__uid`；
//! * 下载额外需要：`__puus`（CAS 扫码不直接下发，要再请求一次 `member` 补）；
//! * 服务端会在响应里滚动刷新 `__puus`，这里捕获并**写回** `凭证.json`
//!   （Python 原实现只更新内存，重启后下载容易 403）。
//!
//! 凭证文件沿用 Python 项目的 schema：
//! `{schema, cookies, cookie_string, source, saved_at, expires_at}`，
//! 原子写入并显式收紧到 0600。

use crate::{
    ACCOUNT_INFO_URL,
    as_i64, as_str, build_url, check_business, classify_http_error, now_ms, now_ts, API_BASE, UA_CLIENT,
    UA_WEB,
};
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, CONTENT_TYPE, COOKIE, ORIGIN, REFERER, SET_COOKIE};
use reqwest::{Method, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wp_core::{Error, Result};
use wp_net::CookieJar;

/// 固定凭证文件名（与 Python 版一致）。
pub const CRED_FILE: &str = "凭证.json";
/// 默认有效期：7 天（仅本地提示，真实有效性以服务端为准）。
pub const DEFAULT_TTL_SECS: i64 = 7 * 24 * 3600;
/// 关键 Cookie：只有这些参与过期时间计算（`ctoken` 仅约 10 分钟，不能算）。
/// UC 网页登录后写入：`__puus`（会话，必需）、`__pus`、`__kps`、`__kp`、`__uid`。
pub const CRITICAL_KEYS: [&str; 5] = ["__puus", "__pus", "__kps", "__kp", "__uid"];
/// 必需 Cookie：`__puus` 是 UC 的会话凭证（列表/下载/分享都要它）。
/// `__kps/__kp/__uid` 建议随浏览器登录一起采集；手工粘贴时缺了也由服务端判定。
pub const REQUIRED_KEYS: [&str; 1] = ["__puus"];
/// 登录态判断的安全余量（秒）。
pub const SAFETY_MARGIN_SECS: i64 = 60;

/// 任务失败后不可重试的服务端关键字。
const NON_RETRYABLE: [&str; 7] = [
    "permission denied",
    "access denied",
    "forbidden",
    "unauthorized",
    "file not found",
    "share expired",
    "share not found",
];

/// 默认任务等待超时（秒）：适用于移动/删除/重命名等短任务。
pub const DEFAULT_TASK_TIMEOUT_SECS: u64 = 60;
/// 轮询任务遇到非认证错误时的基础重试间隔（毫秒）。
const TASK_POLL_RETRY_BASE_MS: u64 = 1_000;
/// 轮询任务遇到非认证错误时的最大重试间隔（毫秒）。
const TASK_POLL_RETRY_MAX_MS: u64 = 5_000;

/// 轮询重试间隔：1s、2s、4s、5s 封顶。
fn task_poll_retry_gap_ms(consecutive_failures: u32) -> u64 {
    let shift = consecutive_failures.saturating_sub(1).min(3);
    (TASK_POLL_RETRY_BASE_MS << shift).min(TASK_POLL_RETRY_MAX_MS)
}

/// 任务轮询失败后是否值得在总超时内继续重试。
///
/// 只重试临时性/传输类错误（网络失败、限流、5xx、响应异常等）；认证失效、
/// 资源不存在、明确的业务错误以及用户取消都立即返回，避免长时间空等。
fn task_poll_error_retryable(err: &Error) -> bool {
    match err {
        Error::Auth(_) | Error::NotFound(_) | Error::Unsupported(_) | Error::Canceled(_) => false,
        Error::Network(_) | Error::Io(_) => true,
        // `get` 返回 Other 通常来自响应不是合法 JSON 等整体响应异常。
        Error::Other(_) => true,
        // 429 / 5xx / -1 / 0 等临时服务端错误可重试；明确的业务码快速失败。
        Error::Server { code, .. } => {
            *code == 429 || *code == -1 || *code == 0 || (500..=599).contains(&code.abs())
        }
    }
}

/// 任务等待超时的统一错误文案。
///
/// 超时只代表本次等待结束，服务端任务可能仍在后台执行；明确提示用户稍后
/// 刷新确认、不要立即重试，避免复制/转存等操作产生重复副本。
fn task_wait_timeout_error(
    description: &str,
    timeout: Duration,
    attempts: u32,
    task_id: &str,
    last_poll_error: Option<&str>,
) -> Error {
    let mut msg = format!(
        "{description}超时（{} 秒，轮询 {attempts} 次，task_id={task_id}）：服务端任务可能仍在后台执行，请稍后刷新确认；切勿立即重试，以免产生重复副本或重复任务",
        timeout.as_secs()
    );
    if let Some(detail) = last_poll_error {
        msg.push_str(&format!("；最后一次轮询错误：{detail}"));
    }
    Error::other(msg)
}

/// 落盘的凭证结构（Python 兼容）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CredentialFile {
    #[serde(default)]
    pub schema: u32,
    #[serde(default)]
    pub cookies: BTreeMap<String, String>,
    #[serde(default)]
    pub cookie_string: String,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub saved_at: i64,
    #[serde(default)]
    pub expires_at: i64,
}

/// 内存会话。
#[derive(Debug, Clone, Default)]
pub struct Session {
    pub jar: CookieJar,
    pub source: String,
    pub saved_at: i64,
    pub expires_at: i64,
    /// 兼容手工导入的凭证：没有 saved_at 时用文件 mtime 算 7 天。
    pub file_mtime: Option<i64>,
}

impl Session {
    pub fn from_file(cf: CredentialFile, file_mtime: Option<i64>) -> Self {
        let mut jar = CookieJar::new();
        for (k, v) in cf.cookies {
            if !k.is_empty() {
                jar.set(k, v);
            }
        }
        if jar.is_empty() && !cf.cookie_string.is_empty() {
            jar = CookieJar::parse(&cf.cookie_string);
        }
        Self {
            jar,
            source: cf.source,
            saved_at: cf.saved_at,
            expires_at: cf.expires_at,
            file_mtime,
        }
    }

    pub fn to_file(&self) -> CredentialFile {
        CredentialFile {
            schema: 1,
            cookies: self.jar.map.clone(),
            cookie_string: self.jar.header(),
            source: self.source.clone(),
            saved_at: self.saved_at,
            expires_at: self.expires_at,
        }
    }

    pub fn cookie_header(&self) -> String {
        self.jar.header()
    }

    /// 必需字段是否齐全（不做时效判断）。
    pub fn validate(&self) -> std::result::Result<(), String> {
        let missing: Vec<&str> = REQUIRED_KEYS
            .iter()
            .copied()
            .filter(|k| self.jar.get(k).map(|v| v.is_empty()).unwrap_or(true))
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(format!("缺少必需 Cookie 字段：{}", missing.join("、")))
        }
    }

    /// 是否仍在有效期内（安全余量 60 秒）。
    pub fn is_valid(&self) -> bool {
        if self.validate().is_err() {
            return false;
        }
        let now = now_ts();
        if self.expires_at > 0 {
            return now + SAFETY_MARGIN_SECS < self.expires_at;
        }
        let base = if self.saved_at > 0 {
            self.saved_at
        } else {
            self.file_mtime.unwrap_or(0)
        };
        base > 0 && now - base < DEFAULT_TTL_SECS
    }

    pub fn has_puus(&self) -> bool {
        self.jar
            .get("__puus")
            .map(|v| !v.is_empty())
            .unwrap_or(false)
    }

    pub fn cookie_count(&self) -> usize {
        self.jar.len()
    }
}

/// 请求认证模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    /// 必须存在且本地未过期。
    Required,
    /// 只要求 Cookie 存在（用于 `__puus` 强制刷新）。
    AllowExpired,
}

/// 网络 + 会话，可克隆后跨任务并发使用。
#[derive(Clone)]
pub struct Api {
    http: reqwest::Client,
    data_dir: Arc<PathBuf>,
    session: Arc<Mutex<Session>>,
    /// 凭证落盘串行锁：多个并发请求各自捕获滚动 `__puus` 时，避免乱序快照互相覆盖；
    /// 持锁后重新从 session 取最新快照再写。
    persist_lock: Arc<Mutex<()>>,
    /// 临时会话（手动 Cookie 校验）只改内存，不写真实凭证文件。
    persist: bool,
}

impl Api {
    pub fn new(data_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&data_dir).map_err(Error::Io)?;
        let (session, _) = load_credentials(&data_dir);
        let http = crate::build_api_client()?;
        Ok(Self {
            http,
            data_dir: Arc::new(data_dir),
            session: Arc::new(Mutex::new(session)),
            persist_lock: Arc::new(Mutex::new(())),
            persist: true,
        })
    }

    /// 用一份临时会话复制出 Api（用于验证手动 Cookie，不污染当前会话）。
    pub fn clone_with_session(&self, session: Session) -> Self {
        Self {
            http: self.http.clone(),
            data_dir: self.data_dir.clone(),
            session: Arc::new(Mutex::new(session)),
            persist_lock: self.persist_lock.clone(),
            persist: false,
        }
    }

    pub fn snapshot(&self) -> Session {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn cookie_header(&self) -> String {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cookie_header()
    }

    pub fn has_puus(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_puus()
    }

    /// 登录态检查：本地凭证存在、字段齐全且未过期。
    ///
    /// 注意：本地记录的 `expires_at` 只作提示，不再作为硬门禁。UC会滚动续发
    /// `__puus`，而旧实现把关键 Cookie 的最小过期时间只减不增，长传输跨过它后
    /// 会被本地判定为过期、连 403 刷新兜底都走不到。现在只要必需 Cookie 还在，
    /// 就交给服务端判定；真过期时服务端返回 401/403，再按 Auth 错误提示重新登录。
    pub fn ensure_valid(&self) -> Result<()> {
        let st = self.session.lock().unwrap_or_else(|e| e.into_inner());
        st.validate().map_err(Error::auth)?;
        if !st.is_valid() {
            wp_core::log_debug!(
                "UC",
                "本地记录的凭证有效期已过，改由服务端校验（仍尝试请求并刷新滚动 Cookie）"
            );
        }
        Ok(())
    }

    /// 本地记录的凭证有效期是否已过（仅用于决定是否主动刷新派生 `__puus`）。
    pub fn locally_expired(&self) -> bool {
        !self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_valid()
    }

    /// 整体替换会话（扫码登录成功时）。
    pub fn replace_credentials(&self, jar: CookieJar, source: &str, expires_at: i64) -> Result<()> {
        let now = now_ts();
        let session = Session {
            jar,
            source: source.to_string(),
            saved_at: now,
            expires_at: if expires_at > 0 {
                expires_at
            } else {
                now + DEFAULT_TTL_SECS
            },
            file_mtime: None,
        };
        session.validate().map_err(Error::auth)?;
        save_session(&self.data_dir, &session)?;
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = session;
        Ok(())
    }

    /// 退出登录：只删本地凭证。
    pub fn logout(&self) -> Result<()> {
        let path = self.data_dir.join(CRED_FILE);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::Io(e)),
        }
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Session::default();
        Ok(())
    }

    // ───────────────────────── 请求 ─────────────────────────

    pub async fn get(&self, path: &str, extra: Vec<(String, String)>) -> Result<Value> {
        self.request_inner(AuthMode::Required, API_BASE, Method::GET, path, extra, None, UA_WEB)
            .await
    }

    pub async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.request_inner(
            AuthMode::Required,
            API_BASE,
            Method::POST,
            path,
            Vec::new(),
            Some(&body),
            UA_WEB,
        )
        .await
    }

    /// UC `file/download` with the desktop-client UA. With the browser UA,
    /// UC returns 23018 for files >100MB; the client UA returns a signed
    /// OSS direct URL for the same file (verified 172MB video).
    pub async fn post_download(&self, path: &str, body: Value) -> Result<Value> {
        self.request_inner(
            AuthMode::Required,
            API_BASE,
            Method::POST,
            path,
            Vec::new(),
            Some(&body),
            UA_CLIENT,
        )
        .await
    }

    /// 指定基址的 GET。
    ///
    /// 分享页接口（`share/sharepage/token|detail|save`）必须走
    /// `https://pc-api.uc.cn/1/clouddrive`，不能复用 `drive-pc` 基址。
    pub async fn get_at(
        &self,
        base: &str,
        path: &str,
        extra: Vec<(String, String)>,
    ) -> Result<Value> {
        self.request_inner(AuthMode::Required, base, Method::GET, path, extra, None, UA_WEB)
            .await
    }

    /// 指定基址的 POST（分享页接口用）。
    pub async fn post_at(&self, base: &str, path: &str, body: Value) -> Result<Value> {
        self.request_inner(
            AuthMode::Required,
            base,
            Method::POST,
            path,
            Vec::new(),
            Some(&body),
            UA_WEB,
        )
        .await
    }

    /// `GET member`（账号 / 容量 / 会员）。`allow_expired` 供 `__puus` 刷新使用。
    pub async fn member(&self, allow_expired: bool) -> Result<Value> {
        let mode = if allow_expired {
            AuthMode::AllowExpired
        } else {
            AuthMode::Required
        };
        // 网页端参数：`fetch_subscribe=true&_ch=home`（不传也能用，带上与网页一致）。
        let extra = vec![
            ("fetch_subscribe".to_string(), "true".to_string()),
            ("_ch".to_string(), "home".to_string()),
        ];
        self.request_inner(mode, API_BASE, Method::GET, "member", extra, None, UA_WEB)
            .await
    }

    /// `GET https://drive.uc.cn/account/info`（biz 主机，补昵称/手机号/UID）。
    ///
    /// 未登录时该接口也可能返回 `{"success":true,"data":{}}`，调用方需判空。
    pub async fn account_info(&self) -> Result<Value> {
        self.request_inner(
            AuthMode::Required,
            ACCOUNT_INFO_URL,
            Method::GET,
            "",
            Vec::new(),
            None,
            UA_WEB,
        )
        .await
    }

    /// 请求一次 `member` 以让服务端下发/刷新 `__puus`。错误只记日志。
    pub async fn refresh_puus(&self, force: bool) -> bool {
        if !force && self.has_puus() {
            return true;
        }
        match self.member(true).await {
            Ok(_) => {}
            Err(e) => {
                wp_core::log_warn!("UC", "刷新 __puus 失败：{}", wp_core::error::err_line(&e));
                // 刷新请求本身失败（网络/接口/认证）：返回 false，调用方据此区分
                // 「刷新失败」与「刷新成功但重试仍被 CDN 拒绝」。
                return false;
            }
        }
        let has = self.has_puus();
        if has {
            wp_core::log_debug!("UC", "已获取/刷新 __puus");
        }
        has
    }

    async fn request_inner(
        &self,
        mode: AuthMode,
        base: &str,
        method: Method,
        path: &str,
        extra: Vec<(String, String)>,
        body: Option<&Value>,
        ua: &str,
    ) -> Result<Value> {
        let mut params = vec![
            ("pr".to_string(), "UCBrowser".to_string()),
            ("fr".to_string(), "pc".to_string()),
            ("uc_param_str".to_string(), String::new()),
            ("__dt".to_string(), "1000".to_string()),
            ("__t".to_string(), now_ms().to_string()),
        ];
        params.extend(extra);
        let url = build_url(base, path, &params)?;

        let mut attempt = 0u32;
        loop {
            // 快照 Cookie，绝不把 MutexGuard 跨 await 持有。
            let cookie = match mode {
                AuthMode::Required => {
                    let st = self.session.lock().unwrap_or_else(|e| e.into_inner());
                    st.validate().map_err(Error::auth)?;
                    let c = st.cookie_header();
                    drop(st);
                    if c.is_empty() {
                        return Err(Error::auth("尚未登录 UC 网盘"));
                    }
                    Some(c)
                }
                AuthMode::AllowExpired => {
                    let st = self.session.lock().unwrap_or_else(|e| e.into_inner());
                    st.validate().map_err(Error::auth)?;
                    let c = st.cookie_header();
                    drop(st);
                    if c.is_empty() {
                        return Err(Error::auth("尚未登录 UC 网盘"));
                    }
                    Some(c)
                }
            };

            let mut rb = self
                .http
                .request(method.clone(), &url)
                .header(ACCEPT, "application/json, text/plain, */*")
                .header(ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9")
                .header(ORIGIN, "https://drive.uc.cn")
                .header(REFERER, "https://drive.uc.cn/")
                .header(CONTENT_TYPE, "application/json")
                .header(reqwest::header::USER_AGENT, ua);
            if let Some(c) = cookie {
                rb = rb.header(COOKIE, c);
            }
            if let Some(b) = body {
                rb = rb.json(b);
            }

            match rb.send().await {
                Ok(resp) => {
                    // 先捕获 Set-Cookie（包含错误响应里的滚动 __puus）。
                    self.capture_set_cookies(&resp);
                    let status = resp.status().as_u16();
                    let text = resp.text().await.map_err(wp_net::client::net_err)?;
                    return Self::handle_response(status, &text);
                }
                Err(e) => {
                    // 与 Python 版一致：只重试「连接未建立」；读超时/5xx 不重试，
                    // 避免对建目录/删除/分享这类非幂等 POST 造成重复操作。
                    let retryable = e.is_connect();
                    let err = wp_net::client::net_err(e);
                    if retryable && attempt < 3 {
                        attempt += 1;
                        let wait = 500u64 * (1u64 << (attempt - 1));
                        wp_core::log_debug!(
                            "UC",
                            "请求失败，{}ms 后重试（第 {} 次）：{}",
                            wait,
                            attempt,
                            wp_core::error::err_line(&err)
                        );
                        tokio::time::sleep(Duration::from_millis(wait)).await;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    fn handle_response(status: u16, text: &str) -> Result<Value> {
        let parsed = serde_json::from_str::<Value>(text);
        if status >= 400 {
            let body = parsed.as_ref().ok();
            return Err(classify_http_error(status, body, text));
        }
        let value = parsed.map_err(|e| {
            // UC 在登录态失效/被风控时会返回登录页 HTML（HTTP 200），
            // 必须映射成 Auth 错误并给出可操作提示，而不是「响应不是合法 JSON」。
            let trimmed = text.trim_start();
            if trimmed.starts_with('<')
                || text.contains("<html")
                || text.contains("<!DOCTYPE")
                || text.contains("drive.uc.cn")
                    && text.contains("login")
            {
                return Error::auth(
                    "UC 登录态无效或已过期（服务端返回登录页 HTML 而非 JSON），请重新登录后更新 Cookie",
                );
            }
            let snippet: String = text.chars().take(200).collect();
            Error::other(format!("响应不是合法 JSON（{e}）：{snippet}"))
        })?;
        check_business(&value)?;
        Ok(value)
    }

    /// 捕获并持久化 `__puus` 等关键 Cookie；返回是否有变化。
    fn capture_set_cookies(&self, resp: &Response) -> bool {
        let mut st = self.session.lock().unwrap_or_else(|e| e.into_inner());
        let old: Vec<Option<String>> = CRITICAL_KEYS
            .iter()
            .map(|k| st.jar.get(k).map(str::to_string))
            .collect();
        let mut min_expiry: Option<i64> = None;
        for hv in resp.headers().get_all(SET_COOKIE).iter() {
            let Ok(text) = hv.to_str() else { continue };
            st.jar.apply_set_cookie(text);
            if let Some(name) = set_cookie_name(text) {
                if CRITICAL_KEYS.contains(&name.as_str()) {
                    if let Some(exp) = parse_cookie_expiry(text) {
                        min_expiry = Some(min_expiry.map_or(exp, |m| m.min(exp)));
                    }
                }
            }
        }
        let new: Vec<Option<String>> = CRITICAL_KEYS
            .iter()
            .map(|k| st.jar.get(k).map(str::to_string))
            .collect();
        if old == new {
            return false;
        }
        let now = now_ts();
        st.saved_at = now;
        if let Some(exp) = min_expiry {
            st.expires_at = if st.expires_at > 0 {
                st.expires_at.min(exp)
            } else {
                exp
            };
        } else if st.expires_at <= now {
            st.expires_at = now + DEFAULT_TTL_SECS;
        }
        if !self.persist {
            return true;
        }
        drop(st);
        // 串行化凭证写入；持锁后重新取快照，确保落盘的是最新 Cookie，
        // 不会被后拿锁的旧快照覆盖。Windows 上避免并发写同一临时文件。
        let _persist_guard = self
            .persist_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let file = self
            .session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .to_file();
        if let Err(e) = save_credential_file(&self.data_dir, &file) {
            wp_core::log_warn!(
                "UC",
                "刷新 Cookie 后写回凭证失败：{}",
                wp_core::error::err_line(&e)
            );
        } else {
            wp_core::log_debug!("UC", "已写回刷新的 Cookie");
        }
        true
    }

    // ───────────────────────── 任务 ─────────────────────────

    /// 轮询 `GET task` 直到完成。默认 60 秒，适用于移动/删除/重命名等短任务；
    /// 复制等慢任务请用 [`wait_task_timeout`] 指定更长超时。
    pub async fn wait_task(&self, task_id: &str, description: &str) -> Result<Value> {
        self.wait_task_timeout(
            task_id,
            description,
            Duration::from_secs(DEFAULT_TASK_TIMEOUT_SECS),
        )
        .await
    }

    /// 轮询 `GET task` 直到任务完成（`status == 2`）或超过 `timeout`。
    ///
    /// * 认证错误（Cookie 失效）立即返回，提示重新登录；
    /// * 轮询期间的非认证传输类错误（网络抖动、限流、5xx、响应异常）不会
    ///   立刻中断等待，而是退避后在总超时内继续重试；认证失效、资源不存在
    ///   或明确的业务错误仍立即返回；
    /// * 超时只结束本次等待：服务端任务可能仍在后台执行，错误文案会提示
    ///   稍后刷新确认、不要立即重试，避免复制等操作产生重复副本。
    pub async fn wait_task_timeout(
        &self,
        task_id: &str,
        description: &str,
        timeout: Duration,
    ) -> Result<Value> {
        if task_id.is_empty() {
            return Err(Error::other("task_id 为空，无法等待任务"));
        }
        let started = Instant::now();
        let mut retry_index = 0i64;
        let mut poll_attempts = 0u32;
        let mut poll_failures = 0u32;
        let mut last_poll_error: Option<String> = None;
        loop {
            if started.elapsed() >= timeout {
                return Err(task_wait_timeout_error(
                    description,
                    timeout,
                    poll_attempts,
                    task_id,
                    last_poll_error.as_deref(),
                ));
            }
            poll_attempts = poll_attempts.saturating_add(1);
            let params = vec![
                ("task_id".to_string(), task_id.to_string()),
                ("retry_index".to_string(), retry_index.to_string()),
            ];
            let resp = match self.get("task", params).await {
                Ok(v) => {
                    poll_failures = 0;
                    last_poll_error = None;
                    retry_index += 1;
                    v
                }
                Err(e) if e.is_auth() => return Err(e),
                Err(e) if !task_poll_error_retryable(&e) => return Err(e),
                Err(e) => {
                    // 非认证错误不立即中断：任务可能仍在后台执行，一次网络抖动
                    // 就报失败会诱导用户重试，复制/转存可能因此产生重复副本。
                    poll_failures = poll_failures.saturating_add(1);
                    let detail = wp_core::error::err_line(&e);
                    wp_core::log_warn!(
                        "UC",
                        "{description}任务轮询失败（第 {poll_failures} 次，将在总超时内重试）：{detail}"
                    );
                    last_poll_error = Some(detail);
                    let remaining = timeout.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        continue;
                    }
                    let gap = Duration::from_millis(task_poll_retry_gap_ms(poll_failures));
                    tokio::time::sleep(gap.min(remaining)).await;
                    continue;
                }
            };
            let data = resp.get("data").cloned().unwrap_or(Value::Null);
            let status = as_i64(data.get("status")).unwrap_or(-1);
            let message = as_str(data.get("message")).unwrap_or_default();

            match status {
                2 => return Ok(data),
                3 => {
                    let detail = if message.is_empty() {
                        crate::compact_json(&data)
                    } else {
                        message
                    };
                    return Err(Error::server(3, format!("{description}失败：{detail}")));
                }
                _ => {}
            }

            if !message.is_empty() {
                let lower = message.to_lowercase();
                if lower.contains("capacity limit")
                    || message.contains("容量不足")
                    || NON_RETRYABLE.iter().any(|k| lower.contains(k))
                {
                    return Err(Error::server(
                        status,
                        format!("{description}失败（不可重试）：{message}"),
                    ));
                }
            }

            let gap = as_i64(data.get("tq_gap"))
                .map(|ms| (ms as f64 / 1000.0).clamp(0.2, 5.0))
                .unwrap_or(1.0);
            let remaining = timeout.saturating_sub(started.elapsed());
            tokio::time::sleep(Duration::from_secs_f64(gap).min(remaining)).await;
        }
    }
}

/// 从目录加载凭证；不存在或损坏时返回空会话。
pub fn load_credentials(data_dir: &Path) -> (Session, Option<i64>) {
    let path = data_dir.join(CRED_FILE);
    let mtime = std::fs::metadata(&path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64);
    let Some(mtime) = mtime else {
        return (Session::default(), None);
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) => {
            wp_core::log_warn!("UC", "读取凭证失败：{e}");
            return (Session::default(), Some(mtime));
        }
    };
    match serde_json::from_str::<CredentialFile>(&text) {
        Ok(cf) => {
            // 顺手收紧旧文件的权限。
            restrict_permissions(&path);
            (Session::from_file(cf, Some(mtime)), Some(mtime))
        }
        Err(e) => {
            wp_core::log_warn!("UC", "凭证文件不是合法 JSON，按未登录处理：{e}");
            (Session::default(), Some(mtime))
        }
    }
}

/// 保存会话（原子写 + 0600）。
fn save_session(data_dir: &Path, session: &Session) -> Result<()> {
    save_credential_file(data_dir, &session.to_file())
}

fn save_credential_file(data_dir: &Path, cf: &CredentialFile) -> Result<()> {
    let path = data_dir.join(CRED_FILE);
    let text = serde_json::to_string_pretty(cf)?;
    write_private(&path, text.as_bytes()).map_err(Error::Io)
}

/// 原子写文件，并在 Unix 上强制 0600（防止 umask 022 退化成 0644）。
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    // 统一走 wp-core 的进程内互斥 + 唯一临时文件 + Windows 重试替换，
    // 修复并发传输时多个任务同时刷新 Cookie 导致的落盘竞态。
    wp_core::paths::atomic_write(path, data)?;
    restrict_permissions(path);
    Ok(())
}

fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// 取 Set-Cookie 的 Cookie 名。
pub fn set_cookie_name(text: &str) -> Option<String> {
    let first = text.split(';').next()?.trim();
    let (name, _) = first.split_once('=')?;
    let name = name.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

/// 解析 Set-Cookie 的过期时间（Expires / Max-Age）。
pub fn parse_cookie_expiry(text: &str) -> Option<i64> {
    for part in text.split(';').skip(1) {
        let part = part.trim();
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.eq_ignore_ascii_case("expires") {
            if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(value.trim()) {
                return Some(dt.timestamp());
            }
        } else if name.eq_ignore_ascii_case("max-age") {
            if let Ok(secs) = value.trim().parse::<i64>() {
                return Some(now_ts() + secs);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wp-uc-test-{}-{}-{tag}",
            std::process::id(),
            now_ts()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn credential_roundtrip_and_validity() {
        let mut jar = CookieJar::new();
        jar.set("__kps", "abc");
        jar.set("__uid", "xyz");
        jar.set("__puus", "p");
        let now = now_ts();
        let s = Session {
            jar,
            source: "manual".into(),
            saved_at: now,
            expires_at: now + 3600,
            file_mtime: None,
        };
        assert!(s.is_valid());
        assert!(s.has_puus());
        let cf = s.to_file();
        assert_eq!(cf.schema, 1);
        assert!(cf.cookie_string.contains("__kps=abc"));
        let back = Session::from_file(cf, None);
        assert_eq!(back.cookie_header(), s.cookie_header());
        assert_eq!(back.source, "manual");

        let mut bad = s.clone();
        bad.jar.remove("__puus");
        assert!(!bad.is_valid());
        assert!(bad.validate().is_err());

        let mut expired = s;
        expired.expires_at = now - 1;
        assert!(!expired.is_valid());

        let mut no_expiry = back;
        no_expiry.expires_at = 0;
        no_expiry.saved_at = now - 8 * 24 * 3600;
        assert!(!no_expiry.is_valid());
    }

    #[test]
    fn ensure_valid_defers_expiry_check_to_server() {
        let dir = tmp_dir("ensure-valid-gate");
        let mut jar = CookieJar::new();
        jar.set("__kps", "k");
        jar.set("__uid", "u");
        jar.set("__puus", "p");
        let now = now_ts();
        let expired = Session {
            jar,
            source: "qrcode".into(),
            saved_at: now - 7200,
            expires_at: now - 3600,
            file_mtime: None,
        };
        save_session(&dir, &expired).unwrap();
        let api = Api::new(dir.clone()).unwrap();
        assert!(api.locally_expired());
        // 本地过期不再硬拦截，交给服务端 401/403 判定，保证滚动刷新兜底可达。
        api.ensure_valid().expect("字段齐全时不应本地直接判死");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cookie_expiry_and_name() {
        let exp = parse_cookie_expiry(
            "__puus=abc; Path=/; Domain=drive.uc.cn; Expires=Wed, 21 Oct 2026 07:28:00 GMT; HttpOnly",
        );
        assert_eq!(
            exp,
            Some(
                chrono::DateTime::parse_from_rfc2822("Wed, 21 Oct 2026 07:28:00 GMT")
                    .unwrap()
                    .timestamp()
            )
        );
        let before = now_ts();
        let exp = parse_cookie_expiry("ctoken=x; Max-Age=600").unwrap();
        assert!(exp >= before + 590 && exp <= before + 610);
        assert_eq!(
            set_cookie_name("__kps=xyz; Path=/").as_deref(),
            Some("__kps")
        );
        assert_eq!(set_cookie_name(""), None);
    }

    #[test]
    fn private_save_load_and_permission() {
        let dir = tmp_dir("cred");
        let mut jar = CookieJar::new();
        jar.set("__kps", "k");
        jar.set("__uid", "u");
        jar.set("__puus", "p");
        let now = now_ts();
        let s = Session {
            jar,
            source: "qrcode".into(),
            saved_at: now,
            expires_at: now + 3600,
            file_mtime: None,
        };
        save_session(&dir, &s).unwrap();
        let (loaded, mtime) = load_credentials(&dir);
        assert!(mtime.is_some());
        assert!(loaded.is_valid());
        assert_eq!(loaded.source, "qrcode");
        assert_eq!(loaded.cookie_header(), s.cookie_header());
        let raw = std::fs::read_to_string(dir.join(CRED_FILE)).unwrap();
        assert!(raw.contains("\"schema\": 1"));
        assert!(raw.contains("\"cookie_string\""));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(CRED_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "凭证文件必须是 0600");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn task_poll_retry_gap_backs_off_and_caps() {
        assert_eq!(task_poll_retry_gap_ms(0), 1_000);
        assert_eq!(task_poll_retry_gap_ms(1), 1_000);
        assert_eq!(task_poll_retry_gap_ms(2), 2_000);
        assert_eq!(task_poll_retry_gap_ms(3), 4_000);
        assert_eq!(task_poll_retry_gap_ms(4), 5_000);
        assert_eq!(task_poll_retry_gap_ms(99), 5_000);
    }

    #[test]
    fn task_poll_retries_only_transient_errors() {
        // 传输/临时故障在总超时内重试。
        assert!(task_poll_error_retryable(&Error::network("连接重置")));
        assert!(task_poll_error_retryable(&Error::other(
            "响应不是合法 JSON"
        )));
        assert!(task_poll_error_retryable(&Error::server(429, "限流")));
        assert!(task_poll_error_retryable(&Error::server(
            502,
            "bad gateway"
        )));
        assert!(task_poll_error_retryable(&Error::server(-1, "系统繁忙")));
        // 认证失效、资源不存在、业务码错误、取消立即返回。
        assert!(!task_poll_error_retryable(&Error::auth("登录失效")));
        assert!(!task_poll_error_retryable(&Error::not_found("任务不存在")));
        assert!(!task_poll_error_retryable(&Error::server(41017, "禁止")));
        assert!(!task_poll_error_retryable(&Error::server(3, "任务失败")));
        assert!(!task_poll_error_retryable(&Error::Canceled("取消".into())));
    }

    #[test]
    fn task_timeout_message_explains_background_execution() {
        let e = task_wait_timeout_error(
            "复制",
            Duration::from_secs(600),
            12,
            "task-1",
            Some("网络错误：连接超时"),
        );
        let text = e.to_string();
        assert!(text.contains("复制超时"), "{text}");
        assert!(text.contains("600 秒"), "{text}");
        assert!(text.contains("轮询 12 次"), "{text}");
        assert!(text.contains("task_id=task-1"), "{text}");
        assert!(text.contains("可能仍在后台执行"), "{text}");
        assert!(text.contains("稍后刷新确认"), "{text}");
        assert!(text.contains("切勿立即重试"), "{text}");
        assert!(text.contains("重复副本"), "{text}");
        assert!(
            text.contains("最后一次轮询错误：网络错误：连接超时"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn wait_task_timeout_edge_cases_do_not_hit_network() {
        let dir = tmp_dir("wait-timeout");
        let api = Api::new(dir.clone()).unwrap();
        // 空 task_id 直接报错。
        let e = api
            .wait_task_timeout("", "复制", Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("task_id 为空"));
        // 0 超时立即返回超时提示（不依赖网络/登录态）。
        let e = api
            .wait_task_timeout("t-1", "复制", Duration::ZERO)
            .await
            .unwrap_err();
        let text = e.to_string();
        assert!(text.contains("复制超时"), "{text}");
        assert!(text.contains("可能仍在后台执行"), "{text}");
        assert!(text.contains("刷新确认"), "{text}");
        assert!(text.contains("重复副本"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
