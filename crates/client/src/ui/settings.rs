//! 设置小窗口：左侧分类，右侧按“名称与说明 + 控件”逐行排列。

mod agents;
mod cli;
mod directories;
mod network;

pub use directories::{Directories, SAVE as DIRECTORIES};
use ops_client::i18n::{self, tr, Lang};
use ops_client::tf;

use super::icons::{self, Icon};
use super::theme::{self, palette};
use super::{format, picker, rail, widgets};
use crate::app::{App, Session};
use eframe::egui::{
    self, accesskit::Role, Align, Align2, CornerRadius, FontId, Frame, Key, Layout, Margin,
    Modifiers, Rect, RichText, Sense, Stroke, StrokeKind, ThemePreference, Ui, Vec2,
    ViewportBuilder, ViewportCommand, ViewportId, WidgetInfo,
};
use ops_proto::{ProxySettings, Request};

/// 修改密码请求的标识
pub const PASSWORD: &str = "account:password";
const MIN_PASSWORD: usize = 10;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    #[default]
    Account,
    General,
    Directories,
    Network,
    Agents,
    Cli,
    Shortcuts,
    About,
}

const TABS: [(Tab, &str, Icon); 8] = [
    (Tab::Account, "账号与安全", Icon::Person),
    (Tab::General, "通用", Icon::Gear),
    (Tab::Directories, "目录", Icon::Folder),
    (Tab::Network, "网络代理", Icon::Globe),
    (Tab::Agents, "AI 助手", Icon::Sparkle),
    (Tab::Cli, "命令行授权", Icon::Keyboard),
    (Tab::Shortcuts, "快捷键", Icon::Keyboard),
    (Tab::About, "关于", Icon::Info),
];

#[derive(Default)]
pub struct State {
    pub open: bool,
    /// 窗口已打开时再次点击入口，需要把它带到前面
    focus: bool,
    pub tab: Tab,
    changing: bool,
    old: String,
    new: String,
    repeat: String,
    /// 最近一次修改密码的结果
    pub result: Option<Result<String, String>>,
    /// 结果来自本机代理的保存（否则来自其他页面）
    pub result_local: bool,
    pub directories: Directories,
    pub agents: agents::Form,
    /// 本机代理的编辑内容，首次打开页面时取自当前设置
    local_proxy: Option<ProxySettings>,
}

impl State {
    pub fn show_window(&mut self) {
        self.focus = self.open;
        self.open = true;
    }

    /// 关闭窗口时清除已输入的密码
    fn close(&mut self) {
        let tab = self.tab;
        *self = State {
            tab,
            ..Default::default()
        };
    }
}

/// 需要在设置窗口之外完成的操作
#[derive(Default)]
struct Outcome {
    theme: Option<ThemePreference>,
    language: Option<Lang>,
    logout: bool,
    notices: bool,
    upgrade: bool,
    client_update: bool,
    proxy: Option<ProxySettings>,
}

const SIZE: Vec2 = Vec2::new(660.0, 540.0);

/// `picking` 时向右加宽，展开文件夹选择栏
fn viewport(picking: bool) -> ViewportBuilder {
    let extra = if picking { picker::WIDTH } else { 0.0 };
    let builder = ViewportBuilder::default()
        .with_title(tr("设置"))
        .with_inner_size(SIZE + Vec2::new(extra, 0.0))
        .with_min_inner_size([560.0 + extra, 420.0])
        .with_minimize_button(false)
        .with_maximize_button(false);
    #[cfg(target_os = "macos")]
    let builder = builder
        .with_fullsize_content_view(true)
        .with_titlebar_shown(false)
        .with_title_shown(false);
    builder
}

