//! 应用主状态：驱动注册、事件循环、主窗口布局、页面/对话框调度。

use crate::pages;
use crate::theme::{self, Theme};
use crate::{dialogs, fonts};
use crate::browser_login::{XunleiLoginMode, XunleiQrProvider};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wp_core::config::{AppConfig, DriveConfig};
use wp_core::guard::{GuardDecision, GuardManager};
use wp_core::model::*;
use wp_core::util::{norm_path, sort_entries, SortBy};
use wp_core::{log_error, log_info, log_warn, Paths};
use wp_drive::{Drive, DriveInit};
use wp_transfer::{EngineOptions, TransferEngine, UploadGuardHook};

/// 左侧功能页。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Browser,
    /// 账号与容量总览（每个实例的容量/账号详情）
    Accounts,
    Player,
    Transfers,
    /// AI 配置（Provider / 字幕生成与翻译 / 隐私开关；与播放器 AI 助手共用状态）。
    Ai,
    Tools,
    Guard,
    Logs,
    Settings,
    About,
}

impl Page {
    pub fn label(self) -> &'static str {
        match self {
            Page::Browser => "网盘",
            Page::Accounts => "账号",
            Page::Player => "播放",
            Page::Transfers => "传输",
            Page::Ai => "AI",
            Page::Tools => "工具",
            Page::Guard => "敏感词",
            Page::Logs => "日志",
            Page::Settings => "设置",
            Page::About => "关于",
        }
    }
    pub fn icon(self) -> &'static str {
        match self {
            Page::Browser => "☁",
            Page::Accounts => "👤",
            Page::Player => "▶",
            Page::Transfers => "⇅",
            Page::Ai => "🤖",
            Page::Tools => "🛠",
            Page::Guard => "🛡",
            Page::Logs => "📋",
            Page::Settings => "⚙",
            Page::About => "ℹ",
        }
    }
}

/// 账号检查状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountStatus {
    Unknown,
    Checking,
    LoggedIn,
    /// 已登录但会话只读（百度 STOKEN 失效等）：浏览/下载可用，写操作会被拒。
    ReadOnly(String),
    LoggedOut,
    Failed(String),
}

impl AccountStatus {
    pub fn label(&self) -> String {
        match self {
            AccountStatus::Unknown => "未检查".into(),
            AccountStatus::Checking => "检查中…".into(),
            AccountStatus::LoggedIn => "已登录".into(),
            AccountStatus::ReadOnly(_) => "已登录（只读）".into(),
            AccountStatus::LoggedOut => "未登录".into(),
            AccountStatus::Failed(e) => format!("状态失败：{e}"),
        }
    }
}

/// 由账号信息推导槽位状态：百度 `write_ok=false` 时标记为「已登录（只读）」。
fn account_status_of(info: &AccountInfo) -> AccountStatus {
    match info.extra.get("write_ok").and_then(|v| v.as_bool()) {
        Some(false) => AccountStatus::ReadOnly(
            "会话只读：浏览/下载可用；上传/新建/改名/删除需要重新登录（扫码或导入最新 Cookie）"
                .into(),
        ),
        _ => AccountStatus::LoggedIn,
    }
}

/// 一个网盘槽位（配置 + 运行时驱动）。
pub struct DriveSlot {
    pub cfg: DriveConfig,
    pub drive: Option<Arc<dyn Drive>>,
    pub account: Option<AccountInfo>,
    pub status: AccountStatus,
    /// 创建失败原因（适配器初始化错误）
    pub init_error: Option<String>,
}

impl DriveSlot {
    pub fn id(&self) -> &str {
        &self.cfg.id
    }
    pub fn kind(&self) -> DriveKind {
        self.cfg.kind
    }
    pub fn display(&self) -> &str {
        if self.cfg.name.trim().is_empty() {
            self.cfg.kind.label()
        } else {
            &self.cfg.name
        }
    }
    pub fn caps(&self) -> Option<wp_drive::DriveCaps> {
        self.drive.as_ref().map(|d| d.caps())
    }
}

/// 文件浏览状态（每个网盘各自保留位置/选择）。
pub struct BrowseState {
    pub path: String,
    pub entries: std::sync::Arc<Vec<RemoteEntry>>,
    pub selected: BTreeSet<String>,
    pub loading: bool,
    pub error: Option<String>,
    pub filter: String,
    pub sort: SortBy,
    pub desc: bool,
    /// 请求序号：防止旧请求覆盖新目录
    pub token: u64,
    /// 后退/前进历史
    pub back: Vec<String>,
    pub forward: Vec<String>,
}

impl Default for BrowseState {
    fn default() -> Self {
        Self {
            path: "/".into(),
            entries: std::sync::Arc::new(Vec::new()),
            selected: BTreeSet::new(),
            loading: false,
            error: None,
            filter: String::new(),
            sort: SortBy::Name,
            desc: false,
            token: 0,
            back: Vec::new(),
            forward: Vec::new(),
        }
    }
}

/// 提示条类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warn,
    Error,
}

pub struct Toast {
    pub kind: ToastKind,
    pub text: String,
    pub at: Instant,
}

/// 异步操作回传事件。
/// 目录计划统一来自 wp-transfer 的计划层（plan.rs），GUI 不再重复实现展开规则。
pub type DirPlan = wp_transfer::plan::TransferPlan;

/// 目标实例不可写时的可读原因（纯函数，便于单测；None = 可写）。
fn target_write_block_reason(status: &AccountStatus) -> Option<String> {
    match status {
        AccountStatus::ReadOnly(reason) => Some(format!(
            "当前只读，无法写入：{reason}。请先重新登录（扫码或导入最新 Cookie）再试。"
        )),
        AccountStatus::LoggedOut => Some("未登录，请先登录后再传输。".into()),
        AccountStatus::Failed(e) => Some(format!("不可用：{e}")),
        _ => None,
    }
}

/// 计划里「待传 / 跳过」文件数（Toast 汇总与单测用）。
fn plan_file_counts(plan: &DirPlan) -> (usize, usize) {
    let skipped = plan.files.iter().filter(|f| f.skip).count();
    (plan.files.len().saturating_sub(skipped), skipped)
}

/// 目录任务展开的操作类型。
#[derive(Debug, Clone)]
pub enum DirPlanOp {
    Download,
    CrossCopy { dst_drive: String, dst_root: String },
}

fn remote_join(base: &str, rel: &str) -> String {
    let base = base.trim_end_matches('/');
    if rel.is_empty() {
        base.to_string()
    } else if base.is_empty() {
        format!("/{rel}")
    } else {
        format!("{base}/{rel}")
    }
}

pub enum Event {
    Listed {
        drive: String,
        path: String,
        token: u64,
        result: Result<Vec<RemoteEntry>, wp_core::Error>,
    },
    AccountChecked {
        drive: String,
        result: Result<AccountInfo, wp_core::Error>,
    },
    QrStarted {
        drive: String,
        result: Result<wp_drive::QrChallenge, wp_core::Error>,
    },
    /// 浏览器登录通道状态（启动/取到 Cookie/失败）
    BrowserLogin {
        drive: String,
        event: crate::browser_login::BrowserLoginEvent,
    },
    /// 迅雷“类光鸭”登录：二维码/账号密码/短信后台服务事件。
    XunleiLogin {
        drive: String,
        event: crate::browser_login::XunleiEvent,
    },
    QrPolled {
        drive: String,
        result: Result<wp_drive::QrPoll, wp_core::Error>,
    },
    LoggedIn {
        drive: String,
        result: Result<AccountInfo, wp_core::Error>,
    },
    /// 目录预扫描完成：把目录展开成逐文件任务；空目录则去同网盘其他实例找同路径。
    DirPlanReady {
        op: DirPlanOp,
        drive: String,
        folder: String,
        /// 源远端路径（跨实例同路径对比用）
        root: String,
        /// 失败时带阶段上下文（读取源目录/目标目录不可写/目标端检查失败）
        result: std::result::Result<DirPlan, String>,
    },
    /// 空目录 + 同网盘其他实例同路径有内容：建议切换实例并继续。
    EmptyDirPivotFound {
        op: DirPlanOp,
        current_name: String,
        sibling_drive: String,
        sibling_name: String,
        folder: String,
        plan: DirPlan,
    },
    /// 空目录：所有同网盘实例同路径都为空。
    EmptyDirNoContent {
        current_name: String,
        folder: String,
    },
    /// 后台补建空目录完成（仅记日志，不打扰用户）。
    DirsEnsured {
        drive: String,
        count: usize,
        error: Option<String>,
    },
    LoggedOut {
        drive: String,
        result: Result<(), wp_core::Error>,
    },
    /// 一般操作（删除/移动/重命名/建目录/退出登录）完成
    OpDone {
        message: String,
        refresh: bool,
        result: Result<String, wp_core::Error>,
    },
    ShareCreated(Result<ShareInfo, wp_core::Error>),
    DirectLink {
        path: String,
        result: Result<DirectLink, wp_core::Error>,
    },
    /// 移动/复制目标目录选择器：列目录结果
    PickerListed {
        path: String,
        result: Result<Vec<RemoteEntry>, wp_core::Error>,
    },
    // ── 工具页 ──
    RecycleListed {
        drive: String,
        result: Result<Vec<RecycleEntry>, wp_core::Error>,
    },
    RecycleOp {
        message: String,
        result: Result<String, wp_core::Error>,
    },
    CloudTasksListed {
        drive: String,
        result: Result<Vec<CloudTask>, wp_core::Error>,
    },
    CloudAdded {
        result: Result<String, wp_core::Error>,
    },
    RecordsListed {
        drive: String,
        result: Result<Vec<UploadRecord>, wp_core::Error>,
    },
    SharesListed {
        drive: String,
        result: Result<Vec<ShareInfo>, wp_core::Error>,
    },
    ShareInfoGot {
        result: Result<ShareDetail, wp_core::Error>,
    },
    ShareSaved {
        result: Result<String, wp_core::Error>,
    },
    CategoriesListed {
        drive: String,
        result: Result<Vec<RemoteEntry>, wp_core::Error>,
    },
    // ── 缩略图 ──
    ThumbLoaded {
        key: String,
        result: Result<Vec<u8>, wp_core::Error>,
    },
    // ── 播放器 ──
    /// 播放引擎事件（wp_media::PlayerEvent 经 mpsc 回到 UI 线程）
    Player(wp_media::PlayerEvent),
    /// 网盘播放源解析完成（wp_stream::playback::resolve_playback 异步结果）
    RemotePlayResolved {
        seq: u64,
        drive: String,
        path: String,
        label: String,
        size: u64,
        resume_at: f64,
        result: Result<wp_stream::PlaybackSource, wp_core::Error>,
    },
    /// AI 生成字幕后台任务完成（Ok=生成的 SRT 路径；Err=可读原因）
    AiSubtitleDone {
        result: std::result::Result<String, String>,
    },
    /// AI 生成字幕阶段进展（抽音轨完成/开始识别等）
    AiSubtitleStage(String),
}

/// 共享守卫钩子（传输引擎上传前调用）。
pub struct SharedGuard(pub Arc<Mutex<GuardManager>>);

impl UploadGuardHook for SharedGuard {
    fn precheck(&self, instance: &str, kind: DriveKind, name: &str) -> (GuardDecision, String) {
        let mut g = match self.0.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        g.precheck(instance, kind, name)
    }
}

/// 登录对话框状态。
pub struct LoginDialog {
    pub drive: String,
    pub caps: AuthCaps,
    pub busy: bool,
    pub error: String,
    pub qr: Option<wp_drive::QrChallenge>,
    pub qr_texture: Option<egui::TextureHandle>,
    pub qr_state: QrState,
    pub qr_message: String,
    pub qr_timer: Instant,
    pub poll_inflight: bool,
    pub cookie_text: String,
    pub phone: String,
    pub sms_code: String,
    pub sms_hint: String,
    pub token_text: String,
    pub tab: LoginTab,
    /// 迅雷登录方式（内置浏览器自动定位：手机验证码/账号密码/微信/QQ/扫码）。
    pub xunlei_mode: XunleiLoginMode,
    /// 迅雷扫码提供方（迅雷 App / 微信 / QQ / 微博）。
    pub xunlei_qr_provider: XunleiQrProvider,
    /// 迅雷当前登录方式（扫码 / 手机短信 / 账号密码）。
    pub xunlei_method: XunleiMethod,
    pub xunlei_qr_texture: Option<egui::TextureHandle>,
    pub xunlei_qr_png: Option<Vec<u8>>,
    pub xunlei_qr_loading: bool,
    /// 迅雷账号密码登录字段（仅内存，不落盘/不写日志）。
    pub xunlei_account: String,
    pub xunlei_password: String,
    /// 短信登录状态（是否已发送验证码）。
    pub xunlei_sms_sent: bool,
    /// 迅雷登录服务状态文案。
    pub xunlei_status: String,
    /// 短信验证码重发倒计时（60s）；None=可立即发送
    pub sms_resend_at: Option<Instant>,
    /// 浏览器登录状态提示
    pub browser_status: String,
    /// 浏览器是否已打开、正在等待用户登录
    pub browser_busy: bool,
    /// 是否是「设备授权窗口」模式（光鸭：窗口只显示授权页，进度靠设备码轮询）
    pub browser_device: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginTab {
    Qr,
    /// 账号密码登录（迅雷；网页表单由内置 Chromium 离屏提交）。
    Password,
    Cookie,
    Sms,
    Token,
    /// 浏览器登录（百度/夸克短信登录走网页风控组件，参考 V8.3 老项目「内置浏览器」）
    Browser,
    /// 迅雷顶部分类：迅雷（扫码/手机短信/账号密码）
    Xunlei,
    /// 迅雷顶部分类：微信（扫码）
    Wechat,
    /// 迅雷顶部分类：QQ（扫码/账号密码）
    Qq,
    /// 迅雷顶部分类：微博（扫码/手机短信/账号密码）
    Weibo,
}

/// 迅雷（以及 QQ/微博）登录方式子标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum XunleiMethod {
    #[default]
    Qr,
    Sms,
    Password,
}

impl XunleiMethod {
    pub fn label(self) -> &'static str {
        match self {
            XunleiMethod::Qr => "📱 扫码",
            XunleiMethod::Sms => "📨 手机短信",
            XunleiMethod::Password => "🔑 账号密码",
        }
    }
}

impl LoginDialog {
    pub fn new(drive: String) -> Self {
        Self {
            drive,
            caps: AuthCaps::default(),
            busy: false,
            error: String::new(),
            qr: None,
            qr_texture: None,
            qr_state: QrState::Waiting,
            qr_message: String::new(),
            qr_timer: Instant::now(),
            poll_inflight: false,
            cookie_text: String::new(),
            phone: String::new(),
            sms_code: String::new(),
            sms_hint: String::new(),
            token_text: String::new(),
            tab: LoginTab::Qr,
            xunlei_mode: XunleiLoginMode::default(),
            xunlei_qr_provider: XunleiQrProvider::default(),
            xunlei_method: XunleiMethod::default(),
            xunlei_qr_texture: None,
            xunlei_qr_png: None,
            xunlei_qr_loading: false,
            xunlei_account: String::new(),
            xunlei_password: String::new(),
            xunlei_sms_sent: false,
            xunlei_status: String::new(),
            sms_resend_at: None,
            browser_status: String::new(),
            browser_busy: false,
            browser_device: false,
        }
    }
}

/// 「添加网盘 / 本机」选择对话框（无状态：每一帧从配置计算已有实例数）。
#[derive(Default)]
pub struct AddDriveDialog;

/// 新建文件夹 / 重命名输入框。
pub struct InputDialog {
    pub title: String,
    pub label: String,
    pub value: String,
    pub on_ok: InputAction,
}

#[derive(Debug, Clone)]
pub enum InputAction {
    NewFolder { drive: String, dir: String },
    Rename { drive: String, path: String },
}

pub struct ConfirmDialog {
    pub title: String,
    pub message: String,
    pub danger: bool,
    pub action: ConfirmAction,
}

/// 已确认待执行的目录计划（空目录引导弹窗点「确定」后执行）。
#[derive(Debug, Clone)]
pub struct PendingDirAction {
    pub op: DirPlanOp,
    pub drive_id: String,
    pub folder: String,
    pub plan: DirPlan,
    /// Some(实例id) = 先切换到该实例再执行
    pub switch_to: Option<String>,
}

#[derive(Debug, Clone)]
pub enum ConfirmAction {
    Delete {
        drive: String,
        paths: Vec<String>,
    },
    CancelTasks {
        ids: Vec<String>,
    },
    /// 执行暂存的目录计划（空目录跨账号引导：切换并继续）
    RunPendingDirAction,
}

/// 本地文件选择器用途：上传 / 播放器选片 / 选择外挂字幕。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePickerPurpose {
    Upload,
    /// 选择要上传的本地文件夹（递归上传）
    UploadFolder,
    PlayMedia,
    SubtitleFile,
    /// 选择下载目录（设置页）
    DownloadDir,
    /// 下载前选择本次下载位置（下载按钮弹窗）
    DownloadTo,
}

/// 本地文件选择器。
pub struct FilePicker {
    pub path: PathBuf,
    pub entries: Vec<LocalEntry>,
    pub selected: BTreeSet<PathBuf>,
    pub manual: String,
    pub error: String,
    pub dir_mode: bool,
    /// 选择器用途（决定确认按钮文案与选中后的动作）
    pub purpose: FilePickerPurpose,
}

#[derive(Debug, Clone)]
pub struct LocalEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
}

/// 云端目录选择器（移动/复制/跨盘目标）。
pub struct DirPicker {
    pub drive: String,
    pub path: String,
    pub entries: Vec<RemoteEntry>,
    pub loading: bool,
    pub error: String,
    pub action: DirPickerAction,
}

#[derive(Debug, Clone)]
pub enum DirPickerAction {
    Move {
        paths: Vec<String>,
    },
    Copy {
        paths: Vec<String>,
    },
    /// 跨盘弹窗里点「浏览目标目录」：选完回填跨盘弹窗（不直接执行）
    PickCrossCopy {
        src_drive: String,
        paths: Vec<String>,
    },
}

pub struct ShareDialog {
    pub drive: String,
    pub paths: Vec<String>,
    pub expire_days: u32,
    pub password: String,
    pub busy: bool,
    pub result: Option<ShareInfo>,
    pub error: String,
}

pub struct DetailsDialog {
    pub entry: RemoteEntry,
}

pub struct CrossCopyDialog {
    pub src_drive: String,
    pub paths: Vec<String>,
    pub dst_drive: String,
    pub dst_dir: String,
}

/// 账号详情弹窗（实例、类型、状态 + 账号信息原始字段）。
pub struct AccountDetailsDialog {
    pub instance: String,
    pub kind: DriveKind,
    pub status: AccountStatus,
    pub account: AccountInfo,
}

pub enum Dialog {
    Login(LoginDialog),
    /// 添加网盘 / 本机：先选类型，再创建实例
    AddDrive(AddDriveDialog),
    Input(InputDialog),
    Confirm(ConfirmDialog),
    DirPicker(DirPicker),
    Share(ShareDialog),
    Details(DetailsDialog),
    CrossCopy(CrossCopyDialog),
    AccountDetails(AccountDetailsDialog),
}

/// 工具页标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolsTab {
    Recycle,
    Cloud,
    Records,
    Shares,
    Categories,
}

impl ToolsTab {
    pub fn label(self) -> &'static str {
        match self {
            ToolsTab::Recycle => "回收站",
            ToolsTab::Cloud => "云任务",
            ToolsTab::Records => "上传记录",
            ToolsTab::Shares => "分享管理 / 转存",
            ToolsTab::Categories => "分类浏览",
        }
    }
}

/// 一组异步加载的数据。
#[derive(Debug)]
pub struct LoadBox<T> {
    pub data: Vec<T>,
    pub loading: bool,
    pub error: String,
}

impl<T> Default for LoadBox<T> {
    fn default() -> Self {
        Self {
            data: Vec::new(),
            loading: false,
            error: String::new(),
        }
    }
}

/// 工具页状态。
#[derive(Default)]
pub struct ToolsState {
    pub tab: Option<ToolsTab>,
    /// 已加载的 key：`drive:tab:extra`，用于判断是否需要（重新）加载
    pub loaded_key: String,
    pub recycle: LoadBox<RecycleEntry>,
    pub recycle_selected: BTreeSet<String>,
    pub cloud_tasks: LoadBox<CloudTask>,
    pub cloud_url: String,
    pub cloud_dest: String,
    pub cloud_busy: bool,
    pub records: LoadBox<UploadRecord>,
    pub shares: LoadBox<ShareInfo>,
    pub share_url: String,
    pub share_pwd: String,
    pub share_dest: String,
    pub share_detail: Option<ShareDetail>,
    pub share_busy: bool,
    pub categories: LoadBox<RemoteEntry>,
    pub category: String,
}

/// 顶栏网盘实例按钮的操作（点击/右键菜单）。
enum TopDriveAction {
    Switch(usize),
    Login(String),
    Logout(String),
    Refresh(String),
    AddAccount(DriveKind),
    /// 打开「添加网盘 / 本机」选择对话框（任何状态下都可用）
    OpenAddDialog,
    Remove(String),
}

