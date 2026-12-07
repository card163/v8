//! 登录页：已保存的服务器列表，加上两步连接表单。

use super::theme::{self, palette};
use super::{format, widgets};
use crate::app::App;
use crate::profiles;
use eframe::egui::{self, Align, Color32, Frame, Layout, Margin, RichText, Stroke, Ui};
use ops_client::i18n::tr;
use ops_client::tf;

/// 登录窗口宽度固定，高度随右侧内容自适应（不允许手动缩放）
pub const WIDTH: f32 = 940.0;
/// 启动时的初始高度，之后按内容调整
pub const HEIGHT: f32 = 600.0;
pub const MIN_HEIGHT: f32 = 500.0;
pub const MAX_HEIGHT: f32 = 880.0;
const LIST_WIDTH: f32 = 320.0;

/// 服务器标记颜色，第一个（灰色）为默认
pub const COLORS: [Color32; 8] = [
    Color32::from_rgb(0x6B, 0x72, 0x80),
    Color32::from_rgb(0xDC, 0x35, 0x45),
    Color32::from_rgb(0xFF, 0xA9, 0x3A),
    Color32::from_rgb(0xFF, 0xD8, 0x3D),
    Color32::from_rgb(0x28, 0xA7, 0x45),
    Color32::from_rgb(0x0D, 0x6E, 0xFD),
    Color32::from_rgb(0x6F, 0x42, 0xC1),
    Color32::from_rgb(0xE8, 0x8E, 0x8E),
];

/// 只能拖动窗口：登录窗口固定大小，不响应双击最大化
fn drag_strip(ui: &mut Ui, area: egui::Rect, id: &str) {
    let response = ui.interact(area, egui::Id::unique(id), egui::Sense::drag());
    if response.drag_started() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
}

pub fn show(app: &mut App, ui: &mut Ui) {
    let p = palette(ui);
    let top = if cfg!(target_os = "macos") { 40 } else { 16 };
    egui::Panel::left("login_servers")
        .exact_size(LIST_WIDTH)
        .show_separator_line(true)
        .frame(Frame::new().fill(p.rail).inner_margin(Margin {
            left: 0,
            right: 0,
            top,
            bottom: 12,
        }))
        .show(ui, |ui| {
            let whole = ui.max_rect().expand2(egui::vec2(0.0, f32::from(top)));
            drag_strip(ui, whole, "login_servers_drag");
            servers(app, ui);
        });
    egui::CentralPanel::default()
        .frame(Frame::new().fill(p.bg).inner_margin(Margin {
            left: 32,
            right: 32,
            top: top.max(28),
            bottom: 16,
        }))
        .show(ui, |ui| {
            let mut strip = ui.max_rect().expand(32.0);
            strip.set_height(40.0);
            drag_strip(ui, strip, "login_drag");
            let margins = f32::from(top.max(28)) + 16.0;
            let scroll = egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.set_max_width(ui.available_width() - 12.0);
                    let mut language = None;
                    ui.horizontal(|ui| {
                        ui.heading(tr("连接服务器"));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            language = super::settings::language_box(ui, "login_language");
                            if ui
                                .button(tr("云安全组"))
                                .on_hover_text(tr("连接前先在云上放行服务器端口"))
                                .clicked()
                            {
                                app.cloud_screen = true;
                            }
                        });
                    });
                    if let Some(language) = language {
                        app.set_language(language);
                    }
                    widgets::muted(ui, tr("通过 TLS 1.3 加密连接管理 Linux 服务器"));
                    ui.add_space(10.0);
                    form(app, ui);
                    ui.add_space(6.0);
                    labels(app, ui);
                    ui.add_space(10.0);
                    network(app, ui);
                });
            // 窗口高度跟随内容：多出的部分才需要滚动
            app.fit_login_height(scroll.content_size.y + margins + 4.0);
        });
}

/// 某个服务器在列表中的显示文字：`名称 - 用户@地址`
pub(super) fn profile_text(p: &profiles::Profile) -> String {
    let login = format!("{}@{}", p.username, p.address);
    match p.name.trim() {
        "" => login,
        name => format!("{name} - {login}"),
    }
}

