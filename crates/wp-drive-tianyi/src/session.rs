//! 天翼云盘（cloud.189.cn）登录态解析与持久化。
//!
//! 网页端（`https://cloud.189.cn/web/login.html`，统一登录跳 `open.e.189.cn`）登录成功后，
//! 业务接口只需要 **一个 HttpOnly Cookie**：
//!
//! ```text
//! COOKIE_LOGIN_USER=<长随机串>     （域 .cloud.189.cn，HttpOnly，document.cookie 读不到）
//! JSESSIONID=<32 位 hex>          （域 cloud.189.cn，可选；实测只带 COOKIE_LOGIN_USER 也可用）
//! ```
//!
//! 登录页的短信验证码/扫码/密码由真实网页（open.e.189.cn 的 logbox iframe，参数带
//! encryptUrl/User-finger 等加密）处理；适配器**不伪造登录、不绕验证码**，只采集登录后的
//! Cookie（内置浏览器经 CDP `Network.getAllCookies` 读取 HttpOnly Cookie），或接受手工粘贴。
//!
//! 支持以下输入形态：
//!
//! 1. 内置浏览器登录回传 JSON：`{"cookies":"COOKIE_LOGIN_USER=...; JSESSIONID=...", ...}`；
//! 2. Cookie 文本：`COOKIE_LOGIN_USER=...; JSESSIONID=...`（可带 `Cookie:` 前缀、多行、引号）；
//! 3. 单独的 `COOKIE_LOGIN_USER` 值（裸值或 `COOKIE_LOGIN_USER=...`）；
//! 4. 回传 JSON 里带 `cookie_login_user` / `login_user` 字段。
//!
//! 解析结果统一为 [`Session`]，保存到 `data_dir/session.json`（仅本机、不提交仓库）。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// 持久化的天翼云盘会话。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Session {
    /// Cookie `COOKIE_LOGIN_USER`（唯一必需凭证，HttpOnly）。
    #[serde(default)]
    pub cookie_login_user: String,
    /// Cookie `JSESSIONID`（cloud.189.cn 域；实测可选，带上更稳）。
    #[serde(default)]
    pub jsessionid: String,
    /// 登录账号（`138****1234@189.cn` 或手机号；来自 `getUserBriefInfo.userAccount`）。
    #[serde(default)]
    pub account: String,
    /// 展示名（账号或昵称）。
    #[serde(default)]
    pub display_name: String,
    /// 用户 id（`domainName`，来自 `getUserInfoForPortal`）。
    #[serde(default)]
    pub user_id: String,
    /// 稳定设备指纹 `/api/*` 的 `Browser-Id` 头（32 位 hex，首次生成后持久化）。
    #[serde(default)]
    pub browser_id: String,
    /// 最近一次账号接口返回的已用/总容量（**字节**）。
    #[serde(default)]
    pub used_space: u64,
    #[serde(default)]
    pub total_space: u64,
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

/// 账号打码：`13800001234` → `138****1234`；`13800001234@189.cn` → `138****1234@189.cn`；
/// 已打码或非数字账号原样返回。
pub(crate) fn mask_account(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return String::new();
    }
    let (local, domain) = match t.split_once('@') {
        Some((l, d)) => (l, format!("@{d}")),
        None => (t, String::new()),
    };
    if local.contains('*') {
        return format!("{local}{domain}");
    }
    let chars: Vec<char> = local.chars().collect();
    if chars.len() >= 7 && chars.iter().all(|c| c.is_ascii_digit()) {
        let head: String = chars[..3].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}****{tail}{domain}")
    } else {
        t.to_string()
    }
}

fn clean_value(v: &str) -> String {
    let mut t = v.trim().to_string();
    // 去掉成对引号（Cookie 复制/JSON 转义时常见）
    for _ in 0..2 {
        if t.len() >= 2
            && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
        {
            t = t[1..t.len() - 1].to_string();
        }
    }
    t
}

/// 解析 Cookie 文本为 `(key, value)` 列表（忽略 `Cookie:` 前缀、换行、引号、空项）。
pub(crate) fn parse_cookie_pairs(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let normalized = text
        .replace('\r', "\n")
        .replace('\n', ";")
        .replace("Cookie:", ";")
        .replace("cookie:", ";");
    for seg in normalized.split(';') {
        let s = seg.trim();
        if s.is_empty() {
            continue;
        }
        if let Some((k, v)) = s.split_once('=') {
            let key = clean_value(k);
            let val = clean_value(v);
            if !key.is_empty() {
                out.push((key, val));
            }
        }
    }
    out
}