/// 全局应用状态。
pub struct App {
    pub paths: Paths,
    pub cfg: AppConfig,
    pub cfg_path: PathBuf,
    pub drives: Vec<DriveSlot>,
    pub active: usize,
    /// 顶栏第 2 行（网盘实例标签）实测高度：实例多时会换行，下一帧据此自动调整顶栏高度。
    pub topbar_tabs_h: f32,
    pub page: Page,
    pub browse: HashMap<String, BrowseState>,
    pub transfer: TransferEngine,
    /// 合法替代 / BT 无界面核心任务（与普通传输解耦，传输页展示、可播放）
    pub bt: wp_transfer::bt::BtManager,
    pub bt_input: String,
    pub bt_expected_sha256: String,
    pub tracker_status: Arc<Mutex<String>>,
    pub guard: Arc<Mutex<GuardManager>>,
    pub theme: Theme,
    pub applied_theme: String,
    pub dialog: Option<Dialog>,
    pub file_picker: Option<FilePicker>,
    /// 已选待下载条目（等用户选完下载位置后入队）
    pub pending_download: Option<Vec<RemoteEntry>>,
    /// 跨盘目标目录选择：暂存 (源实例, 待传路径)，目录选完回填跨盘弹窗
    pub pending_cross: Option<(String, Vec<String>)>,
    pub toasts: Vec<Toast>,
    pub log_last_seq: u64,
    pub log_lines: Vec<wp_core::logging::LogLine>,
    pub log_level_filter: wp_core::logging::LogLevel,
    pub log_search: String,
    pub log_auto_scroll: bool,
    /// 设置页草稿（保存后写盘）
    pub settings_draft: SettingsDraft,
    pub tools: ToolsState,
    /// 文件列表缩略图缓存（图片/视频预览）
    pub thumbs: crate::thumbs::ThumbCache,
    /// 播放器页状态：引擎句柄 + 快照 + 字幕/弹幕/AI 面板（pages/player）
    pub player: crate::pages::player::PlayerUi,
    /// 网盘流代理（懒启动；缓存目录 `数据/播放器/缓存/stream`）
    pub stream_proxy: Arc<wp_stream::StreamProxy>,
    /// 当前代理流 token（切换媒体/播放结束时 close）
    pub stream_token: Option<String>,
    /// 独立播放窗口（第二 viewport；共享同一播放器/渲染桥）
    pub player_window: Option<crate::pages::player::PlayerWindowState>,
    /// 当前网盘播放目标（链接过期时重新取链续播用）
    pub remote_target: Option<crate::pages::player::RemotePlayTarget>,
    /// 播放源解析请求序号（防旧请求覆盖新请求）
    pub remote_seq: u64,
    /// 可恢复错误是否已重试取链（每次打开新媒体重置）
    pub remote_retried: bool,
    /// 待首帧后执行的 seek（秒；`--seek-ms`/续播用，避免 open 后立即 seek 触发网络竞态）
    pub pending_seek: Option<f64>,
    /// 网盘流「上游连续失败」可读提示是否已弹（每次打开新媒体重置）
    pub proxy_hint_shown: bool,
    /// 验收钩子：`WP_AUTO_RETRY_ONCE` 是否已自动模拟过一次「重试」
    pub auto_retry_done: bool,
    /// 应用 logo 纹理（顶栏 / 关于页；懒加载一次）
    pub logo: Option<egui::TextureHandle>,
    pub guard_new_word: String,
    pub guard_new_instance_word: String,
    /// 敏感词页当前选择的网盘类型 slug（同网盘多实例共用词库）
    pub guard_sel_kind: String,
    pub loading_accounts: bool,
    /// 账号页上次刷新时间（进入页面 30s 节流自动刷新）
    pub accounts_refresh_at: Option<Instant>,
    /// 按网盘类型记忆上次使用的登录方式（同一网盘多实例共用）
    pub login_tabs: std::collections::HashMap<String, LoginTab>,
    /// 浏览器登录取消标志（线程侧检查；App 不持有浏览器进程）
    pub browser_login_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// 正在浏览器登录的实例 id（用于关闭对话框时提示/取消）
    pub browser_login_drive: Option<String>,
    /// 光鸭浏览器登录：等 begin_qr 拿到授权页 URL 后打开内置窗口
    pub browser_device_pending: Option<String>,
    /// 迅雷“类光鸭”登录：后台离屏 Chromium 会话（二维码/账号密码/短信）。
    pub xunlei_login_tx: Option<std::sync::mpsc::Sender<crate::browser_login::XunleiCmd>>,
    pub xunlei_login_drive: Option<String>,
    pub xunlei_login_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    pub event_tx: Sender<Event>,
    pub event_rx: Receiver<Event>,
    pub rt: Option<tokio::runtime::Handle>,
    pub ctx: Option<egui::Context>,
    /// 开发/验收：启动参数
    pub dev: DevOptions,
    pub frames: u64,
    /// 验收用：`--wait-media-ms` 是否已执行（只阻塞一次）
    pub waited_media: bool,
    pub last_transfer_tick: Instant,
    pub transfer_snapshot: Vec<TransferTask>,
    pub transfer_stats: TransferStats,
    /// 空目录跨账号引导：待确认执行的目录计划
    pub pending_dir_action: Option<PendingDirAction>,
}

#[derive(Debug, Clone, Default)]
pub struct SettingsDraft {
    pub small_threshold_mb: u64,
    pub small_concurrency: usize,
    pub large_concurrency: usize,
    pub retry: u32,
    pub adaptive: bool,
    pub speed_limit_mbps: u64,
    pub segments: usize,
    pub segment_threshold_mb: u64,
    pub resume: bool,
    pub aria2: bool,
    pub aria2_connections: usize,
    pub aria2_path: String,
    pub content_first: bool,
    pub legal_mirrors: bool,
    pub legal_other_drives: bool,
    pub legal_ipfs_webseed: bool,
    pub bt_aria2: bool,
    pub bt_libtorrent: bool,
    pub bt_trackers: bool,
    pub bt_trackers_mode: String,
    pub bt_trackers_update_hours: u32,
    pub bt_max_peers: usize,
    pub bt_listen_port: u16,
    pub bt_seed_time_min: u32,
    pub bt_python: String,
    pub ipfs_gateway: String,
    pub mirror_urls_text: String,
    pub flash_precheck: bool,
    pub theme: String,
    pub font_path: String,
    pub download_dir: String,
    pub guard_enabled: bool,
    pub guard_action: wp_core::config::GuardAction,
    pub keep_failed_temp: bool,
}

#[derive(Debug, Clone, Default)]
pub struct DevOptions {
    pub screenshot: Option<PathBuf>,
    pub initial_drive: Option<String>,
    pub initial_page: Option<String>,
    pub exit_after_frames: Option<u64>,
    /// 验收用：启动即打开某个对话框（login/newfolder/rename/delete/move/share/crosscopy/details/filepicker）
    pub dialog: Option<String>,
    /// 验收用：启动后直接导航到的逻辑路径
    pub initial_path: Option<String>,
    /// 验收用：工具页默认标签（recycle/cloud/records/shares/categories）
    pub tools_tab: Option<String>,
    /// 验收用：第 4 帧时阻塞等待毫秒数（真实账号截图等待网络数据用）
    pub wait_ms: Option<u64>,
    /// 验收用：启动即用播放器打开该本地媒体文件（真实 libmpv 播放截图）
    pub media: Option<PathBuf>,
    /// 验收用：启动即播放网盘文件（drive_id, 远端路径）；配合 `WP_DATA_DIR=出/真机联调数据`
    pub play_remote: Option<(String, String)>,
    /// 验收用：打开媒体后 seek 到指定毫秒（网盘播放 seek 截图）
    pub seek_ms: Option<u64>,
    /// 验收用：媒体打开（has_media）后阻塞等待毫秒数（网盘流首帧/缓冲慢时用）
    pub wait_media_ms: Option<u64>,
}

impl App {
    pub fn new(
        paths: Paths,
        cfg: AppConfig,
        rt: tokio::runtime::Handle,
        dev: DevOptions,
        cc: &eframe::CreationContext<'_>,
    ) -> Self {
        paths.ensure();
        let cfg_path = paths.config_file();
        // 日志
        wp_core::logging::init(
            &paths.log_dir(),
            wp_core::logging::LogLevel::parse(&cfg.ui.log_level),
            true,
        );
        log_info!(
            "应用",
            "启动 {} v{}",
            wp_core::APP_NAME,
            wp_core::APP_VERSION
        );
        // 清理上次异常退出留下的内置登录内核/临时配置（正常关闭由 on_exit 负责）
        crate::browser_login::sweep_stale(&paths.root);
        log_info!(
            "应用",
            "数据目录：{}（{}）",
            paths.root.display(),
            if paths.portable {
                "绿色模式"
            } else {
                "用户目录模式"
            }
        );
        // 主题
        let theme = theme::by_name(&cfg.ui.theme);
        // 敏感词守卫
        let guard = Arc::new(Mutex::new(GuardManager::load(
            &paths.sensitive_file(),
            cfg.guard.action,
            cfg.guard.enabled,
        )));
        // 传输引擎
        let download_dir = cfg.resolved_download_dir(&paths);
        let bt_download_dir = download_dir.clone();
        let options = EngineOptions {
            transfer: cfg.transfer.clone(),
            download: cfg.download.clone(),
            cache_dir: paths.cache_dir(),
            tasks_file: paths.tasks_file(),
            download_dir,
            keep_failed_temp: cfg.keep_failed_temp,
            guard: Some(Arc::new(SharedGuard(guard.clone()))),
        };
        let mut transfer = TransferEngine::new(options);
        transfer.set_runtime(rt.clone());
        transfer.load();
        // 合法替代 / 无界面 BT 核心（与普通传输解耦）
        let bt = wp_transfer::bt::BtManager::new(
            cfg.download.clone(),
            paths.root.clone(),
            bt_download_dir,
        );
        bt.set_runtime(rt.clone());
        let loaded_bt = bt.load();
        if loaded_bt > 0 {
            wp_core::log_info!("BT", "已加载 {} 条 BT 历史任务（未完成的已标为取消）", loaded_bt);
        }
        // 网盘实例
        let mut drives = Vec::new();
        for dcfg in cfg.drives.clone() {
            if !dcfg.enabled {
                continue;
            }
            let slot = Self::build_slot(&paths, &dcfg);
            drives.push(slot);
        }
        // 敏感词守卫：旧版本按「实例 id」存词，现统一按「网盘类型」共享（同一网盘多账号通用），
        // 并清除本机/演示网盘的词库（本机上传不需要敏感词守卫）。
        let kind_pairs: Vec<(String, String)> = cfg
            .drives
            .iter()
            .map(|d| (d.id.clone(), d.kind.slug().to_string()))
            .collect();
        if let Ok(mut g) = guard.lock() {
            g.migrate(&kind_pairs);
        }
        // 按实例 id 在**已加载槽位**里定位（不能用 cfg.drives 的下标：
        // 被禁用/初始化跳过的实例会让下标错位，导致启动时选错网盘/账号）。
        let slot_idx = |id: &str| drives.iter().position(|s| s.id() == id);
        let active = dev
            .initial_drive
            .as_deref()
            .and_then(slot_idx)
            .or_else(|| slot_idx(&cfg.ui.last_drive))
            .unwrap_or(0);
        let page = match dev.initial_page.as_deref() {
            Some("player") => Page::Player,
            Some("transfers") => Page::Transfers,
            Some("ai") => Page::Ai,
            Some("tools") => Page::Tools,
            Some("settings") => Page::Settings,
            Some("accounts") => Page::Accounts,
            Some("logs") => Page::Logs,
            Some("guard") => Page::Guard,
            Some("about") => Page::About,
            _ => Page::Browser,
        };
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let mut player = crate::pages::player::PlayerUi::new(event_tx.clone());
        // 真实 libmpv 引擎 + Mode A 渲染桥：启动时尝试一次；失败时记录原因并明确提示，
        // **不会**再把用户点开的网盘/本地视频悄悄替换成 MockEngine 演示画面。
        // WP_PLAYER_ENGINE=mock 可强制 Mock（无 libmpv 环境/CI 截图）。
        player.init_real_engine(cc.get_proc_address.clone(), cc.egui_ctx.clone());
        // 秒传加速面板/开关镜像：启动时从持久化配置同步，避免“配置已开但面板显示关”。
        player.flash.enabled = cfg.download.flash_precheck;
        match &player.real_engine_error {
            Some(err) => wp_core::log_error!(
                "播放器",
                "真实播放引擎不可用（不会回退演示画面）：{err}"
            ),
            None => wp_core::log_info!(
                "播放器",
                "真实播放引擎已就绪（libmpv + Mode A 渲染桥）"
            ),
        }
        // 网盘流代理：懒启动（首次解析网盘播放源时才监听本地端口）；缓存目录 数据/播放器/缓存/stream
        let stream_cache = paths.root.join("播放器").join("缓存").join("stream");
        let _ = std::fs::create_dir_all(&stream_cache);
        let stream_proxy = Arc::new(wp_stream::StreamProxy::new(wp_stream::StreamConfig {
            cache_dir: stream_cache,
            // 4K60 高码率（本机实测 2.9GB / 21:37 ≈ 18Mbps）在弱网判定后若只预读 32MB 仅约 14s，
            // 网络一抖动就缓冲卡顿；提高到 64MB（≈28s）给播放器更大的抗抖动余量。
            // 正常网络仍用默认 128MB；seek 时由 seek_priority 暂停预读、优先目标块。
            weak_readahead_bytes: 64 * 1024 * 1024,
            ..Default::default()
        }));
        let settings_draft = settings_from_config(&cfg);
        let guard_sel_kind = drives
            .get(active)
            .map(|s| s.cfg.kind.slug().to_string())
            .unwrap_or_else(|| "baidu".into());
        let mut app = Self {
            paths,
            cfg,
            cfg_path,
            drives,
            active,
            topbar_tabs_h: 28.0,
            page,
            browse: HashMap::new(),
            transfer,
            bt,
            bt_input: String::new(),
            bt_expected_sha256: String::new(),
            tracker_status: Arc::new(Mutex::new("XIU2 trackers：尚未更新（首次 BT 任务会自动获取）".into())),
            guard,
            theme,
            applied_theme: String::new(),
            dialog: None,
            file_picker: None,
            pending_download: None,
            pending_cross: None,
            toasts: Vec::new(),
            log_last_seq: 0,
            log_lines: Vec::new(),
            log_level_filter: wp_core::logging::LogLevel::Debug,
            log_search: String::new(),
            log_auto_scroll: true,
            settings_draft,
            tools: ToolsState {
                tab: Some(ToolsTab::Recycle),
                ..Default::default()
            },
            thumbs: crate::thumbs::ThumbCache::default(),
            player,
            stream_proxy,
            stream_token: None,
            player_window: None,
            remote_target: None,
            remote_seq: 0,
            remote_retried: false,
            pending_seek: None,
            proxy_hint_shown: false,
            auto_retry_done: false,
            logo: None,
            guard_new_word: String::new(),
            guard_new_instance_word: String::new(),
            guard_sel_kind,
            loading_accounts: false,
            accounts_refresh_at: None,
            login_tabs: std::collections::HashMap::new(),
            browser_login_cancel: None,
            browser_login_drive: None,
            browser_device_pending: None,
            xunlei_login_tx: None,
            xunlei_login_drive: None,
            xunlei_login_cancel: None,
            event_tx,
            event_rx,
            rt: Some(rt),
            ctx: None,
            dev,
            frames: 0,
            waited_media: false,
            last_transfer_tick: Instant::now(),
            transfer_snapshot: Vec::new(),
            transfer_stats: TransferStats::default(),
            pending_dir_action: None,
        };
        // 启动恢复的任务只有实例 id，没有驱动对象；先绑定到当前实例，
        // 否则继续/重试会报「缺少网盘实例」，首次绑定的 Queued 任务会自动调度。
        app.rebind_transfer_drives();
        app.refresh_all_accounts();
        if let Some(slot) = app.drives.get(app.active) {
            let id = slot.id().to_string();
            app.load_dir_for(&id, "/");
        }
        if let Some(tab) = app.dev.tools_tab.clone() {
            app.tools.tab = Some(match tab.as_str() {
                "cloud" => ToolsTab::Cloud,
                "records" => ToolsTab::Records,
                "shares" => ToolsTab::Shares,
                "categories" => ToolsTab::Categories,
                _ => ToolsTab::Recycle,
            });
            app.tools.loaded_key.clear();
        }
        if let Some(path) = app.dev.initial_path.clone() {
            let id = app.active_drive_id();
            app.navigate_drive(&id, &path, false);
        }
        if let Some(name) = app.dev.dialog.clone() {
            app.open_dev_dialog(&name);
        }
        // 启动即打开媒体（验收/截图用）
        if let Some((drive, path)) = app.dev.play_remote.clone() {
            // `--play-remote <drive> <path>`：网盘真实播放（需 WP_DATA_DIR=出/真机联调数据 会话）
            app.page = Page::Player;
            app.start_remote_resolve(drive, path, 0.0, None);
            app.toasts.clear();
        } else if let Some(media) = app.dev.media.clone() {
            app.open_player_local_file(media);
            app.follow_dev_seek();
            // 启动自动打开不弹提示条：截图回归画面要干净
            app.toasts.clear();
        } else if app.page == Page::Player {
            // 播放器页：`--page player` 时自动用演示引擎打开演示媒体（截图回归/验收用）
            // WP_PLAYER_EMPTY=1 时跳过自动演示媒体，用于截空态（验证已去掉重复按钮行）。
            if std::env::var("WP_PLAYER_EMPTY").is_err() {
                app.open_player_demo();
                app.toasts.clear();
                // 截图/验收：WP_PLAYER_SECONDARY=1 时启用副字幕占位，用于验证“副字幕在主字幕下方”。
                if std::env::var("WP_PLAYER_SECONDARY").is_ok() {
                    app.player.subtitle.secondary_visible = true;
                    app.player.subtitle.secondary_cue =
                        Some("AI 译文副字幕（应显示在主字幕下方）".into());
                }
                if std::env::var("WP_PLAYER_AI_ENABLED").is_ok() {
                    app.player.ai.set_enabled(true);
                }
            }
        }
        // 验收钩子：WP_DEMO_HLS_HINT=1 → 注入「HLS 直连 + 连续缓冲 9s」状态，截图验证带宽不足提示
        if cfg!(feature = "acceptance")
            && std::env::var("WP_DEMO_HLS_HINT").is_ok()
            && app.page == Page::Player
        {
            app.player.force_hls_bandwidth_hint_for_demo();
            wp_core::log_info!("播放器", "验收：注入 HLS 带宽不足提示（WP_DEMO_HLS_HINT）");
        }
        // 验收钩子：WP_DEMO_DOWNLOAD_DIR=<0|1>:<远端目录路径> → 模拟「勾选目录→下载」，
        // 用于无头验证「目录预扫描 → 逐文件任务 / 空目录不建任务」。
        if cfg!(feature = "acceptance") && std::env::var("WP_DEMO_DOWNLOAD_DIR").is_ok() {
            if let Ok(spec) = std::env::var("WP_DEMO_DOWNLOAD_DIR") {
                if let Some((isdir, path)) = spec.split_once(':') {
                    let name = path
                        .rsplit('/')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("目录")
                        .to_string();
                    let entry = if isdir.trim() == "1" {
                        RemoteEntry::dir(&name, path)
                    } else {
                        RemoteEntry::file(&name, path, 0)
                    };
                    wp_core::log_info!(
                        "界面",
                        "验收：模拟下载选择 {}（is_dir={}）",
                        path,
                        entry.is_dir
                    );
                    app.enqueue_download_entries(&[entry]);
                }
            }
        }
        // 验收钩子：WP_DEMO_DOWNLOAD_TO=<远端文件路径>|<本地目录> → 打开下载位置弹窗并确认，
        // 验证「选位置→记住→按位置入队」全链路（不污染默认目录）。
        #[cfg(feature = "acceptance")]
        if let Ok(spec) = std::env::var("WP_DEMO_DOWNLOAD_TO") {
            if cfg!(feature = "acceptance") {
                if let Some((path, dest)) = spec.split_once('|') {
                    let name = path
                        .rsplit('/')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("下载文件")
                        .to_string();
                    app.open_download_destination_picker(vec![RemoteEntry::file(name, path, 0)]);
                    app.pick_dir_result(PathBuf::from(dest), FilePickerPurpose::DownloadTo);
                }
            }
        }
        // 验收钩子：WP_DEMO_UPLOAD_FOLDER=<本地目录> → 模拟「上传文件夹」选择。
        if cfg!(feature = "acceptance") && std::env::var("WP_DEMO_UPLOAD_FOLDER").is_ok() {
            if let Ok(folder) = std::env::var("WP_DEMO_UPLOAD_FOLDER") {
                wp_core::log_info!("界面", "验收：模拟上传文件夹选择 {folder}");
                app.enqueue_upload_folder(PathBuf::from(folder));
            }
        }
        // 验收钩子：WP_DEMO_CROSSCOPY_DIR=<源路径>|<目标实例id>|<目标目录>
        if cfg!(feature = "acceptance") && std::env::var("WP_DEMO_CROSSCOPY_DIR").is_ok() {
            if let Ok(spec) = std::env::var("WP_DEMO_CROSSCOPY_DIR") {
                let parts: Vec<&str> = spec.split('|').collect();
                if parts.len() == 3 {
                    wp_core::log_info!("界面", "验收：模拟跨盘目录选择 {}", parts[0]);
                    app.enqueue_cross_copy_split(
                        Vec::new(),
                        vec![parts[0].to_string()],
                        parts[1],
                        parts[2],
                    );
                }
            }
        }
        if cfg!(feature = "acceptance")
            && std::env::var("WP_DEMO_HLS_TIMEOUT").is_ok()
            && app.page == Page::Player
        {
            app.player.force_hls_timeout_hint_for_demo();
            wp_core::log_info!(
                "播放器",
                "验收：注入 HLS 跳转超时提示（WP_DEMO_HLS_TIMEOUT）"
            );
        }
        // 自动探测本地 ffmpeg / whisper-cli / ggml 模型（只填空字段，不覆盖用户配置）
        let ai_root = app.paths.root.clone();
        // 先载入用户保存的 AI 配置（AI配置.json；API Key 默认不落盘），再用自动探测补空缺。
        app.player.ai.load_saved(&ai_root);
        app.player.ai.autodetect_tools(&ai_root);
        app
    }

