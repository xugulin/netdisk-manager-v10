//! UC 网盘适配器（drive.uc.cn；Cookie 认证 + 阿里 clouddrive API + OSS 分片直传）。
//!
//! 协议逆向来源：UC 网页主应用 bundle（`g.alicdn.com/.../cloud-drive-web/2.20.3/index.js`
//! 与 `share-modal.js` / `vendors~ali-oss-uc.js`）+ 内置浏览器登录抓包 + LinkSwift/公开
//! 协议事实交叉验证。UC 与夸克同属阿里 clouddrive 体系，但接口主机、Cookie 集合、
//! 分享详情接口（`share/sharepage/v2/detail`，POST）与 OSS 上传域名不同。
//!
//! 对外唯一入口：[`create`]。
//!
//! 实现要点：
//! * 身份完全由 Cookie 承载：必需 `__puus`（会话），建议同时带 `__kps/__kp/__uid`；
//!   网页登录由 CAS（api.open.uc.cn，手机号/密码/微信扫码）完成，没有公开扫码 API；
//! * 业务 API 主机是 `https://pc-api.uc.cn/1/clouddrive`（**不是** `drive.uc.cn`，
//!   后者对业务路径返回登录页 SPA HTML）；参数固定带 `pr=UCBrowser&fr=pc`；
//! * 登录态失效：HTTP 401 + `code=31001`，或返回登录页 HTML —— 都映射成 Auth 错误；
//! * `__puus` 会滚动刷新，捕获后写回 `凭证.json`（0600 原子写）；
//! * 路径没有官方接口，逐级列目录解析成 fid，带 10 秒 TTL 缓存；
//! * 删除用 `file/delete {action_type:2(ASYNC), filelist, exclude_fids}`；
//! * 上传 4 MiB 分片：`file/upload/pre` → `file/update/hash` → 每片 `file/upload/auth`
//!   → OSS PUT（`upload_url` 来自预上传响应）→ `file/upload/finish`；
//!   第 2 片起携带 `X-Oss-Hash-Ctx`；合并 200/203 都算成功；
//! * 下载：`POST file/download`（客户端 UA）→ 签名 OSS 直链；直链请求必须带
//!   Cookie + `Referer: https://drive.uc.cn/`（否则 CDN 回调拒绝/限速）；
//! * 分享：`share/sharepage/token` → `share/sharepage/v2/detail`（POST）→
//!   `share/sharepage/save`（fid_list + fid_token_list）；
//! * 回收站：`file/recycle/list|recover|remove`；清空走 `remove select_mode=1`。

mod auth;
mod download;
mod files;
mod play;
mod recycle;
mod session;
mod share;
mod thumbnail;
mod upload;

use async_trait::async_trait;
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use wp_core::error::ErrorKind;
use wp_core::model::{
    AccountInfo, AuthCaps, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn,
    RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, QrChallenge, QrPoll, ShareOptions};

use crate::session::Api;

// ───────────────────────── 协议常量 ─────────────────────────

/// UC 网盘业务 API 主机：网页在 `drive.uc.cn`，业务接口在 `pc-api.uc.cn`
/// （两者不是同一台；对 `drive.uc.cn/1/clouddrive/...` 请求会命中 SPA fallback
/// 返回登录页 HTML，而不是 JSON）。
pub(crate) const API_BASE: &str = "https://pc-api.uc.cn/1/clouddrive";
/// 账号信息接口（biz 主机，非业务 API 主机）。
pub(crate) const ACCOUNT_INFO_URL: &str = "https://drive.uc.cn/account/info";

/// 普通网页/接口请求 UA（drive.uc.cn 的 Chrome UA）。
pub(crate) const UA_WEB: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
/// UC 网盘桌面客户端 UA（LinkSwift 实测）：`file/download` 用网页 UA 时
/// 大文件可能被 23018 限制，客户端 UA 可拿到正常的签名 OSS 直链。
pub(crate) const UA_CLIENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
(KHTML, like Gecko) uc-cloud-drive/1.8.8 Chrome/100.0.4896.160 Electron/18.3.5.16-b62cf9c50d \
Safari/537.36 Channel/ucpan_other_ch";
/// 浏览器登录页 UA。
pub(crate) const UA_LOGIN: &str = UA_WEB;
/// OSS 直传的 `x-oss-user-agent`（与 auth_meta 中的签名串保持一致）。
pub(crate) const OSS_UA: &str =
    "aliyun-sdk-js/1.0.0 Chrome Mobile 139.0.0.0 on Google Nexus 5 (Android 6.0)";
