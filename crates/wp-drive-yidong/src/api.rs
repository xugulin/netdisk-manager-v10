//! 中国移动云盘协议层（yun.139.com）。
//!
//! 逆向自网页端 bundle（2026-12 版本，`app.bb3a2ae2.js` + 懒加载 chunk）与真机抓包：
//!
//! * 鉴权：`Authorization` = Cookie `authorization` 原值（`Basic base64("pc:手机号:auth_token")`），
//!   不是 Bearer；`auth_token` 形如 `xxx|1|RCS|<过期毫秒>|<签名>`。登录态靠内置浏览器采集；
//! * 签名：所有业务接口都要 `mcloud-sign: time,key,sign`（北京时间 `YYYY-MM-DD HH:mm:ss`、
//!   16 位随机 key、32 位大写 hex）：`encodeURIComponent(JSON)` → **逐字符排序** →
//!   `md5(base64(sorted))` → `md5(A + md5(time:key))`；签名覆盖**实际发送的 body 文本**；
//! * 请求头：一整套 `x-yun-*` / `mcloud-*` / `X-Deviceinfo` / `CMS-DEVICE` / `caller` 等，
//!   缺了会 `04000005 认证失败`；上传加 `x-yun-op-type: 1`；share-kd 加
//!   `x-yun-userDomainId: enabled`；旧网关 `/orchestration/*` 加 `mcloud-userid-flag: 1`；
//! * 包络：`/hcy/*`、`/user/*` 为 `{success, code:"0000", message, data}`；share-kd 为
//!   `{resultCode:"0", desc, data, success, code:"0"}`（失败时 `success` 仍可能为 true，必须看
//!   `resultCode`）；旧网关为 `{success, code:"0", data:{result:{resultCode,...},...}}`；
//!   搜索服务 `SearchFile` 的 `rows` 在顶层；
//! * 微服务域名：personal `personal-kd-njs.yun.139.com/hcy`、user `user-njs.yun.139.com/user`、
//!   share `share-kd-njs.yun.139.com/yun-share`、旧网关
//!   `yun.139.com/orchestration/personalCloud-rebuild/outlink/v1.0`、
//!   search `search-njs.yun.139.com/search/SearchFile`。

use crate::session::{self, Session};
use base64::Engine;
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use wp_core::{Error, Result};

/// 个人云（文件/上传/回收站/任务）。
pub(crate) const PERSONAL_BASE: &str = "https://personal-kd-njs.yun.139.com/hcy";
/// 用户 / 容量。
pub(crate) const USER_BASE: &str = "https://user-njs.yun.139.com/user";
/// 分享（share-kd）。
pub(crate) const SHARE_BASE: &str = "https://share-kd-njs.yun.139.com/yun-share";
/// 旧网关（分享列表 / 取消分享）。
pub(crate) const OLD_BASE: &str =
    "https://yun.139.com/orchestration/personalCloud-rebuild/outlink/v1.0";
/// 搜索服务（关键词搜索）。
pub(crate) const SEARCH_URL: &str = "https://search-njs.yun.139.com/search/SearchFile";

/// 网页端 UA（与抓包的设备信息保持一致）。
pub(crate) const WEB_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";

const DEVICE_FP: &str = "1167966fbc8f5e3ea428b5b8cc15fb30";
const CHANNEL_WEB: &str = "10000034";
const CHANNEL_SHARE: &str = "10213406";

/// 文件 / 任务接口的客户端信息头（网页端 7.18.3）。
pub(crate) fn client_info() -> String {
    format!("||9|7.18.3|chrome|159.0.0.0|{DEVICE_FP}||linux unknow||zh-CN|||dW5kZWZpbmVk||")
}

/// 文件 / 任务接口的 `X-Deviceinfo`。
pub(crate) fn device_info() -> String {
    format!("||9|7.18.3|chrome|159.0.0.0|{DEVICE_FP}||linux unknow||zh-CN|||")
}

