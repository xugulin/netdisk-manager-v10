//! Mega 业务 API 客户端（`https://g.api.mega.co.nz/cs`）。
//!
//! 逆向事实（真机抓包验证）：
//! * 请求：`POST /cs?id=<自增>&sid=<会话>`，body 为 JSON 数组（如 `[{"a":"f","c":1,"r":1}]`），
//!   响应为等长 JSON 数组；元素为负整数表示错误码。
//! * `id` 为客户端自增计数，`sid` 放 query；登录前（`us0`/`us`）不带 `sid`。
//! * 触发 402 时返回 `X-Hashcash: 1:<easiness>:?:<token>`，需带 `X-Hashcash: 1:<token>:<解>`
//!   重试（见 [`crypto::hashcash_solve`]）。本适配器在登录口令流程里实现了该求解。
//! * 账号信息：`{"a":"ug"}`；容量：`{"a":"uq","strg":1,"xfer":1,"pro":1,"v":2}` →
//!   `mstrg`（总字节）/`cstrg`（已用字节）。

use crate::crypto;
use crate::session::{self, MegaSession};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use wp_core::model::Quota;
use wp_core::{Error, Result};

pub const API_BASE: &str = "https://g.api.mega.co.nz/cs";
/// 非浏览器 User-Agent（重要！见下）。
///
/// 真机发现：给 `/cs` 请求带 **Chrome 浏览器 UA** 时，Mega 服务端会按「网页端树缓存」返回
/// **过期全树**（刚 `a:"p"` 新建的节点连续多次 `a:"f"` 都看不到）；改成自有 UA 后立刻返回新树。
/// 因此 API/上传/下载统一用自有 UA，不伪装浏览器。
pub const API_UA: &str = "wp-drive-mega/1.0";

pub struct Api {
    pub data_dir: PathBuf,
    pub http: reqwest::Client,
    state: Mutex<ApiState>,
}

struct ApiState {
    session: MegaSession,
    seq: u64,
    /// 已解密的 RSA 私钥明文（登录后由 `ug.privk` 或 `us.privk` 得到）。
    privk_raw: Option<Vec<u8>>,
    user: Option<Value>,
}

impl Api {
    pub fn new(data_dir: PathBuf, http: reqwest::Client) -> Self {
        let session = session::load(&data_dir).unwrap_or_default();
        Self {
            data_dir,
            http,
            state: Mutex::new(ApiState {
                session,
                seq: 1,
                privk_raw: None,
                user: None,
            }),
        }
    }

    pub fn snapshot(&self) -> MegaSession {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session
            .clone()
    }

    pub fn is_logged_in(&self) -> bool {
        self.snapshot().is_valid()
    }