/// 兜底分片桶（预上传响应未给 bucket 时使用）。
pub(crate) const OSS_DEFAULT_BUCKET: &str = "ul-zb";

/// 路径缓存 TTL（原 Python 版无 TTL，这里按产品要求 10 秒）。
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(10);

// ───────────────────────── 驱动结构 ─────────────────────────

pub(crate) struct UcDrive {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) api: Api,
    pub(crate) oss_http: reqwest::Client,
    pub(crate) download_http: reqwest::Client,
    pub(crate) thumb_http: reqwest::Client,
    pub(crate) cache: Mutex<files::PathCache>,
    pub(crate) dir_lock: tokio::sync::Mutex<()>,
}

/// 创建 UC 网盘适配器。凭证从 `init.data_dir/凭证.json` 加载，缺失时按未登录处理。
pub fn create(init: DriveInit) -> Result<Arc<dyn Drive>> {
    std::fs::create_dir_all(&init.data_dir).map_err(Error::Io)?;
    let api = Api::new(init.data_dir.clone())?;
    if init.verbose {
        wp_core::log_debug!(
            "UC",
            "创建适配器 id={} data_dir={}",
            init.id,
            init.data_dir.display()
        );
    }
    let oss_http = build_oss_client()?;
    let download_http = build_download_client()?;
    let thumb_http = build_thumbnail_client()?;
    let id = if init.id.trim().is_empty() {
        "uc".into()
    } else {
        init.id
    };
    let name = if init.name.trim().is_empty() {
        "UC网盘".into()
    } else {
        init.name
    };
    let drive = UcDrive {
        id,
        name,
        api,
        oss_http,
        download_http,
        thumb_http,
        cache: Mutex::new(files::PathCache::new(CACHE_TTL)),
        dir_lock: tokio::sync::Mutex::new(()),
    };
    Ok(Arc::new(drive))
}

// ───────────────────────── 客户端 ─────────────────────────

fn base_builder(timeout_secs: u64) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(timeout_secs))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .http1_only()
}

pub(crate) fn build_api_client() -> Result<reqwest::Client> {
    base_builder(3600).build().map_err(wp_net::client::net_err)
}

pub(crate) fn build_login_client() -> Result<reqwest::Client> {
    base_builder(30).build().map_err(wp_net::client::net_err)
}

pub(crate) fn build_oss_client() -> Result<reqwest::Client> {
    base_builder(300).build().map_err(wp_net::client::net_err)
}

fn build_thumbnail_client() -> Result<reqwest::Client> {
    // 缩略图是短请求：整体 20 秒超时，绝不能拖住界面。
    // 重定向由 `thumbnail::fetch_thumbnail_impl` 手动跟随（UC 的 302 目标 CDN
    // 对 reqwest 自动跟随会返回 403，手动跟随则 200，见该函数注释）。
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(thumbnail::THUMBNAIL_TIMEOUT_SECS))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .http1_only()
        .build()
        .map_err(wp_net::client::net_err)
}

pub(crate) fn build_download_client() -> Result<reqwest::Client> {
    // 不用 wp-net 的默认 builder：它会启用 cookie jar，而UC下载需要手动
    // 注入完整 Cookie 头（含 __puus），避免 jar 与手写头重复发送。
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(3600))
        .redirect(reqwest::redirect::Policy::limited(10))
        .no_proxy()
        .http1_only()
        .build()
        .map_err(wp_net::client::net_err)
}

// ───────────────────────── 通用小工具 ─────────────────────────

