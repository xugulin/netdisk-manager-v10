//! 内置登录通道：启动**随包分发的 Chromium**（`登录内核/`）打开网盘登录页，
//! 通过 CDP（Chrome DevTools Protocol）读回会话 Cookie。
//!
//! 产品定位：登录内核只用于登录，不打开用户系统里的浏览器，不需要用户装 Chrome。
//! * 内核来源：`scripts/fetch-login-chromium.sh` 生成 `登录内核/`，打包时一并带入；
//! * 找不到内核 → 明确提示重装完整包，并引导改用「Cookie」导入；
//! * 浏览器独立临时配置目录，关闭后清理，凭证只经适配器落盘。
//!
//! 背景：百度/夸克的「短信登录」在网页登录框的风控组件里（纯 HTTP 老接口走不通，
//! V8.3 老项目实测），所以登录必须有一次真实网页会话；这里用内置 Chromium 提供它。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{json, Value};
use wp_core::model::DriveKind;

/// 浏览器登录过程中的状态回调（在后台线程里调用）。
#[derive(Debug, Clone)]
pub enum BrowserLoginEvent {
    /// 已启动浏览器，等待用户在网页里登录
    Started(String),
    /// 已取到完整 Cookie 串（`name=value; ...`），交给适配器 Cookie 登录
    Cookies(String),
    /// 失败（未找到浏览器 / 超时 / CDP 错误）
    Failed(String),
    /// 已从网页登录态里抓到可用于导入的凭证（JSON 文本，如 access_token/refresh_token）
    Tokens(String),
    /// 窗口已正常关闭（用户关窗/取消；不是错误）
    Closed,
}

/// 状态回调：由 GUI 传一个把事件塞进 Event 通道的闭包。
pub type Sink = Box<dyn Fn(BrowserLoginEvent) + Send + 'static>;

/// 迅雷登录入口（内置浏览器自动定位到对应登录方式；用户只需在窗口内完成验证码/密码/扫码）。
///
/// 逆向得到的入口（2026-12-24，页面版本 `202612070257`）：
/// - 登录页 `https://pan.xunlei.com/login/` 内嵌 iframe
///   `https://i.xunlei.com/center/account/personal/auth/?ui_client_id=Xqp0kJBXWhwaTpB6&redirect_uri=...`；
/// - 手机/账号密码：iframe 内 `.xluweb-login-tabs__item`（“手机验证登录”/“账号密码登录”）；
/// - 迅雷 App 扫码：`.xluweb-login-change__code`（“扫码登录”）；
/// - 微信：`li.xluweb-login-way__item` 内的 `.xlucommon-login-icon-wechat` → `/v1/auth/provider/uri`
///   → `open.weixin.qq.com/connect/qrconnect`；
/// - QQ：`.xlucommon-login-icon-qq` → `graph.qq.com/oauth2.0/show`；
/// - 协议复选框：`.xlucommon-login-checkbox`（点击微信/QQ 前需先勾选）。
/// 第三方 OAuth、账号密码与短信验证码都由迅雷/腾讯/微信页面自己处理，本程序只负责打开正确入口并
/// 在登录成功后从 localStorage 捕获 `credentials_Xqp0kJBXWhwaTpB6`；不伪造登录请求/验证码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum XunleiLoginMode {
    /// 手机验证码登录（默认）
    #[default]
    Phone,
    /// 账号密码登录（手机号/邮箱/账号 + 密码）
    Password,
    /// 微信扫码授权登录
    Wechat,
    /// QQ 扫码授权登录
    Qq,
    /// 迅雷 App 扫码登录
    Qr,
    /// 不自动定位（旧的内置浏览器行为，由用户在窗口里自选）
    Auto,
}

impl XunleiLoginMode {
    pub fn key(self) -> &'static str {
        match self {
            XunleiLoginMode::Phone => "phone",
            XunleiLoginMode::Password => "password",
            XunleiLoginMode::Wechat => "wechat",
            XunleiLoginMode::Qq => "qq",
            XunleiLoginMode::Qr => "qr",
            XunleiLoginMode::Auto => "auto",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            XunleiLoginMode::Phone => "手机验证码登录",
            XunleiLoginMode::Password => "账号密码登录",
            XunleiLoginMode::Wechat => "微信扫码登录",
            XunleiLoginMode::Qq => "QQ 扫码登录",
            XunleiLoginMode::Qr => "迅雷 App 扫码登录",
            XunleiLoginMode::Auto => "内置浏览器（自选方式）",
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 登录页地址。
pub fn login_url(kind: DriveKind) -> &'static str {
    match kind {
        // 打开网盘首页，随后用 CDP 自动点「去登录」弹出扫码登录框（用户要的形态）
        DriveKind::Baidu => "https://pan.baidu.com/",
        DriveKind::Quark => "https://pan.quark.cn/",
        DriveKind::Guangya => "https://www.guangyapan.com/",
        DriveKind::Xunlei => "https://pan.xunlei.com/",
        // 联通网页端需要手机短信登录，直接打开登录页（不自动点任何按钮）。
        DriveKind::Unicom => "https://pan.wo.cn/login",
        // 移动云盘：打开 web 首页；未登录时页面自动展示短信登录框。
        DriveKind::Yidong => "https://yun.139.com/w/#/",
        // 小飞机网盘：打开官网，随后自动点右上角「登录」弹出登录框（账号密码 / App 扫码）。
        DriveKind::Feijipan => "https://www.feijipan.com/",
        // PikPak：打开官网首页；点「登录/注册」后弹出登录框（手机/邮箱/第三方账号）。
        DriveKind::PikPak => "https://mypikpak.com/zh-CN",
        // 谷歌云盘：打开 drive.google.com；未登录时 Google 会自动跳到 accounts.google.com 登录页，
        // 登录完成后跳回 drive.google.com（适配器以“回到 drive 域”作为登录完成信号）。
        DriveKind::Gdrive => "https://drive.google.com/",
        // 123云盘：直接打开登录页（用户给的链接）；登录成功后自动跳回 yun.123pan.cn。
        DriveKind::Pan123 => {
            "https://user.123pan.cn/centerlogin?redirect_url=https%3A%2F%2Fyun.123pan.cn%2F%3Fnotoken%3D1&source_page=website"
        }
        // 腾讯微云：打开官网首页（未登录显示微信/QQ 登录框；登录后跳到 /disk）
        DriveKind::Weiyun => "https://www.weiyun.com/",
        // 城通网盘：打开登录页；登录成功后网页会跳转 drive.ctfile.com（网盘）。
        DriveKind::Ctfile => "https://www.ctfile.com/login",
        // Mega：直接打开登录页；登录成功后读 localStorage 的 sid + k。
        DriveKind::Mega => "https://mega.nz/login",
        // 阿里云盘：直接打开登录页（扫码/手机号）；登录后前端把 access_token 写入 localStorage.token。
        DriveKind::Alipan => "https://www.alipan.com/sign/in",
        // 天翼云盘：直接打开 web 登录页（短信/扫码/密码由真实网页处理）。
        DriveKind::Tianyi => "https://cloud.189.cn/web/login.html",
        // OneDrive：直接打开登录页（登录表单在 odc.officeapps.live.com 的 iframe 里；
        // 微软账号 2FA 可能在新标签页打开，登录后进入 onedrive.live.com 主页）。
        DriveKind::OneDrive => "https://onedrive.live.com/login",
        // UC 网盘：打开登录页（CAS：UC 账号密码 / 手机号 / 微信扫码），登录后跳 /list。
        DriveKind::Uc => "https://drive.uc.cn/",
        _ => "https://pan.baidu.com/",
    }
}

/// 随包 Chromium 在部分 Windows 环境（项目位于 E:\ 中文目录 / 受限 ACL）下，
/// 沙箱进程无法访问 `chrome.exe`：日志出现
/// `sandbox_win.cc: Sandbox cannot access executable ... (0x5)`、`Network service crashed`，
/// 窗口标题只显示 Chromium 用 `_` 代替 `://` 的 URL（如 `www.guangyapan.com_/device`），
/// 页面全黑。登录内核只加载已知网盘登录页、使用独立临时配置，故 Windows 下关闭沙箱并加
/// `--test-type` 去掉「不受支持的命令行标记」提示条。
fn login_sandbox_compat_flags() -> Vec<String> {
    if cfg!(windows) {
        vec!["--no-sandbox".into(), "--test-type".into()]
    } else {
        Vec::new()
    }
}

/// 该网盘登录后必须取到的 Cookie 键（用于判断「用户已登录完成」）。
pub fn required_cookie_keys(kind: DriveKind) -> &'static [&'static str] {
    match kind {
        // 百度适配器 Session::valid 要求 BDUSS + STOKEN（写操作/刷新还需要 bdstoken，由适配器自己取）
        DriveKind::Baidu => &["BDUSS", "STOKEN"],
        // 夸克 Cookie 登录校验要求 __kps + __uid（下载直链建议再有 __puus）
        DriveKind::Quark => &["__kps", "__uid"],
        DriveKind::Xunlei => &[],
        // 联通网页登录态主凭证：WoCloud-Web-Token（值为带引号的 UUID）
        DriveKind::Unicom => &["WoCloud-Web-Token"],
        // 移动云盘主凭证：cookie `authorization`（Basic base64("pc:手机号:auth_token")，非 HttpOnly）
        DriveKind::Yidong => &["authorization"],
        // 小飞机网盘主凭证：localStorage `disk-pc-vuex.common.appToken`（验收钩子用同名 Cookie 注入）
        DriveKind::Feijipan => &["appToken"],
        // PikPak 登录态在 localStorage（credentials_YUMx5nI8ZU8Ap8pm），不靠 Cookie 判定就绪
        DriveKind::PikPak => &[],
        // 谷歌云盘：SAPISID 系（算 SAPISIDHASH）+ SID 系（会话）；登录完成以页面回到 drive.google.com 为准
        DriveKind::Gdrive => &["SAPISID", "SID"],
        // 123云盘主凭证在 localStorage（authorToken JWT + LoginUuid），不依赖 Cookie；
        // 就绪判定由 poll_pan123_credentials 读 localStorage 完成。
        DriveKind::Pan123 => &[],
        // 腾讯微云主票据：cookie `wyctoken`（作为 g_tk；身份凭证按微信/QQ 登录方式由适配器校验）
        DriveKind::Weiyun => &["wyctoken"],
        // 城通网盘主凭证：cookie `ctfile_session`（HttpOnly，64 位 hex 刷新令牌；需 CDP getAllCookies 读取）
        DriveKind::Ctfile => &["ctfile_session"],
        // Mega：主凭证在 localStorage（sid + 主密钥 k）；缺 k 无法解密文件树
        DriveKind::Mega => &["sid", "k"],
        // 阿里云盘：真实凭证是 localStorage.token（access_token），Cookie 不能调 API。
        // 这里仅以登录后下发的 `ADRIVE_UID` 作为「已登录」的 Cookie 标记；就绪判定由
        // poll_alipan_credentials 读 localStorage.token 完成。
        DriveKind::Alipan => &["ADRIVE_UID"],
        // 天翼云盘主凭证：cookie `COOKIE_LOGIN_USER`（HttpOnly，由 CDP Network.getAllCookies 读取）
        DriveKind::Tianyi => &["COOKIE_LOGIN_USER"],
        // OneDrive 登录态主凭证是 OAuth 令牌（Graph access_token + refresh_token，存 MSAL 缓存），
        // 由专用 `poll_onedrive_credentials` 解出；这里列出会话 Cookie `FedAuth` 作为「已登录」标记。
        DriveKind::OneDrive => &["FedAuth"],
        // UC 网盘：__puus 是会话凭证（非 HttpOnly）；__kps/__uid 用于确认登录态完整
        DriveKind::Uc => &["__puus", "__kps", "__uid"],
        _ => &[],
    }
}

/// Cookie 属于哪个域的判断（登录后 Cookie 会散落在多个子域）。
pub fn cookie_domain_matches(kind: DriveKind, domain: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    match kind {
        DriveKind::Baidu => d == "baidu.com" || d.ends_with(".baidu.com"),
        DriveKind::Quark => d == "quark.cn" || d.ends_with(".quark.cn"),
        DriveKind::Xunlei => d == "xunlei.com" || d.ends_with(".xunlei.com"),
        DriveKind::Unicom => d == "wo.cn" || d.ends_with(".wo.cn"),
        DriveKind::Yidong => d == "139.com" || d.ends_with(".139.com"),
        DriveKind::Feijipan => d == "feijipan.com" || d.ends_with(".feijipan.com"),
        DriveKind::PikPak => {
            ["mypikpak.com", "mypikpak.net", "pikpak.com"]
                .iter()
                .any(|root| d == *root || d.ends_with(&format!(".{root}")))
        }
        DriveKind::Gdrive => d == "google.com" || d.ends_with(".google.com"),
        DriveKind::Pan123 => {
            d == "123pan.cn"
                || d.ends_with(".123pan.cn")
                || d == "123pan.com"
                || d.ends_with(".123pan.com")
                || d == "123278.com"
                || d.ends_with(".123278.com")
        }
        // 腾讯微云：登录 Cookie 在 .weiyun.com（www.weiyun.com / user.weiyun.com 等子域）
        DriveKind::Weiyun => d == "weiyun.com" || d.ends_with(".weiyun.com"),
        DriveKind::Ctfile => d == "ctfile.com" || d.ends_with(".ctfile.com"),
        DriveKind::Mega => {
            d == "mega.nz"
                || d.ends_with(".mega.nz")
                || d == "mega.co.nz"
                || d.ends_with(".mega.co.nz")
                || d == "mega.io"
                || d.ends_with(".mega.io")
        }
        DriveKind::Alipan => {
            d == "alipan.com"
                || d.ends_with(".alipan.com")
                || d == "aliyundrive.com"
                || d.ends_with(".aliyundrive.com")
        }
        // 只认 cloud.189.cn / 189.cn 父域；登录 SSO 域（.e.189.cn）的 Cookie 不带进业务请求。
        DriveKind::Tianyi => {
            d == "cloud.189.cn" || d.ends_with(".cloud.189.cn") || d == "189.cn" || d == ".189.cn"
        }
        // 微软账号：登录会话在 .live.com（WLSSC 等）与 onedrive.live.com（FedAuth）；
        // MSAL 令牌刷新在 login.microsoftonline.com。
        DriveKind::OneDrive => {
            d == "live.com"
                || d.ends_with(".live.com")
                || d == "microsoftonline.com"
                || d.ends_with(".microsoftonline.com")
        }
        DriveKind::Uc => d == "uc.cn" || d.ends_with(".uc.cn"),
        _ => false,
    }
}

/// 内置登录内核（Chromium）可执行文件候选。
///
/// **只认程序自带的 `登录内核/`**，不探测系统浏览器（产品要求：登录内核打包内置）。
/// `WP_LOGIN_BROWSER` 仅保留给开发调试，可指向任意 Chromium/Chrome 可执行文件。
pub fn browser_candidates() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("WP_LOGIN_BROWSER") {
        if !p.trim().is_empty() {
            out.push(PathBuf::from(p));
        }
    }

    // 便携版/安装版：可执行文件同级的 `登录内核/`；开发时：仓库根 `登录内核/`
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.to_path_buf());
            if let Some(parent) = dir.parent() {
                roots.push(parent.to_path_buf());
            }
        }
    }
    roots.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));

    #[cfg(target_os = "windows")]
    let names = ["chrome.exe", "登录内核/chrome.exe", "登录内核/chrome-linux/chrome.exe"];
    #[cfg(not(target_os = "windows"))]
    let names = ["登录内核/chrome", "登录内核/chromium", "登录内核/chrome-linux/chrome"];

    for root in roots {
        for name in names {
            out.push(root.join(name));
        }
    }
    out
}

pub fn find_browser() -> Option<PathBuf> {
    browser_candidates().into_iter().find(|p| p.is_file())
}

/// 登录内核信息（路径 + 版本串）。
#[derive(Debug, Clone)]
pub struct KernelInfo {
    pub path: PathBuf,
    /// `登录内核/VERSION.txt` 第一行，例如 `chromium-snapshot 1728157`
    pub version: String,
}

/// 从某个目录往下找登录内核（不给环境变量留口子，纯函数，便于单测）。
pub fn kernel_info_from(dir: &Path) -> Option<KernelInfo> {
    #[cfg(target_os = "windows")]
    let rels = ["登录内核/chrome.exe", "登录内核/chrome-linux/chrome.exe"];
    #[cfg(not(target_os = "windows"))]
    let rels = ["登录内核/chrome", "登录内核/chromium", "登录内核/chrome-linux/chrome"];
    for rel in rels {
        let p = dir.join(rel);
        if p.is_file() {
            let version = std::fs::read_to_string(dir.join("登录内核/VERSION.txt"))
                .ok()
                .and_then(|t| {
                    t.lines()
                        .find(|l| !l.trim().is_empty())
                        .map(|l| l.trim().to_string())
                })
                .unwrap_or_else(|| "未知版本".to_string());
            return Some(KernelInfo { path: p, version });
        }
    }
    None
}

