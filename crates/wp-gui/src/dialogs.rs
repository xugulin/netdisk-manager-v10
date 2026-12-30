//! 全部模态对话框：登录、输入、确认、云端目录选择、分享、详情、跨盘传输。
//!
//! 模式：从 `app.dialog` 取出对话框值 → 渲染并收集动作（`Modal`）→ 应用动作 →
//! 需要继续显示时再写回 `app.dialog`。这样不会在 UI 闭包里与 `&mut App` 冲突。

use crate::app::{
    AddDriveDialog, App, ConfirmAction, CrossCopyDialog, DetailsDialog, Dialog, DirPicker,
    DirPickerAction, InputAction, InputDialog, LoginDialog, LoginTab, ShareDialog, ToastKind,
    XunleiMethod,
};
use crate::theme::Theme;
use crate::widgets;
use crate::browser_login::{XunleiCmd, XunleiLoginMode, XunleiQrProvider};
use egui::{RichText, Ui};
use wp_core::model::{DriveKind, QrState, TaskState};

pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(dialog) = app.dialog.take() else {
        return;
    };
    let keep: Option<Dialog> = match dialog {
        Dialog::Login(mut d) => login(app, ctx, &mut d).then(|| Dialog::Login(d)),
        Dialog::AddDrive(mut d) => add_drive(app, ctx, &mut d).then(|| Dialog::AddDrive(d)),
        Dialog::Input(mut d) => input(app, ctx, &mut d).then(|| Dialog::Input(d)),
        Dialog::Confirm(d) => confirm(app, ctx, d),
        Dialog::DirPicker(mut d) => dir_picker(app, ctx, &mut d).then(|| Dialog::DirPicker(d)),
        Dialog::Share(mut d) => share(app, ctx, &mut d).then(|| Dialog::Share(d)),
        Dialog::Details(d) => details(app, ctx, d),
        Dialog::CrossCopy(mut d) => cross_copy(app, ctx, &mut d).then(|| Dialog::CrossCopy(d)),
        Dialog::AccountDetails(d) => account_details(app, ctx, d),
    };
    if let Some(d) = keep {
        app.dialog = Some(d);
    }
}

fn title_row(ui: &mut Ui, t: &Theme, title: &str, close: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).size(17.0).strong().color(t.text));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("✕").clicked() {
                *close = true;
            }
        });
    });
    ui.separator();
}

// ═══════════════════════════ 添加网盘 / 本机 ═══════════════════════════

fn drive_kind_desc(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::Baidu => "扫码 / Cookie 登录；同一家可加多个账号实例（凭证隔离）",
        DriveKind::Quark => "扫码登录；可加多个账号实例",
        DriveKind::Guangya => "扫码 / 短信 / 令牌；可加多个账号实例",
        DriveKind::Xunlei => "手机验证码 / 账号密码 / 微信 / QQ / 迅雷App扫码（内置浏览器）+ 令牌；可多实例",
        DriveKind::Unicom => "手机短信登录（内置浏览器，自动导入登录态）+ Cookie / 令牌；可多实例",
        DriveKind::Yidong => "手机短信登录（内置浏览器，自动导入登录态）+ Cookie / 令牌；可多实例",
        DriveKind::Feijipan => "内置浏览器登录（账号密码 / App 扫码，自动导入 appToken）+ 令牌 / Cookie；可多实例",
        DriveKind::PikPak => "邮箱/手机/第三方账号登录（内置浏览器，自动导入 OAuth 令牌）+ 令牌 / 登录态 JSON；可多实例",
        DriveKind::Gdrive => "Google 账号登录（内置浏览器，自动导入 Cookie / 令牌）+ Cookie / 令牌；可多实例",
        DriveKind::Pan123 => "内置浏览器登录（扫码/短信/密码均可，自动导入 localStorage 登录态）+ Cookie / 令牌；可多实例",
        DriveKind::Weiyun => "微信 / QQ 扫码登录（内置浏览器，自动导入登录态）+ Cookie / 令牌；可多实例",
        DriveKind::Ctfile => "邮箱/手机号/扫码登录（内置浏览器，自动导入登录态）+ Cookie / 令牌；可多实例",
        DriveKind::Mega => "网页登录（内置浏览器，自动导入 sid + 主密钥）+ 会话 JSON / 邮箱:密码；可多实例",
        DriveKind::Alipan => "扫码 / 手机号登录（内置浏览器，自动采集 localStorage.token）+ 令牌；可多实例",
        DriveKind::Tianyi => "手机短信/扫码登录（内置浏览器，自动导入登录态）+ Cookie；可多实例",
        DriveKind::OneDrive => "微软账号登录（内置浏览器，支持密码/验证码/Authenticator 2FA，自动导入令牌）+ 令牌 / Cookie；可多实例",
        DriveKind::Uc => "手机号 / 密码 / 微信扫码登录（内置浏览器，自动导入登录态）+ Cookie；可多实例",
        DriveKind::Local => "浏览与传输本机文件；单实例（已有则直接切换）",
        DriveKind::Fake => "内存演示数据、无需登录；用于界面与传输演练",
    }
}

fn add_drive(app: &mut App, ctx: &egui::Context, _d: &mut AddDriveDialog) -> bool {
    let t = app.theme;
    let mut close = false;
    let mut chosen: Option<DriveKind> = None;
    egui::Modal::new(crate::app::modal_id("add_drive_modal")).show(ctx, |ui| {
        ui.set_width(470.0);
        title_row(ui, &t, "添加网盘 / 本机", &mut close);
        widgets::hint(
            ui,
            &t,
            "先选类型再创建实例：云盘同一家可加多个账号（各自独立凭证）；本机/演示为单实例，已有则直接切换。",
        );
        ui.add_space(8.0);
        for kind in DriveKind::ALL {
            let existing = app.cfg.drives.iter().filter(|x| x.kind == kind).count();
            let brand = egui::Color32::from_rgb(
                kind.brand_color()[0],
                kind.brand_color()[1],
                kind.brand_color()[2],
            );
            ui.horizontal(|ui| {
                ui.label(RichText::new(kind.icon()).size(17.0).strong().color(brand));
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new(kind.label()).size(13.5).color(t.text));
                    ui.label(RichText::new(drive_kind_desc(kind)).size(11.0).color(t.text_weak));
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let single = matches!(kind, DriveKind::Local | DriveKind::Fake);
                    let btn_text = if single && existing > 0 { "切换" } else { "添加" };
                    if ui.button(btn_text).clicked() {
                        chosen = Some(kind);
                    }
                    if existing > 0 {
                        ui.label(
                            RichText::new(format!("已有 {existing} 个"))
                                .size(11.0)
                                .color(t.text_weak),
                        );
                    }
                });
            });
            ui.separator();
        }
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            if ui.button("取消").clicked() {
                close = true;
            }
            widgets::hint(ui, &t, "提示：删除某类全部实例后，仍可在这里重新添加。");
        });
    });
    if let Some(kind) = chosen {
        app.add_drive_from_dialog(kind);
        return false;
    }
    !close
}

// ═══════════════════════════ 登录 ═══════════════════════════

