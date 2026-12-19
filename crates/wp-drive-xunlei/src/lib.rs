//! 迅雷云盘（pan.xunlei.com）适配器。
//!
//! 协议依据：
//! * 开源实现 OpenList/Alist `drivers/thunder` 与 `thunder_browser`；
//! * YunX 的 `XunleiWebCredential` / `XunleiApi`（网页 token + 网页 captcha 签名）；
//! * pan.xunlei.com 当前网页 bundle 中的 `client_id` / 登录态 localStorage 键。
//!
//! 网页版与 App 版的 OAuth client 不同：本适配器以**网页登录**为主：
//! * localStorage `credentials_Xqp0kJBXWhwaTpB6`（access_token / refresh_token）
//! * `deviceid` Cookie 作为 `X-Device-Id`
//! * 网页 9 盐签名换 `X-Captcha-Token`
//! * 刷新走 JSON（不带 client_secret）
//!
//! 核心支持：令牌登录、内置浏览器登录、列目录、stat、建目录、重命名、
//! 移动/复制、删除（回收站）、上传（gcid + S3 兼容分片）、下载/直链。

mod api;
mod cloud;
mod download;
mod files;
mod recycle;
mod s3;
mod search;
mod session;
mod share;
mod thumb;
mod upload;

use api::{field_str, value_i64, Api};
use async_trait::async_trait;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wp_core::model::{
    AccountInfo, AuthCaps, CloudTask, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn,
    Quota, RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, ShareOptions};

// ───────────── 协议常量 ─────────────

pub(crate) const PAN_BASE: &str = "https://api-pan.xunlei.com";
pub(crate) const AUTH_BASE: &str = "https://xluser-ssl.xunlei.com";
/// 网页/客户端全局搜索服务（不挂在 api-pan 域名下）。
pub(crate) const SEARCH_BASE: &str = "https://api-shoulei-ssl.xunlei.com";

/// pan.xunlei.com 网页版 OAuth client（无 secret）。
pub(crate) const WEB_CLIENT_ID: &str = "Xqp0kJBXWhwaTpB6";
pub(crate) const WEB_CLIENT_VERSION: &str = "1.93.10";
pub(crate) const WEB_PACKAGE_NAME: &str = "pan.xunlei.com";
/// pan API 请求头里实际带的客户端版本（对齐 YunX 抓包）。
pub(crate) const API_CLIENT_VERSION: &str = "8.31.0.9726";

pub(crate) const WEB_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36";
pub(crate) const DESKTOP_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
pub(crate) const DESKTOP_SEC_CH_UA: &str =
    "\"Google Chrome\";v=\"131\", \"Chromium\";v=\"131\", \"Not_A Brand\";v=\"24\"";
pub(crate) const DESKTOP_SEC_CH_UA_MOBILE: &str = "?0";
pub(crate) const DESKTOP_SEC_CH_UA_PLATFORM: &str = "\"Windows\"";
/// 下载直链使用客户端 UA（对齐 OpenList thunder / thunder_browser）。
pub(crate) const DOWNLOAD_UA: &str =
    "Dalvik/2.1.0 (Linux; U; Android 12; M2004J7AC Build/SP1A.210812.016)";

/// 网页版 captcha_sign 的 9 条盐（顺序敏感；约 20 天轮换一次）。
pub(crate) const WEB_CAPTCHA_SALTS: [&str; 9] = [
    "DVM8BRQfJWDsIE0JbH5GCUM0z0jU1yGymBTj4Eyloazv1F+w0G7ig",
    "T",
    "a1fUxfjOO1/dW++DpGupRgw9P93L",
    "aktKbp+/lQc3MvlMHIupt65LjAgJOL6ttMFvTKK+7+WKubSf9rT",
    "SB/ne9FQUnQmWz4Wuv9KqKfGOBOCUubpHpECxOHfD4hNoMclYA2Yq",
    "sOZFBQ8IMFy3OFjAIf/eA65iqFvS9TIKzLyrhiT6",
    "ZhJdLgL7MGh2GanboB0yk",
    "Osf",
    "v",
];

