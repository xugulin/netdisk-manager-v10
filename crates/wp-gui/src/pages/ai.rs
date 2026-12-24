//! AI 配置页（只做 AI 模型相关设置）。
//!
//! - 顶部第一行：AI 模式多选（💻 本地 / 🌐 API）。
//! - 第一行下面：两个横向 Tab：`💻 本地 AI 配置`（在线模型商店） / `🌐 API 配置`（供应商列表）。
//! - 本地 Tab：从 Hugging Face 在线拉取 Whisper GGML 模型商店，按本机 CPU/内存推荐打分；
//!   已安装在前、未安装在后，组内按推荐分排序；支持安装（进度/网速）/卸载。
//! - API Tab：DSH 风格模型供应商配置：点击「添加模型供应商」选择默认供应商或自定义模型 API；
//!   列表只展示精简摘要（名称/模型/Key 状态/操作），不再展示旧版内联字段表单。
//! - 与播放器「AI 助手」共用 `app.player.ai`；配置保存到 `AI配置.json`。

use crate::app::{App, ToastKind};
use crate::pages::ai_store::{self, StoreEvent};
use crate::pages::player::ai_panel::{self, AiUi};
use crate::theme::Theme;
use crate::widgets;
use egui::{RichText, Ui};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use wp_ai::{ProviderConfig, ProviderKind};

/// DSH 的 pi-ai 内置第三方模型提供商目录（本软件「添加模型供应商」的默认厂商列表与 DSH 完全一致）。
///
/// 来源：当前安装的 DSH `@earendil-works/pi-ai`（1.9.0）`getBuiltinProviders()` 的 44 家，
/// 按 DSH 顺序排列；base/model 来自 DSH `dsh-llm-pi-ai` 的 provider-data 与内置模型目录。
/// 注意：本软件 wp-ai 目前只实现 OpenAI Chat Completions 协议（`protocol == "openai-completions"`）；
/// 其余协议（Anthropic Messages / Gemini / Bedrock / Responses 等）的厂商仍可按 DSH 列表添加/保存配置，
/// 但实际调用会失败，界面会提示改用兼容中转地址/自定义模型 API。
struct DshProvider {
    id: &'static str,
    base: &'static str,
    model: &'static str,
    protocol: &'static str,
}

const DSH_PROVIDERS: &[DshProvider] = &[
    DshProvider { id: "amazon-bedrock", base: "", model: "amazon.nova-2-lite-v1:0", protocol: "bedrock-converse-stream" },
    DshProvider { id: "ant-ling", base: "https://api.ant-ling.com/v1", model: "Ling-3.0-flash", protocol: "openai-completions" },
    DshProvider { id: "anthropic", base: "https://api.anthropic.com", model: "claude-fable-5", protocol: "anthropic-messages" },
    DshProvider { id: "azure", base: "", model: "chat-latest", protocol: "azure-openai-responses" },
    DshProvider { id: "baseten", base: "https://inference.baseten.co/v1", model: "deepseek-ai/DeepSeek-V4-Pro-0813", protocol: "openai-completions" },
    DshProvider { id: "cerebras", base: "https://api.cerebras.ai/v1", model: "gpt-oss-120b", protocol: "openai-completions" },
    DshProvider { id: "cloudflare-ai-gateway", base: "", model: "claude-fable-5", protocol: "anthropic-messages" },
    DshProvider { id: "cloudflare-workers-ai", base: "", model: "@cf/daily-co/phonellm-mini-alpha-2", protocol: "openai-completions" },
    DshProvider { id: "deepseek", base: "https://api.deepseek.com", model: "deepseek-flash", protocol: "openai-completions" },
    DshProvider { id: "fireworks", base: "https://api.fireworks.ai/inference", model: "accounts/fireworks/models/deepseek-v4p1-flash", protocol: "anthropic-messages" },
    DshProvider { id: "github-copilot", base: "https://api.individual.githubcopilot.com", model: "claude-fable-5", protocol: "anthropic-messages" },
    DshProvider { id: "google", base: "https://generativelanguage.googleapis.com/v1beta", model: "deep-research-max-preview-04-2026", protocol: "google-generative-ai" },
    DshProvider { id: "google-ai-ultra", base: "https://generativelanguage.googleapis.com/v1beta", model: "gemini-3.5-flash-lite", protocol: "google-interactions" },
    DshProvider { id: "google-vertex", base: "", model: "gemini-3-flash-preview", protocol: "google-vertex" },
    DshProvider { id: "groq", base: "https://api.groq.com/openai/v1", model: "openai/gpt-oss-120b", protocol: "openai-completions" },
    DshProvider { id: "huggingface", base: "https://router.huggingface.co/v1", model: "Amazon-FMR/Ergo", protocol: "openai-completions" },
    DshProvider { id: "kimi-coding", base: "https://api.kimi.com/coding/v1", model: "k3", protocol: "openai-completions" },
    DshProvider { id: "meta", base: "https://api.meta.ai/v1", model: "muse-ember-1.0", protocol: "openai-responses" },
    DshProvider { id: "minimax", base: "https://api.minimax.io/anthropic", model: "MiniMax-M2.7", protocol: "anthropic-messages" },
    DshProvider { id: "minimax-cn", base: "https://api.minimaxi.com/anthropic", model: "MiniMax-M2.7", protocol: "anthropic-messages" },
    DshProvider { id: "mistral", base: "https://api.mistral.ai", model: "codestral-2508", protocol: "mistral-conversations" },
    DshProvider { id: "moonshotai", base: "https://api.moonshot.ai/v1", model: "kimi-k2.6", protocol: "openai-completions" },
    DshProvider { id: "moonshotai-cn", base: "https://api.moonshot.cn/v1", model: "kimi-k2.6", protocol: "openai-completions" },
    DshProvider { id: "nvidia", base: "https://integrate.api.nvidia.com/v1", model: "minimaxai/minimax-m3.1-flash", protocol: "openai-completions" },
    DshProvider { id: "openai", base: "https://api.openai.com/v1", model: "chat-latest", protocol: "openai-responses" },
    DshProvider { id: "openai-codex", base: "https://chatgpt.com/backend-api", model: "gpt-5.6-luna", protocol: "openai-codex-responses" },
    DshProvider { id: "opencode", base: "", model: "claude-fable-5", protocol: "anthropic-messages" },
    DshProvider { id: "opencode-go", base: "", model: "claude-haiku-5-5", protocol: "anthropic-messages" },
    DshProvider { id: "openrouter", base: "https://openrouter.ai/api/v1", model: "~anthropic/claude-fable-latest", protocol: "anthropic-messages" },
    DshProvider { id: "qwen-token-plan", base: "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1", model: "deepseek-v4-flash-0731", protocol: "openai-completions" },
    DshProvider { id: "qwen-token-plan-cn", base: "https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1", model: "deepseek-v4-flash-0731", protocol: "openai-completions" },
    DshProvider { id: "qwen-token-plan-individual", base: "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1", model: "deepseek-v4-flash-0731", protocol: "openai-completions" },
    DshProvider { id: "qwen-token-plan-individual-cn", base: "https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1", model: "deepseek-v4-flash-0731", protocol: "openai-completions" },
    DshProvider { id: "radius", base: "https://radius.pi.dev/v1", model: "balanced", protocol: "pi-messages" },
    DshProvider { id: "together", base: "https://api.together.ai/v1", model: "deepseek-ai/DeepSeek-V4.1-Flash", protocol: "openai-completions" },
    DshProvider { id: "typesafe", base: "", model: "", protocol: "" },
    DshProvider { id: "vercel-ai-gateway", base: "https://ai-gateway.vercel.sh", model: "alibaba/qwen-3-14b", protocol: "anthropic-messages" },
    DshProvider { id: "xai", base: "https://api.x.ai/v1", model: "grok-4.3", protocol: "openai-responses" },
    DshProvider { id: "xiaomi", base: "https://api.xiaomimimo.com/v1", model: "mimo-v2.6-flash", protocol: "openai-completions" },
    DshProvider { id: "xiaomi-token-plan-ams", base: "https://token-plan-ams.xiaomimimo.com/v1", model: "mimo-v2.6-flash", protocol: "openai-completions" },
    DshProvider { id: "xiaomi-token-plan-cn", base: "https://token-plan-cn.xiaomimimo.com/v1", model: "mimo-v2.6-flash", protocol: "openai-completions" },
    DshProvider { id: "xiaomi-token-plan-sgp", base: "https://token-plan-sgp.xiaomimimo.com/v1", model: "mimo-v2.6-flash", protocol: "openai-completions" },
    DshProvider { id: "zai", base: "https://api.z.ai/api/coding/paas/v4", model: "glm-4.7", protocol: "openai-completions" },
    DshProvider { id: "zai-coding-cn", base: "https://open.bigmodel.cn/api/coding/paas/v4", model: "glm-5.3", protocol: "openai-completions" },
];

