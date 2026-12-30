//! 腾讯微云登录态：Cookie 集合、登录方式判定与请求令牌（token_info）。
//!
//! 网页端登录（微信扫码 / QQ 扫码）成功后，登录态落在 `.weiyun.com` 域的一堆 Cookie 上，
//! 真实抓包（2026-12，微信 OpenID 登录）得到的关键 Cookie：
//!
//! * `wyctoken`：所有业务接口的 `g_tk` 查询参数原值（缺省时网页用 `5381`）；
//! * `wy_uf`：登录方式标记（`1`=微信 OAuth，`0`/空=QQ，`2`=OpenID 登录）；
//! * `weiyun_wx_openid` / `weiyun_wx_access_token` / `weiyun_wx_refresh_token` / `uid_key`
//!   （`wy_uf=2` 的 OpenID 登录，本次真机验证的就是这种）；
//! * `openid` / `access_token` / `wy_appid`（`wy_uf=1` 的微信登录）；
//! * `skey` / `p_skey` / `uin`（QQ 登录）。
//!
//! `token_info` 与网页端一致：OpenID 登录用 `{token_type:3, login_key_type:1540}`，
//! 微信 OAuth 用 `{token_type:1, ..., login_key_type:192}`，QQ 用 `{token_type:0, ...}`。

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use wp_core::{Error, Result};

/// 会话文件名（位于实例 data_dir 下）。
pub const SESSION_FILE: &str = "weiyun_session.json";

/// 微云登录态。只保存 Cookie 与少量从服务端取回的派生信息，不保存手机号明文之外的东西。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Session {
    /// Cookie 名值对（保持网页返回顺序）。
    #[serde(default)]
    pub cookies: Vec<(String, String)>,
    #[serde(default)]
    pub saved_at: String,
    /// 昵称（`DiskUserInfoGet.nick_name`）。
    #[serde(default)]
    pub display_name: String,
    /// 登录手机号（`DiskUserInfoGet.phone_number`，可能为空）。
    #[serde(default)]
    pub user_name: String,
    /// 微云账号 uin（`DiskUserInfoGet.uin`）。
    #[serde(default)]
    pub user_id: String,
    /// 冗余的 uin 字符串（`uin`/`uid` Cookie）。
    #[serde(default)]
    pub uin: String,
    /// 个人网盘根目录 key（`main_dir_key`），统一逻辑路径 `/` 映射到它。
    #[serde(default)]
    pub root_key: String,
    /// 个人网盘根目录的父目录 key（`root_dir_key`，即外层「微云」目录）。
    #[serde(default)]
    pub top_key: String,
}

/// 登录方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginType {
    Weixin,
    WeixinOpenId,
    Qq,
    QqOpenId,
    Unknown,
}

impl Session {
    /// 取某 Cookie 的值（不存在或为空返回 `""`）。
    pub fn cookie(&self, name: &str) -> &str {
        self.cookies
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .unwrap_or("")
    }

    pub fn has_cookie(&self, name: &str) -> bool {
        !self.cookie(name).is_empty()
    }

    /// 设置/替换 Cookie 值（保持既有顺序）。
    pub fn set_cookie(&mut self, name: impl Into<String>, value: impl Into<String>) {
        let name = name.into();
        let value = value.into();
        if let Some(slot) = self.cookies.iter_mut().find(|(k, _)| *k == name) {
            slot.1 = value;
        } else {
            self.cookies.push((name, value));
        }
    }

    /// 拼成 `Cookie: k=v; k=v` 的请求头值。
    pub fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .filter(|(k, v)| !k.is_empty() && !v.is_empty())
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// 登录方式判定（与网页端 `getType()` / SDK `LoginType()` 对齐）。
    pub fn login_type(&self) -> LoginType {
        let wy_uf = self.cookie("wy_uf");
        if wy_uf == "2" && self.has_cookie("weiyun_wx_openid") {
            return LoginType::WeixinOpenId;
        }
        if wy_uf == "2" && self.has_cookie("weiyun_qq_openid") {
            return LoginType::QqOpenId;
        }
        if wy_uf == "1" {
            return LoginType::Weixin;
        }
        if wy_uf.is_empty() || wy_uf == "0" {
            return LoginType::Qq;
        }
        LoginType::Unknown
    }

