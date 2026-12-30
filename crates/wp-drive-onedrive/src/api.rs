//! OneDrive HTTP 层：Graph API、api.onedrive.com、回收站（SharePoint 风格）端点与令牌刷新。
//!
//! 端点（2026-12 网页版 odsp-web 实测）：
//!
//! * Graph：`https://graph.microsoft.com/v1.0/me`、`/me/drive?$select=…quota`、
//!   `/me/drive/root/children`、`/me/drive/root:/{path}:/children`、`/me/drive/items/{id}` 等；
//! * 下载：`GET /me/drive/items/{id}/content` → `302` 到 `my.microsoftpersonalcontent.com/...`
//!   的 `tempauth` 预签名地址（约 1 小时，支持 Range/206，无需再带 Authorization）；
//! * 回收站（需 OneDrive 隐式令牌 `EwAo…`，Graph token 会 401）：
//!   `GET https://my.microsoftpersonalcontent.com/_api/v2.1/drives/{drive}/root?select=sharepointIds`
//!   取 `siteId`/`webId`，再 `GET/POST …/sites/my.microsoftpersonalcontent.com,{siteId},{webId}/recyclebin/items`；
//! * 令牌刷新：`login.microsoftonline.com/<consumer tenant>/oauth2/v2.0/token`（见 [`crate::session`]）。

use crate::session::{self, Session, TokenKind};
use percent_encoding::{utf8_percent_encode, AsciiSet, CONTROLS};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use wp_core::{Error, Result};

/// 网页端 UA（与内置登录浏览器一致，降低风控概率）。
pub const WEB_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";

pub const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";
/// OneDrive 旧式 API（分享/部分只读接口；文件读写走 Graph）。
#[allow(dead_code)]
pub const ONEDRIVE_API_BASE: &str = "https://api.onedrive.com/v2.1";
/// 回收站所在宿主（SharePoint 风格 `_api/v2.1`）。
pub const MPC_BASE: &str = "https://my.microsoftpersonalcontent.com/_api/v2.1";
/// 回收站站点标题（固定）。
pub const MPC_SITE_HOST: &str = "my.microsoftpersonalcontent.com";

/// 路径段编码保留字符：仅 unreserved（`A-Z a-z 0-9 - . _ ~`）。
const PATH_SEG: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// 查询参数（search 关键字等）编码集合：在路径段基础上再编码单引号。
const QUERY: &AsciiSet = &PATH_SEG.add(b'\'');

/// 编码逻辑路径为 Graph 路径寻址片段（逐段 percent-encode，保留 `/` 分隔）。
///
/// 例：`/我的 文档/a#b.txt` → `%E6%88%91%E7%9A%84%20%E6%96%87%E6%A1%A3/a%23b.txt`。
pub fn encode_path(path: &str) -> String {
    wp_core::util::norm_path(path)
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| utf8_percent_encode(s, PATH_SEG).to_string())
        .collect::<Vec<_>>()
        .join("/")
}

/// 条目元数据 URL：`/me/drive/root`（根）或 `/me/drive/root:/{path}`。
pub fn graph_item_url(path: &str) -> String {
    let p = wp_core::util::norm_path(path);
    if p == "/" {
        format!("{GRAPH_BASE}/me/drive/root")
    } else {
        format!("{GRAPH_BASE}/me/drive/root:/{}", encode_path(&p))
    }
}

/// 子项列表 URL：`/me/drive/root/children`（根）或 `/me/drive/root:/{path}:/children`。
pub fn graph_children_url(path: &str) -> String {
    let p = wp_core::util::norm_path(path);
    if p == "/" {
        format!("{GRAPH_BASE}/me/drive/root/children")
    } else {
        format!("{GRAPH_BASE}/me/drive/root:/{}:/children", encode_path(&p))
    }
}

/// 按 item id 访问：`/me/drive/items/{id}`。
pub fn graph_item_id_url(id: &str) -> String {
    format!("{GRAPH_BASE}/me/drive/items/{}", encode_path(id))
}

/// 按 item id 访问子项 / 动作：`/me/drive/items/{id}/{action}`。
pub fn graph_item_action_url(id: &str, action: &str) -> String {
    format!(
        "{GRAPH_BASE}/me/drive/items/{}/{}",
        encode_path(id),
        action
    )
}

/// 根条目元数据（取 root id 用）。
pub fn graph_root_url() -> String {
    format!("{GRAPH_BASE}/me/drive/root")
}

