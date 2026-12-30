//! 联通云盘（pan.wo.cn）适配器。
//!
//! 协议逆向自网页端 bundle（2026-12 版本，`chunk-6edfc6d6` / `app` 等）：
//!
//! * API 基址 `https://panservice.mail.wo.cn`，业务 RPC 统一走
//!   `POST /wohome/dispatcher`（AES-128-CBC + MD5 签名，见 [`api`]）；
//! * 登录态：网页 `WoCloud-Web-Token` Cookie / localStorage `wocloudinfo`
//!   里的 UUID token；`X-YP-Device-Id` 取 localStorage `deviceId`；
//! * 账号容量：`GET /api/bff/member/info/call/card`；
//! * 文件管理用内部 32 位 `id`，下载/分享用长 `fid`；
//! * 分享短链 `https://pan.wo.cn/s/<code>` 302 到 `share_code?shareId=<内部UUID>`；
//!   公开分享查询用固定 clientSecret 加密（`QueryShareInfo`/`ShareFileDetail`/
//!   `QueryShareFiles`），转存 `ReceiveShare` 仍用 token key；
//! * 上传走 `hyupload.pan.wo.cn/openapi/client/upload2C` 分片（8MB 分片，
//!   最后一片可大于 8MB；`fileInfo` 用 token 前 16 位 AES 加密）。
//!
//! 支持：Token/Cookie/浏览器登录、列目录、stat、建目录、重命名、移动/复制、
//! 删除（回收站）、搜索、分类、分享/转存/取消分享、上传、下载/直链、上传记录、
//! 缩略图。云添加（离线下载）无对应接口。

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
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wp_core::model::{
    AccountInfo, AuthCaps, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn, Quota,
    RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions, UploadRecord,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, ShareOptions};

/// 适配器实例。
pub struct UnicomDrive {
    id: String,
    name: String,
    pub(crate) api: Api,
    /// 下载/跳转用 HTTP 客户端（不设总超时，跟随重定向）。
    pub(crate) http: reqwest::Client,
    pub(crate) cache: Mutex<files::PathCache>,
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
    let api = Api::new(init.data_dir.clone(), api_http);
    let name = if init.name.trim().is_empty() {
        "联通云盘".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!(
            "联通",
            "适配器初始化：id={} data_dir={:?}",
            init.id,
            init.data_dir
        );
    }
    Ok(Arc::new(UnicomDrive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(20))),
    }))
}

impl UnicomDrive {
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

    async fn login_with_token(&self, text: &str, _extra: &str) -> Result<AccountInfo> {
        let mut s = session::parse_login_input(text)?;
        if s.device_id.trim().is_empty() {
            s.device_id = uuid::Uuid::new_v4().to_string();
        }
        // 用账号接口校验 token，同时拿到容量。
        let card = self.api.fetch_member_card(&s.token).await?;
        s.used_space = card.used;
        s.total_space = card.total;
        if s.vip.trim().is_empty() {
            s.vip = if card.vip_level == 99999 {
                "普通会员".to_string()
            } else if !card.vip_name.trim().is_empty() && !card.vip_name.contains("尚未开通") {
                card.vip_name.trim().to_string()
            } else if card.vip_level > 0 {
                format!("会员 Lv{}", card.vip_level)
            } else {
                String::new()
            };
        }
        s.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.api.replace_session(s)?;
        self.clear_cache();
        // 只给 token 时没有 wocloudinfo 里的昵称/手机号：从云端条目 creator 兜底取账号，
        // 让账号栏尽量显示真实标识（浏览器登录会直接带全量 userInfo，不会走到这里）。
        // 注意必须在会话已落盘后再调接口（call_token 用当前会话的 token）。
        let cur = self.api.snapshot();
        if cur.user_name.trim().is_empty() {
            if let Ok(data) = self
                .api
                .call_token(
                    "QueryAllFiles",
                    serde_json::json!({
                        "spaceType": "0",
                        "parentDirectoryId": "0",
                        "pageNum": 0,
                        "pageSize": 1,
                        "sortRule": 0,
                        "clientId": api::CLIENT_ID,
                    }),
                )
                .await
            {
                if let Some(creator) = data
                    .get("files")
                    .and_then(|f| f.as_array())
                    .and_then(|a| a.first())
                    .and_then(|v| api::field_str(v, &["creator", "creatorName"]))
                {
                    if !creator.trim().is_empty() {
                        let mut cur = self.api.snapshot();
                        cur.user_name = creator.clone();
                        if cur.user_id.trim().is_empty() {
                            cur.user_id = creator;
                        }
                        if cur.display_name.trim().is_empty() {
                            cur.display_name = mask_phone(&cur.user_name);
                        }
                        self.api.replace_session(cur)?;
                    }
                }
            }
        }
        let cur = self.api.snapshot();
        if cur.display_name.trim().is_empty() && !cur.user_name.trim().is_empty() {
            let mut cur = cur;
            cur.display_name = mask_phone(&cur.user_name);
            self.api.replace_session(cur)?;
        }
        self.account_info().await
    }