fn login(app: &mut App, ctx: &egui::Context, d: &mut LoginDialog) -> bool {
    let t = app.theme;
    let mut close = false;
    let mut outcome: Option<LoginOutcome> = None;
    let mut request_poll = false;
    let drive_name = app
        .slot_by_id(&d.drive)
        .map(|s| s.display().to_string())
        .unwrap_or_else(|| d.drive.clone());
    let kind = app
        .slot_by_id(&d.drive)
        .map(|s| s.cfg.kind)
        .unwrap_or(DriveKind::Baidu);

    egui::Modal::new(crate::app::modal_id("login_modal")).show(ctx, |ui| {
        ui.set_width(430.0);
        title_row(ui, &t, &format!("登录 · {drive_name}"), &mut close);

        // 登录方式标签
        let xunlei_ui = kind == DriveKind::Xunlei;
        ui.horizontal_wrapped(|ui| {
            let mut tab = d.tab;
            if xunlei_ui {
                // 迅雷登录重排：顶部按提供方分类（迅雷 / 微信 / QQ / 微博）再选方式；令牌/内置浏览器兜底。
                for (t, label) in [
                    (LoginTab::Xunlei, "⚡ 迅雷"),
                    (LoginTab::Wechat, "💬 微信"),
                    (LoginTab::Qq, "🐧 QQ"),
                    (LoginTab::Weibo, "🌐 微博"),
                    (LoginTab::Token, "🔑 令牌"),
                    (LoginTab::Browser, "🌐 内置浏览器"),
                ] {
                    if ui.selectable_label(tab == t, label).clicked() {
                        tab = t;
                    }
                }
            } else {
                if d.caps.qr
                    && ui
                        .selectable_label(tab == LoginTab::Qr, "📱 扫码")
                        .clicked()
                {
                    tab = LoginTab::Qr;
                }
                if d.caps.cookie
                    && ui
                        .selectable_label(tab == LoginTab::Cookie, "🍪 Cookie")
                        .clicked()
                {
                    tab = LoginTab::Cookie;
                }
                if d.caps.sms
                    && ui
                        .selectable_label(tab == LoginTab::Sms, "📨 短信")
                        .clicked()
                {
                    tab = LoginTab::Sms;
                }
                if d.caps.token
                    && ui
                        .selectable_label(tab == LoginTab::Token, "🔑 令牌")
                        .clicked()
                {
                    tab = LoginTab::Token;
                }
                if d.caps.browser
                    && ui
                        .selectable_label(tab == LoginTab::Browser, browser_tab_label(kind))
                        .clicked()
                {
                    tab = LoginTab::Browser;
                }
            }
            if tab != d.tab {
                // 离开浏览器标签时取消正在等待的浏览器登录，避免后台残留
                if d.tab == LoginTab::Browser && d.browser_busy && tab != LoginTab::Browser {
                    outcome = Some(LoginOutcome::CancelBrowser);
                }
                d.tab = tab;
                d.error.clear();
                if xunlei_ui {
                    if let Some(p) = match tab {
                        LoginTab::Xunlei => Some(XunleiQrProvider::Xunlei),
                        LoginTab::Wechat => Some(XunleiQrProvider::Wechat),
                        LoginTab::Qq => Some(XunleiQrProvider::Qq),
                        LoginTab::Weibo => Some(XunleiQrProvider::Weibo),
                        _ => None,
                    } {
                        d.xunlei_qr_provider = p;
                        d.xunlei_method = XunleiMethod::Qr;
                        d.xunlei_qr_png = None;
                        d.xunlei_qr_texture = None;
                        d.xunlei_qr_loading = true;
                        d.xunlei_sms_sent = false;
                        d.sms_hint.clear();
                        d.sms_code.clear();
                        d.xunlei_status = format!("正在获取 {} 二维码…", p.title());
                        outcome = Some(LoginOutcome::XunleiQrStart);
                    } else if tab == LoginTab::Token {
                        app.close_xunlei_session();
                    } else if tab == LoginTab::Browser && !d.browser_busy {
                        app.close_xunlei_session();
                        outcome = Some(LoginOutcome::StartBrowser);
                    }
                } else {
                    if tab == LoginTab::Qr && d.qr.is_none() {
                        outcome = Some(LoginOutcome::StartQr);
                    }
                    // 点「内置浏览器」标签即直接打开内置登录窗口（不用再点一次按钮）。
                    if tab == LoginTab::Browser && !d.browser_busy {
                        outcome = Some(LoginOutcome::StartBrowser);
                    }
                }
            }
        });
        ui.add_space(10.0);

        // 验收钩子：无头环境下自动点「打开浏览器登录」，验证 GUI→后台线程→事件链路
        #[cfg(feature = "acceptance")]
        if cfg!(feature = "acceptance")
            && std::env::var("WP_DEMO_BROWSER_LOGIN").is_ok()
            && d.tab == LoginTab::Browser
            && !d.browser_busy
            && d.browser_status.is_empty()
        {
            outcome = Some(LoginOutcome::StartBrowser);
        }

        match d.tab {
            LoginTab::Xunlei | LoginTab::Wechat | LoginTab::Qq | LoginTab::Weibo
                if kind == DriveKind::Xunlei =>
            {
                let provider = match d.tab {
                    LoginTab::Xunlei => XunleiQrProvider::Xunlei,
                    LoginTab::Wechat => XunleiQrProvider::Wechat,
                    LoginTab::Qq => XunleiQrProvider::Qq,
                    _ => XunleiQrProvider::Weibo,
                };
                let methods: &[XunleiMethod] = match provider {
                    XunleiQrProvider::Xunlei => {
                        &[XunleiMethod::Qr, XunleiMethod::Sms, XunleiMethod::Password]
                    }
                    XunleiQrProvider::Wechat => &[XunleiMethod::Qr],
                    XunleiQrProvider::Qq => &[XunleiMethod::Qr, XunleiMethod::Password],
                    XunleiQrProvider::Weibo => {
                        &[XunleiMethod::Qr, XunleiMethod::Sms, XunleiMethod::Password]
                    }
                };
                if !methods.contains(&d.xunlei_method) {
                    d.xunlei_method = XunleiMethod::Qr;
                }
                if methods.len() > 1 {
                    ui.horizontal_wrapped(|ui| {
                        for m in methods {
                            let selected = d.xunlei_method == *m;
                            if ui.selectable_label(selected, m.label()).clicked()
                                && d.xunlei_method != *m
                            {
                                d.xunlei_method = *m;
                                d.error.clear();
                                d.sms_hint.clear();
                                d.xunlei_sms_sent = false;
                                d.xunlei_status.clear();
                                if *m == XunleiMethod::Qr {
                                    d.xunlei_qr_png = None;
                                    d.xunlei_qr_texture = None;
                                    d.xunlei_qr_loading = true;
                                    d.xunlei_status =
                                        format!("正在获取 {} 二维码…", provider.title());
                                    outcome = Some(LoginOutcome::XunleiQrStart);
                                }
                            }
                        }
                    });
                    ui.add_space(6.0);
                }
                match (provider, d.xunlei_method) {
                    (_, XunleiMethod::Qr) => {
                        widgets::hint(
                            ui,
                            &t,
                            &format!(
                                "{} 扫码登录：用 {} 扫描下方二维码并确认授权；二维码由内置登录页实时生成并显示在本程序内，登录成功后自动导入会话。",
                                provider.title(),
                                match provider {
                                    XunleiQrProvider::Xunlei => "手机迅雷",
                                    XunleiQrProvider::Wechat => "微信",
                                    XunleiQrProvider::Qq => "手机 QQ",
                                    XunleiQrProvider::Weibo => "微博",
                                }
                            ),
                        );
                        ui.add_space(6.0);
                        if let Some(tex) = &d.xunlei_qr_texture {
                            ui.vertical_centered(|ui| {
                                let sized = egui::load::SizedTexture::from_handle(tex);
                                ui.add(
                                    egui::Image::new(sized)
                                        .fit_to_exact_size(egui::vec2(224.0, 224.0)),
                                );
                            });
                            ui.add_space(4.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new(provider.hint())
                                        .size(11.5)
                                        .color(t.text_weak),
                                );
                            });
                        } else if d.xunlei_qr_loading {
                            widgets::loading(ui, &t, "正在由内置登录页生成二维码…");
                        } else {
                            let (rect, _) = ui.allocate_exact_size(
                                egui::vec2(224.0, 224.0),
                                egui::Sense::hover(),
                            );
                            ui.painter().rect_filled(rect, 8, t.bg);
                            ui.painter().text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                format!("{} 二维码\n点击下方刷新获取", provider.title()),
                                egui::FontId::proportional(12.5),
                                t.text_weak,
                            );
                        }
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if widgets::secondary_button(ui, &t, "刷新二维码").clicked() {
                                d.xunlei_qr_png = None;
                                d.xunlei_qr_texture = None;
                                d.xunlei_qr_loading = true;
                                d.xunlei_status =
                                    format!("正在刷新 {} 二维码…", provider.title());
                                d.error.clear();
                                outcome = Some(LoginOutcome::XunleiQrStart);
                            }
                            widgets::hint(
                                ui,
                                &t,
                                "二维码过期/被扫后可刷新；也可改用「内置浏览器」手动扫码。",
                            );
                        });
                        widgets::hint(
                            ui,
                            &t,
                            "安全说明：二维码由内置 Chromium 后台运行登录页生成；扫码确认由对应官方 App 完成，本程序不伪造登录请求。",
                        );
                    }
                    (XunleiQrProvider::Xunlei, XunleiMethod::Sms)
                    | (XunleiQrProvider::Weibo, XunleiMethod::Sms) => {
                        let label = provider.title();
                        widgets::hint(
                            ui,
                            &t,
                            &format!(
                                "{label}手机短信登录：发送验证码由内置 {label} 登录页完成；\n收到短信后回到本页输入验证码即可登录。"
                            ),
                        );
                        ui.add_space(6.0);
                        ui.label(RichText::new("手机号").size(12.0).color(t.text_weak));
                        let phone_resp = ui.add(
                            egui::TextEdit::singleline(&mut d.phone)
                                .desired_width(f32::INFINITY)
                                .hint_text("请输入 11 位手机号"),
                        );
                        if phone_resp.changed() {
                            d.xunlei_sms_sent = false;
                            d.sms_hint.clear();
                            d.sms_code.clear();
                            d.sms_resend_at = None;
                        }
                        ui.add_space(4.0);
                        let can_send = phone_valid(&d.phone)
                            && d.sms_resend_at
                                .map(|t| {
                                    t.elapsed() >= std::time::Duration::from_secs(60)
                                })
                                .unwrap_or(true);
                        ui.horizontal(|ui| {
                            ui.add_enabled_ui(can_send, |ui| {
                                if widgets::secondary_button(ui, &t, "发送验证码").clicked() {
                                    d.error.clear();
                                    d.xunlei_sms_sent = false;
                                    d.sms_code.clear();
                                    d.xunlei_status = format!("正在向{label}发送短信验证码…");
                                    d.sms_resend_at = Some(
                                        std::time::Instant::now()
                                            + std::time::Duration::from_secs(60),
                                    );
                                    outcome = Some(LoginOutcome::XunleiSmsSend);
                                }
                            });
                            if let Some(at) = d.sms_resend_at {
                                let left = 60u64.saturating_sub(at.elapsed().as_secs());
                                if left > 0 && !d.xunlei_sms_sent {
                                    widgets::hint(ui, &t, &format!("{left}s 后可重发"));
                                }
                            }
                            if d.xunlei_sms_sent
                                && widgets::secondary_button(ui, &t, "重新发送").clicked()
                            {
                                d.error.clear();
                                d.xunlei_sms_sent = false;
                                d.sms_code.clear();
                                d.xunlei_status = format!("正在重新发送{label}验证码…");
                                outcome = Some(LoginOutcome::XunleiSmsSend);
                            }
                        });
                        if d.xunlei_sms_sent {
                            ui.add_space(6.0);
                            ui.label(RichText::new("短信验证码").size(12.0).color(t.text_weak));
                            ui.add(
                                egui::TextEdit::singleline(&mut d.sms_code)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("请输入 6 位验证码"),
                            );
                            ui.add_space(6.0);
                            let can_verify = code_valid(&d.sms_code);
                            ui.add_enabled_ui(can_verify, |ui| {
                                if widgets::primary_button(ui, &t, "登录").clicked() {
                                    d.error.clear();
                                    d.xunlei_status = format!("正在提交{label}短信验证码…");
                                    outcome = Some(LoginOutcome::XunleiSmsVerify);
                                }
                            });
                            if !can_verify && !d.sms_code.trim().is_empty() {
                                widgets::error_banner(ui, &t, "验证码应为 4~8 位数字");
                            }
                        }
                        if !d.sms_hint.is_empty() {
                            ui.add_space(4.0);
                            widgets::success_banner(ui, &t, &d.sms_hint);
                        }
                        widgets::hint(
                            ui,
                            &t,
                            "若提示风控/需要额外验证，请改用「内置浏览器」手动完成。",
                        );
                    }
                    (XunleiQrProvider::Wechat, XunleiMethod::Sms)
                    | (XunleiQrProvider::Qq, XunleiMethod::Sms) => {
                        widgets::hint(ui, &t, "该登录方式不支持手机短信，请选择扫码或账号密码。");
                    }
                    (_, XunleiMethod::Password) => {
                        let label = provider.title();
                        let (hint_title, acct_hint) = match provider {
                            XunleiQrProvider::Xunlei => (
                                "迅雷账号密码登录：支持手机号 / 邮箱 / 迅雷账号 + 密码。",
                                "手机号 / 邮箱 / 迅雷账号",
                            ),
                            XunleiQrProvider::Qq => (
                                "QQ 账号密码登录：支持 QQ 号 / 邮箱 / 手机号 + 密码。",
                                "QQ 号 / 邮箱 / 手机号",
                            ),
                            _ => (
                                "微博账号密码登录：支持手机号 / 邮箱 + 密码。",
                                "手机号或邮箱",
                            ),
                        };
                        widgets::hint(
                            ui,
                            &t,
                            &format!("{hint_title}\n提交由内置 {label} 真实登录页完成；若要求滑块/短信/风控校验，请改用「内置浏览器」手动完成。"),
                        );
                        ui.add_space(6.0);
                        ui.label(RichText::new(acct_hint).size(12.0).color(t.text_weak));
                        ui.add(
                            egui::TextEdit::singleline(&mut d.xunlei_account)
                                .desired_width(f32::INFINITY)
                                .hint_text(acct_hint),
                        );
                        ui.add_space(4.0);
                        ui.label(RichText::new("密码").size(12.0).color(t.text_weak));
                        ui.add(
                            egui::TextEdit::singleline(&mut d.xunlei_password)
                                .desired_width(f32::INFINITY)
                                .password(true)
                                .hint_text("请输入密码（仅本次内存使用，不保存）"),
                        );
                        ui.add_space(8.0);
                        let can_submit = !d.xunlei_account.trim().is_empty()
                            && !d.xunlei_password.is_empty();
                        ui.add_enabled_ui(can_submit, |ui| {
                            if widgets::primary_button(
                                ui,
                                &t,
                                &format!("{label}账号密码登录"),
                            )
                            .clicked()
                            {
                                d.error.clear();
                                d.xunlei_status = format!("正在向{label}提交账号密码…");
                                outcome = Some(LoginOutcome::XunleiPassword);
                            }
                        });
                        if !can_submit {
                            widgets::hint(ui, &t, "请填写账号和密码");
                        }
                        widgets::hint(
                            ui,
                            &t,
                            "密码只传给内置 Chromium 中的官方登录页自动填写，不写入日志/不落盘；如页面要求额外验证，请使用「内置浏览器」标签。",
                        );
                    }
                }
            }
            LoginTab::Qr if kind == DriveKind::Xunlei => {
                widgets::hint(
                    ui,
                    &t,
                    "迅雷扫码登录（与光鸭同样式）：选择提供方后，用对应 App 扫描下方二维码并确认；\n二维码由内置迅雷登录页实时生成并显示在本程序内，登录成功后自动导入会话。",
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    for p in XunleiQrProvider::all() {
                        let selected = d.xunlei_qr_provider == p;
                        if ui
                            .selectable_label(selected, format!("{} {}", p.icon(), p.title()))
                            .clicked()
                            && (d.xunlei_qr_provider != p || d.xunlei_qr_png.is_none())
                        {
                            d.xunlei_qr_provider = p;
                            d.xunlei_qr_png = None;
                            d.xunlei_qr_texture = None;
                            d.xunlei_qr_loading = true;
                            d.xunlei_status = format!("正在获取 {} 二维码…", p.title());
                            d.error.clear();
                            outcome = Some(LoginOutcome::XunleiQrStart);
                        }
                    }
                });
                ui.add_space(6.0);
                if let Some(tex) = &d.xunlei_qr_texture {
                    ui.vertical_centered(|ui| {
                        let sized = egui::load::SizedTexture::from_handle(tex);
                        ui.add(
                            egui::Image::new(sized).fit_to_exact_size(egui::vec2(224.0, 224.0)),
                        );
                    });
                    ui.add_space(4.0);
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(d.xunlei_qr_provider.hint())
                                .size(11.5)
                                .color(t.text_weak),
                        );
                    });
                } else if d.xunlei_qr_loading {
                    widgets::loading(ui, &t, "正在由内置登录页生成二维码…");
                } else {
                    let (rect, _) = ui.allocate_exact_size(
                        egui::vec2(224.0, 224.0),
                        egui::Sense::hover(),
                    );
                    ui.painter().rect_filled(rect, 8, t.bg);
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("{} 二维码\n点击下方刷新获取", d.xunlei_qr_provider.title()),
                        egui::FontId::proportional(12.5),
                        t.text_weak,
                    );
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if widgets::secondary_button(ui, &t, "刷新二维码").clicked() {
                        d.xunlei_qr_png = None;
                        d.xunlei_qr_texture = None;
                        d.xunlei_qr_loading = true;
                        d.xunlei_status =
                            format!("正在刷新 {} 二维码…", d.xunlei_qr_provider.title());
                        d.error.clear();
                        outcome = Some(LoginOutcome::XunleiQrStart);
                    }
                    widgets::hint(ui, &t, "二维码过期/被扫后可点刷新；也可改用「内置浏览器」手动扫码。");
                });
                widgets::hint(
                    ui,
                    &t,
                    "安全说明：二维码由内置 Chromium 在后台运行迅雷真实登录页生成；扫码确认由微信/QQ/微博/迅雷 App 完成，本程序不伪造登录请求。",
                );
            }
            LoginTab::Password => {
                widgets::hint(
                    ui,
                    &t,
                    "迅雷账号密码登录：支持手机号 / 邮箱 / 迅雷账号 + 密码。\n提交由内置迅雷登录页完成（若要求滑块/短信验证/风控校验，请用「内置浏览器」手动完成）。",
                );
                ui.add_space(6.0);
                ui.label(RichText::new("账号 / 手机号 / 邮箱").size(12.0).color(t.text_weak));
                ui.add(
                    egui::TextEdit::singleline(&mut d.xunlei_account)
                        .desired_width(f32::INFINITY)
                        .hint_text("请输入手机号 / 邮箱 / 迅雷账号"),
                );
                ui.add_space(4.0);
                ui.label(RichText::new("密码").size(12.0).color(t.text_weak));
                ui.add(
                    egui::TextEdit::singleline(&mut d.xunlei_password)
                        .desired_width(f32::INFINITY)
                        .password(true)
                        .hint_text("请输入密码（仅本次内存使用，不保存）"),
                );
                ui.add_space(8.0);
                let can_submit = !d.xunlei_account.trim().is_empty()
                    && !d.xunlei_password.is_empty();
                ui.add_enabled_ui(can_submit, |ui| {
                    if widgets::primary_button(ui, &t, "账号密码登录").clicked() {
                        d.error.clear();
                        d.xunlei_status = "正在提交账号密码…".into();
                        outcome = Some(LoginOutcome::XunleiPassword);
                    }
                });
                if !can_submit {
                    widgets::hint(ui, &t, "请填写账号和密码");
                }
                widgets::hint(
                    ui,
                    &t,
                    "密码只传给内置 Chromium 的迅雷登录页自动填写，不写入日志/不落盘；如登录页要求额外验证，请改用「内置浏览器」标签。",
                );
            }
            LoginTab::Sms if kind == DriveKind::Xunlei => {
                widgets::hint(
                    ui,
                    &t,
                    "迅雷短信登录（与光鸭同样式）：发送验证码由内置迅雷登录页完成；\n手机收到验证码后回到本页输入并登录，成功后自动导入。",
                );
                ui.add_space(6.0);
                ui.label(RichText::new("手机号").size(12.0).color(t.text_weak));
                let phone_resp = ui.add(
                    egui::TextEdit::singleline(&mut d.phone)
                        .desired_width(f32::INFINITY)
                        .hint_text("请输入 11 位手机号"),
                );
                if phone_resp.changed() {
                    d.xunlei_sms_sent = false;
                    d.sms_hint.clear();
                    d.sms_code.clear();
                    d.sms_resend_at = None;
                }
                ui.add_space(4.0);
                let can_send = phone_valid(&d.phone)
                    && d.sms_resend_at.map(|t| t.elapsed() >= std::time::Duration::from_secs(60)).unwrap_or(true);
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(can_send, |ui| {
                        if widgets::secondary_button(ui, &t, "发送验证码").clicked() {
                            d.error.clear();
                            d.xunlei_sms_sent = false;
                            d.sms_code.clear();
                            d.xunlei_status = "正在向迅雷发送短信验证码…".into();
                            d.sms_resend_at = Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
                            outcome = Some(LoginOutcome::XunleiSmsSend);
                        }
                    });
                    if let Some(at) = d.sms_resend_at {
                        let left = 60u64.saturating_sub(at.elapsed().as_secs());
                        if left > 0 && !d.xunlei_sms_sent {
                            widgets::hint(ui, &t, &format!("{left}s 后可重发"));
                        }
                    }
                    if d.xunlei_sms_sent {
                        if widgets::secondary_button(ui, &t, "重新发送").clicked() {
                            d.error.clear();
                            d.xunlei_sms_sent = false;
                            d.sms_code.clear();
                            d.xunlei_status = "正在重新发送验证码…".into();
                            outcome = Some(LoginOutcome::XunleiSmsSend);
                        }
                    }
                });
                if d.xunlei_sms_sent {
                    ui.add_space(6.0);
                    ui.label(RichText::new("短信验证码").size(12.0).color(t.text_weak));
                    ui.add(
                        egui::TextEdit::singleline(&mut d.sms_code)
                            .desired_width(f32::INFINITY)
                            .hint_text("请输入 6 位验证码"),
                    );
                    ui.add_space(6.0);
                    let can_verify = code_valid(&d.sms_code);
                    ui.add_enabled_ui(can_verify, |ui| {
                        if widgets::primary_button(ui, &t, "登录").clicked() {
                            d.error.clear();
                            d.xunlei_status = "正在提交短信验证码…".into();
                            outcome = Some(LoginOutcome::XunleiSmsVerify);
                        }
                    });
                    if !can_verify && !d.sms_code.trim().is_empty() {
                        widgets::error_banner(ui, &t, "验证码应为 4~8 位数字");
                    }
                }
                if !d.sms_hint.is_empty() {
                    ui.add_space(4.0);
                    widgets::success_banner(ui, &t, &d.sms_hint);
                }
                widgets::hint(
                    ui,
                    &t,
                    "短信发送与验证失败原因（如风控/需验证码校验）会显示在上方；也可改用「内置浏览器」手动完成。",
                );
            }
            LoginTab::Qr => {
                if d.qr.is_none() {
                    widgets::hint(ui, &t, "正在向网盘申请登录二维码…");
                    if widgets::secondary_button(ui, &t, "重新获取二维码").clicked() {
                        outcome = Some(LoginOutcome::StartQr);
                    }
                } else {
                    let expired = d.qr_state == QrState::Expired;
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            if let Some(tex) = &d.qr_texture {
                                let sized = egui::load::SizedTexture::from_handle(tex);
                                ui.add(
                                    egui::Image::new(sized)
                                        .fit_to_exact_size(egui::vec2(200.0, 200.0)),
                                );
                            } else {
                                let (rect, _) = ui.allocate_exact_size(
                                    egui::vec2(200.0, 200.0),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(rect, 8, t.bg);
                                ui.painter().text(
                                    rect.center(),
                                    egui::Align2::CENTER_CENTER,
                                    d.qr.as_ref()
                                        .and_then(|q| q.url.clone())
                                        .unwrap_or_else(|| "二维码图片不可用".into()),
                                    egui::FontId::proportional(12.0),
                                    t.text_weak,
                                );
                            }
                            ui.add_space(6.0);
                            let state_color = match d.qr_state {
                                QrState::Waiting => t.accent,
                                QrState::Scanned => t.warning,
                                QrState::Expired => t.error,
                                QrState::Success => t.success,
                                QrState::Canceled => t.text_weak,
                            };
                            ui.label(
                                RichText::new(d.qr_state.label())
                                    .size(13.0)
                                    .color(state_color),
                            );
                        });
                        ui.add_space(12.0);
                        ui.vertical(|ui| {
                            ui.set_max_width(190.0);
                            if let Some(q) = &d.qr {
                                if !q.hint.is_empty() {
                                    ui.label(RichText::new(&q.hint).size(12.0).color(t.text));
                                }
                                if let Some(code) = &q.code {
                                    ui.label(
                                        RichText::new(format!("设备码：{code}"))
                                            .size(12.0)
                                            .color(t.accent),
                                    );
                                }
                                if let Some(url) = &q.url {
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new("若二维码不显示，可复制链接/打开登录页：")
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                    ui.label(
                                        RichText::new(crate::widgets::ellipsis(url, 60))
                                            .size(10.5)
                                            .color(t.accent),
                                    );
                                }
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    if let Some(url) = &q.url {
                                        if ui.small_button("📋 复制链接").clicked() {
                                            ui.ctx().copy_text(url.clone());
                                        }
                                    }
                                    if let Some(code) = &q.code {
                                        if ui.small_button("📋 复制设备码").clicked() {
                                            ui.ctx().copy_text(code.clone());
                                        }
                                    }
                                    if q.image_png.is_some()
                                        && ui.small_button("💾 保存二维码").clicked()
                                    {
                                        outcome = Some(LoginOutcome::SaveQr);
                                    }
                                    if ui.small_button("⟳ 刷新二维码").clicked() {
                                        outcome = Some(LoginOutcome::StartQr);
                                    }
                                });
                                if q.expires_in_secs > 0 && d.qr_state != QrState::Expired {
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new(format!("有效期约 {} 秒", q.expires_in_secs))
                                            .size(11.0)
                                            .color(t.text_weak),
                                    );
                                }
                            }
                            if !d.qr_message.is_empty() {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(&d.qr_message).size(12.0).color(t.text_weak),
                                );
                            }
                            if expired && widgets::primary_button(ui, &t, "⟳ 重新获取").clicked()
                            {
                                outcome = Some(LoginOutcome::StartQr);
                            }
                        });
                    });
                    // 轮询
                    if matches!(d.qr_state, QrState::Waiting | QrState::Scanned)
                        && !d.poll_inflight
                        && d.qr_timer.elapsed() > std::time::Duration::from_millis(800)
                    {
                        d.poll_inflight = true;
                        d.qr_timer = std::time::Instant::now();
                        request_poll = true;
                    }
                }
            }
            LoginTab::Cookie => {
                let (required, download_extra) = cookie_required(kind);
                let howto = cookie_howto(kind);
                widgets::hint(
                    ui,
                    &t,
                    &format!(
                        "粘贴浏览器 Cookie（需含 {}）。{howto}",
                        required.join(" + ")
                    ),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.small_button("🌐 打开登录页").clicked() {
                        let url = login_url(kind);
                        let _ = wp_core::paths::open_path(std::path::Path::new(url));
                    }
                    if ui.small_button("清空").clicked() {
                        d.cookie_text.clear();
                    }
                });
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::multiline(&mut d.cookie_text)
                        .desired_width(f32::INFINITY)
                        .desired_rows(5)
                        .hint_text(cookie_placeholder(kind)),
                );
                let chk = cookie_check(kind, &d.cookie_text);
                ui.add_space(6.0);
                if !d.cookie_text.trim().is_empty() {
                    if chk.missing.is_empty() {
                        widgets::success_banner(
                            ui,
                            &t,
                            &format!(
                                "已识别 {} 个字段，必填字段齐全（{}）",
                                chk.count,
                                required.join("、")
                            ),
                        );
                        if !download_extra.is_empty()
                            && !download_extra.iter().any(|k| chk.present.iter().any(|p| p == k))
                        {
                            ui.add_space(4.0);
                            widgets::warn_banner(
                                ui,
                                &t,
                                &format!(
                                    "未发现 {}：下载直链可能被 CDN 拒绝（V9 老项目实测）；建议从浏览器复制完整 Cookie，或先尝试登录。",
                                    download_extra.join("/")
                                ),
                            );
                        }
                    } else {
                        widgets::error_banner(
                            ui,
                            &t,
                            &format!(
                                "缺少必填字段：{}（当前识别 {} 个字段）",
                                chk.missing.join("、"),
                                chk.count
                            ),
                        );
                    }
                }
                ui.add_space(6.0);
                ui.add_enabled_ui(chk.missing.is_empty(), |ui| {
                    if widgets::primary_button(ui, &t, "导入并校验").clicked() {
                        outcome = Some(LoginOutcome::Cookie);
                    }
                });
            }
            LoginTab::Sms => {
                let resend_left = d
                    .sms_resend_at
                    .map(|at| {
                        at.saturating_duration_since(std::time::Instant::now())
                            .as_secs()
                    })
                    .unwrap_or(0);
                widgets::hint(
                    ui,
                    &t,
                    "光鸭短信登录：手机号需与账号绑定（含国家码），验证码 5 分钟内有效，60 秒后可重发。",
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("手机号").size(12.5).color(t.text));
                    ui.add(
                        egui::TextEdit::singleline(&mut d.phone)
                            .desired_width(210.0)
                            .hint_text("+8613800000000"),
                    );
                    let phone_ok = phone_valid(&d.phone);
                    let btn_text = if resend_left > 0 {
                        format!("⏱ {resend_left}s")
                    } else if d.sms_hint.is_empty() {
                        "发送验证码".to_string()
                    } else {
                        "重新发送".to_string()
                    };
                    if ui
                        .add_enabled(
                            phone_ok && resend_left == 0,
                            egui::Button::new(RichText::new(btn_text).size(12.0)),
                        )
                        .clicked()
                    {
                        outcome = Some(LoginOutcome::SmsSend);
                    }
                });
                if !phone_valid(&d.phone) && !d.phone.trim().is_empty() {
                    ui.add_space(2.0);
                    widgets::error_banner(ui, &t, "手机号格式不对：只需数字加可选国家码 +，如 +8613800000000");
                }
                ui.add_space(6.0);
                if !d.sms_hint.is_empty() {
                    widgets::success_banner(ui, &t, &d.sms_hint);
                    ui.add_space(4.0);
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new("验证码").size(12.5).color(t.text));
                    ui.add(
                        egui::TextEdit::singleline(&mut d.sms_code)
                            .desired_width(120.0)
                            .hint_text("6 位数字"),
                    );
                    let code_ok = code_valid(&d.sms_code);
                    if ui
                        .add_enabled(
                            code_ok && phone_valid(&d.phone),
                            egui::Button::new(RichText::new("登录").size(12.0)),
                        )
                        .clicked()
                    {
                        outcome = Some(LoginOutcome::SmsVerify);
                    }
                });
                if !code_valid(&d.sms_code) && !d.sms_code.trim().is_empty() {
                    ui.add_space(2.0);
                    widgets::error_banner(ui, &t, "验证码应为 4~8 位数字");
                }
            }
            LoginTab::Browser => {
                widgets::hint(ui, &t, browser_tab_hint(kind));
                ui.add_space(6.0);
                // 登录内核预检：缺失时先在界面上暴露，而不是等点击才报错
                let kernel = crate::browser_login::kernel_info();
                match &kernel {
                    Some(k) => {
                        widgets::hint(ui, &t, &format!("登录内核：{}（{}）", k.version, k.path.display()));
                    }
                    None => {
                        widgets::hint(
                            ui,
                            &t,
                            "⚠ 未找到登录内核（程序目录下的「登录内核/」）。请使用完整绿色版，或先在仓库执行 scripts/fetch-login-chromium.sh。",
                        );
                    }
                }
                ui.add_space(6.0);
                // 光鸭：内置窗口只显示设备授权页，进度靠设备码轮询驱动
                if d.browser_device
                    && !d.poll_inflight
                    && matches!(d.qr_state, QrState::Waiting | QrState::Scanned)
                    && d.qr_timer.elapsed() > std::time::Duration::from_millis(800)
                {
                    d.poll_inflight = true;
                    d.qr_timer = std::time::Instant::now();
                    request_poll = true;
                }
                if d.browser_busy {
                    if d.browser_device {
                        widgets::loading(ui, &t, "光鸭设备授权页已打开：确认后自动导入…");
                    } else {
                        widgets::loading(ui, &t, browser_busy_text());
                    }
                    ui.add_space(4.0);
                    if widgets::secondary_button(ui, &t, "取消内置登录").clicked() {
                        outcome = Some(LoginOutcome::CancelBrowser);
                    }
                } else if kind == DriveKind::Xunlei {
                    // 迅雷：显式列出 手机 / 账号密码 / 微信 / QQ / 迅雷App扫码 入口；
                    // 选择后打开内置窗口并由 CDP 自动定位到该方式（见 browser_login::xunlei_prepare_login）。
                    ui.label(
                        RichText::new("选择迅雷登录方式（在随后打开的内置窗口里完成操作）")
                            .size(12.5)
                            .color(t.text),
                    );
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        for (mode, icon, label) in [
                            (XunleiLoginMode::Phone, "📱", "手机验证码登录"),
                            (XunleiLoginMode::Password, "🔑", "账号密码登录"),
                            (XunleiLoginMode::Wechat, "💬", "微信扫码登录"),
                            (XunleiLoginMode::Qq, "🐧", "QQ 扫码登录"),
                            (XunleiLoginMode::Qr, "📷", "迅雷 App 扫码"),
                            (XunleiLoginMode::Auto, "🌐", "内置浏览器（自选）"),
                        ] {
                            let selected = d.xunlei_mode == mode;
                            let text = format!("{icon} {label}");
                            if ui.selectable_label(selected, text).clicked() {
                                d.xunlei_mode = mode;
                                d.error.clear();
                                outcome = Some(LoginOutcome::StartBrowser);
                            }
                        }
                    });
                    ui.add_space(4.0);
                    widgets::hint(
                        ui,
                        &t,
                        "点选一种方式 → 内置窗口自动定位到对应登录页（手机/账号密码在窗口内填写；微信/QQ 用手机扫码授权；迅雷App扫码用手机迅雷）。成功后自动导入会话，无需复制 Token。",
                    );
                } else if widgets::primary_button(ui, &t, browser_button_label()).clicked() {
                    outcome = Some(LoginOutcome::StartBrowser);
                }
                if d.browser_device && !d.qr_message.is_empty() {
                    ui.add_space(4.0);
                    widgets::hint(ui, &t, &format!("设备授权：{}", d.qr_message));
                }
                if !d.browser_status.is_empty() {
                    ui.add_space(6.0);
                    widgets::hint(ui, &t, &d.browser_status);
                }
                ui.add_space(6.0);
                widgets::hint(ui, &t, browser_footer_hint(kind));
            }
            LoginTab::Token => {
                let token_hint = match kind {
                    DriveKind::Xunlei => {
                        "迅雷令牌登录：粘贴浏览器 localStorage 中 \
                         credentials_Xqp0kJBXWhwaTpB6 的整段 JSON，\
                         或整段登录态 JSON / 裸 refresh_token（a1. 开头）。\n\
                         可用内置浏览器登录后自动导入，无需手工复制。"
                    }
                    DriveKind::Unicom => {
                        "联通云盘令牌登录：可粘贴 WoCloud-Web-Token（UUID），\
                         也可粘贴 localStorage 里的 wocloudinfo（base64）或整段登录回传 JSON。\n\
                         可用内置浏览器完成手机短信登录后自动导入，无需手工复制。"
                    }
                    DriveKind::Yidong => {
                        "移动云盘令牌登录：可粘贴整段 Cookie（含 authorization、ud_id、skey）、\
                         Basic 开头的 authorization，或浏览器登录回传 JSON。\n\
                        可用内置浏览器完成手机短信登录后自动导入，无需手工复制。"
                    }
                    DriveKind::Pan123 => {
                        "123云盘令牌登录：可粘贴 authorToken（JWT，可带 Bearer 前缀）与 LoginUuid\
                         （两行或 JSON），也可粘贴整段 Cookie 文本（authorToken=...; LoginUuid=...）\
                         或浏览器登录回传 JSON。\n\
                         可用内置浏览器完成登录（扫码/短信/密码均可）后自动导入，无需手工复制。"
                    }
                    DriveKind::Feijipan => {
                        "小飞机网盘令牌登录：可粘贴 appToken（localStorage `disk-pc-vuex` 的 \
                         common.appToken），也可粘贴 `appToken=...;` 文本或浏览器登录回传 JSON。\n\
                         可用内置浏览器完成登录（账号密码 / App 扫码）后自动导入，无需手工复制。"
                    }
                    DriveKind::PikPak => {
                        "PikPak 登录态：粘贴内置浏览器登录后 localStorage 里的\
                         credentials_YUMx5nI8ZU8Ap8pm 整段 JSON（含 access_token / refresh_token / sub），\
                         或整段登录回传 JSON / access_token（eyJ 开头）/ refresh_token（os. 开头）。\n\
                         可用内置浏览器登录后自动导入，无需手工复制。"
                    }
                    DriveKind::Gdrive => {
                        "谷歌云盘令牌登录：可粘贴 OAuth access token（ya29. 开头），\
                         也可粘贴整段 Cookie（含 SID、HSID、SSID、APISID、SAPISID 等）\
                         或浏览器登录回传 JSON。\n\
                         推荐用内置浏览器完成 Google 账号登录后自动导入（Cookie 可长期复用）。"
                    }
                    DriveKind::Weiyun => {
                        "腾讯微云令牌登录：可粘贴整段 Cookie（含 wyctoken，以及 weiyun_wx_openid / \
                         openid / skey / p_skey 之一）或浏览器登录回传 JSON。\n\
                         可用内置浏览器扫码登录后自动导入，无需手工复制。"
                    }
                    DriveKind::Ctfile => {
                        "城通网盘令牌登录：可粘贴整段 Cookie（含 ctfile_session、ct_uid）、\
                         单独的 ctfile_session（64 位 hex，刷新令牌）或 Bearer 访问令牌，\
                         也可粘贴浏览器登录回传 JSON。\n\
                         可用内置浏览器完成网页登录后自动导入，无需手工复制。"
                    }
                    DriveKind::Mega => {
                        "Mega 令牌登录：粘贴内置浏览器回传的会话 JSON（含 sid 与主密钥 k），\
                         或 `sid=...; k=[...]; handle=...`；也支持 `邮箱:密码`（旧/新账户 v1/v2 口令登录，\
                         开启两步验证的账号请用内置浏览器）。可用内置浏览器登录后自动导入，无需手工复制。"
                    }
        DriveKind::Alipan => {
            "阿里云盘令牌登录：粘贴 localStorage.token 的整段 JSON（含 access_token / refresh_token / \
             token_type），或 `access_token=...; refresh_token=...`、或 `Bearer ...` 头。\n\
             注意：Cookie 不能直接调用云盘接口，必须用 access_token；\
             可用内置浏览器扫码/手机号登录后自动采集，无需手工复制。"
        }
                    DriveKind::Tianyi => {
                        "天翼云盘令牌登录：可粘贴整段 Cookie（含 COOKIE_LOGIN_USER、JSESSIONID），\
                         或浏览器登录回传 JSON（cookies / login_user）。\n\
                         可用内置浏览器完成登录后自动导入，无需手工复制。"
                    }
                    DriveKind::OneDrive => {
                        "OneDrive 令牌登录：可粘贴浏览器登录回传 JSON（含 access_token / refresh_token / onedrive_token）、\
                         access_token=…; refresh_token=… 键值文本、裸 Graph access_token（EwB…）或裸 refresh_token（M.…）。\n\
                         推荐直接用内置浏览器完成微软账号登录（支持 2FA），成功后自动解出令牌并导入。"
                    }
                    DriveKind::Uc => {
                        "UC网盘令牌登录：粘贴整段 Cookie（含 __puus、__kps、__uid、__kp），\
                         与「Cookie」标签等效；__puus 是必需会话凭证。\n\
                         可用内置浏览器完成手机号/密码/微信扫码登录后自动导入，无需手工复制。"
                    }
                    _ => {
                        "光鸭令牌登录：可粘贴 access token，也可粘贴登录接口返回的 JSON（含 access_token/refresh_token）。"
                    }
                };
                widgets::hint(
                    ui,
                    &t,
                    token_hint,
                );
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::multiline(&mut d.token_text)
                        .desired_width(f32::INFINITY)
                        .desired_rows(4)
                        .hint_text("access_token 或 {\"access_token\":\"...\",\"refresh_token\":\"...\"}"),
                );
                ui.add_space(6.0);
                let token_ok = !d.token_text.trim().is_empty();
                ui.add_enabled_ui(token_ok, |ui| {
                    if widgets::primary_button(ui, &t, "令牌登录").clicked() {
                        outcome = Some(LoginOutcome::Token);
                    }
                });
                if !token_ok && !d.token_text.trim().is_empty() {
                    ui.add_space(2.0);
                    widgets::error_banner(ui, &t, "令牌为空或只有空白字符");
                }
            }
            // 非迅雷网盘不会进入这四个分类；防御性兜底避免 exhaustive 编译错误。
            LoginTab::Xunlei | LoginTab::Wechat | LoginTab::Qq | LoginTab::Weibo => {}

        }

        if !d.xunlei_status.is_empty() && kind == DriveKind::Xunlei {
            ui.add_space(6.0);
            widgets::hint(ui, &t, &d.xunlei_status);
        }
        if !d.error.is_empty() {
            ui.add_space(8.0);
            widgets::error_banner(ui, &t, &d.error);
        }
        if d.busy {
            ui.add_space(6.0);
            widgets::loading(ui, &t, "正在处理…");
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("关闭").clicked() {
                close = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                widgets::hint(ui, &t, "登录成功后会自动刷新目录");
            });
        });
    });

    // 轮询请求（异步）
    if request_poll {
        app.poll_qr_async(&d.drive);
    }
    // 动作
    if let Some(o) = outcome {
        match o {
            LoginOutcome::StartQr => {
                d.qr = None;
                d.qr_texture = None;
                d.error.clear();
                d.busy = true;
                app.begin_qr_async(&d.drive);
            }
            LoginOutcome::Cookie => {
                let text = d.cookie_text.trim().to_string();
                if text.is_empty() {
                    d.error = "请先粘贴 Cookie".into();
                } else {
                    d.busy = true;
                    d.error.clear();
                    app.login_cookie_async(&d.drive, text);
                }
            }
            LoginOutcome::SmsSend => {
                let phone = d.phone.trim().to_string();
                if !phone_valid(&phone) {
                    d.error = "手机号格式不对：只需数字加可选国家码 +，如 +8613800000000".into();
                } else {
                    d.busy = true;
                    d.error.clear();
                    d.sms_code.clear();
                    // 老项目同款 60s 重发倒计时；事件返回前先置位，避免连点
                    d.sms_resend_at =
                        Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
                    app.login_sms_send_async(&d.drive, phone);
                }
            }
            LoginOutcome::SmsVerify => {
                d.busy = true;
                d.error.clear();
                app.login_sms_verify_async(
                    &d.drive,
                    d.phone.trim().to_string(),
                    d.sms_code.trim().to_string(),
                );
            }
            LoginOutcome::Token => {
                let token = d.token_text.trim().to_string();
                if token.is_empty() {
                    d.error = "请先粘贴令牌".into();
                } else {
                    d.busy = true;
                    d.error.clear();
                    app.login_token_async(&d.drive, token);
                }
            }
            LoginOutcome::StartBrowser => {
                d.browser_busy = true;
                d.browser_status = if kind == DriveKind::Xunlei {
                    "正在打开内置浏览器（可手动选择手机/密码/微信/QQ/扫码）…".into()
                } else {
                    "正在启动浏览器…".into()
                };
                d.error.clear();
                if kind == DriveKind::Xunlei {
                    // 内置浏览器是手动兜底；关闭类光鸭界面在后台跑的离屏会话，避免两个 Chromium。
                    app.close_xunlei_session();
                }
                let mode = if kind == DriveKind::Xunlei {
                    XunleiLoginMode::Auto
                } else {
                    d.xunlei_mode
                };
                app.start_browser_login(&d.drive, mode);
            }
            LoginOutcome::XunleiQrStart => {
                d.xunlei_qr_loading = true;
                d.xunlei_qr_png = None;
                d.xunlei_qr_texture = None;
                d.xunlei_status = format!(
                    "正在获取 {} 二维码…",
                    d.xunlei_qr_provider.title()
                );
                d.error.clear();
                app.start_xunlei_qr(&d.drive, d.xunlei_qr_provider);
            }
            LoginOutcome::XunleiPassword => {
                let account = d.xunlei_account.trim().to_string();
                let password = d.xunlei_password.clone();
                if account.is_empty() || password.is_empty() {
                    d.error = "请填写账号和密码".into();
                } else {
                    d.error.clear();
                    d.xunlei_status = format!(
                        "正在向{}登录页提交账号密码…",
                        d.xunlei_qr_provider.title()
                    );
                    app.send_xunlei_cmd(
                        &d.drive,
                        XunleiCmd::StartPassword {
                            provider: d.xunlei_qr_provider,
                            account,
                            password,
                        },
                    );
                }
            }
            LoginOutcome::XunleiSmsSend => {
                let phone = d.phone.trim().to_string();
                if !phone_valid(&phone) {
                    d.error = "手机号格式不对：请输入 11 位手机号（如 13800000000）".into();
                    d.sms_resend_at = None;
                } else {
                    d.error.clear();
                    d.xunlei_sms_sent = false;
                    d.sms_hint.clear();
                    d.xunlei_status = format!("正在向{}发送短信验证码…", d.xunlei_qr_provider.title());
                    app.send_xunlei_cmd(
                        &d.drive,
                        XunleiCmd::StartSms {
                            provider: d.xunlei_qr_provider,
                            phone,
                        },
                    );
                }
            }
            LoginOutcome::XunleiSmsVerify => {
                let code = d.sms_code.trim().to_string();
                if !code_valid(&code) {
                    d.error = "验证码应为 4~8 位数字".into();
                } else {
                    d.error.clear();
                    d.xunlei_status = format!("正在提交{}短信验证码…", d.xunlei_qr_provider.title());
                    app.send_xunlei_cmd(
                        &d.drive,
                        XunleiCmd::SubmitSms {
                            provider: d.xunlei_qr_provider,
                            code,
                        },
                    );
                }
            }
            LoginOutcome::CancelBrowser => {
                app.cancel_browser_login();
                d.browser_busy = false;
                d.browser_status = "已取消内置登录".into();
            }
            LoginOutcome::SaveQr => {
                if let Some(png) = d.qr.as_ref().and_then(|q| q.image_png.clone()) {
                    let dir = app.paths.root.join("登录");
                    let _ = std::fs::create_dir_all(&dir);
                    let file = dir.join(format!("{}-二维码.png", d.drive));
                    match std::fs::write(&file, &png) {
                        Ok(()) => app.toast(
                            crate::app::ToastKind::Success,
                            format!("二维码已保存：{}", file.display()),
                        ),
                        Err(e) => d.error = format!("保存二维码失败：{e}"),
                    }
                } else {
                    d.error = "当前没有可保存的二维码（可能使用链接扫码）".into();
                }
            }
        }
    }
    // 记住该网盘类型上次使用的登录方式（同一网盘多实例共用）
    if let Some(slot) = app.slot_by_id(&d.drive) {
        let key = slot.cfg.kind.slug().to_string();
        app.login_tabs.insert(key, d.tab);
    }
    if close {
        if d.browser_busy {
            app.cancel_browser_login();
        }
        app.close_xunlei_session();
        return false;
    }
    true
}

