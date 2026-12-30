//! 腾讯微云（www.weiyun.com）原生适配器。
//!
//! 协议逆向自网页端 bundle（`img.weiyun.com/club/weiyun/wy/dist/web/app.js` + chunk）与
//! 内置浏览器真机抓包（2026-12，微信扫码 → OpenID 登录）：
//!
//! * 鉴权：`.weiyun.com` Cookie（`wyctoken` 作为 `g_tk`；`wy_uf` + `weiyun_wx_openid`/
//!   `uid_key`/`weiyun_wx_access_token` 为微信 OpenID 登录态；也兼容微信 OAuth 与 QQ 登录的
//!   `openid`/`access_token`/`skey`/`p_skey`）。内置浏览器登录后自动采集；或粘贴 Cookie。
//! * 接口：`POST https://www.weiyun.com/webapp/json/{protocol}/{name}?g_tk=..&cmd=..`，
//!   `req_header`/`req_body` 均为 JSON **字符串**（双层编码）；`token_info` 由登录方式推导。
//!   详见 [`api`]。
//! * 文件：`DiskDirList`（2208）文件/目录列表（key = `dir_key`；根 `/` = `main_dir_key`）；
//!   建目录 `DiskDirCreate`(2614)、改名 `DiskDirAttrModify`(2615)/`DiskFileRename`(2605)、
//!   移动 `DiskDirFileBatchMove`(2618)、删除 `DiskDirFileBatchDeleteEx`(2509，进回收站)。
//!   复制：自由文件无可用接口（`WeiyunTeamDirFileCopyFromWeiyun` 实测 190045），不伪造。
//! * 下载：`DiskFileBatchDownload`(2402) → `download_url` + `FTN5K` Cookie（Range 206 可用）。
//! * 上传：FTN 两阶段：`/api/v3/ftn_pre_upload`(247120，SHA1 流式状态算法) +
//!   `upload.weiyun.com/ftnup_v2/weiyun` 分片(247121)；1 MiB 分块、最多 4 通道、通道按块轮转；
//!   0 字节与秒传走 `file_exist=true`。
//! * 回收站：`DiskRecycleList`(2702) / `DiskRecycleDirFileBatchRestore`(2708) /
//!   `DiskRecycleDirFileClear`(2710)。
//! * 分享：`WeiyunShareAddV2`(12100) / `WeiyunShareList`(12008) / `WeiyunShareDelete`(12007)；
//!   提取码在 `weiyun_share_auth_info`（`auth_level=1`，6 位）。
//! * 搜索：`weiyunFileSearch/FileSearchbyKeyWord`(247251，全盘)；分类：
//!   `weiyunFileLibClient/LibNewPageListGet`(26116，lib_id 1..5)。
//! * 缩略图：`ext_info.https_url` / `thumb_url`。
//! * 云添加（离线下载）/上传记录：网页端有离线下载命令但本次未验证，上传记录无对应接口，
//!   均 `caps=false`；分享解析/转存（`share.weiyun.com` 独立协议）未实现，`caps=false`。

mod api;
mod download;
mod files;
mod recycle;
mod search;
mod session;
mod sha1;
mod share;
mod thumb;
mod upload;

use api::{vint, vstr, WEB_UA};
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
pub struct WeiyunDrive {
    id: String,
    name: String,
    pub(crate) api: api::Api,
    /// 下载/缩略图用 HTTP 客户端（不设总超时，跟随重定向）。
    pub(crate) http: reqwest::Client,
    pub(crate) cache: Mutex<files::PathCache>,
}

/// 工厂函数（供 GUI / CLI / transfer 的 DriveKind 分派调用）。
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
        user_agent: WEB_UA.to_string(),
        timeout_secs: 0,
        connect_timeout_secs: 30,
        follow_redirects: true,
        no_proxy: true,
        http2: false,
    })?;
    let api = api::Api::new(init.data_dir.clone(), api_http);
    let name = if init.name.trim().is_empty() {
        "腾讯微云".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!(
            "微云",
            "适配器初始化：id={} data_dir={:?}",
            init.id,
            init.data_dir
        );
    }
    Ok(Arc::new(WeiyunDrive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(20))),
    }))
}

