//! 小飞机网盘协议层（api.feijipan.com）。
//!
//! 逆向自网页端 bundle（`app.1797404580054.*.js` + `chunk.*`，2026-12 版本）与内置浏览器真机抓包：
//!
//! * 基址：`https://api.feijipan.com`（网页端 `app.*.js` 中 `baseURL = "https://api.feijipan.com"`）；
//! * 鉴权：登录后 localStorage `disk-pc-vuex` 的 `common.appToken`，**所有请求都作为 query 参数
//!   `appToken`** 携带（网页端 axios 拦截器统一追加，见下）；登录接口 `POST /ws/login`
//!   `{loginName, loginPwd}` 返回 `data.appToken`，二维码登录走 WebSocket（适配器不实现，内置浏览器完成）；
//! * 公共 query：`uuid`（设备 UUID）、`devType=6`、`devCode=uuid`、`devModel`（浏览器名）、
//!   `devVersion`（浏览器主版本）、`appVersion=""`、`timestamp=<AES>`、`extra=2`、`appToken`；
//! * 签名：`timestamp` 不是时间戳明文，而是 `AES-128-ECB(PKCS7, key="dingHao-disk-app")`
//!   对**毫秒时间戳十进制字符串**加密后的 **hex**（`chunk.Login` / `app.*` 的 `util.encrypt`）；
//!   下载/转发另需 `downloadId = AES(fileId + "|" + userId)`、`auth = AES(fileId + "|" + 毫秒)`；
//! * 包络：`{code: 200, msg, data?: ..., map?: ...}`；`code` 可能是数字 `200` 或字符串 `"200"`，
//!   部分接口成功码为 `"00000"`；`code == -2` 表示登录失效（网页端会清空登录态回首页）；
//! * 注意：`/ws/*`、`/app/*` 的响应里**有时数据在 `map` 而不是 `data`**（如用户信息、上传 token、
//!   上传结果轮询），本模块原样返回根对象，由调用方按接口取 `data` / `map`。

use crate::session::{self, Session};
use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use wp_core::{Error, Result};

/// API 基址（网页端 axios `baseURL`）。
pub(crate) const API_BASE: &str = "https://api.feijipan.com";
/// 网页端地址（Referer / Origin）。
pub(crate) const WEB_ORIGIN: &str = "https://www.feijipan.com";
/// 网页端 UA（与抓包一致）。
pub(crate) const WEB_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
/// `timestamp` / `downloadId` / `auth` 共用的 AES-128 密钥（网页端 `dingHao-disk-app`）。
pub(crate) const AES_KEY: &[u8; 16] = b"dingHao-disk-app";
/// 上传（点播专业版 VOD Pro）bucket / 区域。
pub(crate) const UPLOAD_BUCKET: &str = "9b5hmmeuqkg00qf";
pub(crate) const UPLOAD_REGION: &str = "ap-shanghai";
/// 网页端声明的单文件上传上限（10GiB；`>= 10GiB` 前端直接拒绝）。
pub(crate) const MAX_UPLOAD_BYTES: u64 = 10 * 1024 * 1024 * 1024;

// ───────────────────────── AES / 签名 ─────────────────────────

/// 小飞机网盘网页端 `encrypt`：AES-128-ECB + PKCS7，输出**小写 hex**。
pub(crate) fn aes_encrypt_hex(plain: &str) -> String {
    let cipher = Aes128::new(GenericArray::from_slice(AES_KEY));
    let mut data = plain.as_bytes().to_vec();
    let pad = 16 - (data.len() % 16);
    data.extend(std::iter::repeat(pad as u8).take(pad));
    let mut out = String::with_capacity(data.len() * 2);
    for chunk in data.chunks_mut(16) {
        let block = GenericArray::from_mut_slice(chunk);
        cipher.encrypt_block(block);
        for b in block.iter() {
            out.push_str(&format!("{b:02x}"));
        }
    }
    out
}

/// 指定毫秒时间戳的 `timestamp` query 值（hex）。
pub(crate) fn timestamp_at(ms: i64) -> String {
    aes_encrypt_hex(&ms.to_string())
}

/// 当前时间的 `timestamp` query 值。
pub(crate) fn timestamp_now() -> String {
    timestamp_at(now_ms())
}