enum LoginOutcome {
    StartQr,
    Cookie,
    SmsSend,
    SmsVerify,
    Token,
    SaveQr,
    StartBrowser,
    CancelBrowser,
    /// 迅雷扫码（迅雷 App / 微信 / QQ / 微博）：后台离屏 Chromium 生成二维码，App 内显示。
    XunleiQrStart,
    /// 迅雷账号密码：内置登录页代填并提交。
    XunleiPassword,
    /// 迅雷短信：发送验证码 / 提交验证码。
    XunleiSmsSend,
    XunleiSmsVerify,
}

// ───────────── 登录方式差异化的纯逻辑（可单测） ─────────────

/// 各网盘 Cookie 必需字段 / 下载额外字段。
fn cookie_required(kind: DriveKind) -> (&'static [&'static str], &'static [&'static str]) {
    match kind {
        // 第二组是「下载直链额外必需字段」：百度无额外必需字段，夸克实测要求 __puus
        DriveKind::Baidu => (&["BDUSS", "STOKEN"], &[]),
        DriveKind::Quark => (&["__kps", "__uid"], &["__puus"]),
        DriveKind::Unicom => (&["WoCloud-Web-Token"], &[]),
        // 移动云盘：authorization（Basic base64("pc:手机号:auth_token")）是唯一必需凭证
        DriveKind::Yidong => (&["authorization"], &[]),
        // 小飞机网盘：appToken（localStorage 的 common.appToken）是唯一必需凭证
        DriveKind::Feijipan => (&["appToken"], &[]),
        // PikPak：业务接口用 OAuth Bearer；手动导入时至少要有 access_token
        // （Cookie 页按 key=value 解析；凭据 JSON 请用「令牌」页粘贴）
        DriveKind::PikPak => (&["access_token"], &[]),
        // 谷歌云盘：SAPISID（算 SAPISIDHASH）+ SID（会话）；__Secure-1P/3P 系亦可
        DriveKind::Gdrive => (&["SAPISID", "SID"], &[]),
        // 123云盘：authorToken（localStorage JWT）是唯一必需凭证；LoginUuid 建议同时提供
        DriveKind::Pan123 => (&["authorToken"], &[]),
        // 腾讯微云：wyctoken 是 g_tk 与登录票据；身份凭证按登录方式（微信/QQ）不同，由适配器校验
        DriveKind::Weiyun => (&["wyctoken"], &[]),
        // 城通：ctfile_session（HttpOnly，刷新令牌）是唯一必需凭证；ct_uid 等由浏览器一并带回
        DriveKind::Ctfile => (&["ctfile_session"], &[]),
        // Mega 没有鉴权 Cookie：会话凭证是 localStorage 里的 sid + 主密钥 k
        DriveKind::Mega => (&["sid", "k"], &[]),
        // 阿里云盘：Cookie 不能调 API；登录态是 localStorage.token（access_token）。
        // 「Cookie」页实际用于粘贴 localStorage.token / access_token，故不强制键名（解析交给适配器）。
        DriveKind::Alipan => (&[], &[]),
        // 天翼云盘：COOKIE_LOGIN_USER（HttpOnly，cloud.189.cn 域）是唯一必需凭证
        DriveKind::Tianyi => (&["COOKIE_LOGIN_USER"], &[]),
        // OneDrive：登录态是 OAuth 令牌（Graph access_token + refresh_token），不是浏览器 Cookie
        DriveKind::OneDrive => (&["access_token"], &[]),
        // UC 网盘：__puus 是会话语凭证（列表/下载/分享都要）；__kps/__uid 建议随浏览器登录一起带
        DriveKind::Uc => (&["__puus"], &[]),
        _ => (&[], &[]),
    }
}

