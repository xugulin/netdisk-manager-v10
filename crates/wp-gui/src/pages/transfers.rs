//! 传输页：统计卡片 + 批量操作 + 任务表格（进度/速率/状态/逐任务控制）。

use crate::app::{App, ConfirmAction, Dialog, ToastKind};
use crate::theme::{self, Theme};
use crate::widgets;
use egui::{Color32, RichText, Sense, Stroke, Ui, Vec2};
use std::path::{Path, PathBuf};
use wp_core::model::{TaskKind, TaskState, TransferTask};
use wp_transfer::bt::{BtState, BtTask};

pub fn show(app: &mut App, ui: &mut Ui) {
    let t = app.theme;
    let tasks = app.transfer_snapshot.clone();
    let stats = app.transfer_stats;
    let mut actions: Vec<Act> = Vec::new();

    // ── 合法替代 / 无界面 BT 核心（磁力/种子；与普通网盘传输解耦）
    show_bt_panel(app, ui, &t, &mut actions);
    ui.add_space(8.0);

    // ── 统计卡片
    ui.horizontal(|ui| {
        let card_w = ((ui.available_width() - 4.0 * 8.0) / 5.0).max(120.0);
        stat_card(
            ui,
            &t,
            card_w,
            "进行中",
            &stats.active.to_string(),
            t.accent,
        );
        stat_card(ui, &t, card_w, "排队", &stats.queued.to_string(), t.warning);
        stat_card(ui, &t, card_w, "已完成", &stats.done.to_string(), t.success);
        stat_card(ui, &t, card_w, "失败", &stats.failed.to_string(), t.error);
        stat_card(
            ui,
            &t,
            card_w,
            "总速度",
            &wp_core::util::format_speed(stats.speed),
            t.text,
        );
    });
    ui.add_space(8.0);

    // ── 工具栏
    ui.horizontal(|ui| {
        if widgets::tool_button(ui, &t, "全部暂停", stats.active > 0).clicked() {
            actions.push(Act::PauseAll);
        }
        if widgets::tool_button(
            ui,
            &t,
            "▶ 全部继续",
            stats.queued
                + tasks
                    .iter()
                    .filter(|t| t.state == TaskState::Paused)
                    .count()
                > 0,
        )
        .clicked()
        {
            actions.push(Act::ResumeAll);
        }
        if widgets::tool_button(ui, &t, "全部取消", stats.active + stats.queued > 0).clicked() {
            actions.push(Act::CancelAll);
        }
        if widgets::tool_button(ui, &t, "⟳ 重试失败", stats.failed > 0).clicked() {
            actions.push(Act::RetryFailed);
        }
        if widgets::tool_button(ui, &t, "清除已完成", stats.done > 0).clicked() {
            actions.push(Act::ClearFinished);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if widgets::tool_button(ui, &t, "📂 打开下载目录", true).clicked() {
                actions.push(Act::OpenDownloadDir);
            }
            ui.label(
                RichText::new(format!("下载目录：{}", app.download_dir().display()))
                    .size(11.0)
                    .color(t.text_weak),
            );
        });
    });
    ui.add_space(6.0);

    if tasks.is_empty() {
        widgets::empty_state(
            ui,
            &t,
            "还没有传输任务",
            "去「网盘」页选文件下载，或点「⬆ 上传」加入任务",
        );
        for a in actions {
            apply(app, a);
        }
        return;
    }

    // ── 表头
    let total_w = ui.available_width();
    let header_h = theme::size::HEADER_H;
    let (hrect, _) = ui.allocate_exact_size(Vec2::new(total_w, header_h), Sense::hover());
    ui.painter().rect_filled(hrect, 0, t.header_bg);
    let font = egui::FontId::proportional(12.5);
    let cy = hrect.center().y;
    let x0 = hrect.left() + 10.0;
    let cols = row_cols(total_w);
    ui.painter().text(
        egui::pos2(x0, cy),
        egui::Align2::LEFT_CENTER,
        "任务",
        font.clone(),
        t.text_weak,
    );
    ui.painter().text(
        egui::pos2(hrect.left() + cols.progress_x, cy),
        egui::Align2::LEFT_CENTER,
        "进度",
        font.clone(),
        t.text_weak,
    );
    ui.painter().text(
        egui::pos2(hrect.left() + cols.speed_x, cy),
        egui::Align2::LEFT_CENTER,
        "速度",
        font.clone(),
        t.text_weak,
    );
    ui.painter().text(
        egui::pos2(hrect.left() + cols.status_x, cy),
        egui::Align2::LEFT_CENTER,
        "状态",
        font.clone(),
        t.text_weak,
    );

    // ── 任务行
    let now = wp_core::util::now_ts();
    let row_h = 40.0;
    egui::ScrollArea::vertical()
        .id_salt("task_list")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for task in &tasks {
                row(ui, &t, task, row_h, total_w, now, &mut actions);
            }
        });

    for a in actions {
        apply(app, a);
    }
}