fn dsh_provider(id: &str) -> Option<&'static DshProvider> {
    DSH_PROVIDERS.iter().find(|p| p.id == id)
}

fn protocol_supported(protocol: &str) -> bool {
    protocol == "openai-completions"
}

pub fn show(app: &mut App, ui: &mut Ui) {
    let t = app.theme;
    let root = app.paths.root.clone();
    let cfg_path = AiUi::config_path(&root);
    let mut save_now = false;
    let mut toasts: Vec<(ToastKind, String)> = Vec::new();

    // 开发/截图联调钩子（不影响正常 UI 操作）：WP_AI_MODE=local|api|both，WP_AI_TAB=local|api。
    if let Ok(m) = std::env::var("WP_AI_MODE") {
        match m.to_ascii_lowercase().as_str() {
            "local" => app.player.ai.cfg.set_mode(true, false),
            "api" => app.player.ai.cfg.set_mode(false, true),
            "both" => app.player.ai.cfg.set_mode(true, true),
            _ => {}
        }
    }
    if let Ok(tab) = std::env::var("WP_AI_TAB") {
        app.player.ai.config_tab = if tab.eq_ignore_ascii_case("api") { 1 } else { 0 };
    }
    // 截图联调：WP_AI_OPEN_ADD=1 时打开「添加模型供应商」弹窗。
    if std::env::var("WP_AI_OPEN_ADD").is_ok()
        && !app.player.ai.api_dialog_open
        && app.player.ai.api_dialog_editing.is_none()
    {
        app.player.ai.create_api_draft_default();
        app.player.ai.api_dialog_open = true;
    }

    egui::ScrollArea::vertical()
        .id_salt("ai_config_page_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let page_w = ui.available_width().min(1180.0);
            ui.set_max_width(page_w);
            let ai = &mut app.player.ai;

            // ── 第一行：标题 + AI 模式多选（本地 / API）+ 保存
            let prev_local = ai.cfg.mode_local();
            let prev_api = ai.cfg.mode_api();
            let mut mode_local = prev_local;
            let mut mode_api = prev_api;
            let mut mode_changed = false;
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("🤖 AI 配置")
                        .size(20.0)
                        .strong()
                        .color(t.text),
                );
                ui.add_space(6.0);
                ui.label(RichText::new("AI 模式").size(12.5).color(t.text_weak));
                if ui.checkbox(&mut mode_local, "💻 本地").changed() {
                    mode_changed = true;
                }
                if ui.checkbox(&mut mode_api, "🌐 API").changed() {
                    mode_changed = true;
                }
                ui.separator();
                ui.label(
                    RichText::new(ai.cfg.mode_label())
                        .size(12.0)
                        .color(t.accent),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::primary_button(ui, &t, "💾 保存配置").clicked() {
                        save_now = true;
                    }
                });
            });
            if mode_changed {
                // 至少保留一个模型来源：试图取消最后一个选项时自动恢复原选择。
                if !mode_local && !mode_api {
                    if prev_local {
                        mode_local = true;
                    } else {
                        mode_api = true;
                    }
                }
                ai.cfg.set_mode(mode_local, mode_api);
                if mode_api && !mode_local {
                    ai.config_tab = 1;
                } else if mode_local && !mode_api {
                    ai.config_tab = 0;
                }
                save_now = true;
                ai.config_msg = format!(
                    "AI 模式已切换为「{}」；已自动保存",
                    ai.cfg.mode_label()
                );
                toasts.push((
                    ToastKind::Info,
                    format!("AI 模式：{}", ai.cfg.mode_label()),
                ));
            }

            // ── 第一行下面：横向多 Tab（本地 AI 配置 / API 配置）
            let mut tab = ai.config_tab;
            ui.horizontal(|ui| {
                if ui
                    .selectable_label(tab == 0, RichText::new("💻 本地 AI 配置").size(14.0))
                    .clicked()
                {
                    tab = 0;
                }
                if ui
                    .selectable_label(tab == 1, RichText::new("🌐 API 配置").size(14.0))
                    .clicked()
                {
                    tab = 1;
                }
                ui.separator();
                let count_here = ai
                    .cfg
                    .providers
                    .iter()
                    .filter(|p| p.kind.is_remote() == (tab == 1))
                    .count();
                let enabled_here = if tab == 1 {
                    ai.cfg.mode_api()
                } else {
                    ai.cfg.mode_local()
                };
                ui.label(
                    RichText::new(format!(
                        "{}：{count_here} 个 · {}",
                        if tab == 1 { "API 模型" } else { "本地模型" },
                        if enabled_here {
                            "当前模式已启用"
                        } else {
                            "当前模式未勾选（仅编辑）"
                        }
                    ))
                    .size(11.5)
                    .color(if enabled_here { t.success } else { t.warning }),
                );
            });
            if tab != ai.config_tab {
                ai.config_tab = tab;
            }
            widgets::hint(
                ui,
                &t,
                "只选本地 → 只调用本地模型；只选 API → 只调用在线 API 模型；两者都选 → 本地优先，全部本地失败后再由 API 补充。\nAI 总开关、字幕/翻译语言、隐私、播放期开关在播放器「AI 助手」中设置；上方 Tab 只切换配置视图。",
            );
            ui.add_space(8.0);

            if ai.config_tab == 0 {
                show_local_store(ai, ui, &t, &root, &cfg_path, &mut save_now, &mut toasts);
            } else {
                show_api_config(ai, ui, &t, &mut save_now, &mut toasts);
            }
        });

    // API 供应商添加/编辑弹窗。
    show_api_dialog(app, ui, &mut save_now, &mut toasts);
    // 模型安装/卸载完成 → 同步本地 Whisper Provider 并保存。
    apply_store_events(app, &root, &mut save_now, &mut toasts);

    if save_now {
        match app.player.ai.save_saved(&root) {
            Ok(path) => {
                let msg = app.player.ai.config_msg.clone();
                toasts.push((
                    ToastKind::Success,
                    format!("AI 配置已保存：{}", path.display()),
                ));
                app.player.ai.config_msg = msg;
            }
            Err(e) => {
                app.player.ai.config_msg = format!("保存失败：{e}");
                toasts.push((ToastKind::Error, app.player.ai.config_msg.clone()));
            }
        }
    }
    for (kind, msg) in toasts {
        app.toast(kind, msg);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 本地 Tab：在线模型商店列表
// ─────────────────────────────────────────────────────────────────────────────

fn show_local_store(
    ai: &mut AiUi,
    ui: &mut Ui,
    t: &Theme,
    root: &Path,
    cfg_path: &Path,
    save_now: &mut bool,
    toasts: &mut Vec<(ToastKind, String)>,
) {
    let snap = ai_store::snapshot(root);

    // QA 钩子：WP_AI_STORE_INSTALL=ggml-tiny.bin，页面打开后自动点一次安装（仅首次）。
    if let Ok(file) = std::env::var("WP_AI_STORE_INSTALL") {
        let file = file.trim().to_string();
        if !file.is_empty() {
            static QA_ONCE: OnceLock<Mutex<bool>> = OnceLock::new();
            let mut tried = QA_ONCE.get_or_init(|| Mutex::new(false)).lock().unwrap();
            if !*tried {
                *tried = true;
                if let Err(e) = ai_store::start_install(root, &file) {
                    toasts.push((ToastKind::Warn, format!("自动安装未开始：{e}")));
                } else {
                    toasts.push((ToastKind::Info, format!("开始下载模型 {file}…")));
                }
            }
        }
    }

    let mut refresh_clicked = false;
    let mut install_id: Option<String> = None;
    let mut uninstall_id: Option<String> = None;
    let mut select_local_id: Option<String> = None;
    let active_local_file: Option<String> = ai
        .cfg
        .providers
        .iter()
        .find(|p| p.kind == ProviderKind::LocalWhisper && p.enabled)
        .and_then(|p| {
            Path::new(&p.model)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
        });

    widgets::card(ui, t, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("💻 本地 AI 模型商店")
                    .size(15.0)
                    .strong()
                    .color(t.text),
            );
            ui.separator();
            ui.label(
                RichText::new(snap.hardware.line())
                    .size(12.0)
                    .color(t.text_weak),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if widgets::secondary_button(ui, t, "🔄 刷新模型列表").clicked() {
                    refresh_clicked = true;
                }
            });
        });
        ui.label(
            RichText::new(format!("为你的配置推荐：{}", snap.recommended))
                .size(12.0)
                .color(t.accent),
        );
        widgets::hint(
            ui,
            t,
            "模型列表从 Hugging Face · ggerganov/whisper.cpp 在线拉取，只保留适合本软件本地 AI 字幕（Whisper GGML）的模型。\n安装后自动启用本地 Whisper；模型保存在 数据目录/工具/whisper/models。排序规则：已安装优先，组内按推荐分从高到低；未安装同理。",
        );
        if !snap.source.is_empty() {
            let fetched = if snap.fetched_at.is_empty() {
                String::new()
            } else {
                format!(" · 拉取于 {}", snap.fetched_at)
            };
            ui.label(
                RichText::new(format!("目录来源：{}{}", snap.source, fetched))
                    .size(11.0)
                    .color(t.text_weak),
            );
        }
        if let Some(err) = &snap.error {
            widgets::error_banner(ui, t, err);
        }
        if let Some(err) = &snap.download_error {
            widgets::error_banner(ui, t, &format!("模型安装失败：{err}"));
        }
    });
    ui.add_space(6.0);

    if snap.loading {
        widgets::loading(ui, t, "正在从网上拉取模型商店列表…");
        ui.add_space(4.0);
    }

    if snap.rows.is_empty() {
        if !snap.loading {
            widgets::hint(ui, t, "暂时没有可显示的模型；点击「刷新模型列表」重试。");
        }
    } else {
        // 列宽：序号 / 模型（三行） / 状态 / 评分 / 大小 / 操作。
        let model_w = (ui.available_width() - 560.0).clamp(240.0, 560.0);
        egui::Grid::new("ai_store_grid")
            .num_columns(7)
            .spacing([12.0, 10.0])
            .striped(true)
            .show(ui, |ui| {
                for h in [
                    "序号",
                    "模型（名称 / 简介 / 推荐理由）",
                    "状态",
                    "评分",
                    "大小",
                    "操作",
                    "选用",
                ] {
                    ui.label(RichText::new(h).size(11.5).strong().color(t.text_weak));
                }
                ui.end_row();

                for (i, row) in snap.rows.iter().enumerate() {
                    ui.label(RichText::new(format!("{}", i + 1)).size(12.5).color(t.text_weak));

                    ui.allocate_ui_with_layout(
                        egui::vec2(model_w, 68.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_max_width(model_w);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&row.name)
                                        .size(13.5)
                                        .strong()
                                        .color(t.text),
                                )
                                .wrap(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&row.intro).size(11.5).color(t.text_weak),
                                )
                                .wrap(),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&row.reason).size(11.0).color(if row.recommended {
                                        t.accent
                                    } else {
                                        t.text_weak
                                    }),
                                )
                                .wrap(),
                            );
                        },
                    );

                    // 状态：未安装留空；下载中显示进度+网速；已安装显示已安装。
                    if let Some(d) = &row.download {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new(format!("下载中 {:.0}%", d.percent * 100.0))
                                    .size(12.0)
                                    .color(t.warning),
                            );
                            ui.add(
                                egui::ProgressBar::new(d.percent.clamp(0.0, 1.0))
                                    .desired_width(88.0)
                                    .fill(t.accent),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "{} · {} / {}",
                                    fmt_speed(d.speed_bps),
                                    fmt_size(d.downloaded),
                                    fmt_size(d.total)
                                ))
                                    .size(10.5)
                                    .color(t.text_weak),
                            );
                        });
                    } else if row.installed {
                        ui.label(RichText::new("已安装").size(12.0).color(t.success));
                    } else {
                        // 未安装：状态列留空（按需求）。
                        ui.label("");
                    }

                    ui.label(
                        RichText::new(format!("★ {:.1}", row.rating))
                            .size(12.5)
                            .color(if row.recommended { t.accent } else { t.text }),
                    );
                    ui.label(
                        RichText::new(fmt_size(row.size))
                            .size(12.0)
                            .color(t.text_weak),
                    );

                    if row.download.is_some() {
                        ui.add_enabled(false, egui::Button::new("下载中…").small());
                    } else if row.installed {
                        if ui
                            .add(egui::Button::new(RichText::new("卸载").size(12.0)).small())
                            .on_hover_text("删除已下载的模型文件")
                            .clicked()
                        {
                            uninstall_id = Some(row.file.clone());
                        }
                    } else if widgets::primary_button(ui, t, "安装").clicked() {
                        install_id = Some(row.file.clone());
                    }
                    // 第 7 列：已安装模型单选当前使用的本地模型；未安装留空。
                    if row.installed && row.download.is_none() {
                        let selected = active_local_file.as_deref() == Some(row.file.as_str());
                        if ui
                            .radio(selected, "")
                            .on_hover_text("设为当前使用的本地模型（单选；自动启用本地 Whisper）")
                            .clicked()
                            && !selected
                        {
                            select_local_id = Some(row.file.clone());
                        }
                    } else {
                        ui.label("");
                    }
                    ui.end_row();
                }
            });
    }

    ui.add_space(4.0);
    if let Some(file) = uninstall_id {
        match ai_store::uninstall(root, &file) {
            Ok(()) => toasts.push((ToastKind::Info, format!("已卸载模型 {file}"))),
            Err(e) => toasts.push((ToastKind::Warn, format!("卸载失败：{e}"))),
        }
    }
    if let Some(file) = install_id {
        match ai_store::start_install(root, &file) {
            Ok(()) => toasts.push((ToastKind::Info, format!("开始下载模型 {file}…"))),
            Err(e) => toasts.push((ToastKind::Warn, format!("安装未开始：{e}"))),
        }
    }
    if let Some(file) = select_local_id {
        match select_local_model(ai, root, &file) {
            Ok(msg) => {
                ai.config_msg = msg;
                *save_now = true;
                toasts.push((ToastKind::Info, format!("已选用本地模型 {file}")));
            }
            Err(e) => toasts.push((ToastKind::Warn, format!("切换本地模型失败：{e}"))),
        }
    }
    if refresh_clicked {
        ai_store::refresh(root);
        toasts.push((ToastKind::Info, "正在刷新模型列表…".into()));
    }

    widgets::hint(
        ui,
        t,
        &format!(
            "模型安装目录：{}\n已安装模型会排在列表最前，并按推荐分从高到低排序；未安装模型排在其后，同样按推荐分从高到低。\n第 7 列「选用」可单选当前使用的已安装模型（自动启用本地 Whisper Provider 并保存）；安装完成后也会自动启用该模型。",
            snap.models_dir
        ),
    );
    widgets::hint(
        ui,
        t,
        &format!(
            "配置文件：{}（本地模型安装/卸载后会自动保存本地 Whisper 选择）",
            cfg_path.display()
        ),
    );

    if snap.loading || ai_store::has_active_downloads() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(400));
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// API Tab：DSH 风格模型供应商列表（精简列表 + 添加/编辑弹窗）
// ─────────────────────────────────────────────────────────────────────────────

