//! 百度网盘适配器（Rust 重写版）。
//!
//! 协议依据：`docs/research/百度_协议.md`（Python 源项目只读分析）。
//! 关键约束：
//! * 认证载体是 Cookie：`BDUSS`(+`BDUSS_BFESS`) + `STOKEN`，另有会变化的
//!   `bdstoken`；每个业务请求都必须同时带 BDUSS 与 STOKEN，否则 `errno:-6`。
//! * 公共 query 为 `clienttype=0&app_id=250528&web=1&dp-logid=...`，
//!   写操作另带 `channel=chunlei` / `bdstoken`。
//! * `errno:-6` 只允许补一次 bdstoken 后重放；HTTP 401 不重放；
//!   连接失败重试 3 次（0.5/1/2s），读超时不重试。
//! * 上传走 rapidupload → precreate → superfile2 → create，MD5 有“纯净/展示态”
//!   两套表示；下载走 `filemetas?dlink=1` 取服务端签好的直链，必须带 Cookie。
//! * 回收站走 `/api/recycle/list/` 与 `/api/recycle/restore`；彻底删除/清空
//!   会触发 132 短信风控，Python 源码刻意不自动化，这里同样不实现。
//! * 分类浏览走 `/api/categorylist`；分享校验/转存走 verify → list → transfer。
//! * 云添加：创建走 `cloud_dl?method=add_task`（真机反推，错误字段是
//!   `error_code`），列表走 `method=list_task`；详见 `cloud.rs` 顶部注释。
//! * 缩略图：条目从响应 `thumbs` 提取 URL，`fetch_thumbnail` 用会话 Cookie
//!   拉取 CDN 原始字节（详见 `files.rs`）。
//!
//! 对外唯一入口是 [`create`]。

pub mod session;

mod auth;
mod category;
mod cloud;
mod download;
mod files;
mod http;
mod recycle;
mod share;
mod upload;

use crate::http::Http;
use crate::session::{QrSession, Session};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use wp_core::model::{
    AccountInfo, AuthCaps, CloudTask, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn,
    RecycleEntry, RemoteEntry, ShareDetail, UploadOptions,
};
use wp_core::util::now_ts;
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, QrChallenge, QrPoll, ShareOptions};

/// 网盘业务域名。
pub(crate) const PAN: &str = "https://pan.baidu.com";
/// 登录/账号域名。
pub(crate) const PASSPORT: &str = "https://passport.baidu.com";
/// 上传接入点（locateupload）。
pub(crate) const PCS_FILE: &str = "https://d.pcs.baidu.com/rest/2.0/pcs/file";
/// 网盘 Web 固定 app id。
pub(crate) const APP_ID: &str = "250528";
/// 浏览器 UA（与抓包环境一致，见文档 §2.3）——**仅用于网页 API**（/api/*、passport 等）。
pub(crate) const UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/151.0.0.0 Safari/537.36";
/// 下载直链（`d.pcs.baidu.com` → `*.baidupcs.com`）专用 UA：**百度网盘客户端标识**。
///
/// 真机实测（2026-10-19）：非会员账号下载**大文件**（>约 50MB）时，CDN 会按 UA 做授权判定，
/// 浏览器 UA 请求直链一律 403 `error_code:31326 user is not authorized, hitcode:119`；
/// 把 UA 换成 `netdisk;...` 客户端标识后，同一 Cookie/直链立即 206 正常返回（小文件两种 UA 都行）。
/// 因此取直链返回的 headers 与 wp-net 下载器/播放流代理的上游请求统一使用本 UA。
pub(crate) const DOWNLOAD_UA: &str = "netdisk;P2SP;3.0.0;netdisk;11.0.0;Windows10;x64";
/// 扫码登录总超时 / 二维码有效期（秒）。
pub(crate) const QR_TTL_SECS: u64 = 300;
/// 上传分片大小：4 MiB。
pub(crate) const CHUNK_SIZE: u64 = 4 * 1024 * 1024;
/// 秒传 slice-md5 / data_content 取样长度：256 KiB。
pub(crate) const SLICE_SIZE: u64 = 256 * 1024;
/// 下载单次 Range 最大跨度：4 MiB。
///
/// 真机实测（2026-10-19）：非会员账号下载大文件时，CDN 对 **无 Range** 请求、
/// `Range: bytes=0-`（开区间）和 **跨度 >约 5MB** 的 Range 一律 403 `31326`；
/// 只有 ≤5MB 的**有界** Range 才 206。取 4 MiB 留安全余量，下载器会按此跨度分块。
pub(crate) const MAX_RANGE_SPAN: u64 = 4 * 1024 * 1024;

