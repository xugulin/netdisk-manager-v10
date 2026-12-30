//! PikPak（mypikpak.com）适配器。
//!
//! 协议逆向自网页端 bundle（`pikcloud_*.js` / `drive_*.js`，2026-12 版本）与内置浏览器
//! 真机抓包 + 接口实测（2026-12-31，使用真实账号）：
//!
//! * 鉴权：OAuth。网页端把 `{token_type, access_token, refresh_token, expires_in, sub,
//!   expires_at}` 存在 `localStorage["credentials_YUMx5nI8ZU8Ap8pm"]`；业务接口带
//!   `Authorization: Bearer <access_token>` + `x-user-id: <sub>` + `x-device-id` +
//!   `x-captcha-token`。`refresh_token` 走 `POST user.mypikpak.com/v1/auth/token` 续期（真机验证）；
//! * 验证码：`POST user.mypikpak.com/v1/shield/captcha/init`，`meta.captcha_sign` 由
//!   clientId/clientVersion/packageName/设备 32 位 hex/timestamp 迭代 MD5 10 个盐得到（真机比对）；
//!   `action` = `<METHOD>:<pathname>`，响应给 `captcha_token`（300 秒）；若给 `url` 则需浏览器挑战；
//! * 文件：`api-drive.mypikpak.com/drive/v1/files*`；根 `/` 对应 `parent_id=""`；
//!   列表/建目录/改名/移动/复制/删除进回收站/回收站（列/恢复/彻底删/清空）/星标等；
//! * 下载：文件详情 `web_content_link`（签名直链，支持 Range/206，无需登录头）→ `wp-net` 下载器；
//! * 上传：`POST /files`（`UPLOAD_TYPE_RESUMABLE`，SHA1）→ 阿里云 OSS STS 签名 `PUT`
//!   （CNAME 主机 + `/<bucket>/<key>` 规范化资源）→ 服务端自动置 COMPLETE；真机验证字节一致；
//! * 分享：`POST /share`（`share_to=publiclink`、`expiration_days`=-1 永久 / n 天）；
//!   列表 `/share/list`、取消 `/share:batchDelete`、解析 `/share/detail`；
//!   转存 `/share/restore`（服务端禁止转存自己账号的分享 → `file_restore_own`）；
//! * 搜索：服务端 `filters={"name":{"contains":kw}}`（全盘；网页端本身是本地索引）；
//!   分类：`video/audio/image` 用 `mime_type.prefix`（真机验证），`doc/app/other` 客户端归类；
//! * 缩略图：`thumbnail_link`（CDN 直链，无需登录头）；
//! * 云添加（离线下载/BT）、上传记录：网页端有对应页面但接口未逆向/未验证，置 `false`，不伪造。
//!
//! 登录：内置浏览器打开 `https://mypikpak.com/zh-CN`，用户自行用邮箱/手机/Google 等登录
//! （不伪造登录、不绕验证码）；登录成功后 GUI 从 localStorage 采集凭据与 `deviceid` 回传，
//! 也可手工粘贴凭据 JSON / access_token（`login_cookie` / `login_token` 统一解析）。
//!
//! 网络：PikPak 为海外服务，本机直连可达；HTTP 客户端尊重系统代理环境变量（`HTTPS_PROXY` 等），
//! 无代理时直连。

mod api;
mod download;
mod files;
mod recycle;
mod search;
mod session;
mod share;
mod thumb;
mod upload;

use api::{parse_about_quota, parse_vip_text, vstr};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wp_core::model::{
    AccountInfo, AuthCaps, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn, Quota,
    RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions, UploadRecord,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, ShareOptions};

/// 适配器实例。
pub struct PikPakDrive {
    id: String,
    name: String,
    pub(crate) api: api::Api,
    /// 下载 / 缩略图 / OSS 上传 PUT 用 HTTP 客户端（不设总超时，跟随重定向）。
    pub(crate) http: reqwest::Client,
    pub(crate) cache: Mutex<files::PathCache>,
}