fn pick(pairs: &[(String, String)], name: &str) -> String {
    pairs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// 解析登录文本（Cookie / JSON / 裸 COOKIE_LOGIN_USER 值）为 [`Session`]。
///
/// 只做本地解析与必要校验，不发网络请求；账号/用户 id/展示名由后续 `account()` 补全。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err(Error::auth("天翼云盘登录文本为空：请粘贴 Cookie 或 COOKIE_LOGIN_USER"));
    }
    let mut s = Session::default();
    let mut cookie_text = String::new();

    if raw.starts_with('{') {
        let v: Value = serde_json::from_str(raw)
            .map_err(|e| Error::auth(format!("天翼云盘登录 JSON 解析失败：{e}")))?;
        for key in ["cookies", "cookie", "cookie_header", "cookieHeader", "cookie_text"] {
            if let Some(c) = v.get(key).and_then(Value::as_str) {
                if !c.trim().is_empty() {
                    cookie_text = c.to_string();
                    break;
                }
            }
        }
        s.cookie_login_user = ["cookie_login_user", "login_user", "COOKIE_LOGIN_USER"]
            .iter()
            .filter_map(|k| v.get(*k).and_then(Value::as_str))
            .find(|x| !x.trim().is_empty())
            .map(|x| clean_value(x))
            .unwrap_or_default();
        s.jsessionid = ["jsessionid", "JSESSIONID"]
            .iter()
            .filter_map(|k| v.get(*k).and_then(Value::as_str))
            .find(|x| !x.trim().is_empty())
            .map(|x| clean_value(x))
            .unwrap_or_default();
        s.account = ["account", "user_name", "userName", "loginName", "userAccount"]
            .iter()
            .filter_map(|k| v.get(*k).and_then(Value::as_str))
            .find(|x| !x.trim().is_empty())
            .map(|x| clean_value(x))
            .unwrap_or_default();
        s.display_name = ["display_name", "displayName", "nickname", "nickName"]
            .iter()
            .filter_map(|k| v.get(*k).and_then(Value::as_str))
            .find(|x| !x.trim().is_empty())
            .map(|x| clean_value(x))
            .unwrap_or_default();
        s.user_id = ["user_id", "userId", "domainName", "domain_name"]
            .iter()
            .filter_map(|k| v.get(*k).and_then(Value::as_str))
            .find(|x| !x.trim().is_empty())
            .map(|x| clean_value(x))
            .unwrap_or_default();
        s.browser_id = ["browser_id", "browserId"]
            .iter()
            .filter_map(|k| v.get(*k).and_then(Value::as_str))
            .find(|x| !x.trim().is_empty())
            .map(|x| clean_value(x))
            .unwrap_or_default();
    } else {
        cookie_text = raw.to_string();
    }

    if !cookie_text.trim().is_empty() {
        let pairs = parse_cookie_pairs(&cookie_text);
        let cu = pick(&pairs, "COOKIE_LOGIN_USER");
        let js = pick(&pairs, "JSESSIONID");
        if !cu.is_empty() {
            s.cookie_login_user = cu;
        }
        if !js.is_empty() {
            s.jsessionid = js;
        }
        if s.account.is_empty() {
            s.account = pick(&pairs, "loginName");
        }
    }

    // 裸值：整段文本没有 `=`（或只有一个 `=` 被当作裸值）时视为 COOKIE_LOGIN_USER。
    if s.cookie_login_user.is_empty() {
        let t = clean_value(raw);
        let looks_like_cookie = t.contains("COOKIE_LOGIN_USER") || t.contains("JSESSIONID");
        if !looks_like_cookie && !t.contains(';') && !t.contains(' ') {
            // 纯值（即使包含 base64 的 `=`，只要不是 key=value 形态）直接接受
            s.cookie_login_user = t;
        } else if let Some(rest) = t.strip_prefix("COOKIE_LOGIN_USER=") {
            s.cookie_login_user = clean_value(rest.split(';').next().unwrap_or(""));
        } else if t.contains("COOKIE_LOGIN_USER=") {
            let pairs = parse_cookie_pairs(&t);
            s.cookie_login_user = pick(&pairs, "COOKIE_LOGIN_USER");
        }
    }
    s.cookie_login_user = clean_value(&s.cookie_login_user);
    s.jsessionid = clean_value(&s.jsessionid);
    if s.cookie_login_user.is_empty() {
        return Err(Error::auth(
            "未找到 COOKIE_LOGIN_USER：请粘贴含 COOKIE_LOGIN_USER 的 Cookie（可整行复制）或内置浏览器登录回传 JSON",
        ));
    }
    if s.browser_id.trim().is_empty() {
        s.browser_id = wp_core::util::random_hex(32);
    }
    if s.display_name.is_empty() {
        s.display_name = mask_account(&s.account);
    }
    Ok(s)
}

/// 拼出 Cookie 请求头值（`COOKIE_LOGIN_USER=...; JSESSIONID=...`）。
pub(crate) fn cookie_header(s: &Session) -> String {
    let mut out = format!("COOKIE_LOGIN_USER={}", s.cookie_login_user);
    if !s.jsessionid.is_empty() {
        out.push_str("; JSESSIONID=");
        out.push_str(&s.jsessionid);
    }
    out
}