/// 当前毫秒时间戳。
pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 下载 `downloadId = AES(fileId + "|" + userId)`。
pub(crate) fn download_id(file_id: &str, user_id: &str) -> String {
    aes_encrypt_hex(&format!("{file_id}|{user_id}"))
}

/// 浏览器直下用 `auth = AES(fileId + "|" + 毫秒时间戳)`。
pub(crate) fn auth_param(file_id: &str, ms: i64) -> String {
    aes_encrypt_hex(&format!("{file_id}|{ms}"))
}

// ───────────────────────── 地址 / 参数 ─────────────────────────

/// 公共 query 参数（顺序与网页端一致：extra、devType、devModel、devVersion、appToken、timestamp、uuid、devCode）。
pub(crate) fn common_params(s: &Session, ms: i64) -> Vec<(&'static str, String)> {
    vec![
        ("extra", "2".to_string()),
        ("devType", "6".to_string()),
        ("devModel", "chrome".to_string()),
        ("devVersion", "159".to_string()),
        ("appVersion", String::new()),
        ("appToken", s.app_token.clone()),
        ("timestamp", timestamp_at(ms)),
        ("uuid", s.uuid.clone()),
        ("devCode", s.uuid.clone()),
    ]
}

/// 把参数拼成 query 串（值做 URL 编码；`application/x-www-form-urlencoded` 语义）。
pub(crate) fn encode_query(params: &[(&str, String)]) -> String {
    let mut out = String::new();
    for (k, v) in params {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(&encode_component(k));
        out.push('=');
        out.push_str(&encode_component(v));
    }
    out
}

