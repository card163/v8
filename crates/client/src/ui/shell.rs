//! 主界面框架：左侧导航、底部状态栏、提示与历史通知、查看器、确认框与快捷键。

use super::rail;
use super::theme::{self, palette};
use super::widgets;
use crate::app::{App, Confirm, Intent, Page, Session, Slot, ToastKind, SUCCESS_TOAST};
use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Key, Layout, Margin, Modifiers, RichText, Stroke,
    Ui, ViewportCommand,
};
use ops_client::i18n::tr;
use ops_client::tf;

fn go(s: &mut Session, page: Page) {
    if s.page != page {
        s.page = page;
        super::refresh(s);
    }
}

fn bar_frame(ui: &Ui, margin: Margin) -> Frame {
    Frame::new().fill(palette(ui).surface).inner_margin(margin)
}

pub(super) fn request_logout(s: &mut Session) {
    s.switch_to = None;
    if s.unsaved() {
        s.confirm = Some(Confirm::new(
            tr("退出登录？"),
            tr("还有未保存的配置修改或未提交的表单，退出后将丢失。"),
            tr("放弃并退出"),
            Intent::Logout,
        ));
    } else {
        s.logout = true;
    }
}

/// 状态栏中带指示点的可点击项
fn chip(ui: &mut Ui, color: Color32, text: &str) -> egui::Response {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        widgets::led(ui, color);
        let muted = palette(ui).muted;
        ui.add(egui::Button::new(RichText::new(text).small().color(muted)).frame(false))
    })
    .inner
}

fn statusbar(s: &mut Session, ui: &mut Ui) {
    let frame = bar_frame(ui, Margin::symmetric(14, 3));
    egui::Panel::bottom("statusbar")
        .frame(frame)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().interact_size.y = 22.0;
                let p = palette(ui);
                let account = format!("{}@{}", s.username, s.address);
                // 分组 / 名称 · 账号，没有的部分省略
                let label = match (s.group.trim(), s.name.trim()) {
                    ("", "") => String::new(),
                    ("", name) => name.to_string(),
                    (group, "") => group.to_string(),
                    (group, name) => format!("{group} / {name}"),
                };
                let who = if label.is_empty() {
                    account
                } else {
                    format!("{label} · {account}")
                };
                if chip(ui, p.ok, &who)
                    .on_hover_text(tr("查看连接信息与账户设置"))
                    .clicked()
                {
                    s.views.settings.show_window();
                }
                if let Some(info) = s.system() {
                    let host = [info.hostname.as_str(), info.os.as_str()]
                        .iter()
                        .filter(|t| !t.is_empty())
                        .copied()
                        .collect::<Vec<_>>()
                        .join(tr("，"));
                    ui.add_space(8.0);
                    ui.label(RichText::new(host).small().color(p.muted));
                }
                let running = s.running();
                if let Some(first) = running.first() {
                    let more = match running.len() {
                        1 => String::new(),
                        n => tf!(" 等 {} 项", n),
                    };
                    ui.add_space(12.0);
                    ui.add(egui::Spinner::new().size(13.0).color(p.accent));
                    ui.label(
                        RichText::new(tf!("正在{}{}", first, more))
                            .small()
                            .color(p.accent),
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // 收起面板后从这里重新打开
                    let tabs = s.dock.panes.len();
                    if !s.dock.open && tabs > 0 {
                        let text = RichText::new(tf!("打开面板（{}）", tabs))
                            .small()
                            .color(p.accent);
                        if ui.add(egui::Button::new(text).frame(false)).clicked() {
                            s.dock.open = true;
                        }
                        ui.add_space(10.0);
                    }
                    if let Some(info) = s.system() {
                        let text = RichText::new(tf!("服务端 {}", info.server_version))
                            .small()
                            .color(p.muted);
                        // 点击检查并升级服务端
                        let version = ui
                            .add(egui::Button::new(text).frame(false))
                            .on_hover_text(tr("点击检查服务端更新"))
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if version.clicked() {
                            s.open_upgrade();
                        }
                    }
                });
            });
        });
}

/// 实心提示条上的文字按钮
fn solid_button(ui: &mut Ui, text: &str) -> bool {
    let text = RichText::new(text).small().color(Color32::WHITE);
    ui.add(
        egui::Button::new(text)
            .fill(Color32::from_white_alpha(28))
            .stroke(Stroke::new(1.0, Color32::from_white_alpha(90))),
    )
    .clicked()
}