pub(crate) const FILE_KIND_FOLDER: &str = "drive#folder";

/// 适配器实例。
pub struct XunleiDrive {
    id: String,
    name: String,
    pub(crate) api: Api,
    /// 下载用 HTTP 客户端（不设总超时）。
    pub(crate) http: reqwest::Client,
    pub(crate) cache: Mutex<files::PathCache>,
}

pub fn create(init: DriveInit) -> Result<Arc<dyn Drive>> {
    std::fs::create_dir_all(&init.data_dir)?;
    let api_http = wp_net::client::build_client(wp_net::client::ClientOptions {
        user_agent: WEB_UA.to_string(),
        timeout_secs: 60,
        connect_timeout_secs: 10,
        follow_redirects: false,
        no_proxy: true,
        http2: false,
    })?;
    let dl_http = wp_net::client::build_client(wp_net::client::ClientOptions {
        user_agent: DOWNLOAD_UA.to_string(),
        timeout_secs: 0,
        connect_timeout_secs: 30,
        follow_redirects: true,
        no_proxy: true,
        http2: false,
    })?;
    let api = Api::new(init.data_dir.clone(), api_http);
    let name = if init.name.trim().is_empty() {
        "迅雷云盘".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!("迅雷", "适配器初始化：id={} data_dir={:?}", init.id, init.data_dir);
    }
    Ok(Arc::new(XunleiDrive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(20))),
    }))
}

impl XunleiDrive {
    pub(crate) fn clear_cache(&self) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    async fn login_with_token(&self, text: &str, extra: &str) -> Result<AccountInfo> {
        let candidate = session::parse_token_input(text, extra)?;
        let temp = self.api.clone_with_session(candidate, false);
        if temp.snapshot().access_token.trim().is_empty() {
            temp.refresh_access(None).await?;
        }
        // 真实打一次 about 校验；401 时 temp 会自动刷新 token。
        temp.get("/drive/v1/about", &[], "GET:/drive/v1/about")
            .await?;
        let final_session = temp.snapshot();
        if final_session.access_token.trim().is_empty() {
            return Err(Error::auth("迅雷登录校验失败：未拿到 access_token"));
        }
        self.api.replace_session(final_session)?;
        self.clear_cache();
        self.account_info().await
    }

    async fn account_info(&self) -> Result<AccountInfo> {
        let about = self
            .api
            .get("/drive/v1/about", &[], "GET:/drive/v1/about")
            .await?;
        let root = api::data_of(&about);
        let quota = root.get("quota");
        let total = quota
            .and_then(|q| q.get("limit").or_else(|| q.get("total")))
            .and_then(value_i64)
            .unwrap_or(0)
            .max(0) as u64;
        let used = quota
            .and_then(|q| q.get("usage").or_else(|| q.get("used")))
            .and_then(value_i64)
            .unwrap_or(0)
            .max(0) as u64;
        let quota = if total > 0 || used > 0 {
            Some(Quota {
                total,
                used,
                free: total.saturating_sub(used),
            })
        } else {
            None
        };
        let s = self.api.snapshot();
        let me = self.api.user_me().await.ok();
        let me_name = me
            .as_ref()
            .and_then(|v| field_str(v, &["name", "nickname", "nickName"]))
            .unwrap_or_default();
        let me_phone = me
            .as_ref()
            .and_then(|v| field_str(v, &["phone_number", "phone", "mobile"]))
            .unwrap_or_default();
        let me_email = me
            .as_ref()
            .and_then(|v| field_str(v, &["email"]))
            .unwrap_or_default();
        let display_name = if !me_name.trim().is_empty() {
            me_name
        } else if !s.nickname.trim().is_empty() {
            s.nickname.clone()
        } else if !s.user_id.trim().is_empty() {
            s.user_id.clone()
        } else {
            let from_about = field_str(root, &["nickname", "nickName", "name", "username"]);
            from_about.unwrap_or_else(|| "迅雷云盘用户".to_string())
        };
        let user_name = if !me_phone.trim().is_empty() {
            me_phone
        } else if !me_email.trim().is_empty() {
            me_email
        } else if !s.phone.trim().is_empty() {
            s.phone.clone()
        } else if !s.email.trim().is_empty() {
            s.email.clone()
        } else {
            s.user_id.clone()
        };
        let mut extra = serde_json::Map::new();
        if let Some(q) = quota.as_ref() {
            extra.insert(
                "quota".into(),
                serde_json::json!({"total": q.total, "used": q.used, "free": q.free}),
            );
        }
        if let Some(q) = root.get("quota") {
            extra.insert("quota_raw".into(), q.clone());
        }
        Ok(AccountInfo {
            display_name,
            user_name,
            user_id: s.user_id,
            vip: String::new(),
            quota,
            extra,
        })
    }
}

