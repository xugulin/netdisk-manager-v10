//! 播放器页（M1 / T5 · M2 / T8·T10 · M5 / T24·T26 · M4 / T21）：页面布局 + 引擎接入层。
//!
//! 结构：
//! - 本文件：`PlayerUi`（App 持有的播放器状态 + 引擎句柄）、页面布局、控制条、状态行、
//!   快捷键动作、`App` 侧接线（`open_player` / `open_player_remote_entry` / 事件处理）；
//! - [`overlay`]：视频区 16:9 黑边 + Mock 演示帧 + OSD + 字幕/弹幕覆盖层绘制；
//! - [`subtitle_panel`]：字幕轨/主副字幕/延迟/样式/外挂导入；
//! - [`danmaku_panel`]：开关/透明度/速度/密度/区域/屏蔽词/时间轴密度；
//! - [`ai_panel`]：Provider 列表/优先级/翻译占位/隐私提示。
//!
//! 引擎接入（当前 M1 阶段）：
//! - 真实媒体默认走 libmpv（`MpvEngine` + Mode A 渲染桥）；[`wp_media::MockEngine`] 只用于
//!   演示媒体（「播放演示视频」按钮/`--page player` 截图回归）或 `WP_PLAYER_ENGINE=mock` 强制模式；
//! - **真实引擎不可用时不再悄悄回退 Mock**：打开真实网盘/本地视频会明确报「真实播放引擎不可用」
//!   （否则用户点开视频只看到固定的演示画面，就是「只播放演示视频」的严重问题）；
//! - 真实帧渲染（media-core 已冻结接口）：`MpvRenderContext::new(source, proc_address, egui_ctx)`
//!   后每帧 `rc.paint_video(ui, size)` 贴到视频区；App 退出时 `rc.destroy(gl)` + `engine.shutdown()`。
//!   该分支等 media-core E2 通过后由 Lead 决定切换默认（本页已预留 `backend` 与绘制分支）。

pub mod ai_panel;
mod ai_cache;
mod danmaku_panel;
mod flash_panel;
mod overlay;
mod subtitle_panel;

pub use ai_panel::AiUi;
pub use danmaku_panel::DanmakuUi;
pub use flash_panel::FlashUi;
pub use subtitle_panel::SubtitleUi;

use crate::app::{App, Event, FilePickerPurpose, Page, ToastKind};
use crate::theme::{self, Theme};
use crate::widgets;
use egui::{Align, Color32, Layout, RichText, Sense, Ui, Vec2};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wp_core::model::{DriveKind, RemoteEntry};
use wp_media::{
    EventHandler, MediaEngine, MediaSource, NetworkSource, PlaybackSnapshot, PlayerCommand,
    PlayerEvent, PlayerState, TrackInfo, TrackKind,
};
use wp_media_mpv::render::{GetProcAddress, MpvRenderContext};
use wp_media_mpv::{MpvConfig, MpvEngine};

/// 播放引擎类型（UI 徽标/绘制分支用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineBackend {
    /// 演示引擎（无真实解码；测试图 + 模拟时钟）。
    #[default]
    Mock,
    /// libmpv 真实引擎。
    Mpv,
}

/// 侧栏面板标签。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayerPanel {
    #[default]
    Subtitles,
    Danmaku,
    Ai,
    /// 秒传加速：百度→光鸭 0 字节秒传预检 / 改播光鸭副本。
    Flash,
}

impl PlayerPanel {
    pub fn label(self) -> &'static str {
        match self {
            PlayerPanel::Subtitles => "字幕",
            PlayerPanel::Danmaku => "弹幕",
            PlayerPanel::Ai => "AI",
            PlayerPanel::Flash => "秒传",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            PlayerPanel::Subtitles => "💬",
            PlayerPanel::Danmaku => "🗨",
            PlayerPanel::Ai => "🤖",
            PlayerPanel::Flash => "⚡",
        }
    }
}

/// 网盘播放链路信息（代理流 / HLS 直连；本地文件为 None）。
#[derive(Debug, Clone, Default)]
pub struct PlayerNetwork {
    /// 链路模式：`代理流` / `HLS 直连`。
    pub mode: String,
    /// 文件大小（字节，0=未知）。
    pub size: u64,
}

impl PlayerNetwork {
    /// 是否 HLS 直连链路（带宽不足启发式只对它启用；代理流有 StreamStats）。
    pub fn is_hls(&self) -> bool {
        self.mode.contains("HLS")
    }

    pub fn label(&self) -> String {
        if self.size > 0 {
            format!("{} · {}", self.mode, human_size(self.size))
        } else {
            self.mode.clone()
        }
    }
}

/// HLS 带宽不足启发式判定（纯函数，可单测）。
///
/// 规则：HLS 直连 + 连续部分缓冲（`Buffering(0<pct<100)`）≥8s + 距最近 seek ≥3s（去抖）。
/// 依据 `docs/PLAYER_PERF.md §8.1`：稳定播放约需 ≥1.5× 内容码率。
pub fn hls_bandwidth_hint_due(
    is_hls: bool,
    buffering_since: Option<Instant>,
    last_seek_at: Option<Instant>,
    now: Instant,
) -> bool {
    const HOLD: Duration = Duration::from_secs(8);
    const SEEK_DEBOUNCE: Duration = Duration::from_secs(3);
    is_hls
        && buffering_since.is_some_and(|t| now.saturating_duration_since(t) >= HOLD)
        && last_seek_at.map_or(true, |t| now.saturating_duration_since(t) >= SEEK_DEBOUNCE)
}

/// HLS 跳转/缓冲超时启发式判定（纯函数，可单测）。
///
/// 规则：HLS 直连 + 距最近一次播放进展（位置推进/Playing/FirstFrame/打开或 seek 起点）
/// ≥10s，且当前仍处于 Opening/Seeking/Buffering。劣化网络下 `cache-buffering-state`
/// 可能不落在 `0<pct<100`（8s 缓冲规则覆盖不到），本规则兜底提示「网络较慢」。
pub fn hls_timeout_hint_due(
    is_hls: bool,
    last_progress_at: Option<Instant>,
    state: PlayerState,
    now: Instant,
) -> bool {
    const STALL: Duration = Duration::from_secs(10);
    is_hls
        && last_progress_at.is_some_and(|t| now.saturating_duration_since(t) >= STALL)
        && matches!(
            state,
            PlayerState::Opening | PlayerState::Seeking | PlayerState::Buffering
        )
}

// ─────────────────────── 弱网「整片缓存后本地播放」（task-29）判定 ───────────────────────

/// 自动「暂停在线播放 → 后台整片缓存」的码率阈值：实测带宽 < 视频码率 × 55%。
///
/// 背景（百度非会员实测）：10 分钟 809MB 视频码率约 10.8Mbps，非会员直链只有
/// 0.34–1.31Mbps（≈码率 3%–12%），在线边下边播物理上不可能流畅；此时不如暂停在线播放、
/// 让 wp-stream 后台把整片缓存到本地，完成后切本地播放。
pub const CACHE_WAIT_RATIO: f64 = 0.55;

/// 是否满足「码率差过大 → 暂停在线、后台整片缓存」条件（纯函数，可单测）。
///
/// 必须同时满足：
/// * `proxy_bandwidth_hint`：已经出现「代理流带宽不足」提示（连续缓冲 ≥8s 或打开/跳转超时 ≥10s），
///   避免刚起播/seek 后的瞬时抖动误触发；
/// * `has_downloaded`：本会话确实从上游下载到过字节（全 0 时只是「打不开/卡住」，不该据此开始长等待）；
/// * `content_bps > 0`：已知视频码率；
/// * `measured_bps < content_bps * 0.55`：实测带宽不到码率 55%（严重不足，连预读都追不上）。
pub fn cache_wait_due(
    content_bps: f64,
    measured_bps: f64,
    has_downloaded: bool,
    proxy_bandwidth_hint: bool,
) -> bool {
    proxy_bandwidth_hint
        && has_downloaded
        && content_bps.is_finite()
        && content_bps > 0.0
        && measured_bps.is_finite()
        && measured_bps < content_bps * CACHE_WAIT_RATIO
}

/// 综合实测带宽（bit/s）：最近窗口速率与会话累计平均取**较小值**。
///
/// * 不会被开头的突发/券加速窗口长期抬高（券到期后掉到 0.34Mbps 仍能识别）；
/// * 也不会因块粒度计数的一次尖峰而高估当前网速（`downloaded` 只在整块 4MiB 落盘后才增加，
///   短窗口会出现「长时间 0 → 块完成瞬间 4–16Mbps」的假速率，所以窗口取足够长并把累计均值当上限）。
/// * 最近窗口样本不足时退回会话累计平均（旧行为）。
pub fn effective_rate_bps(avg_bps: f64, recent_bps: Option<f64>) -> f64 {
    match recent_bps {
        Some(recent) => recent.min(avg_bps.max(0.0)),
        None => avg_bps,
    }
}

/// 按「已就绪块数 × chunk 字节」估算已缓存字节数（只用于进度显示，上限为文件总字节）。
pub fn cache_wait_buffered_bytes(total: u64, chunk_bytes: u64, ready_chunks: usize) -> u64 {
    if total == 0 || chunk_bytes == 0 {
        return 0;
    }
    (ready_chunks as u128)
        .saturating_mul(chunk_bytes as u128)
        .min(total as u128) as u64
}

/// 缓存进度百分比（0~100；总字节未知返回 0）。
pub fn cache_wait_percent(buffered: u64, total: u64) -> f64 {
    if total == 0 {
        return 0.0;
    }
    (buffered as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
}

/// 由「最近窗口采样」估算上游实测下载速率（bit/s）。
///
/// `samples` 为按时间升序的 `(采样时刻, 累计下载字节)`。只采用 `now` 之前 `window` 内的样本；
/// 样本时间跨度不足 `min_span` 时返回 `None`（调用方回退到会话累计平均，避免开头的瞬时值误判）。
/// 注意：跨度足够但下载字节没有增长时返回 `Some(0.0)` —— 那是「已经卡死」，本身是弱网证据。
pub fn recent_download_bps(
    samples: &VecDeque<(Instant, u64)>,
    now: Instant,
    window: Duration,
    min_span: Duration,
) -> Option<f64> {
    let first = samples
        .iter()
        .find(|(t, _)| now.saturating_duration_since(*t) <= window)?;
    let last = samples.back()?;
    let (t0, b0) = *first;
    let (t1, b1) = *last;
    let span = t1.saturating_duration_since(t0).as_secs_f64();
    if span < min_span.as_secs_f64() || span <= 0.0 {
        return None;
    }
    let delta = b1.saturating_sub(b0);
    Some(delta as f64 * 8.0 / span)
}

/// 估算等待时长文案（纯函数）：秒 → 「X 小时 Y 分」/「Y 分 Z 秒」/「Z 秒」。
pub fn format_wait_duration(secs: f64) -> String {
    let s = if secs.is_finite() { secs.max(0.0).round() as u64 } else { 0 };
    if s >= 3600 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if m > 0 {
            format!("{h} 小时 {m} 分")
        } else {
            format!("{h} 小时")
        }
    } else if s >= 60 {
        format!("{} 分 {} 秒", s / 60, s % 60)
    } else {
        format!("{s} 秒")
    }
}

/// 当前网盘播放目标（链接过期时重新取链 + 续播用）。
#[derive(Debug, Clone)]
pub struct RemotePlayTarget {
    pub drive: String,
    pub path: String,
    pub label: String,
    pub size: u64,
    pub resume_at: f64,
}

/// 人类可读文件大小。
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// `wp_stream::PlaybackSource` → `MediaSource`（纯函数，可单测）。
///
/// 返回 `(播放源, 链路展示信息, 代理 token)`；代理流播放结束需用 token `proxy.close(token)`。
pub fn media_source_from_playback(
    playback: wp_stream::PlaybackSource,
    drive: &str,
    path: &str,
) -> (MediaSource, PlayerNetwork, Option<String>) {
    let (url, headers, display, size, token, mode) = match playback {
        wp_stream::PlaybackSource::Proxied { handle } => (
            handle.url,
            handle.headers,
            handle.display,
            handle.total_bytes,
            Some(handle.token),
            "代理流",
        ),
        wp_stream::PlaybackSource::DirectHls {
            url,
            headers,
            display,
            size,
        } => (url, headers, display, size, None, "HLS 直连"),
    };
    let cache_key = format!("{drive}:{path}:{size}");
    let source = MediaSource::Network(NetworkSource {
        display,
        url,
        headers,
        cache_key,
        size,
    });
    (
        source,
        PlayerNetwork {
            mode: mode.to_string(),
            size,
        },
        token,
    )
}

/// 网盘/播放错误 → 用户可读文案（23018/31326/登录/超时等）。
pub fn readable_playback_error(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.contains("31326") {
        format!(
            "网盘拒绝播放该文件（百度 31326：账号无权限或 CDN 限制；可换文件或重新登录后再试）— {raw}"
        )
    } else if lower.contains("23018") {
        format!("夸克大文件直链受限（23018）：通常需等云端转码后走 HLS 播放 — {raw}")
    } else if lower.contains("401") || lower.contains("403") || lower.contains("unauthorized") {
        format!("播放链接被拒绝（登录失效/无权限），请到「网盘」页确认登录 — {raw}")
    } else if lower.contains("timeout") || lower.contains("超时") || lower.contains("timed out") {
        format!("网络超时，请重试 — {raw}")
    } else if raw.contains("未登录") || raw.contains("登录已过期") {
        format!("登录状态失效，请重新登录 — {raw}")
    } else {
        raw.to_string()
    }
}

/// 网盘流代理诊断（状态行展示；上游反复失败时给可读提示）。
#[derive(Debug, Clone, Default)]
pub struct ProxyDiag {
    /// 本会话从上游真实下载字节。
    pub downloaded: u64,
    /// 代理已可服务字节（**含跨会话磁盘缓存命中**，可能远大于 downloaded）。
    pub buffered: u64,
    pub errors: u32,
    pub restarts: u32,
    /// 弱网自适应已触发（预读窗口自动下调）。
    pub weak_network: bool,
    /// 本会话平均上游下载带宽（bit/s；用于「带宽不足」判定）。
    pub bitrate_bps: f64,
    /// 上游权限类 4xx 连续失败 → 会话熔断（admin 已停止预读，后续 GET 直接 502）。
    pub fatal: bool,
    /// 熔断可读原因（未熔断为空串）。
    pub fatal_reason: String,
    /// 连续失败的块数（熔断阈值由 stream 侧配置）。
    pub consecutive_failures: u64,
}

impl ProxyDiag {
    /// 是否处于「上游连续失败且零下载」的异常态（文件无权限/链接失效/已熔断）。
    pub fn is_stalled(&self) -> bool {
        self.fatal || (self.errors >= 5 && self.downloaded == 0)
    }
}

/// UI 动作：页面/快捷键统一收集后由 `App` 应用（避免 UI 闭包里与 `&mut App` 冲突）。
#[derive(Debug, Clone)]
pub enum PlayerAction {
    TogglePlay,
    Stop,
    SeekRelative(f64),
    SeekAbsolute(f64),
    Command(PlayerCommand),
    ToggleFullscreen,
    ExitFullscreen,
    /// 显示/隐藏顶部播放器信息栏（窗口模式；全屏下为固定显示开关）。
    ToggleHeader,
    /// 显示/隐藏底部工具栏（进度条/按钮/状态行；全屏下为固定显示开关）。
    ToggleControls,
    /// 显示/隐藏右侧面板（全屏下为固定显示开关；鼠标移到右侧边缘中部可临时呼出）。
    ToggleSidePanel,
    /// 显示/隐藏左侧应用导航栏（仅窗口模式；全屏自动隐藏）。
    ToggleLeftNav,
    /// 启用/关闭 AI 功能（关闭后不加载模型、不上传字幕、不启用任何 Provider）。
    SetAiEnabled(bool),
    /// AI 生成字幕（整片后台转写；offline=true 表示用户主动选择「不播放直接生成」）。
    AiGenerateSubtitles { offline: bool },
    /// 取消正在运行的 AI 字幕生成（abort 后台任务并终止 ffmpeg/whisper 子进程）。
    CancelAiSubtitles,
    /// 打开独立播放窗口（VLC 式窗口，共享当前播放器/渲染桥，不复制第二路播放）。
    OpenIndependent,
    /// 关闭独立播放窗口并收回主窗口播放页（媒体继续播放）。
    CloseIndependent,
    ToggleSubtitle,
    ToggleDanmaku,
    Screenshot,
    OpenLocalFile,
    OpenSelectedRemote,
    OpenDemo,
    CloseMedia,
    SetVolume(f64),
    ToggleMute,
    SetSpeed(f64),
    SwitchPanel(PlayerPanel),
    /// 视频播放秒传加速开关（百度→光鸭，实验）：写回 download.flash_precheck。
    SetFlashPrecheck(bool),
    /// 选择外挂字幕文件（复用内置 FilePicker）。
    PickSubtitleFile,
    /// 网盘播放终态（熔断/错误）重试：丢弃旧会话 → 重新取链（仅用户点击触发）。
    RetryRemote,
    Toast(ToastKind, String),
}

/// 音/视频扩展名（双击/右键/文件选择器判定）。
pub const MEDIA_EXTS: &[&str] = &[
    // 视频
    "mp4", "mkv", "mov", "avi", "webm", "flv", "ts", "m2ts", "mts", "wmv", "mpg", "mpeg", "m4v",
    "3gp", "ogv", "rmvb", "iso", // 音频
    "mp3", "flac", "aac", "m4a", "ogg", "wav", "opus", "wma", "ape", "alac",
];

/// 字幕扩展名（文件选择器「浏览字幕」用）。
pub const SUBTITLE_EXTS: &[&str] = &["srt", "ass", "ssa", "vtt", "sub", "lrc"];

/// 是否为可播放的媒体文件（按扩展名判断，大小写不敏感）。
pub fn is_media_file(name: &str) -> bool {
    file_ext(name).is_some_and(|ext| MEDIA_EXTS.contains(&ext.as_str()))
}

/// 是否为字幕文件。
pub fn is_subtitle_file(name: &str) -> bool {
    file_ext(name).is_some_and(|ext| SUBTITLE_EXTS.contains(&ext.as_str()))
}

fn file_ext(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// 速度预设。
pub const SPEED_PRESETS: [f64; 8] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0, 3.0, 4.0];

/// 播放器界面元素的显示/隐藏状态（仅本会话，随窗口/全屏分别记忆）。
#[derive(Debug, Clone, Copy)]
pub struct PlayerChrome {
    /// 窗口模式：顶部播放器信息栏。
    pub header: bool,
    /// 窗口模式：底部工具栏（含进度条、播放按钮与状态行）。
    pub controls: bool,
    /// 窗口模式：右侧字幕/弹幕/AI 面板。
    pub side_panel: bool,
    /// 窗口模式：左侧应用导航栏。
    pub left_nav: bool,
    /// 全屏：顶部信息栏是否固定显示（默认否；鼠标移到顶部边缘临时显示）。
    pub fs_header: bool,
    /// 全屏：底部工具栏是否固定显示（默认否；鼠标移到底部边缘临时显示）。
    pub fs_controls: bool,
    /// 全屏：右侧面板是否固定显示（默认否；鼠标移到右侧边缘中部临时显示）。
    pub fs_panel: bool,
    /// 全屏悬停临时态（内部每帧更新）。
    pub hover_header: bool,
    pub hover_controls: bool,
    /// 最近一次鼠标/键盘活动时间（全屏自动隐藏用；None=刚进入全屏尚未初始化）。
    pub last_activity: Option<Instant>,
}

impl Default for PlayerChrome {
    fn default() -> Self {
        Self {
            header: true,
            controls: true,
            side_panel: true,
            left_nav: true,
            fs_header: false,
            // 全屏默认显示底部控制条（鼠标活动时出现，闲置 2.5s 后自动隐藏）
            fs_controls: true,
            fs_panel: false,
            hover_header: false,
            hover_controls: false,
            last_activity: None,
        }
    }
}

impl PlayerChrome {
    /// 全屏无操作多久自动隐藏全部控件（对齐参考项目 V2 的 2500ms）。
    pub const AUTO_HIDE_AFTER: Duration = Duration::from_millis(2500);

    pub fn clear_hover(&mut self) {
        self.hover_header = false;
        self.hover_controls = false;
    }

    pub fn touch_activity(&mut self) {
        self.last_activity = Some(Instant::now());
    }

    /// 全屏闲置超过阈值 → 自动隐藏各种面板/工具栏并隐藏鼠标指针。
    pub fn auto_hidden(&self) -> bool {
        self.last_activity
            .is_some_and(|t| t.elapsed() >= Self::AUTO_HIDE_AFTER)
    }
}

/// 独立播放窗口状态（单独 viewport；共享同一个 `PlayerUi` 的引擎与渲染桥）。
#[derive(Debug, Clone)]
pub struct PlayerWindowState {
    pub viewport: egui::ViewportId,
    pub fullscreen: bool,
    pub chrome: PlayerChrome,
    pub initial_size: [f32; 2],
}

impl PlayerWindowState {
    pub fn new(monitor_size: Option<egui::Vec2>) -> Self {
        let mut chrome = PlayerChrome::default();
        // VLC 风格独立窗口默认干净：菜单栏/工具栏+底部控制条，右侧面板默认收起
        chrome.side_panel = false;
        let size = monitor_size
            .map(|m| {
                [
                    (m.x * 0.78).clamp(960.0, 1600.0),
                    (m.y * 0.78).clamp(600.0, 1000.0),
                ]
            })
            .unwrap_or([1120.0, 720.0]);
        Self {
            viewport: egui::ViewportId::from_hash_of("wp_independent_player"),
            fullscreen: false,
            chrome,
            initial_size: size,
        }
    }
}

/// 播放器页状态：引擎句柄 + 快照 + 各面板状态。
///
/// 引擎事件通过 `event_tx` 回传到 App 主事件循环（`Event::Player`），本结构**不**在 UI 线程
/// 之外被访问；`tick` 每帧拉取一次 `snapshot()`（trait 约定低开销）。
pub struct PlayerUi {
    /// Mock 引擎实例（演示媒体 / 无 libmpv 回退时使用）
    pub engine: Option<Box<dyn MediaEngine>>,
    /// 真实 libmpv 引擎（启动时创建一次并复用；None=不可用或强制 Mock）
    pub real_engine: Option<Box<dyn MediaEngine>>,
    /// Mode A 渲染桥（与 real_engine 绑定；视频区用 `paint_rect` 画真实帧）
    pub render: Option<MpvRenderContext>,
    /// 真实引擎不可用原因（状态行/空态提示）
    pub real_engine_error: Option<String>,
    /// 是否允许「真实引擎不可用时回退 MockEngine」。仅 `WP_PLAYER_ENGINE=mock`
    /// （截图/无头验收）为 true；正常模式下为 false —— 绝不能用演示画面冒充用户的视频。
    pub mock_fallback_allowed: bool,
    /// 是否已打开媒体（真实引擎常驻，因此不能用 `engine.is_some()` 判断）
    pub media_open: bool,
    pub backend: EngineBackend,
    event_tx: Arc<Mutex<Sender<Event>>>,
    pub ctx: Option<egui::Context>,
    pub source: Option<MediaSource>,
    pub source_label: String,
    pub snapshot: PlaybackSnapshot,
    /// 播放位置（秒；Mock 由 UI 时钟推进，真实引擎由 PositionChanged 事件更新）。
    pub position: f64,
    /// 媒体时长（秒；未知为 0）。
    pub duration: f64,
    pub volume: f64,
    pub muted: bool,
    pub speed: f64,
    /// 已缓冲百分比（0~100）。
    pub buffering_pct: u8,
    pub playing: bool,
    /// 是否已收到首帧。
    pub first_frame: bool,
    /// 伪全屏（隐藏顶栏/侧栏/页内 chrome）+ 同步 ViewportCommand::Fullscreen。
    pub fullscreen: bool,
    /// 顶栏/底栏/侧栏/左侧导航/AI 等界面显隐状态。
    pub chrome: PlayerChrome,
    /// 当前侧栏面板。
    pub panel: PlayerPanel,
    /// 引擎回退/诊断提示（状态行展示）。
    pub engine_note: Option<String>,
    /// 最近错误。
    pub error: Option<String>,
    /// 网盘播放链路信息（代理流/HLS 直连；本地文件为 None）
    pub network: Option<PlayerNetwork>,
    /// 网盘代理流诊断（上游错误/换链计数；HLS 直连为 None）
    pub proxy_diag: Option<ProxyDiag>,
    /// 最近一次「上游熔断」可读提示（粘性：换链重解析新会话后仍展示，直到切换媒体）
    pub fatal_hint: Option<(String, u64)>,
    /// HLS 带宽不足提示（启发式：连续 `Buffering(0<pct<100)` >8s；仅 HLS 直连）
    pub hls_bandwidth_hint: bool,
    /// 代理流带宽不足提示（实测下载速率明显低于文件码率，持续缓冲/打开超时）
    pub proxy_bandwidth_hint: bool,
    /// 弱网码率差过大时：已暂停在线播放、后台缓存整文件，缓存完成后自动切本地播放（task-29）
    pub cache_wait: bool,
    pub cache_wait_buffered: u64,
    pub cache_wait_total: u64,
    /// 弱网判定：最近窗口的「(采样时刻, 累计下载字节)」采样（只保留最近 120s，覆盖多个 4MiB 块）。
    ///
    /// 会话累计平均带宽会被开头的突发/券加速窗口长期抬高（例如券到期后掉到 0.34Mbps，
    /// 累计平均仍可能 ≥ 码率 55% → 永不触发缓存等待）；这里按最近窗口速率判定更贴近当下链路，
    /// 但 `downloaded` 只在整块完成后增加，窗口需足够长并与累计平均取较小值（见 `effective_rate_bps`）。
    cache_rate_samples: VecDeque<(Instant, u64)>,
    /// 最近窗口实测上游下载速率（bit/s）；样本跨度不足时为 None（回退到会话累计平均）。
    cache_recent_bps: Option<f64>,
    /// 最近一次弱网判定采用的实测带宽（bit/s；最近窗口速率与会话累计平均取较小值）。
    /// `proxy_bandwidth_text` 展示与 ETA 估算都用它，保证「提示的实测值」与判定一致。
    pub proxy_measured_bps: f64,
    /// 进入整片缓存等待的时刻与当时已缓存字节：用于按「等待期增量/时长」估算 ETA。
    /// （wp-stream 的 downloaded/buffered 只在整块 4MiB 落盘后增加，短窗口速率会剧烈尖峰。）
    cache_wait_started_at: Option<Instant>,
    cache_wait_start_bytes: u64,
    /// 连续「部分缓冲」事件起点（`PlayerEvent::Buffering` 的 0<pct<100 期间）
    buffering_event_since: Option<Instant>,
    /// 最近一次 seek 时间（去抖：seek 后 3s 内不判带宽不足）
    pub last_seek_at: Option<Instant>,
    /// 最近一次播放进展（位置推进 / Playing / FirstFrame / 打开或 seek 起点）
    last_progress_at: Option<Instant>,
    /// HLS 跳转/缓冲超时提示（≥10s 无进展且仍 Opening/Seeking/Buffering；与 8s 缓冲提示互斥）
    pub hls_timeout_hint: bool,
    last_tick: Instant,
    pub subtitle: SubtitleUi,
    pub danmaku: DanmakuUi,
    pub ai: AiUi,
    /// 秒传加速面板状态（开关镜像 + 最近预检结果 + 可用账号提示）。
    pub flash: FlashUi,
    /// 演示弹幕源数据（真实弹幕加载后替换为 DanmakuDoc；当前供 wp-danmaku 布局引擎使用）
    pub demo_comments: Vec<wp_danmaku::Comment>,
    /// wp-danmaku 布局结果（T23 车道/密度/坐标引擎）：按配置变化重建，覆盖层二分查询活跃弹幕
    pub danmaku_timeline: wp_danmaku::PlacedTimeline,
    /// 上次布局指纹（分辨率 + 弹幕配置），变化时重建时间轴
    danmaku_layout_key: (u32, u32, usize, u32, u32, u32, u32),
}