/// 构造实例（测试用内部入口）。
pub(crate) fn build(init: DriveInit) -> Result<Arc<PikPakDrive>> {
    std::fs::create_dir_all(&init.data_dir)?;
    let api_http = wp_net::client::build_client(wp_net::client::ClientOptions {
        user_agent: api::WEB_UA.to_string(),
        timeout_secs: 60,
        connect_timeout_secs: 15,
        follow_redirects: false,
        no_proxy: false,
        http2: false,
    })?;
    let dl_http = wp_net::client::build_client(wp_net::client::ClientOptions {
        user_agent: api::WEB_UA.to_string(),
        timeout_secs: 0,
        connect_timeout_secs: 30,
        follow_redirects: true,
        no_proxy: false,
        http2: false,
    })?;
    let api = api::Api::new(init.data_dir.clone(), api_http);
    let name = if init.name.trim().is_empty() {
        "PikPak".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!(
            "PikPak",
            "适配器初始化：id={} data_dir={:?}",
            init.id,
            init.data_dir
        );
    }
    Ok(Arc::new(PikPakDrive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(20))),
    }))
}

/// 工厂函数（供 GUI / CLI / transfer 的 DriveKind 分派调用）。
pub fn create(init: DriveInit) -> Result<Arc<dyn Drive>> {
    Ok(build(init)?)
}

impl PikPakDrive {
    pub(crate) fn clear_cache(&self) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
    pub(crate) fn cache_get(&self, path: &str) -> Option<RemoteEntry> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
    }
    pub(crate) fn cache_put(&self, path: &str, entry: RemoteEntry) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put(path, entry);
    }
    pub(crate) fn cache_put_id_path(&self, id: &str, path: &str) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put_id_path(id, path);
    }
    pub(crate) fn cache_path_of_id(&self, id: &str) -> Option<String> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .path_of_id(id)
    }

    /// 容量（`GET /drive/v1/about` → `quota.limit/usage`，字符串字节数）。
    async fn quota_bytes(&self) -> Result<Option<Quota>> {
        let v = self.api.drive_get("/about").await?;
        let Some((total, used)) = parse_about_quota(&v) else {
            return Ok(None);
        };
        Ok(Some(Quota {
            total,
            used,
            free: total.saturating_sub(used),
        }))
    }

    async fn login_with_token(&self, text: &str, _extra: &str) -> Result<AccountInfo> {
        let mut s = session::parse_login_input(text)?;
        s.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.api.replace_session(s)?;
        // 只有 refresh_token 时先换 access_token
        if self.api.snapshot().access_token.trim().is_empty() {
            if let Err(e) = self.api.refresh().await {
                let _ = self.api.clear();
                return Err(e);
            }
        }
        self.clear_cache();
        match self.account_info().await {
            Ok(info) => Ok(info),
            Err(e) => {
                // 校验失败（登录态无效/网络异常）时清掉刚写入的会话，避免半登录。
                let _ = self.api.clear();
                Err(e)
            }
        }
    }

    async fn account_info(&self) -> Result<AccountInfo> {
        let s = self.api.snapshot();
        if !s.has_any_token() {
            return Err(Error::auth(
                "PikPak 未登录：请使用内置浏览器登录，或导入登录态 JSON / access_token",
            ));
        }
        // 1) 用户信息（/v1/user/me 不需要验证码；真机验证）
        let me = match self.api.user_get("/v1/user/me").await {
            Ok(v) => v,
            Err(e) if e.is_auth() => return Err(e),
            Err(e) => {
                wp_core::log_warn!("PikPak", "读取用户信息失败（不影响登录态）：{e}");
                Value::Null
            }
        };
        let mut sub = vstr(me.get("sub"));
        if sub.is_empty() {
            sub = s.user_id.clone();
        }
        let email = {
            let e = vstr(me.get("email"));
            if e.is_empty() {
                s.user_name.clone()
            } else {
                e
            }
        };
        let nick = vstr(me.get("name"));
        // 2) 容量（/drive/v1/about）
        let quota = match self.quota_bytes().await {
            Ok(q) => q,
            Err(e) if e.is_auth() => return Err(e),
            Err(e) => {
                wp_core::log_warn!("PikPak", "查询容量失败（不影响登录态）：{e}");
                None
            }
        };
        // 3) 会员（/drive/v1/privilege/vip；失败不影响登录）
        let vip = match self.api.drive_get("/privilege/vip").await {
            Ok(v) => parse_vip_text(&v),
            Err(e) if e.is_auth() => return Err(e),
            Err(e) => {
                wp_core::log_debug!("PikPak", "查询会员状态失败：{e}");
                String::new()
            }
        };
        let display_name = if !s.display_name.trim().is_empty() {
            s.display_name.clone()
        } else if !email.is_empty() {
            session::mask_account(&email)
        } else if !nick.is_empty() {
            session::mask_account(&nick)
        } else {
            "PikPak 用户".to_string()
        };
        // 回填用户 id / 账号到会话（供后续请求头与验证码 meta 使用）
        self.api
            .update_identity(&sub, &email, "");
        let mut extra = serde_json::Map::new();
        if !email.is_empty() {
            extra.insert("email".into(), json!(email));
        }
        if !nick.is_empty() {
            extra.insert("name".into(), json!(nick));
        }
        extra.insert(
            "usedSpace".into(),
            json!(quota.as_ref().map(|q| q.used).unwrap_or(0)),
        );
        extra.insert(
            "totalSpace".into(),
            json!(quota.as_ref().map(|q| q.total).unwrap_or(0)),
        );
        if !vip.is_empty() {
            extra.insert("vip".into(), json!(vip));
        }
        Ok(AccountInfo {
            display_name,
            user_name: email,
            user_id: sub,
            vip,
            quota,
            extra,
        })
    }
}

