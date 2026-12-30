//! 谷歌云盘（drive.google.com，Google Drive）适配器。
//!
//! 协议依据：Drive 网页端登录态 + Drive REST API v3（`clients6.google.com/drive/v3`
//! 内部 REST 入口，`Authorization: SAPISIDHASH`；或 `www.googleapis.com/drive/v3` +
//! `Authorization: Bearer`）。详见 `docs/谷歌云盘适配器.md`。
//!
//! * 鉴权：内置浏览器登录（采集全部 `*.google.com` Cookie，自动导入）默认；
//!   也支持手工粘贴 Cookie 串 / Cookie 导出 JSON / OAuth access token（`ya29.`）。
//!   双模式：Cookie（`SAPISIDHASH`，可长期复用）优先于 Bearer（约 1 小时有效，需重新粘贴）。
//! * 账号/容量：`GET /about?fields=user(displayName,emailAddress,permissionId),storageQuota(limit,usage,usageInDrive)`。
//! * 文件：逻辑路径逐级解析为 fileId（根 `/` → `root`）；列目录/stat/递归建目录/重命名/
//!   移动（addParents/removeParents）/复制（目录递归）/删除（进回收站）/搜索/分类。
//! * 上传：Drive resumable upload（8 MiB 分片，256 KiB 对齐，0 字节特判，取消/重试）。
//! * 下载：`files/{id}?alt=media`（带鉴权头，Range/206 走 `wp-net` 分段/断点）；
//!   Google 原生文档（Docs/Sheets/Slides）自动导出为 docx/xlsx/pptx。
//! * 分享：「知道链接的任何人」权限（无提取码/过期时间）；创建/列表（本地台账+远端校验）/
//!   取消/解析/转存（copy）。
//! * 回收站：trashed 列表 / 恢复 / 彻底删除 / 清空。
//! * 缩略图：`thumbnailLink`；分类：按 mimeType。
//! * 不支持（如实置 false）：云添加（离线下载/BT）、上传记录、扫码/短信/密码登录。

mod api;
mod download;
mod files;
mod recycle;
mod search;
mod session;
mod share;
mod thumb;
mod upload;

use api::{v_u64, vstr};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wp_core::model::{
    AccountInfo, AuthCaps, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn, Quota,
    RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, ShareOptions};

/// 适配器实例。
pub struct GdriveDrive {
    id: String,
    name: String,
    pub(crate) api: api::Api,
    /// 下载/上传/缩略图用 HTTP 客户端（不设总超时，跟随重定向）。
    pub(crate) http: reqwest::Client,
    pub(crate) cache: Mutex<files::PathCache>,
    /// Drive 根目录真实 id（`files/root` 的结果，懒加载缓存）。
    pub(crate) root_id: Mutex<Option<String>>,
}

/// 工厂函数（供 GUI / CLI / transfer 的 DriveKind 分派调用）。
pub fn create(init: DriveInit) -> Result<Arc<dyn Drive>> {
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
    let api = api::Api::new(init.data_dir.clone(), api_http);
    let name = default_name(&init.name);
    if init.verbose {
        wp_core::log_debug!(
            "谷歌",
            "适配器初始化：id={} data_dir={:?}",
            init.id,
            init.data_dir
        );
    }
    Ok(Arc::new(GdriveDrive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(20))),
        root_id: Mutex::new(None),
    }))
}

/// 默认显示名（未指定时用「谷歌云盘」）。
pub(crate) fn default_name(name: &str) -> String {
    if name.trim().is_empty() {
        "谷歌云盘".to_string()
    } else {
        name.to_string()
    }
}

