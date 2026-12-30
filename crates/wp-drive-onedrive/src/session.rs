//! OneDrive（微软账号）登录态解析、持久化与令牌刷新。
//!
//! # 登录态从哪来
//!
//! 网页版 OneDrive（`onedrive.live.com`）登录后，页面用 **MSAL.js v5** 把令牌加密缓存在
//! `localStorage`（键形如 `msal.3|<homeAccountId>|login.windows.net|accesstoken|...`），
//! 加密密钥（base64url 原始 32 字节）放在非 HttpOnly 的 cookie `msal.cache.encryption`
//! （值 `{"id":"...","key":"..."}`）。每条缓存是 `{"id","nonce","data"}`：
//! 用 HKDF-SHA256(baseKey, salt=nonce, info=clientId) 派生 AES-256-GCM 密钥，
//! 以 12 字节全零 IV 解密 `data`（base64url，GCM tag 附在末尾）。该逻辑由 GUI 的
//! `poll_onedrive_credentials` 在页面内用 WebCrypto 完成，本模块只解析其回传 JSON。
//!
//! 需要的两份令牌：
//!
//! * **Graph access_token**（`EwB…`）：`https://graph.microsoft.com/v1.0`，文件浏览/上传/
//!   下载/分享/搜索等；用 `refresh_token` 在
//!   `https://login.microsoftonline.com/<consumer tenant>/oauth2/v2.0/token` 刷新；
//! * **OneDrive 隐式令牌**（`EwAo…`，MSAL scope `onedrive_implicit.access`）：仅用于
//!   `api.onedrive.com/v2.1` 与回收站 `my.microsoftpersonalcontent.com/_api/v2.1/...`；
//!   同一 refresh_token 加 `scope=onedrive_implicit.access` 即可刷新。
//!
//! 也支持手动粘贴：浏览器登录回传 JSON、`access_token=…; refresh_token=…` 形式、
//! 裸 Graph access token（`EwB…`）、裸 refresh_token（`M.…`）。
//!
//! 敏感文件只落 `data_dir/session.json`（本机、不入库）；日志/文档不打印令牌原文。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// OneDrive Web（odsp-web）使用的公开客户端 ID（非机密、无 client_secret）。
pub const CLIENT_ID: &str = "865367a6-9c28-4844-88ce-259d34dbabae";
/// 个人微软账号（MSA）租户。
#[allow(dead_code)]
pub const TENANT: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";
/// Graph 令牌 scope（与网页端 MSAL 请求一致）。
pub const GRAPH_SCOPE: &str =
    "https://graph.microsoft.com/.default openid profile offline_access";
/// OneDrive 隐式令牌 scope（api.onedrive.com / 回收站用）。
pub const ONEDRIVE_SCOPE: &str = "onedrive_implicit.access openid profile offline_access";
/// 刷新令牌端点（消费者租户）。
pub const TOKEN_URL: &str =
    "https://login.microsoftonline.com/9188040d-6c67-4c5b-b112-36a304b66dad/oauth2/v2.0/token";

/// 提前刷新余量（秒）。
pub const EXPIRY_SKEW_SECS: i64 = 120;