/// 当前生效的登录内核（便携版看 exe 旁，开发时看仓库根）。
pub fn kernel_info() -> Option<KernelInfo> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if let Some(info) = kernel_info_from(dir) {
                return Some(info);
            }
            if let Some(parent) = dir.parent() {
                if let Some(info) = kernel_info_from(parent) {
                    return Some(info);
                }
            }
        }
    }
    kernel_info_from(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

/// 给 GUI 用的一行状态：`Chromium xxx（路径）` 或缺失提示。
pub fn kernel_report() -> String {
    match kernel_info() {
        Some(k) => {
            // 开发态路径可能含 `../..`，展示前尽量规范化
            let path = std::fs::canonicalize(&k.path).unwrap_or_else(|_| k.path.clone());
            format!("{}（{}）", k.version, path.display())
        }
        None => "未找到（登录窗口不可用；请使用完整绿色版或先跑 scripts/fetch-login-chromium.sh）".into(),
    }
}

/// 关窗后清理内核残留进程：Chromium 会 fork 渲染/GPU 等多个子进程，
/// 只 kill 主进程可能留下孤儿（它们还占着临时配置文件目录）。
fn kill_kernel_processes(profile: &Path) {
    #[cfg(unix)]
    {
        let marker = format!("--user-data-dir={}", profile.display());
        let _ = Command::new("pkill")
            .args(["-f", &marker])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        // pkill 只是发信号，子进程可能还在收尾；等它们退出再删目录，避免 ENOTEMPTY
        for _ in 0..20 {
            let alive = Command::new("pgrep")
                .args(["-f", &marker])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = profile;
    }
}

/// 删除临时登录配置目录（Chromium 收尾可能还在写文件，失败重试几次）。
fn cleanup_profile(profile: &Path) {
    for _ in 0..10 {
        if std::fs::remove_dir_all(profile).is_ok() || !profile.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    wp_core::log_warn!("登录", "临时登录配置清理失败：{}", profile.display());
}

/// 验收钩子（仅 `--features acceptance` 编译）：向真内核注入测试 Cookie，
/// 用来在没有真账号的情况下验证「内置窗口 → CDP 读取 → 事件回调 → 适配器导入」整条链路。
#[cfg(feature = "acceptance")]
fn inject_test_cookies(port: u16, kind: DriveKind) -> bool {
    let Ok((_url, ws_url)) = wait_page_target(port, Duration::from_secs(10)) else {
        return false;
    };
    let Ok(mut ws) = ws_connect(&ws_url) else {
        return false;
    };
    let domain = match kind {
        // 百度必须 pan 域 STOKEN（见 format_cookie_header 的说明）
        DriveKind::Baidu => "pan.baidu.com",
        DriveKind::Quark => ".quark.cn",
        // 联通：Cookie 需在 pan.wo.cn 域下，否则页面读不到、document.cookie 也不含它
        DriveKind::Unicom => "pan.wo.cn",
        // 移动云盘：登录态 Cookie 在 yun.139.com 域下
        DriveKind::Yidong => "yun.139.com",
        // 小飞机网盘：登录态在 www 域 localStorage；验收钩子注入同名 Cookie 到 www 域
        DriveKind::Feijipan => "www.feijipan.com",
        // 谷歌云盘：登录态 Cookie 在 .google.com 域下（子域 accounts/drive/clients6 共享）
        DriveKind::Gdrive => ".google.com",
        // 123云盘：业务页在 yun.123pan.cn（登录态实际在 localStorage，此处仅为兼容钩子）
        DriveKind::Pan123 => "yun.123pan.cn",
        // 腾讯微云：登录态 Cookie 在 .weiyun.com 域下
        DriveKind::Weiyun => ".weiyun.com",
        // 城通网盘：登录态 Cookie 在 .ctfile.com 域下（drive/api 子域共用）
        DriveKind::Ctfile => ".ctfile.com",
        // Mega：验收注入到 mega.nz（真实登录态在 localStorage，见 poll_mega_credentials 的 cookie 兜底）
        DriveKind::Mega => "mega.nz",
        // 阿里云盘：Cookie 在 www.alipan.com 域下；真正的凭证 localStorage.token 另行注入
        DriveKind::Alipan => "www.alipan.com",
        // 天翼云盘：登录态 Cookie 在 cloud.189.cn 域下
        DriveKind::Tianyi => "cloud.189.cn",
        // OneDrive：会话 Cookie 在 onedrive.live.com 域下
        DriveKind::OneDrive => "onedrive.live.com",
        // UC 网盘：__puus/__kps/__uid 在 .uc.cn 域下（drive.uc.cn 可读）
        DriveKind::Uc => ".uc.cn",
        _ => ".localhost",
    };
    if kind == DriveKind::Alipan {
        // 阿里云盘验收：把假 token 写进 localStorage.token（适配器解析 access_token）
        let fake = serde_json::json!({
            "access_token": "wp_acceptance_fake_access_token_1234567890",
            "refresh_token": "wp_acceptance_fake_refresh_token_0987654321",
            "token_type": "Bearer",
            "user_id": "wp_acceptance_user",
            "default_drive_id": "wp_acceptance_drive",
            "nick_name": "验收用户",
            "user_name": "138***1234",
        });
        let js_val = serde_json::to_string(&fake.to_string()).unwrap_or_else(|_| "\"\"".into());
        let _ = cdp_call(
            &mut ws,
            40,
            "Runtime.evaluate",
            serde_json::json!({
                "expression": format!("try{{localStorage.setItem('token', {js_val});}}catch(e){{}}"),
                "returnByValue": true,
            }),
        );
    }
    for (i, key) in required_cookie_keys(kind).iter().enumerate() {
        // 联通的就绪判定要求 WoCloud-Web-Token 是 UUID；验收注入用固定 UUID 才能走通链路
        let value = if kind == DriveKind::Unicom {
            "11111111-2222-4333-8444-555555555555".to_string()
        } else if kind == DriveKind::Yidong {
            "Basic cGM6MTM4MDAwMDEyMzQ6ZmFrZS10b2tlbnwxfFJDU3wwfHNpZw==".to_string()
        } else if kind == DriveKind::Weiyun {
            // 验收注入：wyctoken 固定值即可通过「就绪」判定
            "1234567890".to_string()
        } else if kind == DriveKind::Ctfile {
            // 验收注入：非空即可触发就绪判定；真实登录后为 64 位 hex
            "wp_acceptance_ctfile_session".to_string()
        } else if kind == DriveKind::Mega {
            if key == "k" {
                "[622716376,130820692,508101949,2023121732]".to_string()
            } else {
                "fake-sid-0123456789abcdefghijklmnopqrstuvwxyz".to_string()
            }
        } else if kind == DriveKind::Alipan {
            "eyJ1aWQiOiJ3cF9hY2NlcHRhbmNlIn0=".to_string()
        } else if kind == DriveKind::Tianyi {
            "wp_acceptance_cookie_login_user".to_string()
        } else {
            format!("wp_acceptance_{key}")
        };
        let _ = cdp_call(
            &mut ws,
            (i + 1) as u64,
            "Network.setCookie",
            serde_json::json!({"name": key, "value": value, "domain": domain, "path": "/"}),
        );
    }
    // 腾讯微云：适配器还要求身份凭证（wyctoken 之外）；验收注入补一组假的微信 OpenID 登录态。
    if kind == DriveKind::Weiyun {
        for (i, (k, v)) in [
            ("uin", "10001"),
            ("wy_uf", "2"),
            ("weiyun_wx_openid", "wp_acceptance_openid"),
            ("weiyun_wx_access_token", "wp_acceptance_token"),
        ]
        .iter()
        .enumerate()
        {
            let _ = cdp_call(
                &mut ws,
                100 + i as u64,
                "Network.setCookie",
                serde_json::json!({"name": k, "value": v, "domain": domain, "path": "/"}),
            );
        }
    }
    wp_core::log_info!("界面", "验收模式：已向内置登录窗口注入测试 Cookie（验证自动导入链路）");
    true
}

/// 在页面里点一次「去登录/登录/立即登录」，让百度弹出扫码登录框。
const CLICK_LOGIN_JS: &str = r#"
(() => {
  const els = [...document.querySelectorAll('a,button,div,span')];
  const el = els.find(e => {
    const t = (e.innerText || '').trim();
    const r = e.getBoundingClientRect();
    return (t === '去登录' || t === '登录' || t === '立即登录') && r.width > 0 && r.height > 0;
  });
  if (!el) return 'not-found';
  el.click();
  return 'clicked:' + (el.innerText || '').trim();
})()
"#;

fn click_login_button(ws_url: &str) -> std::result::Result<String, String> {
    let mut ws = ws_connect(ws_url)?;
    let v = cdp_call(
        &mut ws,
        1,
        "Runtime.evaluate",
        serde_json::json!({"expression": CLICK_LOGIN_JS, "returnByValue": true}),
    )?;
    Ok(v
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string())
}

/// 迅雷登录页自动定位：在内嵌 `i.xunlei.com/.../auth` iframe 里选择 手机/账号密码/扫码/微信/QQ。
///
/// 返回 `not-ready` / `need-form` 表示页面还在加载或刚从扫码切回表单，调用方下一轮重试；
/// 其余结果（`phone-selected`/`password-selected`/`wechat-clicked`/`qq-clicked`/`qr-clicked`/`qr-ready`）
/// 表示入口已定位/点击，之后由用户在页面内完成验证码/密码/扫码授权，本程序只轮询 localStorage。
const XUNLEI_PREPARE_JS: &str = r#"
(function(mode){
  var tabs = Array.prototype.slice.call(document.querySelectorAll('.xluweb-login-tabs__item'));
  var toggle = document.querySelector('.xluweb-login-change__code');
  var chk = document.querySelector('.xlucommon-login-checkbox');
  if (mode === 'auto') return 'auto';
  if (mode === 'qr') {
    if (tabs.length && toggle) { toggle.click(); return 'qr-clicked'; }
    return tabs.length ? 'qr-ready' : 'not-ready';
  }
  if (!tabs.length) {
    if (toggle) { toggle.click(); return 'need-form'; }
    return 'not-ready';
  }
  if (mode === 'wechat' || mode === 'qq') {
    if (chk && !chk.checked) chk.click();
    var items = Array.prototype.slice.call(document.querySelectorAll('li.xluweb-login-way__item'));
    var li = items.filter(function(x){ return !!x.querySelector('.xlucommon-login-icon-' + mode); })[0];
    if (!li) return 'no-social';
    li.click();
    return mode + '-clicked';
  }
  var want = mode === 'password' ? '账号密码' : '手机';
  var tab = tabs.filter(function(x){ return (x.innerText || '').indexOf(want) >= 0; })[0];
  if (!tab) return 'no-tab';
  if ((tab.className || '').indexOf('is-active') < 0) tab.click();
  if (chk && !chk.checked) chk.click();
  setTimeout(function(){
    var inp = document.querySelector('.xluweb-login-tabs__content input');
    if (inp) inp.focus();
  }, 80);
  return mode + '-selected';
})(__MODE__)
"#;

fn find_frame_id(tree: &Value, needle: &str) -> Option<String> {
    if let Some(frame) = tree.get("frame") {
        let url = frame.get("url").and_then(Value::as_str).unwrap_or("");
        if url.contains(needle) {
            return frame.get("id").and_then(Value::as_str).map(str::to_string);
        }
    }
    if let Some(children) = tree.get("childFrames").and_then(Value::as_array) {
        for child in children {
            if let Some(id) = find_frame_id(child, needle) {
                return Some(id);
            }
        }
    }
    None
}

/// 在迅雷登录 iframe 里执行入口定位；`Ok(false)` = 页面还没准备好（可重试），`Ok(true)` = 已定位/已点击。
fn xunlei_prepare_login(
    ws_url: &str,
    mode: XunleiLoginMode,
) -> std::result::Result<bool, String> {
    if mode == XunleiLoginMode::Auto {
        return Ok(true);
    }
    let mut ws = ws_connect(ws_url)?;
    let tree = cdp_call(&mut ws, 1, "Page.getFrameTree", json!({}))?;
    let Some(frame_id) = find_frame_id(
        tree.get("frameTree").unwrap_or(&Value::Null),
        "i.xunlei.com/center/account/personal/auth",
    ) else {
        return Ok(false);
    };
    let ctx_res = cdp_call(
        &mut ws,
        2,
        "Page.createIsolatedWorld",
        json!({"frameId": frame_id, "worldName": "wp-xunlei-login", "grantUniveralAccess": true}),
    )?;
    let Some(ctx) = ctx_res.get("executionContextId").and_then(Value::as_u64) else {
        return Ok(false);
    };
    let expr = XUNLEI_PREPARE_JS.replace("__MODE__", &json!(mode.key()).to_string());
    let v = cdp_call(
        &mut ws,
        3,
        "Runtime.evaluate",
        json!({"expression": expr, "contextId": ctx, "returnByValue": true,
               "userGesture": true, "awaitPromise": true}),
    )?;
    let res = v
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(ex) = v.get("exceptionDetails") {
        return Err(format!("迅雷登录入口定位异常：{}", ex.to_string().chars().take(240).collect::<String>()));
    }
    match res.as_str() {
        "not-ready" | "need-form" | "no-social" | "no-tab" | "" => Ok(false),
        _ => {
            wp_core::log_info!(
                "界面",
                "迅雷登录入口已定位：{}（{}）",
                mode.title(),
                res
            );
            Ok(true)
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// 迅雷“类光鸭”登录界面后端：内置 Chromium 在后台跑真实登录页，App 内显示二维码/
// 接收账号密码与短信表单；不伪造登录请求，全部由迅雷/微信/QQ/微博页面完成。
// ═══════════════════════════════════════════════════════════════════════════

/// 迅雷扫码登录的提供方（登录页上的四种入口）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum XunleiQrProvider {
    /// 手机迅雷 App 扫码
    #[default]
    Xunlei,
    Wechat,
    Qq,
    Weibo,
}

impl XunleiQrProvider {
    pub fn key(self) -> &'static str {
        match self {
            XunleiQrProvider::Xunlei => "xunlei",
            XunleiQrProvider::Wechat => "wechat",
            XunleiQrProvider::Qq => "qq",
            XunleiQrProvider::Weibo => "weibo",
        }
    }
    pub fn title(self) -> &'static str {
        match self {
            XunleiQrProvider::Xunlei => "迅雷 App",
            XunleiQrProvider::Wechat => "微信",
            XunleiQrProvider::Qq => "QQ",
            XunleiQrProvider::Weibo => "微博",
        }
    }
    pub fn icon(self) -> &'static str {
        match self {
            XunleiQrProvider::Xunlei => "⚡",
            XunleiQrProvider::Wechat => "💬",
            XunleiQrProvider::Qq => "🐧",
            XunleiQrProvider::Weibo => "🌐",
        }
    }
    pub fn hint(self) -> &'static str {
        match self {
            XunleiQrProvider::Xunlei => "打开手机迅雷 → 扫一扫，扫描上方二维码登录",
            XunleiQrProvider::Wechat => "打开微信 → 扫一扫，扫描上方二维码并确认授权",
            XunleiQrProvider::Qq => "打开手机 QQ → 扫一扫，扫描上方二维码并确认授权",
            XunleiQrProvider::Weibo => "打开微博 → 扫一扫，扫描上方二维码并确认授权",
        }
    }
    pub fn all() -> [XunleiQrProvider; 4] {
        [
            XunleiQrProvider::Xunlei,
            XunleiQrProvider::Wechat,
            XunleiQrProvider::Qq,
            XunleiQrProvider::Weibo,
        ]
    }
}

/// 发送给后台迅雷登录服务的命令。
#[derive(Debug, Clone)]
pub enum XunleiCmd {
    StartQr { provider: XunleiQrProvider },
    /// 账号密码登录：迅雷（provider=Xunlei）、QQ（Qq）、微博（Weibo）。
    StartPassword { provider: XunleiQrProvider, account: String, password: String },
    /// 手机短信：迅雷（Xunlei）或微博（Weibo）。
    StartSms { provider: XunleiQrProvider, phone: String },
    SubmitSms { provider: XunleiQrProvider, code: String },
    Close,
}

/// 后台迅雷登录服务回传的事件（App 转到界面状态）。
#[derive(Debug, Clone)]
pub enum XunleiEvent {
    Status(String),
    Qr { provider: XunleiQrProvider, png: Vec<u8> },
    SmsSent(String),
    Error(String),
    Tokens(String),
}

pub type XunleiSink = Box<dyn Fn(XunleiEvent) + Send + 'static>;

fn xunlei_eval(ws_url: &str, needle: Option<&str>, expr: &str) -> std::result::Result<String, String> {
    let mut ws = ws_connect(ws_url)?;
    let params = if let Some(needle) = needle {
        let tree = cdp_call(&mut ws, 1, "Page.getFrameTree", json!({}))?;
        let Some(fid) = find_frame_id(tree.get("frameTree").unwrap_or(&Value::Null), needle) else {
            return Err("not-ready".into());
        };
        let ctx_res = cdp_call(
            &mut ws,
            2,
            "Page.createIsolatedWorld",
            json!({"frameId": fid, "worldName": "wp-xunlei-live", "grantUniveralAccess": true}),
        )?;
        let Some(ctx) = ctx_res.get("executionContextId").and_then(Value::as_u64) else {
            return Err("not-ready".into());
        };
        json!({"expression": expr, "contextId": ctx, "returnByValue": true,
               "awaitPromise": true, "userGesture": true})
    } else {
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true, "userGesture": true})
    };
    let v = cdp_call(&mut ws, 3, "Runtime.evaluate", params)?;
    if let Some(ex) = v.get("exceptionDetails") {
        return Err(format!(
            "页面脚本异常：{}",
            ex.to_string().chars().take(240).collect::<String>()
        ));
    }
    Ok(v.get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

fn xunlei_eval_auth(ws_url: &str, expr: &str) -> std::result::Result<String, String> {
    xunlei_eval(
        ws_url,
        Some("i.xunlei.com/center/account/personal/auth"),
        expr,
    )
}

fn xunlei_eval_top(ws_url: &str, expr: &str) -> std::result::Result<String, String> {
    xunlei_eval(ws_url, None, expr)
}

fn xunlei_wait_ready(ws_url: &str, secs: u64) -> std::result::Result<(), String> {
    let started = Instant::now();
    loop {
        if let Ok(v) = xunlei_eval_auth(
            ws_url,
            "(function(){return (document.querySelector('.xluweb-login-tabs__item')||document.querySelector('.xluweb-login-change__code'))?'ready':'wait';})()",
        ) {
            if v == "ready" {
                return Ok(());
            }
        }
        if started.elapsed() > Duration::from_secs(secs) {
            return Err("等待迅雷登录页加载超时（页面可能改版/网络慢）".into());
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn parse_rect(s: &str) -> Option<(f64, f64, f64, f64)> {
    let v: Vec<f64> = serde_json::from_str(s).ok()?;
    if v.len() == 4 && v[2] >= 40.0 && v[3] >= 40.0 {
        Some((v[0], v[1], v[2], v[3]))
    } else {
        None
    }
}

fn xunlei_qr_rect(
    ws_url: &str,
    provider: XunleiQrProvider,
) -> std::result::Result<Option<(f64, f64, f64, f64)>, String> {
    match provider {
        XunleiQrProvider::Xunlei => Ok(None),
        XunleiQrProvider::Wechat => {
            let v = xunlei_eval_top(
                ws_url,
                "(function(){var e=document.querySelector('img.js_qrcode_img');if(!e)return '';var r=e.getBoundingClientRect();if(r.width<80||r.height<80)return '';return JSON.stringify([r.x,r.y,r.width,r.height]);})()",
            )?;
            Ok(parse_rect(&v))
        }
        XunleiQrProvider::Weibo => {
            let v = xunlei_eval_top(
                ws_url,
                "(function(){var a=Array.prototype.slice.call(document.querySelectorAll('img'));var e=a.filter(function(x){var r=x.getBoundingClientRect();var s=x.src||'';return r.width>=100&&r.width<=300&&Math.abs(r.width-r.height)<8&&x.complete&&x.naturalWidth>0&&(s.indexOf('qrcode')>=0||s.indexOf('qr')>=0);})[0];if(!e)return '';var r=e.getBoundingClientRect();return JSON.stringify([r.x,r.y,r.width,r.height]);})()",
            )?;
            Ok(parse_rect(&v))
        }
        XunleiQrProvider::Qq => {
            // QQ 登录页把二维码放在 xui.ptlogin2.qq.com 子 iframe 里：父页面 iframe 坐标 + 子帧内坐标。
            let top = xunlei_eval_top(
                ws_url,
                "(function(){var fs=Array.prototype.slice.call(document.querySelectorAll('iframe'));var f=fs.filter(function(x){return (x.src||'').indexOf('xui.ptlogin2.qq.com')>=0;})[0];if(!f)return '';var r=f.getBoundingClientRect();return JSON.stringify([r.x,r.y,r.width,r.height]);})()",
            )
            .unwrap_or_default();
            let Some(t) = parse_rect(&top) else {
                return Ok(None);
            };
            let inner = xunlei_eval(
                ws_url,
                Some("xui.ptlogin2.qq.com"),
                "(function(){var e=document.querySelector('img.qrImg')||document.querySelector('.qrImg');if(!e)return '';var r=e.getBoundingClientRect();if(r.width<50)return '';return JSON.stringify([r.x,r.y,r.width,r.height]);})()",
            )
            .unwrap_or_default();
            let Some(q) = parse_rect(&inner) else {
                return Ok(None);
            };
            Ok(Some((t.0 + q.0, t.1 + q.1, q.2, q.3)))
        }
    }
}

fn xunlei_capture_clip(
    ws_url: &str,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
) -> std::result::Result<Vec<u8>, String> {
    let mut ws = ws_connect(ws_url)?;
    let v = cdp_call(
        &mut ws,
        1,
        "Page.captureScreenshot",
        json!({"format": "png", "clip": {"x": x, "y": y, "width": w, "height": h, "scale": 2.0}}),
    )?;
    let data = v
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| "二维码截图无数据".to_string())?;
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|e| format!("二维码截图解码失败：{e}"))
}

fn xunlei_read_tip(ws_url: &str) -> String {
    xunlei_eval_auth(
        ws_url,
        "(function(){var a=[];document.querySelectorAll('[class*=error],[class*=Error],[class*=toast],[class*=Toast],[class*=tip]').forEach(function(e){var t=(e.innerText||'').trim();if(t&&t.length<180&&a.indexOf(t)<0)a.push(t);});return a.join(' | ').slice(0,360);})()",
    )
    .unwrap_or_default()
}

fn xunlei_read_top_tip(ws_url: &str) -> String {
    xunlei_eval_top(
        ws_url,
        "(function(){var a=[];document.querySelectorAll('[class*=error],[class*=Error],[class*=err],[class*=tip]').forEach(function(e){var t=(e.innerText||'').trim();if(t&&t.length<180&&t.indexOf('扫描二维码登录')<0&&a.indexOf(t)<0)a.push(t);});return a.join(' | ').slice(0,360);})()",
    )
    .unwrap_or_default()
}

fn xunlei_click_social(ws_url: &str, icon: &str) -> std::result::Result<(), String> {
    // 先点协议复选框；若弹出「同意…确定/取消」确认框，等它出现后点确定；再点社交登录入口。
    let _ = xunlei_eval_auth(
        ws_url,
        "(function(){var chk=document.querySelector('.xlucommon-login-checkbox');if(chk&&!chk.checked)chk.click();return 'ok';})()",
    );
    std::thread::sleep(Duration::from_millis(550));
    let _ = xunlei_eval_auth(
        ws_url,
        "(function(){var a=Array.prototype.slice.call(document.querySelectorAll('button,span,div,a')).filter(function(e){return (e.innerText||'').trim()==='确定'&&e.getBoundingClientRect().width>0;})[0];if(a)a.click();return 'ok';})()",
    );
    std::thread::sleep(Duration::from_millis(450));
    let js = r#"(function(){
      var li=Array.prototype.slice.call(document.querySelectorAll('li.xluweb-login-way__item')).filter(function(x){return !!x.querySelector('.xlucommon-login-icon-__ICON__');})[0];
      if(!li)return 'no';
      li.click();
      var i=li.querySelector('i'); if(i)i.click();
      return 'clicked';
    })()"#
        .replace("__ICON__", icon);
    let r = xunlei_eval_auth(ws_url, &js)?;
    if r != "clicked" {
        return Err(format!("未找到第三方登录入口（{icon}）；页面可能改版"));
    }
    Ok(())
}

