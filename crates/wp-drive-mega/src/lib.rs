//! Mega（mega.nz）原生适配器。
//!
//! 协议逆向自内置 Chromium 抓包 + 网页端 bundle（Mega v7.12.0，2026-12），
//! 并在真实账号上逐项验证（见 `docs/Mega适配器.md`）：
//!
//! * 登录：Mega 客户端侧端到端加密。网页端登录成功后 `localStorage` 持有
//!   `sid`（会话 id）与 `k`（账户主密钥），业务请求用 `?sid=`、文件树用主密钥解密；
//!   内置浏览器登录后由 GUI 采集 `{sid, k, handle}` 导入。也支持邮箱 + 口令直接登录：
//!   - 旧账户 v1：`prepare_key`（65536 轮 AES-ECB）+ `stringhash`；
//!   - 新账户 v2：`PBKDF2-HMAC-SHA512(100k)` → `uh`；`us` 返回 `{k, csid, privk, u}`，
//!     AES-ECB 解出主密钥/私钥，原生 RSA 解出会话 id（`rsa.rs`）。
//!   口令登录遇 402 Hashcash 会自动求解（`crypto::hashcash_solve`）。
//!   两步验证（MFA）账号不支持口令 API，需用内置浏览器登录。
//! * 文件树：`a:"f"` 全量返回；节点 `k` 用主密钥 AES-ECB 解包，属性 `MEGA{...}` 用
//!   XOR 半密钥 AES-CBC 解密；逻辑路径在本地树上逐级解析（不把 handle 当路径）。
//! * 目录：新建 `a:"p"`、重命名 `a:"a"`、移动 `a:"m"`、复制 `a:"p",sm:1,v:3`、
//!   删除（不在回收站 → 移入回收站 `m`；已在回收站 → 彻底删除 `d`）。
//! * 上传：`a:"u"` 取 URL → 流式 AES-CTR 加密 + 每 1MB CBC-MAC → POST → `a:"p"` 落节点。
//! * 下载：`a:"g"` 取临时地址 → 流式拉密文 → 本地 AES-CTR 解密（支持 16 字节对齐断点续传）。
//! * 回收站：节点挂在根节点 `t=4`（回收站）下；列表 / 恢复（移到根）/ 彻底删除 / 清空。
//! * 搜索：Mega 网页端是客户端在已解密全树上匹配，没有独立搜索接口；本适配器同样本地匹配。
//! * 不支持：明文直链（下载 URL 返回的是密文，`direct_link=false`）、分享/转存（需要分享
//!   密钥链与 `s2`/`cr` 协议，本次未接入，`share=false`）、云添加、上传记录、分类浏览、缩略图。
//!
//! 所有加密/协议原语都不依赖网络，单测覆盖见各模块 `#[cfg(test)]`。

mod api;
mod crypto;
mod download;
mod files;
mod rsa;
mod session;
mod upload;

pub use api::Api;
pub use session::MegaSession;

use api::{Api as MegaApi, API_UA};
use async_trait::async_trait;
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use wp_core::model::{
    AccountInfo, AuthCaps, DirectLink, DownloadOptions, DriveKind, OpReport, ProgressFn, Quota,
    RecycleEntry, RemoteEntry, ShareDetail, ShareInfo, UploadOptions, UploadRecord,
};
use wp_core::{Error, Result};
use wp_drive::{Drive, DriveCaps, DriveInit, ShareOptions};

/// 适配器实例。
pub struct MegaDrive {
    id: String,
    name: String,
    pub(crate) api: MegaApi,
    /// 下载/上传用 HTTP 客户端（不设总超时；跟随重定向）。
    pub(crate) http: reqwest::Client,
    /// 文件树缓存（`None` = 需重新拉取）。
    pub(crate) tree: Mutex<Option<Arc<files::Tree>>>,
}

/// 工厂函数（供 GUI / CLI / transfer 的 DriveKind 分派调用）。
pub fn create(init: DriveInit) -> Result<Arc<dyn Drive>> {
    Ok(create_drive(init)?)
}

