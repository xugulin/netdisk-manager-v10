//! 城通网盘协议层（`api.ctfile.com/home/*`）。
//!
//! 逆向自网页端 `drive.ctfile.com` bundle（`assets/index-C2otZ7Jl.js`，2026-12 版本）
//! 与内置浏览器真机抓包：
//!
//! * 鉴权：Cookie `ctfile_session`（HttpOnly，刷新令牌）+ 短期 `Authorization: Bearer`
//!   （`/home/user/auth/refresh-token` 换取，900 秒）；两者都带在 `/home/*` 请求上；
//! * 包络：`{code:200, message, message_key, data}`；`code=429` 为操作频率限制
//!   （`retry_after` 秒），`upgrade_required:true` 表示会员专属功能（如复制）；
//! * 文件：`/home/file/browse/list|meta|find-by-path|folder-tree|stream|direct-link`、
//!   `/home/file/manage/create-folder|rename|move|copy|delete`，
//!   写操作可能进入后台队列（`job_id`），用 `/home/file/bulk/status` 轮询；
//! * 上传：`/home/file/manage/upload` 取 `uploadUrl` → `PUT upload.ctfile.com/...`，
//!   `checksum` = 文件前 1,000,000 字节的 MD5，`hash` = md5(checksum\0size\0task_id)；
//! * 下载：`create-download-auth` → 公开 `download-list` 取每文件 `download_sign` →
//!   公开 `fetch-url-direct` 换真实下载 URL（支持 Range/206）；
//! * 回收站：`/home/file/trash/list|restore|delete|empty`；
//! * 分享：`/home/file/share/create-individual-links`（逐文件链接，同一提取码）。

use crate::session::{self, Session};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use wp_core::{Error, Result};

/// 城通 API 基址。
pub(crate) const API_BASE: &str = "https://api.ctfile.com";
/// 网盘网页端（Origin/Referer 校验用）。
pub(crate) const WEB_ORIGIN: &str = "https://drive.ctfile.com";
/// 网页端 UA（与抓包一致）。
pub(crate) const WEB_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";
/// 上传 `checksum` 覆盖的文件头长度（与网页端 `Rs=1e6` 一致）。
pub(crate) const CHECKSUM_PREFIX: u64 = 1_000_000;
/// 默认分片大小：网页端为 128 MiB；适配器用 8 MiB 以便进度/取消更平滑。
pub(crate) const DEFAULT_CHUNK: u64 = 8 * 1024 * 1024;

/// 当前 Unix 秒。
pub(crate) fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// JSON 值 → 字符串（数字/布尔转文本，null/缺失 → 空串）。
pub(crate) fn vstr(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// JSON 值 → i64（兼容数字字符串）。
pub(crate) fn vint(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// JSON 值 → u64。
pub(crate) fn vuint(v: Option<&Value>) -> u64 {
    let n = vint(v);
    if n < 0 {
        0
    } else {
        n as u64
    }
}

/// 截取文本片段用于报错（避免日志过长）。
pub(crate) fn snippet(text: &str) -> String {
    let t = text.trim();
    if t.chars().count() <= 220 {
        t.to_string()
    } else {
        let head: String = t.chars().take(220).collect();
        format!("{head}…")
    }
}

/// 十六进制 MD5。
pub(crate) fn md5_hex(data: &[u8]) -> String {
    use md5::{Digest, Md5};
    let mut h = Md5::new();
    h.update(data);
    format!("{:x}", h.finalize())
}

/// 计算上传 `checksum`：文件前 1,000,000 字节的 MD5（空文件 → md5("")）。
pub(crate) fn md5_file_prefix(path: &std::path::Path) -> Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut buf = vec![0u8; CHECKSUM_PREFIX as usize];
    let mut filled = 0usize;
    loop {
        let n = f.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
        if filled >= buf.len() {
            break;
        }
    }
    Ok(md5_hex(&buf[..filled]))
}

/// 每片 PUT 的 `hash` 参数：`md5(checksum + "\0" + size + "\0" + task_id)`。
pub(crate) fn upload_hash(checksum: &str, size: u64, task_id: &str) -> String {
    md5_hex(format!("{checksum}\0{size}\0{task_id}").as_bytes())
}

/// 生成上传任务 id（`up-<base36 毫秒>-<计数器>`）。
pub(crate) fn new_upload_task_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1);
    let mut n = ms;
    let mut s = String::new();
    const ALPHA: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        s.push('0');
    }
    while n > 0 {
        s.insert(0, ALPHA[(n % 36) as usize] as char);
        n /= 36;
    }
    use rand::Rng;
    let c: u32 = rand::thread_rng().gen_range(0..1_000_000);
    format!("up-{s}-{c}")
}

