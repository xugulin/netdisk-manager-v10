//! 阿里云盘（www.alipan.com）适配器。
//!
//! 协议逆向自网页端 `drive 6.8.12` bundle（`https://g.alicdn.com/aliyun-drive-fe/aliyun-drive/6.8.12-web/web/bundle.js`）
//! 与内置浏览器真机抓包：
//!
//! * 鉴权：`Authorization: Bearer <access_token>`（不是 Cookie）；access_token 在登录后写入
//!   `localStorage.token`（JSON，含 `access_token`/`refresh_token`/`token_type`/`user_id`/
//!   `default_drive_id`/`nick_name` 等），由内置浏览器登录采集；过期用
//!   `POST https://api.alipan.com/token/refresh`（refresh_token）自动刷新；
//! * 公共头：`X-Canary: client=web,app=adrive,version=v6.8.12`、`x-device-id: <cna>`；
//! * 文件：`api.alipan.com`；`file_id` 定位（根 `root`），列表 `/adrive/v3/file/list`；
//!   建目录 `/adrive/v2/file/createWithFolders`、改名 `/adrive/v3/file/update`、
//!   移动 `/adrive/v3/file/move`、复制 `/v2/file/copy`、删除进回收站 `/v2/recyclebin/trash`；
//! * 回收站：`/adrive/v2/recyclebin/list`、恢复 `/v2/recyclebin/restore`、彻底删除
//!   `/v3/file/delete`（网页端批量操作走 `/v2/batch`，本适配器逐条调用单条接口）；
//! * 下载：`/v2/file/get_download_url` → OSS 预签名直链（`expire_sec` 默认 900s，Range/206）；
//! * 上传：`/adrive/v2/file/createWithFolders`（SHA1 `content_hash`，`type:"file"`）→
//!   分片 PUT 预签名 `upload_url`（200/409 均视为成功）→ `/v2/file/complete`；
//!   超过首批 100 片时用 `/v2/file/get_upload_url` 续取；`rapid_upload=true` 秒传；
//! * 搜索：`/adrive/v3/file/search`（`query: name match "..."`）；
//! * 分享：创建 `/adrive/v2/share_link/create`、列表 `/adrive/v3/share_link/list`、
//!   取消 `/adrive/v2/share_link/cancel`、提取码令牌 `/v2/share_link/get_share_token`、
//!   匿名信息 `/adrive/v3/share_link/get_share_by_anonymous`、分享文件列表
//!   `/adrive/v2/file/list_by_share`（`x-share-token`）、转存 `/v2/file/copy`（`x-share-token`）；
//! * 缩略图：列表项 `thumbnail` 字段（CDN 直链，无需登录头）；
//! * 账号容量：`/adrive/v1/user/getUserCapacityInfo` → `drive_capacity_details`。
//!
//! 未验证/限制见 `docs/阿里云盘适配器.md`。

mod api;
mod download;
mod files;
mod recycle;
mod search;
mod session;
mod share;
mod thumb;
mod upload;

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
pub struct AlipanDrive {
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
        "阿里云盘".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!("阿里", "适配器初始化：id={} data_dir={:?}", init.id, init.data_dir);
    }
    Ok(Arc::new(AlipanDrive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(20))),
    }))
}

impl AlipanDrive {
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

    /// 补全用户信息 / 默认 drive_id（`POST /v2/user/get`）。
    pub(crate) async fn ensure_identity(&self) -> Result<()> {
        let s = self.api.snapshot();
        if !s.drive_id.trim().is_empty() && !s.user_id.trim().is_empty() {
            return Ok(());
        }
        let data = self
            .api
            .post(&format!("{}/v2/user/get", api::API_BASE), &json!({}))
            .await?;
        let user_id = api::vstr(data.get("user_id"));
        let drive_id = {
            let d = api::vstr(data.get("default_drive_id"));
            if d.is_empty() {
                api::vstr(data.get("drive_id"))
            } else {
                d
            }
        };
        let nick = api::vstr(data.get("nick_name"));
        // 优先用打码后的 `user_name`（如 `138***1234`）；`phone` 是明文手机号，不落盘。
        let user_name = {
            let u = api::vstr(data.get("user_name"));
            if !u.is_empty() {
                u
            } else {
                session::mask_phone(&api::vstr(data.get("phone")))
            }
        };
        self.api
            .update_identity(&user_id, &drive_id, &nick, &user_name);
        let _ = data.get("resource_drive_id").and_then(Value::as_str);
        Ok(())
    }

