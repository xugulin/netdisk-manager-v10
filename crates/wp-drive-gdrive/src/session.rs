//! 谷歌云盘会话：浏览器登录态（Cookie + SAPISIDHASH）或 OAuth access token。
//!
//! 两种登录态二选一（同时存在时优先 Bearer 令牌）：
//!
//! * **Cookie 模式**（内置浏览器登录自动采集；推荐，可长期复用）：
//!   从 Google 域下采集 `SID`/`HSID`/`SSID`/`APISID`/`SAPISID` 以及
//!   `__Secure-1PSID`/`__Secure-3PSID`/`__Secure-1PAPISID`/`__Secure-3PAPISID` 等 Cookie；
//!   每次请求按 `SAPISIDHASH = ts_sha1("{ts} {SAPISID} https://drive.google.com")`
//!   生成 `Authorization: SAPISIDHASH ...` 头（另带 1P/3P 变体），连同 Cookie 发给
//!   `https://clients6.google.com/drive/v3`（与 Drive 网页端同源的内部 REST 入口）。
//! * **Bearer 模式**（手动粘贴 OAuth access token，`ya29.` 开头）：
//!   携带 `Authorization: Bearer <token>` 直连 `https://www.googleapis.com/drive/v3`。
//!
//! 解析结果保存到 `data_dir/session.json`（仅本机、不提交仓库）；文档/日志中一律脱敏。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// 未指定域时默认归属 `.google.com`（手工粘贴的 Cookie 串通常是这个域的）。
pub(crate) const DEFAULT_COOKIE_DOMAIN: &str = ".google.com";
/// SAPISIDHASH 的 Origin（与 Drive 网页端一致）。
pub(crate) const DRIVE_ORIGIN: &str = "https://drive.google.com";

fn default_domain() -> String {
    DEFAULT_COOKIE_DOMAIN.to_string()
}
fn default_path() -> String {
    "/".to_string()
}

/// 一条 Cookie（保留域信息，发请求时按 host 挑选）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CookieItem {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
    #[serde(default = "default_domain")]
    pub domain: String,
    #[serde(default = "default_path")]
    pub path: String,
}

/// 登录会话。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    /// 浏览器 Cookie（含域/路径）。
    #[serde(default)]
    pub cookies: Vec<CookieItem>,
    /// OAuth2 access token（可选；`ya29.` 开头）。
    #[serde(default)]
    pub access_token: String,
    /// 登录邮箱（提示用；账号接口也会回填）。
    #[serde(default)]
    pub email: String,
    /// 展示名（账号接口回填）。
    #[serde(default)]
    pub display_name: String,
    /// 用户 id（`permissionId`，账号接口回填）。
    #[serde(default)]
    pub user_id: String,
    /// 多账号序号（`authuser`，默认 0）。
    #[serde(default)]
    pub authuser: u32,
    /// 保存时间（Unix 秒，字符串）。
    #[serde(default)]
    pub saved_at: String,
}

/// 会话文件路径。
pub fn cred_path(data_dir: &Path) -> PathBuf {
    data_dir.join("session.json")
}

/// 读取已保存的会话；不存在/损坏 → 空会话。
pub fn load(data_dir: &Path) -> Session {
    std::fs::read_to_string(cred_path(data_dir))
        .ok()
        .and_then(|text| serde_json::from_str::<Session>(&text).ok())
        .unwrap_or_default()
}

/// 保存会话（原子写）。
pub fn save(data_dir: &Path, session: &Session) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let path = cred_path(data_dir);
    let text = serde_json::to_string_pretty(session)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text.as_bytes())?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// 删除本地会话文件。
pub fn remove(data_dir: &Path) {
    let _ = std::fs::remove_file(cred_path(data_dir));
}

/// 域是否匹配 host：`domain` 去掉前导点后等于 host 或是其后缀。
pub(crate) fn domain_matches(domain: &str, host: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    let h = host.trim().to_ascii_lowercase();
    if d.is_empty() || h.is_empty() {
        return false;
    }
    h == d || h.ends_with(&format!(".{d}"))
}