fn toasts(s: &mut Session, ctx: &egui::Context) {
    s.toasts
        .retain(|t| t.kind != ToastKind::Success || t.since.elapsed() < SUCCESS_TOAST);
    if s.toasts.is_empty() {
        return;
    }
    let (mut close, mut view, mut hovered) = (None, None, None);
    widgets::bottom_right("toasts").show(ctx, |ui| {
        ui.set_width(380.0);
        ui.with_layout(Layout::top_down(Align::Max), |ui| {
            for t in &s.toasts {
                let p = palette(ui);
                let fill = match t.kind {
                    ToastKind::Success => p.ok_solid,
                    ToastKind::Warning => p.warn_solid,
                    ToastKind::Error => p.bad_solid,
                };
                let response = Frame::new()
                    .fill(fill)
                    .corner_radius(CornerRadius::same(theme::R_CONTROL))
                    .shadow(ui.visuals().popup_shadow)
                    .inner_margin(Margin::symmetric(14, 9))
                    .show(ui, |ui| {
                        ui.set_max_width(352.0);
                        // 外层靠右对齐，内容仍按从左到右排列
                        ui.with_layout(Layout::left_to_right(Align::Min), |ui| {
                            ui.vertical(|ui| {
                                ui.set_max_width(250.0);
                                let text = RichText::new(&t.message).color(Color32::WHITE);
                                ui.add(egui::Label::new(text).wrap());
                            });
                            if t.detail.is_some() && solid_button(ui, tr("详情")) {
                                view = Some(t.id);
                            }
                            // 成功提示会自动消失
                            if t.kind != ToastKind::Success && solid_button(ui, tr("关闭")) {
                                close = Some(t.id);
                            }
                        });
                    })
                    .response;
                if response.contains_pointer() {
                    hovered = Some(t.id);
                }
            }
        });
    });
    for t in &mut s.toasts {
        // 鼠标停留时不自动消失
        if Some(t.id) == hovered {
            t.since = std::time::Instant::now();
        }
    }
    if let Some(i) = view.and_then(|id| s.toasts.iter().position(|t| t.id == id)) {
        let t = s.toasts.remove(i);
        s.show_detail(t.message, t.detail.unwrap_or_default());
    }
    if let Some(id) = close {
        s.toasts.retain(|t| t.id != id);
    }
    if s.toasts.iter().any(|t| t.kind == ToastKind::Success) {
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
    }
}

/// 只读的等宽文本框，自动停在末尾
pub fn code_box(ui: &mut Ui, text: &str, placeholder: &str) {
    let p = palette(ui);
    Frame::new()
        .fill(p.sunken)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(theme::R_CONTROL))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            egui::ScrollArea::both()
                .auto_shrink(false)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    if text.is_empty() {
                        widgets::muted(ui, placeholder);
                    } else {
                        ui.add(egui::Label::new(RichText::new(text).monospace()).extend());
                    }
                });
        });
}

fn confirm_dialog(s: &mut Session, ctx: &egui::Context) {
    let Some(mut c) = s.confirm.take() else {
        return;
    };
    let mut choice = None;
    let modal = egui::Modal::new(egui::Id::unique("confirm")).show(ctx, |ui| {
        ui.set_width(380.0);
        ui.add(egui::Label::new(RichText::new(&c.title).font(theme::bold(16.0))).wrap());
        ui.add_space(4.0);
        ui.add(egui::Label::new(&c.body).wrap());
        if let Some(required) = &c.require {
            ui.add_space(8.0);
            widgets::field(ui, &tf!("输入 {} 以确认", required), &mut c.typed, "");
        }
        ui.add_space(12.0);
        let ready = c.require.as_ref().is_none_or(|r| c.typed.trim() == r);
        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            if widgets::danger(ui, &c.verb, ready) {
                choice = Some(true);
            }
            if widgets::button(ui, tr("取消")) {
                choice = Some(false);
            }
        });
    });
    if modal.should_close() {
        choice = Some(false);
    }
    match choice {
        None => s.confirm = Some(c),
        Some(false) => {}
        Some(true) => match c.intent {
            Intent::Send {
                request,
                target,
                refresh,
            } => s.act(request, target, refresh),
            Intent::Discard(next) => {
                s.editor = None;
                if let Some(path) = next {
                    s.open_file(path);
                }
            }
            Intent::SwitchServer(server) => s.switch_server(server),
            Intent::Logout => s.logout = true,
            Intent::Quit => {
                s.editor = None;
                s.discard_panes(None);
                s.quit = true;
            }
            Intent::Upload(list) => {
                for (local, remote, size) in list {
                    s.transfers.upload(local, remote, size, true);
                }
                s.open_transfers();
                s.pump_transfers();
            }
            Intent::ClosePane(id) => s.dock.close(id),
            Intent::CloseOthers(keep) => s.discard_panes(keep),
        },
    }
}