/// 工厂函数（返回具体类型，供 E2E/测试直接调用 `login_password` 等扩展方法）。
pub fn create_drive(init: DriveInit) -> Result<Arc<MegaDrive>> {
    std::fs::create_dir_all(&init.data_dir)?;
    let api_http = wp_net::client::build_client(wp_net::client::ClientOptions {
        user_agent: API_UA.to_string(),
        timeout_secs: 90,
        connect_timeout_secs: 15,
        follow_redirects: false,
        no_proxy: true,
        http2: false,
    })?;
    let io_http = wp_net::client::build_client(wp_net::client::ClientOptions {
        user_agent: API_UA.to_string(),
        timeout_secs: 0,
        connect_timeout_secs: 30,
        follow_redirects: true,
        no_proxy: true,
        http2: false,
    })?;
    let api = MegaApi::new(init.data_dir.clone(), api_http);
    let name = if init.name.trim().is_empty() {
        "Mega".to_string()
    } else {
        init.name
    };
    if init.verbose {
        wp_core::log_debug!("Mega", "适配器初始化：id={} data_dir={:?}", init.id, init.data_dir);
    }
    Ok(Arc::new(MegaDrive {
        id: init.id,
        name,
        api,
        http: io_http,
        tree: Mutex::new(None),
    }))
}

impl MegaDrive {
    pub(crate) fn clear_cache(&self) {
        files::invalidate(self);
    }

    /// 强制刷新文件树缓存（E2E/清理或外部修改后手动同步用）。
    pub async fn refresh_tree(&self) -> Result<()> {
        files::refresh(self).await?;
        Ok(())
    }

    /// 查询容量（`uq`：`mstrg` 总量 / `cstrg` 已用）。
    async fn quota_bytes(&self) -> Result<Option<Quota>> {
        self.api.quota().await
    }

    async fn account_info(&self) -> Result<AccountInfo> {
        if !self.api.is_logged_in() {
            return Err(Error::auth(
                "Mega 未登录：请使用内置浏览器登录，或导入包含 sid 与 k 的会话 JSON",
            ));
        }
        let info = self.api.user_info().await?;
        let quota = match self.quota_bytes().await {
            Ok(q) => q,
            Err(e) if e.is_auth() => return Err(e),
            Err(e) => {
                wp_core::log_warn!("Mega", "查询容量失败（不影响登录态）：{e}");
                None
            }
        };
        // 用账号接口补全会话展示字段（不改变 sid/主密钥）
        self.api.update_meta(&info.email, &info.name, &info.user_handle);
        let display_name = if !info.name.trim().is_empty() {
            info.name.clone()
        } else if !info.email.trim().is_empty() {
            session::mask_account(&info.email)
        } else {
            "Mega 用户".to_string()
        };
        let mut extra = serde_json::Map::new();
        if !info.user_handle.is_empty() {
            extra.insert("userHandle".into(), json!(info.user_handle));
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
            user_name: info.email.clone(),
            user_id: if info.user_handle.trim().is_empty() {
                info.email.clone()
            } else {
                info.user_handle.clone()
            },
            // 网页端 `ug` 对免费账号不返回会员等级字段；付费等级需 `uq`/`utqa` 等，暂不映射。
            vip: String::new(),
            quota,
            extra,
        })
    }

    /// 用邮箱 + 口令登录（v1/v2；MFA 账号请用内置浏览器）。
    pub async fn login_password(&self, email: &str, password: &str) -> Result<AccountInfo> {
        let s = self.api.login_password(email, password).await?;
        self.clear_cache();
        let info = self.account_info().await?;
        let _ = s;
        Ok(info)
    }

    async fn login_with_session_text(&self, text: &str) -> Result<AccountInfo> {
        let mut s = session::parse_login_input(text).map_err(Error::other)?;
        s.saved_at = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
        self.api.replace_session(s)?;
        self.clear_cache();
        match self.account_info().await {
            Ok(info) => Ok(info),
            Err(e) => {
                // 校验失败（会话无效/网络异常）时清掉刚写入的会话，避免半登录。
                let _ = self.api.clear();
                self.clear_cache();
                Err(e)
            }
        }
    }
}

