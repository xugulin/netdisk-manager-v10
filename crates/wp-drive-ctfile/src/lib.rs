//! 城通网盘（ctfile.com）原生适配器。
//!
//! 协议逆向自内置浏览器真机抓包（`www.ctfile.com/login` → `drive.ctfile.com`）与网页端
//! bundle（`drive.ctfile.com/assets/index-C2otZ7Jl.js`，2026-12 版本）：
//!
//! * 鉴权：网页登录态是 **Cookie 会话**（`ctfile_session` HttpOnly + `ct_uid` 等）。
//!   业务接口（`api.ctfile.com/home/*`）需要 `Authorization: Bearer <token>`，由
//!   `POST /home/user/auth/refresh-token {"rotate_token":false}`（带 Cookie）换取，
//!   900 秒有效、可自动刷新；内置浏览器用 CDP `Network.getAllCookies` 读取 HttpOnly Cookie。
//! * 文件：根 `/` 对应工作空间根 `folder_id="0"`；目录 fid 以 `d` 开头、文件 fid 以 `f`
//!   开头。路径解析优先 `find-by-path`（目录），文件按「父目录列表 + 名字」匹配。
//! * 文件管理：建目录 / 重命名 / 删除（进回收站）/ 移动（后台 job）；**复制仅会员**
//!   （免费账号返回 `upgrade_required:true`，适配器如实报错）。
//! * 上传：`/home/file/manage/upload` 取 `uploadUrl` → `PUT upload.ctfile.com/...`；
//!   前 1 MB 的 MD5 作 `checksum`、`hash=md5(checksum\0size\0task_id)`；支持秒传与
//!   503 部分续传；同名默认覆盖（旧文件进回收站），同内容复用。
//! * 下载：`create-download-auth` → 公开 `download-list` → 公开 `fetch-url-direct`
//!   换真实下载 URL（Range/206 可用）；下载器复用 `wp-net`。
//! * 回收站：列表 / 恢复 / 彻底删除 / 清空（清空会清空全部，自动化测试不调用）。
//! * 分享：创建（逐条目独立链接、共用提取码）并推入「我的分享」；网页端无分享列表/
//!   取消入口 → `list_shares`/`cancel_shares` 明确 Unsupported。
//! * 搜索：根目录 → 工作空间全盘（`location=workspace`）；指定目录 → 该目录直接子项。
//! * 缩略图：列表 `imgsrc` → `thumbnails.ctfile.com`（公开 CDN）。
//! * 云添加（离线下载/BT）/ 上传记录 / 分类浏览：网页端未发现对应接口 → 不支持。
//!
//! 真机验证记录、未验证清单与复现见 `docs/城通网盘适配器.md`。

mod api;
mod download;
mod files;
mod recycle;
mod search;
mod session;
mod share;
mod thumb;
mod upload;

use api::Api;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Mutex;
use std::time::Duration;
use wp_core::model::{
    AccountInfo, AuthCaps, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn, Quota,
    RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions, UploadRecord,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, ShareOptions};

/// 适配器实例。
pub struct CtfileDrive {
    id: String,
    name: String,
    pub(crate) api: Api,
    /// 下载 / 缩略图 / 上传 PUT 用 HTTP 客户端（不设总超时，跟随重定向）。
    pub(crate) http: reqwest::Client,
    pub(crate) cache: Mutex<files::PathCache>,
}

/// 工厂函数（供 GUI / CLI / transfer 的 DriveKind 分派调用）。
pub fn create(init: DriveInit) -> Result<std::sync::Arc<dyn Drive>> {
    std::fs::create_dir_all(&init.data_dir)?;
    let api_http = wp_net::client::build_client(wp_net::client::ClientOptions {
        user_agent: api::WEB_UA.to_string(),
        timeout_secs: 60,
        connect_timeout_secs: 10,
        follow_redirects: false,
        no_proxy: true,
        http2: false,
    })?;
    let dl_http = wp_net::client::build_client(wp_net::client::ClientOptions {
        user_agent: api::WEB_UA.to_string(),
        timeout_secs: 0,
        connect_timeout_secs: 30,
        follow_redirects: true,
        no_proxy: true,
        http2: false,
    })?;
    let api = Api::new(init.data_dir.clone(), api_http);
    let name = if init.name.trim().is_empty() {
        "城通网盘".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!("城通", "适配器初始化：id={} data_dir={:?}", init.id, init.data_dir);
    }
    Ok(std::sync::Arc::new(CtfileDrive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(30))),
    }))
}