/// 从 URL 的 `expired=...`（毫秒时间戳）参数里取过期时间（Unix 秒）。
pub(crate) fn expire_from_download_url(url: &str) -> Option<i64> {
    let query = url.split('?').nth(1)?;
    for kv in query.split('&') {
        if let Some(v) = kv.strip_prefix("expired=") {
            if let Ok(ms) = v.trim().parse::<i64>() {
                return Some(ms / 1000);
            }
        }
    }
    None
}

/// 从分享链接（`https://cloud.189.cn/t/<code>` 或 `web/share?code=<code>`）里取分享码。
pub(crate) fn share_code_from_url(url: &str) -> String {
    let t = url.trim();
    if let Some((_, rest)) = t.split_once("/t/") {
        return rest
            .split(['?', '#', '&', '/'])
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
    }
    if let Some((_, rest)) = t.split_once("code=") {
        return rest.split(['&', '#']).next().unwrap_or("").trim().to_string();
    }
    t.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cookie_text_picks_httponly_cookies() {
        let s = parse_login_input(
            "Cookie: COOKIE_LOGIN_USER=fake-login-user; JSESSIONID=fake-jsessionid; apm_uid=x",
        )
        .unwrap();
        assert_eq!(s.cookie_login_user, "fake-login-user");
        assert_eq!(s.jsessionid, "fake-jsessionid");
        assert_eq!(cookie_header(&s), "COOKIE_LOGIN_USER=fake-login-user; JSESSIONID=fake-jsessionid");
        assert_eq!(s.browser_id.len(), 32);
    }

    #[test]
    fn parse_multiline_and_quoted_cookie() {
        let s = parse_login_input("COOKIE_LOGIN_USER=\"fake-user\"\nJSESSIONID='fake-js'\n").unwrap();
        assert_eq!(s.cookie_login_user, "fake-user");
        assert_eq!(s.jsessionid, "fake-js");
    }

    #[test]
    fn parse_json_from_browser_poll() {
        let s = parse_login_input(
            r#"{"cookies":"COOKIE_LOGIN_USER=fake-a; JSESSIONID=fake-b","account":"13800001234","display_name":"138****1234"}"#,
        )
        .unwrap();
        assert_eq!(s.cookie_login_user, "fake-a");
        assert_eq!(s.jsessionid, "fake-b");
        assert_eq!(s.account, "13800001234");
        assert_eq!(s.display_name, "138****1234");
        assert_eq!(mask_account(&s.account), "138****1234");
    }

    #[test]
    fn parse_json_direct_fields() {
        let s = parse_login_input(r#"{"cookie_login_user":"fake-u","login_user":"ignored"}"#).unwrap();
        assert_eq!(s.cookie_login_user, "fake-u");
    }

    #[test]
    fn parse_bare_value_and_reject_empty() {
        let s = parse_login_input("  fake-raw-cookie-value  ").unwrap();
        assert_eq!(s.cookie_login_user, "fake-raw-cookie-value");
        assert!(parse_login_input("   ").is_err());
        assert!(parse_login_input("JSESSIONID=only-jsession").is_err());
    }

    #[test]
    fn parse_cookie_header_key_only() {
        let s = parse_login_input("COOKIE_LOGIN_USER=fake-x").unwrap();
        assert_eq!(s.cookie_login_user, "fake-x");
        assert!(s.jsessionid.is_empty());
    }

    #[test]
    fn mask_account_variants() {
        assert_eq!(mask_account("13800001234"), "138****1234");
        assert_eq!(mask_account("13800001234@189.cn"), "138****1234@189.cn");
        assert_eq!(mask_account("138****1234@189.cn"), "138****1234@189.cn");
        assert_eq!(mask_account("alice@189.cn"), "alice@189.cn");
        assert_eq!(mask_account(""), "");
    }

    #[test]
    fn expire_and_share_code_helpers() {
        let u = "https://download.cloud.189.cn/file/downloadFile.action?dt=51&expired=1798650115862&sk=x&sig=y";
        assert_eq!(expire_from_download_url(u), Some(1798650115));
        assert_eq!(expire_from_download_url("https://x/y"), None);
        assert_eq!(share_code_from_url("https://cloud.189.cn/t/FakeShareCode1"), "FakeShareCode1");
        assert_eq!(share_code_from_url("https://cloud.189.cn/web/share?code=abc123"), "abc123");
    }

    #[test]
    fn session_roundtrip_on_disk() {
        let dir = std::env::temp_dir().join(format!(
            "wp-tianyi-session-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let mut s = Session::default();
        s.cookie_login_user = "fake-user".into();
        s.jsessionid = "fake-js".into();
        s.browser_id = "b".repeat(32);
        save(&dir, &s).unwrap();
        let got = load(&dir);
        assert_eq!(got, s);
        remove(&dir);
        assert!(load(&dir).cookie_login_user.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
