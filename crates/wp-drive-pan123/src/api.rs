//! 123云盘协议层（yun.123pan.cn）。
//!
//! 逆向自网页端 bundle（`app.e99972cd…js` + `vendors-initial` 里的上传 SDK + 分享/回收站
//! 懒加载 chunk，2026-12 版本）与内置浏览器真机抓包（2026-12-30）：
//!
//! * 鉴权：`Authorization: Bearer <authorToken>`（登录页登录后写入 **localStorage**
//!   `authorToken` / `LoginUuid`，不是 Cookie；旧版 `sso-token` Cookie 亦可）。由内置浏览器
//!   登录后采集；手动可粘贴 `authorToken` / `LoginUuid` / Cookie 文本；
//! * 接口基址：`https://api.123278.com/b/api/`（回退 `api.123panapi.com` / `api.123panapi.cn`），
//!   另有旧网关 `https://api.123pan.cn/api/`（LinkSwift 用的下载接口，未采用）；
//! * **dykey 动态参数**：网页端每个 `/b/api/*` 请求都会追加一个「参数名=时间戳-随机-签名」：
//!   - 参数名 = `crc32(北京时间 YYYYMMDDHHmm 的数字串经 26 字母表映射后的字符串)`（十进制）；
//!   - 值 = `{北京时间秒}-{0..1e7 随机}-{crc32("{秒}|{随机}|/b/api/{路径与查询}|web|3|{参数名}")}`；
//!   签名里的「路径与查询」= 请求路径 + 业务查询串（不含 dykey 本身）。
//!   该算法已用真机抓包向量逐字节校验（见本文件单测）。
//! * 包络：`{code, message, data}`；`code == 0`（或 200）为成功；`-3` + `dykey illegality 1001`
//!   时网页端会重取服务器时间并重试，这里同样重试一次；
//! * 文件接口：`file/list/new`（GET，含搜索 `SearchData` 与回收站 `trashed=true`）、
//!   `file/upload_request`（建目录 / 上传初始化 / 秒传）、`file/s3_*` 与
//!   `file/upload_complete/v2`（S3 分片）、`v2/file/download_info`、`file/rename`、
//!   `file/mod_pid`（移动）、`restful/goapi/v1/file/copy/async`（复制）、`file/trash`
//!   （删除进回收站 / 恢复）、`file/delete`（彻底删除）、`file/trash_delete_all`（清空）；
//! * 分享：`share/create`、`share/list`、`share/delete`；
//! * 分类：`restful/goapi/v1/file/category/list-by-type`；账号：`user/info`。

use crate::session::{self, Session};
use rand::Rng;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use wp_core::{Error, Result};

/// 主接口基址（网页端 `/b/api/`）。
pub(crate) const API_BASE: &str = "https://api.123278.com/b/api/";
/// 回退基址（网页端同构，仅域名不同）。
pub(crate) const API_BASES: [&str; 2] = [
    "https://api.123panapi.com/b/api/",
    "https://api.123panapi.cn/b/api/",
];
/// 网页端来源（Referer / Origin）。
pub(crate) const WEB_ORIGIN: &str = "https://yun.123pan.cn";
/// 网页端 UA（Linux Chromium 159）。
pub(crate) const WEB_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
/// 网页端 `App-Version` 头。
pub(crate) const APP_VERSION: &str = "3";
/// 网页端 `platform` 头。
pub(crate) const PLATFORM: &str = "web";
/// 日志标签。
pub(crate) const LOG_TAG: &str = "123云盘";

// ───────────────────────── CRC32 与 dykey ─────────────────────────

/// 标准 CRC32（IEEE 802.3，多项式 `0xEDB88320`），与网页端 JS 实现逐位一致。
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

/// 网页端 dykey 的时间数字部分：北京时间 `YYYYMMDDHHmm`（与运行机时区无关）。
pub(crate) fn dykey_time_digits(now_secs: i64) -> String {
    let dt = chrono::DateTime::from_timestamp(now_secs + 8 * 3600, 0)
        .unwrap_or_else(|| chrono::DateTime::from_timestamp(0, 0).expect("epoch"));
    format!(
        "{:04}{:02}{:02}{:02}{:02}",
        chrono::Datelike::year(&dt),
        chrono::Datelike::month(&dt),
        chrono::Datelike::day(&dt),
        chrono::Timelike::hour(&dt),
        chrono::Timelike::minute(&dt)
    )
}

/// dykey 参数名 = CRC32(数字串按 26 字母表映射后的字符串)（十进制字符串）。
///
/// 字母表与网页端一致：`a d e f g h l m y i j n o p k q r s t u b c v w s z`
/// （注意第 17 位与第 24 位都是 `s`，照抄网页端）。
pub(crate) const DYKET_ALPHA: [u8; 26] = *b"adefghlmyijnopkqrstubcvwsz";