fn xunlei_wait_url(ws_url: &str, needle: &str, secs: u64) -> std::result::Result<(), String> {
    let started = Instant::now();
    loop {
        let u = xunlei_eval_top(ws_url, "location.href").unwrap_or_default();
        if u.contains(needle) {
            return Ok(());
        }
        if started.elapsed() > Duration::from_secs(secs) {
            return Err(format!("等待登录页跳转到 {needle} 超时"));
        }
        std::thread::sleep(Duration::from_millis(350));
    }
}

/// 微博：迅雷 OAuth 页先点「普通登录」进入 passport.weibo.com（用户确认可用的入口），
/// passport 页左侧为扫码、上方为「验证码登录 / 账号登录」。返回后由各方式继续操作。
fn xunlei_enter_weibo_passport(ws_url: &str) -> std::result::Result<(), String> {
    let started = Instant::now();
    loop {
        let u = xunlei_eval_top(ws_url, "location.href").unwrap_or_default();
        if u.contains("passport.weibo.com") {
            return Ok(());
        }
        let _ = xunlei_eval_top(
            ws_url,
            "(function(){var a=Array.prototype.slice.call(document.querySelectorAll('a,button,span,div')).filter(function(e){return (e.innerText||'').trim()==='普通登录';})[0];if(a){a.click();return 'ok';}return '';})()",
        );
        if started.elapsed() > Duration::from_secs(15) {
            return Err("微博登录页未出现「普通登录」入口（可能被风控或页面改版）".into());
        }
        std::thread::sleep(Duration::from_millis(400));
    }
}

fn weibo_select_tab(ws_url: &str, tab: &str) -> std::result::Result<(), String> {
    let tag = json!(tab);
    let js = format!(
        "(function(){{var a=Array.prototype.slice.call(document.querySelectorAll('a,button,span,div')).filter(function(e){{return (e.innerText||'').trim()==={tag};}})[0];if(!a)return 'no';a.click();return 'ok';}})()"
    );
    let r = xunlei_eval_top(ws_url, &js)?;
    if r != "ok" {
        return Err(format!("微博登录页未找到「{tab}」入口"));
    }
    std::thread::sleep(Duration::from_millis(450));
    Ok(())
}

fn weibo_start_password(ws_url: &str, account: &str, password: &str) -> std::result::Result<(), String> {
    navigate_page(ws_url, "https://pan.xunlei.com/login/")?;
    xunlei_wait_ready(ws_url, 18)?;
    xunlei_click_social(ws_url, "weibo")?;
    xunlei_wait_url(ws_url, "weibo.com", 15)?;
    xunlei_enter_weibo_passport(ws_url)?;
    weibo_select_tab(ws_url, "账号登录")?;
    let js = format!(
        "(function(){{{setv}var a=Array.prototype.slice.call(document.querySelectorAll('input'));var u=a.filter(function(x){{return x.placeholder==='手机号或邮箱'&&x.getBoundingClientRect().width>0;}})[0];var p=a.filter(function(x){{return x.type==='password'&&x.getBoundingClientRect().width>0;}})[0];if(!u||!p)return 'no-inputs';setv(u,{account});setv(p,{password});var b=Array.prototype.slice.call(document.querySelectorAll('button')).filter(function(x){{return (x.innerText||'').trim()==='登录'&&x.getBoundingClientRect().width>0;}})[0];if(!b)return 'no-btn';b.click();return 'submitted';}})()",
        setv = XUNLEI_SET_VALUE_JS,
        account = json!(account),
        password = json!(password),
    );
    let r = xunlei_eval_top(ws_url, &js)?;
    if r != "submitted" {
        return Err(format!("微博账号登录表单未就绪（{r}）"));
    }
    Ok(())
}

fn weibo_start_sms(ws_url: &str, phone: &str) -> std::result::Result<(), String> {
    navigate_page(ws_url, "https://pan.xunlei.com/login/")?;
    xunlei_wait_ready(ws_url, 18)?;
    xunlei_click_social(ws_url, "weibo")?;
    xunlei_wait_url(ws_url, "weibo.com", 15)?;
    xunlei_enter_weibo_passport(ws_url)?;
    weibo_select_tab(ws_url, "验证码登录")?;
    let js = format!(
        "(function(){{{setv}var a=Array.prototype.slice.call(document.querySelectorAll('input'));var u=a.filter(function(x){{return x.placeholder==='手机号'&&x.getBoundingClientRect().width>0;}})[0];if(!u)return 'no-inputs';setv(u,{phone});var b=Array.prototype.slice.call(document.querySelectorAll('a,button,div,span')).filter(function(x){{return (x.innerText||'').trim()==='获取验证码'&&x.getBoundingClientRect().width>0;}})[0];if(!b)return 'no-code';b.click();return 'sent';}})()",
        setv = XUNLEI_SET_VALUE_JS,
        phone = json!(phone),
    );
    let r = xunlei_eval_top(ws_url, &js)?;
    if r != "sent" {
        return Err(format!("微博短信验证码表单未就绪（{r}）"));
    }
    Ok(())
}

fn weibo_submit_sms(ws_url: &str, code: &str) -> std::result::Result<(), String> {
    let js = format!(
        "(function(){{{setv}var a=Array.prototype.slice.call(document.querySelectorAll('input'));var c=a.filter(function(x){{return x.placeholder==='验证码'&&x.getBoundingClientRect().width>0;}})[0];if(!c)return 'no-inputs';setv(c,{code});var b=Array.prototype.slice.call(document.querySelectorAll('button,a,div')).filter(function(x){{var t=(x.innerText||'').trim();return (t==='登录/注册'||t==='登录')&&x.getBoundingClientRect().width>0;}})[0];if(!b)return 'no-btn';b.click();return 'submitted';}})()",
        setv = XUNLEI_SET_VALUE_JS,
        code = json!(code),
    );
    let r = xunlei_eval_top(ws_url, &js)?;
    if r != "submitted" {
        return Err(format!("微博短信登录表单未就绪（{r}）"));
    }
    Ok(())
}

fn qq_start_password(ws_url: &str, account: &str, password: &str) -> std::result::Result<(), String> {
    navigate_page(ws_url, "https://pan.xunlei.com/login/")?;
    xunlei_wait_ready(ws_url, 18)?;
    xunlei_click_social(ws_url, "qq")?;
    xunlei_wait_url(ws_url, "graph.qq.com", 15)?;
    // QQ 密码表单在 xui.ptlogin2.qq.com 子 iframe 里；点「密码登录」切换。
    let needle = "xui.ptlogin2.qq.com";
    let started = Instant::now();
    loop {
        if let Ok(r) = xunlei_eval(
            ws_url,
            Some(needle),
            "(function(){var e=document.getElementById('switcher_plogin');if(!e)return 'no';e.click();return 'ok';})()",
        ) {
            if r == "ok" {
                break;
            }
        }
        if started.elapsed() > Duration::from_secs(10) {
            return Err("QQ 密码登录入口未出现（页面可能改版）".into());
        }
        std::thread::sleep(Duration::from_millis(350));
    }
    std::thread::sleep(Duration::from_millis(700));
    let js = format!(
        "(function(){{{setv}var u=document.getElementById('u');var p=document.getElementById('p');if(!u||!p||u.getBoundingClientRect().width<10)return 'no-inputs';setv(u,{account});setv(p,{password});var b=document.getElementById('login_button');if(!b)return 'no-btn';b.click();return 'submitted';}})()",
        setv = XUNLEI_SET_VALUE_JS,
        account = json!(account),
        password = json!(password),
    );
    let r = xunlei_eval(ws_url, Some(needle), &js)?;
    if r != "submitted" {
        return Err(format!("QQ 密码登录表单未就绪（{r}）"));
    }
    Ok(())
}

fn xunlei_read_any_tip(ws_url: &str, provider: XunleiQrProvider) -> String {
    match provider {
        XunleiQrProvider::Xunlei => xunlei_read_tip(ws_url),
        XunleiQrProvider::Qq => xunlei_eval(
            ws_url,
            Some("xui.ptlogin2.qq.com"),
            "(function(){var a=[];document.querySelectorAll('#err_m,.error,.err,[class*=error]').forEach(function(e){var t=(e.innerText||'').trim();if(t&&t.length<140&&t.indexOf('推荐使用快捷登录')<0&&a.indexOf(t)<0)a.push(t);});return a.join(' | ').slice(0,320);})()",
        )
        .unwrap_or_default(),
        _ => xunlei_read_top_tip(ws_url),
    }
}

