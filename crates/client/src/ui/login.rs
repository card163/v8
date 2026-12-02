//! 登录页：已保存的服务器列表，加上两步连接表单。

use super::theme::{self, palette};
use super::{format, widgets};
use crate::app::App;
use crate::profiles;
use eframe::egui::{self, Align, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui};
use ops_client::i18n::tr;
use ops_client::tf;

pub fn show(app: &mut App, ui: &mut Ui) {
    let fill = palette(ui).bg;
    egui::CentralPanel::default()
        .frame(Frame::new().fill(fill).inner_margin(Margin::same(24)))
        .show(ui, |ui| {
            if cfg!(target_os = "macos") {
                let mut strip = ui.max_rect().expand(24.0);
                strip.set_height(40.0);
                super::rail::drag_area(ui, strip, "login_drag");
            }
            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    let width = ui.available_width().min(460.0);
                    let margin = (ui.available_width() - width) / 2.0;
                    ui.add_space((ui.available_height() * 0.06).min(48.0));
                    ui.horizontal(|ui| {
                        ui.add_space(margin);
                        ui.vertical(|ui| {
                            ui.set_width(width);
                            let mut language = None;
                            ui.horizontal(|ui| {
                                ui.heading("OpsPanel");
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    language = super::settings::language_box(ui, "login_language");
                                });
                            });
                            if let Some(language) = language {
                                app.set_language(language);
                            }
                            widgets::muted(ui, tr("通过 TLS 1.3 加密连接管理 Linux 服务器"));
                            ui.add_space(10.0);
                            servers(app, ui);
                            form(app, ui);
                            ui.add_space(10.0);
                            network(app, ui);
                        });
                    });
                });
        });
}

fn servers(app: &mut App, ui: &mut Ui) {
    if app.profiles.is_empty() {
        return;
    }
    let p = palette(ui);
    let (mut chosen, mut forget, mut fresh) = (None, None, false);
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(theme::R_BOX))
        .inner_margin(Margin::same(1))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;

            for (i, profile) in app.profiles.iter().enumerate() {
                let selected =
                    profile.address == app.login.address && profile.username == app.login.username;
                let (response, rect) = widgets::list_item(
                    ui,
                    &profile.address,
                    &profile.username,
                    selected,
                    None,
                    70.0,
                );
                if response.clicked() {
                    chosen = Some(i);
                }
                let slot = rect
                    .with_min_x(rect.right() - 66.0)
                    .shrink2(egui::vec2(6.0, 14.0));
                // 使用子界面放置按钮，不影响下一项的位置
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(slot).id_salt(i));
                if child.small_button(tr("移除")).clicked() {
                    forget = Some(i);
                }
            }
        });
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        fresh = ui.small_button(tr("连接新的服务器")).clicked();
    });
    ui.add_space(6.0);
    if app.login.busy {
        return;
    }
    if let Some(i) = chosen {
        app.select_profile(i);
    }
    if fresh {
        app.login = Default::default();
    }
    if let Some(i) = forget {
        app.profiles.remove(i);
        if let Err(e) = profiles::save(&app.profiles) {
            app.login.error = Some(e.to_string());
        }
    }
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
