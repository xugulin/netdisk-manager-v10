//! 中国移动云盘（yun.139.com，原和彩云）适配器。
//!
//! 协议逆向自网页端 bundle（2026-12 版本，`app.bb3a2ae2.js` + chunk）与内置浏览器真机抓包：
//!
//! * 鉴权：Cookie `authorization` 原值（`Basic base64("pc:手机号:auth_token")`，非 HttpOnly）；
//!   由内置浏览器登录后采集，或手工粘贴 Cookie / authorization；
//! * 签名：所有业务接口带 `mcloud-sign: time,key,sign`（见 [`api`]）；
//! * 文件：`personal-kd-njs.yun.139.com/hcy`，fileId 定位（根 `/`），
//!   列表/建目录/改名/移动/复制/删除到回收站/回收站恢复/彻底删除/清空；
//! * 上传：create（SHA256 + partInfos）→ PUT 预签名 URL → complete；≤200MB 单分片、
//!   20MB 分片、100 片/批（>2GB 用 getUploadUrl 取后续分片地址）；
//! * 下载：getDownloadUrl → OBS 预签名（900s，Range/206；HEAD 会 403）；
//! * 搜索：`search-njs.yun.139.com/search/SearchFile`；分类：`/hcy/file/search` + categoryList；
//! * 分享：创建（share-kd getOutLink）、列表/取消（旧网关 outlink/v1.0）、详情
//!   （getOutLinkInfoV6）、转存（createOuterLinkBatchOprTask，同账号不能转存自己的分享）；
//! * 缩略图：`thumbnailUrls[{style,url}]`（CDN 无需登录头）；
//! * 云添加（离线下载/BT）与上传记录：网页端未发现对应接口，不支持。
//!
//! 登录后账号/容量：`POST user-njs.yun.139.com/user/disk/quota/detail`（单位 MB → 字节）。

mod api;
mod download;
mod files;
mod recycle;
mod search;
mod session;
mod share;
mod thumb;
mod upload;

use api::{ReqOpts, USER_BASE};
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
pub struct YidongDrive {
    id: String,
    name: String,
    pub(crate) api: api::Api,
    /// 下载/缩略图/上传 PUT 用 HTTP 客户端（不设总超时，跟随重定向）。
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
    let api = api::Api::new(init.data_dir.clone(), api_http);
    let name = if init.name.trim().is_empty() {
        "移动云盘".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!(
            "移动",
            "适配器初始化：id={} data_dir={:?}",
            init.id,
            init.data_dir
        );
    }
    Ok(Arc::new(YidongDrive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(20))),
    }))
}

impl YidongDrive {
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