    /// 替换会话并落盘（清掉旧账号缓存）。
    pub fn replace_session(&self, s: MegaSession) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.session = s;
        st.privk_raw = None;
        st.user = None;
        session::save(&self.data_dir, &st.session)
            .map_err(|e| Error::Io(std::io::Error::other(format!("保存 Mega 会话失败：{e}"))))?;
        Ok(())
    }

    /// 清空本地会话（不吊销服务端 sid；`logout` 只清本地）。
    pub fn clear(&self) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.session = MegaSession::default();
        st.privk_raw = None;
        st.user = None;
        session::remove(&self.data_dir);
        Ok(())
    }

    /// 用账号接口返回的邮箱/昵称/handle 补全会话并落盘。
    pub fn update_meta(&self, email: &str, name: &str, handle: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !email.trim().is_empty() {
            st.session.email = email.trim().to_string();
        }
        if !name.trim().is_empty() {
            st.session.name = name.trim().to_string();
        }
        if !handle.trim().is_empty() {
            st.session.user_handle = handle.trim().to_string();
        }
        st.session.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let _ = session::save(&self.data_dir, &st.session);
    }

    fn next_id(&self) -> u64 {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let id = st.seq;
        st.seq = st.seq.wrapping_add(1).max(1);
        id
    }

    fn invalidate_user_cache(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.user = None;
    }

    /// 发一条 API 请求，返回响应数组的第一个元素（值或错误）。
    pub async fn request(&self, payload: Value) -> Result<Value> {
        let sid = self.snapshot().sid;
        if sid.trim().is_empty() {
            return Err(Error::auth(
                "Mega 未登录：请使用内置浏览器登录，或导入包含 sid 与 k 的会话 JSON",
            ));
        }
        self.send(payload, Some(&sid)).await
    }

    /// 带显式 sid（空串 = 登录前）发送，并处理 402 Hashcash。
    async fn send(&self, payload: Value, sid: Option<&str>) -> Result<Value> {
        let body = if payload.is_array() {
            payload
        } else {
            Value::Array(vec![payload])
        };
        let body_text = serde_json::to_string(&body)
            .map_err(|e| Error::other(format!("请求序列化失败：{e}")))?;
        let mut hashcash: Option<String> = None;
        for attempt in 0..4 {
            let id = self.next_id();
            let mut url = format!("{API_BASE}?id={id}");
            if let Some(s) = sid {
                if !s.is_empty() {
                    url.push_str("&sid=");
                    url.push_str(s);
                }
            }
            let mut req = self
                .http
                .post(&url)
                .header("Content-Type", "application/json")
                .header("User-Agent", API_UA)
                .timeout(Duration::from_secs(90))
                .body(body_text.clone());
            if let Some(h) = &hashcash {
                req = req.header("X-Hashcash", h);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| Error::network(format!("Mega API 请求失败：{e}")))?;
            let status = resp.status();
            if status.as_u16() == 402 && attempt < 3 {
                if let Some(hc) = resp.headers().get("x-hashcash").and_then(|v| v.to_str().ok()) {
                    let parts: Vec<&str> = hc.split(':').collect();
                    if parts.len() == 4 && parts[0].parse::<u32>().map(|x| x == 1).unwrap_or(false) {
                        let easiness: u32 = parts[1].parse().unwrap_or(0);
                        let token = parts[3];
                        let sol = crypto::hashcash_solve(token, easiness).map_err(|e| {
                            Error::other(format!("Mega 要求 Hashcash 校验，但求解失败：{e}"))
                        })?;
                        hp::log_debug("Mega", "收到 402 Hashcash 挑战，已求解并重试");
                        hashcash = Some(sol);
                        continue;
                    }
                }
                return Err(Error::server(
                    402,
                    "Mega 要求 Hashcash 校验（402），但响应头缺少可识别的 X-Hashcash",
                ));
            }
            let text = resp
                .text()
                .await
                .map_err(|e| Error::network(format!("读取 Mega API 响应失败：{e}")))?;
            if !status.is_success() {
                return Err(Error::server(
                    status.as_u16() as i64,
                    format!("Mega API HTTP {}：{}", status.as_u16(), snippet(&text)),
                ));
            }
            let v: Value = serde_json::from_str(text.trim()).map_err(|e| {
                Error::server(
                    0,
                    format!("Mega API 响应不是 JSON（{e}）：{}", snippet(&text)),
                )
            })?;
            let arr = match v {
                Value::Array(a) => a,
                other => vec![other],
            };
            let first = arr.into_iter().next().unwrap_or(Value::Null);
            return value_result(first);
        }
        Err(Error::network("Mega API 重试次数耗尽（Hashcash）"))
    }

    /// 登录（邮箱 + 口令）：支持 v1（旧账户，`prepare_key`）与 v2（PBKDF2-SHA512）。
    ///
    /// 两步验证（MFA）与密钥生成（`tsid`）不走口令 API，请改用内置浏览器登录。
    pub async fn login_password(&self, email: &str, password: &str) -> Result<MegaSession> {
        let email = email.trim();
        if email.is_empty() || password.is_empty() {
            return Err(Error::auth("Mega 口令登录需要邮箱与密码"));
        }
        let us0 = self
            .send(json!({"a": "us0", "user": email}), None)
            .await
            .map_err(|e| Error::auth(format!("Mega 取账号盐值失败：{e}")))?;
        let version = us0.get("v").and_then(Value::as_u64).unwrap_or(1) as u32;
        let salt = us0.get("s").and_then(Value::as_str).map(|s| s.to_string());
        let (enc_key, uh) =
            crypto::derive_login(email, password, version, salt.as_deref()).map_err(Error::other)?;
        let us = self
            .send(
                json!({"a": "us", "user": email, "uh": uh}),
                None,
            )
            .await
            .map_err(|e| {
                Error::auth(format!(
                    "Mega 登录失败（邮箱/密码不正确，或账号启用了两步验证，需用内置浏览器登录）：{e}"
                ))
            })?;
        if us.get("tsid").is_some() {
            return Err(Error::auth(
                "Mega 账号需要密钥生成/两步验证，口令 API 不支持；请使用内置浏览器登录",
            ));
        }
        let k_b64 = us
            .get("k")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::auth("Mega 登录响应缺少主密钥 k"))?;
        let master = crypto::aes_ecb_decrypt(&enc_key, &crypto::b64u_decode(k_b64).map_err(Error::auth)?)
            .map_err(|e| Error::auth(format!("主密钥解密失败（口令不符？）：{e}")))?;
        if master.len() != 16 && master.len() != 32 {
            return Err(Error::auth("主密钥长度异常"));
        }
        let privk_b64 = us
            .get("privk")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::auth("Mega 登录响应缺少 privk（账号可能未完成密钥初始化）"))?;
        let privk_raw = crypto::aes_ecb_decrypt(
            &master,
            &crypto::b64u_decode(privk_b64).map_err(Error::auth)?,
        )
        .map_err(|e| Error::auth(format!("私钥解密失败：{e}")))?;
        let csid = us
            .get("csid")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::auth("Mega 登录响应缺少 csid"))?;
        let (sid, handle_from_sid) = crate::rsa::decrypt_csid(csid, &privk_raw)
            .map_err(|e| Error::auth(format!("解密会话 id 失败：{e}")))?;
        let u = us.get("u").and_then(Value::as_str).unwrap_or("").to_string();
        if !u.is_empty() && u != handle_from_sid {
            return Err(Error::auth("会话 id 内的用户 handle 与响应不一致"));
        }
        let s = MegaSession {
            sid,
            master_key: master,
            user_handle: if u.is_empty() { handle_from_sid } else { u },
            email: email.to_string(),
            name: String::new(),
            saved_at: String::new(),
        };
        self.replace_session(s.clone())?;
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.privk_raw = Some(privk_raw);
        }
        // 拉取账号信息补全展示字段（失败不致命：登录态已建立）。
        if let Ok(info) = self.user_info().await {
            let mut s = self.snapshot();
            if s.email.is_empty() {
                s.email = info.email.clone();
            }
            s.name = info.name.clone();
            if s.user_handle.is_empty() {
                s.user_handle = info.user_handle.clone();
            }
            let _ = session::save(&self.data_dir, &s);
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.session = s;
        }
        Ok(self.snapshot())
    }

    /// `a:"ug"`：账号信息（邮箱/姓名/handle/加密私钥/主密钥包装）。
    pub async fn user_info(&self) -> Result<UserInfo> {
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(v) = &st.user {
                return Ok(UserInfo::from_value(v));
            }
        }
        let v = self.request(json!({"a": "ug"})).await.map_err(|e| match e {
            Error::NotFound(_) | Error::Server { code: -9, .. } => {
                Error::auth("Mega 会话已失效，请重新登录")
            }
            other => other,
        })?;
        let info = UserInfo::from_value(&v);
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.user = Some(v);
        }
        Ok(info)
    }

    /// 读取/解密 RSA 私钥明文（供 RSA 包装的节点密钥使用）；失败返回 None。
    pub async fn privk_raw(&self) -> Option<Vec<u8>> {
        {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(k) = &st.privk_raw {
                return Some(k.clone());
            }
        }
        let info = self.user_info().await.ok()?;
        let enc = info.privk_b64?;
        let master = self.snapshot().master_key;
        let raw = crypto::aes_ecb_decrypt(&master, &crypto::b64u_decode(&enc).ok()?).ok()?;
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.privk_raw = Some(raw.clone());
        Some(raw)
    }

    /// `a:"uq"`：容量（`mstrg` 总量 / `cstrg` 已用，单位字节）。
    pub async fn quota(&self) -> Result<Option<Quota>> {
        let v = self
            .request(json!({"a": "uq", "strg": 1, "xfer": 1, "pro": 1, "v": 2}))
            .await?;
        let total = num_to_u64(v.get("mstrg")).unwrap_or(0);
        let used = num_to_u64(v.get("cstrg")).unwrap_or(0);
        if total == 0 && used == 0 {
            return Ok(None);
        }
        let used = used.min(total.max(used));
        Ok(Some(Quota {
            total,
            used,
            free: total.saturating_sub(used),
        }))
    }

    pub fn invalidate(&self) {
        self.invalidate_user_cache();
    }
}