fn stat_card(ui: &mut Ui, t: &Theme, w: f32, label: &str, value: &str, color: Color32) {
    egui::Frame::NONE
        .fill(t.card)
        .stroke(Stroke::new(1.0, t.border))
        .corner_radius(theme::radius(8))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(w - 22.0);
            ui.vertical(|ui| {
                ui.label(RichText::new(label).size(11.0).color(t.text_weak));
                ui.label(RichText::new(value).size(20.0).strong().color(color));
            });
        });
}

/// 任务行自适应列位置（相对行 left；解决固定 x=400/660/760 与右侧按钮在 1100–1280 宽窗口重叠）。
///
/// 排布原则：**从右向左定列**，所有列都贴着右缘的按钮区依次往左推，
/// 文件名列吃掉剩余宽度（进度条只在 110..220 之间伸缩），因此任意窗口宽度下都不会相互压盖。
/// 应用窗口最小宽度 1200（可用宽度约 1034），正常不会走到下面的下限；下限只用于极窄的兜底。
#[derive(Clone, Copy, Debug, PartialEq)]
struct RowCols {
    /// 文件名/副标题可用的文本宽度（px）。文本从 `ROW_PAD_X + ROW_ICON_W` 开始，右侧留 `NAME_GAP`。
    name_w: f32,
    /// 进度条左缘（相对行 left；与表头「进度」同一坐标）。
    progress_x: f32,
    progress_w: f32,
    /// 速度列左缘（与表头「速度」同一坐标）。
    speed_x: f32,
    /// 状态列左缘（与表头「状态」同一坐标）。
    status_x: f32,
    /// 行尾按钮区左缘。
    action_x: f32,
}

/// 行左内边距 / 类型图标列宽；文件名文本从 `ROW_PAD_X + ROW_ICON_W` 开始。
const ROW_PAD_X: f32 = 10.0;
const ROW_ICON_W: f32 = 22.0;
/// 文件名裁剪区与进度条之间的留白。
const NAME_GAP: f32 = 8.0;
/// 进度条与速度列之间的留白。
const PROGRESS_GAP: f32 = 12.0;
/// 速度列宽：容纳 "192 MB/s" / "1.29 GB/s" 一类最长速度文本，并与状态列留白。
const SPEED_COL_W: f32 = 86.0;
/// 状态列宽：三字状态（进行中/已暂停/已取消/排队中）约 36px，留足与按钮区、速度列的间距。
const STATUS_COL_W: f32 = 68.0;
/// 行尾按钮区宽度：最宽组合「▶ 播放已下载 + 暂停 + 取消」实测约 223px；
/// 取 252px，既留约 29px 安全余量（字体回退/滚动条），又不挤占文件名列。
const ACTION_COL_W: f32 = 252.0;
const PROGRESS_MAX_W: f32 = 220.0;
const PROGRESS_MIN_W: f32 = 110.0;
/// 文件名列尽量保留的最小宽度；只有行可用宽度低于约 800px 时才会让步
/// （应用最小窗口 1200 → 行可用宽度约 1034px，文件名列实际 356px / 1280 宽时 436px）。
const NAME_MIN_W: f32 = 120.0;

fn row_cols(total_w: f32) -> RowCols {
    let name_left = ROW_PAD_X + ROW_ICON_W;
    // 从右往左：按钮区 → 状态 → 速度 → 进度条 → 文件名。
    let action_x = total_w - ACTION_COL_W;
    let status_x = action_x - STATUS_COL_W;
    let speed_x = status_x - SPEED_COL_W;
    let progress_right = speed_x - PROGRESS_GAP;
    // 先给文件名留 NAME_MIN_W，再决定进度条能占多宽（110..220 之间伸缩）。
    let progress_min_x = name_left + NAME_MIN_W + NAME_GAP;
    let progress_w = (progress_right - progress_min_x).clamp(PROGRESS_MIN_W, PROGRESS_MAX_W);
    let progress_x = progress_right - progress_w;
    let name_w = (progress_x - name_left - NAME_GAP).max(0.0);
    RowCols { name_w, progress_x, progress_w, speed_x, status_x, action_x }
}