impl Session {
    /// 某个名字最匹配（域最具体）的非空 Cookie 值。
    pub fn cookie(&self, name: &str) -> Option<&str> {
        let mut best: Option<(&CookieItem, usize)> = None;
        for c in &self.cookies {
            if c.name != name || c.value.is_empty() {
                continue;
            }
            let d = c.domain.trim_start_matches('.').len();
            match best {
                Some((_, len)) if len >= d => {}
                _ => best = Some((c, d)),
            }
        }
        best.map(|(c, _)| c.value.as_str())
    }

    /// 是否带可取用的 Bearer 令牌。
    pub fn has_bearer(&self) -> bool {
        !self.access_token.trim().is_empty()
    }

    /// 是否具备 Cookie 鉴权所需的会话（SAPISID 系列 + SID 系列）。
    pub fn has_cookie_auth(&self) -> bool {
        let papisid = self.cookie("SAPISID").is_some()
            || self.cookie("__Secure-1PAPISID").is_some()
            || self.cookie("__Secure-3PAPISID").is_some();
        let sid = self.cookie("SID").is_some()
            || self.cookie("__Secure-1PSID").is_some()
            || self.cookie("__Secure-3PSID").is_some();
        papisid && sid
    }

    /// 是否有任一可用登录态。
    pub fn is_valid(&self) -> bool {
        self.has_bearer() || self.has_cookie_auth()
    }

    /// 当前模式："bearer" / "cookie" / "none"（诊断/测试用）。
    pub fn mode(&self) -> &'static str {
        if self.has_bearer() {
            "bearer"
        } else if self.has_cookie_auth() {
            "cookie"
        } else {
            "none"
        }
    }

    /// 拼给某个 host 的 Cookie 请求头（同名取域最具体的；按名字排序保证可复现）。
    pub fn cookie_header_for(&self, host: &str) -> String {
        let mut best: std::collections::BTreeMap<String, (usize, String)> =
            std::collections::BTreeMap::new();
        for c in &self.cookies {
            if c.name.is_empty() || c.value.is_empty() || !domain_matches(&c.domain, host) {
                continue;
            }
            let d = c.domain.trim_start_matches('.').len();
            match best.get(&c.name) {
                Some((old, _)) if *old >= d => {}
                _ => {
                    best.insert(c.name.clone(), (d, c.value.clone()));
                }
            }
        }
        best.into_iter()
            .map(|(k, (_, v))| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// `Authorization: SAPISIDHASH ...` 头值（含 1P/3P 变体）。
    ///
    /// 公式：`sha1("{ts} {cookie值} https://drive.google.com")`，十六进制小写。
    /// 没有任何 SAPISID 系 Cookie 时返回 None。
    pub fn sapisid_authorization(&self, now: i64) -> Option<String> {
        let ts = now.to_string();
        let mut parts: Vec<String> = Vec::new();
        for (cookie, prefix) in [
            ("SAPISID", "SAPISIDHASH"),
            ("__Secure-1PAPISID", "SAPISID1PHASH"),
            ("__Secure-3PAPISID", "SAPISID3PHASH"),
        ] {
            if let Some(v) = self.cookie(cookie) {
                parts.push(sapisid_hash_part(&ts, v, DRIVE_ORIGIN, prefix));
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" "))
        }
    }
}

/// 生成单个 `PREFIX ts_hex` 片段（独立函数便于单测）。
pub(crate) fn sapisid_hash_part(ts: &str, cookie_value: &str, origin: &str, prefix: &str) -> String {
    let mut h = Sha1::new();
    h.update(format!("{ts} {cookie_value} {origin}").as_bytes());
    let digest = h.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{prefix} {ts}_{hex}")
}

