//! 概览页的账号切换：右侧展开已保存的服务器，显示色标、头像与主机名。

use super::icons::{self, Icon};
use super::login::COLORS;
use super::theme::{self, palette};
use super::widgets;
use crate::app::App;
use crate::profiles::Profile;
use eframe::egui::{
    self, Align2, CornerRadius, Frame, Key, Margin, Modifiers, Rect, RichText, Sense, Ui, Vec2,
};
use ops_client::i18n::tr;
use ops_client::tf;
use std::collections::HashMap;

const WIDTH: f32 = 340.0;
const ROW: f32 = 58.0;
const ICON: f32 = 38.0;

fn key(p: &Profile) -> String {
    format!("{}\n{}", p.username, p.address)
}

/// 服务器头像纹理（没有设置头像则为空）
pub(super) fn texture(
    cache: &mut HashMap<String, Option<egui::TextureHandle>>,
    ctx: &egui::Context,
    p: &Profile,
) -> Option<egui::TextureHandle> {
    let entry = cache.entry(key(p)).or_insert_with(|| {
        let image = crate::avatar::load(&p.address, &p.username)?;
        Some(ctx.load_texture(
            format!("switcher:{}", key(p)),
            image,
            egui::TextureOptions::LINEAR,
        ))
    });
    entry.clone()
}

/// 地址中的主机部分（去掉端口）
fn host(address: &str) -> &str {
    let a = address.trim();
    if let Some(rest) = a.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(a);
    }
    match a.rsplit_once(':') {
        Some((h, port)) if !h.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => h,
        _ => a,
    }
}