/// `ug` 响应里对展示有用的字段。
#[derive(Debug, Clone, Default)]
pub struct UserInfo {
    pub user_handle: String,
    pub email: String,
    pub name: String,
    /// 加密的 RSA 私钥（base64url；用主密钥 AES-ECB 解密）。
    pub privk_b64: Option<String>,
    pub raw: Value,
}

impl UserInfo {
    pub fn from_value(v: &Value) -> Self {
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let dec = |k: &str| -> String {
            let raw = s(k);
            if raw.is_empty() {
                return String::new();
            }
            crypto::b64u_decode(&raw)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .unwrap_or(raw)
        };
        let first = dec("firstname");
        let last = dec("lastname");
        let mut name = s("name");
        if name.is_empty() {
            name = match (first.trim().is_empty(), last.trim().is_empty()) {
                (false, false) => format!("{} {}", first.trim(), last.trim()),
                (false, true) => first.trim().to_string(),
                (true, false) => last.trim().to_string(),
                _ => String::new(),
            };
        }
        Self {
            user_handle: s("u"),
            email: s("email"),
            name,
            privk_b64: v
                .get("privk")
                .and_then(Value::as_str)
                .filter(|x| !x.is_empty())
                .map(|x| x.to_string()),
            raw: v.clone(),
        }
    }
}

