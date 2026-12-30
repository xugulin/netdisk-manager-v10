//! 天翼云盘协议层（cloud.189.cn）。
//!
//! 逆向自网页端 sub-app bundle（2026-12 版本，`chunk-common.f9b44834.js` +
//! `chunk-vendors.4293f94b.js` + `main.cc9adcae.js`）与内置 Chromium 真机抓包：
//!
//! * 鉴权：Cookie `COOKIE_LOGIN_USER`（HttpOnly，域 `.cloud.189.cn`）+ 可选 `JSESSIONID`；
//!   `COOKIE_LOGIN_USER` 是业务接口唯一必需凭证（实测只带它即可调用 `getUserBriefInfo`）。
//! * 设备头：所有 `/api/*` 请求带 `Browser-Id`（32 位 hex，持久化）、`Referer`、`Sign-Type: 1`；
//! * 会话链：`GET /api/portal/v2/getUserBriefInfo.action` → `sessionKey`；
//!   `GET /api/open/oauth2/getAccessTokenBySsKey.action`（`AppKey=600100422` + `Timestamp` +
//!   `Signature`）→ `accessToken`（约 2 小时有效，`expiresIn` 是毫秒时间戳）；
//! * 签名：`Signature = md5(sorted("k=v") 用 & 连接)`。`getAccessTokenBySsKey` 覆盖
//!   `{AppKey, Timestamp, sessionKey}`；业务签名接口（如 `getFileDownloadUrl`）覆盖
//!   `{AccessToken, Timestamp, ...业务参数}`，请求头带 `AccessToken`/`Timestamp`/`Signature`/`Sign-Type`；
//! * 包络：`{res_code:0, res_message:"成功", ...}`；上传接口是 `{code:"SUCCESS", msg, data,
//!   uploadUrls, file}`；失败时可能是 `{res_code:"InvalidSessionKey"}` 或 `{code:"..."}`；
//! * 上传：`https://upload.cloud.189.cn`（`/person/initMultiUpload` → `getUploadedPartsInfo` →
//!   `getMultiUploadUrls` → PUT 分片 → `commitMultiUploadFile`）；请求用 `SessionKey` + AES-ECB
//!   （key 为随机串 `d` 前 16 字符）+ HMAC-SHA1 + RSA PKCS#1 v1.5（`EncryptionText`）签名，
//!   见 [`upload_request`] 与 [`crate::bigint`]；
//! * 下载：`GET /api/open/file/getFileDownloadUrl.action?fileId=`（业务签名）→
//!   `download.cloud.189.cn/file/downloadFile.action?...&expired=<毫秒>`（无需 Cookie，支持 Range）。

use crate::bigint;
use crate::session::{self, Session};
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use hmac::{Hmac, Mac};
use md5::{Digest, Md5};
use serde_json::Value;
use sha1::Sha1;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use wp_core::{Error, Result};

/// 网页端 UA（与内置浏览器抓包一致）。
pub(crate) const WEB_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
/// 业务 API 前缀（网页 `apiBaseUrl = /api`）。
pub(crate) const API_BASE: &str = "https://cloud.189.cn/api";
/// 上传服务（`upload.cloud.189.cn`，与页面里的 `uploadUrl` 无关；网页上传器固定用这个域名）。
pub(crate) const UPLOAD_BASE: &str = "https://upload.cloud.189.cn";
/// `getAccessTokenBySsKey` 的固定 AppKey（前端 `getAppKey()`：字符码减 3 → "600100422"）。
pub(crate) const APP_KEY: &str = "600100422";
/// 业务请求 Referer（与抓包一致）。
pub(crate) const REFERER: &str = "https://cloud.189.cn/web/main/file/folder/-11";