pub fn show(app: &mut App, ctx: &egui::Context) {
    let theme = app.theme;
    let proxy = app.proxy.clone();
    let Some(s) = app.session.as_mut() else {
        return;
    };
    if !s.views.settings.open {
        return;
    }
    let id = ViewportId::from_hash_of("settings");
    if std::mem::take(&mut s.views.settings.focus) {
        ctx.send_viewport_cmd_to(id, ViewportCommand::Focus);
    }
    let mut out = Outcome::default();
    let builder = viewport(s.picking_in_settings());
    let close = ctx.show_viewport_immediate(id, builder, |ui, _| {
        // 选择栏打开时 Esc 先关闭它
        let escape = !s.picking_in_settings()
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input_mut(|i| {
                i.consume_key(Modifiers::NONE, Key::Escape)
                    || i.consume_key(Modifiers::COMMAND, Key::W)
            });
        sidebar(s, ui);
        // 右侧栏须在中央内容之前占位
        picker::show(s, ui, true);
        content(s, ui, theme, &proxy, &mut out);
        escape || ui.input(|i| i.viewport().close_requested())
    });
    if out.logout || out.notices || out.upgrade || out.client_update {
        // 确认框与面板在主窗口中
        ctx.send_viewport_cmd_to(ViewportId::ROOT, ViewportCommand::Focus);
    }
    if out.notices {
        s.open_notices();
    }
    if out.upgrade {
        s.open_upgrade();
    }
    if out.client_update {
        s.open_client_update();
    }
    if out.logout {
        super::shell::request_logout(s);
    }
    if close || out.logout {
        if s.picking_in_settings() {
            s.picker = None;
        }
        s.views.settings.close();
    }
    if let Some(value) = out.theme {
        app.set_theme(value);
    }
    if let Some(value) = out.language {
        app.set_language(value);
    }
    if let Some(value) = out.proxy {
        app.proxy = value;
        let message = match app.commit_proxy() {
            Ok(()) => Ok(tr("已保存。之后新建的连接将使用该代理").to_string()),
            Err(e) => Err(e),
        };
        if let Some(s) = app.session.as_mut() {
            s.views.settings.result = Some(message);
            s.views.settings.result_local = true;
        }
    }
}

fn nav_item(ui: &mut Ui, icon: Icon, label: &str, selected: bool) -> bool {
    let p = palette(ui);
    let size = Vec2::new(ui.available_width(), 44.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    response.widget_info(|| WidgetInfo::selected(Role::Button, true, selected, label));
    if selected {
        ui.painter().rect_filled(rect, CornerRadius::ZERO, p.accent);
    } else if response.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::ZERO, p.rail_hover);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            CornerRadius::ZERO,
            Stroke::new(1.5, p.accent),
            StrokeKind::Inside,
        );
    }
    let color = if selected { p.on_accent } else { p.text };
    let area = Rect::from_center_size(
        egui::pos2(rect.left() + 30.0, rect.center().y),
        Vec2::splat(20.0),
    );
    icons::paint(ui.painter(), area, icon, color, p.rail, false);
    ui.painter().text(
        egui::pos2(rect.left() + 50.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(14.0),
        color,
    );
    response.clicked()
}

fn sidebar(s: &mut Session, ui: &mut Ui) {
    let fill = palette(ui).rail;
    egui::Panel::left("settings_nav")
        .exact_size(if matches!(i18n::current(), Lang::En) {
            200.0
        } else {
            176.0
        })
        .show_separator_line(false)
        .frame(Frame::new().fill(fill).inner_margin(Margin {
            top: rail::TOP + 8,
            ..Margin::ZERO
        }))
        .show(ui, |ui| {
            let whole = ui
                .max_rect()
                .expand2(Vec2::new(0.0, f32::from(rail::TOP) + 8.0));
            rail::drag_area(ui, whole, "settings_drag");
            ui.spacing_mut().item_spacing.y = 0.0;
            for (tab, label, icon) in TABS {
                if nav_item(ui, icon, tr(label), s.views.settings.tab == tab)
                    && s.views.settings.tab != tab
                {
                    s.views.settings.tab = tab;
                    s.views.settings.result = None;
                    if s.picking_in_settings() {
                        s.picker = None;
                    }
                }
            }
        });
}

fn content(
    s: &mut Session,
    ui: &mut Ui,
    theme: ThemePreference,
    proxy: &ProxySettings,
    out: &mut Outcome,
) {
    let fill = palette(ui).surface;
    egui::CentralPanel::default()
        .frame(Frame::new().fill(fill).inner_margin(Margin {
            left: 32,
            right: 20,
            top: 28,
            bottom: 12,
        }))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt(("settings", s.views.settings.tab as u8))
                .auto_shrink(false)
                .show(ui, |ui| {
                    // 为滚动条留出位置
                    ui.set_max_width(ui.available_width() - 12.0);
                    ui.spacing_mut().item_spacing.y = 0.0;
                    match s.views.settings.tab {
                        Tab::Account => account(s, ui, out),
                        Tab::General => general(s, ui, theme, out),
                        Tab::Directories => directories::show(s, ui),
                        Tab::Network => network::show(s, ui, proxy, out),
                        Tab::Agents => agents::show(s, ui),
                        Tab::Cli => cli::show(s, ui),
                        Tab::Shortcuts => shortcuts(ui),
                        Tab::About => about(s, ui, out),
                    }
                });
        });
}

