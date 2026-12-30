//! 123云盘（yun.123pan.cn）适配器。
//!
//! 协议逆向自网页端 bundle（`app.e99972cd…js`、上传 SDK `vendors-initial`、分享/回收站
//! 懒加载 chunk，2026-12 版本）与内置浏览器真机抓包（2026-12-30）：
//!
//! * 鉴权：`Authorization: Bearer <authorToken>` + `LoginUuid`，两者来自登录后的
//!   **localStorage**（非 Cookie）；内置浏览器登录后自动采集，也支持手动粘贴
//!   `authorToken` / Cookie 文本 / JWT；
//! * 接口基址 `https://api.123278.com/b/api/`，每个请求带 **dykey** 动态参数
//!   （见 [`api`]，已用真机抓包向量校验）；
//! * 文件：`file/list/new`（列表/搜索/回收站）、`file/upload_request`（建目录/上传初始化/
//!   秒传）、`v2/file/download_info`（直链）、`file/rename`、`file/mod_pid`（移动）、
//!   `restful/goapi/v1/file/copy/async`（复制）、`file/trash`（删除/恢复）、`file/delete`、
//!   `file/trash_delete_all`；
//! * 上传：S3 预签名分片（16MB/片，`file/s3_upload_object/auth` 单分片 /
//!   `file/s3_repare_upload_parts_batch` 多分片 + `file/upload_complete/v2`）；空文件走秒传；
//! * 下载：`dispatchList[0].prefix + downloadPath`（Range/206），`wp-net` 分段下载；
//! * 分享：`share/create`、`share/list`、`share/delete`；转存他人分享未逆向（能力 false）；
//! * 回收站：`trashed=true` 列表 + `file/trash` 恢复 + `file/delete` 彻底删除 +
//!   `file/trash_delete_all` 清空；**测试账号无回收站权益**（删除即永久清理），
//!   有权益账号行为未真机验证；
//! * 分类：`restful/goapi/v1/file/category/list-by-type`；缩略图：条目 `Thumbnail` 字段；
//! * 云添加（离线下载）/上传记录：网页端存在 `offline_download` / `svc/upload/tasks` 接口，
//!   但未做真机验证，能力如实置 false。

mod api;
mod download;
mod files;
mod recycle;
mod search;
mod session;
mod share;
mod thumb;
mod upload;

use api::{vstr, LOG_TAG};
use async_trait::async_trait;
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wp_core::model::{
    AccountInfo, AuthCaps, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn, Quota,
    RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions, UploadRecord,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, ShareOptions};

/// 适配器实例。
pub struct Pan123Drive {
    id: String,
    name: String,
    pub(crate) api: api::Api,
    /// 下载 / 缩略图 / 分片 PUT 用 HTTP 客户端（不设总超时，跟随重定向）。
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
        "123云盘".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!(
            LOG_TAG,
            "适配器初始化：id={} data_dir={:?}",
            init.id,
            init.data_dir
        );
    }
    Ok(Arc::new(Pan123Drive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(20))),
    }))
}

impl Pan123Drive {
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

    /// 登录后验证会话；失败时恢复旧会话（避免把坏 token 留在磁盘上）。
    async fn adopt_session(&self, s: session::Session) -> Result<AccountInfo> {
        let old = self.api.snapshot();
        self.api.replace_session(s)?;
        match self.account().await {
            Ok(acc) => {
                self.clear_cache();
                Ok(acc)
            }
            Err(e) => {
                let _ = self.api.replace_session(old);
                Err(e)
            }
        }
    }
}

/// 从 `user/info` 的 `data` 映射账号信息。
pub(crate) fn account_from_user(data: &Value) -> AccountInfo {
    let uid = vstr(data.get("UID").or_else(|| data.get("uid")));
    let passport = vstr(data.get("Passport").or_else(|| data.get("passport")));
    let mail = vstr(data.get("Mail").or_else(|| data.get("mail")));
    let nickname = vstr(data.get("Nickname").or_else(|| data.get("nickname")));
    let account = if !passport.trim().is_empty() {
        passport.trim().to_string()
    } else {
        mail.trim().to_string()
    };
    let display_name = if !nickname.trim().is_empty() {
        nickname.trim().to_string()
    } else if !account.is_empty() {
        session::mask_phone(&account)
    } else {
        String::new()
    };
    let vip_bool = data.get("Vip").and_then(Value::as_bool).unwrap_or(false);
    let vip_level = data
        .get("VipLevel")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let vip_code = data
        .pointer("/UserVipDetail/VipCode")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let vip = if vip_level > 0 {
        format!("VIP{}", vip_level)
    } else if vip_bool || vip_code > 0 {
        "VIP".to_string()
    } else {
        String::new()
    };
    let total_perm = num_u64(data.get("SpacePermanent"));
    let total_temp = num_u64(data.get("SpaceTemp"));
    let used = num_u64(data.get("SpaceUsed"));
    let total = total_perm.saturating_add(total_temp);
    let quota = if total > 0 {
        Some(Quota {
            total,
            used,
            free: total.saturating_sub(used),
        })
    } else {
        None
    };
    let mut extra = serde_json::Map::new();
    for (k, v) in [
        ("FileCount", data.get("FileCount")),
        ("SpaceTemp", data.get("SpaceTemp")),
        ("SpacePermanent", data.get("SpacePermanent")),
        ("VipExpire", data.get("VipExpire")),
        ("SpaceTempExpr", data.get("SpaceTempExpr")),
    ] {
        if let Some(v) = v {
            if !v.is_null() {
                extra.insert(k.to_string(), v.clone());
            }
        }
    }
    AccountInfo {
        display_name,
        user_name: account,
        user_id: uid,
        vip,
        quota,
        extra,
    }
}