/// 搜索 URL：根目录全盘搜索，或限定目录（`/me/drive/items/{id}/search(q='…')`）。
pub fn search_url(dir_id: Option<&str>, keyword: &str) -> String {
    let q = utf8_percent_encode(keyword, QUERY).to_string();
    match dir_id {
        Some(id) if !id.is_empty() => format!(
            "{GRAPH_BASE}/me/drive/items/{}/search(q='{q}')",
            encode_path(id)
        ),
        _ => format!("{GRAPH_BASE}/me/drive/root/search(q='{q}')"),
    }
}

/// 回收站条目列表 URL（需 OneDrive 隐式令牌）。
pub fn recycle_items_url(site_id: &str, web_id: &str) -> String {
    format!(
        "{MPC_BASE}/sites/{MPC_SITE_HOST},{site_id},{web_id}/recyclebin/items"
    )
}

/// 取 `sharepointIds`（回收站 siteId/webId 来源）的 URL。
pub fn site_ids_url(drive_id: &str) -> String {
    format!(
        "{MPC_BASE}/drives/{}/root?select=sharepointIds",
        drive_id.to_ascii_lowercase()
    )
}

/// 从错误响应体里提取 `error.code` / `error.message`（兼容 Graph / SharePoint / OAuth 三种形状）。
pub fn error_detail(body: &str) -> (String, String) {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let code = v
        .pointer("/error/code")
        .and_then(Value::as_str)
        .or_else(|| v.pointer("/error/innerError/code").and_then(Value::as_str))
        .or_else(|| v.get("error").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let msg = v
        .pointer("/error/message")
        .and_then(Value::as_str)
        .or_else(|| v.get("error_description").and_then(Value::as_str))
        .or_else(|| v.get("message").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let msg = if msg.is_empty() {
        body.chars().take(200).collect()
    } else {
        msg.chars().take(240).collect()
    };
    (code, msg)
}

/// HTTP 状态 + 响应体 → `wp_core::Error` 的统一映射（纯函数，可单测）。
pub fn map_error(status: u16, body: &str) -> Error {
    let (code, msg) = error_detail(body);
    let tag = if code.is_empty() {
        String::new()
    } else {
        format!("[{code}] ")
    };
    match status {
        401 => Error::auth(format!(
            "OneDrive 登录已失效（HTTP 401 {tag}）：{msg}；请用内置浏览器重新登录"
        )),
        404 => Error::not_found(format!("OneDrive 不存在（HTTP 404 {tag}）：{msg}")),
        409 => Error::server(409, format!("{tag}{msg}（同名冲突）")),
        429 => Error::network(format!("OneDrive 限流（HTTP 429 {tag}）：{msg}，请稍后重试")),
        500..=599 => Error::network(format!("OneDrive 服务端异常（HTTP {status} {tag}）：{msg}")),
        _ => Error::server(status as i64, format!("{tag}{msg}")),
    }
}

/// 判断 409 是否「同名已存在」。
pub fn is_conflict(e: &Error) -> bool {
    matches!(e, Error::Server { code: 409, .. })
}

/// 判断是否 404。
pub fn is_not_found(e: &Error) -> bool {
    matches!(e, Error::NotFound(_))
}

/// OneDrive 适配器 API 客户端（线程安全；会话与刷新锁内置）。
pub struct Api {
    pub data_dir: PathBuf,
    /// 普通 API 请求（不跟随重定向，便于拿 302 Location）。
    pub http: reqwest::Client,
    /// 下载客户端（跟随重定向，无总超时）。
    pub dl_http: reqwest::Client,
    session: Mutex<Session>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl Api {
    /// 构造并加载已保存的会话。
    pub fn new(
        data_dir: PathBuf,
        http: reqwest::Client,
        dl_http: reqwest::Client,
    ) -> Self {
        let s = session::load(&data_dir).unwrap_or_default();
        Self {
            data_dir,
            http,
            dl_http,
            session: Mutex::new(s),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 当前会话快照。
    pub fn snapshot(&self) -> Session {
        self.session
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 替换并持久化会话。
    pub fn replace_session(&self, s: Session) -> Result<()> {
        session::save(&self.data_dir, &s)?;
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = s;
        Ok(())
    }

    /// 清空本地会话（退出登录，不动云端）。
    pub fn clear(&self) -> Result<()> {
        session::remove(&self.data_dir);
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Session::default();
        Ok(())
    }

    /// 合并更新会话元数据（账号/容量信息等）并持久化。
    pub fn update_meta<F: FnOnce(&mut Session)>(&self, f: F) -> Result<()> {
        let s = {
            let mut guard = self.session.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut guard);
            guard.clone()
        };
        session::save(&self.data_dir, &s)
    }

    /// 取得指定类型的可用令牌；必要时自动刷新。
    async fn ensure_token(&self, kind: TokenKind) -> Result<String> {
        let now = session::current_ts();
        let s = self.snapshot();
        match kind {
            TokenKind::Graph => {
                if !s.has_graph() {
                    return Err(Error::auth(
                        "OneDrive 未登录：请使用内置浏览器登录，或粘贴登录 JSON（access_token / refresh_token）",
                    ));
                }
                if s.needs_graph_refresh(now) && !s.refresh_token.trim().is_empty() {
                    if let Err(e) = self.refresh(None).await {
                        wp_core::log_warn!("OneDrive", "刷新令牌失败，继续使用旧 access_token：{e}");
                    }
                }
                let s2 = self.snapshot();
                if s2.access_token.trim().is_empty() {
                    return Err(Error::auth(
                        "OneDrive 没有可用的 access_token（refresh_token 刷新失败），请重新登录",
                    ));
                }
                Ok(s2.access_token)
            }
            TokenKind::OneDrive => {
                if s.onedrive_token.trim().is_empty() {
                    if s.refresh_token.trim().is_empty() {
                        return Err(Error::auth(
                            "OneDrive 未取得回收站令牌（onedrive_implicit.access）；请重新用内置浏览器登录",
                        ));
                    }
                    self.refresh(Some(TokenKind::OneDrive)).await?;
                } else if s.needs_onedrive_refresh(now) && !s.refresh_token.trim().is_empty() {
                    if let Err(e) = self.refresh(Some(TokenKind::OneDrive)).await {
                        wp_core::log_warn!("OneDrive", "刷新回收站令牌失败：{e}");
                    }
                }
                let s2 = self.snapshot();
                if s2.onedrive_token.trim().is_empty() {
                    return Err(Error::auth(
                        "OneDrive 没有可用的回收站令牌，请重新用内置浏览器登录",
                    ));
                }
                Ok(s2.onedrive_token)
            }
        }
    }

    /// 取指定类型的可用令牌（必要时自动刷新；供上传等自定义请求使用）。
    pub async fn token(&self, kind: TokenKind) -> Result<String> {
        self.ensure_token(kind).await
    }

    /// 用 refresh_token 换取新令牌；`kind=None` 时两份都刷新，`Some(k)` 强制刷新该份。
    pub async fn refresh(&self, kind: Option<TokenKind>) -> Result<()> {
        let _guard = self.refresh_lock.lock().await;
        let now = session::current_ts();
        let mut s = self.snapshot();
        if s.refresh_token.trim().is_empty() {
            return Err(Error::auth(
                "OneDrive 令牌已过期且没有 refresh_token，请用内置浏览器重新登录",
            ));
        }
        let want_graph = kind != Some(TokenKind::OneDrive);
        let want_od = kind != Some(TokenKind::Graph);
        if !want_graph && !want_od {
            return Ok(());
        }
        if want_graph {
            let resp = self
                .token_request(session::GRAPH_SCOPE, &s.refresh_token, &s.client_id)
                .await?;
            session::apply_token_response(&mut s, TokenKind::Graph, &resp, now)?;
        }
        let mut od_err: Option<Error> = None;
        if want_od {
            match self
                .token_request(session::ONEDRIVE_SCOPE, &s.refresh_token, &s.client_id)
                .await
            {
                Ok(resp) => {
                    if let Err(e) =
                        session::apply_token_response(&mut s, TokenKind::OneDrive, &resp, now)
                    {
                        od_err = Some(e);
                    }
                }
                Err(e) => od_err = Some(e),
            }
        }
        s.saved_at = session::now_text();
        self.replace_session(s)?;
        if let Some(e) = od_err {
            if kind == Some(TokenKind::OneDrive) {
                return Err(e);
            }
            wp_core::log_warn!(
                "OneDrive",
                "刷新 OneDrive 隐式令牌失败（回收站功能可能暂不可用）：{e}"
            );
        }
        Ok(())
    }

    /// 调令牌端点（纯 HTTP；错误映射为 Auth/Network）。
    async fn token_request(
        &self,
        scope: &str,
        refresh_token: &str,
        client_id: &str,
    ) -> Result<Value> {
        let form = session::token_form(scope, refresh_token, client_id);
        let resp = self
            .http
            .post(session::TOKEN_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Origin", "https://onedrive.live.com")
            .header("Referer", "https://onedrive.live.com/")
            .body(form)
            .send()
            .await
            .map_err(wp_net::client::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let has_token = v
            .get("access_token")
            .and_then(Value::as_str)
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        if status >= 400 || !has_token {
            let (code, msg) = error_detail(&text);
            let desc = msg.chars().take(160).collect::<String>();
            if status == 400 || code == "invalid_grant" || code == "interaction_required" {
                return Err(Error::auth(format!(
                    "OneDrive 登录已失效（{}），请重新用内置浏览器登录：{}",
                    if code.is_empty() { "令牌刷新失败" } else { code.as_str() },
                    desc
                )));
            }
            return Err(Error::network(format!(
                "刷新 OneDrive 令牌失败（HTTP {status} {code}）：{desc}"
            )));
        }
        Ok(v)
    }

    /// 发一次带 Bearer 的请求；401 时（允许时）刷新一次并重试。
    ///
    /// 返回 `(状态码, Location 头, 响应文本)`；不把非 2xx 当错误（调用方决定）。
    pub async fn raw(
        &self,
        kind: TokenKind,
        method: &str,
        url: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Option<String>, String)> {
        let m = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|e| Error::other(format!("非法 HTTP 方法 {method}：{e}")))?;
        let mut refreshed = false;
        loop {
            let token = self.ensure_token(kind).await?;
            let mut rb = self
                .http
                .request(m.clone(), url)
                .header("Accept", "application/json")
                .header("Origin", "https://onedrive.live.com")
                .header("Referer", "https://onedrive.live.com/")
                .bearer_auth(&token);
            if let Some(b) = body {
                rb = rb
                    .header("Content-Type", "application/json")
                    .body(serde_json::to_vec(b).map_err(|e| Error::other(e.to_string()))?);
            }
            let resp = rb.send().await.map_err(wp_net::client::net_err)?;
            let status = resp.status().as_u16();
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let text = resp.text().await.unwrap_or_default();
            if status == 401 && !refreshed {
                refreshed = true;
                wp_core::log_debug!("OneDrive", "API 返回 401，尝试刷新令牌后重试");
                self.refresh(Some(kind)).await?;
                continue;
            }
            return Ok((status, loc, text));
        }
    }

    /// 发请求并解析 JSON（非 2xx 映射为错误；空响应返回 `{}`）。
    pub async fn json(
        &self,
        kind: TokenKind,
        method: &str,
        url: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let (status, _loc, text) = self.raw(kind, method, url, body).await?;
        if status >= 400 {
            return Err(map_error(status, &text));
        }
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        wp_net::client::parse_json_text(&text)
    }

    /// Graph GET/POST/PATCH/DELETE → JSON。
    pub async fn graph(
        &self,
        method: &str,
        url: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        self.json(TokenKind::Graph, method, url, body).await
    }

    /// 回收站 / api.onedrive.com 请求 → JSON（用 OneDrive 隐式令牌）。
    pub async fn onedrive(
        &self,
        method: &str,
        url: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        self.json(TokenKind::OneDrive, method, url, body).await
    }
}

/// 取当前会话里的 `drive_id`；空时向 Graph 查询并写回（用于 copy 的 parentReference）。
pub async fn ensure_drive_id(api: &Api) -> Result<String> {
    let s = api.snapshot();
    if !s.drive_id.trim().is_empty() {
        return Ok(s.drive_id);
    }
    let v = api
        .graph("GET", &format!("{GRAPH_BASE}/me/drive?$select=id"), None)
        .await?;
    let id = v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    if id.is_empty() {
        return Err(Error::other("OneDrive：无法取得 drive id"));
    }
    let id2 = id.clone();
    api.update_meta(|s| s.drive_id = id2)?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_path_encodes_chinese_space_and_hash() {
        let e = encode_path("/我的 文档/a#b.txt");
        assert_eq!(e, "%E6%88%91%E7%9A%84%20%E6%96%87%E6%A1%A3/a%23b.txt");
        assert!(!e.starts_with('/'), "不应有前导斜杠");
        assert!(e.contains('/'), "段间保留 /");
        assert_eq!(encode_path("a/b"), "a/b");
    }

    #[test]
    fn encode_path_keeps_unreserved() {
        assert_eq!(encode_path("/a-b_c.d~e"), "a-b_c.d~e");
        assert_eq!(encode_path("A B"), "A%20B");
    }

    #[test]
    fn encode_path_strips_and_normalizes() {
        assert_eq!(encode_path("/"), "");
        assert_eq!(encode_path(""), "");
        assert_eq!(encode_path("//a//b/"), "a/b");
    }

    #[test]
    fn graph_item_url_shapes() {
        assert_eq!(graph_item_url("/"), "https://graph.microsoft.com/v1.0/me/drive/root");
        assert_eq!(
            graph_item_url("/教程/a b.txt"),
            "https://graph.microsoft.com/v1.0/me/drive/root:/%E6%95%99%E7%A8%8B/a%20b.txt"
        );
    }

    #[test]
    fn graph_children_url_shapes() {
        assert_eq!(
            graph_children_url("/"),
            "https://graph.microsoft.com/v1.0/me/drive/root/children"
        );
        assert_eq!(
            graph_children_url("教程"),
            "https://graph.microsoft.com/v1.0/me/drive/root:/%E6%95%99%E7%A8%8B:/children"
        );
    }

    #[test]
    fn graph_item_id_url_keeps_bang() {
        let u = graph_item_id_url("F0A1B2C3D4E5F607!s00000001");
        assert_eq!(
            u,
            "https://graph.microsoft.com/v1.0/me/drive/items/F0A1B2C3D4E5F607!s00000001"
        );
    }

    #[test]
    fn graph_item_action_url_shapes() {
        assert_eq!(
            graph_item_action_url("ID!1", "content"),
            "https://graph.microsoft.com/v1.0/me/drive/items/ID!1/content"
        );
        assert_eq!(
            graph_item_action_url("ID!1", "copy"),
            "https://graph.microsoft.com/v1.0/me/drive/items/ID!1/copy"
        );
    }

    #[test]
    fn search_url_root_and_scoped() {
        assert_eq!(
            search_url(None, "报告"),
            "https://graph.microsoft.com/v1.0/me/drive/root/search(q='%E6%8A%A5%E5%91%8A')"
        );
        let u = search_url(Some("F0A1!1"), "a'b");
        assert_eq!(
            u,
            "https://graph.microsoft.com/v1.0/me/drive/items/F0A1!1/search(q='a%27b')"
        );
    }

    #[test]
    fn recycle_urls() {
        let u = recycle_items_url("site-1", "web-2");
        assert_eq!(
            u,
            "https://my.microsoftpersonalcontent.com/_api/v2.1/sites/my.microsoftpersonalcontent.com,site-1,web-2/recyclebin/items"
        );
        assert_eq!(
            site_ids_url("0F0A1B2C3D4E5F607"),
            "https://my.microsoftpersonalcontent.com/_api/v2.1/drives/f0a1b2c3d4e5f607/root?select=sharepointIds"
        );
    }

    #[test]
    fn error_detail_graph_shape() {
        let (code, msg) = error_detail(
            r#"{"error":{"code":"itemNotFound","message":"The resource could not be found."}}"#,
        );
        assert_eq!(code, "itemNotFound");
        assert_eq!(msg, "The resource could not be found.");
    }

    #[test]
    fn error_detail_sharepoint_shape() {
        let (code, msg) = error_detail(
            r#"{"error":{"code":"invalidRequest","innerError":{"code":"apiNotFound"},"message":"API not found"}}"#,
        );
        assert_eq!(code, "invalidRequest");
        assert_eq!(msg, "API not found");
    }

    #[test]
    fn error_detail_oauth_shape() {
        let (code, msg) = error_detail(
            r#"{"error":"invalid_grant","error_description":"AADSTS70000: bad"}"#,
        );
        assert_eq!(code, "invalid_grant");
        assert!(msg.contains("AADSTS70000"));
        let (c2, m2) = error_detail("plain text failure");
        assert!(c2.is_empty());
        assert_eq!(m2, "plain text failure");
    }

    #[test]
    fn map_error_statuses() {
        let e = map_error(401, r#"{"error":{"code":"InvalidAuthenticationToken","message":"bad"}}"#);
        assert!(e.is_auth(), "401 应为 Auth：{e}");
        let e = map_error(404, r#"{"error":{"code":"itemNotFound","message":"nope"}}"#);
        assert!(is_not_found(&e), "404 应为 NotFound：{e}");
        let e = map_error(409, r#"{"error":{"code":"nameAlreadyExists","message":"exists"}}"#);
        assert!(is_conflict(&e), "409 应为冲突：{e}");
        let e = map_error(429, "slow down");
        assert!(matches!(e, Error::Network(_)), "429 应可重试：{e}");
        let e = map_error(503, "unavailable");
        assert!(matches!(e, Error::Network(_)));
        let e = map_error(400, r#"{"error":{"code":"invalidRequest","message":"bad arg"}}"#);
        assert!(matches!(e, Error::Server { code: 400, .. }));
    }

    #[test]
    fn map_error_truncates_long_body() {
        let body = "x".repeat(1000);
        let e = map_error(500, &body);
        assert!(e.to_string().chars().count() < 300);
    }
}