    /// 验收/截图用：按名字打开一个代表性对话框。
    fn open_dev_dialog(&mut self, name: &str) {
        let drive = self.active_drive_id();
        let sample = RemoteEntry::file("示例影片-4K.mp4", "/影视/示例影片-4K.mp4", 4_500_000_000)
            .with_id("fake-0000")
            .with_modified(wp_core::util::now_ts() - 86400)
            // 验收截图：详情弹窗里展示缩略图预览（演示盘支持）
            .with_thumbnail(Some("demo-thumb://影视/示例影片-4K.mp4".into()));
        match name {
            "login" => {
                self.open_login_dialog();
                #[cfg(feature = "acceptance")]
                if cfg!(feature = "acceptance") {
                    let tab = std::env::var("WP_DEMO_LOGIN_TAB").ok();
                    let cookie = std::env::var("WP_DEMO_LOGIN_COOKIE").ok();
                    let phone = std::env::var("WP_DEMO_LOGIN_PHONE").ok();
                    if let Some(Dialog::Login(d)) = self.dialog.as_mut() {
                        if let Some(tab) = tab.as_deref() {
                            d.tab = match tab {
                                "qr" => LoginTab::Qr,
                                "cookie" => LoginTab::Cookie,
                                "sms" => LoginTab::Sms,
                                "token" => LoginTab::Token,
                                "browser" => LoginTab::Browser,
                                _ => d.tab,
                            };
                        }
                        if let Some(text) = cookie {
                            d.cookie_text = text;
                        }
                        if let Some(phone) = phone {
                            d.phone = phone;
                        }
                        d.busy = false;
                    }
                }
            }
            "newfolder" => {
                self.dialog = Some(Dialog::Input(InputDialog {
                    title: "新建文件夹".into(),
                    label: "文件夹名称".into(),
                    value: "新建文件夹".into(),
                    on_ok: InputAction::NewFolder {
                        drive,
                        dir: "/".into(),
                    },
                }));
            }
            "rename" => {
                self.dialog = Some(Dialog::Input(InputDialog {
                    title: "重命名".into(),
                    label: "新名称".into(),
                    value: "示例影片-4K.mp4".into(),
                    on_ok: InputAction::Rename {
                        drive,
                        path: "/影视/示例影片-4K.mp4".into(),
                    },
                }));
            }
            "delete" => {
                self.dialog = Some(Dialog::Confirm(ConfirmDialog {
                    title: "删除确认".into(),
                    message: "确认删除选中的 2 项？\n/影视/示例影片-4K.mp4\n/文档/使用说明.txt\n\n（目录会连同其中内容一起删除）".into(),
                    danger: true,
                    action: ConfirmAction::Delete {
                        drive,
                        paths: vec![
                            "/影视/示例影片-4K.mp4".into(),
                            "/文档/使用说明.txt".into(),
                        ],
                    },
                }));
            }
            "move" => self.open_dir_picker(DirPickerAction::Move {
                paths: vec!["/影视/示例影片-4K.mp4".into()],
            }),
            "share" => {
                self.dialog = Some(Dialog::Share(ShareDialog {
                    drive,
                    paths: vec!["/影视/示例影片-4K.mp4".into()],
                    expire_days: 7,
                    password: String::new(),
                    busy: false,
                    result: None,
                    error: String::new(),
                }));
            }
            "crosscopy" => {
                let dst = self
                    .drives
                    .iter()
                    .find(|s| s.id() != self.active_drive_id() && s.drive.is_some())
                    .map(|s| s.id().to_string())
                    .unwrap_or_default();
                self.dialog = Some(Dialog::CrossCopy(CrossCopyDialog {
                    src_drive: drive,
                    paths: vec!["/影视/示例影片-4K.mp4".into()],
                    dst_drive: dst,
                    dst_dir: "/备份".into(),
                }));
            }
            "details" => {
                self.dialog = Some(Dialog::Details(DetailsDialog { entry: sample }));
            }
            "filepicker" => self.open_file_picker(false),
            "crosspick" => {
                let drive = self.active_drive_id();
                let dst = self
                    .drives
                    .iter()
                    .find(|s| {
                        s.id() != drive
                            && s.drive.is_some()
                            && s.cfg.kind == wp_core::model::DriveKind::Guangya
                    })
                    .or_else(|| {
                        self.drives
                            .iter()
                            .find(|s| s.id() != drive && s.drive.is_some())
                    })
                    .map(|s| s.id().to_string())
                    .unwrap_or_else(|| drive.clone());
                self.pending_cross = Some((drive.clone(), vec!["/影视".into()]));
                self.open_dir_picker_at(
                    &dst,
                    "/",
                    DirPickerAction::PickCrossCopy {
                        src_drive: drive,
                        paths: vec!["/影视".into()],
                    },
                );
            }
            "download_to" => self.open_download_destination_picker(vec![
                RemoteEntry::file("示例影片-4K.mp4", "/影视/示例影片-4K.mp4", 4_500_000_000)
                    .with_id("fake-0000"),
                RemoteEntry::file("使用说明.txt", "/文档/使用说明.txt", 2048),
            ]),
            _ => {}
        }
    }

    fn build_slot(paths: &Paths, dcfg: &DriveConfig) -> DriveSlot {
        let init = DriveInit {
            id: dcfg.id.clone(),
            name: dcfg.display_name().to_string(),
            data_dir: paths.account_path(&dcfg.id),
            threads: dcfg.threads,
            verbose: false,
        };
        let created: wp_core::Result<Arc<dyn Drive>> = match dcfg.kind {
            DriveKind::Baidu => wp_drive_baidu::create(init),
            DriveKind::Quark => wp_drive_quark::create(init),
            DriveKind::Guangya => wp_drive_guangya::create(init),
            DriveKind::Xunlei => wp_drive_xunlei::create(init),
            DriveKind::Unicom => wp_drive_unicom::create(init),
            DriveKind::Yidong => wp_drive_yidong::create(init),
            DriveKind::Feijipan => wp_drive_feijipan::create(init),
            DriveKind::PikPak => wp_drive_pikpak::create(init),
            DriveKind::Gdrive => wp_drive_gdrive::create(init),
            DriveKind::Pan123 => wp_drive_pan123::create(init),
            DriveKind::Weiyun => wp_drive_weiyun::create(init),
            DriveKind::Ctfile => wp_drive_ctfile::create(init),
            DriveKind::Mega => wp_drive_mega::create(init),
            DriveKind::Alipan => wp_drive_alipan::create(init),
            DriveKind::Tianyi => wp_drive_tianyi::create(init),
            DriveKind::OneDrive => wp_drive_onedrive::create(init),
            DriveKind::Uc => wp_drive_uc::create(init),
            DriveKind::Local => wp_drive::local::create(init),
            DriveKind::Fake => wp_drive::fake::create(init),
        };
        match created {
            Ok(drive) => {
                log_info!("网盘", "已加载实例 {}（{}）", dcfg.id, dcfg.display_name());
                DriveSlot {
                    cfg: dcfg.clone(),
                    drive: Some(drive),
                    account: None,
                    status: AccountStatus::Unknown,
                    init_error: None,
                }
            }
            Err(e) => {
                log_error!("网盘", "实例 {} 初始化失败：{e}", dcfg.id);
                DriveSlot {
                    cfg: dcfg.clone(),
                    drive: None,
                    account: None,
                    status: AccountStatus::Failed(e.to_string()),
                    init_error: Some(e.to_string()),
                }
            }
        }
    }

    // ───────────── 查询辅助 ─────────────

    pub fn active_slot(&self) -> Option<&DriveSlot> {
        self.drives.get(self.active)
    }

    pub fn active_drive(&self) -> Option<Arc<dyn Drive>> {
        self.drives.get(self.active).and_then(|s| s.drive.clone())
    }

    pub fn slot_by_id(&self, id: &str) -> Option<&DriveSlot> {
        self.drives.iter().find(|s| s.id() == id)
    }

    pub fn slot_idx(&self, id: &str) -> Option<usize> {
        self.drives.iter().position(|s| s.id() == id)
    }

    pub fn browse_mut(&mut self, drive: &str) -> &mut BrowseState {
        self.browse.entry(drive.to_string()).or_default()
    }

    pub fn browse_ref(&self, drive: &str) -> Option<&BrowseState> {
        self.browse.get(drive)
    }

    pub fn active_browse(&self) -> Option<&BrowseState> {
        self.drives
            .get(self.active)
            .and_then(|s| self.browse.get(s.id()))
    }

