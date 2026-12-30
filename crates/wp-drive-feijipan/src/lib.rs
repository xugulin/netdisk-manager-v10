//! 小飞机网盘（www.feijipan.com）适配器。
//!
//! 协议逆向自网页端 bundle（`app.1797404580054.*.js` + `chunk.*`，2026-12 版本，经内置浏览器
//! 抓包校准公共参数与登录接口）：
//!
//! * 鉴权：localStorage `disk-pc-vuex.common.appToken`，所有请求作为 query 参数 `appToken`；
//!   由内置浏览器登录后采集，或手工粘贴 appToken / 回传 JSON（见 [`session`]）；
//! * 签名：`timestamp = AES-128-ECB(PKCS7, "dingHao-disk-app", 毫秒时间戳十进制字符串)` 的 hex；
//!   下载 `downloadId = AES(fileId|userId)`（见 [`api`]）；
//! * 文件：`api.feijipan.com` 的 `/app/record/file/list` 等（fileId/folderId 定位，根 `0`），
//!   列表/建目录/改名/移动/删除到回收站；**无复制接口**；
//! * 上传：整文件 MD5 → `POST /app/vod/getUpToken` → 直传点播专业版 VOD Pro
//!   （4MB 分片 multipart，COS 风格签名，`x-amz-meta-callback` 回调入库）→ 轮询 `/ws/vod/results`；
//!   支持秒传（`upToken == -1`）；`>= 10GiB` 拒绝（网页端限制）；
//! * 下载：`GET /ws/file/redirect?downloadId=...`（跟随 302 到 CDN）；
//! * 搜索：`GET /app/record/search/list`；分类：`/app/record/file/list?type=`（文档/应用本地按扩展名筛）；
//! * 分享：创建（`/app/share/url`）、列表（`/app/record/share/list`）、取消（`/app/share/cancel`）；
//!   **分享查看/转存未逆向**（独立分享站点），`caps.share_info/share_save=false` 并返回 `Unsupported`；
//! * 回收站：列表/恢复/彻底删除/清空（`/app/record/recycle/list`、`/app/file/resume`、
//!   `/app/file/delete {status:-1}`）；
//! * 账号容量：`/app/user/info/map` + `/app/user/account/map`（`totalSize`/`usedSize` 单位 **KB**，
//!   换算为字节；总容量 = `totalSize + 有效 vipSize + 有效 contractSize + rewardSize`）；
//! * 缩略图：列表项的 `fileUrl`（仅图片/视频）或显式缩略图字段，CDN 直取；
//! * 上传记录/云添加：网页端未见对应接口，不支持。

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
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wp_core::model::{
    AccountInfo, AuthCaps, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn, Quota,
    RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions, UploadRecord,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, ShareOptions};

/// 适配器实例。
pub struct FeijipanDrive {
    id: String,
    name: String,
    pub(crate) api: Api,
    /// 下载/缩略图/上传用 HTTP 客户端（不设总超时，跟随重定向）。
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
        "小飞机网盘".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!(
            "小飞机",
            "适配器初始化：id={} data_dir={:?}",
            init.id,
            init.data_dir
        );
    }
    Ok(Arc::new(FeijipanDrive {
        id: init.id,
        name,
        api,
        http: dl_http,
        cache: Mutex::new(files::PathCache::new(Duration::from_secs(20))),
    }))
}

// ───────────────────────── 纯函数（可单测） ─────────────────────────

