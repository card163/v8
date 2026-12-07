//! 左侧图标导航栏：头像、功能页，底部是历史通知与菜单。

use super::icons::{self, Icon};
use super::theme::{self, palette};
use super::widgets;
use crate::app::{Page, Session};
use eframe::egui::{
    self, accesskit::Role, Align, CornerRadius, FontId, Frame, Key, Layout, Margin, Rect, Response,
    Sense, Stroke, StrokeKind, Ui, Vec2, ViewportCommand, WidgetInfo,
};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::Service;
use std::sync::atomic::{AtomicU64, Ordering};

pub const WIDTH: f32 = 76.0;
const ITEM: Vec2 = Vec2::new(44.0, 40.0);
const ICON: f32 = 26.0;
/// macOS 隐藏标题栏后，窗口按钮悬浮在导航栏上方
pub(super) const TOP: i8 = if cfg!(target_os = "macos") { 40 } else { 16 };

pub const PAGES: [(Page, &str, Key, Icon); 10] = [
    (Page::Overview, "概览", Key::Num1, Icon::Overview),
    (Page::Web, "Web 服务", Key::Num2, Icon::Web),
    (Page::Database, "数据库", Key::Num3, Icon::Database),
    (Page::Docker, "Docker", Key::Num4, Icon::Docker),
    (Page::Certs, "SSL 证书", Key::Num5, Icon::Certificate),
    (Page::Cron, "任务调度", Key::Num6, Icon::Schedule),
    (Page::Software, "软件管理", Key::Num7, Icon::Software),
    (Page::Files, "文件", Key::Num8, Icon::Folder),
    (Page::Assistant, "AI 助手", Key::Num9, Icon::Sparkle),
    (Page::Cloud, "云安全组", Key::Num0, Icon::Cloud),
];

#[derive(Clone, Copy)]
enum Badge {
    None,
    /// 需要注意
    Dot,
    Count(usize),
}

/// 图标间距：窗口较矮时收紧，避免底部按钮盖住功能图标
fn spacing(height: f32) -> f32 {
    const AVATAR: f32 = 42.0 + 6.0;
    // 功能页之外还有底部的通知与菜单
    let buttons = PAGES.len() + 2;
    let fixed = AVATAR + ITEM.y * buttons as f32;
    ((height - fixed) / (buttons + 2) as f32).clamp(0.0, 12.0)
}

/// 让一块区域可以拖动窗口，双击切换最大化。须在其上的控件之前调用。
pub fn drag_area(ui: &mut Ui, area: Rect, id: &str) {
    // 最大化动画期间窗口尺寸连续变化、每帧都要重新布局；
    // 期间忽略重复的双击与拖动，避免指令叠加造成卡顿和界面错乱
    const COOLDOWN: f64 = 0.9;
    // 双击的两次按下间隔内，手抖产生的拖动不应触发窗口拖动
    const DOUBLE_CLICK: f64 = 0.5;
    let response = ui.interact(area, egui::Id::unique(id), Sense::click_and_drag());
    // 记录上次切换与点击的时间（f64 位模式存入原子量）
    static TOGGLED: AtomicU64 = AtomicU64::new(0);
    static CLICKED: AtomicU64 = AtomicU64::new(0);
    let now = ui.input(|i| i.time);
    let age = |cell: &AtomicU64| now - f64::from_bits(cell.load(Ordering::Relaxed));
    let ctx = ui.ctx().clone();
    let animating = age(&TOGGLED) < COOLDOWN;
    if response.double_clicked() {
        if !animating {
            let maximized = ui.input(|i| i.viewport().maximized.unwrap_or(false));
            ctx.send_viewport_cmd(ViewportCommand::Maximized(!maximized));
            TOGGLED.store(now.to_bits(), Ordering::Relaxed);
        }
    } else if response.drag_started() {
        if !animating && age(&CLICKED) > DOUBLE_CLICK {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
    } else if response.clicked() {
        CLICKED.store(now.to_bits(), Ordering::Relaxed);
    }
}

fn badge(ui: &Ui, button: Rect, badge: Badge) {
    let p = palette(ui);
    let corner = button.right_top() + Vec2::new(-8.0, 8.0);
    match badge {
        Badge::None => {}
        Badge::Dot => {
            ui.painter().circle_filled(corner, 6.0, p.rail);
            ui.painter().circle_filled(corner, 4.5, p.bad_solid);
        }
        Badge::Count(n) => {
            let text = if n > 99 {
                "99+".to_string()
            } else {
                n.to_string()
            };
            let galley =
                ui.painter()
                    .layout_no_wrap(text, FontId::proportional(10.5), egui::Color32::WHITE);
            let size = Vec2::new((galley.size().x + 8.0).max(16.0), 16.0);
            let area = Rect::from_center_size(corner, size);
            ui.painter()
                .rect_filled(area.expand(1.5), CornerRadius::same(10), p.rail);
            ui.painter()
                .rect_filled(area, CornerRadius::same(8), p.bad_solid);
            ui.painter().galley(
                area.center() - galley.size() / 2.0,
                galley,
                egui::Color32::WHITE,
            );
        }
    }
}

fn item(ui: &mut Ui, icon: Icon, label: &str, hint: &str, selected: bool, mark: Badge) -> Response {
    let p = palette(ui);
    let (rect, response) = ui.allocate_exact_size(ITEM, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::Button, true, selected, label));
    let hovered = response.hovered();
    if hovered {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(theme::R_BOX), p.rail_hover);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(theme::R_BOX),
            Stroke::new(1.5, p.accent),
            StrokeKind::Inside,
        );
    }
    let color = if selected {
        p.accent
    } else if hovered {
        p.text
    } else {
        p.muted
    };
    let hole = if hovered { p.rail_hover } else { p.rail };
    let area = Rect::from_center_size(rect.center(), Vec2::splat(ICON));
    // 铃铛与菜单只有线条样式
    let filled = selected && !matches!(icon, Icon::Bell | Icon::Menu | Icon::Sparkle | Icon::Cloud);
    icons::paint(ui.painter(), area, icon, color, hole, filled);
    badge(ui, rect, mark);
    response.on_hover_text(hint)
}