impl PlayerUi {
    pub fn new(event_tx: Sender<Event>) -> Self {
        let forced_mock = std::env::var("WP_PLAYER_ENGINE")
            .map(|v| v.eq_ignore_ascii_case("mock"))
            .unwrap_or(false);
        let initial_panel = match std::env::var("WP_PLAYER_PANEL")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "danmaku" => PlayerPanel::Danmaku,
            "ai" => PlayerPanel::Ai,
            "flash" => PlayerPanel::Flash,
            _ => PlayerPanel::Subtitles,
        };
        Self {
            engine: None,
            real_engine: None,
            render: None,
            real_engine_error: None,
            mock_fallback_allowed: forced_mock,
            media_open: false,
            backend: EngineBackend::Mock,
            event_tx: Arc::new(Mutex::new(event_tx)),
            ctx: None,
            source: None,
            source_label: String::new(),
            snapshot: PlaybackSnapshot::default(),
            position: 0.0,
            duration: 0.0,
            volume: 100.0,
            muted: false,
            speed: 1.0,
            buffering_pct: 0,
            playing: false,
            first_frame: false,
            fullscreen: false,
            chrome: PlayerChrome::default(),
            panel: initial_panel,
            engine_note: None,
            error: None,
            network: None,
            proxy_diag: None,
            fatal_hint: None,
            hls_bandwidth_hint: false,
            proxy_bandwidth_hint: false,
            cache_wait: false,
            cache_wait_buffered: 0,
            cache_wait_total: 0,
            cache_rate_samples: VecDeque::new(),
            cache_recent_bps: None,
            proxy_measured_bps: 0.0,
            cache_wait_started_at: None,
            cache_wait_start_bytes: 0,
            buffering_event_since: None,
            last_seek_at: None,
            last_progress_at: None,
            hls_timeout_hint: false,
            last_tick: Instant::now(),
            subtitle: SubtitleUi::default(),
            danmaku: DanmakuUi::default(),
            ai: AiUi::default(),
            flash: FlashUi::default(),
            demo_comments: overlay::demo_comments(),
            danmaku_timeline: wp_danmaku::PlacedTimeline::default(),
            danmaku_layout_key: (0, 0, 0, 0, 0, 0, 0),
        }
    }

    pub fn has_media(&self) -> bool {
        self.media_open
    }

    /// 当前媒体是否由真实 libmpv 引擎播放（决定视频区渲染路径）。
    pub fn is_real_playback(&self) -> bool {
        self.media_open && self.backend == EngineBackend::Mpv && self.render.is_some()
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// 源显示名（空态提示用）。
    pub fn media_name(&self) -> &str {
        &self.source_label
    }

    // ─────────────────────── 引擎生命周期 ───────────────────────

/// 启动时尝试创建真实 libmpv 引擎 + Mode A 渲染桥（失败只记录原因，不再自动回退演示引擎）。
    ///
    /// 由 `App::new` 在 eframe `CreationContext` 里调用一次；之后所有真实媒体复用该引擎，
    /// 渲染桥绑定同一 mpv core（不能重复创建/重启引擎，否则 render context 失效）。
    pub fn init_real_engine(
        &mut self,
        get_proc_address: Option<GetProcAddress>,
        egui_ctx: egui::Context,
    ) {
        self.ctx = Some(egui_ctx.clone());
        // 显式强制 Mock（无 libmpv 环境/CI 截图）
        if std::env::var("WP_PLAYER_ENGINE")
            .map(|v| v.eq_ignore_ascii_case("mock"))
            .unwrap_or(false)
        {
            self.real_engine_error = Some("WP_PLAYER_ENGINE=mock：强制使用演示引擎".into());
            return;
        }
        let Some(get_proc_address) = get_proc_address else {
            self.real_engine_error =
                Some("当前渲染后端未提供 GL get_proc_address（需要 eframe glow 后端）".into());
            return;
        };
        // 运行期调参（无头验收/排障用）：ao=null 避开无声卡环境；hwdec 可显式覆盖
        let mut mpv_cfg = MpvConfig::default();
        // UI 自带控制条/时间码：关闭 mpv 自己的 OSD（否则播放页会叠一层 mpv 时间/文件名）
        mpv_cfg.extra_options.push("osd-level=0".into());
        // 网络源（HLS 直连 / 代理流）缓存调优：统一注入（本地文件不受影响）。
        // resolve 阶段已知 is_hls，但 mpv 选项在引擎初始化时一次性设置最简单；两类源均受益。
        for opt in [
            "cache=yes",
            "demuxer-max-bytes=128MiB",
            "demuxer-readahead-secs=30",
        ] {
            mpv_cfg.extra_options.push(opt.into());
        }
        if std::env::var("WP_PLAYER_AO_NULL").is_ok() {
            mpv_cfg.extra_options.push("ao=null".into());
        }
        if let Ok(hwdec) = std::env::var("WP_PLAYER_HWDEC") {
            if !hwdec.trim().is_empty() {
                mpv_cfg.hwdec = hwdec;
            }
        }
        let mut engine = match MpvEngine::new(mpv_cfg) {
            Ok(engine) => engine,
            Err(err) => {
                self.real_engine_error = Some(format!("libmpv 不可用：{err}"));
                return;
            }
        };
        let source = match engine.render_source() {
            Ok(source) => source,
            Err(err) => {
                self.real_engine_error = Some(format!("libmpv 渲染源不可用：{err}"));
                engine.shutdown();
                return;
            }
        };
        let render = match MpvRenderContext::new(source, get_proc_address, egui_ctx) {
            Ok(render) => render,
            Err(err) => {
                self.real_engine_error = Some(format!("创建 Mode A 渲染桥失败：{err}"));
                engine.shutdown();
                return;
            }
        };
        engine.set_event_handler(make_event_handler(self.event_tx.clone(), self.ctx.clone()));
        self.real_engine = Some(Box::new(engine));
        self.render = Some(render);
    }

    /// 真实引擎是否可用（状态行/引擎徽标展示用）。
    pub fn real_engine_available(&self) -> bool {
        self.real_engine.is_some() && self.render.is_some()
    }

    /// 打开媒体源（优先真实引擎；无 libmpv 时仅显式 Mock 模式/演示媒体才用演示引擎，
    /// 否则报错且不进入播放态）。
    pub fn open_source(&mut self, source: MediaSource, label: String) {
        self.open_source_with(source, label, false);
    }

    /// 打开演示媒体（强制 Mock：假路径/截图回归不能走真实解码）。
    pub fn open_demo_source(&mut self, source: MediaSource, label: String) {
        self.open_source_with(source, label, true);
    }

    fn open_source_with(&mut self, source: MediaSource, label: String, force_mock: bool) {
        // 停掉当前媒体（真实引擎保持存活，供下次复用）
        {
            if let Some(engine) = self.active_engine() {
                let _ = engine.command(PlayerCommand::Stop);
            }
        }
        self.media_open = false;
        self.snapshot = PlaybackSnapshot::default();
        self.position = 0.0;
        self.duration = 0.0;
        self.buffering_pct = 0;
        self.first_frame = false;
        // 切换媒体：重置 HLS 提示计时（8s 缓冲 / 10s 跳转超时）
        self.hls_bandwidth_hint = false;
        self.proxy_bandwidth_hint = false;
        self.cache_wait = false;
        self.cache_wait_buffered = 0;
        self.cache_wait_total = 0;
        self.reset_rate_sampling();
        self.hls_timeout_hint = false;
        self.buffering_event_since = None;
        self.last_seek_at = None;
        self.last_progress_at = Some(Instant::now());
        self.playing = false;
        self.error = None;
        self.engine_note = None;
        self.source = Some(source.clone());
        self.source_label = label;
        self.subtitle.reset();

        let explicit_mock = force_mock || self.mock_fallback_allowed;
        if self.real_engine.is_none() && !explicit_mock {
            // 严重问题修复：真实引擎/libmpv 不可用时，过去会静默回退 MockEngine，
            // 用户点开网盘视频却只看到固定的「演示画面」（误以为在播演示视频）。
            // 现在明确报错，绝不拿演示画面冒充真实视频。
            self.backend = EngineBackend::Mock;
            self.engine = None;
            self.media_open = false;
            self.playing = false;
            let reason = self
                .real_engine_error
                .clone()
                .unwrap_or_else(|| "未检测到可用 libmpv".into());
            self.error = Some(format!("真实播放引擎不可用：{reason}"));
            self.engine_note = Some(
                "未使用演示引擎顶替：请确认程序目录下有「播放器运行时」（含 libmpv-2.dll 及其依赖 DLL），或设置 WP_MPV_LIB 指向 libmpv 动态库".into(),
            );
            wp_core::log_error!(
                "播放器",
                "真实播放引擎不可用，拒绝用演示画面顶替：{reason}"
            );
            return;
        }
        let use_mock = force_mock || self.real_engine.is_none();
        if use_mock {
            self.backend = EngineBackend::Mock;
            self.engine = None;
            let mut mock = wp_media::MockEngine::new();
            mock.set_event_handler(make_event_handler(self.event_tx.clone(), self.ctx.clone()));
            match mock.open(source) {
                Ok(()) => {
                    self.engine = Some(Box::new(mock));
                    self.media_open = true;
                    self.last_tick = Instant::now();
                    // Mock：从 2s 起播，让演示字幕/弹幕在截图时可见。
                    self.position = 2.0;
                    self.playing = true;
                    if self.real_engine.is_none() {
                        self.engine_note = Some(match &self.real_engine_error {
                            Some(err) => {
                                format!("真实引擎不可用，已回退演示引擎（MockEngine）：{err}")
                            }
                            None => "未检测到可用 libmpv，已回退演示引擎（MockEngine）".into(),
                        });
                    }
                }
                Err(err) => self.error = Some(err.to_string()),
            }
        } else {
            self.backend = EngineBackend::Mpv;
            let opened = match self.real_engine.as_mut() {
                Some(engine) => engine.open(source),
                None => unreachable!(),
            };
            match opened {
                Ok(()) => {
                    // 明确在加载后请求播放：mpv 的 pause 属性是全局的，若上一部视频暂停/播完，
                    // 新打开的视频可能继承 pause=true，表现为「点了播放却没开始，需要再点一次」。
                    if let Some(engine) = self.real_engine.as_mut() {
                        let _ = engine.command(PlayerCommand::Play);
                    }
                    self.media_open = true;
                    self.playing = true;
                    self.last_tick = Instant::now();
                }
                Err(err) => self.error = Some(err.to_string()),
            }
        }
    }

    /// 当前生效的引擎（真实=MpvEngine，演示=MockEngine）。
    fn active_engine(&mut self) -> Option<&mut Box<dyn MediaEngine>> {
        match self.backend {
            EngineBackend::Mpv => self.real_engine.as_mut(),
            EngineBackend::Mock => self.engine.as_mut(),
        }
    }

    fn active_engine_ref(&self) -> Option<&Box<dyn MediaEngine>> {
        match self.backend {
            EngineBackend::Mpv => self.real_engine.as_ref(),
            EngineBackend::Mock => self.engine.as_ref(),
        }
    }

    /// 清空弱网速率采样/缓存等待估算（切换媒体、停止、关闭、关闭流会话时调用）。
    fn reset_rate_sampling(&mut self) {
        self.cache_rate_samples.clear();
        self.cache_recent_bps = None;
        self.proxy_measured_bps = 0.0;
        self.cache_wait_started_at = None;
        self.cache_wait_start_bytes = 0;
    }

    /// 关闭当前媒体（回到空态；保留面板偏好与真实引擎/渲染桥）。
    pub fn close(&mut self) {
        if let Some(engine) = self.active_engine() {
            let _ = engine.command(PlayerCommand::Stop);
        }
        if self.backend == EngineBackend::Mock {
            self.engine = None;
        }
        self.media_open = false;
        self.backend = EngineBackend::Mock;
        self.source = None;
        self.source_label.clear();
        self.snapshot = PlaybackSnapshot::default();
        self.position = 0.0;
        self.duration = 0.0;
        self.buffering_pct = 0;
        self.playing = false;
        self.first_frame = false;
        self.fullscreen = false;
        self.chrome.clear_hover();
        self.volume = 100.0;
        self.muted = false;
        self.speed = 1.0;
        self.error = None;
        self.engine_note = None;
        self.network = None;
        self.proxy_diag = None;
        self.fatal_hint = None;
        self.hls_bandwidth_hint = false;
        self.proxy_bandwidth_hint = false;
        self.cache_wait = false;
        self.cache_wait_buffered = 0;
        self.cache_wait_total = 0;
        self.reset_rate_sampling();
        self.buffering_event_since = None;
        self.last_seek_at = None;
        self.last_progress_at = None;
        self.hls_timeout_hint = false;
        self.subtitle.reset();
    }

    /// 停止并清空画面（task-29）：点「停止」后不再把 mpv 最后一帧留在视频区；
    /// 保留真实引擎/渲染桥与音量、倍速等偏好；流会话由 App 在 Stop 动作里关闭。
    pub fn stop_clear(&mut self) {
        if let Some(engine) = self.active_engine() {
            let _ = engine.command(PlayerCommand::Stop);
        }
        if self.backend == EngineBackend::Mock {
            self.engine = None;
        }
        self.media_open = false;
        self.backend = EngineBackend::Mock;
        self.source = None;
        self.source_label.clear();
        self.snapshot = PlaybackSnapshot::default();
        self.position = 0.0;
        self.duration = 0.0;
        self.buffering_pct = 0;
        self.playing = false;
        self.first_frame = false;
        self.chrome.clear_hover();
        self.error = None;
        self.engine_note = None;
        self.network = None;
        self.proxy_diag = None;
        self.fatal_hint = None;
        self.hls_bandwidth_hint = false;
        self.proxy_bandwidth_hint = false;
        self.cache_wait = false;
        self.cache_wait_buffered = 0;
        self.cache_wait_total = 0;
        self.reset_rate_sampling();
        self.hls_timeout_hint = false;
        self.buffering_event_since = None;
        self.last_seek_at = None;
        self.last_progress_at = None;
        self.subtitle.reset();
    }

    /// 退出时释放：先销毁渲染桥（释放 GL 资源）→ 再停真实引擎（顺序反了会崩/泄漏）。
    pub fn shutdown_all(&mut self, gl: Option<&eframe::glow::Context>) {
        self.media_open = false;
        if let Some(render) = self.render.take() {
            render.destroy(gl);
        }
        if let Some(mut engine) = self.engine.take() {
            engine.shutdown();
        }
        if let Some(mut engine) = self.real_engine.take() {
            engine.shutdown();
        }
    }

    /// 发命令给引擎并同步一次快照中的轻量字段。
    pub fn send(&mut self, command: PlayerCommand) {
        let result = match self.active_engine() {
            Some(engine) => engine.command(command).map(|_| engine.snapshot()),
            None => return,
        };
        let snap = match result {
            Ok(snap) => snap,
            Err(err) => {
                self.error = Some(err.to_string());
                return;
            }
        };
        self.snapshot.state = snap.state;
        self.snapshot.subtitle_track = snap.subtitle_track;
        self.snapshot.audio_track = snap.audio_track;
        self.snapshot.secondary_subtitle_visible = snap.secondary_subtitle_visible;
        self.snapshot.volume = snap.volume;
        self.snapshot.speed = snap.speed;
        self.snapshot.muted = snap.muted;
        self.snapshot.tracks = snap.tracks;
        if let Some(d) = snap.duration_secs {
            self.duration = d;
            self.snapshot.duration_secs = Some(d);
        }
    }

    pub fn toggle_play(&mut self) {
        if matches!(self.snapshot.state, PlayerState::Ended | PlayerState::Idle)
            && self.duration > 0.0
        {
            self.seek_absolute(0.0);
            self.send(PlayerCommand::Play);
        } else {
            self.send(PlayerCommand::TogglePause);
        }
    }

    /// 相对 seek（秒），自动夹到 [0, duration]。
    pub fn seek_relative(&mut self, delta: f64) {
        self.seek_absolute(self.position + delta);
    }

    /// 绝对 seek（秒）。
    pub fn seek_absolute(&mut self, target: f64) {
        let max = if self.duration > 0.0 {
            self.duration
        } else {
            f64::MAX
        };
        let target = target.clamp(0.0, max);
        self.position = target;
        // seek 去抖：正常 HLS seek 2.2–2.3s，不应当作「带宽不足」
        self.last_seek_at = Some(Instant::now());
        self.last_progress_at = Some(Instant::now());
        self.buffering_event_since = None;
        self.hls_bandwidth_hint = false;
        self.proxy_bandwidth_hint = false;
        self.hls_timeout_hint = false;
        self.send(PlayerCommand::SeekAbsolute(target));
    }

    /// 记录缓冲事件：连续部分缓冲起点；满缓冲/清空时清除提示。
    fn note_buffering_event(&mut self, pct: u8) {
        if pct > 0 && pct < 100 {
            if self.buffering_event_since.is_none() {
                self.buffering_event_since = Some(Instant::now());
            }
        } else {
            self.buffering_event_since = None;
            self.hls_bandwidth_hint = false;
        }
    }

    /// 验收用：把当前播放页标记为「HLS 直连 + 连续缓冲 9s」，用于无头截图验证带宽不足提示。
    ///
    /// 仅由 `WP_DEMO_HLS_HINT` 验收钩子调用；不影响正常播放逻辑。
    #[doc(hidden)]
    pub fn force_hls_bandwidth_hint_for_demo(&mut self) {
        self.network = Some(PlayerNetwork {
            mode: "HLS 直连".into(),
            size: 173_709_677,
        });
        self.buffering_event_since = Some(Instant::now() - Duration::from_secs(9));
        self.last_seek_at = None;
    }

    /// 验收用：注入「HLS 直连 + 跳转中 12s 无进展」，用于无头截图验证跳转/缓冲超时提示。
    ///
    /// 仅由 `WP_DEMO_HLS_TIMEOUT` 验收钩子调用；不影响正常播放逻辑。
    #[doc(hidden)]
    pub fn force_hls_timeout_hint_for_demo(&mut self) {
        self.network = Some(PlayerNetwork {
            mode: "HLS 直连".into(),
            size: 173_709_677,
        });
        self.snapshot.state = PlayerState::Seeking;
        self.last_progress_at = Some(Instant::now() - Duration::from_secs(12));
        self.buffering_event_since = None;
        self.last_seek_at = None;
        self.buffering_pct = 0;
    }

    /// 每帧评估 HLS 提示（8s 连续缓冲 / 10s 跳转超时；两者互斥，缓冲提示优先）。
    pub fn update_hls_bandwidth_hint(&mut self) {
        let is_hls = self.network.as_ref().is_some_and(|n| n.is_hls());
        let is_proxy = self.network.as_ref().is_some_and(|n| !n.is_hls());
        let now = Instant::now();
        let buffering_hold = self
            .buffering_event_since
            .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(8))
            && self
                .last_seek_at
                .map_or(true, |t| now.saturating_duration_since(t) >= Duration::from_secs(3));
        let buffering_due = is_hls && buffering_hold;
        // 劣化网络下 HLS seek 可能长时间停在 Opening/Seeking 且无 0<pct<100 事件：
        // 用「距最近播放进展 >10s」兜底；两种提示互斥（缓冲提示优先）。
        let timeout_hold =
            hls_timeout_hint_due(true, self.last_progress_at, self.snapshot.state, now);
        let timeout_due = !buffering_due
            && is_hls
            && timeout_hold;
        // 代理流：用上游实测平均带宽对比「文件大小 / 时长」得到的视频码率。
        // 百度非会员 CDN 常只有 0.1–0.3MB/s；持续缓冲或打开超时且实测明显低于码率时
        // 明确告诉用户是带宽不足，而不是解码/播放器卡死。
        let content_bps = match (&self.network, self.duration) {
            (Some(n), d) if n.size > 0 && d > 1.0 => n.size as f64 * 8.0 / d,
            _ => 0.0,
        };
        // 实测带宽 = min(最近窗口速率, 会话累计平均)：能识别开头突发/券到期后的真实降速，
        // 又不被整块落盘的瞬时尖峰高估；窗口样本不足时回退到会话累计平均（与旧行为一致）。
        let avg_bps = self
            .proxy_diag
            .as_ref()
            .map(|d| d.bitrate_bps)
            .unwrap_or(0.0);
        let measured_bps = effective_rate_bps(avg_bps, self.cache_recent_bps);
        self.proxy_measured_bps = measured_bps;
        let low_rate = measured_bps > 0.0 && measured_bps < content_bps * 1.15;
        let proxy_bw_due = is_proxy
            && content_bps > 0.0
            && ((low_rate && (buffering_hold || timeout_hold))
                // 打开 >10s 仍没有下载到任何字节：上游链路极慢/卡住，也给出提示。
                || (timeout_hold && measured_bps == 0.0));
        if buffering_due && !self.hls_bandwidth_hint {
            wp_core::log_info!("播放器", "HLS 带宽不足提示出现（连续缓冲 >8s，启发式）");
        }
        if timeout_due && !self.hls_timeout_hint {
            wp_core::log_info!("播放器", "HLS 跳转/缓冲超时提示出现（>10s 无播放进展）");
        }
        if proxy_bw_due && !self.proxy_bandwidth_hint {
            wp_core::log_info!(
                "播放器",
                "网盘带宽不足提示出现：实测约 {:.2} Mbps，视频码率约 {:.2} Mbps（持续缓冲/打开较慢）",
                measured_bps / 1e6,
                content_bps / 1e6
            );
        }
        self.hls_bandwidth_hint = buffering_due;
        self.hls_timeout_hint = timeout_due;
        self.proxy_bandwidth_hint = proxy_bw_due;
    }

    /// 进入整片缓存等待后的平均落盘速率（bit/s）：等待期新增已缓存字节 × 8 / 等待时长。
    ///
    /// 为什么不用短瞬时窗口：wp-stream 的 `downloaded`/`buffered` 只在**整块 4MiB 落盘后**才增加
    /// （0.34Mbps 下约 98s 一块）。短窗口会出现「长时间 0 → 块完成瞬间 4–16Mbps 尖峰」的假速率，
    /// ETA 会乐观十几倍；按「进入等待后的增量/时长」则随进度平滑收敛到真实均速。
    /// 进入等待 <10s 或尚无新块落盘时返回 None（不瞎猜）。
    fn cache_wait_avg_bps(&self) -> Option<f64> {
        let started = self.cache_wait_started_at?;
        let elapsed = started.elapsed().as_secs_f64();
        if elapsed < 10.0 {
            return None;
        }
        let gained = self
            .cache_wait_buffered
            .saturating_sub(self.cache_wait_start_bytes);
        if gained == 0 {
            return None;
        }
        let bps = gained as f64 * 8.0 / elapsed;
        if bps.is_finite() && bps > 0.0 {
            Some(bps)
        } else {
            None
        }
    }

    /// 剩余缓存时间估算（秒）：剩余字节 × 8 / 等待期平均落盘速率；未知/已缓存完返回 None 或 0。
    ///
    /// 用等待期平均落盘速率而不是会话累计平均/瞬时窗口，避免开头突发或整块尖峰导致 ETA 严重失真。
    pub fn cache_wait_eta_secs(&self) -> Option<f64> {
        let remaining = self.cache_wait_total.saturating_sub(self.cache_wait_buffered);
        if remaining == 0 {
            return Some(0.0);
        }
        let bps = self.cache_wait_avg_bps()?;
        // 上限 30 天：防止实测值极小/抖动时显示荒谬的天文数字。
        Some((remaining as f64 * 8.0 / bps).clamp(0.0, 30.0 * 24.0 * 3600.0))
    }

    /// 记录一次上游下载字节采样，更新 `cache_recent_bps`，返回当前用于弱网判定的实测速率（bit/s）。
    ///
    /// 采样点按 ≥150ms 间隔入队，只保留最近 120s（需覆盖多个 4MiB 块的落盘周期）；窗口内时间跨度
    /// 不足 10s 时回退到会话累计平均。实测速率取「最近窗口速率 与 会话累计平均 的较小值」
    /// （见 [`effective_rate_bps`]），避免短窗口块粒度尖峰把网速高估。
    fn update_recent_rate_sample(&mut self, now: Instant, downloaded: u64) -> f64 {
        const WINDOW: Duration = Duration::from_secs(120);
        const MIN_SPAN: Duration = Duration::from_secs(10);
        const MIN_INTERVAL: Duration = Duration::from_millis(150);
        if self
            .cache_rate_samples
            .back()
            .map_or(true, |(t, _)| now.saturating_duration_since(*t) >= MIN_INTERVAL)
        {
            self.cache_rate_samples.push_back((now, downloaded));
        }
        while self.cache_rate_samples.len() > 2
            && self
                .cache_rate_samples
                .front()
                .is_some_and(|(t, _)| now.saturating_duration_since(*t) > WINDOW)
        {
            self.cache_rate_samples.pop_front();
        }
        self.cache_recent_bps =
            recent_download_bps(&self.cache_rate_samples, now, WINDOW, MIN_SPAN);
        let avg = self
            .proxy_diag
            .as_ref()
            .map(|d| d.bitrate_bps)
            .unwrap_or(0.0);
        effective_rate_bps(avg, self.cache_recent_bps)
    }

    /// 代理流带宽不足提示文案（实测 Mbps / 视频码率 Mbps）。
    ///
    /// `cache_wait` 时返回「已暂停在线播放、后台整片缓存」文案（含进度与 ETA）—— 不要在这里
    /// 再说「正在缓冲/暂停等待缓冲」，那会与「正在后台缓存」的实际状态矛盾。
    pub fn proxy_bandwidth_text(&self) -> Option<String> {
        let content = match &self.network {
            Some(n) if self.duration > 1.0 && n.size > 0 => n.size as f64 * 8.0 / self.duration / 1e6,
            _ => 0.0,
        };
        let fallback = if self.proxy_measured_bps > 0.0 {
            self.proxy_measured_bps / 1e6
        } else {
            self.proxy_diag
                .as_ref()
                .map(|d| d.bitrate_bps / 1e6)
                .unwrap_or(0.0)
        };
        // cache_wait 时展示「进入等待后的平均落盘速率」（块粒度计数下瞬时速率不可靠）；
        // 尚未攒够样本时退回弱网判定用的实测值。
        let measured = if self.cache_wait_total > 0 && self.cache_wait_started_at.is_some() {
            self.cache_wait_avg_bps()
                .map(|b| b / 1e6)
                .unwrap_or(fallback)
        } else {
            fallback
        };
        if self.cache_wait {
            let pct = cache_wait_percent(self.cache_wait_buffered, self.cache_wait_total);
            let mb = |n: u64| n as f64 / 1048576.0;
            let mut text = format!(
                "⚠ 在线带宽远低于码率（实测约 {measured:.1} / 视频约 {content:.1} Mbps）：已暂停在线播放，后台整片缓存 {:.0}MB/{:.0}MB（{pct:.0}%）",
                mb(self.cache_wait_buffered),
                mb(self.cache_wait_total),
            );
            if let Some(eta) = self.cache_wait_eta_secs() {
                text.push_str(&format!("，预计还需 {}", format_wait_duration(eta)));
            }
            text.push_str("；完成后自动从当前进度切本地播放（点「停止」可取消）");
            return Some(text);
        }
        let _n = self.network.as_ref()?;
        if content > 0.0 && measured > 0.0 {
            Some(format!(
                "⚠ 网盘带宽不足：实测约 {measured:.1} Mbps，视频码率约 {content:.1} Mbps，正在缓冲…"
            ))
        } else if content > 0.0 {
            Some(format!(
                "⚠ 打开很慢：上游尚未返回数据/带宽极低，视频码率约 {content:.1} Mbps…"
            ))
        } else {
            Some("⚠ 网盘带宽不足，正在缓冲…".into())
        }
    }

    pub fn set_volume(&mut self, volume: f64) {
        let mut v = volume.clamp(0.0, 100.0);
        // 滑块最左端 ~1% 内吸附到 0：避免「看起来拖到底/点了最左端」却停在 0.5%（听不见又没静音，
        // 取消静音时也走不到「恢复默认音量」分支；实测点在轨道左缘会得到 0.56%）。
        if v < 1.0 {
            v = 0.0;
        }
        self.volume = v;
        // 交互修复（task-29）：静音状态下拖动/点击音量条 → 以用户设置的音量为准并自动取消静音。
        // 旧行为只发 SetVolume 而 muted 仍为 true：滑块画在 0、听不到声音，看起来「拖了没用」。
        if self.volume > 0.0 && self.muted {
            self.muted = false;
            self.send(PlayerCommand::SetMuted(false));
        }
        self.send(PlayerCommand::SetVolume(self.volume));
    }

    pub fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        // 音量被拖到 0 后再点「取消静音」：恢复一个可听的默认音量（50%），否则仍无声。
        if !self.muted && self.volume <= 0.0 {
            self.volume = 50.0;
            self.send(PlayerCommand::SetVolume(self.volume));
        }
        self.send(PlayerCommand::SetMuted(self.muted));
    }

    pub fn set_speed(&mut self, speed: f64) {
        if speed > 0.0 {
            self.speed = speed;
            self.send(PlayerCommand::SetSpeed(speed));
        }
    }

    /// 伪全屏 + 同步窗口全屏命令。
    pub fn set_fullscreen(&mut self, on: bool, ctx: Option<&egui::Context>) {
        self.fullscreen = on;
        self.chrome.clear_hover();
        self.chrome.last_activity = if on { Some(Instant::now()) } else { None };
        if let Some(ctx) = ctx {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
            if !on {
                ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(true));
            }
        }
    }

    // ─────────────────────── 每帧 tick / 事件 ───────────────────────

    /// 每帧调用：缓存 ctx、拉快照、推进 Mock 时钟、按需请求重绘。
    pub fn tick(&mut self, ctx: &egui::Context) {
        self.ctx = Some(ctx.clone());
        let now = Instant::now();
        let dt = (now - self.last_tick).as_secs_f64().clamp(0.0, 0.25);
        self.last_tick = now;

        if !self.media_open {
            return;
        }
        let Some(mut snap) = self.active_engine_ref().map(|engine| engine.snapshot()) else {
            return;
        };
        let duration = snap.duration_secs.unwrap_or(self.duration);
        if self.backend == EngineBackend::Mock {
            // MockEngine 无时钟：由 UI 模拟播放进度（只影响演示显示）。
            if snap.state == PlayerState::Playing && duration > 0.0 {
                self.position = (self.position + dt * self.speed.max(0.05)).min(duration);
                if self.position >= duration {
                    snap.state = PlayerState::Ended;
                    self.playing = false;
                    self.subtitle.current_cue = None;
                    self.subtitle.secondary_cue = None;
                }
            }
        } else {
            self.position = snap.position_secs;
        }
        if duration > 0.0 {
            self.duration = duration;
        }
        snap.position_secs = self.position;
        snap.duration_secs = if self.duration > 0.0 {
            Some(self.duration)
        } else {
            None
        };
        snap.speed = self.speed;
        snap.volume = self.volume;
        snap.muted = self.muted;
        // 真实引擎（libmpv）没有 buffered 范围时显示 0%，不再套用 Mock 的「假装已缓冲 120s」回退
        // （否则 cache_wait 时会出现「缓存 0MB / 缓冲 28%」的自相矛盾读数）。
        self.buffering_pct = buffered_percent(&snap, self.backend == EngineBackend::Mock);
        self.snapshot = snap;
        self.playing = matches!(
            self.snapshot.state,
            PlayerState::Playing | PlayerState::Buffering | PlayerState::Opening
        );
        self.refresh_danmaku_layout();
        self.update_hls_bandwidth_hint();
        if self.playing {
            ctx.request_repaint_after(Duration::from_millis(16));
        } else if self.cache_wait {
            // 暂停后仍要刷新整片缓存进度/ETA（app 的 600ms 兜底太粗）。
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    /// 重建弹幕时间轴：wp-danmaku T23 布局引擎（车道碰撞/密度/4K 相对坐标）。
    /// 仅在分辨率或弹幕设置变化时重算（演示数据量小，但真实数据可含数万条）。
    pub fn refresh_danmaku_layout(&mut self) {
        let (vw, vh) = self.snapshot.video_size.unwrap_or((3840, 2160));
        let key = (
            vw,
            vh,
            self.danmaku.density,
            self.danmaku.area_top.to_bits(),
            self.danmaku.area_bottom.to_bits(),
            self.danmaku.font_scale.to_bits(),
            self.danmaku.speed.to_bits(),
        );
        if key == self.danmaku_layout_key {
            return;
        }
        self.danmaku_layout_key = key;
        let mut cfg = wp_danmaku::LayoutConfig::for_resolution(vw, vh);
        cfg.density_limit = self.danmaku.density.max(1);
        cfg.area_top = self.danmaku.area_top;
        cfg.area_bottom = self.danmaku.area_bottom;
        cfg.font_scale = self.danmaku.font_scale;
        cfg.speed = self.danmaku.speed;
        // 屏蔽词先在布局前过滤（与 Mode B ASS 生成共用同一过滤结果）
        let filter = wp_danmaku::DanmakuFilter {
            keywords: self.danmaku.blocked_words(),
            ..Default::default()
        };
        let comments = filter.apply(&self.demo_comments);
        let placed = wp_danmaku::layout::layout(&comments, &cfg);
        self.danmaku_timeline = wp_danmaku::PlacedTimeline::new(placed);
    }

    /// 当前时刻同屏弹幕数（状态行/弹幕面板诊断用；O(log n + k)）。
    pub fn active_danmaku_count(&self) -> usize {
        let at_ms = (overlay::demo_time(self.position, self.backend) * 1000.0) as i64;
        self.danmaku_timeline.active_count(at_ms)
    }

    /// 处理引擎事件（由 `App::on_player_event` 转发）。
    pub fn on_event(&mut self, ev: PlayerEvent) {
        match ev {
            PlayerEvent::Opened {
                duration_secs,
                tracks,
                video_size,
            } => {
                if let Some(d) = duration_secs {
                    self.duration = d;
                }
                self.snapshot.duration_secs = duration_secs;
                self.snapshot.video_size = video_size;
                self.snapshot.tracks = tracks.clone();
                self.subtitle.on_tracks(&tracks);
                self.first_frame = false;
            }
            PlayerEvent::StateChanged(state) => {
                self.snapshot.state = state;
                if matches!(state, PlayerState::Ended | PlayerState::Idle | PlayerState::Error) {
                    // 播放结束：清掉残留 cue，避免最后一帧字幕停在画面上
                    self.subtitle.current_cue = None;
                    self.subtitle.secondary_cue = None;
                }
                if matches!(state, PlayerState::Playing) {
                    // 恢复播放 = 进展：清超时提示
                    self.last_progress_at = Some(Instant::now());
                    self.hls_timeout_hint = false;
                }
                self.playing = matches!(
                    state,
                    PlayerState::Playing | PlayerState::Buffering | PlayerState::Opening
                );
            }
            PlayerEvent::PositionChanged(pos) => {
                if self.backend == EngineBackend::Mpv {
                    // 只有**真正前进**才算进展（mpv 缓冲/跳转期间会周期性重发相同或回退的
                    // PositionChanged，不能把它当成进度，否则跳转超时提示永远不触发）。
                    if pos > self.position + 0.05 {
                        self.last_progress_at = Some(Instant::now());
                        self.hls_timeout_hint = false;
                    }
                    self.position = pos.max(0.0);
                }
            }
            PlayerEvent::DurationChanged(duration) => {
                if let Some(d) = duration {
                    self.duration = d;
                }
                self.snapshot.duration_secs = duration;
            }
            PlayerEvent::TracksChanged(tracks) => {
                self.snapshot.tracks = tracks.clone();
                self.subtitle.on_tracks(&tracks);
            }
            PlayerEvent::SubtitleCue {
                start_ms: _,
                text,
                secondary,
            } => {
                if secondary {
                    self.subtitle.secondary_cue = Some(text);
                } else {
                    self.subtitle.current_cue = Some(text);
                }
            }
            PlayerEvent::Buffering(pct) => {
                self.buffering_pct = pct.min(100);
                self.note_buffering_event(pct);
            }
            PlayerEvent::FirstFrame => {
                self.first_frame = true;
                self.last_progress_at = Some(Instant::now());
                self.hls_timeout_hint = false;
            }
            PlayerEvent::EndOfFile => {
                self.playing = false;
                self.snapshot.state = PlayerState::Ended;
                self.subtitle.current_cue = None;
                self.subtitle.secondary_cue = None;
            }
            PlayerEvent::Error { message, .. } => {
                self.snapshot.state = PlayerState::Error;
                self.playing = false;
                self.error = Some(message);
                self.subtitle.current_cue = None;
                self.subtitle.secondary_cue = None;
            }
            PlayerEvent::Custom(_) => {}
        }
    }

    // ─────────────────────── 快捷键 ───────────────────────

    /// 播放器快捷键：空格 / ←→（±5s，Shift ±10s）/ F / S / D / T / B / P / N / Esc。
    /// 用 `consume_key` 消费按键，避免与聚焦控件重复触发。
    pub fn handle_keys(&self, ctx: &egui::Context) -> Vec<PlayerAction> {
        self.handle_keys_with(ctx, self.fullscreen)
    }

    /// 指定全屏状态的快捷键处理（独立窗口用自身的 `fullscreen` 状态调用）。
    pub fn handle_keys_with(&self, ctx: &egui::Context, fullscreen: bool) -> Vec<PlayerAction> {
        let mut actions = Vec::new();
        // 修复（task-29）：停止后 media_open=false，旧代码在这里直接 return，导致全屏下按 Esc/F
        // 无法退出全屏（空态又没有控制条），用户被困在全屏。退出全屏键不依赖「有媒体」。
        let has_media = self.has_media();
        ctx.input_mut(|i| {
            let mut hit = |mods: egui::Modifiers, key: egui::Key| i.consume_key(mods, key);
            if fullscreen && hit(egui::Modifiers::NONE, egui::Key::Escape) {
                actions.push(PlayerAction::ExitFullscreen);
            }
            if !has_media {
                if fullscreen && hit(egui::Modifiers::NONE, egui::Key::F) {
                    actions.push(PlayerAction::ToggleFullscreen);
                }
                return;
            }
            if hit(egui::Modifiers::NONE, egui::Key::Space) {
                actions.push(PlayerAction::TogglePlay);
            }
            if hit(egui::Modifiers::SHIFT, egui::Key::ArrowLeft) {
                actions.push(PlayerAction::SeekRelative(-10.0));
            } else if hit(egui::Modifiers::NONE, egui::Key::ArrowLeft) {
                actions.push(PlayerAction::SeekRelative(-5.0));
            }
            if hit(egui::Modifiers::SHIFT, egui::Key::ArrowRight) {
                actions.push(PlayerAction::SeekRelative(10.0));
            } else if hit(egui::Modifiers::NONE, egui::Key::ArrowRight) {
                actions.push(PlayerAction::SeekRelative(5.0));
            }
            if hit(egui::Modifiers::NONE, egui::Key::F) {
                actions.push(PlayerAction::ToggleFullscreen);
            }
            if hit(egui::Modifiers::NONE, egui::Key::S) {
                actions.push(PlayerAction::ToggleSubtitle);
            }
            if hit(egui::Modifiers::NONE, egui::Key::D) {
                actions.push(PlayerAction::ToggleDanmaku);
            }
            if hit(egui::Modifiers::NONE, egui::Key::T) {
                actions.push(PlayerAction::ToggleHeader);
            }
            if hit(egui::Modifiers::NONE, egui::Key::B) {
                actions.push(PlayerAction::ToggleControls);
            }
            if hit(egui::Modifiers::NONE, egui::Key::P) {
                actions.push(PlayerAction::ToggleSidePanel);
            }
            if hit(egui::Modifiers::NONE, egui::Key::N) {
                actions.push(PlayerAction::ToggleLeftNav);
            }
        });
        actions
    }
}

/// 引擎事件 → App 事件通道的处理器（可在引擎线程回调）。
fn make_event_handler(tx: Arc<Mutex<Sender<Event>>>, ctx: Option<egui::Context>) -> EventHandler {
    Box::new(move |ev| {
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(Event::Player(ev));
        }
        if let Some(ctx) = &ctx {
            ctx.request_repaint();
        }
    })
}

