//! 天翼云盘（cloud.189.cn）适配器。
//!
//! 协议逆向自网页端 sub-app（2026-12 版本：`cloud.dlife.cn/web/main/subapp/js/{chunk-vendors,
//! chunk-common,main}.*.js` + 登录页 `login.*.js`）与内置 Chromium 真机抓包 + 真实账号验证：
//!
//! * 鉴权：Cookie `COOKIE_LOGIN_USER`（HttpOnly，域 `.cloud.189.cn`），可选 `JSESSIONID`；
//!   由内置浏览器登录（CDP `Network.getAllCookies` 读 HttpOnly Cookie）或手工粘贴；
//! * 会话：`getUserBriefInfo` → `sessionKey`；`getAccessTokenBySsKey`（`AppKey=600100422`）→
//!   `accessToken`（约 2 小时）；
//! * 签名：`Signature=md5(sorted("k=v")&...)`；业务签名接口覆盖 `{AccessToken, Timestamp, 参数}`；
//! * 文件：`/api/open/file/{listFiles,createFolder,renameFolder,renameFile,searchFiles}.action`；
//!   `/api/portal/createBatchTask.action` 统一处理 删除/移动/复制/恢复/彻底删除/清空/转存；
//! * 下载：`getFileDownloadUrl.action`（签名）→ `download.cloud.189.cn`（无需 Cookie，Range/206）；
//! * 上传：`upload.cloud.189.cn/person/*`（AES-ECB + HMAC-SHA1 + RSA PKCS#1 v1.5 签名；
//!   10MB 分片；断点续传按 `getUploadedPartsInfo`；协议已还原、init 签名被服务端接受，
//!   但测试账号个人空间超配额 `InsufficientStorageSpace`，**未完成真机上传**）；
//! * 分享：创建/列表/取消真机通过；解析/转存协议按 bundle 还原，但本账号分享被服务端审核拦截
//!   （`ShareAuditNotPass`），**未真机验证**；
//! * 回收站：列表/恢复/彻底删除/清空真机通过；最近上传：真实接口 `listLatestUploadFiles`（实测空）；
//! * 分类：系统文件夹 `-12 我的图片 / -13 我的视频 / -14 我的音乐 / -15 我的文档 / -16 我的应用`；
//! * 缩略图：`icon.largeUrl/smallUrl`（`preview.cloud.189.cn`，无需 Cookie）；
//! * 云添加（离线下载/BT）：网页端未发现接口，置 `false`，方法返回 `Unsupported`。

mod api;
mod bigint;
mod download;
mod files;
mod recycle;
mod search;
mod session;
mod share;
mod thumb;
mod upload;

use api::vstr;
use async_trait::async_trait;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wp_core::model::{
    AccountInfo, AuthCaps, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn, Quota,
    RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions, UploadRecord,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, ShareOptions};

/// 天翼云盘适配器实例。
pub struct TianyiDrive {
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
        "天翼云盘".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!(
            "天翼",
            "适配器初始化：id={} data_dir={:?}",
            init.id,
            init.data_dir
        );
    }
    Ok(Arc::new(TianyiDrive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(20))),
    }))
}

impl TianyiDrive {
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
        if s.user_id.is_empty() {
            s.user_id = String::new();
        }
        self.api.replace_session(s)?;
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