/// shareweb 端的 `x-yun-client-info`（channel 10213406）。
pub(crate) const SHARE_CLIENT_INFO: &str =
    "||9|7.13.3|chrome|159.0.0.0|||linux unknow||zh-CN|||dW5kZWZpbmVk||";
/// shareweb 端的 `X-Deviceinfo`。
pub(crate) const SHARE_DEVICE_INFO: &str =
    "||9|12.27.0|chrome|159.0.0.0|1||linux unknow|1248X771|zh-CN|||";

/// 签名随机 key 字符集（与网页端一致，故意去掉易混淆字符）。
pub(crate) const SIGN_CHARS: &str = "ABCDEFGHJKMNPQRSTWXYZabcdefhijkmnprstwxyz2345678";

// ───────────────────────── 签名 ─────────────────────────

/// 当前北京时间 `YYYY-MM-DD HH:mm:ss`（与运行机时区无关）。
pub(crate) fn now_bj() -> String {
    (chrono::Utc::now() + chrono::Duration::hours(8))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// 16 位随机 key。
pub(crate) fn random_key() -> String {
    use rand::Rng;
    let chars: Vec<char> = SIGN_CHARS.chars().collect();
    let mut rng = rand::thread_rng();
    (0..16)
        .map(|_| chars[rng.gen_range(0..chars.len())])
        .collect()
}

/// 精确复刻 JS `encodeURIComponent`：保留 `A-Za-z0-9-_.!~*'()`，其余按 UTF-8 字节 `%XX`（大写）。
pub(crate) fn js_encode_uri_component(s: &str) -> String {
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

fn md5_hex(data: &[u8]) -> String {
    use md5::Digest;
    let mut h = md5::Md5::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

/// 计算签名中间量 `(A, l, sign)`，便于单元测试对照公开向量。
pub(crate) fn sign_parts(body_text: &str, time: &str, key: &str) -> (String, String, String) {
    let enc = js_encode_uri_component(body_text);
    let mut chars: Vec<char> = enc.chars().collect();
    chars.sort_unstable();
    let sorted: String = chars.into_iter().collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(sorted.as_bytes());
    let a = md5_hex(b64.as_bytes());
    let l = md5_hex(format!("{time}:{key}").as_bytes());
    let sign = md5_hex(format!("{a}{l}").as_bytes()).to_ascii_uppercase();
    (a, l, sign)
}

/// 用指定 time/key 生成 `mcloud-sign` 头值（测试/复算用）。
pub(crate) fn mcloud_sign_at(body_text: &str, time: &str, key: &str) -> String {
    let (_, _, sign) = sign_parts(body_text, time, key);
    format!("{time},{key},{sign}")
}

/// 生成当前时刻的 `mcloud-sign` 头值。
pub(crate) fn mcloud_sign(body_text: &str) -> String {
    mcloud_sign_at(body_text, &now_bj(), &random_key())
}

// ───────────────────────── 请求选项 ─────────────────────────

/// 响应包络类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Envelope {
    /// `/hcy/*`、`/user/*`：`{success, code:"0000", message, data}`。
    Standard,
    /// share-kd：`{resultCode:"0", desc, data, success, code:"0"}`。
    Share,
    /// 旧网关：`{success, code:"0", data:{result:{resultCode,...},...}}`。
    Old,
    /// 搜索服务：`rows` 在顶层，`code:"0"` + `resultCode:0`。
    Search,
}

/// 单次请求的头/包络选项。
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReqOpts {
    /// 带 `mcloud-skey`（user / share / 旧网关）。
    pub skey: bool,
    /// 带 `x-yun-userDomainId: enabled`（share / 旧网关分享）。
    pub user_domain: bool,
    /// 带 `mcloud-userid-flag: 1`（旧网关 `/orchestration/*`）。
    pub userid_flag: bool,
    /// 带 `x-yun-op-type: 1`（上传 create / getUploadUrl / complete）。
    pub op_type: bool,
    /// 用 shareweb 端通道头（channel 10213406 / client 10702 / 7.13.3）。
    pub share_channel: bool,
    pub envelope: Envelope,
}

impl Default for ReqOpts {
    fn default() -> Self {
        Self {
            skey: false,
            user_domain: false,
            userid_flag: false,
            op_type: false,
            share_channel: false,
            envelope: Envelope::Standard,
        }
    }
}

impl ReqOpts {
    /// 文件 / 组织接口（`/hcy/*`、`/task/get`）。
    pub(crate) fn standard() -> Self {
        Self::default()
    }
    /// 用户 / 容量接口。
    pub(crate) fn user() -> Self {
        Self {
            skey: true,
            ..Self::default()
        }
    }
    /// share-kd 接口（getOutLink / getOutLinkInfoV6）。
    pub(crate) fn share() -> Self {
        Self {
            skey: true,
            user_domain: true,
            envelope: Envelope::Share,
            ..Self::default()
        }
    }
    /// 旧网关分享接口（getOutLinkList / delOutLink）。
    ///
    /// 实测（2026-12-31 真机）：旧网关分享列表**只加 `mcloud-skey`** 即可；
    /// 额外加 `mcloud-userid-flag: 1` 会 `101002005 请求参数不完整`，加
    /// `x-yun-userDomainId: enabled` 会 `1010010015 鉴权失效`——两者都不要带。
    pub(crate) fn old() -> Self {
        Self {
            skey: true,
            envelope: Envelope::Old,
            ..Self::default()
        }
    }
    /// 上传初始化 / 取上传地址 / 完成。
    pub(crate) fn upload() -> Self {
        Self {
            op_type: true,
            ..Self::default()
        }
    }
    /// 分享转存（shareweb 端通道）。
    pub(crate) fn share_transfer() -> Self {
        Self {
            skey: true,
            user_domain: true,
            share_channel: true,
            envelope: Envelope::Share,
            ..Self::default()
        }
    }
    /// 关键词搜索。
    pub(crate) fn search() -> Self {
        Self {
            envelope: Envelope::Search,
            ..Self::default()
        }
    }
}

// ───────────────────────── 错误码 ─────────────────────────

/// 业务码 → 统一错误。
pub(crate) fn map_biz_error(code: &str, msg: &str) -> Error {
    let m = msg.trim();
    match code {
        "04000005" | "1010010015" | "200000401" => Error::auth(format!(
            "移动云盘鉴权失败（{code}）：{m}（登录态可能已过期，请重新登录或重新导入 Cookie）"
        )),
        "04000010" | "200000409" | "200000727" => {
            Error::not_found(format!("移动云盘资源不存在（{code}）：{m}"))
        }
        "04000002" => Error::other(format!("移动云盘请求参数不合法（{code}）：{m}")),
        "04010301" => Error::other(format!(
            "移动云盘上传哈希校验未通过（{code}）：{m}"
        )),
        "200000767" | "200000768" | "9470" => {
            Error::other(format!("移动云盘分享名称含敏感词（{code}）：{m}"))
        }
        "200000400" => Error::other(format!("移动云盘参数错误/参数不全（{code}）：{m}")),
        "" => Error::other(format!("移动云盘接口错误（未知错误码）：{m}")),
        other => Error::other(format!("移动云盘接口错误（{other}）：{m}")),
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

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 校验响应包络并返回数据部分。
pub(crate) fn check_envelope(root: &Value, env: Envelope) -> Result<Value> {
    match env {
        Envelope::Standard => {
            let success = root.get("success").and_then(Value::as_bool).unwrap_or(false);
            let code = vstr(root.get("code"));
            let msg = vstr(root.get("message"));
            if success && code == "0000" {
                Ok(root.get("data").cloned().unwrap_or(Value::Null))
            } else {
                Err(map_biz_error(&code, &msg))
            }
        }
        Envelope::Share => {
            let rc = vstr(root.get("resultCode"));
            let code = vstr(root.get("code"));
            let desc = vstr(root.get("desc"));
            let msg = if desc.is_empty() {
                vstr(root.get("message"))
            } else {
                desc
            };
            let ok = if !rc.is_empty() {
                rc == "0" || rc == "0000"
            } else {
                root.get("success").and_then(Value::as_bool).unwrap_or(false)
                    && (code == "0" || code == "0000")
            };
            if ok {
                Ok(root.get("data").cloned().unwrap_or(Value::Null))
            } else {
                let c = if !rc.is_empty() && rc != "0" {
                    rc
                } else {
                    code
                };
                Err(map_biz_error(&c, &msg))
            }
        }
        Envelope::Old => {
            let success = root.get("success").and_then(Value::as_bool).unwrap_or(false);
            let code = vstr(root.get("code"));
            let msg = vstr(root.get("message"));
            if !success || (code != "0" && code != "0000") {
                return Err(map_biz_error(&code, &msg));
            }
            let data = root.get("data").cloned().unwrap_or(Value::Null);
            let rc = vstr(data.pointer("/result/resultCode"));
            if !rc.is_empty() && rc != "0" && rc != "0000" {
                let rd = vstr(data.pointer("/result/resultDesc"));
                return Err(map_biz_error(
                    &rc,
                    if rd.is_empty() { &msg } else { &rd },
                ));
            }
            Ok(data)
        }
        Envelope::Search => {
            let success = root.get("success").and_then(Value::as_bool).unwrap_or(false);
            let code = vstr(root.get("code"));
            let rc = vstr(root.get("resultCode"));
            let msg = vstr(root.get("message"));
            if success && (code == "0" || code == "0000") && (rc.is_empty() || rc == "0") {
                Ok(root.clone())
            } else {
                let c = if code.is_empty() || code == "0" {
                    rc
                } else {
                    code
                };
                Err(map_biz_error(&c, &msg))
            }
        }
    }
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

    /// 退出登录：清内存 + 删文件。
    pub(crate) fn clear(&self) -> Result<()> {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Session::default();
        session::remove(&self.data_dir);
        Ok(())
    }

    /// 发送 POST（JSON body），返回完整响应根对象（不校验包络）。
    pub(crate) async fn post_raw(
        &self,
        url: &str,
        body: &Value,
        opts: ReqOpts,
    ) -> Result<Value> {
        let body_text = serde_json::to_string(body)?;
        let root = self
            .post_text_raw(url, &body_text, opts, Some(unix_now()))
            .await?;
        Ok(root)
    }

    /// 发送 POST（已序列化的 body 文本；签名覆盖同一文本）。
    async fn post_text_raw(
        &self,
        url: &str,
        body_text: &str,
        opts: ReqOpts,
        _now: Option<i64>,
    ) -> Result<Value> {
        let s = self.snapshot();
        let sign = mcloud_sign(body_text);
        let (channel, client, version, cinfo, dinfo) = if opts.share_channel {
            (
                CHANNEL_SHARE,
                "10702",
                "7.13.3",
                SHARE_CLIENT_INFO.to_string(),
                SHARE_DEVICE_INFO.to_string(),
            )
        } else {
            (CHANNEL_WEB, "10701", "7.18.3", client_info(), device_info())
        };
        let mut req = self
            .http
            .post(url)
            .header("Accept", "application/json, text/plain, */*")
            .header("Content-Type", "application/json;charset=UTF-8")
            .header("x-yun-channel-source", channel)
            .header("x-yun-client-info", cinfo)
            .header("mcloud-version", version)
            .header("mcloud-client", client)
            .header("x-inner-ntwk", "2")
            .header("mcloud-channel", "1000101")
            .header("x-yun-module-type", "100")
            .header("x-yun-api-version", "v1")
            .header("CMS-DEVICE", "default")
            .header("x-yun-svc-type", "1")
            .header("x-huawei-channelSrc", channel)
            .header("x-m4c-src", "10002")
            .header("x-m4c-caller", "PC")
            .header("Referer", "https://yun.139.com/")
            .header("Origin", "https://yun.139.com")
            .header("X-Deviceinfo", dinfo)
            .header("mcloud-route", "001")
            .header("caller", "web")
            .header("INNER-HCY-ROUTER-HTTPS", "1")
            .header("mcloud-sign", sign)
            .header("x-yun-app-channel", channel)
            .header("x-SvcType", "1")
            .header("User-Agent", WEB_UA);
        if !s.authorization.is_empty() {
            req = req.header("Authorization", &s.authorization);
        }
        if opts.skey && !s.skey.is_empty() {
            req = req.header("mcloud-skey", &s.skey);
        }
        if opts.user_domain {
            req = req.header("x-yun-userDomainId", "enabled");
        }
        if opts.userid_flag {
            req = req.header("mcloud-userid-flag", "1");
        }
        if opts.op_type {
            req = req.header("x-yun-op-type", "1");
        }
        let resp = req
            .body(body_text.to_string())
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(wp_net::net_err)?;
        match serde_json::from_str::<Value>(&text) {
            Ok(v) => Ok(v),
            Err(e) => {
                if (200..300).contains(&status) {
                    Err(Error::other(format!(
                        "移动云盘响应不是合法 JSON（HTTP {status}）：{e}（{}）",
                        snippet(&text)
                    )))
                } else {
                    Err(wp_net::http_status_error(status, &text))
                }
            }
        }
    }

    /// 发送 POST 并校验包络，返回 `data`（搜索接口返回根对象）。
    pub(crate) async fn post(&self, url: &str, body: &Value, opts: ReqOpts) -> Result<Value> {
        let root = self.post_raw(url, body, opts).await?;
        check_envelope(&root, opts.envelope)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 公开算法向量（由 LinkSwift 的 `getSign` 公开实现推导，Node/Python 双实现复算；
    /// 仅证明实现一致，不代替服务端验收）。
    #[test]
    fn sign_vectors_match_public_algorithm() {
        let cases = [
            (
                r#"{"fileId":"test123"}"#,
                "2026-12-31 00:00:00",
                "AbCdEfGh12345678",
                "6681669d80c6570eb2172e72d9b711f3",
                "87fb731d3c879653baf1b99aacd38c6a",
                "D189D9A31AA1E0F15DE6202F71E9A9E3",
            ),
            (
                r#"{"fileId":"0123456789abcdef0123456789abcdef"}"#,
                "2026-01-01 08:00:00",
                "zzzzzzzzzzzzzzzz",
                "7911e7c09ee2bcf5fd247dd7cd5350c2",
                "7fb5c012d69185c35d6e4668cb56cf28",
                "9384B1FF977BE596DEA1F30E8B8799F8",
            ),
            (
                r#"{"fileId":"a-b_c.d"}"#,
                "2026-12-31 23:59:59",
                "ABCDEFGH12345678",
                "6b187f0891e2d1f5a76b9ce04b0974dd",
                "378152246d4c6fab646ced87c874a38a",
                "77D6345F0F4ECECA6FF145B4CA77DEE7",
            ),
        ];
        for (body, time, key, a, l, sign) in cases {
            let (ga, gl, gs) = sign_parts(body, time, key);
            assert_eq!(ga, a, "A mismatch for body={body}");
            assert_eq!(gl, l, "l mismatch for body={body}");
            assert_eq!(gs, sign, "sign mismatch for body={body}");
            assert_eq!(mcloud_sign_at(body, time, key), format!("{time},{key},{sign}"));
        }
    }

    #[test]
    fn vector1_sorted_encoded_string() {
        let enc = js_encode_uri_component(r#"{"fileId":"test123"}"#);
        let mut chars: Vec<char> = enc.chars().collect();
        chars.sort_unstable();
        let sorted: String = chars.into_iter().collect();
        assert_eq!(sorted, "%%%%%%%12222222223377ABDIdeefilstt");
    }

    #[test]
    fn js_encode_matches_spec() {
        assert_eq!(js_encode_uri_component("a-b_c.d~e!*'()"), "a-b_c.d~e!*'()");
        assert_eq!(js_encode_uri_component("a b"), "a%20b");
        assert_eq!(js_encode_uri_component("中"), "%E4%B8%AD");
        assert_eq!(js_encode_uri_component("{\"a\":1}"), "%7B%22a%22%3A1%7D");
        assert_eq!(js_encode_uri_component("/:"), "%2F%3A");
    }

    #[test]
    fn sign_is_deterministic_and_well_formed() {
        let s = mcloud_sign(r#"{"fileId":"x"}"#);
        let parts: Vec<&str> = s.split(',').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].len(), 19);
        assert_eq!(parts[1].len(), 16);
        assert!(parts[1].chars().all(|c| SIGN_CHARS.contains(c)));
        assert_eq!(parts[2].len(), 32);
        assert!(parts[2].chars().all(|c| c.is_ascii_hexdigit()));
        assert!(parts[2].chars().all(|c| !c.is_ascii_lowercase()));
        // 同一时刻 + 同一 key 时结果可复现；当前时刻签名每次随机 key，不比较相等。
        assert_eq!(
            mcloud_sign_at(r#"{"fileId":"x"}"#, "2026-12-31 00:00:00", "AbCdEfGh12345678"),
            "2026-12-31 00:00:00,AbCdEfGh12345678,"
                .to_string()
                + &sign_parts(
                    r#"{"fileId":"x"}"#,
                    "2026-12-31 00:00:00",
                    "AbCdEfGh12345678"
                )
                .2
        );
    }

    #[test]
    fn random_key_charset() {
        for _ in 0..50 {
            let k = random_key();
            assert_eq!(k.len(), 16);
            assert!(k.chars().all(|c| SIGN_CHARS.contains(c)));
        }
    }

    #[test]
    fn now_bj_format() {
        let t = now_bj();
        assert_eq!(t.len(), 19);
        assert_eq!(&t[4..5], "-");
        assert_eq!(&t[13..14], ":");
        assert!(chrono::NaiveDateTime::parse_from_str(&t, "%Y-%m-%d %H:%M:%S").is_ok());
    }

    #[test]
    fn error_codes_mapped() {
        assert!(map_biz_error("04000005", "认证失败").is_auth());
        assert!(map_biz_error("200000401", "IP鉴权失败").is_auth());
        assert!(map_biz_error("04000010", "资源不存在").kind() == wp_core::ErrorKind::NotFound);
        assert!(map_biz_error("04000002", "参数不合法").kind() == wp_core::ErrorKind::Other);
        assert!(map_biz_error("777", "x").to_string().contains("777"));
    }

    #[test]
    fn envelope_checks() {
        let ok = serde_json::json!({"success":true,"code":"0000","message":"请求成功","data":{"a":1}});
        assert_eq!(check_envelope(&ok, Envelope::Standard).unwrap()["a"], 1);
        let fail = serde_json::json!({"success":false,"code":"04000005","message":"认证失败","data":null});
        assert!(check_envelope(&fail, Envelope::Standard).is_err());

        let share_ok = serde_json::json!({"resultCode":"0","desc":"","data":{"x":2},"success":true,"code":"0"});
        assert_eq!(check_envelope(&share_ok, Envelope::Share).unwrap()["x"], 2);
        // share-kd 失败时 success 仍可能为 true，必须看 resultCode
        let share_fail = serde_json::json!({"resultCode":"200000727","desc":"外链不存在","data":null,"success":true,"code":"0"});
        assert!(check_envelope(&share_fail, Envelope::Share).is_err());

        let old_ok = serde_json::json!({"success":true,"code":"0","message":"OK","data":{"result":{"resultCode":"0"},"outLinks":[]}});
        assert!(check_envelope(&old_ok, Envelope::Old).is_ok());
        let old_fail = serde_json::json!({"success":true,"code":"1010010015","message":"鉴权失败","data":null});
        assert!(check_envelope(&old_fail, Envelope::Old).is_err());

        let search_ok = serde_json::json!({"resultCode":0,"count":1,"total":1,"rows":[],"success":true,"code":"0"});
        assert_eq!(check_envelope(&search_ok, Envelope::Search).unwrap()["total"], 1);
    }
}