fn default_client_id() -> String {
    CLIENT_ID.to_string()
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// 持久化的 OneDrive 会话。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// Graph access_token（`EwB…`）。
    #[serde(default)]
    pub access_token: String,
    /// MSAL refresh_token（`M.…`），换两份令牌都用它；轮换后保存最新值。
    #[serde(default)]
    pub refresh_token: String,
    /// OneDrive 隐式令牌（`EwAo…`，api.onedrive.com + 回收站）。
    #[serde(default)]
    pub onedrive_token: String,
    /// Graph access_token 过期时间（Unix 秒；0=未知）。
    #[serde(default)]
    pub graph_expires_on: i64,
    /// OneDrive 隐式令牌过期时间（Unix 秒；0=未知）。
    #[serde(default)]
    pub onedrive_expires_on: i64,
    /// OAuth 客户端 ID（默认微软 OneDrive Web 的公开客户端）。
    #[serde(default = "default_client_id")]
    pub client_id: String,
    /// MSAL homeAccountId（形如 `<uid>.<tenant>`）。
    #[serde(default)]
    pub account_id: String,
    /// 登录邮箱 / UPN。
    #[serde(default)]
    pub user_name: String,
    /// 展示名。
    #[serde(default)]
    pub display_name: String,
    /// 用户 id（Graph `/me` 的 id，即个人账号 cid）。
    #[serde(default)]
    pub user_id: String,
    /// 驱动器 id（Graph `/me/drive` 的 id）。
    #[serde(default)]
    pub drive_id: String,
    /// SharePoint 站点 id（回收站接口用）。
    #[serde(default)]
    pub site_id: String,
    /// SharePoint web id（回收站接口用）。
    #[serde(default)]
    pub web_id: String,
    /// 保存时间（本地展示）。
    #[serde(default)]
    pub saved_at: String,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            access_token: String::new(),
            refresh_token: String::new(),
            onedrive_token: String::new(),
            graph_expires_on: 0,
            onedrive_expires_on: 0,
            client_id: default_client_id(),
            account_id: String::new(),
            user_name: String::new(),
            display_name: String::new(),
            user_id: String::new(),
            drive_id: String::new(),
            site_id: String::new(),
            web_id: String::new(),
            saved_at: String::new(),
        }
    }
}

impl Session {
    /// 能否访问 Graph（有 access_token 或可换取的 refresh_token）。
    pub fn has_graph(&self) -> bool {
        !self.access_token.trim().is_empty() || !self.refresh_token.trim().is_empty()
    }

    /// 是否已有可用的 Graph access_token（不判断是否过期）。
    #[allow(dead_code)]
    pub fn has_access_token(&self) -> bool {
        !self.access_token.trim().is_empty()
    }

    /// 是否需要（或必须）刷新 Graph 令牌。
    pub fn needs_graph_refresh(&self, now: i64) -> bool {
        self.access_token.trim().is_empty()
            || (self.graph_expires_on > 0 && now + EXPIRY_SKEW_SECS >= self.graph_expires_on)
    }

    /// 是否需要（或必须）刷新 OneDrive 隐式令牌。
    pub fn needs_onedrive_refresh(&self, now: i64) -> bool {
        self.onedrive_token.trim().is_empty()
            || (self.onedrive_expires_on > 0 && now + EXPIRY_SKEW_SECS >= self.onedrive_expires_on)
    }

    /// 是否有任何可用凭证。
    #[allow(dead_code)]
    pub fn any_credential(&self) -> bool {
        self.has_graph() || !self.onedrive_token.trim().is_empty()
    }
}

/// 令牌类型（决定写到哪个字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// Graph access_token。
    Graph,
    /// OneDrive 隐式令牌。
    OneDrive,
}

/// 构造刷新/换取令牌的 `application/x-www-form-urlencoded` 请求体（纯函数，可单测）。
pub fn token_form(scope: &str, refresh_token: &str, client_id: &str) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    ser.append_pair("client_id", client_id)
        .append_pair("grant_type", "refresh_token")
        .append_pair("refresh_token", refresh_token)
        .append_pair("scope", scope);
    ser.finish()
}