/// 由容量字段换算 `Quota`（微云 `used_space`/`total_space` 直接是字节）。
pub(crate) fn quota_from_fields(used: i64, total: i64) -> Option<Quota> {
    if total <= 0 {
        return None;
    }
    let total = total as u64;
    let used = used.max(0) as u64;
    let used = used.min(total);
    Some(Quota {
        total,
        used,
        free: total.saturating_sub(used),
    })
}

/// 会员等级文本（`weiyun_vip_info.weiyun_vip` 为 true 时是有效微云会员）。
pub(crate) fn vip_text(vip: Option<&Value>) -> String {
    let Some(v) = vip else {
        return String::new();
    };
    let active = v
        .get("weiyun_vip")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if active {
        "微云会员".to_string()
    } else {
        String::new()
    }
}

impl WeiyunDrive {
    pub(crate) fn clear_cache(&self) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// 拉取账号信息并回填会话里的 uin / 昵称 / 根目录 key。
    pub(crate) async fn user_info(&self) -> Result<Value> {
        let s = self.api.snapshot();
        if !s.valid() {
            return Err(Error::auth(
                "腾讯微云未登录：请使用内置浏览器扫码登录，或导入 Cookie（需含 wyctoken）",
            ));
        }
        let data = self
            .api
            .post_cmd(
                "weiyunQdiskClient",
                "DiskUserInfoGet",
                api::CMD_USER_INFO,
                json!({
                    "is_get_upload_flow_flag": true,
                    "is_get_high_speed_flow_info": true,
                    "is_get_weiyun_flag": true,
                    "is_get_user_reward_info": true,
                    "is_get_space_clean_info": true,
                }),
            )
            .await?;
        let mut s = self.api.snapshot();
        let uin = vstr(data.get("uin"));
        let nick = vstr(data.get("nick_name"));
        let phone = vstr(data.get("phone_number"));
        let main = vstr(data.get("main_dir_key"));
        let root = vstr(data.get("root_dir_key"));
        if !uin.is_empty() {
            s.uin = uin.clone();
            s.user_id = uin;
        }
        if !nick.is_empty() {
            s.display_name = nick;
        }
        if !phone.is_empty() {
            s.user_name = phone;
        }
        if !main.is_empty() {
            s.root_key = main;
        }
        if !root.is_empty() {
            s.top_key = root;
        }
        if let Err(e) = self.api.replace_session(s) {
            wp_core::log_warn!("微云", "保存登录态失败（不影响本次请求）：{e}");
        }
        Ok(data)
    }

    async fn account_info(&self) -> Result<AccountInfo> {
        let s = self.api.snapshot();
        if !s.valid() {
            return Err(Error::auth(
                "腾讯微云未登录：请使用内置浏览器扫码登录，或导入 Cookie（需含 wyctoken）",
            ));
        }
        let data = self.user_info().await?;
        let used = vint(data.get("used_space"));
        let total = vint(data.get("total_space"));
        let quota = quota_from_fields(used, total);
        let s = self.api.snapshot();
        let display_name = if !s.display_name.trim().is_empty() {
            s.display_name.clone()
        } else {
            "微云用户".to_string()
        };
        let user_name = if !s.user_name.trim().is_empty() {
            s.user_name.clone()
        } else {
            s.uin.clone()
        };
        let mut extra = serde_json::Map::new();
        if !s.uin.is_empty() {
            extra.insert("uin".into(), json!(s.uin));
        }
        extra.insert("usedSpace".into(), json!(used.max(0)));
        extra.insert("totalSpace".into(), json!(total.max(0)));
        if let Some(t) = data.get("terminal_info").and_then(|t| t.get("recycle_valid_period")) {
            extra.insert("recycleValidPeriod".into(), t.clone());
        }
        Ok(AccountInfo {
            display_name,
            user_name,
            user_id: if s.user_id.trim().is_empty() {
                s.uin.clone()
            } else {
                s.user_id.clone()
            },
            vip: vip_text(data.get("weiyun_vip_info")),
            quota,
            extra,
        })
    }