/// 数值字段（整数或浮点）转 u64。
pub fn num_to_u64(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i < 0 {
                    return None;
                }
                return Some(i as u64);
            }
            n.as_f64().map(|f| f.max(0.0).round() as u64)
        }
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

/// 负错误码 → 统一错误。
pub fn mega_error(code: i64) -> Error {
    let msg = mega_error_message(code);
    match code {
        -9 | -8 => Error::not_found(format!("Mega：{msg}（{code}）")),
        // 限流 / 临时不可用：映射为可重试的网络类错误（transfer 会退避重试）
        -3 | -11 | -12 | -14 | -19 | -20 | -22 => {
            Error::network(format!("Mega：{msg}（{code}）"))
        }
        // 配额/参数/冲突等：不可重试
        -2 | -4 | -5 | -7 | -10 | -15 | -21 => Error::server(code, msg),
        -6 | -13 | -17 => Error::auth(format!("Mega：{msg}（{code}）")),
        _ => Error::server(code, msg),
    }
}

/// Mega API 错误码中文说明（参考公开 SDK 的 `api_strerror` 约定）。
pub fn mega_error_message(code: i64) -> &'static str {
    match code {
        -1 => "内部错误",
        -2 => "参数错误",
        -3 => "请稍后重试（EAGAIN）",
        -4 => "存储空间不足（EOVERQUOTA）",
        -5 => "密钥错误（EKEY）",
        -6 => "访问被拒绝（EACCESS）",
        -7 => "对象已存在（EEXIST）",
        -8 => "对象不存在（ENOENT）",
        -9 => "对象不存在或会话已失效（ENOENT）",
        -10 => "缺少用户密钥（EUSERKEYMISSING）",
        -11 => "临时不可用（ETEMPUNAVAIL）",
        -12 => "请求过于频繁/尝试过多（ETOOMANY）",
        -13 => "账号或操作被阻断（EBLOCKED）",
        -14 => "请求过于频繁（ETOOMANY）",
        -15 => "存储空间不足",
        -16 => "繁忙（EBUSY）",
        -17 => "账号被阻断（EBLOCKED）",
        -18 => "未知错误",
        -19 => "尝试过多（ETOOMANY）",
        -20 => "尝试过多（ETOOMANY）",
        -21 => "超出存储配额",
        -22 => "尝试过多（ETOOMANY）",
        _ => "未知 Mega 错误",
    }
}