/// 按「渲染宽度」把文本截断到 `max_w` 以内：放不下时取尽量长的前缀 + 单个「…」。
///
/// 与 `widgets::ellipsis` 的按字符数截断不同：中文/全角字符在 10.5~13px 字号下约 10~13px 宽，
/// ASCII 仅约 6px，按字符数估算会把省略号本身也切出裁剪区（看起来像被硬切）。
/// `measure` 由调用方注入（界面用 egui 实际字体度量；测试用确定性宽度函数）。
fn fit_text(text: &str, max_w: f32, measure: impl Fn(&str) -> f32) -> String {
    if text.is_empty() || max_w <= 0.0 {
        return String::new();
    }
    if measure(text) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let mut cand: String = chars[..mid].iter().collect();
        cand.push('…');
        if measure(&cand) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push('…');
    out
}

/// 用 egui 的真实字体度量做宽度裁剪（多字节/中英混排都精确到像素）。
fn fit_text_ui(ui: &Ui, text: &str, font: &egui::FontId, color: Color32, max_w: f32) -> String {
    fit_text(text, max_w, |s| {
        ui.painter()
            .layout_no_wrap(s.to_string(), font.clone(), color)
            .size()
            .x
    })
}

fn row(
    ui: &mut Ui,
    t: &Theme,
    task: &TransferTask,
    h: f32,
    total_w: f32,
    now: i64,
    actions: &mut Vec<Act>,
) {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(total_w, h), Sense::hover());
    if response.hovered() {
        ui.painter().rect_filled(rect, 2, t.hover);
    }
    let cy = rect.center().y;
    let x0 = rect.left() + 10.0;
    let cols = row_cols(total_w);

    // 类型图标 + 文件名
    let (icon, kind_label) = match task.kind {
        TaskKind::Upload => ("⬆", "上传"),
        TaskKind::Download => ("⬇", "下载"),
        TaskKind::CrossCopy => ("⇄", "跨盘"),
    };
    ui.painter().text(
        egui::pos2(x0, cy),
        egui::Align2::LEFT_CENTER,
        icon,
        egui::FontId::proportional(16.0),
        t.accent,
    );
    let name_clip = egui::Rect::from_min_max(
        egui::pos2(x0 + 22.0, rect.top()),
        egui::pos2(rect.left() + cols.progress_x - 6.0, rect.bottom()),
    );
    // 按字体实际宽度裁剪并补「…」：CJK 与 ASCII 宽度不同，按字符数估算会把省略号也切掉。
    let name_font = egui::FontId::proportional(13.0);
    let name_shown = fit_text_ui(ui, &task.file_name, &name_font, t.text, cols.name_w);
    let name_truncated = name_shown != task.file_name;
    ui.painter().with_clip_rect(name_clip).text(
        egui::pos2(x0 + 22.0, cy - 7.0),
        egui::Align2::LEFT_CENTER,
        name_shown,
        name_font,
        t.text,
    );
    // 多账号场景下必须显示「源实例 → 目标实例」，否则看不出来是哪两个账号在传。
    let route = match task.kind {
        TaskKind::Upload => format!("本机 → {}", task.dst_drive),
        TaskKind::Download => format!("{} → 本机", task.src_drive),
        TaskKind::CrossCopy => format!("{} → {}", task.src_drive, task.dst_drive),
    };
    let mut sub = format!(
        "{} · {} · {}",
        kind_label,
        route,
        if task.src_path.is_empty() {
            &task.dst_dir
        } else {
            &task.src_path
        }
    );
    // 备注（如「空目录：0 个文件…」）直接显示在副标题里，避免用户以为传输丢了内容。
    if !task.note.is_empty() {
        sub = format!("{sub} · {}", task.note);
    }
    let sub_font = egui::FontId::proportional(10.5);
    let sub_shown = fit_text_ui(ui, &sub, &sub_font, t.text_weak, cols.name_w);
    let sub_truncated = sub_shown != sub;
    ui.painter().with_clip_rect(name_clip).text(
        egui::pos2(x0 + 22.0, cy + 9.0),
        egui::Align2::LEFT_CENTER,
        sub_shown,
        sub_font,
        t.text_weak,
    );
    // 被裁剪的完整文件名/路径/备注可悬停查看；进度条上悬停也会显示 note。
    if name_truncated || sub_truncated {
        ui.allocate_rect(name_clip, Sense::hover())
            .on_hover_text(format!("{}\n{}", task.file_name, sub));
    }

    // 进度条
    let bar_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left() + cols.progress_x, cy - 6.0),
        Vec2::new(cols.progress_w, 12.0),
    );
    ui.painter().rect_filled(bar_rect, 4, t.border);
    let p = task.progress();
    if p > 0.0 {
        let fill = if task.state == TaskState::Done {
            t.success
        } else {
            t.accent
        };
        let mut fr = bar_rect;
        fr.set_width(bar_rect.width() * p);
        ui.painter().rect_filled(fr, 4, fill);
    }
    ui.painter().text(
        egui::pos2(rect.left() + cols.progress_x, cy + 11.0),
        egui::Align2::LEFT_CENTER,
        task.progress_text(),
        egui::FontId::proportional(10.5),
        t.text_weak,
    );
    if !task.note.is_empty() {
        let note_rect = egui::Rect::from_min_size(
            egui::pos2(rect.left() + cols.progress_x, cy - 6.0),
            Vec2::new(cols.progress_w, 12.0),
        );
        ui.allocate_rect(note_rect, Sense::hover())
            .on_hover_text(&task.note);
    }

    // 速度
    ui.painter().text(
        egui::pos2(rect.left() + cols.speed_x, cy),
        egui::Align2::LEFT_CENTER,
        task.speed_text(),
        egui::FontId::proportional(12.0),
        t.text_weak,
    );
    // 状态
    let (state_text, state_color) = match task.state {
        TaskState::Queued => ("排队中", t.warning),
        TaskState::Running => ("进行中", t.accent),
        TaskState::Paused => ("已暂停", t.warning),
        TaskState::Done => ("已完成", t.success),
        TaskState::Failed => ("失败", t.error),
        TaskState::Canceled => ("已取消", t.text_weak),
    };
    ui.painter().text(
        egui::pos2(rect.left() + cols.status_x, cy),
        egui::Align2::LEFT_CENTER,
        state_text,
        egui::FontId::proportional(12.0),
        state_color,
    );
    if task.state == TaskState::Failed && !task.error.is_empty() {
        let err = widgets::ellipsis(&task.error, 36);
        let resp = ui
            .allocate_rect(
            egui::Rect::from_min_size(egui::pos2(rect.left() + cols.status_x, cy - 8.0), Vec2::new(54.0, 16.0)),
                Sense::hover(),
            )
            .on_hover_text(&task.error);
        let _ = resp;
        let _ = err;
    }

    // 行尾操作按钮（右对齐）
    let id = task.id.clone();
    // 已完成视频：播放最终文件；进行中/暂停的视频：播放已经下载到本地的部分
    //（单段下载的 .part 或分段下载的首段 .part.0，都是从头开始的连续可播放前缀）。
    let play_path = playable_local_path(task);
    let play_label = if task.state == TaskState::Done {
        "▶ 播放"
    } else {
        "▶ 播放已下载"
    };
    ui.scope_builder(
        egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(
            egui::pos2(rect.left() + cols.action_x, rect.top() + 6.0),
            Vec2::new((rect.right() - (rect.left() + cols.action_x)).max(180.0), h - 12.0),
        )),
        |ui| {
            ui.horizontal(|ui| match task.state {
                TaskState::Running => {
                    if let Some(p) = &play_path {
                        if ui.small_button(play_label).clicked() {
                            actions.push(Act::PlayLocal(p.to_string_lossy().to_string()));
                        }
                    }
                    if ui.small_button("暂停").clicked() {
                        actions.push(Act::Pause(id.clone()));
                    }
                    if ui.small_button("取消").clicked() {
                        actions.push(Act::Cancel(id.clone()));
                    }
                }
                TaskState::Queued => {
                    if ui.small_button("暂停").clicked() {
                        actions.push(Act::Pause(id.clone()));
                    }
                    if ui.small_button("取消").clicked() {
                        actions.push(Act::Cancel(id.clone()));
                    }
                }
                TaskState::Paused => {
                    if let Some(p) = &play_path {
                        if ui.small_button(play_label).clicked() {
                            actions.push(Act::PlayLocal(p.to_string_lossy().to_string()));
                        }
                    }
                    if ui.small_button("继续").clicked() {
                        actions.push(Act::Resume(id.clone()));
                    }
                    if ui.small_button("取消").clicked() {
                        actions.push(Act::Cancel(id.clone()));
                    }
                }
                TaskState::Failed | TaskState::Canceled => {
                    if ui.small_button("重试").clicked() {
                        actions.push(Act::Retry(id.clone()));
                    }
                    if ui.small_button("移除").clicked() {
                        actions.push(Act::Remove(id.clone()));
                    }
                }
                TaskState::Done => {
                    if let Some(p) = &play_path {
                        if ui.small_button(play_label).clicked() {
                            actions.push(Act::PlayLocal(p.to_string_lossy().to_string()));
                        }
                    }
                    if ui.small_button("移除").clicked() {
                        actions.push(Act::Remove(id.clone()));
                    }
                    if !task.local_path.is_empty() && ui.small_button("打开").clicked() {
                        actions.push(Act::OpenLocal(task.local_path.clone()));
                    }
                }
            });
        },
    );
    let _ = now;
}

