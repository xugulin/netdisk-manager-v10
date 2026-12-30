//! OneDrive（微软个人账号，onedrive.live.com）适配器。
//!
//! 协议逆向自网页版（odsp-web，2026-12 版本）与内置浏览器真机抓包/实测：
//!
//! * **登录**：内置浏览器打开 `https://onedrive.live.com/login`，用户完成微软账号登录
//!   （密码/验证码/Authenticator 2FA）后，页面用 MSAL.js v5 把令牌加密缓存在
//!   `localStorage`；GUI 在页面内用 WebCrypto 解出并回传 JSON（见 [`session`]）：
//!   - Graph `access_token`（`EwB…`）+ `refresh_token`（`M.…`）→ `graph.microsoft.com/v1.0`；
//!   - OneDrive 隐式令牌（`EwAo…`，scope `onedrive_implicit.access`）→ 回收站
//!     `my.microsoftpersonalcontent.com/_api/v2.1/...`；
//!   - 两份令牌都可用 `refresh_token`（公开客户端 `865367a6-…` + 消费者租户）自动续期。
//! * **文件**：Graph API —— 列目录（`@odata.nextLink` 翻页）、stat、递归建目录、改名、
//!   移动（`PATCH parentReference`）、复制（异步 `copy` + 轮询）、删除（进回收站）、
//!   搜索（全盘 / 限定目录）、缩略图（`$expand=thumbnails`）；
//! * **下载**：`/items/{id}/content` → 302 `tempauth` 预签名 URL（约 1 小时，Range/206）；
//! * **上传**：≤4 MiB 简单 PUT；>4 MiB `createUploadSession` + 10 MiB 分块（320 KiB 对齐）；
//!   0 字节走简单上传；
//! * **分享**：`createLink`（匿名只读，`1drv.ms` 短链）；取消 = 删除对应权限；
//!   本地记录本程序创建的分享（Graph 个人版无全盘分享列表接口）；
//! * **回收站**：`_api/v2.1/sites/<host>,<siteId>,<webId>/recyclebin/items`：列表 / 恢复 /
//!   彻底删除 / 清空（详见 [`recycle`]）；
//! * **不支持**：分类浏览（`categories=false`）、上传记录、云添加/离线下载、分享解析/转存
//!   （`share_info=false`、`share_save=false`）—— 网页端/Graph 个人版没有对应接口，如实返回
//!   `Unsupported`，不伪造。
//!
//! 账号/容量：`GET /me`（displayName / mail / id）+ `GET /me/drive?$select=id,driveType,quota`。
//!
//! ⚠ 全部接口均已在真实 OneDrive 个人账号上实测（登录 → 列目录 → 建目录 → 上传（小/大/0 字节）
//! → 下载（字节校验）→ 改名 → 移动 → 复制 → 搜索 → 分享/取消 → 删除 → 回收站恢复/彻底删除）。
//! 令牌与账号信息只落本机 `data_dir/session.json`，不写日志/文档/仓库。

mod api;
mod download;
mod files;
mod recycle;
mod session;
mod share;
mod thumb;
mod upload;

pub use wp_drive::ShareOptions;

use api::{Api, GRAPH_BASE};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;
use wp_core::model::{
    AccountInfo, AuthCaps, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn, Quota,
    RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions, UploadRecord,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit};

/// OneDrive 适配器实例。
pub struct OnedriveDrive {
    id: String,
    name: String,
    pub(crate) api: Api,
}

/// 工厂函数（供 GUI / CLI / transfer 的 DriveKind 分派调用）。
pub fn create(init: DriveInit) -> Result<Arc<dyn Drive>> {
    std::fs::create_dir_all(&init.data_dir)?;
    let api_http = wp_net::client::build_client(wp_net::client::ClientOptions {
        user_agent: api::WEB_UA.to_string(),
        timeout_secs: 60,
        connect_timeout_secs: 15,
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
    let api = Api::new(init.data_dir.clone(), api_http, dl_http);
    let name = if init.name.trim().is_empty() {
        "OneDrive".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!(
            "OneDrive",
            "适配器初始化：id={} data_dir={:?}",
            init.id,
            init.data_dir
        );
    }
    Ok(Arc::new(OnedriveDrive {
        id: init.id,
        name,
        api,
    }))
}

/// 从 Graph `/me/drive` 响应解析容量（纯函数，可单测）。
///
/// `quota = {total, used, remaining, deleted, state}`；`free` 取 `remaining`，
/// 缺失时回退 `total - used`；全 0 或缺失返回 `None`。
pub fn parse_quota(drive: &Value) -> Option<Quota> {
    let q = drive.get("quota")?;
    let total = q.get("total").and_then(Value::as_u64).unwrap_or(0);
    let used = q.get("used").and_then(Value::as_u64).unwrap_or(0);
    let free = q
        .get("remaining")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| total.saturating_sub(used));
    if total == 0 && used == 0 && free == 0 {
        return None;
    }
    Some(Quota { total, used, free })
}

fn vstr(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).unwrap_or("").trim().to_string()
}