/// 服务页面的状态说明，以及是否需要提醒
fn service_state(s: &Session, page: Page) -> Option<(&'static str, bool)> {
    let services: &[Service] = match page {
        Page::Web => &[Service::Nginx, Service::Caddy],
        Page::Database => &[Service::Mysql],
        Page::Docker => &[Service::Docker],
        _ => return None,
    };
    s.system()?;
    let found: Vec<_> = services
        .iter()
        .filter_map(|v| s.service(*v))
        .filter(|st| st.installed)
        .collect();
    Some(if found.iter().any(|st| st.active) {
        (tr("运行中"), false)
    } else if found.iter().any(|st| st.unit.is_some()) {
        (tr("已停止"), true)
    } else if found.is_empty() {
        (tr("未安装"), false)
    } else {
        (tr("状态未知"), false)
    })
}

/// 在 `rect` 中绘制账户头像：设置了图片就显示图片，否则是用户名首字母
pub fn paint_avatar(s: &mut Session, ui: &Ui, rect: Rect) {
    let radius = CornerRadius::same(theme::R_BOX);
    if let Some(texture) = s.avatar_texture(ui.ctx()) {
        let sized = egui::load::SizedTexture::new(texture.id(), rect.size());
        egui::Image::from_texture(sized)
            .corner_radius(radius)
            .paint_at(ui, rect);
        return;
    }
    super::switcher::paint_initial(ui, rect, &s.name, &s.address, s.color);
}

/// 账户头像按钮，点击进入账户设置
fn avatar(s: &mut Session, ui: &mut Ui) -> bool {
    let p = palette(ui);
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(42.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, tr("账户")));
    paint_avatar(s, ui, rect);
    if s.views.settings.open || response.has_focus() {
        ui.painter().rect_stroke(
            rect.expand(3.0),
            CornerRadius::same(theme::R_BOX + 3),
            Stroke::new(2.0, p.accent),
            StrokeKind::Inside,
        );
    }
    response
        .on_hover_text(tf!("{}@{}\n账户与设置", s.username, s.address))
        .clicked()
}

/// 菜单中选择的操作
pub enum Choice {
    Page(Page),
    Settings,
    Refresh,
    Logout,
}