fn cookie_howto(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::Baidu => {
            "获取：浏览器登录 pan.baidu.com → F12 → Network → 任一请求 → 复制 Request Headers 里 Cookie 整行。"
        }
        DriveKind::Quark => {
            "获取：浏览器登录 pan.quark.cn → F12 → Network → 任一请求 → 复制 Cookie 整行（含 __pus/__puus 下载更稳）。"
        }
        DriveKind::Unicom => {
            "获取：浏览器登录 pan.wo.cn（手机短信）→ F12 → Application → Cookies → 复制 WoCloud-Web-Token（值为带引号的 UUID）；也可在「令牌」页粘贴 UUID 或 wocloudinfo。"
        }
        DriveKind::Yidong => {
            "获取：浏览器登录 yun.139.com → F12 → Application → Cookies → 复制 authorization（值为 Basic 开头）与 ud_id（以及 skey 更稳）；也可在「令牌」页粘贴整段 Cookie 或 authorization。"
        }
        DriveKind::Feijipan => {
            "获取：浏览器登录 www.feijipan.com → F12 → Application → Local Storage → disk-pc-vuex → 取 common.appToken；也可在「令牌」页粘贴 appToken=... 或 appToken 原值。"
        }
        DriveKind::PikPak => {
            "获取：内置浏览器登录 mypikpak.com 后自动导入；手工方式：F12 → Application → Local Storage → https://mypikpak.com → 复制 credentials_YUMx5nI8ZU8Ap8pm 的整段 JSON（含 access_token/refresh_token/sub），在「令牌」页粘贴；或按 access_token=…; refresh_token=…; deviceid=… 格式粘贴。"
        }
        DriveKind::Gdrive => {
            "获取：内置浏览器登录 drive.google.com 后会自动采集；手工导入时在已登录的浏览器 F12 → Application → Cookies → google.com 域复制 SID、HSID、SSID、APISID、SAPISID（以及 __Secure-1PSID / __Secure-3PSID 等）；也可在「令牌」页粘贴 OAuth access token（ya29. 开头）。"
        }
        DriveKind::Pan123 => {
            "获取：浏览器登录 yun.123pan.cn → F12 → Application → Local Storage → 复制 authorToken（JWT）与 LoginUuid；也可在「Cookie」页粘贴 authorToken=...; LoginUuid=...，或在「令牌」页直接粘贴 authorToken（可带 Bearer）与 LoginUuid/回传 JSON。"
        }
        DriveKind::Weiyun => {
            "获取：浏览器登录 www.weiyun.com → F12 → Application → Cookies → 复制 .weiyun.com 域下全部 Cookie（至少 wyctoken，以及 weiyun_wx_openid / uid_key 或 openid / access_token 或 skey / p_skey）；也可在「令牌」页粘贴整段 Cookie。"
        }
        DriveKind::Ctfile => {
            "获取：浏览器登录 www.ctfile.com/login（登录后进入 drive.ctfile.com）→ F12 → Application → Cookies → 复制 ctfile_session（HttpOnly，64 位 hex）与 ct_uid 等整段 Cookie；也可在「令牌」页粘贴 ctfile_session 或整段 Cookie。"
        }
        DriveKind::Mega => {
            "获取：用「内置浏览器」登录 mega.nz 会自动导入；手工导入请粘贴会话 JSON（sid + k，见「令牌」页说明）。Mega 的登录态在 localStorage，不在 Cookie 里。"
        }
        DriveKind::Alipan => {
            "获取：浏览器登录 www.alipan.com → F12 → Application → Local Storage → www.alipan.com → 复制 token 的值（整段 JSON，含 access_token / refresh_token）；也可在「令牌」页粘贴同样的 JSON 或 Bearer 头。注意 Cookie 不够，必须 access_token。"
        }
        DriveKind::Tianyi => {
            "获取：浏览器登录 cloud.189.cn → F12 → Application → Cookies → cloud.189.cn 域 → 复制 COOKIE_LOGIN_USER 与 JSESSIONID；也可在「令牌」页粘贴整段 Cookie 或回传 JSON。"
        }
        DriveKind::OneDrive => {
            "获取：直接用「内置浏览器」完成微软账号登录（支持 Authenticator 2FA），程序会自动解出令牌导入；也可在「令牌」页粘贴登录回传 JSON、access_token=…; refresh_token=… 或裸令牌。"
        }
        DriveKind::Uc => {
            "获取：浏览器登录 drive.uc.cn → F12 → Application → Cookies → 复制整行 Cookie（__puus 必需，__kps/__kp/__uid 建议一起带）；也可直接用「内置浏览器」自动导入。"
        }
        _ => "该网盘暂不支持 Cookie 登录。",
    }
}