fn show_api_config(
    ai: &mut AiUi,
    ui: &mut Ui,
    t: &Theme,
    save_now: &mut bool,
    toasts: &mut Vec<(ToastKind, String)>,
) {
    ui.label(
        RichText::new("模型供应商")
            .size(13.5)
            .strong()
            .color(t.text),
    );
    widgets::hint(
        ui,
        t,
        "点「＋ 添加模型供应商」选择 DSH 同款第三方模型提供商（44 家）或自定义模型 API；API 模型只能单选——点击左侧单选按钮切换当前唯一使用的供应商。\n列表只保留摘要，点「编辑」修改 Key/地址/模型。",
    );
    ui.add_space(4.0);

    // 远端供应商按 priority 排序显示；显示下标用完整 providers 的下标，便于操作。
    let mut remote_indices: Vec<usize> = ai
        .cfg
        .providers
        .iter()
        .enumerate()
        .filter(|(_, p)| p.kind.is_remote())
        .map(|(i, _)| i)
        .collect();
    remote_indices.sort_by_key(|&i| (ai.cfg.providers[i].priority, i));

    let mut edit_idx: Option<usize> = None;
    let mut delete_idx: Option<usize> = None;
    let mut select_idx: Option<usize> = None;
    let total_count = ai.cfg.providers.len();

    if remote_indices.is_empty() {
        widgets::card(ui, t, |ui| {
            ui.set_min_width(ui.available_width());
            widgets::hint(
                ui,
                t,
                "还没有模型供应商。点击下方「＋ 添加模型供应商」，选择 DeepSeek / OpenAI / 通义千问 等默认供应商，或自定义模型 API。",
            );
        });
    } else {
        for &idx in remote_indices.iter() {
            let p = &mut ai.cfg.providers[idx];
            let disp = remote_display_name(p).to_string();
            let has_key = !p.api_key.trim().is_empty();
            let model = p.model.clone();
            let id = p.id.clone();
            egui::Frame::NONE
                .fill(t.card)
                .stroke(egui::Stroke::new(1.0, t.border))
                .corner_radius(crate::theme::radius(8))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let was_selected = p.enabled;
                        if ui
                            .radio(was_selected, "")
                            .on_hover_text("设为当前唯一使用的 API 模型（单选）")
                            .clicked()
                            && !was_selected
                        {
                            select_idx = Some(idx);
                        }
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(&disp)
                                        .size(13.5)
                                        .strong()
                                        .color(if p.enabled { t.text } else { t.text_weak }),
                                );
                                if p.enabled {
                                    ui.label(
                                        RichText::new("● 当前使用").size(10.5).color(t.success),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("○ 未使用").size(10.5).color(t.text_weak),
                                    );
                                }
                                ui.label(
                                    RichText::new(&id).size(10.5).color(t.text_weak),
                                );
                            });
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(format!("模型：{}", model))
                                        .size(11.5)
                                        .color(t.text_weak),
                                );
                                ui.label(
                                    RichText::new(if has_key {
                                        " · API Key 已填写"
                                    } else {
                                        " · API Key 未填写"
                                    })
                                    .size(11.5)
                                    .color(if has_key { t.success } else { t.warning }),
                                );
                            });
                        });
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if ui
                                    .add_enabled(
                                        total_count > 1,
                                        egui::Button::new("删除").small(),
                                    )
                                    .on_hover_text("删除该模型供应商（至少保留一个 Provider）")
                                    .clicked()
                                {
                                    delete_idx = Some(idx);
                                }
                                if ui
                                    .add(egui::Button::new("编辑").small())
                                    .on_hover_text("修改显示名称 / API 地址 / 模型 / API Key")
                                    .clicked()
                                {
                                    edit_idx = Some(idx);
                                }
                            },
                        );
                    });
                });
            ui.add_space(5.0);
        }
    }

    if let Some(idx) = select_idx {
        if idx < ai.cfg.providers.len() {
            for p in &mut ai.cfg.providers {
                if p.kind.is_remote() {
                    p.enabled = false;
                }
            }
            ai.cfg.providers[idx].enabled = true;
            let name = remote_display_name(&ai.cfg.providers[idx]).to_string();
            ai.config_msg = format!("已切换当前使用的 API 模型：{name}；已自动保存");
            *save_now = true;
            toasts.push((ToastKind::Info, format!("当前 API 模型：{name}")));
        }
    } else if let Some(idx) = delete_idx {
        if ai.cfg.providers.len() > 1 && idx < ai.cfg.providers.len() {
            let was_selected = ai.cfg.providers[idx].enabled;
            let removed = ai.cfg.providers.remove(idx);
            ai_panel::renumber_priorities(&mut ai.cfg.providers);
            // 若删除的是当前使用的 API 模型：自动选择剩余远端中优先级最高的一个。
            if was_selected {
                if let Some(next_idx) = ai
                    .cfg
                    .providers
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| p.kind.is_remote())
                    .min_by_key(|(i, p)| (p.priority, *i))
                    .map(|(i, _)| i)
                {
                    ai.cfg.providers[next_idx].enabled = true;
                }
            }
            ai.config_msg = format!("已删除模型供应商 {}；已自动保存", removed.id);
            *save_now = true;
            toasts.push((
                ToastKind::Info,
                format!("已删除模型供应商 {}", remote_display_name(&removed)),
            ));
        }
    } else if let Some(idx) = edit_idx {
        if let Some(p) = ai.cfg.providers.get(idx) {
            ai.api_dialog_editing = Some(p.id.clone());
            ai.api_dialog_preset = "custom".into();
            ai.api_draft_name = remote_display_name(p).to_string();
            ai.api_draft_base = p.base_url.clone();
            ai.api_draft_model = p.model.clone();
            ai.api_draft_key = p.api_key.clone();
            ai.api_dialog_error.clear();
            ai.api_dialog_open = true;
        }
    }

    ui.add_space(4.0);
    if widgets::primary_button(ui, t, "＋ 添加模型供应商").clicked() {
        ai.api_dialog_editing = None;
        ai.create_api_draft_default();
        ai.api_dialog_open = true;
    }
    ui.add_space(4.0);
    widgets::hint(
        ui,
        t,
        "说明：API 模型只能单选——点击每行左侧单选按钮选择唯一使用的供应商；添加新供应商会自动设为当前使用（其余自动停用）。\nAPI 供应商用于字幕翻译/摘要等需要 LLM 的任务；本地 Whisper 语音模型在「本地 AI 配置」Tab 中安装。",
    );
}