/// 解析数值字段（数字或数字字符串）。
pub(crate) fn num(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| f.max(0.0) as u64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

/// 是否仍有效（`vipTime` / `contractTime` 为 `"YYYY-MM-DD HH:mm:ss"` 本地时间；空 = 无效）。
pub(crate) fn still_valid(time_str: &str, now: i64) -> bool {
    files::parse_time(time_str).map(|t| t > now).unwrap_or(false)
}

/// 由 `/app/user/account/map` 计算容量（**KB → 字节**）。
///
/// `totalSize`、`usedSize`、`vipSize`、`contractSize`、`rewardSize` 均为 KB
/// （网页端用 `1024 * (totalSize - usedSize)` 与字节数比较，见 `chunk.Files` 上传容量校验）。
pub(crate) fn quota_from_account(acct: &Value, now: i64) -> Option<Quota> {
    let total_kb_base = num(acct.get("totalSize"));
    let vip_kb = num(acct.get("vipSize"));
    let contract_kb = num(acct.get("contractSize"));
    let reward_kb = num(acct.get("rewardSize"));
    let used_kb = num(acct.get("usedSize"));
    let mut total_kb = total_kb_base.saturating_add(reward_kb);
    if still_valid(&api::vstr(acct.get("vipTime")), now) {
        total_kb = total_kb.saturating_add(vip_kb);
    }
    if still_valid(&api::vstr(acct.get("contractTime")), now) {
        total_kb = total_kb.saturating_add(contract_kb);
    }
    if total_kb == 0 && used_kb == 0 {
        return None;
    }
    let total = total_kb.saturating_mul(1024);
    let used = used_kb.saturating_mul(1024).min(total);
    Some(Quota {
        total,
        used,
        free: total.saturating_sub(used),
    })
}

/// 会员标签（网页端 `userInfo.isVip` + `accountInfo.vipId`：1=VIP、2=SVIP、4=SSVIP）。
pub(crate) fn vip_label(info: &Value, acct: &Value) -> String {
    let is_vip = info
        .get("isVip")
        .map(|v| v.as_bool().unwrap_or(false) || v.as_i64() == Some(1))
        .unwrap_or(false);
    if !is_vip {
        return "非会员".to_string();
    }
    match num(acct.get("vipId")) {
        1 => "VIP".to_string(),
        2 => "SVIP".to_string(),
        4 => "SSVIP".to_string(),
        n => format!("VIP{n}"),
    }
}

/// 手机号打码显示（`138****1234`）；非手机号原样返回。
pub(crate) fn mask_account(account: &str) -> String {
    let a = account.trim();
    if a.len() == 11 && a.chars().all(|c| c.is_ascii_digit()) {
        format!("{}****{}", &a[..3], &a[7..])
    } else if a.is_empty() {
        String::new()
    } else {
        a.to_string()
    }
}

impl FeijipanDrive {
    pub(crate) fn clear_cache(&self) {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub(crate) fn cache_get(&self, path: &str) -> Option<RemoteEntry> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(path)
    }

    async fn login_with_token(&self, text: &str, _extra: &str) -> Result<AccountInfo> {
        let mut s = session::parse_login_input(text)?;
        s.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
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

    /// 拉取账号信息并更新会话/容量；失败时保留已有 session 内容不动。
    async fn account_info(&self) -> Result<AccountInfo> {
        let s = self.api.snapshot();
        if !s.valid() {
            return Err(Error::auth(
                "小飞机网盘未登录：请用内置浏览器登录，或粘贴 appToken",
            ));
        }
        let info_root = self.api.get("/app/user/info/map", &[]).await?;
        let info = info_root.get("map").cloned().unwrap_or(Value::Null);
        let acct_root = self.api.get("/app/user/account/map", &[]).await?;
        let acct = acct_root.get("map").cloned().unwrap_or(Value::Null);

        let user_id = {
            let a = api::vstr(info.get("userId"));
            if a.is_empty() {
                api::vstr(acct.get("userId"))
            } else {
                a
            }
        };
        let account = api::vstr(acct.get("account"));
        // 账号接口必须返回 userId（后续下载/上传依赖）；缺失说明登录态不完整
        if user_id.is_empty() {
            return Err(Error::auth(
                "小飞机网盘登录态无效：账号接口未返回 userId，请重新登录",
            ));
        }
        let now = wp_core::util::now_ts();
        let quota = quota_from_account(&acct, now);
        let nick = {
            let a = api::vstr(info.get("nickname"));
            if a.is_empty() {
                api::vstr(info.get("name"))
            } else {
                a
            }
        };
        let display = {
            let a = api::vstr(info.get("userName"));
            if !a.is_empty() {
                a
            } else if !nick.is_empty() {
                nick.clone()
            } else {
                mask_account(&account)
            }
        };
        let vip = vip_label(&info, &acct);
        let (used, total) = quota.as_ref().map(|q| (q.used, q.total)).unwrap_or((0, 0));

        let mut s2 = s.clone();
        s2.user_id = user_id.clone();
        s2.account = account.clone();
        s2.display_name = display.clone();
        s2.user_name = if nick.is_empty() {
            display.clone()
        } else {
            nick.clone()
        };
        s2.used_space = used;
        s2.total_space = total;
        s2.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        // 尽力落盘（失败不阻断账号读取）
        let _ = self.api.replace_session(s2);

        let mut extra = serde_json::Map::new();
        extra.insert("account".into(), json!(account));
        if let Some(q) = &quota {
            extra.insert("used_bytes".into(), json!(q.used));
            extra.insert("total_bytes".into(), json!(q.total));
            extra.insert("free_bytes".into(), json!(q.free));
        }
        Ok(AccountInfo {
            display_name: display,
            user_name: account,
            user_id,
            vip,
            quota,
            extra,
        })
    }
}

#[async_trait]
impl Drive for FeijipanDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Feijipan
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
            // 分享查看/转存未逆向：不宣称支持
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

    /// 内置浏览器登录回传 JSON / appToken 文本，统一解析。
    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        self.login_with_token(text, "").await
    }

    async fn logout(&self) -> Result<()> {
        // 只清本地（不调用服务端注销，避免误踢其它设备上的网页会话）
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
        files::move_or_copy(self, paths, dest_dir, false).await
    }

    async fn copy_entries(&self, paths: &[String], dest_dir: &str) -> Result<OpReport> {
        files::move_or_copy(self, paths, dest_dir, true).await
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
        // 彻底删除回收站里的探针（只按名字/ID 删自己的，绝不清空回收站）。
        if let Ok(items) = recycle::list(self).await {
            let ids: Vec<String> = items
                .iter()
                .filter(|r| r.name == name || r.id == probe.id)
                .map(|r| r.id.clone())
                .collect();
            for chunk in ids.chunks(50) {
                let _ = recycle::delete(self, chunk).await;
            }
        }
        if !deleted {
            return Err(Error::other(
                "小飞机网盘写权限探测失败：临时目录已创建但删除未成功，请稍后重试",
            ));
        }
        Ok("小飞机网盘写入正常".to_string())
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
            "小飞机网盘网页端的传输列表是页面内存态（/app/record/file/link 字段未验证），暂不提供上传记录",
        ))
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        thumb::fetch(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        search::category_list(self, category).await
    }
}