fn divider(ui: &mut Ui) {
    let line = palette(ui).border;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, Stroke::new(1.0, line));
}

fn heading(ui: &mut Ui, title: &str) {
    ui.label(RichText::new(title).font(theme::bold(15.0)));
    ui.add_space(12.0);
    divider(ui);
}

/// 一行设置：左侧名称与说明，右侧控件
fn row(ui: &mut Ui, title: &str, description: &str, control: impl FnOnce(&mut Ui)) {
    ui.add_space(12.0);
    ui.horizontal(|ui| {
        ui.set_min_height(30.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            control(ui);
            ui.add_space(12.0);
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    ui.label(title);
                    if !description.is_empty() {
                        let text = RichText::new(description).small().color(palette(ui).muted);
                        ui.add(egui::Label::new(text).wrap());
                    }
                });
            });
        });
    });
    ui.add_space(12.0);
    divider(ui);
}

fn value(ui: &mut Ui, text: &str) {
    widgets::muted(ui, text);
}

fn account(s: &mut Session, ui: &mut Ui, out: &mut Outcome) {
    heading(ui, tr("账号与安全"));
    let who = tf!("{} 登录到 {}", s.username, s.address);
    row(ui, tr("当前账号"), &who, |ui| {
        if widgets::menu_danger(ui, tr("退出登录")) {
            out.logout = true;
        }
    });
    let idle = tf!("{} 分钟", s.client.idle_timeout_secs / 60);
    row(
        ui,
        tr("空闲超时"),
        tr("超过该时间没有操作，需要重新登录。"),
        |ui| value(ui, &idle),
    );
    let fingerprint = s.fingerprint.clone();
    row(
        ui,
        tr("服务器证书指纹"),
        &format::group_fingerprint(&fingerprint),
        |ui| {
            if widgets::button(ui, tr("复制")) {
                ui.ctx().copy_text(fingerprint.clone());
            }
        },
    );
    let changing = s.views.settings.changing;
    row(
        ui,
        tr("登录密码"),
        tr("修改后，该账号的其他会话立即失效。"),
        |ui| {
            if widgets::button(ui, if changing { tr("收起") } else { tr("修改") }) {
                let state = &mut s.views.settings;
                state.changing = !changing;
                state.old.clear();
                state.new.clear();
                state.repeat.clear();
                state.result = None;
            }
        },
    );
    if s.views.settings.changing {
        password(s, ui);
    }
}

fn password(s: &mut Session, ui: &mut Ui) {
    let busy = s.busy(PASSWORD);
    ui.add_space(12.0);
    ui.spacing_mut().item_spacing.y = 6.0;
    let f = &mut s.views.settings;
    widgets::password(ui, tr("当前密码"), &mut f.old, false);
    widgets::password(ui, tr("新密码（至少 10 位）"), &mut f.new, false);
    widgets::password(ui, tr("再次输入新密码"), &mut f.repeat, false);
    let problem = if f.old.is_empty() && f.new.is_empty() {
        None
    } else if f.old.is_empty() {
        Some(tr("请输入当前密码"))
    } else if f.new.chars().count() < MIN_PASSWORD {
        Some(tr("新密码至少 10 位"))
    } else if f.new != f.repeat {
        Some(tr("两次输入的新密码不一致"))
    } else {
        None
    };
    match (&f.result, problem) {
        (_, Some(p)) => {
            widgets::muted(ui, p);
        }
        (Some(Ok(message)), None) => {
            widgets::status(ui, widgets::Tone::Ok, message);
        }
        (Some(Err(message)), None) => {
            widgets::status(ui, widgets::Tone::Bad, message);
        }
        (None, None) => {}
    }
    let ready = !busy && !f.old.is_empty() && problem.is_none();
    let clicked = ui
        .horizontal(|ui| {
            let clicked = widgets::primary(ui, tr("修改密码"), ready);
            if busy {
                ui.spinner();
            }
            clicked
        })
        .inner;
    if clicked {
        let request = Request::ChangePassword {
            old: std::mem::take(&mut f.old),
            new: std::mem::take(&mut f.new),
        };
        f.repeat.clear();
        f.result = None;
        s.act(request, PASSWORD, Vec::new());
    }
}

const THEMES: [(ThemePreference, &str); 3] = [
    (ThemePreference::System, "跟随系统"),
    (ThemePreference::Light, "浅色"),
    (ThemePreference::Dark, "深色"),
];