/// 计算已缓冲百分比（真实引擎用 BufferedRange；仅 Mock 在无范围时用「当前位置 +120s」模拟）。
fn buffered_percent(snap: &PlaybackSnapshot, mock_fallback: bool) -> u8 {
    let Some(duration) = snap.duration_secs.filter(|d| *d > 0.0) else {
        return 0;
    };
    let pos = snap.position_secs;
    let mut covered = 0.0;
    for range in &snap.buffered {
        if range.end_secs > pos {
            covered += (range.end_secs - range.start_secs.max(pos)).max(0.0);
        }
    }
    if covered <= 0.0 && mock_fallback {
        // 演示引擎：假装已缓冲未来 120 秒
        covered = (pos + 120.0).min(duration) - pos;
    }
    ((covered / duration) * 100.0).clamp(0.0, 100.0) as u8
}

// ═══════════════════════════ App 接线（播放器相关） ═══════════════════════════

/// 秒传播放预检最小文件（与 wp-transfer 的预检阈值一致）。
const FLASH_PLAY_MIN_BYTES: u64 = 16 * 1024 * 1024;

/// 从源条目 raw 取真实 32 位 MD5（百度 filemetas；加密/非 hex 值拒绝）。
fn raw_entry_md5(entry: &RemoteEntry) -> Option<String> {
    let raw = entry.raw.as_ref()?;
    for key in ["md5", "server_md5", "content_md5", "file_md5"] {
        if let Some(s) = raw.get(key).and_then(|v| v.as_str()) {
            let s = s.trim();
            if s.len() == 32
                && s.chars().all(|c| c.is_ascii_hexdigit())
                && !s.bytes().all(|b| b == b'0')
            {
                return Some(s.to_ascii_lowercase());
            }
        }
    }
    None
}

impl App {
    /// 打开媒体源并切到播放器页（浏览器入口/外部调用方统一走这里）。
    pub fn open_player(&mut self, source: MediaSource, label: impl Into<String>) {
        let label = label.into();
        // 切换媒体时取消旧的 AI 生成；仅「在线排队中且仍是同一媒体」可跨重链保留。
        if self.player.ai.gen_running {
            let same_target = self.player.ai.gen_target == label;
            if !(self.player.ai.gen_deferred && same_target) {
                self.cancel_ai_subtitle_generation(false);
            }
        }
        // 切换媒体：关闭上一个网盘代理流，重置重试/诊断状态
        self.close_stream_session();
        self.remote_retried = false;
        self.proxy_hint_shown = false;
        self.player.network = None;
        self.player.proxy_diag = None;
        self.player.fatal_hint = None;
        self.player.open_source(source, label);
        self.page = Page::Player;
        self.player.set_fullscreen(false, self.ctx.as_ref());
        if let Some(note) = self.player.engine_note.clone() {
            self.player.engine_note = None;
            self.toast(ToastKind::Warn, note);
        }
        match self.player.error.clone() {
            Some(err) => self.toast(ToastKind::Error, format!("打开媒体失败：{err}")),
            None => self.toast(
                ToastKind::Success,
                format!("已打开：{}", self.player.source_label),
            ),
        }
    }

    /// 浏览器文件条目 → 播放器。
    ///
    /// 网盘文件当前先构造占位 `NetworkSource`（MockEngine 只展示名称）；
    /// T15 完成后由 `wp-stream` 生成真实代理 URL 填入 `NetworkSource.url`。
    pub fn open_player_remote_entry(&mut self, entry: &RemoteEntry) {
        let Some(slot) = self.active_slot() else {
            self.toast(ToastKind::Warn, "当前没有可用网盘");
            return;
        };
        let kind = slot.kind();
        let drive_id = slot.id().to_string();
        if kind == DriveKind::Local {
            self.open_player_local_file(PathBuf::from(&entry.path));
            return;
        }
        // 网盘文件：异步「取直链 → 判 HLS → 代理/直连」，结果经 Event::RemotePlayResolved 回 UI
        let label = display_name_for_entry(entry);
        self.start_remote_resolve(drive_id, entry.path.clone(), 0.0, Some(label));
    }