/// 开始一次扫码流程：迅雷 App 直接取 iframe 里 data:image；微信/QQ/微博用页面二维码区域截图。
fn xunlei_begin_qr(
    ws_url: &str,
    provider: XunleiQrProvider,
    sink: &XunleiSink,
) -> std::result::Result<Vec<u8>, String> {
    navigate_page(ws_url, "https://pan.xunlei.com/login/")?;
    xunlei_wait_ready(ws_url, 18)?;
    match provider {
        XunleiQrProvider::Xunlei => {
            let _ = xunlei_eval_auth(
                ws_url,
                "(function(){var tabs=document.querySelectorAll('.xluweb-login-tabs__item');var hasImg=!!document.querySelector('img[src^=\"data:image\"]');if(tabs.length&&!hasImg){var b=document.querySelector('.xluweb-login-change__code');if(b)b.click();}return 'ok';})()",
            );
            let started = Instant::now();
            loop {
                if let Ok(v) = xunlei_eval_auth(
                    ws_url,
                    "(function(){var i=document.querySelector('img[src^=\"data:image\"]');if(!i)return '';var r=i.getBoundingClientRect();if(r.width<80)return '';return i.src;})()",
                ) {
                    if let Some(b64) = v.strip_prefix("data:image/png;base64,") {
                        use base64::Engine;
                        return base64::engine::general_purpose::STANDARD
                            .decode(b64)
                            .map_err(|e| format!("迅雷 App 二维码解码失败：{e}"));
                    }
                }
                if started.elapsed() > Duration::from_secs(10) {
                    return Err("迅雷 App 二维码未出现（页面可能改版）".into());
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
        _ => {
            xunlei_click_social(ws_url, provider.key())?;
            if provider == XunleiQrProvider::Weibo {
                // 微博改走用户确认可用的 passport.weibo.com/sso/signin 入口（页内左侧二维码）。
                xunlei_enter_weibo_passport(ws_url)?;
            }
            let started = Instant::now();
            loop {
                if started.elapsed() > Duration::from_secs(18) {
                    return Err(format!(
                        "{} 二维码未出现（可能被风控/页面已改版）",
                        provider.title()
                    ));
                }
                if let Ok(Some((x, y, w, h))) = xunlei_qr_rect(ws_url, provider) {
                    std::thread::sleep(Duration::from_millis(220));
                    if let Ok(png) = xunlei_capture_clip(ws_url, x, y, w, h) {
                        sink(XunleiEvent::Status(format!(
                            "{} 二维码已获取，请扫码并确认授权…",
                            provider.title()
                        )));
                        return Ok(png);
                    }
                }
                std::thread::sleep(Duration::from_millis(350));
            }
        }
    }
}

const XUNLEI_SET_VALUE_JS: &str = "var setv=function(el,v){var d=Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value');d.set.call(el,v);el.dispatchEvent(new Event('input',{bubbles:true}));el.dispatchEvent(new Event('change',{bubbles:true}));el.dispatchEvent(new Event('blur',{bubbles:true}));};";

fn xunlei_start_password(ws_url: &str, account: &str, password: &str) -> std::result::Result<(), String> {
    navigate_page(ws_url, "https://pan.xunlei.com/login/")?;
    xunlei_wait_ready(ws_url, 18)?;
    let _ = xunlei_eval_auth(
        ws_url,
        "(function(){var t=Array.prototype.slice.call(document.querySelectorAll('.xluweb-login-tabs__item')).filter(function(x){return (x.innerText||'').indexOf('账号密码')>=0;})[0];if(t&&(t.className||'').indexOf('is-active')<0)t.click();return 'ok';})()",
    );
    std::thread::sleep(Duration::from_millis(300));
    let js = format!(
        "(function(){{{setv}var ins=document.querySelectorAll('.xluweb-login-tabs__content input');if(ins.length<2)return 'no-inputs';var chk=document.querySelector('.xlucommon-login-checkbox');if(chk&&!chk.checked)chk.click();setv(ins[0],{account});setv(ins[1],{password});var b=document.querySelector('button.xlucommon-login-button');if(!b)return 'no-btn';b.click();return 'submitted';}})()",
        setv = XUNLEI_SET_VALUE_JS,
        account = json!(account),
        password = json!(password),
    );
    let r = xunlei_eval_auth(ws_url, &js)?;
    if r != "submitted" {
        return Err(format!("账号密码表单未就绪（{r}）"));
    }
    Ok(())
}

fn xunlei_start_sms(ws_url: &str, phone: &str) -> std::result::Result<(), String> {
    navigate_page(ws_url, "https://pan.xunlei.com/login/")?;
    xunlei_wait_ready(ws_url, 18)?;
    let _ = xunlei_eval_auth(
        ws_url,
        "(function(){var t=Array.prototype.slice.call(document.querySelectorAll('.xluweb-login-tabs__item')).filter(function(x){return (x.innerText||'').indexOf('手机')>=0;})[0];if(t&&(t.className||'').indexOf('is-active')<0)t.click();var chk=document.querySelector('.xlucommon-login-checkbox');if(chk&&!chk.checked)chk.click();return 'ok';})()",
    );
    std::thread::sleep(Duration::from_millis(250));
    let js = format!(
        "(function(){{{setv}var ins=document.querySelectorAll('.xluweb-login-tabs__content input');if(ins.length<1)return 'no-inputs';setv(ins[0],{phone});var code=document.querySelector('.xlubase-login-content__code');if(!code)return 'no-code';code.click();return 'sent';}})()",
        setv = XUNLEI_SET_VALUE_JS,
        phone = json!(phone),
    );
    let r = xunlei_eval_auth(ws_url, &js)?;
    if r != "sent" {
        return Err(format!("手机验证码表单未就绪（{r}）"));
    }
    Ok(())
}

fn xunlei_submit_sms(ws_url: &str, code: &str) -> std::result::Result<(), String> {
    let js = format!(
        "(function(){{{setv}var ins=document.querySelectorAll('.xluweb-login-tabs__content input');if(ins.length<2)return 'no-inputs';setv(ins[1],{code});var b=document.querySelector('button.xlucommon-login-button');if(!b)return 'no-btn';b.click();return 'submitted';}})()",
        setv = XUNLEI_SET_VALUE_JS,
        code = json!(code),
    );
    let r = xunlei_eval_auth(ws_url, &js)?;
    if r != "submitted" {
        return Err(format!("验证码表单未就绪（{r}）"));
    }
    Ok(())
}

/// 启动后台迅雷登录会话（内置 Chromium 以离屏窗口运行；App 显示二维码/表单）。
/// 只启动一次；后续通过返回的 Sender 发送 StartQr / StartPassword / StartSms / SubmitSms / Close。
pub fn start_xunlei_session(
    drive_id: &str,
    data_root: &Path,
    cancel: Arc<AtomicBool>,
    sink: XunleiSink,
) -> Sender<XunleiCmd> {
    let (tx, rx) = mpsc::channel::<XunleiCmd>();
    let id = drive_id.to_string();
    let root = data_root.to_path_buf();
    std::thread::spawn(move || xunlei_session_thread(id, root, cancel, sink, rx));
    tx
}

fn xunlei_session_thread(
    _drive_id: String,
    data_root: PathBuf,
    cancel: Arc<AtomicBool>,
    sink: XunleiSink,
    rx: Receiver<XunleiCmd>,
) {
    let Some(browser) = find_browser() else {
        sink(XunleiEvent::Error(
            "找不到内置登录内核（程序目录下的「登录内核」）。请使用完整绿色版，或改用「令牌」/「内置浏览器」失败时的手动方式。".into(),
        ));
        return;
    };
    let port = free_port();
    let profile = data_root
        .join("浏览器登录")
        .join(format!("xunlei-session-{}", now_secs()));
    if let Err(e) = std::fs::create_dir_all(&profile) {
        sink(XunleiEvent::Error(format!("创建迅雷登录临时配置失败：{e}")));
        return;
    }
    if let Ok(mut g) = ACTIVE_LOGIN.lock() {
        *g = Some(ActiveLogin {
            profile: profile.clone(),
            cancel: cancel.clone(),
        });
    }
    let _guard = ActiveGuard {
        profile: profile.clone(),
    };
    let mut child = match Command::new(&browser)
        .args([
            format!("--remote-debugging-port={port}"),
            format!("--user-data-dir={}", profile.display()),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
            "--disable-sync".to_string(),
            "--disable-background-networking".to_string(),
            "--password-store=basic".to_string(),
            "--disable-dev-shm-usage".to_string(),
            "--window-size=1200,900".to_string(),
            // 迅雷扫码/表单由 App 内显示，浏览器窗口放到屏幕外（看不到、不抢焦点）；
            // 禁止后台节流，保证微信/QQ/微博二维码页仍持续轮询扫码状态。
            "--window-position=-32000,-32000".to_string(),
            "--disable-background-timer-throttling".to_string(),
            "--disable-backgrounding-occluded-windows".to_string(),
            "--disable-renderer-backgrounding".to_string(),
            "--app=https://pan.xunlei.com/login/".to_string(),
            "--disable-extensions".to_string(),
            "--disable-component-update".to_string(),
            "--disable-breakpad".to_string(),
            "--disable-crash-reporter".to_string(),
            "--disable-default-apps".to_string(),
            "--deny-permission-prompts".to_string(),
            "--disable-notifications".to_string(),
        ])
        .args(login_sandbox_compat_flags())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            sink(XunleiEvent::Error(format!("启动迅雷登录服务失败：{e}")));
            return;
        }
    };
    sink(XunleiEvent::Status(
        "正在启动迅雷登录页（内置 Chromium 离屏运行）…".into(),
    ));
    let (_, mut ws_url) = match wait_page_target(port, Duration::from_secs(20)) {
        Ok(v) => v,
        Err(e) => {
            sink(XunleiEvent::Error(format!("等待迅雷登录页超时：{e}")));
            let _ = child.kill();
            let _ = child.wait();
            kill_kernel_processes(&profile);
            cleanup_profile(&profile);
            if let Ok(mut g) = ACTIVE_LOGIN.lock() {
                *g = None;
            }
            return;
        }
    };
    let mut weibo_bind_notified = false;
    'session: loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        // 处理 App 命令
        loop {
            match rx.try_recv() {
                Ok(XunleiCmd::Close) => break 'session,
                Ok(cmd) => {
                    weibo_bind_notified = false;
                    // 页面若已登录/已跳转，重新取 target URL；目标通常保持同 id。
                    if let Ok((_u, ws)) = wait_page_target(port, Duration::from_secs(1)) {
                        ws_url = ws;
                    }
                    match cmd {
                        XunleiCmd::StartQr { provider } => {
                            sink(XunleiEvent::Status(format!(
                                "正在打开 {} 扫码登录入口…",
                                provider.title()
                            )));
                            match xunlei_begin_qr(&ws_url, provider, &sink) {
                                Ok(png) => sink(XunleiEvent::Qr { provider, png }),
                                Err(e) => sink(XunleiEvent::Error(e)),
                            }
                        }
                        XunleiCmd::StartPassword { provider, account, password } => {
                            let label = provider.title();
                            sink(XunleiEvent::Status(format!(
                                "正在向{label}登录页提交账号密码（若要求滑块/短信验证，请改用内置浏览器）…"
                            )));
                            let attempt = match provider {
                                XunleiQrProvider::Xunlei => {
                                    xunlei_start_password(&ws_url, &account, &password)
                                }
                                XunleiQrProvider::Qq => {
                                    qq_start_password(&ws_url, &account, &password)
                                }
                                XunleiQrProvider::Weibo => {
                                    weibo_start_password(&ws_url, &account, &password)
                                }
                                XunleiQrProvider::Wechat => {
                                    Err("微信登录仅支持扫码，不支持账号密码".into())
                                }
                            };
                            match attempt {
                                Ok(()) => {
                                    std::thread::sleep(Duration::from_millis(1500));
                                    let tip = xunlei_read_any_tip(&ws_url, provider);
                                    if tip.is_empty() {
                                        sink(XunleiEvent::Status(format!(
                                            "{label}账号密码已提交，等待登录结果…"
                                        )));
                                    } else {
                                        sink(XunleiEvent::Error(format!(
                                            "账号密码登录未通过：{tip}"
                                        )));
                                    }
                                }
                                Err(e) => sink(XunleiEvent::Error(e)),
                            }
                        }
                        XunleiCmd::StartSms { provider, phone } => {
                            let label = provider.title();
                            sink(XunleiEvent::Status(format!(
                                "正在向{label}发送短信验证码…"
                            )));
                            let attempt = match provider {
                                XunleiQrProvider::Xunlei => xunlei_start_sms(&ws_url, &phone),
                                XunleiQrProvider::Weibo => weibo_start_sms(&ws_url, &phone),
                                XunleiQrProvider::Qq => {
                                    Err("QQ 登录仅支持扫码/账号密码，不支持短信验证码".into())
                                }
                                XunleiQrProvider::Wechat => {
                                    Err("微信登录仅支持扫码，不支持短信验证码".into())
                                }
                            };
                            match attempt {
                                Ok(()) => {
                                    std::thread::sleep(Duration::from_millis(1600));
                                    let tip = xunlei_read_any_tip(&ws_url, provider);
                                    if tip.is_empty() {
                                        sink(XunleiEvent::SmsSent(format!(
                                            "{label}验证码已发送，请查看手机短信并输入验证码"
                                        )));
                                    } else {
                                        sink(XunleiEvent::Error(format!(
                                            "发送验证码未通过：{tip}"
                                        )));
                                    }
                                }
                                Err(e) => sink(XunleiEvent::Error(e)),
                            }
                        }
                        XunleiCmd::SubmitSms { provider, code } => {
                            let label = provider.title();
                            sink(XunleiEvent::Status(format!(
                                "正在提交{label}短信验证码…"
                            )));
                            let attempt = match provider {
                                XunleiQrProvider::Xunlei => xunlei_submit_sms(&ws_url, &code),
                                XunleiQrProvider::Weibo => weibo_submit_sms(&ws_url, &code),
                                _ => Err(format!("{label}不支持短信验证码登录")),
                            };
                            match attempt {
                                Ok(()) => {
                                    std::thread::sleep(Duration::from_millis(1500));
                                    let tip = xunlei_read_any_tip(&ws_url, provider);
                                    if tip.is_empty() {
                                        sink(XunleiEvent::Status(format!(
                                            "{label}验证码已提交，等待登录结果…"
                                        )));
                                    } else {
                                        sink(XunleiEvent::Error(format!(
                                            "短信登录未通过：{tip}"
                                        )));
                                    }
                                }
                                Err(e) => sink(XunleiEvent::Error(e)),
                            }
                        }
                        XunleiCmd::Close => break 'session,
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break 'session,
            }
        }
        // 微博扫码后的 OAuth「网站连接」确认页：用户已在手机确认，页面还需点一次“连接”。
        if let Ok(href) = xunlei_eval_top(&ws_url, "location.href") {
            if href.contains("api.weibo.com/oauth2/authorize") {
                if let Ok(r) = xunlei_eval_top(
                    &ws_url,
                    "(function(){if((document.body.innerText||'').indexOf('将允许')<0)return '';var b=document.querySelector('a.WB_btn_link.formbtn_01')||document.querySelector('input[type=submit]');if(!b)return '';b.click();return 'clicked';})()",
                ) {
                    if r == "clicked" {
                        sink(XunleiEvent::Status(
                            "微博已扫码，正在确认 OAuth 授权…".into(),
                        ));
                    }
                }
            }
            // 部分微博账号首次登录迅雷必须在网页里「绑定手机号」；离屏窗口无法让用户输入，
            // 明确提示改用内置浏览器完成绑定，而不是一直显示二维码。
            if !weibo_bind_notified
                && href.contains("i.xunlei.com/center/account/personal/auth")
            {
                if let Ok(text) = xunlei_eval_auth(&ws_url, "document.body.innerText") {
                    if text.contains("绑定手机号") || text.contains("请绑定手机") {
                        weibo_bind_notified = true;
                        sink(XunleiEvent::Error(
                            "该微博账号首次登录迅雷需要在网页里绑定手机号（为账号安全）。请改用「内置浏览器」完成绑定，或换用已绑定手机的微博账号。".into(),
                        ));
                    } else if text.contains("安全验证") || text.contains("拖动滑块") {
                        weibo_bind_notified = true;
                        sink(XunleiEvent::Error(
                            "登录页要求安全验证（滑块/短信校验）。请改用「内置浏览器」手动完成验证。".into(),
                        ));
                    }
                }
            }
        }
        // 轮询 localStorage 登录态
        if let Ok(Some(tokens)) = poll_xunlei_credentials(&ws_url) {
            sink(XunleiEvent::Tokens(tokens));
            break 'session;
        }
        if let Ok((_u, ws)) = wait_page_target(port, Duration::from_millis(300)) {
            // target ws 在同一标签页导航时保持不变；这里只刷新引用，兼容重定向新开标签。
            ws_url = ws;
        }
        std::thread::sleep(Duration::from_millis(350));
    }
    let _ = child.kill();
    let _ = child.wait();
    kill_kernel_processes(&profile);
    cleanup_profile(&profile);
    if let Ok(mut g) = ACTIVE_LOGIN.lock() {
        *g = None;
    }
}

/// 用 CDP 把页面导航到指定地址（百度补偿：触发 pan 域会话 Cookie 下发）。
fn navigate_page(ws_url: &str, url: &str) -> std::result::Result<(), String> {
    let mut ws = ws_connect(ws_url)?;
    cdp_call(&mut ws, 1, "Page.navigate", serde_json::json!({"url": url}))?;
    wp_core::log_info!("界面", "内置登录窗口：已导航到 {url}");
    Ok(())
}

/// 当前正在运行的内置登录（主程序退出时要能取消/清理）。
struct ActiveLogin {
    profile: PathBuf,
    cancel: Arc<AtomicBool>,
}

static ACTIVE_LOGIN: StdMutex<Option<ActiveLogin>> = StdMutex::new(None);

/// 光鸭专用：内置浏览器打开「设备授权页」（无 Cookie 登录能力，走设备码流程）。
///
/// 窗口本身不带 Cookie 读取逻辑——设备码轮询由 App 侧复用扫码通道完成；
/// 这里只负责把授权页显示出来、并在取消/关窗时清理内核进程。
pub fn run_device_window(
    drive_id: &str,
    url: &str,
    data_root: &Path,
    cancel: Arc<AtomicBool>,
    sink: Sink,
) {
    let Some(browser) = find_browser() else {
        sink(BrowserLoginEvent::Failed(
            "找不到内置登录内核（程序目录下的「登录内核」）。请使用完整绿色版/安装包重新解压。"
                .into(),
        ));
        return;
    };
    let port = free_port();
    let profile = data_root
        .join("浏览器登录")
        .join(format!("{}-{}", drive_id, now_secs()));
    if let Err(e) = std::fs::create_dir_all(&profile) {
        sink(BrowserLoginEvent::Failed(format!(
            "创建临时浏览器配置失败：{e}"
        )));
        return;
    }
    let mut child = match Command::new(&browser)
        .args([
            format!("--user-data-dir={}", profile.display()),
            format!("--remote-debugging-port={port}"),
            format!("--app={url}"),
            "--window-size=1024,860".to_string(),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
            "--disable-extensions".to_string(),
            "--disable-component-update".to_string(),
            "--disable-breakpad".to_string(),
            "--disable-crash-reporter".to_string(),
            "--disable-dev-shm-usage".to_string(),
            "--deny-permission-prompts".to_string(),
            "--disable-notifications".to_string(),
        ])
        .args(login_sandbox_compat_flags())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            sink(BrowserLoginEvent::Failed(format!(
                "启动内置登录窗口失败：{e}（路径：{}）",
                browser.display()
            )));
            cleanup_profile(&profile);
            return;
        }
    };
    wp_core::log_info!("界面", "内置登录窗口：设备授权页 {url}");
    sink(BrowserLoginEvent::Started(
        "已打开内置登录窗口（设备授权页）：请在窗口里完成登录/确认，程序会自动导入".to_string(),
    ));

    // 诊断：定期抓页面 localStorage/Cookie 快照（用户登录后即可看到 token 落在哪）
    // 从 localStorage 里找形如 {access_token, refresh_token} 的 JSON（光鸭网页版登录后写在
    // `credentials_<client_id>` 键里）。找到就直接返回该 JSON。
    const SNAPSHOT_JS: &str = r#"
(() => {
  try {
    for (let i = 0; i < localStorage.length; i++) {
      const k = localStorage.key(i);
      const v = localStorage.getItem(k) || '';
      if (v.indexOf('access_token') >= 0) {
        try { const j = JSON.parse(v); if (j && j.access_token) return v; } catch (e) {}
      }
    }
    return '';
  } catch (e) { return ''; }
})()
"#;
    let mut last_snap = String::new();
    // 等窗口关闭或取消（设备码轮询在 App 侧继续）
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        if let Ok((_u, ws)) = wait_page_target(port, Duration::from_secs(1)) {
            let mut w = ws_connect(&ws).ok();
            if let Some(ref mut ws2) = w {
                if let Ok(v) = cdp_call(
                    ws2,
                    1,
                    "Runtime.evaluate",
                    serde_json::json!({"expression": SNAPSHOT_JS, "returnByValue": true}),
                ) {
                    let snap = v
                        .get("result")
                        .and_then(|r| r.get("value"))
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !snap.is_empty() && snap != last_snap {
                        last_snap = snap.clone();
                        wp_core::log_info!(
                            "界面",
                            "内置登录窗口：已从网页登录态抓到凭证（{} 字节），交给适配器导入",
                            snap.len()
                        );
                        sink(BrowserLoginEvent::Tokens(snap));
                        break;
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(1500));
    }
    let _ = child.kill();
    let _ = child.wait();
    kill_kernel_processes(&profile);
    cleanup_profile(&profile);
    sink(BrowserLoginEvent::Closed);
}

/// 启动时清理上次异常退出（崩溃/被 SIGKILL）留下的登录内核进程与临时配置。
///
/// 正常关闭走 `shutdown_active`；但如果进程是被强杀的，Chromium 子进程可能还活着、
/// 临时配置目录也会残留。这里按目录逐个 pkill + 删除，保证不会越积越多。
pub fn sweep_stale(data_root: &Path) {
    let root = data_root.join("浏览器登录");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    let mut cleaned = 0usize;
    for e in entries.flatten() {
        let dir = e.path();
        if !dir.is_dir() {
            continue;
        }
        kill_kernel_processes(&dir);
        cleanup_profile(&dir);
        cleaned += 1;
    }
    if cleaned > 0 {
        wp_core::log_info!("界面", "已清理上次异常退出残留的内置登录配置：{cleaned} 个");
    }
}

/// 主程序退出时调用：取消并清理正在运行的内置登录窗口。
///
/// 不做这件事的后果：用户开着登录窗口直接关主程序，登录线程随进程消失，
/// 但 Chromium 子进程会变成孤儿留在桌面上（还占着临时配置目录）。
pub fn shutdown_active() {
    let active = ACTIVE_LOGIN.lock().ok().and_then(|mut g| g.take());
    if let Some(a) = active {
        a.cancel.store(true, Ordering::Relaxed);
        kill_kernel_processes(&a.profile);
        cleanup_profile(&a.profile);
    }
}

/// RAII：`run` 结束时把自己从注册表摘掉（被 shutdown_active 摘掉也无妨）。
struct ActiveGuard {
    profile: PathBuf,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = ACTIVE_LOGIN.lock() {
            let same = g
                .as_ref()
                .map(|a| a.profile == self.profile)
                .unwrap_or(false);
            if same {
                *g = None;
            }
        }
    }
}

/// 找空闲的本地 TCP 端口。
fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0))
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
        .unwrap_or(9222)
}

// ───────────────────────── CDP：HTTP/WS 最简客户端 ─────────────────────────