    pub fn toast(&mut self, kind: ToastKind, text: impl Into<String>) {
        let text = text.into();
        // 同样内容 1 秒内不重复
        if self
            .toasts
            .iter()
            .any(|t| t.text == text && t.at.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        match kind {
            ToastKind::Error => log_error!("界面", "{text}"),
            ToastKind::Warn => log_warn!("界面", "{text}"),
            _ => log_info!("界面", "{text}"),
        }
        self.toasts.push(Toast {
            kind,
            text,
            at: Instant::now(),
        });
        if self.toasts.len() > 6 {
            self.toasts.remove(0);
        }
    }

    /// 在 tokio 上跑一个异步事件回传任务。
    pub fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = Event> + Send + 'static,
    {
        let Some(rt) = &self.rt else {
            log_warn!("应用", "tokio runtime 尚未就绪，操作被丢弃");
            return;
        };
        let tx = self.event_tx.clone();
        let ctx = self.ctx.clone();
        rt.spawn(async move {
            let ev = fut.await;
            let _ = tx.send(ev);
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
    }

    // ───────────── 网盘操作 ─────────────

    pub fn refresh_all_accounts(&mut self) {
        self.loading_accounts = true;
        let list: Vec<(String, Arc<dyn Drive>)> = self
            .drives
            .iter_mut()
            .filter_map(|s| {
                if let Some(d) = &s.drive {
                    s.status = AccountStatus::Checking;
                    Some((s.id().to_string(), d.clone()))
                } else {
                    None
                }
            })
            .collect();
        for (id, drive) in list {
            self.spawn(async move {
                Event::AccountChecked {
                    drive: id,
                    result: drive.account().await,
                }
            });
        }
        self.loading_accounts = false;
    }

    pub fn refresh_account(&mut self, drive_id: &str) {
        if let Some(slot) = self.drives.iter_mut().find(|s| s.id() == drive_id) {
            if let Some(d) = slot.drive.clone() {
                slot.status = AccountStatus::Checking;
                let id = drive_id.to_string();
                self.spawn(async move {
                    Event::AccountChecked {
                        drive: id,
                        result: d.account().await,
                    }
                });
            }
        }
    }

    pub fn load_dir_for(&mut self, drive_id: &str, path: &str) {
        let Some(slot) = self.drives.iter().find(|s| s.id() == drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            let st = self.browse_mut(drive_id);
            st.error = Some("该网盘未初始化成功，无法浏览".into());
            st.loading = false;
            return;
        };
        let path = norm_path(path);
        let token = {
            let st = self.browse_mut(drive_id);
            st.token += 1;
            st.loading = true;
            st.error = None;
            st.token
        };
        let id = drive_id.to_string();
        let p = path.clone();
        self.spawn(async move {
            let result = drive.list(&p).await;
            Event::Listed {
                drive: id,
                path: p,
                token,
                result,
            }
        });
    }

    pub fn navigate(&mut self, path: &str) {
        let Some(slot) = self.drives.get(self.active) else {
            return;
        };
        let id = slot.id().to_string();
        self.navigate_drive(&id, path, true);
    }

    pub fn navigate_drive(&mut self, drive_id: &str, path: &str, push_history: bool) {
        let path = norm_path(path);
        let current = self
            .browse
            .get(drive_id)
            .map(|s| s.path.clone())
            .unwrap_or_else(|| "/".into());
        {
            let st = self.browse_mut(drive_id);
            if push_history && st.path != path {
                st.back.push(st.path.clone());
                st.forward.clear();
                if st.back.len() > 100 {
                    st.back.remove(0);
                }
            }
            st.path = path.clone();
            st.selected.clear();
        }
        self.load_dir_for(drive_id, &path);
        let _ = current;
    }

    pub fn go_back(&mut self) {
        let Some(slot) = self.drives.get(self.active) else {
            return;
        };
        let id = slot.id().to_string();
        let target = {
            let st = self.browse_mut(&id);
            let Some(prev) = st.back.pop() else { return };
            st.forward.push(st.path.clone());
            prev
        };
        {
            let st = self.browse_mut(&id);
            st.path = target.clone();
            st.selected.clear();
        }
        self.load_dir_for(&id, &target);
    }

    pub fn go_forward(&mut self) {
        let Some(slot) = self.drives.get(self.active) else {
            return;
        };
        let id = slot.id().to_string();
        let target = {
            let st = self.browse_mut(&id);
            let Some(next) = st.forward.pop() else { return };
            st.back.push(st.path.clone());
            next
        };
        {
            let st = self.browse_mut(&id);
            st.path = target.clone();
            st.selected.clear();
        }
        self.load_dir_for(&id, &target);
    }

    pub fn open_entry(&mut self, entry: &RemoteEntry) {
        if entry.is_dir {
            let drive_id = self.active_slot().map(|s| s.id().to_string());
            if let Some(id) = drive_id {
                self.navigate_drive(&id, &entry.path, true);
            }
        } else if crate::pages::player::is_media_file(&entry.name) {
            // 播放器入口：双击/Enter 视频/音频文件直接进播放器页
            self.open_player_remote_entry(entry);
        } else {
            self.dialog = Some(Dialog::Details(DetailsDialog {
                entry: entry.clone(),
            }));
        }
    }

    /// 当前选中条目（无选中时返回 None）。
    pub fn selected_entries(&self) -> Vec<RemoteEntry> {
        let Some(slot) = self.active_slot() else {
            return Vec::new();
        };
        let Some(st) = self.browse.get(slot.id()) else {
            return Vec::new();
        };
        st.entries
            .iter()
            .filter(|e| st.selected.contains(&e.path))
            .cloned()
            .collect()
    }

    pub fn active_drive_id(&self) -> String {
        self.drives
            .get(self.active)
            .map(|s| s.id().to_string())
            .unwrap_or_default()
    }

    // ───────────── 传输 ─────────────

    pub fn enqueue_upload_files(&mut self, files: &[PathBuf]) {
        let Some(drive) = self.active_drive() else {
            self.toast(ToastKind::Error, "当前网盘不可用");
            return;
        };
        let dir = self
            .active_browse()
            .map(|s| s.path.clone())
            .unwrap_or_else(|| "/".into());
        if files.is_empty() {
            self.toast(ToastKind::Warn, "没有选择要上传的文件");
            return;
        }
        let target_id = self.active_drive_id();
        if !self.ensure_target_writable(&target_id) {
            return;
        }
        for f in files {
            self.transfer
                .enqueue_upload(drive.clone(), f.clone(), dir.clone());
        }
        self.toast(
            ToastKind::Success,
            format!("已加入上传队列：{} 个文件 → {}", files.len(), dir),
        );
        self.page = Page::Transfers;
    }

    /// 上传本地文件夹：本地同步遍历（快），按文件展开成独立上传任务；
    /// 空目录不建任务并明确提示，空子目录异步补建到远端。
    /// 上传本地文件夹：本地扫描 → plan_upload → 逐文件上传任务 + 空子目录补建。
    pub fn enqueue_upload_folder(&mut self, path: PathBuf) {
        let Some(drive) = self.active_drive() else {
            self.toast(ToastKind::Error, "当前网盘不可用");
            return;
        };
        let drive_id = self.active_drive_id();
        if !self.ensure_target_writable(&drive_id) {
            return;
        }
        let dst_root = self
            .active_browse()
            .map(|s| s.path.clone())
            .unwrap_or_else(|| "/".into());
        let folder = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "文件夹".into());
        match wp_transfer::scan_local_dir(&path) {
            Err(e) => self.toast(ToastKind::Error, format!("扫描本地文件夹失败：{e}")),
            Ok(scan) => {
                let target_root = remote_join(&dst_root, &folder);
                let plan = wp_transfer::plan::plan_upload(&scan, &target_root);
                if plan.files.is_empty() {
                    self.toast(
                        ToastKind::Warn,
                        format!(
                            "本地文件夹「{folder}」为空：0 个文件 / {} 个子目录，未创建任务",
                            plan.dirs_to_ensure.len().saturating_sub(1)
                        ),
                    );
                    return;
                }
                // 空子目录后台补建（含目标根），保留目录结构。
                let dirs = plan.dirs_to_ensure.clone();
                let drive2 = drive.clone();
                let did = drive_id.clone();
                let count = dirs.len();
                self.spawn(async move {
                    let mut error: Option<String> = None;
                    for d in dirs {
                        if let Err(e) = drive2.ensure_dir(&d).await {
                            error = Some(e.to_string());
                            break;
                        }
                    }
                    Event::DirsEnsured {
                        drive: did,
                        count,
                        error,
                    }
                });
                let n = plan.files.len();
                for f in &plan.files {
                    self.transfer.enqueue_upload(
                        drive.clone(),
                        PathBuf::from(&f.source),
                        f.dst_dir.clone(),
                    );
                }
                self.toast(
                    ToastKind::Success,
                    format!("已加入上传队列：{n} 个文件（文件夹「{folder}」）"),
                );
                self.page = Page::Transfers;
            }
        }
    }

    /// 下载按钮：先弹窗让用户选择本次下载位置，再按计划入队。
    pub fn open_download_destination_picker(&mut self, entries: Vec<RemoteEntry>) {
        if entries.is_empty() {
            self.toast(ToastKind::Warn, "没有选择要下载的条目");
            return;
        }
        self.pending_download = Some(entries);
        let start = self.download_dir();
        self.open_picker_with_purpose(true, FilePickerPurpose::DownloadTo, start);
    }

    /// 按默认下载目录入队（CLI/验收钩子兼容入口）。
    pub fn enqueue_download_entries(&mut self, entries: &[RemoteEntry]) {
        let dest = self.download_dir();
        self.enqueue_download_entries_to(entries, &dest);
    }

    /// 把选中条目展开成下载任务，落盘到 `dest`。
    pub fn enqueue_download_entries_to(&mut self, entries: &[RemoteEntry], dest: &Path) {
        let Some(drive) = self.active_drive() else {
            return;
        };
        let _ = std::fs::create_dir_all(dest);
        let drive_id = self.active_drive_id();
        let mut files = 0usize;
        for e in entries.iter().filter(|e| !e.is_dir) {
            self.transfer
                .enqueue_download(drive.clone(), e.path.clone(), Some(dest.join(&e.name)));
            files += 1;
        }
        // 目录：异步遍历源目录（plan 层统一规划）→ 按文件建任务；空目录去其他账号找同路径。
        let dirs: Vec<RemoteEntry> = entries.iter().filter(|e| e.is_dir).cloned().collect();
        if !dirs.is_empty() {
            self.toast(
                ToastKind::Info,
                format!("正在扫描 {} 个目录（计划层展开为文件任务）…", dirs.len()),
            );
            for e in dirs {
                let drive = drive.clone();
                let did = drive_id.clone();
                let folder = e.name.clone();
                let root = e.path.clone();
                let base = dest.join(&e.name);
                self.spawn(async move {
                    let result: std::result::Result<DirPlan, String> =
                        match wp_transfer::scan_remote_dir(&drive, &root).await {
                            Err(e) => Err(format!("读取源目录失败：{e}")),
                            Ok(scan) => {
                                let plan = wp_transfer::plan::plan_download(
                                    &scan,
                                    &root,
                                    &base,
                                    |p, s| {
                                        s > 0
                                            && std::fs::metadata(p)
                                                .map(|m| m.is_file() && m.len() == s)
                                                .unwrap_or(false)
                                    },
                                );
                                for d in &plan.dirs_to_ensure {
                                    let _ = std::fs::create_dir_all(d);
                                }
                                Ok(plan)
                            }
                        };
                    Event::DirPlanReady {
                        op: DirPlanOp::Download,
                        drive: did,
                        folder,
                        root,
                        result,
                    }
                });
            }
        }
        if files > 0 {
            self.toast(
                ToastKind::Success,
                format!("已加入下载队列：{files} 个文件"),
            );
            self.page = Page::Transfers;
        }
    }

    pub fn enqueue_cross_copy(&mut self, src_paths: &[String], dst_drive_id: &str, dst_dir: &str) {
        let src_id = self.active_drive_id();
        // 从当前浏览列表判断选中项是文件还是目录（选中项都来自当前目录）。
        let entries: Vec<RemoteEntry> = self
            .browse_ref(&src_id)
            .map(|b| b.entries.to_vec())
            .unwrap_or_default();
        let mut files: Vec<String> = Vec::new();
        let mut dirs: Vec<String> = Vec::new();
        for p in src_paths {
            match entries.iter().find(|e| &e.path == p).map(|e| e.is_dir) {
                Some(true) => dirs.push(p.clone()),
                Some(false) => files.push(p.clone()),
                None => {
                    self.toast(
                        ToastKind::Warn,
                        format!("条目「{p}」不在当前列表中，已跳过（请刷新后重试）"),
                    );
                }
            }
        }
        if !files.is_empty() && !self.ensure_target_writable(dst_drive_id) {
            return;
        }
        self.enqueue_cross_copy_split(files, dirs, dst_drive_id, dst_dir);
    }

    /// 跨盘复制：已区分好的文件 / 目录清单（GUI 选择与验收钩子共用）。
    fn enqueue_cross_copy_split(
        &mut self,
        files: Vec<String>,
        dirs: Vec<String>,
        dst_drive_id: &str,
        dst_dir: &str,
    ) {
        let Some(src) = self.active_drive() else {
            return;
        };
        let src_id = self.active_drive_id();
        let Some(dst_slot) = self.slot_by_id(dst_drive_id) else {
            self.toast(ToastKind::Error, "目标网盘不存在");
            return;
        };
        let Some(dst) = dst_slot.drive.clone() else {
            self.toast(ToastKind::Error, "目标网盘不可用");
            return;
        };
        let mut n = 0usize;
        for p in &files {
            self.transfer.enqueue_cross_copy(
                src.clone(),
                p.clone(),
                dst.clone(),
                dst_dir.to_string(),
            );
            n += 1;
        }
        if !files.is_empty() {
            self.toast(
                ToastKind::Success,
                format!("已加入跨盘传输队列：{n} 个文件 → {dst_dir}"),
            );
            self.page = Page::Transfers;
        }
        if !dirs.is_empty() {
            self.toast(
                ToastKind::Info,
                format!("正在扫描 {} 个目录（计划层展开为文件任务）…", dirs.len()),
            );
            for p in dirs {
                let src = src.clone();
                let dst = dst.clone();
                let did = src_id.clone();
                let dst_id = dst_drive_id.to_string();
                let dst_root = dst_dir.to_string();
                let folder = p.rsplit('/').next().unwrap_or(&p).to_string();
                self.spawn(async move {
                    let result: std::result::Result<DirPlan, String> =
                        match wp_transfer::scan_remote_dir(&src, &p).await {
                            Err(e) => Err(format!("读取源目录失败：{e}")),
                            Ok(scan) => {
                                match wp_transfer::plan::plan_cross_copy(&dst, &scan, &p, &dst_root)
                                    .await
                                {
                                    Err(e) => Err(format!("目标端检查失败：{e}")),
                                    Ok(plan) => {
                                        let mut ensure_err: Option<String> = None;
                                        for d in &plan.dirs_to_ensure {
                                            if let Err(e) = dst.ensure_dir(d).await {
                                                ensure_err = Some(format!("目标目录不可写：{e}"));
                                                break;
                                            }
                                        }
                                        match ensure_err {
                                            Some(m) => Err(m),
                                            None => Ok(plan),
                                        }
                                    }
                                }
                            }
                        };
                    Event::DirPlanReady {
                        op: DirPlanOp::CrossCopy {
                            dst_drive: dst_id,
                            dst_root,
                        },
                        drive: did,
                        folder,
                        root: p.clone(),
                        result,
                    }
                });
            }
        }
    }

    /// 目标网盘写前预检：只读/未登录/不可用时直接拒绝，避免产生一批注定失败的任务。
    pub fn ensure_target_writable(&mut self, drive_id: &str) -> bool {
        let Some(slot) = self.slot_by_id(drive_id) else {
            self.toast(ToastKind::Error, "目标网盘不存在");
            return false;
        };
        let name = slot.display().to_string();
        let status = slot.status.clone();
        match target_write_block_reason(&status) {
            Some(reason) => {
                self.toast(ToastKind::Error, format!("目标「{name}」{reason}"));
                false
            }
            None => true,
        }
    }

    /// 执行已确认的目录计划（含空目录引导的切换实例）。
    pub fn apply_pending_dir_action(&mut self) {
        let Some(act) = self.pending_dir_action.take() else {
            return;
        };
        if let Some(switch_id) = act.switch_to.as_deref() {
            if let Some(idx) = self.drives.iter().position(|s| s.id() == switch_id) {
                self.active = idx;
                self.cfg.ui.last_drive = switch_id.to_string();
                if !self.browse.contains_key(switch_id) {
                    self.load_dir_for(switch_id, "/");
                }
            }
        }
        self.apply_dir_plan(&act.op, &act.plan, &act.drive_id, &act.folder);
    }

    /// 目录计划 → 逐文件任务（plan 层统一入口；跳过项不入队只统计）。
    fn apply_dir_plan(&mut self, op: &DirPlanOp, plan: &DirPlan, drive_id: &str, folder: &str) {
        if plan.files.is_empty() {
            self.toast(
                ToastKind::Warn,
                format!("目录「{folder}」为空：0 个文件，未创建任务"),
            );
            return;
        }
        let mut n = 0usize;
        match op {
            DirPlanOp::Download => {
                let Some(d) = self.slot_by_id(drive_id).and_then(|s| s.drive.clone()) else {
                    self.toast(ToastKind::Error, "源网盘实例不可用");
                    return;
                };
                for f in &plan.files {
                    if f.skip {
                        continue;
                    }
                    let Some(local) = f.local.clone() else {
                        continue;
                    };
                    if let Some(parent) = local.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    self.transfer
                        .enqueue_download(d.clone(), f.source.clone(), Some(local));
                    n += 1;
                }
            }
            DirPlanOp::CrossCopy { dst_drive, .. } => {
                if !self.ensure_target_writable(dst_drive) {
                    return;
                }
                let src = self.slot_by_id(drive_id).and_then(|s| s.drive.clone());
                let dst = self.slot_by_id(dst_drive).and_then(|s| s.drive.clone());
                let (Some(src), Some(dst)) = (src, dst) else {
                    self.toast(ToastKind::Error, "源/目标网盘实例不可用");
                    return;
                };
                for f in &plan.files {
                    if f.skip {
                        continue;
                    }
                    self.transfer.enqueue_cross_copy(
                        src.clone(),
                        f.source.clone(),
                        dst.clone(),
                        f.dst_dir.clone(),
                    );
                    n += 1;
                }
            }
        }
        let (todo, skipped) = plan_file_counts(plan);
        let summary = plan.plan_summary();
        self.toast(
            if n > 0 {
                ToastKind::Success
            } else {
                ToastKind::Info
            },
            format!("目录「{folder}」：{n} 个文件任务（待传 {todo} / 跳过 {skipped}；{summary}）"),
        );
        if n > 0 {
            self.page = Page::Transfers;
        }
    }

    /// 空目录：到同 kind 的其他实例找同一路径，有内容则建议切换（弹确认窗）。
    fn start_empty_dir_pivot_search(
        &mut self,
        op: DirPlanOp,
        drive_id: String,
        folder: String,
        root: String,
        dst: Option<std::sync::Arc<dyn wp_drive::Drive>>,
        dst_root: String,
    ) {
        let Some(cur_slot) = self.slot_by_id(&drive_id) else {
            return;
        };
        let kind = cur_slot.cfg.kind;
        let current_name = cur_slot.display().to_string();
        let download_dir = self.download_dir();
        let mut siblings: Vec<(String, String, std::sync::Arc<dyn wp_drive::Drive>)> = Vec::new();
        for s in &self.drives {
            if s.id() == drive_id || s.cfg.kind != kind {
                continue;
            }
            if let Some(d) = s.drive.clone() {
                siblings.push((s.id().to_string(), s.display().to_string(), d));
            }
        }
        if siblings.is_empty() {
            self.toast(
                ToastKind::Warn,
                format!(
                    "目录「{folder}」在「{current_name}」下为空（0 个文件），且没有其他同网盘账号可对比；未创建任务。请确认路径/账号。"
                ),
            );
            return;
        }
        self.toast(
            ToastKind::Info,
            format!("「{current_name}」下 {root} 为空，正在检查其他同网盘账号…"),
        );
        self.spawn(async move {
            for (sid, sname, sdrive) in siblings {
                if let Ok(scan) = wp_transfer::scan_remote_dir(&sdrive, &root).await {
                    if scan.files.is_empty() {
                        continue;
                    }
                    let plan = match &op {
                        DirPlanOp::Download => {
                            let base = download_dir.join(&folder);
                            let plan =
                                wp_transfer::plan::plan_download(&scan, &root, &base, |p, s| {
                                    s > 0
                                        && std::fs::metadata(p)
                                            .map(|m| m.is_file() && m.len() == s)
                                            .unwrap_or(false)
                                });
                            for d in &plan.dirs_to_ensure {
                                let _ = std::fs::create_dir_all(d);
                            }
                            plan
                        }
                        DirPlanOp::CrossCopy { .. } => {
                            let Some(dst) = dst.as_ref() else {
                                continue;
                            };
                            match wp_transfer::plan::plan_cross_copy(dst, &scan, &root, &dst_root)
                                .await
                            {
                                Ok(plan) => {
                                    let mut bad = None;
                                    for d in &plan.dirs_to_ensure {
                                        if let Err(e) = dst.ensure_dir(d).await {
                                            bad = Some(e.to_string());
                                            break;
                                        }
                                    }
                                    if bad.is_some() {
                                        continue;
                                    }
                                    plan
                                }
                                Err(_) => continue,
                            }
                        }
                    };
                    if plan.files.is_empty() {
                        continue;
                    }
                    return Event::EmptyDirPivotFound {
                        op,
                        current_name,
                        sibling_drive: sid,
                        sibling_name: sname,
                        folder,
                        plan,
                    };
                }
            }
            Event::EmptyDirNoContent {
                current_name,
                folder,
            }
        });
    }

    pub fn tick_transfers(&mut self, force: bool) {
        if force || self.last_transfer_tick.elapsed() >= Duration::from_millis(300) {
            self.last_transfer_tick = Instant::now();
            self.transfer_snapshot = self.transfer.tasks();
            self.transfer_stats = self.transfer.stats();
        }
    }

    /// 配置里的下载目录。
    pub fn download_dir(&self) -> PathBuf {
        self.cfg.resolved_download_dir(&self.paths)
    }

    // ───────────── 配置/主题 ─────────────

    pub fn save_config(&mut self) {
        // 记住界面状态
        self.cfg.ui.theme = self.theme.name.to_string();
        if let Some(slot) = self.drives.get(self.active) {
            self.cfg.ui.last_drive = slot.id().to_string();
        }
        self.cfg.ui.window_size = [1280.0, 800.0];
        match self.cfg.save(&self.cfg_path) {
            Ok(()) => {}
            Err(e) => self.toast(ToastKind::Error, format!("保存配置失败：{e}")),
        }
    }

    // ───────────── 多账号（同一网盘多实例） ─────────────

    /// 新增一家网盘的同类型实例（第二个账号）：生成唯一 id（`baidu` → `baidu_2`）、
    /// 写入配置、重建槽位，并返回新实例 id。
    ///
    /// 与老版 V8_3「同一家网盘挂多个账号」等价：每个实例有独立凭证目录
    /// （`账号/<实例id>/`）与独立会话，可同时登录、在顶栏切换、分别参与传输/跨盘。
    pub fn add_drive_instance(&mut self, kind: DriveKind) -> String {
        let id = self.cfg.gen_drive_id(kind);
        let suffix = id[kind.slug().len()..].trim_start_matches('_');
        let name = if suffix.is_empty() {
            kind.label().to_string()
        } else {
            format!("{}（{}）", kind.label(), suffix)
        };
        self.cfg
            .drives
            .push(DriveConfig::new(id.clone(), kind, name));
        // 先记住当前选中，重建后再切到新实例。
        self.rebuild_drives();
        if let Some(i) = self.slot_idx(&id) {
            self.active = i;
            self.browse.clear();
            self.load_dir_for(&id, "/");
        }
        self.save_config();
        wp_core::log_info!("网盘", "已新增网盘实例：{}（{}）", id, kind.label());
        id
    }

    /// 打开「添加网盘 / 本机」选择对话框。
    ///
    /// 即使当前一个实例都没有（用户把某类网盘实例全部移除）也必须能打开并创建。
    pub fn open_add_drive_dialog(&mut self) {
        self.dialog = Some(Dialog::AddDrive(AddDriveDialog::default()));
    }

    /// 单实例类型（本机/演示）已有配置时返回其实例 id。
    fn single_instance_of(&self, kind: DriveKind) -> Option<String> {
        if !matches!(kind, DriveKind::Local | DriveKind::Fake) {
            return None;
        }
        self.cfg
            .drives
            .iter()
            .find(|d| d.kind == kind)
            .map(|d| d.id.clone())
    }

    /// 该实例的凭证目录是否已有文件（用于判断添加后是否需要引导登录）。
    fn account_has_credentials(&self, id: &str) -> bool {
        std::fs::read_dir(self.paths.account_path(id))
            .map(|mut it| it.next().is_some())
            .unwrap_or(false)
    }

    /// 从「添加网盘」对话框选择了一种类型：
    /// * 本机/演示：已有则直接切换（避免重复实例），没有才新建；
    /// * 云盘：新增实例；有历史凭证则自动恢复会话，否则打开登录对话框。
    pub fn add_drive_from_dialog(&mut self, kind: DriveKind) {
        if let Some(id) = self.single_instance_of(kind) {
            if self.slot_idx(&id).is_some() {
                if let Some(i) = self.slot_idx(&id) {
                    self.active = i;
                }
                self.page = Page::Browser;
                self.save_config();
                self.toast(ToastKind::Info, format!("已切换到{}", kind.label()));
                return;
            }
            // 配置里有但未启用：重新启用后再切换
            if let Some(d) = self.cfg.drives.iter_mut().find(|d| d.id == id) {
                d.enabled = true;
            }
            self.rebuild_drives();
            if let Some(i) = self.slot_idx(&id) {
                self.active = i;
            }
            self.page = Page::Browser;
            self.save_config();
            self.toast(ToastKind::Info, format!("已启用{}", kind.label()));
            return;
        }
        self.add_account_and_login(kind);
    }

    /// 新增同类型账号实例。
    ///
    /// 新账号（凭证目录为空）直接打开登录对话框；检测到历史凭证时自动恢复登录，
    /// 避免"加了实例却弹出二维码把旧会话盖掉"的体验问题。
    pub fn add_account_and_login(&mut self, kind: DriveKind) {
        let id = self.add_drive_instance(kind);
        self.page = Page::Browser;
        if kind.is_cloud() && self.account_has_credentials(&id) {
            self.refresh_account(&id);
            self.toast(
                ToastKind::Info,
                format!(
                    "已添加实例 {id}（检测到历史凭证，正在恢复登录；如需更换账号请点「登录」）"
                ),
            );
        } else if kind.is_cloud() {
            self.open_login_dialog();
            self.toast(
                ToastKind::Success,
                format!(
                    "已添加账号实例 {}（{}），请扫码/Cookie 登录",
                    id,
                    kind.label()
                ),
            );
        } else {
            self.toast(ToastKind::Success, format!("已添加{}实例", kind.label()));
        }
    }

    pub fn apply_settings(&mut self) {
        let d = self.settings_draft.clone();
        self.cfg.transfer.small_file_threshold = d.small_threshold_mb.max(1) * 1024 * 1024;
        self.cfg.transfer.small_file_concurrency = d.small_concurrency.clamp(1, 64);
        self.cfg.transfer.large_file_concurrency = d.large_concurrency.clamp(1, 32);
        self.cfg.transfer.retry = d.retry.min(10);
        self.cfg.transfer.adaptive = d.adaptive;
        self.cfg.transfer.max_speed_bps = d.speed_limit_mbps * 1024 * 1024;
        self.cfg.download.segments = d.segments.clamp(1, 16);
        self.cfg.download.segment_threshold = d.segment_threshold_mb.max(1) * 1024 * 1024;
        self.cfg.download.resume = d.resume;
        self.cfg.download.aria2 = d.aria2;
        self.cfg.download.aria2_connections = d.aria2_connections.clamp(1, 16);
        self.cfg.download.aria2_path = d.aria2_path.clone();
        self.cfg.download.content_first = d.content_first;
        self.cfg.download.legal_mirrors = d.legal_mirrors;
        self.cfg.download.legal_other_drives = d.legal_other_drives;
        self.cfg.download.legal_ipfs_webseed = d.legal_ipfs_webseed;
        self.cfg.download.bt_aria2 = d.bt_aria2;
        self.cfg.download.bt_libtorrent = d.bt_libtorrent;
        self.cfg.download.bt_trackers = d.bt_trackers;
        self.cfg.download.bt_trackers_mode = if d.bt_trackers_mode == "best" { "best".into() } else { "all".into() };
        self.cfg.download.bt_trackers_update_hours = d.bt_trackers_update_hours.clamp(1, 24 * 30);
        self.cfg.download.bt_max_peers = d.bt_max_peers.clamp(16, 2000);
        self.cfg.download.bt_listen_port = d.bt_listen_port.clamp(1024, 65535);
        self.cfg.download.bt_seed_time_min = d.bt_seed_time_min.min(24 * 60);
        self.cfg.download.bt_python = d.bt_python.trim().to_string();
        self.cfg.download.ipfs_gateway = d.ipfs_gateway.trim().to_string();
        let flash_was = self.cfg.download.flash_precheck;
        self.cfg.download.flash_precheck = d.flash_precheck;
        self.player.flash.enabled = d.flash_precheck;
        if flash_was != d.flash_precheck {
            self.player.flash.status = if d.flash_precheck {
                "已开启：播放 ≥16MiB 百度视频时依次查所有已登录且支持 MD5 秒传的目标盘（当前支持光鸭）；命中则 0 字节导入并改播其副本；未命中/首次解析失败回退百度。".into()
            } else {
                "已关闭：视频播放不做秒传预检，走原百度链路。".into()
            };
        }
        self.cfg.download.mirror_urls = d
            .mirror_urls_text
            .lines()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        self.cfg.ui.theme = d.theme.clone();
        self.cfg.ui.font_path = d.font_path.clone();
        self.cfg.download_dir = d.download_dir.clone();
        self.cfg.guard.enabled = d.guard_enabled;
        self.cfg.guard.action = d.guard_action;
        self.cfg.keep_failed_temp = d.keep_failed_temp;
        self.theme = theme::by_name(&d.theme);
        self.transfer
            .update_config(self.cfg.transfer.clone(), self.cfg.download.clone());
        self.bt.update_config(&self.cfg.download);
        self.transfer
            .set_download_dir(self.cfg.resolved_download_dir(&self.paths));
        self.bt.set_download_dir(self.cfg.resolved_download_dir(&self.paths));
        let guard_save_error = {
            let mut g = match self.guard.lock() {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
            g.action = d.guard_action;
            g.enabled = d.guard_enabled;
            g.save().err()
        };
        if let Some(e) = guard_save_error {
            self.toast(ToastKind::Error, format!("保存敏感词库失败：{e}"));
        }
        self.save_config();
        self.toast(ToastKind::Success, "设置已保存");
    }

    /// 手动更新 XIU2/TrackersListCollection trackers（后台执行，状态写入 `tracker_status`）。
    pub fn spawn_tracker_update(&mut self) {
        let dir = self.paths.root.join("工具").join("trackers");
        let status = self.tracker_status.clone();
        let ectx = self.ctx.clone();
        if let Ok(mut s) = status.lock() {
            *s = "正在获取 XIU2 trackers…".into();
        }
        let mode = self.cfg.download.bt_trackers_mode.clone();
        let Some(rt) = self.rt.clone() else {
            if let Ok(mut s) = status.lock() { *s = "未设置运行时，无法更新 trackers".into(); }
            return;
        };
        rt.spawn(async move {
            let msg = match reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(25))
                .user_agent("wp-trackers/1.0 (XIU2 TrackersListCollection)")
                .build()
            {
                Ok(c) => match wp_transfer::legal::update_trackers(&c, &dir).await {
                    Ok(set) => format!(
                        "已更新 XIU2 trackers：best {} 个 / all {} 个（{}）",
                        set.best.len(),
                        set.all.len(),
                        if mode == "best" { "当前使用 best" } else { "当前使用 all" }
                    ),
                    Err(e) => format!("更新 trackers 失败：{e}"),
                },
                Err(e) => format!("创建 HTTP 客户端失败：{e}"),
            };
            if let Ok(mut s) = status.lock() { *s = msg.clone(); }
            wp_core::log_info!("BT", "{}", msg);
            if let Some(ctx) = ectx {
                ctx.request_repaint();
            }
        });
    }

    // ───────────── 事件处理 ─────────────

    pub fn poll_events(&mut self) {
        for _ in 0..200 {
            let ev = match self.event_rx.try_recv() {
                Ok(ev) => ev,
                Err(_) => break,
            };
            self.handle_event(ev);
        }
    }

    fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::Listed {
                drive,
                path,
                token,
                result,
            } => {
                let Some(st) = self.browse.get_mut(&drive) else {
                    return;
                };
                if st.token != token {
                    return; // 过期请求
                }
                st.loading = false;
                match result {
                    Ok(mut entries) => {
                        sort_entries(&mut entries, SortBy::Name, false);
                        st.entries = std::sync::Arc::new(entries);
                        st.error = None;
                        st.path = path;
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        if e.is_auth() {
                            if let Some(slot) = self.drives.iter_mut().find(|s| s.id() == drive) {
                                slot.status = AccountStatus::LoggedOut;
                            }
                        }
                        st.error = Some(msg.clone());
                        log_error!("网盘", "列目录失败 {path}：{msg}");
                    }
                }
            }
            Event::DirPlanReady {
                op,
                drive,
                folder,
                root,
                result,
            } => match result {
                Ok(plan) if plan.files.is_empty() => {
                    // 空目录不是终点：去同网盘其他账号找同一路径的内容（用户真正想传的常常在另一个账号）。
                    let (dst_arc, dst_root) = match &op {
                        DirPlanOp::CrossCopy {
                            dst_drive,
                            dst_root,
                        } => (
                            self.slot_by_id(dst_drive).and_then(|s| s.drive.clone()),
                            dst_root.clone(),
                        ),
                        DirPlanOp::Download => (None, String::new()),
                    };
                    self.start_empty_dir_pivot_search(op, drive, folder, root, dst_arc, dst_root);
                }
                Ok(plan) => self.apply_dir_plan(&op, &plan, &drive, &folder),
                Err(e) => self.toast(ToastKind::Error, format!("扫描目录「{folder}」失败：{e}")),
            },
            Event::EmptyDirPivotFound {
                op,
                current_name,
                sibling_drive,
                sibling_name,
                folder,
                plan,
            } => {
                // 无头验收：WP_DEMO_CONFIRM_PIVOT=1 时自动点「确定」，验证「切换并继续」链路。
                if cfg!(feature = "acceptance") && std::env::var("WP_DEMO_CONFIRM_PIVOT").is_ok() {
                    self.pending_dir_action = Some(PendingDirAction {
                        op,
                        drive_id: sibling_drive.clone(),
                        folder: folder.clone(),
                        plan,
                        switch_to: Some(sibling_drive.clone()),
                    });
                    wp_core::log_info!(
                        "界面",
                        "验收：自动确认空目录引导，切换到 {sibling_name} 并继续"
                    );
                    self.apply_pending_dir_action();
                    return;
                }
                let total: u64 = plan.files.iter().map(|f| f.size).sum();
                let n = plan.files.len();
                let m = plan.dirs_to_ensure.len();
                wp_core::log_info!(
                    "界面",
                    "空目录引导：{current_name} 为空 / {sibling_name} 有 {n} 文件，弹窗等待确认"
                );
                self.pending_dir_action = Some(PendingDirAction {
                    op,
                    drive_id: sibling_drive.clone(),
                    folder: folder.clone(),
                    plan,
                    switch_to: Some(sibling_drive.clone()),
                });
                self.dialog = Some(Dialog::Confirm(ConfirmDialog {
                    title: "目录为空：换账号继续".into(),
                    message: format!(
                        "「{current_name}」下该目录为空（0 个文件）。\n\
                         「{sibling_name}」下同一路径有 {n} 个文件 / {m} 个目录（{}）。\n\n\
                         点「确定」切换到「{sibling_name}」并继续传输；点「取消」放弃。",
                        wp_core::util::format_size(total)
                    ),
                    danger: false,
                    action: ConfirmAction::RunPendingDirAction,
                }));
            }
            Event::EmptyDirNoContent {
                current_name,
                folder,
            } => {
                self.toast(
                    ToastKind::Warn,
                    format!(
                        "「{current_name}」下「{folder}」为空，其他同网盘账号同一路径也没有内容；未创建任务。请核对账号/路径。"
                    ),
                );
            }
            Event::DirsEnsured {
                drive,
                count,
                error,
            } => {
                if let Some(e) = error {
                    wp_core::log_warn!("网盘", "补建空目录失败（{drive}，{count} 个）：{e}");
                } else {
                    wp_core::log_debug!("网盘", "已补建 {count} 个空目录（{drive}）");
                }
            }
            Event::AccountChecked { drive, result } => {
                let mut readonly_hint: Option<String> = None;
                if let Some(slot) = self.drives.iter_mut().find(|s| s.id() == drive) {
                    match result {
                        Ok(info) => {
                            let status = account_status_of(&info);
                            if let AccountStatus::ReadOnly(hint) = &status {
                                readonly_hint = Some(format!("{}：{hint}", slot.display()));
                            }
                            slot.status = status;
                            slot.account = Some(info);
                        }
                        Err(e) => {
                            slot.account = None;
                            if e.is_auth() {
                                slot.status = AccountStatus::LoggedOut;
                            } else {
                                slot.status = AccountStatus::Failed(e.to_string());
                            }
                        }
                    }
                }
                if let Some(msg) = readonly_hint {
                    self.toast(ToastKind::Warn, msg);
                }
            }
            Event::QrStarted { drive, result } => {
                let mut device_url: Option<String> = None;
                let mut device_code: Option<String> = None;
                if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                    if login.drive != drive {
                        return;
                    }
                    login.busy = false;
                    match result {
                        Ok(ch) => {
                            device_url = ch.url.clone();
                            device_code = ch.code.clone();
                            if let Some(png) = &ch.image_png {
                                if let Some(ctx) = &self.ctx {
                                    login.qr_texture = fonts::png_texture(ctx, "qr", png);
                                }
                            }
                            login.qr_message.clear();
                            login.qr = Some(ch);
                            login.qr_state = QrState::Waiting;
                            login.qr_timer = Instant::now();
                        }
                        Err(e) => login.error = e.to_string(),
                    }
                }
                // 光鸭：拿到设备授权 URL → 在内置窗口里打开（轮询继续由界面驱动）
                let is_guangya = self
                    .slot_by_id(&drive)
                    .map(|s| s.cfg.kind == DriveKind::Guangya)
                    .unwrap_or(false);
                // 光鸭：API 返回的 verification_uri 直接打开是 404 页；
                // 网页版设备授权页是 https://www.guangyapan.com/device?code=<用户码>
                let browse_url = if is_guangya {
                    device_code
                        .filter(|c| !c.is_empty())
                        .map(|c| format!("https://www.guangyapan.com/device?code={c}"))
                        .or(device_url)
                } else {
                    device_url
                };
                if let Some(url) = browse_url {
                    if self.browser_device_pending.as_deref() == Some(drive.as_str()) {
                        self.browser_device_pending = None;
                        let root = self.paths.root.clone();
                        let cancel = self.browser_login_cancel.clone();
                        let tx = self.event_tx.clone();
                        let id = drive.clone();
                        std::thread::spawn(move || {
                            let drive_for_run = id.clone();
                            let drive_for_sink = id.clone();
                            let tx2 = tx.clone();
                            let cancel = cancel
                                .unwrap_or_else(|| std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)));
                            crate::browser_login::run_device_window(
                                &drive_for_run,
                                &url,
                                &root,
                                cancel,
                                Box::new(move |ev| {
                                    let _ = tx2.send(Event::BrowserLogin {
                                        drive: drive_for_sink.clone(),
                                        event: ev,
                                    });
                                }),
                            );
                        });
                    }
                }
            }
            Event::BrowserLogin { drive, event } => {
                use crate::browser_login::BrowserLoginEvent as BE;
                match event {
                    BE::Started(msg) => {
                        if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                            if login.drive == drive {
                                login.browser_busy = true;
                                login.browser_status = msg.clone();
                                login.error.clear();
                            }
                        }
                        self.toast(ToastKind::Info, msg);
                    }
                    BE::Cookies(cookies) => {
                        self.browser_login_cancel = None;
                        self.browser_login_drive = None;
                        if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                            if login.drive == drive {
                                login.browser_busy = false;
                                login.browser_status =
                                    "已读取登录会话，正在导入并校验…".to_string();
                            }
                        }
                        wp_core::log_info!("界面", "内置登录窗口：取到 {drive} 的会话，正在导入");
                        self.login_cookie_async(&drive, cookies);
                    }
                    BE::Tokens(creds) => {
                        self.browser_login_cancel = None;
                        self.browser_login_drive = None;
                        self.browser_device_pending = None;
                        if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                            if login.drive == drive {
                                login.browser_busy = false;
                                login.browser_device = false;
                                login.browser_status =
                                    "已从网页登录态获取凭证，正在导入并校验…".to_string();
                                login.error.clear();
                            }
                        }
                        wp_core::log_info!("界面", "内置登录窗口：网页凭证已抓取，调用令牌导入");
                        self.login_token_async(&drive, creds);
                    }
                    BE::Closed => {
                        self.browser_login_cancel = None;
                        self.browser_login_drive = None;
                        if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                            if login.drive == drive {
                                login.browser_busy = false;
                                login.browser_device = false;
                                if !login.busy {
                                    login.browser_status = "内置登录窗口已关闭".to_string();
                                }
                            }
                        }
                    }
                    BE::Failed(err) => {
                        self.browser_login_cancel = None;
                        self.browser_login_drive = None;
                        // 缺登录内核不算「登录失败」：扫码走纯 HTTP，不依赖浏览器。
                        // 这里自动切到扫码标签并发起二维码，避免用户卡在死路上。
                        let no_kernel = err.contains("登录内核")
                            || err.contains("找不到内置")
                            || err.contains("未找到内置");
                        // 联通 / 移动云盘 / PikPak / 谷歌云盘 / Mega / 天翼 / UC / 123 / 微云 / 城通 / 阿里 / OneDrive 没有扫码接口：
                        // 缺内核时不能切到扫码，改切 Cookie 手动入口。
                        let is_unicom = self
                            .slot_by_id(&drive)
                            .map(|s| matches!(s.cfg.kind, DriveKind::Unicom | DriveKind::Yidong | DriveKind::PikPak | DriveKind::Gdrive | DriveKind::Pan123 | DriveKind::Weiyun | DriveKind::Ctfile | DriveKind::Mega | DriveKind::Alipan | DriveKind::Tianyi | DriveKind::OneDrive | DriveKind::Uc))
                            .unwrap_or(false);
                        if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                            if login.drive == drive {
                                login.browser_busy = false;
                                if no_kernel {
                                    login.tab = if is_unicom {
                                        LoginTab::Cookie
                                    } else {
                                        LoginTab::Qr
                                    };
                                    login.error.clear();
                                    login.browser_status = if is_unicom {
                                        "缺少内置登录内核，已自动切到 Cookie 登录（可手动导入登录态）".into()
                                    } else {
                                        "缺少内置登录内核，已自动切到扫码登录（扫码无需浏览器）".into()
                                    };
                                } else {
                                    login.browser_status = err.clone();
                                    login.error = err.clone();
                                }
                            }
                        }
                        if no_kernel {
                            if is_unicom {
                                self.toast(
                                    ToastKind::Info,
                                    "未找到内置登录内核，已自动切到 Cookie 登录",
                                );
                            } else {
                                self.toast(
                                    ToastKind::Info,
                                    "未找到内置登录内核，已自动切到扫码登录",
                                );
                                self.start_qr_login(&drive);
                            }
                        } else {
                            self.toast(ToastKind::Error, format!("内置登录窗口失败：{err}"));
                        }
                    }
                }
            }
            Event::XunleiLogin { drive, event } => {
                use crate::browser_login::XunleiEvent as XE;
                let ctx = self.ctx.clone();
                let mut got_tokens: Option<String> = None;
                if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                    if login.drive != drive {
                        return;
                    }
                    match event {
                        XE::Status(s) => {
                            login.xunlei_status = s.clone();
                            login.browser_status = s;
                        }
                        XE::Qr { provider, png } => {
                            login.xunlei_qr_provider = provider;
                            login.xunlei_qr_loading = false;
                            login.xunlei_qr_png = Some(png.clone());
                            login.xunlei_status =
                                format!("{} 二维码已就绪：{}", provider.title(), provider.hint());
                            login.error.clear();
                            if let Some(ctx) = &ctx {
                                login.xunlei_qr_texture =
                                    crate::fonts::png_texture(ctx, "xunlei-qr", &png);
                            }
                        }
                        XE::SmsSent(msg) => {
                            login.xunlei_sms_sent = true;
                            login.sms_hint = msg.clone();
                            login.xunlei_status = msg;
                            login.sms_resend_at = Some(Instant::now() + Duration::from_secs(60));
                            login.error.clear();
                        }
                        XE::Error(e) => {
                            login.xunlei_qr_loading = false;
                            login.xunlei_status = e.clone();
                            login.error = e;
                        }
                        XE::Tokens(t) => {
                            login.xunlei_qr_loading = false;
                            login.error.clear();
                            got_tokens = Some(t);
                        }
                    }
                }
                if let Some(t) = got_tokens {
                    self.close_xunlei_session();
                    self.login_token_async(&drive, t);
                }
            }
            Event::QrPolled { drive, result } => {
                let mut device_done = false;
                if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                    if login.drive != drive {
                        return;
                    }
                    login.poll_inflight = false;
                    match result {
                        Ok(poll) => {
                            login.qr_state = poll.state;
                            login.qr_message = poll.message.clone();
                            if poll.state == QrState::Success {
                                login.busy = true;
                                device_done = login.browser_device;
                                self.refresh_account(&drive);
                                self.finalize_login_async(&drive);
                            } else {
                                login.busy = false;
                            }
                        }
                        Err(e) => login.error = e.to_string(),
                    }
                }
                // 光鸭设备授权成功：关掉只用于显示授权页的内置窗口
                if device_done {
                    self.cancel_browser_login();
                    if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                        login.browser_device = false;
                        login.browser_busy = false;
                        login.browser_status = "设备已确认，正在导入会话…".to_string();
                    }
                }
            }
            Event::LoggedIn { drive, result } => match result {
                Ok(info) => {
                    let status = account_status_of(&info);
                    // 只读会话 + 来自扫码 = 纯 HTTP 登录拿不到写权限（真机日志实证：
                    // pan 域 STOKEN 仍是 64 字符 passport 版，写接口 errno:-6）。
                    // 此时自动回落到已有的浏览器(CDP)通道；浏览器导入后不会再触发（那时 dialog 已关）。
                    let readonly = matches!(&status, AccountStatus::ReadOnly(_));
                    let from_qr = matches!(&self.dialog, Some(Dialog::Login(l)) if l.qr_state == QrState::Success);
                    match &status {
                        AccountStatus::ReadOnly(hint) => self.toast(
                            ToastKind::Warn,
                            format!("登录成功，但该百度会话只读：{hint}"),
                        ),
                        _ => self.toast(
                            ToastKind::Success,
                            format!("登录成功：{}", info.display_name),
                        ),
                    }
                    if let Some(slot) = self.drives.iter_mut().find(|s| s.id() == drive) {
                        slot.status = status;
                        slot.account = Some(info);
                    }
                    self.dialog = None;
                    let path = self
                        .browse
                        .get(&drive)
                        .map(|s| s.path.clone())
                        .unwrap_or_else(|| "/".into());
                    self.load_dir_for(&drive, &path);

                    if readonly && from_qr {
                        let is_baidu = self
                            .drives
                            .iter()
                            .any(|s| s.id() == drive && s.kind() == DriveKind::Baidu);
                        if is_baidu {
                            if crate::browser_login::find_browser().is_some() {
                                self.toast(
                                    ToastKind::Info,
                                    "扫码得到的是只读会话（百度写操作需要网页版登录态），已自动打开内置登录窗口；关闭窗口即可取消",
                                );
                        self.start_browser_login(&drive, XunleiLoginMode::default());
                            } else {
                                self.toast(
                                    ToastKind::Warn,
                                    "扫码得到的是只读会话，且本机没有浏览器；请在「登录 → Cookie」导入 pan.baidu.com 的最新 BDUSS+STOKEN，或先安装 Chrome/Edge",
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                        login.busy = false;
                        login.error = e.to_string();
                    }
                }
            },
            Event::LoggedOut { drive, result } => match result {
                Ok(()) => {
                    self.toast(ToastKind::Info, "已退出登录（仅清除本地凭证）");
                    if let Some(slot) = self.drives.iter_mut().find(|s| s.id() == drive) {
                        slot.status = AccountStatus::LoggedOut;
                        slot.account = None;
                    }
                    if let Some(st) = self.browse.get_mut(&drive) {
                        st.entries = std::sync::Arc::new(Vec::new());
                        st.selected.clear();
                    }
                }
                Err(e) => self.toast(ToastKind::Error, format!("退出登录失败：{e}")),
            },
            Event::OpDone {
                message,
                refresh,
                result,
            } => match result {
                Ok(msg) => {
                    if message.contains("验证码") {
                        if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
                            login.busy = false;
                            login.sms_hint = msg;
                        }
                        return;
                    }
                    let text = if msg.is_empty() {
                        message
                    } else {
                        format!("{message}：{msg}")
                    };
                    self.toast(ToastKind::Success, text);
                    if refresh {
                        let id = self.active_drive_id();
                        let path = self
                            .browse
                            .get(&id)
                            .map(|s| s.path.clone())
                            .unwrap_or_else(|| "/".into());
                        self.load_dir_for(&id, &path);
                    }
                }
                Err(e) => self.toast(ToastKind::Error, format!("{message}失败：{e}")),
            },
            Event::ShareCreated(result) => {
                if let Some(Dialog::Share(d)) = self.dialog.as_mut() {
                    d.busy = false;
                    match result {
                        Ok(info) => {
                            d.result = Some(info);
                            d.error.clear();
                        }
                        Err(e) => d.error = e.to_string(),
                    }
                }
            }
            Event::DirectLink { path, result } => match result {
                Ok(link) => {
                    let text = if link.headers.is_empty() {
                        link.url.clone()
                    } else {
                        format!(
                            "{}\n（需要请求头：{}）",
                            link.url,
                            link.headers
                                .iter()
                                .map(|(k, v)| format!("{k}: {v}"))
                                .collect::<Vec<_>>()
                                .join("; ")
                        )
                    };
                    if let Some(ctx) = &self.ctx {
                        ctx.copy_text(text.clone());
                    }
                    self.toast(
                        ToastKind::Success,
                        format!(
                            "已复制直链（有效期至 {}）",
                            link.expire_at
                                .map(wp_core::util::format_time)
                                .unwrap_or_else(|| "未知".into())
                        ),
                    );
                    log_info!("网盘", "直链 {path}：{}", link.url);
                }
                Err(e) => self.toast(ToastKind::Error, format!("获取直链失败：{e}")),
            },
            Event::RecycleListed { drive, result } => {
                if drive != self.active_drive_id() && !self.tools.recycle.loading {
                    return;
                }
                self.tools.recycle.loading = false;
                match result {
                    Ok(list) => {
                        self.tools.recycle.data = list;
                        self.tools.recycle.error.clear();
                        self.tools.recycle_selected.clear();
                    }
                    Err(e) => self.tools.recycle.error = e.to_string(),
                }
            }
            Event::RecycleOp { message, result } => {
                self.tools.recycle.loading = false;
                match result {
                    Ok(msg) => {
                        self.toast(
                            ToastKind::Success,
                            if msg.is_empty() {
                                message
                            } else {
                                format!("{message}：{msg}")
                            },
                        );
                        let id = self.active_drive_id();
                        self.recycle_load(&id);
                    }
                    Err(e) => self.toast(ToastKind::Error, format!("{message}失败：{e}")),
                }
            }
            Event::CloudTasksListed { drive, result } => {
                if drive != self.active_drive_id() && !self.tools.cloud_tasks.loading {
                    return;
                }
                self.tools.cloud_tasks.loading = false;
                match result {
                    Ok(list) => {
                        self.tools.cloud_tasks.data = list;
                        self.tools.cloud_tasks.error.clear();
                    }
                    Err(e) => self.tools.cloud_tasks.error = e.to_string(),
                }
            }
            Event::CloudAdded { result } => {
                self.tools.cloud_busy = false;
                match result {
                    Ok(task) => {
                        self.toast(ToastKind::Success, format!("云任务已创建：{task}"));
                        let id = self.active_drive_id();
                        self.cloud_tasks_load(&id);
                    }
                    Err(e) => self.toast(ToastKind::Error, format!("云添加失败：{e}")),
                }
            }
            Event::RecordsListed { drive, result } => {
                if drive != self.active_drive_id() && !self.tools.records.loading {
                    return;
                }
                self.tools.records.loading = false;
                match result {
                    Ok(list) => {
                        self.tools.records.data = list;
                        self.tools.records.error.clear();
                    }
                    Err(e) => self.tools.records.error = e.to_string(),
                }
            }
            Event::SharesListed { drive, result } => {
                if drive != self.active_drive_id() && !self.tools.shares.loading {
                    return;
                }
                self.tools.shares.loading = false;
                match result {
                    Ok(list) => {
                        self.tools.shares.data = list;
                        self.tools.shares.error.clear();
                    }
                    Err(e) => self.tools.shares.error = e.to_string(),
                }
            }
            Event::ShareInfoGot { result } => {
                self.tools.share_busy = false;
                match result {
                    Ok(detail) => {
                        self.toast(
                            ToastKind::Success,
                            format!("分享校验通过：{}", detail.title),
                        );
                        self.tools.share_detail = Some(detail);
                    }
                    Err(e) => self.toast(ToastKind::Error, format!("分享校验失败：{e}")),
                }
            }
            Event::ShareSaved { result } => {
                self.tools.share_busy = false;
                match result {
                    Ok(msg) => self.toast(ToastKind::Success, msg),
                    Err(e) => self.toast(ToastKind::Error, format!("转存失败：{e}")),
                }
            }
            Event::CategoriesListed { drive, result } => {
                if drive != self.active_drive_id() && !self.tools.categories.loading {
                    return;
                }
                self.tools.categories.loading = false;
                match result {
                    Ok(list) => {
                        self.tools.categories.data = list;
                        self.tools.categories.error.clear();
                    }
                    Err(e) => self.tools.categories.error = e.to_string(),
                }
            }
            Event::ThumbLoaded { key, result } => match result {
                Ok(bytes) => self.thumbs.put_raw(&key, bytes),
                Err(_) => self.thumbs.put_failed(&key),
            },
            Event::Player(ev) => self.on_player_event(ev),
            Event::RemotePlayResolved {
                seq,
                drive,
                path,
                label,
                size,
                resume_at,
                result,
            } => self.on_remote_play_resolved(seq, drive, path, label, size, resume_at, result),
            Event::PickerListed { path, result } => {
                if let Some(Dialog::DirPicker(d)) = self.dialog.as_mut() {
                    d.loading = false;
                    match result {
                        Ok(mut entries) => {
                            entries.retain(|e| e.is_dir);
                            d.entries = entries;
                            d.path = path;
                            d.error.clear();
                        }
                        Err(e) => d.error = e.to_string(),
                    }
                }
            }
            Event::AiSubtitleDone { result } => self.on_ai_subtitle_done(result),
            Event::AiSubtitleStage(stage) => {
                if self.player.ai.gen_running {
                    self.player.ai.gen_status = stage;
                }
            }
        }
    }
}