    /// 启动网盘播放源解析（异步；结果经 `Event::RemotePlayResolved` 回 UI）。
    pub fn start_remote_resolve(
        &mut self,
        drive_id: String,
        path: String,
        resume_at: f64,
        label: Option<String>,
    ) {
        let (drive, drive_name) = match self.slot_by_id(&drive_id) {
            Some(slot) => match slot.drive.clone() {
                Some(drive) => (drive, slot.display().to_string()),
                None => {
                    self.toast(
                        ToastKind::Error,
                        format!("网盘「{drive_id}」不可用（未初始化或初始化失败）"),
                    );
                    return;
                }
            },
            None => {
                self.toast(ToastKind::Error, format!("找不到网盘实例：{drive_id}"));
                return;
            }
        };
        // task-31（实验，默认关）：点播百度视频前，用源真实 MD5+size 依次询问**所有已登录且支持
        // MD5 秒传的其他实例**（当前支持：光鸭；多个光鸭/未来其它支持 MD5+size 的盘自动纳入，不再写死光鸭）。
        // 命中则 0 字节导入该目标盘并改播其副本；未命中/失败自动回退原百度播放。
        let flash_enabled = self.cfg.download.flash_precheck && matches!(drive.kind(), DriveKind::Baidu);
        let mut all_targets: Vec<(std::sync::Arc<dyn wp_drive::Drive>, String, String, bool, String)> = Vec::new();
        for s in &self.drives {
            if s.id() == drive_id || matches!(s.kind(), DriveKind::Local | DriveKind::Fake) {
                continue;
            }
            let Some(d) = s.drive.clone() else { continue };
            let supported = d.flash_import_supported();
            let note = if supported {
                "支持 MD5+size 秒传".to_string()
            } else if s.kind() == DriveKind::Quark {
                "需 MD5+SHA1，暂不能仅 MD5 预检".to_string()
            } else if s.kind() == DriveKind::Baidu {
                "rapidupload 需额外 256KiB 数据，暂不能仅 MD5 预检".to_string()
            } else {
                "需其他哈希/额外数据，暂不能仅 MD5 预检".to_string()
            };
            all_targets.push((
                d,
                s.id().to_string(),
                s.display().to_string(),
                supported,
                note,
            ));
        }
        let flash_targets: Vec<(std::sync::Arc<dyn wp_drive::Drive>, String, String)> =
            all_targets
                .iter()
                .filter(|t| t.3)
                .map(|t| (t.0.clone(), t.1.clone(), t.2.clone()))
                .collect();
        // 同步秒传面板：开关镜像 + 账号概览 + 全部已登录目的地（支持/不支持均展示）。
        self.player.flash.enabled = self.cfg.download.flash_precheck;
        self.player.flash.baidu_accounts = self
            .drives
            .iter()
            .filter(|s| s.kind() == DriveKind::Baidu && s.drive.is_some())
            .map(|s| s.display().to_string())
            .collect();
        self.player.flash.destinations = all_targets
            .iter()
            .map(|t| flash_panel::FlashTarget {
                name: t.2.clone(),
                supported: t.3,
                note: t.4.clone(),
            })
            .collect();
        if flash_enabled {
            self.player.flash.status = if flash_targets.is_empty() {
                "已开启，但没有已登录且支持 MD5 秒传的目标盘（当前支持光鸭）；继续原百度播放。".into()
            } else {
                format!(
                    "正在依次预检 {} 个支持 MD5 秒传的已登录实例（{}）；命中将自动改播目标盘副本…",
                    flash_targets.len(),
                    flash_targets
                        .iter()
                        .map(|t| t.2.as_str())
                        .collect::<Vec<_>>()
                        .join(" / ")
                )
            };
        }
        let label = label
            .filter(|l| !l.trim().is_empty())
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path.as_str()).to_string());
        self.remote_seq += 1;
        let seq = self.remote_seq;
        let proxy = self.stream_proxy.clone();
        let drive_for_task = drive.clone();
        let path_for_task = path.clone();
        let label_for_task = label.clone();
        let drive_id_for_task = drive_id.clone();
        let flash_targets_for_task = flash_targets.clone();
        self.toast(
            ToastKind::Info,
            format!("正在解析网盘播放源（{drive_name}）：{label}"),
        );
        self.spawn(async move {
            let mut play_drive = drive_for_task.clone();
            let mut play_drive_id = drive_id_for_task.clone();
            let mut play_path = path_for_task.clone();
            let mut play_label = label_for_task.clone();
            let mut used_flash = false;
            if flash_enabled && !flash_targets_for_task.is_empty() {
                if let Ok(Ok(ent)) = tokio::time::timeout(
                    Duration::from_secs(5),
                    drive_for_task.stat(&path_for_task),
                )
                .await
                {
                    if ent.size >= FLASH_PLAY_MIN_BYTES {
                        if let Some(md5) = raw_entry_md5(&ent) {
                            // 所有已登录且支持 MD5 秒传的实例依次尝试；共享一个 12s 总预算。
                            let deadline =
                                tokio::time::Instant::now() + Duration::from_secs(12);
                            for (tdrive, tid, tname) in flash_targets_for_task.clone() {
                                let remain =
                                    deadline.saturating_duration_since(tokio::time::Instant::now());
                                if remain.is_zero() {
                                    wp_core::log_warn!(
                                        "播放器",
                                        "秒传预检总预算 12s 用尽，回退原百度播放：{}",
                                        ent.name
                                    );
                                    break;
                                }
                                match tokio::time::timeout(
                                    remain,
                                    tdrive.try_flash_import_md5(
                                        &ent.name,
                                        ent.size,
                                        &md5,
                                        "/秒传播放缓存",
                                    ),
                                )
                                .await
                                {
                                    Ok(Ok(Some(fe))) => {
                                        if fe.id.trim().is_empty()
                                            || fe.path.trim().is_empty()
                                            || fe.size != ent.size
                                        {
                                            wp_core::log_warn!(
                                                "播放器",
                                                "秒传预检返回条目不完整/大小不符（目标 {tname}，id={:?}, path={:?}, size={} / 期望 {}）：跳过该目标",
                                                fe.id, fe.path, fe.size, ent.size
                                            );
                                            continue;
                                        }
                                        used_flash = true;
                                        play_drive = tdrive.clone();
                                        play_drive_id = tid;
                                        play_path = fe.path.clone();
                                        play_label = format!(
                                            "{} · 秒传加速（{}）",
                                            label_for_task, tname
                                        );
                                        wp_core::log_info!(
                                            "播放器",
                                            "秒传预检命中（目标 {tname}）：{}（{} B，MD5 {}…）→ 改播目标盘副本 {}（0 字节）",
                                            ent.name,
                                            ent.size,
                                            &md5[..8],
                                            fe.path
                                        );
                                        break;
                                    }
                                    Ok(Ok(None)) => wp_core::log_debug!(
                                        "播放器",
                                        "秒传预检未命中（目标 {tname}，{}）：尝试下一个已登录目标盘",
                                        ent.name
                                    ),
                                    Ok(Err(e)) => wp_core::log_warn!(
                                        "播放器",
                                        "秒传预检失败（目标 {tname}，继续下一个）：{e}"
                                    ),
                                    Err(_) => {
                                        wp_core::log_warn!(
                                            "播放器",
                                            "秒传预检超时（总预算 12s，目标 {tname}），回退原百度播放：{}",
                                            ent.name
                                        );
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let mut result = wp_stream::playback::resolve_playback(
                &proxy,
                play_drive.clone(),
                &play_path,
            )
            .await;
            if used_flash && result.is_err() {
                wp_core::log_warn!(
                    "播放器",
                    "目标盘秒传副本解析失败，回退原百度播放：{}",
                    result.as_ref().err().map(|e| e.to_string()).unwrap_or_default()
                );
                play_drive = drive_for_task.clone();
                play_drive_id = drive_id_for_task.clone();
                play_path = path_for_task.clone();
                play_label = label_for_task.clone();
                result = wp_stream::playback::resolve_playback(
                    &proxy,
                    play_drive.clone(),
                    &play_path,
                )
                .await;
            }
            // 夸克大文件首次播放可能返回「云端转码中」（21002）：等 ~13s 自动重试一次
            if let Err(err) = &result {
                let msg = err.to_string();
                if msg.contains("21002") || msg.contains("转码") || msg.contains("稍后") {
                    wp_core::log_warn!("播放器", "网盘播放源转码中，13s 后重试：{msg}");
                    tokio::time::sleep(std::time::Duration::from_secs(13)).await;
                    result = wp_stream::playback::resolve_playback(
                        &proxy,
                        play_drive.clone(),
                        &play_path,
                    )
                    .await;
                }
            }
            Event::RemotePlayResolved {
                seq,
                drive: play_drive_id,
                path: play_path,
                label: play_label,
                size: 0,
                resume_at,
                result,
            }
        });
    }

    /// 解析结果回调：建 MediaSource → 播放器打开 → 记录代理 token。
    pub fn on_remote_play_resolved(
        &mut self,
        seq: u64,
        drive: String,
        path: String,
        label: String,
        _size: u64,
        resume_at: f64,
        result: Result<wp_stream::PlaybackSource, wp_core::Error>,
    ) {
        if seq != self.remote_seq {
            return; // 过期请求
        }
        let flash_hit = label.contains(" · 秒传加速（");
        let flash_on = self.cfg.download.flash_precheck;
        let src_is_baidu = self
            .slot_by_id(&drive)
            .map(|s| s.kind() == DriveKind::Baidu)
            .unwrap_or(false);
        match result {
            Ok(playback) => {
                let display = playback.display().to_string();
                let (source, network, token) = media_source_from_playback(playback, &drive, &path);
                let label = if label.trim().is_empty() {
                    display
                } else {
                    label
                };
                if flash_hit && flash_on {
                    let (orig, target) = match label.split_once(" · 秒传加速（") {
                        Some((o, t)) => (
                            o.to_string(),
                            t.trim_end_matches('）').to_string(),
                        ),
                        None => (label.clone(), "目标盘".to_string()),
                    };
                    self.player
                        .flash
                        .record_hit(orig, path.clone(), target, String::new(), network.size);
                } else if flash_on && src_is_baidu {
                    self.player
                        .flash
                        .record_miss("未命中（或文件<16MiB/无已登录且支持 MD5 秒传的目标盘）");
                }
                wp_core::log_info!(
                    "播放器",
                    "网盘播放源就绪：{label}（{}，{}，播放地址 {}）",
                    network.mode,
                    human_size(network.size),
                    match &source {
                        MediaSource::Network(n) => n.url.as_str(),
                        _ => "(非网络源)",
                    }
                );
                self.close_stream_session();
                self.player.engine_note = None;
                self.remote_target = Some(RemotePlayTarget {
                    drive,
                    path,
                    label: label.clone(),
                    size: network.size,
                    resume_at,
                });
                self.open_player(source, label);
                if resume_at > 0.0 {
                    // 这是「链接过期自动重试」的续播：保持 remote_retried=true，
                    // 否则 open_player 会重置标记 → 可恢复错误再次触发重试 → 死循环。
                    self.remote_retried = true;
                }
                self.player.network = Some(network);
                self.stream_token = token;
                // 等首帧后再 seek（网盘流 open 后立即 seek 可能撞上上游链接刷新）
                let seek_to = if resume_at > 0.0 {
                    resume_at
                } else {
                    self.dev.seek_ms.map(|ms| ms as f64 / 1000.0).unwrap_or(0.0)
                };
                self.pending_seek = if seek_to > 0.0 { Some(seek_to) } else { None };
                if resume_at > 0.0 {
                    self.toast(ToastKind::Success, "已重新取链并续播");
                }
            }
            Err(err) => {
                self.player.engine_note = None;
                let readable = readable_playback_error(&err.to_string());
                wp_core::log_error!("播放器", "网盘播放源解析失败 {path}：{readable}");
                self.toast(ToastKind::Error, format!("无法播放网盘文件：{readable}"));
                if flash_on && src_is_baidu {
                    self.player
                        .flash
                        .record_miss("预检未命中或光鸭副本解析失败");
                }
            }
        }
    }

    /// 关闭当前网盘代理流（释放代理会话；磁盘缓存保留）。
    pub fn close_stream_session(&mut self) {
        if let Some(token) = self.stream_token.take() {
            self.stream_proxy.close(&token);
            wp_core::log_info!("播放器", "已关闭代理流会话 token={token}");
        }
        // 会话结束：清空弱网速率采样（下一次远端会话重新累计），避免旧会话速率影响新判定/ETA。
        self.player.reset_rate_sampling();
    }

    /// 用户点击「重试」：丢弃旧代理会话 → 全新 `resolve_playback`（新会话自动重置 fatal）。
    ///
    /// 仅由 [`PlayerAction::RetryRemote`]（UI 按钮）或验收钩子 `WP_AUTO_RETRY_ONCE` 触发，
    /// **不做自动重建**；重试后允许 1 次「链接过期自动续播」（`remote_retried` 复位、由续播逻辑再置位）。
    pub fn retry_remote_playback(&mut self) {
        let Some(target) = self.remote_target.clone() else {
            self.toast(ToastKind::Warn, "没有可重试的网盘播放源（请重新打开文件）");
            return;
        };
        // 丢弃旧会话：fatal 会话已停上游请求，close 释放 token 与预读线程
        self.close_stream_session();
        // 全新会话 = 重置重试/熔断展示状态；续播时由 on_remote_play_resolved 再置 remote_retried=true
        self.remote_retried = false;
        self.proxy_hint_shown = false;
        self.player.proxy_diag = None;
        self.player.fatal_hint = None;
        self.player.error = None;
        self.player.engine_note = Some("正在重新取链（新会话）…".into());
        wp_core::log_info!("播放器", "用户重试：重新解析网盘播放源 {}", target.label);
        self.toast(ToastKind::Info, format!("重试取链：{}", target.label));
        self.start_remote_resolve(
            target.drive,
            target.path,
            target.resume_at,
            Some(target.label),
        );
    }

    /// 应用 `--seek-ms`（验收用；等首帧后再 seek）。
    pub fn follow_dev_seek(&mut self) {
        if let Some(ms) = self.dev.seek_ms {
            if ms > 0 {
                self.pending_seek = Some(ms as f64 / 1000.0);
            }
        }
    }

    /// 本地文件 → 播放器。
    pub fn open_player_local_file(&mut self, path: PathBuf) {
        let label = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.display().to_string());
        self.open_player(MediaSource::Local(path), label);
    }

    /// 演示媒体（`--page player` 截图回归 / 空态「播放演示视频」）。
    ///
    /// 强制走 MockEngine：演示路径是假的，真实引擎会 open 失败；也保证 smoke 截图稳定。
    pub fn open_player_demo(&mut self) {
        self.player.open_demo_source(
            MediaSource::Local(PathBuf::from("/演示/影片/示例影片-4K HDR.mp4")),
            "示例影片-4K HDR.mp4 · 演示媒体".into(),
        );
        self.page = Page::Player;
        self.player.set_fullscreen(false, self.ctx.as_ref());
    }

    /// 启动 AI 生成字幕（真实 ASR：ffmpeg 抽音轨 → wp-ai transcribe → SRT → sub-add）。
    ///
    /// 后台任务处理**整片**，与当前播放位置无关：播放中启动可持续生成并允许超越播放进度，
    /// 直到整片转写完成；也可以暂停/不播放（offline 模式）直接解析本地或当前网盘流源。
    pub fn start_ai_subtitle_generation(&mut self, offline: bool) {
        if !self.player.ai.enabled {
            self.toast(ToastKind::Warn, "请先在 AI 面板开启「启用 AI 功能」");
            return;
        }
        if self.player.ai.gen_running {
            self.toast(ToastKind::Info, "AI 正在生成字幕，请等待当前任务完成");
            return;
        }
        let Some(source) = self.player.source.clone() else {
            self.toast(ToastKind::Warn, "请先打开一个视频/音频，再生成字幕");
            return;
        };
        self.player.ai.autodetect_tools(&self.paths.root);
        // 没有已启用的转写 Provider 时，尝试自动启用配置完整的本地 Whisper。
        let mode_local = self.player.ai.cfg.mode_local();
        let mode_api = self.player.ai.cfg.mode_api();
        let has_transcriber = self.player.ai.cfg.providers.iter().any(|p| {
            p.enabled
                && match p.kind {
                    wp_ai::ProviderKind::LocalWhisper => mode_local,
                    wp_ai::ProviderKind::RemoteOpenAi => mode_api,
                    _ => false,
                }
        });
        if !has_transcriber && mode_local {
            if let Some(p) = self
                .player
                .ai
                .cfg
                .providers
                .iter_mut()
                .find(|p| p.kind == wp_ai::ProviderKind::LocalWhisper)
            {
                let model_ok = !p.model.trim().is_empty()
                    && std::path::Path::new(p.model.trim()).is_file();
                let cli_ok = p
                    .cli_path
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                    || std::env::var("WP_WHISPER_CLI").is_ok();
                if model_ok && cli_ok {
                    p.enabled = true;
                }
            }
        }
        let ai_workdir = ascii_whisper_workdir();
        let mut cfg = self.player.ai.cfg.clone();
        if let Some(p) = cfg
            .providers
            .iter_mut()
            .find(|p| p.kind == wp_ai::ProviderKind::LocalWhisper)
        {
            if let Some(staged) = stage_ascii_whisper_model(&ai_workdir, &p.model) {
                p.model = staged;
            }
        }
        let (registry, warnings) = wp_ai::build_provider_registry(&cfg);
        if registry
            .candidates(wp_ai::AiTaskKind::TranscribeAudio)
            .is_empty()
        {
            let detail = if warnings.is_empty() {
                String::new()
            } else {
                format!("（{}）", warnings.join("；"))
            };
            self.toast(
                ToastKind::Error,
                format!(
                    "没有可用的字幕转写 Provider：请在 AI 面板配置并启用本地 Whisper（whisper-cli + ggml 模型）{detail}；当前模型来源：{}",
                    self.player.ai.cfg.mode_label()
                ),
            );
            return;
        }
        // ── 在线源防抢带宽 ──
        // 整片音频抽取要从网盘把整段视频读一遍（MP4 音视频交错，ffmpeg 无法只取音轨字节）。
        // 若同时播放，会和播放器抢带宽，4K 高码率视频必卡；所以：
        //  * 「随播放生成」/自动生成：播放期间只排队，不读流；播放结束自动开始整片转写；
        //  * 「不播放直接生成」：若正在播放，先暂停再开始，保证不卡播放。
        let is_network = matches!(&source, MediaSource::Network(_));
        let playback_active = matches!(
            self.player.snapshot.state,
            PlayerState::Opening
                | PlayerState::Playing
                | PlayerState::Buffering
                | PlayerState::Seeking
        ) || self.player.playing;
        // 在线视频优先复用播放器已经下载到磁盘的 wp-stream 缓存（稀疏 .data，完整文件布局）；
        // 只对缺失块走网络（4MB Range 并行补齐，带重试），随后本地 ffmpeg 抽音轨。
        // 对 2.9GB 4K60 实测：已缓存 726/741 块，只缺 15 块（60MB）→ 秒级补齐，不抢播放带宽。
        // 播放中若缺口较大（>160MB）仍只排队，播放结束后再补齐，避免卡顿。
        let cache_snapshot = if is_network {
            self.stream_token
                .as_ref()
                .and_then(|t| self.stream_proxy.cache_snapshot(t))
        } else {
            None
        };
        let cache_missing_bytes = cache_snapshot
            .as_ref()
            .map(|s| {
                let total = s.total;
                let chunk = s.chunk_bytes.max(1);
                s.ready
                    .iter()
                    .enumerate()
                    .filter(|(_, ready)| !**ready)
                    .map(|(i, _)| {
                        let start = i as u64 * chunk;
                        if start >= total {
                            0
                        } else {
                            ((i as u64 + 1) * chunk).min(total) - start
                        }
                    })
                    .sum::<u64>()
            })
            .unwrap_or(u64::MAX);
        const CACHE_FAST_MISSING_LIMIT: u64 = 160 * 1024 * 1024;
        let fast_target: Option<(
            Arc<dyn wp_drive::Drive>,
            String,
            wp_stream::CacheSnapshot,
        )> = if is_network
            && (offline
                || !playback_active
                || cache_missing_bytes <= CACHE_FAST_MISSING_LIMIT)
        {
            self.remote_target.as_ref().and_then(|t| {
                let drive = self.slot_by_id(&t.drive).and_then(|s| s.drive.clone())?;
                let snap = cache_snapshot.clone()?;
                Some((drive, t.path.clone(), snap))
            })
        } else {
            None
        };
        let fast_available = fast_target.is_some();
        // 快速路径失败时，是否允许回退到「整片读代理流」。播放中不允许（否则会抢带宽卡顿）。
        let allow_slow_fallback = offline || !playback_active;
        if is_network && playback_active {
            if offline {
                self.player.toggle_play();
                wp_core::log_info!(
                    "AI 字幕",
                    "在线源「不播放直接生成」：已暂停播放，避免整片读取与播放抢带宽"
                );
                self.toast(
                    ToastKind::Info,
                    "已暂停播放并开始整片生成（避免抢带宽卡顿）",
                );
            } else if !fast_available {
                self.player.ai.gen_running = true;
                self.player.ai.gen_deferred = true;
                self.player.ai.gen_progress = 0.0;
                self.player.ai.gen_target = self.player.media_name().to_string();
                self.player.ai.gen_started_at = None;
                self.player.ai.gen_abort = None;
                self.player.ai.gen_audio_path = None;
                self.player.ai.gen_status = "已排队：在线视频整片转写会占用带宽；为避免播放卡顿，将在播放结束后自动开始（也可点「不播放直接生成」立即开始）…".into();
                wp_core::log_info!(
                    "AI 字幕",
                    "在线视频：已排队，播放结束后自动开始整片转写（播放期间不读取视频流，避免抢带宽卡顿）"
                );
                self.toast(
                    ToastKind::Info,
                    "已排队：播放结束后自动生成 AI 字幕（避免抢带宽卡顿）",
                );
                return;
            }
        }
        // 输入源：本地文件直接给 ffmpeg；网盘流用当前本地代理 URL（或带 headers 的直连 URL）。
        let (local_path, url, headers): (Option<PathBuf>, Option<String>, Vec<(String, String)>) =
            match &source {
                MediaSource::Local(p) => (Some(p.clone()), None, Vec::new()),
                MediaSource::Network(n) => (None, Some(n.url.clone()), n.headers.clone()),
                MediaSource::BluRay(_) => {
                    self.toast(ToastKind::Warn, "蓝光 ISO/BDMV 暂不支持 AI 生成字幕，请先选择视频文件");
                    return;
                }
            };
        let fingerprint = match &source {
            MediaSource::Local(p) => {
                let len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                let mtime = std::fs::metadata(p)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                wp_ai::fingerprint_file_metadata(len, mtime)
            }
            MediaSource::Network(n) => {
                wp_ai::fingerprint_bytes(format!("{}:{}:{}", n.display, n.url, n.size).as_bytes())
            }
            MediaSource::BluRay(_) => String::new(),
        };
        let label = self.player.media_name().to_string();
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let safe: String = label
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let out_dir = self.paths.root.join("播放器").join("字幕");
        let _ = std::fs::create_dir_all(&out_dir);
        let out_path = out_dir.join(format!("{}-{}.ai.srt", safe.trim(), stamp));
        let audio_dir = ai_workdir.join("audio");
        let _ = std::fs::create_dir_all(&audio_dir);
        let audio_path = audio_dir.join(format!("asr-{stamp}.wav"));
        let cache_dir = self.paths.cache_dir().join("ai-cache");
        let gen_lang = self.player.ai.gen_lang.clone();
        let whisper_lang = if gen_lang.starts_with("zh") {
            "zh".to_string()
        } else {
            gen_lang.clone()
        };
        let ffmpeg = self.player.ai.ffmpeg_path.clone();
        let Some(rt) = self.rt.clone() else {
            self.toast(ToastKind::Error, "后台任务运行时不可用，无法生成字幕");
            return;
        };
        let tx = self.event_tx.clone();
        let ctx = self.ctx.clone();
        self.player.ai.gen_running = true;
        self.player.ai.gen_deferred = false;
        self.player.ai.gen_progress = 0.0;
        self.player.ai.gen_target = label.clone();
        self.player.ai.gen_started_at = Some(std::time::Instant::now());
        self.player.ai.gen_audio_path = Some(audio_path.clone());
        self.player.ai.gen_status = if fast_available && !offline {
            "AI 正在后台生成字幕（复用播放缓存，仅补齐缺失块；不重下整部视频）…".into()
        } else if offline {
            "AI 正在解析整片生成字幕（不依赖播放）…".into()
        } else {
            "AI 正在后台生成字幕（整片转写，可持续超过播放进度）…".into()
        };
        wp_core::log_info!(
            "AI 字幕",
            "开始 AI 生成字幕：{}（offline={offline}，整片后台转写；whisper 超时={}s，线程={}）",
            label,
            cfg.providers
                .iter()
                .find(|p| p.kind == wp_ai::ProviderKind::LocalWhisper)
                .map(|p| p.timeout_secs)
                .unwrap_or(0),
            cfg.providers
                .iter()
                .find(|p| p.kind == wp_ai::ProviderKind::LocalWhisper)
                .map(|p| p.threads)
                .unwrap_or(0)
        );
        let tx_stage = tx.clone();
        let handle = rt.spawn(async move {
            let result: std::result::Result<String, String> = async {
                let ff = if ffmpeg.trim().is_empty() {
                    "ffmpeg".to_string()
                } else {
                    ffmpeg.clone()
                };
                let mut used_fast = false;
                if let Some((drive, remote_path, snapshot)) = fast_target {
                    match ai_cache::extract_audio_via_cache(
                        drive,
                        &remote_path,
                        snapshot.clone(),
                        &ff,
                        &audio_path,
                        &tx_stage,
                    )
                    .await
                    {
                        Ok(()) => {
                            used_fast = true;
                            wp_core::log_info!(
                                "AI 字幕",
                                "在线缓存直取完成：复用播放缓存并补齐缺口（总 {} MB），本地抽取音轨完成",
                                snapshot.total / (1024 * 1024)
                            );
                        }
                        Err(e) => {
                            wp_core::log_warn!(
                                "AI 字幕",
                                "在线缓存直取失败：{e}（allow_slow_fallback={allow_slow_fallback}）"
                            );
                            if !allow_slow_fallback {
                                return Err(format!(
                                    "在线视频缓存直取失败：{e}；为避免抢播放带宽已停止。请暂停播放后点「不播放直接生成」重试"
                                ));
                            }
                        }
                    }
                }
                if !used_fast {
                    if let Some(p) = &local_path {
                        let opts = wp_ai::FfmpegOptions {
                            cli_path: ff.clone(),
                            timeout: std::time::Duration::from_secs(3600),
                            extra_args: Vec::new(),
                        };
                        wp_ai::extract_audio_ffmpeg_with(&opts, p, &audio_path)
                            .await
                            .map_err(|e| format!("ffmpeg 提取音轨失败：{e}"))?;
                    } else {
                        let u = url.clone().unwrap_or_default();
                        extract_audio_url(&ff, &u, &headers, &audio_path).await?;
                    }
                }
                let wav_secs = std::fs::metadata(&audio_path)
                    .map(|m| m.len() / 32_000)
                    .unwrap_or(0);
                let _ = tx_stage.send(Event::AiSubtitleStage(if wav_secs > 0 {
                    format!(
                        "音轨提取完成（约 {}:{:02}），正在本地识别语音…",
                        (wav_secs / 60).max(1),
                        wav_secs % 60
                    )
                } else {
                    "音轨提取完成，正在本地识别语音…".to_string()
                }));
                let cache = wp_ai::AiCache::new(&cache_dir);
                let outcome = wp_ai::transcribe_file_to_subtitle(
                    &registry,
                    &cache,
                    &fingerprint,
                    &audio_path,
                    &whisper_lang,
                )
                .await;
                let _ = tokio::fs::remove_file(&audio_path).await;
                if outcome.doc.is_empty() {
                    let detail = if outcome.errors.is_empty() {
                        "未识别到语音内容".to_string()
                    } else {
                        outcome.errors.join("；")
                    };
                    return Err(format!("AI 字幕生成失败：{detail}"));
                }
                let mut doc = outcome.doc;
                // 默认简体中文：whisper 的 zh 输出可能是繁体，统一用 zhconv 转为目标字形。
                if gen_lang == "zh-CN" || gen_lang == "zh-TW" {
                    let target = if gen_lang == "zh-CN" {
                        zhconv::Variant::ZhCN
                    } else {
                        zhconv::Variant::ZhTW
                    };
                    for cue in &mut doc.cues {
                        cue.text = zhconv::zhconv(&cue.text, target);
                    }
                }
                let srt = wp_subtitle::build_srt(&doc);
                tokio::fs::write(&out_path, srt)
                    .await
                    .map_err(|e| format!("写入字幕文件失败：{e}"))?;
                Ok(out_path.to_string_lossy().to_string())
            }
            .await;
            let _ = tx.send(Event::AiSubtitleDone { result });
            if let Some(ctx) = ctx {
                ctx.request_repaint();
            }
        });
        self.player.ai.gen_abort = Some(handle.abort_handle());
    }

    /// AI 生成字幕后台任务完成：成功则注入播放器并自动切换到该字幕轨。
    pub fn on_ai_subtitle_done(&mut self, result: std::result::Result<String, String>) {
        self.player.ai.gen_running = false;
        self.player.ai.gen_deferred = false;
        self.player.ai.gen_abort = None;
        self.player.ai.gen_started_at = None;
        self.player.ai.gen_audio_path = None;
        match result {
            Ok(path) => {
                self.player.ai.gen_progress = 1.0;
                if !self.player.ai.enabled {
                    self.player.ai.gen_status = "AI 已关闭，已丢弃生成结果".into();
                } else if !self.player.ai.gen_target.is_empty()
                    && self.player.ai.gen_target != self.player.media_name()
                {
                    self.player.ai.gen_status =
                        format!("字幕已生成（当前媒体已切换，未自动加载）：{path}");
                    wp_core::log_info!("AI 字幕", "生成完成但当前媒体已切换，未注入：{path}");
                } else {
                    self.player.ai.gen_status = format!("字幕已生成并加载：{path}");
                    wp_core::log_info!("AI 字幕", "生成完成：{path}");
                    self.toast(ToastKind::Success, format!("AI 字幕已生成：{path}"));
                    self.player.send(PlayerCommand::AddSubtitleFile {
                        path: PathBuf::from(&path),
                        select: true,
                    });
                }
            }
            Err(e) => {
                self.player.ai.gen_status = format!("生成失败：{e}");
                self.toast(ToastKind::Error, format!("AI 生成字幕失败：{e}"));
            }
        }
        self.release_ai_stream_if_ended();
    }

    /// 播放结束但 AI 生成仍在读取网盘代理流时，延后关闭代理流（否则 ffmpeg 会被中断）。
    fn release_ai_stream_if_ended(&mut self) {
        if !self.player.ai.gen_running
            && matches!(
                self.player.snapshot.state,
                PlayerState::Ended | PlayerState::Idle | PlayerState::Error
            )
        {
            self.close_stream_session();
        }
    }

    /// 取消正在运行的 AI 字幕生成：abort 后台任务（ffmpeg/whisper 子进程随 future 被 kill），
    /// 清理临时 wav，并在播放已结束时释放代理流。
    pub fn cancel_ai_subtitle_generation(&mut self, announce: bool) {
        let was_running = self.player.ai.gen_running;
        if let Some(h) = self.player.ai.gen_abort.take() {
            h.abort();
        }
        if let Some(p) = self.player.ai.gen_audio_path.take() {
            let _ = std::fs::remove_file(p);
        }
        self.player.ai.gen_running = false;
        self.player.ai.gen_deferred = false;
        self.player.ai.gen_started_at = None;
        self.player.ai.gen_progress = 0.0;
        self.player.ai.gen_target.clear();
        if was_running {
            self.player.ai.gen_status = "已取消 AI 字幕生成".into();
            wp_core::log_info!("AI 字幕", "用户取消后台生成");
            if announce {
                self.toast(ToastKind::Info, "已取消 AI 字幕生成");
            }
        }
        self.release_ai_stream_if_ended();
    }

    /// 打开独立播放窗口（VLC 风格；共享同一 `player` 引擎/渲染桥，不复制第二路播放）。
    pub fn open_independent_window(&mut self) {
        if let Some(win) = &self.player_window {
            // 已经打开：把独立窗口唤到前台
            if let Some(ctx) = &self.ctx {
                ctx.send_viewport_cmd_to(win.viewport, egui::ViewportCommand::Focus);
            }
            return;
        }
        // 独立窗口是第二 viewport；主窗口若在伪全屏先退回窗口模式，避免两个全屏抢占
        if self.player.fullscreen {
            self.player.set_fullscreen(false, self.ctx.as_ref());
        }
        let monitor = self
            .ctx
            .as_ref()
            .and_then(|ctx| ctx.input(|i| i.viewport().monitor_size));
        self.player_window = Some(PlayerWindowState::new(monitor));
        wp_core::log_info!(
            "播放器",
            "已打开独立播放窗口（共享当前播放，不重复取链/解码）"
        );
    }

    /// 关闭独立播放窗口（媒体继续在主窗口播放）。
    pub fn close_independent_window(&mut self) {
        if let Some(win) = self.player_window.take() {
            if let Some(ctx) = &self.ctx {
                ctx.send_viewport_cmd_to(win.viewport, egui::ViewportCommand::Close);
            }
            wp_core::log_info!("播放器", "已关闭独立播放窗口，收回主窗口播放");
        }
    }

    /// 每帧展示独立播放窗口（immediate viewport）。窗口内共享 `self.player`。
    pub fn show_independent_player_window(&mut self, ctx: &egui::Context) {
        let Some(mut state) = self.player_window.clone() else {
            return;
        };
        let title = {
            let name = self.player.media_name();
            if name.is_empty() {
                "独立播放 · 网盘管理".to_string()
            } else {
                format!("{name} - 独立播放")
            }
        };
        let mut builder = egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size(state.initial_size)
            .with_min_inner_size([960.0, 600.0])
            .with_app_id("wangpan-v10-player");
        if state.fullscreen {
            builder = builder.with_fullscreen(true);
        }
        ctx.show_viewport_immediate(state.viewport, builder, |ui, _class| {
            // 用户点了窗口关闭按钮：只关独立窗口，媒体保持在主窗口继续播放
            if ui.ctx().input(|i| i.viewport().close_requested()) {
                self.player_window = None;
                wp_core::log_info!("播放器", "独立播放窗口被关闭，收回主窗口播放");
                return;
            }
            self.draw_independent_player_window(ui, &mut state);
        });
        if self.player_window.is_some() {
            // 回写窗口内修改的 fullscreen/chrome 状态
            self.player_window = Some(state);
        }
    }

    fn draw_independent_player_window(&mut self, ui: &mut Ui, state: &mut PlayerWindowState) {
        let ctx = ui.ctx().clone();
        let t = self.theme;
        let mut actions: Vec<PlayerAction> = Vec::new();

        // 快捷键只消费当前 viewport 的输入；全屏空态（停止后）仍要能用 Esc/F 退出全屏。
        if (self.player.has_media() || state.fullscreen) && !ctx.egui_wants_keyboard_input() {
            actions.extend(self.player.handle_keys_with(&ctx, state.fullscreen));
        }
        if state.fullscreen && self.player.has_media() {
            update_fullscreen_hover(&mut state.chrome, &ctx);
        }
        let auto_hidden =
            state.fullscreen && self.player.has_media() && state.chrome.auto_hidden();
        if state.fullscreen && self.player.has_media() {
            ctx.send_viewport_cmd_to(
                state.viewport,
                egui::ViewportCommand::CursorVisible(!auto_hidden),
            );
        }
        let header_visible = if state.fullscreen {
            !auto_hidden && (state.chrome.fs_header || state.chrome.hover_header)
        } else {
            state.chrome.header
        };
        let controls_visible = if state.fullscreen {
            !auto_hidden && state.chrome.fs_controls
        } else {
            state.chrome.controls
        };
        let side_visible = if state.fullscreen {
            !auto_hidden && state.chrome.fs_panel
        } else {
            state.chrome.side_panel
        };
        let has_media = self.player.has_media();

        if !state.fullscreen && header_visible {
            egui::Panel::top("indep_player_top")
                .frame(
                    egui::Frame::NONE
                        .fill(t.nav_bg)
                        .inner_margin(egui::Margin::symmetric(8, 4)),
                )
                .show(ui, |ui| {
                    independent_header_ui(ui, &self.player, &t, state, &mut actions);
                });
        }

        if !state.fullscreen {
            if !has_media {
                show_empty_state(&self.player, ui, &t, &mut actions);
            } else {
                let bounds = ui.available_rect_before_wrap();
                let stage_origin = bounds.min;
                if side_visible {
                    let panel_w = side_panel_width(bounds.width());
                    let stage_rect = egui::Rect::from_min_size(
                        bounds.min,
                        Vec2::new(
                            (bounds.width() - panel_w - 8.0).max(220.0),
                            bounds.height(),
                        ),
                    );
                    let panel_rect = egui::Rect::from_min_size(
                        egui::pos2(bounds.right() - panel_w, bounds.top()),
                        Vec2::new(panel_w, bounds.height()),
                    );
                    let mut stage_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(stage_rect)
                            .layout(Layout::top_down(Align::Min)),
                    );
                    let clip = stage_ui.clip_rect().intersect(stage_rect);
                    stage_ui.set_clip_rect(clip);
                    show_stage(
                        &self.player,
                        &mut stage_ui,
                        &t,
                        &mut actions,
                        false,
                        controls_visible,
                    );
                    let mut panel_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(panel_rect)
                            .layout(Layout::top_down(Align::Min)),
                    );
                    let clip = panel_ui.clip_rect().intersect(panel_rect);
                    panel_ui.set_clip_rect(clip);
                    show_side_panel(&mut self.player, &mut panel_ui, &t, &mut actions);
                } else {
                    let mut stage_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(bounds)
                            .layout(Layout::top_down(Align::Min)),
                    );
                    let clip = stage_ui.clip_rect().intersect(bounds);
                    stage_ui.set_clip_rect(clip);
                    show_stage(
                        &self.player,
                        &mut stage_ui,
                        &t,
                        &mut actions,
                        false,
                        controls_visible,
                    );
                }
                ui.advance_cursor_after_rect(bounds);
                if !header_visible {
                    floating_independent_menu(
                        &ctx,
                        &t,
                        &self.player,
                        state,
                        &mut actions,
                        egui::pos2(stage_origin.x + 10.0, stage_origin.y + 10.0),
                    );
                }
            }
        } else if !has_media {
            show_empty_state(&self.player, ui, &t, &mut actions);
        } else {
            let screen = ctx.content_rect();
            let panel_w = side_panel_width(screen.width());
            let other_w = if side_visible { panel_w + 12.0 } else { 0.0 };
            let available = ui.available_size();
            ui.allocate_ui_with_layout(available, Layout::top_down(Align::Min), |ui| {
                show_stage(&self.player, ui, &t, &mut actions, true, false);
            });
            if controls_visible {
                fs_controls_overlay(
                    &self.player,
                    &ctx,
                    &t,
                    &mut actions,
                    (screen.width() - 16.0 - other_w).max(320.0),
                );
            }
            if side_visible {
                fs_side_panel_overlay(
                    &mut self.player,
                    &ctx,
                    &t,
                    &mut actions,
                    panel_w,
                    (screen.height() - 16.0).max(240.0),
                );
            }
            if header_visible {
                egui::Area::new(egui::Id::unique("indep_fs_header"))
                    .order(egui::Order::Foreground)
                    .anchor(egui::Align2::LEFT_TOP, egui::vec2(8.0, 8.0))
                    .show(&ctx, |ui| {
                        ui.set_width((screen.width() - 16.0 - other_w).max(360.0));
                        egui::Frame::NONE
                            .fill(Color32::from_rgba_unmultiplied(16, 18, 26, 235))
                            .stroke(egui::Stroke::new(1.0, t.border))
                            .corner_radius(theme::radius(8))
                            .inner_margin(egui::Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                independent_header_ui(ui, &self.player, &t, state, &mut actions);
                            });
                    });
            }
            if !header_visible && !auto_hidden {
                floating_independent_menu(
                    &ctx,
                    &t,
                    &self.player,
                    state,
                    &mut actions,
                    egui::pos2(screen.left() + 10.0, screen.top() + 10.0),
                );
            }
            if !side_visible && !auto_hidden {
                fs_panel_handle(&ctx, &t, &mut actions);
            }
        }

        if state.fullscreen && !has_media {
            // 停止后全屏空态：给一个可见的「退出全屏」入口（Esc / F 也可）。
            egui::Area::new(egui::Id::unique("indep_fs_empty_exit"))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::LEFT_TOP, egui::vec2(12.0, 10.0))
                .show(&ctx, |ui| {
                    if widgets::secondary_button(ui, &t, "⛶ 退出全屏（Esc）").clicked() {
                        actions.push(PlayerAction::ExitFullscreen);
                    }
                });
        }

        // 独立窗口自己的 UI 动作：顶栏/底栏/全屏作用于独立窗口；其余交给 App 统一处理。
        let viewport = state.viewport;
        for action in actions {
            match action {
                PlayerAction::ToggleFullscreen => {
                    state.fullscreen = !state.fullscreen;
                    ctx.send_viewport_cmd_to(
                        viewport,
                        egui::ViewportCommand::Fullscreen(state.fullscreen),
                    );
                    if state.fullscreen {
                        state.chrome.last_activity = Some(Instant::now());
                    } else {
                        state.chrome.last_activity = None;
                        ctx.send_viewport_cmd_to(
                            viewport,
                            egui::ViewportCommand::CursorVisible(true),
                        );
                    }
                }
                PlayerAction::ExitFullscreen => {
                    if state.fullscreen {
                        state.fullscreen = false;
                        state.chrome.last_activity = None;
                        ctx.send_viewport_cmd_to(viewport, egui::ViewportCommand::Fullscreen(false));
                        ctx.send_viewport_cmd_to(
                            viewport,
                            egui::ViewportCommand::CursorVisible(true),
                        );
                    }
                }
                PlayerAction::ToggleHeader => {
                    if state.fullscreen {
                        state.chrome.fs_header = !state.chrome.fs_header;
                    } else {
                        state.chrome.header = !state.chrome.header;
                    }
                }
                PlayerAction::ToggleControls => {
                    if state.fullscreen {
                        state.chrome.fs_controls = !state.chrome.fs_controls;
                    } else {
                        state.chrome.controls = !state.chrome.controls;
                    }
                }
                PlayerAction::ToggleSidePanel => {
                    if state.fullscreen {
                        state.chrome.fs_panel = !state.chrome.fs_panel;
                    } else {
                        state.chrome.side_panel = !state.chrome.side_panel;
                    }
                }
                PlayerAction::SwitchPanel(panel) => {
                    // VLC 式窗口里点「字幕/弹幕/AI」面板按钮 → 直接展开右侧面板
                    self.player.panel = panel;
                    if state.fullscreen {
                        state.chrome.fs_panel = true;
                    } else {
                        state.chrome.side_panel = true;
                    }
                }
                PlayerAction::ToggleLeftNav => {} // 独立窗口没有左侧应用导航
                PlayerAction::CloseIndependent => self.close_independent_window(),
                other => self.apply_player_action(other),
            }
        }
    }

    /// 播放网盘页当前选中的媒体文件。
    pub fn open_selected_media(&mut self) {
        let entries = self.selected_entries();
        if let Some(entry) = entries.iter().find(|e| !e.is_dir && is_media_file(&e.name)) {
            self.open_player_remote_entry(entry);
            return;
        }
        if entries.is_empty() {
            self.toast(
                ToastKind::Warn,
                "请先在「网盘」页选中一个视频/音频文件（或直接双击文件播放）",
            );
        } else {
            self.toast(ToastKind::Warn, "选中的条目里没有可播放的视频/音频文件");
        }
    }

    /// 打开内置本地文件选择器（播放媒体）。
    pub fn open_local_media_picker(&mut self) {
        self.open_file_picker(false);
        if let Some(picker) = &mut self.file_picker {
            picker.purpose = FilePickerPurpose::PlayMedia;
        }
    }

    /// 打开内置本地文件选择器（选择外挂字幕）。
    pub fn open_subtitle_picker(&mut self) {
        self.open_file_picker(false);
        if let Some(picker) = &mut self.file_picker {
            picker.purpose = FilePickerPurpose::SubtitleFile;
        }
    }

    /// 引擎事件入口（`Event::Player` 转发到这里；错误类事件额外 toast）。
    ///
    /// 网盘播放中遇到可恢复错误（链接过期/热换失败）→ 自动重新取链并续播一次。
    pub fn on_player_event(&mut self, ev: PlayerEvent) {
        let mut retry: Option<(String, String, String, f64)> = None;
        match &ev {
            PlayerEvent::Error {
                message,
                recoverable,
            } => {
                wp_core::log_warn!(
                    "播放器",
                    "PlayerEvent::Error：{message}（recoverable={recoverable}）"
                );
                let readable = readable_playback_error(message);
                // 上游已熔断（权限类永久错误）：不要再重试取链，直接展示熔断原因
                if let Some((reason, fails)) = self.player.fatal_hint.clone() {
                    self.toast(
                        ToastKind::Error,
                        format!(
                            "网盘流上游熔断：{reason}（连续失败 {fails} 块），请换文件或重新登录"
                        ),
                    );
                } else if *recoverable && !self.remote_retried {
                    if let Some(target) = self.remote_target.clone() {
                        self.remote_retried = true;
                        wp_core::log_warn!(
                            "播放器",
                            "网盘播放可恢复错误，重新取链：{}（{}）",
                            target.label,
                            human_size(target.size)
                        );
                        retry = Some((
                            target.drive,
                            target.path,
                            target.label,
                            self.player.position.max(target.resume_at),
                        ));
                        self.toast(ToastKind::Warn, "播放链接可能过期，正在重新取链并续播…");
                    }
                }
                if retry.is_none() {
                    let tail = if *recoverable {
                        "（可恢复：已重试或无网盘源）"
                    } else {
                        "（不可恢复）"
                    };
                    self.toast(ToastKind::Error, format!("播放器错误：{readable}{tail}"));
                }
            }
            PlayerEvent::FirstFrame => {
                // 首帧就绪后再 seek：规避网盘流/代理刚建立时的竞态
                if let Some(target) = self.pending_seek.take() {
                    wp_core::log_info!("播放器", "首帧就绪，seek 到 {:.1}s", target);
                    self.player.seek_absolute(target);
                }
            }
            PlayerEvent::EndOfFile => {
                if self.player.ai.gen_running {
                    // 在线视频看到结尾时通常整片转写仍在进行；ffmpeg 可能还在通过本地代理
                    // 读取音轨，此刻关流会直接让转写失败。延后到生成完成/取消/关闭媒体时再关。
                    wp_core::log_info!(
                        "AI 字幕",
                        "播放结束但 AI 字幕生成仍在读取网盘流，暂不关闭代理流（完成后自动关闭）"
                    );
                } else {
                    self.close_stream_session();
                }
                self.toast(ToastKind::Info, "播放结束".to_string());
            }
            _ => {}
        }
        match &ev {
            PlayerEvent::StateChanged(state) => {
                wp_core::log_info!(
                    "播放器",
                    "状态：{state:?}（position={:.2}s）",
                    self.player.position
                );
            }
            PlayerEvent::Opened { duration_secs, .. } => {
                wp_core::log_info!("播放器", "媒体已打开：时长={duration_secs:?}s");
            }
            PlayerEvent::FirstFrame => {
                wp_core::log_info!("播放器", "首帧已渲染");
                // 冷起播 bootstrap 验证：首帧时打印代理 stats（仅 WP_PLAYER_DIAG=1）
                if std::env::var("WP_PLAYER_DIAG").is_ok() {
                    if let Some(token) = self.stream_token.as_ref() {
                        if let Some(stats) = self.stream_proxy.stats(token) {
                            println!("PLAYER_FIRST_FRAME_STATS {stats:?}");
                        }
                    }
                }
            }
            PlayerEvent::Buffering(pct) => wp_core::log_info!("播放器", "缓冲 {pct}%"),
            _ => {}
        }
        let opened_without_subtitle = matches!(
            &ev,
            PlayerEvent::Opened { tracks, .. }
                if !tracks.iter().any(|t| t.kind == Some(TrackKind::Subtitle))
        );
        self.player.on_event(ev);
        // 在线视频的 AI 字幕任务在播放期间只排队；播放结束自动开始整片转写
        // （此时代理流仍保持打开，见上方 EndOfFile 分支）。
        if self.player.ai.gen_deferred && self.player.ai.gen_running {
            if matches!(self.player.snapshot.state, PlayerState::Ended) {
                self.player.ai.gen_deferred = false;
                self.player.ai.gen_running = false;
                self.player.ai.gen_abort = None;
                self.player.ai.gen_started_at = None;
                self.player.ai.gen_audio_path = None;
                self.player.ai.gen_status.clear();
                wp_core::log_info!(
                    "AI 字幕",
                    "播放结束：开始已排队的整片转写（代理流暂保持到生成结束）"
                );
                self.toast(ToastKind::Info, "播放结束：开始生成 AI 字幕");
                self.start_ai_subtitle_generation(false);
            } else if matches!(self.player.snapshot.state, PlayerState::Error) {
                self.cancel_ai_subtitle_generation(false);
            }
        }
        if opened_without_subtitle
            && self.player.ai.enabled
            && self.player.ai.auto_generate
            && !self.player.ai.gen_running
        {
            self.start_ai_subtitle_generation(false);
        }
        if let Some((drive, path, label, resume)) = retry {
            self.start_remote_resolve(drive, path, resume, Some(label));
        }
    }

    /// 应用一批播放器 UI 动作（页面/快捷键统一出口）。
    /// task-29：百度非会员等链路的实测带宽远低于视频码率时，在线“边下边播”物理上不可能流畅；
    /// 自动暂停在线播放，交给 wp-stream 继续后台缓存整个文件（prefetch_all），缓存完整后
    /// 自动切换到本地缓存文件播放（离线同款流畅）；不改变任何会员/券/限速绕过逻辑。
    /// 每帧同步秒传加速面板：开关镜像、已登录百度账号、全部已登录目的地（含是否支持 MD5 秒传）。
    /// 只做展示/候选刷新，不发起任何网络请求；支持 MD5+size 的实例会在点播预检时依次尝试。
    pub fn sync_flash_ui(&mut self) {
        self.player.flash.enabled = self.cfg.download.flash_precheck;
        self.player.flash.baidu_accounts = self
            .drives
            .iter()
            .filter(|s| s.kind() == DriveKind::Baidu && s.drive.is_some())
            .map(|s| s.display().to_string())
            .collect();
        let mut destinations = Vec::new();
        for s in &self.drives {
            if matches!(s.kind(), DriveKind::Local | DriveKind::Fake) {
                continue;
            }
            let Some(d) = s.drive.as_ref() else { continue };
            let supported = d.flash_import_supported();
            let note = if supported {
                "支持 MD5+size 秒传".to_string()
            } else if s.kind() == DriveKind::Quark {
                "需 MD5+SHA1，暂不能仅 MD5 预检".to_string()
            } else if s.kind() == DriveKind::Baidu {
                "rapidupload 需额外 256KiB 数据，暂不能仅 MD5 预检".to_string()
            } else {
                "需其他哈希/额外数据，暂不能仅 MD5 预检".to_string()
            };
            destinations.push(flash_panel::FlashTarget {
                name: s.display().to_string(),
                supported,
                note,
            });
        }
        self.player.flash.destinations = destinations;
        // 启动/外部设置切换时同步文案；不覆盖“正在预检/命中/未命中”等运行态结果。
        if self.player.flash.enabled
            && (self.player.flash.status.starts_with("未启用")
                || self.player.flash.status.starts_with("已关闭"))
        {
            self.player.flash.status = "已开启：播放 ≥16MiB 百度视频时，将依次询问所有已登录且支持 MD5 秒传的目标盘（当前支持光鸭）；命中则 0 字节导入并改播其副本，未命中/首次失败回退百度。".into();
        }
    }

    pub fn check_proxy_cache_wait(&mut self) {
        // 每帧记录最近窗口实测下载速率（即使尚未进入 cache_wait）：既能识别「开头突发/券到期后
        // 真实降速」，也供 tick 的带宽不足提示复用。app.rs 在本函数**之后**才刷新 proxy_diag，
        // 因此这里读到的是上一帧的 downloaded（滞后一帧，对 8s 窗口判定无影响）。
        let Some(token) = self.stream_token.clone() else {
            self.player.cache_recent_bps = None;
            self.player.cache_rate_samples.clear();
            return;
        };
        let now = Instant::now();
        let (downloaded, avg_bps, buffered) = match self.player.proxy_diag.as_ref() {
            Some(d) => (d.downloaded, d.bitrate_bps, d.buffered),
            None => (0, 0.0, 0),
        };
        let measured_bps = self.player.update_recent_rate_sample(now, downloaded);
        let has_downloaded = downloaded > 0 || avg_bps > 0.0;
        let (net_size, content_bps) = match self.player.network.as_ref() {
            Some(n) if !n.is_hls() && n.size > 0 && self.player.duration > 1.0 => {
                (n.size, n.size as f64 * 8.0 / self.player.duration)
            }
            // HLS 直连（无代理缓存）、大小/时长未知：不进入整片缓存流程。
            _ => return,
        };
        if !self.player.cache_wait
            && cache_wait_due(
                content_bps,
                measured_bps,
                has_downloaded,
                self.player.proxy_bandwidth_hint,
            )
        {
            self.player.cache_wait = true;
            self.player.cache_wait_total = net_size;
            self.player.cache_wait_buffered = buffered;
            // ETA 以「进入等待后的新增落盘字节 / 等待时长」估算（块粒度计数下短窗口速率不可靠）。
            self.player.cache_wait_started_at = Some(now);
            self.player.cache_wait_start_bytes = buffered;
            let resume_from = self.player.position;
            let _ = self.player.send(PlayerCommand::Pause);
            wp_core::log_info!(
                "播放器",
                "弱网码率差过大（实测 {:.2} Mbps vs 视频 {:.2} Mbps，阈值 <{:.0}%）：已暂停在线播放（当前 {:.1}s），后台缓存整文件，完成后自动从当前进度本地播放",
                measured_bps / 1e6,
                content_bps / 1e6,
                CACHE_WAIT_RATIO * 100.0,
                resume_from
            );
        }
        if !self.player.cache_wait {
            return;
        }
        let Some(snap) = self.stream_proxy.cache_snapshot(&token) else {
            return;
        };
        let total_chunks = snap.ready.len();
        let ready_chunks = snap.ready.iter().filter(|x| **x).count();
        self.player.cache_wait_total = snap.total;
        self.player.cache_wait_buffered =
            cache_wait_buffered_bytes(snap.total, snap.chunk_bytes, ready_chunks);
        if total_chunks == 0 || ready_chunks != total_chunks || snap.total == 0 {
            return;
        }
        // 全部块 Ready 且缓存文件长度等于总字节才切本地（避免播出稀疏空洞/半截文件）。
        let data_path = snap.data_path.clone();
        let data_ok = std::fs::metadata(&data_path)
            .map(|m| m.is_file() && m.len() == snap.total)
            .unwrap_or(false);
        if !data_ok {
            wp_core::log_warn!(
                "播放器",
                "后台缓存块已全部就绪，但缓存文件缺失/大小不符（{}，期望 {} 字节），暂不切换本地播放",
                data_path.display(),
                snap.total
            );
            return;
        }
        // 缓存完成：关闭在线代理会话 → 切到本地缓存文件；保留原显示名、当前播放进度与全屏状态。
        // （不能直接用 open_player_local_file：它按文件名生成 label，会显示成 `<hash>-<size>-名.mp4.data`，
        //  且 position 归 0；这里改走带 label 的 open_player，并在首帧后用 pending_seek 续播。）
        let resume_at = self.player.position;
        let was_fullscreen = self.player.fullscreen;
        let orig_label = self.player.source_label.trim().to_string();
        let label = if orig_label.is_empty() {
            "本地缓存".to_string()
        } else {
            format!("{orig_label} · 本地缓存")
        };
        self.player.cache_wait = false;
        self.close_stream_session();
        self.remote_target = None;
        self.remote_retried = false;
        self.proxy_hint_shown = false;
        wp_core::log_info!(
            "播放器",
            "后台缓存完成（{} 字节，{} 块），自动切换到本地缓存播放：{}（从 {:.1}s 续播，fullscreen={}）",
            snap.total,
            total_chunks,
            data_path.display(),
            resume_at,
            was_fullscreen
        );
        // 若 AI 字幕只是排队（gen_deferred）：同步排队目标为「原名 · 本地缓存」，
        // 否则 open_player 会因 label 变化把已排队的字幕任务 cancel 掉（B14）。
        if self.player.ai.gen_deferred {
            self.player.ai.gen_target = label.clone();
        }
        self.open_player(MediaSource::Local(data_path), label);
        if self.player.error.is_none() && self.player.media_open {
            self.pending_seek = if resume_at > 0.5 { Some(resume_at) } else { None };
            if was_fullscreen {
                self.player.set_fullscreen(true, self.ctx.as_ref());
            }
        } else {
            self.pending_seek = None;
        }
    }

    pub fn apply_player_actions(&mut self, actions: Vec<PlayerAction>) {
        for action in actions {
            self.apply_player_action(action);
        }
    }

    fn apply_player_action(&mut self, action: PlayerAction) {
        match action {
            PlayerAction::TogglePlay => {
                if self.player.cache_wait {
                    // 弱网缓存等待期间保持暂停（不恢复边下边播与 4 路整片预读抢带宽）；
                    // 文案承诺「已暂停在线播放、完成后自动本地播放」，这里不能悄悄改成在线播放。
                    let pct = cache_wait_percent(
                        self.player.cache_wait_buffered,
                        self.player.cache_wait_total,
                    );
                    self.toast(
                        ToastKind::Info,
                        format!(
                            "正在后台整片缓存（{pct:.0}%），完成后自动从当前进度本地播放；点「停止」可取消"
                        ),
                    );
                } else {
                    self.player.toggle_play();
                }
            }
            PlayerAction::Stop => {
                let _ = self.player.send(PlayerCommand::Stop);
                self.player.stop_clear();
                self.close_stream_session();
                self.remote_target = None;
                self.remote_retried = false;
            }
            PlayerAction::SeekRelative(delta) => self.player.seek_relative(delta),
            PlayerAction::SeekAbsolute(target) => self.player.seek_absolute(target),
            PlayerAction::Command(cmd) => self.player.send(cmd),
            PlayerAction::ToggleFullscreen => {
                let on = !self.player.fullscreen;
                self.player.set_fullscreen(on, self.ctx.as_ref());
            }
            PlayerAction::ExitFullscreen => self.player.set_fullscreen(false, self.ctx.as_ref()),
            PlayerAction::ToggleHeader => {
                if self.player.fullscreen {
                    self.player.chrome.fs_header = !self.player.chrome.fs_header;
                } else {
                    self.player.chrome.header = !self.player.chrome.header;
                }
            }
            PlayerAction::ToggleControls => {
                if self.player.fullscreen {
                    self.player.chrome.fs_controls = !self.player.chrome.fs_controls;
                } else {
                    self.player.chrome.controls = !self.player.chrome.controls;
                }
            }
            PlayerAction::ToggleSidePanel => {
                if self.player.fullscreen {
                    self.player.chrome.fs_panel = !self.player.chrome.fs_panel;
                } else {
                    self.player.chrome.side_panel = !self.player.chrome.side_panel;
                }
            }
            PlayerAction::ToggleLeftNav => {
                self.player.chrome.left_nav = !self.player.chrome.left_nav;
            }
            PlayerAction::SetAiEnabled(on) => {
                if !on {
                    // set_enabled(false) 会 abort 生成任务并清理临时 wav
                    self.player.ai.set_enabled(false);
                    self.player.ai.gen_abort = None;
                    self.player.ai.gen_started_at = None;
                    self.release_ai_stream_if_ended();
                } else {
                    self.player.ai.set_enabled(true);
                }
            }
            PlayerAction::AiGenerateSubtitles { offline } => {
                self.start_ai_subtitle_generation(offline)
            }
            PlayerAction::CancelAiSubtitles => self.cancel_ai_subtitle_generation(true),
            PlayerAction::OpenIndependent => self.open_independent_window(),
            PlayerAction::CloseIndependent => self.close_independent_window(),
            PlayerAction::ToggleSubtitle => {
                let turning_on = !self.player.subtitle.enabled;
                let has_subtitle_track = self.player.subtitle.selected.is_some()
                    || self
                        .player
                        .snapshot
                        .tracks
                        .iter()
                        .any(|tr| tr.kind == Some(TrackKind::Subtitle));
                if turning_on && !has_subtitle_track {
                    // 当前视频没有字幕：不启用、不臆造字幕，只短暂气泡提示（toast 会自动消失）。
                    self.toast(ToastKind::Info, "当前视频没有字幕");
                } else {
                    let cmd = self.player.subtitle.toggle_command();
                    self.player.send(cmd);
                }
            }
            PlayerAction::ToggleDanmaku => {
                self.player.danmaku.enabled = !self.player.danmaku.enabled;
            }
            PlayerAction::SetFlashPrecheck(on) => {
                self.player.flash.enabled = on;
                self.player.flash.status = if on {
                    "已开启：播放 ≥16MiB 的百度视频时将依次查所有已登录且支持 MD5 秒传的目标盘（当前支持光鸭）；命中则 0 字节导入并改播其副本，未命中/首次失败回退百度。".into()
                } else {
                    "已关闭：视频播放不做秒传预检，走原百度链路。".into()
                };
                if self.cfg.download.flash_precheck != on {
                    self.cfg.download.flash_precheck = on;
                    self.save_config();
                    wp_core::log_info!("播放器", "秒传加速开关：{}", if on { "开" } else { "关" });
                    self.toast(
                        ToastKind::Info,
                        if on {
                            "已开启视频播放秒传加速（百度→已登录且支持秒传的网盘，实验）"
                        } else {
                            "已关闭视频播放秒传加速"
                        },
                    );
                }
            }
            PlayerAction::Screenshot => self.player_screenshot(),
            PlayerAction::OpenLocalFile => self.open_local_media_picker(),
            PlayerAction::OpenSelectedRemote => self.open_selected_media(),
            PlayerAction::OpenDemo => self.open_player_demo(),
            PlayerAction::RetryRemote => self.retry_remote_playback(),
            PlayerAction::CloseMedia => {
                self.close_independent_window();
                self.player.set_fullscreen(false, self.ctx.as_ref());
                // 关闭媒体：取消仍在后台的 AI 生成，避免任务继续读已释放的流/临时文件
                if self.player.ai.gen_running {
                    self.cancel_ai_subtitle_generation(false);
                }
                self.close_stream_session();
                self.remote_target = None;
                self.player.close();
                self.toast(ToastKind::Info, "已关闭当前媒体");
            }
            PlayerAction::SetVolume(volume) => self.player.set_volume(volume),
            PlayerAction::ToggleMute => self.player.toggle_mute(),
            PlayerAction::SetSpeed(speed) => self.player.set_speed(speed),
            PlayerAction::SwitchPanel(panel) => self.player.panel = panel,
            PlayerAction::PickSubtitleFile => self.open_subtitle_picker(),
            PlayerAction::Toast(kind, text) => self.toast(kind, text),
        }
    }

    fn player_screenshot(&mut self) {
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let dir = self.paths.root.join("播放器").join("截图");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("截图-{stamp}.png"));
        self.player
            .send(PlayerCommand::Screenshot { path: path.clone() });
        if self.player.backend == EngineBackend::Mpv {
            self.toast(
                ToastKind::Success,
                format!("已请求截图：{}", path.display()),
            );
        } else {
            self.toast(
                ToastKind::Info,
                format!(
                    "截图接口已预留：{}（MockEngine 不写盘，MpvEngine 接入后生效）",
                    path.display()
                ),
            );
        }
    }

    /// 播放器页快捷键（由 `App::handle_shortcuts` 调用）。
    pub fn player_shortcuts(&mut self, ctx: &egui::Context) {
        let actions = self.player.handle_keys(ctx);
        if !actions.is_empty() {
            self.apply_player_actions(actions);
        }
    }
}

