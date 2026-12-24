//! AI 面板（T21 UI 骨架）：Provider 列表（启用/优先级）/ 翻译语言 / 进度占位 / 隐私提示。
//!
//! 配置对象用 `wp_ai::AiConfig`；左侧「AI」配置页可将其保存到数据目录 `AI配置.json`
//! （API Key 默认仅内存，勾选「记住 API Key」后才明文落盘）；
//! 「AI 翻译字幕」按钮在 T20 翻译管线就绪后接 `wp_ai` 任务队列 + `wp-subtitle::build_bilingual_ass`
//! + `PlayerCommand::AddSubtitleFile`（sub-add/sub-reload）注入。

use super::{PlayerAction, PlayerUi};
use crate::theme::Theme;
use crate::widgets;
use egui::{RichText, Ui};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;
use wp_ai::{AiConfig, ProviderConfig, ProviderKind};

/// AI 配置持久化文件名（位于数据目录根部；不含云端凭据，只保存 AI 设置）。
pub const AI_CONFIG_FILE: &str = "AI配置.json";

/// AI 面板状态（跨媒体保留配置）。
pub struct AiUi {
    /// AI 功能总开关（默认关闭，opt-in）。关闭时不加载本地模型、不上传字幕、不调用任何 Provider。
    pub enabled: bool,
    /// AI 全局配置（内存态；持久化见 T21）。
    pub cfg: AiConfig,
    /// 源语言（auto/zh/en/ja/ko）。
    pub source_lang: String,
    /// 目标语言。
    pub target_lang: String,
    /// 是否已经阅读隐私提示（勾选后才能点翻译）。
    pub privacy_ack: bool,
    /// 面板状态文本。
    pub status: String,
    /// 占位进度（0~1；真实接入后由任务队列事件驱动）。
    pub progress: f32,
    /// 是否已有占位任务在跑。
    pub busy: bool,
    /// ffmpeg 可执行文件（AI 生成字幕前抽取音轨用；空=`ffmpeg`）。
    pub ffmpeg_path: String,
    /// AI 生成字幕后台任务状态（真实转录，不是占位）。
    pub gen_running: bool,
    /// 在线视频排队：为避免整片转写抢带宽导致播放卡顿，等播放结束后自动开始。
    pub gen_deferred: bool,
    pub gen_progress: f32,
    pub gen_status: String,
    /// 本次生成开始时间（用于显示已用时，避免长视频长时间无反馈）。
    pub gen_started_at: Option<Instant>,
    /// 后台生成任务的取消句柄（abort → 丢弃 future → 子进程 kill_on_drop）。
    pub gen_abort: Option<tokio::task::AbortHandle>,
    /// 当前生成任务抽取的临时 wav 路径（取消时清理）。
    pub gen_audio_path: Option<PathBuf>,
    /// 发起生成时的媒体名（防止生成完成后误注入到已切换的新媒体）。
    pub gen_target: String,
    /// 打开无字幕视频时是否自动后台生成字幕（可选；默认关，避免意外吃 CPU）。
    pub auto_generate: bool,
    /// AI 生成字幕的目标语言：默认简体中文（zh-CN）；可切换繁體/原语言/en/ja/ko。
    pub gen_lang: String,
    /// 是否把 Provider 的 API Key 保存到本机 `AI配置.json`（默认否：只保存在本次运行内存）。
    pub remember_api_keys: bool,
    /// AI 配置页最近一次保存/载入提示。
    pub config_msg: String,
    /// AI 配置页当前子 Tab：0 = 本地 AI 配置，1 = API 配置。
    pub config_tab: u8,
    /// API 配置页「添加/编辑模型供应商」弹窗状态（不持久化）。
    pub api_dialog_open: bool,
    pub api_dialog_preset: String,
    pub api_dialog_editing: Option<String>,
    pub api_draft_name: String,
    pub api_draft_base: String,
    pub api_draft_model: String,
    pub api_draft_key: String,
    pub api_dialog_error: String,
}

/// `AI配置.json` 的序列化结构。
///
/// 注意：`wp_ai::ProviderConfig` 的 `api_key` 字段被 `skip_serializing`，不会随 `cfg` 写出；
/// 只有用户明确勾选「记住 API Key」时，才把密钥写入单独的 `api_keys` 映射（明文、仅本机文件）。
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct AiSavedConfig {
    enabled: bool,
    cfg: AiConfig,
    source_lang: String,
    target_lang: String,
    auto_generate: bool,
    gen_lang: String,
    ffmpeg_path: String,
    privacy_ack: bool,
    remember_api_keys: bool,
    api_keys: BTreeMap<String, String>,
}