/// `GET http://127.0.0.1:<port><path>`，返回 JSON。
///
/// 注意：Chrome 的 DevTools HTTP 端**不会因为 `Connection: close` 就立刻关连接**，
/// 老实现用 `read_to_end` 会一直等到读超时（`WouldBlock`/EAGAIN）。
/// 这里改成：先读到响应头，再按 `Content-Length`/chunked 读 body，不再依赖连接关闭。
fn cdp_http_json(port: u16, path: &str) -> std::result::Result<Value, String> {
    use std::io::Read as _;

    let mut s =
        TcpStream::connect(("127.0.0.1", port)).map_err(|e| format!("连接调试端口失败：{e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(3))).ok();
    s.set_write_timeout(Some(Duration::from_secs(3))).ok();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\n\
         User-Agent: wp-login-cdp\r\nConnection: close\r\n\r\n"
    )
    .map_err(|e| format!("请求调试端口失败：{e}"))?;

    // 1) 读响应头（读到 \r\n\r\n 为止）
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 64 * 1024 {
            return Err("调试端口响应头过大".into());
        }
        let n = s
            .read(&mut tmp)
            .map_err(|e| format!("读取调试端口失败：{e}"))?;
        if n == 0 {
            return Err("调试端口在响应头前关闭连接".into());
        }
        buf.extend_from_slice(&tmp[..n]);
    };

    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    if !head.starts_with("HTTP/1.1 200") && !head.starts_with("HTTP/1.0 200") {
        return Err(format!(
            "调试端口返回非 200：{}",
            head.lines().next().unwrap_or("")
        ));
    }
    let lower = head.to_ascii_lowercase();
    let mut body: Vec<u8> = buf[head_end + 4..].to_vec();

    // 2) 按头读 body
    if lower.contains("transfer-encoding: chunked") {
        // chunked：读到结束块或超时为止（已读到的部分先保留）
        let mut tmp = [0u8; 4096];
        loop {
            match s.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
            if body.windows(7).any(|w| w == b"\r\n0\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&body).to_string();
        let json_text = decode_chunked(&text)?;
        return serde_json::from_str(json_text.trim())
            .map_err(|e| format!("调试端口 JSON 解析失败：{e}"));
    }

    let content_len = lower
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse::<usize>().ok());
    if let Some(want) = content_len {
        while body.len() < want {
            match s.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
    }
    let text = String::from_utf8_lossy(&body).to_string();
    serde_json::from_str(text.trim()).map_err(|e| format!("调试端口 JSON 解析失败：{e}"))
}

fn decode_chunked(body: &str) -> std::result::Result<String, String> {
    let mut out = String::new();
    let mut rest = body;
    loop {
        let (line, after) = rest
            .split_once("\r\n")
            .ok_or_else(|| "chunked 响应不完整".to_string())?;
        let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
            .map_err(|e| format!("chunked 长度非法：{e}"))?;
        if size == 0 {
            break;
        }
        if after.len() < size {
            return Err("chunked 数据不完整".into());
        }
        out.push_str(&after[..size]);
        rest = after[size..].trim_start_matches("\r\n");
    }
    Ok(out)
}

fn base64_simple(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// 连接页面的 `webSocketDebuggerUrl`。
fn ws_connect(ws_url: &str) -> std::result::Result<TcpStream, String> {
    let rest = ws_url
        .strip_prefix("ws://")
        .ok_or_else(|| format!("不支持的调试地址：{ws_url}"))?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/".to_string()),
    };
    let (host, port) = host_port
        .rsplit_once(':')
        .ok_or_else(|| "调试地址缺少端口".to_string())?;
    let port: u16 = port.parse().map_err(|e| format!("调试端口非法：{e}"))?;
    let mut s = TcpStream::connect((host, port)).map_err(|e| format!("连接 CDP 失败：{e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    s.set_write_timeout(Some(Duration::from_secs(5))).ok();

    let key = base64_simple(
        format!(
            "{}-{}-{}",
            std::process::id(),
            now_secs(),
            std::time::Instant::now().elapsed().as_nanos()
        )
        .as_bytes(),
    );
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .map_err(|e| format!("发送 WS 握手失败：{e}"))?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while head.len() < 8192 {
        let n = s
            .read(&mut byte)
            .map_err(|e| format!("读取 WS 握手失败：{e}"))?;
        if n == 0 {
            break;
        }
        head.push(byte[0]);
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head);
    if !text.starts_with("HTTP/1.1 101") {
        return Err(format!(
            "WS 握手被拒绝：{}",
            text.lines().next().unwrap_or("")
        ));
    }
    Ok(s)
}

fn ws_write_text(s: &mut TcpStream, text: &str) -> std::result::Result<(), String> {
    let payload = text.as_bytes();
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push(0x81); // FIN + text
    let len = payload.len();
    if len < 126 {
        frame.push(0x80 | len as u8);
    } else if len <= u16::MAX as usize {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    s.write_all(&frame)
        .map_err(|e| format!("发送 CDP 命令失败：{e}"))
}

fn read_exact_n(s: &mut TcpStream, n: usize) -> std::result::Result<Vec<u8>, String> {
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf)
        .map_err(|e| format!("读取 CDP 响应失败：{e}"))?;
    Ok(buf)
}

/// 读一条完整的 WS 文本消息（拼接分片；处理 ping/pong）。
fn ws_read_text(s: &mut TcpStream) -> std::result::Result<Option<String>, String> {
    let mut out: Vec<u8> = Vec::new();
    loop {
        let h = read_exact_n(s, 2)?;
        let fin = h[0] & 0x80 != 0;
        let opcode = h[0] & 0x0f;
        let masked = h[1] & 0x80 != 0;
        let mut len = (h[1] & 0x7f) as usize;
        if len == 126 {
            let b = read_exact_n(s, 2)?;
            len = u16::from_be_bytes([b[0], b[1]]) as usize;
        } else if len == 127 {
            let b = read_exact_n(s, 8)?;
            let mut a = [0u8; 8];
            a.copy_from_slice(&b);
            len = u64::from_be_bytes(a) as usize;
        }
        let mask = if masked {
            Some(read_exact_n(s, 4)?)
        } else {
            None
        };
        let mut payload = read_exact_n(s, len)?;
        if let Some(mask) = &mask {
            for (i, b) in payload.iter_mut().enumerate() {
                *b ^= mask[i % 4];
            }
        }
        match opcode {
            0x1 | 0x0 => {
                out.extend_from_slice(&payload);
                if fin {
                    return Ok(Some(String::from_utf8_lossy(&out).to_string()));
                }
            }
            0x8 => return Ok(None), // close
            0x9 => {
                // ping → pong（带 mask）
                let mut frame = vec![0x8a];
                let len = payload.len();
                frame.push(0x80 | len.min(125) as u8);
                let mask = [1u8, 2, 3, 4];
                frame.extend_from_slice(&mask);
                for (i, b) in payload.iter().take(125).enumerate() {
                    frame.push(b ^ mask[i % 4]);
                }
                let _ = s.write_all(&frame);
            }
            _ => {} // pong / binary 忽略
        }
    }
}

/// 发一条 CDP 命令并等对应 id 的响应。
fn cdp_call(
    s: &mut TcpStream,
    id: u64,
    method: &str,
    params: Value,
) -> std::result::Result<Value, String> {
    let msg = json!({"id": id, "method": method, "params": params});
    ws_write_text(s, &msg.to_string())?;
    for _ in 0..50 {
        let Some(text) = ws_read_text(s)? else {
            return Err("CDP 连接已关闭".into());
        };
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("CDP 响应非法：{e}"))?;
        if v.get("id").and_then(Value::as_u64) == Some(id) {
            if let Some(err) = v.get("error") {
                return Err(format!("CDP 命令失败：{err}"));
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }
    Err("CDP 响应超时".into())
}

// ───────────────────────── Cookie 解析 / 过滤 ─────────────────────────

#[derive(Debug, Clone, Deserialize)]
struct CdpCookie {
    name: String,
    value: String,
    #[serde(default)]
    domain: String,
    #[serde(default = "default_cookie_path")]
    path: String,
}

fn default_cookie_path() -> String {
    "/".to_string()
}

/// 从 `result.cookies` 解析 Cookie 列表。
fn parse_cookies(result: &Value) -> Vec<CdpCookie> {
    result
        .get("cookies")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| serde_json::from_value(v.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// 把 Cookie 过滤/去重成浏览器登录用的一行 Cookie 串；缺少必需键返回 None。
fn format_cookie_header(cookies: &[CdpCookie], kind: DriveKind) -> Option<String> {
    use std::collections::HashMap;
    // 同名 Cookie 选「域更具体」的（例如 pan.baidu.com 优于 .baidu.com），空值忽略
    let mut best: HashMap<String, (i32, String, String)> = HashMap::new();
    for c in cookies {
        if !cookie_domain_matches(kind, &c.domain) || c.name.is_empty() || c.value.is_empty() {
            continue;
        }
        let score = match kind {
            DriveKind::Baidu => {
                let d = c.domain.trim_start_matches('.');
                if d.starts_with("pan.baidu.com") {
                    30
                } else if d.starts_with("passport.baidu.com") {
                    20
                } else {
                    10
                }
            }
            DriveKind::Quark => {
                let d = c.domain.trim_start_matches('.');
                if d.starts_with("pan.quark.cn") {
                    30
                } else if d.starts_with("uop.quark.cn") {
                    20
                } else {
                    10
                }
            }
            _ => 10,
        };
        match best.get(&c.name) {
            Some((old, _, _)) if *old >= score => {}
            _ => {
                best.insert(c.name.clone(), (score, c.value.clone(), c.domain.clone()));
            }
        }
    }
    let required = required_cookie_keys(kind);
    for k in required {
        // 百度登录态可能是 BDUSS 或新版 BDUSS_BFESS（适配器两者等价），任一即可
        let alt_ok = matches!(kind, DriveKind::Baidu)
            && *k == "BDUSS"
            && best.contains_key("BDUSS_BFESS");
        if !best.contains_key(*k) && !alt_ok {
            return None;
        }
    }
    // 百度：只有 pan 域 STOKEN 才带写权限；passport 域的 64 字符 STOKEN 只能只读。
    // 这一步是「浏览器登录成功但导入后只读」的根因修复：不能一凑齐 BDUSS+STOKEN 就返回，
    // 否则会在 pan 会话建立前把 passport 域 STOKEN 抓走。
    if matches!(kind, DriveKind::Baidu) {
        let pan = best
            .get("STOKEN")
            .map(|(score, _, _)| *score >= 30)
            .unwrap_or(false);
        if !pan {
            return None;
        }
    }
    if matches!(kind, DriveKind::Baidu) {
        if let Some((score, v, dom)) = best.get("STOKEN") {
            wp_core::log_info!(
                "界面",
                "内置登录窗口：百度 STOKEN 域={dom} 评分={score} 长度={}",
                v.len()
            );
        }
    }
    let mut parts: Vec<String> = best.iter().map(|(k, (_, v, _))| format!("{k}={v}")).collect();
    parts.sort();
    Some(parts.join("; "))
}

/// 若调试端口上已有登录后的必需 Cookie，返回 Cookie 串。
fn fetch_cookies(ws_url: &str) -> std::result::Result<Vec<CdpCookie>, String> {
    let mut s = ws_connect(ws_url)?;
    let result = cdp_call(&mut s, 1, "Network.getAllCookies", json!({}))?;
    Ok(parse_cookies(&result))
}

fn poll_cookies(ws_url: &str, kind: DriveKind) -> std::result::Result<Option<String>, String> {
    let cookies = fetch_cookies(ws_url)?;
    Ok(format_cookie_header(&cookies, kind))
}

/// 迅雷网页登录态在 localStorage（`credentials_<clientId>` + `captcha_<clientId>`），
/// 不在 Cookie 里；这里用 CDP Runtime.evaluate 读取当前页面 localStorage，返回整段 JSON。
fn poll_xunlei_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    const CLIENT_ID: &str = "Xqp0kJBXWhwaTpB6";
    let mut s = ws_connect(ws_url)?;
    let expr = r#"(function(){try{
      var out={};
      for(var i=0;i<localStorage.length;i++){
        var k=localStorage.key(i);
        if(k&&(k.indexOf('credentials_')===0||k.indexOf('captcha_')===0)){
          out[k]=localStorage.getItem(k);
        }
      }
      out['__cookies']=document.cookie;
      return JSON.stringify(out);
    }catch(e){return '';}})()"#;
    let result = cdp_call(
        &mut s,
        1,
        "Runtime.evaluate",
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
    )?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if value.is_empty() {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(value) else {
        return Ok(None);
    };
    let prefix = format!("credentials_{CLIENT_ID}");
    let ready = v
        .as_object()
        .map(|m| {
            m.iter().any(|(k, cv)| {
                k.starts_with(&prefix)
                    && cv.as_str().is_some_and(|text| {
                        serde_json::from_str::<Value>(text)
                            .ok()
                            .is_some_and(|inner| {
                                inner.get("access_token").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
                                    || inner
                                        .get("refresh_token")
                                        .and_then(Value::as_str)
                                        .is_some_and(|s| !s.is_empty())
                            })
                    })
            })
        })
        .unwrap_or(false);
    if !ready {
        return Ok(None);
    }
    Ok(Some(value.to_string()))
}

/// 联通云盘网页登录态在 localStorage（`wocloudinfo` = base64(JSON 字符串(JSON 对象))、
/// `deviceId`）与 Cookie（`WoCloud-Web-Token`）里；用 CDP Runtime.evaluate 读取并返回
/// `{"wocloudinfo": "...", "deviceId": "...", "__cookies": "..."}`，交给适配器 `login_cookie` 解析。
///
/// 就绪判定放在 JS 里做（避免 Rust 侧重复实现 base64/多层 JSON 解码）：
/// * `wocloudinfo` 解码后 `user.token` 非空且 `user.userInfo.userId` 非空；或
/// * `WoCloud-Web-Token` Cookie 非空且 URL 解码（去引号）后是 UUID。
/// 未就绪返回空串（Rust 侧视为 None，继续轮询）。
fn poll_unicom_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    let mut s = ws_connect(ws_url)?;
    let expr = r#"(function(){try{
      var raw = '';
      try { raw = localStorage.getItem('wocloudinfo') || ''; } catch(e) { raw = ''; }
      var obj = null;
      function tryParse(text){
        var cands = [];
        try { var d = atob(text); if (d) cands.push(d); } catch(e) {}
        cands.push(text);
        for (var c = 0; c < cands.length; c++) {
          var v = cands[c];
          try {
            for (var i = 0; i < 5; i++) {
              if (typeof v === 'string' && (v[0] === '{' || v[0] === '"' || v[0] === '[')) {
                v = JSON.parse(v);
              } else { break; }
            }
            if (v && typeof v === 'object') { return v; }
          } catch(e) {}
        }
        return null;
      }
      if (raw) { obj = tryParse(raw); }
      var token = '';
      var userId = '';
      try {
        if (obj && obj.user) {
          token = obj.user.token || '';
          if (obj.user.userInfo) { userId = obj.user.userInfo.userId || ''; }
        }
      } catch(e) { token = ''; userId = ''; }
      var cookies = '';
      try { cookies = document.cookie || ''; } catch(e) { cookies = ''; }
      var cookieTok = '';
      try {
        var m = cookies.match(/(?:^|;\s*)WoCloud-Web-Token=([^;]+)/);
        if (m) {
          var decoded = '';
          try { decoded = decodeURIComponent(m[1]); } catch(e) { decoded = m[1]; }
          cookieTok = decoded.replace(/^"+|"+$/g, '').trim();
        }
      } catch(e) { cookieTok = ''; }
      var uuidRe = /^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$/;
      var ready = (!!token && !!userId) || uuidRe.test(cookieTok);
      if (!ready) { return ''; }
      var deviceId = '';
      try { deviceId = localStorage.getItem('deviceId') || ''; } catch(e) { deviceId = ''; }
      return JSON.stringify({wocloudinfo: raw, deviceId: deviceId, __cookies: cookies});
    }catch(e){return '';}})()"#;
    let result = cdp_call(
        &mut s,
        1,
        "Runtime.evaluate",
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
    )?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if value.is_empty() {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(value) else {
        return Ok(None);
    };
    if !v.is_object() {
        return Ok(None);
    }
    Ok(Some(value.to_string()))
}

/// 阿里云盘网页登录态采集：业务接口用 `Authorization: Bearer <access_token>`（**不是 Cookie**）。
///
/// 登录成功后网页把 token 写入 `localStorage.token`（JSON：`access_token` / `refresh_token` /
/// `token_type` / `user_id` / `default_drive_id` / `nick_name` / `user_name` / `device_id`）。
/// 这里同时读取 localStorage 与 `document.cookie`（`cna` → `x-device-id`、`ADRIVE_UID`），
/// 返回浏览器回传 JSON，交给适配器 `login_cookie` 解析。
///
/// 就绪判定：`localStorage.token` 存在且含非空 `access_token`；未就绪返回空串，Rust 侧继续轮询。
fn poll_alipan_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    let mut s = ws_connect(ws_url)?;
    let expr = r#"(function(){try{
      var raw = '';
      try { raw = localStorage.getItem('token') || localStorage.token || ''; } catch(e) { raw = ''; }
      if (!raw) { return ''; }
      var t = null;
      try { t = JSON.parse(raw); } catch(e) { return ''; }
      if (!t || !t.access_token) { return ''; }
      var cookies = '';
      try { cookies = document.cookie || ''; } catch(e) { cookies = ''; }
      function getCookie(name){
        var m = cookies.match(new RegExp('(?:^|;\s*)' + name + '=([^;]*)'));
        return m ? m[1] : '';
      }
      function dec(v){ try { return decodeURIComponent(v); } catch(e) { return v; } }
      var out = {
        access_token: t.access_token,
        refresh_token: t.refresh_token || '',
        token_type: t.token_type || 'Bearer',
        device_id: t.device_id || dec(getCookie('cna')) || '',
        user_id: t.user_id || '',
        drive_id: t.default_drive_id || '',
        backup_drive_id: t.default_sbox_drive_id || '',
        nick_name: t.nick_name || '',
        user_name: t.user_name || '',
        cookies: cookies
      };
      return JSON.stringify(out);
    }catch(e){return '';}})()"#;
    let result = cdp_call(
        &mut s,
        1,
        "Runtime.evaluate",
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
    )?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if value.is_empty() {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(value) else {
        return Ok(None);
    };
    if !v.is_object() {
        return Ok(None);
    }
    Ok(Some(value.to_string()))
}

/// OneDrive 网页登录态采集：在页面内用 WebCrypto 解出 MSAL.js v5 的加密令牌缓存。
///
/// 网页版登录后 `localStorage` 里是 `msal.3|…|accesstoken|…` 条目（`{id,nonce,data}`），
/// 加密密钥在非 HttpOnly cookie `msal.cache.encryption`（`{id,key}`，key=base64url 原始 32 字节）：
/// HKDF-SHA256(baseKey, salt=nonce, info=clientId) → AES-256-GCM（12 字节全零 IV）解密 `data`。
/// 同时取：
/// * Graph `access_token`（key 含 `graph.microsoft.com`）→ `graph.microsoft.com/v1.0`；
/// * `onedrive_implicit.access`（EwAo…）→ 回收站 `_api/v2.1`；
/// * `refresh_token`（M.…）→ 两份令牌的续期。
///
/// 就绪判定：Graph access_token 与 refresh_token 都存在 → 返回登录回传 JSON；否则空串（继续轮询）。
/// 页面不在 onedrive.live.com（/login、2FA 标签页）或尚未登录时返回空串。
fn poll_onedrive_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    let mut s = ws_connect(ws_url)?;
    let expr = r#"(function(){try{
      var encRaw = "";
      var cparts = (document.cookie || "").split("; ");
      for (var i = 0; i < cparts.length; i++) {
        if (cparts[i].indexOf("msal.cache.encryption=") === 0) {
          encRaw = decodeURIComponent(cparts[i].substring("msal.cache.encryption=".length));
        }
      }
      if (!encRaw) { return ""; }
      var enc = JSON.parse(encRaw);
      if (!enc || !enc.key || !enc.id) { return ""; }
      function b64u(v) {
        var t = String(v).replace(/-/g, "+").replace(/_/g, "/");
        while (t.length % 4) { t += "="; }
        var bin = atob(t);
        var arr = new Uint8Array(bin.length);
        for (var j = 0; j < bin.length; j++) { arr[j] = bin.charCodeAt(j); }
        return arr;
      }
      var accKey = "", impKey = "", refKey = "";
      for (var i = 0; i < localStorage.length; i++) {
        var k = localStorage.key(i);
        if (k.indexOf("msal.3|") !== 0) { continue; }
        if (k.indexOf("|accesstoken|") >= 0 && k.indexOf("graph.microsoft.com") >= 0) { accKey = k; }
        if (k.indexOf("|accesstoken|") >= 0 && k.indexOf("onedrive_implicit.access") >= 0) { impKey = k; }
        if (k.indexOf("|refreshtoken|") >= 0) { refKey = k; }
      }
      if (!accKey || !refKey) { return ""; }
      return (async function(){
        var CLIENT = "865367a6-9c28-4844-88ce-259d34dbabae";
        var baseKey = await crypto.subtle.importKey("raw", b64u(enc.key), {name:"HKDF"}, false, ["deriveKey"]);
        async function dec(k) {
          var o = JSON.parse(localStorage.getItem(k) || "null");
          if (!o || typeof o !== "object") { throw new Error("bad entry"); }
          if (!o.data || !o.nonce) { return o; }
          if (o.id && o.id !== enc.id) { throw new Error("cache id mismatch"); }
          var nonce = b64u(o.nonce);
          var ctx = k.indexOf(CLIENT) >= 0 ? CLIENT : "";
          var dk = await crypto.subtle.deriveKey(
            {name:"HKDF", salt:nonce, hash:"SHA-256", info:new TextEncoder().encode(ctx)},
            baseKey, {name:"AES-GCM", length:256}, false, ["decrypt"]);
          var pt = await crypto.subtle.decrypt({name:"AES-GCM", iv:new Uint8Array(12)}, dk, b64u(o.data));
          return JSON.parse(new TextDecoder().decode(pt));
        }
        var a = await dec(accKey);
        var r = await dec(refKey);
        var im = impKey ? await dec(impKey) : null;
        if (!a || !a.secret || !r || !r.secret) { return ""; }
        return JSON.stringify({
          access_token: a.secret,
          refresh_token: r.secret,
          onedrive_token: (im && im.secret) || "",
          graph_expires_on: a.expiresOn || 0,
          onedrive_expires_on: (im && im.expiresOn) || 0,
          account_id: a.homeAccountId || "",
          client_id: a.clientId || CLIENT
        });
      })();
    }catch(e){ return ""; }})()"#;
    let result = cdp_call(
        &mut s,
        1,
        "Runtime.evaluate",
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
    )?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if value.is_empty() {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(value) else {
        return Ok(None);
    };
    let has_acc = v
        .get("access_token")
        .and_then(Value::as_str)
        .map(|x| !x.is_empty())
        .unwrap_or(false);
    let has_ref = v
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(|x| !x.is_empty())
        .unwrap_or(false);
    if has_acc && has_ref {
        Ok(Some(value.to_string()))
    } else {
        Ok(None)
    }
}

/// OneDrive 专用 target 选择：优先 `onedrive.live.com` 的**已登录应用页**（不是 /login）；
/// 只有登录页 / 2FA 标签页时退回任意页面（此时轮询解不出令牌，继续等用户完成登录）。
fn wait_onedrive_target(
    port: u16,
    timeout: Duration,
) -> std::result::Result<(String, String), String> {
    let start = Instant::now();
    let mut last_err = String::new();
    while start.elapsed() < timeout {
        match cdp_http_json(port, "/json/list") {
            Ok(Value::Array(list)) => {
                let mut fallback: Option<(String, String)> = None;
                for t in list {
                    let ty = t.get("type").and_then(Value::as_str).unwrap_or("");
                    let ws = t
                        .get("webSocketDebuggerUrl")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if ty != "page" || ws.is_empty() {
                        continue;
                    }
                    let url = t
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if url.contains("onedrive.live.com") && !url.contains("/login") {
                        return Ok((url, ws.to_string()));
                    }
                    if fallback.is_none() {
                        fallback = Some((url, ws.to_string()));
                    }
                }
                if let Some(f) = fallback {
                    return Ok(f);
                }
                last_err = "调试端口暂无页面 target".into();
            }
            Ok(_) => last_err = "调试端口返回非页面列表".into(),
            Err(e) => last_err = e,
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(format!("等待浏览器调试端口超时：{last_err}"))
}

/// 移动云盘网页登录态采集：cookie `authorization`（非 HttpOnly，`document.cookie` 可读）
/// 是业务接口唯一必需凭证；同时带回 `auth_token` / `skey` / `ud_id` / 手机号（由
/// `ORCHES-I-ACCOUNT-ENCRYPT` base64 解出）/ 展示名，交给适配器 `login_cookie` 解析。
///
/// 就绪判定：`authorization` 以 `Basic ` 开头（未就绪返回空串，Rust 侧继续轮询）。
fn poll_yidong_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    let mut s = ws_connect(ws_url)?;
    let expr = r#"(function(){try{
      var cookies = '';
      try { cookies = document.cookie || ''; } catch(e) { cookies = ''; }
      function getCookie(name){
        var m = cookies.match(new RegExp('(?:^|;\\s*)' + name + '=([^;]*)'));
        return m ? m[1] : '';
      }
      function dec(v){ try { return decodeURIComponent(v); } catch(e) { return v; } }
      function unq(v){ return String(v || '').replace(/^"+|"+$/g, ''); }
      var auth = unq(dec(getCookie('authorization')));
      if (!/^Basic\s+/i.test(auth)) { return ''; }
      var out = {
        authorization: auth,
        auth_token: unq(dec(getCookie('auth_token'))),
        skey: dec(getCookie('skey')),
        ud_id: dec(getCookie('ud_id')),
        cookies: cookies
      };
      var enc = dec(getCookie('ORCHES-I-ACCOUNT-ENCRYPT'));
      if (enc) { try { var phone = atob(enc); if (/^\d+$/.test(phone)) { out.account = phone; } } catch(e) {} }
      var simp = dec(getCookie('ORCHES-I-ACCOUNT-SIMPLIFY'));
      if (simp) { out.simplify = unq(simp); }
      var ui = dec(getCookie('userInfo'));
      if (ui) {
        try { var pc = JSON.parse(ui); if (pc && pc.extMsg && pc.extMsg.provCode) { out.prov_code = pc.extMsg.provCode; } } catch(e) {}
      }
      return JSON.stringify(out);
    }catch(e){return '';}})()"#;
    let result = cdp_call(
        &mut s,
        1,
        "Runtime.evaluate",
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
    )?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if value.is_empty() {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(value) else {
        return Ok(None);
    };
    if !v.is_object() {
        return Ok(None);
    }
    Ok(Some(value.to_string()))
}