// ═══════════════════════════ 页面布局 ═══════════════════════════

/// 页面入口（app.rs 中央面板调用）。
pub fn show(app: &mut App, ui: &mut Ui) {
    let t = app.theme;
    let ctx = ui.ctx().clone();
    let mut actions: Vec<PlayerAction> = Vec::new();
    let fullscreen = app.player.fullscreen;
    let has_media = app.player.has_media();

    // 独立窗口打开时，主窗口播放页只显示占位（同一个播放器/渲染桥只画在一个窗口，
    // 避免两处同时渲染同一 mpv 画面）；关闭独立窗口后主窗口自动恢复显示。
    if app.player_window.is_some() {
        ui.vertical_centered(|ui| {
            ui.add_space(80.0);
            ui.label(
                RichText::new("🪟 正在独立播放窗口播放")
                    .size(22.0)
                    .strong()
                    .color(t.text),
            );
            ui.add_space(8.0);
            if !app.player.media_name().is_empty() {
                ui.label(
                    RichText::new(widgets::ellipsis(app.player.media_name(), 64))
                        .size(13.0)
                        .color(t.text_weak),
                )
                .on_hover_text(app.player.media_name());
            }
            ui.add_space(10.0);
            widgets::hint(
                ui,
                &t,
                "共享同一路播放（不重新取链/不重复解码）。关掉独立窗口即可回到主界面继续观看。",
            );
            ui.add_space(14.0);
            if widgets::primary_button(ui, &t, "↩ 收回主窗口").clicked() {
                actions.push(PlayerAction::CloseIndependent);
            }
        });
        app.apply_player_actions(actions);
        return;
    }

    if fullscreen && has_media {
        update_fullscreen_hover(&mut app.player.chrome, &ctx);
    }
    let auto_hidden = fullscreen && has_media && app.player.chrome.auto_hidden();
    if fullscreen && has_media {
        // 全屏闲置：隐藏鼠标指针（移动鼠标/点击后立即恢复）
        ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(!auto_hidden));
    }

    // 窗口模式：没有媒体时强制显示播放器顶栏，避免“隐藏顶栏→关闭媒体”后找不到恢复入口。
    let header_visible = if fullscreen {
        !auto_hidden && (app.player.chrome.fs_header || app.player.chrome.hover_header)
    } else {
        app.player.chrome.header || !has_media
    };
    let controls_visible = if fullscreen {
        !auto_hidden && app.player.chrome.fs_controls
    } else {
        app.player.chrome.controls
    };
    let side_visible = if fullscreen {
        !auto_hidden && app.player.chrome.fs_panel
    } else {
        app.player.chrome.side_panel
    };

    if !fullscreen && header_visible {
        show_header(&app.player, ui, &t, &mut actions);
        ui.add_space(6.0);
    }

    if !has_media {
        show_empty_state(&app.player, ui, &t, &mut actions);
        if fullscreen {
            // 停止后全屏空态没有顶栏/控制条：给一个可见的退出全屏入口（Esc / F 也可）。
            egui::Area::new(egui::Id::unique("fs_empty_exit"))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::LEFT_TOP, egui::vec2(12.0, 10.0))
                .show(&ctx, |ui| {
                    if widgets::secondary_button(ui, &t, "⛶ 退出全屏（Esc）").clicked() {
                        actions.push(PlayerAction::ExitFullscreen);
                    }
                });
        }
    } else if fullscreen {
        let screen = ctx.content_rect();
        let panel_w = side_panel_width(screen.width());
        let other_w = if side_visible { panel_w + 12.0 } else { 0.0 };
        let available = ui.available_size();
        ui.allocate_ui_with_layout(available, Layout::top_down(Align::Min), |ui| {
            show_stage(&app.player, ui, &t, &mut actions, true, false);
        });
        // 全屏浮层：按 z 顺序绘制（底栏 → 右侧面板 → 顶栏 → 浮动入口/右缘把手）
        if controls_visible {
            fs_controls_overlay(
                &app.player,
                &ctx,
                &t,
                &mut actions,
                (screen.width() - 16.0 - other_w).max(320.0),
            );
        }
        if side_visible {
            fs_side_panel_overlay(
                &mut app.player,
                &ctx,
                &t,
                &mut actions,
                panel_w,
                (screen.height() - 16.0).max(240.0),
            );
        }
        if header_visible {
            fs_header_overlay(
                &app.player,
                &ctx,
                &t,
                &mut actions,
                (screen.width() - 16.0 - other_w).max(320.0),
            );
        }
        if !header_visible && !auto_hidden {
            floating_chrome_menu(
                &ctx,
                &t,
                &app.player,
                &mut actions,
                egui::pos2(screen.left() + 10.0, screen.top() + 10.0),
            );
        }
        if !side_visible && !auto_hidden {
            fs_panel_handle(&ctx, &t, &mut actions);
        }
    } else {
        let bounds = ui.available_rect_before_wrap();
        let stage_origin = bounds.min;
        let gap = 8.0;
        if side_visible {
            // 用**固定矩形**布局：右侧面板永远紧贴可用区域右缘；即使视频区状态行/子控件
            // 更宽，也不能把面板挤出窗口（此前右侧面板逐渐偏移到窗口外就是内容撑宽布局所致）。
            let panel_w = side_panel_width(bounds.width());
            let stage_rect = egui::Rect::from_min_size(
                bounds.min,
                Vec2::new((bounds.width() - panel_w - gap).max(220.0), bounds.height()),
            );
            let panel_rect = egui::Rect::from_min_size(
                egui::pos2(bounds.right() - panel_w, bounds.top()),
                Vec2::new(panel_w, bounds.height()),
            );
            let mut stage_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(stage_rect)
                    .layout(Layout::top_down(Align::Min)),
            );
            let clip = stage_ui.clip_rect().intersect(stage_rect);
            stage_ui.set_clip_rect(clip);
            show_stage(
                &app.player,
                &mut stage_ui,
                &t,
                &mut actions,
                false,
                controls_visible,
            );
            let mut panel_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(panel_rect)
                    .layout(Layout::top_down(Align::Min)),
            );
            let clip = panel_ui.clip_rect().intersect(panel_rect);
            panel_ui.set_clip_rect(clip);
            show_side_panel(&mut app.player, &mut panel_ui, &t, &mut actions);
        } else {
            let mut stage_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(bounds)
                    .layout(Layout::top_down(Align::Min)),
            );
            let clip = stage_ui.clip_rect().intersect(bounds);
            stage_ui.set_clip_rect(clip);
            show_stage(
                &app.player,
                &mut stage_ui,
                &t,
                &mut actions,
                false,
                controls_visible,
            );
        }
        ui.advance_cursor_after_rect(bounds);
        if !header_visible {
            floating_chrome_menu(
                &ctx,
                &t,
                &app.player,
                &mut actions,
                egui::pos2(stage_origin.x + 10.0, stage_origin.y + 10.0),
            );
        }
    }

    app.apply_player_actions(actions);
}

/// 右侧面板宽度（窗口/全屏共用）。
fn side_panel_width(available_w: f32) -> f32 {
    (available_w * 0.30).clamp(280.0, 390.0)
}

/// ffmpeg 从 URL（当前网盘本地代理流/直连 URL）提取 16kHz 单声道 wav，供 whisper 转写。
/// whisper.cpp 的 Windows 构建对非 ASCII（中文）文件参数不可靠：模型/音频统一放到
/// ASCII 临时目录后再传给 whisper-cli（模型只复制一次）。
fn ascii_whisper_workdir() -> PathBuf {
    let mut cands = vec![std::env::temp_dir().join("wp-ai-asr")];
    if cfg!(windows) {
        cands.push(PathBuf::from(r"C:\ProgramData\wp-ai-asr"));
    }
    for c in cands {
        if c.to_string_lossy().is_ascii() && std::fs::create_dir_all(&c).is_ok() {
            return c;
        }
    }
    std::env::temp_dir().join("wp-ai-asr")
}

/// 若本地 whisper 模型路径含中文，复制到 ASCII 临时目录并返回新路径（同大小不重复复制）。
fn stage_ascii_whisper_model(workdir: &Path, model: &str) -> Option<String> {
    let model = model.trim();
    if model.is_empty() || model.is_ascii() {
        return None;
    }
    if !cfg!(windows) {
        return None;
    }
    let src = Path::new(model);
    if !src.is_file() {
        return None;
    }
    let name = src.file_name()?;
    let dir = workdir.join("models");
    let _ = std::fs::create_dir_all(&dir);
    let dst = dir.join(name);
    let same = std::fs::metadata(&dst)
        .ok()
        .zip(std::fs::metadata(src).ok())
        .map(|(a, b)| a.len() == b.len())
        .unwrap_or(false);
    if !same && std::fs::copy(src, &dst).is_err() {
        return None;
    }
    dst.to_str().map(|s| s.to_string())
}

async fn extract_audio_url(
    ffmpeg: &str,
    url: &str,
    headers: &[(String, String)],
    out: &Path,
) -> std::result::Result<(), String> {
    if url.trim().is_empty() {
        return Err("视频源地址为空".into());
    }
    if let Some(parent) = out.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-nostdin")
        .arg("-y")
        .arg("-loglevel")
        .arg("error");
    if !headers.is_empty() {
        let mut h = String::new();
        for (k, v) in headers {
            if k.contains('\n') || v.contains('\n') || k.contains('\r') || v.contains('\r') {
                continue;
            }
            h.push_str(&format!("{k}: {v}\r\n"));
        }
        if !h.is_empty() {
            cmd.arg("-headers").arg(h);
        }
    }
    cmd.arg("-i")
        .arg(url)
        .arg("-vn")
        .arg("-ac")
        .arg("1")
        .arg("-ar")
        .arg("16000")
        .arg("-c:a")
        .arg("pcm_s16le")
        .arg(out);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match tokio::time::timeout(Duration::from_secs(3600), cmd.output()).await {
        Ok(Ok(o)) if o.status.success() => Ok(()),
        Ok(Ok(o)) => {
            let txt = String::from_utf8_lossy(&o.stderr);
            let tail: String = txt
                .chars()
                .rev()
                .take(400)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            Err(format!("ffmpeg 提取音轨失败：{tail}"))
        }
        Ok(Err(e)) => Err(format!("启动 ffmpeg 失败（{ffmpeg}）：{e}")),
        Err(_) => Err("ffmpeg 提取音轨超时（3600s）".into()),
    }
}