/// 从 URL 查询串取参数（简单解析，不做完整 URL 解码）。
pub(crate) fn url_query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    for part in q.split('&') {
        let (k, v) = part.split_once('=')?;
        if k == key {
            return Some(v.to_string());
        }
    }
    None
}

/// 会员专属功能提示文案（`upgrade_required` 的 feedback 结构）。
fn feedback_message(root: &Value) -> String {
    let fb = root.get("feedback");
    if let Some(fb) = fb {
        for ptr in [
            "/description/fallback/zh-Hans",
            "/detail/fallback/zh-Hans",
            "/description/fallback/en",
            "/detail/fallback/en",
        ] {
            let s = vstr(fb.pointer(ptr));
            if !s.is_empty() {
                return s;
            }
        }
    }
    let m = vstr(root.get("message"));
    if !m.is_empty() {
        m
    } else {
        "该操作仅限城通会员".to_string()
    }
}

/// 根响应 → 统一错误。
pub(crate) fn root_error(root: &Value, status: u16) -> Error {
    let code = vint(root.get("code"));
    let msg = {
        let a = vstr(root.get("msg"));
        if a.is_empty() {
            vstr(root.get("message"))
        } else {
            a
        }
    };
    let key = vstr(root.get("message_key"));
    if root.get("upgrade_required").and_then(Value::as_bool) == Some(true) {
        return Error::unsupported(format!(
            "城通会员专属功能：{}",
            feedback_message(root)
        ));
    }
    let code = if code != 0 { code } else { status as i64 };
    match code {
        401 => Error::auth(format!(
            "城通登录态已失效（401：{msg}）。请重新用内置浏览器登录，或在「Cookie」页粘贴新的 Cookie。"
        )),
        403 => {
            if msg.contains("会员")
                || msg.contains("VIP")
                || key.contains("membership")
                || key.contains("vip")
            {
                Error::unsupported(format!("城通会员专属功能：{msg}"))
            } else {
                Error::other(format!("城通无权访问（403：{msg}）"))
            }
        }
        404 => Error::not_found(format!("城通资源不存在（404：{msg}）")),
        405 => Error::unsupported(format!("城通接口不支持该操作（405：{msg}）")),
        429 => Error::server(429, format!("城通操作过于频繁（429：{msg}）")),
        500..=599 => Error::server(code, format!("城通服务端错误（{code}：{msg}）")),
        _ => Error::other(format!("城通接口错误（{code}：{msg}）")),
    }
}

/// 把刷新/账号接口返回的 `user` 对象合并进会话。
pub(crate) fn apply_user(s: &mut Session, u: &Value) {
    let username = vstr(u.get("username"));
    let email = vstr(u.get("email"));
    let phone = vstr(u.get("phone"));
    let account = if !email.is_empty() {
        email
    } else if !phone.is_empty() {
        phone
    } else {
        username.clone()
    };
    if !account.is_empty() {
        s.user_name = account.clone();
        s.display_name = session::mask_account(&account);
    } else if !username.is_empty() {
        s.user_name = username.clone();
        s.display_name = username;
    }
    let uid = vstr(u.get("userid"));
    if !uid.is_empty() {
        s.user_id = uid;
    }
}