#[async_trait]
impl Drive for PikPakDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::PikPak
    }
    fn id(&self) -> &str {
        &self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn caps(&self) -> DriveCaps {
        DriveCaps {
            auth: AuthCaps {
                token: true,
                cookie: true,
                browser: true,
                ..Default::default()
            },
            mkdir: true,
            rename: true,
            move_copy: true,
            search: true,
            share: true,
            direct_link: true,
            recycle: true,
            upload: true,
            download: true,
            recycle_list: true,
            recycle_restore: true,
            recycle_delete: true,
            recycle_clear: true,
            // 网页端有离线下载/BT 页面与上传记录页，但接口未逆向验证 → 不伪造
            cloud_add: false,
            cloud_tasks: false,
            upload_records: false,
            share_info: true,
            share_save: true,
            categories: true,
        }
    }

    async fn account(&self) -> Result<AccountInfo> {
        self.account_info().await
    }

    async fn auth_caps(&self) -> Result<AuthCaps> {
        Ok(self.caps().auth)
    }

    async fn login_token(&self, token: &str, extra: &str) -> Result<AccountInfo> {
        self.login_with_token(token, extra).await
    }

    /// 内置浏览器登录回传 JSON / 凭据文本 / access_token，统一解析。
    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        self.login_with_token(text, "").await
    }

    async fn logout(&self) -> Result<()> {
        let _ = self.api.clear();
        session::remove(&self.api.data_dir);
        self.clear_cache();
        Ok(())
    }

    async fn list(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        files::list(self, path).await
    }

    async fn stat(&self, path: &str) -> Result<RemoteEntry> {
        files::resolve(self, path).await
    }

    async fn ensure_dir(&self, path: &str) -> Result<RemoteEntry> {
        files::ensure_dir(self, path).await
    }

    async fn delete(&self, paths: &[String]) -> Result<OpReport> {
        files::delete(self, paths).await
    }

    async fn rename(&self, path: &str, new_name: &str) -> Result<RemoteEntry> {
        files::rename(self, path, new_name).await
    }

    async fn move_entries(&self, paths: &[String], dest_dir: &str) -> Result<OpReport> {
        files::move_or_copy(self, paths, dest_dir, true).await
    }

    async fn copy_entries(&self, paths: &[String], dest_dir: &str) -> Result<OpReport> {
        files::move_or_copy(self, paths, dest_dir, false).await
    }

    async fn search(&self, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
        search::search(self, keyword, dir).await
    }

    async fn direct_link(&self, path: &str) -> Result<DirectLink> {
        download::direct_link(self, path).await
    }

    async fn download(
        &self,
        remote: &str,
        local: &std::path::Path,
        opts: &DownloadOptions,
        progress: ProgressFn,
    ) -> Result<u64> {
        download::download(self, remote, local, opts, progress).await
    }

    async fn upload(
        &self,
        local: &std::path::Path,
        remote_dir: &str,
        opts: &UploadOptions,
        progress: ProgressFn,
    ) -> Result<RemoteEntry> {
        upload::upload(self, local, remote_dir, opts, progress).await
    }

    async fn write_probe(&self) -> Result<String> {
        let name = format!(".wp_probe_{}", wp_core::util::random_hex(8));
        let path = format!("/{name}");
        let probe = files::ensure_dir(self, &path).await?;
        // 新建后立即删偶尔会赶不上服务端索引：删一次，失败/仍存在则稍等重试。
        let mut deleted = false;
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            let rep = files::delete(self, std::slice::from_ref(&path)).await;
            let ok = rep.map(|r| r.failed == 0).unwrap_or(false);
            if ok && files::resolve(self, &path).await.is_err() {
                deleted = true;
                break;
            }
        }
        // 彻底删除回收站里的探针（按名字/ID 精确匹配，绝不清空回收站）。
        if let Ok(items) = recycle::list(self).await {
            let ids: Vec<String> = items
                .iter()
                .filter(|r| r.name == name || r.id == probe.id)
                .map(|r| r.id.clone())
                .collect();
            if !ids.is_empty() {
                let _ = recycle::delete(self, &ids).await;
            }
        }
        if !deleted {
            return Err(Error::other(
                "PikPak 写权限探测失败：临时目录已创建但删除未成功，请稍后重试",
            ));
        }
        Ok("PikPak 写入正常".to_string())
    }

    async fn create_share(&self, paths: &[String], opts: &ShareOptions) -> Result<ShareInfo> {
        share::create_share(self, paths, opts).await
    }

    async fn list_shares(&self) -> Result<Vec<ShareInfo>> {
        share::list_shares(self).await
    }

    async fn cancel_shares(&self, ids: &[String]) -> Result<OpReport> {
        share::cancel_shares(self, ids).await
    }

    async fn share_info(&self, url: &str, password: &str) -> Result<ShareDetail> {
        share::share_info(self, url, password).await
    }

    async fn save_shared(&self, url: &str, password: &str, dest_dir: &str) -> Result<OpReport> {
        share::save_shared(self, url, password, dest_dir).await
    }

    async fn recycle_list(&self) -> Result<Vec<RecycleEntry>> {
        recycle::list(self).await
    }

    async fn recycle_restore(&self, ids: &[String]) -> Result<OpReport> {
        recycle::restore(self, ids).await
    }

    async fn recycle_delete(&self, ids: &[String]) -> Result<OpReport> {
        recycle::delete(self, ids).await
    }

    async fn recycle_clear(&self) -> Result<OpReport> {
        recycle::clear(self).await
    }

    async fn upload_records(&self, _limit: usize) -> Result<Vec<UploadRecord>> {
        Err(Error::unsupported(
            "PikPak 网页端上传记录接口未逆向验证（/drive/v1/events 仅见播放/恢复类事件），暂不支持",
        ))
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        search::category_list(self, category).await
    }
}