fn login_url(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::Baidu => "https://pan.baidu.com/",
        DriveKind::Quark => "https://pan.quark.cn/",
        DriveKind::Guangya => "https://www.guangya.com/",
        DriveKind::Xunlei => "https://pan.xunlei.com/",
        DriveKind::Unicom => "https://pan.wo.cn/login",
        DriveKind::Yidong => "https://yun.139.com/w/#/",
        DriveKind::Feijipan => "https://www.feijipan.com/",
        DriveKind::PikPak => "https://mypikpak.com/zh-CN",
        DriveKind::Gdrive => "https://drive.google.com/",
        DriveKind::Pan123 => "https://user.123pan.cn/centerlogin?redirect_url=https%3A%2F%2Fyun.123pan.cn%2F%3Fnotoken%3D1&source_page=website",
        DriveKind::Weiyun => "https://www.weiyun.com/",
        DriveKind::Ctfile => "https://www.ctfile.com/login",
        DriveKind::Mega => "https://mega.nz/login",
        DriveKind::Alipan => "https://www.alipan.com/sign/in",
        DriveKind::Tianyi => "https://cloud.189.cn/web/login.html",
        DriveKind::OneDrive => "https://onedrive.live.com/login",
        DriveKind::Uc => "https://drive.uc.cn/",
        _ => "https://pan.baidu.com/",
    }
}

fn cookie_placeholder(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::Baidu => "BDUSS=...; STOKEN=...; （可整行粘贴 Cookie: ...）",
        DriveKind::Quark => "__pus=...; __kps=...; __uid=...; __puus=...",
        DriveKind::Unicom => "WoCloud-Web-Token=...; （可整行粘贴 Cookie: ...；或改用「令牌」页粘贴 UUID/wocloudinfo）",
        DriveKind::Yidong => "authorization=Basic ...; ud_id=...; skey=...; （可整行粘贴 Cookie: ...）",
        DriveKind::Feijipan => "appToken=...; （或直接粘贴 appToken 原值；令牌页也可粘贴）",
        DriveKind::PikPak => "access_token=eyJ...; refresh_token=os....; deviceid=wdi10....; （凭据 JSON 请用「令牌」页粘贴）",
        DriveKind::Gdrive => "SID=...; HSID=...; SSID=...; APISID=...; SAPISID=...; （可整行粘贴 Cookie: ...；或改用「令牌」页粘贴 ya29. 开头的 access token）",
        DriveKind::Pan123 => "authorToken=eyJ...; LoginUuid=...; （或直接粘贴 authorToken / 浏览器回传 JSON；可整行粘贴 Cookie: ...）",
        DriveKind::Weiyun => "wyctoken=...; wy_uf=2; weiyun_wx_openid=...; uid_key=...; （可整行粘贴 Cookie: ...）",
        DriveKind::Ctfile => "ctfile_session=...; ct_uid=...; ctfile_session_pref=...; （可整行粘贴 Cookie: ...）",
        DriveKind::Mega => "sid=...; k=[...]; handle=...; （推荐直接粘贴浏览器回传的会话 JSON：{\"sid\":\"...\",\"k\":[...]}）",
        DriveKind::Alipan => "{\"access_token\":\"...\",\"refresh_token\":\"...\",\"token_type\":\"Bearer\"}（localStorage.token 整段 JSON；或 Bearer 头）",
        DriveKind::Tianyi => "COOKIE_LOGIN_USER=...; JSESSIONID=...; （可整行粘贴 Cookie: ...）",
        DriveKind::OneDrive => "access_token=EwB...; refresh_token=M.C...; （或直接改用「令牌」页粘贴登录回传 JSON）",
        DriveKind::Uc => "__puus=...; __kps=...; __uid=...; __kp=...; ctoken=...; （可整行粘贴 Cookie: ...）",
        _ => "Cookie",
    }
}

#[derive(Debug, Default, Clone)]
struct CookieCheck {
    count: usize,
    present: Vec<String>,
    missing: Vec<&'static str>,
}

/// 解析 Cookie 字符串（容忍 `Cookie:` 前缀、换行、多余空格）。
fn parse_cookie_pairs(text: &str) -> Vec<(String, String)> {
    let t = text.trim();
    let t = t
        .strip_prefix("Cookie:")
        .or_else(|| t.strip_prefix("cookie:"))
        .unwrap_or(t);
    t.split(';')
        .filter_map(|part| {
            let mut kv = part.splitn(2, '=');
            let k = kv.next()?.trim();
            let v = kv.next()?.trim();
            if k.is_empty() || v.is_empty() {
                None
            } else {
                Some((k.to_string(), v.to_string()))
            }
        })
        .collect()
}