/// 把令牌端点的响应写入会话（纯函数，可单测）。
///
/// * `expires_in` 秒 → `*_expires_on`（减 60 秒余量，避免边界）；
/// * 响应里带新 `refresh_token` 时替换（MSAL 轮换）。
pub fn apply_token_response(
    s: &mut Session,
    kind: TokenKind,
    resp: &Value,
    now: i64,
) -> Result<()> {
    let access = str_field(resp, &["access_token", "accessToken"]);
    if access.is_empty() {
        let desc = str_field(resp, &["error_description", "error", "message"]);
        return Err(Error::auth(format!(
            "OneDrive 令牌响应缺少 access_token：{}",
            truncate(&desc, 160)
        )));
    }
    let new_rt = str_field(resp, &["refresh_token", "refreshToken"]);
    if !new_rt.is_empty() {
        s.refresh_token = new_rt;
    }
    let expires_in = resp
        .get("expires_in")
        .and_then(Value::as_i64)
        .or_else(|| {
            str_field(resp, &["expires_in"])
                .parse::<i64>()
                .ok()
        })
        .unwrap_or(3599)
        .max(60);
    let expires_on = now + expires_in - 60;
    match kind {
        TokenKind::Graph => {
            s.access_token = access;
            s.graph_expires_on = expires_on;
        }
        TokenKind::OneDrive => {
            s.onedrive_token = access;
            s.onedrive_expires_on = expires_on;
        }
    }
    Ok(())
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn str_field(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        match v.get(*k) {
            Some(Value::String(s)) => {
                if !s.trim().is_empty() {
                    return s.trim().to_string();
                }
            }
            Some(Value::Number(n)) => return n.to_string(),
            _ => {}
        }
    }
    String::new()
}

/// 解析各形态的登录输入。
///
/// 支持：
/// 1. 内置浏览器回传 JSON（`access_token`/`refresh_token`/`onedrive_token`/`graph_expires_on`/
///    `onedrive_expires_on`/`account_id`/…，camelCase 亦兼容）；
/// 2. `access_token=…; refresh_token=…` 键值文本；
/// 3. 裸 Graph access token（`EwB…` 或 JWT `eyJ…`）；
/// 4. 裸 refresh_token（`M.…` / `0.…` / `1.…`）；
/// 5. 裸 OneDrive 隐式令牌（`EwAo…`）—— 只能用于回收站，单独给会明确报错提示。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let t = text.trim().trim_start_matches('\u{feff}').trim();
    if t.is_empty() {
        return Err(Error::auth(
            "OneDrive 登录内容为空：请用内置浏览器登录，或粘贴登录回传 JSON / access_token / refresh_token",
        ));
    }
    let mut s = Session::default();
    if t.starts_with('{') {
        let v: Value = serde_json::from_str(t)
            .map_err(|e| Error::auth(format!("OneDrive 登录 JSON 解析失败：{e}")))?;
        apply_json(&mut s, &v);
    } else if looks_like_kv(t) {
        for part in t.split([';', '&', '\n', '\r']) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let Some((k, v)) = part.split_once('=') else {
                continue;
            };
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim().trim_matches('"').to_string();
            apply_kv(&mut s, &k, v);
        }
    } else {
        // 裸令牌：取第一行（兼容 `access_token` 前后空白）
        let tok = t
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .trim_matches('"')
            .to_string();
        if tok.is_empty() {
            return Err(Error::auth("OneDrive 登录内容里没有可用令牌"));
        }
        if tok.starts_with("EwAo") {
            s.onedrive_token = tok;
        } else if tok.starts_with("eyJ") || tok.starts_with("EwB") || tok.starts_with("Ew") {
            s.access_token = tok;
        } else if tok.starts_with("M.") || tok.starts_with("0.") || tok.starts_with("1.") {
            s.refresh_token = tok;
        } else {
            // 未知前缀按 access_token 处理（让服务端判定）
            s.access_token = tok;
        }
    }
    if s.access_token.is_empty() && s.refresh_token.is_empty() && s.onedrive_token.is_empty() {
        return Err(Error::auth(
            "OneDrive 登录内容里没有识别到 access_token / refresh_token / onedrive_token",
        ));
    }
    if s.access_token.is_empty() && s.refresh_token.is_empty() {
        return Err(Error::auth(
            "只识别到 OneDrive 隐式令牌（EwAo…，仅用于回收站接口）；请用内置浏览器登录，或粘贴完整登录 JSON / refresh_token",
        ));
    }
    if s.client_id.trim().is_empty() {
        s.client_id = CLIENT_ID.to_string();
    }
    Ok(s)
}

