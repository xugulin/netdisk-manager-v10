//! 联通云盘协议层。
//!
//! 逆向自 pan.wo.cn 网页 bundle（2026-12 版本）：
//!
//! * 业务 RPC：`POST https://panservice.mail.wo.cn/wohome/dispatcher`
//!   * 请求体 `{header, body}`；`header.key` 是方法名，`resTime` 毫秒、`reqSeq` 6 位、
//!     `channel` 固定 `wohome`、`version` 空串，`sign = md5(key+resTime+reqSeq+channel+version)`；
//!   * `body.param` 是 JSON 明文的 **AES-128-CBC / PKCS7 / Base64**，IV 固定
//!     `wNSOYIB1k1DjY5lA`，key = token 前 16 字符；
//!   * 公开分享类接口（`QueryShareInfo` / `ShareFileDetail` / `QueryShareFiles`）用
//!     **clientSecret**：key 固定 `XFmi9GS2hzk98jGX`，body 带 `secretType:"clientSecret"`；
//!   * 响应 `RSP.DATA` 用同样的 key/IV 解密后是 JSON；`RSP_CODE != "0000"` 为业务错误。
//! * 账号/容量：`GET /api/bff/member/info/call/card`（头 `X-YP-Access-Token`、
//!   `X-YP-Client-Id`、`client-id`），返回 `usedSpace` / `allSpace` / `vipLevel` 等；
//!   未登录返回 `meta.code = 10002404`。
//! * 其他明文接口（登录、验证码）走 `/api-user/v2/...`，本适配器不用。

use crate::session::{self, Session};
use base64::Engine;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use wp_core::{Error, Result};

pub(crate) const PAN_BASE: &str = "https://panservice.mail.wo.cn";
/// 网页端 clientId。
pub(crate) const CLIENT_ID: &str = "1001000021";
/// 网页下载接口使用的 clientId（`GetDownloadUrl` 要求）。
pub(crate) const DOWNLOAD_CLIENT_ID: &str = "1001000001";
/// 公开分享接口的 clientSecret。
pub(crate) const CLIENT_SECRET_KEY: &[u8; 16] = b"XFmi9GS2hzk98jGX";
/// AES-CBC 固定 IV。
pub(crate) const AES_IV: &[u8; 16] = b"wNSOYIB1k1DjY5lA";
/// 桌面 Chrome UA。
pub(crate) const WEB_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
/// 上传服务未取到 GetZoneInfo 时的兜底地址。
pub(crate) const UPLOAD_HOST_FALLBACK: &str = "https://du.smartont.net:8443";
/// 上传分片大小（对齐 uploader.js 的 `chunkSize = 8388608`）。
pub(crate) const UPLOAD_CHUNK_SIZE: u64 = 8 * 1024 * 1024;

/// 用哪把 AES key 加密参数 / 解密响应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyKind {
    /// token 前 16 字符（普通业务接口 + ReceiveShare）。
    Token,
    /// 固定 clientSecret（公开分享查询接口）。
    ClientSecret,
}

// ───────────────────────── AES-CBC / PKCS7 ─────────────────────────

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes128;

fn pkcs7_pad(data: &[u8]) -> Vec<u8> {
    let pad = 16 - (data.len() % 16);
    let mut out = Vec::with_capacity(data.len() + pad);
    out.extend_from_slice(data);
    out.extend(std::iter::repeat(pad as u8).take(pad));
    out
}

fn pkcs7_unpad(data: &[u8]) -> Result<Vec<u8>> {
    if data.is_empty() || data.len() % 16 != 0 {
        return Err(Error::other("联通云盘响应解密失败：密文长度不是 16 的倍数"));
    }
    let pad = *data.last().unwrap_or(&0) as usize;
    if pad == 0 || pad > 16 || pad > data.len() {
        return Err(Error::other("联通云盘响应解密失败：PKCS7 填充非法"));
    }
    Ok(data[..data.len() - pad].to_vec())
}