/// 从配置生成设置页草稿。
pub fn settings_from_config(cfg: &AppConfig) -> SettingsDraft {
    SettingsDraft {
        small_threshold_mb: cfg.transfer.small_file_threshold / (1024 * 1024),
        small_concurrency: cfg.transfer.small_file_concurrency,
        large_concurrency: cfg.transfer.large_file_concurrency,
        retry: cfg.transfer.retry,
        adaptive: cfg.transfer.adaptive,
        speed_limit_mbps: cfg.transfer.max_speed_bps / (1024 * 1024),
        segments: cfg.download.segments,
        segment_threshold_mb: cfg.download.segment_threshold / (1024 * 1024),
        resume: cfg.download.resume,
        aria2: cfg.download.aria2,
        aria2_connections: cfg.download.aria2_connections,
        aria2_path: cfg.download.aria2_path.clone(),
        content_first: cfg.download.content_first,
        legal_mirrors: cfg.download.legal_mirrors,
        legal_other_drives: cfg.download.legal_other_drives,
        legal_ipfs_webseed: cfg.download.legal_ipfs_webseed,
        bt_aria2: cfg.download.bt_aria2,
        bt_libtorrent: cfg.download.bt_libtorrent,
        bt_trackers: cfg.download.bt_trackers,
        bt_trackers_mode: cfg.download.bt_trackers_mode.clone(),
        bt_trackers_update_hours: cfg.download.bt_trackers_update_hours,
        bt_max_peers: cfg.download.bt_max_peers,
        bt_listen_port: cfg.download.bt_listen_port,
        bt_seed_time_min: cfg.download.bt_seed_time_min,
        bt_python: cfg.download.bt_python.clone(),
        ipfs_gateway: cfg.download.ipfs_gateway.clone(),
        mirror_urls_text: cfg.download.mirror_urls.join("\n"),
        flash_precheck: cfg.download.flash_precheck,
        theme: cfg.ui.theme.clone(),
        font_path: cfg.ui.font_path.clone(),
        download_dir: cfg.download_dir.clone(),
        guard_enabled: cfg.guard.enabled,
        guard_action: cfg.guard.action,
        keep_failed_temp: cfg.keep_failed_temp,
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.ctx.is_none() {
            self.ctx = Some(ctx.clone());
        }
        self.frames += 1;
        self.poll_events();
        self.player.tick(&ctx);
        self.sync_flash_ui();
        self.check_proxy_cache_wait();
        self.tick_transfers(false);
        self.poll_logs();
        self.thumbs.pump(&ctx);
        // 应用 logo（内嵌 64px PNG）：首帧加载一次
        if self.logo.is_none() {
            const LOGO_PNG: &[u8] = include_bytes!("../../../assets/icons/netdisk-manager-64.png");
            if let Ok(img) = image::load_from_memory(LOGO_PNG) {
                let rgba = img.to_rgba8();
                let color = egui::ColorImage::from_rgba_unmultiplied(
                    [rgba.width() as usize, rgba.height() as usize],
                    rgba.as_raw(),
                );
                self.logo = Some(ctx.load_texture("app-logo", color, egui::TextureOptions::LINEAR));
            }
        }
        // 验收模式：第 4 帧阻塞等待网络数据（真实账号截图时让列表/缩略图先加载完）
        if self.frames == 4 {
            if let Some(ms) = self.dev.wait_ms {
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
        }
        // 验收模式：媒体打开后阻塞等待（网盘流 demux/解码/预缓冲慢时给首帧时间）
        // 网盘流代理诊断：上游错误/换链计数回填状态行；连续失败且零下载时给可读 toast 一次
        let mut auto_retry_now = false;
        if let Some(token) = self.stream_token.as_ref() {
            if let Some(stats) = self.stream_proxy.stats(token) {
                let diag = crate::pages::player::ProxyDiag {
                    downloaded: stats.downloaded_bytes,
                    buffered: stats.buffered_bytes,
                    errors: stats.errors as u32,
                    restarts: stats.upstream_restarts as u32,
                    weak_network: stats.weak_network,
                    bitrate_bps: stats.bitrate_bps,
                    fatal: stats.fatal,
                    fatal_reason: stats.fatal_reason.clone(),
                    consecutive_failures: stats.consecutive_failures,
                };
                // 先 clone 一份给状态行，下面的 toast 还要读字段
                self.player.proxy_diag = Some(diag.clone());
                if diag.fatal {
                    self.player.fatal_hint =
                        Some((diag.fatal_reason.clone(), diag.consecutive_failures));
                    // 验收钩子：WP_AUTO_RETRY_ONCE=1 时在首次熔断后自动模拟点击一次「重试」
                    if cfg!(feature = "acceptance")
                        && !self.auto_retry_done
                        && std::env::var("WP_AUTO_RETRY_ONCE").is_ok()
                    {
                        self.auto_retry_done = true;
                        auto_retry_now = true;
                    }
                }
                if diag.is_stalled() && !self.proxy_hint_shown {
                    self.proxy_hint_shown = true;
                    if diag.fatal {
                        self.toast(
                            ToastKind::Error,
                            format!(
                                "网盘流已熔断：{}（连续失败 {} 块）。已停止重试，请换文件或重新登录",
                                diag.fatal_reason, diag.consecutive_failures
                            ),
                        );
                    } else {
                        self.toast(
                            ToastKind::Error,
                            format!(
                                "网盘流上游连续失败（错误 {} 次/换链 {} 次，已下载 0 B）：文件可能无权限或链接受限（如百度 31326），请换文件或重新登录",
                                diag.errors, diag.restarts
                            ),
                        );
                    }
                }
            }
        }
        if auto_retry_now {
            wp_core::log_info!("播放器", "验收：自动模拟点击「重试」（WP_AUTO_RETRY_ONCE）");
            self.retry_remote_playback();
        }

        if let Some(ms) = self.dev.wait_media_ms {
            // 触发条件：媒体已打开 **且** 视频区至少画过一帧（render bridge 已初始化、
            // 引擎排队的 defer-open 已执行），此时阻塞才会让 mpv 真正开始拉流/解码。
            let render_started = self
                .player
                .render
                .as_ref()
                .map(|render| render.stats().paint_calls > 0)
                .unwrap_or(false);
            let media_ready = self.player.has_media() && render_started;
            if !self.waited_media && media_ready {
                self.waited_media = true;
                wp_core::log_info!(
                    "播放器",
                    "验收：视频区已渲染，阻塞等待 {ms}ms 让 mpv 拉流/首帧"
                );
                std::thread::sleep(std::time::Duration::from_millis(ms));
                self.player.tick(&ctx);
            }
        }

        // 验收诊断：WP_PLAYER_DIAG=1 时每 120 帧打印播放器状态时间线
        if std::env::var("WP_PLAYER_DIAG").is_ok()
            && self.frames % 120 == 0
            && self.page == Page::Player
        {
            let snap = &self.player.snapshot;
            let stats = self.player.render.as_ref().map(|render| render.stats());
            let proxy = self
                .stream_token
                .as_ref()
                .and_then(|token| self.stream_proxy.stats(token));
            println!(
                "PLAYER_TICK frames={} pos={:.2} state={:?} playing={} real={} render={:?} proxy_buffered={:?} downloaded={:?}",
                self.frames,
                snap.position_secs,
                snap.state,
                self.player.is_playing(),
                self.player.is_real_playback(),
                stats.map(|s| (s.paint_calls, s.frames_rendered, s.first_frame)),
                proxy.as_ref().map(|s| s.buffered_bytes),
                proxy.as_ref().map(|s| s.downloaded_bytes),
            );
        }

        // 主题切换
        if self.applied_theme != self.theme.name {
            theme::apply(&ctx, self.theme);
            self.applied_theme = self.theme.name.to_string();
        }

        self.handle_shortcuts(&ctx);

        // 播放器伪全屏：隐藏顶栏/底栏/侧栏（页内 chrome 由 player 页自行隐藏）
        let player_fullscreen = self.page == Page::Player && self.player.fullscreen;
        // 播放器页可选隐藏左侧应用导航栏（窗口模式）：把更多宽度留给视频
        let player_hide_left_nav =
            self.page == Page::Player && !self.player.chrome.left_nav;

        if !player_fullscreen {
            // ── 顶栏：网盘导航 + 账号区
            // 高度随第 2 行实例标签的换行数自适应（至少 88，与原先单行一致）。
            egui::Panel::top("topbar")
                .exact_size((60.0 + self.topbar_tabs_h.clamp(26.0, 480.0)).max(88.0))
                .frame(
                    egui::Frame::NONE
                        .fill(self.theme.nav_bg)
                        .inner_margin(egui::Margin::symmetric(10, 6)),
                )
                .show(ui, |ui| self.topbar(ui));

            // ── 底栏：状态
            egui::Panel::bottom("statusbar")
                .exact_size(theme::size::STATUSBAR_H)
                .frame(
                    egui::Frame::NONE
                        .fill(self.theme.card)
                        .inner_margin(egui::Margin::symmetric(10, 2)),
                )
                .show(ui, |ui| self.statusbar(ui));

            // ── 左栏：功能导航（播放器页可隐藏；全屏自动隐藏）
            if !player_hide_left_nav {
                egui::Panel::left("sidebar")
                    .exact_size(theme::size::SIDEBAR_W)
                    .resizable(false)
                    .frame(
                        egui::Frame::NONE
                            .fill(self.theme.card)
                            .inner_margin(egui::Margin::symmetric(8, 10)),
                    )
                    .show(ui, |ui| self.sidebar(ui));
            }
        }

        // ── 中央内容
        let content_margin: i8 = if player_fullscreen { 0 } else { 10 };
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(self.theme.bg)
                    .inner_margin(egui::Margin::same(content_margin)),
            )
            .show(ui, |ui| match self.page {
                Page::Browser => pages::browser::show(self, ui),
                Page::Accounts => pages::accounts::show(self, ui),
                Page::Player => pages::player::show(self, ui),
                Page::Transfers => pages::transfers::show(self, ui),
                Page::Ai => pages::ai::show(self, ui),
                Page::Tools => pages::tools::show(self, ui),
                Page::Guard => pages::guard_page::show(self, ui),
                Page::Logs => pages::logs::show(self, ui),
                Page::Settings => pages::settings::show(self, ui),
                Page::About => pages::about::show(self, ui),
            });

        // ── 对话框
        dialogs::show(self, &ctx);
        self.show_file_picker(&ctx);
        self.show_toasts(&ctx);

        // 独立播放窗口（第二 viewport；与主界面共享同一播放器/渲染桥）
        self.show_independent_player_window(&ctx);

        // 开发/验收截图模式
        self.maybe_screenshot(&ctx);

        // 有任务在跑 / 有加载中 → 保持刷新
        let busy = self
            .transfer_stats
            .active
            .saturating_add(self.transfer_stats.queued)
            > 0
            || self.browse.values().any(|b| b.loading)
            || self.dialog.is_some()
            || self.file_picker.is_some();
        if busy {
            ctx.request_repaint_after(Duration::from_millis(120));
        } else {
            ctx.request_repaint_after(Duration::from_millis(600));
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        // 退出时先收掉内置登录窗口：否则登录线程随进程结束、Chromium 变孤儿留在桌面
        self.close_xunlei_session();
        crate::browser_login::shutdown_active();
        // 先关闭网盘代理会话，再按序释放渲染桥 → 引擎
        self.close_stream_session();
        // 顺序：先销毁渲染桥（释放 mpv render ctx/FBO/纹理）→ 再停引擎；
        // 反序会让 mpv 访问已释放的 GL 资源（media-core 明确要求）。
        self.player.shutdown_all(gl);
    }
}

impl App {
    fn poll_logs(&mut self) {
        let new_lines = wp_core::logging::recent_since(self.log_last_seq);
        if let Some(last) = new_lines.last() {
            self.log_last_seq = last.seq;
        }
        if !new_lines.is_empty() {
            self.log_lines.extend(new_lines);
            if self.log_lines.len() > 5000 {
                let keep = self.log_lines.len() - 5000;
                self.log_lines.drain(0..keep);
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() || self.file_picker.is_some() {
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                self.dialog = None;
                self.file_picker = None;
            }
            return;
        }
        // 播放器页快捷键（空格暂停/←→ seek/F 全屏/S 字幕/D 弹幕/Esc 退出全屏）
        // 仅当没有输入框聚焦时消费，避免与文本框/面板输入冲突。
        if self.page == Page::Player && !ctx.egui_wants_keyboard_input() {
            self.player_shortcuts(ctx);
        }
        let (f5, del, enter, backspace, ctrl_f, ctrl_u, ctrl_1_6) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::F5),
                i.key_pressed(egui::Key::Delete),
                i.key_pressed(egui::Key::Enter),
                i.key_pressed(egui::Key::Backspace),
                i.modifiers.ctrl && i.key_pressed(egui::Key::F),
                i.modifiers.ctrl && i.key_pressed(egui::Key::U),
                (
                    i.modifiers.ctrl && i.key_pressed(egui::Key::Num1),
                    i.modifiers.ctrl && i.key_pressed(egui::Key::Num2),
                    i.modifiers.ctrl && i.key_pressed(egui::Key::Num3),
                    i.modifiers.ctrl && i.key_pressed(egui::Key::Num4),
                    i.modifiers.ctrl && i.key_pressed(egui::Key::Num5),
                    i.modifiers.ctrl && i.key_pressed(egui::Key::Num6),
                ),
            )
        });
        if ctrl_1_6.0 {
            self.page = Page::Browser;
        }
        if ctrl_1_6.1 {
            self.page = Page::Transfers;
        }
        if ctrl_1_6.2 {
            self.page = Page::Guard;
        }
        if ctrl_1_6.3 {
            self.page = Page::Logs;
        }
        if ctrl_1_6.4 {
            self.page = Page::Settings;
        }
        if ctrl_1_6.5 {
            self.page = Page::About;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Num7)) {
            self.page = Page::Tools;
        }
        let _ = ctrl_f;
        if f5 {
            let id = self.active_drive_id();
            let path = self
                .browse
                .get(&id)
                .map(|s| s.path.clone())
                .unwrap_or_default();
            if !path.is_empty() {
                self.load_dir_for(&id, &path);
            }
        }
        if backspace {
            self.go_back();
        }
        if self.page == Page::Browser {
            if del {
                if let Some(a) = self.pending_delete_action() {
                    self.dialog = Some(Dialog::Confirm(a));
                }
            }
            if enter {
                let entries = self.selected_entries();
                if entries.len() == 1 {
                    self.open_entry(&entries[0]);
                }
            }
            let _ = ctrl_u;
        }
    }

    pub fn pending_delete_action(&mut self) -> Option<ConfirmDialog> {
        let entries = self.selected_entries();
        if entries.is_empty() {
            return None;
        }
        let id = self.active_drive_id();
        let paths: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
        Some(ConfirmDialog {
            title: "删除确认".into(),
            message: format!(
                "确认删除选中的 {} 项？\n{}",
                paths.len(),
                paths.iter().take(6).cloned().collect::<Vec<_>>().join("\n")
            ),
            danger: true,
            action: ConfirmAction::Delete { drive: id, paths },
        })
    }

    /// 处理顶栏网盘实例按钮/右键菜单的操作。
    fn handle_top_action(&mut self, act: TopDriveAction) {
        match act {
            TopDriveAction::Switch(i) => {
                if i >= self.drives.len() {
                    return;
                }
                self.active = i;
                let id = self.drives[i].id().to_string();
                self.page = Page::Browser;
                if !self.browse.contains_key(&id) {
                    self.load_dir_for(&id, "/");
                }
                self.cfg.ui.last_drive = id;
                self.save_config();
            }
            TopDriveAction::Login(id) => {
                if let Some(i) = self.slot_idx(&id) {
                    self.active = i;
                    self.page = Page::Browser;
                    if !self.browse.contains_key(&id) {
                        self.load_dir_for(&id, "/");
                    }
                    self.open_login_dialog();
                } else {
                    self.toast(ToastKind::Warn, "该实例未启用，无法登录");
                }
            }
            TopDriveAction::Logout(id) => {
                if let Some(drive) = self.slot_by_id(&id).and_then(|s| s.drive.clone()) {
                    let did = id.clone();
                    self.spawn(async move {
                        Event::LoggedOut {
                            drive: did,
                            result: drive.logout().await,
                        }
                    });
                }
            }
            TopDriveAction::Refresh(id) => self.refresh_account(&id),
            TopDriveAction::AddAccount(kind) => self.add_account_and_login(kind),
            TopDriveAction::OpenAddDialog => self.open_add_drive_dialog(),
            TopDriveAction::Remove(id) => {
                self.cfg.drives.retain(|d| d.id != id);
                self.rebuild_drives();
                self.save_config();
                self.toast(
                    ToastKind::Info,
                    format!("已移除实例 {id}（仅配置；云端文件与凭证目录未删）"),
                );
            }
        }
    }

    fn topbar_brand(&self, ui: &mut egui::Ui) {
        let t = self.theme;
        if let Some(logo) = &self.logo {
            ui.add(egui::Image::new(egui::load::SizedTexture::new(
                logo.id(),
                egui::vec2(24.0, 24.0),
            )));
        }
        ui.label(
            egui::RichText::new("网盘管理")
                .size(17.0)
                .strong()
                .color(t.accent),
        );
        ui.label(
            egui::RichText::new(format!("v{}", wp_core::APP_VERSION))
                .size(11.0)
                .color(t.text_weak),
        );
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
    }

    fn topbar_drives(&mut self, ui: &mut egui::Ui) {
        let t = self.theme;
        // 网盘实例切换（同一家网盘可有多个账号实例：百度网盘 / 百度小号 …）。
        // 每个实例独立凭证目录，可同时登录；右键菜单提供登录/退出/刷新/再加账号等快捷操作。
        let drives: Vec<(
            usize,
            String,
            String,
            DriveKind,
            bool,
            AccountStatus,
            Option<(String, String)>,
        )> = self
            .drives
            .iter()
            .enumerate()
            .map(|(i, s)| {
                (
                    i,
                    s.id().to_string(),
                    s.display().to_string(),
                    s.kind(),
                    s.drive.is_some(),
                    s.status.clone(),
                    s.account
                        .as_ref()
                        .map(|a| (a.display_name.clone(), a.user_name.clone())),
                )
            })
            .collect();
        let mut action: Option<TopDriveAction> = None;
        for (i, id, name, kind, available, status, account) in drives {
            let selected = i == self.active;
            let dot_color = match &status {
                AccountStatus::LoggedIn => t.success,
                AccountStatus::ReadOnly(_) => t.warning,
                AccountStatus::LoggedOut => t.warning,
                AccountStatus::Failed(_) => t.error,
                _ => t.text_weak,
            };
            let brand = egui::Color32::from_rgb(
                kind.brand_color()[0],
                kind.brand_color()[1],
                kind.brand_color()[2],
            );
            let text_color = if selected {
                if t.dark {
                    egui::Color32::from_rgb(18, 18, 22)
                } else {
                    egui::Color32::WHITE
                }
            } else {
                t.text
            };
            let fill = if selected { brand } else { t.card };
            let mut btn = egui::Button::new(
                egui::RichText::new(format!("{} {}", kind.icon(), name))
                    .size(13.0)
                    .color(text_color),
            )
            .fill(fill)
            .corner_radius(theme::radius(14));
            if !selected {
                btn = btn.stroke(egui::Stroke::new(1.0, t.border));
            }
            let resp = ui.add(btn);
            // 状态点画在按钮左侧
            let dot_center = resp.rect.left_top() + egui::vec2(9.0, resp.rect.height() / 2.0);
            ui.painter().circle_filled(dot_center, 3.0, dot_color);
            let acct_line = match &account {
                Some((display, user)) if !user.trim().is_empty() && display != user => {
                    format!("账号：{user}（{display}）")
                }
                Some((display, _)) => format!("账号：{display}"),
                None => "账号：未登录".to_string(),
            };
            let tip = format!(
                "实例：{id}\n{acct_line}\n状态：{}\n\n左键切换 · 右键更多操作（登录/退出/刷新/再加账号）",
                status.label()
            );
            let resp = resp.on_hover_text(if available {
                tip
            } else {
                "该网盘未初始化成功".to_string()
            });
            let mut ctx_action: Option<TopDriveAction> = None;
            resp.context_menu(|ui| {
                ui.set_min_width(180.0);
                if ui.button("🔐 登录 / 更换账号…").clicked() {
                    ctx_action = Some(TopDriveAction::Login(id.clone()));
                    ui.close();
                }
                if ui.button("🚪 退出登录（仅清本地凭证）").clicked() {
                    ctx_action = Some(TopDriveAction::Logout(id.clone()));
                    ui.close();
                }
                if ui.button("🔄 刷新账号状态").clicked() {
                    ctx_action = Some(TopDriveAction::Refresh(id.clone()));
                    ui.close();
                }
                if ui
                    .button(format!("➕ 再加一个{}账号", kind.label()))
                    .clicked()
                {
                    ctx_action = Some(TopDriveAction::AddAccount(kind));
                    ui.close();
                }
                ui.separator();
                if ui.button("🗑 移除该实例（仅配置）").clicked() {
                    ctx_action = Some(TopDriveAction::Remove(id.clone()));
                    ui.close();
                }
            });
            if ctx_action.is_some() {
                action = ctx_action;
            }
            if resp.clicked() && available {
                action = Some(TopDriveAction::Switch(i));
            }
        }
        // 「＋ 添加」：放在网盘实例行末尾（整行可容纳全部实例 + 添加入口）。
        // 即使一个实例都没有也必须可用，避免“删干净后无法再添加”的死角。
        ui.add_space(4.0);
        let plus = ui
            .add_sized(
                [64.0, 24.0],
                egui::Button::new(
                    egui::RichText::new("＋ 添加").size(12.0).color(t.text_weak),
                )
                .fill(t.card)
                .corner_radius(theme::radius(14)),
            )
            .on_hover_text("添加网盘 / 本机（百度 · 夸克 · 光鸭 · 本机 · 演示）");
        if plus.clicked() {
            action = Some(TopDriveAction::OpenAddDialog);
        }
        if let Some(act) = action {
            self.handle_top_action(act);
        }
    }

    fn topbar_right(&mut self, ui: &mut egui::Ui) {
        let t = self.theme;
        // 主题快速切换
        let mut theme_name = self.theme.name.to_string();
        egui::ComboBox::from_id_salt("theme_quick")
            .selected_text(egui::RichText::new("🎨").size(14.0))
            .width(60.0)
            .show_ui(ui, |ui| {
                for th in theme::THEMES.iter() {
                    if ui
                        .selectable_label(theme_name == th.name, th.display)
                        .clicked()
                    {
                        theme_name = th.name.to_string();
                    }
                }
            });
        if theme_name != self.theme.name {
            self.theme = theme::by_name(&theme_name);
            self.cfg.ui.theme = theme_name.clone();
            self.settings_draft.theme = theme_name;
            self.save_config();
        }
        // 账号区
        if let Some(slot) = self.drives.get(self.active) {
            let name = slot.display().to_string();
            let status = slot.status.clone();
            let quota = slot.account.as_ref().and_then(|a| a.quota);
            // 先把账号展示字段拷出来，避免后续 menu 回调里借 self 可变时仍持有 slot 借用。
            let account_view = slot
                .account
                .as_ref()
                .map(|a| (a.display_name.clone(), a.vip.clone()));
            if let Some(q) = quota {
                // 容量数字改由左侧账号信息行（图1）统一展示（含已用百分比）；这里只保留进度条。
                ui.add(
                    egui::ProgressBar::new(q.used_ratio())
                        .desired_width(90.0)
                        .fill(t.accent)
                        .corner_radius(theme::radius(3)),
                );
            }
            let (status_text, status_color) = match &status {
                AccountStatus::LoggedIn => (name, t.success),
                AccountStatus::ReadOnly(_) => ("已登录（只读）".to_string(), t.warning),
                AccountStatus::Checking => ("检查中…".to_string(), t.warning),
                AccountStatus::LoggedOut => ("未登录".to_string(), t.warning),
                AccountStatus::Failed(_) => ("状态异常".to_string(), t.error),
                AccountStatus::Unknown => ("未知".to_string(), t.text_weak),
            };
            let mut do_login = false;
            let mut do_account = false;
            let status_label = crate::widgets::ellipsis(&status_text, 18);
            ui.menu_button(
                egui::RichText::new(format!("👤 {status_label}")).color(status_color),
                |ui| {
                    if ui.button("🔐 登录 / 管理").clicked() {
                        do_login = true;
                        ui.close();
                    }
                    if ui.button("🔄 刷新状态").clicked() {
                        do_account = true;
                        ui.close();
                    }
                    if ui.button("🚪 退出登录").clicked() {
                        do_account = false;
                        do_login = false;
                        if let Some(slot) = self.drives.get(self.active) {
                            let id = slot.id().to_string();
                            if let Some(drive) = slot.drive.clone() {
                                self.spawn(async move {
                                    Event::LoggedOut {
                                        drive: id,
                                        result: drive.logout().await,
                                    }
                                });
                            }
                        }
                        ui.close();
                    }
                },
            );
            if do_login {
                self.open_login_dialog();
            }
            if do_account {
                let id = self.active_drive_id();
                self.refresh_account(&id);
            }
            // 图1：账号信息（登录状态 + 账号名 + 容量含已用百分比）放在图2（当前网盘菜单 + 容量条 + 主题）左侧。
            // 注意当前是 right_to_left 布局：后添加的控件显示在更左边。
            let (account_status, account_status_color) = match &status {
                AccountStatus::LoggedIn => ("🟢 已登录", t.success),
                AccountStatus::ReadOnly(_) => ("🟠 已登录（只读）", t.warning),
                AccountStatus::Checking => ("⏳ 检查中", t.warning),
                AccountStatus::LoggedOut => ("🟡 未登录", t.warning),
                AccountStatus::Failed(_) => ("🔴 状态异常", t.error),
                AccountStatus::Unknown => ("⚪ 未检查", t.text_weak),
            };
            ui.add_space(8.0);
            if let Some((display_name, vip)) = account_view.as_ref() {
                if let Some(q) = quota {
                    ui.label(
                        egui::RichText::new(q.summary())
                            .size(11.0)
                            .color(t.text_weak),
                    );
                }
                let acct_name = if vip.is_empty() {
                    display_name.clone()
                } else {
                    format!("{display_name} · {vip}")
                };
                ui.label(
                    egui::RichText::new(crate::widgets::ellipsis(&acct_name, 28))
                        .size(12.0)
                        .color(t.text_weak),
                );
            }
            ui.label(
                egui::RichText::new(account_status)
                    .size(12.0)
                    .color(account_status_color),
            );
        }
    }

    /// 顶部两行（美化版）：
    /// 第 1 行：品牌（左）+ 账号信息图1（状态 / 账号 / 容量含百分比）+ 当前网盘菜单 / 容量条 / 主题图2（右）；
    /// 第 2 行：全部网盘实例标签 + ＋添加（独占整行，单开一行显示）。
    fn topbar(&mut self, ui: &mut egui::Ui) {
        let full_w = ui.available_width();
        // 第 1 行：品牌 + 右侧「图1 账号信息 + 图2 当前网盘/容量条/主题」。
        ui.allocate_ui_with_layout(
            egui::vec2(full_w, 26.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                self.topbar_brand(ui);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.topbar_right(ui);
                });
            },
        );
        ui.add_space(2.0);
        // 第 2 行：网盘实例标签（实例多时自动换行，全部可见；换行使行高变化，下一帧顶栏自动增高）。
        // 立即 request_repaint，避免增高前的那一帧把新行裁掉。
        let row = ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            self.topbar_drives(ui);
        });
        let used_h = row.response.rect.height();
        if (used_h - self.topbar_tabs_h).abs() > 0.5 {
            self.topbar_tabs_h = used_h.clamp(26.0, 480.0);
            ui.ctx().request_repaint();
        }
    }

    pub fn open_login_dialog(&mut self) {
        let id = self.active_drive_id();
        if let Some(slot) = self.slot_by_id(&id) {
            let caps = slot.caps().map(|c| c.auth).unwrap_or_default();
            let kind_key = slot.cfg.kind.slug().to_string();
            let preferred_raw = self.login_tabs.get(&kind_key).copied();
            let is_xunlei = slot.cfg.kind == DriveKind::Xunlei;
            let is_unicom = matches!(
                slot.cfg.kind,
                DriveKind::Unicom | DriveKind::Yidong | DriveKind::PikPak | DriveKind::Gdrive | DriveKind::Pan123 | DriveKind::Weiyun | DriveKind::Ctfile | DriveKind::Mega | DriveKind::Alipan | DriveKind::Tianyi | DriveKind::OneDrive | DriveKind::Uc
            );
            // 旧版迅雷登录方式（Qr/Password/Sms）统一映射到新版「迅雷」分类。
            let preferred = match preferred_raw {
                Some(LoginTab::Qr) | Some(LoginTab::Password) | Some(LoginTab::Sms)
                    if is_xunlei =>
                {
                    Some(LoginTab::Xunlei)
                }
                Some(LoginTab::Cookie) if is_xunlei => None,
                p => p,
            };
            let mut dlg = LoginDialog::new(id.clone());
            dlg.caps = caps;
            // 联通 / 移动云盘网页端要手机短信登录、谷歌云盘要 Google 账号登录，默认直接走内置浏览器；Cookie/Token 仍保留为手动入口。
            // 联通 / 移动云盘 / Mega 网页端需短信或网页登录，默认直接走内置浏览器；Cookie/Token 仍保留为手动入口。
            // 联通 / 移动 / 天翼云盘网页端要手机短信登录，默认直接走内置浏览器；Cookie/Token 仍保留为手动入口。
            let fallback = if is_unicom {
                LoginTab::Browser
            } else if is_xunlei {
                LoginTab::Xunlei
            } else if caps.qr {
                LoginTab::Qr
            } else if caps.cookie {
                LoginTab::Cookie
            } else if caps.sms {
                LoginTab::Sms
            } else if caps.browser {
                LoginTab::Browser
            } else {
                LoginTab::Token
            };
            // 记忆的登录方式若当前网盘仍支持，则优先；否则回退默认
            dlg.tab = preferred
                .filter(|t| match t {
                    LoginTab::Qr => caps.qr,
                    LoginTab::Password => false,
                    LoginTab::Cookie => caps.cookie,
                    LoginTab::Sms => caps.sms,
                    LoginTab::Token => caps.token,
                    LoginTab::Browser => caps.browser,
                    LoginTab::Xunlei | LoginTab::Wechat | LoginTab::Qq | LoginTab::Weibo => {
                        is_xunlei
                    }
                })
                .unwrap_or(fallback);
            let mut chosen = dlg.tab;
            let mut provider = match chosen {
                LoginTab::Wechat => XunleiQrProvider::Wechat,
                LoginTab::Qq => XunleiQrProvider::Qq,
                LoginTab::Weibo => XunleiQrProvider::Weibo,
                _ => XunleiQrProvider::Xunlei,
            };
            // 开发/截图/联调：可按环境变量直接打开某个迅雷提供方与方式（不影响正常 UI 选择）。
            if is_xunlei {
                match std::env::var("WP_XUNLEI_PROVIDER")
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "wechat" => {
                        chosen = LoginTab::Wechat;
                        provider = XunleiQrProvider::Wechat;
                        dlg.tab = chosen;
                    }
                    "qq" => {
                        chosen = LoginTab::Qq;
                        provider = XunleiQrProvider::Qq;
                        dlg.tab = chosen;
                    }
                    "weibo" => {
                        chosen = LoginTab::Weibo;
                        provider = XunleiQrProvider::Weibo;
                        dlg.tab = chosen;
                    }
                    "xunlei" => {
                        chosen = LoginTab::Xunlei;
                        provider = XunleiQrProvider::Xunlei;
                        dlg.tab = chosen;
                    }
                    _ => {}
                }
                match std::env::var("WP_XUNLEI_METHOD")
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "sms" => dlg.xunlei_method = XunleiMethod::Sms,
                    "password" => dlg.xunlei_method = XunleiMethod::Password,
                    "qr" => dlg.xunlei_method = XunleiMethod::Qr,
                    _ => {}
                }
            }
            dlg.xunlei_qr_provider = provider;
            let chosen_method = dlg.xunlei_method;
            self.dialog = Some(Dialog::Login(dlg));
            if is_xunlei {
                // 迅雷提供方分类：默认直接取所选提供方的扫码二维码；手机短信/账号密码由子标签切换。
                if matches!(
                    chosen,
                    LoginTab::Xunlei | LoginTab::Wechat | LoginTab::Qq | LoginTab::Weibo
                ) && chosen_method == XunleiMethod::Qr
                {
                    self.start_xunlei_qr(&id, provider);
                }
            } else if caps.qr {
                self.start_qr_login(&id);
            }
        }
    }

    pub fn start_qr_login(&mut self, drive_id: &str) {
        if let Some(slot) = self.slot_by_id(drive_id) {
            if let Some(drive) = slot.drive.clone() {
                let id = drive_id.to_string();
                self.spawn(async move {
                    Event::QrStarted {
                        drive: id,
                        result: drive.begin_qr().await,
                    }
                });
            }
        }
    }

    /// 确保迅雷“类光鸭”登录后台会话已启动（离屏 Chromium；只启动一次）。
    fn ensure_xunlei_session(&mut self, drive_id: &str) {
        if self.xunlei_login_tx.is_some() && self.xunlei_login_drive.as_deref() == Some(drive_id) {
            return;
        }
        self.close_xunlei_session();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tx_event = self.event_tx.clone();
        let id2 = drive_id.to_string();
        let sink = Box::new(move |ev| {
            let _ = tx_event.send(Event::XunleiLogin {
                drive: id2.clone(),
                event: ev,
            });
        });
        let tx = crate::browser_login::start_xunlei_session(
            drive_id,
            &self.paths.root,
            cancel.clone(),
            sink,
        );
        self.xunlei_login_tx = Some(tx);
        self.xunlei_login_drive = Some(drive_id.to_string());
        self.xunlei_login_cancel = Some(cancel);
    }

    /// 向迅雷后台登录会话发送命令（自动启动会话）。
    pub fn send_xunlei_cmd(&mut self, drive_id: &str, cmd: crate::browser_login::XunleiCmd) {
        self.ensure_xunlei_session(drive_id);
        if let Some(tx) = &self.xunlei_login_tx {
            let _ = tx.send(cmd);
        }
    }

    /// 关闭迅雷后台登录会话（取消并清理离屏 Chromium）。
    pub fn close_xunlei_session(&mut self) {
        if let Some(tx) = self.xunlei_login_tx.take() {
            let _ = tx.send(crate::browser_login::XunleiCmd::Close);
        }
        if let Some(c) = self.xunlei_login_cancel.take() {
            c.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.xunlei_login_drive = None;
    }

    /// 获取/刷新迅雷扫码登录二维码（迅雷 App / 微信 / QQ / 微博）。
    pub fn start_xunlei_qr(
        &mut self,
        drive_id: &str,
        provider: crate::browser_login::XunleiQrProvider,
    ) {
        if let Some(Dialog::Login(d)) = self.dialog.as_mut() {
            if d.drive == drive_id {
                d.xunlei_qr_provider = provider;
                d.xunlei_qr_loading = true;
                d.xunlei_qr_png = None;
                d.xunlei_qr_texture = None;
                d.xunlei_status = format!("正在获取 {} 二维码…", provider.title());
                d.error.clear();
            }
        }
        self.send_xunlei_cmd(
            drive_id,
            crate::browser_login::XunleiCmd::StartQr { provider },
        );
    }

    /// 打开本机浏览器完成登录（百度/夸克的短信登录在网页风控组件里，参考 V8.3 老项目内置浏览器）。
    /// 用户在浏览器里完成短信/扫码/密码登录后，后台线程通过 CDP 读取 Cookie 并交给 `login_cookie`。
    pub fn start_browser_login(&mut self, drive_id: &str, xunlei_mode: XunleiLoginMode) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        if slot.drive.is_none() {
            self.toast(ToastKind::Error, "该实例未初始化成功，无法打开内置登录窗口");
            return;
        }
        let kind = slot.cfg.kind;
        // 光鸭没有 Cookie 登录能力：浏览器登录 = 内置窗口打开设备授权页 + 设备码轮询
        if kind == DriveKind::Guangya {
            self.start_guangya_browser_login(drive_id);
            return;
        }
        if self.browser_login_cancel.is_some() {
            self.cancel_browser_login();
        }
        let id = drive_id.to_string();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.browser_login_cancel = Some(cancel.clone());
        self.browser_login_drive = Some(id.clone());
        if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
            login.browser_busy = true;
            login.browser_status = "正在启动浏览器…".to_string();
            login.error.clear();
        }
        let tx = self.event_tx.clone();
        let root = self.paths.root.clone();
        std::thread::spawn(move || {
            let id2 = id.clone();
            crate::browser_login::run_with_mode(
                kind,
                &id,
                &root,
                cancel,
                Box::new(move |ev| {
                    let _ = tx.send(Event::BrowserLogin {
                        drive: id2.clone(),
                        event: ev,
                    });
                }),
                xunlei_mode,
            );
        });
    }

    /// 光鸭的内置浏览器登录：先申请设备码，拿到授权页 URL 后开内置窗口；
    /// 授权确认由设备码轮询检测（窗口只负责显示页面）。
    fn start_guangya_browser_login(&mut self, drive_id: &str) {
        if self.browser_login_cancel.is_some() {
            self.cancel_browser_login();
        }
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.browser_login_cancel = Some(cancel);
        self.browser_login_drive = Some(drive_id.to_string());
        self.browser_device_pending = Some(drive_id.to_string());
        if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
            if login.drive == drive_id {
                login.browser_busy = true;
                login.browser_device = true;
                login.browser_status = "光鸭：正在申请设备授权码…".to_string();
                login.error.clear();
            }
        }
        self.start_qr_login(drive_id);
    }

    /// 取消正在等待的浏览器登录（关闭浏览器并清理临时配置）。
    pub fn cancel_browser_login(&mut self) {
        if let Some(c) = self.browser_login_cancel.take() {
            c.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        self.browser_login_drive = None;
        if let Some(Dialog::Login(login)) = self.dialog.as_mut() {
            if login.browser_busy {
                login.browser_status = "正在取消内置登录窗口…".to_string();
            }
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let t = self.theme;
        ui.add_space(2.0);
        for page in [
            Page::Browser,
            Page::Accounts,
            Page::Player,
            Page::Transfers,
            Page::Ai,
            Page::Tools,
            Page::Guard,
            Page::Logs,
            Page::Settings,
            Page::About,
        ] {
            let selected = self.page == page;
            let badge_text = if page == Page::Transfers {
                let n = self.transfer_stats.active + self.transfer_stats.queued;
                if n > 0 {
                    format!(" {n}")
                } else {
                    String::new()
                }
            } else {
                String::new()
            };
            let text = format!("{}  {}{}", page.icon(), page.label(), badge_text);
            let color = if selected { t.accent } else { t.text };
            let fill = if selected {
                t.hover
            } else {
                egui::Color32::TRANSPARENT
            };
            let resp = ui.add_sized(
                [theme::size::SIDEBAR_W - 20.0, 34.0],
                egui::Button::new(egui::RichText::new(text).size(14.0).color(color))
                    .fill(fill)
                    .corner_radius(theme::radius(6)),
            );
            if resp.clicked() {
                self.page = page;
            }
            ui.add_space(2.0);
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
            if ui
                .button(
                    egui::RichText::new("📂 下载目录")
                        .size(12.0)
                        .color(t.text_weak),
                )
                .clicked()
            {
                let dir = self.download_dir();
                if let Err(e) = wp_core::paths::open_path(&dir) {
                    self.toast(ToastKind::Error, format!("打开目录失败：{e}"));
                }
            }
            if ui
                .button(
                    egui::RichText::new("🗂 数据目录")
                        .size(12.0)
                        .color(t.text_weak),
                )
                .clicked()
            {
                let dir = self.paths.root.clone();
                if let Err(e) = wp_core::paths::open_path(&dir) {
                    self.toast(ToastKind::Error, format!("打开目录失败：{e}"));
                }
            }
        });
    }

    fn statusbar(&mut self, ui: &mut egui::Ui) {
        let t = self.theme;
        ui.horizontal_centered(|ui| {
            let active = self
                .active_slot()
                .map(|s| s.display().to_string())
                .unwrap_or_default();
            ui.label(
                egui::RichText::new(format!("当前：{active}"))
                    .size(11.0)
                    .color(t.text_weak),
            );
            ui.separator();
            let n_active = self.transfer_stats.active;
            let n_queued = self.transfer_stats.queued;
            if n_active + n_queued > 0 {
                ui.label(
                    egui::RichText::new(format!(
                        "⇅ {} 进行中 / {} 排队 · {}",
                        n_active,
                        n_queued,
                        wp_core::util::format_speed(self.transfer_stats.speed)
                    ))
                    .size(11.0)
                    .color(t.accent),
                );
            } else {
                ui.label(egui::RichText::new("⇅ 空闲").size(11.0).color(t.text_weak));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(if self.paths.portable {
                        "绿色版"
                    } else {
                        "用户数据目录"
                    })
                    .size(11.0)
                    .color(t.text_weak),
                );
                ui.separator();
                ui.label(
                    egui::RichText::new(format!("数据：{}", self.paths.root.display()))
                        .size(11.0)
                        .color(t.text_weak),
                );
            });
        });
    }

    fn show_toasts(&mut self, ctx: &egui::Context) {
        self.toasts
            .retain(|t| t.at.elapsed() < Duration::from_secs(6));
        if self.toasts.is_empty() {
            return;
        }
        let t = self.theme;
        let mut area = egui::Area::new(modal_id("toasts"))
            .anchor(
                egui::Align2::RIGHT_TOP,
                [-16.0, theme::size::TOPBAR_H + 12.0],
            )
            .order(egui::Order::Foreground);
        area = area.interactable(false);
        area.show(ctx, |ui| {
            for toast in &self.toasts {
                let (fg, icon) = match toast.kind {
                    ToastKind::Info => (t.accent, "ℹ"),
                    ToastKind::Success => (t.success, "✓"),
                    ToastKind::Warn => (t.warning, "⚠"),
                    ToastKind::Error => (t.error, "✕"),
                };
                egui::Frame::NONE
                    .fill(t.card)
                    .stroke(egui::Stroke::new(1.0, fg))
                    .corner_radius(theme::radius(8))
                    .inner_margin(egui::Margin::symmetric(14, 8))
                    .shadow(egui::epaint::Shadow {
                        offset: [0, 3],
                        blur: 12,
                        spread: 0,
                        color: egui::Color32::from_black_alpha(90),
                    })
                    .show(ui, |ui| {
                        ui.set_max_width(420.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(icon).color(fg).size(14.0));
                            ui.label(egui::RichText::new(&toast.text).size(13.0).color(t.text));
                        });
                    });
                ui.add_space(4.0);
            }
        });
    }

    fn maybe_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = self.dev.screenshot.clone() else {
            return;
        };
        // 截图帧可用 WP_SCREENSHOT_FRAME 覆盖（默认 8；真实播放首帧慢时用更大的帧号）
        let shot_frame: u64 = std::env::var("WP_SCREENSHOT_FRAME")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(8);
        if self.frames == shot_frame {
            // 真实播放验收诊断（--media/--page player 截图时输出到 stdout，便于无头排查）
            if self.page == Page::Player {
                let snap = self.player.snapshot.clone();
                let stats = self.player.render.as_ref().map(|render| render.stats());
                let proxy_stats = self
                    .stream_token
                    .as_ref()
                    .and_then(|token| self.stream_proxy.stats(token));
                println!(
                    "PLAYER_DIAG position={:.3} state={:?} hwdec={:?} dropped={} real={} render_stats={:?} render_err={:?} proxy={:?}",
                    snap.position_secs,
                    snap.state,
                    snap.hwdec,
                    snap.dropped_frames,
                    self.player.is_real_playback(),
                    stats.map(|s| (
                        s.paint_calls,
                        s.frames_rendered,
                        s.frames_reused,
                        s.last_update_flags,
                        s.first_frame
                    )),
                    self.player
                        .render
                        .as_ref()
                        .and_then(|render| render.last_error()),
                    proxy_stats,
                );
            }
            let p = path.clone();
            ctx.request_screenshot(move |img| {
                let (w, h) = (img.size[0], img.size[1]);
                let mut buf = Vec::with_capacity(w * h * 4);
                for px in &img.pixels {
                    buf.extend_from_slice(&[px.r(), px.g(), px.b(), px.a()]);
                }
                if let Some(im) = image::RgbaImage::from_raw(w as u32, h as u32, buf) {
                    match im.save(&p) {
                        Ok(()) => println!("SCREENSHOT_SAVED {} {}x{}", p.display(), w, h),
                        Err(e) => println!("SCREENSHOT_SAVE_FAILED {e}"),
                    }
                }
            });
        }
        let exit_at = self.dev.exit_after_frames.unwrap_or(20);
        if self.frames >= exit_at {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint();
    }

    pub fn show_file_picker(&mut self, ctx: &egui::Context) {
        let Some(mut picker) = self.file_picker.take() else {
            return;
        };
        let mut action: Option<FilePickerAction> = None;
        let t = self.theme;
        egui::Modal::new(modal_id("file_picker")).show(ctx, |ui| {
            ui.set_width(720.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(if picker.dir_mode {
                        match picker.purpose {
                            FilePickerPurpose::UploadFolder => "选择要上传的文件夹",
                            FilePickerPurpose::DownloadTo => "选择下载位置",
                            _ => "选择目录",
                        }
                    } else {
                        match picker.purpose {
                            FilePickerPurpose::Upload => "选择上传文件",
                            FilePickerPurpose::PlayMedia => "选择要播放的本地媒体",
                            FilePickerPurpose::SubtitleFile => "选择外挂字幕文件",
                            _ => "选择文件",
                        }
                    })
                    .size(16.0)
                    .strong()
                    .color(t.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("✕ 关闭").clicked() {
                        action = Some(FilePickerAction::Close);
                    }
                });
            });
            ui.separator();
            // 路径栏
            ui.horizontal(|ui| {
                if ui.button("⬆ 上级").clicked() {
                    if let Some(parent) = picker.path.parent() {
                        action = Some(FilePickerAction::Navigate(parent.to_path_buf()));
                    }
                }
                if ui.button("🏠 主目录").clicked() {
                    if let Some(home) = dirs::home_dir() {
                        action = Some(FilePickerAction::Navigate(home));
                    }
                }
                let mut manual = picker.manual.clone();
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut manual)
                        .desired_width(380.0)
                        .hint_text("可直接输入路径后回车"),
                );
                if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    action = Some(FilePickerAction::Navigate(PathBuf::from(manual.trim())));
                }
                picker.manual = manual;
                if ui.button("跳转").clicked() {
                    action = Some(FilePickerAction::Navigate(PathBuf::from(
                        picker.manual.trim(),
                    )));
                }
            });
            ui.label(
                egui::RichText::new(picker.path.display().to_string())
                    .size(12.0)
                    .color(t.text_weak),
            );
            if !picker.error.is_empty() {
                ui.label(egui::RichText::new(&picker.error).size(12.0).color(t.error));
            }
            ui.separator();
            let mut navigate: Option<PathBuf> = None;
            egui::ScrollArea::vertical()
                .max_height(340.0)
                .show(ui, |ui| {
                    // 按用途过滤：上传=全部；播放器=仅音视频；字幕=仅字幕文件（目录始终显示）
                    let entries: Vec<LocalEntry> = picker
                        .entries
                        .iter()
                        .filter(|e| {
                            e.is_dir
                                || match picker.purpose {
                                    FilePickerPurpose::Upload
                                    | FilePickerPurpose::UploadFolder
                                    | FilePickerPurpose::DownloadDir
                                    | FilePickerPurpose::DownloadTo => true,
                                    FilePickerPurpose::PlayMedia => {
                                        crate::pages::player::is_media_file(&e.name)
                                    }
                                    FilePickerPurpose::SubtitleFile => {
                                        crate::pages::player::is_subtitle_file(&e.name)
                                    }
                                }
                        })
                        .cloned()
                        .collect();
                    for e in &entries {
                        ui.horizontal(|ui| {
                            if e.is_dir {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new(format!("📁 {}", e.name))
                                                .color(t.text),
                                        )
                                        .fill(egui::Color32::TRANSPARENT),
                                    )
                                    .clicked()
                                {
                                    navigate = Some(e.path.clone());
                                }
                            } else if picker.dir_mode {
                                ui.label(
                                    egui::RichText::new(format!("📄 {}", e.name))
                                        .size(13.0)
                                        .color(t.text_weak),
                                );
                            } else {
                                let checked = picker.selected.contains(&e.path);
                                let mut c = checked;
                                if ui.checkbox(&mut c, "").changed() {
                                    if c {
                                        picker.selected.insert(e.path.clone());
                                    } else {
                                        picker.selected.remove(&e.path);
                                    }
                                }
                                let icon = crate::widgets::file_icon(false, &e.name);
                                ui.label(
                                    egui::RichText::new(format!("{icon} {}", e.name))
                                        .size(13.0)
                                        .color(t.text),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(wp_core::util::format_size(e.size))
                                                .size(11.0)
                                                .color(t.text_weak),
                                        );
                                    },
                                );
                            }
                        });
                    }
                    if entries.is_empty() {
                        ui.label(
                            egui::RichText::new("（空目录 / 无匹配文件）")
                                .size(12.0)
                                .color(t.text_weak),
                        );
                    }
                });
            if let Some(p) = navigate {
                action = Some(FilePickerAction::Navigate(p));
            }
            ui.separator();
            ui.horizontal(|ui| {
                if picker.dir_mode {
                    let label = match picker.purpose {
                        FilePickerPurpose::UploadFolder => "✓ 上传此文件夹",
                        FilePickerPurpose::DownloadTo => "✓ 下载到此文件夹",
                        _ => "✓ 选择此目录",
                    };
                    if ui.button(label).clicked() {
                        action = Some(FilePickerAction::PickDir(picker.path.clone()));
                    }
                } else {
                    let button_label = match picker.purpose {
                        FilePickerPurpose::Upload
                        | FilePickerPurpose::UploadFolder
                        | FilePickerPurpose::DownloadDir => {
                            format!("✓ 上传所选（{}）", picker.selected.len())
                        }
                        FilePickerPurpose::DownloadTo => {
                            format!("✓ 下载所选（{}）", picker.selected.len())
                        }
                        FilePickerPurpose::PlayMedia => {
                            format!("▶ 播放所选（{}）", picker.selected.len())
                        }
                        FilePickerPurpose::SubtitleFile => {
                            format!("✓ 选择字幕（{}）", picker.selected.len())
                        }
                    };
                    if ui.button(button_label).clicked() {
                        action = Some(FilePickerAction::PickFiles(
                            picker.selected.iter().cloned().collect(),
                        ));
                    }
                }
                ui.label(
                    egui::RichText::new(format!("已选 {} 项", picker.selected.len()))
                        .size(12.0)
                        .color(t.text_weak),
                );
            });
        });

        match action {
            Some(FilePickerAction::Close) => {
                // 取消选下载位置：清楚待下载清单，避免下次误入队
                if matches!(picker.purpose, FilePickerPurpose::DownloadTo) {
                    self.pending_download = None;
                }
            }
            Some(FilePickerAction::Navigate(p)) => {
                load_local_dir(&mut picker, &p);
                self.file_picker = Some(picker);
            }
            Some(FilePickerAction::PickDir(p)) => {
                self.pick_dir_result(p, picker.purpose);
            }
            Some(FilePickerAction::PickFiles(files)) => {
                self.file_picker = None;
                match picker.purpose {
                    FilePickerPurpose::Upload
                    | FilePickerPurpose::UploadFolder
                    | FilePickerPurpose::DownloadDir => self.enqueue_upload_files(&files),
                    FilePickerPurpose::DownloadTo => {}
                    FilePickerPurpose::PlayMedia => match files.first() {
                        Some(file) => self.open_player_local_file(file.clone()),
                        None => self.toast(ToastKind::Warn, "未选择要播放的文件"),
                    },
                    FilePickerPurpose::SubtitleFile => match files.first() {
                        Some(file) => {
                            self.page = Page::Player;
                            self.player.panel = crate::pages::player::PlayerPanel::Subtitles;
                            self.player.subtitle.import_path = file.to_string_lossy().to_string();
                            self.player.subtitle.status = format!("已选择字幕：{}", file.display());
                        }
                        None => self.toast(ToastKind::Warn, "未选择字幕文件"),
                    },
                }
            }
            None => self.file_picker = Some(picker),
        }
    }

    fn pick_dir_result(&mut self, path: PathBuf, purpose: FilePickerPurpose) {
        match purpose {
            // 上传文件夹：先本地遍历，再按文件展开成独立上传任务（空目录不建任务）
            FilePickerPurpose::UploadFolder => {
                self.file_picker = None;
                self.enqueue_upload_folder(path);
            }
            // 下载位置：记住本次位置并立即下载
            FilePickerPurpose::DownloadTo => {
                self.file_picker = None;
                let entries = self.pending_download.take().unwrap_or_default();
                self.cfg.download_dir = path.to_string_lossy().to_string();
                self.settings_draft.download_dir = self.cfg.download_dir.clone();
                self.toast(ToastKind::Info, format!("下载位置：{}", path.display()));
                self.enqueue_download_entries_to(&entries, &path);
                self.save_config();
            }
            // 其它目录选择：修改默认下载目录
            _ => {
                self.settings_draft.download_dir = path.to_string_lossy().to_string();
                self.toast(
                    ToastKind::Info,
                    format!("已选择下载目录：{}", path.display()),
                );
            }
        }
    }

    fn open_picker_with_purpose(
        &mut self,
        dir_mode: bool,
        purpose: FilePickerPurpose,
        start: PathBuf,
    ) {
        let mut picker = FilePicker {
            path: start.clone(),
            entries: Vec::new(),
            selected: BTreeSet::new(),
            manual: start.to_string_lossy().to_string(),
            error: String::new(),
            dir_mode,
            purpose,
        };
        load_local_dir(&mut picker, &start);
        self.file_picker = Some(picker);
    }

    pub fn open_file_picker(&mut self, dir_mode: bool) {
        let start = if dir_mode {
            self.download_dir()
        } else {
            dirs::home_dir().unwrap_or_else(|| self.paths.root.clone())
        };
        let purpose = if dir_mode {
            FilePickerPurpose::DownloadDir
        } else {
            FilePickerPurpose::Upload
        };
        self.open_picker_with_purpose(dir_mode, purpose, start);
    }

    /// 打开「上传文件夹」选择器（递归上传整个本地目录）。
    pub fn open_upload_folder_picker(&mut self) {
        let start = dirs::home_dir().unwrap_or_else(|| self.paths.root.clone());
        self.open_picker_with_purpose(true, FilePickerPurpose::UploadFolder, start);
    }

    // ───────────── 工具页异步封装 ─────────────

    pub fn recycle_load(&mut self, drive_id: &str) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.recycle.loading = true;
        self.tools.recycle.error.clear();
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::RecycleListed {
                drive: id,
                result: drive.recycle_list().await,
            }
        });
    }

    pub fn recycle_restore(&mut self, drive_id: &str, ids: Vec<String>) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.recycle.loading = true;
        self.spawn(async move {
            Event::RecycleOp {
                message: format!("恢复 {} 项", ids.len()),
                result: drive.recycle_restore(&ids).await.map(|r| r.summary()),
            }
        });
    }

    pub fn recycle_delete(&mut self, drive_id: &str, ids: Vec<String>) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.recycle.loading = true;
        self.spawn(async move {
            Event::RecycleOp {
                message: format!("彻底删除 {} 项", ids.len()),
                result: drive.recycle_delete(&ids).await.map(|r| r.summary()),
            }
        });
    }

    pub fn recycle_clear(&mut self, drive_id: &str) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.recycle.loading = true;
        self.spawn(async move {
            Event::RecycleOp {
                message: "清空回收站".into(),
                result: drive.recycle_clear().await.map(|r| r.summary()),
            }
        });
    }

    pub fn cloud_tasks_load(&mut self, drive_id: &str) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.cloud_tasks.loading = true;
        self.tools.cloud_tasks.error.clear();
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::CloudTasksListed {
                drive: id,
                result: drive.cloud_tasks().await,
            }
        });
    }

    pub fn cloud_add(&mut self, drive_id: &str, url: String, dest: String) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.cloud_busy = true;
        self.spawn(async move {
            Event::CloudAdded {
                result: drive.cloud_add(&url, &dest).await,
            }
        });
    }

    pub fn records_load(&mut self, drive_id: &str) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.records.loading = true;
        self.tools.records.error.clear();
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::RecordsListed {
                drive: id,
                result: drive.upload_records(100).await,
            }
        });
    }

    pub fn shares_load(&mut self, drive_id: &str) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.shares.loading = true;
        self.tools.shares.error.clear();
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::SharesListed {
                drive: id,
                result: drive.list_shares().await,
            }
        });
    }

    pub fn share_info(&mut self, drive_id: &str, url: String, pwd: String) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.share_busy = true;
        self.spawn(async move {
            Event::ShareInfoGot {
                result: drive.share_info(&url, &pwd).await,
            }
        });
    }

    pub fn share_save(&mut self, drive_id: &str, url: String, pwd: String, dest: String) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.share_busy = true;
        self.spawn(async move {
            Event::ShareSaved {
                result: drive
                    .save_shared(&url, &pwd, &dest)
                    .await
                    .map(|r| format!("转存完成：{}", r.summary())),
            }
        });
    }

    pub fn categories_load(&mut self, drive_id: &str, category: String) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.tools.categories.loading = true;
        self.tools.categories.error.clear();
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::CategoriesListed {
                drive: id,
                result: drive.category_list(&category).await,
            }
        });
    }

    /// 请求条目缩略图（异步；已缓存/加载中/不支持则忽略）。
    pub fn request_thumbnail(&mut self, entry: &RemoteEntry) {
        if !crate::thumbs::ThumbCache::is_candidate(entry) {
            return;
        }
        let drive_id = self.active_drive_id();
        if drive_id.is_empty() {
            return;
        }
        let key = crate::thumbs::ThumbCache::key(&drive_id, entry);
        if !self.thumbs.need(&key) {
            return;
        }
        let Some(slot) = self.slot_by_id(&drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        self.thumbs.mark_loading(&key);
        let entry = entry.clone();
        self.spawn(async move {
            Event::ThumbLoaded {
                key,
                result: drive.fetch_thumbnail(&entry).await,
            }
        });
    }

    // ───────────── 动态重建网盘实例 ─────────────

    /// 按最新配置重建网盘实例（启用/停用/新增/删除后调用）。
    pub fn rebuild_drives(&mut self) {
        let active_id = self.active_drive_id();
        self.drives.clear();
        for dcfg in self.cfg.drives.clone() {
            if dcfg.enabled {
                self.drives.push(Self::build_slot(&self.paths, &dcfg));
            }
        }
        // 尽量保持原选中网盘
        self.active = self
            .slot_idx(&active_id)
            .unwrap_or(0)
            .min(self.drives.len().saturating_sub(1));
        self.browse.clear();
        self.refresh_all_accounts();
        if let Some(slot) = self.drives.get(self.active) {
            let id = slot.id().to_string();
            self.load_dir_for(&id, "/");
        }
        // 重建槽位会换掉所有网盘实例（新会话对象）；已有传输任务必须重新绑定，
        // 否则用户重新登录后旧任务仍用旧实例的过期会话，重试继续失败。
        self.rebind_transfer_drives();
    }

    /// 把传输台账里的任务按实例 id 绑定到当前槽位的网盘实例。
    fn rebind_transfer_drives(&mut self) {
        let list: Vec<(String, Arc<dyn Drive>)> = self
            .drives
            .iter()
            .filter_map(|s| s.drive.as_ref().map(|d| (s.id().to_string(), d.clone())))
            .collect();
        self.transfer.rebind_drives(&list);
    }

    // ───────────── 登录异步封装（对话框调用） ─────────────

    pub fn begin_qr_async(&mut self, drive_id: &str) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::QrStarted {
                drive: id,
                result: drive.begin_qr().await,
            }
        });
    }

    pub fn poll_qr_async(&mut self, drive_id: &str) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::QrPolled {
                drive: id,
                result: drive.poll_qr().await,
            }
        });
    }

    pub fn login_cookie_async(&mut self, drive_id: &str, text: String) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::LoggedIn {
                drive: id,
                result: drive.login_cookie(&text).await,
            }
        });
    }

    pub fn login_sms_send_async(&mut self, drive_id: &str, phone: String) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::OpDone {
                message: "发送验证码".into(),
                refresh: false,
                result: drive.send_sms(&phone).await,
            }
        });
        let _ = id;
    }

    pub fn login_sms_verify_async(&mut self, drive_id: &str, phone: String, code: String) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::LoggedIn {
                drive: id,
                result: drive.verify_sms(&phone, &code).await,
            }
        });
    }

    pub fn login_token_async(&mut self, drive_id: &str, token: String) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::LoggedIn {
                drive: id,
                result: drive.login_token(&token, "").await,
            }
        });
    }

    /// 扫码轮询确认成功后的收尾：取账号信息 → Event::LoggedIn（关闭对话框）。
    pub fn finalize_login_async(&mut self, drive_id: &str) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        let id = drive_id.to_string();
        self.spawn(async move {
            Event::LoggedIn {
                drive: id,
                result: drive.account().await,
            }
        });
    }

    // ───────────── 目录选择 / 移动复制 ─────────────

    pub fn load_picker_dir(&mut self, drive_id: &str, path: &str) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        let p = norm_path(path);
        self.spawn(async move {
            let result = drive.list(&p).await;
            Event::PickerListed { path: p, result }
        });
    }

    pub fn do_move_copy(
        &mut self,
        drive_id: &str,
        paths: &[String],
        dest_dir: &str,
        is_move: bool,
    ) {
        let Some(slot) = self.slot_by_id(drive_id) else {
            return;
        };
        let Some(drive) = slot.drive.clone() else {
            return;
        };
        let paths2 = paths.to_vec();
        let dest = dest_dir.to_string();
        let verb = if is_move { "移动" } else { "复制" };
        let n = paths.len();
        self.spawn(async move {
            let result = if is_move {
                drive.move_entries(&paths2, &dest).await
            } else {
                drive.copy_entries(&paths2, &dest).await
            };
            Event::OpDone {
                message: format!("{verb} {n} 项到 {dest}"),
                refresh: true,
                result: result.map(|r| r.summary()),
            }
        });
    }
}