/// 解析 Cookie 串（`a=b; c=d`，容忍 `Cookie:` 前缀、换行、`;;`、空值）。
pub(crate) fn parse_cookie_pairs(text: &str, domain: &str) -> Vec<CookieItem> {
    let t = text.trim();
    let t = t
        .strip_prefix("Cookie:")
        .or_else(|| t.strip_prefix("cookie:"))
        .unwrap_or(t);
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for part in t.split([';', '\n', '\r']) {
        let mut kv = part.splitn(2, '=');
        let k = kv.next().unwrap_or("").trim();
        let v = kv.next().unwrap_or("").trim();
        // 去掉值两侧多余引号（部分导出格式会带引号）
        let v = v.trim_matches('"');
        if k.is_empty() || v.is_empty() || k.contains(' ') {
            continue;
        }
        if seen.insert(k.to_string()) {
            out.push(CookieItem {
                name: k.to_string(),
                value: v.to_string(),
                domain: domain.to_string(),
                path: "/".to_string(),
            });
        }
    }
    out
}

/// 把任意 `cookies` 字段（数组 / Cookie 串 / 名字→值对象）收进 `items`。
fn collect_cookies(v: &Value, items: &mut Vec<CookieItem>) {
    match v {
        Value::String(s) => items.extend(parse_cookie_pairs(s, DEFAULT_COOKIE_DOMAIN)),
        Value::Array(arr) => {
            for it in arr {
                if let Some(c) = cookie_from_json(it) {
                    items.push(c);
                }
            }
        }
        Value::Object(map) => {
            for (k, val) in map {
                if let Some(s) = val.as_str() {
                    if !k.is_empty() && !s.is_empty() {
                        items.push(CookieItem {
                            name: k.clone(),
                            value: s.to_string(),
                            domain: DEFAULT_COOKIE_DOMAIN.to_string(),
                            path: "/".to_string(),
                        });
                    }
                }
            }
        }
        _ => {}
    }
}