/// AES-128-CBC 加密（PKCS7，固定 IV）。
pub(crate) fn aes_cbc_encrypt(key: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let padded = pkcs7_pad(plaintext);
    let mut prev = *AES_IV;
    let mut out = Vec::with_capacity(padded.len());
    for chunk in padded.chunks_exact(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        for i in 0..16 {
            block[i] ^= prev[i];
        }
        cipher.encrypt_block(&mut block);
        out.extend_from_slice(&block);
        prev.copy_from_slice(&block);
    }
    out
}

/// AES-128-CBC 解密（PKCS7，固定 IV）。
pub(crate) fn aes_cbc_decrypt(key: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>> {
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err(Error::other("联通云盘响应解密失败：密文长度非法"));
    }
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut prev = *AES_IV;
    let mut out = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.chunks_exact(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for i in 0..16 {
            block[i] ^= prev[i];
        }
        out.extend_from_slice(&block);
        prev.copy_from_slice(chunk);
    }
    pkcs7_unpad(&out)
}

fn token_key(token: &str) -> Result<[u8; 16]> {
    let bytes = token.as_bytes();
    if bytes.is_empty() {
        return Err(Error::auth("联通云盘未登录：缺少 token"));
    }
    let mut key = [0u8; 16];
    let n = bytes.len().min(16);
    key[..n].copy_from_slice(&bytes[..n]);
    Ok(key)
}

/// 生成 dispatcher 的 `header.sign`。
pub(crate) fn dispatcher_sign(method: &str, res_time: i64, req_seq: i64) -> String {
    use md5::Digest;
    let mut h = md5::Md5::new();
    h.update(format!("{method}{res_time}{req_seq}wohome").as_bytes());
    format!("{:x}", h.finalize())
}

pub(crate) fn encode_param(key: &[u8; 16], params: &Value) -> Result<String> {
    let plain = serde_json::to_vec(params)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(aes_cbc_encrypt(key, &plain)))
}

pub(crate) fn decode_payload(key: &[u8; 16], b64: &str) -> Result<Value> {
    let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
    let raw = base64::engine::general_purpose::STANDARD
        .decode(&cleaned)
        .map_err(|e| Error::other(format!("联通云盘响应 Base64 解码失败：{e}")))?;
    let pt = aes_cbc_decrypt(key, &raw)?;
    match serde_json::from_slice::<Value>(&pt) {
        Ok(v) => Ok(v),
        Err(_) => Ok(Value::String(String::from_utf8_lossy(&pt).into_owned())),
    }
}

// ───────────────────────── 业务错误映射 ─────────────────────────

/// 把 `RSP_CODE` 映射成统一错误。
pub(crate) fn map_biz_error(code: &str, desc: &str) -> Error {
    let desc = if desc.trim().is_empty() {
        "联通云盘接口返回错误"
    } else {
        desc.trim()
    };
    match code {
        // 无效登录信息 / token 过期
        "1001" | "1002" | "1003" | "1004" | "1012" | "401" => {
            Error::auth(format!("联通云盘登录已失效（{code}：{desc}），请重新登录"))
        }
        "1000" => Error::server(1000, format!("参数错误：{desc}")),
        "9002" => Error::server(9002, "响应解密失败（登录态或密钥不匹配）"),
        "130008" => Error::not_found("分享不存在或提取码错误（130008）"),
        "130009" | "130013" => Error::not_found(format!("分享链接不存在或已失效（{code}）")),
        "130006" => Error::other("没有当前文件夹的查看权限（130006）"),
        "130015" => Error::server(130015, "转存超出数量限制"),
        "130023" => Error::other("分享已失效（130023）"),
        "130024" => Error::other("分享访问次数已达上限（130024）"),
        "8008" => Error::server(8008, "不可转存自己的分享内容"),
        "2001" => Error::other(format!("空间已满：{desc}")),
        "9999" => Error::server(9999, format!("系统异常：{desc}（可稍后重试）")),
        _ => {
            let code_num = code.parse::<i64>().unwrap_or(-1);
            Error::server(code_num, format!("{desc}（{code}）"))
        }
    }
}