enum FilePickerAction {
    Close,
    Navigate(PathBuf),
    PickDir(PathBuf),
    PickFiles(Vec<PathBuf>),
}

/// 读取本地目录（同步，用于文件选择器；单目录条目数有限）。
fn load_local_dir(picker: &mut FilePicker, path: &std::path::Path) {
    let path = path.to_path_buf();
    let mut entries = Vec::new();
    match std::fs::read_dir(&path) {
        Ok(rd) => {
            for item in rd.flatten() {
                let name = item.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let Ok(meta) = item.metadata() else { continue };
                entries.push(LocalEntry {
                    path: item.path(),
                    name,
                    is_dir: meta.is_dir(),
                    size: if meta.is_dir() { 0 } else { meta.len() },
                });
            }
            entries.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            picker.entries = entries;
            picker.path = path;
            picker.manual = picker.path.to_string_lossy().to_string();
            picker.error.clear();
        }
        Err(e) => picker.error = format!("无法打开目录：{e}"),
    }
}

/// 稳定 ID（egui 0.37 把 `Id::new` 标为 deprecated，这里集中处理）。
#[allow(deprecated)]
pub fn modal_id(salt: &str) -> egui::Id {
    egui::Id::new(salt)
}

#[cfg(test)]
mod plan_ui_tests {
    use super::*;