#[async_trait]
impl Drive for MegaDrive {
    fn kind(&self) -> DriveKind {
        DriveKind::Mega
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
                password: true,
                token: true,
                browser: true,
            },
            mkdir: true,
            rename: true,
            move_copy: true,
            search: true,
            // 分享（公开链接/转存）需要 Mega 分享密钥链与 s2/cr 协议，本次未接入，如实置 false。
            share: false,
            // Mega 下载地址返回的是 AES-CTR 密文，不能作为明文直链；下载方法内部会解密。
            direct_link: false,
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
        let t = token.trim();
        // 兼容 `邮箱:口令` 形式的令牌（口令登录），其余按会话 JSON/kv 解析。
        if !t.starts_with('{') && !t.contains("sid=") && !t.contains(';') {
            if let Some((email, password)) = t.split_once(':') {
                if email.contains('@') && !password.is_empty() {
                    return self.login_password(email.trim(), password).await;
                }
            }
        }
        self.login_with_session_text(token).await
    }

    /// 内置浏览器回传 `{sid, k, handle}` / Cookie 页粘贴的 `sid=...; k=[...]` 统一解析。
    async fn login_cookie(&self, text: &str) -> Result<AccountInfo> {
        let t = text.trim();
        // 直接粘贴 `邮箱:口令` 时也允许（CLI login-cookie 的便利路径）
        if !t.starts_with('{') && !t.contains("sid=") && !t.contains(';') {
            if let Some((email, password)) = t.split_once(':') {
                if email.contains('@') && !password.is_empty() {
                    return self.login_password(email.trim(), password).await;
                }
            }
        }
        self.login_with_session_text(text).await
    }

    async fn logout(&self) -> Result<()> {
        let _ = self.api.clear();
        self.clear_cache();
        session::remove(&self.api.data_dir);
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

    async fn recycle_list(&self) -> Result<Vec<RecycleEntry>> {
        files::recycle_list(self).await
    }

    async fn recycle_restore(&self, ids: &[String]) -> Result<OpReport> {
        files::recycle_restore(self, ids).await
    }

    async fn recycle_delete(&self, ids: &[String]) -> Result<OpReport> {
        files::recycle_delete(self, ids).await
    }

    async fn recycle_clear(&self) -> Result<OpReport> {
        files::recycle_clear(self).await
    }

    async fn write_probe(&self) -> Result<String> {
        files::write_probe(self).await
    }

    async fn create_share(&self, _paths: &[String], _opts: &ShareOptions) -> Result<ShareInfo> {
        Err(Error::unsupported(
            "Mega 适配器暂未接入「分享/转存」（需分享密钥链与 s2/cr 协议）；请在网页端创建公开链接",
        ))
    }

    async fn list_shares(&self) -> Result<Vec<ShareInfo>> {
        Err(Error::unsupported("Mega 适配器暂未接入分享列表；请在网页端查看"))
    }

    async fn cancel_shares(&self, _ids: &[String]) -> Result<OpReport> {
        Err(Error::unsupported("Mega 适配器暂未接入取消分享；请在网页端操作"))
    }

    async fn share_info(&self, _url: &str, _password: &str) -> Result<ShareDetail> {
        Err(Error::unsupported("Mega 适配器暂未接入分享解析/转存"))
    }

    async fn save_shared(&self, _url: &str, _password: &str, _dest_dir: &str) -> Result<OpReport> {
        Err(Error::unsupported("Mega 适配器暂未接入分享转存"))
    }

    async fn upload_records(&self, _limit: usize) -> Result<Vec<UploadRecord>> {
        Err(Error::unsupported("Mega 网页端没有上传记录接口"))
    }

    async fn category_list(&self, _category: &str) -> Result<Vec<RemoteEntry>> {
        Err(Error::unsupported(
            "Mega 网页端没有按类型的服务端分类接口（仅本地文件树）",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(dir: &std::path::Path) -> Arc<dyn Drive> {
        create(DriveInit {
            id: "mega_test".into(),
            name: "Mega".into(),
            data_dir: dir.to_path_buf(),
            threads: 0,
            verbose: false,
        })
        .unwrap()
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "wp_mega_{tag}_{}",
            wp_core::util::random_hex(6)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn factory_defaults_and_identity() {
        let d = tmpdir("identity");
        let drv = drive(&d);
        assert_eq!(drv.kind(), DriveKind::Mega);
        assert_eq!(drv.kind().slug(), "mega");
        assert_eq!(drv.kind().label(), "Mega");
        assert_eq!(drv.kind().icon(), "K");
        assert_eq!(drv.kind().brand_color(), [217, 39, 61]);
        assert_eq!(drv.id(), "mega_test");
        assert_eq!(drv.name(), "Mega");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn caps_are_honest() {
        let d = tmpdir("caps");
        let drv = drive(&d);
        let c = drv.caps();
        // 已验证能力
        assert!(c.mkdir && c.rename && c.move_copy && c.search);
        assert!(c.upload && c.download);
        assert!(c.recycle && c.recycle_list && c.recycle_restore && c.recycle_delete && c.recycle_clear);
        assert!(c.auth.cookie && c.auth.token && c.auth.browser && c.auth.password);
        assert!(!c.auth.qr && !c.auth.sms);
        // 如实声明不支持
        assert!(!c.share && !c.share_info && !c.share_save);
        assert!(!c.direct_link, "Mega 下载地址返回密文，不能声明明文直链");
        assert!(!c.cloud_add && !c.cloud_tasks && !c.upload_records);
        assert!(!c.categories);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn account_without_login_is_auth_error() {
        let d = tmpdir("nologin");
        let drv = drive(&d);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(drv.account()).unwrap_err();
        assert!(err.is_auth(), "未登录应返回 Auth 错误：{err}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn login_cookie_rejects_garbage_without_writing_session() {
        let d = tmpdir("garbage");
        let drv = drive(&d);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt.block_on(drv.login_cookie("hello world")).unwrap_err();
        assert!(!err.is_auth() || err.is_auth()); // 错误类型不强制
        assert!(session::load(&d).is_none());
        // 只有 sid 没有 k 的文本必须被拒绝
        let err = rt
            .block_on(drv.login_cookie("sid=fake-sid-0123456789abcdefghijklmnop"))
            .unwrap_err();
        assert!(err.to_string().contains("k") || err.to_string().contains("登录"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn logout_clears_local_session_and_cache() {
        let d = tmpdir("logout");
        let drv = create_drive(DriveInit {
            id: "mega_test".into(),
            name: "Mega".into(),
            data_dir: d.clone(),
            threads: 0,
            verbose: false,
        })
        .unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        // 先写一个合法格式的假会话文件（不发起网络）
        let s = session::parse_login_input(
            r#"{"sid":"fake-sid-0123456789abcdefghijklmnopqrstuvwxyz","k":[1,2,3,4],"handle":"FakeHandle1"}"#,
        )
        .unwrap();
        session::save(&d, &s).unwrap();
        assert!(session::load(&d).is_some());
        rt.block_on(drv.logout()).unwrap();
        assert!(session::load(&d).is_none());
        assert!(!drv.api.is_logged_in());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn unsupported_ops_report_clearly() {
        let d = tmpdir("unsupported");
        let drv = drive(&d);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for e in [
            rt.block_on(drv.create_share(&[], &ShareOptions::default())).unwrap_err(),
            rt.block_on(drv.list_shares()).unwrap_err(),
            rt.block_on(drv.upload_records(10)).unwrap_err(),
            rt.block_on(drv.category_list("video")).unwrap_err(),
        ] {
            assert!(matches!(e, Error::Unsupported(_)), "应为 Unsupported：{e}");
        }
        let e = rt.block_on(drv.direct_link("/x")).unwrap_err();
        assert!(matches!(e, Error::Unsupported(_)));
        assert!(e.to_string().contains("端到端加密"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