impl Default for AiUi {
    fn default() -> Self {
        Self {
            enabled: false,
            cfg: default_ai_config(),
            source_lang: "auto".into(),
            target_lang: "zh".into(),
            privacy_ack: false,
            status: "未开始：翻译管线（T20）接入后可一键生成双语字幕".into(),
            progress: 0.0,
            busy: false,
            ffmpeg_path: std::env::var("WP_FFMPEG")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "ffmpeg".into()),
            gen_running: false,
            gen_deferred: false,
            gen_progress: 0.0,
            gen_status: String::new(),
            gen_started_at: None,
            gen_abort: None,
            gen_audio_path: None,
            gen_target: String::new(),
            auto_generate: false,
            gen_lang: "zh-CN".into(),
            remember_api_keys: false,
            config_msg: String::new(),
            config_tab: 0,
            api_dialog_open: false,
            api_dialog_preset: String::new(),
            api_dialog_editing: None,
            api_draft_name: String::new(),
            api_draft_base: String::new(),
            api_draft_model: String::new(),
            api_draft_key: String::new(),
            api_dialog_error: String::new(),
        }
    }
}

impl AiUi {
    /// `AI配置.json` 的完整路径。
    pub fn config_path(data_root: &Path) -> PathBuf {
        data_root.join(AI_CONFIG_FILE)
    }

    /// API 模型单选约束：远端（API）Provider 最多只能启用一个；多个启用时保留优先级最高者
    /// （同优先级取配置顺序靠前的），其余自动停用。本地 Provider 不受影响。
    pub fn enforce_single_api(&mut self) {
        let chosen = self
            .cfg
            .providers
            .iter()
            .enumerate()
            .filter(|(_, p)| p.kind.is_remote() && p.enabled)
            .min_by_key(|(i, p)| (p.priority, *i))
            .map(|(i, _)| i);
        for (i, p) in self.cfg.providers.iter_mut().enumerate() {
            if p.kind.is_remote() {
                p.enabled = Some(i) == chosen;
            }
        }
    }