/// `cloud_alert`：云安全组的 IP 守护发现有安全组未放行本机公网 IP
pub fn show(s: &mut Session, ui: &mut Ui, cloud_alert: bool) -> Option<Choice> {
    let p = palette(ui);
    let mut choice = None;
    egui::Panel::left("rail")
        .exact_size(WIDTH)
        .show_separator_line(true)
        .frame(Frame::new().fill(p.rail).inner_margin(Margin {
            left: 0,
            right: 0,
            top: TOP,
            bottom: 12,
        }))
        .show(ui, |ui| {
            let whole = ui.max_rect().expand2(Vec2::new(0.0, f32::from(TOP)));
            drag_area(ui, whole, "rail_drag");
            let gap = spacing(ui.available_height());
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = gap;
                if avatar(s, ui) {
                    choice = Some(Choice::Settings);
                }
                ui.add_space(6.0);
                let expiring = s.certs().iter().filter(|c| c.days_left < 30).count();
                let failing = s.job_list().map_or(0, |l| {
                    l.jobs
                        .iter()
                        .filter(|v| super::overview::failing(v))
                        .count()
                });
                let key = if cfg!(target_os = "macos") {
                    "Cmd"
                } else {
                    "Ctrl"
                };
                for (index, (page, title, _, icon)) in PAGES.into_iter().enumerate() {
                    let title = tr(title);
                    let mut hint = tf!("{}（{}+{}）", title, key, (index + 1) % 10);
                    let mut mark = Badge::None;
                    if let Some((state, attention)) = service_state(s, page) {
                        hint.push_str(&format!("\n{state}"));
                        if attention {
                            mark = Badge::Dot;
                        }
                    }
                    if page == Page::Certs && expiring > 0 {
                        hint.push_str(&tf!("\n{} 张证书即将到期", expiring));
                        mark = Badge::Count(expiring);
                    }
                    if page == Page::Cloud && cloud_alert {
                        hint.push_str(tr("\n公网 IP 未放行 22 端口"));
                        mark = Badge::Dot;
                    }
                    if page == Page::Cron && failing > 0 {
                        hint.push_str(&tf!("\n{} 个任务最近一次执行失败", failing));
                        mark = Badge::Count(failing);
                    }
                    let installing = s.pending_tasks();
                    if page == Page::Software && installing > 0 {
                        hint.push_str(&tf!("\n{} 个任务进行中", installing));
                        mark = Badge::Count(installing);
                    }
                    let moving = s.transfers.pending();
                    if page == Page::Files && moving > 0 {
                        hint.push_str(&tf!("\n{} 个传输进行中", moving));
                        mark = Badge::Count(moving);
                    }
                    if item(ui, icon, title, &hint, s.page == page, mark).clicked() {
                        choice = Some(Choice::Page(page));
                    }
                }
                ui.with_layout(Layout::bottom_up(Align::Center), |ui| {
                    let menu = item(ui, Icon::Menu, tr("菜单"), tr("菜单"), false, Badge::None);
                    egui::Popup::menu(&menu).show(|ui| {
                        ui.set_min_width(130.0);
                        if widgets::button(ui, tr("账户与设置")) {
                            choice = Some(Choice::Settings);
                        }
                        if widgets::button(ui, tr("刷新当前页面")) {
                            choice = Some(Choice::Refresh);
                        }
                        ui.separator();
                        if widgets::menu_danger(ui, tr("退出登录")) {
                            choice = Some(Choice::Logout);
                        }
                    });
                    let (hint, mark) = match s.unread {
                        0 => (tr("历史通知").to_string(), Badge::None),
                        n => (tf!("历史通知（{} 条未读）", n), Badge::Count(n)),
                    };
                    let showing = s
                        .dock
                        .visible()
                        .is_some_and(|p| matches!(p.content, crate::panes::Content::Notices));
                    if item(ui, Icon::Bell, tr("历史通知"), &hint, showing, mark).clicked() {
                        s.open_notices();
                    }
                });
            });
        });
    choice
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rail_fits_short_windows() {
        let used = |height: f32| {
            let gap = spacing(height);
            48.0 + ITEM.y * (PAGES.len() + 2) as f32 + gap * (PAGES.len() + 4) as f32
        };
        assert_eq!(spacing(900.0), 12.0);
        // 最小窗口高度减去导航栏上下留白
        for height in [620.0 - f32::from(TOP) - 12.0, 700.0, 900.0] {
            assert!(used(height) <= height, "{height}: {}", used(height));
        }
    }
}