/// 全屏悬停显隐：鼠标移到顶部/底部/右侧边缘中部时临时显示对应栏；进入栏内保持显示。
fn update_fullscreen_hover(chrome: &mut PlayerChrome, ctx: &egui::Context) {
    // VLC 式空闲自动隐藏：任何鼠标移动/点击/滚轮/键盘事件都算活动，重置 2.5s 计时。
    let had_activity = ctx.input(|i| !i.events.is_empty());
    if had_activity {
        chrome.touch_activity();
    }
    if chrome.last_activity.is_none() {
        chrome.touch_activity();
    }
    let screen = ctx.content_rect();
    let Some(p) = ctx.pointer_latest_pos() else {
        chrome.clear_hover();
        return;
    };
    // 顶部：最上方 6px 触发；触发后指针在顶部区域（含下拉菜单）内保持显示
    let at_top_edge = p.y <= screen.top() + 6.0;
    let staying_header = chrome.hover_header && p.y <= screen.top() + 360.0;
    chrome.hover_header = at_top_edge || staying_header;
    // 底部：最下方 8px 触发；触发后指针在底部区域（含倍速下拉菜单）内保持显示
    let at_bottom_edge = p.y >= screen.bottom() - 8.0;
    let staying_controls = chrome.hover_controls && p.y >= screen.bottom() - 320.0;
    chrome.hover_controls = at_bottom_edge || staying_controls;
    // 右侧面板由屏幕右侧中部的把手点击显隐（不再用悬停自动展开，避免与下拉/输入冲突）
}

/// 「🎛 界面」菜单：顶栏/底栏/侧栏/左侧导航显隐 + AI 总开关。
fn chrome_menu_button(
    ui: &mut Ui,
    t: &Theme,
    player: &PlayerUi,
    actions: &mut Vec<PlayerAction>,
) {
    ui.menu_button(RichText::new("🎛 界面").size(12.0).color(t.text), |ui| {
        ui.set_min_width(280.0);
        if player.fullscreen {
            let mut header = player.chrome.fs_header;
            let mut controls = player.chrome.fs_controls;
            let mut panel = player.chrome.fs_panel;
            if ui.checkbox(&mut header, "显示顶部播放器信息").changed() {
                actions.push(PlayerAction::ToggleHeader);
            }
            if ui.checkbox(&mut controls, "显示底部工具栏").changed() {
                actions.push(PlayerAction::ToggleControls);
            }
            if ui.checkbox(&mut panel, "显示右侧面板").changed() {
                actions.push(PlayerAction::ToggleSidePanel);
            }
            ui.label(
                RichText::new(
                    "全屏下 2.5 秒无操作自动隐藏全部面板/工具栏与鼠标指针；移动或点击鼠标恢复。鼠标移到顶部边缘显示顶部菜单。",
                )
                .size(11.0)
                .color(t.text_weak),
            );
        } else {
            let mut header = player.chrome.header;
            let mut controls = player.chrome.controls;
            let mut panel = player.chrome.side_panel;
            let mut nav = player.chrome.left_nav;
            if ui
                .checkbox(&mut header, "显示顶部播放器信息")
                .changed()
            {
                actions.push(PlayerAction::ToggleHeader);
            }
            if ui
                .checkbox(&mut controls, "显示底部工具栏")
                .changed()
            {
                actions.push(PlayerAction::ToggleControls);
            }
            if ui.checkbox(&mut panel, "显示右侧面板").changed() {
                actions.push(PlayerAction::ToggleSidePanel);
            }
            if ui.checkbox(&mut nav, "显示左侧导航栏").changed() {
                actions.push(PlayerAction::ToggleLeftNav);
            }
            ui.label(
                RichText::new("快捷键：T 顶栏 · B 底栏 · P 右侧面板 · N 左侧导航")
                    .size(11.0)
                    .color(t.text_weak),
            );
        }
        ui.separator();
        let mut ai_on = player.ai.enabled;
        if ui
            .checkbox(&mut ai_on, "启用 AI 功能（默认关闭）")
            .changed()
        {
            actions.push(PlayerAction::SetAiEnabled(ai_on));
        }
        ui.label(
            RichText::new("关闭 AI 后不加载本地模型、不上传字幕、不调用任何 Provider。")
                .size(11.0)
                .color(t.text_weak),
        );
    });
}

/// 顶栏/底栏被隐藏时的浮动「🎛 界面」入口（始终可恢复显示）。
fn floating_chrome_menu(
    ctx: &egui::Context,
    t: &Theme,
    player: &PlayerUi,
    actions: &mut Vec<PlayerAction>,
    pos: egui::Pos2,
) {
    egui::Area::new(egui::Id::unique("player_chrome_menu_float"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(Color32::from_rgba_unmultiplied(16, 18, 26, 185))
                .stroke(egui::Stroke::new(1.0, t.border))
                .corner_radius(theme::radius(6))
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    chrome_menu_button(ui, t, player, actions);
                });
        });
}

/// 全屏顶部信息栏（浮层，不挤压视频）。
fn fs_header_overlay(
    player: &PlayerUi,
    ctx: &egui::Context,
    t: &Theme,
    actions: &mut Vec<PlayerAction>,
    width: f32,
) {
    egui::Area::new(egui::Id::unique("player_fs_header"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::LEFT_TOP, egui::vec2(8.0, 8.0))
        .show(ctx, |ui| {
            ui.set_width(width);
            egui::Frame::NONE
                .fill(Color32::from_rgba_unmultiplied(16, 18, 26, 235))
                .stroke(egui::Stroke::new(1.0, t.border))
                .corner_radius(theme::radius(8))
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width((width - 20.0).max(200.0));
                    show_header(player, ui, t, actions);
                });
        });
}

/// 全屏底部工具栏（浮层，不挤压视频）。
fn fs_controls_overlay(
    player: &PlayerUi,
    ctx: &egui::Context,
    t: &Theme,
    actions: &mut Vec<PlayerAction>,
    width: f32,
) {
    egui::Area::new(egui::Id::unique("player_fs_controls"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::LEFT_BOTTOM, egui::vec2(8.0, -8.0))
        .show(ctx, |ui| {
            ui.set_width(width);
            show_controls(player, ui, t, actions);
        });
}

/// 全屏右侧面板（浮层，不挤压视频）。
fn fs_side_panel_overlay(
    player: &mut PlayerUi,
    ctx: &egui::Context,
    t: &Theme,
    actions: &mut Vec<PlayerAction>,
    width: f32,
    height: f32,
) {
    egui::Area::new(egui::Id::unique("player_fs_side_panel"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::RIGHT_TOP, egui::vec2(-8.0, 8.0))
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.set_max_width(width);
            ui.set_height(height);
            ui.set_max_height(height);
            let panel_rect =
                egui::Rect::from_min_size(ui.max_rect().min, egui::vec2(width, height));
            let clip = ui.clip_rect().intersect(panel_rect);
            ui.set_clip_rect(clip);
            egui::Frame::NONE
                .fill(Color32::from_rgba_unmultiplied(16, 18, 26, 242))
                .stroke(egui::Stroke::new(1.0, t.border))
                .corner_radius(theme::radius(8))
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    let inner_w = (width - 20.0).max(200.0);
                    ui.set_width(inner_w);
                    ui.set_max_width(inner_w);
                    let inner_rect = egui::Rect::from_min_size(
                        ui.max_rect().min,
                        egui::vec2(inner_w, (height - 24.0).max(100.0)),
                    );
                    let clip = ui.clip_rect().intersect(inner_rect);
                    ui.set_clip_rect(clip);
                    egui::ScrollArea::vertical()
                        .id_salt("player_fs_side_scroll")
                        .max_width(inner_w)
                        .max_height((height - 24.0).max(100.0))
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            show_side_panel(player, ui, t, actions);
                        });
                });
        });
}

/// 全屏右缘把手：面板隐藏时贴在屏幕右侧中部，点击/悬停显示面板。
fn fs_panel_handle(
    ctx: &egui::Context,
    t: &Theme,
    actions: &mut Vec<PlayerAction>,
) {
    egui::Area::new(egui::Id::unique("player_fs_panel_handle"))
        .order(egui::Order::Foreground)
        .anchor(egui::Align2::RIGHT_CENTER, egui::vec2(-2.0, 0.0))
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(Color32::from_rgba_unmultiplied(16, 18, 26, 175))
                .stroke(egui::Stroke::new(1.0, t.border))
                .corner_radius(theme::radius(6))
                .inner_margin(egui::Margin::symmetric(4, 8))
                .show(ui, |ui| {
                    let resp = ui.add_sized(
                        [22.0, 86.0],
                        egui::Button::new(RichText::new("◀\n面\n板").size(11.0)).frame(false),
                    );
                    if resp.clicked() {
                        actions.push(PlayerAction::ToggleSidePanel);
                    }
                    resp.on_hover_text("显示右侧面板（或把鼠标移到屏幕右侧边缘中部）");
                });
        });
}

/// 独立窗口的「视图」菜单项（顶栏/底栏/右侧面板显隐 + AI 总开关）。
fn independent_view_menu_items(
    player: &PlayerUi,
    t: &Theme,
    state: &mut PlayerWindowState,
    ui: &mut Ui,
    actions: &mut Vec<PlayerAction>,
) {
    if state.fullscreen {
        let mut header = state.chrome.fs_header;
        let mut controls = state.chrome.fs_controls;
        let mut panel = state.chrome.fs_panel;
        if ui.checkbox(&mut header, "显示顶部菜单/工具栏").changed() {
            actions.push(PlayerAction::ToggleHeader);
        }
        if ui.checkbox(&mut controls, "显示底部控制条").changed() {
            actions.push(PlayerAction::ToggleControls);
        }
        if ui.checkbox(&mut panel, "显示右侧面板").changed() {
            actions.push(PlayerAction::ToggleSidePanel);
        }
        ui.label(
            RichText::new(
                "全屏下 2.5 秒无操作自动隐藏全部面板/工具栏与鼠标指针；移动或点击鼠标恢复。鼠标移到顶部边缘显示顶部菜单，右侧中部把手切换面板。",
            )
            .size(11.0)
            .color(t.text_weak),
        );
    } else {
        let mut header = state.chrome.header;
        let mut controls = state.chrome.controls;
        let mut panel = state.chrome.side_panel;
        if ui.checkbox(&mut header, "显示顶部菜单/工具栏").changed() {
            actions.push(PlayerAction::ToggleHeader);
        }
        if ui.checkbox(&mut controls, "显示底部控制条").changed() {
            actions.push(PlayerAction::ToggleControls);
        }
        if ui.checkbox(&mut panel, "显示右侧面板").changed() {
            actions.push(PlayerAction::ToggleSidePanel);
        }
    }
    ui.separator();
    let mut ai_on = player.ai.enabled;
    if ui
        .checkbox(&mut ai_on, "启用 AI 功能（默认关闭）")
        .changed()
    {
        actions.push(PlayerAction::SetAiEnabled(ai_on));
    }
}

/// 独立窗口顶部的 VLC 式菜单栏 + 工具栏（媒体 / 播放 / 音频 / 视频 / 字幕 / 视图 / 帮助）。
fn independent_header_ui(
    ui: &mut Ui,
    player: &PlayerUi,
    t: &Theme,
    state: &mut PlayerWindowState,
    actions: &mut Vec<PlayerAction>,
) {
    ui.horizontal(|ui| {
        ui.menu_button(RichText::new("媒体").size(12.5).color(t.text), |ui| {
            ui.set_min_width(230.0);
            if ui.button("📂 打开本地文件…").clicked() {
                actions.push(PlayerAction::OpenLocalFile);
                ui.close();
            }
            if ui.button("▶ 播放网盘选中文件").clicked() {
                actions.push(PlayerAction::OpenSelectedRemote);
                ui.close();
            }
            ui.separator();
            if ui.button("✖ 关闭媒体").clicked() {
                actions.push(PlayerAction::CloseMedia);
                ui.close();
            }
            if ui.button("⏏ 退出独立窗口（收回主窗口）").clicked() {
                actions.push(PlayerAction::CloseIndependent);
                ui.close();
            }
        });
        ui.menu_button(RichText::new("播放").size(12.5).color(t.text), |ui| {
            ui.set_min_width(210.0);
            let label = if player.is_playing() {
                "⏸ 暂停（空格）"
            } else {
                "▶ 播放（空格）"
            };
            if ui.button(label).clicked() {
                actions.push(PlayerAction::TogglePlay);
                ui.close();
            }
            if ui.button("⏹ 停止").clicked() {
                actions.push(PlayerAction::Stop);
                ui.close();
            }
            ui.separator();
            if ui.button("⏪ 后退 5 秒").clicked() {
                actions.push(PlayerAction::SeekRelative(-5.0));
                ui.close();
            }
            if ui.button("⏩ 前进 5 秒").clicked() {
                actions.push(PlayerAction::SeekRelative(5.0));
                ui.close();
            }
            if ui.button("⏪ 后退 10 秒（Shift+←）").clicked() {
                actions.push(PlayerAction::SeekRelative(-10.0));
                ui.close();
            }
            if ui.button("⏩ 前进 10 秒（Shift+→）").clicked() {
                actions.push(PlayerAction::SeekRelative(10.0));
                ui.close();
            }
            ui.menu_button("速度", |ui| {
                for speed in SPEED_PRESETS {
                    if ui
                        .selectable_label(
                            (player.speed - speed).abs() < 0.001,
                            format!("{}x", trim_speed(speed)),
                        )
                        .clicked()
                    {
                        actions.push(PlayerAction::SetSpeed(speed));
                        ui.close();
                    }
                }
            });
            ui.separator();
            let fs_label = if state.fullscreen {
                "🗗 退出全屏（F / Esc）"
            } else {
                "⛶ 全屏（F）"
            };
            if ui.button(fs_label).clicked() {
                actions.push(PlayerAction::ToggleFullscreen);
                ui.close();
            }
        });
        ui.menu_button(RichText::new("音频").size(12.5).color(t.text), |ui| {
            ui.set_min_width(190.0);
            if ui
                .button(if player.muted {
                    "🔇 取消静音（M）"
                } else {
                    "🔇 静音（M）"
                })
                .clicked()
            {
                actions.push(PlayerAction::ToggleMute);
                ui.close();
            }
            let v = if player.muted { 0.0 } else { player.volume };
            if ui.button("🔊 音量 +5").clicked() {
                actions.push(PlayerAction::SetVolume((v + 5.0).clamp(0.0, 100.0)));
                ui.close();
            }
            if ui.button("🔉 音量 -5").clicked() {
                actions.push(PlayerAction::SetVolume((v - 5.0).clamp(0.0, 100.0)));
                ui.close();
            }
        });
        ui.menu_button(RichText::new("视频").size(12.5).color(t.text), |ui| {
            ui.set_min_width(170.0);
            let fs_label = if state.fullscreen {
                "🗗 退出全屏（F / Esc）"
            } else {
                "⛶ 全屏（F）"
            };
            if ui.button(fs_label).clicked() {
                actions.push(PlayerAction::ToggleFullscreen);
                ui.close();
            }
            if ui.button("📷 截图").clicked() {
                actions.push(PlayerAction::Screenshot);
                ui.close();
            }
        });
        ui.menu_button(RichText::new("字幕").size(12.5).color(t.text), |ui| {
            ui.set_min_width(210.0);
            if ui
                .button(format!(
                    "💬 主字幕：{}（S）",
                    if player.subtitle.enabled { "开" } else { "关" }
                ))
                .clicked()
            {
                actions.push(PlayerAction::ToggleSubtitle);
                ui.close();
            }
            if ui
                .button(format!(
                    "🗨 弹幕：{}（D）",
                    if player.danmaku.enabled { "开" } else { "关" }
                ))
                .clicked()
            {
                actions.push(PlayerAction::ToggleDanmaku);
                ui.close();
            }
            ui.separator();
            if ui.button("💬 字幕面板").clicked() {
                actions.push(PlayerAction::SwitchPanel(PlayerPanel::Subtitles));
                ui.close();
            }
            if ui.button("🗨 弹幕面板").clicked() {
                actions.push(PlayerAction::SwitchPanel(PlayerPanel::Danmaku));
                ui.close();
            }
            if ui.button("🤖 AI 面板").clicked() {
                actions.push(PlayerAction::SwitchPanel(PlayerPanel::Ai));
                ui.close();
            }
            if ui.button("⚡ 秒传加速面板").clicked() {
                actions.push(PlayerAction::SwitchPanel(PlayerPanel::Flash));
                ui.close();
            }
            ui.separator();
            if ui.button("📂 选择外挂字幕文件…").clicked() {
                actions.push(PlayerAction::PickSubtitleFile);
                ui.close();
            }
        });
        ui.menu_button(RichText::new("视图").size(12.5).color(t.text), |ui| {
            ui.set_min_width(260.0);
            independent_view_menu_items(player, t, state, ui, actions);
        });
        ui.menu_button(RichText::new("帮助").size(12.5).color(t.text), |ui| {
            ui.label("快捷键");
            ui.label("空格 播放/暂停 · ←/→ ±5 秒（Shift ±10 秒）");
            ui.label("F 全屏 · S 字幕 · D 弹幕 · T 顶栏 · B 底栏 · P 侧栏");
            ui.separator();
            if ui.button("关于独立播放").clicked() {
                actions.push(PlayerAction::Toast(
                    ToastKind::Info,
                    "独立播放窗口与主窗口共享同一路播放（不重复取链/缓冲/解码）。".into(),
                ));
                ui.close();
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let title = widgets::ellipsis(player.media_name(), 56);
            ui.label(RichText::new(title).size(11.5).color(t.text_weak))
                .on_hover_text(player.media_name());
            widgets::hint(ui, t, "独立播放");
        });
    });
    ui.add_space(2.0);
    // VLC 风格工具栏
    ui.horizontal(|ui| {
        let play_icon = if player.is_playing() { "⏸" } else { "▶" };
        if widgets::tool_button(ui, t, play_icon, true)
            .on_hover_text("播放/暂停（空格）")
            .clicked()
        {
            actions.push(PlayerAction::TogglePlay);
        }
        if widgets::tool_button(ui, t, "⏹", true)
            .on_hover_text("停止")
            .clicked()
        {
            actions.push(PlayerAction::Stop);
        }
        if widgets::tool_button(ui, t, "⏪ 10s", true)
            .on_hover_text("后退 10 秒（Shift+←）")
            .clicked()
        {
            actions.push(PlayerAction::SeekRelative(-10.0));
        }
        if widgets::tool_button(ui, t, "⏩ 10s", true)
            .on_hover_text("前进 10 秒（Shift+→）")
            .clicked()
        {
            actions.push(PlayerAction::SeekRelative(10.0));
        }
        ui.separator();
        if widgets::tool_button(ui, t, if player.muted { "🔇" } else { "🔊" }, true)
            .on_hover_text("静音")
            .clicked()
        {
            actions.push(PlayerAction::ToggleMute);
        }
        volume_slider(ui, t, player, 104.0, actions);
        ui.separator();
        egui::ComboBox::from_id_salt("indep_speed")
            .width(70.0)
            .selected_text(format!("{}x", trim_speed(player.speed)))
            .show_ui(ui, |ui| {
                for speed in SPEED_PRESETS {
                    if ui
                        .selectable_label(
                            (player.speed - speed).abs() < 0.001,
                            format!("{}x", trim_speed(speed)),
                        )
                        .clicked()
                    {
                        actions.push(PlayerAction::SetSpeed(speed));
                    }
                }
            });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::secondary_button(ui, t, "↩ 收回主窗口")
                .on_hover_text("关闭独立窗口，回到主界面继续播放")
                .clicked()
            {
                actions.push(PlayerAction::CloseIndependent);
            }
            if widgets::tool_button(
                ui,
                t,
                if state.fullscreen { "🗗 退出全屏" } else { "⛶ 全屏" },
                true,
            )
            .on_hover_text("全屏（F）")
            .clicked()
            {
                actions.push(PlayerAction::ToggleFullscreen);
            }
        });
    });
}

/// 独立窗口顶栏隐藏时的浮动「🎛 界面」入口（可恢复显示/切换 AI）。
fn floating_independent_menu(
    ctx: &egui::Context,
    t: &Theme,
    player: &PlayerUi,
    state: &mut PlayerWindowState,
    actions: &mut Vec<PlayerAction>,
    pos: egui::Pos2,
) {
    egui::Area::new(egui::Id::unique("indep_chrome_menu_float"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(Color32::from_rgba_unmultiplied(16, 18, 26, 185))
                .stroke(egui::Stroke::new(1.0, t.border))
                .corner_radius(theme::radius(6))
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.menu_button(RichText::new("🎛 界面").size(12.0).color(t.text), |ui| {
                        ui.set_min_width(280.0);
                        independent_view_menu_items(player, t, state, ui, actions);
                    });
                });
        });
}

fn show_header(player: &PlayerUi, ui: &mut Ui, t: &Theme, actions: &mut Vec<PlayerAction>) {
    ui.horizontal(|ui| {
        widgets::section_title(ui, t, "播放器");
        ui.add_space(6.0);
        // 引擎徽标：真实渲染中 / 演示媒体 / libmpv 已就绪（空态）/ libmpv 不可用
        let (badge, badge_color) = if player.backend == EngineBackend::Mpv {
            ("libmpv 真实渲染", t.success)
        } else if player.has_media() {
            ("演示媒体 Mock", t.accent)
        } else if player.real_engine_available() {
            ("libmpv 就绪", t.success)
        } else {
            ("libmpv 不可用", t.error)
        };
        pill(ui, t, badge, badge_color);
        if let Some(network) = &player.network {
            pill(ui, t, &network.label(), t.accent);
        }
        if player.has_media() {
            if player.fullscreen {
                pill(ui, t, "全屏", t.accent);
            }
            let name = widgets::ellipsis(player.media_name(), 46);
            ui.label(RichText::new(name).size(12.5).color(t.text_weak))
                .on_hover_text(player.media_name());
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if player.has_media() {
                if widgets::secondary_button(ui, t, "✕ 关闭媒体").clicked() {
                    actions.push(PlayerAction::CloseMedia);
                }
                if widgets::secondary_button(ui, t, "📷 截图").clicked() {
                    actions.push(PlayerAction::Screenshot);
                }
                if widgets::secondary_button(ui, t, "🪟 独立播放")
                    .on_hover_text("弹出 VLC 风格的独立播放窗口（共享当前播放，不重新缓冲）")
                    .clicked()
                {
                    actions.push(PlayerAction::OpenIndependent);
                }
                if widgets::secondary_button(
                    ui,
                    t,
                    if player.fullscreen {
                        "🗗 退出全屏"
                    } else {
                        "⛶ 全屏"
                    },
                )
                .clicked()
                {
                    actions.push(PlayerAction::ToggleFullscreen);
                }
            } else if widgets::secondary_button(ui, t, "🎬 演示媒体").clicked() {
                actions.push(PlayerAction::OpenDemo);
            }
            if widgets::secondary_button(ui, t, "📂 打开本地文件").clicked() {
                actions.push(PlayerAction::OpenLocalFile);
            }
            if widgets::secondary_button(ui, t, "▶ 播放网盘选中文件").clicked() {
                actions.push(PlayerAction::OpenSelectedRemote);
            }
            chrome_menu_button(ui, t, player, actions);
        });
    });
}

fn show_empty_state(
    player: &PlayerUi,
    ui: &mut Ui,
    t: &Theme,
    actions: &mut Vec<PlayerAction>,
) {
    let height = ui.available_height().max(320.0);
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), height),
        Layout::top_down(Align::Center),
        |ui| {
            ui.add_space((height * 0.06).min(48.0));
            ui.label(RichText::new("▶").size(56.0).color(t.accent));
            ui.add_space(4.0);
            ui.label(
                RichText::new("播放器就绪")
                    .size(20.0)
                    .strong()
                    .color(t.text),
            );
            ui.add_space(6.0);
            widgets::hint(ui, t, "双击网盘里的视频/音频文件，或在文件上右键「▶ 播放」");
            widgets::hint(
                ui,
                t,
                "支持格式：MP4 / MKV / MOV / TS / WebM / FLV / MP3 / FLAC / AAC / M4A …",
            );
            // 真实引擎不可用（或上次打开失败）：把原因摆在明面上，不默默播演示画面。
            if !player.real_engine_available() {
                let reason = player
                    .real_engine_error
                    .as_deref()
                    .unwrap_or("未检测到可用 libmpv");
                ui.add_space(10.0);
                egui::Frame::NONE
                    .fill(Color32::from_rgba_unmultiplied(255, 90, 90, 22))
                    .stroke(egui::Stroke::new(1.0, t.error))
                    .corner_radius(theme::radius(8))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new("⚠ 真实播放引擎不可用（不会用演示画面顶替你的视频）")
                                .size(13.0)
                                .strong()
                                .color(t.error),
                        );
                        ui.label(
                            RichText::new(widgets::ellipsis(reason, 120))
                                .size(11.0)
                                .color(t.text_weak),
                        )
                        .on_hover_text(reason);
                        ui.label(
                            RichText::new(
                                "请确认程序目录下的「播放器运行时」含 libmpv-2.dll 及其依赖 DLL（或设置 WP_MPV_LIB）。",
                            )
                            .size(11.0)
                            .color(t.text_weak),
                        );
                    });
            } else if let Some(err) = &player.error {
                ui.add_space(10.0);
                ui.label(
                    RichText::new(format!("⚠ {}", widgets::ellipsis(err, 120)))
                        .size(11.5)
                        .color(t.error),
                )
                .on_hover_text(err);
            }
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                if widgets::primary_button(ui, t, "📂 打开本地文件").clicked() {
                    actions.push(PlayerAction::OpenLocalFile);
                }
                if widgets::secondary_button(ui, t, "▶ 播放网盘选中文件").clicked() {
                    actions.push(PlayerAction::OpenSelectedRemote);
                }
                if widgets::secondary_button(ui, t, "🎬 播放演示视频").clicked() {
                    actions.push(PlayerAction::OpenDemo);
                }
            });
            ui.add_space(14.0);
            if player.real_engine_available() {
                widgets::hint(ui, t, "当前引擎：libmpv（真实解码/渲染已就绪）");
            } else if player.mock_fallback_allowed {
                widgets::hint(
                    ui,
                    t,
                    "当前引擎：演示引擎（MockEngine，WP_PLAYER_ENGINE=mock 强制）",
                );
            } else {
                widgets::hint(
                    ui,
                    t,
                    "当前引擎：libmpv 不可用 · 修复前不会再用演示画面冒充你的视频",
                );
            }
            widgets::hint(
                ui,
                t,
                "快捷键：空格 暂停/播放 · ←/→ ±5s（Shift ±10s）· F 全屏 · S 字幕 · D 弹幕 · T 顶栏 · B 底栏 · P 侧栏 · N 左栏",
            );
        },
    );
}

fn show_stage(
    player: &PlayerUi,
    ui: &mut Ui,
    t: &Theme,
    actions: &mut Vec<PlayerAction>,
    fullscreen: bool,
    show_bottom: bool,
) {
    let total = ui.available_size();
    let controls_h = if !fullscreen && show_bottom { 78.0 } else { 0.0 };
    let status_h = if !fullscreen && show_bottom { 24.0 } else { 0.0 };
    let gap_h = if !fullscreen && show_bottom { 6.0 } else { 0.0 };
    let video_h = (total.y - controls_h - status_h - gap_h).max(160.0);
    let size = Vec2::new(total.x.max(160.0), video_h);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click_and_drag());
    if std::env::var("WP_PLAYER_DIAG").is_ok() && player.is_real_playback() {
        let inner = overlay::fit_16_9(rect);
        println!(
            "PLAYER_GEOM frame rect=({:.1},{:.1},{:.1},{:.1}) inner=({:.1},{:.1},{:.1},{:.1}) clip=({:.1},{:.1},{:.1},{:.1}) ppp={:.2} total=({:.1},{:.1}) avail={:?}",
            rect.min.x, rect.min.y, rect.width(), rect.height(),
            inner.min.x, inner.min.y, inner.width(), inner.height(),
            ui.clip_rect().min.x, ui.clip_rect().min.y, ui.clip_rect().max.x, ui.clip_rect().max.y,
            ui.ctx().pixels_per_point(),
            total.x, total.y,
            ui.available_size(),
        );
    }
    if player.is_real_playback() {
        // 真实帧：mpv GL render API 画进 16:9 内容区（Mode A），再叠加 egui 覆盖层（OSD/字幕/弹幕）
        ui.painter()
            .rect_filled(rect, 0, Color32::from_rgb(6, 7, 10));
        let inner = overlay::fit_16_9(rect);
        if let Some(render) = &player.render {
            render.paint_rect(ui, inner);
        }
        overlay::paint_overlay(ui, inner, player, t);
    } else if player.media_open {
        overlay::paint_video(ui, rect, player, t);
    } else {
        // 已停止/关闭：清空视频区，绝不把 mpv 最后一帧残留在窗口里（task-29）。
        ui.painter().rect_filled(rect, 0, Color32::from_rgb(6, 7, 10));
    }
    if response.clicked() {
        actions.push(PlayerAction::TogglePlay);
    }
    if response.double_clicked() {
        if fullscreen {
            actions.push(PlayerAction::ExitFullscreen);
        } else {
            actions.push(PlayerAction::ToggleFullscreen);
        }
    }
    if response.hovered() {
        response.clone().on_hover_text("单击播放/暂停 · 双击全屏");
    }
    if !fullscreen && show_bottom {
        ui.add_space(4.0);
        show_controls(player, ui, t, actions);
        show_status_line(player, ui, t, actions);
    }
}

