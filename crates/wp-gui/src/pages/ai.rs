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

/// API 供应商预设（OpenAI 兼容 /v1 地址）。
struct ApiPreset {
    key: &'static str,
    name: &'static str,
    base: &'static str,
    model: &'static str,
    note: &'static str,
}

const API_PRESETS: &[ApiPreset] = &[
    ApiPreset {
        key: "deepseek",
        name: "DeepSeek",
        base: "https://api.deepseek.com/v1",
        model: "deepseek-chat",
        note: "深度求索",
    },
    ApiPreset {
        key: "openai",
        name: "OpenAI",
        base: "https://api.openai.com/v1",
        model: "gpt-4o-mini",
        note: "OpenAI 官方",
    },
    ApiPreset {
        key: "qwen",
        name: "通义千问",
        base: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        model: "qwen-plus",
        note: "阿里云百炼",
    },
    ApiPreset {
        key: "glm",
        name: "智谱 GLM",
        base: "https://open.bigmodel.cn/api/paas/v4",
        model: "glm-4-flash",
        note: "智谱开放平台",
    },
    ApiPreset {
        key: "kimi",
        name: "Kimi / Moonshot",
        base: "https://api.moonshot.cn/v1",
        model: "moonshot-v1-8k",
        note: "月之暗面",
    },
    ApiPreset {
        key: "siliconflow",
        name: "硅基流动",
        base: "https://api.siliconflow.cn/v1",
        model: "Qwen/Qwen2.5-7B-Instruct",
        note: "SiliconFlow",
    },
];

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
                show_local_store(ui, &t, &root, &cfg_path, &mut toasts);
            } else {
                show_api_config(ai, ui, &t, &cfg_path, &mut save_now, &mut toasts);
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
    ui: &mut Ui,
    t: &Theme,
    root: &Path,
    cfg_path: &Path,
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
        let model_w = (ui.available_width() - 500.0).clamp(260.0, 580.0);
        egui::Grid::new("ai_store_grid")
            .num_columns(6)
            .spacing([12.0, 10.0])
            .striped(true)
            .show(ui, |ui| {
                for h in ["序号", "模型（名称 / 简介 / 推荐理由）", "状态", "评分", "大小", "操作"] {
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
    if refresh_clicked {
        ai_store::refresh(root);
        toasts.push((ToastKind::Info, "正在刷新模型列表…".into()));
    }

    widgets::hint(
        ui,
        t,
        &format!(
            "模型安装目录：{}\n已安装模型会排在列表最前，并按推荐分从高到低排序；未安装模型排在其后，同样按推荐分从高到低。\n安装完成后自动写入本地 Whisper Provider（模型路径 + 启用），可直接在播放器 AI 助手中生成字幕。",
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
    cfg_path: &Path,
    save_now: &mut bool,
    toasts: &mut Vec<(ToastKind, String)>,
) {
    // 顶部概览 + API Key 保存选项（不展示旧版内联字段表单）。
    widgets::card(ui, t, |ui| {
        ui.set_min_width(ui.available_width());
        let enabled_ids: Vec<&str> = ai
            .cfg
            .providers
            .iter()
            .filter(|p| p.kind.is_remote() && p.enabled)
            .map(|p| remote_display_name(p))
            .collect();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("🌐 API AI 配置")
                    .size(15.0)
                    .strong()
                    .color(t.text),
            );
            ui.separator();
            ui.label(
                RichText::new(if enabled_ids.is_empty() {
                    "还没有已启用的 API 模型供应商".to_string()
                } else {
                    format!("已启用：{}", enabled_ids.join(" / "))
                })
                .size(12.0)
                .color(t.text_weak),
            );
            ui.label(
                RichText::new(format!("模型来源：{}", ai.cfg.mode_label()))
                    .size(11.5)
                    .color(t.accent),
            );
        });
        if !ai.cfg.mode_api() {
            widgets::hint(
                ui,
                t,
                "当前 AI 模式未勾选「API」：可以继续添加/编辑供应商，但实际调用只走本地模型，直到在第一行勾选 API。",
            );
        }
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.checkbox(
                &mut ai.remember_api_keys,
                "保存 API Key 到本机（明文，AI配置.json）",
            );
            widgets::hint(
                ui,
                t,
                "默认不勾选：API Key 仅本次运行内存，不写日志/不落盘；勾选后明文写入本机文件，请只在个人电脑使用。",
            );
        });
        if !ai.config_msg.is_empty() {
            ui.label(
                RichText::new(&ai.config_msg)
                    .size(11.5)
                    .color(t.text_weak),
            );
        }
        widgets::hint(ui, t, &format!("配置文件：{}", cfg_path.display()));
    });
    ui.add_space(8.0);

    ui.horizontal(|ui| {
        ui.label(
            RichText::new("模型供应商")
                .size(13.5)
                .strong()
                .color(t.text),
        );
        widgets::hint(
            ui,
            t,
            "点「＋ 添加模型供应商」选择默认供应商，或自定义模型 API；列表只保留摘要，点「编辑」修改 Key/地址/模型。",
        );
    });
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
    let mut move_up: Option<usize> = None;
    let mut move_down: Option<usize> = None;
    let total_count = ai.cfg.providers.len();
    let group_count = remote_indices.len();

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
        for (pos, &idx) in remote_indices.iter().enumerate() {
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
                        ui.checkbox(&mut p.enabled, "")
                            .on_hover_text("启用/停用该模型供应商");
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
                                        RichText::new("● 启用").size(10.5).color(t.success),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("○ 停用").size(10.5).color(t.text_weak),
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
                                if ui
                                    .add_enabled(
                                        pos + 1 < group_count,
                                        egui::Button::new("↓").small(),
                                    )
                                    .on_hover_text("降低 API 组内优先级")
                                    .clicked()
                                {
                                    move_down = Some(idx);
                                }
                                if ui
                                    .add_enabled(pos > 0, egui::Button::new("↑").small())
                                    .on_hover_text("提高 API 组内优先级")
                                    .clicked()
                                {
                                    move_up = Some(idx);
                                }
                            },
                        );
                    });
                });
            ui.add_space(5.0);
        }
    }

    if let Some(idx) = delete_idx {
        if ai.cfg.providers.len() > 1 && idx < ai.cfg.providers.len() {
            let removed = ai.cfg.providers.remove(idx);
            ai_panel::renumber_priorities(&mut ai.cfg.providers);
            ai.config_msg = format!("已删除模型供应商 {}；已自动保存", removed.id);
            *save_now = true;
            toasts.push((
                ToastKind::Info,
                format!("已删除模型供应商 {}", remote_display_name(&removed)),
            ));
        }
    } else if let Some(idx) = move_up {
        move_provider_within_group(&mut ai.cfg.providers, idx, true);
        ai.config_msg = "已调整 API 供应商优先级；已自动保存".into();
        *save_now = true;
    } else if let Some(idx) = move_down {
        move_provider_within_group(&mut ai.cfg.providers, idx, false);
        ai.config_msg = "已调整 API 供应商优先级；已自动保存".into();
        *save_now = true;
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
        "说明：列表顺序即 API 组内优先级（↑/↓ 可调整）；全部勾选启用、Key 已填写的供应商会按顺序参与调用。\nAPI 供应商只用于字幕翻译/摘要等需要 LLM 的任务；本地 Whisper 语音模型在「本地 AI 配置」Tab 中安装。",
    );
}