/// 左侧：品牌与按分组折叠的服务器列表
fn servers(app: &mut App, ui: &mut Ui) {
    let (mut chosen, mut forget, mut reorder) = (None, None, None);
    ui.horizontal(|ui| {
        ui.add_space(16.0);
        widgets::logo(ui, 28.0);
        ui.heading("V8");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(16.0);
            if ui.button(tr("＋ 新建服务器")).clicked() && !app.login.busy {
                app.login = Default::default();
            }
        });
    });
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.add_space(16.0);
        if let Some(note) = super::switcher::list_tools(ui, &mut app.profiles) {
            app.list_note = Some(note);
        }
    });
    if let Some((ok, text)) = &app.list_note {
        let p = palette(ui);
        let color = if *ok { p.ok } else { p.bad };
        ui.horizontal_wrapped(|ui| {
            ui.add_space(16.0);
            ui.label(RichText::new(text).small().color(color));
        });
    }
    ui.add_space(6.0);
    if app.profiles.is_empty() {
        ui.horizontal_wrapped(|ui| {
            ui.add_space(16.0);
            widgets::muted(ui, tr("还没有保存的服务器。连接成功后会出现在这里。"));
        });
        return;
    }
    // 分组：默认分组在前，其余按名称排序
    let mut groups: Vec<String> = app.profiles.iter().map(|p| p.group.clone()).collect();
    groups.sort_by_key(|g| (g != profiles::DEFAULT_GROUP, g.clone()));
    groups.dedup();
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .id_salt("login_list")
        .show(ui, |ui| {
            Frame::new()
                .inner_margin(Margin::symmetric(10, 0))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for group in &groups {
                        let header = RichText::new(group).font(theme::bold(14.0));
                        egui::CollapsingHeader::new(header)
                            .id_salt(("login_group", group))
                            .default_open(true)
                            .show(ui, |ui| {
                                for (i, profile) in app.profiles.iter().enumerate() {
                                    if &profile.group != group {
                                        continue;
                                    }
                                    let selected = profile.address == app.login.address
                                        && profile.username == app.login.username;
                                    let icon = super::switcher::texture(
                                        &mut app.profile_icons,
                                        ui.ctx(),
                                        profile,
                                    );
                                    let response = super::switcher::row(
                                        ui,
                                        profile,
                                        icon.as_ref(),
                                        super::switcher::Row {
                                            index: i,
                                            current: selected,
                                            reorder: Some(&mut reorder),
                                            ..Default::default()
                                        },
                                    )
                                    .on_hover_text(profile_text(profile));
                                    if response.clicked() && !app.login.busy {
                                        chosen = Some(i);
                                    }
                                    // 右键菜单（与点击共用同一个响应，不能再叠一层可点击区域）
                                    response.context_menu(|ui| {
                                        if widgets::menu_danger(ui, tr("移除")) {
                                            forget = Some(i);
                                            ui.close();
                                        }
                                    });
                                }
                            });
                    }
                });
        });
    if let Some((from, to)) = reorder {
        app.reorder_profile(from, to);
    }
    if let Some(i) = chosen {
        app.select_profile(i);
    }
    if let Some(i) = forget {
        remove_profile(app, i);
    }
}

fn remove_profile(app: &mut App, i: usize) {
    if i >= app.profiles.len() {
        return;
    }
    let gone = app.profiles.remove(i);
    app.vault.remove(&gone.address, &gone.username);
    if gone.address == app.login.address && gone.username == app.login.username {
        app.login = Default::default();
    }
    if let Err(e) = profiles::save(&app.profiles) {
        app.login.error = Some(e.to_string());
    }
}

