//! 命令行工具的授权弹窗：在登录页和主界面上都会显示。

use super::theme::{self, palette_ctx};
use super::widgets;
use crate::app::App;
use crate::cli_bridge::{Decision, Registration};
use eframe::egui::{self, Color32, Frame, Margin, RichText, Stroke};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::ServerInfo;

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
            selected: vec![false; servers],
            ai: false,
            read_only: false,
        }
    }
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
        .corner_radius(egui::CornerRadius::same(theme::R_DIALOG))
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
            ui.set_width(420.0);
            ui.label(RichText::new(tr("授权命令行工具")).font(theme::bold(19.0)));
            ui.add_space(6.0);
            let name = pending.registration.name.clone();
            ui.add(
                egui::Label::new(
                    RichText::new(tf!("“{}” 请求访问 V8，管理你的服务器。", name))
                        .color(p.muted)
                        .size(13.0),
                )
                .wrap(),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(tr("验证码"));
                ui.label(
                    RichText::new(&pending.registration.code)
                        .font(theme::bold(18.0))
                        .color(p.accent),
                );
            });
            widgets::muted(ui, tr("请确认与命令行里显示的验证码一致，不是你发起的请求请拒绝。"));
            ui.add_space(12.0);
            ui.label(RichText::new(tr("允许管理这些服务器")).font(theme::bold(14.0)));
            ui.add_space(4.0);
            if app.profiles.is_empty() {
                widgets::muted(ui, tr("还没有保存的服务器，请先在登录页连接并保存。"));
            }
            egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                for (i, profile) in app.profiles.iter().enumerate() {
                    let label = format!(
                        "{}  ({}@{})",
                        crate::topology::label(profile),
                        profile.username,
                        profile.address
                    );
                    ui.checkbox(&mut pending.selected[i], label);
                }
            });
            ui.add_space(10.0);
            ui.checkbox(&mut pending.ai, tr("允许使用 V8 里配置的 AI 助手"));
            ui.checkbox(&mut pending.read_only, tr("只读：不允许修改服务器"));
            ui.add_space(6.0);
            widgets::muted(
                ui,
                tr("授权后它可以直接管理所选服务器（服务器密码仍只保存在 V8 里），可随时在 设置 → 命令行授权 中撤销。"),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let any = pending.selected.iter().any(|s| *s) || pending.ai;
                if widgets::primary(ui, tr("允许"), any) {
                    decision = Some(true);
                }
                if widgets::button(ui, tr("拒绝")) {
                    decision = Some(false);
                }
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
