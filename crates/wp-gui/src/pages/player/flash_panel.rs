//! 秒传加速面板（task-31）：与字幕/弹幕/AI 同样的右侧面板。
//!
//! 百度 → 光鸭：播放前用百度元数据里的真实 MD5 + size 询问光鸭库存；
//! `code=156` 命中 → 0 字节导入光鸭并改播光鸭副本（光鸭直链 7–13MB/s，避开百度非 VIP 限速）；
//! 未命中/失败 → 回退原百度播放（弱网仍可走整片缓存等待）。仅自有/授权内容。
//!
//! 多百度账号说明：光鸭库存是全局内容库存，秒传命中只取决于内容 MD5；账号数量不会提高命中率，
//! 也不是绕过单账号限速的手段。某个自有账号如果有会员/券等合法权益，请在顶部选中该账号后播放。

use super::{PlayerAction, PlayerUi};
use crate::theme::Theme;
use crate::widgets;
use egui::{Color32, RichText, Ui};

/// 一次秒传命中的记录（用于面板展示，仅会话内保存）。
#[derive(Debug, Clone, Default)]
pub struct FlashHit {
    pub name: String,
    pub path: String,
    /// 秒传目标盘（如“光鸭云盘”）；用于面板/历史展示。
    pub target: String,
    pub md5: String,
    pub size: u64,
    pub at: String,
}

/// 一个已登录/可用的秒传目的地实例（面板展示用）。
#[derive(Debug, Clone, Default)]
pub struct FlashTarget {
    pub name: String,
    /// 是否支持仅 MD5+size 的零字节秒传预检（当前仅光鸭；夸克需 SHA1、迅雷需 GCID、百度需额外数据）。
    pub supported: bool,
    pub note: String,
}

/// 秒传加速面板状态（跨媒体保留最近结果；开关镜像 cfg.download.flash_precheck）。
pub struct FlashUi {
    /// 开关镜像（由 App 在切换/启动时同步）。
    pub enabled: bool,
    /// 当前/最近状态文案。
    pub status: String,
    /// 最近一次是否命中。
    pub last_hit: bool,
    /// 最近一次命中记录。
    pub last: Option<FlashHit>,
    /// 本会话命中记录（最新在前，最多 8 条）。
    pub recent: Vec<FlashHit>,
    /// 当前已登录/可用的百度账号显示名（播放时刷新）。
    pub baidu_accounts: Vec<String>,
    /// 当前已登录的其他网盘实例（秒传目的地候选；播放时刷新，含“是否支持 MD5 秒传”）。
    pub destinations: Vec<FlashTarget>,
}

impl Default for FlashUi {
    fn default() -> Self {
        Self {
            enabled: false,
            status: "未启用：打开下方开关后，播放 ≥16MiB 的百度视频时会先尝试秒传光鸭；未命中/失败自动回退百度。".into(),
            last_hit: false,
            last: None,
            recent: Vec::new(),
            baidu_accounts: Vec::new(),
            destinations: Vec::new(),
        }
    }
}

impl FlashUi {
    /// 记录一次秒传命中（由 on_remote_play_resolved 调用；只保留最近 8 条）。
    pub fn record_hit(&mut self, name: String, path: String, target: String, md5: String, size: u64) {
        let hit = FlashHit {
            name,
            path,
            target,
            md5,
            size,
            at: chrono::Local::now().format("%H:%M:%S").to_string(),
        };
        self.last_hit = true;
        self.last = Some(hit.clone());
        self.recent.insert(0, hit);
        self.recent.truncate(8);
        self.status = "秒传命中：已 0 字节导入目标盘并改播目标盘副本（比百度非 VIP 快）。".into();
    }

    /// 记录未命中/回退（不覆盖错误详情）。
    pub fn record_miss(&mut self, detail: &str) {
        self.last_hit = false;
        self.status = format!("未命中/不可用：{detail}（已回退原百度播放）");
    }
}

fn wtext(ui: &mut Ui, text: &str, size: f32, color: Color32) {
    ui.add(egui::Label::new(RichText::new(text).size(size).color(color)).wrap());
}

fn whint(ui: &mut Ui, t: &Theme, text: &str) {
    wtext(ui, text, 11.2, t.text_weak);
}