    /// 查询容量（MB → 字节）；`None` 表示没有 userDomainId 或容量为 0。
    async fn quota_bytes(&self) -> Result<Option<Quota>> {
        let s = self.api.snapshot();
        if s.ud_id.trim().is_empty() {
            return Ok(None);
        }
        let body = json!({
            "userDomainId": s.ud_id,
            "commonAccountInfo": {"account": s.account, "accountType": 1},
        });
        let data = self
            .api
            .post(
                &format!("{USER_BASE}/disk/quota/detail"),
                &body,
                ReqOpts::user(),
            )
            .await?;
        let disk_mb = data.get("diskSize").and_then(Value::as_u64).unwrap_or(0);
        let free_mb = data
            .get("freeDiskSize")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let used_mb = data
            .get("quotaList")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|q| q.get("driveType").and_then(Value::as_u64) == Some(1))
                    .or_else(|| arr.first())
            })
            .and_then(|q| q.get("usedSize"))
            .and_then(Value::as_u64)
            .unwrap_or_else(|| disk_mb.saturating_sub(free_mb));
        if disk_mb == 0 && used_mb == 0 {
            return Ok(None);
        }
        const MIB: u64 = 1024 * 1024;
        let total = disk_mb.saturating_mul(MIB);
        let used = used_mb.saturating_mul(MIB);
        let free = if free_mb > 0 {
            free_mb.saturating_mul(MIB)
        } else {
            total.saturating_sub(used)
        };
        Ok(Some(Quota { total, used, free }))
    }

    async fn login_with_token(&self, text: &str, _extra: &str) -> Result<AccountInfo> {
        let mut s = session::parse_login_input(text)?;
        s.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        if s.user_id.is_empty() {
            s.user_id = s.ud_id.clone();
        }
        self.api.replace_session(s)?;
        self.clear_cache();
        match self.account_info().await {
            Ok(info) => Ok(info),
            Err(e) => {
                // 校验失败（登录态无效/签名失败/网络异常）时清掉刚写入的会话，避免半登录。
                let _ = self.api.clear();
                Err(e)
            }
        }
    }

    async fn account_info(&self) -> Result<AccountInfo> {
        let s = self.api.snapshot();
        if s.authorization.trim().is_empty() {
            return Err(Error::auth(
                "移动云盘未登录：请使用内置浏览器登录，或导入 Cookie / authorization",
            ));
        }
        let quota = match self.quota_bytes().await {
            Ok(q) => q,
            Err(e) if e.is_auth() => return Err(e),
            Err(e) => {
                wp_core::log_warn!("移动", "查询容量失败（不影响登录态）：{e}");
                None
            }
        };
        if let Some(q) = &quota {
            self.api.update_usage(q.used, q.total);
        }
        let display_name = if !s.display_name.trim().is_empty() {
            s.display_name.clone()
        } else if !s.account.trim().is_empty() {
            session::mask_phone(&s.account)
        } else {
            "移动云盘用户".to_string()
        };
        let mut extra = serde_json::Map::new();
        if !s.prov_code.is_empty() {
            extra.insert("provCode".into(), json!(s.prov_code));
        }
        if !s.ud_id.is_empty() {
            extra.insert("userDomainId".into(), json!(s.ud_id));
        }
        extra.insert("usedSpace".into(), json!(quota.as_ref().map(|q| q.used).unwrap_or(0)));
        extra.insert(
            "totalSpace".into(),
            json!(quota.as_ref().map(|q| q.total).unwrap_or(0)),
        );
        Ok(AccountInfo {
            display_name,
            user_name: s.account.clone(),
            user_id: if s.user_id.trim().is_empty() {
                s.ud_id.clone()
            } else {
                s.user_id.clone()
            },
            // 网页端未提供会员等级（权益接口需旧网关签名，非必需），保持空。
            vip: String::new(),
            quota,
            extra,
        })
    }
}

#[async_trait]
impl Drive for YidongDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Yidong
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

    /// 内置浏览器登录回传 JSON / Cookie 文本，统一解析。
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
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            let rep = files::delete(self, std::slice::from_ref(&path)).await;
            let ok = rep.map(|r| r.failed == 0).unwrap_or(false);
            if ok && files::resolve(self, &path).await.is_err() {
                deleted = true;
                break;
            }
        }
        // 彻底删除回收站里的探针（只按名字/ID 删自己的，清空回收站会误删用户条目）。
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
                "移动云盘写权限探测失败：临时目录已创建但删除未成功，请稍后重试",
            ));
        }
        Ok("移动云盘写入正常".to_string())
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
            "移动云盘网页端没有上传记录接口（传输列表为页面内存态）",
        ))
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        search::category_list(self, category).await
    }
}

/// 测试/工具用：解析登录文本，返回 `(authorization, ud_id)`（不发网络请求）。
pub fn parse_login_text(text: &str) -> Result<(String, String)> {
    let s = session::parse_login_input(text)?;
    Ok((s.authorization, s.ud_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_advertises_completed_features() {
        let dir = std::env::temp_dir().join(format!(
            "wp-yidong-caps-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let drive = create(DriveInit {
            id: "yidong".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let c = drive.caps();
        assert!(c.auth.token && c.auth.cookie && c.auth.browser && !c.auth.qr);
        assert!(c.mkdir && c.rename && c.move_copy && c.search);
        assert!(c.share && c.share_info && c.share_save);
        assert!(c.recycle && c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(c.upload && c.download && c.direct_link);
        assert!(c.categories);
        assert!(!c.upload_records && !c.cloud_add && !c.cloud_tasks);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_login_text_helper() {
        let auth = session::encode_authorization("13800001234", "fake-token|1|RCS|0|sig");
        let text = format!("authorization={auth}; ud_id=1100000000000000001; skey=s/key+=");
        let (a, u) = parse_login_text(&text).unwrap();
        assert_eq!(a, auth);
        assert_eq!(u, "1100000000000000001");
    }

    #[test]
    fn account_requires_login() {
        let dir = std::env::temp_dir().join(format!(
            "wp-yidong-account-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let drive = create(DriveInit {
            id: "yidong".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(drive.account()).unwrap_err();
        assert!(err.is_auth());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