/// 测试/工具用：解析登录文本，返回 `(access_token, user_id)`（不发网络请求）。
pub fn parse_login_text(text: &str) -> Result<(String, String)> {
    let s = session::parse_login_input(text)?;
    Ok((s.access_token, s.user_id))
}

/// 验证码签名（测试/工具用）：`device` 可为 `wdi10.<uuid>xxxx…` 或 32 位 hex。
pub fn captcha_sign_for(device: &str) -> String {
    session::captcha_sign(device)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_drive(tag: &str) -> (Arc<PikPakDrive>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "wp-pikpak-{tag}-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let d = build(DriveInit {
            id: "pikpak".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        (d, dir)
    }

    #[test]
    fn caps_advertises_completed_features() {
        let (drive, dir) = temp_drive("caps");
        let c = drive.caps();
        assert!(c.auth.token && c.auth.cookie && c.auth.browser && !c.auth.qr);
        assert!(c.mkdir && c.rename && c.move_copy && c.search);
        assert!(c.share && c.share_info && c.share_save);
        assert!(c.recycle && c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(c.upload && c.download && c.direct_link);
        assert!(c.categories);
        // 未验证/网页无接口的能力必须为 false（不伪造）
        assert!(!c.upload_records && !c.cloud_add && !c.cloud_tasks);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kind_and_identity() {
        let (drive, dir) = temp_drive("kind");
        assert_eq!(drive.kind(), DriveKind::PikPak);
        assert_eq!(drive.id(), "pikpak");
        assert_eq!(drive.name(), "PikPak");
        // 自定义实例名
        let dir2 = std::env::temp_dir().join(format!(
            "wp-pikpak-name-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let d2 = build(DriveInit {
            id: "pikpak_2".into(),
            name: "我的 PikPak".into(),
            data_dir: dir2.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        assert_eq!(d2.id(), "pikpak_2");
        assert_eq!(d2.name(), "我的 PikPak");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn parse_login_text_helper() {
        let text = r#"{"access_token":"eyJfake.token","refresh_token":"os.fake","sub":"ap1FAKE","deviceid":"wdi10.57f5d3d4ec1944119dd4cc625b9dfe87xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"}"#;
        let (a, u) = parse_login_text(text).unwrap();
        assert_eq!(a, "eyJfake.token");
        assert_eq!(u, "ap1FAKE");
        let text2 = "access_token=eyJkv; sub=ap1KV";
        let (a2, u2) = parse_login_text(text2).unwrap();
        assert_eq!(a2, "eyJkv");
        assert_eq!(u2, "ap1KV");
    }

    #[test]
    fn captcha_sign_public_helper_matches_vector() {
        assert_eq!(captcha_sign_for("57f5d3d4ec1944119dd4cc625b9dfe87"), "1.3d2a3c066c99d44f45b03e52183944b1");
    }

    #[test]
    fn account_requires_login() {
        let (drive, dir) = temp_drive("account");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(drive.account()).unwrap_err();
        assert!(err.is_auth(), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_with_garbage_text_fails_closed() {
        let (drive, dir) = temp_drive("login-bad");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(drive.login_cookie("not-a-token")).unwrap_err();
        assert!(err.is_auth(), "{err}");
        // 不能留下半登录态
        assert!(!drive.api.snapshot().has_any_token());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cookies_remembered_on_login_parse() {
        let text = "access_token=eyJx; refresh_token=os.y; sub=ap1Z; deviceid=wdi10.57f5d3d4ec1944119dd4cc625b9dfe87xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
        let (drive, dir) = temp_drive("remember");
        let s = session::parse_login_input(text).unwrap();
        drive.api.replace_session(s).unwrap();
        assert_eq!(drive.api.snapshot().user_id, "ap1Z");
        assert_eq!(drive.api.snapshot().device_id, "57f5d3d4ec1944119dd4cc625b9dfe87");
        // 持久化：重新打开仍能读到
        let d2 = build(DriveInit {
            id: "pikpak".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        assert_eq!(d2.api.snapshot().access_token, "eyJx");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(drive.logout()).unwrap();
        assert!(!drive.api.snapshot().has_any_token());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drive_base_constants() {
        assert_eq!(api::DRIVE_V1, "https://api-drive.mypikpak.com/drive/v1");
        assert_eq!(api::USER_BASE, "https://user.mypikpak.com");
        assert_eq!(api::VIP_V1, "https://api-drive.mypikpak.com/vip/v1");
    }
}
