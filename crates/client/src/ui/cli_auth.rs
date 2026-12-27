//! 命令行工具的授权弹窗：在登录页和主界面上都会显示。

use super::login::COLORS;
use super::theme::{self, palette_ctx, Palette};
use super::widgets;
use crate::app::App;
use crate::cli_bridge::{Decision, Registration};
use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Sense, Stroke, Ui, Vec2,
};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::ServerInfo;

const WIDTH: f32 = 460.0;

/// 一个等待用户批准的注册请求，以及弹窗里的选择
pub struct Pending {
    pub registration: Registration,
    /// 与 `App::profiles` 一一对应
    selected: Vec<bool>,
    ai: bool,
    read_only: bool,
}

impl Pending {
    pub fn new(registration: Registration, servers: usize) -> Pending {
        Pending {
            registration,
            // 只有一台服务器时默认选中，省一次点击；仍需明确点“允许”
            selected: vec![servers == 1; servers],
            ai: false,
            read_only: false,
        }
    }
}

/// 验证码分成两组显示，便于核对：`123456` → `123 456`
fn spaced(code: &str) -> String {
    let mid = code.len() / 2;
    format!("{} {}", &code[..mid], &code[mid..])
}

fn section_title(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(theme::bold(13.5)));
}

/// 可点击整行的服务器条目
fn server_row(ui: &mut Ui, p: &Palette, color: Color32, name: &str, detail: &str, on: &mut bool) {
    let (fill, stroke) = if *on {
        (p.tint, p.accent)
    } else {
        (p.sunken, p.border)
    };
    let frame = Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(CornerRadius::same(theme::R_BOX))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                widgets::led(ui, color);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(RichText::new(name).font(theme::bold(13.5)));
                    ui.label(RichText::new(detail).size(12.0).color(p.muted));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // 复选框只用来显示状态，点击由整行处理
                    let mut shown = *on;
                    ui.add_enabled(false, egui::Checkbox::without_text(&mut shown));
                });
            });
        });
    let response = ui
        .interact(
            frame.response.rect,
            frame.response.id.with("hit"),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if response.clicked() {
        *on = !*on;
    }
}

/// 一项开关：左侧标题与说明，右侧开关
fn option_row(ui: &mut Ui, p: &Palette, title: &str, hint: &str, on: &mut bool) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).font(theme::bold(13.5)));
            ui.add(egui::Label::new(RichText::new(hint).size(12.0).color(p.muted)).wrap());
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::toggle(ui, *on, title, true) {
                *on = !*on;
            }
        });
    });
}

pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(pending) = app.cli_pending.first_mut() else {
        return;
    };
    // 服务器列表在弹窗打开期间被改动时，保持选择数组与之对应
    pending.selected.resize(app.profiles.len(), false);
    let p = palette_ctx(ctx);
    let frame = Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(theme::R_DIALOG))
        .shadow(egui::Shadow {
            offset: [0, 8],
            blur: 28,
            spread: 0,
            color: Color32::from_black_alpha(70),
        })
        .inner_margin(Margin::same(24));
    let mut decision = None;
    egui::Modal::new(egui::Id::NULL.with("cli_auth"))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_width(WIDTH);
            ui.spacing_mut().item_spacing.y = 8.0;

            // 标题：谁在请求
            ui.label(
                RichText::new(tr("授权命令行工具"))
                    .size(12.5)
                    .color(p.muted),
            );
            ui.label(
                RichText::new(&pending.registration.name)
                    .font(theme::bold(22.0))
                    .color(p.text),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(tr("请求访问 V8，管理你的服务器。"))
                        .size(13.0)
                        .color(p.muted),
                )
                .wrap(),
            );
            ui.add_space(4.0);

            // 验证码：醒目显示，供与终端里的核对
            Frame::new()
                .fill(p.sunken)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(theme::R_BOX))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(RichText::new(tr("验证码")).font(theme::bold(13.5)));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(tr(
                                        "与终端里显示的一致才点允许；不是你发起的请拒绝",
                                    ))
                                    .size(12.0)
                                    .color(p.muted),
                                )
                                .wrap(),
                            );
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(spaced(&pending.registration.code))
                                    .font(theme::bold(26.0))
                                    .color(p.accent),
                            );
                        });
                    });
                });
            ui.add_space(6.0);

            // 服务器
            let total = app.profiles.len();
            let chosen = pending.selected.iter().filter(|s| **s).count();
            ui.horizontal(|ui| {
                section_title(ui, tr("允许管理的服务器"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if total > 0 {
                        let all = chosen == total;
                        if ui.link(if all { tr("清空") } else { tr("全选") }).clicked() {
                            pending.selected.iter_mut().for_each(|s| *s = !all);
                        }
                        ui.label(
                            RichText::new(tf!("已选 {}/{}", chosen, total))
                                .size(12.0)
                                .color(p.muted),
                        );
                    }
                });
            });
            if total == 0 {
                widgets::muted(ui, tr("还没有保存的服务器，请先在登录页连接并保存。"));
            }
            egui::ScrollArea::vertical()
                .max_height(230.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    for (i, profile) in app.profiles.iter().enumerate() {
                        let color = COLORS[usize::from(profile.color) % COLORS.len()];
                        let detail = format!("{}@{}", profile.username, profile.address);
                        server_row(
                            ui,
                            p,
                            color,
                            crate::topology::label(profile),
                            &detail,
                            &mut pending.selected[i],
                        );
                    }
                });
            ui.add_space(6.0);

            // 权限
            section_title(ui, tr("权限"));
            option_row(
                ui,
                p,
                tr("使用 AI 助手"),
                tr("可调用 V8 里配置的 AI 助手，助手只会在授权的服务器上工作"),
                &mut pending.ai,
            );
            option_row(
                ui,
                p,
                tr("只读"),
                tr("只能查看，不能执行命令、写文件等修改服务器的操作"),
                &mut pending.read_only,
            );
            ui.add_space(8.0);

            // 操作区
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(tr("可随时在 设置 → 命令行授权 中撤销"))
                            .size(12.0)
                            .color(p.muted),
                    )
                    .wrap(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 0.0);
                    let any = chosen > 0 || pending.ai;
                    if widgets::primary(ui, tr("允许"), any) {
                        decision = Some(true);
                    }
                    if widgets::button(ui, tr("拒绝")) {
                        decision = Some(false);
                    }
                });
            });
        });
    let Some(allow) = decision else {
        return;
    };
    let pending = app.cli_pending.remove(0);
    let verdict = if allow {
        let servers: Vec<ServerInfo> = app
            .profiles
            .iter()
            .zip(&pending.selected)
            .filter(|(_, on)| **on)
            .map(|(p, _)| ServerInfo {
                id: crate::topology::key(p),
                name: crate::topology::label(p).to_string(),
                address: p.address.clone(),
                username: p.username.clone(),
            })
            .collect();
        Decision::Allow {
            servers,
            ai: pending.ai,
            read_only: pending.read_only,
        }
    } else {
        Decision::Deny
    };
    let _ = pending.registration.reply.send(verdict);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_is_grouped() {
        assert_eq!(spaced("123456"), "123 456");
    }
}