fn looks_like_kv(t: &str) -> bool {
    let lower = t.to_ascii_lowercase();
    (lower.contains("access_token=")
        || lower.contains("accesstoken=")
        || lower.contains("refresh_token=")
        || lower.contains("refreshtoken=")
        || lower.contains("onedrive_token="))
        && (t.contains(';') || t.contains('&') || t.contains('\n') || t.contains('='))
        && !t.starts_with('{')
}

fn apply_kv(s: &mut Session, k: &str, v: String) {
    match k {
        "access_token" | "accesstoken" | "graph_access_token" => s.access_token = v,
        "refresh_token" | "refreshtoken" => s.refresh_token = v,
        "onedrive_token" | "onedrivetoken" | "implicit_token" => s.onedrive_token = v,
        "graph_expires_on" | "expires_on" | "expireson" => {
            if let Ok(n) = v.parse::<i64>() {
                s.graph_expires_on = n;
            }
        }
        "onedrive_expires_on" => {
            if let Ok(n) = v.parse::<i64>() {
                s.onedrive_expires_on = n;
            }
        }
        "client_id" | "clientid" => {
            if !v.is_empty() {
                s.client_id = v
            }
        }
        "account_id" | "accountid" => s.account_id = v,
        "user_name" | "username" | "email" | "mail" => s.user_name = v,
        "display_name" | "displayname" => s.display_name = v,
        "user_id" | "userid" => s.user_id = v,
        "drive_id" | "driveid" => s.drive_id = v,
        "site_id" | "siteid" => s.site_id = v,
        "web_id" | "webid" => s.web_id = v,
        _ => {}
    }
}