fn cookie_check(kind: DriveKind, text: &str) -> CookieCheck {
    let pairs = parse_cookie_pairs(text);
    let mut present: Vec<String> = pairs.iter().map(|(k, _)| k.clone()).collect();
    let (required, _) = cookie_required(kind);
    let mut missing: Vec<&'static str> = required
        .iter()
        .copied()
        .filter(|r| !present.iter().any(|k| k == r))
        .collect();
    let mut count = pairs.len();
    // 123云盘：登录态在 localStorage（authorToken JWT），用户常直接粘贴 JSON 或裸 JWT，
    // 不是 Cookie 键值对；这里认可这两种形态，避免「导入并校验」被误禁用。
    if kind == DriveKind::Pan123 && !missing.is_empty() && pan123_token_present(text) {
        missing.clear();
        if count == 0 {
            count = 1;
            present.push("authorToken".into());
        }
    }
    CookieCheck {
        count,
        present,
        missing,
    }
}

/// 123云盘：输入是否像 authorToken（JSON 含 token 字段，或裸 JWT）。
fn pan123_token_present(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    if t.starts_with('{') {
        return ["authorToken", "author_token", "accessToken", "sso-token", "token"]
            .iter()
            .any(|k| t.contains(&format!("\"{k}\"")));
    }
    let bare = t.strip_prefix("Bearer ").or_else(|| t.strip_prefix("bearer ")).unwrap_or(t);
    bare.len() >= 20 && !bare.chars().any(|c| c.is_whitespace() || c == ';' || c == '=')
}

fn phone_valid(phone: &str) -> bool {
    let d = phone.trim().trim_start_matches('+');
    d.len() >= 6 && d.chars().all(|c| c.is_ascii_digit())
}

fn code_valid(code: &str) -> bool {
    let c = code.trim();
    (4..=8).contains(&c.len()) && c.chars().all(|x| x.is_ascii_digit())
}

#[cfg(test)]
mod login_tests {
    use super::*;

    #[test]
    fn cookie_parse_tolerates_prefix_and_spaces() {
        let pairs = parse_cookie_pairs("Cookie: BDUSS=abc; STOKEN= def ; ;; x");
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0], ("BDUSS".into(), "abc".into()));
        assert_eq!(pairs[1], ("STOKEN".into(), "def".into()));
    }

    #[test]
    fn cookie_check_per_drive_required_keys() {
        let c = cookie_check(DriveKind::Baidu, "BDUSS=a; STOKEN=b");
        assert!(c.missing.is_empty());
        assert_eq!(c.count, 2);
        let c = cookie_check(DriveKind::Baidu, "BDUSS=a");
        assert_eq!(c.missing, vec!["STOKEN"]);
        let c = cookie_check(DriveKind::Quark, "__pus=1; __uid=3");
        assert_eq!(c.missing, vec!["__kps"]); // __kps 缺失（__pus/uid 有）
        let c = cookie_check(DriveKind::Quark, "__kps=2; __uid=3");
        assert!(c.missing.is_empty());
        // 联通：WoCloud-Web-Token 是必填项
        let c = cookie_check(DriveKind::Unicom, "WoCloud-Web-Token=%2211111111-2222-4333-8444-555555555555%22");
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::Unicom, "clientId=1001000021");
        assert_eq!(c.missing, vec!["WoCloud-Web-Token"]);
        // 移动云盘：authorization 是必填项
        let c = cookie_check(
            DriveKind::Yidong,
            "authorization=Basic cGM6MTM4MDAwMDEyMzQ6ZmFrZS10b2tlbnwxfFJDU3wwfHNpZw==; ud_id=1194164538367249679",
        );
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::Yidong, "ud_id=1194164538367249679; skey=abc");
        assert_eq!(c.missing, vec!["authorization"]);
        // 小飞机网盘：appToken 是必填项
        let c = cookie_check(DriveKind::Feijipan, "appToken=fake-token-123456");
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::Feijipan, "foo=1; bar=2");
        assert_eq!(c.missing, vec!["appToken"]);
        // PikPak：access_token 是必填项（OAuth Bearer）
        let c = cookie_check(DriveKind::PikPak, "access_token=eyJfake; refresh_token=os.fake; deviceid=wdi10.57f5d3d4ec1944119dd4cc625b9dfe87xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::PikPak, "deviceid=wdi10.57f5d3d4ec1944119dd4cc625b9dfe87xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx");
        assert_eq!(c.missing, vec!["access_token"]);
        // 谷歌云盘：SAPISID + SID 为必填
        let c = cookie_check(
            DriveKind::Gdrive,
            "SID=fake-sid; HSID=fake-hsid; SSID=fake-ssid; APISID=fake-apisid; SAPISID=fake-sapisid",
        );
        assert!(c.missing.is_empty());
        assert_eq!(c.count, 5);
        let c = cookie_check(DriveKind::Gdrive, "SID=fake-sid; HSID=fake-hsid");
        assert_eq!(c.missing, vec!["SAPISID"]);
        let c = cookie_check(DriveKind::Gdrive, "SAPISID=fake-sapisid");
        assert_eq!(c.missing, vec!["SID"]);
        // 123云盘：authorToken 是必填项；Cookie 文本 / JSON / 裸 JWT 三种输入都要认
        let c = cookie_check(DriveKind::Pan123, "authorToken=eyJhbGciOiJIUzI1NiJ9.aaaa.bbbb; LoginUuid=0123456789abcdef");
        assert!(c.missing.is_empty());
        assert_eq!(c.count, 2);
        let c = cookie_check(DriveKind::Pan123, "LoginUuid=0123456789abcdef");
        assert_eq!(c.missing, vec!["authorToken"]);
        let c = cookie_check(DriveKind::Pan123, r#"{"authorToken":"eyJhbGciOiJIUzI1NiJ9.aaaa.bbbb","LoginUuid":"u"}"#);
        assert!(c.missing.is_empty());
        assert_eq!(c.count, 1);
        let c = cookie_check(DriveKind::Pan123, "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpYXQiOjF9.c2ln");
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::Pan123, "Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJpYXQiOjF9.c2ln");
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::Pan123, "not a token");
        assert_eq!(c.missing, vec!["authorToken"]);
        let c = cookie_check(DriveKind::Pan123, r#"{"foo":"bar"}"#);
        assert_eq!(c.missing, vec!["authorToken"]);
        // 腾讯微云：wyctoken 是必填项
        let c = cookie_check(
            DriveKind::Weiyun,
            "wyctoken=1234567890; uin=10001; wy_uf=2; weiyun_wx_openid=o_fake",
        );
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::Weiyun, "wy_uf=2; weiyun_wx_openid=o_fake");
        assert_eq!(c.missing, vec!["wyctoken"]);
        // 城通网盘：ctfile_session 是必填项（HttpOnly 刷新令牌）
        let c = cookie_check(
            DriveKind::Ctfile,
            "ctfile_session=fake_session_64hex; ct_uid=fakeuid; ctfile_session_pref=3885504",
        );
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::Ctfile, "ct_uid=fakeuid; ctfile_session_pref=1");
        assert_eq!(c.missing, vec!["ctfile_session"]);
        // Mega：sid 与主密钥 k 都必填（只有 sid 无法解密文件树）
        let c = cookie_check(DriveKind::Mega, "sid=fake-sid-0123456789; k=[1,2,3,4]");
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::Mega, "sid=fake-sid-0123456789");
        assert_eq!(c.missing, vec!["k"]);
        let c = cookie_check(DriveKind::Mega, "k=[1,2,3,4]");
        assert_eq!(c.missing, vec!["sid"]);
        // 阿里云盘：不强制 Cookie 键（登录态是 localStorage.token，由适配器解析校验）
        let c = cookie_check(DriveKind::Alipan, "{\"access_token\":\"fake\",\"refresh_token\":\"fake\"}");
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::Alipan, "SESSIONID=abc");
        assert!(c.missing.is_empty());
        // 天翼云盘：COOKIE_LOGIN_USER 是必填项（JSESSIONID 可选）
        let c = cookie_check(
            DriveKind::Tianyi,
            "COOKIE_LOGIN_USER=fake-cookie-login-user; JSESSIONID=fake-jsessionid",
        );
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::Tianyi, "JSESSIONID=fake-jsessionid");
        assert_eq!(c.missing, vec!["COOKIE_LOGIN_USER"]);
        // OneDrive：access_token（Graph OAuth 令牌）是必填项
        let c = cookie_check(
            DriveKind::OneDrive,
            "access_token=EwBfake-graph-token; refresh_token=M.Cfake-refresh-token",
        );
        assert!(c.missing.is_empty());
        let c = cookie_check(DriveKind::OneDrive, "refresh_token=M.Cfake-refresh-token");
        assert_eq!(c.missing, vec!["access_token"]);
        // UC网盘：__puus 是必需会话凭证；__kps/__uid 不强制（服务端判定）
        let c = cookie_check(
            DriveKind::Uc,
            "__puus=fake-session; __kps=kk; __uid=uu; __kp=kk; ctoken=ct",
        );
        assert!(c.missing.is_empty());
        assert_eq!(c.count, 5);
        let c = cookie_check(DriveKind::Uc, "__kps=kk; __uid=uu");
        assert_eq!(c.missing, vec!["__puus"]);
    }

    #[test]
    fn phone_and_code_validation() {
        assert!(phone_valid("+8613800000000"));
        assert!(phone_valid("13800000000"));
        assert!(!phone_valid("+86abc"));
        assert!(!phone_valid("123"));
        assert!(code_valid("123456"));
        assert!(code_valid("1234"));
        assert!(!code_valid("12a4"));
        assert!(!code_valid("12"));
    }
}

// ═══════════════════════════ 输入框 ═══════════════════════════

fn input(app: &mut App, ctx: &egui::Context, d: &mut InputDialog) -> bool {
    let t = app.theme;
    let mut keep = true;
    let mut submit = false;
    let mut close = false;
    egui::Modal::new(crate::app::modal_id("input_modal")).show(ctx, |ui| {
        ui.set_width(400.0);
        title_row(ui, &t, &d.title, &mut close);
        ui.add_space(6.0);
        ui.label(RichText::new(&d.label).size(12.5).color(t.text_weak));
        let resp = ui.add(
            egui::TextEdit::singleline(&mut d.value)
                .desired_width(f32::INFINITY)
                .hint_text("请输入名称"),
        );
        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            submit = true;
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if widgets::primary_button(ui, &t, "确定").clicked() {
                submit = true;
            }
            if ui.button("取消").clicked() {
                close = true;
            }
        });
    });
    if close {
        return false;
    }
    if submit {
        let value = d.value.trim().to_string();
        if value.is_empty() {
            app.toast(ToastKind::Warn, "名称不能为空");
            return true;
        }
        match &d.on_ok {
            InputAction::NewFolder { drive, dir } => {
                let path = wp_core::util::join_path(dir, &value);
                let Some(slot) = app.slot_by_id(drive) else {
                    return false;
                };
                let Some(drv) = slot.drive.clone() else {
                    return false;
                };
                app.spawn(async move {
                    crate::app::Event::OpDone {
                        message: format!("新建文件夹 {path}"),
                        refresh: true,
                        result: drv.ensure_dir(&path).await.map(|e| e.path),
                    }
                });
            }
            InputAction::Rename { drive, path } => {
                let Some(slot) = app.slot_by_id(drive) else {
                    return false;
                };
                let Some(drv) = slot.drive.clone() else {
                    return false;
                };
                let p = path.clone();
                app.spawn(async move {
                    crate::app::Event::OpDone {
                        message: "重命名".into(),
                        refresh: true,
                        result: drv.rename(&p, &value).await.map(|e| e.name),
                    }
                });
            }
        }
        keep = false;
    }
    keep
}

// ═══════════════════════════ 确认 ═══════════════════════════

fn confirm(app: &mut App, ctx: &egui::Context, d: crate::app::ConfirmDialog) -> Option<Dialog> {
    let t = app.theme;
    let mut yes = false;
    let mut close = false;
    egui::Modal::new(crate::app::modal_id("confirm_modal")).show(ctx, |ui| {
        ui.set_width(440.0);
        title_row(ui, &t, &d.title, &mut close);
        ui.add_space(8.0);
        ui.label(RichText::new(&d.message).size(13.0).color(t.text));
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if d.danger {
                if widgets::danger_button(ui, &t, "确认删除").clicked() {
                    yes = true;
                }
            } else if widgets::primary_button(ui, &t, "确定").clicked() {
                yes = true;
            }
            if ui.button("取消").clicked() {
                close = true;
            }
        });
    });
    if close {
        return None;
    }
    // 未点「确定/取消」时必须把对话框写回，否则模态框只渲染一帧就消失
    // （之前 Confirm 永远返回 None，空目录引导等确认窗会闪一下就没了）。
    if !yes {
        return Some(Dialog::Confirm(d));
    }
    {
        match d.action {
            ConfirmAction::Delete { drive, paths } => {
                let Some(slot) = app.slot_by_id(&drive) else {
                    return None;
                };
                let Some(drv) = slot.drive.clone() else {
                    return None;
                };
                let n = paths.len();
                app.spawn(async move {
                    crate::app::Event::OpDone {
                        message: format!("删除 {n} 项"),
                        refresh: true,
                        result: drv.delete(&paths).await.map(|r| r.summary()),
                    }
                });
            }
            ConfirmAction::CancelTasks { ids } => {
                for id in ids {
                    app.transfer.cancel(&id);
                }
                app.transfer.save();
            }
            ConfirmAction::RunPendingDirAction => {
                app.apply_pending_dir_action();
            }
        }
    }
    None
}

// ═══════════════════════════ 目录选择器（移动/复制） ═══════════════════════════