pub(crate) fn dykey_name(now_secs: i64) -> u32 {
    let digits = dykey_time_digits(now_secs);
    let mapped: String = digits
        .bytes()
        .map(|b| DYKET_ALPHA[(b - b'0') as usize] as char)
        .collect();
    crc32(mapped.as_bytes())
}

/// 生成 dykey `(参数名, 参数值)`。
///
/// * `path`：从源站开始的路径（含业务查询串、不含 dykey 本身），如
///   `/b/api/file/list/new?driveId=0&...`；
/// * `now_secs`：UTC 秒（网页端用「北京时区客户端的本地时钟」折算，这里恒定用 UTC 秒，
///   日期分量取北京时间）；
/// * `rnd`：`0..10_000_000` 的随机整数。
pub(crate) fn dykey(path: &str, now_secs: i64, rnd: u32) -> (String, String) {
    let name = dykey_name(now_secs);
    let sig = crc32(
        format!("{now_secs}|{rnd}|{path}|{PLATFORM}|{APP_VERSION}|{name}").as_bytes(),
    );
    (name.to_string(), format!("{now_secs}-{rnd}-{sig}"))
}

pub(crate) fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ───────────────────────── 错误映射 ─────────────────────────

/// 业务错误码 → 统一错误类型。
pub(crate) fn map_biz_error(code: i64, msg: &str) -> Error {
    let m = if msg.trim().is_empty() {
        "请求失败".to_string()
    } else {
        msg.trim().to_string()
    };
    match code {
        // 未登录 / 登录失效 / 需要实名认证
        401 | 5112 | 7013 | 11076 => Error::auth(format!("123云盘：{m}（code {code}）")),
        // 下载/流量/容量等配额类
        5113 | 11020 | 11021 => Error::other(format!("123云盘：{m}（code {code}，流量/会员配额受限）")),
        5007 => Error::not_found(format!("123云盘：{m}（code {code}）")),
        429 | 5002 | 7301 => Error::other(format!("123云盘：{m}（code {code}，操作频繁，请稍后重试）")),
        _ => Error::other(format!("123云盘：{m}（code {code}）")),
    }
}