/// 能力集（云添加/上传记录不支持，如实置 false）。
pub(crate) fn drive_caps() -> DriveCaps {
    DriveCaps {
        auth: AuthCaps {
            qr: false,
            cookie: true,
            sms: false,
            password: false,
            token: true,
            browser: true,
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
        cloud_add: false,
        cloud_tasks: false,
        upload_records: false,
        share_info: true,
        share_save: true,
        categories: true,
    }
}

impl GdriveDrive {
    pub(crate) fn clear_cache(&self) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.root_id.lock().unwrap_or_else(|e| e.into_inner()).take();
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

    /// 校验并落盘会话：先写入再调 `account()` 验证；失败回滚，避免保存无效凭据。
    async fn apply_session(&self, s: session::Session) -> Result<AccountInfo> {
        let old = self.api.snapshot();
        self.api.replace_session(s)?;
        match self.account().await {
            Ok(info) => {
                self.clear_cache();
                Ok(info)
            }
            Err(e) => {
                let _ = self.api.replace_session(old);
                Err(e)
            }
        }
    }
}

#[async_trait]
impl Drive for GdriveDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Gdrive
    }

    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn caps(&self) -> DriveCaps {
        drive_caps()
    }

    // ───────────── 账号与登录 ─────────────

    async fn account(&self) -> Result<AccountInfo> {
        let s = self.api.require_session()?;
        let fields = "user(displayName,emailAddress,permissionId),storageQuota(limit,usage,usageInDrive)";
        let data = self
            .api
            .get_json("/about", &[("fields", fields)], "读取账号信息")
            .await?;
        let user = data.get("user").cloned().unwrap_or(Value::Null);
        let quota_v = data.get("storageQuota").cloned().unwrap_or(Value::Null);
        let email = vstr(user.get("emailAddress"));
        let display_name = {
            let d = vstr(user.get("displayName"));
            if d.is_empty() {
                email.clone()
            } else {
                d
            }
        };
        let user_id = vstr(user.get("permissionId"));
        if user_id.is_empty() && display_name.is_empty() && email.is_empty() {
            return Err(Error::auth(format!(
                "谷歌云盘账号信息为空（{}）：登录态可能已失效，请重新登录",
                match s.mode() {
                    "bearer" => "Bearer 令牌",
                    _ => "Cookie",
                }
            )));
        }
        let limit = v_u64(quota_v.get("limit"));
        let used = v_u64(quota_v.get("usage"));
        let quota = if limit > 0 {
            Some(Quota {
                total: limit,
                used,
                free: limit.saturating_sub(used),
            })
        } else {
            None
        };
        let mut extra = serde_json::Map::new();
        if let Some(v) = quota_v.get("usageInDrive") {
            extra.insert("usageInDrive".to_string(), v.clone());
        }
        if let Some(v) = quota_v.get("usageInDriveTrash") {
            extra.insert("usageInDriveTrash".to_string(), v.clone());
        }
        self.api.update_identity(&email, &display_name, &user_id);
        Ok(AccountInfo {
            display_name,
            user_name: email,
            user_id,
            vip: String::new(),
            quota,
            extra,
        })
    }

    /// 手动导入 Cookie 串 / Cookie 导出 JSON / 浏览器回传 JSON。
    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        let s = session::parse_login_input(text)?;
        self.apply_session(s).await
    }

    /// 令牌登录：`ya29.` OAuth access token，也接受整段 Cookie / 回传 JSON。
    async fn login_token(&self, token: &str, extra: &str) -> Result<AccountInfo> {
        let t = token.trim();
        if t.is_empty() {
            return Err(Error::other("谷歌云盘令牌不能为空"));
        }
        // 裸令牌（不含 Cookie/JSON 特征）直接当 access token
        let looks_like_cookie_or_json = t.contains('=') || t.starts_with('{') || t.starts_with('[');
        let s = if !looks_like_cookie_or_json {
            let mut s = session::Session::default();
            s.access_token = t.strip_prefix("Bearer ").unwrap_or(t).trim().to_string();
            s.saved_at = wp_core::util::now_ts().to_string();
            s
        } else {
            match session::parse_login_input(t) {
                Ok(s) => s,
                Err(_) if !extra.trim().is_empty() => session::parse_login_input(extra)?,
                Err(e) => return Err(e),
            }
        };
        self.apply_session(s).await
    }

    async fn logout(&self) -> Result<()> {
        self.api.clear()?;
        self.clear_cache();
        Ok(())
    }

    // ───────────── 浏览 ─────────────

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
        files::move_entries(self, paths, dest_dir).await
    }

    async fn copy_entries(&self, paths: &[String], dest_dir: &str) -> Result<OpReport> {
        files::copy_entries(self, paths, dest_dir).await
    }

    async fn search(&self, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
        search::search(self, keyword, dir).await
    }

    // ───────────── 传输 ─────────────

    async fn direct_link(&self, path: &str) -> Result<DirectLink> {
        download::direct_link(self, path).await
    }

    async fn download(
        &self,
        remote: &str,
        local: &Path,
        opts: &DownloadOptions,
        progress: ProgressFn,
    ) -> Result<u64> {
        download::download(self, remote, local, opts, progress).await
    }

    async fn upload(
        &self,
        local: &Path,
        remote_dir: &str,
        opts: &UploadOptions,
        progress: ProgressFn,
    ) -> Result<RemoteEntry> {
        upload::upload(self, local, remote_dir, opts, progress).await
    }

    // ───────────── 分享 ─────────────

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

    // ───────────── 回收站 ─────────────

    async fn recycle_list(&self) -> Result<Vec<RecycleEntry>> {
        recycle::recycle_list(self).await
    }

    async fn recycle_restore(&self, ids: &[String]) -> Result<OpReport> {
        recycle::recycle_restore(self, ids).await
    }

    async fn recycle_delete(&self, ids: &[String]) -> Result<OpReport> {
        recycle::recycle_delete(self, ids).await
    }

    async fn recycle_clear(&self) -> Result<OpReport> {
        recycle::recycle_clear(self).await
    }

    // ───────────── 缩略图 / 分类 / 探测 ─────────────

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        search::category_list(self, category).await
    }

    /// 写权限探测：在根目录建临时目录（`gdrive_e2e_probe_<hex>`）→ 彻底删除。
    async fn write_probe(&self) -> Result<String> {
        self.api.require_session()?;
        let suffix: u32 = rand::random();
        let name = format!("gdrive_e2e_probe_{suffix:08x}");
        let dir = files::ensure_dir(self, &format!("/{name}")).await?;
        match self
            .api
            .delete(
                &format!("/files/{}", dir.id),
                &[("supportsAllDrives", "true")],
                "写权限探测清理",
            )
            .await
        {
            Ok(_) => {
                self.clear_cache();
                Ok(format!("写权限正常：已创建并彻底删除临时目录 /{name}"))
            }
            Err(err) => {
                // 退化为移入回收站，避免残留
                let _ = self
                    .api
                    .patch_json(
                        &format!("/files/{}", dir.id),
                        &[("supportsAllDrives", "true")],
                        &json!({ "trashed": true }),
                        "写权限探测清理",
                    )
                    .await;
                self.clear_cache();
                Err(Error::other(format!(
                    "写权限探测：临时目录 /{name} 已创建但清理失败（{err}）"
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_name_falls_back_to_label() {
        assert_eq!(default_name(""), "谷歌云盘");
        assert_eq!(default_name("   "), "谷歌云盘");
        assert_eq!(default_name("我的谷歌云盘"), "我的谷歌云盘");
    }

    #[test]
    fn caps_matrix_is_truthful() {
        let c = drive_caps();
        // 登录：内置浏览器 + Cookie + 令牌；无扫码/短信/密码
        assert!(c.auth.browser);
        assert!(c.auth.cookie);
        assert!(c.auth.token);
        assert!(!c.auth.qr);
        assert!(!c.auth.sms);
        assert!(!c.auth.password);
        // 文件管理
        assert!(c.mkdir && c.rename && c.move_copy);
        // 传输
        assert!(c.upload && c.download && c.direct_link);
        // 搜索/分类/缩略图走 P1
        assert!(c.search && c.categories);
        // 分享/回收站
        assert!(c.share && c.share_info && c.share_save);
        assert!(c.recycle && c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        // 不支持的能力如实 false
        assert!(!c.cloud_add, "Google Drive 无离线下载/BT");
        assert!(!c.cloud_tasks);
        assert!(!c.upload_records, "Drive 无上传记录接口");
    }

    #[test]
    fn kind_is_gdrive() {
        assert_eq!(DriveKind::Gdrive.slug(), "gdrive");
        assert_eq!(DriveKind::Gdrive.label(), "谷歌云盘");
        assert_eq!(DriveKind::Gdrive.icon(), "R");
        assert_eq!(DriveKind::Gdrive.brand_color(), [66, 133, 244]);
        assert!(DriveKind::Gdrive.is_cloud());
    }
}