impl CtfileDrive {
    pub(crate) fn clear_cache(&self) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(crate) fn cache_get(&self, path: &str) -> Option<files::CacheItem> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
    }

    pub(crate) fn cache_put(&self, path: &str, id: &str, is_dir: bool) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put(path, id, is_dir);
    }

    pub(crate) fn cache_put_entry(&self, entry: &RemoteEntry) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .put_entry(entry);
    }

    /// 是否持有任何可用凭证。
    fn has_credentials(&self) -> bool {
        let s = self.api.snapshot();
        !s.cookie.is_empty() || !s.refresh_token.is_empty() || !s.access_token.is_empty()
    }

    async fn login_text(&self, text: &str) -> Result<AccountInfo> {
        let prev = self.api.snapshot();
        let mut s = session::parse_login_input(text)?;
        s.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.api.replace_session(s)?;
        match self.account().await {
            Ok(info) => {
                self.clear_cache();
                Ok(info)
            }
            Err(e) => {
                // 登录失败：恢复原会话，避免把可用登录态覆盖成坏凭证。
                let _ = self.api.replace_session(prev);
                Err(e)
            }
        }
    }
}

/// 账号信息 → `AccountInfo`（含容量），并把结果写回会话。
async fn account_inner(drive: &CtfileDrive) -> Result<AccountInfo> {
    if !drive.has_credentials() {
        return Err(Error::auth(
            "城通未登录：请使用内置浏览器登录，或在「Cookie」页粘贴 Cookie / ctfile_session",
        ));
    }
    let root = drive.api.post("/home/user/profile/info", &json!({})).await?;
    let d = root.get("data").cloned().unwrap_or(Value::Null);
    // 合并账号字段进会话（userid / 邮箱或手机号 / 脱敏展示名）。
    let mut sess = drive.api.snapshot();
    api::apply_user(&mut sess, &d);
    let _ = drive.api.replace_session(sess.clone());

    let quota = match files::refresh_workspace(drive).await {
        Ok((ws_id, ws_name, used, total)) => {
            drive.api.update_usage(used, total, ws_id, &ws_name);
            if total == 0 && used == 0 {
                None
            } else {
                Some(Quota {
                    total,
                    used,
                    free: total.saturating_sub(used),
                })
            }
        }
        Err(e) if matches!(e, Error::Auth(_)) => return Err(e),
        Err(e) => {
            wp_core::log_warn!("城通", "查询容量失败（不影响登录态）：{e}");
            None
        }
    };
    let group_name = api::vstr(d.get("group_name"));
    let is_vip = d.get("is_vip").and_then(Value::as_bool) == Some(true);
    let is_acc = d.get("is_accelerator").and_then(Value::as_bool) == Some(true);
    let mut vip = if group_name.is_empty() {
        if is_vip {
            "会员".to_string()
        } else {
            "免费用户".to_string()
        }
    } else {
        group_name.clone()
    };
    if is_vip && !vip.contains("会员") {
        vip.push_str("（会员）");
    }
    if is_acc {
        vip.push_str(" + 加速包");
    }
    let display_name = if !sess.display_name.trim().is_empty() {
        sess.display_name.clone()
    } else {
        "城通网盘用户".to_string()
    };
    let mut extra = serde_json::Map::new();
    extra.insert("groupName".into(), json!(group_name));
    extra.insert("isVip".into(), json!(is_vip));
    extra.insert("isAccelerator".into(), json!(is_acc));
    let expire = api::vstr(d.get("vip_expire_time"));
    if !expire.is_empty() {
        extra.insert("vipExpireTime".into(), json!(expire));
    }
    extra.insert("workspaceId".into(), json!(sess.workspace_id));
    extra.insert("workspaceName".into(), json!(sess.workspace_name));
    extra.insert("usedSpace".into(), json!(quota.as_ref().map(|q| q.used).unwrap_or(0)));
    extra.insert("totalSpace".into(), json!(quota.as_ref().map(|q| q.total).unwrap_or(0)));
    Ok(AccountInfo {
        display_name,
        user_name: sess.user_name.clone(),
        user_id: sess.user_id.clone(),
        vip,
        quota,
        extra,
    })
}