/// 测试/工具用：解析登录文本，返回 `(app_token, uuid)`（不发网络请求）。
pub fn parse_login_text(text: &str) -> Result<(String, String)> {
    let s = session::parse_login_input(text)?;
    Ok((s.app_token, s.uuid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_advertises_completed_features() {
        let dir = std::env::temp_dir().join(format!(
            "wp-feijipan-caps-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let drive = create(DriveInit {
            id: "feijipan".into(),
            name: String::new(),
            data_dir: dir.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let c = drive.caps();
        assert_eq!(drive.kind(), DriveKind::Feijipan);
        assert_eq!(drive.name(), "小飞机网盘");
        assert_eq!(drive.id(), "feijipan");
        assert!(c.auth.browser && c.auth.token && c.auth.cookie);
        assert!(c.mkdir && c.rename && c.move_copy && c.search);
        assert!(c.share && c.direct_link && c.recycle && c.upload && c.download);
        assert!(c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(c.categories);
        // 未实现的明确置 false，不伪造
        assert!(!c.share_info && !c.share_save);
        assert!(!c.cloud_add && !c.cloud_tasks && !c.upload_records);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_login_text_helper() {
        let (t, u) = parse_login_text("appToken=fake-token-123").unwrap();
        assert_eq!(t, "fake-token-123");
        assert!(!u.is_empty());
        assert!(parse_login_text("").is_err());
    }

    #[test]
    fn account_requires_login() {
        let dir = std::env::temp_dir().join(format!(
            "wp-feijipan-acct-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let drive = create(DriveInit {
            id: "feijipan".into(),
            name: "小飞机网盘".into(),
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
        assert!(err.is_auth(), "未登录应返回 auth 错误：{err}");
        // 下载直链也要求登录
        let err = rt.block_on(drive.direct_link("/a.txt")).unwrap_err();
        assert!(err.is_auth(), "未登录取直链应返回 auth 错误：{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mask_account_shapes() {
        assert_eq!(mask_account("13800001234"), "138****1234");
        assert_eq!(mask_account(""), "");
        assert_eq!(mask_account("user@example.com"), "user@example.com");
        assert_eq!(mask_account("12345"), "12345");
    }

    #[test]
    fn quota_kb_to_bytes_and_expiry() {
        // totalSize 10GiB(KB) + 有效 VIP 5TiB(KB) + 过期 contract 不计 + reward
        let now = 1_800_000_000i64;
        let acct = json!({
            "account": "13800001234",
            "userId": 10001,
            "totalSize": 10 * 1024 * 1024, // 10GiB 以 KB 计
            "usedSize": 1024 * 1024,       // 1GiB 以 KB 计
            "vipSize": 5 * 1024 * 1024 * 1024u64,
            "vipTime": "2030-01-01 00:00:00",
            "contractSize": 999,
            "contractTime": "2020-01-01 00:00:00",
            "rewardSize": 1024,
            "vipId": 1
        });
        let q = quota_from_account(&acct, now).unwrap();
        let expect_total_kb = 10 * 1024 * 1024 + 5 * 1024 * 1024 * 1024u64 + 1024;
        assert_eq!(q.total, expect_total_kb * 1024);
        assert_eq!(q.used, 1024 * 1024 * 1024);
        assert_eq!(q.free, q.total - q.used);
    }

    #[test]
    fn quota_without_valid_vip_and_empty() {
        let now = 1_800_000_000i64;
        let acct = json!({
            "totalSize": 1024, "usedSize": 100,
            "vipSize": 5000, "vipTime": "2020-01-01 00:00:00",
            "contractSize": 7000, "contractTime": ""
        });
        let q = quota_from_account(&acct, now).unwrap();
        assert_eq!(q.total, 1024 * 1024);
        assert_eq!(q.used, 100 * 1024);
        // 全 0 → None（不编造容量）
        assert!(quota_from_account(&json!({}), now).is_none());
        assert!(quota_from_account(&json!({"totalSize": 0, "usedSize": 0}), now).is_none());
    }

    #[test]
    fn quota_used_clamped_to_total() {
        let q = quota_from_account(&json!({"totalSize": 100, "usedSize": 500}), 0).unwrap();
        assert_eq!(q.used, q.total);
        assert_eq!(q.free, 0);
    }

    #[test]
    fn vip_labels() {
        assert_eq!(vip_label(&json!({"isVip": false}), &json!({"vipId": 1})), "非会员");
        assert_eq!(vip_label(&json!({"isVip": true}), &json!({"vipId": 1})), "VIP");
        assert_eq!(vip_label(&json!({"isVip": true}), &json!({"vipId": 2})), "SVIP");
        assert_eq!(vip_label(&json!({"isVip": true}), &json!({"vipId": 4})), "SSVIP");
        assert_eq!(vip_label(&json!({"isVip": true}), &json!({"vipId": 9})), "VIP9");
        // 兼容数字 isVip
        assert_eq!(vip_label(&json!({"isVip": 1}), &json!({"vipId": 2})), "SVIP");
    }

    #[test]
    fn num_handles_types() {
        assert_eq!(num(Some(&json!(12))), 12);
        assert_eq!(num(Some(&json!("34"))), 34);
        assert_eq!(num(Some(&json!(" 56 "))), 56);
        assert_eq!(num(Some(&json!(1.9))), 1);
        assert_eq!(num(Some(&json!(-5))), 0);
        assert_eq!(num(None), 0);
    }

    #[test]
    fn still_valid_semantics() {
        let now = files::parse_time("2026-12-31 00:00:00").unwrap();
        assert!(still_valid("2027-01-01 00:00:00", now));
        assert!(!still_valid("2026-12-30 00:00:00", now));
        assert!(!still_valid("", now));
        assert!(!still_valid("garbage", now));
    }

    #[test]
    fn logout_clears_local_session() {
        let dir = std::env::temp_dir().join(format!(
            "wp-feijipan-logout-{}-{}",
            std::process::id(),
            wp_core::util::random_hex(4)
        ));
        let drive = create(DriveInit {
            id: "feijipan".into(),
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
        rt.block_on(drive.logout()).unwrap();
        assert!(!session::cred_path(&dir).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