/// 从 Graph `/me` 响应取展示名（纯函数，可单测）。
pub fn display_name_from_me(me: &Value) -> String {
    let dn = vstr(me.get("displayName"));
    if !dn.is_empty() {
        return dn;
    }
    let mail = vstr(me.get("mail"));
    if !mail.is_empty() {
        return mail;
    }
    let upn = vstr(me.get("userPrincipalName"));
    if !upn.is_empty() {
        return upn;
    }
    "OneDrive 用户".to_string()
}

/// 从 Graph `/me` 响应取登录账号（邮箱/UPN；纯函数，可单测）。
pub fn user_name_from_me(me: &Value) -> String {
    let mail = vstr(me.get("mail"));
    if !mail.is_empty() {
        return mail;
    }
    vstr(me.get("userPrincipalName"))
}

impl OnedriveDrive {
    async fn login_with_text(&self, text: &str) -> Result<AccountInfo> {
        let mut s = session::parse_login_input(text)?;
        s.saved_at = session::now_text();
        self.api.replace_session(s)?;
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
        if !s.has_graph() {
            return Err(Error::auth(
                "OneDrive 未登录：请使用内置浏览器登录，或粘贴登录回传 JSON（access_token / refresh_token）",
            ));
        }
        let me = self
            .api
            .graph(
                "GET",
                &format!("{GRAPH_BASE}/me?$select=id,displayName,mail,userPrincipalName"),
                None,
            )
            .await?;
        let drive = self
            .api
            .graph(
                "GET",
                &format!("{GRAPH_BASE}/me/drive?$select=id,driveType,quota,owner"),
                None,
            )
            .await?;
        let quota = parse_quota(&drive);
        let display_name = display_name_from_me(&me);
        let mut user_name = user_name_from_me(&me);
        if user_name.is_empty() {
            user_name = vstr(drive.pointer("/owner/user/email"));
        }
        let mut user_id = vstr(me.get("id"));
        if user_id.is_empty() {
            user_id = vstr(drive.get("id"));
        }
        let drive_id = vstr(drive.get("id"));

        // 回写会话元数据（便于展示与减少后续请求）
        let (un, dn, uid, did) = (
            user_name.clone(),
            display_name.clone(),
            user_id.clone(),
            drive_id.clone(),
        );
        let _ = self.api.update_meta(|s| {
            if !un.is_empty() {
                s.user_name = un;
            }
            if !dn.is_empty() {
                s.display_name = dn;
            }
            if !uid.is_empty() {
                s.user_id = uid;
            }
            if !did.is_empty() {
                s.drive_id = did;
            }
            s.saved_at = session::now_text();
        });

        let mut extra = serde_json::Map::new();
        extra.insert(
            "driveType".into(),
            json!(vstr(drive.get("driveType"))),
        );
        if let Some(del) = drive.pointer("/quota/deleted").and_then(Value::as_u64) {
            extra.insert("deletedBytes".into(), json!(del));
        }
        if let Some(state) = drive
            .pointer("/quota/state")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            extra.insert("quotaState".into(), json!(state));
        }
        if !s.account_id.is_empty() {
            extra.insert("accountId".into(), json!(s.account_id));
        }
        Ok(AccountInfo {
            display_name,
            user_name,
            user_id,
            // 个人版网页/Graph 不返回会员等级（仅 upgradeAvailable 布尔），保持空。
            vip: String::new(),
            quota,
            extra,
        })
    }
}