pub fn show(player: &mut PlayerUi, t: &Theme, ui: &mut Ui, actions: &mut Vec<PlayerAction>) {
    widgets::section_title(ui, t, "⚡ 秒传加速（百度 → 已登录网盘）");
    ui.add_space(2.0);
    whint(
        ui,
        t,
        "播放百度视频前，用百度元数据的真实 MD5 + 文件大小，依次询问所有已登录且支持 MD5 秒传的目标盘（当前支持：光鸭；夸克需 SHA1、迅雷需 GCID、百度需额外数据，暂不能仅凭 MD5 预检）；命中(156) 则 0 字节导入目标盘并自动改播目标盘副本（光鸭直链通常 7–13MB/s）；未命中/首次解析失败自动回退原百度播放（副本播放中失效时，重试仍优先该目标盘）。\n仅自有/授权内容；会把 文件名/MD5/大小 发给目标盘并在 /秒传播放缓存 留存副本。实验接口，可能失效或触发风控，建议先小文件验证。",
    );
    ui.add_space(4.0);

    let mut enabled = player.flash.enabled;
    if ui
        .checkbox(&mut enabled, "启用视频播放秒传加速（默认关闭）")
        .on_hover_text("写回 download.flash_precheck；同时影响跨盘预检与视频播放预检")
        .changed()
    {
        player.flash.enabled = enabled;
        actions.push(PlayerAction::SetFlashPrecheck(enabled));
    }
    if !enabled {
        whint(
            ui,
            t,
            "开关已关闭：播放不做任何秒传预检/不改播，走原百度链路（可能触发整片缓存等待）。",
        );
    } else {
        whint(
            ui,
            t,
            "已开启；仅对 ≥16MiB 的百度源尝试，依次使用下方所有“支持 MD5 秒传”的已登录实例；命中后本次播放来源变为该目标盘（标题带“秒传加速（目标盘）”）；首次解析失败回退原百度。",
        );
    }
    ui.add_space(6.0);

    // 状态卡
    egui::Frame::NONE
        .fill(t.bg)
        .stroke(egui::Stroke::new(
            1.0,
            if player.flash.last_hit { t.success } else { t.border },
        ))
        .corner_radius(6.0)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.label(
                RichText::new(if player.flash.last_hit {
                    "最近结果：命中"
                } else {
                    "最近结果"
                })
                .size(11.5)
                .strong()
                .color(if player.flash.last_hit {
                    t.success
                } else {
                    t.text_weak
                }),
            );
            ui.add_space(2.0);
            wtext(ui, &player.flash.status, 11.3, t.text);
        });
    ui.add_space(6.0);

    // 账号情况（多百度账号说明 + 全部已登录目的地）
    ui.label(RichText::new("账号与秒传").size(12.5).strong().color(t.text));
    let baidu = if player.flash.baidu_accounts.is_empty() {
        "未检测到已登录的百度账号".to_string()
    } else {
        format!(
            "百度账号 {} 个：{}",
            player.flash.baidu_accounts.len(),
            player.flash.baidu_accounts.join(" / ")
        )
    };
    wtext(ui, &baidu, 11.3, t.text_weak);
    if player.flash.destinations.is_empty() {
        wtext(ui, "其他已登录网盘实例：无（暂不能秒传；仍可走百度）", 11.3, t.error);
    } else {
        ui.label(RichText::new("秒传目的地（已登录的其他实例）").size(11.5).color(t.text));
        for d in &player.flash.destinations {
            let mark = if d.supported { "✓" } else { "—" };
            wtext(
                ui,
                &format!("{mark} {}：{}", d.name, d.note),
                11.0,
                if d.supported { t.success } else { t.text_weak },
            );
        }
        widgets::hint(
            ui,
            t,
            "多个已登录且支持 MD5 秒传的实例都会依次尝试（当前为光鸭；多个光鸭账号共用全局库存，但会依次询问直到命中/失败）。夸克/迅雷/百度等暂不支持仅 MD5 预检，原因见上；它们的普通上传/跨盘链路仍可用。",
        );
    }
    whint(
        ui,
        t,
        "多个百度账号：光鸭库存是全局内容库存，秒传命中只取决于内容 MD5，账号多不会提高命中率；本功能不会轮换/并发多账号来绕过单账号限速。若某个自有百度账号本身有会员/券等更快权益，可在顶部选中该账号后播放。",
    );
    ui.add_space(6.0);

    // 工作方式
    ui.label(RichText::new("工作方式").size(12.5).strong().color(t.text));
    for line in [
        "① 取百度条目真实 32 位 MD5 + size（仅元数据，不读文件）",
        "② 依次询问所有已登录且支持 MD5 秒传的目标盘（当前：光鸭）；156 命中 → 0 字节导入 /秒传播放缓存",
        "③ 自动改播命中的目标盘副本（标题带“秒传加速（目标盘）”）；首次失败回退原百度",
        "④ 未命中/错误：清理本次预检令牌，回退百度（不伪造哈希、不绕过权益）",
    ] {
        wtext(ui, line, 11.0, t.text_weak);
    }
    ui.add_space(6.0);

    if let Some(hit) = &player.flash.last {
        ui.label(RichText::new("最近命中").size(12.5).strong().color(t.text));
        wtext(
            ui,
            &format!("{}（{}，{}）", hit.name, super::human_size(hit.size), hit.at),
            11.0,
            t.text,
        );
        if !hit.md5.is_empty() {
            wtext(
                ui,
                &format!("MD5 {}…", hit.md5.chars().take(8).collect::<String>()),
                10.8,
                t.text_weak,
            );
        }
        wtext(ui, &format!("{}：{}", hit.target, hit.path), 10.8, t.text_weak);
        ui.add_space(4.0);
    }

    if !player.flash.recent.is_empty() {
        ui.label(
            RichText::new(format!("本会话命中（{}）", player.flash.recent.len()))
                .size(12.0)
                .strong()
                .color(t.text),
        );
        for hit in player.flash.recent.iter().take(5) {
            let line = format!(
                "• {} · {} · {}",
                hit.at,
                hit.name,
                super::human_size(hit.size)
            );
            let resp = ui.add(
                egui::Label::new(RichText::new(&line).size(10.8).color(t.text_weak)).wrap(),
            );
            let _ = resp.on_hover_text(format!("MD5 {}…\n光鸭路径：{}", hit.md5, hit.path));
        }
    }

    ui.add_space(8.0);
    whint(
        ui,
        t,
        "提示：此功能不保证命中率；私有/冷门视频通常未在任何目标盘库存中。未命中且百度带宽远低于码率时，可等待整片缓存完成自动本地播放，或改从有合法权益的更快来源播放。",
    );
}