/// 打开弹窗时初始化默认草稿（DSH 目录中的 DeepSeek 预设，便于直接使用）。
impl AiUi {
    fn create_api_draft_default(&mut self) {
        self.api_dialog_error.clear();
        let p = dsh_provider("deepseek")
            .or_else(|| {
                DSH_PROVIDERS
                    .iter()
                    .find(|p| !p.base.is_empty() && protocol_supported(p.protocol))
            })
            .unwrap_or(&DSH_PROVIDERS[0]);
        self.api_dialog_preset = p.id.to_string();
        self.api_draft_name = p.id.to_string();
        self.api_draft_base = p.base.to_string();
        self.api_draft_model = p.model.to_string();
        self.api_draft_key.clear();
    }

    fn create_custom_draft(&mut self) {
        self.api_dialog_error.clear();
        self.api_dialog_preset = "custom".into();
        self.api_draft_name = "自定义 API".into();
        self.api_draft_base.clear();
        self.api_draft_model.clear();
        self.api_draft_key.clear();
    }
}

fn show_api_dialog(
    app: &mut App,
    ui: &mut Ui,
    save_now: &mut bool,
    toasts: &mut Vec<(ToastKind, String)>,
) {
    if !app.player.ai.api_dialog_open {
        return;
    }
    let t = app.theme;
    let ctx = ui.ctx().clone();
    let editing = app.player.ai.api_dialog_editing.clone();
    let mut open = app.player.ai.api_dialog_open;
    let mut close_done = false;

    egui::Window::new(if editing.is_some() {
        "编辑模型供应商"
    } else {
        "添加模型供应商"
    })
    .collapsible(false)
    .resizable(false)
    .default_width(620.0)
    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
    .open(&mut open)
    .show(&ctx, |ui| {
        let ai = &mut app.player.ai;
        let mut close = false;

        if editing.is_none() {
            let is_custom = ai.api_dialog_preset == "custom";
            ui.horizontal(|ui| {
                if ui
                    .selectable_label(!is_custom, "第三方模型提供商")
                    .on_hover_text("与 DSH 相同的 pi-ai 内置厂商目录（44 家）")
                    .clicked()
                    && is_custom
                {
                    ai.create_api_draft_default();
                }
                if ui
                    .selectable_label(is_custom, "自定义模型 API")
                    .on_hover_text("中转站 / 自部署 / 其他 OpenAI 兼容接口")
                    .clicked()
                    && !is_custom
                {
                    ai.create_custom_draft();
                }
            });
            ui.add_space(6.0);
            if !is_custom {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("厂商").size(12.0).color(t.text_weak));
                    let cur = if dsh_provider(&ai.api_dialog_preset).is_some() {
                        ai.api_dialog_preset.clone()
                    } else {
                        "选择厂商…".to_string()
                    };
                    egui::ComboBox::from_id_salt("dsh_provider_select")
                        .width(320.0)
                        .selected_text(RichText::new(cur).size(13.0))
                        .show_ui(ui, |ui| {
                            for p in DSH_PROVIDERS {
                                let selected = ai.api_dialog_preset == p.id;
                                if ui.selectable_label(selected, p.id).clicked() && !selected {
                                    ai.api_dialog_error.clear();
                                    ai.api_dialog_preset = p.id.to_string();
                                    ai.api_draft_name = p.id.to_string();
                                    ai.api_draft_base = p.base.to_string();
                                    ai.api_draft_model = p.model.to_string();
                                    ai.api_draft_key.clear();
                                }
                            }
                        });
                    widgets::hint(ui, &t, "与 DSH 第三方模型提供商完全一致（44 家，按 DSH 顺序）");
                });
                if let Some(p) = dsh_provider(&ai.api_dialog_preset) {
                    if protocol_supported(p.protocol) {
                        widgets::hint(
                            ui,
                            &t,
                            &format!(
                                "DSH 目录：{} · 协议 {}（OpenAI Chat Completions 兼容）；Base URL 与模型来自 DSH 默认值，可继续修改。",
                                p.id, p.protocol
                            ),
                        );
                    } else {
                        widgets::error_banner(
                            ui,
                            &t,
                            &format!(
                                "DSH 中 {} 使用 {} 协议；本软件当前仅实现 OpenAI Chat Completions（openai-completions）。仍可按 DSH 列表添加/保存配置，但实际调用可能失败；请改用兼容中转地址或「自定义模型 API」。",
                                p.id,
                                if p.protocol.is_empty() { "专用/原生认证" } else { p.protocol }
                            ),
                        );
                    }
                    if p.base.is_empty() {
                        widgets::hint(
                            ui,
                            &t,
                            "该厂商在 DSH 中无固定 API 地址（使用专用认证/端点）；请填写兼容中转 Base URL 后再添加。",
                        );
                    }
                }
            } else {
                widgets::hint(
                    ui,
                    &t,
                    "自定义模型 API：填写任意 OpenAI 兼容 /v1 地址与模型名（DSH 同样提供该方式）。",
                );
            }
            ui.add_space(6.0);
        } else {
            widgets::hint(ui, &t, "修改供应商显示名称、API 地址、模型或 API Key（id 保持不变）。");
            ui.add_space(4.0);
        }

        egui::Grid::new("api_provider_dialog_grid")
            .num_columns(2)
            .spacing([10.0, 8.0])
            .show(ui, |ui| {
                ui.label(RichText::new("显示名称").size(12.0).color(t.text_weak));
                ui.add(
                    egui::TextEdit::singleline(&mut ai.api_draft_name)
                        .desired_width(440.0)
                        .hint_text("如 deepseek / 我的中转 API"),
                );
                ui.end_row();

                ui.label(RichText::new("API Base URL").size(12.0).color(t.text_weak));
                ui.add(
                    egui::TextEdit::singleline(&mut ai.api_draft_base)
                        .desired_width(440.0)
                        .hint_text("https://api.deepseek.com"),
                );
                ui.end_row();

                ui.label(RichText::new("模型").size(12.0).color(t.text_weak));
                ui.add(
                    egui::TextEdit::singleline(&mut ai.api_draft_model)
                        .desired_width(440.0)
                        .hint_text("deepseek-chat / gpt-4o-mini / qwen-plus …"),
                );
                ui.end_row();

                ui.label(RichText::new("API Key").size(12.0).color(t.text_weak));
                ui.add(
                    egui::TextEdit::singleline(&mut ai.api_draft_key)
                        .password(true)
                        .desired_width(440.0)
                        .hint_text(if ai.remember_api_keys {
                            "已勾选保存 API Key：保存时写入本机 AI配置.json"
                        } else {
                            "仅本次运行内存，不落盘（可在下方勾选保存）"
                        }),
                );
                ui.end_row();
            });
        ui.add_space(4.0);
        ui.checkbox(
            &mut ai.remember_api_keys,
            "保存 API Key 到本机（明文，AI配置.json）",
        );
        widgets::hint(
            ui,
            &t,
            "默认不勾选：API Key 仅本次运行内存，不写日志/不落盘；勾选后明文写入本机 AI配置.json，请只在个人电脑使用。\n添加后会自动设为当前唯一使用的 API 模型（API 单选），保留本地勾选并自动保存配置。",
        );
        if !ai.api_dialog_error.is_empty() {
            widgets::error_banner(ui, &t, &ai.api_dialog_error);
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if widgets::primary_button(
                ui,
                &t,
                if editing.is_some() { "保存修改" } else { "添加供应商" },
            )
            .clicked()
            {
                match save_api_draft(ai, editing.as_deref()) {
                    Ok(msg) => {
                        ai.api_dialog_error.clear();
                        ai.config_msg = msg;
                        *save_now = true;
                        toasts.push((ToastKind::Success, "模型供应商已保存".into()));
                        close = true;
                    }
                    Err(e) => {
                        ai.api_dialog_error = e;
                    }
                }
            }
            if widgets::secondary_button(ui, &t, "取消").clicked() {
                close = true;
            }
        });
        if close {
            close_done = true;
        }
    });

    if close_done || !open {
        app.player.ai.api_dialog_open = false;
        app.player.ai.api_dialog_editing = None;
        app.player.ai.api_dialog_error.clear();
    } else {
        app.player.ai.api_dialog_open = open;
    }
}