/// 协议客户端（会话 + 请求）。
pub(crate) struct Api {
    pub(crate) data_dir: PathBuf,
    pub(crate) http: reqwest::Client,
    pub(crate) session: Mutex<Session>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl Api {
    pub(crate) fn new(data_dir: PathBuf, http: reqwest::Client) -> Self {
        let session = session::load(&data_dir);
        Self {
            data_dir,
            http,
            session: Mutex::new(session),
            refresh_lock: tokio::sync::Mutex::new(()),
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

    /// 只更新内存/磁盘里的容量缓存与工作空间。
    pub(crate) fn update_usage(&self, used: u64, total: u64, workspace_id: u64, name: &str) {
        let mut g = self.session.lock().unwrap_or_else(|e| e.into_inner());
        g.used_space = used;
        g.total_space = total;
        if workspace_id > 0 {
            g.workspace_id = workspace_id;
        }
        if !name.is_empty() {
            g.workspace_name = name.to_string();
        }
        let _ = session::save(&self.data_dir, &g);
    }

    /// 退出登录：清内存 + 删本地文件（不动云端）。
    pub(crate) fn clear(&self) -> Result<()> {
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Session::default();
        session::remove(&self.data_dir);
        Ok(())
    }

    fn base_request(&self, url: &str) -> reqwest::RequestBuilder {
        self.http
            .post(url)
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .header("Origin", WEB_ORIGIN)
            .header("Referer", format!("{WEB_ORIGIN}/"))
            .header("User-Agent", WEB_UA)
    }

    /// 刷新访问令牌（加锁；single-flight）。请求带 Cookie（含 `ctfile_session`）。
    async fn refresh_locked(&self) -> Result<Session> {
        let s = self.snapshot();
        if s.cookie.is_empty() && s.refresh_token.is_empty() {
            return Err(Error::auth(
                "城通未登录：缺少 ctfile_session，请重新用内置浏览器登录或导入 Cookie",
            ));
        }
        let cookie = if !s.cookie.contains("ctfile_session=") && !s.refresh_token.is_empty() {
            let extra = if s.cookie.is_empty() {
                format!("ctfile_session={}", s.refresh_token)
            } else {
                format!("ctfile_session={}; {}", s.refresh_token, s.cookie)
            };
            extra
        } else {
            s.cookie.clone()
        };
        let url = format!("{API_BASE}/home/user/auth/refresh-token");
        let resp = self
            .base_request(&url)
            .header("Cookie", &cookie)
            .json(&json!({"rotate_token": false}))
            .send()
            .await
            .map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(wp_net::net_err)?;
        let root: Value = serde_json::from_str(&text).map_err(|_| {
            Error::server(
                status as i64,
                format!("城通刷新令牌返回非 JSON（HTTP {status}）：{}", snippet(&text)),
            )
        })?;
        let code = vint(root.get("code"));
        if code != 200 || status >= 400 {
            let mut e = root_error(&root, status);
            if matches!(e, Error::Other(_)) {
                e = Error::auth(format!(
                    "城通登录态已失效，无法刷新访问令牌：{}",
                    snippet(&text)
                ));
            }
            return Err(e);
        }
        let data = root.get("data").cloned().unwrap_or(Value::Null);
        let token = vstr(data.get("token"));
        if token.is_empty() {
            return Err(Error::server(502, "城通刷新令牌成功但未返回 token"));
        }
        let mut new = s.clone();
        new.access_token = token;
        let expires = vint(data.get("expires_in"));
        new.token_expires_at = now_ts() + expires.max(60) - 30;
        let rt = vstr(data.get("refresh_token"));
        if !rt.is_empty() && rt != new.refresh_token {
            new.refresh_token = rt.clone();
            new.cookie = session::set_cookie_value(&new.cookie, "ctfile_session", &rt);
        }
        if new.cookie.is_empty() {
            new.cookie = format!("ctfile_session={}", new.refresh_token);
        }
        if let Some(u) = data.get("user") {
            apply_user(&mut new, u);
        }
        let uid = vstr(data.get("userid"));
        if !uid.is_empty() {
            new.user_id = uid;
        }
        self.replace_session(new.clone())?;
        Ok(new)
    }

    /// 取得可用访问令牌（过期或缺失时自动刷新）。
    pub(crate) async fn ensure_token(&self) -> Result<String> {
        let s = self.snapshot();
        if !s.access_token.is_empty() && s.token_expires_at > now_ts() + 20 {
            return Ok(s.access_token);
        }
        let _g = self.refresh_lock.lock().await;
        let s = self.snapshot();
        if !s.access_token.is_empty() && s.token_expires_at > now_ts() + 20 {
            return Ok(s.access_token);
        }
        let s = self.refresh_locked().await?;
        Ok(s.access_token)
    }

    /// 带鉴权的 POST（`/home/*`），返回完整根对象（`code`/`data`/…）。
    ///
    /// 自动处理：令牌过期刷新、401 重试一次、429（`retry_after`）重试两次。
    pub(crate) async fn post(&self, ep: &str, body: &Value) -> Result<Value> {
        let url = format!("{API_BASE}{ep}");
        let mut refreshed = false;
        let mut rate_retries = 0u32;
        loop {
            let token = self.ensure_token().await?;
            let s = self.snapshot();
            let mut req = self.base_request(&url).json(body);
            if !s.cookie.is_empty() {
                req = req.header("Cookie", &s.cookie);
            }
            if !token.is_empty() {
                req = req.header("Authorization", format!("Bearer {token}"));
            }
            let resp = req.send().await.map_err(wp_net::net_err)?;
            let status = resp.status().as_u16();
            let text = resp.text().await.map_err(wp_net::net_err)?;
            let root: Value = serde_json::from_str(&text).map_err(|_| {
                Error::server(
                    status as i64,
                    format!("城通接口返回非 JSON（HTTP {status}）：{}", snippet(&text)),
                )
            })?;
            let code = vint(root.get("code"));
            if (code == 401 || status == 401) && !refreshed {
                refreshed = true;
                // 令牌失效：强制刷新后重试一次；刷新失败直接返回鉴权错误。
                let s2 = self.snapshot();
                if s2.refresh_token.is_empty() && s2.cookie.is_empty() {
                    return Err(Error::auth(
                        "城通登录态已失效，请重新用内置浏览器登录或导入 Cookie",
                    ));
                }
                let _g = self.refresh_lock.lock().await;
                let cur = self.snapshot();
                // 若别的任务已刷新出新令牌，直接用新令牌重试。
                if cur.access_token == token {
                    self.refresh_locked().await?;
                }
                continue;
            }
            if code == 429 && rate_retries < 2 {
                rate_retries += 1;
                let wait = vint(root.get("retry_after")).clamp(1, 5) as u64;
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            if code == 200 && status < 400 {
                return Ok(root);
            }
            return Err(root_error(&root, status));
        }
    }

    /// 公开 POST（不携带 Cookie / Bearer）：`download-list`、`fetch-url-direct`。
    pub(crate) async fn post_public(&self, ep: &str, body: &Value) -> Result<Value> {
        let url = format!("{API_BASE}{ep}");
        let resp = self.base_request(&url).json(body).send().await.map_err(wp_net::net_err)?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(wp_net::net_err)?;
        let root: Value = serde_json::from_str(&text).map_err(|_| {
            Error::server(
                status as i64,
                format!("城通公开接口返回非 JSON（HTTP {status}）：{}", snippet(&text)),
            )
        })?;
        let code = vint(root.get("code"));
        if code == 200 && status < 400 {
            return Ok(root);
        }
        Err(root_error(&root, status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        // 中文按 UTF-8 字节：md5("城通".getBytes("UTF-8"))
        assert_eq!(md5_hex("城通".as_bytes()), "c3f79b49ec16cc17da10a7dddbe65775");
    }

    #[test]
    fn upload_hash_matches_js_formula() {
        // 与网页端一致：md5(checksum + "\0" + String(size) + "\0" + taskId)
        let checksum = "867d761af519ab600c9c7080df6bcdb8";
        let h = upload_hash(checksum, 1150, "up-abc-1");
        let expect = md5_hex(b"867d761af519ab600c9c7080df6bcdb8\x001150\x00up-abc-1");
        assert_eq!(h, expect);
        assert_eq!(h.len(), 32);
    }

    #[test]
    fn md5_file_prefix_reads_only_first_mb() {
        let dir = std::env::temp_dir().join(format!("ctfile_md5_prefix_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("f.bin");
        let mut data = vec![b'a'; CHECKSUM_PREFIX as usize + 12345];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        std::fs::write(&p, &data).unwrap();
        let got = md5_file_prefix(&p).unwrap();
        assert_eq!(got, md5_hex(&data[..CHECKSUM_PREFIX as usize]));
        // 空文件 → md5("")
        let e = dir.join("empty.bin");
        std::fs::write(&e, b"").unwrap();
        assert_eq!(md5_file_prefix(&e).unwrap(), "d41d8cd98f00b204e9800998ecf8427e");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upload_task_id_format() {
        let id = new_upload_task_id();
        assert!(id.starts_with("up-"), "{id}");
        assert_eq!(id.matches('-').count(), 2, "{id}");
        let id2 = new_upload_task_id();
        assert_ne!(id, id2);
    }

    #[test]
    fn url_query_param_works() {
        let u = "https://x/y?createuid=1&ctt=1799254436&key=abc";
        assert_eq!(url_query_param(u, "ctt").as_deref(), Some("1799254436"));
        assert_eq!(url_query_param(u, "key").as_deref(), Some("abc"));
        assert_eq!(url_query_param(u, "none"), None);
        assert_eq!(url_query_param("https://x/y", "a"), None);
    }

    #[test]
    fn root_error_maps_codes() {
        assert!(matches!(root_error(&json!({"code":401,"message":"x"}), 401), Error::Auth(_)));
        assert!(matches!(root_error(&json!({"code":404,"message":"x"}), 404), Error::NotFound(_)));
        assert!(matches!(root_error(&json!({"code":429,"message":"x","retry_after":1}), 429), Error::Server{code:429,..}));
        assert!(matches!(root_error(&json!({"code":500,"message":"x"}), 500), Error::Server{code:500,..}));
        assert!(matches!(root_error(&json!({"code":405,"message":"x"}), 405), Error::Unsupported(_)));
    }

    #[test]
    fn root_error_maps_upgrade_required() {
        let root = json!({
            "upgrade_required": true,
            "feedback": {
                "description": {"fallback": {"zh-Hans": "复制会为所选文件或文件夹创建一份独立副本，当前功能仅会员可用。"}},
                "detail": {"fallback": {"zh-Hans": "升级会员后可在当前目录或目标文件夹继续复制。"}}
            }
        });
        match root_error(&root, 200) {
            Error::Unsupported(m) => assert!(m.contains("会员"), "{m}"),
            other => panic!("应为 Unsupported，实际 {other:?}"),
        }
    }

    #[test]
    fn root_error_403_membership_hint() {
        match root_error(&json!({"code":403,"message":"该功能仅会员可用"}), 403) {
            Error::Unsupported(m) => assert!(m.contains("会员")),
            other => panic!("应为 Unsupported，实际 {other:?}"),
        }
        match root_error(&json!({"code":403,"message":"无权限"}), 403) {
            Error::Other(m) => assert!(m.contains("403")),
            other => panic!("应为 Other，实际 {other:?}"),
        }
    }

    #[test]
    fn apply_user_builds_masked_display() {
        let mut s = Session::default();
        apply_user(
            &mut s,
            &json!({"userid": 10086, "username": "demo@example.com", "email": "demo@example.com", "phone": "13800001234"}),
        );
        assert_eq!(s.user_id, "10086");
        assert_eq!(s.user_name, "demo@example.com");
        assert_eq!(s.display_name, "de***@example.com");
    }

    #[test]
    fn apply_user_phone_fallback() {
        let mut s = Session::default();
        apply_user(&mut s, &json!({"userid": "7", "phone": "13800001234"}));
        assert_eq!(s.user_name, "13800001234");
        assert_eq!(s.display_name, "138****1234");
    }

    #[test]
    fn vuint_and_vint_handle_strings() {
        assert_eq!(vint(Some(&json!("42"))), 42);
        assert_eq!(vint(Some(&json!(7))), 7);
        assert_eq!(vint(Some(&json!(null))), 0);
        assert_eq!(vuint(Some(&json!(-5))), 0);
        assert_eq!(vstr(Some(&json!(12))), "12");
        assert_eq!(vstr(None), "");
    }

    #[test]
    fn snippet_truncates() {
        let long = "x".repeat(300);
        let s = snippet(&long);
        assert!(s.ends_with('…'));
        assert_eq!(s.chars().count(), 221);
        assert_eq!(snippet(" short "), "short");
    }
}