/// 精确复刻 JS `encodeURIComponent`：保留 `A-Za-z0-9-_.!~*'()`，其余按 UTF-8 字节 `%XX`（大写）。
pub(crate) fn encode_component(s: &str) -> String {
    const KEEP: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_.!~*'()";
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.as_bytes() {
        if KEEP.contains(b) {
            out.push(*b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
    out
}

/// 下载/转发接口的公共 query：**不带 `extra=2`**。
///
/// 实测 `GET /ws/file/redirect` 带上 `extra=2` 会返回「参数有误」（HTML 提示），
/// 网页端下载辅助函数也不传 `extra`；同时必须带 `auth = AES(fileId|毫秒)`。
pub(crate) fn build_download_url(
    path: &str,
    s: &Session,
    extra: &[(&str, String)],
    ms: i64,
) -> String {
    let mut params: Vec<(&str, String)> = vec![
        ("uuid", s.uuid.clone()),
        ("devType", "6".to_string()),
        ("devCode", s.uuid.clone()),
        ("devModel", "chrome".to_string()),
        ("devVersion", "159".to_string()),
        ("appVersion", String::new()),
        ("timestamp", timestamp_at(ms)),
        ("appToken", s.app_token.clone()),
    ];
    for (k, v) in extra {
        params.retain(|(pk, _)| pk != k);
        params.push((k, v.clone()));
    }
    let sep = if path.contains('?') { '&' } else { '?' };
    format!("{API_BASE}{path}{sep}{}", encode_query(&params))
}

/// 拼接带 query 的完整 URL；`params` 追加在公共参数之后（同名覆盖公共参数）。
pub(crate) fn build_url(path: &str, s: &Session, extra: &[(&str, String)], ms: i64) -> String {
    let mut params = common_params(s, ms);
    for (k, v) in extra {
        params.retain(|(pk, _)| pk != k);
        params.push((k, v.clone()));
    }
    let sep = if path.contains('?') { '&' } else { '?' };
    format!("{API_BASE}{path}{sep}{}", encode_query(&params))
}

// ───────────────────────── 错误码 ─────────────────────────

/// 把业务 `code` 映射为统一错误。
pub(crate) fn map_biz_error(code: &str, msg: &str) -> Error {
    match code {
        // 登录失效：网页端拦截器收到 -2 会清登录态并回首页
        "-2" | "-200" => Error::auth(format!("小飞机网盘登录已失效（{code}）：{msg}，请重新登录")),
        "-1" => Error::other(format!("小飞机网盘操作失败（-1）：{msg}")),
        "401" | "403" | "40100" => Error::auth(format!("小飞机网盘未授权（{code}）：{msg}")),
        "" => Error::other(format!("小飞机网盘接口错误（未知错误码）：{msg}")),
        other => Error::other(format!("小飞机网盘接口错误（{other}）：{msg}")),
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

/// 业务码是否成功（`200` / `"200"` / `"00000"`；网页端拦截器同款判定）。
pub(crate) fn is_ok_code(code: &str) -> bool {
    code == "200" || code == "00000"
}

/// 校验响应包络，返回完整根对象（数据可能位于 `data` 或 `map`，由调用方取）。
pub(crate) fn check_root(root: &Value) -> Result<Value> {
    let code = vstr(root.get("code"));
    if is_ok_code(&code) {
        return Ok(root.clone());
    }
    let msg = {
        let m = vstr(root.get("msg"));
        if m.is_empty() {
            vstr(root.get("message"))
        } else {
            m
        }
    };
    Err(map_biz_error(&code, &msg))
}

// ───────────────────────── API 客户端 ─────────────────────────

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

    /// 只更新内存/磁盘里的容量缓存。
    pub(crate) fn update_usage(&self, used: u64, total: u64) {
        let mut g = self.session.lock().unwrap_or_else(|e| e.into_inner());
        g.used_space = used;
        g.total_space = total;
        let _ = session::save(&self.data_dir, &g);
    }

    /// 退出登录：清内存 + 删文件（**只清本地**，不调用服务端注销）。
    pub(crate) fn clear(&self) -> Result<()> {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Session::default();
        session::remove(&self.data_dir);
        Ok(())
    }

    fn apply_common(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req = req
            .header("Accept", "application/json, text/plain, */*")
            .header("Origin", WEB_ORIGIN)
            .header("Referer", format!("{WEB_ORIGIN}/"))
            .header("User-Agent", WEB_UA);
        let _ = &mut req;
        req
    }

    /// GET，返回完整响应根对象（不校验包络）。
    pub(crate) async fn get_raw(&self, path: &str, extra: &[(&str, String)]) -> Result<Value> {
        let s = self.snapshot();
        if s.app_token.trim().is_empty() {
            return Err(Error::auth(
                "小飞机网盘未登录：请用内置浏览器登录，或粘贴 appToken",
            ));
        }
        let url = build_url(path, &s, extra, now_ms());
        let req = self.apply_common(self.http.get(&url));
        self.send_json(req).await
    }

    /// POST（JSON body），返回完整响应根对象（不校验包络）。
    pub(crate) async fn post_raw(&self, path: &str, body: &Value) -> Result<Value> {
        let s = self.snapshot();
        if s.app_token.trim().is_empty() {
            return Err(Error::auth(
                "小飞机网盘未登录：请用内置浏览器登录，或粘贴 appToken",
            ));
        }
        let url = build_url(path, &s, &[], now_ms());
        let body_text = serde_json::to_string(body)?;
        let req = self
            .apply_common(self.http.post(&url))
            .header("Content-Type", "application/json;charset=UTF-8")
            .body(body_text);
        self.send_json(req).await
    }

    async fn send_json(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let resp = req.send().await.map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(wp_net::net_err)?;
        match serde_json::from_str::<Value>(&text) {
            Ok(v) => Ok(v),
            Err(e) => {
                if (200..300).contains(&status) {
                    Err(Error::other(format!(
                        "小飞机网盘响应不是合法 JSON（HTTP {status}）：{e}（{}）",
                        snippet(&text)
                    )))
                } else {
                    Err(wp_net::http_status_error(status, &text))
                }
            }
        }
    }

    /// GET 并校验包络，返回完整根对象。
    pub(crate) async fn get(&self, path: &str, extra: &[(&str, String)]) -> Result<Value> {
        let root = self.get_raw(path, extra).await?;
        check_root(&root)
    }

    /// POST 并校验包络，返回完整根对象。
    pub(crate) async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        let root = self.post_raw(path, body).await?;
        check_root(&root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timestamp_matches_real_capture_vector() {
        // 真机抓包向量：timestamp=15d016d50a01c565d5084a318b5c444f ↔ 1798649165901
        assert_eq!(
            timestamp_at(1798649165901),
            "15d016d50a01c565d5084a318b5c444f"
        );
        // 第二次抓包向量
        assert_eq!(
            timestamp_at(1798649184280),
            "378d2f7316d8fb8bd38c3d9ce9966f6a"
        );
    }

    #[test]
    fn download_id_and_auth_vectors() {
        assert_eq!(
            download_id("F1", "U1"),
            "c1c9f84ccc9fc16686930b10dc16da34"
        );
        assert_eq!(
            auth_param("12345678", 1798649165901),
            "e56c65456a0dd56766c8272bc28dd02f63bce3da8ea30262030274bb3551b6a5"
        );
        assert_eq!(
            download_id("0", "1798649165901"),
            "781643cff508781e3e146ff98f6109f8"
        );
    }

    #[test]
    fn aes_output_is_32_hex_for_short_input() {
        let v = aes_encrypt_hex("1");
        assert_eq!(v.len(), 32);
        assert!(v.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn encode_component_matches_js() {
        assert_eq!(encode_component("a b"), "a%20b");
        assert_eq!(encode_component("a+b/c=d&e"), "a%2Bb%2Fc%3Dd%26e");
        assert_eq!(encode_component("A-Z_0.9!~*'()"), "A-Z_0.9!~*'()");
        assert_eq!(encode_component("中文"), "%E4%B8%AD%E6%96%87");
    }

    #[test]
    fn query_keeps_common_params_and_overrides() {
        let mut s = Session::default();
        s.app_token = "fake-token".into();
        s.uuid = "uuid-1".into();
        let url = build_url(
            "/app/record/file/list",
            &s,
            &[
                ("offset", "1".into()),
                ("limit", "110".into()),
                ("folderId", "0".into()),
                ("appToken", "override".into()),
            ],
            1798649165901,
        );
        assert!(url.starts_with("https://api.feijipan.com/app/record/file/list?"));
        assert!(url.contains("devType=6"));
        assert!(url.contains("devCode=uuid-1"));
        assert!(url.contains("uuid=uuid-1"));
        assert!(url.contains("extra=2"));
        assert!(url.contains("timestamp=15d016d50a01c565d5084a318b5c444f"));
        assert!(url.contains("offset=1"));
        assert!(url.contains("folderId=0"));
        assert_eq!(url.matches("appToken=").count(), 1);
        assert!(url.contains("appToken=override"));
        // 公共参数不重复
        assert_eq!(url.matches("devType=").count(), 1);
    }

    #[test]
    fn ok_code_accepts_number_and_string() {
        assert!(is_ok_code("200"));
        assert!(is_ok_code("00000"));
        assert!(!is_ok_code("201"));
        assert!(!is_ok_code("-2"));
        assert!(check_root(&json!({"code": 200, "data": {"a": 1}})).is_ok());
        assert!(check_root(&json!({"code": "200", "map": {}})).is_ok());
        assert!(check_root(&json!({"code": "00000"})).is_ok());
    }

    #[test]
    fn business_error_mapping() {
        assert!(check_root(&json!({"code": -2, "msg": "登录失效"})).unwrap_err().is_auth());
        let e = check_root(&json!({"code": -1, "msg": "参数错误"})).unwrap_err();
        assert!(e.to_string().contains("参数错误"));
        // 兼容 message 字段
        let e = check_root(&json!({"code": 500, "message": "服务异常"})).unwrap_err();
        assert!(e.to_string().contains("服务异常"));
        let e = check_root(&json!({"code": 500})).unwrap_err();
        assert!(e.to_string().contains("未知错误码") || e.to_string().contains("500"));
    }

    #[test]
    fn vstr_handles_types() {
        assert_eq!(vstr(Some(&json!("x"))), "x");
        assert_eq!(vstr(Some(&json!(12))), "12");
        assert_eq!(vstr(Some(&Value::Null)), "");
        assert_eq!(vstr(None), "");
    }

    #[test]
    fn snippet_truncates() {
        let long = "a".repeat(300);
        let s = snippet(&long);
        assert!(s.ends_with('…'));
        assert_eq!(s.chars().count(), 241);
    }
}