/// 语言下拉框，选择了新语言时返回它
pub fn language_box(ui: &mut Ui, id: &str) -> Option<Lang> {
    let current = i18n::current();
    let mut chosen = None;
    egui::ComboBox::from_id_salt(id)
        .selected_text(current.name())
        .width(130.0)
        .show_ui(ui, |ui| {
            for lang in Lang::ALL {
                if ui.selectable_label(lang == current, lang.name()).clicked() && lang != current {
                    chosen = Some(lang);
                }
            }
        });
    chosen
}

fn general(s: &mut Session, ui: &mut Ui, theme: ThemePreference, out: &mut Outcome) {
    heading(ui, tr("界面与显示"));
    row(
        ui,
        tr("语言"),
        tr("服务器返回的提示信息保持原文。"),
        |ui| {
            if let Some(chosen) = language_box(ui, "settings_language") {
                out.language = Some(chosen);
            }
        },
    );
    row(
        ui,
        tr("头像"),
        tr("选择图片后自动居中裁成正方形，仅保存在本机。"),
        |ui| {
            if s.avatar.is_some() && widgets::button(ui, tr("移除")) {
                s.clear_avatar();
            }
            if widgets::button(ui, tr("选择图片…")) {
                let picked = rfd::FileDialog::new()
                    .add_filter(tr("图片"), &["png", "jpg", "jpeg", "webp", "gif", "bmp"])
                    .pick_file();
                if let Some(path) = picked {
                    s.set_avatar(&path);
                }
            }
            let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(40.0), egui::Sense::hover());
            super::rail::paint_avatar(s, ui, rect);
        },
    );
    row(ui, tr("外观"), "", |ui| {
        let current = THEMES
            .iter()
            .find(|t| t.0 == theme)
            .map_or(tr("跟随系统"), |t| tr(t.1));
        egui::ComboBox::from_id_salt("theme")
            .selected_text(current)
            .width(130.0)
            .show_ui(ui, |ui| {
                for (value, label) in THEMES {
                    if ui.selectable_label(theme == value, tr(label)).clicked() && theme != value {
                        out.theme = Some(value);
                    }
                }
            });
    });
    ui.add_space(28.0);
    heading(ui, tr("通知"));
    let description = tf!(
        "已保存 {} 条操作结果，最多保留 100 条，仅存在本机。",
        s.notices.len()
    );
    row(ui, tr("历史通知"), &description, |ui| {
        let any = !s.notices.is_empty();
        if ui.add_enabled(any, egui::Button::new(tr("清空"))).clicked() {
            s.clear_notices();
        }
        if widgets::button(ui, tr("查看")) {
            out.notices = true;
        }
    });
}

fn shortcuts(ui: &mut Ui) {
    heading(ui, tr("快捷键"));
    let key = if cfg!(target_os = "macos") {
        "Cmd+"
    } else {
        "Ctrl+"
    };
    for (what, keys) in [
        (tr("切换页面"), format!("{key}1 – {key}6")),
        (tr("刷新当前页面"), tf!("{}R 或 F5", key)),
        (tr("保存配置文件"), format!("{key}S")),
        (tr("保存并重载服务"), format!("{key}Shift+S")),
        (tr("关闭右侧面板标签"), tf!("{}W 或 Esc", key)),
        (tr("打开设置"), format!("{key},")),
    ] {
        row(ui, what, "", |ui| value(ui, &keys));
    }
}

fn about(s: &Session, ui: &mut Ui, out: &mut Outcome) {
    heading(ui, tr("关于 V8"));
    let protocol = ops_proto::PROTOCOL_VERSION.to_string();
    row(ui, tr("客户端版本"), "", |ui| {
        // 点击检查并更新客户端
        let version = ui
            .add(
                egui::Button::new(
                    RichText::new(env!("CARGO_PKG_VERSION")).color(palette(ui).muted),
                )
                .frame(false),
            )
            .on_hover_text(tr("点击检查客户端更新"))
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if version.clicked() {
            out.client_update = true;
        }
    });
    row(ui, tr("通信协议版本"), "", |ui| value(ui, &protocol));
    row(ui, tr("服务器地址"), "", |ui| value(ui, &s.address));
    if let Some(info) = s.system() {
        row(ui, tr("服务端版本"), "", |ui| {
            // 点击检查并升级服务端
            let version = ui
                .add(
                    egui::Button::new(RichText::new(&info.server_version).color(palette(ui).muted))
                        .frame(false),
                )
                .on_hover_text(tr("点击检查服务端更新"))
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if version.clicked() {
                out.upgrade = true;
            }
        });
        row(ui, tr("服务器系统"), "", |ui| value(ui, &info.os));
        row(ui, tr("内核版本"), "", |ui| value(ui, &info.kernel));
    }
}