fn dir_picker(app: &mut App, ctx: &egui::Context, d: &mut DirPicker) -> bool {
    let t = app.theme;
    let mut close = false;
    let mut navigate: Option<String> = None;
    let mut commit = false;

    // 首次打开：加载目录
    if d.entries.is_empty() && !d.loading && d.error.is_empty() {
        d.loading = true;
        app.load_picker_dir(&d.drive, &d.path);
    }

    let (title, ok_text) = match &d.action {
        DirPickerAction::Move { .. } => ("移动到…", "移动到此目录"),
        DirPickerAction::Copy { .. } => ("复制到…", "复制到此目录"),
        DirPickerAction::PickCrossCopy { .. } => ("选择目标目录…", "选择此目录"),
    };
    egui::Modal::new(crate::app::modal_id("dir_picker_modal")).show(ctx, |ui| {
        ui.set_width(540.0);
        title_row(ui, &t, title, &mut close);
        // 路径
        ui.horizontal(|ui| {
            if ui.button("⬆ 上级").clicked() {
                navigate = Some(wp_core::util::parent_path(&d.path));
            }
            let crumbs = wp_core::util::breadcrumb(&d.path);
            egui::ScrollArea::horizontal()
                .id_salt("picker_crumbs")
                .max_height(24.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for (i, (name, path)) in crumbs.iter().enumerate() {
                            if i > 0 {
                                ui.label(RichText::new("/").size(11.0).color(t.text_weak));
                            }
                            let is_last = i + 1 == crumbs.len();
                            let text = if is_last {
                                RichText::new(name).size(12.0).strong().color(t.text)
                            } else {
                                RichText::new(name).size(12.0).color(t.accent)
                            };
                            if ui
                                .add(egui::Button::new(text).fill(egui::Color32::TRANSPARENT))
                                .clicked()
                                && !is_last
                            {
                                navigate = Some(path.clone());
                            }
                        }
                    });
                });
        });
        ui.add_space(4.0);
        let mut list_action: Option<String> = None;
        egui::ScrollArea::vertical()
            .id_salt("picker_list")
            .max_height(260.0)
            .show(ui, |ui| {
                if d.loading {
                    widgets::loading(ui, &t, "加载中…");
                } else if !d.error.is_empty() {
                    widgets::error_banner(ui, &t, &d.error);
                } else if d.entries.is_empty() {
                    widgets::hint(ui, &t, "（没有子目录）");
                }
                for e in &d.entries {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(format!("📁 {}", e.name))
                                    .size(13.0)
                                    .color(t.text),
                            )
                            .fill(egui::Color32::TRANSPARENT),
                        )
                        .clicked()
                    {
                        list_action = Some(e.path.clone());
                    }
                }
            });
        if let Some(p) = list_action {
            navigate = Some(p);
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if widgets::primary_button(ui, &t, ok_text).clicked() {
                commit = true;
            }
            if ui.button("取消").clicked() {
                close = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                widgets::hint(ui, &t, &format!("目标目录：{}", d.path));
            });
        });
    });

    if let Some(p) = navigate {
        d.path = p;
        d.entries.clear();
        d.error.clear();
        d.loading = true;
        app.load_picker_dir(&d.drive, &d.path);
    }
    if close {
        // 跨盘「浏览目标目录」取消：退回跨盘弹窗，不丢失已选条目
        if let DirPickerAction::PickCrossCopy { src_drive, paths } = &d.action {
            app.dialog = Some(Dialog::CrossCopy(CrossCopyDialog {
                src_drive: src_drive.clone(),
                paths: paths.clone(),
                dst_drive: d.drive.clone(),
                dst_dir: d.path.clone(),
            }));
        }
        return false;
    }
    if commit {
        let dest = d.path.clone();
        match &d.action {
            DirPickerAction::Move { paths } => {
                app.do_move_copy(&d.drive, paths, &dest, true);
            }
            DirPickerAction::Copy { paths } => {
                app.do_move_copy(&d.drive, paths, &dest, false);
            }
            DirPickerAction::PickCrossCopy { src_drive, paths } => {
                app.pending_cross = None;
                app.dialog = Some(Dialog::CrossCopy(CrossCopyDialog {
                    src_drive: src_drive.clone(),
                    paths: paths.clone(),
                    dst_drive: d.drive.clone(),
                    dst_dir: dest,
                }));
            }
        }
        return false;
    }
    true
}

// ═══════════════════════════ 分享 ═══════════════════════════

fn share(app: &mut App, ctx: &egui::Context, d: &mut ShareDialog) -> bool {
    let t = app.theme;
    let mut close = false;
    let mut create = false;
    egui::Modal::new(crate::app::modal_id("share_modal")).show(ctx, |ui| {
        ui.set_width(460.0);
        title_row(ui, &t, "分享", &mut close);
        ui.label(
            RichText::new(format!("已选 {} 项", d.paths.len()))
                .size(12.5)
                .color(t.text),
        );
        for p in d.paths.iter().take(5) {
            ui.label(
                RichText::new(format!("· {p}"))
                    .size(11.5)
                    .color(t.text_weak),
            );
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("有效期").size(12.5).color(t.text));
            ui.add(
                egui::DragValue::new(&mut d.expire_days)
                    .range(0..=365)
                    .suffix(" 天"),
            );
            widgets::hint(ui, &t, "0 = 永久/默认");
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("提取码").size(12.5).color(t.text));
            ui.add(
                egui::TextEdit::singleline(&mut d.password)
                    .desired_width(120.0)
                    .hint_text("留空自动生成"),
            );
        });
        ui.add_space(8.0);
        if d.result.is_none() {
            if widgets::primary_button(ui, &t, "创建分享").clicked() {
                create = true;
            }
        }
        if let Some(info) = &d.result {
            ui.separator();
            widgets::success_banner(ui, &t, "分享创建成功");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("链接").size(12.0).color(t.text_weak));
                ui.label(RichText::new(&info.url).size(12.5).color(t.accent));
                if ui.small_button("复制").clicked() {
                    if let Some(c) = &app_ref_ctx(ui) {
                        c.copy_text(info.url.clone());
                        let _ = c;
                    }
                }
            });
            ui.horizontal(|ui| {
                ui.label(RichText::new("提取码").size(12.0).color(t.text_weak));
                ui.label(
                    RichText::new(&info.password)
                        .size(13.0)
                        .strong()
                        .color(t.text),
                );
            });
            if !info.share_id.is_empty() {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("分享 ID").size(12.0).color(t.text_weak));
                    ui.label(
                        RichText::new(&info.share_id)
                            .size(12.0)
                            .monospace()
                            .color(t.text),
                    );
                });
            }
            ui.add_space(4.0);
            if ui.button("复制链接+提取码").clicked() {
                let text = format!("链接：{}\n提取码：{}", info.url, info.password);
                if let Some(c) = app_ref_ctx(ui) {
                    c.copy_text(text);
                }
            }
        }
        if !d.error.is_empty() {
            ui.add_space(6.0);
            widgets::error_banner(ui, &t, &d.error);
        }
        if d.busy {
            widgets::loading(ui, &t, "正在创建分享…");
        }
        ui.add_space(8.0);
        if ui.button("关闭").clicked() {
            close = true;
        }
    });
    if close {
        return false;
    }
    if create {
        d.busy = true;
        d.error.clear();
        let Some(slot) = app.slot_by_id(&d.drive) else {
            return false;
        };
        let Some(drv) = slot.drive.clone() else {
            return false;
        };
        let paths = d.paths.clone();
        let opts = wp_drive::ShareOptions {
            expire_days: d.expire_days,
            password: if d.password.trim().is_empty() {
                None
            } else {
                Some(d.password.trim().to_string())
            },
            title: String::new(),
        };
        app.spawn(
            async move { crate::app::Event::ShareCreated(drv.create_share(&paths, &opts).await) },
        );
    }
    true
}

fn app_ref_ctx(ui: &Ui) -> Option<egui::Context> {
    Some(ui.ctx().clone())
}

// ═══════════════════════════ 详情 ═══════════════════════════

fn details(app: &mut App, ctx: &egui::Context, d: DetailsDialog) -> Option<Dialog> {
    let t = app.theme;
    let mut close = false;
    egui::Modal::new(crate::app::modal_id("details_modal")).show(ctx, |ui| {
        ui.set_width(520.0);
        title_row(ui, &t, "文件详情", &mut close);
        ui.add_space(4.0);
        // 缩略图预览（图片/视频等有 thumbnail 的条目）
        if crate::thumbs::ThumbCache::is_candidate(&d.entry) {
            let drive_id = app.active_drive_id();
            let key = crate::thumbs::ThumbCache::key(&drive_id, &d.entry);
            if !app.thumbs.has(&key) {
                app.request_thumbnail(&d.entry);
            }
            match app.thumbs.texture(&key).cloned() {
                Some(tex) => {
                    let size = tex.size_vec2();
                    let scale = (240.0 / size.x).min(170.0 / size.y).min(1.0);
                    let target = size * scale;
                    ui.add(egui::Image::new(egui::load::SizedTexture::new(
                        tex.id(),
                        target,
                    )));
                    ui.add_space(6.0);
                }
                None => {
                    if !app.thumbs.has(&key) {
                        ui.label(RichText::new("缩略图加载中…").size(12.0).color(t.text_weak));
                        ui.add_space(2.0);
                    }
                }
            }
        }
        widgets::kv_row(ui, &t, "名称", &d.entry.name);
        widgets::kv_row(ui, &t, "路径", &d.entry.path);
        widgets::kv_row(ui, &t, "类型", if d.entry.is_dir { "目录" } else { "文件" });
        widgets::kv_row(
            ui,
            &t,
            "大小",
            &if d.entry.is_dir {
                "—".to_string()
            } else {
                format!(
                    "{}（{} 字节）",
                    wp_core::util::format_size(d.entry.size),
                    d.entry.size
                )
            },
        );
        widgets::kv_row(ui, &t, "修改时间", &d.entry.modified_text());
        if !d.entry.id.is_empty() {
            widgets::kv_row(ui, &t, "远端 ID", &d.entry.id);
        }
        if let Some(raw) = &d.entry.raw {
            ui.add_space(4.0);
            ui.label(RichText::new("原始响应").size(12.0).color(t.text_weak));
            egui::ScrollArea::vertical()
                .max_height(180.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(
                            &mut serde_json::to_string_pretty(raw).unwrap_or_default(),
                        )
                        .desired_width(f32::INFINITY)
                        .interactive(false),
                    );
                });
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if !d.entry.is_dir && ui.button("📋 复制路径").clicked() {
                if let Some(c) = app_ref_ctx(ui) {
                    c.copy_text(d.entry.path.clone());
                }
            }
            if ui.button("关闭").clicked() {
                close = true;
            }
        });
    });
    // 修复：之前恒返回 None，导致详情弹窗只显示一帧就被关闭
    if close {
        None
    } else {
        Some(Dialog::Details(d))
    }
}

// ═══════════════════════════ 跨盘传输 ═══════════════════════════

fn cross_copy(app: &mut App, ctx: &egui::Context, d: &mut CrossCopyDialog) -> bool {
    let t = app.theme;
    let mut close = false;
    let mut start = false;
    let mut browse = false;
    let targets: Vec<(String, String)> = app
        .drives
        .iter()
        .filter(|s| s.id() != d.src_drive && s.drive.is_some())
        .map(|s| (s.id().to_string(), s.display().to_string()))
        .collect();
    egui::Modal::new(crate::app::modal_id("cross_modal")).show(ctx, |ui| {
        ui.set_width(460.0);
        title_row(ui, &t, "跨网盘传输", &mut close);
        let src_name = app
            .slot_by_id(&d.src_drive)
            .map(|s| s.display().to_string())
            .unwrap_or_else(|| d.src_drive.clone());
        widgets::kv_row(ui, &t, "源网盘", &src_name);
        widgets::kv_row(ui, &t, "条目数", &d.paths.len().to_string());
        for p in d.paths.iter().take(4) {
            ui.label(
                RichText::new(format!("· {p}"))
                    .size(11.5)
                    .color(t.text_weak),
            );
        }
        if d.paths.len() > 4 {
            widgets::hint(ui, &t, &format!("…等 {} 项", d.paths.len()));
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("目标网盘").size(12.5).color(t.text));
            egui::ComboBox::from_id_salt("cross_target")
                .selected_text(
                    targets
                        .iter()
                        .find(|(id, _)| id == &d.dst_drive)
                        .map(|(_, n)| n.clone())
                        .unwrap_or_else(|| "（无可用目标）".into()),
                )
                .width(180.0)
                .show_ui(ui, |ui| {
                    for (id, name) in &targets {
                        if ui.selectable_label(&d.dst_drive == id, name).clicked() {
                            if d.dst_drive != *id {
                                d.dst_drive = id.clone();
                                d.dst_dir = "/".into();
                            }
                        }
                    }
                });
        });
        ui.horizontal(|ui| {
            ui.label(RichText::new("目标目录").size(12.5).color(t.text));
            ui.add(
                egui::TextEdit::singleline(&mut d.dst_dir)
                    .desired_width(200.0)
                    .hint_text("/"),
            );
            if ui.button("📁 浏览选择…").clicked() {
                browse = true;
            }
        });
        widgets::hint(
            ui,
            &t,
            "目标目录可手填，也可点「浏览选择…」用鼠标逐级选择目标网盘的目录；\
             流程：源盘下载到本地缓存 → 上传到目标盘（不经第三方中转服务）。",
        );
        ui.add_space(10.0);
        let can = !targets.is_empty();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    can,
                    egui::Button::new(
                        RichText::new("开始传输").color(egui::Color32::from_rgb(20, 20, 20)),
                    )
                    .fill(t.accent),
                )
                .clicked()
            {
                start = true;
            }
            if ui.button("取消").clicked() {
                close = true;
            }
        });
    });
    if close {
        return false;
    }
    if browse {
        // 记录待回填的源实例/条目，打开目标盘目录选择器
        app.pending_cross = Some((d.src_drive.clone(), d.paths.clone()));
        let start_dir = if d.dst_dir.trim().is_empty() {
            "/".to_string()
        } else {
            d.dst_dir.clone()
        };
        let action = DirPickerAction::PickCrossCopy {
            src_drive: d.src_drive.clone(),
            paths: d.paths.clone(),
        };
        app.open_dir_picker_at(&d.dst_drive, &start_dir, action);
        return false;
    }
    if start {
        app.enqueue_cross_copy(&d.paths, &d.dst_drive, &d.dst_dir);
        return false;
    }
    let _ = TaskState::Queued;
    true
}