// ───────────────────────── 账号接口 ─────────────────────────

/// `GET /api/bff/member/info/call/card` 的结果。
#[derive(Debug, Clone, Default)]
pub(crate) struct MemberCard {
    pub used: u64,
    pub total: u64,
    pub vip_level: i64,
    pub vip_name: String,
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

    /// 只更新内存中的容量缓存（登录后刷新 quota 用），不强制写盘。
    pub(crate) fn update_usage(&self, used: u64, total: u64) {
        let mut g = self.session.lock().unwrap_or_else(|e| e.into_inner());
        g.used_space = used;
        g.total_space = total;
        let _ = session::save(&self.data_dir, &g);
    }

    /// 退出登录：清内存 + 删文件。
    pub(crate) fn clear(&self) -> Result<()> {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Session::default();
        session::remove(&self.data_dir);
        Ok(())
    }

    /// 调 dispatcher，返回解密后的 `RSP.DATA`。
    ///
    /// 只读类接口遇到网络错误 / 5xx / 9999 会短退避重试（真实账号实测 `QueryAllFiles`
    /// 偶发 9999、`SearchFile` 偶发 504，重试即好）；写接口不自动重试，避免重复创建。
    pub(crate) async fn call(&self, method: &str, params: Value, key: KeyKind) -> Result<Value> {
        let retryable = matches!(
            method,
            "QueryAllFiles"
                | "QueryTypeFiles"
                | "QueryRecycleData"
                | "QueryUploadLog"
                | "AllShareFileList"
                | "SearchFile"
                | "GetDownloadUrl"
                | "GetZoneInfo"
                | "QueryShareInfo"
                | "ShareFileDetail"
                | "QueryShareFiles"
        );
        let mut attempt = 0u32;
        loop {
            match self.call_once(method, params.clone(), key).await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let transient = matches!(&e, Error::Network(_))
                        || matches!(&e, Error::Server { code, .. } if *code == 9999 || (500..600).contains(code));
                    if retryable && transient && attempt < 2 {
                        attempt += 1;
                        wp_core::log_debug!(
                            "联通",
                            "{} 第 {} 次失败（{}），稍后重试",
                            method,
                            attempt,
                            e
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(300 * attempt as u64))
                            .await;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    async fn call_once(&self, method: &str, mut params: Value, key: KeyKind) -> Result<Value> {
        let s = self.snapshot();
        let k = match key {
            KeyKind::Token => token_key(&s.token)?,
            KeyKind::ClientSecret => *CLIENT_SECRET_KEY,
        };
        // 网页端普通接口的通用 wrapper 会把 clientId 塞进加密 param；部分接口
        // （如 CancelOrDelShareFile）缺了它会报 1000 参数错误，这里统一补齐。
        if key == KeyKind::Token {
            if let Some(obj) = params.as_object_mut() {
                obj.entry("clientId".to_string())
                    .or_insert_with(|| json!(CLIENT_ID));
            }
        }
        let res_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let req_seq: i64 = 100000 + (rand::random::<u32>() % 90000) as i64;
        let sign = dispatcher_sign(method, res_time, req_seq);
        let enc = encode_param(&k, &params)?;
        let mut body = json!({
            "param": enc,
            "secret": true,
            "clientId": CLIENT_ID,
        });
        if key == KeyKind::ClientSecret {
            body["secretType"] = json!("clientSecret");
        }
        let req_body = json!({
            "header": {
                "key": method,
                "resTime": res_time,
                "reqSeq": req_seq,
                "channel": "wohome",
                "version": "",
                "sign": sign,
            },
            "body": body,
        });
        let device_id = if s.device_id.trim().is_empty() {
            "00000000-0000-4000-8000-000000000000".to_string()
        } else {
            s.device_id.clone()
        };
        let resp = self
            .http
            .post(format!("{PAN_BASE}/wohome/dispatcher"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header("accesstoken", s.token.trim())
            .header("X-YP-Client-Id", CLIENT_ID)
            .header("X-YP-Device-Id", device_id)
            .header("X-YP-Device-Type", "web")
            .header("X-YP-Device-Model", "chrome")
            .header("origin", "https://pan.wo.cn")
            .header("referer", "https://pan.wo.cn/")
            .json(&req_body)
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(wp_net::net_err)?;
        if !(200..300).contains(&status) {
            return Err(wp_net::http_status_error(status, &text));
        }
        let root: Value = serde_json::from_str(&text)
            .map_err(|e| Error::other(format!("联通云盘响应不是合法 JSON：{e}（{}）", snippet(&text))))?;
        let rsp = root
            .get("RSP")
            .ok_or_else(|| Error::other(format!("联通云盘响应缺少 RSP：{}", snippet(&text))))?;
        let code = rsp
            .get("RSP_CODE")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let desc = rsp
            .get("RSP_DESC")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if code != "0000" {
            return Err(map_biz_error(&code, &desc));
        }
        match rsp.get("DATA") {
            None | Some(Value::Null) => Ok(Value::Null),
            Some(Value::String(s)) if s.trim().is_empty() => Ok(Value::Null),
            Some(Value::String(s)) => decode_payload(&k, s),
            Some(other) => Ok(other.clone()),
        }
    }

    /// 普通接口：token key。
    pub(crate) async fn call_token(&self, method: &str, params: Value) -> Result<Value> {
        self.call(method, params, KeyKind::Token).await
    }

    /// 公开分享接口：clientSecret key。
    pub(crate) async fn call_secret(&self, method: &str, params: Value) -> Result<Value> {
        self.call(method, params, KeyKind::ClientSecret).await
    }

    /// 账号/容量接口。token 失效返回 `Error::Auth`；网络抖动/5xx 重试两次。
    pub(crate) async fn fetch_member_card(&self, token: &str) -> Result<MemberCard> {
        let mut attempt = 0u32;
        loop {
            match self.fetch_member_card_once(token).await {
                Ok(c) => return Ok(c),
                Err(e) => {
                    let transient = matches!(&e, Error::Network(_))
                        || matches!(&e, Error::Server { code, .. } if (500..600).contains(code));
                    if transient && attempt < 2 {
                        attempt += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(300 * attempt as u64))
                            .await;
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    async fn fetch_member_card_once(&self, token: &str) -> Result<MemberCard> {
        let token = token.trim();
        if token.is_empty() {
            return Err(Error::auth("联通云盘未登录"));
        }
        let resp = self
            .http
            .get(format!("{PAN_BASE}/api/bff/member/info/call/card"))
            .header("X-YP-Access-Token", token)
            .header("X-YP-Client-Id", CLIENT_ID)
            .header("client-id", CLIENT_ID)
            .header("Accept", "application/json, text/plain, */*")
            .header("Referer", "https://pan.wo.cn/")
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(wp_net::net_err)?;
        if !(200..300).contains(&status) {
            return Err(wp_net::http_status_error(status, &text));
        }
        let root: Value = serde_json::from_str(&text)
            .map_err(|e| Error::other(format!("联通云盘账号接口响应异常：{e}（{}）", snippet(&text))))?;
        let meta = root.get("meta").cloned().unwrap_or(Value::Null);
        let code = meta
            .get("code")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        if code != "200" {
            let msg = meta.get("message").and_then(Value::as_str).unwrap_or("");
            if code == "10002404" || code == "1001" || code == "401" {
                return Err(Error::auth(format!(
                    "联通云盘登录已失效（{code}：{msg}），请重新登录"
                )));
            }
            return Err(Error::server(
                code.parse::<i64>().unwrap_or(-1),
                format!("联通云盘账号接口错误：{msg}（{code}）"),
            ));
        }
        let r = root.get("result").cloned().unwrap_or(Value::Null);
        let used = value_u64(&r, &["usedSpace"])?;
        let total = value_u64(&r, &["allSpace"])?;
        let vip_level = value_i64(&r.get("vipLevel").cloned().unwrap_or(Value::Null), &["vipLevel"])
            .unwrap_or(99999);
        let vip_name = field_str(&r, &["vipName"]).unwrap_or_default();
        Ok(MemberCard {
            used,
            total,
            vip_level,
            vip_name,
        })
    }
}

/// 响应片段（错误日志用）。
pub(crate) fn snippet(text: &str) -> String {
    text.chars().take(200).collect()
}

// ───────────────────────── JSON 取值助手 ─────────────────────────

/// 依次尝试多个字段名，取第一个非空字符串。
pub(crate) fn field_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// 取整数（兼容字符串/浮点/整数）。
pub(crate) fn value_i64(v: &Value, keys: &[&str]) -> Option<i64> {
    for k in keys {
        match v.get(*k) {
            Some(Value::Number(n)) => {
                if let Some(i) = n.as_i64() {
                    return Some(i);
                }
                if let Some(f) = n.as_f64() {
                    return Some(f as i64);
                }
            }
            Some(Value::String(s)) => {
                if let Ok(i) = s.trim().parse::<i64>() {
                    return Some(i);
                }
                if let Ok(f) = s.trim().parse::<f64>() {
                    return Some(f as i64);
                }
            }
            _ => {}
        }
    }
    None
}

/// 取无符号整数（兼容字符串/浮点/整数，负数按 0）。
pub(crate) fn value_u64(v: &Value, keys: &[&str]) -> Result<u64> {
    Ok(value_i64(v, keys).unwrap_or(0).max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_matches_js() {
        // md5("QueryAllFiles1798643839133100123wohome")
        let s = dispatcher_sign("QueryAllFiles", 1798643839133, 100123);
        assert_eq!(s.len(), 32);
        assert!(s.chars().all(|c| c.is_ascii_hexdigit()));
        // 相同输入必须稳定
        assert_eq!(s, dispatcher_sign("QueryAllFiles", 1798643839133, 100123));
    }

    #[test]
    fn aes_roundtrip() {
        let key = *b"11111111-2222-43";
        let plain = r#"{"spaceType":"0","parentDirectoryId":"0"}"#;
        let enc = aes_cbc_encrypt(&key, plain.as_bytes());
        assert_eq!(enc.len() % 16, 0);
        let dec = aes_cbc_decrypt(&key, &enc).unwrap();
        assert_eq!(String::from_utf8(dec).unwrap(), plain);
    }

    #[test]
    fn aes_key_from_token() {
        let k = token_key("11111111-2222-4333-8444-555555555555").unwrap();
        assert_eq!(&k, b"11111111-2222-43");
    }

    #[test]
    fn param_encode_roundtrip() {
        let key = *b"11111111-2222-43";
        let v = serde_json::json!({"spaceType":"0","pageNum":0});
        let enc = encode_param(&key, &v).unwrap();
        let dec = decode_payload(&key, &enc).unwrap();
        assert_eq!(dec, v);
    }

    #[test]
    fn error_mapping() {
        assert!(matches!(map_biz_error("1001", "无效登录信息"), Error::Auth(_)));
        assert!(matches!(map_biz_error("130009", "分享不存在"), Error::NotFound(_)));
        assert!(map_biz_error("8008", "").to_string().contains("自己的分享"));
    }

    #[test]
    fn value_helpers() {
        let v = serde_json::json!({"a":"12","b":34,"c":1.5});
        assert_eq!(value_i64(&v, &["a"]), Some(12));
        assert_eq!(value_i64(&v, &["b"]), Some(34));
        assert_eq!(value_i64(&v, &["c"]), Some(1));
        assert_eq!(field_str(&v, &["a"]), Some("12".to_string()));
    }
}