/// 小飞机网盘网页登录态采集：localStorage `disk-pc-vuex` 的 `common.appToken`
/// （**不是 Cookie**；页面 `document.cookie` 为空也能登录）。
///
/// 就绪判定：`appToken` 非空（未就绪返回空串，Rust 侧继续轮询）。同时带回 `uuid`
/// 与原始 `cookies`；适配器 `login_cookie` 解析 JSON 后还会调账号接口校准用户信息。
/// 为兼容验收钩子（`WP_LOGIN_TEST_COOKIES=1` 注入 Cookie），localStorage 无值时回退读 Cookie。
fn poll_feijipan_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    let mut s = ws_connect(ws_url)?;
    let expr = r#"(function(){try{
      var token = '';
      var uuid = '';
      try {
        var raw = localStorage.getItem('disk-pc-vuex') || '';
        if (raw) {
          var st = JSON.parse(raw);
          var c = (st && st.common) || {};
          token = c.appToken || '';
          uuid = c.uuid || '';
        }
      } catch(e) { token = ''; }
      var cookies = '';
      try { cookies = document.cookie || ''; } catch(e) { cookies = ''; }
      if (!token) {
        var m = cookies.match(/(?:^|;\s*)appToken=([^;]*)/);
        if (m) { try { token = decodeURIComponent(m[1]); } catch(e) { token = m[1]; } }
      }
      if (!token) { return ''; }
      return JSON.stringify({appToken: token, uuid: uuid, cookies: cookies});
    }catch(e){return '';}})()"#;
    let result = cdp_call(
        &mut s,
        1,
        "Runtime.evaluate",
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
    )?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if value.is_empty() {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(value) else {
        return Ok(None);
    };
    if !v.is_object() {
        return Ok(None);
    }
    Ok(Some(value.to_string()))
}

/// PikPak 网页登录态采集：凭据在 `localStorage["credentials_YUMx5nI8ZU8Ap8pm"]`
/// （`{token_type, access_token, refresh_token, expires_in, sub, expires_at}`），
/// 设备标识在 `localStorage["deviceid"]`（`wdi10.<32位hex>xxxx…`）。
/// 用 CDP `Runtime.evaluate` 读取并返回 `{"credentials": {...}, "deviceid": "...", "cookies": "..."}`
/// 交给适配器 `login_cookie` 解析（会按 `sub` 回填用户 ID、把设备 uuid 用于验证码签名）。
///
/// 就绪判定放在 JS 里做：`credentials` 能解析且含 `access_token` 或 `refresh_token`；
/// 未就绪返回空串（Rust 侧视为 None，继续轮询）。
fn poll_pikpak_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    let mut s = ws_connect(ws_url)?;
    let expr = r#"(function(){try{
      var raw = '';
      try { raw = localStorage.getItem('credentials_YUMx5nI8ZU8Ap8pm') || ''; } catch(e) { raw = ''; }
      var obj = null;
      try { obj = raw ? JSON.parse(raw) : null; } catch(e) { obj = null; }
      if (!obj || typeof obj !== 'object') {
        // 兼容被包了一层 JSON 字符串的情况
        try { if (typeof obj === 'string') { obj = JSON.parse(obj); } } catch(e) { obj = null; }
      }
      if (!obj || !(obj.access_token || obj.refresh_token)) { return ''; }
      var deviceid = '';
      try { deviceid = localStorage.getItem('deviceid') || ''; } catch(e) { deviceid = ''; }
      var cookies = '';
      try { cookies = document.cookie || ''; } catch(e) { cookies = ''; }
      return JSON.stringify({credentials: obj, deviceid: deviceid, cookies: cookies});
    }catch(e){return '';}})()"#;
    let result = cdp_call(
        &mut s,
        1,
        "Runtime.evaluate",
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
    )?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if value.is_empty() {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(value) else {
        return Ok(None);
    };
    if !v.is_object() {
        return Ok(None);
    }
    Ok(Some(value.to_string()))
}

/// 谷歌云盘：读取 `google.com` 域下**全部** Cookie（含 HttpOnly 的 HSID/SSID 等，故用 CDP
/// `Network.getAllCookies` 而非 `document.cookie`），返回 JSON 串
/// `{"cookies":[{name,value,domain,path}],"href":"...","source":"browser"}`，交给适配器
/// `login_cookie` 解析。
///
/// 就绪判定：页面已回到 `drive.google.com`（Google 登录完成后会跳回网盘），且 Cookie
/// 同时具备 `SAPISID` 系（算 SAPISIDHASH）与 `SID` 系（会话）。注意登录中途
/// `accounts.google.com` 也会种 SID/APISID/SAPISID，所以必须以**页面 URL 回到 drive 域**为准，
/// 不能只凭 Cookie 齐全就提前抓走半成品登录态。验收模式注入的 `wp_acceptance_*` 值可放行。
fn poll_gdrive_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    let mut s = ws_connect(ws_url)?;
    let expr = r#"(function(){try{return JSON.stringify({href: location.href, title: document.title});}catch(e){return '';}})()"#;
    let result = cdp_call(
        &mut s,
        1,
        "Runtime.evaluate",
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
    )?;
    let page_json = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let href = serde_json::from_str::<Value>(page_json)
        .ok()
        .and_then(|v| {
            v.get("href")
                .and_then(Value::as_str)
                .map(|s| s.to_string())
        })
        .unwrap_or_default();
    drop(s);
    let cookies = fetch_cookies(ws_url)?;
    let mine: Vec<&CdpCookie> = cookies
        .iter()
        .filter(|c| {
            cookie_domain_matches(DriveKind::Gdrive, &c.domain)
                && !c.name.is_empty()
                && !c.value.is_empty()
        })
        .collect();
    let has = |names: &[&str]| mine.iter().any(|c| names.contains(&c.name.as_str()));
    let has_papisid = has(&["SAPISID", "__Secure-1PAPISID", "__Secure-3PAPISID"]);
    let has_sid = has(&["SID", "__Secure-1PSID", "__Secure-3PSID"]);
    let test_injected = mine.iter().any(|c| c.value.starts_with("wp_acceptance"));
    let on_drive = href.starts_with("https://drive.google.com/")
        || href.starts_with("https://drive.google.com/drive");
    if !(has_papisid && has_sid && (on_drive || test_injected)) {
        return Ok(None);
    }
    let arr: Vec<Value> = mine
        .iter()
        .map(|c| {
            json!({
                "name": c.name,
                "value": c.value,
                "domain": c.domain,
                "path": c.path
            })
        })
        .collect();
    Ok(Some(
        json!({"cookies": arr, "href": href, "source": "browser"}).to_string(),
    ))
}

/// 123云盘网页登录态采集：登录成功后 `authorToken`（Bearer JWT）与 `LoginUuid` 存在
/// **localStorage**（不是 Cookie）；`sso-token` Cookie 可作兜底。
///
/// 就绪判定：localStorage 有 `authorToken`（或 `accessToken`/`sso-token` Cookie），且页面已离开
/// `/centerlogin`（登录成功后自动跳回 yun.123pan.cn）。未就绪返回空串，Rust 侧继续轮询。
fn poll_pan123_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    let mut s = ws_connect(ws_url)?;
    let expr = r#"(function(){try{
      var token = '';
      var uuid = '';
      try { token = localStorage.getItem('authorToken') || localStorage.getItem('accessToken') || ''; } catch(e) { token = ''; }
      try { uuid = localStorage.getItem('LoginUuid') || ''; } catch(e) { uuid = ''; }
      var cookies = '';
      try { cookies = document.cookie || ''; } catch(e) { cookies = ''; }
      if (!token) {
        var m = cookies.match(/(?:^|;\s*)sso-token=([^;]*)/);
        if (m) { try { token = decodeURIComponent(m[1]); } catch(e) { token = m[1]; } }
      }
      token = String(token || '').replace(/^"+|"+$/g, '');
      if (token.length < 20) { return ''; }
      var path = '';
      try { path = String(location.pathname || ''); } catch(e) { path = ''; }
      if (path.indexOf('centerlogin') >= 0 || path.indexOf('/login') === 0) { return ''; }
      var name = '';
      try { name = localStorage.getItem('nickName') || localStorage.getItem('username') || ''; } catch(e) { name = ''; }
      name = String(name || '').replace(/^"+|"+$/g, '');
      return JSON.stringify({authorToken: token, LoginUuid: uuid, cookies: cookies, nickName: name});
    }catch(e){return '';}})()"#;
    let result = cdp_call(
        &mut s,
        1,
        "Runtime.evaluate",
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
    )?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if value.is_empty() {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(value) else {
        return Ok(None);
    };
    if !v.is_object() {
        return Ok(None);
    }
    Ok(Some(value.to_string()))
}

/// 腾讯微云：登录态全在 `.weiyun.com` 域的 Cookie 里（微信 OpenID 登录：`wyctoken`、
/// `wy_uf=2`、`weiyun_wx_openid`、`uid_key`、`weiyun_wx_access_token`…；QQ 登录：`skey`/`p_skey`）。
///
/// 就绪判定：拿到 `wyctoken` 且至少有一个身份凭证 Cookie。返回 `{"source":"weiyun","cookie":"..."}`，
/// 由适配器 `parse_login_input` 解析（不打印 Cookie 值）。
fn poll_weiyun_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    use std::collections::HashMap;
    let cookies = fetch_cookies(ws_url)?;
    // 同名 Cookie 取域更具体的（www.weiyun.com > .weiyun.com）
    let mut best: HashMap<String, (i32, String)> = HashMap::new();
    for c in &cookies {
        if !cookie_domain_matches(DriveKind::Weiyun, &c.domain) || c.name.is_empty() || c.value.is_empty() {
            continue;
        }
        let d = c.domain.trim_start_matches('.').to_ascii_lowercase();
        let score = if d == "www.weiyun.com" {
            30
        } else if d.ends_with("weiyun.com") {
            20
        } else {
            10
        };
        match best.get(&c.name) {
            Some((old, _)) if *old >= score => {}
            _ => {
                best.insert(c.name.clone(), (score, c.value.clone()));
            }
        }
    }
    let has = |n: &str| best.get(n).map(|(_, v)| !v.is_empty()).unwrap_or(false);
    let ticket = has("wyctoken");
    let identity = has("weiyun_wx_openid")
        || has("openid")
        || has("weiyun_wx_access_token")
        || has("access_token")
        || has("p_skey")
        || has("skey");
    if !(ticket && identity) {
        return Ok(None);
    }
    let mut names: Vec<&String> = best.keys().collect();
    names.sort();
    let cookie_line = names
        .iter()
        .map(|n| {
            format!(
                "{n}={}",
                best.get(*n).map(|(_, v)| v.as_str()).unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let uin = best
        .get("uin")
        .or_else(|| best.get("uid"))
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    // 只回传结构化 JSON；cookie 值由适配器写入本地会话文件，日志不落 Cookie。
    Ok(Some(
        json!({"source": "weiyun", "cookie": cookie_line, "uin": uin}).to_string(),
    ))
}

/// Mega 网页登录态采集：登录成功后 `localStorage` 持有
/// `sid`（会话 id）、`k`（账户主密钥，4 个 u32 的 JSON 文本）、`handle`（用户 handle）。
/// 业务接口用 sid，文件树用 k 解密——两者缺一不可。
///
/// 就绪判定：`sid` 长度 ≥ 20 且 `k` 非空；未就绪返回空串继续轮询。
/// 兜底：若 localStorage 不可用（如验收模式注入 Cookie），尝试同名 Cookie。
fn poll_mega_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    let mut s = ws_connect(ws_url)?;
    let expr = r#"(function(){try{
      var sid = '', k = '', handle = '';
      try {
        sid = localStorage.getItem('sid') || '';
        k = localStorage.getItem('k') || '';
        handle = localStorage.getItem('handle') || '';
      } catch (e) {}
      if (!sid || !k) {
        try {
          var c = document.cookie || '';
          function gc(n) {
            var m = c.match(new RegExp('(?:^|;\\s*)' + n + '=([^;]*)'));
            return m ? decodeURIComponent(m[1]) : '';
          }
          if (!sid) { sid = gc('sid'); }
          if (!k) { k = gc('k'); }
          if (!handle) { handle = gc('handle'); }
        } catch (e) {}
      }
      sid = String(sid || '').trim();
      k = String(k || '').trim();
      handle = String(handle || '').trim();
      if (sid.length < 20 || !k) { return ''; }
      return JSON.stringify({sid: sid, k: k, handle: handle});
    }catch(e){return '';}})()"#;
    let result = cdp_call(
        &mut s,
        1,
        "Runtime.evaluate",
        json!({"expression": expr, "returnByValue": true, "awaitPromise": true}),
    )?;
    let value = result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if value.is_empty() {
        return Ok(None);
    }
    let Ok(v) = serde_json::from_str::<Value>(value) else {
        return Ok(None);
    };
    if !mega_session_ready(&v) {
        return Ok(None);
    }
    Ok(Some(value.to_string()))
}

/// Mega 采集结果就绪判断（纯函数，便于单测）：sid 足够长且 k 非空。
fn mega_session_ready(v: &Value) -> bool {
    let sid = v.get("sid").and_then(Value::as_str).unwrap_or("").trim();
    let k = match v.get("k") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Array(_)) => "array".to_string(),
        _ => String::new(),
    };
    sid.len() >= 20 && !k.is_empty()
}

/// 百度补偿导航策略：**只在登录已发生（有 BDUSS）但还缺 pan 域 STOKEN 时**导航，
/// 且总次数有上限。登录前绝不能导航——会把用户正在填的短信/密码表单刷掉。
/// 天翼云盘网页登录态采集：`COOKIE_LOGIN_USER` / `JSESSIONID` 都是 **HttpOnly**，
/// `document.cookie` 读不到，因此走 `Network.getAllCookies`（与 `poll_cookies` 同一路径）；
/// 这里显式包一层，便于日志与后续扩展。
fn poll_tianyi_credentials(ws_url: &str) -> std::result::Result<Option<String>, String> {
    poll_cookies(ws_url, DriveKind::Tianyi)
}

fn should_nudge_pan(cookies: &[CdpCookie], nudges_done: u32) -> bool {
    if nudges_done >= 5 {
        return false;
    }
    let has_bduss = cookies
        .iter()
        .any(|c| c.name == "BDUSS" && !c.value.is_empty());
    let has_pan_stoken = cookies.iter().any(|c| {
        c.name == "STOKEN"
            && !c.value.is_empty()
            && c.domain
                .trim_start_matches('.')
                .starts_with("pan.baidu.com")
    });
    has_bduss && !has_pan_stoken
}