/// 服务器列表中的一行。`current` 为选中高亮，`tag` 决定是否显示“当前”标签
pub(super) fn row(
    ui: &mut Ui,
    p: &Profile,
    icon: Option<&egui::TextureHandle>,
    current: bool,
    tag: bool,
    hostname: Option<&str>,
) -> egui::Response {
    let pal = palette(ui);
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW), Sense::click());
    let radius = CornerRadius::same(theme::R_BOX);
    if current {
        ui.painter().rect_filled(rect, radius, pal.tint);
    } else if response.hovered() {
        ui.painter().rect_filled(rect, radius, pal.sunken);
    }
    let color = COLORS[usize::from(p.color).min(COLORS.len() - 1)];
    let tile = Rect::from_min_size(
        rect.left_center() + Vec2::new(10.0, -ICON / 2.0),
        Vec2::splat(ICON),
    );
    let tile_radius = CornerRadius::same(theme::R_BOX);
    match icon {
        Some(t) => {
            let sized = egui::load::SizedTexture::new(t.id(), tile.size());
            egui::Image::from_texture(sized)
                .corner_radius(tile_radius)
                .paint_at(ui, tile);
        }
        None => {
            ui.painter().rect_filled(tile, tile_radius, color);
            let text = if p.name.trim().is_empty() {
                host(&p.address)
            } else {
                p.name.trim()
            };
            let initial: String = text.chars().take(1).flat_map(char::to_uppercase).collect();
            ui.painter().text(
                tile.center(),
                Align2::CENTER_CENTER,
                initial,
                theme::bold(18.0),
                egui::Color32::WHITE,
            );
        }
    }
    // 右下角的色标，描一圈底色让它从图标上浮出来
    let dot = tile.right_bottom() - Vec2::new(2.0, 2.0);
    ui.painter().circle_filled(dot, 7.5, pal.surface);
    ui.painter().circle_filled(dot, 5.5, color);

    let right = if tag { 56.0 } else { 12.0 };
    let text_rect = Rect::from_min_max(
        egui::pos2(tile.right() + 12.0, rect.top() + 9.0),
        egui::pos2(rect.right() - right, rect.bottom() - 9.0),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(text_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.spacing_mut().item_spacing.y = 1.0;
    let title = match p.name.trim() {
        "" => host(&p.address).to_string(),
        name => name.to_string(),
    };
    child.add(
        egui::Label::new(RichText::new(title).font(theme::bold(14.0)).color(pal.text))
            .truncate()
            .selectable(false),
    );
    // 当前连接显示服务器上读到的主机名，其余显示 用户@地址
    let sub = match hostname {
        Some(h) if !h.is_empty() => format!("{h} · {}@{}", p.username, host(&p.address)),
        _ => format!("{}@{}", p.username, p.address),
    };
    child.add(
        egui::Label::new(RichText::new(sub).small().color(pal.muted))
            .truncate()
            .selectable(false),
    );
    if tag {
        let tag = Rect::from_center_size(
            egui::pos2(rect.right() - 30.0, rect.center().y),
            Vec2::new(44.0, 20.0),
        );
        ui.painter()
            .rect_filled(tag, CornerRadius::same(10), pal.accent.gamma_multiply(0.15));
        ui.painter().text(
            tag.center(),
            Align2::CENTER_CENTER,
            tr("当前"),
            theme::bold(12.0),
            pal.accent,
        );
    }
    response
}

pub fn show(app: &mut App, ui: &mut Ui) {
    let ctx = ui.ctx().clone();
    let App {
        session,
        profiles,
        profile_icons: icons,
        ..
    } = app;
    let Some(s) = session.as_mut() else {
        return;
    };
    if !s.switcher_open {
        return;
    }
    let pal = palette(ui);
    let hostname = s.system().map(|i| i.hostname.clone());
    let mut chosen = None;
    let mut close = false;
    let panel = egui::Panel::right("switcher")
        .resizable(false)
        .exact_size(WIDTH)
        .frame(
            Frame::new()
                .fill(pal.surface)
                .inner_margin(Margin::symmetric(14, 16)),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(tr("切换账号")).font(theme::bold(16.0)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (rect, r) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
                    if r.hovered() {
                        let radius = CornerRadius::same(theme::R_CONTROL);
                        ui.painter().rect_filled(rect, radius, pal.sunken);
                    }
                    let area = Rect::from_center_size(rect.center(), Vec2::splat(15.0));
                    icons::paint(
                        ui.painter(),
                        area,
                        Icon::Close,
                        pal.muted,
                        pal.surface,
                        false,
                    );
                    if r.on_hover_text(tr("关闭")).clicked() {
                        close = true;
                    }
                });
            });
            widgets::muted(
                ui,
                tf!(
                    "共 {} 个服务器，当前：{}@{}",
                    profiles.len(),
                    s.username,
                    s.address
                ),
            );
            ui.add_space(10.0);
            if profiles.is_empty() {
                widgets::muted(ui, tr("没有保存的服务器"));
                return;
            }
            // 默认分组在前，其余按名称排序
            let mut groups: Vec<String> = profiles.iter().map(|p| p.group.clone()).collect();
            groups.sort_by_key(|g| (g != crate::profiles::DEFAULT_GROUP, g.clone()));
            groups.dedup();
            let multi = groups.len() > 1;
            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for group in &groups {
                        if multi {
                            ui.add_space(6.0);
                            let name = if group == crate::profiles::DEFAULT_GROUP {
                                tr("默认")
                            } else {
                                group.as_str()
                            };
                            ui.label(RichText::new(name).small().color(pal.muted));
                        }
                        for (i, p) in profiles.iter().enumerate() {
                            if &p.group != group {
                                continue;
                            }
                            let current = p.address == s.address && p.username == s.username;
                            let icon = texture(icons, &ctx, p);
                            let name = hostname.as_deref().filter(|_| current);
                            let r = row(ui, p, icon.as_ref(), current, current, name)
                                .on_hover_text(format!("{}@{}", p.username, p.address));
                            if r.clicked() && !current {
                                chosen = Some(i);
                            }
                        }
                    }
                });
        });
    // 鼠标停在面板上按 Esc 关闭
    let hovering = ctx
        .pointer_hover_pos()
        .is_some_and(|at| panel.response.rect.contains(at));
    if hovering
        && s.confirm.is_none()
        && !egui::Popup::is_any_open(&ctx)
        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
    {
        close = true;
    }
    if let Some(i) = chosen {
        super::shell::request_logout(s);
        s.switch_to = Some(i);
        close = true;
    }
    if close {
        s.switcher_open = false;
    }
}