enum Act {
    Pause(String),
    Resume(String),
    Cancel(String),
    Retry(String),
    Remove(String),
    PauseAll,
    ResumeAll,
    CancelAll,
    RetryFailed,
    ClearFinished,
    OpenDownloadDir,
    OpenLocal(String),
    PlayLocal(String),
    BtAdd,
    BtCancel(String),
    BtRemove(String),
    BtClearFinished,
    BtPlay(String),
    BtOpen(String),
    BtUpdateTrackers,
}

/// 传输页顶部：BT（magnet/.torrent）输入、无界面核心任务、Trackers 状态、播放已下载文件。
fn show_bt_panel(app: &mut App, ui: &mut Ui, t: &Theme, actions: &mut Vec<Act>) {
    let bt_tasks = app.bt.tasks();
    let status_text = app.tracker_status.lock().map(|g| g.clone()).unwrap_or_default();
    widgets::section_title(ui, t, "BT 下载（libtorrent 无界面核心 / aria2 扩展 · 仅合法自有或开放许可内容）");
    ui.add_space(3.0);
    widgets::card(ui, t, |ui| {
        let mut add_clicked = false;
        let mut update_clicked = false;
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut app.bt_input)
                    .desired_width(470.0)
                    .hint_text("magnet:?xt=... 或 .torrent 文件绝对路径"),
            );
            if ui.button("＋ 添加 BT").clicked() { add_clicked = true; }
            if ui.button("⟳ 更新 XIU2 Trackers").clicked() { update_clicked = true; }
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("期望 SHA-256（可选，主文件）").size(11.5).color(t.text_weak));
            ui.add(
                egui::TextEdit::singleline(&mut app.bt_expected_sha256)
                    .desired_width(330.0)
                    .hint_text("留空 = 记录内容指纹；填写则严格比对，不一致判失败"),
            );
            ui.label(RichText::new(status_text).size(11.0).color(t.text_weak));
        });
        widgets::hint(
            ui,
            t,
            "引擎：libtorrent（优先，qBittorrent 同款内核，需 Python + pip install libtorrent；自动回退 aria2 BT）；trackers 自动从 XIU2/TrackersListCollection 获取更新",
        );
        if add_clicked { actions.push(Act::BtAdd); }
        if update_clicked { actions.push(Act::BtUpdateTrackers); }
        if bt_tasks.is_empty() {
            widgets::hint(ui, t, "还没有 BT 任务。磁力/种子只接受用户主动提供；不内置搜索、不下载版权不明副本。");
        } else {
            ui.add_space(4.0);
            for task in bt_tasks.iter() {
                bt_row(ui, t, task, actions);
            }
            ui.horizontal(|ui| {
                if ui.small_button("清除已结束 BT 任务").clicked() { actions.push(Act::BtClearFinished); }
                widgets::hint(ui, t, "完成后的视频可在本行「▶ 播放」直接进播放器；文件位于 下载目录/BT/<任务id>");
            });
        }
    });
}