#[async_trait]
impl Drive for XunleiDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Xunlei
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
                browser: true,
                ..Default::default()
            },
            direct_link: true,
            search: true,
            share: true,
            share_info: true,
            share_save: true,
            recycle: true,
            recycle_list: true,
            recycle_restore: true,
            recycle_delete: true,
            recycle_clear: true,
            cloud_add: true,
            cloud_tasks: true,
            categories: true,
            ..DriveCaps::default()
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

    /// 内置浏览器登录把 localStorage 登录态 JSON 通过 Cookie 通道交回来。
    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        self.login_with_token(text, "").await
    }

    async fn logout(&self) -> Result<()> {
        let _ = self.api.clear();
        let _ = std::fs::remove_file(session::cred_path(&self.api.data_dir));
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
        let dir = self.ensure_dir("/").await?;
        let _ = dir;
        files::create_folder(self, "", "/", &name).await?;
        let path = format!("/{name}");
        let _ = files::delete(self, &[path]).await;
        Ok("迅雷云盘写入正常".to_string())
    }

    async fn create_share(
        &self,
        paths: &[String],
        opts: &ShareOptions,
    ) -> Result<ShareInfo> {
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

    async fn save_shared(
        &self,
        url: &str,
        password: &str,
        dest_dir: &str,
    ) -> Result<OpReport> {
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

    async fn cloud_add(&self, url: &str, dest_dir: &str) -> Result<String> {
        cloud::add(self, url, dest_dir).await
    }

    async fn cloud_tasks(&self) -> Result<Vec<CloudTask>> {
        cloud::tasks(self).await
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        search::category_list(self, category).await
    }
}

/// 测试/工具用：校验网页登录态文本能被解析出 token（不发网络请求）。
pub fn parse_login_text(text: &str) -> Result<(String, String)> {
    let s = session::parse_token_input(text, "")?;
    Ok((s.access_token, s.refresh_token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_localstorage_dump() {
        let text = r#"{
          "credentials": {
            "credentials_Xqp0kJBXWhwaTpB6": "{\"access_token\":\"eyJhbGciOiJub25lIn0.eyJzdWIiOiIxMjMifQ.\",\"refresh_token\":\"a1.rt\"}"
          },
          "cookies": "deviceid=abc.0123456789abcdef0123456789abcdef"
        }"#;
        let (access, refresh) = parse_login_text(text).unwrap();
        assert!(access.starts_with("eyJ"));
        assert_eq!(refresh, "a1.rt");
    }

    #[test]
    fn caps_advertises_completed_features() {
        let dir = std::env::temp_dir().join(format!(
            "wp-xunlei-caps-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let drive = create(DriveInit {
            id: "xunlei".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let c = drive.caps();
        assert!(c.search && c.share && c.share_info && c.share_save);
        assert!(c.recycle && c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(c.cloud_add && c.cloud_tasks && c.categories);
        assert!(!c.upload_records);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