// ───────────────────────── 基础工具 ─────────────────────────

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn md5_hex(data: &[u8]) -> String {
    let mut h = Md5::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

/// 取字符串字段（字符串原样、数字转字符串、其余空）。
pub(crate) fn vstr(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// 截断错误里携带的响应片段，避免把整页 HTML 塞进错误信息。
pub(crate) fn snippet(s: &str) -> String {
    wp_core::util::ellipsis(s.trim(), 160)
}

/// 按 `k` 字典序排序后拼 `k=v&k=v...`（前端 `makeSignatureParams` 的等价实现）。
pub(crate) fn signature_base(pairs: &[(String, String)]) -> String {
    let mut sorted: Vec<&(String, String)> = pairs.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// `md5(sorted("k=v"&...))`（小写 hex）——网页端 `signature()`。
pub(crate) fn sign_pairs(pairs: &[(String, String)]) -> String {
    md5_hex(signature_base(pairs).as_bytes())
}

/// 商用的「会话签名」头：`AccessToken` + `Timestamp` + 业务参数。
pub(crate) fn signed_headers(access_token: &str, ts_ms: i64, params: &[(&str, String)]) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = vec![
        ("AccessToken".to_string(), access_token.to_string()),
        ("Timestamp".to_string(), ts_ms.to_string()),
    ];
    for (k, v) in params {
        pairs.push((k.to_string(), v.clone()));
    }
    let sig = sign_pairs(&pairs);
    vec![
        ("Accept".to_string(), "application/json;charset=UTF-8".to_string()),
        ("AccessToken".to_string(), access_token.to_string()),
        ("Timestamp".to_string(), ts_ms.to_string()),
        ("Signature".to_string(), sig),
        ("Sign-Type".to_string(), "1".to_string()),
    ]
}

/// `getAccessTokenBySsKey` 的头：`AppKey` + `Timestamp` + `sessionKey`（排序后签名）。
pub(crate) fn token_headers(session_key: &str, ts_ms: i64) -> Vec<(String, String)> {
    let pairs = vec![
        ("AppKey".to_string(), APP_KEY.to_string()),
        ("Timestamp".to_string(), ts_ms.to_string()),
        ("sessionKey".to_string(), session_key.to_string()),
    ];
    let sig = sign_pairs(&pairs);
    vec![
        ("Accept".to_string(), "application/json;charset=UTF-8".to_string()),
        ("AppKey".to_string(), APP_KEY.to_string()),
        ("Timestamp".to_string(), ts_ms.to_string()),
        ("Signature".to_string(), sig),
        ("Sign-Type".to_string(), "1".to_string()),
    ]
}

// ───────────────────────── 上传签名（AES-ECB / HMAC-SHA1 / RSA） ─────────────────────────

/// AES-128-ECB + PKCS#7 填充，返回小写 hex（网页 `CryptoJS.AES.encrypt(m, key, {mode: ECB})`）。
pub(crate) fn aes_ecb_encrypt_hex(plain: &[u8], key: &[u8; 16]) -> String {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut data = plain.to_vec();
    let pad = 16 - (data.len() % 16);
    data.extend(std::iter::repeat(pad as u8).take(pad));
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.encrypt_block(&mut block);
        out.extend_from_slice(&block);
    }
    out.iter().map(|b| format!("{b:02x}")).collect()
}

/// HMAC-SHA1，返回小写 hex。
pub(crate) fn hmac_sha1_hex(key: &[u8], msg: &[u8]) -> String {
    let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(key).expect("HMAC 接受任意长度 key");
    mac.update(msg);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 生成上传请求用的随机串：`(request_id, d)`。
///
/// 网页端：`c = uuid v4`（`X-Request-ID`）；`d = 16~32 位 hex`（`n("xxxxxxxxxxxx4xxxy...").slice(0, 16+16*rand)`），
/// AES key = `d[..16]`，HMAC key = 整个 `d`，RSA 加密的也是 `d`。
pub(crate) fn random_upload_secret() -> (String, String) {
    use rand::Rng;
    let request_id = uuid::Uuid::new_v4().to_string();
    let mut rng = rand::thread_rng();
    let mut d = String::new();
    for i in 0..32 {
        if i == 12 {
            d.push('4');
        } else if i == 16 {
            d.push(['8', '9', 'a', 'b'][rng.gen_range(0..4)]);
        } else {
            d.push(['0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f']
                [rng.gen_range(0..16)]);
        }
    }
    let take = 16 + rng.gen_range(0..=16);
    d.truncate(take);
    (request_id, d)
}

/// 计算上传请求的 URL 与请求头（纯函数，便于单测）。
///
/// 返回：`(请求 URL, 请求头列表)`；`rsa_key` 为 `(pubKey base64 DER, pkId)`。
pub(crate) fn build_upload_request(
    base: &str,
    uri: &str,
    data: &[(String, String)],
    session_key: &str,
    rsa_key: (&str, &str),
    date_ms: i64,
    request_id: &str,
    secret_d: &str,
) -> Result<(String, Vec<(String, String)>)> {
    let key = secret_d.as_bytes();
    if key.len() < 16 {
        return Err(Error::other("上传随机串长度不足 16"));
    }
    let mut key16 = [0u8; 16];
    key16.copy_from_slice(&key[..16]);
    let plain = data
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&");
    let params_hex = aes_ecb_encrypt_hex(plain.as_bytes(), &key16);
    let sign_base = format!(
        "SessionKey={session_key}&Operate=GET&RequestURI={uri}&Date={date_ms}&params={params_hex}"
    );
    let sig = hmac_sha1_hex(secret_d.as_bytes(), sign_base.as_bytes());
    let encryption_text = bigint::rsa_encrypt_b64(rsa_key.0, secret_d.as_bytes())
        .ok_or_else(|| Error::other("天翼云盘上传：RSA 公钥加密失败（公钥格式异常）"))?;
    let url = format!("{base}{uri}?params={params_hex}");
    let headers = vec![
        ("SessionKey".to_string(), session_key.to_string()),
        ("Signature".to_string(), sig),
        ("X-Request-Date".to_string(), date_ms.to_string()),
        ("X-Request-ID".to_string(), request_id.to_string()),
        ("EncryptionText".to_string(), encryption_text),
        ("PkId".to_string(), rsa_key.1.to_string()),
        ("Accept".to_string(), "application/json;charset=UTF-8".to_string()),
        ("Referer".to_string(), REFERER.to_string()),
    ];
    Ok((url, headers))
}

// ───────────────────────── 错误映射 ─────────────────────────

fn err_code(v: &Value) -> String {
    for key in ["res_code", "errorCode", "code", "error", "errCode"] {
        if let Some(x) = v.get(key) {
            let s = match x {
                Value::String(s) => s.trim().to_string(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => String::new(),
            };
            if !s.is_empty() && s != "0" && s != "success" && s != "SUCCESS" && s != "true" {
                return s;
            }
            if s == "0" || s == "success" || s == "SUCCESS" {
                // 编码为成功：继续找别的错误字段（某些接口同时带 code + res_code）
                if key == "res_code" || key == "code" {
                    continue;
                }
            }
        }
    }
    String::new()
}

fn err_msg(v: &Value) -> String {
    for key in ["res_message", "message", "msg", "errMsg", "errorMsg", "desc"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    snippet(&v.to_string())
}

/// 响应是否成功。
pub(crate) fn is_ok(v: &Value) -> bool {
    if let Some(rc) = v.get("res_code") {
        let ok = match rc {
            Value::Number(n) => n.as_i64() == Some(0),
            Value::String(s) => s == "0" || s.eq_ignore_ascii_case("success"),
            _ => false,
        };
        if !ok {
            return false;
        }
        // 注意：`res_code==0` 时也可能带 `errorCode`（如 checkBatchTask 的单个子任务失败：
        // `errorCode:"InsufficientStorageSpace"` + `taskStatus:4` + `failedCount:1`），
        // 那是任务结果而非请求失败，必须交给调用方按 `failedCount`/`errorCode` 处理。
        return true;
    }
    if let Some(code) = v.get("code") {
        let ok = match code {
            Value::Number(n) => n.as_i64() == Some(0),
            Value::String(s) => s.eq_ignore_ascii_case("success") || s == "0",
            _ => false,
        };
        if !ok {
            return false;
        }
        return true;
    }
    if let Some(s) = v.get("success").and_then(Value::as_bool) {
        return s;
    }
    // 无包络字段：accessToken / sessionKey 这类裸响应按成功处理
    v.get("accessToken").is_some() || v.get("sessionKey").is_some() || v.get("data").is_some()
}

/// 把失败响应映射为统一错误。
pub(crate) fn map_error(v: &Value, http_status: Option<u16>) -> Error {
    let code = err_code(v);
    let msg = err_msg(v);
    let lower = code.to_ascii_lowercase();
    let auth_like = [
        "invalid sessionkey",
        "invalidsessionkey",
        "invalidaccesstoken",
        "accesstokenhasexired",
        "accesstokenhasexpired",
        "invaliddevicestatus",
        "notlogin",
        "unauthorized",
        "sessionexpired",
        "login expired",
        "loginrequired",
    ];
    if auth_like.iter().any(|p| lower == *p || lower.contains(p)) {
        return Error::auth(format!(
            "天翼云盘登录已失效（{code}）：请重新登录。{msg}"
        ));
    }
    if lower.contains("notfound") || lower.contains("notexist") || lower.contains("filenot") {
        return Error::not_found(format!("天翼云盘：{msg}（{code}）"));
    }
    if code.eq_ignore_ascii_case("InsufficientStorageSpace") || lower.contains("space") {
        return Error::other(format!(
            "天翼云盘空间不足或配额受限（{code}）：{msg}。请清理空间或检查账号容量后重试"
        ));
    }
    if matches!(http_status, Some(401)) {
        return Error::auth(format!("天翼云盘未授权（{code}）：{msg}"));
    }
    if let Some(s) = http_status {
        if s >= 500 {
            return Error::server(s as i64, format!("天翼云盘服务端异常：{msg}"));
        }
    }
    if code.is_empty() {
        return Error::other(format!("天翼云盘返回异常：{msg}"));
    }
    Error::server(0, format!("{code}：{msg}"))
}

// ───────────────────────── Api 本体 ─────────────────────────

struct State {
    session: Session,
    session_key: String,
    access_token: String,
    /// accessToken 过期（Unix 秒；0=未知）。
    access_expire: i64,
    /// `(pubKey, pkId, expire_unix_secs)`。
    rsa: Option<(String, String, i64)>,
}

/// 天翼云盘 API 会话（线程安全；内部 Mutex 保护）。
pub(crate) struct Api {
    pub data_dir: PathBuf,
    pub http: reqwest::Client,
    state: Mutex<State>,
}

impl Api {
    pub(crate) fn new(data_dir: PathBuf, http: reqwest::Client) -> Self {
        let mut session = session::load(&data_dir);
        if session.browser_id.trim().is_empty() {
            session.browser_id = wp_core::util::random_hex(32);
            if !session.cookie_login_user.is_empty() {
                let _ = session::save(&data_dir, &session);
            }
        }
        Self {
            data_dir,
            http,
            state: Mutex::new(State {
                session,
                session_key: String::new(),
                access_token: String::new(),
                access_expire: 0,
                rsa: None,
            }),
        }
    }

    pub(crate) fn snapshot(&self) -> Session {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).session.clone()
    }

    pub(crate) fn has_login(&self) -> bool {
        !self.snapshot().cookie_login_user.trim().is_empty()
    }

    /// 替换会话并落盘；清空派生的 sessionKey/accessToken/RSA 缓存。
    pub(crate) fn replace_session(&self, mut s: Session) -> Result<()> {
        if s.browser_id.trim().is_empty() {
            s.browser_id = wp_core::util::random_hex(32);
        }
        s.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        session::save(&self.data_dir, &s)?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.session = s;
        st.session_key.clear();
        st.access_token.clear();
        st.access_expire = 0;
        st.rsa = None;
        Ok(())
    }

    /// 只更新账号/容量字段（不改凭证）。
    pub(crate) fn update_account(&self, account: Option<&str>, display_name: Option<&str>, user_id: Option<&str>, used: u64, total: u64) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = account {
            if !a.trim().is_empty() {
                st.session.account = a.trim().to_string();
            }
        }
        if let Some(d) = display_name {
            if !d.trim().is_empty() {
                st.session.display_name = d.trim().to_string();
            }
        }
        if let Some(u) = user_id {
            if !u.trim().is_empty() {
                st.session.user_id = u.trim().to_string();
            }
        }
        if used > 0 || total > 0 {
            st.session.used_space = used;
            st.session.total_space = total;
        }
        let s = st.session.clone();
        drop(st);
        let _ = session::save(&self.data_dir, &s);
    }

    /// 清空登录态（只清本地）。
    pub(crate) fn clear(&self) -> Result<()> {
        session::remove(&self.data_dir);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.session = Session::default();
        st.session_key.clear();
        st.access_token.clear();
        st.access_expire = 0;
        st.rsa = None;
        Ok(())
    }

    fn base_headers(&self) -> Vec<(String, String)> {
        let s = self.snapshot();
        let h = vec![
            ("Cookie".to_string(), session::cookie_header(&s)),
            ("Referer".to_string(), REFERER.to_string()),
            ("Accept".to_string(), "application/json;charset=UTF-8".to_string()),
            ("Browser-Id".to_string(), s.browser_id.clone()),
            ("Sign-Type".to_string(), "1".to_string()),
        ];
        h
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        params: &[(&str, String)],
        form: Option<&[(String, String)]>,
        json_body: Option<&Value>,
        extra_headers: &[(String, String)],
    ) -> Result<Value> {
        if !self.has_login() {
            return Err(Error::auth(
                "天翼云盘未登录：请使用内置浏览器登录，或导入 COOKIE_LOGIN_USER Cookie",
            ));
        }
        let mut url = format!("{API_BASE}{path}");
        if !params.is_empty() {
            let q: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
            url.push('?');
            url.push_str(&serde_urlencoded_pairs(&q));
        }
        let mut req = self.http.request(method, &url);
        for (k, v) in self.base_headers() {
            req = req.header(&k, v);
        }
        for (k, v) in extra_headers {
            req = req.header(k, v);
        }
        if let Some(f) = form {
            let body: Vec<(&str, &str)> = f.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            req = req
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(serde_urlencoded_pairs(&body));
        }
        if let Some(b) = json_body {
            req = req
                .header("Content-Type", "application/json;charset=UTF-8")
                .body(b.to_string());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| wp_net::client::net_err(e))?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .map_err(|e| Error::network(format!("读取天翼云盘响应失败：{e}")))?;
        let v: Value = serde_json::from_str(text.trim()).map_err(|_| {
            if status == 401 || status == 403 {
                Error::auth(format!(
                    "天翼云盘登录已失效（HTTP {status}）：{}",
                    snippet(&text)
                ))
            } else if status >= 500 {
                Error::server(status as i64, format!("天翼云盘服务端异常：{}", snippet(&text)))
            } else {
                Error::other(format!(
                    "天翼云盘响应不是 JSON（HTTP {status}）：{}",
                    snippet(&text)
                ))
            }
        })?;
        if status >= 400 || !is_ok(&v) {
            return Err(map_error(&v, Some(status)));
        }
        Ok(v)
    }

    /// 未签名 GET（列目录/搜索/回收站/分享列表等）。
    ///
    /// GET 幂等：对网络错误与 HTTP 5xx（实测偶发 504 Gateway Timeout）自动重试 2 次。
    pub(crate) async fn get(&self, path: &str, params: &[(&str, String)]) -> Result<Value> {
        let mut last: Option<Error> = None;
        for attempt in 0..3u64 {
            match self
                .send(reqwest::Method::GET, path, params, None, None, &[])
                .await
            {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let transient = matches!(e.kind(), wp_core::ErrorKind::Network)
                        || matches!(&e, Error::Server { code, .. } if *code >= 500);
                    if transient && attempt < 2 {
                        wp_core::log_warn!("天翼", "GET {path} 暂时失败，重试 {}：{e}", attempt + 1);
                        last = Some(e);
                        tokio::time::sleep(std::time::Duration::from_millis(500 * (attempt + 1))).await;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| Error::network(format!("GET {path} 重试后仍失败"))))
    }

    /// 未签名 GET（纯查询，无参数）。
    pub(crate) async fn get_simple(&self, path: &str) -> Result<Value> {
        self.get(path, &[]).await
    }

    /// 表单 POST（建目录/改名/批量任务等）。
    pub(crate) async fn post_form(&self, path: &str, form: &[(String, String)]) -> Result<Value> {
        self.send(reqwest::Method::POST, path, &[], Some(form), None, &[]).await
    }

    /// JSON POST（批量分享专用）。
    pub(crate) async fn post_json(&self, path: &str, body: &Value) -> Result<Value> {
        self.send(reqwest::Method::POST, path, &[], None, Some(body), &[]).await
    }

    /// 业务签名 GET：自动带 `AccessToken` / `Timestamp` / `Signature`；token 失效时刷新重试一次。
    pub(crate) async fn signed_get(&self, path: &str, params: &[(&str, String)]) -> Result<Value> {
        let mut last_err: Option<Error> = None;
        for attempt in 0..2 {
            let token = self.access_token().await?;
            let ts = now_ms();
            let headers = signed_headers(&token, ts, params);
            match self
                .send(reqwest::Method::GET, path, params, None, None, &headers)
                .await
            {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let retryable_auth = e.is_auth()
                        && (attempt == 0)
                        && {
                            let msg = e.to_string();
                            msg.contains("InvalidAccessToken")
                                || msg.contains("AccessTokenHasExired")
                                || msg.contains("AccessTokenHasExpired")
                                || msg.contains("access token")
                        };
                    self.invalidate_access_token();
                    if retryable_auth {
                        last_err = Some(e);
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| Error::auth("天翼云盘 accessToken 获取失败")))
    }

    fn invalidate_access_token(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.access_token.clear();
        st.access_expire = 0;
    }

    /// 取 `sessionKey`（`getUserBriefInfo`），并顺带补全账号显示名。
    pub(crate) async fn session_key(&self) -> Result<String> {
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.session_key.is_empty() {
                return Ok(st.session_key.clone());
            }
        }
        let v = self.get_simple("/portal/v2/getUserBriefInfo.action").await?;
        let key = vstr(v.get("sessionKey"));
        if key.is_empty() {
            return Err(Error::auth(
                "天翼云盘登录态无效：getUserBriefInfo 未返回 sessionKey，请重新登录",
            ));
        }
        let account = vstr(v.get("userAccount"));
        let nickname = vstr(v.get("nickname"));
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.session_key = key.clone();
        if !account.is_empty() {
            st.session.account = account.clone();
            if st.session.display_name.is_empty() || st.session.display_name == account {
                st.session.display_name = session::mask_account(&account);
            }
        }
        if !nickname.is_empty() {
            st.session.display_name = nickname;
        }
        let s = st.session.clone();
        drop(st);
        let _ = session::save(&self.data_dir, &s);
        Ok(key)
    }

    /// 取 `accessToken`（`getAccessTokenBySsKey`，带 AppKey 签名）；缓存到过期前 60 秒。
    pub(crate) async fn access_token(&self) -> Result<String> {
        let now = wp_core::util::now_ts();
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.access_token.is_empty() && (st.access_expire == 0 || st.access_expire > now + 60) {
                return Ok(st.access_token.clone());
            }
        }
        let sk = self.session_key().await?;
        let ts = now_ms();
        let headers = token_headers(&sk, ts);
        let v = self
            .send(
                reqwest::Method::GET,
                "/open/oauth2/getAccessTokenBySsKey.action",
                &[("sessionKey", sk.clone())],
                None,
                None,
                &headers,
            )
            .await?;
        let token = vstr(v.get("accessToken"));
        if token.is_empty() {
            // 少数环境返回裸字符串
            let alt = v.as_str().unwrap_or("").trim().to_string();
            if alt.is_empty() {
                return Err(Error::auth(format!(
                    "天翼云盘获取 accessToken 失败：{}",
                    snippet(&v.to_string())
                )));
            }
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.access_token = alt.clone();
            st.access_expire = 0;
            return Ok(alt);
        }
        let expire = match v.get("expiresIn") {
            Some(Value::Number(n)) => {
                let x = n.as_i64().unwrap_or(0);
                if x > 100_000_000_000 {
                    x / 1000
                } else if x > 0 {
                    now + x
                } else {
                    0
                }
            }
            Some(Value::String(s)) => {
                let x = s.trim().parse::<i64>().unwrap_or(0);
                if x > 100_000_000_000 {
                    x / 1000
                } else if x > 0 {
                    now + x
                } else {
                    0
                }
            }
            _ => 0,
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.access_token = token.clone();
        st.access_expire = expire;
        Ok(token)
    }

    /// 取下载直链（业务签名）。
    pub(crate) async fn file_download_url(&self, file_id: &str) -> Result<String> {
        let fid = file_id.trim();
        if fid.is_empty() {
            return Err(Error::other("缺少 fileId，无法获取下载链接"));
        }
        let v = self
            .signed_get("/open/file/getFileDownloadUrl.action", &[("fileId", fid.to_string())])
            .await?;
        let url = vstr(v.get("fileDownloadUrl"));
        if url.is_empty() {
            return Err(Error::other(format!(
                "天翼云盘未返回下载链接：{}",
                snippet(&v.to_string())
            )));
        }
        Ok(url)
    }

    // ───────── 批量任务（删除/移动/复制/还原/彻底删除/清空/转存） ─────────

    /// 创建批量任务，返回 `taskId`。
    pub(crate) async fn batch_create(
        &self,
        task_type: &str,
        task_infos: Option<&str>,
        target_folder_id: Option<&str>,
        share_id: Option<&str>,
    ) -> Result<String> {
        let mut form: Vec<(String, String)> = vec![("type".to_string(), task_type.to_string())];
        if let Some(ti) = task_infos {
            form.push(("taskInfos".to_string(), ti.to_string()));
        }
        if let Some(t) = target_folder_id {
            if !t.is_empty() {
                form.push(("targetFolderId".to_string(), t.to_string()));
            }
        }
        if let Some(s) = share_id {
            if !s.is_empty() {
                form.push(("shareId".to_string(), s.to_string()));
            }
        }
        let v = self.post_form("/portal/createBatchTask.action", &form).await?;
        let tid = vstr(v.get("taskId"));
        if tid.is_empty() {
            return Err(Error::other(format!(
                "天翼云盘创建批量任务失败：{}",
                snippet(&v.to_string())
            )));
        }
        Ok(tid)
    }

    /// 查询批量任务状态。
    pub(crate) async fn batch_check(&self, task_id: &str, task_type: &str) -> Result<Value> {
        self.get(
            "/portal/checkBatchTask.action",
            &[
                ("taskId", task_id.to_string()),
                ("type", task_type.to_string()),
            ],
        )
        .await
    }

    /// 创建批量任务并轮询到结束（`taskStatus=4`）；返回最终状态（含 successedCount/failedCount）。
    pub(crate) async fn batch_run(
        &self,
        task_type: &str,
        task_infos: Option<&str>,
        target_folder_id: Option<&str>,
        share_id: Option<&str>,
    ) -> Result<Value> {
        // 服务端对「同一对象短时间内的相同批量请求」会返回 400 `RequestResubmit：重复提交请求`
        // （实测：删除 → 恢复 → 立即再删 必现；等 1~2 秒后重试即成功）。这里自动退避重试。
        let mut tid = String::new();
        for attempt in 0..7u32 {
            match self
                .batch_create(task_type, task_infos, target_folder_id, share_id)
                .await
            {
                Ok(t) => {
                    tid = t;
                    break;
                }
                Err(e) if e.to_string().contains("RequestResubmit") && attempt < 6 => {
                    wp_core::log_warn!(
                        "天翼",
                        "批量任务 {task_type} 被服务端判为重复提交（RequestResubmit），{}ms 后重试",
                        1500 + attempt as u64 * 400
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(1500 + attempt as u64 * 400)).await;
                }
                Err(e) => return Err(e),
            }
        }
        if tid.is_empty() {
            return Err(Error::other(format!(
                "天翼云盘批量任务 {task_type} 多次重试后仍被服务端判为重复提交（RequestResubmit）"
            )));
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let mut transient_failures = 0u32;
        loop {
            let v = match self.batch_check(&tid, task_type).await {
                Ok(v) => {
                    transient_failures = 0;
                    v
                }
                Err(e) => {
                    // 轮询是只读的：服务端偶发 5xx/网络抖动时继续等，不把整个任务判死。
                    let transient = matches!(e.kind(), wp_core::ErrorKind::Network)
                        || matches!(&e, Error::Server { code, .. } if *code >= 500);
                    transient_failures += 1;
                    if transient && transient_failures <= 10 && std::time::Instant::now() < deadline {
                        wp_core::log_warn!(
                            "天翼",
                            "批量任务 {task_type} 轮询暂时失败（第 {transient_failures} 次），继续等待：{e}"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(900)).await;
                        continue;
                    }
                    return Err(e);
                }
            };
            let status = v.get("taskStatus").and_then(Value::as_i64).unwrap_or(0);
            match status {
                4 => return Ok(v),
                -1 => {
                    let msg = vstr(v.get("res_message"));
                    return Err(Error::other(format!(
                        "天翼云盘批量任务失败（{task_type}，taskId={tid}）：{}",
                        if msg.is_empty() { "任务异常".to_string() } else { msg }
                    )));
                }
                2 => {
                    return Err(Error::other(format!(
                        "天翼云盘批量任务出现同名冲突（{task_type}，taskId={tid}）：请改名或换目标目录后重试"
                    )));
                }
                _ => {}
            }
            if std::time::Instant::now() > deadline {
                return Err(Error::other(format!(
                    "天翼云盘批量任务超时（{task_type}，taskId={tid}，最后状态 {status}）"
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        }
    }

    // ───────── 上传 ─────────

    /// 取上传 RSA 公钥（缓存到 `expire` 前 60 秒）。
    pub(crate) async fn rsa_key(&self) -> Result<(String, String)> {
        let now = wp_core::util::now_ts();
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((pk, id, exp)) = &st.rsa {
                if exp == &0 || *exp > now + 60 {
                    return Ok((pk.clone(), id.clone()));
                }
            }
        }
        let v = self.get_simple("/security/generateRsaKey.action").await?;
        let pubkey = vstr(v.get("pubKey"));
        let pkid = vstr(v.get("pkId"));
        if pubkey.is_empty() || pkid.is_empty() {
            return Err(Error::other(format!(
                "天翼云盘获取上传 RSA 公钥失败：{}",
                snippet(&v.to_string())
            )));
        }
        let exp = v
            .get("expire")
            .and_then(Value::as_i64)
            .map(|ms| if ms > 100_000_000_000 { ms / 1000 } else { now + ms })
            .unwrap_or(0);
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.rsa = Some((pubkey.clone(), pkid.clone(), exp));
        Ok((pubkey, pkid))
    }

    /// 发一次上传服务请求（`GET {UPLOAD_BASE}{uri}?params=<AES>`）。
    ///
    /// `data` 的顺序即参与 AES/HMAC 的 `k=v&...` 顺序（与网页 `Object.keys` 顺序一致）。
    pub(crate) async fn upload_request(
        &self,
        uri: &str,
        data: &[(String, String)],
    ) -> Result<Value> {
        let sk = self.session_key().await?;
        let (pubkey, pkid) = self.rsa_key().await?;
        let (request_id, secret_d) = random_upload_secret();
        let date = now_ms();
        let (url, headers) = build_upload_request(
            UPLOAD_BASE,
            uri,
            data,
            &sk,
            (&pubkey, &pkid),
            date,
            &request_id,
            &secret_d,
        )?;
        // 上传网关偶发 5xx / nginx 504 HTML：对网络错误/5xx 自动重试 2 次（init 可安全重试）。
        let mut last_err: Option<Error> = None;
        for attempt in 0..3u64 {
            let mut req = self.http.get(&url);
            for (k, v) in &headers {
                req = req.header(k, v);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) => {
                    let err = wp_net::client::net_err(e);
                    if attempt < 2 {
                        wp_core::log_warn!("天翼", "上传请求 {uri} 网络失败，重试 {}：{err}", attempt + 1);
                        last_err = Some(err);
                        tokio::time::sleep(std::time::Duration::from_millis(800 * (attempt + 1))).await;
                        continue;
                    }
                    return Err(err);
                }
            };
            let status = resp.status().as_u16();
            let text = resp
                .text()
                .await
                .map_err(|e| Error::network(format!("读取天翼云盘上传响应失败：{e}")))?;
            if status >= 500 && attempt < 2 {
                wp_core::log_warn!(
                    "天翼",
                    "上传请求 {uri} 返回 HTTP {status}（网关/服务端抖动），重试 {}",
                    attempt + 1
                );
                last_err = Some(Error::server(
                    status as i64,
                    format!("上传网关异常：{}", snippet(&text)),
                ));
                tokio::time::sleep(std::time::Duration::from_millis(800 * (attempt + 1))).await;
                continue;
            }
            let v: Value = serde_json::from_str(text.trim()).map_err(|_| {
                Error::other(format!(
                    "天翼云盘上传响应不是 JSON（HTTP {status}）：{}",
                    snippet(&text)
                ))
            })?;
            if status >= 400 || !is_ok(&v) {
                return Err(map_error(&v, Some(status)));
            }
            return Ok(v);
        }
        Err(last_err.unwrap_or_else(|| Error::other(format!("天翼云盘上传请求 {uri} 重试后仍失败"))))
    }

    /// PUT 上传分片到预签名 URL（`requestHeader` 以 `k=v&k=v` 给出）。
    pub(crate) async fn upload_put(
        &self,
        url: &str,
        request_header: &str,
        body: Vec<u8>,
    ) -> Result<Value> {
        let mut req = self.http.put(url).body(body);
        for pair in request_header.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if !k.trim().is_empty() {
                    req = req.header(k.trim(), v);
                }
            }
        }
        let resp = req.send().await.map_err(|e| wp_net::client::net_err(e))?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(text.trim()).unwrap_or_else(|_| {
            serde_json::json!({"code": if status == 200 { "SUCCESS" } else { "HttpError" }, "msg": snippet(&text), "status": status})
        });
        if status != 200 || !is_ok(&v) {
            return Err(map_error(&v, Some(status)));
        }
        Ok(v)
    }
}

/// 与 `application/x-www-form-urlencoded` 一致的编码（空格→`+`，其余按 UTF-8 百分号编码）。
pub(crate) fn serde_urlencoded_pairs(pairs: &[(&str, &str)]) -> String {
    fn enc(s: &str) -> String {
        let mut out = String::with_capacity(s.len() * 2);
        for b in s.as_bytes() {
            match *b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                    out.push(*b as char)
                }
                b' ' => out.push('+'),
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
        out
    }
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_sorts_keys_lexicographically() {
        let pairs = vec![
            ("fileId".to_string(), "123".to_string()),
            ("Timestamp".to_string(), "1700000000000".to_string()),
            ("AccessToken".to_string(), "TOKEN".to_string()),
        ];
        assert_eq!(
            signature_base(&pairs),
            "AccessToken=TOKEN&Timestamp=1700000000000&fileId=123"
        );
        // 与独立 md5 复算一致
        assert_eq!(
            sign_pairs(&pairs),
            md5_hex(b"AccessToken=TOKEN&Timestamp=1700000000000&fileId=123")
        );
    }

    #[test]
    fn token_headers_match_web_app_key() {
        let h = token_headers("fake-session-key", 1700000000000);
        let get = |k: &str| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("AppKey"), "600100422");
        assert_eq!(get("Timestamp"), "1700000000000");
        assert_eq!(get("Sign-Type"), "1");
        let expect = sign_pairs(&[
            ("AppKey".to_string(), "600100422".to_string()),
            ("Timestamp".to_string(), "1700000000000".to_string()),
            ("sessionKey".to_string(), "fake-session-key".to_string()),
        ]);
        assert_eq!(get("Signature"), expect);
    }

    #[test]
    fn signed_headers_include_business_params() {
        let h = signed_headers("AT", 1700000000000, &[("fileId", "42".to_string())]);
        let get = |k: &str| h.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("AccessToken"), "AT");
        let expect = sign_pairs(&[
            ("AccessToken".to_string(), "AT".to_string()),
            ("Timestamp".to_string(), "1700000000000".to_string()),
            ("fileId".to_string(), "42".to_string()),
        ]);
        assert_eq!(get("Signature"), expect);
        // LinkSwift 也给出同一排序：AccessToken, Timestamp, fileId
        assert_eq!(
            signature_base(&[
                ("AccessToken".to_string(), "AT".to_string()),
                ("Timestamp".to_string(), "1700000000000".to_string()),
                ("fileId".to_string(), "42".to_string()),
            ]),
            "AccessToken=AT&Timestamp=1700000000000&fileId=42"
        );
    }

    #[test]
    fn error_mapping_auth_and_quota() {
        let e = map_error(
            &serde_json::json!({"res_code":"InvalidSessionKey","res_message":"会话失效"}),
            Some(400),
        );
        assert!(e.is_auth());
        let e = map_error(
            &serde_json::json!({"res_code":"InvalidAccessToken","res_message":"token 过期"}),
            Some(400),
        );
        assert!(e.is_auth());
        let e = map_error(
            &serde_json::json!({"code":"InsufficientStorageSpace","msg":"user free space has been used up"}),
            Some(403),
        );
        assert!(!e.is_auth());
        assert!(e.to_string().contains("空间不足"));
        let e = map_error(&serde_json::json!({"res_code":"FileNotExists","res_message":"文件不存在"}), Some(400));
        assert_eq!(e.kind(), wp_core::ErrorKind::NotFound);
    }

    #[test]
    fn is_ok_variants() {
        assert!(is_ok(&serde_json::json!({"res_code":0,"res_message":"成功"})));
        assert!(is_ok(&serde_json::json!({"res_code":"0"})));
        assert!(is_ok(&serde_json::json!({"code":"SUCCESS","data":{}})));
        assert!(is_ok(&serde_json::json!({"accessToken":"x"})));
        assert!(!is_ok(&serde_json::json!({"res_code":"InvalidSessionKey"})));
        assert!(!is_ok(&serde_json::json!({"code":"InsufficientStorageSpace"})));
        // res_code=0 + errorCode 是「请求成功、子任务失败」（如批量复制空间不足），仍算请求成功
        assert!(is_ok(&serde_json::json!({"res_code":0,"errorCode":"InsufficientStorageSpace","taskStatus":4,"failedCount":1})));
        assert!(!is_ok(&serde_json::json!({"res_code":"AuditErrorCode"})));
    }

    #[test]
    fn aes_ecb_matches_known_vector() {
        // NIST AES-128 ECB 单块向量：key=000102..0f, pt=00112233..ff → 69c4e0d86a7b0430d8cdb78070b4c55a
        let key: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let pt: Vec<u8> = (0u8..16).map(|i| i * 17).collect();
        let hex = aes_ecb_encrypt_hex(&pt, &key);
        assert!(hex.starts_with("69c4e0d86a7b0430d8cdb78070b4c55a"));
        // PKCS#7：满块输入会追加一整块
        assert_eq!(hex.len(), 64);
    }

    #[test]
    fn aes_ecb_pkcs7_matches_cryptojs_style() {
        // 明文 "a=1&b=2"（7 字节）→ 填充 9 个 0x09；用固定 key 01..10 独立复算
        let key: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let hex = aes_ecb_encrypt_hex(b"a=1&b=2", &key);
        assert_eq!(hex.len(), 32);
        // 用 Python cryptography（AES-128-ECB + PKCS7）独立复算：a125836fbf783ae3ce004b3165075a79
        assert_eq!(hex, "a125836fbf783ae3ce004b3165075a79");
    }

    #[test]
    fn hmac_sha1_rfc2202_vector() {
        // RFC 2202 test case 2：key="Jefe", data="what do ya want for nothing?" → effcdf6ae5eb2fa2d27416d5f184df9c259a7c79
        assert_eq!(
            hmac_sha1_hex(b"Jefe", b"what do ya want for nothing?"),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
    }

    #[test]
    fn upload_request_headers_structure() {
        // 测试用 1024 位公钥（同 bigint 单测；临时生成，不对应真实账号密钥）。
        const TEST_SPKI: &str = "MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQC6RPaIzyNbqQym5XnP1+cL/hpNu8yqJ0Kta26o1vziAcnFbreGUSbSPMSoGPcxS2nqbu8jO4I3ApCU5gq8iw4V91SzTfMaJ8vpnDSXe0ffXw1PdUUp6t3s/n9ODUMm2r0Ytt9UHQ2jlTRGz+isOTO1GcL1OoknLxFFHI8HTa4HmwIDAQAB";
        let (url, headers) = build_upload_request(
            UPLOAD_BASE,
            "/person/initMultiUpload",
            &[
                ("parentFolderId".to_string(), "-11".to_string()),
                ("fileName".to_string(), "a.txt".to_string()),
            ],
            "fake-session-key",
            (TEST_SPKI, "pk-1"),
            1700000000000,
            "req-1",
            "0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        assert!(url.starts_with("https://upload.cloud.189.cn/person/initMultiUpload?params="));
        let get = |k: &str| headers.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()).unwrap();
        assert_eq!(get("SessionKey"), "fake-session-key");
        assert_eq!(get("X-Request-Date"), "1700000000000");
        assert_eq!(get("X-Request-ID"), "req-1");
        assert_eq!(get("PkId"), "pk-1");
        assert_eq!(get("Signature").len(), 40);
        // 无效 RSA 公钥 → 明确报错（不静默）
        assert!(build_upload_request(
            UPLOAD_BASE,
            "/person/initMultiUpload",
            &[],
            "sk",
            ("bad", "pk"),
            1,
            "r",
            "0123456789abcdef",
        )
        .is_err());
    }

    #[test]
    fn form_encoding_matches_js_style() {
        assert_eq!(
            serde_urlencoded_pairs(&[("type", "DELETE"), ("taskInfos", r#"[{"fileId":"1"}]"#)]),
            "type=DELETE&taskInfos=%5B%7B%22fileId%22%3A%221%22%7D%5D"
        );
        assert_eq!(serde_urlencoded_pairs(&[("a", "x y")]), "a=x+y");
    }

    #[test]
    fn random_upload_secret_shape() {
        let (rid, d) = random_upload_secret();
        assert_eq!(rid.len(), 36);
        assert!((16..=32).contains(&d.len()));
        assert!(d.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(d.as_bytes()[12], b'4');
    }
}