/// 响应元素统一处理：负整数/含 `e` 的错误对象 → `Err`；其余原样返回。
fn value_result(v: Value) -> Result<Value> {
    match &v {
        Value::Number(n) => {
            if let Some(code) = n.as_i64() {
                if code < 0 {
                    return Err(mega_error(code));
                }
            }
            Ok(v)
        }
        Value::Object(obj) => {
            if let Some(code) = obj.get("e").and_then(Value::as_i64) {
                if code < 0 {
                    return Err(mega_error(code));
                }
            }
            Ok(v)
        }
        _ => Ok(v),
    }
}

pub fn snippet(s: &str) -> String {
    let t: String = s.chars().take(240).collect();
    if t.len() < s.len() {
        format!("{t}…")
    } else {
        t
    }
}

mod hp {
    pub fn log_debug(tag: &str, msg: &str) {
        wp_core::log_debug!(tag, "{}", msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_mapping_kinds() {
        assert_eq!(mega_error(-9).is_auth(), false);
        assert!(matches!(mega_error(-9), Error::NotFound(_)));
        assert!(mega_error(-12).retryable());
        assert!(mega_error(-11).retryable());
        assert!(mega_error(-6).is_auth());
        assert!(matches!(mega_error(-2), Error::Server { code: -2, .. }));
        assert_eq!(mega_error_message(-4), "存储空间不足（EOVERQUOTA）");
        assert!(mega_error_message(-9999).contains("未知"));
    }

    #[test]
    fn value_result_handles_errors_and_objects() {
        assert!(value_result(json!(-9)).is_err());
        assert!(value_result(json!({"e": -4})).is_err());
        assert!(value_result(json!(0)).is_ok());
        assert_eq!(value_result(json!([1, 2])).unwrap(), json!([1, 2]));
        assert_eq!(value_result(json!({"ok": 1})).unwrap()["ok"], 1);
    }

    #[test]
    fn user_info_decodes_fields() {
        // firstname/lastname 是 base64url 编码的 UTF-8；name 明文
        let fname = crypto::b64u_encode("谷".as_bytes());
        let lname = crypto::b64u_encode("霖".as_bytes());
        let v = json!({
            "u": "FakeHandle1",
            "email": "demo@example.com",
            "firstname": fname,
            "lastname": lname,
            "privk": "ZmFrZQ",
            "name": "",
        });
        let info = UserInfo::from_value(&v);
        assert_eq!(info.user_handle, "FakeHandle1");
        assert_eq!(info.email, "demo@example.com");
        assert_eq!(info.name, "谷 霖");
        assert_eq!(info.privk_b64.as_deref(), Some("ZmFrZQ"));
        let v2 = json!({"u": "H", "name": "明文名", "email": "a@b.c"});
        assert_eq!(UserInfo::from_value(&v2).name, "明文名");
    }

    #[test]
    fn quota_numbers_and_strings() {
        assert_eq!(num_to_u64(Some(&json!(53687091200u64))), Some(53687091200));
        assert_eq!(num_to_u64(Some(&json!(1.6))), Some(2));
        assert_eq!(num_to_u64(Some(&json!("123"))), Some(123));
        assert_eq!(num_to_u64(Some(&json!(-3))), None);
        assert_eq!(num_to_u64(None), None);
    }

    #[test]
    fn snippet_truncates() {
        let s = "x".repeat(400);
        let out = snippet(&s);
        assert!(out.ends_with('…'));
        assert_eq!(snippet("abc"), "abc");
    }
}