fn shortcuts(s: &mut Session, ctx: &egui::Context) {
    // 文件夹选择栏打开时，快捷键不作用于下面的页面
    if s.confirm.is_some() || (s.picker.is_some() && !s.picking_in_settings()) {
        return;
    }
    let pressed = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
    if pressed(Modifiers::COMMAND, Key::Comma) {
        s.views.settings.show_window();
    }
    if s.dock.open && pressed(Modifiers::COMMAND, Key::W) {
        s.close_pane(s.dock.active);
    }
    for (page, _, key, _) in rail::PAGES {
        if pressed(Modifiers::COMMAND, key) {
            go(s, page);
        }
    }
    if pressed(Modifiers::COMMAND, Key::R) || pressed(Modifiers::NONE, Key::F5) {
        super::refresh(s);
    }
    if s.page == Page::Web && s.dirty() {
        // 先匹配带 Shift 的组合
        if pressed(Modifiers::COMMAND | Modifiers::SHIFT, Key::S) {
            s.save_file(true);
        } else if pressed(Modifiers::COMMAND, Key::S) {
            s.save_file(false);
        }
    }
}

pub fn main_screen(app: &mut App, ui: &mut Ui) {
    let ctx = ui.ctx().clone();
    let Some(s) = app.session.as_mut() else {
        return;
    };
    // 关闭窗口前保护未保存的修改
    if ctx.input(|i| i.viewport().close_requested()) && s.unsaved() {
        ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        s.confirm = Some(Confirm::new(
            tr("关闭窗口？"),
            tr("还有未保存的修改、未提交的表单或进行中的传输，关闭后将丢失。"),
            tr("放弃并关闭"),
            Intent::Quit,
        ));
    }
    if s.system().is_none() && !s.errors.contains_key(&Slot::System) {
        s.load(Slot::System);
    }
    shortcuts(s, &ctx);
    let cloud_alert = app.cloud.alerting();
    let Some(s) = app.session.as_mut() else {
        return;
    };
    match rail::show(s, ui, cloud_alert) {
        Some(rail::Choice::Page(page)) => go(s, page),
        Some(rail::Choice::Settings) => s.views.settings.show_window(),
        Some(rail::Choice::Refresh) => super::refresh(s),
        Some(rail::Choice::Logout) => request_logout(s),
        None => {}
    }
    statusbar(s, ui);
    // 没有标题栏时，内容区顶部的空白可以拖动窗口
    if cfg!(target_os = "macos") {
        let mut strip = ui.available_rect_before_wrap();
        strip.set_height(16.0);
        rail::drag_area(ui, strip, "content_drag");
    }
    super::switcher::show(app, ui);
    let Some(s) = app.session.as_mut() else {
        return;
    };
    let panel = super::dock::mode(s, ui.available_width());
    super::dock::show(s, ui, panel);
    if panel != super::dock::Mode::Full {
        // 主从布局的页面自行划分左右栏
        if super::has_side_panel(s) {
            let fill = palette(ui).bg;
            egui::CentralPanel::default()
                .frame(Frame::new().fill(fill))
                .show(ui, |ui| super::page(app, ui));
        } else {
            // AI 助手页是对话界面，底色用白色（深色主题为卡片色）
            let fill = if s.page == Page::Assistant {
                palette(ui).surface
            } else {
                palette(ui).bg
            };
            widgets::main_area_on(ui, fill, |ui| super::page(app, ui));
        }
    }
    let Some(s) = app.session.as_mut() else {
        return;
    };
    for wake in [s.poll_jobs(), s.poll_software(), s.poll_assistant()]
        .into_iter()
        .flatten()
    {
        ctx.request_repaint_after(wake);
    }
    super::picker::show(s, ui, false);
    confirm_dialog(s, &ctx);
    super::upgrade::dialog(s, &ctx);
    super::upgrade::client_dialog(s, &ctx);
    toasts(s, &ctx);
    super::settings::show(app, &ctx);
    // 云安全组页需要总密码时在这里弹出输入框
    super::login::vault_gate(app, &ctx);
    let Some(s) = app.session.as_mut() else {
        return;
    };
    s.save_notices();
    if s.quit {
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }
    if s.logout {
        let target = s.switch_to.take();
        let edit = std::mem::take(&mut s.switch_edit);
        app.disconnect(None);
        if let Some(i) = target {
            app.select_profile(i);
            // 已保存密码时直接登录；点“编辑”则停在登录页修改信息
            if !edit && !app.login.password.is_empty() {
                app.connect();
            }
        }
        ctx.request_repaint();
    }
}