    #[test]
    fn target_write_preflight_reasons() {
        assert_eq!(target_write_block_reason(&AccountStatus::Unknown), None);
        assert_eq!(target_write_block_reason(&AccountStatus::Checking), None);
        assert_eq!(target_write_block_reason(&AccountStatus::LoggedIn), None);
        let read_only = target_write_block_reason(&AccountStatus::ReadOnly("errno:-6".into()))
            .expect("只读必须有原因");
        assert!(read_only.contains("只读"));
        let logged_out =
            target_write_block_reason(&AccountStatus::LoggedOut).expect("未登录必须有原因");
        assert!(logged_out.contains("未登录"));
        let failed = target_write_block_reason(&AccountStatus::Failed("网络错误".into()))
            .expect("失败必须有原因");
        assert!(failed.contains("不可用"));
    }

    #[test]
    fn plan_file_counts_splits_skip() {
        let plan = DirPlan {
            kind: wp_transfer::plan::PlanKind::Download,
            root_name: "x".into(),
            files: vec![
                wp_transfer::plan::FileSpec {
                    source: "/a".into(),
                    local: Some(PathBuf::from("/tmp/a")),
                    dst_dir: String::new(),
                    size: 1,
                    skip: false,
                    skip_reason: String::new(),
                },
                wp_transfer::plan::FileSpec {
                    source: "/b".into(),
                    local: Some(PathBuf::from("/tmp/b")),
                    dst_dir: String::new(),
                    size: 2,
                    skip: true,
                    skip_reason: "本地已存在同大小文件".into(),
                },
            ],
            dirs_to_ensure: vec![],
            total_bytes: 3,
            skipped_bytes: 2,
        };
        assert_eq!(plan_file_counts(&plan), (1, 1));
        assert_eq!(plan.files.len(), 2);
    }
}