    /// 请求体里的 `ext_req_head.token_info`。
    ///
    /// 与真机抓包核对：微信 OpenID 登录（`wy_uf=2` + `weiyun_wx_openid`）为
    /// `{"token_type":3,"login_key_type":1540}`。
    pub fn token_info(&self) -> Value {
        match self.login_type() {
            LoginType::WeixinOpenId | LoginType::QqOpenId => {
                json!({"token_type": 3, "login_key_type": 1540})
            }
            LoginType::Weixin => {
                let access = self.cookie("access_token");
                json!({
                    "token_type": 1,
                    "openid": self.cookie("openid"),
                    "open_appid": self.cookie("wy_appid"),
                    "access_token": access,
                    "login_key_type": 192,
                    "login_key_value": access,
                })
            }
            LoginType::Qq => {
                let skey = self.cookie("skey");
                let p_skey = self.cookie("p_skey");
                let key_type = if skey.is_empty() && !p_skey.is_empty() {
                    27
                } else {
                    1
                };
                let key_value = if !skey.is_empty() { skey } else { p_skey };
                json!({
                    "token_type": 0,
                    "login_key_type": key_type,
                    "login_key_value": key_value,
                    "openid": "",
                })
            }
            LoginType::Unknown => json!({}),
        }
    }

    /// 请求头里的 `user_flag`：微信系（含 OpenID）为 1，QQ 为 0（真机抓包确认）。
    pub fn user_flag(&self) -> i64 {
        match self.login_type() {
            LoginType::Weixin | LoginType::WeixinOpenId => 1,
            _ => 0,
        }
    }

    /// 请求头里的 `wx_openid`（真机抓包：OpenID 登录填 `weiyun_wx_openid`）。
    pub fn header_wx_openid(&self) -> String {
        let openid = self.cookie("openid");
        if !openid.is_empty() {
            return openid.to_string();
        }
        self.cookie("weiyun_wx_openid").to_string()
    }

    /// `g_tk` 查询参数：网页端取 `wyctoken`，缺省 `5381`。
    pub fn gtk(&self) -> String {
        let t = self.cookie("wyctoken");
        if t.is_empty() {
            "5381".to_string()
        } else {
            t.to_string()
        }
    }

    /// 是否具备可用的登录态。
    pub fn valid(&self) -> bool {
        let has_ticket = self.has_cookie("wyctoken");
        let has_identity = self.has_cookie("weiyun_wx_openid")
            || self.has_cookie("openid")
            || self.has_cookie("weiyun_wx_access_token")
            || self.has_cookie("access_token")
            || self.has_cookie("p_skey")
            || self.has_cookie("skey");
        has_ticket && has_identity
    }

    /// 从 Cookie 里补 uin（`uin` 或 `uid`）。
    pub fn fill_from_cookies(&mut self) {
        if self.uin.is_empty() {
            let v = self.cookie("uin");
            if !v.is_empty() {
                self.uin = v.to_string();
            } else {
                let v = self.cookie("uid");
                if !v.is_empty() {
                    self.uin = v.to_string();
                }
            }
        }
        if self.user_id.is_empty() && !self.uin.is_empty() {
            self.user_id = self.uin.clone();
        }
    }
}

pub fn session_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SESSION_FILE)
}

pub fn load(data_dir: &Path) -> Session {
    let p = session_path(data_dir);
    std::fs::read_to_string(&p)
        .ok()
        .and_then(|text| serde_json::from_str::<Session>(&text).ok())
        .unwrap_or_default()
}

pub fn save(data_dir: &Path, session: &Session) -> Result<()> {
    std::fs::create_dir_all(data_dir)?;
    let p = session_path(data_dir);
    let text = serde_json::to_string_pretty(session)
        .map_err(|e| Error::other(format!("序列化微云登录态失败：{e}")))?;
    std::fs::write(&p, text)?;
    Ok(())
}