/// 校验并保存 API 供应商草稿（弹窗「添加供应商 / 保存修改」共用；可单元测试）。
/// - 默认预设：id 使用预设 key；若已存在同 id 则更新（不重复添加）；
/// - 自定义模型 API：自动分配 `custom-api`、`custom-api-2` … 唯一 id；
/// - 添加/更新后自动启用 API 模式（保留本地勾选）并切到 API Tab；
/// - 返回可读结果/错误文案；不负责落盘与 toast。
fn save_api_draft(ai: &mut AiUi, editing: Option<&str>) -> Result<String, String> {
    let name = ai.api_draft_name.trim().to_string();
    let base = ai.api_draft_base.trim().trim_end_matches('/').to_string();
    let model = ai.api_draft_model.trim().to_string();
    let key = ai.api_draft_key.clone();
    if name.is_empty() {
        return Err("请填写显示名称".into());
    }
    if base.is_empty() {
        return Err("请填写 API Base URL".into());
    }
    if model.is_empty() {
        return Err("请填写模型名".into());
    }
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err("API Base URL 需以 http:// 或 https:// 开头".into());
    }
    let result;
    if let Some(edit_id) = editing {
        if let Some(p) = ai.cfg.providers.iter_mut().find(|p| p.id == edit_id) {
            p.display_name = name;
            p.base_url = base;
            p.model = model;
            p.api_key = key;
            result = Ok(format!("已更新模型供应商 {edit_id}；已自动保存"));
        } else {
            return Err(format!("找不到要编辑的供应商：{edit_id}"));
        }
    } else {
        let is_custom = ai.api_dialog_preset == "custom";
        // API 模型只能单选：添加/更新预设时先把其它远端全部停用，再把目标设为当前唯一使用。
        for p in &mut ai.cfg.providers {
            if p.kind.is_remote() {
                p.enabled = false;
            }
        }
        let existing_idx = if !is_custom {
            ai.cfg
                .providers
                .iter()
                .position(|p| p.kind.is_remote() && p.id == ai.api_dialog_preset)
        } else {
            None
        };
        if let Some(idx) = existing_idx {
            let p = &mut ai.cfg.providers[idx];
            p.display_name = name;
            p.base_url = base;
            p.model = model;
            p.api_key = key;
            p.enabled = true;
            result = Ok(format!("已更新默认供应商 {}；已自动保存", p.id));
        } else {
            let id = if is_custom {
                next_provider_id(&ai.cfg.providers, "custom-api")
            } else {
                next_provider_id(&ai.cfg.providers, &ai.api_dialog_preset)
            };
            let remote_max = ai
                .cfg
                .providers
                .iter()
                .filter(|p| p.kind.is_remote())
                .map(|p| p.priority)
                .max()
                .unwrap_or(0);
            let priority = remote_max.saturating_add(10).min(250);
            ai.cfg.providers.push(ProviderConfig {
                id: id.clone(),
                display_name: name,
                kind: ProviderKind::RemoteOpenAi,
                enabled: true,
                priority,
                base_url: base,
                model,
                api_key: key,
                ..ProviderConfig::default()
            });
            result = Ok(format!("已添加模型供应商 {id}；已自动保存"));
        }
    }
    let local = ai.cfg.mode_local();
    ai.cfg.set_mode(local, true);
    ai.enforce_single_api();
    ai.config_tab = 1;
    result
}