/// 名称、分组与颜色：已保存的服务器修改后立即保存，新服务器登录成功后保存
fn labels(app: &mut App, ui: &mut Ui) {
    let groups: Vec<String> = {
        let mut g: Vec<String> = app.profiles.iter().map(|p| p.group.clone()).collect();
        g.sort();
        g.dedup();
        g
    };
    let saved = app.profiles.iter().position(|p| {
        p.address == app.login.address.trim() && p.username == app.login.username.trim()
    });
    let busy = app.login.busy;
    let mut forget = false;
    widgets::card(ui, |ui| {
        widgets::section(ui, tr("3. 标签（可选）"));
        ui.add_enabled_ui(!busy, |ui| {
            let login = &mut app.login;
            ui.columns(2, |cols| {
                widgets::field(&mut cols[0], tr("名称"), &mut login.name, tr("例如：官网"));
                widgets::field(
                    &mut cols[1],
                    tr("分组"),
                    &mut login.group,
                    profiles::DEFAULT_GROUP,
                );
            });
            if groups.len() > 1 {
                ui.horizontal_wrapped(|ui| {
                    for g in &groups {
                        if ui.small_button(g).clicked() {
                            login.group = g.clone();
                        }
                    }
                });
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(tr("颜色"));
                for (i, color) in COLORS.iter().enumerate() {
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::click());
                    ui.painter().circle_filled(rect.center(), 7.0, *color);
                    if usize::from(login.color) == i {
                        let ring = Stroke::new(2.0, palette(ui).text);
                        ui.painter().circle_stroke(rect.center(), 9.5, ring);
                    }
                    if response.clicked() {
                        login.color = i as u8;
                    }
                }
            });
            if saved.is_some() {
                ui.add_space(6.0);
                if widgets::menu_danger(ui, tr("从列表移除此服务器")) {
                    forget = true;
                }
            }
        });
    });
    if let (true, Some(i)) = (forget, saved) {
        remove_profile(app, i);
    }
    app.save_profile_labels();
}

fn form(app: &mut App, ui: &mut Ui) {
    let (mut probe, mut connect) = (false, false);
    let login = &mut app.login;
    let busy = login.busy;
    let trusted = !login.fingerprint.trim().is_empty();

    widgets::card(ui, |ui| {
        widgets::section(ui, tr("1. 确认服务器身份"));
        ui.add_enabled_ui(!busy, |ui| {
            let hint = tf!("主机名或 IP，默认端口 {}", ops_proto::DEFAULT_PORT);
            let address = widgets::field(ui, tr("服务器地址"), &mut login.address, &hint);
            if address.changed() {
                // 换了服务器必须重新确认指纹
                login.fingerprint.clear();
                login.candidate = None;
                login.pasted.clear();
                login.error = None;
            }
            let enter = address.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if trusted {
                ui.horizontal(|ui| {
                    widgets::status(ui, widgets::Tone::Ok, tr("已信任此服务器的指纹"));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button(tr("重新验证")).clicked() {
                            login.fingerprint.clear();
                            probe = true;
                        }
                    });
                });
                ui.label(
                    RichText::new(format::group_fingerprint(&login.fingerprint))
                        .monospace()
                        .weak(),
                );
            } else if let Some(candidate) = login.candidate.clone() {
                ui.label(tr(
                    "在服务器上执行 sudo opsd fingerprint，确认输出与下面完全一致：",
                ));
                ui.label(RichText::new(format::group_fingerprint(&candidate)).monospace());
                ui.horizontal(|ui| {
                    if widgets::primary(ui, tr("一致，信任此服务器"), true) {
                        login.fingerprint = candidate;
                        login.candidate = None;
                        login.focus_password = true;
                    }
                    if widgets::button(ui, tr("不一致")) {
                        login.candidate = None;
                        login.error = Some(
                            tr("指纹不一致时不要继续连接。请检查地址是否正确，网络是否可信。")
                                .into(),
                        );
                    }
                });
            } else {
                let ready = !login.address.trim().is_empty();
                if widgets::primary(ui, tr("获取指纹"), ready) || (enter && ready) {
                    probe = true;
                }
                egui::CollapsingHeader::new(tr("手动粘贴指纹")).show(ui, |ui| {
                    let changed =
                        widgets::field(ui, tr("SHA-256 指纹"), &mut login.pasted, "AA:BB:CC:…")
                            .changed();
                    if changed {
                        if let Ok(f) = ops_client::net::normalize_fingerprint(&login.pasted) {
                            login.fingerprint = f;
                            login.pasted.clear();
                            login.focus_password = true;
                        }
                    }
                    widgets::muted(ui, tr("输入完整指纹后自动生效。"));
                });
            }
        });
    });
    ui.add_space(6.0);

    widgets::card(ui, |ui| {
        widgets::section(ui, tr("2. 登录"));
        ui.add_enabled_ui(!busy && trusted, |ui| {
            widgets::field(ui, tr("用户名"), &mut login.username, "admin");
            let password = widgets::password(ui, tr("密码"), &mut login.password, false);
            if login.focus_password && trusted {
                if !login.username.is_empty() {
                    password.request_focus();
                }
                login.focus_password = false;
            }
            let enter = password.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add_space(4.0);
            if app.vault.unlocked() {
                ui.checkbox(&mut login.remember, tr("记住密码（用总密码加密保存）"));
            } else {
                login.remember = false;
                ui.add_enabled(
                    false,
                    egui::Checkbox::new(&mut false, tr("记住密码（用总密码加密保存）")),
                );
                widgets::muted(ui, tr("设置并解锁总密码后才能保存密码。"));
            }
            let ready = !login.username.trim().is_empty() && !login.password.is_empty();
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                connect = widgets::primary(ui, tr("登录"), ready) || (enter && ready);
                if busy {
                    ui.spinner();
                    widgets::muted(ui, tr("正在连接…"));
                }
            });
        });
        if !trusted {
            widgets::muted(ui, tr("完成第 1 步后可以登录。"));
        }
    });
    if busy && !trusted {
        ui.horizontal(|ui| {
            ui.spinner();
            widgets::muted(ui, tr("正在连接…"));
        });
    }
    if let Some(e) = &login.error {
        ui.add_space(6.0);
        let color = palette(ui).bad;
        ui.add(egui::Label::new(RichText::new(e).color(color)).wrap());
    }
    if probe {
        app.probe();
    } else if connect {
        app.connect();
    }
}