fn bt_row(ui: &mut Ui, t: &Theme, task: &BtTask, actions: &mut Vec<Act>) {
    ui.horizontal(|ui| {
        let state_color = match task.state {
            BtState::Running => t.accent,
            BtState::Queued => t.warning,
            BtState::Done => t.success,
            BtState::Failed => t.error,
            BtState::Canceled => t.text_weak,
        };
        ui.label(RichText::new(format!("BT · {}", task.name)).size(12.5).color(t.text));
        ui.label(RichText::new(task.state.label()).size(11.5).color(state_color));
        ui.add(egui::ProgressBar::new(task.progress()).desired_width(150.0).show_percentage());
        ui.label(RichText::new(format!("{:.1}%", task.progress() * 100.0)).size(11.5).color(t.text_weak));
        ui.label(RichText::new(wp_core::util::format_speed(task.speed)).size(11.5).color(t.text_weak));
        ui.label(RichText::new(format!("P{} / S{}", task.peers, task.seeds)).size(11.0).color(t.text_weak));
        if !task.engine.is_empty() { ui.label(RichText::new(format!("引擎 {} ", task.engine)).size(10.5).color(t.text_weak)); }
        if task.state == BtState::Running || task.state == BtState::Queued {
            if ui.small_button("取消").clicked() { actions.push(Act::BtCancel(task.id.clone())); }
        } else {
            if task.state == BtState::Done {
                if let Some(p) = task.playable_path() {
                    if ui.small_button("▶ 播放").clicked() {
                        actions.push(Act::BtPlay(p.to_string_lossy().to_string()));
                    }
                }
                if let Some(p) = task.open_target() {
                    if ui.small_button("打开").clicked() { actions.push(Act::BtOpen(p.to_string_lossy().to_string())); }
                }
            }
            if ui.small_button("移除").clicked() { actions.push(Act::BtRemove(task.id.clone())); }
        }
    });
    if task.state == BtState::Failed && !task.error.is_empty() {
        ui.label(RichText::new(format!("失败原因：{}", task.error)).size(11.0).color(t.error));
    }
    let mut notes: Vec<String> = Vec::new();
    if !task.note.is_empty() { notes.push(task.note.clone()); }
    if task.verified {
        notes.push(format!(
            "内容一致优先：{}",
            if task.content_sha256.is_empty() { "已记录".to_string() } else { format!("SHA-256 {}… 已记录/校验", &task.content_sha256[..task.content_sha256.len().min(16)]) }
        ));
    }
    if !notes.is_empty() {
        ui.label(RichText::new(notes.join("；")).size(10.5).color(t.text_weak));
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn nonempty_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() > 0)
        .unwrap_or(false)
}