/// 打开弹窗时初始化默认草稿（DeepSeek 预设）。
impl AiUi {
    fn create_api_draft_default(&mut self) {
        self.api_dialog_error.clear();
        let p = API_PRESETS.first();
        if let Some(p) = p {
            self.api_dialog_preset = p.key.to_string();
            self.api_draft_name = p.name.to_string();
            self.api_draft_base = p.base.to_string();
            self.api_draft_model = p.model.to_string();
        } else {
            self.api_dialog_preset = "custom".into();
            self.api_draft_name = "自定义 API".into();
            self.api_draft_base.clear();
            self.api_draft_model.clear();
        }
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
    .default_width(580.0)
    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
    .open(&mut open)
    .show(&ctx, |ui| {
        let ai = &mut app.player.ai;
        let mut close = false;

        if editing.is_none() {
            ui.label(RichText::new("选择默认供应商，或自定义模型 API：").size(12.5).color(t.text));
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for preset in API_PRESETS {
                    let selected = ai.api_dialog_preset == preset.key;
                    if ui.selectable_label(selected, preset.name).clicked() {
                        ai.api_dialog_error.clear();
                        ai.api_dialog_preset = preset.key.to_string();
                        ai.api_draft_name = preset.name.to_string();
                        ai.api_draft_base = preset.base.to_string();
                        ai.api_draft_model = preset.model.to_string();
                        ai.api_draft_key.clear();
                    }
                }
                let selected_custom = ai.api_dialog_preset == "custom";
                if ui.selectable_label(selected_custom, "自定义模型 API").clicked() {
                    ai.api_dialog_error.clear();
                    ai.api_dialog_preset = "custom".into();
                    if ai.api_draft_name.trim().is_empty()
                        || API_PRESETS.iter().any(|p| p.name == ai.api_draft_name)
                    {
                        ai.api_draft_name = "自定义 API".into();
                    }
                    ai.api_draft_base.clear();
                    ai.api_draft_model.clear();
                    ai.api_draft_key.clear();
                }
            });
            if let Some(p) = API_PRESETS.iter().find(|p| p.key == ai.api_dialog_preset) {
                widgets::hint(ui, &t, &format!("预设：{}（{}）；地址与模型可继续修改。", p.name, p.note));
            } else {
                widgets::hint(ui, &t, "自定义模型 API：填写任意 OpenAI 兼容 /v1 地址与模型名。");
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
                        .desired_width(420.0)
                        .hint_text("如 DeepSeek / 我的中转 API"),
                );
                ui.end_row();

                ui.label(RichText::new("API Base URL").size(12.0).color(t.text_weak));
                ui.add(
                    egui::TextEdit::singleline(&mut ai.api_draft_base)
                        .desired_width(420.0)
                        .hint_text("https://api.deepseek.com/v1"),
                );
                ui.end_row();

                ui.label(RichText::new("模型").size(12.0).color(t.text_weak));
                ui.add(
                    egui::TextEdit::singleline(&mut ai.api_draft_model)
                        .desired_width(420.0)
                        .hint_text("deepseek-chat / gpt-4o-mini / qwen-plus …"),
                );
                ui.end_row();

                ui.label(RichText::new("API Key").size(12.0).color(t.text_weak));
                ui.add(
                    egui::TextEdit::singleline(&mut ai.api_draft_key)
                        .password(true)
                        .desired_width(420.0)
                        .hint_text(if ai.remember_api_keys {
                            "已勾选保存 API Key：保存时写入本机 AI配置.json"
                        } else {
                            "仅本次运行内存，不落盘（可在 API 页勾选保存）"
                        }),
                );
                ui.end_row();
            });
        ui.add_space(4.0);
        widgets::hint(
            ui,
            &t,
            "API Key 默认只保存在本次运行内存，不写日志/不落盘；只有勾选「保存 API Key 到本机」才会明文写入 AI配置.json。\n添加后会自动启用 API 模式（保留本地勾选），并自动保存配置。",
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
            p.enabled = true;
            result = Ok(format!("已更新模型供应商 {edit_id}；已自动保存"));
        } else {
            return Err(format!("找不到要编辑的供应商：{edit_id}"));
        }
    } else {
        let is_custom = ai.api_dialog_preset == "custom";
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
    ai.config_tab = 1;
    result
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

/// 在同组（本地组 / API 组）内上移/下移一个 Provider；不跨组，并重排优先级。
fn move_provider_within_group(
    providers: &mut Vec<ProviderConfig>,
    original_idx: usize,
    up: bool,
) -> bool {
    if original_idx >= providers.len() {
        return false;
    }
    let is_remote = providers[original_idx].kind.is_remote();
    let group: Vec<usize> = providers
        .iter()
        .enumerate()
        .filter(|(_, p)| p.kind.is_remote() == is_remote)
        .map(|(i, _)| i)
        .collect();
    let Some(pos) = group.iter().position(|&i| i == original_idx) else {
        return false;
    };
    let target_pos = if up {
        pos.checked_sub(1)
    } else if pos + 1 < group.len() {
        Some(pos + 1)
    } else {
        None
    };
    let Some(target_pos) = target_pos else {
        return false;
    };
    let other = group[target_pos];
    providers.swap(original_idx, other);
    ai_panel::renumber_priorities(providers);
    true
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
}