/// 选用已安装的本地模型：设为本地 Whisper Provider 的模型路径并启用，保留 API 勾选。
fn select_local_model(ai: &mut AiUi, root: &Path, file: &str) -> Result<String, String> {
    let path = ai_store::models_dir(root).join(file);
    if !path.is_file() {
        return Err("模型文件不存在（可能已被卸载）".into());
    }
    ai.autodetect_tools(root);
    if !ai
        .cfg
        .providers
        .iter()
        .any(|p| p.kind == ProviderKind::LocalWhisper)
    {
        let mut p = new_provider(ProviderKind::LocalWhisper, &ai.cfg.providers);
        p.display_name = "本地 Whisper".into();
        ai.cfg.providers.push(p);
    }
    if let Some(p) = ai
        .cfg
        .providers
        .iter_mut()
        .find(|p| p.kind == ProviderKind::LocalWhisper)
    {
        p.model = path.to_string_lossy().to_string();
        p.enabled = true;
        if p.display_name.trim().is_empty() {
            p.display_name = "本地 Whisper".into();
        }
    }
    let api = ai.cfg.mode_api();
    ai.cfg.set_mode(true, api);
    Ok(format!("已选用本地模型 {file}；已自动保存"))
}

// ─────────────────────────────────────────────────────────────────────────────
// 安装/卸载完成 → 同步本地 Whisper Provider
// ─────────────────────────────────────────────────────────────────────────────