    /// 解析并验证登录文本（Cookie / JSON），成功后写入会话并请求一次账号信息校验。
    async fn login_with_token(&self, text: &str) -> Result<AccountInfo> {
        let mut s = session::parse_login_input(text)?;
        s.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        s.fill_from_cookies();
        self.api.replace_session(s)?;
        self.clear_cache();
        match self.account_info().await {
            Ok(info) => Ok(info),
            Err(e) => {
                // 校验失败清掉刚写入的会话，避免「半登录」。
                let _ = self.api.clear();
                Err(e)
            }
        }
    }
}

#[async_trait]
impl Drive for WeiyunDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Weiyun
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
            // 移动可用；复制在个人盘没有可用接口（见 copy_entries）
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
            categories: true,
        }
    }

    async fn account(&self) -> Result<AccountInfo> {
        self.account_info().await
    }

    async fn auth_caps(&self) -> Result<AuthCaps> {
        Ok(self.caps().auth)
    }

    async fn login_token(&self, token: &str, _extra: &str) -> Result<AccountInfo> {
        self.login_with_token(token).await
    }

    /// 内置浏览器登录回传 JSON / Cookie 文本，统一解析。
    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        self.login_with_token(text).await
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
        files::move_entries(self, paths, dest_dir).await
    }

    async fn copy_entries(&self, _paths: &[String], _dest_dir: &str) -> Result<OpReport> {
        Err(files::copy_unsupported())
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
        Err(share::share_info_unsupported())
    }

    async fn save_shared(&self, _url: &str, _password: &str, _dest_dir: &str) -> Result<OpReport> {
        Err(share::save_shared_unsupported())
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
            "腾讯微云网页端没有上传记录接口（传输列表在页面内存态，实测未发现对应接口）",
        ))
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        search::category_list(self, category).await
    }

    /// 写权限探测：根目录建临时目录 → 删除（进回收站）→ 确认不可见 → 彻底清理回收站里**自己的**探针。
    async fn write_probe(&self) -> Result<String> {
        let name = format!(".wp_probe_{}", wp_core::util::random_hex(8));
        let path = format!("/{name}");
        let probe = files::ensure_dir(self, &path).await?;
        // 新建后立即删偶尔赶不上服务端索引：删一次，失败/仍存在则稍等重试。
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
                "腾讯微云写权限探测失败：临时目录已创建但删除未成功，请稍后重试",
            ));
        }
        Ok("腾讯微云写入正常".to_string())
    }
}