    /// 账号信息：`getUserBriefInfo`（sessionKey/账号）+ `getUserInfoForPortal`（登录名/容量/昵称）
    /// + `getUserSizeInfo`（云盘容量，字节）。
    async fn account_info(&self) -> Result<AccountInfo> {
        let s0 = self.api.snapshot();
        if s0.cookie_login_user.trim().is_empty() {
            return Err(Error::auth(
                "天翼云盘未登录：请使用内置浏览器登录，或导入 COOKIE_LOGIN_USER Cookie",
            ));
        }
        // 校验登录态并拿 sessionKey（同时补全账号显示名）
        let _ = self.api.session_key().await?;

        let info = match self.api.get_simple("/open/user/getUserInfoForPortal.action").await {
            Ok(v) => v,
            Err(e) if e.is_auth() => return Err(e),
            Err(e) => {
                wp_core::log_warn!("天翼", "getUserInfoForPortal 失败（继续用其他字段）：{e}");
                Value::Null
            }
        };
        let size = match self
            .api
            .get(
                "/portal/getUserSizeInfo.action",
                &[("needClassification", "true".to_string())],
            )
            .await
        {
            Ok(v) => v,
            Err(e) if e.is_auth() => return Err(e),
            Err(e) => {
                wp_core::log_warn!("天翼", "getUserSizeInfo 失败（容量未知）：{e}");
                Value::Null
            }
        };

        let mut total = size
            .pointer("/cloudCapacityInfo/totalSize")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mut used = size
            .pointer("/cloudCapacityInfo/usedSize")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let free_raw = size
            .pointer("/cloudCapacityInfo/freeSize")
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        if total == 0 {
            total = info.get("capacity").and_then(Value::as_u64).unwrap_or(0);
        }
        if used == 0 {
            // available 在超配额时为负；used = capacity - available
            let cap = info.get("capacity").and_then(Value::as_i64).unwrap_or(0);
            let avail = info.get("available").and_then(Value::as_i64).unwrap_or(0);
            if cap > 0 && avail <= cap {
                used = (cap - avail).max(0) as u64;
            }
        }
        let quota = if total == 0 && used == 0 {
            None
        } else {
            let free = if free_raw >= 0 {
                free_raw as u64
            } else {
                total.saturating_sub(used)
            };
            Some(Quota { total, used, free })
        };
        if let Some(q) = &quota {
            self.api.update_account(None, None, None, q.used, q.total);
        }

        let login_name = vstr(info.get("loginName"));
        let nickname = vstr(info.pointer("/userExtResp/nickName"));
        let domain = vstr(info.get("domainName"));
        let s = self.api.snapshot();
        let account = if !login_name.is_empty() {
            login_name
        } else if !s.account.is_empty() {
            s.account.clone()
        } else {
            String::new()
        };
        let display_name = if !nickname.is_empty() {
            nickname
        } else if !s.display_name.is_empty() {
            s.display_name.clone()
        } else if !account.is_empty() {
            session::mask_account(&account)
        } else {
            "天翼云盘用户".to_string()
        };
        let user_id = if !domain.is_empty() {
            domain
        } else if !s.user_id.is_empty() {
            s.user_id.clone()
        } else {
            String::new()
        };
        self.api
            .update_account(Some(&account), Some(&display_name), Some(&user_id), 0, 0);

        let mut extra = serde_json::Map::new();
        let province = vstr(info.get("provinceCode"));
        if !province.is_empty() {
            extra.insert("provinceCode".into(), serde_json::json!(province));
        }
        if let Some(mf) = info.get("maxFilesize") {
            extra.insert("maxFilesize".into(), mf.clone());
        }
        if let Some(hf) = info.get("hasFamily") {
            extra.insert("hasFamily".into(), hf.clone());
        }
        if let Some(fam) = size.get("familyCapacityInfo") {
            extra.insert("familyCapacityInfo".into(), fam.clone());
        }
        if let Some(acct) = info.get("account").or_else(|| size.get("account")) {
            if let Some(a) = acct.as_str() {
                extra.insert("maskedAccount".into(), serde_json::json!(a));
            }
        }
        extra.insert(
            "usedSpace".into(),
            serde_json::json!(quota.as_ref().map(|q| q.used).unwrap_or(0)),
        );
        extra.insert(
            "totalSpace".into(),
            serde_json::json!(quota.as_ref().map(|q| q.total).unwrap_or(0)),
        );

        Ok(AccountInfo {
            display_name,
            user_name: account,
            user_id,
            // 网页端未提供稳定的会员等级文本（权益接口另有字段），保持空，不猜。
            vip: String::new(),
            quota,
            extra,
        })
    }
}

#[async_trait]
impl Drive for TianyiDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Tianyi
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
            // 「最近上传」页面有真实接口（/portal/listLatestUploadFiles.action）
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
                "天翼云盘写权限探测失败：临时目录已创建但删除未成功，请稍后重试",
            ));
        }
        Ok("天翼云盘写入正常".to_string())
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
        if !self.api.has_login() {
            return Err(Error::auth("天翼云盘未登录：请先登录后再查看上传记录"));
        }
        let n = limit.clamp(1, 100);
        let v = self
            .api
            .get(
                "/portal/listLatestUploadFiles.action",
                &[
                    ("pageSize", n.to_string()),
                    ("loadType", "0".to_string()),
                    ("timeStamp", String::new()),
                    ("noCache", api::now_ms().to_string()),
                ],
            )
            .await?;
        Ok(parse_upload_records(&v))
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        search::category_list(self, category).await
    }
}

/// 解析「最近上传」响应：`{res_code:0, amount, data:[...], minTimeStamp}`。
pub(crate) fn parse_upload_records(v: &Value) -> Vec<UploadRecord> {
    let mut out = Vec::new();
    let Some(arr) = v.get("data").and_then(Value::as_array) else {
        return out;
    };
    for it in arr {
        let id = {
            let a = vstr(it.get("fileId"));
            if a.is_empty() {
                vstr(it.get("id"))
            } else {
                a
            }
        };
        let name = {
            let a = vstr(it.get("fileName"));
            if a.is_empty() {
                vstr(it.get("name"))
            } else {
                a
            }
        };
        if name.is_empty() && id.is_empty() {
            continue;
        }
        let path_str = vstr(it.get("pathStr"));
        let size = it
            .get("fileSize")
            .and_then(Value::as_u64)
            .or_else(|| it.get("size").and_then(Value::as_u64))
            .unwrap_or(0);
        let time = files::parse_time(&vstr(it.get("lastOpTime")))
            .or_else(|| files::parse_time(&vstr(it.get("createDate"))))
            .or_else(|| {
                it.get("uploadTime")
                    .and_then(Value::as_i64)
                    .map(|ms| if ms > 100_000_000_000 { ms / 1000 } else { ms })
            });
        out.push(UploadRecord {
            id,
            name,
            path: path_str.clone(),
            size,
            time,
            action: "上传".to_string(),
            parent: wp_core::util::parent_path(&path_str),
        });
    }
    out
}