/// 折叠的网络代理设置，需要经代理才能访问服务器时展开
fn network(app: &mut App, ui: &mut Ui) {
    let summary = if app.proxy.enabled {
        tf!("网络代理：{}:{}", app.proxy.host, app.proxy.port)
    } else {
        tr("网络代理：未启用").to_string()
    };
    let busy = app.login.busy;
    egui::CollapsingHeader::new(summary)
        .id_salt("login_proxy")
        .show(ui, |ui| {
            ui.add_enabled_ui(!busy, |ui| {
                super::proxy::form(ui, &mut app.proxy);
            });
            widgets::muted(ui, tr("连接服务器时通过代理转发，设置会在连接时保存。"));
        });
}

/// 启动时盖在界面上的总密码蒙层：首次使用引导设置，之后每次启动输入一次
pub fn vault_gate(app: &mut App, ctx: &egui::Context) {
    if app.vault.unlocked() || app.gate.skipped {
        return;
    }
    let exists = app.vault.exists();
    let mut submit = false;
    let mut skip = false;
    let mut reset = false;
    let p = theme::palette_ctx(ctx);
    let frame = Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(egui::CornerRadius::same(theme::R_DIALOG))
        .shadow(egui::Shadow {
            offset: [0, 8],
            blur: 28,
            spread: 0,
            color: Color32::from_black_alpha(70),
        })
        .inner_margin(Margin::same(28));
    let modal = egui::Modal::new(egui::Id::NULL.with("vault_gate"))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_width(340.0);
            let gate = &mut app.gate;
            ui.vertical_centered(|ui| {
                let title = if exists {
                    tr("输入总密码")
                } else {
                    tr("设置总密码")
                };
                ui.label(RichText::new(title).font(theme::bold(20.0)));
                ui.add_space(6.0);
                let hint = if exists {
                    tr("输入总密码以解锁已保存的服务器密码，每次启动只需输入一次。")
                } else {
                    tr("总密码用于加密保存各服务器的登录密码。忘记后无法找回，只能重新输入各服务器密码。")
                };
                ui.add(egui::Label::new(RichText::new(hint).color(p.muted).size(13.0)).wrap());
            });
            ui.add_space(18.0);
            let first = widgets::password(ui, tr("总密码"), &mut gate.master, false);
            if gate.focus {
                first.request_focus();
                gate.focus = false;
            }
            let mut enter = first.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if !exists {
                ui.add_space(8.0);
                let again = widgets::password(ui, tr("再次输入总密码"), &mut gate.master2, false);
                enter |= again.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            }
            if let Some(e) = &gate.error {
                ui.add_space(8.0);
                ui.add(egui::Label::new(RichText::new(e).color(p.bad)).wrap());
            }
            if gate.confirm_reset {
                ui.add_space(8.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(tr("重置会删除已保存的全部服务器密码，且无法恢复。"))
                            .color(p.bad)
                            .size(13.0),
                    )
                    .wrap(),
                );
            }
            ui.add_space(20.0);
            let ready = !gate.master.is_empty() && (exists || !gate.master2.is_empty());
            let label = if exists { tr("解锁") } else { tr("保存") };
            let main = egui::Button::new(
                RichText::new(label)
                    .font(theme::bold(14.0))
                    .color(p.on_accent),
            )
            .fill(p.accent)
            .stroke(Stroke::NONE);
            let width = ui.available_width();
            if ui
                .add_enabled(ready, main.min_size(egui::vec2(width, 36.0)))
                .clicked()
                || (enter && ready)
            {
                submit = true;
            }
            ui.add_space(8.0);
            let (text, danger) = if exists {
                if gate.confirm_reset {
                    (tr("确认重置"), true)
                } else {
                    (tr("忘记密码"), false)
                }
            } else {
                (tr("暂不设置"), false)
            };
            let color = if danger { p.bad } else { p.muted };
            let side = egui::Button::new(RichText::new(text).color(color))
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::NONE);
            if ui.add(side.min_size(egui::vec2(width, 30.0))).clicked() {
                if !exists {
                    skip = true;
                } else if gate.confirm_reset {
                    reset = true;
                } else {
                    gate.confirm_reset = true;
                }
            }
        });
    let _ = modal;
    if submit {
        app.unlock_vault();
    }
    if reset {
        app.reset_vault();
    }
    if skip {
        app.gate.skipped = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 点击列表里的某一行能选中它（回归：曾经叠了第二层可点击区域，点击被它吞掉）
    #[test]
    fn clicking_a_server_row_selects_it() {
        let ctx = egui::Context::default();
        let mut clicked: Vec<usize> = Vec::new();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));
        let frame = |events: Vec<egui::Event>, clicked: &mut Vec<usize>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    for i in 0..2 {
                        let p = profiles::Profile {
                            address: "host".into(),
                            username: "admin".into(),
                            fingerprint: String::new(),
                            name: String::new(),
                            group: profiles::DEFAULT_GROUP.into(),
                            color: 0,
                        };
                        let r = super::super::switcher::row(
                            ui,
                            &p,
                            None,
                            super::super::switcher::Row {
                                index: i,
                                current: i == 0,
                                ..Default::default()
                            },
                        );
                        r.context_menu(|ui| {
                            ui.label("menu");
                        });
                        if r.clicked() {
                            clicked.push(i);
                        }
                    }
                });
            });
            out.textures_delta.clear();
        };
        frame(vec![], &mut clicked);
        // 第二行大约在 y = 8 + 32 + 8 + 16 附近
        let target = egui::pos2(100.0, 8.0 + 58.0 + 8.0 + 29.0);
        let pointer = |pressed| egui::Event::PointerButton {
            pos: target,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![egui::Event::PointerMoved(target)], &mut clicked);
        frame(vec![pointer(true)], &mut clicked);
        frame(vec![pointer(false)], &mut clicked);
        assert_eq!(clicked, [1], "the click did not reach the second row");
    }
}