pub fn remove(data_dir: &Path) {
    let p = session_path(data_dir);
    let _ = std::fs::remove_file(p);
}

/// 去掉值两侧成对的引号。
fn unquote(v: &str) -> String {
    let t = v.trim();
    let b = t.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"')
            || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

/// 把 `k=v; k=v` 文本（可带 `Cookie:` 前缀）解析进 `out`。
///
/// 注意：不做事先 URL 解码 —— 微云的 `uid_key`、`wyctoken` 等按原值回传即可，
/// 真实值里可能含 `=`、`+`、`/`，只按第一个 `=` 切分。
pub(crate) fn apply_cookie_text(raw: &str, out: &mut Vec<(String, String)>) -> bool {
    let mut text = raw.trim();
    if let Some(rest) = text.strip_prefix("Cookie:") {
        text = rest.trim();
    } else if let Some(rest) = text.strip_prefix("cookie:") {
        text = rest.trim();
    }
    let mut any = false;
    for part in text.split(';') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let k = k.trim();
        if k.is_empty() || k.contains(' ') || k.contains('\n') {
            continue;
        }
        let v = unquote(v);
        if let Some(slot) = out.iter_mut().find(|(name, _)| name == k) {
            slot.1 = v;
        } else {
            out.push((k.to_string(), v));
        }
        any = true;
    }
    any
}

/// 从 JSON 里提取 Cookie（兼容浏览器登录回传与导出格式）。
fn apply_json(v: &Value, out: &mut Vec<(String, String)>) -> bool {
    let Some(obj) = v.as_object() else {
        return false;
    };
    // 1) {"cookie": "k=v; ..."} / {"cookies_str": ...} / {"cookies": "k=v; ..."}
    for key in ["cookie", "cookies_str", "cookie_str", "raw_cookie", "cookies"] {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            if apply_cookie_text(s, out) {
                return true;
            }
        }
    }
    // 2) {"cookies": [{"name": "...", "value": "..."}]}
    if let Some(arr) = obj.get("cookies").and_then(Value::as_array) {
        let mut any = false;
        for item in arr {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("").trim();
            let value = match item.get("value") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            if name.is_empty() {
                continue;
            }
            if let Some(slot) = out.iter_mut().find(|(k, _)| k == name) {
                slot.1 = value;
            } else {
                out.push((name.to_string(), value));
            }
            any = true;
        }
        if any {
            return true;
        }
    }
    // 3) {"cookies_dict": {"k": "v"}}
    if let Some(dict) = obj.get("cookies_dict").and_then(Value::as_object) {
        let mut any = false;
        for (k, v) in dict {
            let val = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => continue,
            };
            out.push((k.clone(), val));
            any = true;
        }
        if any {
            return true;
        }
    }
    // 4) 直接是 Cookie 名值映射 {"uin": "...", "wyctoken": "...", ...}
    let mut any = false;
    for (k, v) in obj {
        let val = match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => continue,
        };
        out.push((k.clone(), val));
        any = true;
    }
    any
}