    /// 从数据目录载入已保存的 AI 配置；文件不存在/损坏时保留当前内存值并返回 false。
    /// - `api_key` 不随 `cfg` 序列化；仅在 `api_keys` 映射中存在时恢复；
    /// - 若本次运行内存里已有同 id Provider 的 Key（且文件没给），优先保留内存 Key。
    pub fn load_saved(&mut self, data_root: &Path) -> bool {
        let path = Self::config_path(data_root);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(_) => {
                self.config_msg = format!("尚无已保存配置（{}）；当前为默认值", path.display());
                return false;
            }
        };
        // 兼容记事本等编辑器保存的 UTF-8 BOM。
        let text = text.trim_start_matches('\u{feff}');
        match serde_json::from_str::<AiSavedConfig>(&text) {
            Ok(mut saved) => {
                let old_keys: BTreeMap<String, String> = self
                    .cfg
                    .providers
                    .iter()
                    .filter(|p| !p.api_key.trim().is_empty())
                    .map(|p| (p.id.clone(), p.api_key.clone()))
                    .collect();
                if saved.cfg.providers.is_empty() {
                    saved.cfg.providers = default_ai_config().providers;
                }
                self.cfg = saved.cfg;
                // 兼容旧配置 / player 面板 offline_only 开关：收敛为规范的本地/API 多选模式。
                self.cfg.normalize_mode();
                // API 模型单选：旧配置若启用了多个远端 Provider，只保留优先级最高的一个。
                self.enforce_single_api();
                for p in &mut self.cfg.providers {
                    if let Some(k) = saved.api_keys.get(&p.id) {
                        p.api_key = k.clone();
                    } else if p.api_key.trim().is_empty() {
                        if let Some(k) = old_keys.get(&p.id) {
                            p.api_key = k.clone();
                        }
                    }
                }
                self.enabled = saved.enabled;
                if !saved.source_lang.trim().is_empty() {
                    self.source_lang = saved.source_lang;
                }
                if !saved.target_lang.trim().is_empty() {
                    self.target_lang = saved.target_lang;
                }
                if !saved.gen_lang.trim().is_empty() {
                    self.gen_lang = saved.gen_lang;
                }
                if !saved.ffmpeg_path.trim().is_empty() {
                    self.ffmpeg_path = saved.ffmpeg_path;
                }
                self.auto_generate = saved.auto_generate;
                self.privacy_ack = saved.privacy_ack;
                self.remember_api_keys = saved.remember_api_keys;
                self.config_tab = if !self.cfg.mode_local() && self.cfg.mode_api() {
                    1
                } else {
                    0
                };
                self.config_msg = format!("已载入：{}", path.display());
                true
            }
            Err(e) => {
                self.config_msg = format!("AI配置.json 解析失败：{e}（保留当前内存值）");
                false
            }
        }
    }

    /// 保存 AI 配置到数据目录 `AI配置.json`（原子写入）。
    /// 未勾选 `remember_api_keys` 时不会把任何 API Key 写入文件；勾选后明文写入本机文件。
    pub fn save_saved(&mut self, data_root: &Path) -> std::result::Result<PathBuf, String> {
        // 保存前规范化：至少保留一个模型来源，并同步 offline_only/use_api。
        self.cfg.normalize_mode();
        // API 模型单选约束（防止程序路径/旧配置留下多个启用的远端）。
        self.enforce_single_api();
        let mut api_keys = BTreeMap::new();
        if self.remember_api_keys {
            for p in &self.cfg.providers {
                if !p.api_key.trim().is_empty() {
                    api_keys.insert(p.id.clone(), p.api_key.clone());
                }
            }
        }
        let saved = AiSavedConfig {
            enabled: self.enabled,
            cfg: self.cfg.clone(),
            source_lang: self.source_lang.clone(),
            target_lang: self.target_lang.clone(),
            auto_generate: self.auto_generate,
            gen_lang: self.gen_lang.clone(),
            ffmpeg_path: self.ffmpeg_path.clone(),
            privacy_ack: self.privacy_ack,
            remember_api_keys: self.remember_api_keys,
            api_keys,
        };
        let text = serde_json::to_string_pretty(&saved)
            .map_err(|e| format!("序列化 AI 配置失败：{e}"))?;
        let path = Self::config_path(data_root);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("创建数据目录失败：{e}"))?;
        }
        wp_core::paths::atomic_write(&path, text.as_bytes())
            .map_err(|e| format!("写入 AI配置.json 失败：{e}"))?;
        let key_note = if self.remember_api_keys && !saved.api_keys.is_empty() {
            "API Key 已明文写入本机文件（请妥善保管）"
        } else {
            "API Key 未落盘（仅本次运行内存）"
        };
        self.config_msg = format!("已保存：{}（{key_note}）", path.display());
        Ok(path)
    }

    /// 设置 AI 总开关。关闭时立即取消占位任务并复位进度（不留下后台“忙”状态）。
    pub fn set_enabled(&mut self, on: bool) {
        self.enabled = on;
        if !on {
            self.busy = false;
            self.progress = 0.0;
            self.privacy_ack = false;
            self.gen_running = false;
            self.gen_deferred = false;
            self.gen_progress = 0.0;
            self.gen_status.clear();
            self.gen_started_at = None;
            if let Some(p) = self.gen_audio_path.take() {
                let _ = std::fs::remove_file(p);
            }
            if let Some(h) = self.gen_abort.take() {
                h.abort();
            }
            self.status = "AI 已关闭：不调用任何 Provider、不上传字幕、不运行本地模型".into();
        } else if self.status.starts_with("AI 已关闭") {
            self.status = "未开始：翻译管线（T20）接入后可一键生成双语字幕".into();
        }
    }

    /// 本次 AI 字幕生成已用时（秒；未运行返回 None）。
    pub fn gen_elapsed_secs(&self) -> Option<u64> {
        self.gen_started_at.map(|t| t.elapsed().as_secs())
    }

    /// 自动探测本机/随数据目录放置的 ffmpeg、whisper-cli 与 ggml 模型，填充到配置。
    /// 只填空字段，不覆盖用户手动填写的值；找不到时保持原值。
    pub fn autodetect_tools(&mut self, data_root: &Path) {
        let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        if self.ffmpeg_path.trim().is_empty() || self.ffmpeg_path == "ffmpeg" {
            let mut cands = vec![data_root.join("工具").join("ffmpeg").join(exe)];
            if let Some(p) = std::env::var_os("WP_FFMPEG") {
                cands.insert(0, PathBuf::from(p));
            }
            for c in cands {
                if c.is_file() {
                    self.ffmpeg_path = c.to_string_lossy().to_string();
                    break;
                }
            }
        }
        let whisper_exe = if cfg!(windows) {
            "whisper-cli.exe"
        } else {
            "whisper-cli"
        };
        let mut cli: Option<PathBuf> = std::env::var_os("WP_WHISPER_CLI").map(PathBuf::from);
        if cli.as_ref().map_or(true, |p| !p.is_file()) {
            cli = None;
            for c in [
                data_root.join("工具").join("whisper").join(whisper_exe),
                data_root
                    .join("工具")
                    .join("whisper")
                    .join("cpu")
                    .join(whisper_exe),
            ] {
                if c.is_file() {
                    cli = Some(c);
                    break;
                }
            }
        }
        let mut model: Option<PathBuf> = std::env::var_os("WP_WHISPER_MODEL").map(PathBuf::from);
        if model.as_ref().map_or(true, |p| !p.is_file()) {
            model = None;
            let dir = data_root.join("工具").join("whisper").join("models");
            if let Ok(rd) = std::fs::read_dir(&dir) {
                let mut found: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.file_name()
                                .and_then(|s| s.to_str())
                                .is_some_and(|n| {
                                    n.starts_with("ggml-")
                                        && n.ends_with(".bin")
                                        && !n.contains("silero")
                                })
                    })
                    .collect();
                found.sort();
                model = found.into_iter().next();
            }
        }
        if let Some(p) = self
            .cfg
            .providers
            .iter_mut()
            .find(|p| p.kind == ProviderKind::LocalWhisper)
        {
            if p.cli_path.as_deref().map_or(true, |s| s.trim().is_empty()) {
                if let Some(cli) = &cli {
                    p.cli_path = Some(cli.to_string_lossy().to_string());
                }
            }
            if p.model.trim().is_empty() || !Path::new(p.model.trim()).is_file() {
                if let Some(m) = &model {
                    p.model = m.to_string_lossy().to_string();
                }
            }
        }
    }
}