#[async_trait]
impl Drive for OnedriveDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::OneDrive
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
            share_info: false,
            share_save: false,
            categories: false,
        }
    }

    async fn account(&self) -> Result<AccountInfo> {
        self.account_info().await
    }

    async fn auth_caps(&self) -> Result<AuthCaps> {
        Ok(self.caps().auth)
    }

    async fn login_token(&self, token: &str, _extra: &str) -> Result<AccountInfo> {
        self.login_with_text(token).await
    }

    /// 内置浏览器登录回传 JSON / 令牌文本 / Cookie 形态的 `access_token=…`，统一解析。
    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        self.login_with_text(text).await
    }

    async fn logout(&self) -> Result<()> {
        let _ = self.api.clear();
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
        files::move_entries(self, paths, dest_dir).await
    }

    async fn copy_entries(&self, paths: &[String], dest_dir: &str) -> Result<OpReport> {
        files::copy_entries(self, paths, dest_dir).await
    }

    async fn search(&self, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
        files::search(self, keyword, dir).await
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
        share::list_shares(self).await
    }

    async fn cancel_shares(&self, ids: &[String]) -> Result<OpReport> {
        share::cancel_shares(self, ids).await
    }

    async fn share_info(&self, _url: &str, _password: &str) -> Result<ShareDetail> {
        Err(Error::unsupported(
            "OneDrive：不支持解析分享链接（Graph 个人版无匿名分享元数据接口）",
        ))
    }

    async fn save_shared(
        &self,
        _url: &str,
        _password: &str,
        _dest_dir: &str,
    ) -> Result<OpReport> {
        Err(Error::unsupported(
            "OneDrive：不支持转存分享链接（未实现匿名分享解析）",
        ))
    }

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

    async fn upload_records(&self, _limit: usize) -> Result<Vec<UploadRecord>> {
        Err(Error::unsupported(
            "OneDrive 网页端/Graph 个人版没有上传记录接口",
        ))
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch_thumbnail(self, entry).await
    }

    async fn category_list(&self, _category: &str) -> Result<Vec<RemoteEntry>> {
        Err(Error::unsupported(
            "OneDrive：不支持分类浏览（Graph 个人版没有按类型聚合的接口；请用搜索或在目录中浏览）",
        ))
    }

    /// 写权限探测：根目录建 `.wp_probe_<hex>` 临时目录 → 删除 → 尝试从回收站彻底清除。
    async fn write_probe(&self) -> Result<String> {
        let name = format!(".wp_probe_{}", wp_core::util::random_hex(8));
        let path = format!("/{name}");
        let entry = files::ensure_dir(self, &path).await?;
        let rep = files::delete(self, &[path.clone()]).await?;
        if !rep.is_ok() {
            return Err(Error::other(format!(
                "OneDrive 写权限探测：删除探测目录失败：{}",
                rep.errors.join("；")
            )));
        }
        // 尽力把探测目录从回收站彻底删掉（失败不影响结论）
        if let Ok(items) = self.recycle_list().await {
            let ids: Vec<String> = items
                .iter()
                .filter(|r| r.name == name)
                .map(|r| r.id.clone())
                .collect();
            if !ids.is_empty() {
                let _ = self.recycle_delete(&ids).await;
            }
        }
        Ok(format!(
            "OneDrive 写权限正常：已创建并删除临时目录 {path}（id={}）",
            entry.id
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_are_honest() {
        let dir = std::env::temp_dir().join(format!(
            "wp-onedrive-caps-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let d = create(DriveInit {
            id: "onedrive".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        assert_eq!(d.kind(), DriveKind::OneDrive);
        assert_eq!(d.id(), "onedrive");
        assert_eq!(d.name(), "OneDrive");
        let c = d.caps();
        assert!(c.auth.browser && c.auth.cookie && c.auth.token);
        assert!(!c.auth.qr && !c.auth.sms && !c.auth.password);
        assert!(c.mkdir && c.rename && c.move_copy && c.search && c.share);
        assert!(c.direct_link && c.recycle && c.upload && c.download);
        assert!(c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        // 不伪造能力
        assert!(!c.cloud_add && !c.cloud_tasks && !c.upload_records);
        assert!(!c.categories && !c.share_info && !c.share_save);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_requires_login() {
        let dir = std::env::temp_dir().join(format!(
            "wp-onedrive-nologin-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let d = create(DriveInit {
            id: "onedrive".into(),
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
        let err = rt.block_on(d.account()).unwrap_err();
        assert!(err.is_auth(), "未登录应返回 Auth：{err}");
        let err = rt.block_on(d.list("/")).unwrap_err();
        assert!(err.is_auth(), "未登录 list 应返回 Auth：{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_quota_shapes() {
        let v = json!({"quota": {"total": 5368709120u64, "used": 322122548u64, "remaining": 5046586572u64, "deleted": 0}});
        let q = parse_quota(&v).unwrap();
        assert_eq!(q.total, 5368709120);
        assert_eq!(q.used, 322122548);
        assert_eq!(q.free, 5046586572);
        assert!(q.used <= q.total);
        // 无 remaining 时回退 total - used
        let v = json!({"quota": {"total": 100, "used": 30}});
        assert_eq!(parse_quota(&v).unwrap().free, 70);
        // 全 0 视为未知
        assert!(parse_quota(&json!({"quota": {"total": 0, "used": 0}})).is_none());
        assert!(parse_quota(&json!({})).is_none());
    }

    #[test]
    fn display_name_and_user_name_fallbacks() {
        let me = json!({"displayName": "测试 用户", "mail": "user@example.com", "userPrincipalName": "user@example.com"});
        assert_eq!(display_name_from_me(&me), "测试 用户");
        assert_eq!(user_name_from_me(&me), "user@example.com");
        let me = json!({"userPrincipalName": "upn@example.com"});
        assert_eq!(display_name_from_me(&me), "upn@example.com");
        assert_eq!(user_name_from_me(&me), "upn@example.com");
        let me = json!({});
        assert_eq!(display_name_from_me(&me), "OneDrive 用户");
        assert!(user_name_from_me(&me).is_empty());
    }

    #[test]
    fn login_with_bad_token_fails_and_clears() {
        let dir = std::env::temp_dir().join(format!(
            "wp-onedrive-badlogin-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let d = create(DriveInit {
            id: "onedrive".into(),
            name: "OneDrive".into(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        // 纯语法错误：不联网即失败
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(d.login_cookie("{not json")).unwrap_err();
        assert!(err.is_auth());
        assert!(session::load(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