/// 校验包络并取出 `data`。`code == 0 || 200` 视为成功。
pub(crate) fn check_envelope(root: &Value) -> Result<Value> {
    let code = root.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code == 0 || code == 200 {
        return Ok(root.get("data").cloned().unwrap_or(Value::Null));
    }
    let msg = root
        .get("message")
        .or_else(|| root.get("msg"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Err(map_biz_error(code, msg))
}

/// 取字符串字段（数字自动转字符串；空串/缺失 → `""`）。
pub(crate) fn vstr(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// 截断用于错误提示的响应片段。
pub(crate) fn snippet(text: &str) -> String {
    let t: String = text.chars().take(200).collect();
    t.replace(['\n', '\r'], " ")
}

// ───────────────────────── API 客户端 ─────────────────────────

/// 123云盘 API 客户端（持会话与 HTTP 连接）。
pub(crate) struct Api {
    pub(crate) data_dir: PathBuf,
    pub(crate) http: reqwest::Client,
    session: Mutex<Session>,
    /// 当前使用的基址下标（0 = 主基址；失败时顺延回退）。
    base_idx: Mutex<usize>,
}

impl Api {
    pub(crate) fn new(data_dir: PathBuf, http: reqwest::Client) -> Self {
        let session = session::load(&data_dir);
        Self {
            data_dir,
            http,
            session: Mutex::new(session),
            base_idx: Mutex::new(0),
        }
    }

    pub(crate) fn snapshot(&self) -> Session {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 替换会话并落盘（登录成功后调用）。
    pub(crate) fn replace_session(&self, s: Session) -> Result<()> {
        session::save(&self.data_dir, &s)?;
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = s;
        Ok(())
    }

    /// 更新会话里的容量缓存并落盘。
    pub(crate) fn update_usage(&self, used: u64, total: u64) -> Result<()> {
        let mut s = self.session.lock().unwrap_or_else(|e| e.into_inner());
        s.used_space = used;
        s.total_space = total;
        let snap = s.clone();
        drop(s);
        session::save(&self.data_dir, &snap)
    }

    /// 清空本地会话（退出登录，不动云端）。
    pub(crate) fn clear(&self) -> Result<()> {
        session::remove(&self.data_dir);
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Session::default();
        Ok(())
    }

    fn base(&self) -> String {
        let idx = *self.base_idx.lock().unwrap_or_else(|e| e.into_inner());
        if idx == 0 {
            API_BASE.to_string()
        } else {
            API_BASES
                .get(idx - 1)
                .copied()
                .unwrap_or(API_BASE)
                .to_string()
        }
    }

    fn auth_headers(&self, s: &Session, with_ct: bool) -> Vec<(&'static str, String)> {
        let mut v = vec![
            ("Authorization", format!("Bearer {}", s.author_token)),
            ("LoginUuid", s.login_uuid.clone()),
            ("App-Version", APP_VERSION.to_string()),
            ("platform", PLATFORM.to_string()),
            ("Accept", "application/json, text/plain, */*".to_string()),
            ("User-Agent", WEB_UA.to_string()),
            ("Referer", format!("{WEB_ORIGIN}/")),
        ];
        if with_ct {
            v.push(("Content-Type", "application/json;charset=UTF-8".to_string()));
        }
        v
    }

    /// 发请求：`path_query` 是相对 `/b/api/` 的「路径[?查询]」，`body` 为 `Some` 时 POST。
    async fn send_once(
        &self,
        method: reqwest::Method,
        path_query: &str,
        body: Option<&Value>,
        extra_headers: &[(&str, &str)],
    ) -> Result<Value> {
        let s = self.snapshot();
        if s.author_token.trim().is_empty() {
            return Err(Error::auth("123云盘未登录：请先内置浏览器登录或粘贴 authorToken"));
        }
        let base = self.base();
        let sign_path = format!("/b/api/{path_query}");
        let rnd = rand::thread_rng().gen_range(0..10_000_000u32);
        let (name, val) = dykey(&sign_path, now_unix(), rnd);
        let sep = if path_query.contains('?') { '&' } else { '?' };
        let url = format!("{base}{path_query}{sep}{name}={val}");
        let mut req = self.http.request(method.clone(), &url);
        for (k, v) in self.auth_headers(&s, body.is_some()) {
            req = req.header(k, v);
        }
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| Error::network(format!("123云盘请求失败（{url}）：{e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| Error::network(format!("123云盘读取响应失败：{e}")))?;
        if status.as_u16() == 401 {
            return Err(Error::auth("123云盘登录已失效（HTTP 401），请重新登录"));
        }
        let root: Value = serde_json::from_str(&text).map_err(|_| {
            Error::other(format!(
                "123云盘返回非 JSON（HTTP {status}）：{}",
                snippet(&text)
            ))
        })?;
        // 未登录类的 HTTP 200 包络（code 5112 等）交给 check_envelope 映射。
        if let Some(code) = root.get("code").and_then(Value::as_i64) {
            if code == -3 {
                let msg = root
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if msg.contains("dykey illegality") {
                    return Err(Error::other(format!("__dykey_retry__:{msg}")));
                }
            }
        }
        check_envelope(&root)
    }

    /// 统一请求入口：dykey 非法时重试一次；域名失败时自动切换回退基址。
    async fn request(
        &self,
        method: reqwest::Method,
        path_query: &str,
        body: Option<&Value>,
        extra_headers: &[(&str, &str)],
    ) -> Result<Value> {
        for attempt in 0..2 {
            let r = self
                .send_once(method.clone(), path_query, body, extra_headers)
                .await;
            match r {
                Ok(v) => return Ok(v),
                Err(Error::Other(m)) if m.starts_with("__dykey_retry__:") => {
                    if attempt == 0 {
                        wp_core::log_debug!(LOG_TAG, "dykey 被拒，重试一次：{m}");
                        continue;
                    }
                    return Err(Error::other("123云盘：请求签名校验失败（dykey），请稍后重试"));
                }
                Err(Error::Network(_)) if attempt == 0 => {
                    // 主基址网络不可达 → 切到下一个回退基址重试。
                    let mut idx = self.base_idx.lock().unwrap_or_else(|e| e.into_inner());
                    let next = *idx + 1;
                    if next <= API_BASES.len() {
                        *idx = next;
                        drop(idx);
                        wp_core::log_debug!(LOG_TAG, "主接口不可达，切换回退基址 #{}", next);
                        continue;
                    }
                    return r;
                }
                Err(e) => return Err(e),
            }
        }
        Err(Error::other("123云盘：请求失败"))
    }

    pub(crate) async fn get(&self, path_query: &str) -> Result<Value> {
        self.request(reqwest::Method::GET, path_query, None, &[])
            .await
    }

    pub(crate) async fn get_with_headers(
        &self,
        path_query: &str,
        headers: &[(&str, &str)],
    ) -> Result<Value> {
        self.request(reqwest::Method::GET, path_query, None, headers)
            .await
    }

    pub(crate) async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        self.request(reqwest::Method::POST, path, Some(body), &[])
            .await
    }

    pub(crate) async fn post_with_headers(
        &self,
        path: &str,
        body: &Value,
        headers: &[(&str, &str)],
    ) -> Result<Value> {
        self.request(reqwest::Method::POST, path, Some(body), headers)
            .await
    }
}

// ───────────────────────── 单测 ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_known_vectors() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"hello"), 0x3610_A686);
    }

    #[test]
    fn dykey_time_digits_beijing() {
        // 1798649736 = 2026-12-30 16:55:36 UTC = 2026-12-31 00:55:36 北京时间
        assert_eq!(dykey_time_digits(1798649736), "202612310055");
        assert_eq!(dykey_time_digits(1798650025), "202612310100");
        // 跨日边界：北京时间 2027-01-01 00:00:00 = 2026-12-31 16:00:00 UTC
        assert_eq!(dykey_time_digits(1798732800), "202701010000");
    }

    #[test]
    fn dykey_name_matches_capture() {
        // 真机抓包：user/info 的参数名 3423985782，时间 1798649736
        assert_eq!(dykey_name(1798649736), 3_423_985_782);
        // 真机抓包：回收站 list 的参数名 1656758640，时间 1798650025
        assert_eq!(dykey_name(1798650025), 1_656_758_640);
    }

    #[test]
    fn dykey_value_matches_capture_user_info() {
        let (n, v) = dykey("/b/api/user/info", 1798649736, 1_746_641);
        assert_eq!(n, "3423985782");
        assert_eq!(v, "1798649736-1746641-2762914398");
    }

    #[test]
    fn dykey_value_matches_capture_list_with_query() {
        let (n, v) = dykey("/b/api/file/list/new", 1798649736, 8_684_386);
        assert_eq!(n, "3423985782");
        assert_eq!(v, "1798649736-8684386-3084654709");
        let (n, v) = dykey("/b/api/file/list/new", 1798650025, 5_653_452);
        assert_eq!(n, "1656758640");
        assert_eq!(v, "1798650025-5653452-3617106148");
    }

    #[test]
    fn dykey_value_differs_with_path_and_rand() {
        let a = dykey("/b/api/user/info", 1798649736, 1);
        let b = dykey("/b/api/user/info", 1798649736, 2);
        let c = dykey("/b/api/file/list/new", 1798649736, 1);
        assert_ne!(a.1, b.1);
        assert_ne!(a.1, c.1);
        assert!(a.1.starts_with("1798649736-1-"));
        assert!(a.0.chars().all(|ch| ch.is_ascii_digit()));
    }

    #[test]
    fn envelope_ok_and_errors() {
        let ok = check_envelope(&json!({"code": 0, "message": "ok", "data": {"a": 1}})).unwrap();
        assert_eq!(ok["a"], 1);
        let ok200 = check_envelope(&json!({"code": 200, "data": [1]})).unwrap();
        assert_eq!(ok200[0], 1);
        let e = check_envelope(&json!({"code": 5112, "message": "请先登录"})).unwrap_err();
        assert!(e.is_auth());
        let e = check_envelope(&json!({"code": 5113, "message": "本月免费流量不足"})).unwrap_err();
        assert!(!e.is_auth());
        assert!(e.to_string().contains("5113"));
        let e = check_envelope(&json!({"code": 5007, "message": "无结果"})).unwrap_err();
        assert!(matches!(e, Error::NotFound(_)));
        let e = check_envelope(&json!({"code": 12345, "message": ""})).unwrap_err();
        assert!(e.to_string().contains("12345"));
    }

    #[test]
    fn auth_error_codes() {
        for c in [401, 5112, 7013, 11076] {
            assert!(map_biz_error(c, "x").is_auth(), "code {c} 应映射为 Auth");
        }
        assert!(!map_biz_error(0, "x").to_string().is_empty());
        assert!(map_biz_error(429, "x").to_string().contains("频繁"));
    }

    #[test]
    fn vstr_handles_types() {
        assert_eq!(vstr(Some(&json!("abc"))), "abc");
        assert_eq!(vstr(Some(&json!(123))), "123");
        assert_eq!(vstr(Some(&json!(true))), "true");
        assert_eq!(vstr(None), "");
        assert_eq!(vstr(Some(&json!(null))), "");
    }

    #[test]
    fn snippet_truncates_and_flattens() {
        let s = "a".repeat(300);
        assert_eq!(snippet(&s).chars().count(), 200);
        assert_eq!(snippet("a\nb"), "a b");
    }

    #[test]
    fn old_api_base_unused_and_referer_format() {
        // 保证常量与网页端一致（Referer 用于服务端校验来源）。
        assert_eq!(WEB_ORIGIN, "https://yun.123pan.cn");
        assert!(API_BASE.ends_with("/b/api/"));
        assert_eq!(APP_VERSION, "3");
        assert_eq!(PLATFORM, "web");
        assert_eq!(DYKET_ALPHA.len(), 26);
    }
}