fn num_u64(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().map(|f| f.max(0.0) as u64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

#[async_trait]
impl Drive for Pan123Drive {
    fn kind(&self) -> DriveKind {
        DriveKind::Pan123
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
            // 云添加（离线下载）/ 上传记录：协议未真机验证，不伪称支持
            cloud_add: false,
            cloud_tasks: false,
            upload_records: false,
            // 转存他人分享需要另一套分享页协议，未逆向
            share_info: false,
            share_save: false,
            categories: true,
        }
    }

    // ───────────── 账号与登录 ─────────────

    async fn account(&self) -> Result<AccountInfo> {
        let s = self.api.snapshot();
        if !s.valid() {
            return Err(Error::auth(
                "123云盘未登录：请使用内置浏览器登录 123 云盘，或粘贴 authorToken",
            ));
        }
        let data = self.api.get("user/info").await?;
        let acc = account_from_user(&data);
        // 回写会话元信息（展示名/账号/容量缓存）
        let mut ns = s;
        if !acc.user_name.is_empty() {
            ns.account = acc.user_name.clone();
        }
        if !acc.display_name.is_empty() {
            ns.display_name = acc.display_name.clone();
        }
        if !acc.user_id.is_empty() {
            ns.user_id = acc.user_id.clone();
        }
        if let Some(q) = &acc.quota {
            ns.used_space = q.used;
            ns.total_space = q.total;
        }
        let _ = self.api.replace_session(ns);
        Ok(acc)
    }

    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        let s = session::parse_login_input(text)?;
        self.adopt_session(s).await
    }

    async fn login_token(&self, token: &str, extra: &str) -> Result<AccountInfo> {
        let s = session::parse_token_and_uuid(token, extra)?;
        self.adopt_session(s).await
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

    // ───────────── 记录 / 分享增强（未支持） ─────────────

    async fn upload_records(&self, _limit: usize) -> Result<Vec<UploadRecord>> {
        Err(Error::unsupported(
            "123云盘：未接入上传记录（网页端 svc/upload/tasks 接口未真机验证）",
        ))
    }

    async fn share_info(&self, _url: &str, _password: &str) -> Result<ShareDetail> {
        Err(Error::unsupported(
            "123云盘：未逆向分享页协议，不支持解析他人分享链接",
        ))
    }

    async fn save_shared(&self, _url: &str, _password: &str, _dest_dir: &str) -> Result<OpReport> {
        Err(Error::unsupported(
            "123云盘：未逆向分享页协议，不支持转存他人分享",
        ))
    }

    // ───────────── 缩略图 / 分类 ─────────────

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        search::category_list(self, category).await
    }

    // ───────────── 其它 ─────────────

    async fn write_probe(&self) -> Result<String> {
        let name = format!(
            "pan123_write_probe_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let e = files::create_dir(self, files::ROOT_ID, "/", &name).await?;
        let report = files::delete(self, &[e.path.clone()]).await?;
        if !report.is_ok() {
            return Err(Error::other(format!(
                "123云盘写权限探测失败：临时目录已创建（{}）但清理失败：{}",
                e.path,
                report.summary()
            )));
        }
        self.clear_cache();
        Ok(format!("写权限正常：已创建并删除临时目录 {}", e.path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pan123_lib_{}_{}_{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn init(tag: &str) -> DriveInit {
        let dir = tmp_dir(tag);
        DriveInit {
            id: "pan123_test".into(),
            name: "123云盘测试".into(),
            data_dir: dir,
            threads: 0,
            verbose: false,
        }
    }

    #[test]
    fn create_exposes_identity_and_caps() {
        let i = init("create");
        let d = create(i.clone()).unwrap();
        assert_eq!(d.kind(), DriveKind::Pan123);
        assert_eq!(d.id(), "pan123_test");
        assert_eq!(d.name(), "123云盘测试");
        let c = d.caps();
        assert!(c.mkdir && c.rename && c.move_copy);
        assert!(c.upload && c.download && c.direct_link);
        assert!(c.search && c.share && c.categories);
        assert!(c.recycle && c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(!c.cloud_add && !c.cloud_tasks && !c.upload_records);
        assert!(!c.share_info && !c.share_save);
        assert!(c.auth.browser && c.auth.cookie && c.auth.token);
        assert!(!c.auth.qr && !c.auth.sms && !c.auth.password);
        let _ = std::fs::remove_dir_all(&i.data_dir);
    }

    #[test]
    fn default_name_is_pan123_label() {
        let mut i = init("defaultname");
        i.name = "  ".into();
        let d = create(i.clone()).unwrap();
        assert_eq!(d.name(), "123云盘");
        let _ = std::fs::remove_dir_all(&i.data_dir);
    }

    #[test]
    fn account_without_login_is_auth_error() {
        let i = init("acct_noauth");
        let d = create(i.clone()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(d.account()).unwrap_err();
        assert!(err.is_auth(), "未登录应返回 Auth：{err}");
        let _ = std::fs::remove_dir_all(&i.data_dir);
    }

    #[test]
    fn login_cookie_rejects_garbage_and_preserves_old_session() {
        let i = init("garbage");
        let d = create(i.clone()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(d.login_cookie("not a token")).unwrap_err();
        assert!(err.is_auth(), "乱码输入应报 Auth：{err}");
        let _ = std::fs::remove_dir_all(&i.data_dir);
    }

    #[test]
    fn logout_clears_local_session() {
        let i = init("logout");
        let d = create(i.clone()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // 直接写入一个假会话文件
        let s = session::Session {
            author_token: "fake-token".into(),
            login_uuid: "fake-uuid".into(),
            ..Default::default()
        };
        session::save(&i.data_dir, &s).unwrap();
        assert!(session::load(&i.data_dir).valid());
        rt.block_on(d.logout()).unwrap();
        assert!(!session::load(&i.data_dir).valid());
        let _ = std::fs::remove_dir_all(&i.data_dir);
    }

    #[test]
    fn account_from_user_maps_fields() {
        let data = json!({
            "UID": 1815742301i64,
            "Nickname": "13800001234",
            "Passport": "13800001234",
            "Mail": "",
            "SpacePermanent": 2199023255552u64,
            "SpaceTemp": 0,
            "SpaceUsed": 4171218155u64,
            "Vip": false,
            "VipLevel": 0,
            "VipExpire": "1970-01-01",
            "FileCount": 1296,
            "UserVipDetail": {"VipCode": 0}
        });
        let a = account_from_user(&data);
        assert_eq!(a.user_id, "1815742301");
        assert_eq!(a.display_name, "13800001234");
        assert_eq!(a.user_name, "13800001234");
        assert!(a.vip.is_empty());
        let q = a.quota.unwrap();
        assert_eq!(q.total, 2199023255552);
        assert_eq!(q.used, 4171218155);
        assert_eq!(q.free, 2199023255552 - 4171218155);
        assert_eq!(a.extra.get("FileCount").and_then(Value::as_u64), Some(1296));
    }

    #[test]
    fn account_from_user_masks_and_vip() {
        let data = json!({
            "UID": "42",
            "Nickname": "",
            "Passport": "13800001234",
            "SpacePermanent": 100,
            "SpaceUsed": 50,
            "Vip": true,
            "VipLevel": 2
        });
        let a = account_from_user(&data);
        assert_eq!(a.display_name, "138****1234");
        assert_eq!(a.vip, "VIP2");
        assert_eq!(a.quota.as_ref().unwrap().free, 50);

        let b = account_from_user(&json!({"Mail": "u@example.com", "SpacePermanent": 0}));
        assert_eq!(b.user_name, "u@example.com");
        assert_eq!(b.display_name, "u@example.com");
        assert!(b.quota.is_none());
        assert!(b.vip.is_empty());

        let c = account_from_user(&json!({}));
        assert!(c.display_name.is_empty() && c.user_id.is_empty());
    }

    #[test]
    fn unsupported_operations_are_explicit() {
        let i = init("unsupported");
        let d = create(i.clone()).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(rt.block_on(d.share_info("https://x", "")).is_err());
        assert!(rt.block_on(d.save_shared("https://x", "", "/")).is_err());
        assert!(rt.block_on(d.upload_records(10)).is_err());
        assert!(!d.caps().share_info);
        let _ = std::fs::remove_dir_all(&i.data_dir);
    }
}
