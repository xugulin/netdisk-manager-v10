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
    ui.painter().text(
        egui::pos2(x0, cy),
        egui::Align2::LEFT_CENTER,
        "任务",
        font.clone(),
        t.text_weak,
    );
    ui.painter().text(
        egui::pos2(x0 + 400.0, cy),
        egui::Align2::LEFT_CENTER,
        "进度",
        font.clone(),
        t.text_weak,
    );
    ui.painter().text(
        egui::pos2(x0 + 660.0, cy),
        egui::Align2::LEFT_CENTER,
        "速度",
        font.clone(),
        t.text_weak,
    );
    ui.painter().text(
        egui::pos2(x0 + 760.0, cy),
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
    ui.painter().text(
        egui::pos2(x0 + 22.0, cy - 7.0),
        egui::Align2::LEFT_CENTER,
        widgets::ellipsis(&task.file_name, 46),
        egui::FontId::proportional(13.0),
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
    ui.painter().text(
        egui::pos2(x0 + 22.0, cy + 9.0),
        egui::Align2::LEFT_CENTER,
        widgets::ellipsis(&sub, 76),
        egui::FontId::proportional(10.5),
        t.text_weak,
    );

    // 进度条
    let bar_rect =
        egui::Rect::from_min_size(egui::pos2(x0 + 400.0, cy - 6.0), Vec2::new(220.0, 12.0));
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
        egui::pos2(x0 + 400.0, cy + 11.0),
        egui::Align2::LEFT_CENTER,
        task.progress_text(),
        egui::FontId::proportional(10.5),
        t.text_weak,
    );
    if !task.note.is_empty() {
        let note_rect =
            egui::Rect::from_min_size(egui::pos2(x0 + 400.0, cy - 6.0), Vec2::new(220.0, 12.0));
        ui.allocate_rect(note_rect, Sense::hover())
            .on_hover_text(&task.note);
    }

    // 速度
    ui.painter().text(
        egui::pos2(x0 + 660.0, cy),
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
        egui::pos2(x0 + 760.0, cy),
        egui::Align2::LEFT_CENTER,
        state_text,
        egui::FontId::proportional(12.0),
        state_color,
    );
    if task.state == TaskState::Failed && !task.error.is_empty() {
        let err = widgets::ellipsis(&task.error, 36);
        let resp = ui
            .allocate_rect(
                egui::Rect::from_min_size(egui::pos2(x0 + 760.0, cy - 8.0), Vec2::new(180.0, 16.0)),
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
            egui::pos2(rect.right() - 250.0, rect.top() + 6.0),
            Vec2::new(250.0, h - 12.0),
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