/// 音量条显示比例（0~1）：静音时恒为 0；音量夹紧到 0~100。
pub fn volume_fraction(volume: f64, muted: bool) -> f32 {
    if muted {
        0.0
    } else {
        (volume as f32 / 100.0).clamp(0.0, 1.0)
    }
}

/// 音量条指针 x → 音量百分比（0~100）：轨道左端=0、右端=100，越界夹紧（点击/拖动共用）。
pub fn volume_from_pointer(x: f32, track_left: f32, track_width: f32) -> f64 {
    if !(track_width > 0.0) {
        return 0.0;
    }
    (((x - track_left) / track_width).clamp(0.0, 1.0) as f64) * 100.0
}

/// 自绘音量滑块（task-29）：主题把 egui 默认 slider 轨道色设成与卡片同色，导致轨道完全看不见。
/// 这里显式画轨道（t.border）+ 已填充部分（t.accent）+ 圆形滑块（t.text），任何主题下都清晰可见，
/// 支持点击与拖动。
fn volume_slider(
    ui: &mut Ui,
    t: &Theme,
    player: &PlayerUi,
    width: f32,
    actions: &mut Vec<PlayerAction>,
) {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::click_and_drag());
    let active = resp.hovered() || resp.dragged();
    let pct = volume_fraction(player.volume, player.muted);
    let painter = ui.painter();
    let cy = rect.center().y;
    let track = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 3.0, cy - 3.0),
        egui::pos2(rect.right() - 3.0, cy + 3.0),
    );
    // 轨道用边框色（比卡片亮一档，任何主题都可见）；悬停/拖动时加一圈 accent 描边作为交互反馈。
    painter.rect_filled(track, 3.0, t.border);
    if active {
        painter.rect_stroke(
            track.expand(1.0),
            4.0,
            egui::Stroke::new(1.0, t.accent.gamma_multiply(0.85)),
            egui::StrokeKind::Outside,
        );
    }
    if pct > 0.0 {
        let fill = egui::Rect::from_min_max(
            track.min,
            egui::pos2(track.left() + track.width() * pct, track.max.y),
        );
        painter.rect_filled(fill, 3.0, t.accent);
    }
    let kx = track.left() + track.width() * pct;
    let knob_r = if active { 7.0 } else { 6.5 };
    painter.circle_filled(egui::pos2(kx, cy), knob_r, t.text);
    painter.circle_stroke(egui::pos2(kx, cy), knob_r, egui::Stroke::new(1.5, t.bg));
    let resp = resp
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(format!(
            "音量 {:.0}%（点击或拖动调节；静音时拖动会自动取消静音）",
            if player.muted { 0.0 } else { player.volume }
        ));
    if resp.clicked() || resp.dragged() {
        if let Some(pos) = resp.interact_pointer_pos() {
            actions.push(PlayerAction::SetVolume(volume_from_pointer(
                pos.x,
                track.left(),
                track.width(),
            )));
        }
    }
}

fn show_controls(player: &PlayerUi, ui: &mut Ui, t: &Theme, actions: &mut Vec<PlayerAction>) {
    egui::Frame::NONE
        .fill(t.card)
        .stroke(egui::Stroke::new(1.0, t.border))
        .corner_radius(theme::radius(8))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            // 进度条 + 时间
            ui.horizontal(|ui| {
                let duration = player.duration.max(0.0);
                let mut scrub = player.position.clamp(0.0, duration.max(0.0));
                let time_text = format!(
                    "{} / {}",
                    overlay::format_time(scrub),
                    overlay::format_time(duration)
                );
                // 进度条铺满整行：除右侧等宽时间码外全部给 Slider（egui 的 Slider 宽度由
                // spacing.slider_width 决定，不是 add_sized；加完恢复，避免影响音量滑块）。
                let reserve = 136.0;
                let slider_w = (ui.available_width() - reserve).max(120.0);
                if duration > 0.0 {
                    let old_slider_w = ui.spacing().slider_width;
                    ui.spacing_mut().slider_width = slider_w;
                    let resp = ui.add(
                        egui::Slider::new(&mut scrub, 0.0..=duration)
                            .show_value(false)
                            .trailing_fill(true),
                    );
                    ui.spacing_mut().slider_width = old_slider_w;
                    if resp.changed() {
                        actions.push(PlayerAction::SeekAbsolute(scrub));
                    }
                } else {
                    ui.add_sized([slider_w, 18.0], egui::ProgressBar::new(0.0));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(time_text)
                            .size(12.0)
                            .monospace()
                            .color(t.text_weak),
                    );
                });
            });
            ui.add_space(2.0);
            // 按钮行
            ui.horizontal(|ui| {
                let play_icon = if player.is_playing() { "⏸" } else { "▶" };
                if ui
                    .add(
                        egui::Button::new(RichText::new(play_icon).size(17.0))
                            .min_size(Vec2::new(42.0, 28.0)),
                    )
                    .on_hover_text("播放/暂停（空格）")
                    .clicked()
                {
                    actions.push(PlayerAction::TogglePlay);
                }
                if widgets::tool_button(ui, t, "⏹", player.has_media())
                    .on_hover_text("停止")
                    .clicked()
                {
                    actions.push(PlayerAction::Stop);
                }
                if widgets::tool_button(ui, t, "⏪ 5s", true)
                    .on_hover_text("后退 5 秒（←；Shift+← 为 10 秒）")
                    .clicked()
                {
                    actions.push(PlayerAction::SeekRelative(-5.0));
                }
                if widgets::tool_button(ui, t, "⏩ 5s", true)
                    .on_hover_text("前进 5 秒（→；Shift+→ 为 10 秒）")
                    .clicked()
                {
                    actions.push(PlayerAction::SeekRelative(5.0));
                }
                ui.separator();
                // 音量
                if widgets::tool_button(ui, t, if player.muted { "🔇" } else { "🔊" }, true)
                    .on_hover_text("静音")
                    .clicked()
                {
                    actions.push(PlayerAction::ToggleMute);
                }
                volume_slider(ui, t, player, 100.0, actions);
                ui.separator();
                // 倍速
                egui::ComboBox::from_id_salt("player_speed")
                    .width(76.0)
                    .selected_text(format!("{}x", trim_speed(player.speed)))
                    .show_ui(ui, |ui| {
                        for speed in SPEED_PRESETS {
                            if ui
                                .selectable_label(
                                    (player.speed - speed).abs() < 0.001,
                                    format!("{}x", trim_speed(speed)),
                                )
                                .clicked()
                            {
                                actions.push(PlayerAction::SetSpeed(speed));
                            }
                        }
                    });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::tool_button(ui, t, "⛶", true)
                        .on_hover_text("全屏（F）")
                        .clicked()
                    {
                        actions.push(PlayerAction::ToggleFullscreen);
                    }
                    if widgets::tool_button(ui, t, "📷", true)
                        .on_hover_text("截图")
                        .clicked()
                    {
                        actions.push(PlayerAction::Screenshot);
                    }
                    let panel_label = format!("{} {}", player.panel.icon(), player.panel.label());
                    if widgets::tool_button(ui, t, &panel_label, true)
                        .on_hover_text("切换右侧面板")
                        .clicked()
                    {
                        let next = match player.panel {
                            PlayerPanel::Subtitles => PlayerPanel::Danmaku,
                            PlayerPanel::Danmaku => PlayerPanel::Ai,
                            PlayerPanel::Ai => PlayerPanel::Flash,
                            PlayerPanel::Flash => PlayerPanel::Subtitles,
                        };
                        actions.push(PlayerAction::SwitchPanel(next));
                    }
                    if player.backend == EngineBackend::Mock {
                        widgets::hint(ui, t, "演示模式");
                    }
                });
            });
        });
}

/// 网盘播放终态（熔断/错误）时的「重试」按钮：仅用户点击触发重建会话。
fn retry_button(player: &PlayerUi, ui: &mut Ui, t: &Theme, actions: &mut Vec<PlayerAction>) {
    if player.network.is_none() && player.fatal_hint.is_none() {
        return;
    }
    if widgets::secondary_button(ui, t, "🔄 重试")
        .on_hover_text("丢弃当前网盘会话并重新取链（新会话会重置熔断/错误状态）")
        .clicked()
    {
        actions.push(PlayerAction::RetryRemote);
    }
}

fn show_status_line(player: &PlayerUi, ui: &mut Ui, t: &Theme, actions: &mut Vec<PlayerAction>) {
    // 正常播放时不显示调试状态行（链路/缓存/硬解/丢帧/缓冲/分辨率/轨道/帧数等）。
    // 只有出现真正的告警/错误（HLS 带宽不足、链路熔断、播放错误）才显示必要提示与重试按钮。
    let has_alert = player.hls_bandwidth_hint
        || player.proxy_bandwidth_hint
        || player.cache_wait
        || player.hls_timeout_hint
        || player.error.is_some()
        || player.fatal_hint.is_some()
        || player.proxy_diag.as_ref().is_some_and(|d| {
            d.fatal || d.is_stalled() || d.errors > 0 || d.restarts > 0
        });
    if !has_alert {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        let (label, color) = overlay::state_style(player.snapshot.state, t);
        ui.label(RichText::new(format!("● {label}")).size(11.0).color(color));
        if player.hls_bandwidth_hint {
            ui.label(
                RichText::new("⚠ 带宽可能不足（HLS 约需 ≥1.5× 内容码率，正在缓冲…）")
                    .size(10.5)
                    .color(t.warning),
            )
            .on_hover_text(
                "HLS 直连已连续缓冲 >8s：稳定播放约需内容码率 1.5× 带宽\n\
                 （参考：1080p HLS 8–16Mbps → 需 12–24Mbps；4K 40–100Mbps → 需 60–150Mbps）。\n\
                 夸克 HLS 真机样例内容码率 14.07Mbps（docs/PLAYER_PERF.md §8.1）。\n\
                 恢复播放后提示自动消失；若持续出现请检查网络或换源。",
            );
        } else if player.hls_timeout_hint {
            ui.label(
                RichText::new("⚠ 网络较慢（HLS 跳转/缓冲超时）：HLS 约需 ≥1.5× 内容码率…")
                    .size(10.5)
                    .color(t.warning),
            )
            .on_hover_text(
                "HLS 直连已 >10s 无播放进展且仍处于打开/跳转/缓冲：可能带宽低于 HLS 内容码率 1.5×，\n\
                 或网络抖动/丢包导致分片拉取慢。\n\
                 参考：1080p HLS 8–16Mbps → 需 12–24Mbps；4K 40–100Mbps → 需 60–150Mbps；\n\
                 夸克 HLS 真机样例内容码率 14.07Mbps（docs/PLAYER_PERF.md §8.1）。\n\
                 恢复播放后提示自动消失；若持续出现请检查网络或换源。",
            );
        } else if player.proxy_bandwidth_hint || player.cache_wait {
            let txt = player
                .proxy_bandwidth_text()
                .unwrap_or_else(|| "⚠ 网盘带宽不足，正在缓冲…".into());
            let hover = if player.cache_wait {
                let eta = match player.cache_wait_eta_secs() {
                    Some(s) => format!(
                        "预计还需 {}（按进入缓存等待后的平均落盘速率估算，实际随链路波动；\n\
                         4MiB 一块在 0.34Mbps 下约需 98s，因此 ETA 至少等 10s 且有新块落盘后才显示）\n",
                        format_wait_duration(s)
                    ),
                    None => "预计还需：正在估算（至少等待 10s 且有新块落盘后才显示，避免把单块到达的瞬时尖峰算成网速）\n"
                        .to_string(),
                };
                format!(
                    "弱网码率差过大（实测带宽 < 视频码率 × {:.0}%）：在线边下边播已跟不上，\n\
                     程序已暂停在线播放，由 wp-stream 后台把整片缓存到本地磁盘；完成后自动关闭代理会话，\n\
                     并从当前播放位置切到本地缓存文件继续播放（显示名保留原名，标「本地缓存」）。\n\
                     {eta}缓存期间可继续拖动进度选续播点；「播放/空格」不会恢复在线播放；\n\
                     点「停止」可取消并释放流会话（已缓存块保留在磁盘，再打开同文件可复用）。\n\
                     常见背景：百度网盘非会员账号/CDN 限速（实测约 0.34–1.31Mbps，与重新登录/完整会话无关）。",
                    CACHE_WAIT_RATIO * 100.0
                )
            } else {
                "代理流实测下载带宽明显低于视频内容码率（稳定播放约需 ≥1.15× 码率），所以会打开很慢、频繁缓冲。\n\
                 常见原因：百度网盘非会员账号/CDN 限速（实测约 0.34–1.31Mbps；与是否重新登录/完整会话无关），\n\
                 高码率视频无法实时边下边播（例：809MB/10 分钟 ≈ 10.8Mbps 码率 vs 实测 0.34–1.31Mbps）。\n\
                 处理：① 若持续缓冲，程序会在实测带宽 < 码率 55% 且已出现带宽不足提示时，自动暂停在线播放并后台缓存整片，\n\
                 完成后自动切本地从当前进度播放；② 也可点「停止」后用传输/下载保存到本地再播放；③ 换码率更低的文件或换源。\n\
                 提示：这不是登录态问题，重新登录/换会员账号不保证解除非会员 CDN 限速（历史实测完整可写会话仍 0.34–1.31Mbps）。"
                    .to_string()
            };
            ui.label(RichText::new(txt).size(10.5).color(t.warning))
                .on_hover_text(hover);
        }
        ui.separator();
        let hwdec = player.snapshot.hwdec.clone().unwrap_or_else(|| {
            if player.backend == EngineBackend::Mock {
                "演示（未接解码器）".into()
            } else {
                "软解/未知".into()
            }
        });
        if let Some(network) = &player.network {
            status_kv(ui, t, "链路", &network.mode);
        }
        if let Some(diag) = &player.proxy_diag {
            // 熔断/错误终态：把「重试」放在最前，避免长错误文案把它挤出可视区
            if diag.fatal || player.fatal_hint.is_some() {
                retry_button(player, ui, t, actions);
            }
            // 区分「磁盘缓存命中」与「本会话真实下载」：buffered 含旧缓存，downloaded 只算本次
            status_kv(
                ui,
                t,
                "缓存",
                &format!(
                    "{}（本会话下载 {}）",
                    human_size(diag.buffered),
                    human_size(diag.downloaded)
                ),
            );
            if diag.weak_network {
                status_kv(ui, t, "弱网", "自适应预读已降窗");
            }
            if diag.fatal {
                let label = format!(
                    "⛔ 上游熔断：{}（连续失败 {} 块）",
                    widgets::ellipsis(&diag.fatal_reason, 42),
                    diag.consecutive_failures
                );
                ui.label(RichText::new(label).size(10.5).color(t.error))
                    .on_hover_text(format!(
                        "网盘流代理判定为权限类永久错误（如百度 31326/CDN 限制/登录失效）：\n\
                         已停止后台预读与换链重试，后续请求直接返回可读错误；\n\
                         请换文件、重新登录，或点「重试」重建会话。\n\n完整原因：{}",
                        diag.fatal_reason
                    ));
            } else if let Some((reason, fails)) = &player.fatal_hint {
                // 粘性熔断提示：重取链/新会话后仍展示，直到切换媒体
                let label = format!(
                    "⛔ 上游熔断：{}（连续失败 {fails} 块）",
                    widgets::ellipsis(reason, 42)
                );
                ui.label(RichText::new(label).size(10.5).color(t.error))
                    .on_hover_text(format!(
                        "网盘流代理判定为权限类永久错误（如百度 31326/CDN 限制/登录失效）：\n\
                         已停止后台预读与换链重试；请换文件、重新登录，或点「重试」重建会话。\n\n完整原因：{reason}"
                    ));
            } else if diag.errors > 0 || diag.restarts > 0 {
                let text = format!(
                    "上游错误 {} / 换链 {} / 已下载 {}",
                    diag.errors,
                    diag.restarts,
                    human_size(diag.downloaded)
                );
                ui.label(RichText::new(format!("⚠ {text}")).size(10.5).color(
                    if diag.is_stalled() {
                        t.error
                    } else {
                        t.warning
                    },
                ))
                .on_hover_text(
                    "网盘流代理上游连续失败：常见原因 31326/CDN 限制/链接失效/无权限；\n\
                     可换文件或重新登录后重试（详见日志 wp-stream）",
                );
            }
        }
        status_kv(ui, t, "硬解", &hwdec);
        status_kv(ui, t, "丢帧", &player.snapshot.dropped_frames.to_string());
        if player.cache_wait {
            // 缓存等待中：mpv 的「缓冲%」已不代表进度，显示整片缓存字节/百分比（与横幅一致）。
            let pct = cache_wait_percent(player.cache_wait_buffered, player.cache_wait_total);
            status_kv(
                ui,
                t,
                "整片缓存",
                &format!(
                    "{} / {}（{pct:.0}%）",
                    human_size(player.cache_wait_buffered),
                    human_size(player.cache_wait_total)
                ),
            );
        } else {
            status_kv(ui, t, "缓冲", &format!("{}%", player.buffering_pct));
        }
        let res = player
            .snapshot
            .video_size
            .map(|(w, h)| format!("{w}×{h}"))
            .unwrap_or_else(|| "—".into());
        status_kv(ui, t, "分辨率", &res);
        if !player.snapshot.tracks.is_empty() {
            status_kv(ui, t, "轨道", &tracks_summary(&player.snapshot.tracks));
        }
        status_kv(ui, t, "倍速", &format!("{}x", trim_speed(player.speed)));
        status_kv(
            ui,
            t,
            "音量",
            &format!("{:.0}", if player.muted { 0.0 } else { player.volume }),
        );
        if player.backend == EngineBackend::Mpv {
            if let Some(render) = &player.render {
                let stats = render.stats();
                status_kv(ui, t, "渲染", &format!("{} 帧", stats.frames_rendered));
                if stats.paint_calls > 0 && stats.frames_rendered == 0 {
                    ui.label(
                        RichText::new("（渲染回调已触发，等待首帧…）")
                            .size(10.0)
                            .color(t.warning),
                    );
                }
                if let Some(err) = render.last_error() {
                    ui.label(
                        RichText::new(format!("⚠ {}", widgets::ellipsis(&err, 40)))
                            .size(10.5)
                            .color(t.error),
                    )
                    .on_hover_text(err);
                }
            }
        } else if let Some(err) = &player.real_engine_error {
            ui.label(
                RichText::new(format!("真实引擎：{}", widgets::ellipsis(err, 34)))
                    .size(10.0)
                    .color(t.text_weak),
            )
            .on_hover_text(err);
        }
        if let Some(note) = &player.engine_note {
            ui.label(RichText::new(note).size(10.5).color(t.warning));
        }
        if let Some(err) = &player.error {
            ui.label(
                RichText::new(format!("⚠ {}", widgets::ellipsis(err, 60)))
                    .size(10.5)
                    .color(t.error),
            )
            .on_hover_text(err);
            // 网盘播放的 Error 终态：给「重试」（新会话重新取链）
            retry_button(player, ui, t, actions);
        }
    });
}

fn show_side_panel(player: &mut PlayerUi, ui: &mut Ui, t: &Theme, actions: &mut Vec<PlayerAction>) {
    // 窄面板（1200×700 / 独立窗 960）下四个标签 + ✕ 不能横向溢出：改为自动折行；
    // 标签不再追加“ · 关”（状态由面板/底栏显示），✕ 始终随行可点，避免被窗口右缘裁掉。
    ui.horizontal_wrapped(|ui| {
        for tab in [
            PlayerPanel::Subtitles,
            PlayerPanel::Danmaku,
            PlayerPanel::Ai,
            PlayerPanel::Flash,
        ] {
            let selected = player.panel == tab;
            let label = format!("{} {}", tab.icon(), tab.label());
            if ui
                .selectable_label(selected, label)
                .clicked()
            {
                player.panel = tab;
            }
        }
        if widgets::tool_button(ui, t, "✕", true)
            .on_hover_text("隐藏右侧面板（P；全屏下也可移到屏幕右侧边缘中部临时显示）")
            .clicked()
        {
            actions.push(PlayerAction::ToggleSidePanel);
        }
    });
    ui.add_space(4.0);
    egui::ScrollArea::vertical()
        .id_salt("player_side_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| match player.panel {
            PlayerPanel::Subtitles => subtitle_panel::show(player, t, ui, actions),
            PlayerPanel::Danmaku => danmaku_panel::show(player, t, ui, actions),
            PlayerPanel::Ai => ai_panel::show(player, t, ui, actions),
            PlayerPanel::Flash => flash_panel::show(player, t, ui, actions),
        });
}

fn status_kv(ui: &mut Ui, t: &Theme, key: &str, value: &str) {
    ui.label(RichText::new(key).size(10.5).color(t.text_weak));
    ui.label(RichText::new(value).size(10.5).color(t.text));
}

fn pill(ui: &mut Ui, _t: &Theme, text: &str, color: Color32) {
    let fill = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 26);
    egui::Frame::NONE
        .fill(fill)
        .stroke(egui::Stroke::new(1.0, color))
        .corner_radius(theme::radius(10))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(11.0).color(color));
        });
}

/// 倍速显示：去掉多余的 `.0`。
pub fn trim_speed(speed: f64) -> String {
    if (speed - speed.round()).abs() < 0.001 {
        format!("{}", speed.round() as i64)
    } else {
        format!("{speed}")
    }
}

/// 媒体条目在播放器里的展示名（远程路径取文件名）。
pub fn display_name_for_entry(entry: &RemoteEntry) -> String {
    if entry.name.is_empty() {
        entry.path.clone()
    } else {
        entry.name.clone()
    }
}

/// 轨道类型标签（状态/面板调试展示用）。
pub fn track_kind_label(kind: Option<TrackKind>) -> &'static str {
    match kind {
        Some(TrackKind::Video) => "视频",
        Some(TrackKind::Audio) => "音频",
        Some(TrackKind::Subtitle) => "字幕",
        None => "未知",
    }
}