    /// 查询容量（字节）。优先 `/adrive/v1/user/getUserCapacityInfo`，失败回退
    /// `/adrive/v1/user/driveCapacityDetails`。
    async fn quota_bytes(&self) -> Result<Option<Quota>> {
        let s = self.api.snapshot();
        if s.access_token.trim().is_empty() {
            return Ok(None);
        }
        let mut data: Option<Value> = None;
        let mut last_err: Option<Error> = None;
        for (path, body) in [
            ("/adrive/v1/user/getUserCapacityInfo", json!({})),
            ("/adrive/v1/user/driveCapacityDetails", json!({})),
        ] {
            match self
                .api
                .post(&format!("{}{}", api::API_BASE, path), &body)
                .await
            {
                Ok(d) => {
                    if parse_quota(&d).is_some() {
                        data = Some(d);
                        break;
                    }
                }
                Err(e) => {
                    if e.is_auth() {
                        return Err(e);
                    }
                    last_err = Some(e);
                }
            }
        }
        if let Some(d) = data {
            return Ok(parse_quota(&d));
        }
        if let Some(e) = last_err {
            wp_core::log_warn!("阿里", "查询容量失败（不影响登录态）：{e}");
        }
        Ok(None)
    }

    async fn login_with_token(&self, text: &str, _extra: &str) -> Result<AccountInfo> {
        let mut s = session::parse_login_input(text)?;
        if s.device_id.trim().is_empty() {
            s.device_id = session::new_device_id();
        }
        s.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.api.replace_session(s)?;
        self.clear_cache();
        match self.account_info().await {
            Ok(info) => Ok(info),
            Err(e) => {
                // 校验失败（令牌无效/网络异常）时清掉刚写入的会话，避免半登录。
                let _ = self.api.clear();
                Err(e)
            }
        }
    }

    async fn account_info(&self) -> Result<AccountInfo> {
        let s = self.api.snapshot();
        if s.access_token.trim().is_empty() {
            return Err(Error::auth(
                "阿里云盘未登录：请使用内置浏览器登录，或粘贴 localStorage.token（access_token）",
            ));
        }
        // 先用 /v2/user/get 校验令牌并补齐用户信息；401 会由 api 层刷新/报 Auth。
        self.ensure_identity().await?;
        let quota = match self.quota_bytes().await {
            Ok(q) => q,
            Err(e) if e.is_auth() => return Err(e),
            Err(e) => {
                wp_core::log_warn!("阿里", "查询容量失败（不影响登录态）：{e}");
                None
            }
        };
        if let Some(q) = &quota {
            self.api.update_usage(q.used, q.total);
        }
        let s = self.api.snapshot();
        let display_name = if !s.nick_name.trim().is_empty() {
            s.nick_name.clone()
        } else if !s.display_name.trim().is_empty() {
            s.display_name.clone()
        } else if !s.user_name.trim().is_empty() {
            session::mask_phone(&s.user_name)
        } else {
            "阿里云盘用户".to_string()
        };
        let user_name = if s.user_name.trim().is_empty() {
            if !s.user_id.trim().is_empty() {
                s.user_id.clone()
            } else {
                String::new()
            }
        } else {
            s.user_name.clone()
        };
        let mut extra = serde_json::Map::new();
        if !s.drive_id.is_empty() {
            extra.insert("driveId".into(), json!(s.drive_id));
        }
        if !s.resource_drive_id.is_empty() {
            extra.insert("resourceDriveId".into(), json!(s.resource_drive_id));
        }
        if !s.backup_drive_id.is_empty() {
            extra.insert("backupDriveId".into(), json!(s.backup_drive_id));
        }
        extra.insert(
            "usedSpace".into(),
            json!(quota.as_ref().map(|q| q.used).unwrap_or(0)),
        );
        extra.insert(
            "totalSpace".into(),
            json!(quota.as_ref().map(|q| q.total).unwrap_or(0)),
        );
        Ok(AccountInfo {
            display_name,
            user_name,
            user_id: if s.user_id.trim().is_empty() {
                s.drive_id.clone()
            } else {
                s.user_id.clone()
            },
            // 网页端会员信息走 member/business 域（未接入），保持空。
            vip: String::new(),
            quota,
            extra,
        })
    }
}

/// 从容量响应里解析已用/总容量（字节）。
pub(crate) fn parse_quota(data: &Value) -> Option<Quota> {
    fn num(v: Option<&Value>) -> Option<u64> {
        v.and_then(|x| x.as_u64())
            .or_else(|| v.and_then(|x| x.as_str()).and_then(|s| s.parse::<u64>().ok()))
    }
    let details = data.get("drive_capacity_details").unwrap_or(data);
    let used = num(details.get("drive_used_size"))
        .or_else(|| num(details.get("used_size")))
        .or_else(|| num(data.get("drive_used_size")))
        .or_else(|| num(data.get("used_size")))
        .or_else(|| num(data.get("usedSpace")))
        .unwrap_or(0);
    let total = num(details.get("drive_total_size"))
        .or_else(|| num(details.get("total_size")))
        .or_else(|| num(data.get("drive_total_size")))
        .or_else(|| num(data.get("total_size")))
        .or_else(|| num(data.get("totalSpace")))
        .unwrap_or(0);
    if total == 0 && used == 0 {
        return None;
    }
    let free = total.saturating_sub(used.min(total));
    Some(Quota {
        total,
        used: used.min(total),
        free,
    })
}