/// 等调试端口出现页面 target，返回 (页面 URL, webSocketDebuggerUrl)。
fn wait_page_target(port: u16, timeout: Duration) -> std::result::Result<(String, String), String> {
    let start = Instant::now();
    let mut last_err = String::new();
    while start.elapsed() < timeout {
        match cdp_http_json(port, "/json/list") {
            Ok(Value::Array(list)) => {
                for t in list {
                    let ty = t.get("type").and_then(Value::as_str).unwrap_or("");
                    let ws = t
                        .get("webSocketDebuggerUrl")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if ty == "page" && !ws.is_empty() {
                        return Ok((
                            t.get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            ws.to_string(),
                        ));
                    }
                }
                last_err = "调试端口暂无页面 target".into();
            }
            Ok(_) => last_err = "调试端口返回非页面列表".into(),
            Err(e) => last_err = e,
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Err(format!("等待浏览器调试端口超时：{last_err}"))
}

// ───────────────────────── 对外入口 ─────────────────────────

/// 在后台线程里运行一次浏览器登录（由 GUI 调用）。
///
/// 流程：启动浏览器 → 等 CDP 端口 → 每 2 秒查一次 Cookie → 必需键齐全后回调 Cookies → 关闭浏览器。
pub fn run(kind: DriveKind, drive_id: &str, data_root: &Path, cancel: Arc<AtomicBool>, sink: Sink) {
    run_with_mode(
        kind,
        drive_id,
        data_root,
        cancel,
        sink,
        XunleiLoginMode::default(),
    );
}

/// 同 [`run`]，但可为迅雷指定要自动定位的登录方式（手机/账号密码/微信/QQ/扫码）。
pub fn run_with_mode(
    kind: DriveKind,
    drive_id: &str,
    data_root: &Path,
    cancel: Arc<AtomicBool>,
    sink: Sink,
    xunlei_mode: XunleiLoginMode,
) {
    let Some(browser) = find_browser() else {
        sink(BrowserLoginEvent::Failed(
            "找不到内置登录内核（程序目录下的「登录内核」）。请使用完整绿色版/安装包重新解压；也可改用「Cookie」标签手动导入。"
                .into(),
        ));
        return;
    };
    let port = free_port();
    let profile = data_root
        .join("浏览器登录")
        .join(format!("{}-{}", drive_id, now_secs()));
    if let Err(e) = std::fs::create_dir_all(&profile) {
        sink(BrowserLoginEvent::Failed(format!(
            "创建临时浏览器配置失败：{e}"
        )));
        return;
    }
    // 注册「正在登录」，供主程序退出时取消/清理
    if let Ok(mut g) = ACTIVE_LOGIN.lock() {
        *g = Some(ActiveLogin {
            profile: profile.clone(),
            cancel: cancel.clone(),
        });
    }
    let _active_guard = ActiveGuard {
        profile: profile.clone(),
    };

    let mut child = match Command::new(&browser)
        .args([
            format!("--remote-debugging-port={port}"),
            format!("--user-data-dir={}", profile.display()),
            "--no-first-run".to_string(),
            "--no-default-browser-check".to_string(),
            "--disable-sync".to_string(),
            "--disable-background-networking".to_string(),
            "--password-store=basic".to_string(),
            "--disable-dev-shm-usage".to_string(),
            // 登录页在 1024x768 下更好操作（短信弹层不用横向滚动）
            "--window-size=1024,768".to_string(),
            // 只显示登录页本身：app 窗口没有标签栏/地址栏/书签栏/菜单
            format!("--app={}", login_url(kind)),
            // 登录用不到的 Chromium 组件一律关掉（少进程、少界面、少联网）
            "--disable-extensions".to_string(),
            "--disable-component-update".to_string(),
            "--disable-breakpad".to_string(),
            "--disable-crash-reporter".to_string(),
            "--disable-default-apps".to_string(),
            // 登录窗口不需要任何设备权限：自动拒绝，避免页面反复弹权限对话框
            "--deny-permission-prompts".to_string(),
            "--disable-notifications".to_string(),
            "--disable-features=Translate,TranslateUI,MediaRouter,OptimizationHints,\
InterestFeedContentSuggestions,AutofillServerCommunication,PrivacySandboxSettings4,\
DialMediaRouteProvider,GlobalMediaControls,HardwareMediaKeyHandling,CalculateNativeWinOcclusion,\
LocalNetworkAccessChecks,LocalNetworkAccessPermission"
                .to_string(),
        ])
        .args(login_sandbox_compat_flags())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            sink(BrowserLoginEvent::Failed(format!(
                "启动浏览器失败：{e}（路径：{}）",
                browser.display()
            )));
            cleanup_profile(&profile);
            return;
        }
    };
    // 文案统一成「内置登录窗口」：登录内核可能是 chrome，但对用户不是「浏览器」
    let ver = kernel_info()
        .map(|k| k.version)
        .unwrap_or_else(|| "Chromium".to_string());
    if matches!(kind, DriveKind::Xunlei) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：已定位「{}」{}，请在窗口中完成操作，成功后自动导入并回到本程序",
            xunlei_mode.title(),
            match xunlei_mode {
                XunleiLoginMode::Wechat | XunleiLoginMode::Qq => "（扫码/授权）",
                XunleiLoginMode::Qr => "（用手机迅雷扫码）",
                _ => "（在窗口内输入手机号/验证码或账号密码）",
            }
        )));
    } else if matches!(kind, DriveKind::Unicom) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请使用手机短信登录联通云盘，成功后自动导入并回到本程序"
        )));
    } else if matches!(kind, DriveKind::Yidong) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请使用手机短信登录移动云盘（yun.139.com），成功后自动导入并回到本程序"
        )));
    } else if matches!(kind, DriveKind::Feijipan) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请在小飞机网盘（www.feijipan.com）弹出的登录框里用手机号+密码或 App 扫码登录，成功后自动导入并回到本程序"
        )));
    } else if matches!(kind, DriveKind::PikPak) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请点击页面右上角「登录/注册」并在窗口里完成 PikPak 登录（邮箱/手机/第三方账号均可），成功后自动导入并回到本程序"
        )));
    } else if matches!(kind, DriveKind::Gdrive) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请使用 Google 账号登录谷歌云盘（drive.google.com），成功后自动导入并回到本程序"
        )));
    } else if matches!(kind, DriveKind::Pan123) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请在窗口内登录 123 云盘（扫码/短信/密码均可），成功后自动导入并回到本程序"
        )));
    } else if matches!(kind, DriveKind::Weiyun) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请在窗口中用微信或 QQ 扫码登录腾讯微云（www.weiyun.com），成功后自动导入并回到本程序"
        )));
    } else if matches!(kind, DriveKind::Ctfile) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请在窗口里登录城通网盘（www.ctfile.com/login，邮箱/手机号/扫码均可），成功后自动导入并回到本程序"
        )));
    } else if matches!(kind, DriveKind::Mega) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请在窗口内登录 Mega（mega.nz/login，邮箱+密码/通行密钥/两步验证均可），成功后自动导入会话（sid + 主密钥）并回到本程序"
        )));
    } else if matches!(kind, DriveKind::Alipan) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请在阿里云盘登录页（www.alipan.com）扫码或用手机号登录，成功后自动导入并回到本程序"
        )));
    } else if matches!(kind, DriveKind::Tianyi) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请在天翼云盘登录页（cloud.189.cn）完成登录（短信/扫码/密码均可），成功后自动导入并回到本程序"
        )));
    } else if matches!(kind, DriveKind::OneDrive) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请登录微软账号（OneDrive；可能需要在新标签页完成 Authenticator/验证码确认），进入 OneDrive 主页后自动导入登录态"
        )));
    } else if matches!(kind, DriveKind::Uc) {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请在窗口内完成 UC 网盘登录（手机号/密码/微信扫码，按页面提示过滑块/验证码），成功后自动导入并回到本程序"
        )));
    } else {
        sink(BrowserLoginEvent::Started(format!(
            "已打开内置登录窗口（{ver}）：请在里面完成登录（短信/扫码/密码均可），完成后再回到本程序"
        )));
    }

    #[cfg(feature = "acceptance")]
    if std::env::var("WP_LOGIN_TEST_COOKIES").map(|v| v == "1").unwrap_or(false) {
        // 等窗口起来一点再注入，避免 target 还没就绪
        for _ in 0..40 {
            if inject_test_cookies(port, kind) {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    let deadline = Instant::now() + Duration::from_secs(300);
    let mut last_err = String::new();
    let mut login_clicked = false;
    let mut nudges_done: u32 = 0;
    let mut last_nudge = Instant::now()
        .checked_sub(Duration::from_secs(8))
        .unwrap_or_else(Instant::now);
    let mut xunlei_mode_applied = matches!(xunlei_mode, XunleiLoginMode::Auto);
    let result: std::result::Result<Option<String>, String> = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err("已取消浏览器登录".into());
        }
        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                break Err(format!("浏览器已退出（{status}）"));
            }
            break Err("浏览器已关闭，未取到登录会话".into());
        }
        if Instant::now() > deadline {
            break Err("等待登录超时（5 分钟），请重试".into());
        }
        let target = if matches!(kind, DriveKind::OneDrive) {
            wait_onedrive_target(port, Duration::from_secs(3))
        } else {
            wait_page_target(port, Duration::from_secs(3))
        };
        match target {
            Ok((url, ws)) => {
                if !url.is_empty() {
                    wp_core::log_info!("界面", "内置登录窗口：当前页面 {url}");
                }
                // 百度：进了网盘首页后自动点「去登录」，直接弹出扫码登录框（不需要手动点）
                if matches!(kind, DriveKind::Baidu)
                    && !login_clicked
                    && url.contains("pan.baidu.com")
                {
                    if let Ok(r) = click_login_button(&ws) {
                        wp_core::log_info!("界面", "内置登录窗口：自动点击登录按钮 → {r}");
                        if r.starts_with("clicked") {
                            login_clicked = true;
                        }
                    }
                }
                // 迅雷：登录页是 pan.xunlei.com 内嵌的 i.xunlei.com OAuth iframe；
                // 依据逆向得到的 DOM 选择器自动切到目标方式（手机/账号密码/微信/QQ/扫码）。
                if matches!(kind, DriveKind::Xunlei)
                    && !xunlei_mode_applied
                    && url.contains("pan.xunlei.com")
                {
                    match xunlei_prepare_login(&ws, xunlei_mode) {
                        Ok(true) => xunlei_mode_applied = true,
                        Ok(false) => {}
                        Err(e) => {
                            if last_err != e {
                                wp_core::log_debug!("界面", "迅雷登录入口定位重试：{e}");
                                last_err = e;
                            }
                        }
                    }
                }
                let polled = if matches!(kind, DriveKind::Xunlei) {
                    poll_xunlei_credentials(&ws)
                } else if matches!(kind, DriveKind::Unicom) {
                    poll_unicom_credentials(&ws)
        } else if matches!(kind, DriveKind::Yidong) {
                    poll_yidong_credentials(&ws)
                } else if matches!(kind, DriveKind::Feijipan) {
                    poll_feijipan_credentials(&ws)
                } else if matches!(kind, DriveKind::PikPak) {
                    poll_pikpak_credentials(&ws)
                } else if matches!(kind, DriveKind::Gdrive) {
                    poll_gdrive_credentials(&ws)
                } else if matches!(kind, DriveKind::Pan123) {
                    poll_pan123_credentials(&ws)
                } else if matches!(kind, DriveKind::Weiyun) {
                    poll_weiyun_credentials(&ws)
                } else if matches!(kind, DriveKind::Ctfile) {
                    poll_cookies(&ws, kind)
                } else if matches!(kind, DriveKind::Mega) {
                    poll_mega_credentials(&ws)
                } else if matches!(kind, DriveKind::Alipan) {
                    poll_alipan_credentials(&ws)
                } else if matches!(kind, DriveKind::Tianyi) {
                    poll_tianyi_credentials(&ws)
                } else if matches!(kind, DriveKind::OneDrive) {
                    poll_onedrive_credentials(&ws)
                } else {
                    poll_cookies(&ws, kind)
                };
                match polled {
                    Ok(Some(cookies)) => break Ok(Some(cookies)),
                    Ok(None) => {
                        // 百度：登录已发生但缺 pan 域 STOKEN 时，才导航回 pan 触发会话下发；
                        // 登录前绝不导航，避免把用户正在填的表单刷掉。
                        if matches!(kind, DriveKind::Baidu)
                            && last_nudge.elapsed() >= Duration::from_secs(8)
                        {
                            if let Ok(cookies) = fetch_cookies(&ws) {
                                if should_nudge_pan(&cookies, nudges_done) {
                                    let _ = navigate_page(&ws, "https://pan.baidu.com/");
                                    nudges_done += 1;
                                    last_nudge = Instant::now();
                                }
                            }
                        }
                    }
                    Err(e) => last_err = e,
                }
            }
            Err(e) => last_err = e,
        }
        std::thread::sleep(Duration::from_secs(2));
    };

    let _ = child.kill();
    let _ = child.wait();
    kill_kernel_processes(&profile);
    cleanup_profile(&profile);
    match result {
        Ok(Some(cookies)) => sink(BrowserLoginEvent::Cookies(cookies)),
        Ok(None) => sink(BrowserLoginEvent::Failed("未读取到登录会话，请重试".into())),
        Err(e) => sink(BrowserLoginEvent::Failed(if last_err.is_empty() {
            e
        } else {
            format!("{e}（最近一次 CDP 错误：{last_err}）")
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// 真内核类测试串行执行：它们都会启动 Chromium、且 shutdown_active 是全局状态。
    static KERNEL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn kernel_lock() -> std::sync::MutexGuard<'static, ()> {
        KERNEL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn xunlei_modes_stable_keys_and_titles() {
        assert_eq!(XunleiLoginMode::default(), XunleiLoginMode::Phone);
        assert_eq!(XunleiLoginMode::Phone.key(), "phone");
        assert_eq!(XunleiLoginMode::Password.key(), "password");
        assert_eq!(XunleiLoginMode::Wechat.key(), "wechat");
        assert_eq!(XunleiLoginMode::Qq.key(), "qq");
        assert_eq!(XunleiLoginMode::Qr.key(), "qr");
        assert_eq!(XunleiLoginMode::Auto.key(), "auto");
        assert!(XunleiLoginMode::Wechat.title().contains("微信"));
        assert!(XunleiLoginMode::Qq.title().contains("QQ"));
    }

    #[test]
    fn find_frame_id_recurses_into_nested_xunlei_auth_frame() {
        let tree = serde_json::json!({
            "frame": {"id": "top", "url": "https://pan.xunlei.com/login/"},
            "childFrames": [{
                "frame": {"id": "child", "url": "https://i.xunlei.com/center/account/personal/auth/?ui_client_id=Xqp0kJBXWhwaTpB6"},
                "childFrames": []
            }]
        });
        assert_eq!(
            find_frame_id(&tree, "i.xunlei.com/center/account/personal/auth").as_deref(),
            Some("child")
        );
        assert!(find_frame_id(&tree, "example.com").is_none());
    }

    fn cookie(name: &str, value: &str, domain: &str) -> CdpCookie {
        CdpCookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: "/".into(),
        }
    }

    #[test]
    fn cookie_header_filters_domain_and_requires_keys() {
        // pan 域 STOKEN 才代表可写会话；passport 域的 64 字符 STOKEN 只能只读
        let cs = vec![
            cookie("BDUSS", "b1", ".baidu.com"),
            cookie("STOKEN", "s1", "passport.baidu.com"),
            cookie("STOKEN", "s2", "pan.baidu.com"),
            cookie("other", "x", ".example.com"),
        ];
        let h = format_cookie_header(&cs, DriveKind::Baidu).expect("应能拼出 Cookie");
        assert!(h.contains("BDUSS=b1"), "{h}");
        assert!(h.contains("STOKEN=s2"), "必须选 pan 域 STOKEN：{h}");
        assert!(!h.contains("STOKEN=s1"), "不能选 passport 域 STOKEN：{h}");
        assert!(!h.contains("other"));
        // 只有 passport 域 STOKEN → 继续等待（否则会导入只读会话）
        let cs_passport = vec![
            cookie("BDUSS", "b1", ".baidu.com"),
            cookie("STOKEN", "s1", "passport.baidu.com"),
        ];
        assert!(format_cookie_header(&cs_passport, DriveKind::Baidu).is_none());
        // 新版 Cookie：只有 BDUSS_BFESS 也应可用（适配器支持两者等价）
        let cs_bfess = vec![
            cookie("BDUSS_BFESS", "bf", ".baidu.com"),
            cookie("STOKEN", "s2", "pan.baidu.com"),
        ];
        let h = format_cookie_header(&cs_bfess, DriveKind::Baidu)
            .expect("BDUSS_BFESS 应可替代 BDUSS");
        assert!(h.contains("BDUSS_BFESS=bf"), "{h}");
        // 缺 STOKEN → 视为未登录完成
        let cs2 = vec![cookie("BDUSS", "b1", ".baidu.com")];
        assert!(format_cookie_header(&cs2, DriveKind::Baidu).is_none());
        // 夸克必需 __kps/__uid
        let cs3 = vec![
            cookie("__kps", "k", ".quark.cn"),
            cookie("__uid", "u", ".quark.cn"),
            cookie("__puus", "p", "pan.quark.cn"),
        ];
        let h = format_cookie_header(&cs3, DriveKind::Quark).unwrap();
        assert!(h.contains("__kps=k") && h.contains("__uid=u") && h.contains("__puus=p"));
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(base64_simple(b""), "");
        assert_eq!(base64_simple(b"f"), "Zg==");
        assert_eq!(base64_simple(b"fo"), "Zm8=");
        assert_eq!(base64_simple(b"foo"), "Zm9v");
        assert_eq!(base64_simple(b"hello"), "aGVsbG8=");
    }

    #[test]
    fn unicom_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::Unicom), "https://pan.wo.cn/login");
        for d in ["wo.cn", ".wo.cn", "pan.wo.cn", "login.pan.wo.cn", ".pan.wo.cn"] {
            assert!(cookie_domain_matches(DriveKind::Unicom, d), "应匹配 {d}");
        }
        for d in ["notwo.cn", "wo.cn.evil.com", "wocloud.cn", "xunlei.com"] {
            assert!(!cookie_domain_matches(DriveKind::Unicom, d), "不应匹配 {d}");
        }
        assert_eq!(required_cookie_keys(DriveKind::Unicom), &["WoCloud-Web-Token"]);
    }

    #[test]
    fn yidong_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::Yidong), "https://yun.139.com/w/#/");
        for d in ["139.com", ".139.com", "yun.139.com", ".yun.139.com", "share-kd-njs.yun.139.com"] {
            assert!(cookie_domain_matches(DriveKind::Yidong, d), "应匹配 {d}");
        }
        for d in ["not139.com", "139.com.evil.com", "wo.cn", "baidu.com"] {
            assert!(!cookie_domain_matches(DriveKind::Yidong, d), "不应匹配 {d}");
        }
        assert_eq!(required_cookie_keys(DriveKind::Yidong), &["authorization"]);
    }

    #[test]
    fn feijipan_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::Feijipan), "https://www.feijipan.com/");
        for d in ["feijipan.com", ".feijipan.com", "www.feijipan.com", "api.feijipan.com", ".api.feijipan.com"] {
            assert!(cookie_domain_matches(DriveKind::Feijipan, d), "应匹配 {d}");
        }
        for d in ["notfeijipan.com", "feijipan.com.evil.com", "139.com", "baidu.com"] {
            assert!(!cookie_domain_matches(DriveKind::Feijipan, d), "不应匹配 {d}");
        }
        assert_eq!(required_cookie_keys(DriveKind::Feijipan), &["appToken"]);
    }

    #[test]
    fn pikpak_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::PikPak), "https://mypikpak.com/zh-CN");
        for d in [
            "mypikpak.com",
            ".mypikpak.com",
            "user.mypikpak.com",
            "api-drive.mypikpak.com",
            "mypikpak.net",
            "pikpak.com",
        ] {
            assert!(cookie_domain_matches(DriveKind::PikPak, d), "应匹配 {d}");
        }
        for d in [
            "notmypikpak.com",
            "mypikpak.com.evil.com",
            "baidu.com",
            "139.com",
        ] {
            assert!(!cookie_domain_matches(DriveKind::PikPak, d), "不应匹配 {d}");
        }
        // PikPak 登录态在 localStorage，不依赖 Cookie 判定就绪
        assert!(required_cookie_keys(DriveKind::PikPak).is_empty());
    }

    #[test]
    fn gdrive_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::Gdrive), "https://drive.google.com/");
        for d in [
            "google.com",
            ".google.com",
            "drive.google.com",
            ".drive.google.com",
            "clients6.google.com",
            "accounts.google.com",
        ] {
            assert!(cookie_domain_matches(DriveKind::Gdrive, d), "应匹配 {d}");
        }
        for d in ["notgoogle.com", "google.com.evil.com", "googleusercontent.com", "baidu.com", "139.com"] {
            assert!(!cookie_domain_matches(DriveKind::Gdrive, d), "不应匹配 {d}");
        }
        assert_eq!(required_cookie_keys(DriveKind::Gdrive), &["SAPISID", "SID"]);
    }

    #[test]
    fn pan123_login_url_domain_and_cookie_keys() {
        assert_eq!(
            login_url(DriveKind::Pan123),
            "https://user.123pan.cn/centerlogin?redirect_url=https%3A%2F%2Fyun.123pan.cn%2F%3Fnotoken%3D1&source_page=website"
        );
        for d in ["123pan.cn", ".123pan.cn", "yun.123pan.cn", "user.123pan.cn", "123pan.com", "api.123278.com"] {
            assert!(cookie_domain_matches(DriveKind::Pan123, d), "应匹配 {d}");
        }
        for d in ["not123pan.cn", "123pan.cn.evil.com", "139.com", "baidu.com"] {
            assert!(!cookie_domain_matches(DriveKind::Pan123, d), "不应匹配 {d}");
        }
        // 123云盘登录态在 localStorage（authorToken/LoginUuid），没有必填 Cookie
        assert!(required_cookie_keys(DriveKind::Pan123).is_empty());
    }

    #[test]
    fn weiyun_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::Weiyun), "https://www.weiyun.com/");
        for d in ["weiyun.com", ".weiyun.com", "www.weiyun.com", ".www.weiyun.com", "user.weiyun.com"] {
            assert!(cookie_domain_matches(DriveKind::Weiyun, d), "应匹配 {d}");
        }
        for d in ["notweiyun.com", "weiyun.com.evil.com", "qq.com", "139.com", "baidu.com"] {
            assert!(!cookie_domain_matches(DriveKind::Weiyun, d), "不应匹配 {d}");
        }
        assert_eq!(required_cookie_keys(DriveKind::Weiyun), &["wyctoken"]);
    }

    #[test]
    fn ctfile_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::Ctfile), "https://www.ctfile.com/login");
        for d in [
            "ctfile.com",
            ".ctfile.com",
            "www.ctfile.com",
            "drive.ctfile.com",
            "api.ctfile.com",
            ".api.ctfile.com",
        ] {
            assert!(cookie_domain_matches(DriveKind::Ctfile, d), "应匹配 {d}");
        }
        for d in ["notctfile.com", "ctfile.com.evil.com", "139.com", "baidu.com"] {
            assert!(!cookie_domain_matches(DriveKind::Ctfile, d), "不应匹配 {d}");
        }
        assert_eq!(required_cookie_keys(DriveKind::Ctfile), &["ctfile_session"]);
    }

    #[test]
    fn mega_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::Mega), "https://mega.nz/login");
        for d in ["mega.nz", ".mega.nz", "g.api.mega.co.nz", "userstorage.mega.co.nz", "mega.io"] {
            assert!(cookie_domain_matches(DriveKind::Mega, d), "应匹配 {d}");
        }
        for d in ["notmega.nz", "mega.nz.evil.com", "mega.co", "139.com"] {
            assert!(!cookie_domain_matches(DriveKind::Mega, d), "不应匹配 {d}");
        }
        assert_eq!(required_cookie_keys(DriveKind::Mega), &["sid", "k"]);
        // 就绪判定：sid 太短或 k 缺失都视为未就绪
        assert!(mega_session_ready(&json!({
            "sid": "fake-sid-0123456789abcdefghijklmnopqrstuvwxyz",
            "k": "[1,2,3,4]"
        })));
        assert!(!mega_session_ready(&json!({"sid": "short", "k": "[1,2,3,4]"})));
        assert!(!mega_session_ready(&json!({
            "sid": "fake-sid-0123456789abcdefghijklmnopqrstuvwxyz"
        })));
        assert!(!mega_session_ready(&json!({"sid": "", "k": ""})));
    }

    #[test]
    fn alipan_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::Alipan), "https://www.alipan.com/sign/in");
        for d in ["alipan.com", ".alipan.com", "www.alipan.com", "auth.alipan.com", "aliyundrive.com", ".aliyundrive.com"] {
            assert!(cookie_domain_matches(DriveKind::Alipan, d), "应匹配 {d}");
        }
        for d in ["notalipan.com", "alipan.com.evil.com", "aliyundrive.com.evil.com", "139.com", "baidu.com"] {
            assert!(!cookie_domain_matches(DriveKind::Alipan, d), "不应匹配 {d}");
        }
        // Cookie 只是标记；真实凭证是 localStorage.token（由 poll_alipan_credentials 采集）
        assert_eq!(required_cookie_keys(DriveKind::Alipan), &["ADRIVE_UID"]);
    }

    #[test]
    fn tianyi_login_url_domain_and_cookie_keys() {
        assert_eq!(
            login_url(DriveKind::Tianyi),
            "https://cloud.189.cn/web/login.html"
        );
        for d in ["189.cn", ".189.cn", "cloud.189.cn", ".cloud.189.cn"] {
            assert!(cookie_domain_matches(DriveKind::Tianyi, d), "应匹配 {d}");
        }
        for d in ["not189.cn", "189.cn.evil.com", ".e.189.cn", "open.e.189.cn", "139.com", "baidu.com"] {
            assert!(!cookie_domain_matches(DriveKind::Tianyi, d), "不应匹配 {d}");
        }
        assert_eq!(required_cookie_keys(DriveKind::Tianyi), &["COOKIE_LOGIN_USER"]);
    }

    #[test]
    fn onedrive_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::OneDrive), "https://onedrive.live.com/login");
        for d in [
            "live.com",
            ".live.com",
            "onedrive.live.com",
            ".onedrive.live.com",
            "login.live.com",
            "login.microsoftonline.com",
        ] {
            assert!(cookie_domain_matches(DriveKind::OneDrive, d), "应匹配 {d}");
        }
        for d in ["notlive.com", "live.com.evil.com", "example.com", "139.com", "baidu.com"] {
            assert!(!cookie_domain_matches(DriveKind::OneDrive, d), "不应匹配 {d}");
        }
        // 主凭证是 OAuth 令牌；FedAuth 只是会话已建立的标记
        assert_eq!(required_cookie_keys(DriveKind::OneDrive), &["FedAuth"]);
        assert!(!poll_onedrive_credentials("ws://127.0.0.1:1/none").is_ok());
    }

    #[test]
    fn uc_login_url_domain_and_cookie_keys() {
        assert_eq!(login_url(DriveKind::Uc), "https://drive.uc.cn/");
        for d in ["uc.cn", ".uc.cn", "drive.uc.cn", ".drive.uc.cn", "pc-api.uc.cn", "api.open.uc.cn"] {
            assert!(cookie_domain_matches(DriveKind::Uc, d), "应匹配 {d}");
        }
        for d in ["notuc.cn", "uc.cn.evil.com", "quark.cn", "baidu.com", "139.com"] {
            assert!(!cookie_domain_matches(DriveKind::Uc, d), "不应匹配 {d}");
        }
        assert_eq!(
            required_cookie_keys(DriveKind::Uc),
            &["__puus", "__kps", "__uid"]
        );
    }

    #[test]
    fn browser_candidates_prefer_env_then_bundled_kernel() {
        let c = browser_candidates();
        assert!(!c.is_empty());
        // 候选里必须能找到「登录内核/」路径（内置内核是唯一正式来源）
        assert!(
            c.iter().any(|p| p.to_string_lossy().contains("登录内核")),
            "候选应包含内置登录内核路径：{c:?}"
        );
        // 环境变量（开发调试）优先级最高
        unsafe { std::env::set_var("WP_LOGIN_BROWSER", "/tmp/fake-browser") };
        assert_eq!(
            browser_candidates().first().unwrap(),
            Path::new("/tmp/fake-browser")
        );
        unsafe { std::env::remove_var("WP_LOGIN_BROWSER") };
    }

    /// 假 CDP 服务器：先回 `/json/list`，再接受 WS 握手并回一条 getAllCookies 响应。
    fn mock_cdp_server() -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            // 1) HTTP /json/list
            let (mut c, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = c.read(&mut buf);
            let body = format!(
                r#"[{{"type":"page","url":"https://pan.baidu.com/","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/devtools/page/MOCK"}}]"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = c.write_all(resp.as_bytes());
            let _ = c.shutdown(std::net::Shutdown::Both);
            drop(c);
            // 2) WS 握手
            let (mut ws, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut b = [0u8; 1];
            while head.len() < 8192 {
                if ws.read(&mut b).unwrap_or(0) == 0 {
                    break;
                }
                head.push(b[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let _ = ws.write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: dummy\r\n\r\n",
            );
            // 3) 读一条客户端帧（getAllCookies），回一条服务端文本帧
            let mut h = [0u8; 2];
            let _ = ws.read_exact(&mut h);
            let mut len = (h[1] & 0x7f) as usize;
            if len == 126 {
                let mut l = [0u8; 2];
                let _ = ws.read_exact(&mut l);
                len = u16::from_be_bytes(l) as usize;
            }
            let mut mask = [0u8; 4];
            let _ = ws.read_exact(&mut mask);
            let mut payload = vec![0u8; len];
            let _ = ws.read_exact(&mut payload);
            let body = json!({
                "id": 1,
                "result": {"cookies": [
                    {"name":"BDUSS","value":"mockbduss","domain":".baidu.com","path":"/"},
                    {"name":"STOKEN","value":"mockstoken","domain":"pan.baidu.com","path":"/"}
                ]}
            })
            .to_string();
            let mut frame = vec![0x81u8];
            let n = body.len();
            if n < 126 {
                frame.push(n as u8);
            } else {
                frame.push(126);
                frame.extend_from_slice(&(n as u16).to_be_bytes());
            }
            frame.extend_from_slice(body.as_bytes());
            let _ = ws.write_all(&frame);
        });
        (port, handle)
    }

    #[test]
    fn kernel_info_reads_version_and_path() {
        let dir = std::env::temp_dir().join(format!("wp-kernel-test-{}", std::process::id()));
        let kernel = dir.join("登录内核");
        std::fs::create_dir_all(&kernel).unwrap();
        #[cfg(target_os = "windows")]
        let exe = kernel.join("chrome.exe");
        #[cfg(not(target_os = "windows"))]
        let exe = kernel.join("chrome");
        std::fs::write(&exe, b"#!/bin/sh\n").unwrap();
        std::fs::write(kernel.join("VERSION.txt"), "chromium-snapshot 1728157\nsource x\n").unwrap();

        let info = kernel_info_from(&dir).expect("应找到登录内核");
        assert_eq!(info.version, "chromium-snapshot 1728157");
        assert!(info.path.ends_with("chrome") || info.path.ends_with("chrome.exe"));

        // 没有内核的目录要返回 None，不能误报
        let empty = std::env::temp_dir().join(format!("wp-kernel-empty-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        assert!(kernel_info_from(&empty).is_none());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&empty);
    }

    /// 真内核联调：启动随包 Chromium → CDP 注入 Cookie → 用产品同款过滤逻辑读回。
    ///
    /// 这条覆盖「真实 Chromium 的 Cookie 存储 + 我们的 WS/过滤管线」，
    /// 而不是 mock。没有内核或没有图形环境时自动跳过（CI 安全）。
    #[test]
    fn real_kernel_cdp_reads_cookies() {
        let Some(kernel) = find_browser() else {
            eprintln!("跳过：没有 登录内核/");
            return;
        };
        // 注意：本机 DISPLAY 可能是「已设置但为空」，不能只看 is_some
        // Windows 不需要 X11 DISPLAY：直接启动原生 Chromium 即可（此前这里误判导致
        // 本机 Windows 真内核测试总被跳过，登录内核缺失也就一直没被测出来）。
        let has_display = cfg!(windows)
            || std::env::var("DISPLAY")
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false);
        let has_xvfb = Command::new("xvfb-run")
            .arg("--help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !has_display && !has_xvfb {
            eprintln!("跳过：没有 DISPLAY 也没有 xvfb-run");
            return;
        }
        let _serial = kernel_lock();

        let port = free_port();
        let profile = std::env::temp_dir().join(format!("wp-kernel-cdp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile).unwrap();

        let mut cmd = if has_display {
            Command::new(&kernel)
        } else {
            let mut c = Command::new("xvfb-run");
            c.arg("-a").arg(&kernel);
            c
        };
        // 必须用 `--flag=value` 形式：Chromium 159 对空格分隔的 --user-data-dir 会当成
        // 无值开关，值被当成 URL，于是回落到默认配置并「在现有浏览器会话中打开」。
        let mut child = cmd
            .args([
                format!("--user-data-dir={}", profile.display()),
                format!("--remote-debugging-port={port}"),
                "--no-first-run".to_string(),
                "--no-default-browser-check".to_string(),
                "about:blank".to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("启动登录内核失败");

        let result = (|| -> std::result::Result<String, String> {
            let (_url, ws_url) = match wait_page_target(port, Duration::from_secs(20)) {
                Ok(v) => v,
                Err(e) => {
                    // 诊断：换 curl 再试一次，区分「Chrome 没起」和「我们的最小 HTTP 客户端问题」
                    let curl = Command::new("curl")
                        .args(["-sS", "-m", "3", &format!("http://127.0.0.1:{port}/json/version")])
                        .output();
                    let curl_msg = match curl {
                        Ok(o) => format!(
                            "curl rc={:?} out={} err={}",
                            o.status.code(),
                            String::from_utf8_lossy(&o.stdout).chars().take(120).collect::<String>(),
                            String::from_utf8_lossy(&o.stderr).chars().take(120).collect::<String>()
                        ),
                        Err(e) => format!("curl 无法执行：{e}"),
                    };
                    return Err(format!("{e} | 诊断：{curl_msg}"));
                }
            };
            let mut ws = ws_connect(&ws_url)?;
            for (i, (name, value)) in [("BDUSS", "testbduss"), ("STOKEN", "teststoken")]
                .iter()
                .enumerate()
            {
                cdp_call(
                    &mut ws,
                    (i + 1) as u64,
                    "Network.setCookie",
                    // 百度必须 pan 域 STOKEN（passport 域只能只读）
                    json!({"name": name, "value": value, "domain": "pan.baidu.com", "path": "/"}),
                )?;
            }
            drop(ws);
            let header = poll_cookies(&ws_url, DriveKind::Baidu)?
                .ok_or_else(|| "真实 Chromium 里没读到注入的 Cookie".to_string())?;
            Ok(header)
        })();

        let _ = child.kill();
        let _ = child.wait();
        // xvfb-run 会再 fork 出 chrome，单独 kill 包装进程可能留下子进程
        let marker = profile.to_string_lossy().to_string();
        let _ = Command::new("pkill")
            .args(["-f", &marker])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(&profile);

        let header = result.expect("真内核 CDP 链路应能读到 Cookie");
        assert!(header.contains("BDUSS=testbduss"), "Cookie 头：{header}");
        assert!(header.contains("STOKEN=teststoken"), "Cookie 头：{header}");
    }

    /// 生命周期：取消后必须「有 Failed(已取消) 事件 + 临时配置目录被删 + 无内核进程残留」。
    /// 这才是绿色版真实使用时的收尾路径（用户点取消/关窗）。
    #[test]
    fn run_cancel_cleans_up_kernel() {
        if find_browser().is_none() {
            eprintln!("跳过：没有 登录内核/");
            return;
        }
        let has_display = std::env::var("DISPLAY").map(|v| !v.trim().is_empty()).unwrap_or(false);
        let has_xvfb = Command::new("xvfb-run")
            .arg("--help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !has_display && !has_xvfb {
            eprintln!("跳过：没有 DISPLAY 也没有 xvfb-run");
            return;
        }
        let _serial = kernel_lock();

        let root = std::env::temp_dir().join(format!("wp-login-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let cancel2 = cancel.clone();
        let root2 = root.clone();
        let handle = std::thread::spawn(move || {
            let sink: Sink = Box::new(move |ev| {
                let _ = tx.send(format!("{ev:?}"));
            });
            run(DriveKind::Baidu, "cancel-test", &root2, cancel2, sink);
        });

        let first = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("启动后应至少有一个事件");
        assert!(first.contains("Started"), "首个事件应是 Started，实际：{first}");

        std::thread::sleep(Duration::from_millis(800));
        cancel.store(true, Ordering::Relaxed);

        let mut last = first;
        let deadline = Instant::now() + Duration::from_secs(40);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(ev) => {
                    let done = ev.contains("Failed");
                    last = ev;
                    if done {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        handle.join().expect("登录线程应正常结束");

        assert!(last.contains("已取消"), "取消后应收 Failed(已取消)，实际：{last}");

        let profile_root = root.join("浏览器登录");
        let leftover: Vec<_> = std::fs::read_dir(&profile_root)
            .map(|it| it.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default();
        assert!(leftover.is_empty(), "临时配置目录未清理：{leftover:?}");

        if let Ok(out) = Command::new("pgrep")
            .args([
                "-f",
                &format!("--user-data-dir={}", profile_root.display()),
            ])
            .output()
        {
            assert!(out.stdout.is_empty(), "仍有内核进程占用该配置目录");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 主程序退出路径：`shutdown_active()` 必须取消登录、清目录、不留进程。
    #[test]
    fn shutdown_active_cancels_running_login() {
        if find_browser().is_none() {
            eprintln!("跳过：没有 登录内核/");
            return;
        }
        let has_display = std::env::var("DISPLAY").map(|v| !v.trim().is_empty()).unwrap_or(false);
        let has_xvfb = Command::new("xvfb-run")
            .arg("--help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !has_display && !has_xvfb {
            eprintln!("跳过：没有 DISPLAY 也没有 xvfb-run");
            return;
        }
        let _serial = kernel_lock();

        let root = std::env::temp_dir().join(format!("wp-login-shutdown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let root2 = root.clone();
        let handle = std::thread::spawn(move || {
            let sink: Sink = Box::new(move |ev| {
                let _ = tx.send(format!("{ev:?}"));
            });
            run(
                DriveKind::Baidu,
                "shutdown-test",
                &root2,
                Arc::new(AtomicBool::new(false)),
                sink,
            );
        });

        let first = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("启动后应至少有一个事件");
        assert!(first.contains("Started"), "首个事件应是 Started，实际：{first}");
        std::thread::sleep(Duration::from_millis(300));

        // 模拟主程序退出
        shutdown_active();

        // 等登录线程收尾（事件通道断开即线程结束）
        let deadline = Instant::now() + Duration::from_secs(40);
        loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(_) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    assert!(Instant::now() < deadline, "登录线程未在超时内退出");
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        handle.join().expect("登录线程应正常结束");

        let profile_root = root.join("浏览器登录");
        let leftover: Vec<_> = std::fs::read_dir(&profile_root)
            .map(|it| it.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_default();
        assert!(leftover.is_empty(), "退出后临时配置目录未清理：{leftover:?}");
        let _ = std::fs::remove_dir_all(&root);

        // 幂等：没有登录时再调一次不应 panic
        shutdown_active();
    }

    #[test]
    fn sweep_stale_removes_leftover_profiles() {
        let root = std::env::temp_dir().join(format!("wp-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("浏览器登录").join("baidu-123");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("lock"), b"x").unwrap();

        sweep_stale(&root);

        assert!(!dir.exists(), "残留临时配置应被清理");
        // 幂等：目录不存在时再调不 panic
        sweep_stale(&root);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 用户真机 bug 的回归测试：百度登录先下发 passport 域 64 字符 STOKEN，
    /// 此时**不能**返回会话；必须等 pan 域 STOKEN 出现（否则导入的就是只读会话）。
    #[test]
    fn nudge_pan_only_after_login_and_without_pan_stoken() {
        let c = |name: &str, value: &str, domain: &str| CdpCookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: "/".into(),
        };
        // 登录前（没有 BDUSS）：绝不能导航
        assert!(!should_nudge_pan(&[], 0));
        assert!(!should_nudge_pan(
            &[c("STOKEN", "p64", "passport.baidu.com")],
            0
        ));
        // 已登录 + 只有 passport 域 STOKEN → 应该导航
        assert!(should_nudge_pan(
            &[
                c("BDUSS", "bd", ".baidu.com"),
                c("STOKEN", "p64", "passport.baidu.com")
            ],
            0
        ));
        // 已拿到 pan 域 STOKEN → 不该再导航
        assert!(!should_nudge_pan(
            &[
                c("BDUSS", "bd", ".baidu.com"),
                c("STOKEN", "p128", "pan.baidu.com")
            ],
            0
        ));
        // 次数上限
        assert!(!should_nudge_pan(&[c("BDUSS", "bd", ".baidu.com")], 5));
    }

    #[test]
    fn real_kernel_waits_for_pan_domain_stoken() {
        if find_browser().is_none() {
            eprintln!("跳过：没有 登录内核/");
            return;
        }
        let has_display = std::env::var("DISPLAY").map(|v| !v.trim().is_empty()).unwrap_or(false);
        let has_xvfb = Command::new("xvfb-run")
            .arg("--help")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !has_display && !has_xvfb {
            eprintln!("跳过：没有 DISPLAY 也没有 xvfb-run");
            return;
        }
        let _serial = kernel_lock();

        let port = free_port();
        let profile = std::env::temp_dir().join(format!("wp-kernel-pan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(&profile).unwrap();
        let mut cmd = if has_display {
            Command::new(find_browser().unwrap())
        } else {
            let mut c = Command::new("xvfb-run");
            c.arg("-a").arg(find_browser().unwrap());
            c
        };
        let mut child = cmd
            .args([
                format!("--user-data-dir={}", profile.display()),
                format!("--remote-debugging-port={port}"),
                "--no-first-run".to_string(),
                "--no-default-browser-check".to_string(),
                // 用 app 窗口登录页，贴近真实登录场景
                "--app=https://pan.baidu.com/".to_string(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("启动登录内核失败");

        let result = (|| -> std::result::Result<String, String> {
            let (_url, ws_url) = wait_page_target(port, Duration::from_secs(25))?;
            let mut ws = ws_connect(&ws_url)?;
            let mut id = 0u64;
            let mut set_cookie = |ws: &mut TcpStream, id: &mut u64, name: &str, value: &str, domain: &str| {
                *id += 1;
                cdp_call(
                    ws,
                    *id,
                    "Network.setCookie",
                    json!({"name": name, "value": value, "domain": domain, "path": "/"}),
                )
            };
            // 1) 只有 passport 域 STOKEN：必须继续等，不能返回
            set_cookie(&mut ws, &mut id, "BDUSS", "bd", ".baidu.com")?;
            set_cookie(&mut ws, &mut id, "STOKEN", "passport64", "passport.baidu.com")?;
            if poll_cookies(&ws_url, DriveKind::Baidu)?.is_some() {
                return Err("只有 passport 域 STOKEN 时不应返回会话（否则会导入只读会话）".into());
            }
            // 2) 主动导航回 pan.baidu.com（产品里的补偿逻辑）
            navigate_page(&ws_url, "https://pan.baidu.com/")?;
            // 3) pan 域 STOKEN 出现后才返回，且必须选 pan 域那个
            set_cookie(&mut ws, &mut id, "STOKEN", "pan128", "pan.baidu.com")?;
            let header = poll_cookies(&ws_url, DriveKind::Baidu)?
                .ok_or_else(|| "pan 域 STOKEN 已存在但没返回会话".to_string())?;
            Ok(header)
        })();

        let _ = child.kill();
        let _ = child.wait();
        let marker = profile.to_string_lossy().to_string();
        let _ = Command::new("pkill")
            .args(["-f", &marker])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = std::fs::remove_dir_all(&profile);

        let header = result.expect("pan 域 STOKEN 规则回归测试失败");
        assert!(header.contains("STOKEN=pan128"), "必须取 pan 域 STOKEN：{header}");
        assert!(!header.contains("passport64"), "不能取 passport 域 STOKEN：{header}");
    }

    #[test]
    fn cdp_ws_roundtrip_with_mock_server() {
        let (port, handle) = mock_cdp_server();
        let (url, ws) = wait_page_target(port, Duration::from_secs(10)).expect("mock 应提供页面");
        assert!(url.contains("pan.baidu.com"));
        let cookies = poll_cookies(&ws, DriveKind::Baidu)
            .expect("CDP 调用应成功")
            .expect("应取到必需 Cookie");
        assert!(cookies.contains("BDUSS=mockbduss"));
        assert!(cookies.contains("STOKEN=mockstoken"));
        handle.join().ok();
    }

    /// 真机联调用：连接已登录的迅雷内置 Chromium（`--remote-debugging-port=9333`），
    /// 验证 `poll_xunlei_credentials` 能从 localStorage 读到登录态。
    /// 默认忽略，避免 CI 依赖外部浏览器。
    #[test]
    #[ignore = "needs a logged-in pan.xunlei.com Chrome on 127.0.0.1:9333"]
    fn xunlei_live_localstorage_capture() {
        let list = cdp_http_json(9333, "/json/list").expect("CDP 调试端口应可用");
        let mut ws = None;
        for t in list.as_array().into_iter().flatten() {
            if t.get("type").and_then(Value::as_str) == Some("page")
                && t.get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|u| u.contains("pan.xunlei.com"))
            {
                ws = t
                    .get("webSocketDebuggerUrl")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                break;
            }
        }
        let ws = ws.expect("应存在 pan.xunlei.com 页面 target");
        let got = poll_xunlei_credentials(&ws)
            .expect("CDP 调用应成功")
            .expect("已登录页面应取到 credentials_Xqp0kJBXWhwaTpB6");
        assert!(got.contains("credentials_Xqp0kJBXWhwaTpB6"));
    }
}