/// 测试/工具用：解析登录文本，返回 `(wyctoken, login_type)`（不发网络请求）。
pub fn parse_login_text(text: &str) -> Result<(String, String)> {
    let s = session::parse_login_input(text)?;
    let lt = match s.login_type() {
        session::LoginType::Weixin => "weixin",
        session::LoginType::WeixinOpenId => "weixin_openid",
        session::LoginType::Qq => "qq",
        session::LoginType::QqOpenId => "qq_openid",
        session::LoginType::Unknown => "unknown",
    };
    Ok((s.gtk(), lt.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "wp-weiyun-{tag}-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ))
    }

    fn drive(data_dir: &std::path::Path) -> Arc<dyn Drive> {
        create(DriveInit {
            id: "weiyun".into(),
            name: String::new(),
            data_dir: data_dir.to_path_buf(),
            threads: 0,
            verbose: false,
        })
        .unwrap()
    }

    #[test]
    fn caps_advertises_verified_features() {
        let dir = temp_dir("caps");
        let d = drive(&dir);
        let c = d.caps();
        assert!(c.auth.token && c.auth.cookie && c.auth.browser && !c.auth.qr);
        assert!(c.auth.any());
        assert!(c.mkdir && c.rename && c.move_copy && c.search);
        assert!(c.share && !c.share_info && !c.share_save);
        assert!(c.recycle && c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(c.upload && c.download && c.direct_link);
        assert!(c.categories);
        assert!(!c.upload_records && !c.cloud_add && !c.cloud_tasks);
        assert_eq!(d.kind(), DriveKind::Weiyun);
        assert_eq!(d.kind().slug(), "weiyun");
        assert_eq!(d.kind().label(), "腾讯微云");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_name_is_weiyun_label() {
        let dir = temp_dir("name");
        let d = drive(&dir);
        assert_eq!(d.name(), "腾讯微云");
        assert_eq!(d.id(), "weiyun");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_login_text_helper() {
        let text = "uin=10001; wy_uf=2; weiyun_wx_openid=o_fake; weiyun_wx_access_token=1_fake; wyctoken=1234567890";
        let (gtk, lt) = parse_login_text(text).unwrap();
        assert_eq!(gtk, "1234567890");
        assert_eq!(lt, "weixin_openid");
        let qq = "uin=1; wy_uf=0; skey=@k; p_skey=p; wyctoken=5381";
        let (gtk, lt) = parse_login_text(qq).unwrap();
        assert_eq!(gtk, "5381");
        assert_eq!(lt, "qq");
        assert!(parse_login_text("").is_err());
    }

    #[test]
    fn account_requires_login() {
        let dir = temp_dir("account");
        let d = drive(&dir);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(d.account()).unwrap_err();
        assert!(err.is_auth());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn login_cookie_rejects_garbage_and_keeps_logged_out() {
        let dir = temp_dir("logincookie");
        let d = drive(&dir);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(d.login_cookie("not a cookie")).unwrap_err();
        assert!(err.is_auth());
        // 失败后不应留下会话
        assert!(session::load(&dir).cookies.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quota_from_fields_converts_bytes() {
        // 微云免费账号常见 10 GiB；used/total 直接是字节
        let q = quota_from_fields(5_000_000_000, 10_737_418_240).unwrap();
        assert_eq!(q.total, 10_737_418_240);
        assert_eq!(q.used, 5_000_000_000);
        assert_eq!(q.free, 10_737_418_240 - 5_000_000_000);
        assert!(q.used_ratio() > 0.4 && q.used_ratio() < 0.6);
        assert!(quota_from_fields(0, 0).is_none());
        assert!(quota_from_fields(10, -1).is_none());
        // used 超过 total 时夹紧
        let q = quota_from_fields(200, 100).unwrap();
        assert_eq!(q.used, 100);
        assert_eq!(q.free, 0);
        // 负数 used 归零
        let q = quota_from_fields(-5, 100).unwrap();
        assert_eq!(q.used, 0);
        assert_eq!(q.free, 100);
    }

    #[test]
    fn vip_text_maps_active_membership() {
        assert_eq!(vip_text(None), "");
        assert_eq!(vip_text(Some(&json!({"weiyun_vip": true}))), "微云会员");
        assert_eq!(vip_text(Some(&json!({"weiyun_vip": false, "old_weiyun_vip": true}))), "");
        assert_eq!(vip_text(Some(&json!({}))), "");
    }

    #[test]
    fn unsupported_methods_are_explicit() {
        let dir = temp_dir("unsup");
        let d = drive(&dir);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let e = rt.block_on(d.copy_entries(&["/a".into()], "/b")).unwrap_err();
        assert!(format!("{e}").contains("复制"));
        let e = rt.block_on(d.upload_records(10)).unwrap_err();
        assert!(format!("{e}").contains("上传记录"));
        let e = rt.block_on(d.share_info("https://share.weiyun.com/x", "")).unwrap_err();
        assert!(format!("{e}").contains("share.weiyun.com"));
        let e = rt.block_on(d.save_shared("https://share.weiyun.com/x", "", "/")).unwrap_err();
        assert!(format!("{e}").contains("转存"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_rejects_relative_parent_segments() {
        let dir = temp_dir("norm");
        let d = drive(&dir);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // 未登录时也会先做路径规范化校验
        let e = rt.block_on(d.list("/a/../b")).unwrap_err();
        assert!(format!("{e}").contains("相对段"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