#[async_trait]
impl Drive for AlipanDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Alipan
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
            // 分享：网页端所有分享接口都带 `x-signature`（secp256k1 设备会话签名，见
            // bundle `enableSignature` / `genSignature`）；只带 Bearer + X-Canary 直连
            // 实测 `/adrive/v2/share_link/create`、`/adrive/v3/share_link/list` 均
            // `403 Forbidden`（create 附带 display_message「请升级至最新版本使用此功能」）。
            // 本适配器未实现设备签名会话，因此如实置 false（不伪造）。
            share: false,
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

    /// 内置浏览器登录回传 JSON / localStorage.token / Bearer 头，统一解析。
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

    /// 写权限探测：临时建目录 → 删到回收站 → 彻底删除回收站里的探针。
    async fn write_probe(&self) -> Result<String> {
        let name = format!(".wp_probe_{}", wp_core::util::random_hex(8));
        let path = format!("/{name}");
        let probe = files::ensure_dir(self, &path).await?;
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
        // 彻底删除回收站里的探针（只按名字/ID 删自己的，绝不清空回收站）。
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
                "阿里云盘写权限探测失败：临时目录已创建但删除未成功，请稍后重试",
            ));
        }
        Ok("阿里云盘写入正常".to_string())
    }

    // ───────────── 分享：当前不支持（需设备签名 x-signature，见 caps 注释） ─────────────

    async fn create_share(&self, _paths: &[String], _opts: &ShareOptions) -> Result<ShareInfo> {
        Err(share_unsupported())
    }

    async fn list_shares(&self) -> Result<Vec<ShareInfo>> {
        Err(share_unsupported())
    }

    async fn cancel_shares(&self, _ids: &[String]) -> Result<OpReport> {
        Err(share_unsupported())
    }

    async fn share_info(&self, _url: &str, _password: &str) -> Result<ShareDetail> {
        Err(share_unsupported())
    }

    async fn save_shared(&self, _url: &str, _password: &str, _dest_dir: &str) -> Result<OpReport> {
        Err(share_unsupported())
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
            "阿里云盘网页端没有上传记录接口（传输列表为页面内存态）",
        ))
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        search::category_list(self, category).await
    }
}

/// 分享暂不支持的统一错误（附真机证据与原因）。
fn share_unsupported() -> Error {
    Error::unsupported(
        "阿里云盘分享暂不支持：网页端分享接口（create/list/cancel）要求 `x-signature` 设备会话签名（secp256k1），仅带 Bearer 直连真实账号实测返回 403 Forbidden（create 的 display_message 为「请升级至最新版本使用此功能」）；本适配器未实现设备签名，详见 docs/阿里云盘适配器.md",
    )
}

/// 测试/工具用：解析登录文本，返回 `(access_token, user_id)`（不发网络请求）。
pub fn parse_login_text(text: &str) -> Result<(String, String)> {
    let s = session::parse_login_input(text)?;
    Ok((s.access_token, s.user_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_advertises_completed_features() {
        let dir = std::env::temp_dir().join(format!(
            "wp-alipan-caps-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let drive = create(DriveInit {
            id: "alipan".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        assert_eq!(drive.kind(), DriveKind::Alipan);
        assert_eq!(drive.name(), "阿里云盘");
        let c = drive.caps();
        assert!(c.auth.token && c.auth.cookie && c.auth.browser && !c.auth.qr);
        assert!(c.mkdir && c.rename && c.move_copy && c.search);
        // 分享因缺少设备签名（x-signature）未接入：如实为 false
        assert!(!c.share && !c.share_info && !c.share_save);
        assert!(c.recycle && c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(c.upload && c.download && c.direct_link);
        assert!(c.categories);
        assert!(!c.upload_records && !c.cloud_add && !c.cloud_tasks);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_login_text_helper() {
        let text = r#"{"access_token":"fake-access-token-1234567890","refresh_token":"fake-r","token_type":"Bearer","user_id":"u123"}"#;
        let (a, u) = parse_login_text(text).unwrap();
        assert_eq!(a, "fake-access-token-1234567890");
        assert_eq!(u, "u123");
    }

    #[test]
    fn account_requires_login() {
        let dir = std::env::temp_dir().join(format!(
            "wp-alipan-account-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let drive = create(DriveInit {
            id: "alipan".into(),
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
        assert!(err.is_auth(), "err={err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_quota_shapes() {
        let q = parse_quota(&json!({"drive_capacity_details":{"drive_used_size":100,"drive_total_size":1000}})).unwrap();
        assert_eq!(q.total, 1000);
        assert_eq!(q.used, 100);
        assert_eq!(q.free, 900);
        let q = parse_quota(&json!({"drive_used_size":10,"drive_total_size":100})).unwrap();
        assert_eq!((q.used, q.total, q.free), (10, 100, 90));
        // 旧版 driveCapacityDetails 字段（无 drive_ 前缀）
        let q = parse_quota(&json!({"used_size":5,"total_size":50})).unwrap();
        assert_eq!((q.used, q.total), (5, 50));
        // 已用超过总量时截断
        let q = parse_quota(&json!({"drive_used_size":200,"drive_total_size":100})).unwrap();
        assert_eq!((q.used, q.total, q.free), (100, 100, 0));
        assert!(parse_quota(&json!({})).is_none());
    }
}