/// 从单个 JSON 对象解析 Cookie（兼容 CDP 的 `{name,value,domain,path}` 与
/// 浏览器扩展导出的 `{name,value,domain}` / `{Name,Value,Domain}` 少量变体）。
fn cookie_from_json(v: &Value) -> Option<CookieItem> {
    let o = v.as_object()?;
    let pick = |keys: &[&str]| -> Option<String> {
        for k in keys {
            if let Some(s) = o.get(*k).and_then(Value::as_str) {
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
        None
    };
    let name = pick(&["name", "Name"])?;
    let value = pick(&["value", "Value"])?;
    let domain = pick(&["domain", "Domain"]).unwrap_or_else(default_domain);
    let path = pick(&["path", "Path"]).unwrap_or_else(default_path);
    Some(CookieItem {
        name,
        value,
        domain,
        path,
    })
}

/// 从 JSON 里找一个 access token 字段（大小写/下划线变体）。
fn pick_token(v: &Value) -> Option<String> {
    let o = v.as_object()?;
    for key in [
        "access_token",
        "accessToken",
        "oauth_token",
        "oauthToken",
        "token",
        "bearer",
        "bearer_token",
    ] {
        if let Some(s) = o.get(key).and_then(Value::as_str) {
            let t = s.trim();
            let t = t.strip_prefix("Bearer ").unwrap_or(t).trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn pick_str(v: &Value, keys: &[&str]) -> Option<String> {
    let o = v.as_object()?;
    for k in keys {
        if let Some(s) = o.get(*k).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return Some(s.trim().to_string());
            }
        }
    }
    None
}

/// 统一解析登录输入：
///
/// * 浏览器登录回传 JSON（`{"cookies":[...],"cookie_header":"...","access_token":"..."}`）；
/// * Cookie 导出 JSON 数组（`[{"domain":".google.com","name":"SID","value":"..."}]`）；
/// * 纯 Cookie 串（`SID=...; HSID=...; SAPISID=...`，可带 `Cookie:` 前缀）；
/// * 纯 OAuth access token（`ya29.` 开头，可带 `Bearer ` 前缀）；
/// * 含 `access_token` 的任意 JSON。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err(Error::other(
            "谷歌云盘登录输入为空：请粘贴 Cookie 串、access token，或使用内置浏览器登录",
        ));
    }

    let mut s = Session::default();
    let mut token_candidate: Option<String> = None;

    if raw.starts_with('{') || raw.starts_with('[') {
        let v: Value = serde_json::from_str(raw)
            .map_err(|e| Error::other(format!("谷歌云盘登录输入不是合法 JSON：{e}")))?;
        match &v {
            Value::Array(arr) => {
                for it in arr {
                    if let Some(c) = cookie_from_json(it) {
                        s.cookies.push(c);
                    }
                }
            }
            Value::Object(map) => {
                token_candidate = pick_token(&v);
                for key in ["cookies", "__cookies", "cookie", "cookie_header", "cookieHeader"] {
                    if let Some(val) = map.get(key) {
                        collect_cookies(val, &mut s.cookies);
                    }
                }
                // 有些浏览器扩展把 Cookie 数组放在 data/items 下
                for key in ["data", "items", "cookieList"] {
                    if let Some(val) = map.get(key) {
                        if val.is_array() {
                            collect_cookies(val, &mut s.cookies);
                        }
                    }
                }
                if let Some(email) = pick_str(&v, &["email", "account", "user_email", "userEmail"]) {
                    s.email = email;
                }
            }
            _ => {}
        }
        // 纯名字→值 Cookie 对象（{"SAPISID":"...","SID":"..."}）
        if s.cookies.is_empty() && token_candidate.is_none() {
            if let Value::Object(map) = &v {
                let looks_like_cookie_map = map
                    .keys()
                    .any(|k| k == "SAPISID" || k == "SID" || k == "__Secure-1PSID" || k == "HSID");
                if looks_like_cookie_map {
                    collect_cookies(&v, &mut s.cookies);
                }
            }
        }
    } else {
        // 纯文本：先看是不是 `Bearer <token>` 或裸 token
        let trimmed = raw.strip_prefix("Bearer ").unwrap_or(raw).trim();
        if trimmed.starts_with("ya29.") || trimmed.starts_with("1//") {
            token_candidate = Some(trimmed.to_string());
        } else {
            s.cookies = parse_cookie_pairs(trimmed, DEFAULT_COOKIE_DOMAIN);
        }
    }

    if let Some(t) = token_candidate {
        s.access_token = t;
    }

    if !s.is_valid() {
        return Err(Error::other(
            "谷歌云盘登录输入里没有可用凭证：需要 Cookie（至少含 SAPISID 与 SID/__Secure-1PSID）或 access token（ya29. 开头）",
        ));
    }
    s.saved_at = wp_core::util::now_ts().to_string();
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ck(name: &str, value: &str, domain: &str) -> CookieItem {
        CookieItem {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: "/".into(),
        }
    }

    #[test]
    fn sapisid_hash_matches_known_vector() {
        // printf '1700000000 FAKE_SAPISID https://drive.google.com' | sha1sum
        let got = sapisid_hash_part("1700000000", "FAKE_SAPISID", DRIVE_ORIGIN, "SAPISIDHASH");
        assert_eq!(
            got,
            "SAPISIDHASH 1700000000_9fd6cf90340f57028947a8b00204c8db475779c7"
        );
    }

    #[test]
    fn sapisid_authorization_includes_1p_and_3p() {
        let s = Session {
            cookies: vec![
                ck("SAPISID", "FAKE_SAPISID", ".google.com"),
                ck("__Secure-1PAPISID", "FAKE_1P", ".google.com"),
                ck("__Secure-3PAPISID", "FAKE_3P", ".google.com"),
                ck("SID", "fake-sid", ".google.com"),
            ],
            ..Default::default()
        };
        let auth = s.sapisid_authorization(1700000000).unwrap();
        assert_eq!(
            auth,
            "SAPISIDHASH 1700000000_9fd6cf90340f57028947a8b00204c8db475779c7 \
             SAPISID1PHASH 1700000000_84ce2d1be619299e2c80befc3df66631acf4a924 \
             SAPISID3PHASH 1700000000_11d8052984f84a82f6a5f77cc1f9ff710473822c"
        );
    }

    #[test]
    fn sapisid_authorization_none_without_cookies() {
        let s = Session {
            access_token: "ya29.fake".into(),
            ..Default::default()
        };
        assert!(s.sapisid_authorization(1).is_none());
    }

    #[test]
    fn cookie_header_filters_by_domain_and_prefers_specific() {
        let s = Session {
            cookies: vec![
                ck("SID", "dot-google", ".google.com"),
                ck("SID", "host-drive", "drive.google.com"),
                ck("NID", "acct-only", "accounts.google.com"),
                ck("SAPISID", "sap", ".google.com"),
            ],
            ..Default::default()
        };
        let h = s.cookie_header_for("clients6.google.com");
        assert!(h.contains("SID=dot-google"), "{h}");
        assert!(h.contains("SAPISID=sap"), "{h}");
        assert!(!h.contains("NID="), "accounts.google.com Cookie 不应发给 clients6：{h}");
        let h2 = s.cookie_header_for("accounts.google.com");
        assert!(h2.contains("NID=acct-only"), "{h2}");
        let h3 = s.cookie_header_for("drive.google.com");
        assert!(h3.contains("SID=host-drive"), "更具体的域优先：{h3}");
    }

    #[test]
    fn cookie_header_empty_for_foreign_host() {
        let s = Session {
            cookies: vec![ck("SID", "x", ".google.com")],
            ..Default::default()
        };
        assert_eq!(s.cookie_header_for("lh3.googleusercontent.com"), "");
    }

    #[test]
    fn domain_matches_rules() {
        assert!(domain_matches(".google.com", "clients6.google.com"));
        assert!(domain_matches("google.com", "google.com"));
        assert!(domain_matches(".google.com", "drive.google.com"));
        assert!(!domain_matches("accounts.google.com", "drive.google.com"));
        assert!(!domain_matches(".google.com", "notgoogle.com"));
        assert!(!domain_matches("", "drive.google.com"));
    }

    #[test]
    fn parse_plain_cookie_header_with_prefix() {
        let s = parse_login_input("Cookie: SID=fake-sid; HSID=fake-hsid; SSID=fake-ssid; APISID=fake-apisid; SAPISID=fake-sapisid")
            .unwrap();
        assert_eq!(s.cookies.len(), 5);
        assert!(s.has_cookie_auth());
        assert_eq!(s.mode(), "cookie");
        assert_eq!(s.cookie("SAPISID"), Some("fake-sapisid"));
        assert_eq!(s.cookie("SID"), Some("fake-sid"));
    }

    #[test]
    fn parse_cookie_text_tolerates_newlines_and_empty_values() {
        let s = parse_login_input("SAPISID=fake; SID=fake2;\n NID=; X=1").unwrap();
        assert_eq!(s.cookies.len(), 3);
        assert!(s.cookie("NID").is_none());
    }

    #[test]
    fn parse_bare_bearer_token() {
        let s = parse_login_input("ya29.fake-access-token").unwrap();
        assert_eq!(s.access_token, "ya29.fake-access-token");
        assert!(s.has_bearer());
        assert_eq!(s.mode(), "bearer");
        let s = parse_login_input("Bearer ya29.fake-access-token").unwrap();
        assert_eq!(s.access_token, "ya29.fake-access-token");
    }

    #[test]
    fn parse_cdp_cookie_array_json() {
        let raw = json!([
            {"name": "SID", "value": "fake-sid", "domain": ".google.com", "path": "/"},
            {"name": "SAPISID", "value": "fake-sapisid", "domain": ".google.com", "path": "/"},
            {"name": "NID", "value": "fake-nid", "domain": "accounts.google.com", "path": "/"}
        ])
        .to_string();
        let s = parse_login_input(&raw).unwrap();
        assert_eq!(s.cookies.len(), 3);
        assert!(s.has_cookie_auth());
        assert!(s.cookie_header_for("clients6.google.com").contains("SAPISID=fake-sapisid"));
        assert!(!s.cookie_header_for("clients6.google.com").contains("NID="));
    }

    #[test]
    fn parse_browser_poll_json_with_cookies_and_token() {
        let raw = json!({
            "cookies": [
                {"name": "SID", "value": "fake-sid", "domain": ".google.com"},
                {"name": "SAPISID", "value": "fake-sapisid", "domain": ".google.com"}
            ],
            "cookie_header": "SID=fake-sid; SAPISID=fake-sapisid",
            "access_token": "Bearer ya29.fake",
            "email": "demo@example.com"
        })
        .to_string();
        let s = parse_login_input(&raw).unwrap();
        assert_eq!(s.access_token, "ya29.fake");
        assert_eq!(s.email, "demo@example.com");
        assert_eq!(s.mode(), "bearer");
        assert!(s.has_cookie_auth());
    }

    #[test]
    fn parse_cookie_map_json() {
        let raw = json!({"SAPISID": "fake-sapisid", "SID": "fake-sid", "__Secure-1PSID": "fake-1psid"})
            .to_string();
        let s = parse_login_input(&raw).unwrap();
        assert_eq!(s.cookies.len(), 3);
        assert!(s.has_cookie_auth());
    }

    #[test]
    fn parse_extension_export_with_capitalized_keys() {
        let raw = json!([
            {"Name": "SAPISID", "Value": "fake-sapisid", "Domain": ".google.com"},
            {"Name": "SID", "Value": "fake-sid", "Domain": ".google.com"}
        ])
        .to_string();
        let s = parse_login_input(&raw).unwrap();
        assert_eq!(s.cookie("SAPISID"), Some("fake-sapisid"));
        assert_eq!(s.cookie("SID"), Some("fake-sid"));
    }

    #[test]
    fn parse_rejects_empty_and_garbage() {
        assert!(parse_login_input("   ").is_err());
        assert!(parse_login_input("random text").is_err());
        assert!(parse_login_input("SID=fake-only").is_err(), "只有 SID 不算可用登录态");
        assert!(parse_login_input("{\"foo\":1}").is_err());
    }

    #[test]
    fn parse_accepts_1p_only_cookie_auth() {
        let s = parse_login_input("__Secure-1PSID=fake-1psid; __Secure-1PAPISID=fake-1p").unwrap();
        assert!(s.has_cookie_auth());
        assert_eq!(s.cookie("SAPISID"), None);
        assert!(s.sapisid_authorization(1).unwrap().starts_with("SAPISID1PHASH "));
    }

    #[test]
    fn session_roundtrip_json_file() {
        let dir = std::env::temp_dir().join(format!(
            "gdrive_session_test_{}_{}",
            std::process::id(),
            random_suffix()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Session {
            cookies: vec![
                ck("SAPISID", "fake-sapisid", ".google.com"),
                ck("SID", "fake-sid", ".google.com"),
            ],
            access_token: String::new(),
            email: "demo@example.com".into(),
            display_name: "演示用户".into(),
            user_id: "fake-permission-id".into(),
            authuser: 0,
            saved_at: "1".into(),
        };
        save(&dir, &s).unwrap();
        let got = load(&dir);
        assert_eq!(got.cookies.len(), 2);
        assert_eq!(got.email, "demo@example.com");
        assert!(got.is_valid());
        remove(&dir);
        assert!(load(&dir).cookies.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn random_suffix() -> u64 {
        use std::time::{SystemTime, UNIX_EPOCH};
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
    }
}