#[async_trait]
impl Drive for CtfileDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Ctfile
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
                // 网页端支持扫码/短信/密码登录，但适配器不实现这些接口；统一走内置浏览器
                // 完成真实登录，再支持手工 Cookie 与 Bearer/刷新令牌。
                qr: false,
                cookie: true,
                sms: false,
                password: false,
                token: true,
                browser: true,
            },
            mkdir: true,
            rename: true,
            // 移动可用；复制仅会员（copy_entries 会按服务端 upgrade_required 明确报错）。
            move_copy: true,
            search: true,
            // 可创建分享；列表/取消网页端无接口（list_shares/cancel_shares 返回 Unsupported）。
            share: true,
            direct_link: true,
            recycle: true,
            upload: true,
            download: true,
            recycle_list: true,
            recycle_restore: true,
            recycle_delete: true,
            recycle_clear: true,
            cloud_add: false,
            cloud_tasks: false,
            upload_records: false,
            share_info: false,
            share_save: false,
            categories: false,
        }
    }

    async fn account(&self) -> Result<AccountInfo> {
        account_inner(self).await
    }

    async fn auth_caps(&self) -> Result<AuthCaps> {
        Ok(self.caps().auth)
    }

    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        self.login_text(text).await
    }

    async fn login_token(&self, token: &str, _extra: &str) -> Result<AccountInfo> {
        self.login_text(token).await
    }

    async fn logout(&self) -> Result<()> {
        // 只清本地凭证，不动云端登录态。
        self.api.clear()?;
        self.clear_cache();
        Ok(())
    }

    async fn list(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        files::list(self, path).await
    }

    async fn stat(&self, path: &str) -> Result<RemoteEntry> {
        files::stat(self, path).await
    }

    async fn ensure_dir(&self, path: &str) -> Result<RemoteEntry> {
        files::ensure_dir(self, path).await
    }

    async fn delete(&self, paths: &[String]) -> Result<OpReport> {
        files::delete_entries(self, paths).await
    }

    async fn rename(&self, path: &str, new_name: &str) -> Result<RemoteEntry> {
        files::rename_entry(self, path, new_name).await
    }

    async fn move_entries(&self, paths: &[String], dest_dir: &str) -> Result<OpReport> {
        files::move_entries(self, paths, dest_dir).await
    }

    async fn copy_entries(&self, paths: &[String], dest_dir: &str) -> Result<OpReport> {
        files::copy_entries(self, paths, dest_dir).await
    }

    async fn search(&self, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
        search::search_entries(self, keyword, dir).await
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

    async fn create_share(&self, paths: &[String], opts: &ShareOptions) -> Result<ShareInfo> {
        share::create_share(self, paths, opts).await
    }

    async fn list_shares(&self) -> Result<Vec<ShareInfo>> {
        Err(Error::unsupported(
            "城通网页端没有「我的分享」列表接口（只有创建/推送链接），暂不支持列出分享",
        ))
    }

    async fn cancel_shares(&self, _ids: &[String]) -> Result<OpReport> {
        Err(Error::unsupported(
            "城通网页端没有取消分享接口；如需失效，请在网页端手动删除分享文件或联系城通",
        ))
    }

    async fn recycle_list(&self) -> Result<Vec<RecycleEntry>> {
        recycle::list(self).await
    }

    async fn recycle_restore(&self, ids: &[String]) -> Result<OpReport> {
        recycle::restore(self, ids).await
    }

    async fn recycle_delete(&self, ids: &[String]) -> Result<OpReport> {
        recycle::purge(self, ids).await
    }

    async fn recycle_clear(&self) -> Result<OpReport> {
        recycle::clear(self).await
    }

    async fn upload_records(&self, _limit: usize) -> Result<Vec<UploadRecord>> {
        Err(Error::unsupported(
            "城通网页端「传输列表」只记录本机浏览器里的上传/下载队列，服务端不提供上传记录",
        ))
    }

    async fn share_info(&self, _url: &str, _password: &str) -> Result<ShareDetail> {
        Err(Error::unsupported(
            "城通分享页使用独立应用（/url/* 与 /file-actions），适配器暂未接入分享解析",
        ))
    }

    async fn save_shared(&self, _url: &str, _password: &str, _dest_dir: &str) -> Result<OpReport> {
        Err(Error::unsupported(
            "城通分享转存属于分享页独立应用（/file-actions），适配器暂未接入",
        ))
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn write_probe(&self) -> Result<String> {
        files::write_probe(self).await
    }

    async fn cloud_add(&self, _url: &str, _dest_dir: &str) -> Result<String> {
        Err(Error::unsupported("城通网页端未发现离线下载/云添加接口"))
    }

    async fn cloud_tasks(&self) -> Result<Vec<wp_core::model::CloudTask>> {
        Err(Error::unsupported("城通网页端未发现离线下载/云添加任务接口"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_reflect_protocol_reality() {
        let dir = std::env::temp_dir().join(format!("ctfile_caps_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let d = create(DriveInit {
            id: "ctfile".into(),
            name: "城通网盘".into(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let c = d.caps();
        // 登录：内置浏览器 + Cookie + 令牌；不提供扫码/短信/密码接口
        assert!(c.auth.browser && c.auth.cookie && c.auth.token);
        assert!(!c.auth.qr && !c.auth.sms && !c.auth.password);
        assert!(c.mkdir && c.rename && c.move_copy && c.search && c.share);
        assert!(c.direct_link && c.recycle && c.upload && c.download);
        assert!(c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        // 网页端没有的能力必须如实为 false
        assert!(!c.cloud_add && !c.cloud_tasks && !c.upload_records);
        assert!(!c.share_info && !c.share_save && !c.categories);
        assert_eq!(d.kind(), DriveKind::Ctfile);
        assert_eq!(d.id(), "ctfile");
        assert_eq!(d.name(), "城通网盘");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn name_defaults_to_ctfile_label() {
        let dir = std::env::temp_dir().join(format!("ctfile_name_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let d = create(DriveInit {
            id: "ctfile_2".into(),
            name: "  ".into(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        assert_eq!(d.name(), "城通网盘");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unauthenticated_account_is_auth_error() {
        let dir = std::env::temp_dir().join(format!("ctfile_unauth_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let d = create(DriveInit {
            id: "ctfile".into(),
            name: "城通".into(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let r = rt.block_on(d.account());
        assert!(matches!(r, Err(Error::Auth(_))), "{r:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsupported_features_report_unsupported() {
        let dir = std::env::temp_dir().join(format!("ctfile_unsup_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let d = create(DriveInit {
            id: "ctfile".into(),
            name: "城通".into(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(rt.block_on(d.list_shares()), Err(Error::Unsupported(_))));
        assert!(matches!(rt.block_on(d.cancel_shares(&["x".into()])), Err(Error::Unsupported(_))));
        assert!(matches!(rt.block_on(d.share_info("https://x", "")), Err(Error::Unsupported(_))));
        assert!(matches!(rt.block_on(d.save_shared("https://x", "", "/")), Err(Error::Unsupported(_))));
        assert!(matches!(rt.block_on(d.cloud_add("https://x", "/")), Err(Error::Unsupported(_))));
        assert!(matches!(rt.block_on(d.cloud_tasks()), Err(Error::Unsupported(_))));
        assert!(matches!(rt.block_on(d.upload_records(10)), Err(Error::Unsupported(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logout_clears_local_session() {
        let dir = std::env::temp_dir().join(format!("ctfile_logout_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sess = session::Session {
            cookie: "ctfile_session=fake; ct_uid=1".into(),
            refresh_token: "fake".into(),
            user_id: "1".into(),
            ..Default::default()
        };
        session::save(&dir, &sess).unwrap();
        assert!(!session::load(&dir).cookie.is_empty());
        let d = create(DriveInit {
            id: "ctfile".into(),
            name: "城通".into(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(d.logout()).unwrap();
        assert!(session::load(&dir).cookie.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_cookie_rejects_garbage() {
        let dir = std::env::temp_dir().join(format!("ctfile_bad_login_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let d = create(DriveInit {
            id: "ctfile".into(),
            name: "城通".into(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let r = rt.block_on(d.login_cookie("not a cookie"));
        assert!(matches!(r, Err(Error::Auth(_))), "{r:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