/// 百度网盘驱动实例。
pub struct BaiduDrive {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) data_dir: PathBuf,
    /// 当前会话（只存一份，登录/刷新/登出都改它）。
    pub(crate) session: Mutex<Session>,
    /// 扫码登录临时会话（只存一份）。
    pub(crate) qr: Mutex<Option<QrSession>>,
    /// 已确认存在的远端目录，避免重复 stat/create。
    pub(crate) dir_cache: Mutex<HashSet<String>>,
    /// locateupload 域名缓存。
    pub(crate) domain: Mutex<Option<http::DomainCache>>,
    pub(crate) http: Http,
}

/// 取锁；即使之前有 panic 中毒也继续用（凭证结构简单，不会半更新）。
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl BaiduDrive {
    pub(crate) fn session_snapshot(&self) -> Session {
        lock(&self.session).clone()
    }

    pub(crate) fn session_valid(&self) -> bool {
        lock(&self.session).valid()
    }

    pub(crate) fn cookie_header(&self) -> String {
        lock(&self.session).cookie_header()
    }

    pub(crate) fn bdstoken_value(&self) -> String {
        lock(&self.session).bdstoken.clone()
    }

    /// 当前会话是否具备写能力（由 `gettemplatevariable` 成功或写操作成功置位）。
    pub(crate) fn write_ok_value(&self) -> bool {
        lock(&self.session).write_ok
    }

    pub(crate) fn uk_value(&self) -> Option<i64> {
        lock(&self.session).uk
    }

    /// 保存新会话（先落盘再替换内存；0600）。
    pub(crate) fn set_session(&self, s: Session) -> Result<()> {
        s.save(&self.data_dir)?;
        *lock(&self.session) = s;
        Ok(())
    }

    /// 修改会话并落盘。落盘失败只告警（内存仍然可用，下次刷新会再存）。
    pub(crate) fn mutate_session<F: FnOnce(&mut Session)>(&self, f: F) {
        let mut guard = lock(&self.session);
        f(&mut guard);
        guard.updated = now_ts();
        if let Err(e) = guard.save(&self.data_dir) {
            wp_core::log_warn!("百度", "会话落盘失败：{e}");
        }
    }

    pub(crate) fn cached_dir(&self, path: &str) -> bool {
        lock(&self.dir_cache).contains(path)
    }

    pub(crate) fn mark_dir(&self, path: &str) {
        lock(&self.dir_cache).insert(path.to_string());
    }

    pub(crate) fn clear_dir_cache(&self) {
        lock(&self.dir_cache).clear();
    }

    pub(crate) fn dp_next(&self) -> String {
        self.http.dp.next()
    }
}