fn apply_store_events(
    app: &mut App,
    root: &Path,
    save_now: &mut bool,
    toasts: &mut Vec<(ToastKind, String)>,
) {
    let events = ai_store::take_events();
    if events.is_empty() {
        return;
    }
    for ev in events {
        match ev {
            StoreEvent::Installed { file, path } => {
                app.player.ai.autodetect_tools(root);
                // 本地 Whisper Provider 不存在时补一个（旧配置可能删过）。
                if !app
                    .player
                    .ai
                    .cfg
                    .providers
                    .iter()
                    .any(|p| p.kind == ProviderKind::LocalWhisper)
                {
                    let mut p = new_provider(ProviderKind::LocalWhisper, &app.player.ai.cfg.providers);
                    p.display_name = "本地 Whisper".into();
                    app.player.ai.cfg.providers.push(p);
                }
                if let Some(p) = app
                    .player
                    .ai
                    .cfg
                    .providers
                    .iter_mut()
                    .find(|p| p.kind == ProviderKind::LocalWhisper)
                {
                    p.model = path.clone();
                    p.enabled = true;
                    if p.display_name.trim().is_empty() {
                        p.display_name = "本地 Whisper".into();
                    }
                }
                // 安装本地模型 → 至少启用本地来源（保留 API 勾选）。
                let api = app.player.ai.cfg.mode_api();
                app.player.ai.cfg.set_mode(true, api);
                app.player.ai.config_msg = format!("已安装并启用本地 Whisper 模型 {file}；已自动保存");
                *save_now = true;
                toasts.push((
                    ToastKind::Success,
                    format!("模型 {file} 安装完成，已启用本地 Whisper"),
                ));
            }
            StoreEvent::Uninstalled { file, path } => {
                let removed_name = Path::new(&path)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| file.clone());
                let mut affected = false;
                if let Some(p) = app
                    .player
                    .ai
                    .cfg
                    .providers
                    .iter_mut()
                    .find(|p| p.kind == ProviderKind::LocalWhisper)
                {
                    let same = Path::new(&p.model)
                        .file_name()
                        .map(|s| s.to_string_lossy() == removed_name.as_str())
                        .unwrap_or(false);
                    if same {
                        affected = true;
                        // 如果还有其它已安装模型，自动切到推荐分最高的已安装模型。
                        let snap = ai_store::snapshot(root);
                        if let Some(next) = snap.rows.iter().find(|r| r.installed) {
                            p.model = Path::new(&snap.models_dir)
                                .join(&next.file)
                                .to_string_lossy()
                                .to_string();
                            p.enabled = true;
                        } else {
                            p.model.clear();
                            p.enabled = false;
                        }
                    }
                }
                app.player.ai.config_msg = if affected {
                    format!("已卸载模型 {file}；本地 Whisper 已自动切换/停用；已自动保存")
                } else {
                    format!("已卸载模型 {file}；已自动保存")
                };
                *save_now = true;
                toasts.push((ToastKind::Info, format!("已卸载模型 {file}")));
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// helpers
// ─────────────────────────────────────────────────────────────────────────────

fn remote_display_name(p: &ProviderConfig) -> &str {
    if !p.display_name.trim().is_empty() {
        return p.display_name.as_str();
    }
    let base = p.base_url.to_ascii_lowercase();
    if base.contains("deepseek") {
        "DeepSeek"
    } else if base.contains("openai.com") {
        "OpenAI"
    } else if base.contains("dashscope") {
        "通义千问"
    } else if base.contains("bigmodel") {
        "智谱 GLM"
    } else if base.contains("moonshot") {
        "Kimi / Moonshot"
    } else if base.contains("siliconflow") {
        "硅基流动"
    } else if base.contains("openrouter") {
        "OpenRouter"
    } else if !p.model.trim().is_empty() {
        p.model.as_str()
    } else {
        p.id.as_str()
    }
}

fn next_provider_id(providers: &[ProviderConfig], prefix: &str) -> String {
    if !providers.iter().any(|p| p.id == prefix) {
        return prefix.to_string();
    }
    let mut i = 2;
    loop {
        let cand = format!("{prefix}-{i}");
        if !providers.iter().any(|p| p.id == cand) {
            return cand;
        }
        i += 1;
    }
}

fn new_provider(kind: ProviderKind, providers: &[ProviderConfig]) -> ProviderConfig {
    let (prefix, display_name, base_url, model, timeout_secs, cli_path, threads) = match kind {
        ProviderKind::RemoteOpenAi => (
            "remote-openai",
            "远端 API",
            "https://api.deepseek.com/v1",
            "deepseek-chat",
            60,
            None,
            0,
        ),
        ProviderKind::LocalLlm => (
            "local-llm",
            "本地 LLM",
            "http://127.0.0.1:8080/v1",
            "qwen2.5-7b-instruct",
            300,
            None,
            0,
        ),
        ProviderKind::LocalWhisper => (
            "local-whisper",
            "本地 Whisper",
            "",
            "",
            3600,
            Some("whisper-cli".to_string()),
            ai_panel::default_whisper_threads(),
        ),
        ProviderKind::Onnx => ("onnx", "ONNX 本地模型", "", "", 60, None, 0),
    };
    let priority = providers
        .iter()
        .map(|p| p.priority)
        .max()
        .unwrap_or(0)
        .saturating_add(10)
        .min(250);
    ProviderConfig {
        id: next_provider_id(providers, prefix),
        display_name: display_name.to_string(),
        kind,
        enabled: true,
        priority,
        base_url: base_url.to_string(),
        model: model.to_string(),
        api_key: String::new(),
        timeout_secs,
        max_retries: 2,
        batch_size: 20,
        cli_path,
        threads,
    }
}

fn fmt_size(bytes: u64) -> String {
    if bytes == 0 {
        return "—".into();
    }
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else {
        format!("{:.1} MB", b / MB)
    }
}

fn fmt_speed(bytes_per_sec: f64) -> String {
    if bytes_per_sec <= 0.0 {
        return "计算网速中…".into();
    }
    if bytes_per_sec >= 1024.0 * 1024.0 {
        format!("{:.2} MB/s", bytes_per_sec / (1024.0 * 1024.0))
    } else if bytes_per_sec >= 1024.0 {
        format!("{:.0} KB/s", bytes_per_sec / 1024.0)
    } else {
        format!("{:.0} B/s", bytes_per_sec)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn draft(ai: &mut AiUi, name: &str, base: &str, model: &str, key: &str) {
        ai.api_draft_name = name.into();
        ai.api_draft_base = base.into();
        ai.api_draft_model = model.into();
        ai.api_draft_key = key.into();
    }

    #[test]
    fn api_draft_adds_default_preset_enables_api_and_keeps_local() {
        let mut ai = AiUi::default();
        ai.cfg.set_mode(true, false); // 初始仅本地
        ai.api_dialog_preset = "deepseek".into();
        draft(&mut ai, "DeepSeek", "https://api.deepseek.com/v1", "deepseek-chat", "sk-test");
        let msg = save_api_draft(&mut ai, None).unwrap();
        assert!(msg.contains("deepseek"));
        let p = ai.cfg.providers.iter().find(|p| p.id == "deepseek").expect("deepseek added");
        assert!(p.enabled);
        assert_eq!(p.display_name, "DeepSeek");
        assert_eq!(p.kind, ProviderKind::RemoteOpenAi);
        assert_eq!(p.api_key, "sk-test");
        assert!(ai.cfg.mode_local() && ai.cfg.mode_api(), "保留本地并启用 API");
        assert_eq!(ai.config_tab, 1);

        // 再次选择同一预设：更新而非重复添加。
        let before = ai.cfg.providers.len();
        ai.api_dialog_preset = "deepseek".into();
        draft(&mut ai, "DeepSeek 改", "https://api.deepseek.com/v1/", "deepseek-reasoner", "sk-2");
        let msg = save_api_draft(&mut ai, None).unwrap();
        assert!(msg.contains("更新"));
        assert_eq!(ai.cfg.providers.len(), before, "不应重复添加同 id 预设");
        let p = ai.cfg.providers.iter().find(|p| p.id == "deepseek").unwrap();
        assert_eq!(p.display_name, "DeepSeek 改");
        assert_eq!(p.model, "deepseek-reasoner");
        assert_eq!(p.api_key, "sk-2");
    }

    #[test]
    fn custom_api_gets_unique_ids_and_can_be_edited() {
        let mut ai = AiUi::default();
        ai.api_dialog_preset = "custom".into();
        draft(&mut ai, "我的中转 API", "https://relay.example.com/v1", "gpt-4o-mini", "sk-a");
        save_api_draft(&mut ai, None).unwrap();
        draft(&mut ai, "第二个中转", "https://relay2.example.com/v1", "qwen-plus", "sk-b");
        save_api_draft(&mut ai, None).unwrap();
        let ids: Vec<&str> = ai
            .cfg
            .providers
            .iter()
            .filter(|p| p.kind.is_remote() && p.id.starts_with("custom-api"))
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(ids, vec!["custom-api", "custom-api-2"]);

        // 编辑已有自定义供应商：id 不变，字段更新。
        draft(&mut ai, "改后的中转", "https://relay3.example.com/v1", "deepseek-chat", "sk-c");
        save_api_draft(&mut ai, Some("custom-api")).unwrap();
        let p = ai.cfg.providers.iter().find(|p| p.id == "custom-api").unwrap();
        assert_eq!(p.display_name, "改后的中转");
        assert_eq!(p.base_url, "https://relay3.example.com/v1");
        assert_eq!(p.model, "deepseek-chat");
        assert_eq!(p.api_key, "sk-c");
        assert!(ai.cfg.providers.iter().any(|p| p.id == "custom-api-2"));
    }

    #[test]
    fn api_draft_validation_rejects_bad_input() {
        let mut ai = AiUi::default();
        draft(&mut ai, "", "https://x.test/v1", "m", "k");
        assert!(save_api_draft(&mut ai, None).unwrap_err().contains("显示名称"));
        draft(&mut ai, "X", "ftp://x.test", "m", "k");
        assert!(save_api_draft(&mut ai, None).unwrap_err().contains("http"));
        draft(&mut ai, "X", "https://x.test/v1", "", "k");
        assert!(save_api_draft(&mut ai, None).unwrap_err().contains("模型"));
        assert!(ai.cfg.providers.iter().all(|p| p.kind != ProviderKind::RemoteOpenAi || p.id != "custom-api"));
    }

    #[test]
    fn dsh_provider_catalog_matches_dsh_44_in_order() {
        assert_eq!(DSH_PROVIDERS.len(), 44, "必须与 DSH pi-ai 目录 44 家完全一致");
        let ids: Vec<&str> = DSH_PROVIDERS.iter().map(|p| p.id).collect();
        assert_eq!(ids[0], "amazon-bedrock");
        assert_eq!(ids[1], "ant-ling");
        assert_eq!(ids[2], "anthropic");
        assert_eq!(ids[3], "azure");
        assert_eq!(ids[4], "baseten");
        assert_eq!(ids[8], "deepseek");
        assert_eq!(ids[24], "openai");
        assert_eq!(ids[28], "openrouter");
        assert_eq!(ids[37], "xai");
        assert_eq!(ids[43], "zai-coding-cn");
        for must in ["anthropic", "deepseek", "openai", "google", "openrouter", "xai"] {
            assert!(ids.contains(&must), "缺少 DSH 厂商 {must}");
        }
        assert!(protocol_supported("openai-completions"));
        assert!(!protocol_supported("anthropic-messages"));
        let ds = dsh_provider("deepseek").unwrap();
        assert_eq!(ds.base, "https://api.deepseek.com");
        assert_eq!(ds.model, "deepseek-flash");
        assert!(protocol_supported(ds.protocol));
    }

    #[test]
    fn api_single_select_on_add_and_edit() {
        let mut ai = AiUi::default();
        // 预置默认 OpenAI 也启用，模拟旧配置多选。
        if let Some(p) = ai.cfg.providers.iter_mut().find(|p| p.id == "remote-openai") {
            p.enabled = true;
        }
        ai.api_dialog_preset = "deepseek".into();
        draft(&mut ai, "deepseek", "https://api.deepseek.com", "deepseek-flash", "sk-1");
        save_api_draft(&mut ai, None).unwrap();
        let sel: Vec<&str> = ai
            .cfg
            .providers
            .iter()
            .filter(|p| p.kind.is_remote() && p.enabled)
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(sel, vec!["deepseek"], "新增把其它远端自动停用");
        assert!(ai.cfg.mode_local() && ai.cfg.mode_api(), "保留本地并启用 API");

        ai.api_dialog_preset = "custom".into();
        draft(&mut ai, "中转", "https://relay.example/v1", "m", "sk-2");
        save_api_draft(&mut ai, None).unwrap();
        let sel: Vec<&str> = ai
            .cfg
            .providers
            .iter()
            .filter(|p| p.kind.is_remote() && p.enabled)
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(sel, vec!["custom-api"], "再次新增仍只保留一个 API");

        // 编辑未选中的 deepseek：不应抢走当前选中的 custom-api。
        draft(&mut ai, "deepseek2", "https://api.deepseek.com", "deepseek-flash", "sk-3");
        save_api_draft(&mut ai, Some("deepseek")).unwrap();
        let sel: Vec<&str> = ai
            .cfg
            .providers
            .iter()
            .filter(|p| p.kind.is_remote() && p.enabled)
            .map(|p| p.id.as_str())
            .collect();
        assert_eq!(sel, vec!["custom-api"]);
        let ds = ai.cfg.providers.iter().find(|p| p.id == "deepseek").unwrap();
        assert_eq!(ds.display_name, "deepseek2");
        assert!(!ds.enabled);
    }

    #[test]
    fn local_model_radio_selection_updates_provider() {
        let dir = std::env::temp_dir().join(format!("wp-ai-local-radio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let md = ai_store::models_dir(&dir);
        std::fs::create_dir_all(&md).unwrap();
        std::fs::write(md.join("ggml-tiny.bin"), b"x").unwrap();
        let mut ai = AiUi::default();
        ai.cfg.set_mode(true, true);
        let msg = select_local_model(&mut ai, &dir, "ggml-tiny.bin").unwrap();
        assert!(msg.contains("ggml-tiny.bin"));
        let p = ai
            .cfg
            .providers
            .iter()
            .find(|p| p.kind == ProviderKind::LocalWhisper)
            .unwrap();
        assert!(p.enabled);
        assert!(p.model.ends_with("ggml-tiny.bin"));
        assert!(ai.cfg.mode_local() && ai.cfg.mode_api(), "保留本地与 API 勾选");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