/// 轨道概要（`T5` 状态行/`T8` 面板调试用）。
pub fn tracks_summary(tracks: &[TrackInfo]) -> String {
    let mut v = 0;
    let mut a = 0;
    let mut s = 0;
    for track in tracks {
        match track.kind {
            Some(TrackKind::Video) => v += 1,
            Some(TrackKind::Audio) => a += 1,
            Some(TrackKind::Subtitle) => s += 1,
            None => {}
        }
    }
    format!("视频 {v} · 音频 {a} · 字幕 {s}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fresh_ui() -> PlayerUi {
        let (tx, _rx) = std::sync::mpsc::channel();
        PlayerUi::new(tx)
    }

    #[test]
    fn hls_bandwidth_hint_due_rules() {
        let now = Instant::now();
        // 非 HLS：永不提示
        assert!(!hls_bandwidth_hint_due(
            false,
            Some(now - Duration::from_secs(30)),
            None,
            now
        ));
        // 连续部分缓冲 9s → 提示；5s → 不提示
        assert!(hls_bandwidth_hint_due(
            true,
            Some(now - Duration::from_secs(9)),
            None,
            now
        ));
        assert!(!hls_bandwidth_hint_due(
            true,
            Some(now - Duration::from_secs(5)),
            None,
            now
        ));
        // seek 去抖：1s 前 seek（正常 2.2–2.3s 缓冲）不提示；4s 前可提示
        assert!(!hls_bandwidth_hint_due(
            true,
            Some(now - Duration::from_secs(9)),
            Some(now - Duration::from_secs(1)),
            now
        ));
        assert!(hls_bandwidth_hint_due(
            true,
            Some(now - Duration::from_secs(9)),
            Some(now - Duration::from_secs(4)),
            now
        ));
    }

    #[test]
    fn hls_timeout_hint_due_rules() {
        let now = Instant::now();
        // HLS + 跳转中 + 11s 无进展 → 提示；5s → 不提示
        assert!(hls_timeout_hint_due(
            true,
            Some(now - Duration::from_secs(11)),
            PlayerState::Seeking,
            now
        ));
        assert!(!hls_timeout_hint_due(
            true,
            Some(now - Duration::from_secs(5)),
            PlayerState::Seeking,
            now
        ));
        // 已恢复 Playing / 非 HLS → 不提示
        assert!(!hls_timeout_hint_due(
            true,
            Some(now - Duration::from_secs(11)),
            PlayerState::Playing,
            now
        ));
        assert!(!hls_timeout_hint_due(
            false,
            Some(now - Duration::from_secs(11)),
            PlayerState::Seeking,
            now
        ));
    }

    #[test]
    fn hls_timeout_hint_lifecycle_and_priority() {
        // HLS 跳转中 12s 无进展 → 超时提示
        let mut ui = fresh_ui();
        ui.network = Some(PlayerNetwork {
            mode: "HLS 直连".into(),
            size: 1,
        });
        ui.snapshot.state = PlayerState::Seeking;
        ui.last_progress_at = Some(Instant::now() - Duration::from_secs(12));
        ui.update_hls_bandwidth_hint();
        assert!(ui.hls_timeout_hint);
        assert!(!ui.hls_bandwidth_hint);
        // 位置恢复推进（Mpv 后端）→ 清除
        ui.backend = EngineBackend::Mpv;
        ui.position = 0.0;
        ui.on_event(PlayerEvent::PositionChanged(5.0));
        ui.update_hls_bandwidth_hint();
        assert!(!ui.hls_timeout_hint);
        // 互斥优先级：8s 缓冲条件同时满足 → 只显示带宽提示，不重复超时提示
        let mut both = fresh_ui();
        both.network = Some(PlayerNetwork {
            mode: "HLS 直连".into(),
            size: 1,
        });
        both.snapshot.state = PlayerState::Seeking;
        both.buffering_event_since = Some(Instant::now() - Duration::from_secs(9));
        both.last_seek_at = None;
        both.last_progress_at = Some(Instant::now() - Duration::from_secs(12));
        both.update_hls_bandwidth_hint();
        assert!(both.hls_bandwidth_hint);
        assert!(!both.hls_timeout_hint);
    }

    #[test]
    fn hls_bandwidth_hint_lifecycle() {
        // HLS 直连 + 持续部分缓冲 → 提示出现；Buffering(100) 恢复 → 消失
        let mut ui = fresh_ui();
        ui.network = Some(PlayerNetwork {
            mode: "HLS 直连".into(),
            size: 1024,
        });
        ui.note_buffering_event(20);
        ui.buffering_event_since = Some(Instant::now() - Duration::from_secs(9));
        ui.update_hls_bandwidth_hint();
        assert!(ui.hls_bandwidth_hint);
        ui.note_buffering_event(100);
        ui.update_hls_bandwidth_hint();
        assert!(!ui.hls_bandwidth_hint);
        // 代理流（有 StreamStats）不启用该启发式
        let mut proxy = fresh_ui();
        proxy.network = Some(PlayerNetwork {
            mode: "代理流".into(),
            size: 1024,
        });
        proxy.buffering_event_since = Some(Instant::now() - Duration::from_secs(9));
        proxy.update_hls_bandwidth_hint();
        assert!(!proxy.hls_bandwidth_hint);
    }

    #[test]
    fn proxy_bandwidth_hint_rules() {
        let mut ui = fresh_ui();
        // 代理流：809MB / 39.3s ≈ 165Mbps，但实测仅 1Mbps → 带宽不足提示
        ui.network = Some(PlayerNetwork {
            mode: "代理流".into(),
            size: 809_286_568,
        });
        ui.duration = 39.3;
        ui.proxy_diag = Some(ProxyDiag {
            bitrate_bps: 1_000_000.0,
            ..Default::default()
        });
        ui.buffering_event_since = Some(Instant::now() - Duration::from_secs(9));
        ui.update_hls_bandwidth_hint();
        assert!(ui.proxy_bandwidth_hint);
        assert!(!ui.hls_bandwidth_hint);
        assert!(ui.proxy_bandwidth_text().unwrap().contains("Mbps"));

        // 实测带宽 20Mbps 足够播放 8Mbps 视频 → 不提示
        ui.duration = 100.0;
        ui.network = Some(PlayerNetwork {
            mode: "代理流".into(),
            size: 100_000_000,
        });
        ui.proxy_diag = Some(ProxyDiag {
            bitrate_bps: 20_000_000.0,
            ..Default::default()
        });
        ui.update_hls_bandwidth_hint();
        assert!(!ui.proxy_bandwidth_hint);

        // 非代理（HLS）不会误触发代理流提示
        ui.network = Some(PlayerNetwork {
            mode: "HLS 直连".into(),
            size: 809_286_568,
        });
        ui.proxy_diag = Some(ProxyDiag {
            bitrate_bps: 1_000_000.0,
            ..Default::default()
        });
        ui.update_hls_bandwidth_hint();
        assert!(!ui.proxy_bandwidth_hint);
    }

    #[test]
    fn media_file_detection() {
        assert!(is_media_file("电影.mp4"));
        assert!(is_media_file("影片.MKV"));
        assert!(is_media_file("music.flac"));
        assert!(is_media_file("a.b.c.m4a"));
        assert!(is_media_file("bluray.iso"));
        assert!(!is_media_file("说明.txt"));
        assert!(!is_media_file("字幕.srt"));
        assert!(!is_media_file("noext"));
        assert!(!is_media_file(".mp4"));
        assert!(!is_media_file("ends."));
    }

    #[test]
    fn subtitle_file_detection() {
        assert!(is_subtitle_file("a.srt"));
        assert!(is_subtitle_file("A.ASS"));
        assert!(is_subtitle_file("x.vtt"));
        assert!(!is_subtitle_file("a.mp4"));
        assert!(!is_subtitle_file("srt"));
    }

    #[test]
    fn trim_speed_is_compact() {
        assert_eq!(trim_speed(1.0), "1");
        assert_eq!(trim_speed(1.5), "1.5");
        assert_eq!(trim_speed(0.75), "0.75");
        assert_eq!(trim_speed(2.0), "2");
    }

    #[test]
    fn mock_engine_open_sets_media_state() {
        let mut ui = fresh_ui();
        // 仅显式允许（等价于 WP_PLAYER_ENGINE=mock 的调试/截图模式）才回退 Mock。
        ui.mock_fallback_allowed = true;
        assert!(!ui.has_media());
        ui.open_source(
            MediaSource::Local(PathBuf::from("/tmp/demo.mp4")),
            "demo.mp4".into(),
        );
        assert!(ui.has_media());
        assert_eq!(ui.backend, EngineBackend::Mock);
        assert_eq!(ui.source_label, "demo.mp4");
        // Mock 起播于 2s，时长 1h，初始可见演示字幕
        assert!((ui.position - 2.0).abs() < 1e-6);
        // 打开时 MockEngine 同步发出 Opened 事件 → 进 App 事件通道，由 tick/on_event 消费；
        // 这里直接验证引擎已可用。
        assert!(ui.engine.is_some());
        ui.close();
        assert!(!ui.has_media());
        assert_eq!(ui.position, 0.0);
    }

    #[test]
    fn missing_real_engine_never_silently_plays_demo_frame() {
        // 默认（非强制 Mock）下没有 libmpv：打开真实网盘/本地媒体必须报错且不进入播放态，
        // 不能把 MockEngine 的「演示画面」当成用户的视频播放。
        let mut ui = fresh_ui();
        ui.mock_fallback_allowed = false;
        ui.real_engine = None;
        ui.render = None;
        ui.open_source(
            MediaSource::Network(NetworkSource {
                display: "电影.mkv".into(),
                url: "http://127.0.0.1:1/s/token".into(),
                headers: Vec::new(),
                cache_key: "guangya:/电影.mkv:1".into(),
                size: 1,
            }),
            "电影.mkv".into(),
        );
        assert!(!ui.has_media(), "引擎缺失时不应进入 Mock 播放态");
        assert!(ui.engine.is_none(), "不应创建 MockEngine 顶替真实视频");
        assert_eq!(ui.backend, EngineBackend::Mock);
        let err = ui.error.clone().expect("必须给出真实引擎不可用的错误");
        assert!(err.contains("真实播放引擎不可用"), "{err}");
        assert!(ui
            .engine_note
            .as_deref()
            .unwrap_or("")
            .contains("播放器运行时"));
    }

    #[test]
    fn seek_clamps_to_duration() {
        let mut ui = fresh_ui();
        ui.duration = 100.0;
        ui.seek_absolute(120.0);
        assert!((ui.position - 100.0).abs() < 1e-6);
        ui.seek_absolute(-5.0);
        assert_eq!(ui.position, 0.0);
        ui.seek_relative(30.0);
        assert!((ui.position - 30.0).abs() < 1e-6);
        ui.seek_relative(-100.0);
        assert_eq!(ui.position, 0.0);
    }

    #[test]
    fn commands_without_engine_are_noop() {
        let mut ui = fresh_ui();
        ui.send(PlayerCommand::TogglePause); // 不应 panic
        ui.toggle_play();
        ui.set_volume(50.0);
        assert_eq!(ui.volume, 50.0);
        ui.toggle_mute();
        assert!(ui.muted);
    }

    #[test]
    fn tracks_summary_counts() {
        let tracks = vec![
            TrackInfo {
                kind: Some(TrackKind::Video),
                ..Default::default()
            },
            TrackInfo {
                kind: Some(TrackKind::Audio),
                ..Default::default()
            },
            TrackInfo {
                kind: Some(TrackKind::Subtitle),
                ..Default::default()
            },
            TrackInfo {
                kind: None,
                ..Default::default()
            },
        ];
        assert_eq!(tracks_summary(&tracks), "视频 1 · 音频 1 · 字幕 1");
        assert_eq!(track_kind_label(Some(TrackKind::Subtitle)), "字幕");
        assert_eq!(track_kind_label(None), "未知");
    }

    #[test]
    fn panel_labels_and_cyclic_switch() {
        assert_eq!(PlayerPanel::Subtitles.label(), "字幕");
        assert_eq!(PlayerPanel::Ai.icon(), "🤖");
        assert_eq!(PlayerPanel::Flash.label(), "秒传");
        assert_eq!(PlayerPanel::Flash.icon(), "⚡");
    }

    #[test]
    fn chrome_defaults_show_windowed_chrome_and_clean_fullscreen() {
        let c = PlayerChrome::default();
        assert!(c.header && c.controls && c.side_panel && c.left_nav);
        // 全屏默认：底栏随活动出现（闲置自动隐藏）；顶栏/右侧面板默认不常显
        assert!(!c.fs_header && c.fs_controls && !c.fs_panel);
        assert!(!c.hover_header && !c.hover_controls);
    }

    #[test]
    fn fullscreen_chrome_auto_hides_after_idle_and_wakes_on_activity() {
        let mut c = PlayerChrome::default();
        assert!(!c.auto_hidden(), "无活动时间时不应立刻隐藏");
        c.touch_activity();
        assert!(!c.auto_hidden());
        c.last_activity = Some(Instant::now() - PlayerChrome::AUTO_HIDE_AFTER - Duration::from_millis(50));
        assert!(c.auto_hidden(), "超过 2.5s 无活动必须自动隐藏");
        c.touch_activity();
        assert!(!c.auto_hidden(), "鼠标/键盘活动后立即恢复显示");
    }

    #[test]
    fn danmaku_is_off_by_default() {
        assert!(!DanmakuUi::default().enabled, "弹幕默认必须关闭（按 D 或面板勾选才开启）");
    }

    #[test]
    fn fullscreen_hover_edges_reveal_header_and_controls() {
        let screen = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1600.0, 1000.0));
        let mut probe = |pointer: egui::Pos2| {
            // Fresh context per probe: avoids hover state leaking between pointer positions
            // (the test previously flaked under CPU load).
            let ctx = egui::Context::default();
            let mut chrome = PlayerChrome::default();
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(pointer)],
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let c = ui.ctx().clone();
                update_fullscreen_hover(&mut chrome, &c);
            });
            out.textures_delta.clear();
            chrome
        };
        let top = probe(egui::pos2(800.0, 2.0));
        assert!(top.hover_header && !top.hover_controls);
        let bottom = probe(egui::pos2(800.0, 998.0));
        assert!(bottom.hover_controls && !bottom.hover_header);
        let center = probe(egui::pos2(800.0, 500.0));
        assert!(!center.hover_header && !center.hover_controls);
    }

    #[test]
    fn independent_window_defaults_to_vlc_clean_layout() {
        let w = PlayerWindowState::new(Some(Vec2::new(1920.0, 1080.0)));
        assert!(w.chrome.header && w.chrome.controls, "独立窗口保留菜单/工具栏与底部控制条");
        assert!(!w.chrome.side_panel, "VLC 式独立窗口默认收起右侧面板");
        assert!(!w.fullscreen);
        assert!((w.initial_size[0] - 1497.6).abs() < 0.01);
        assert!((w.initial_size[1] - 842.4).abs() < 0.01);
    }

    #[test]
    fn ai_is_off_by_default_and_can_be_disabled_again() {
        let mut ai = AiUi::default();
        assert!(!ai.enabled, "AI 默认应为关闭（opt-in）");
        assert_eq!(ai.gen_lang, "zh-CN", "AI 生成字幕默认必须为简体中文");
        assert_eq!(
            zhconv::zhconv("謝謝大家! 這一間咱們一起學習", zhconv::Variant::ZhCN),
            "谢谢大家! 这一间咱们一起学习"
        );
        assert_eq!(
            zhconv::zhconv("谢谢大家! 这一间咱们一起学习", zhconv::Variant::ZhTW),
            "謝謝大家! 這一間咱們一起學習"
        );
        ai.set_enabled(true);
        assert!(ai.enabled);
        assert!(ai.status.contains("未开始"));
        ai.busy = true;
        ai.progress = 0.5;
        ai.privacy_ack = true;
        ai.set_enabled(false);
        assert!(!ai.enabled);
        assert!(!ai.busy);
        assert_eq!(ai.progress, 0.0);
        assert!(!ai.privacy_ack);
        assert!(ai.status.starts_with("AI 已关闭"));
        ai.set_enabled(true);
        assert!(ai.status.contains("未开始"));
    }

    #[test]
    fn human_size_formats() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(727_730_541), "694.0 MB");
    }

    #[test]
    fn playback_source_mapping_proxied() {
        let playback = wp_stream::PlaybackSource::Proxied {
            handle: wp_stream::StreamHandle {
                url: "http://127.0.0.1:1234/s/tok".into(),
                token: "tok".into(),
                display: "电影.mkv".into(),
                total_bytes: 727_730_541,
                direct: false,
                headers: Vec::new(),
            },
        };
        let (source, network, token) = media_source_from_playback(playback, "guangya", "/a/b.mkv");
        assert_eq!(token.as_deref(), Some("tok"));
        assert_eq!(network.mode, "代理流");
        assert_eq!(network.size, 727_730_541);
        match source {
            MediaSource::Network(n) => {
                assert_eq!(n.url, "http://127.0.0.1:1234/s/tok");
                assert_eq!(n.cache_key, "guangya:/a/b.mkv:727730541");
                assert_eq!(n.size, 727_730_541);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn playback_source_mapping_hls() {
        let playback = wp_stream::PlaybackSource::DirectHls {
            url: "https://cdn.example/x.m3u8".into(),
            headers: vec![("Cookie".into(), "k=v".into())],
            display: "视频.mp4".into(),
            size: 173_709_677,
        };
        let (source, network, token) = media_source_from_playback(playback, "quark", "/v.mp4");
        assert!(token.is_none());
        assert_eq!(network.mode, "HLS 直连");
        match source {
            MediaSource::Network(n) => {
                assert_eq!(n.url, "https://cdn.example/x.m3u8");
                assert_eq!(n.headers.len(), 1);
                assert_eq!(n.headers[0].0, "Cookie");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn proxy_diag_fatal_is_stalled() {
        let diag = ProxyDiag {
            fatal: true,
            fatal_reason: "上游持续拒绝 HTTP 403（已熔断）".into(),
            consecutive_failures: 4,
            ..Default::default()
        };
        assert!(diag.is_stalled());
        assert!(!ProxyDiag::default().is_stalled());
    }

    #[test]
    fn readable_errors_map_known_codes() {
        let e = readable_playback_error(
            "HTTP 403：{\"error_code\":31326,\"error_msg\":\"user is not authorized\"}",
        );
        assert!(e.contains("31326"), "{e}");
        let q = readable_playback_error("夸克 23018 直链受限");
        assert!(q.contains("23018"), "{q}");
        let auth = readable_playback_error("HTTP 401 Unauthorized");
        assert!(auth.contains("登录"), "{auth}");
        let plain = readable_playback_error("未知错误 xyz");
        assert_eq!(plain, "未知错误 xyz");
    }

    #[test]
    fn buffered_percent_mock_and_ranges() {
        let mut snap = PlaybackSnapshot {
            duration_secs: Some(100.0),
            position_secs: 0.0,
            ..Default::default()
        };
        // 仅 Mock 允许「假装已缓冲 120s」的回退：120s 但时长 100s → 全部缓冲
        assert_eq!(buffered_percent(&snap, true), 100);
        // 真实引擎：buffered 为空 → 0%（不再虚报 ~28%，避免与「整片缓存 0MB」自相矛盾）
        assert_eq!(buffered_percent(&snap, false), 0);
        snap.buffered = vec![wp_media::BufferedRange {
            start_secs: 0.0,
            end_secs: 50.0,
        }];
        snap.position_secs = 25.0;
        // 25~50 已缓冲 = 25/100
        assert_eq!(buffered_percent(&snap, true), 25);
        assert_eq!(buffered_percent(&snap, false), 25);
        snap.duration_secs = None;
        assert_eq!(buffered_percent(&snap, true), 0);
        assert_eq!(buffered_percent(&snap, false), 0);
    }

    #[test]
    fn cache_wait_due_thresholds() {
        // 场景：809,286,568 B / 628 s ≈ 10.31 Mbps 码率（10 分钟 772MB 视频）
        let content: f64 = 809_286_568.0 * 8.0 / 628.0;
        assert!((content / 1e6 - 10.31).abs() < 0.05);
        assert!(cache_wait_due(content, 0.34e6, true, true)); // 百度非会员 0.34Mbps
        assert!(cache_wait_due(content, 1.31e6, true, true)); // 非会员 1.31Mbps
        assert!(cache_wait_due(content, 0.0, true, true)); // 曾有下载、最近窗口已停住（0）也是严重弱网
        assert!(cache_wait_due(content, content * CACHE_WAIT_RATIO - 1.0, true, true));
        assert!(!cache_wait_due(content, content * CACHE_WAIT_RATIO, true, true)); // 等于 55% 不触发（严格 <）
        assert!(!cache_wait_due(content, 6.0e6, true, true)); // 6Mbps ≈ 58% 码率：不强制缓存
        assert!(!cache_wait_due(content, 0.34e6, false, true)); // 还没有任何下载证据：不触发
        assert!(!cache_wait_due(content, 0.34e6, true, false)); // 未出现带宽不足提示（尚未连续缓冲 8s）：不触发
        assert!(!cache_wait_due(0.0, 0.34e6, true, true)); // 码率未知
        assert!(!cache_wait_due(content, f64::NAN, true, true)); // 非法实测值
    }

    #[test]
    fn recent_window_rate_recovers_after_initial_burst_with_chunk_staircase() {
        // 真实计数节奏：wp-stream 的 downloaded 只在整块 4MiB 落盘后增加（0.34–0.5Mbps 下约 67–98s 一块）。
        // 场景：会话累计平均仍有 50Mbps（开头券/突发），但实测已掉到 ~0.5Mbps：必须能识别并触发 cache_wait，
        // 且不能把「块完成瞬间」当成 4–16Mbps 的真实网速（所以窗口取 120s 且与累计平均取较小值）。
        const CHUNK: u64 = 4 * 1024 * 1024;
        let content: f64 = 809_286_568.0 * 8.0 / 628.0;
        let mut ui = fresh_ui();
        ui.proxy_diag = Some(ProxyDiag {
            bitrate_bps: 50_000_000.0,
            ..Default::default()
        });
        let t0 = Instant::now();
        let mut rate = 0.0;
        // 0..=66s 还没完成任何块；67s 第一块落盘；134s 第二块落盘（≈0.5Mbps 均速）
        for s in 0..=134u64 {
            let downloaded = if s < 67 {
                0
            } else if s < 134 {
                CHUNK
            } else {
                CHUNK * 2
            };
            rate = ui.update_recent_rate_sample(t0 + Duration::from_secs(s), downloaded);
        }
        // 134s 时：窗口内（14..134s）新增 2 块 = 8MiB / 120s ≈ 0.56Mbps（而不是 16Mbps 尖峰）
        assert!(ui.cache_recent_bps.is_some());
        let recent = ui.cache_recent_bps.unwrap();
        assert!(recent > 500_000.0 && recent < 620_000.0, "recent={recent}");
        assert!(rate <= 620_000.0, "effective={rate}");
        // 累计平均 50Mbps 不会误判为「带宽足够」；有效速率触发 cache_wait
        assert!(!cache_wait_due(content, 50_000_000.0, true, true));
        assert!(cache_wait_due(content, rate, true, true));
        // 带宽提示同样使用有效速率（<码率，low_rate=true）
        ui.network = Some(PlayerNetwork {
            mode: "代理流".into(),
            size: 809_286_568,
        });
        ui.duration = 628.0;
        ui.buffering_event_since = Some(t0 - Duration::from_secs(9));
        ui.update_hls_bandwidth_hint();
        assert!(ui.proxy_bandwidth_hint);
        assert!(ui.proxy_measured_bps < 620_000.0, "measured={}", ui.proxy_measured_bps);
        // 对照：8s 短窗会把「块完成瞬间」看成 >4Mbps 尖峰（ETA 会乐观十几倍）→ 所以不用短窗
        let short_now = t0 + Duration::from_secs(68);
        let mut short = VecDeque::new();
        short.push_back((short_now - Duration::from_secs(8), 0u64));
        short.push_back((short_now, CHUNK));
        let spike = recent_download_bps(&short, short_now, Duration::from_secs(8), Duration::from_secs(2)).unwrap();
        assert!(spike > 4_000_000.0, "8s 短窗会看到尖峰：{spike}");
        // 样本不足 10s 时回退累计平均（旧行为）
        let mut ui2 = fresh_ui();
        ui2.proxy_diag = Some(ProxyDiag {
            bitrate_bps: 1_500_000.0,
            ..Default::default()
        });
        let now = Instant::now();
        assert_eq!(ui2.update_recent_rate_sample(now, 1000), 1_500_000.0);
        assert_eq!(ui2.update_recent_rate_sample(now + Duration::from_millis(500), 5000), 1_500_000.0);
        assert!(ui2.cache_recent_bps.is_none());
        // effective_rate_bps：取较小值
        assert_eq!(effective_rate_bps(50_000_000.0, Some(500_000.0)), 500_000.0);
        assert_eq!(effective_rate_bps(300_000.0, Some(4_000_000.0)), 300_000.0);
        assert_eq!(effective_rate_bps(1_000_000.0, None), 1_000_000.0);
    }

    #[test]
    fn recent_download_bps_window_and_stall() {
        let now = Instant::now();
        let mut q: VecDeque<(Instant, u64)> = VecDeque::new();
        // 样本跨度不足 2s → None（回退累计平均）
        q.push_back((now - Duration::from_secs(1), 0));
        q.push_back((now, 100_000));
        assert_eq!(
            recent_download_bps(&q, now, Duration::from_secs(8), Duration::from_secs(2)),
            None
        );
        // 20s 前的旧样本应被忽略（只取窗口内样本）；6s 内下载 0 字节 → 0（卡死也是弱网证据）
        let mut q2: VecDeque<(Instant, u64)> = VecDeque::new();
        q2.push_back((now - Duration::from_secs(20), 0));
        q2.push_back((now - Duration::from_secs(6), 0));
        q2.push_back((now, 0));
        let stall = recent_download_bps(&q2, now, Duration::from_secs(8), Duration::from_secs(2)).unwrap();
        assert_eq!(stall, 0.0);
        // 6s 内下载 255_000 B → 340kbps
        q2.push_back((now + Duration::from_millis(10), 255_000));
        let rate = recent_download_bps(&q2, now, Duration::from_secs(8), Duration::from_secs(2)).unwrap();
        assert!((rate - 340_000.0).abs() < 1_000.0, "{rate}"); // 6.01s 跨度 ≈ 339.4kbps
        // 空队列
        let empty: VecDeque<(Instant, u64)> = VecDeque::new();
        assert_eq!(recent_download_bps(&empty, now, Duration::from_secs(8), Duration::from_secs(2)), None);
    }

    #[test]
    fn cache_wait_progress_eta_and_text() {
        assert_eq!(cache_wait_buffered_bytes(809_286_568, 4_194_304, 0), 0);
        assert_eq!(cache_wait_buffered_bytes(809_286_568, 4_194_304, 10), 41_943_040);
        assert_eq!(cache_wait_buffered_bytes(809_286_568, 4_194_304, 193), 809_286_568);
        assert_eq!(cache_wait_buffered_bytes(0, 4_194_304, 10), 0);
        assert_eq!(cache_wait_percent(0, 0), 0.0);
        assert!((cache_wait_percent(404_643_284, 809_286_568) - 50.0).abs() < 1e-6);

        let mut ui = fresh_ui();
        ui.network = Some(PlayerNetwork {
            mode: "代理流".into(),
            size: 809_286_568,
        });
        ui.duration = 628.0;
        ui.cache_wait = true;
        ui.cache_wait_total = 809_286_568;
        // 等待期已持续 1000s、新增落盘 42.5MB → 平均 340kbps（块粒度：4MiB/块，不依赖瞬时窗口）
        ui.cache_wait_buffered = 42_500_000;
        ui.cache_wait_start_bytes = 0;
        ui.cache_wait_started_at = Some(Instant::now() - Duration::from_secs(1000));
        ui.proxy_measured_bps = 340_000.0;
        let eta = ui.cache_wait_eta_secs().unwrap();
        let expect = (809_286_568.0 - 42_500_000.0) * 8.0 / (42_500_000.0 * 8.0 / 1000.0);
        assert!((eta - expect).abs() < 5.0, "eta={eta} expect={expect}");
        let text = ui.proxy_bandwidth_text().unwrap();
        assert!(text.contains("后台整片缓存"), "{text}");
        assert!(text.contains("预计还需"), "{text}");
        assert!(text.contains("10.3 Mbps"), "{text}");
        assert!(text.contains("0.3 Mbps"), "{text}");
        assert!(text.contains("点「停止」可取消"), "{text}");
        assert!(!text.contains("重新登录"), "{text}");
        // 刚进入等待（<10s）：不给 ETA，但文案仍可用
        ui.cache_wait_started_at = Some(Instant::now());
        assert!(ui.cache_wait_eta_secs().is_none());
        let text = ui.proxy_bandwidth_text().unwrap();
        assert!(text.contains("后台整片缓存"), "{text}");
        assert!(!text.contains("预计还需"), "{text}");
        // 已等待 ≥10s 但还没有新块落盘：仍不给 ETA（不能把 0 增量当 0 速率/无穷大）
        ui.cache_wait_started_at = Some(Instant::now() - Duration::from_secs(30));
        ui.cache_wait_start_bytes = ui.cache_wait_buffered;
        assert!(ui.cache_wait_eta_secs().is_none());
        assert!(!ui.proxy_bandwidth_text().unwrap().contains("预计还需"));
        // 有新块落盘后 ETA 恢复
        ui.cache_wait_start_bytes = 0;
        assert!(ui.cache_wait_eta_secs().is_some());
        // 缓存已满 → ETA 0
        ui.cache_wait_buffered = ui.cache_wait_total;
        assert_eq!(ui.cache_wait_eta_secs(), Some(0.0));
        // 非 cache_wait 的带宽不足文案：仍是「正在缓冲」，且不再误导「重新登录/会员」
        ui.cache_wait = false;
        ui.proxy_diag = Some(ProxyDiag {
            bitrate_bps: 1_000_000.0,
            ..Default::default()
        });
        let text = ui.proxy_bandwidth_text().unwrap();
        assert!(text.contains("正在缓冲"), "{text}");
        assert!(!text.contains("重新登录"), "{text}");
    }

    #[test]
    fn format_wait_duration_is_readable() {
        assert_eq!(format_wait_duration(0.0), "0 秒");
        assert_eq!(format_wait_duration(45.0), "45 秒");
        assert_eq!(format_wait_duration(90.0), "1 分 30 秒");
        assert_eq!(format_wait_duration(3600.0), "1 小时");
        assert_eq!(format_wait_duration(5400.0), "1 小时 30 分");
        assert_eq!(format_wait_duration(12282.0), "3 小时 24 分");
        assert_eq!(format_wait_duration(f64::NAN), "0 秒");
    }

    #[test]
    fn volume_helpers_and_mute_interaction() {
        // 指针映射：左端 0 / 中点 50 / 右端 100 / 越界夹紧
        assert_eq!(volume_from_pointer(462.0, 462.0, 94.0), 0.0);
        assert!((volume_from_pointer(509.0, 462.0, 94.0) - 50.0).abs() < 1e-6);
        assert_eq!(volume_from_pointer(556.0, 462.0, 94.0), 100.0);
        assert_eq!(volume_from_pointer(0.0, 462.0, 94.0), 0.0);
        assert_eq!(volume_from_pointer(9999.0, 462.0, 94.0), 100.0);
        assert_eq!(volume_from_pointer(500.0, 462.0, 0.0), 0.0);
        assert_eq!(volume_fraction(100.0, false), 1.0);
        assert_eq!(volume_fraction(0.0, false), 0.0);
        assert_eq!(volume_fraction(80.0, true), 0.0); // 静音时滑块在 0
        assert_eq!(volume_fraction(250.0, false), 1.0);
        assert_eq!(volume_fraction(-5.0, false), 0.0);

        let mut ui = fresh_ui();
        assert_eq!(ui.volume, 100.0);
        assert!(!ui.muted);
        ui.set_volume(-10.0);
        assert_eq!(ui.volume, 0.0);
        ui.set_volume(250.0);
        assert_eq!(ui.volume, 100.0);
        // 滑块最左端 ~1% 吸附到 0（否则点在轨道左缘只到 0.56%，听不见又没静音）
        ui.set_volume(0.565);
        assert_eq!(ui.volume, 0.0);
        ui.set_volume(1.2);
        assert!((ui.volume - 1.2).abs() < 1e-9);
        // 静音状态下点击/拖动音量条：以用户设置的音量为准并自动取消静音（修复「拖了没反应」）
        ui.toggle_mute();
        assert!(ui.muted);
        ui.set_volume(0.0);
        assert!(ui.muted, "拖到 0 不应自动取消静音");
        ui.set_volume(60.0);
        assert!(!ui.muted, "静音时调到 >0 应自动取消静音");
        assert_eq!(ui.volume, 60.0);
        // 音量 0 时点「取消静音」→ 恢复可听默认音量 50%
        ui.set_volume(0.0);
        assert!(!ui.muted);
        ui.toggle_mute();
        assert!(ui.muted);
        ui.toggle_mute();
        assert!(!ui.muted);
        assert_eq!(ui.volume, 50.0);
    }

    #[test]
    fn stop_clear_frees_media_but_keeps_volume_speed() {
        let mut ui = fresh_ui();
        ui.mock_fallback_allowed = true;
        ui.open_source(
            MediaSource::Local(PathBuf::from("/tmp/demo.mp4")),
            "demo.mp4".into(),
        );
        ui.volume = 37.0;
        ui.muted = true;
        ui.speed = 1.5;
        ui.cache_wait = true;
        ui.cache_wait_total = 1000;
        ui.cache_wait_buffered = 500;
        ui.proxy_measured_bps = 340_000.0;
        ui.update_recent_rate_sample(Instant::now(), 1234);
        ui.stop_clear();
        assert!(!ui.has_media());
        assert!(ui.source.is_none());
        assert!(ui.source_label.is_empty());
        assert_eq!(ui.position, 0.0);
        assert_eq!(ui.duration, 0.0);
        assert!(!ui.playing);
        assert!(ui.network.is_none());
        assert!(ui.proxy_diag.is_none());
        assert!(!ui.cache_wait);
        assert_eq!(ui.cache_wait_buffered, 0);
        assert_eq!(ui.cache_wait_total, 0);
        assert!(ui.cache_rate_samples.is_empty());
        assert!(ui.cache_recent_bps.is_none());
        assert_eq!(ui.proxy_measured_bps, 0.0);
        // 偏好保留
        assert_eq!(ui.volume, 37.0);
        assert!(ui.muted);
        assert_eq!(ui.speed, 1.5);
        // 停止后可再次打开
        ui.open_source(
            MediaSource::Local(PathBuf::from("/tmp/demo.mp4")),
            "demo.mp4".into(),
        );
        assert!(ui.has_media());
        assert_eq!(ui.source_label, "demo.mp4");
    }

    #[test]
    fn escape_exits_fullscreen_even_without_media_after_stop() {
        let ctx = egui::Context::default();
        let ui = fresh_ui();
        assert!(!ui.has_media());
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        ctx.begin_pass(input);
        let actions = ui.handle_keys_with(&ctx, true);
        let mut out = ctx.end_pass();
        out.textures_delta.clear();
        assert!(
            matches!(actions.as_slice(), [PlayerAction::ExitFullscreen]),
            "全屏停止后 Esc 应能退出全屏：{actions:?}"
        );
        // 非全屏空态：Esc 不产生动作
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        ctx.begin_pass(input);
        let actions = ui.handle_keys_with(&ctx, false);
        let mut out = ctx.end_pass();
        out.textures_delta.clear();
        assert!(actions.is_empty(), "{actions:?}");
    }
}