/// 测试/工具用：解析登录文本，返回 `(COOKIE_LOGIN_USER, JSESSIONID)`（不发网络请求）。
pub fn parse_login_text(text: &str) -> Result<(String, String)> {
    let s = session::parse_login_input(text)?;
    Ok((s.cookie_login_user, s.jsessionid))
}

/// 测试/工具用：由 `fileId` + 直链 URL 构造 `DirectLink`。
#[allow(dead_code)]
pub(crate) fn parse_direct_link(file_id: &str, raw_url: &str, name: &str, size: u64) -> Result<DirectLink> {
    download::build_direct_link(file_id, raw_url, name, size)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "wp-tianyi-{tag}-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ))
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn caps_advertises_completed_features() {
        let dir = tmp_dir("caps");
        let drive = create(DriveInit {
            id: "tianyi".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let c = drive.caps();
        assert!(c.auth.token && c.auth.cookie && c.auth.browser && !c.auth.qr);
        assert!(!c.auth.sms && !c.auth.password);
        assert!(c.mkdir && c.rename && c.move_copy && c.search);
        assert!(c.share && c.share_info && c.share_save);
        assert!(c.recycle && c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(c.upload && c.download && c.direct_link);
        assert!(c.categories);
        assert!(c.upload_records);
        assert!(!c.cloud_add && !c.cloud_tasks);
        assert_eq!(drive.name(), "天翼云盘");
        assert_eq!(drive.kind(), DriveKind::Tianyi);
        assert_eq!(DriveKind::Tianyi.slug(), "tianyi");
        assert_eq!(DriveKind::Tianyi.icon(), "T");
        assert_eq!(DriveKind::Tianyi.brand_color(), [0, 102, 204]);
        assert_eq!(DriveKind::Tianyi.label(), "天翼云盘");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_requires_login() {
        let dir = tmp_dir("account");
        let drive = create(DriveInit {
            id: "tianyi".into(),
            name: "天翼云盘".into(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let err = rt().block_on(drive.account()).unwrap_err();
        assert!(err.is_auth(), "未登录应返回 Auth，实际：{err}");
        assert!(rt().block_on(drive.upload_records(10)).unwrap_err().is_auth());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_login_text_helper() {
        let (u, j) = parse_login_text("COOKIE_LOGIN_USER=fake-user; JSESSIONID=fake-js").unwrap();
        assert_eq!(u, "fake-user");
        assert_eq!(j, "fake-js");
        let (u2, j2) = parse_login_text(r#"{"cookies":"COOKIE_LOGIN_USER=a; JSESSIONID=b"}"#).unwrap();
        assert_eq!(u2, "a");
        assert_eq!(j2, "b");
        assert!(parse_login_text("").is_err());
    }

    #[test]
    fn parse_upload_records_variants() {
        let v = serde_json::json!({
            "res_code": 0,
            "amount": 2,
            "minTimeStamp": 123,
            "data": [
                {"fileId": "1", "fileName": "a.txt", "fileSize": 5, "pathStr": "个人文件/a.txt", "lastOpTime": "2026-12-31 01:00:33"},
                {"id": "2", "name": "b.txt", "size": 7, "createDate": "2026-12-31 01:00:34"}
            ]
        });
        let recs = parse_upload_records(&v);
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].id, "1");
        assert_eq!(recs[0].name, "a.txt");
        assert_eq!(recs[0].size, 5);
        assert_eq!(recs[0].parent, "/个人文件");
        assert!(recs[0].time.is_some());
        assert_eq!(recs[1].name, "b.txt");
        // 空响应 / 缺少 data
        assert!(parse_upload_records(&serde_json::json!({"res_code":0})).is_empty());
        assert!(parse_upload_records(&serde_json::json!({"res_code":0,"data":[]})).is_empty());
    }

    #[test]
    fn parse_direct_link_helper() {
        let l = parse_direct_link("1", "https://download.cloud.189.cn/x?expired=1700000000000", "a.bin", 9).unwrap();
        assert_eq!(l.expire_at, Some(1700000000));
        assert_eq!(l.size, 9);
        assert!(parse_direct_link("1", "", "a", 0).is_err());
    }

    #[test]
    fn create_makes_data_dir_and_session_roundtrip() {
        let dir = tmp_dir("create");
        {
            let drive = create(DriveInit {
                id: "tianyi".into(),
                name: String::new(),
                data_dir: dir.clone(),
                threads: 0,
                verbose: false,
            })
            .unwrap();
            // 未登录时 logout 只清本地，不报错
            rt().block_on(drive.logout()).unwrap();
            assert!(rt().block_on(drive.account()).unwrap_err().is_auth());
        }
        assert!(dir.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