/// 默认 Provider 列表：远端 OpenAI 兼容 / 本地 LLM / 本地 Whisper。
pub fn default_whisper_threads() -> u32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4)
        .clamp(2, 16)
}

pub fn default_ai_config() -> AiConfig {
    AiConfig {
        providers: vec![
            ProviderConfig {
                id: "remote-openai".into(),
                display_name: "OpenAI".into(),
                kind: ProviderKind::RemoteOpenAi,
                enabled: false,
                priority: 10,
                base_url: "https://api.openai.com/v1".into(),
                model: "gpt-4o-mini".into(),
                api_key: String::new(),
                ..Default::default()
            },
            ProviderConfig {
                id: "local-llm".into(),
                display_name: "本地 LLM".into(),
                kind: ProviderKind::LocalLlm,
                enabled: true,
                priority: 20,
                base_url: String::new(),
                model: "qwen2.5-7b-instruct".into(),
                api_key: String::new(),
                ..Default::default()
            },
            ProviderConfig {
                id: "local-whisper".into(),
                display_name: "本地 Whisper".into(),
                kind: ProviderKind::LocalWhisper,
                enabled: false,
                priority: 30,
                base_url: String::new(),
                // 模型路径由 AI 面板/自动探测填充（ggml-*.bin）
                model: String::new(),
                api_key: String::new(),
                // 整片转写是本地 CPU 长任务：默认 1 小时（旧默认 60s 会直接杀掉 15 分钟视频）；
                // 面板可继续调大/调小。短视频也不受影响（完成即返回）。
                timeout_secs: 3600,
                // 默认用满逻辑核数（旧默认 0 → whisper 只用了 4 线程）。
                threads: default_whisper_threads(),
                ..Default::default()
            },
        ],
        offline_only: true,
        allow_during_playback: false,
        use_local: true,
        use_api: false,
    }
}

/// Provider 类型 → 中文标签（保留 `_` 兜底以兼容 wp-ai 后续新增类型）。
pub fn kind_label(kind: &ProviderKind) -> &'static str {
    match kind {
        ProviderKind::RemoteOpenAi => "远端 OpenAI 兼容",
        ProviderKind::LocalLlm => "本地 LLM",
        ProviderKind::LocalWhisper => "本地 Whisper",
        _ => "其它 / ONNX",
    }
}

/// 优先级上移/下移：交换列表位置后重排优先级数值（10/20/30…，越小越优先）。
/// 返回是否发生移动（越界不移动）。
pub fn move_provider(providers: &mut [ProviderConfig], index: usize, up: bool) -> bool {
    if index >= providers.len() {
        return false;
    }
    let target = if up {
        if index == 0 {
            return false;
        }
        index - 1
    } else {
        if index + 1 >= providers.len() {
            return false;
        }
        index + 1
    };
    providers.swap(index, target);
    renumber_priorities(providers);
    true
}

/// 重排优先级数值：10, 20, 30…（越小越优先）。
pub fn renumber_priorities(providers: &mut [ProviderConfig]) {
    for (i, p) in providers.iter_mut().enumerate() {
        p.priority = ((i as u32 + 1) * 10).min(u8::MAX as u32) as u8;
    }
}

/// 启用的 Provider 概要（面板顶部状态行用）。
pub fn enabled_summary(cfg: &AiConfig) -> String {
    let enabled: Vec<&str> = cfg
        .providers
        .iter()
        .filter(|p| p.enabled)
        .map(|p| p.id.as_str())
        .collect();
    if enabled.is_empty() {
        "无可用 Provider（全部停用）".into()
    } else {
        format!("启用：{}", enabled.join(" / "))
    }
}

pub const LANGS: [(&str, &str); 6] = [
    ("auto", "自动识别"),
    ("zh", "中文"),
    ("en", "英语"),
    ("ja", "日语"),
    ("ko", "韩语"),
    ("zxx", "不翻译"),
];

/// AI 生成字幕语言（默认简体中文；zh-CN 生成后会用 zhconv 统一转成简体）。
pub const GEN_LANGS: [(&str, &str); 6] = [
    ("zh-CN", "简体中文（默认）"),
    ("zh-TW", "繁體中文"),
    ("auto", "原语言（自动识别）"),
    ("en", "English"),
    ("ja", "日本語"),
    ("ko", "한국어"),
];

pub fn lang_label(code: &str) -> String {
    LANGS
        .iter()
        .find(|(c, _)| *c == code)
        .map(|(_, label)| (*label).to_string())
        .unwrap_or_else(|| code.to_string())
}

