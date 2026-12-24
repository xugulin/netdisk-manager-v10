//! AI 配置页：Provider、字幕生成/翻译语言、本地工具、隐私与保存。
//!
//! 与播放器「AI 助手」共用 `app.player.ai`（同一份内存状态）：
//! 在本页改 Provider / API Key / 离线优先等，播放器 AI 面板立即可见（反之亦然）。
//! 点击「保存配置」写入数据目录 `AI配置.json`；下次启动自动载入。
//! 安全：API Key 默认只在内存；只有勾选「记住 API Key」才会明文写入本机文件。

use crate::app::{App, ToastKind};
use crate::pages::player::ai_panel::{self, AiUi};
use crate::widgets;
use egui::{RichText, Ui};
use wp_ai::{ProviderConfig, ProviderKind};

pub fn show(app: &mut App, ui: &mut Ui) {
    let t = app.theme;
    let root = app.paths.root.clone();
    let cfg_path = AiUi::config_path(&root);
    let mut save_now = false;
    let mut autodetect_now = false;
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

    egui::ScrollArea::vertical()
        .id_salt("ai_config_page_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 不能用大于当前可用宽度的固定 max_width（会把右侧保存按钮挤出窗口）。
            let page_w = ui.available_width().min(1180.0);
            ui.set_max_width(page_w);
            let ai = &mut app.player.ai;

            // ── 第一行：标题 + AI 模式多选（本地 / API）+ 操作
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
                    if widgets::secondary_button(ui, &t, "🔍 重新探测本地模型").clicked() {
                        autodetect_now = true;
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
                // 仅 API → 自动切 API Tab；仅本地 → 自动切本地 Tab；两者都选 → 保持当前 Tab。
                if mode_api && !mode_local {
                    ai.config_tab = 1;
                } else if mode_local && !mode_api {
                    ai.config_tab = 0;
                }
                ai.config_msg = format!(
                    "AI 模式已切换为「{}」；点击「保存配置」后持久化",
                    ai.cfg.mode_label()
                );
            }
            // ── 第二行：多 Tab（本地 AI 配置 / API 配置，横向切换按钮）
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
                        "{}：{count_here} 个 Provider · {}",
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
                "只选本地 → 只调用本地模型；只选 API → 只调用在线 API 模型；两者都选 → 本地优先，全部本地失败后再由 API 补充。\nAI 总开关、字幕/翻译语言、隐私、播放期开关在播放器「AI 助手」中设置；上方 Tab 只切换要查看/编辑的本地或 API 配置。",
            );
            ui.add_space(6.0);

            let tab_is_api = ai.config_tab == 1;
            // ── 当前 Tab 总览 + API Key 保存选项 / 配置状态
            widgets::card(ui, &t, |ui| {
                ui.set_min_width(ui.available_width());
                let tab_enabled = if tab_is_api {
                    ai.cfg.mode_api()
                } else {
                    ai.cfg.mode_local()
                };
                let tab_summary = {
                    let ids: Vec<&str> = ai
                        .cfg
                        .providers
                        .iter()
                        .filter(|p| p.kind.is_remote() == tab_is_api && p.enabled)
                        .map(|p| p.id.as_str())
                        .collect();
                    if ids.is_empty() {
                        "无已启用的 Provider".to_string()
                    } else {
                        format!("已启用：{}", ids.join(" / "))
                    }
                };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(if tab_is_api {
                            "🌐 API AI 配置"
                        } else {
                            "💻 本地 AI 配置"
                        })
                        .size(14.5)
                        .strong()
                        .color(t.text),
                    );
                    ui.separator();
                    ui.label(RichText::new(tab_summary).size(12.0).color(t.text_weak));
                    ui.label(
                        RichText::new(format!("模型来源：{}", ai.cfg.mode_label()))
                            .size(11.5)
                            .color(t.accent),
                    );
                    if ai.enabled {
                        ui.label(RichText::new("● AI 已开启").size(11.0).color(t.success));
                    } else {
                        ui.label(
                            RichText::new("○ AI 关闭（播放器内开启）")
                                .size(11.0)
                                .color(t.text_weak),
                        );
                    }
                });
                if !tab_enabled {
                    widgets::hint(
                        ui,
                        &t,
                        &format!(
                            "当前 AI 模式未勾选{}：此 Tab 的配置可编辑/保存，但实际调用不会使用，直到在顶部第一行勾选{}。",
                            if tab_is_api { "「API」" } else { "「本地」" },
                            if tab_is_api { " API" } else { "本地" }
                        ),
                    );
                }
                if tab_is_api {
                    ui.add_space(2.0);
                    widgets::hint(
                        ui,
                        &t,
                        "在线 API：OpenAI 兼容服务（DeepSeek / OpenAI / Qwen / Ollama / vLLM…），填写 Base URL、模型名、API Key。",
                    );
                    ui.horizontal(|ui| {
                        ui.checkbox(
                            &mut ai.remember_api_keys,
                            "保存 API Key 到本机（明文，AI配置.json）",
                        );
                        widgets::hint(
                            ui,
                            &t,
                            "默认不勾选：API Key 仅本次运行内存，不写日志/不落盘；勾选后明文写入本机文件，请只在个人电脑使用。",
                        );
                    });
                } else {
                    ui.add_space(2.0);
                    widgets::hint(
                        ui,
                        &t,
                        "本地模型（不联网、不上传字幕文本）：本地 LLM（llama-server / vLLM 的 OpenAI 兼容端点）与本地 Whisper（whisper-cli + ggml 模型）。\n右上「重新探测本地模型」可自动填数据目录/工具/whisper 下的 whisper-cli 与 ggml 模型。",
                    );
                }
                if !ai.config_msg.is_empty() {
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(&ai.config_msg)
                            .size(11.5)
                            .color(t.text_weak),
                    );
                }
                ui.add_space(2.0);
                widgets::hint(ui, &t, &format!("配置文件：{}", cfg_path.display()));
            });
            ui.add_space(8.0);

            // ── Provider 列表（仅当前 Tab：本地 或 API）
            widgets::section_title(
                ui,
                &t,
                if tab_is_api {
                    "API Provider 配置"
                } else {
                    "本地 AI Provider 配置"
                },
            );
            widgets::hint(
                ui,
                &t,
                if tab_is_api {
                    "远端 OpenAI 兼容：DeepSeek / OpenAI / Qwen / Ollama / vLLM 等（填 Base URL + 模型 + API Key）。\n优先级数字越小越优先；取消勾选 = 停用，不进入候选/回退链。字幕翻译/摘要优先用 LLM。"
                } else {
                    "本地 LLM：llama-server / vLLM 的 OpenAI 兼容地址（无需 Key）。本地 Whisper：whisper-cli + ggml 模型。\n优先级数字越小越优先；取消勾选 = 停用，不进入候选/回退链。语音转写用 Whisper。"
                },
            );
            ui.add_space(4.0);

            let remember_keys = ai.remember_api_keys;
            let mut move_up: Option<usize> = None;
            let mut move_down: Option<usize> = None;
            let mut remove_idx: Option<usize> = None;
            let total_count = ai.cfg.providers.len();
            let tab_indices: Vec<usize> = ai
                .cfg
                .providers
                .iter()
                .enumerate()
                .filter(|(_, p)| p.kind.is_remote() == tab_is_api)
                .map(|(i, _)| i)
                .collect();
            let group_count = tab_indices.len();
            if group_count == 0 {
                widgets::hint(
                    ui,
                    &t,
                    if tab_is_api {
                        "当前还没有 API Provider，点击下方「＋ 远端 OpenAI 兼容」添加。"
                    } else {
                        "当前还没有本地 AI Provider，点击下方「＋ 本地 LLM」或「＋ 本地 Whisper」添加。"
                    },
                );
            }
            for (idx, provider) in ai.cfg.providers.iter_mut().enumerate() {
                if provider.kind.is_remote() != tab_is_api {
                    continue;
                }
                let pos = tab_indices.iter().position(|&x| x == idx).unwrap_or(0);
                egui::Frame::NONE
                    .fill(t.card)
                    .stroke(egui::Stroke::new(1.0, t.border))
                    .corner_radius(crate::theme::radius(8))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut provider.enabled, "");
                            ui.label(
                                RichText::new(&provider.id)
                                    .size(13.0)
                                    .strong()
                                    .color(if provider.enabled {
                                        t.text
                                    } else {
                                        t.text_weak
                                    }),
                            );
                            ui.label(
                                RichText::new(ai_panel::kind_label(&provider.kind))
                                    .size(11.0)
                                    .color(t.text_weak),
                            );
                            if provider.enabled {
                                ui.label(RichText::new("● 启用").size(10.5).color(t.success));
                            } else {
                                ui.label(RichText::new("○ 停用").size(10.5).color(t.text_weak));
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .add_enabled(
                                            total_count > 1,
                                            egui::Button::new("🗑").small(),
                                        )
                                        .on_hover_text("删除该 Provider（至少保留一个）")
                                        .clicked()
                                    {
                                        remove_idx = Some(idx);
                                    }
                                    if ui
                                        .add_enabled(
                                            pos + 1 < group_count,
                                            egui::Button::new("↓").small(),
                                        )
                                        .on_hover_text("降低优先级")
                                        .clicked()
                                    {
                                        move_down = Some(idx);
                                    }
                                    if ui
                                        .add_enabled(pos > 0, egui::Button::new("↑").small())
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
                                },
                            );
                        });
                        ui.add_space(4.0);
                        match provider.kind {
                            ProviderKind::RemoteOpenAi => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Base URL")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut provider.base_url)
                                            .desired_width(430.0)
                                            .hint_text("https://api.deepseek.com/v1"),
                                    );
                                    widgets::hint(ui, &t, "OpenAI 兼容 /v1 地址");
                                });
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("模型")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut provider.model)
                                            .desired_width(190.0)
                                            .hint_text("deepseek-chat / gpt-4o-mini …"),
                                    );
                                    ui.label(
                                        RichText::new("API Key")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut provider.api_key)
                                            .password(true)
                                            .desired_width(230.0)
                                            .hint_text(if remember_keys {
                                                "已勾选记住：保存时写入本机配置"
                                            } else {
                                                "仅本次运行内存，不落盘"
                                            }),
                                    );
                                });
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("超时(秒)")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut provider.timeout_secs)
                                            .range(5..=3600)
                                            .speed(5),
                                    );
                                    ui.label(
                                        RichText::new("重试").size(11.0).color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut provider.max_retries)
                                            .range(0..=10),
                                    );
                                    ui.label(
                                        RichText::new("分批大小")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut provider.batch_size)
                                            .range(1..=200),
                                    );
                                    widgets::hint(ui, &t, "0 = wp-ai 默认（超时60s / 重试2 / 分批20）");
                                });
                            }
                            ProviderKind::LocalLlm => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Base URL")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut provider.base_url)
                                            .desired_width(430.0)
                                            .hint_text("http://127.0.0.1:8080/v1"),
                                    );
                                    widgets::hint(
                                        ui,
                                        &t,
                                        "llama-server / vLLM 的 OpenAI 兼容地址（本地无需 Key）",
                                    );
                                });
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("模型")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut provider.model)
                                            .desired_width(230.0)
                                            .hint_text("qwen2.5-7b-instruct"),
                                    );
                                    ui.label(
                                        RichText::new("超时(秒)")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut provider.timeout_secs)
                                            .range(5..=3600)
                                            .speed(10),
                                    );
                                });
                            }
                            ProviderKind::LocalWhisper => {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("whisper-cli")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    let mut cli = provider.cli_path.clone().unwrap_or_default();
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(&mut cli)
                                                .desired_width(360.0)
                                                .hint_text("whisper-cli.exe 路径（或 PATH）"),
                                        )
                                        .changed()
                                    {
                                        provider.cli_path = Some(cli);
                                    }
                                    widgets::hint(
                                        ui,
                                        &t,
                                        "空 = 环境变量 WP_WHISPER_CLI 或 PATH",
                                    );
                                });
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("ggml 模型")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut provider.model)
                                            .desired_width(360.0)
                                            .hint_text("ggml-base.bin / ggml-medium.bin 等模型路径"),
                                    );
                                    widgets::hint(
                                        ui,
                                        &t,
                                        "点击右上「重新探测本地模型」可自动填数据目录/工具/whisper 下的模型",
                                    );
                                });
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("线程数")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut provider.threads)
                                            .range(0..=64),
                                    );
                                    ui.label(
                                        RichText::new("超时(秒)")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.add(
                                        egui::DragValue::new(&mut provider.timeout_secs)
                                            .range(30..=14400)
                                            .speed(10),
                                    );
                                    widgets::hint(
                                        ui,
                                        &t,
                                        "0 = whisper 默认；整片转写建议 3600s、线程=逻辑核数",
                                    );
                                });
                            }
                            _ => {
                                ui.label(
                                    RichText::new(format!("模型：{}", provider.model))
                                        .size(11.0)
                                        .color(t.text_weak),
                                );
                                widgets::hint(ui, &t, "该类型由 wp-ai 后续能力使用（当前占位）。");
                            }
                        }
                    });
                ui.add_space(6.0);
            }
            // 在遍历结束后应用列表变更，避免遍历中改 Vec。
            if let Some(idx) = remove_idx {
                if ai.cfg.providers.len() > 1 && idx < ai.cfg.providers.len() {
                    let removed = ai.cfg.providers.remove(idx);
                    ai_panel::renumber_priorities(&mut ai.cfg.providers);
                    ai.config_msg = format!(
                        "已删除 Provider {}；点击「保存配置」后生效",
                        removed.id
                    );
                }
            } else if let Some(idx) = move_up {
                move_provider_within_group(&mut ai.cfg.providers, idx, true);
                ai.config_msg = "已调整同组 Provider 优先级；点击「保存配置」后生效".into();
            } else if let Some(idx) = move_down {
                move_provider_within_group(&mut ai.cfg.providers, idx, false);
                ai.config_msg = "已调整同组 Provider 优先级；点击「保存配置」后生效".into();
            }

            let mut add_kind: Option<ProviderKind> = None;
            ui.horizontal_wrapped(|ui| {
                if tab_is_api {
                    if widgets::secondary_button(ui, &t, "＋ 远端 OpenAI 兼容").clicked() {
                        add_kind = Some(ProviderKind::RemoteOpenAi);
                    }
                } else {
                    if widgets::secondary_button(ui, &t, "＋ 本地 LLM").clicked() {
                        add_kind = Some(ProviderKind::LocalLlm);
                    }
                    if widgets::secondary_button(ui, &t, "＋ 本地 Whisper").clicked() {
                        add_kind = Some(ProviderKind::LocalWhisper);
                    }
                }
            });
            if let Some(kind) = add_kind {
                let p = new_provider(kind, &ai.cfg.providers);
                let id = p.id.clone();
                ai.cfg.providers.push(p);
                ai_panel::renumber_priorities(&mut ai.cfg.providers);
                ai.config_msg =
                    format!("已新增 Provider {id}；请填写配置后点击「保存配置」");
            }
            ui.add_space(8.0);

            // ── 底部保存 + 提示
            ui.horizontal(|ui| {
                if widgets::primary_button(ui, &t, "💾 保存 AI 配置").clicked() {
                    save_now = true;
                }
                widgets::hint(
                    ui,
                    &t,
                    "保存后写入数据目录 AI配置.json；下次启动自动载入，播放器 AI 助手立即使用新配置。",
                );
            });
            widgets::hint(
                ui,
                &t,
                "提示：AI 生成字幕/翻译在播放器里操作（打开视频 → 右侧 AI 助手）；本页只负责模型配置。\n上方 AI 模式决定实际调用哪些模型（本地 / API / 本地优先+API补充）；下方 Tab 仅切换配置视图。修改后如正在播放，建议保存后重新打开播放器或重试任务。",
            );
        });

    if autodetect_now {
        app.player.ai.autodetect_tools(&root);
        app.player.ai.config_msg =
            "已重新探测本地模型（whisper-cli / ggml 模型）；如需保留请点「保存配置」".into();
        app.toast(ToastKind::Info, "已重新探测本地模型");
    }
    if save_now {
        match app.player.ai.save_saved(&root) {
            Ok(path) => {
                let msg = app.player.ai.config_msg.clone();
                app.toast(
                    ToastKind::Success,
                    format!("AI 配置已保存：{}", path.display()),
                );
                app.player.ai.config_msg = msg;
            }
            Err(e) => {
                app.player.ai.config_msg = format!("保存失败：{e}");
                let msg = app.player.ai.config_msg.clone();
                app.toast(ToastKind::Error, msg);
            }
        }
    }
}

/// 生成不重复的 Provider id：`remote-openai` → `remote-openai-2` …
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
    let (prefix, base_url, model, timeout_secs, cli_path, threads) = match kind {
        ProviderKind::RemoteOpenAi => (
            "remote-openai",
            "https://api.deepseek.com/v1",
            "deepseek-chat",
            60,
            None,
            0,
        ),
        ProviderKind::LocalLlm => (
            "local-llm",
            "http://127.0.0.1:8080/v1",
            "qwen2.5-7b-instruct",
            300,
            None,
            0,
        ),
        ProviderKind::LocalWhisper => (
            "local-whisper",
            "",
            "",
            3600,
            Some("whisper-cli".to_string()),
            ai_panel::default_whisper_threads(),
        ),
        ProviderKind::Onnx => ("onnx", "", "", 60, None, 0),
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
/// `original_idx` 是 `providers` 完整列表中的下标。
fn move_provider_within_group(providers: &mut Vec<ProviderConfig>, original_idx: usize, up: bool) -> bool {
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