/// 解析用户输入的登录文本（Cookie / `Cookie:` 头 / 浏览器回传 JSON / 导出 JSON）。
pub fn parse_login_input(text: &str) -> Result<Session> {
    let raw = text.trim();
    if raw.is_empty() {
        return Err(Error::auth(
            "登录内容为空：请粘贴腾讯微云 Cookie（含 wyctoken），或使用内置浏览器扫码登录",
        ));
    }
    let mut cookies: Vec<(String, String)> = Vec::new();
    if raw.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(raw) {
            let _ = apply_json(&v, &mut cookies);
        }
    }
    if cookies.is_empty() || !cookies.iter().any(|(k, _)| k == "wyctoken") {
        let _ = apply_cookie_text(raw, &mut cookies);
    }
    if cookies.is_empty() {
        return Err(Error::auth(
            "无法从输入中解析腾讯微云登录态：需要 Cookie 文本（含 wyctoken、weiyun_wx_openid 等）",
        ));
    }
    let mut s = Session {
        cookies,
        saved_at: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
        ..Default::default()
    };
    s.fill_from_cookies();
    if !s.has_cookie("wyctoken") {
        return Err(Error::auth(
            "腾讯微云登录 Cookie 缺少 wyctoken：请粘贴完整 Cookie（或使用内置浏览器扫码登录后自动采集）",
        ));
    }
    if !s.valid() {
        return Err(Error::auth(
            "腾讯微云登录 Cookie 缺少身份凭证（weiyun_wx_openid / openid / access_token / p_skey / skey 之一）：请粘贴完整 Cookie，或改用内置浏览器扫码登录",
        ));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wx_openid_cookie() -> String {
        "tgw_l7_route=abc; uin=10001; wy_uf=2; uid=10001; weiyun_wx_openid=o_fake_openid; weiyun_wx_access_token=1_fake_access; weiyun_wx_refresh_token=1_fake_refresh; uid_key=AA==BB+CC/DD; wyctoken=1234567890".to_string()
    }

    #[test]
    fn parse_plain_cookie_text() {
        let s = parse_login_input(&wx_openid_cookie()).unwrap();
        assert_eq!(s.cookie("wyctoken"), "1234567890");
        assert_eq!(s.cookie("weiyun_wx_openid"), "o_fake_openid");
        assert_eq!(s.uin, "10001");
        assert_eq!(s.user_id, "10001");
        assert_eq!(s.login_type(), LoginType::WeixinOpenId);
        assert!(s.valid());
    }

    #[test]
    fn parse_cookie_header_prefix() {
        let text = format!("Cookie: {}", wx_openid_cookie());
        let s = parse_login_input(&text).unwrap();
        assert_eq!(s.cookie("wyctoken"), "1234567890");
        assert_eq!(s.cookie("wy_uf"), "2");
    }

    #[test]
    fn cookie_value_keeps_equals_plus_slash() {
        let s = parse_login_input(&wx_openid_cookie()).unwrap();
        assert_eq!(s.cookie("uid_key"), "AA==BB+CC/DD");
        // 不做事先 URL 解码
        let t = "wyctoken=1; weiyun_wx_openid=o%2Ffake; uin=1";
        let s2 = parse_login_input(t).unwrap();
        assert_eq!(s2.cookie("weiyun_wx_openid"), "o%2Ffake");
    }

    #[test]
    fn parse_json_cookie_field() {
        let text = serde_json::json!({"cookie": wx_openid_cookie(), "note": "browser"}).to_string();
        let s = parse_login_input(&text).unwrap();
        assert_eq!(s.cookie("wyctoken"), "1234567890");
        assert!(s.valid());
    }

    #[test]
    fn parse_json_cookies_array() {
        let text = serde_json::json!({"cookies": [
            {"name": "wyctoken", "value": "1234567890"},
            {"name": "wy_uf", "value": "2"},
            {"name": "weiyun_wx_openid", "value": "o_fake_openid"},
            {"name": "uin", "value": "10001"}
        ]})
        .to_string();
        let s = parse_login_input(&text).unwrap();
        assert_eq!(s.cookie("weiyun_wx_openid"), "o_fake_openid");
        assert_eq!(s.login_type(), LoginType::WeixinOpenId);
        assert!(s.valid());
    }

    #[test]
    fn parse_json_map() {
        let text = r#"{"uin":"10001","wy_uf":"0","skey":"@fake_skey","p_skey":"fake_pskey","wyctoken":"5381"}"#;
        let s = parse_login_input(text).unwrap();
        assert_eq!(s.login_type(), LoginType::Qq);
        assert_eq!(s.cookie("skey"), "@fake_skey");
        assert!(s.valid());
    }

    #[test]
    fn parse_rejects_empty() {
        let e = parse_login_input("   ").unwrap_err();
        assert!(e.is_auth());
    }

    #[test]
    fn parse_rejects_missing_wyctoken() {
        let e = parse_login_input("uin=1; wy_uf=2; weiyun_wx_openid=o_fake").unwrap_err();
        assert!(e.is_auth());
        assert!(format!("{e}").contains("wyctoken"));
    }

    #[test]
    fn parse_rejects_missing_identity() {
        let e = parse_login_input("wyctoken=123; uin=1; wy_uf=2").unwrap_err();
        assert!(e.is_auth());
        assert!(format!("{e}").contains("身份凭证"));
    }

    #[test]
    fn parse_rejects_garbage() {
        let e = parse_login_input("hello world").unwrap_err();
        assert!(e.is_auth());
    }

    #[test]
    fn login_type_variants() {
        let mut s = Session::default();
        assert_eq!(s.login_type(), LoginType::Qq);
        s.set_cookie("wy_uf", "0");
        assert_eq!(s.login_type(), LoginType::Qq);
        s.set_cookie("wy_uf", "1");
        assert_eq!(s.login_type(), LoginType::Weixin);
        s.set_cookie("wy_uf", "2");
        assert_eq!(s.login_type(), LoginType::Unknown);
        s.set_cookie("weiyun_qq_openid", "q");
        assert_eq!(s.login_type(), LoginType::QqOpenId);
        s.set_cookie("weiyun_wx_openid", "w");
        assert_eq!(s.login_type(), LoginType::WeixinOpenId);
    }

    #[test]
    fn token_info_openid() {
        let s = parse_login_input(&wx_openid_cookie()).unwrap();
        assert_eq!(
            s.token_info(),
            json!({"token_type": 3, "login_key_type": 1540})
        );
        assert_eq!(s.user_flag(), 1);
        assert_eq!(s.header_wx_openid(), "o_fake_openid");
        assert_eq!(s.gtk(), "1234567890");
    }

    #[test]
    fn token_info_weixin_and_qq() {
        let mut s = Session::default();
        s.set_cookie("wy_uf", "1");
        s.set_cookie("openid", "o1");
        s.set_cookie("access_token", "at1");
        s.set_cookie("wy_appid", "wxapp");
        let ti = s.token_info();
        assert_eq!(ti["token_type"], 1);
        assert_eq!(ti["login_key_type"], 192);
        assert_eq!(ti["login_key_value"], "at1");
        assert_eq!(ti["open_appid"], "wxapp");
        assert_eq!(s.user_flag(), 1);

        let mut q = Session::default();
        q.set_cookie("skey", "@skey");
        q.set_cookie("p_skey", "pskey");
        let ti = q.token_info();
        assert_eq!(ti["token_type"], 0);
        assert_eq!(ti["login_key_type"], 1);
        assert_eq!(ti["login_key_value"], "@skey");
        assert_eq!(q.user_flag(), 0);
        // 只有 p_skey 时 login_key_type=27
        let mut q2 = Session::default();
        q2.set_cookie("p_skey", "pskey");
        assert_eq!(q2.token_info()["login_key_type"], 27);
    }

    #[test]
    fn gtk_default_5381() {
        let s = Session::default();
        assert_eq!(s.gtk(), "5381");
    }

    #[test]
    fn cookie_header_sorted_by_insertion() {
        let mut s = Session::default();
        s.set_cookie("a", "1");
        s.set_cookie("b", "2");
        assert_eq!(s.cookie_header(), "a=1; b=2");
        s.set_cookie("c", "");
        assert_eq!(s.cookie_header(), "a=1; b=2");
    }

    #[test]
    fn session_save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "wp-weiyun-sess-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let s = parse_login_input(&wx_openid_cookie()).unwrap();
        save(&dir, &s).unwrap();
        let back = load(&dir);
        assert_eq!(back.cookie("wyctoken"), "1234567890");
        assert_eq!(back.cookies.len(), s.cookies.len());
        remove(&dir);
        assert!(load(&dir).cookies.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