fn apply_json(s: &mut Session, v: &Value) {
    let obj = match v.as_object() {
        Some(o) => o,
        None => return,
    };
    for (k, val) in obj {
        let k = k.to_ascii_lowercase();
        let sv = match val {
            Value::String(x) => x.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        apply_kv(s, &k, sv);
    }
}

/// 会话文件路径。
pub fn session_path(data_dir: &Path) -> PathBuf {
    data_dir.join("session.json")
}

/// 读取会话；不存在或损坏返回 `None`。
pub fn load(data_dir: &Path) -> Option<Session> {
    let text = std::fs::read_to_string(session_path(data_dir)).ok()?;
    match serde_json::from_str::<Session>(&text) {
        Ok(mut s) => {
            if s.client_id.trim().is_empty() {
                s.client_id = CLIENT_ID.to_string();
            }
            Some(s)
        }
        Err(e) => {
            wp_core::log_warn!("OneDrive", "会话文件损坏，已忽略：{e}");
            None
        }
    }
}

/// 保存会话（仅本机 data_dir）。
pub fn save(data_dir: &Path, s: &Session) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let text = serde_json::to_string_pretty(s)
        .map_err(|e| Error::other(format!("序列化 OneDrive 会话失败：{e}")))?;
    let path = session_path(data_dir);
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// 删除本地会话文件（退出登录，不动云端）。
pub fn remove(data_dir: &Path) {
    let path = session_path(data_dir);
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
}

/// 生成 `saved_at` 文本。
pub fn now_text() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 当前 Unix 秒（供测试）。
pub fn current_ts() -> i64 {
    now_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_browser_json_full() {
        let text = serde_json::json!({
            "access_token": "EwBfake-graph-token",
            "refresh_token": "M.Cfake-refresh-token",
            "onedrive_token": "EwAofake-onedrive-token",
            "graph_expires_on": "1798653465",
            "onedrive_expires_on": 1798653999,
            "account_id": "00000000-0000-0000-0f0a-b1b2c3d4e5f6.9188040d-6c67-4c5b-b112-36a304b66dad",
            "client_id": CLIENT_ID,
        })
        .to_string();
        let s = parse_login_input(&text).expect("应解析成功");
        assert_eq!(s.access_token, "EwBfake-graph-token");
        assert_eq!(s.refresh_token, "M.Cfake-refresh-token");
        assert_eq!(s.onedrive_token, "EwAofake-onedrive-token");
        assert_eq!(s.graph_expires_on, 1798653465);
        assert_eq!(s.onedrive_expires_on, 1798653999);
        assert!(s.account_id.starts_with("00000000-0000-0000"));
        assert_eq!(s.client_id, CLIENT_ID);
        assert!(s.has_graph());
    }

    #[test]
    fn parse_browser_json_camel_case() {
        let text = r#"{"accessToken":"EwB-camel","refreshToken":"M.C-camel","onedriveToken":"EwAo-camel","expiresOn":"1798653465"}"#;
        let s = parse_login_input(text).expect("camelCase 应解析");
        assert_eq!(s.access_token, "EwB-camel");
        assert_eq!(s.refresh_token, "M.C-camel");
        assert_eq!(s.onedrive_token, "EwAo-camel");
        assert_eq!(s.graph_expires_on, 1798653465);
    }

    #[test]
    fn parse_refresh_only_json_is_allowed() {
        let s = parse_login_input(r#"{"refresh_token":"M.Conly-refresh"}"#).unwrap();
        assert!(s.access_token.is_empty());
        assert_eq!(s.refresh_token, "M.Conly-refresh");
        assert!(s.has_graph(), "有 refresh_token 即可换取 Graph 令牌");
        assert!(!s.has_access_token());
    }

    #[test]
    fn parse_kv_text() {
        let s = parse_login_input(
            "access_token=EwB-kv; refresh_token=M.C-kv; onedrive_token=EwAo-kv; graph_expires_on=1798653465",
        )
        .unwrap();
        assert_eq!(s.access_token, "EwB-kv");
        assert_eq!(s.refresh_token, "M.C-kv");
        assert_eq!(s.onedrive_token, "EwAo-kv");
        assert_eq!(s.graph_expires_on, 1798653465);
    }

    #[test]
    fn parse_raw_graph_token() {
        let s = parse_login_input("EwBIMfakegraphaccess").unwrap();
        assert_eq!(s.access_token, "EwBIMfakegraphaccess");
        assert!(s.refresh_token.is_empty());
    }

    #[test]
    fn parse_raw_refresh_token() {
        let s = parse_login_input("M.C526_SN1.0.U.MsaArtifacts.fake").unwrap();
        assert_eq!(s.refresh_token, "M.C526_SN1.0.U.MsaArtifacts.fake");
        assert!(s.access_token.is_empty());
    }

    #[test]
    fn parse_jwt_access_token() {
        let s = parse_login_input("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ4In0.sig").unwrap();
        assert!(s.access_token.starts_with("eyJ"));
    }

    #[test]
    fn parse_raw_onedrive_token_reports_clear_hint() {
        let err = parse_login_input("EwAoBK1DBAAUfakeimplicit").unwrap_err();
        assert!(err.to_string().contains("回收站"), "应提示仅回收站可用：{err}");
    }

    #[test]
    fn parse_empty_and_garbage_fail() {
        assert!(parse_login_input("   ").is_err());
        assert!(parse_login_input("{}").is_err());
        // 未知前缀的裸令牌按 access_token 兜底（交给服务端判定是否有效）
        let s = parse_login_input("some-opaque-token").unwrap();
        assert_eq!(s.access_token, "some-opaque-token");
    }

    #[test]
    fn expiry_boundaries() {
        let mut s = Session::default();
        assert!(s.needs_graph_refresh(1000), "空令牌需要刷新");
        s.access_token = "EwBx".into();
        s.graph_expires_on = 2000;
        assert!(!s.needs_graph_refresh(1000));
        assert!(s.needs_graph_refresh(1880), "进入 120 秒余量应刷新");
        assert!(s.needs_graph_refresh(1999));
        s.graph_expires_on = 0;
        assert!(!s.needs_graph_refresh(1_000_000), "过期时间未知时不主动刷新");
        s.onedrive_token = "EwAox".into();
        s.onedrive_expires_on = 2000;
        assert!(!s.needs_onedrive_refresh(1000));
        assert!(s.needs_onedrive_refresh(1900));
    }

    #[test]
    fn apply_graph_token_response() {
        let mut s = Session::default();
        s.refresh_token = "M.Cold".into();
        let resp = serde_json::json!({
            "access_token": "EwBnew",
            "refresh_token": "M.Crotated",
            "expires_in": 3599,
            "token_type": "Bearer",
        });
        apply_token_response(&mut s, TokenKind::Graph, &resp, 1000).unwrap();
        assert_eq!(s.access_token, "EwBnew");
        assert_eq!(s.refresh_token, "M.Crotated", "刷新令牌应轮换保存");
        assert_eq!(s.graph_expires_on, 1000 + 3599 - 60);
        assert!(s.onedrive_token.is_empty(), "不应动另一份令牌");
    }

    #[test]
    fn apply_onedrive_token_response() {
        let mut s = Session::default();
        s.refresh_token = "M.Cold".into();
        let resp = serde_json::json!({"access_token": "EwAonew", "expires_in": 3599});
        apply_token_response(&mut s, TokenKind::OneDrive, &resp, 500).unwrap();
        assert_eq!(s.onedrive_token, "EwAonew");
        assert_eq!(s.refresh_token, "M.Cold", "响应没带新 refresh 时保留旧值");
        assert_eq!(s.onedrive_expires_on, 500 + 3599 - 60);
    }

    #[test]
    fn apply_token_response_rejects_missing_access() {
        let mut s = Session::default();
        let resp = serde_json::json!({"error": "invalid_grant", "error_description": "expired"});
        let err = apply_token_response(&mut s, TokenKind::Graph, &resp, 0).unwrap_err();
        assert!(err.to_string().contains("access_token"));
    }

    #[test]
    fn token_form_contains_required_fields() {
        let f = token_form(GRAPH_SCOPE, "M.Cfake+rt", CLIENT_ID);
        assert!(f.contains("client_id=865367a6-9c28-4844-88ce-259d34dbabae"));
        assert!(f.contains("grant_type=refresh_token"));
        assert!(f.contains("refresh_token=M.Cfake%2Brt"), "refresh_token 需 URL 编码");
        assert!(f.contains("scope="));
        assert!(f.contains("graph.microsoft.com"));
        let f2 = token_form(ONEDRIVE_SCOPE, "rt", CLIENT_ID);
        assert!(f2.contains("onedrive_implicit.access"));
    }

    #[test]
    fn save_load_remove_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "wp-onedrive-session-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Session::default();
        s.access_token = "EwBx".into();
        s.refresh_token = "M.Cy".into();
        s.user_name = "user@example.com".into();
        save(&dir, &s).unwrap();
        let got = load(&dir).expect("应能读回");
        assert_eq!(got.access_token, "EwBx");
        assert_eq!(got.refresh_token, "M.Cy");
        assert_eq!(got.user_name, "user@example.com");
        remove(&dir);
        assert!(load(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_corrupt_returns_none() {
        let dir = std::env::temp_dir().join(format!(
            "wp-onedrive-session-bad-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(session_path(&dir), "{not json").unwrap();
        assert!(load(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_any_credential() {
        let mut s = Session::default();
        assert!(!s.any_credential());
        s.onedrive_token = "EwAox".into();
        assert!(s.any_credential());
        let mut s2 = Session::default();
        s2.refresh_token = "M.Cx".into();
        assert!(s2.has_graph());
        assert!(!s2.has_access_token());
    }
}