fn fmt_elapsed(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// 渲染 AI 面板。
pub fn show(player: &mut PlayerUi, t: &Theme, ui: &mut Ui, actions: &mut Vec<PlayerAction>) {
    widgets::section_title(ui, t, "AI 助手");
    ui.add_space(2.0);

    // ── 总开关（默认关闭；关闭后不显示/不执行任何 AI 能力） ──
    let mut enabled = player.ai.enabled;
    if ui
        .checkbox(&mut enabled, "启用 AI 功能（默认关闭）")
        .on_hover_text("关闭后不加载本地模型、不上传字幕、不调用任何 Provider")
        .changed()
    {
        player.ai.set_enabled(enabled);
    }
    if !player.ai.enabled {
        widgets::hint(
            ui,
            t,
            "AI 已关闭：不会运行本地 LLM/Whisper，不会向远端发送字幕，也不会自动生成双语字幕。\n需要时再勾选上方开关。",
        );
        return;
    }
    ui.add_space(4.0);
    widgets::hint(ui, t, "已启用。以下 Provider 仍按各自勾选/优先级使用。");

    // ── 状态行 ──
    let enabled = enabled_summary(&player.ai.cfg);
    widgets::hint(
        ui,
        t,
        &format!("{}｜模型来源：{}", enabled, player.ai.cfg.mode_label()),
    );
    ui.label(
        RichText::new(&player.ai.status)
            .size(12.0)
            .color(if player.ai.busy {
                t.warning
            } else {
                t.text_weak
            }),
    );
    ui.add(egui::ProgressBar::new(player.ai.progress.clamp(0.0, 1.0)).show_percentage());

    // ── AI 生成字幕（真实 ASR，wp-ai transcribe 管线） ──
    ui.add_space(6.0);
    ui.label(
        RichText::new("AI 生成字幕（无字幕视频）")
            .size(13.0)
            .strong()
            .color(t.text),
    );
    widgets::hint(
        ui,
        t,
        "后台整片转写：不影响播放、允许超越播放进度直到全部完成；也可暂停/不播放时直接解析整片。\n需要本地 whisper-cli + ggml 模型（或启用远端 OpenAI 兼容 Provider）。",
    );
    ui.horizontal(|ui| {
        ui.label(RichText::new("生成字幕语言").size(12.0).color(t.text_weak));
        let cur = GEN_LANGS
            .iter()
            .find(|(c, _)| *c == player.ai.gen_lang)
            .map(|(_, l)| *l)
            .unwrap_or("简体中文（默认）");
        egui::ComboBox::from_id_salt("ai_gen_lang")
            .width(170.0)
            .selected_text(cur)
            .show_ui(ui, |ui| {
                for (code, label) in GEN_LANGS {
                    ui.selectable_value(&mut player.ai.gen_lang, code.to_string(), label);
                }
            });
    });
    widgets::hint(
        ui,
        t,
        "简体中文（默认）会强制把识别结果转成简体；繁體中文则转为繁體；其他语言按所选语言转写。",
    );
    ui.horizontal(|ui| {
        if widgets::primary_button(ui, t, "⚡ 随播放生成字幕").clicked() {
            actions.push(PlayerAction::AiGenerateSubtitles { offline: false });
        }
        if widgets::secondary_button(ui, t, "⏸ 不播放直接生成").clicked() {
            actions.push(PlayerAction::AiGenerateSubtitles { offline: true });
        }
    });
    ui.checkbox(
        &mut player.ai.auto_generate,
        "打开无字幕视频时自动后台生成字幕",
    );
    ui.horizontal(|ui| {
        ui.label(RichText::new("ffmpeg 路径").size(11.0).color(t.text_weak));
        ui.add(
            egui::TextEdit::singleline(&mut player.ai.ffmpeg_path)
                .desired_width(200.0)
                .hint_text("ffmpeg（或完整路径）"),
        );
    });
    if player.ai.gen_running {
        let queued = player.ai.gen_deferred;
        let elapsed = player.ai.gen_elapsed_secs().unwrap_or(0);
        let txt = if player.ai.gen_status.is_empty() {
            "AI 正在生成字幕…"
        } else {
            player.ai.gen_status.as_str()
        };
        ui.label(
            RichText::new(if queued {
                format!("{txt}（排队中，不占用带宽）")
            } else {
                format!("{txt}（已用时 {}）", fmt_elapsed(elapsed))
            })
                .size(12.0)
                .color(t.warning),
        );
        ui.add(
            egui::ProgressBar::new(player.ai.gen_progress.clamp(0.0, 1.0))
                .animate(true),
        );
        ui.horizontal(|ui| {
            if widgets::secondary_button(
                ui,
                t,
                if queued { "■ 取消排队" } else { "■ 取消生成" },
            )
            .clicked()
            {
                actions.push(PlayerAction::CancelAiSubtitles);
            }
            widgets::hint(
                ui,
                t,
                if queued {
                    "在线视频在播放期间不抽取音轨，避免抢带宽卡顿；播放结束后自动开始。也可点「不播放直接生成」立即开始（会自动暂停播放）"
                } else {
                    "长视频整片转写需数分钟；默认超时 3600s，可在下方本地 Whisper 调整"
                },
            );
        });
        // 暂停/不播放时 egui 不会自动重绘：至少每秒刷新一次已用时。
        if !queued {
            ui.ctx().request_repaint_after(std::time::Duration::from_secs(1));
        }
    } else if !player.ai.gen_status.is_empty() {
        ui.label(
            RichText::new(&player.ai.gen_status)
                .size(12.0)
                .color(t.text_weak),
        );
    }

    // ── 翻译语言 ──
    ui.add_space(6.0);
    ui.label(RichText::new("字幕翻译").size(13.0).strong().color(t.text));
    ui.horizontal(|ui| {
        ui.label(RichText::new("源语言").size(12.0).color(t.text_weak));
        egui::ComboBox::from_id_salt("ai_source_lang")
            .width(110.0)
            .selected_text(lang_label(&player.ai.source_lang))
            .show_ui(ui, |ui| {
                for (code, label) in LANGS {
                    ui.selectable_value(&mut player.ai.source_lang, code.to_string(), label);
                }
            });
        ui.label(RichText::new("→").size(12.0).color(t.text_weak));
        egui::ComboBox::from_id_salt("ai_target_lang")
            .width(110.0)
            .selected_text(lang_label(&player.ai.target_lang))
            .show_ui(ui, |ui| {
                for (code, label) in LANGS {
                    if code == "auto" {
                        continue; // 目标语言不支持 auto
                    }
                    ui.selectable_value(&mut player.ai.target_lang, code.to_string(), label);
                }
            });
    });

    // ── 隐私提示 + 翻译按钮 ──
    widgets::hint(
        ui,
        t,
        "隐私：模型来源与 Provider 在左侧「AI」配置页设置；远端 Provider 会把字幕文本发送到你配置的服务。\n\
         API Key 默认只保存在内存、不写日志；可在左侧「AI」配置页保存配置（勾选「记住 API Key」才落盘到本机）。",
    );
    ui.checkbox(
        &mut player.ai.privacy_ack,
        "我已了解数据外发范围（远端 Provider 时必选）",
    );
    ui.horizontal(|ui| {
        let has_allowed = player.ai.cfg.providers.iter().any(|p| {
            player.ai.cfg.provider_allowed(p)
                && matches!(
                    p.kind,
                    wp_ai::ProviderKind::RemoteOpenAi | wp_ai::ProviderKind::LocalLlm
                )
        });
        let has_allowed_remote = player
            .ai
            .cfg
            .providers
            .iter()
            .any(|p| player.ai.cfg.provider_allowed(p) && p.kind.is_remote());
        let can_translate = has_allowed
            && !player.ai.busy
            && (player.ai.privacy_ack || !has_allowed_remote);
        let btn = widgets::primary_button(ui, t, "🌐 翻译当前字幕（占位）");
        if btn.clicked() {
            if !can_translate {
                actions.push(PlayerAction::Toast(
                    crate::app::ToastKind::Warn,
                    "请先启用 Provider 并勾选隐私提示".into(),
                ));
            } else {
                player.ai.busy = true;
                player.ai.progress = 0.0;
                player.ai.status = format!(
                    "占位任务已提交：{} → {}（等待 wp-ai 翻译管线 T20 接入）",
                    lang_label(&player.ai.source_lang),
                    lang_label(&player.ai.target_lang)
                );
                actions.push(PlayerAction::Toast(
                    crate::app::ToastKind::Info,
                    "AI 翻译为占位按钮：管线就绪后直接生成双语 ASS 并注入副字幕轨".into(),
                ));
            }
        }
        if player.ai.busy && ui.button("取消").clicked() {
            player.ai.busy = false;
            player.ai.status = "已取消（占位）".into();
        }
    });

    // ── 全局开关 ──
    ui.add_space(6.0);
    widgets::hint(
        ui,
        t,
        &format!(
            "模型来源：{}（本地 / API 多选请在左侧「AI」配置页顶部切换）",
            player.ai.cfg.mode_label()
        ),
    );
    ui.checkbox(
        &mut player.ai.cfg.allow_during_playback,
        "播放期间允许 AI 重任务（默认关，保护 4K 解码）",
    );

    // ── Provider 列表 ──
    ui.add_space(6.0);
    ui.label(RichText::new("Provider").size(13.0).strong().color(t.text));
    let mut move_up: Option<usize> = None;
    let mut move_down: Option<usize> = None;
    let count = player.ai.cfg.providers.len();
    for (idx, provider) in player.ai.cfg.providers.iter_mut().enumerate() {
        egui::Frame::NONE
            .fill(t.card)
            .stroke(egui::Stroke::new(1.0, t.border))
            .corner_radius(crate::theme::radius(6))
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut provider.enabled, "");
                    ui.label(RichText::new(&provider.id).size(12.5).strong().color(
                        if provider.enabled {
                            t.text
                        } else {
                            t.text_weak
                        },
                    ));
                    ui.label(
                        RichText::new(kind_label(&provider.kind))
                            .size(11.0)
                            .color(t.text_weak),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add_enabled(idx + 1 < count, egui::Button::new("↓").small())
                            .on_hover_text("降低优先级")
                            .clicked()
                        {
                            move_down = Some(idx);
                        }
                        if ui
                            .add_enabled(idx > 0, egui::Button::new("↑").small())
                            .on_hover_text("提高优先级")
                            .clicked()
                        {
                            move_up = Some(idx);
                        }
                        ui.label(
                            RichText::new(format!("#{}", provider.priority))
                                .size(10.5)
                                .color(t.text_weak),
                        );
                    });
                });
                // 远端 Provider 才需要 base_url / model / api_key
                if provider.kind == wp_ai::ProviderKind::RemoteOpenAi {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Base URL").size(11.0).color(t.text_weak));
                        ui.add(
                            egui::TextEdit::singleline(&mut provider.base_url)
                                .desired_width(190.0)
                                .hint_text("https://api.openai.com/v1"),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("模型").size(11.0).color(t.text_weak));
                        ui.add(
                            egui::TextEdit::singleline(&mut provider.model)
                                .desired_width(130.0)
                                .hint_text("gpt-4o-mini"),
                        );
                        ui.label(RichText::new("API Key").size(11.0).color(t.text_weak));
                        ui.add(
                            egui::TextEdit::singleline(&mut provider.api_key)
                                .password(true)
                                .desired_width(120.0)
                                .hint_text("仅内存；AI 页可记住"),
                        );
                    });
                } else if provider.kind == wp_ai::ProviderKind::LocalWhisper {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("whisper-cli").size(11.0).color(t.text_weak));
                        let mut cli = provider.cli_path.clone().unwrap_or_default();
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut cli)
                                    .desired_width(210.0)
                                    .hint_text("whisper-cli.exe 路径（或 PATH）"),
                            )
                            .changed()
                        {
                            provider.cli_path = Some(cli);
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("ggml 模型").size(11.0).color(t.text_weak));
                        ui.add(
                            egui::TextEdit::singleline(&mut provider.model)
                                .desired_width(210.0)
                                .hint_text("ggml-base.bin 等模型路径"),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("线程数").size(11.0).color(t.text_weak));
                        ui.add(egui::DragValue::new(&mut provider.threads).range(0..=64));
                        widgets::hint(ui, t, "0 = whisper 默认；建议 = 逻辑核数");
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("超时(秒)").size(11.0).color(t.text_weak));
                        ui.add(
                            egui::DragValue::new(&mut provider.timeout_secs)
                                .range(30..=14400)
                                .speed(10),
                        );
                        widgets::hint(ui, t, "整片转写默认 3600s；超时会终止 whisper-cli");
                    });
                } else {
                    ui.label(
                        RichText::new(format!("模型：{}", provider.model))
                            .size(11.0)
                            .color(t.text_weak),
                    );
                }
            });
        ui.add_space(4.0);
    }
    // 优先队列重排（在遍历结束后应用，避免遍历中改 Vec）
    if let Some(idx) = move_up {
        move_provider(&mut player.ai.cfg.providers, idx, true);
    } else if let Some(idx) = move_down {
        move_provider(&mut player.ai.cfg.providers, idx, false);
    }

    // ── 状态占位 ──
    ui.add_space(4.0);
    let queue_state = if player.ai.busy {
        "任务队列：1 个占位任务进行中（真实队列由 wp-ai T18 提供）"
    } else {
        "任务队列：空闲（真实队列由 wp-ai T18 提供）"
    };
    widgets::hint(ui, t, queue_state);
    widgets::hint(
        ui,
        t,
        "后续：整片/实时前瞻翻译 · 术语表 · 繁简转换 · ASR（P2）· 摘要/问答（P3）",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_has_expected_providers() {
        let cfg = default_ai_config();
        assert_eq!(cfg.providers.len(), 3);
        assert!(cfg.offline_only);
        assert!(!cfg.allow_during_playback);
        assert!(cfg.mode_local() && !cfg.mode_api(), "默认仅本地模型");
        assert_eq!(cfg.mode_label(), "仅本地模型");
        // 默认只有本地 LLM 启用
        let enabled: Vec<&str> = cfg
            .providers
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(enabled, vec!["local-llm"]);
        // 优先级递增
        assert!(cfg.providers[0].priority < cfg.providers[1].priority);
        // 长视频整片转写：旧默认 timeout=60s 会直接杀掉 15 分钟视频；线程默认用满逻辑核。
        let whisper = cfg
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::LocalWhisper)
            .expect("local-whisper provider");
        assert_eq!(whisper.timeout_secs, 3600, "整片转写默认超时 3600s");
        assert!(whisper.threads >= 2, "默认应使用多线程转写");
    }

    #[test]
    fn default_ai_ui_starts_without_deferred_generation() {
        let ai = AiUi::default();
        assert!(!ai.gen_running);
        assert!(!ai.gen_deferred);
        assert!(ai.gen_abort.is_none());
        assert_eq!(fmt_elapsed(0), "00:00");
        assert_eq!(fmt_elapsed(65), "01:05");
        assert_eq!(fmt_elapsed(3661), "1:01:01");
    }

    #[test]
    fn single_api_enforced_keeps_highest_priority_remote_only() {
        let mut ai = AiUi::default();
        // 两个远端都启用：remote-openai (#10) 与新增的 custom (#5)。
        if let Some(p) = ai.cfg.providers.iter_mut().find(|p| p.id == "remote-openai") {
            p.enabled = true;
            p.priority = 10;
        }
        ai.cfg.providers.push(ProviderConfig {
            id: "custom-api".into(),
            display_name: "custom".into(),
            kind: ProviderKind::RemoteOpenAi,
            enabled: true,
            priority: 5,
            base_url: "https://relay.example/v1".into(),
            model: "m".into(),
            api_key: "k".into(),
            ..ProviderConfig::default()
        });
        ai.enforce_single_api();
        let enabled_remote: Vec<&str> = ai
            .cfg
            .providers
            .iter()
            .filter(|p| p.kind.is_remote() && p.enabled)
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(enabled_remote, vec!["custom-api"], "只能保留优先级最高的 API");

        // 没有任何远端启用时，保持全不选（不擅自开启）。
        for p in ai.cfg.providers.iter_mut().filter(|p| p.kind.is_remote()) {
            p.enabled = false;
        }
        ai.enforce_single_api();
        assert!(!ai.cfg.providers.iter().any(|p| p.kind.is_remote() && p.enabled));
        // 本地 Provider 不受影响。
        assert!(ai.cfg.providers.iter().any(|p| p.kind.is_local() && p.enabled));
    }

    #[test]
    fn move_provider_reorders_and_renumbers() {
        let mut cfg = default_ai_config();
        assert!(move_provider(&mut cfg.providers, 2, true));
        let ids: Vec<&str> = cfg.providers.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["remote-openai", "local-whisper", "local-llm"]);
        assert_eq!(
            cfg.providers.iter().map(|p| p.priority).collect::<Vec<_>>(),
            vec![10, 20, 30]
        );
        // 越界不移动
        assert!(!move_provider(&mut cfg.providers, 0, true));
        assert!(!move_provider(&mut cfg.providers, 2, false));
        assert!(!move_provider(&mut cfg.providers, 9, false));
    }

    #[test]
    fn enabled_summary_reports() {
        let mut cfg = default_ai_config();
        assert!(enabled_summary(&cfg).contains("local-llm"));
        for p in &mut cfg.providers {
            p.enabled = false;
        }
        assert!(enabled_summary(&cfg).contains("无可用"));
    }

    #[test]
    fn kind_labels_cover_known_kinds() {
        assert_eq!(kind_label(&ProviderKind::RemoteOpenAi), "远端 OpenAI 兼容");
        assert_eq!(kind_label(&ProviderKind::LocalLlm), "本地 LLM");
        assert_eq!(kind_label(&ProviderKind::LocalWhisper), "本地 Whisper");
    }

    #[test]
    fn lang_label_falls_back_to_code() {
        assert_eq!(lang_label("zh"), "中文");
        assert_eq!(lang_label("xx"), "xx");
    }

    #[test]
    fn ai_config_save_load_roundtrip_and_api_key_opt_in() {
        let dir = std::env::temp_dir().join(format!("wp-ai-cfg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut ai = AiUi::default();
        ai.enabled = true;
        ai.remember_api_keys = true;
        ai.gen_lang = "en".into();
        ai.target_lang = "ja".into();
        ai.auto_generate = true;
        ai.cfg.set_mode(true, true); // 本地优先 + API 补充
        if let Some(p) = ai
            .cfg
            .providers
            .iter_mut()
            .find(|p| p.kind == ProviderKind::RemoteOpenAi)
        {
            p.enabled = true;
            p.base_url = "https://api.deepseek.com/v1".into();
            p.model = "deepseek-chat".into();
            p.api_key = "sk-test-secret".into();
        }
        let path = ai.save_saved(&dir).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("sk-test-secret"), "勾选后 Key 才写入文件");

        let mut ai2 = AiUi::default();
        assert!(ai2.load_saved(&dir));
        assert!(ai2.enabled);
        assert_eq!(ai2.gen_lang, "en");
        assert_eq!(ai2.target_lang, "ja");
        assert!(ai2.auto_generate);
        assert!(ai2.cfg.mode_local() && ai2.cfg.mode_api());
        assert_eq!(ai2.cfg.mode_label(), "本地优先 + API 补充");
        let remote = ai2
            .cfg
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::RemoteOpenAi)
            .unwrap();
        assert_eq!(remote.api_key, "sk-test-secret");
        assert_eq!(remote.base_url, "https://api.deepseek.com/v1");
        assert_eq!(remote.model, "deepseek-chat");

        // 取消“记住 API Key”后保存：文件中不应再出现密钥。
        ai2.remember_api_keys = false;
        let path = ai2.save_saved(&dir).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sk-test-secret"));
        assert!(text.contains("remember_api_keys"));

        // 没有 Key 的载入：默认 Provider 的 api_key 为空。
        let mut ai3 = AiUi::default();
        assert!(ai3.load_saved(&dir));
        let remote = ai3
            .cfg
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::RemoteOpenAi)
            .unwrap();
        assert!(remote.api_key.is_empty());

        // 文件不存在：返回 false，不破坏默认配置。
        let empty_dir = dir.join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let mut ai4 = AiUi::default();
        assert!(!ai4.load_saved(&empty_dir));
        assert_eq!(ai4.cfg.providers.len(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