/// 在对话框里选择目录（由 DirPicker 打开时调用）。
impl App {
    /// 给 DirPicker 加载目录（页面里直接调用，默认当前盘/当前路径）。
    pub fn open_dir_picker(&mut self, action: DirPickerAction) {
        let drive = self.active_drive_id();
        let path = self
            .browse_ref(&drive)
            .map(|s| s.path.clone())
            .unwrap_or_else(|| "/".into());
        self.open_dir_picker_at(&drive, &path, action);
    }

    /// 在指定网盘/路径打开目录选择器（跨盘「浏览目标目录」用）。
    pub fn open_dir_picker_at(&mut self, drive: &str, path: &str, action: DirPickerAction) {
        self.dialog = Some(Dialog::DirPicker(DirPicker {
            drive: drive.to_string(),
            path: path.to_string(),
            entries: Vec::new(),
            loading: false,
            error: String::new(),
            action,
        }));
    }
}

// ═══════════════════════════ 账号详情 ═══════════════════════════

/// 账号详情：实例/类型/状态 + 账号名、UID、会员/到期、容量（总/已用/剩余/百分比）
/// + 只读原因 + 接口返回的原始字段（各网盘字段不同，原样展示便于核对）。
fn account_details(
    app: &mut App,
    ctx: &egui::Context,
    d: crate::app::AccountDetailsDialog,
) -> Option<Dialog> {
    let t = app.theme;
    let mut close = false;
    let acc = &d.account;
    let name = if acc.user_name.trim().is_empty() {
        acc.display_name.clone()
    } else {
        acc.user_name.clone()
    };
    let uid = if acc.user_id.trim().is_empty() {
        "—".to_string()
    } else {
        acc.user_id.clone()
    };
    let vip = if acc.vip.trim().is_empty() {
        "—".to_string()
    } else {
        acc.vip.clone()
    };
    egui::Modal::new(crate::app::modal_id("account_details_modal")).show(ctx, |ui| {
        ui.set_width(620.0);
        title_row(ui, &t, &format!("账号详情 · {}", d.instance), &mut close);

        widgets::kv_row(ui, &t, "实例标识", &d.instance);
        widgets::kv_row(ui, &t, "网盘类型", d.kind.label());
        widgets::kv_row(ui, &t, "登录状态", &d.status.label());
        widgets::kv_row(ui, &t, "账号名", &name);
        widgets::kv_row(ui, &t, "显示名", &acc.display_name);
        widgets::kv_row(ui, &t, "用户 ID", &uid);
        widgets::kv_row(ui, &t, "会员", &vip);
        if let Some(exp) = crate::pages::accounts::vip_expire_text(acc) {
            widgets::kv_row(ui, &t, "会员到期", &exp);
        }
        if let Some(avatar) = crate::pages::accounts::avatar_url(acc) {
            widgets::kv_row(ui, &t, "头像地址", &avatar);
        }
        match acc.quota.filter(|q| q.total > 0) {
            Some(q) => {
                widgets::kv_row(ui, &t, "容量总量", &wp_core::util::format_size(q.total));
                widgets::kv_row(ui, &t, "已用", &wp_core::util::format_size(q.used));
                widgets::kv_row(
                    ui,
                    &t,
                    "剩余",
                    &wp_core::util::format_size(q.total.saturating_sub(q.used)),
                );
                widgets::kv_row(
                    ui,
                    &t,
                    "已用占比",
                    &format!("{:.1}%", q.used_ratio() * 100.0),
                );
            }
            None => widgets::kv_row(ui, &t, "容量", "未获取（未登录/只读会话/接口不可用）"),
        }
        if let crate::app::AccountStatus::ReadOnly(reason) = &d.status {
            widgets::kv_row(ui, &t, "只读原因", reason);
        }
        ui.add_space(6.0);
        ui.label(
            RichText::new("接口返回的原始字段")
                .size(12.5)
                .strong()
                .color(t.text),
        );
        let raw = serde_json::to_string_pretty(&serde_json::Value::Object(acc.extra.clone()))
            .unwrap_or_default();
        egui::ScrollArea::vertical()
            .id_salt("account_extra")
            .max_height(220.0)
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&raw)
                            .size(10.5)
                            .monospace()
                            .color(t.text_weak),
                    )
                    .wrap(),
                );
            });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("关闭").clicked() {
                close = true;
            }
            widgets::hint(
                ui,
                &t,
                "字段是各网盘接口原样返回；只读/空间超限会在状态与容量处标出。",
            );
        });
    });
    if close {
        None
    } else {
        Some(Dialog::AccountDetails(d))
    }
}

// ───────────── 内置登录浏览器文案 ─────────────

fn browser_tab_label(kind: DriveKind) -> &'static str {
    let _ = kind;
    "🌐 内置浏览器"
}

fn browser_tab_hint(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::Guangya => {
            "光鸭没有 Cookie 登录通道：内置窗口会打开**设备授权页**，\n\
             在窗口里完成登录/确认（或在 App 内确认设备码）后自动导入令牌，\n\
             无需手工复制，也不需要额外安装浏览器。"
        }
        DriveKind::Xunlei => {
            "迅雷没有 Cookie 登录通道：内置窗口会打开 pan.xunlei.com 登录页，\n\
             并自动定位到所选入口（手机验证码 / 账号密码 / 微信 / QQ / 迅雷App扫码）。\n\
             在窗口里完成操作后自动导入 localStorage 登录态，无需手工复制。\n\
             也可在「令牌」页粘贴整段 localStorage JSON 或 refresh_token。"
        }
        DriveKind::Unicom => {
            "联通云盘网页端需要手机短信登录：内置窗口会打开 pan.wo.cn 登录页，\n\
             在窗口里用手机号 + 短信验证码完成登录后，自动读取 localStorage 登录态\n\
             （wocloudinfo / deviceId）与 Cookie 并导入，无需手工复制。\n\
             也可在「Cookie」页粘贴 WoCloud-Web-Token，或在「令牌」页粘贴 UUID / wocloudinfo。"
        }
        DriveKind::Yidong => {
            "移动云盘网页端需要手机短信登录：内置窗口会打开 yun.139.com，\n\
             在窗口里用手机号 + 短信验证码完成登录后，自动读取登录 Cookie\n\
             （authorization / auth_token / skey / ud_id）并导入，无需手工复制。\n\
             也可在「Cookie」页粘贴整段 Cookie，或在「令牌」页粘贴 authorization / 回传 JSON。"
        }
        DriveKind::Feijipan => {
            "小飞机网盘需要登录：内置窗口会打开 www.feijipan.com 并弹出登录框，\n\
             在窗口里用手机号 + 密码，或「小飞机网盘 App」扫码完成登录后，\n\
             自动读取 localStorage（disk-pc-vuex.common.appToken）并导入，无需手工复制。\n\
             也可在「Cookie」页粘贴 appToken=...，或在「令牌」页粘贴 appToken / 回传 JSON。"
        }
        DriveKind::Gdrive => {
            "谷歌云盘需要 Google 账号登录：内置窗口会打开 drive.google.com，\n\
             在窗口里完成 Google 账号登录（密码 / 通行密钥 / 手机验证等由真实网页处理）后，\n\
             自动读取 google.com 域下的登录 Cookie（SID / HSID / SSID / APISID / SAPISID 等）并导入，\n\
             无需手工复制；若页面已导出 access token 也会一并采集。\n\
             也可在「Cookie」页粘贴整段 Cookie，或在「令牌」页粘贴 ya29. 开头的 access token。"
        }
        DriveKind::Pan123 => {
            "123云盘网页端支持扫码/短信/密码登录：内置窗口会打开 123 云盘登录页\n\
             （user.123pan.cn/centerlogin，登录后跳回 yun.123pan.cn），自动读取 localStorage\n\
             里的 authorToken / LoginUuid 并导入，无需手工复制。\n\
             也可在「Cookie」页粘贴 authorToken=...; LoginUuid=...，或在「令牌」页粘贴 authorToken（可带 Bearer）/ 回传 JSON。"
        }
        DriveKind::Ctfile => {
            "城通网盘网页端支持邮箱/手机号/扫码登录：内置窗口会打开 www.ctfile.com/login，\n\
             在窗口里完成登录（登录后跳转 drive.ctfile.com），自动读取登录 Cookie\n\
             （ctfile_session / ct_uid / ctfile_session_pref 等）并导入，无需手工复制。\n\
             也可在「Cookie」页粘贴整段 Cookie，或在「令牌」页粘贴 ctfile_session / 回传 JSON。"
        }
        DriveKind::Mega => {
            "Mega 为客户端端到端加密：内置窗口会打开 mega.nz/login，\n\
             在窗口里输入邮箱 + 密码（或通行密钥/两步验证）完成登录后，自动读取 localStorage\n\
             的会话 sid 与账户主密钥 k 并导入，无需手工复制。\n\
             也可在「令牌」页粘贴会话 JSON（sid + k），或 `邮箱:密码` 走内置口令登录（不支持两步验证账号）。"
        }
        DriveKind::Alipan => {
            "阿里云盘网页端支持扫码 / 手机号登录：内置窗口会打开 www.alipan.com 登录页，\
             在窗口里扫码或用手机号登录后，自动读取 localStorage.token（access_token / refresh_token）\
             并导入，无需手工复制。\n\
             也可在「令牌」页粘贴 localStorage.token 的 JSON、或 Bearer 头（Cookie 不足，需 access_token）。"
        }
        DriveKind::Tianyi => {
            "天翼云盘网页端需要手机短信/扫码登录：内置窗口会打开 cloud.189.cn 登录页，\n\
             在窗口里完成登录后，自动读取 HttpOnly 登录 Cookie\n\
             （COOKIE_LOGIN_USER / JSESSIONID）并导入，无需手工复制。\n\
             也可在「Cookie」页粘贴整段 Cookie，或在「令牌」页粘贴 COOKIE_LOGIN_USER / 回传 JSON。"
        }
        DriveKind::OneDrive => {
            "OneDrive 使用微软账号登录：内置窗口会打开 onedrive.live.com/login，\n\
             在窗口里完成登录（密码 / 验证码 / Authenticator 2FA；可能需要在新标签页确认 2FA）。\n\
             登录成功进入 OneDrive 主页后，程序自动从页面 MSAL 缓存解出 Graph 令牌与回收站令牌并导入。\n\
             也可在「令牌」页粘贴 login-cookie JSON、access_token / refresh_token。"
        }
        DriveKind::Uc => {
            "UC网盘网页端使用手机号 / 密码 / 微信扫码登录：内置窗口会打开 drive.uc.cn，\n\
             在窗口里完成登录（含可能出现的滑块/验证码）后，自动读取登录 Cookie\n\
             （__puus / __kps / __uid / __kp 等）并导入，无需手工复制。\n\
             也可在「Cookie」页粘贴整段 Cookie（__puus 必需）。"
        }
        _ => {
            "百度/夸克「短信登录」在网页风控组件里，纯接口走不通。\n\
             程序自带一个**只用于登录的 Chromium 内核**（不打开你系统里的浏览器），\n\
             窗口只显示登录页（无地址栏/标签栏）：点「短信登录」填手机号+验证码\n\
             （也可扫码/密码），登录成功后自动读取会话导入，无需手工复制 Cookie。"
        }
    }
}

fn browser_busy_text() -> &'static str {
    "内置登录窗口已打开，等待你在里面完成登录…"
}

fn browser_button_label() -> &'static str {
    "🌐 打开内置登录窗口"
}

fn browser_footer_hint(kind: DriveKind) -> &'static str {
    match kind {
        DriveKind::Xunlei => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「令牌」页粘贴登录态。"
        }
        DriveKind::Unicom => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「Cookie」或「令牌」页手动导入登录态。"
        }
        DriveKind::Yidong => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「Cookie」或「令牌」页手动导入登录态。"
        }
        DriveKind::Feijipan => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「Cookie」或「令牌」页粘贴 appToken 手动导入。"
        }
        DriveKind::PikPak => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「令牌」页粘贴 credentials_YUMx5nI8ZU8Ap8pm 整段 JSON 或 access_token。"
        }
        DriveKind::Gdrive => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「Cookie」或「令牌」页手动导入登录态。"
        }
        DriveKind::Pan123 => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「Cookie」或「令牌」页手动导入 authorToken / LoginUuid。"
        }
        DriveKind::Weiyun => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「Cookie」或「令牌」页手动导入登录态。"
        }
        DriveKind::Ctfile => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「Cookie」或「令牌」页手动导入登录态。"
        }
        DriveKind::Mega => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「令牌」页粘贴会话 JSON（sid + k）。"
        }
        DriveKind::Alipan => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可在「令牌」页粘贴 localStorage.token 的 JSON 或 Bearer 头。"
        }
        DriveKind::Tianyi => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「Cookie」或「令牌」页手动导入登录态。"
        }
        DriveKind::OneDrive => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「令牌」页粘贴 access_token / refresh_token 手动导入。"
        }
        DriveKind::Uc => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「Cookie」或「令牌」页手动导入登录态。"
        }
        _ => {
            "登录内核只随本程序使用（独立临时配置，关闭后清理）。\
             如窗口打不开，请检查程序目录下的「登录内核」是否完整；也可用「Cookie」标签手动导入。"
        }
    }
}