/// 创建百度网盘驱动。凭证写在 `init.data_dir/凭证.json`。
pub fn create(init: DriveInit) -> Result<Arc<dyn Drive>> {
    if !init.data_dir.as_os_str().is_empty() {
        std::fs::create_dir_all(&init.data_dir).map_err(Error::Io)?;
    }
    let session = Session::load(&init.data_dir);
    let name = if init.name.trim().is_empty() {
        "百度网盘".to_string()
    } else {
        init.name.clone()
    };
    let http = Http::new()?;
    wp_core::log_info!(
        "百度",
        "初始化「{}」：{}；{}",
        name,
        if session.valid() {
            "已登录"
        } else {
            "未登录"
        },
        session.masked_summary()
    );
    Ok(Arc::new(BaiduDrive {
        id: init.id,
        name,
        data_dir: init.data_dir,
        session: Mutex::new(session),
        qr: Mutex::new(None),
        dir_cache: Mutex::new(HashSet::new()),
        domain: Mutex::new(None),
        http,
    }))
}

/// errno / 错误消息提取。
pub(crate) fn err_text(v: &Value, fallback: &str) -> String {
    for key in ["errmsg", "err_msg", "show_msg", "error_msg", "msg"] {
        if let Some(s) = v.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    fallback.to_string()
}

/// 百度 errno → 统一错误分类。
pub(crate) fn map_errno(code: i64, v: &Value) -> Error {
    let msg = err_text(v, "");
    match code {
        // 真机实测（2026-10-19）：BDUSS 仍有效但 STOKEN 失效/被浏览器重新登录轮换时，
        // 读接口（list/getinfo/loginStatus）正常，写接口（create/filemanager/upload）
        // 一律 errno:-6。这不是"没登录"，而是「会话只读」：必须重新拿一份最新 STOKEN。
        -6 => Error::auth(if msg.is_empty() {
            "会话只读或已失效（errno:-6）：浏览/下载可用，上传/新建/改名/删除等写操作被拒。\
             处理：①重新扫码登录；②或在浏览器重新登录 pan.baidu.com 后复制最新 \
             Cookie（BDUSS + STOKEN）到「登录 → Cookie」导入；③若空间已超限，需先扩容/清理"
                .to_string()
        } else {
            format!("会话只读或已失效（errno:-6）：{msg}")
        }),
        // 真机实测：filemetas/部分接口对"不存在"返回 12（无 errmsg）。
        12 => Error::not_found(if msg.is_empty() {
            "路径或文件不存在（errno:12）".to_string()
        } else {
            format!("路径或文件不存在（errno:12）：{msg}")
        }),
        -9 => Error::not_found(if msg.is_empty() {
            "目录或文件不存在（errno:-9）".to_string()
        } else {
            format!("目录或文件不存在（errno:-9）：{msg}")
        }),
        132 => Error::server(
            132,
            if msg.is_empty() {
                "操作被风控拦截，需要人工完成短信验证（errno:132）；请前往网页版回收站操作：https://pan.baidu.com/disk/main#/recycle".to_string()
            } else {
                format!("操作被风控拦截，需要人工完成短信验证（errno:132）：{msg}；请前往网页版回收站操作：https://pan.baidu.com/disk/main#/recycle")
            },
        ),
        404 => Error::not_found(if msg.is_empty() {
            "未找到（errno:404）".to_string()
        } else {
            format!("未找到（errno:404）：{msg}")
        }),
        _ => {
            let text = if msg.is_empty() {
                format!("接口返回异常（errno:{code}）")
            } else {
                format!("{msg}（errno:{code}）")
            };
            Error::server(code, text)
        }
    }
}

/// 当前毫秒时间戳（passport/登录参数用）。
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[async_trait]
impl Drive for BaiduDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Baidu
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
                qr: true,
                cookie: true,
                // 浏览器登录（短信/扫码/密码）：打开本机浏览器完成百度登录框后自动取回 Cookie
                browser: true,
                ..Default::default()
            },
            mkdir: true,
            rename: true,
            move_copy: true,
            // 百度 Web 有 /api/search；研究文档未覆盖，本实现按公开接口补上，
            // 具体见 files.rs 的注释（待真机确认）。
            search: true,
            share: true,
            direct_link: true,
            // 回收站：列表/还原有实测端点；彻底删除/清空会触发 132 短信风控，
            // Python 源码只提供说明，不自动化。
            recycle: true,
            upload: true,
            download: true,
            recycle_list: true,
            recycle_restore: true,
            recycle_delete: false,
            recycle_clear: false,
            // 云添加：创建参数已真机反推通过服务端校验（见 cloud.rs）。
            cloud_add: true,
            // 只读任务列表可安全实现（请求参数见 cloud.rs）。
            cloud_tasks: true,
            // Python 源码里上传记录是 NotImplemented 占位。
            upload_records: false,
            share_info: true,
            share_save: true,
            categories: true,
        }
    }

    async fn account(&self) -> Result<AccountInfo> {
        auth::account(self).await
    }

    async fn auth_caps(&self) -> Result<AuthCaps> {
        Ok(AuthCaps {
            qr: true,
            cookie: true,
            ..Default::default()
        })
    }

    async fn begin_qr(&self) -> Result<QrChallenge> {
        auth::begin_qr(self).await
    }

    async fn poll_qr(&self) -> Result<QrPoll> {
        auth::poll_qr(self).await
    }

    async fn cancel_qr(&self) -> Result<()> {
        auth::cancel_qr(self);
        Ok(())
    }

    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        auth::login_cookie(self, text).await
    }

    async fn logout(&self) -> Result<()> {
        auth::logout(self)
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
        files::move_or_copy(self, paths, dest_dir, false).await
    }

    async fn copy_entries(&self, paths: &[String], dest_dir: &str) -> Result<OpReport> {
        files::move_or_copy(self, paths, dest_dir, true).await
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

    async fn create_share(
        &self,
        paths: &[String],
        opts: &ShareOptions,
    ) -> Result<wp_core::model::ShareInfo> {
        share::create_share(self, paths, opts).await
    }

    async fn list_shares(&self) -> Result<Vec<wp_core::model::ShareInfo>> {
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

    async fn cloud_add(&self, url: &str, dest_dir: &str) -> Result<String> {
        cloud::add_task(self, url, dest_dir).await
    }

    async fn cloud_tasks(&self) -> Result<Vec<CloudTask>> {
        cloud::list_tasks(self).await
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        files::fetch_thumbnail(self, entry).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        category::list(self, category).await
    }

    // 刻意不覆写（保持 trait 默认的 Unsupported）：
    // * recycle_delete / recycle_clear：百度首次调用必触发 errno:132 短信验证，
    //   客户端无法绕过（`回收站接口.py` 明确不提供自动化方法）；
    // * upload_records：Python 源码为 NotImplemented 占位。

    async fn write_probe(&self) -> Result<String> {
        auth::write_probe(self).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn errno_mapping() {
        let v = json!({"errno": -6, "errmsg": "未登录"});
        assert!(map_errno(-6, &v).is_auth());
        let v = json!({"errno": 132, "errmsg": "需要验证"});
        match map_errno(132, &v) {
            Error::Server { code, .. } => assert_eq!(code, 132),
            other => panic!("132 应映射为 Server，实际 {other:?}"),
        }
        assert!(matches!(map_errno(-9, &json!({})), Error::NotFound(_)));
        assert!(matches!(map_errno(404, &json!({})), Error::NotFound(_)));
        assert!(matches!(
            map_errno(2, &json!({"errmsg": "params error"})),
            Error::Server { code: 2, .. }
        ));
    }

    #[test]
    fn err_text_prefers_errmsg() {
        let v = json!({"errmsg": "a", "show_msg": "b"});
        assert_eq!(err_text(&v, "x"), "a");
        let v = json!({"show_msg": "b"});
        assert_eq!(err_text(&v, "x"), "b");
        assert_eq!(err_text(&json!({}), "x"), "x");
    }

    #[test]
    fn now_ms_is_millis() {
        let ms = now_ms();
        assert!(ms > 1_700_000_000_000, "应至少是 2023 年之后的毫秒时间戳");
    }
}
