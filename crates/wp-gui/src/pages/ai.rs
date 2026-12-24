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

    egui::ScrollArea::vertical()
        .id_salt("ai_config_page_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // 不能用大于当前可用宽度的固定 max_width（会把右侧保存按钮挤出窗口）。
            let page_w = ui.available_width().min(1180.0);
            ui.set_max_width(page_w);
            let ai = &mut app.player.ai;

            // ── 标题 + 顶部操作
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("🤖 AI 配置")
                        .size(20.0)
                        .strong()
                        .color(t.text),
                );
                ui.label(
                    RichText::new("Provider · 字幕生成与翻译 · 本地工具 · 隐私")
                        .size(12.0)
                        .color(t.text_weak),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::primary_button(ui, &t, "💾 保存配置").clicked() {
                        save_now = true;
                    }
                    if widgets::secondary_button(ui, &t, "🔍 重新探测本地工具").clicked() {
                        autodetect_now = true;
                    }
                });
            });
            widgets::hint(
                ui,
                &t,
                "与播放器「AI 助手」共用同一份配置：这里改 Provider、API Key、语言/隐私开关，播放器 AI 面板立即生效。\n保存位置：数据目录下的 AI配置.json；下次启动自动载入。",
            );
            ui.add_space(6.0);

            // ── 总开关 + 状态
            widgets::card(ui, &t, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    let mut enabled = ai.enabled;
                    if ui
                        .checkbox(&mut enabled, "启用 AI 功能")
                        .on_hover_text("关闭后不加载本地模型、不上传字幕、不调用任何 Provider")
                        .changed()
                    {
                        ai.set_enabled(enabled);
                    }
                    ui.separator();
                    ui.label(
                        RichText::new(ai_panel::enabled_summary(&ai.cfg))
                            .size(12.0)
                            .color(t.text_weak),
                    );
                });
                if ai.enabled {
                    widgets::hint(
                        ui,
                        &t,
                        "AI 已启用：按 Provider 的启用状态与优先级（#数字越小越优先）选择；失败时自动回退下一个。",
                    );
                } else {
                    widgets::hint(
                        ui,
                        &t,
                        "AI 当前关闭：不会运行本地 LLM / Whisper、不会上传字幕、不会调用任何 Provider。可以提前配置，开启后生效。",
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
                widgets::hint(
                    ui,
                    &t,
                    &format!("配置文件：{}", cfg_path.display()),
                );
            });
            ui.add_space(8.0);

            // ── 字幕生成 / 翻译 / 工具 / API Key 保存
            widgets::card(ui, &t, |ui| {
                ui.set_min_width(ui.available_width());
                widgets::section_title(ui, &t, "字幕、语言与本地工具");
                ui.add_space(4.0);
                egui::Grid::new("ai_page_basic_grid")
                    .num_columns(2)
                    .spacing([18.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("AI 生成字幕语言").size(12.5).color(t.text_weak));
                        ui.horizontal(|ui| {
                            let cur = ai_panel::GEN_LANGS
                                .iter()
                                .find(|(c, _)| *c == ai.gen_lang)
                                .map(|(_, l)| *l)
                                .unwrap_or("简体中文（默认）");
                            egui::ComboBox::from_id_salt("ai_page_gen_lang")
                                .width(190.0)
                                .selected_text(cur)
                                .show_ui(ui, |ui| {
                                    for (code, label) in ai_panel::GEN_LANGS {
                                        ui.selectable_value(
                                            &mut ai.gen_lang,
                                            code.to_string(),
                                            label,
                                        );
                                    }
                                });
                            ui.checkbox(&mut ai.auto_generate, "打开无字幕视频时自动后台生成字幕");
                        });
                        ui.end_row();

                        ui.label(RichText::new("ffmpeg 路径").size(12.5).color(t.text_weak));
                        ui.add(
                            egui::TextEdit::singleline(&mut ai.ffmpeg_path)
                                .desired_width(460.0)
                                .hint_text("ffmpeg（或完整路径；空/ffmpeg 走 PATH）"),
                        );
                        ui.end_row();

                        ui.label(RichText::new("字幕翻译语言").size(12.5).color(t.text_weak));
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("源语言").size(11.5).color(t.text_weak));
                            egui::ComboBox::from_id_salt("ai_page_source_lang")
                                .width(110.0)
                                .selected_text(ai_panel::lang_label(&ai.source_lang))
                                .show_ui(ui, |ui| {
                                    for (code, label) in ai_panel::LANGS {
                                        ui.selectable_value(
                                            &mut ai.source_lang,
                                            code.to_string(),
                                            label,
                                        );
                                    }
                                });
                            ui.label(RichText::new("→").size(12.0).color(t.text_weak));
                            egui::ComboBox::from_id_salt("ai_page_target_lang")
                                .width(110.0)
                                .selected_text(ai_panel::lang_label(&ai.target_lang))
                                .show_ui(ui, |ui| {
                                    for (code, label) in ai_panel::LANGS {
                                        if code == "auto" {
                                            continue;
                                        }
                                        ui.selectable_value(
                                            &mut ai.target_lang,
                                            code.to_string(),
                                            label,
                                        );
                                    }
                                });
                            widgets::hint(
                                ui,
                                &t,
                                "用于字幕翻译（源→目标；目标不支持自动识别）",
                            );
                        });
                        ui.end_row();

                        ui.label(RichText::new("运行时开关").size(12.5).color(t.text_weak));
                        ui.vertical(|ui| {
                            ui.checkbox(
                                &mut ai.cfg.offline_only,
                                "离线优先（只用本地 Provider；不向外发送字幕文本）",
                            );
                            ui.checkbox(
                                &mut ai.cfg.allow_during_playback,
                                "播放期间允许 AI 重任务（默认关，保护 4K 解码）",
                            );
                            ui.checkbox(
                                &mut ai.privacy_ack,
                                "我已了解：使用远端 Provider 时，字幕文本会发送到所配置的服务",
                            );
                        });
                        ui.end_row();

                        ui.label(
                            RichText::new("API Key 保存")
                                .size(12.5)
                                .color(t.text_weak),
                        );
                        ui.vertical(|ui| {
                            ui.checkbox(
                                &mut ai.remember_api_keys,
                                "记住 API Key（写入本机 AI配置.json，明文）",
                            );
                            widgets::hint(
                                ui,
                                &t,
                                "默认不勾选：API Key 只保存在本次运行内存，不写入配置文件（日志/错误也会脱敏为 ***）。\n勾选后会把密钥明文写入本机数据目录；请只在个人电脑上使用，勿分享该文件。",
                            );
                        });
                        ui.end_row();
                    });
            });
            ui.add_space(8.0);

            // ── Provider 列表
            widgets::section_title(ui, &t, "Provider 配置");
            widgets::hint(
                ui,
                &t,
                "远端 OpenAI 兼容：DeepSeek / OpenAI / Qwen / Ollama / vLLM 等（填 Base URL + 模型 + API Key）。\n本地 LLM：llama-server / vLLM 的 OpenAI 兼容地址（无需 Key）。本地 Whisper：whisper-cli + ggml 模型。\n优先级数字越小越优先；取消勾选 = 停用，不进入候选/回退链。字幕翻译/摘要用 LLM，语音转写用 Whisper 或支持的远端。",
            );
            ui.add_space(4.0);

            let remember_keys = ai.remember_api_keys;
            let mut move_up: Option<usize> = None;
            let mut move_down: Option<usize> = None;
            let mut remove_idx: Option<usize> = None;
            let count = ai.cfg.providers.len();
            for (idx, provider) in ai.cfg.providers.iter_mut().enumerate() {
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
                                            count > 1,
                                            egui::Button::new("🗑").small(),
                                        )
                                        .on_hover_text("删除该 Provider（至少保留一个）")
                                        .clicked()
                                    {
                                        remove_idx = Some(idx);
                                    }
                                    if ui
                                        .add_enabled(
                                            idx + 1 < count,
                                            egui::Button::new("↓").small(),
                                        )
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
                                        "点击右上「重新探测本地工具」可自动填数据目录/工具/whisper 下的模型",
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
                ai_panel::move_provider(&mut ai.cfg.providers, idx, true);
                ai.config_msg = "已调整 Provider 优先级；点击「保存配置」后生效".into();
            } else if let Some(idx) = move_down {
                ai_panel::move_provider(&mut ai.cfg.providers, idx, false);
                ai.config_msg = "已调整 Provider 优先级；点击「保存配置」后生效".into();
            }

            let mut add_kind: Option<ProviderKind> = None;
            ui.horizontal_wrapped(|ui| {
                if widgets::secondary_button(ui, &t, "＋ 远端 OpenAI 兼容").clicked() {
                    add_kind = Some(ProviderKind::RemoteOpenAi);
                }
                if widgets::secondary_button(ui, &t, "＋ 本地 LLM").clicked() {
                    add_kind = Some(ProviderKind::LocalLlm);
                }
                if widgets::secondary_button(ui, &t, "＋ 本地 Whisper").clicked() {
                    add_kind = Some(ProviderKind::LocalWhisper);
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
                "提示：AI 生成字幕/翻译在播放器里操作（打开视频 → 右侧 AI 助手）；本页只负责配置。\n修改 API Key/Provider 后如正在播放，建议保存后重新打开播放器或重试任务以使用新配置。",
            );
        });

    if autodetect_now {
        app.player.ai.autodetect_tools(&root);
        app.player.ai.config_msg =
            "已重新探测本地工具（ffmpeg / whisper-cli / ggml 模型）；如需保留请点「保存配置」".into();
        app.toast(ToastKind::Info, "已重新探测本地工具");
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