pub(crate) fn now_ts() -> i64 {
    wp_core::util::now_ts()
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn as_i64(v: Option<&Value>) -> Option<i64> {
    let v = v?;
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_u64().map(|x| x as i64))
            .or_else(|| n.as_f64().map(|x| x as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

pub(crate) fn as_u64(v: Option<&Value>) -> Option<u64> {
    let n = as_i64(v)?;
    if n < 0 {
        None
    } else {
        Some(n as u64)
    }
}

pub(crate) fn as_str(v: Option<&Value>) -> Option<String> {
    let v = v?;
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub(crate) fn as_bool(v: Option<&Value>) -> Option<bool> {
    let v = v?;
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|x| x != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// 毫秒时间戳 → Unix 秒（兼容已经是秒的字段）。
pub(crate) fn parse_timestamp_secs(v: Option<&Value>) -> Option<i64> {
    let n = as_i64(v)?;
    if n <= 0 {
        return None;
    }
    if n > 100_000_000_000 {
        Some(n / 1000)
    } else {
        Some(n)
    }
}

pub(crate) fn compact_json(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".into())
}

fn text_snippet(text: &str) -> String {
    let mut s: String = text.chars().take(240).collect();
    if text.chars().count() > 240 {
        s.push('…');
    }
    s.replace('\n', " ")
}

fn is_auth_message(lower: &str) -> bool {
    [
        "登录已过期",
        "重新登录",
        "cookie 无效",
        "cookie无效",
        "未登录",
        "登录失效",
        "auth miss",
        "auth not found",
        "require login",
        "unauthorized",
        "token expired",
        "invalid token",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

fn is_not_found_message(lower: &str) -> bool {
    [
        "not found",
        "不存在",
        "已失效",
        "share expired",
        "file not found",
        "路径不存在",
        "已被删除",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

/// 统一 URL 构造：拼接 base/path，再追加 query。
pub(crate) fn build_url(base: &str, path: &str, params: &[(String, String)]) -> Result<String> {
    let mut full = format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    if path.trim_matches('/').is_empty() {
        full = base.trim_end_matches('/').to_string();
    }
    let mut url =
        url::Url::parse(&full).map_err(|e| Error::other(format!("URL 解析失败（{full}）：{e}")))?;
    if !params.is_empty() {
        let mut q = url.query_pairs_mut();
        for (k, v) in params {
            q.append_pair(k, v);
        }
    }
    Ok(url.into())
}

/// UC业务状态判定：成功 ⇔ `status == 200`（或 "ok"/"success"）且 `code ∈ (0, None)`。
///
/// 注意参考实现只判 `status == "error"`，导致 `{"status":400}` 被当成功；
/// 这里显式要求 200。
pub(crate) fn check_business(v: &Value) -> Result<()> {
    let Some(obj) = v.as_object() else {
        return Ok(());
    };
    if let Some(raw) = obj.get("status").filter(|v| !v.is_null()) {
        let code = match raw {
            Value::String(s)
                if s.eq_ignore_ascii_case("ok") || s.eq_ignore_ascii_case("success") =>
            {
                200
            }
            _ => as_i64(Some(raw)).unwrap_or(-1),
        };
        if code != 200 {
            let msg = as_str(obj.get("message"))
                .or_else(|| as_str(obj.get("msg")))
                .unwrap_or_else(|| "接口返回异常".into());
            return Err(classify_business_error(code, &msg));
        }
    }
    if let Some(raw) = obj.get("code") {
        let code = as_i64(Some(raw)).unwrap_or(0);
        if code != 0 {
            let msg = as_str(obj.get("message"))
                .or_else(|| as_str(obj.get("msg")))
                .unwrap_or_else(|| "接口业务码异常".into());
            return Err(classify_business_error(code, &msg));
        }
    }
    Ok(())
}

fn classify_business_error(code: i64, msg: &str) -> Error {
    let lower = msg.to_lowercase();
    if is_auth_message(&lower) {
        return Error::auth(msg.to_string());
    }
    if is_not_found_message(&lower) {
        return Error::not_found(msg.to_string());
    }
    let text = if msg.is_empty() {
        format!("接口返回异常（code={code}）")
    } else {
        msg.to_string()
    };
    Error::server(code, text)
}

/// HTTP ≥400 的错误分类。UC常用 HTTP 404/400 + JSON body 表达业务错误，
/// 因此先看 body 的 code/message，再看 HTTP 状态。
pub(crate) fn classify_http_error(status: u16, body: Option<&Value>, text: &str) -> Error {
    let obj = body.and_then(Value::as_object);
    let mut msg = obj
        .and_then(|o| o.get("message"))
        .and_then(|v| as_str(Some(v)))
        .or_else(|| obj.and_then(|o| o.get("msg")).and_then(|v| as_str(Some(v))))
        .unwrap_or_default();
    if msg.is_empty() {
        msg = text_snippet(text);
    }
    let code = obj
        .and_then(|o| o.get("code").or_else(|| o.get("status")))
        .and_then(|v| as_i64(Some(v)));
    let lower = msg.to_lowercase();

    if status == 401 || status == 403 {
        return Error::auth(if msg.is_empty() {
            format!("登录已过期或 Cookie 无效（HTTP {status}）")
        } else {
            format!("登录已过期或 Cookie 无效（HTTP {status}）：{msg}")
        });
    }
    if is_auth_message(&lower) {
        return Error::auth(msg);
    }
    if is_not_found_message(&lower) || (status == 404 && code.is_none()) {
        return Error::not_found(if msg.is_empty() {
            format!("HTTP {status}：资源不存在")
        } else {
            msg
        });
    }
    if status == 429 || (500..=599).contains(&status) {
        return Error::server(status as i64, msg);
    }
    if let Some(code) = code {
        return Error::server(code, msg);
    }
    Error::server(status as i64, msg)
}

/// 把响应 `data` 安全取出（缺失返回 Null）。
pub(crate) fn data_of(v: &Value) -> Value {
    v.get("data").cloned().unwrap_or(Value::Null)
}

pub(crate) fn is_retryable_not_found(e: &Error) -> bool {
    e.kind() == ErrorKind::NotFound
}

// ───────────────────────── Drive 实现 ─────────────────────────

#[async_trait]
impl Drive for UcDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Uc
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
                // UC 网页端扫码/短信登录由 CAS（api.open.uc.cn）完成，没有公开的
                // 扫码状态接口；登录走内置浏览器采集 Cookie 或手工粘贴 Cookie。
                qr: false,
                cookie: true,
                sms: false,
                password: false,
                token: false,
                // 用户在网页里用手机号/密码/微信扫码登录，内置浏览器采集 Cookie。
                browser: true,
            },
            mkdir: true,
            rename: true,
            // 移动走 `file/move`；复制使用同系的 `file/copy`（网页端未暴露该入口，
            // 若服务端不支持会返回明确错误）。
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
            // UC 网页端没有可用的上传记录接口；离线下载接口带签名加密体
            // （X-U-Content-Encoding: wg），本项目不伪造，保持 Unsupported。
            cloud_add: false,
            cloud_tasks: false,
            upload_records: false,
            share_info: true,
            share_save: true,
            // `GET file/category?cat=video|document|audio|image|bt` 已实现。
            categories: true,
        }
    }

    async fn account(&self) -> Result<AccountInfo> {
        self.fetch_account().await
    }

    async fn begin_qr(&self) -> Result<QrChallenge> {
        Err(Error::unsupported(
            "UC 网盘网页端未提供公开的扫码登录接口，请使用内置浏览器登录或粘贴 Cookie",
        ))
    }

    async fn poll_qr(&self) -> Result<QrPoll> {
        Err(Error::unsupported(
            "UC 网盘网页端未提供公开的扫码登录接口，请使用内置浏览器登录或粘贴 Cookie",
        ))
    }

    async fn cancel_qr(&self) -> Result<()> {
        Ok(())
    }

    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        self.login_with_cookie(text).await
    }

    async fn logout(&self) -> Result<()> {
        self.logout_account().await
    }

    async fn list(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        self.list_entries(path).await
    }

    async fn stat(&self, path: &str) -> Result<RemoteEntry> {
        self.stat_entry(path).await
    }

    async fn ensure_dir(&self, path: &str) -> Result<RemoteEntry> {
        self.ensure_dir_entry(path).await
    }

    async fn delete(&self, paths: &[String]) -> Result<OpReport> {
        self.delete_paths(paths).await
    }

    async fn rename(&self, path: &str, new_name: &str) -> Result<RemoteEntry> {
        self.rename_path(path, new_name).await
    }

    async fn move_entries(&self, paths: &[String], dest_dir: &str) -> Result<OpReport> {
        self.move_paths(paths, dest_dir).await
    }

    async fn copy_entries(&self, paths: &[String], dest_dir: &str) -> Result<OpReport> {
        self.copy_paths(paths, dest_dir).await
    }

    async fn search(&self, keyword: &str, dir: &str) -> Result<Vec<RemoteEntry>> {
        self.search_entries(keyword, dir).await
    }

    async fn category_list(&self, category: &str) -> Result<Vec<RemoteEntry>> {
        self.category_entries(category).await
    }

    async fn direct_link(&self, path: &str) -> Result<DirectLink> {
        self.direct_link_for(path).await
    }

    async fn download(
        &self,
        remote: &str,
        local: &Path,
        opts: &DownloadOptions,
        progress: ProgressFn,
    ) -> Result<u64> {
        self.download_to_file(remote, local, opts, progress).await
    }

    async fn fetch_thumbnail(&self, entry: &RemoteEntry) -> Result<Vec<u8>> {
        self.fetch_thumbnail_impl(entry).await
    }

    async fn upload(
        &self,
        local: &Path,
        remote_dir: &str,
        opts: &UploadOptions,
        progress: ProgressFn,
    ) -> Result<RemoteEntry> {
        self.upload_file(local, remote_dir, opts, progress).await
    }

    /// 写权限探测：在根目录临时建一个隐藏目录 → 删除 → 从回收站彻底删除自己这条记录。
    /// 只按名字/ID 清理探针，绝不触碰用户其它回收站条目。
    async fn write_probe(&self) -> Result<String> {
        let name = format!(".wp_probe_{}", wp_core::util::random_hex(8));
        let path = format!("/{name}");
        let probe = self.ensure_dir_entry(&path).await?;
        let mut cleaned = false;
        for attempt in 0..8 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            // 直接用刚创建返回的 fid 删除：新建条目在列表里有可见性延迟，
            // 走路径解析可能因缓存「列表还没它」而删不掉。
            if !probe.id.is_empty() {
                let _ = self.delete_fids(std::slice::from_ref(&probe.id)).await;
            } else {
                let _ = self.delete_paths(std::slice::from_ref(&path)).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            if let Ok(items) = self.recycle_list_impl().await {
                let ids: Vec<String> = items
                    .iter()
                    .filter(|r| r.name == name || (!probe.id.is_empty() && r.id == probe.id))
                    .map(|r| r.id.clone())
                    .collect();
                if !ids.is_empty() {
                    let _ = self.recycle_delete_impl(&ids).await;
                    cleaned = true;
                    break;
                }
            }
        }
        if !cleaned {
            return Err(Error::other(
                "UC 网盘写权限探测失败：临时目录已创建但删除/清理未成功，请检查写权限后重试",
            ));
        }
        Ok("UC 网盘写入正常".to_string())
    }

    async fn create_share(&self, paths: &[String], opts: &ShareOptions) -> Result<ShareInfo> {
        self.create_share_impl(paths, opts).await
    }

    async fn list_shares(&self) -> Result<Vec<ShareInfo>> {
        self.list_shares_impl().await
    }

    async fn cancel_shares(&self, ids: &[String]) -> Result<OpReport> {
        self.cancel_shares_impl(ids).await
    }

    // ───────────── 回收站 ─────────────

    async fn recycle_list(&self) -> Result<Vec<RecycleEntry>> {
        self.recycle_list_impl().await
    }

    async fn recycle_restore(&self, ids: &[String]) -> Result<OpReport> {
        self.recycle_restore_impl(ids).await
    }

    async fn recycle_delete(&self, ids: &[String]) -> Result<OpReport> {
        self.recycle_delete_impl(ids).await
    }

    async fn recycle_clear(&self) -> Result<OpReport> {
        self.recycle_clear_impl().await
    }

    // ───────────── 分享增强 ─────────────

    async fn share_info(&self, url: &str, password: &str) -> Result<ShareDetail> {
        self.share_info_impl(url, password).await
    }

    async fn save_shared(&self, url: &str, password: &str, dest_dir: &str) -> Result<OpReport> {
        self.save_shared_impl(url, password, dest_dir).await
    }
}

// 供业务模块拼 query 用，减少重复的 `to_string()`。
pub(crate) fn pair(k: &str, v: impl Into<String>) -> (String, String) {
    (k.to_string(), v.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(url: &str) -> Vec<(String, String)> {
        url::Url::parse(url)
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    #[test]
    fn url_build_with_fixed_query_and_chinese() {
        let params = vec![
            pair("pr", "UCBrowser"),
            pair("fr", "pc"),
            pair("uc_param_str", ""),
            pair("__dt", "1000"),
            pair("__t", "1700000000123"),
            pair("pdir_fid", "0"),
            pair("q", "中文 1"),
        ];
        let url = build_url(API_BASE, "file/sort", &params).unwrap();
        assert!(url.starts_with("https://pc-api.uc.cn/1/clouddrive/file/sort?"));
        assert!(url.contains("q=%E4%B8%AD%E6%96%87+1") || url.contains("q=%E4%B8%AD%E6%96%87%201"));
        let pairs = q(&url);
        assert!(pairs.contains(&("pr".into(), "UCBrowser".into())));
        assert!(pairs.contains(&("fr".into(), "pc".into())));
        assert!(pairs.contains(&("__dt".into(), "1000".into())));
        assert!(pairs.contains(&("__t".into(), "1700000000123".into())));
        assert!(pairs.contains(&("q".into(), "中文 1".into())));

        // 两边斜杠都不会拼出 clouddrivefile。
        let url2 = build_url("https://pc-api.uc.cn/1/clouddrive/", "/share", &[]).unwrap();
        assert_eq!(url2, "https://pc-api.uc.cn/1/clouddrive/share");
    }

    #[test]
    fn business_status_rules() {
        assert!(check_business(&serde_json::json!({"status":200,"code":0})).is_ok());
        assert!(check_business(&serde_json::json!({"data":{}})).is_ok());
        assert!(check_business(&serde_json::json!({"status":"ok","code":0})).is_ok());

        let e = check_business(&serde_json::json!({"status":400,"message":"bad"})).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Server);
        assert!(matches!(e, Error::Server { code: 400, .. }));

        let e = check_business(&serde_json::json!({"status":200,"code":41017,"message":"禁止"}))
            .unwrap_err();
        assert!(matches!(e, Error::Server { code: 41017, .. }));

        let e =
            check_business(&serde_json::json!({"code":123,"message":"登录已过期"})).unwrap_err();
        assert!(e.is_auth());
    }

    #[test]
    fn http_error_classification() {
        let auth = classify_http_error(403, None, "forbidden");
        assert!(auth.is_auth());

        let not_found =
            classify_http_error(404, Some(&serde_json::json!({"message":"路径不存在"})), "");
        assert_eq!(not_found.kind(), ErrorKind::NotFound);

        let own_share = classify_http_error(
            404,
            Some(&serde_json::json!({"code":41017,"message":"用户禁止转存自己的分享"})),
            "",
        );
        assert!(matches!(own_share, Error::Server { code: 41017, .. }));

        let busy = classify_http_error(429, None, "too many requests");
        assert!(busy.retryable());

        let missing = classify_http_error(404, None, "");
        assert_eq!(missing.kind(), ErrorKind::NotFound);
    }

    #[test]
    fn timestamp_and_value_helpers() {
        let ms = serde_json::json!(1789322627000i64);
        assert_eq!(parse_timestamp_secs(Some(&ms)), Some(1789322627));
        let secs = serde_json::json!("1789322627");
        assert_eq!(parse_timestamp_secs(Some(&secs)), Some(1789322627));
        assert_eq!(parse_timestamp_secs(Some(&serde_json::json!(0))), None);
        assert_eq!(as_i64(Some(&serde_json::json!("12"))), Some(12));
        assert_eq!(as_u64(Some(&serde_json::json!(-1))), None);
        assert_eq!(as_bool(Some(&serde_json::json!("true"))), Some(true));
        assert_eq!(as_str(Some(&serde_json::json!(5))).as_deref(), Some("5"));
    }

    #[test]
    fn snippet_is_capped() {
        let s = "错".repeat(500);
        let e = classify_http_error(500, None, &s);
        let text = e.to_string();
        assert!(text.chars().count() <= 320);
    }

    #[tokio::test]
    async fn fetch_thumbnail_without_url_is_readable_error() {
        let init = DriveInit {
            id: "q-thumb".into(),
            name: "q-thumb".into(),
            data_dir: std::env::temp_dir()
                .join(format!("wp-uc-thumb-test-{}", std::process::id())),
            threads: 0,
            verbose: false,
        };
        let d = create(init).unwrap();
        let entry = RemoteEntry::file("a.jpg", "/a.jpg", 1);
        let err = d.fetch_thumbnail(&entry).await.unwrap_err();
        assert_eq!(err.to_string(), "该文件无缩略图");
        assert_eq!(err.kind(), ErrorKind::Other);
    }

    #[test]
    fn caps_advertises_real_features() {
        let init = DriveInit {
            id: "q".into(),
            name: "q".into(),
            data_dir: std::env::temp_dir().join("wp-uc-caps-test"),
            threads: 0,
            verbose: false,
        };
        let d = create(init).unwrap();
        let c = d.caps();
        // UC 无公开扫码接口：只宣告 Cookie + 内置浏览器登录。
        assert!(!c.auth.qr && c.auth.cookie && c.auth.browser);
        assert!(c.upload && c.download && c.share && c.direct_link && c.search);
        assert!(c.move_copy, "移动与复制均已实现，应宣告 move_copy");
        assert!(c.recycle);
        assert!(c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(c.share_info && c.share_save);
        assert!(!c.upload_records);
        assert!(!c.cloud_add && !c.cloud_tasks);
        assert!(c.categories, "file/category 分类接口已实现");
        assert!(d.id() == "q");
        assert_eq!(d.kind(), DriveKind::Uc);
        assert_eq!(d.name(), "q");
    }
}