/// 传输任务可播放的本地文件：
/// - 已完成（Done）→ 最终文件；
/// - 进行中/暂停（也可用于失败后保留的断点）→ 已下载的部分：
///   `.part`（单段/aria2）或 `.part.0`（多段下载的起始段，字节从 0 开始）。
fn playable_local_path(task: &TransferTask) -> Option<PathBuf> {
    if task.kind != TaskKind::Download
        || task.local_path.is_empty()
        || !crate::pages::player::is_media_file(&task.file_name)
    {
        return None;
    }
    let local = PathBuf::from(&task.local_path);
    if task.state == TaskState::Done {
        return nonempty_file(&local).then_some(local);
    }
    if nonempty_file(&local) {
        return Some(local); // aria2 等直接写最终文件（边下边写）
    }
    let part = append_suffix(&local, ".part");
    if nonempty_file(&part) {
        return Some(part);
    }
    let seg0 = append_suffix(&local, ".part.0");
    if nonempty_file(&seg0) {
        return Some(seg0);
    }
    None
}

fn apply(app: &mut App, act: Act) {
    match act {
        Act::Pause(id) => app.transfer.pause(&id),
        Act::Resume(id) => app.transfer.resume(&id),
        Act::Cancel(id) => app.transfer.cancel(&id),
        Act::Retry(id) => app.transfer.retry(&id),
        Act::Remove(id) => app.transfer.remove(&id),
        Act::PauseAll => app.transfer.pause_all(),
        Act::ResumeAll => app.transfer.resume_all(),
        Act::CancelAll => {
            let ids: Vec<String> = app
                .transfer_snapshot
                .iter()
                .filter(|t| t.state.is_active() || t.state == TaskState::Paused)
                .map(|t| t.id.clone())
                .collect();
            if !ids.is_empty() {
                app.dialog = Some(Dialog::Confirm(crate::app::ConfirmDialog {
                    title: "取消全部任务".into(),
                    message: format!(
                        "确认取消 {} 个进行中/排队任务？\n已传输的部分会保留断点（下载）。",
                        ids.len()
                    ),
                    danger: true,
                    action: ConfirmAction::CancelTasks { ids },
                }));
            }
        }
        Act::RetryFailed => {
            for t in app.transfer_snapshot.iter() {
                if t.state == TaskState::Failed {
                    app.transfer.retry(&t.id);
                }
            }
        }
        Act::ClearFinished => app.transfer.clear_finished(),
        Act::OpenDownloadDir => {
            let dir = app.download_dir();
            if let Err(e) = wp_core::paths::open_path(&dir) {
                app.toast(ToastKind::Error, format!("打开下载目录失败：{e}"));
            }
        }
        Act::OpenLocal(path) => {
            let p = std::path::PathBuf::from(path);
            let target = if p.is_file() {
                p.parent().map(|x| x.to_path_buf()).unwrap_or(p)
            } else {
                p
            };
            if let Err(e) = wp_core::paths::open_path(&target) {
                app.toast(ToastKind::Error, format!("打开失败：{e}"));
            }
        }
        Act::PlayLocal(path) => {
            app.open_player_local_file(PathBuf::from(path));
        }
        Act::BtAdd => {
            let src = app.bt_input.trim().to_string();
            let exp = app.bt_expected_sha256.trim().to_string();
            match app.bt.enqueue(&src, None, if exp.is_empty() { None } else { Some(exp) }) {
                Ok(id) => {
                    app.bt_input.clear();
                    app.bt_expected_sha256.clear();
                    app.toast(ToastKind::Success, format!("已加入 BT 任务 {id}（无界面核心）"));
                }
                Err(e) => app.toast(ToastKind::Error, format!("添加 BT 任务失败：{e}")),
            }
        }
        Act::BtCancel(id) => app.bt.cancel(&id),
        Act::BtRemove(id) => app.bt.remove(&id),
        Act::BtClearFinished => app.bt.clear_finished(),
        Act::BtPlay(path) => app.open_player_local_file(PathBuf::from(path)),
        Act::BtOpen(path) => {
            if let Err(e) = wp_core::paths::open_path(Path::new(&path)) {
                app.toast(ToastKind::Error, format!("打开失败：{e}"));
            }
        }
        Act::BtUpdateTrackers => app.spawn_tracker_update(),
    }
    app.tick_transfers(true);
    app.transfer.save();
    app.bt.save();
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f32 = 0.01;

    /// 逐项校验各列位置：从左到右依次为 文件名 → 进度 → 速度 → 状态 → 按钮区，
    /// 相邻列之间不得互相压盖，且最右列必须正好贴住行右缘。
    fn check_cols(total_w: f32) -> RowCols {
        let cols = row_cols(total_w);
        let name_left = ROW_PAD_X + ROW_ICON_W;
        assert!((cols.progress_x - (name_left + cols.name_w + NAME_GAP)).abs() < EPS,
            "w={total_w}: 文件名列宽与进度列左缘不自洽: {cols:?}");
        assert!(cols.progress_x >= name_left, "w={total_w}: 进度条压到图标/文件名起点: {cols:?}");
        assert!(cols.progress_w >= PROGRESS_MIN_W - EPS && cols.progress_w <= PROGRESS_MAX_W + EPS,
            "w={total_w}: 进度条宽度超出 110..220: {cols:?}");
        assert!(cols.progress_x + cols.progress_w <= cols.speed_x - PROGRESS_GAP + EPS,
            "w={total_w}: 进度条与速度列重叠: {cols:?}");
        assert!((cols.speed_x + SPEED_COL_W - cols.status_x).abs() < EPS,
            "w={total_w}: 速度列与状态列未紧邻: {cols:?}");
        assert!((cols.status_x + STATUS_COL_W - cols.action_x).abs() < EPS,
            "w={total_w}: 状态列与按钮区未紧邻: {cols:?}");
        assert!((cols.action_x + ACTION_COL_W - total_w).abs() < EPS,
            "w={total_w}: 按钮区未贴住右缘: {cols:?}");
        cols
    }

    #[test]
    fn row_cols_are_disjoint_at_real_window_widths() {
        // 1280 宽窗口内容区约 1114px；1200（应用最小宽度，最接近用户 1194 的场景）约 1034px。
        // 再覆盖更窄的兜底宽度和更宽的窗口。
        // 600 是文件名列仍非零的兜底下限（再窄时文件名列退化为 0，不属于真实窗口场景）。
        for w in [1034.0, 1114.0, 1000.0, 900.0, 800.0, 760.0, 700.0, 640.0, 600.0, 1400.0, 1920.0, 2400.0] {
            check_cols(w);
        }
    }

    #[test]
    fn row_cols_give_more_room_to_filename_on_wide_windows() {
        let narrow = check_cols(1034.0);
        let wide = check_cols(1114.0);
        // 1200 窗口：文件名列至少 300px（约 23 个汉字），保证长中文名不会被压得过短。
        assert!(narrow.name_w >= 300.0, "1200 窗口下文件名仅 {}px", narrow.name_w);
        // 宽 80px 的额外空间全部给文件名列；进度/速度/状态/按钮列位置不动。
        assert!((wide.name_w - narrow.name_w - 80.0).abs() < EPS);
        assert!((wide.progress_x - narrow.progress_x - 80.0).abs() < EPS);
        assert!((wide.progress_w - narrow.progress_w).abs() < EPS);
        assert!((wide.speed_x - narrow.speed_x - 80.0).abs() < EPS);
        assert!((wide.status_x - narrow.status_x - 80.0).abs() < EPS);
        assert!((wide.action_x - narrow.action_x - 80.0).abs() < EPS);
        assert!(wide.progress_w <= PROGRESS_MAX_W + EPS);
    }

    #[test]
    fn action_column_leaves_room_for_widest_button_row() {
        // 1280 截图实测：「▶ 播放已下载 + 暂停 + 取消」三按钮连同间距约 223px。
        // 按钮区 252px 须留 >= 20px 余量（字体回退/滚动条/圆角边框），不能挤出窗口。
        const MEASURED_WIDEST_BUTTONS: f32 = 223.0;
        assert!(ACTION_COL_W - MEASURED_WIDEST_BUTTONS >= 20.0,
            "按钮区 {}px 对最宽按钮组 {}px 余量不足", ACTION_COL_W, MEASURED_WIDEST_BUTTONS);
        for w in [1034.0, 1114.0, 2400.0] {
            let cols = check_cols(w);
            assert!(cols.action_x + MEASURED_WIDEST_BUTTONS <= w - 20.0,
                "w={w}: 三按钮右端离窗口右缘不足 20px");
        }
    }

    /// 测试用的确定性宽度：ASCII 6px、其余（中文/全角/符号）10px。
    fn test_measure(s: &str) -> f32 {
        s.chars().map(|c| if c.is_ascii() { 6.0 } else { 10.0 }).sum()
    }

    #[test]
    fn fit_text_keeps_text_that_fits() {
        assert_eq!(fit_text("短文件名.mp4", 200.0, test_measure), "短文件名.mp4");
        assert_eq!(fit_text("", 200.0, test_measure), "");
        // 恰好等于上限也原样保留，不无故加省略号。
        let exact = "恰好十个字的名字.mp4";
        let w = test_measure(exact);
        assert_eq!(fit_text(exact, w, test_measure), exact);
        assert_eq!(fit_text(exact, w - 1.0, test_measure).chars().last(), Some('…'));
    }

    #[test]
    fn fit_text_truncates_long_cjk_with_visible_ellipsis() {
        let long = "这是一个非常非常长的中文文件名用于验证按实际宽度截断而不是按字符数估算-2026年度珍藏合集.mp4";
        let shown = fit_text(long, 120.0, test_measure);
        assert!(shown.ends_with('…'), "截断后应以省略号收尾: {shown}");
        assert!(test_measure(&shown) <= 120.0 + EPS, "截断结果 {}px 超出 120px: {shown}", test_measure(&shown));
        assert!(shown.chars().count() < long.chars().count());
        // 11 个汉字 + … = 120px 正好放满；不能只剩一个省略号或截得过短。
        assert_eq!(shown.chars().count(), 12, "120px 应放 11 个汉字 + 省略号: {shown}");
        // 不能丢字：前缀必须原样保留（只允许末尾追加了一个省略号）。
        let prefix: String = shown.chars().take(shown.chars().count() - 1).collect();
        assert!(long.starts_with(&prefix), "前缀被改动: {shown}");
    }

    #[test]
    fn fit_text_packs_more_ascii_than_cjk_in_same_width() {
        let cjk = fit_text("中文中文中文中文中文中文中文中文中文中文.mp4", 120.0, test_measure);
        let ascii = fit_text("a-very-long-english-file-name-for-layout-testing-2026-final.mp4", 120.0, test_measure);
        assert!(cjk.ends_with('…') && ascii.ends_with('…'));
        assert!(test_measure(&cjk) <= 120.0 + EPS && test_measure(&ascii) <= 120.0 + EPS);
        assert!(ascii.chars().count() > cjk.chars().count(),
            "ASCII 同宽度应比中文放下更多字符: ascii={} cjk={}", ascii.chars().count(), cjk.chars().count());
    }

    #[test]
    fn fit_text_handles_tiny_width_without_panicking() {
        // 极窄宽度连「…」都放不下时，至少返回省略号而不是 panic / 空串。
        assert_eq!(fit_text("很长的名字", 3.0, test_measure), "…");
        assert_eq!(fit_text("很长的名字", 0.0, test_measure), "");
    }
}