    async fn account_info(&self) -> Result<AccountInfo> {
        let s = self.api.snapshot();
        if s.token.trim().is_empty() {
            return Err(Error::auth("联通云盘未登录：请先登录或导入 Token/Cookie"));
        }
        let card = self.api.fetch_member_card(&s.token).await?;
        self.api.update_usage(card.used, card.total);
        let quota = if card.total > 0 || card.used > 0 {
            Some(Quota {
                total: card.total,
                used: card.used,
                free: card.total.saturating_sub(card.used),
            })
        } else {
            None
        };
        let s = self.api.snapshot();
        let display_name = if !s.display_name.trim().is_empty() {
            s.display_name.clone()
        } else if !s.user_name.trim().is_empty() {
            s.user_name.clone()
        } else {
            "联通云盘用户".to_string()
        };
        let vip = if !s.vip.trim().is_empty() {
            s.vip.clone()
        } else if card.vip_level == 99999 {
            "普通会员".to_string()
        } else if !card.vip_name.trim().is_empty() && !card.vip_name.contains("尚未开通") {
            card.vip_name.trim().to_string()
        } else if card.vip_level > 0 {
            format!("会员 Lv{}", card.vip_level)
        } else {
            String::new()
        };
        let mut extra = serde_json::Map::new();
        extra.insert("vipLevel".into(), serde_json::json!(card.vip_level));
        extra.insert("vipName".into(), serde_json::json!(card.vip_name));
        extra.insert("usedSpace".into(), serde_json::json!(card.used));
        extra.insert("allSpace".into(), serde_json::json!(card.total));
        if !s.device_id.trim().is_empty() {
            extra.insert("deviceId".into(), serde_json::json!(s.device_id));
        }
        Ok(AccountInfo {
            display_name,
            user_name: s.user_name,
            user_id: s.user_id,
            vip,
            quota,
            extra,
        })
    }
}

/// 手机号打码：`13800001234` → `138****1234`；非手机号原样返回。
fn mask_phone(s: &str) -> String {
    let chars: Vec<char> = s.trim().chars().collect();
    if chars.len() >= 7 && chars.iter().all(|c| c.is_ascii_digit()) {
        let head: String = chars[..3].iter().collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        format!("{head}****{tail}")
    } else {
        s.trim().to_string()
    }
}

#[async_trait]
impl Drive for UnicomDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Unicom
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
            cloud_add: false,
            cloud_tasks: false,
            upload_records: true,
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

    /// 内置浏览器登录把 `wocloudinfo` + `deviceId` + Cookie 回传，这里统一解析。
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
        files::stat(self, path).await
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
        files::ensure_dir(self, &path).await?;
        let _ = files::delete(self, &[path]).await;
        Ok("联通云盘写入正常".to_string())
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

    async fn upload_records(&self, limit: usize) -> Result<Vec<UploadRecord>> {
        upload::upload_records(self, limit).await
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        search::category_list(self, category).await
    }
}

/// 测试/工具用：校验登录态文本能解析出 token 与设备 ID（不发网络请求）。
pub fn parse_login_text(text: &str) -> Result<(String, String)> {
    let s = session::parse_login_input(text)?;
    Ok((s.token, s.device_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_cookie_dump() {
        let text = r#"{"wocloudinfo":"IntcInVzZXJcIjp7XCJ0b2tlblwiOlwiMTExMTExMTEtMjIyMi00MzMzLTg0NDQtNTU1NTU1NTU1NTU1XCIsXCJ1c2VySW5mb1wiOntcInVzZXJOYW1lXCI6XCJ3b19hYmNcIixcInJlYWxVc2VySWRcIjpcIjE4NVwiLFwidXNlcklkXCI6XCIxODVcIn19fSI=","deviceId":"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee","__cookies":"clientId=1001000021; WoCloud-Web-Token=%2211111111-2222-4333-8444-555555555555%22"}"#;
        let (token, device) = parse_login_text(text).unwrap();
        assert_eq!(token, "11111111-2222-4333-8444-555555555555");
        assert_eq!(device, "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee");
    }

    #[test]
    fn mask_phone_number() {
        assert_eq!(mask_phone("13800001234"), "138****1234");
        assert_eq!(mask_phone("wo_abc"), "wo_abc");
        assert_eq!(mask_phone(""), "");
    }

    #[test]
    fn caps_advertises_completed_features() {
        let dir = std::env::temp_dir().join(format!(
            "wp-unicom-caps-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let drive = create(DriveInit {
            id: "unicom".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let c = drive.caps();
        assert!(c.auth.token && c.auth.cookie && c.auth.browser);
        assert!(c.mkdir && c.rename && c.move_copy && c.search);
        assert!(c.share && c.share_info && c.share_save);
        assert!(c.recycle && c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(c.upload && c.download && c.direct_link);
        assert!(c.upload_records && c.categories);
        assert!(!c.cloud_add && !c.cloud_tasks);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
