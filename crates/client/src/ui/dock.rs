//! 右侧多标签面板的绘制。

use super::icons::{self, Icon};
use super::theme::{self, palette};
use super::{certs, database, docker, files, jobs, sites, software, storage, web, widgets, Modal};
use crate::app::{Output, Session, Slot, ToastKind};
use crate::panes::Content;
use eframe::egui::{
    self, accesskit::Role, Align, CornerRadius, Frame, Key, Layout, Margin, Modifiers, Rect,
    RichText, Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo,
};
use ops_client::i18n::tr;
use ops_client::tf;

/// 并排显示时主内容区至少保留的宽度
fn min_main(s: &Session) -> f32 {
    // 自带左栏的页面需要更宽
    let base = if super::has_side_panel(s) && s.page != super::Page::Assistant {
        720.0
    } else {
        520.0
    };
    // 表格列宽随语言放宽
    base * widgets::width_scale()
}
const MIN_DOCK: f32 = 340.0;
const TAB_TITLE: f32 = 130.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Hidden,
    /// 与主内容并排
    Side,
    /// 占满内容区
    Full,
}

pub fn mode(s: &Session, available: f32) -> Mode {
    if !s.dock.open || s.dock.panes.is_empty() {
        Mode::Hidden
    } else if s.dock.maximized || available < min_main(s) + MIN_DOCK {
        Mode::Full
    } else {
        Mode::Side
    }
}

pub fn show(s: &mut Session, ui: &mut Ui, mode: Mode) {
    let p = palette(ui);
    let frame = Frame::new().fill(p.surface);
    let rect = match mode {
        Mode::Hidden => return,
        Mode::Side => {
            let available = ui.available_width();
            let widest = available - min_main(s);
            egui::Panel::right("dock")
                .resizable(true)
                .default_size((available * 0.46).clamp(MIN_DOCK, 600.0).min(widest))
                .size_range(MIN_DOCK..=widest)
                .frame(frame)
                .show(ui, |ui| content(s, ui, mode))
                .response
                .rect
        }
        Mode::Full => {
            egui::CentralPanel::default()
                .frame(frame)
                .show(ui, |ui| content(s, ui, mode))
                .response
                .rect
        }
    };
    // 鼠标停在面板上时，Esc 关闭当前标签
    let ctx = ui.ctx();
    let hovering = ctx.pointer_hover_pos().is_some_and(|at| rect.contains(at));
    if hovering
        && s.confirm.is_none()
        && s.picker.is_none()
        && !egui::Popup::is_any_open(ctx)
        && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
    {
        s.close_pane(s.dock.active);
    }
}

fn icon_button(ui: &mut Ui, icon: Icon, label: &str) -> egui::Response {
    let p = palette(ui);
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
    if response.hovered() || response.has_focus() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(theme::R_CONTROL), p.sunken);
    }
    let area = Rect::from_center_size(rect.center(), Vec2::splat(17.0));
    icons::paint(ui.painter(), area, icon, p.muted, p.surface, false);
    response.on_hover_text(label)
}

enum TabAction {
    Select(u64),
    Close(u64),
    CloseOthers(u64),
    CloseAll,
}

fn tab(
    ui: &mut Ui,
    id: u64,
    title: &str,
    selected: bool,
    dirty: bool,
    reveal: bool,
) -> Option<TabAction> {
    let p = palette(ui);
    let mut job = egui::text::LayoutJob::single_section(
        title.to_string(),
        egui::TextFormat::simple(
            egui::FontId::proportional(13.0),
            if selected { p.text } else { p.muted },
        ),
    );
    job.wrap.max_width = TAB_TITLE;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    let dot = if dirty { 12.0 } else { 0.0 };
    let size = Vec2::new(galley.size().x + dot + 44.0, 30.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    if reveal {
        // 新选中的标签滚动到可见范围
        ui.scroll_to_rect(rect, None);
    }
    let close_rect = Rect::from_center_size(
        egui::pos2(rect.right() - 16.0, rect.center().y),
        Vec2::splat(18.0),
    );
    let body = ui.interact(rect, ui.scope_id().with(("tab", id)), Sense::click());
    let close = ui.interact(
        close_rect,
        ui.scope_id().with(("tab_close", id)),
        Sense::click(),
    );
    body.widget_info(|| WidgetInfo::selected(Role::Tab, true, selected, title));
    close.widget_info(|| WidgetInfo::labeled(Role::Button, true, tf!("关闭标签 {}", title)));
    let radius = CornerRadius::same(theme::R_BOX);
    if selected {
        ui.painter().rect(
            rect,
            radius,
            p.surface,
            Stroke::new(1.0, p.border_strong),
            StrokeKind::Inside,
        );
    } else if body.hovered() || close.hovered() {
        ui.painter().rect_filled(rect, radius, p.sunken);
    }
    let at = egui::pos2(rect.left() + 12.0, rect.center().y - galley.size().y / 2.0);
    let width = galley.size().x;
    ui.painter().galley(at, galley, p.text);
    if dirty {
        ui.painter().circle_filled(
            egui::pos2(rect.left() + 18.0 + width, rect.center().y),
            3.0,
            p.warn,
        );
    }
    if close.hovered() {
        ui.painter()
            .rect_filled(close_rect, CornerRadius::same(5), p.border);
    }
    icons::paint(
        ui.painter(),
        close_rect.shrink(3.0),
        Icon::Close,
        p.muted,
        p.surface,
        false,
    );
    let mut action = None;
    if close.clicked() || body.middle_clicked() {
        action = Some(TabAction::Close(id));
    } else if body.clicked() {
        action = Some(TabAction::Select(id));
    }
    body.on_hover_text(title).context_menu(|ui| {
        if widgets::button(ui, tr("关闭")) {
            action = Some(TabAction::Close(id));
            ui.close();
        }
        if widgets::button(ui, tr("关闭其他")) {
            action = Some(TabAction::CloseOthers(id));
            ui.close();
        }
        if widgets::button(ui, tr("关闭全部")) {
            action = Some(TabAction::CloseAll);
            ui.close();
        }
    });
    action
}

/// “+” 菜单中的常用新建操作
fn new_menu(s: &mut Session, ui: &mut Ui) {
    if widgets::button(ui, tr("新建任务")) {
        s.open_modal(Modal::Job(Box::default()));
        ui.close();
    }
    if widgets::button(ui, tr("新建数据库")) {
        s.open_modal(Modal::NewDatabase(String::new()));
        ui.close();
    }
    if widgets::button(ui, tr("运行容器")) {
        s.open_modal(Modal::RunContainer(docker::RunForm::new(String::new())));
        ui.close();
    }
    if widgets::button(ui, tr("新建站点")) {
        s.load(Slot::Certs);
        s.open_modal(Modal::NewSite(web::NewSite::new(s.web_server)));
        ui.close();
    }
    if widgets::button(ui, tr("申请证书")) {
        s.open_modal(Modal::CertIssue(certs::IssueForm::default()));
        ui.close();
    }
    ui.separator();
    if widgets::button(ui, tr("历史通知")) {
        s.open_notices();
        ui.close();
    }
}

fn tab_bar(s: &mut Session, ui: &mut Ui, mode: Mode) {
    let tabs: Vec<(u64, String, bool)> = s
        .dock
        .panes
        .iter()
        .map(|p| (p.id, p.title(), p.dirty()))
        .collect();
    let mut action = None;
    Frame::new()
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if icon_button(ui, Icon::PanelHide, tr("收起面板")).clicked() {
                        s.dock.open = false;
                    }
                    // 窗口过窄时面板固定占满，无需切换
                    if mode == Mode::Side || s.dock.maximized {
                        let (icon, label) = if s.dock.maximized {
                            (Icon::Shrink, tr("还原面板"))
                        } else {
                            (Icon::Expand, tr("展开面板"))
                        };
                        if icon_button(ui, icon, label).clicked() {
                            s.dock.maximized = !s.dock.maximized;
                        }
                    }
                    let plus = icon_button(ui, Icon::Plus, tr("新建"));
                    egui::Popup::menu(&plus).show(|ui| {
                        ui.set_min_width(120.0);
                        new_menu(s, ui);
                    });
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        egui::ScrollArea::horizontal()
                            .id_salt("dock_tabs")
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    for (id, title, dirty) in &tabs {
                                        let selected = *id == s.dock.active;
                                        let reveal = selected && s.dock.revealed != *id;
                                        if reveal {
                                            s.dock.revealed = *id;
                                        }
                                        if let Some(a) =
                                            tab(ui, *id, title, selected, *dirty, reveal)
                                        {
                                            action = Some(a);
                                        }
                                    }
                                });
                            });
                    });
                });
            });
        });
    match action {
        Some(TabAction::Select(id)) => s.dock.active = id,
        Some(TabAction::Close(id)) => s.close_pane(id),
        Some(TabAction::CloseOthers(keep)) => s.close_panes(Some(keep)),
        Some(TabAction::CloseAll) => s.close_panes(None),
        None => {}
    }
}

fn content(s: &mut Session, ui: &mut Ui, mode: Mode) {
    tab_bar(s, ui, mode);
    let line = palette(ui).border;
    ui.painter().hline(
        ui.max_rect().x_range(),
        ui.cursor().top(),
        Stroke::new(1.0, line),
    );
    let Some(index) = s.dock.panes.iter().position(|p| p.id == s.dock.active) else {
        return;
    };
    // 取出后绘制，避免与会话的可变借用冲突
    let mut pane = s.dock.panes.remove(index);
    s.pane_id = pane.id;
    s.pane_error = pane.error.take();
    let keep = Frame::new()
        .inner_margin(Margin::symmetric(16, 12))
        .show(ui, |ui| {
            // 区分各标签页的控件状态（光标、滚动位置等）
            ui.push_id(pane.id, |ui| match &mut pane.content {
                Content::Form(form) => form_view(s, ui, form),
                Content::Log(view) => {
                    jobs::log_view(s, ui, view);
                    true
                }
                Content::Output(out) => {
                    output_view(s, ui, out);
                    true
                }
                Content::Notices => {
                    notices_view(s, ui);
                    true
                }
                Content::File(editor) => {
                    files::editor(s, ui, editor);
                    true
                }
                Content::Image(view) => {
                    files::image_view(s, ui, view);
                    true
                }
                Content::Trash => {
                    files::trash_view(s, ui);
                    true
                }
                Content::Transfers => {
                    files::transfers_view(s, ui);
                    true
                }
                Content::Storage => {
                    storage::view(s, ui);
                    true
                }
                Content::Site(editor) => {
                    sites::settings(s, ui, editor);
                    true
                }
                Content::Tasks(panel) => {
                    software::tasks_view(s, ui, panel);
                    true
                }
            })
            .inner
        })
        .inner;
    pane.error = s.pane_error.take();
    let id = pane.id;
    let at = index.min(s.dock.panes.len());
    s.dock.panes.insert(at, pane);
    if !keep {
        s.close_pane(id);
    }
}

/// 返回 `false` 表示用户要求关闭
fn form_view(s: &mut Session, ui: &mut Ui, form: &mut Modal) -> bool {
    match form {
        Modal::NewSite(f) => web::new_site(s, ui, f),
        Modal::NewDatabase(f) => database::new_database(s, ui, f),
        Modal::NewDbUser(f) => database::new_user(s, ui, f),
        Modal::DbPassword(f) => database::change_password(s, ui, f),
        Modal::DbGrant(f) => database::grant(s, ui, f),
        Modal::PullImage(f) => docker::pull(s, ui, f),
        Modal::RunContainer(f) => docker::run(s, ui, f),
        Modal::CertIssue(f) => certs::issue(s, ui, f),
        Modal::CertSelfSigned(f) => certs::self_signed(s, ui, f),
        Modal::CertUpload(f) => certs::upload(s, ui, f),
        Modal::Job(f) => jobs::edit(s, ui, f),
        Modal::File(f) => files::form(s, ui, f),
        Modal::Storage(f) => storage::form(s, ui, f),
        Modal::Trigger(f) => jobs::trigger(s, ui, f),
        Modal::ClearRuns(f) => jobs::clear(s, ui, f),
        Modal::CronImport(f) => jobs::import(s, ui, f),
    }
}

pub fn pane_title(ui: &mut Ui, title: &str) {
    let text = RichText::new(title).font(theme::bold(16.0));
    ui.add(egui::Label::new(text).truncate());
}

fn output_view(s: &mut Session, ui: &mut Ui, out: &mut Output) {
    pane_title(ui, &out.title);
    let mut again = false;
    ui.horizontal_wrapped(|ui| {
        widgets::search(ui, &mut out.filter, tr("筛选行"));
        if out.refresh.is_some() {
            again = widgets::button(ui, tr("刷新"));
        }
        if widgets::button(ui, tr("复制全部")) {
            ui.ctx().copy_text(out.text.clone());
        }
    });
    ui.add_space(4.0);
    let shown = if out.filter.trim().is_empty() {
        out.text.clone()
    } else {
        out.text
            .lines()
            .filter(|l| widgets::matches(&out.filter, &[l]))
            .collect::<Vec<_>>()
            .join("\n")
    };
    super::shell::code_box(ui, &shown, tr("没有匹配的内容"));
    if again {
        if let Some(request) = out.refresh.clone() {
            s.output(out.title.clone(), request);
        }
    }
}

fn notices_view(s: &mut Session, ui: &mut Ui) {
    s.unread = 0;
    let (mut clear, mut view) = (false, None);
    ui.horizontal(|ui| {
        pane_title(ui, tr("历史通知"));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            clear = !s.notices.is_empty() && widgets::button(ui, tr("清空"));
        });
    });
    if s.notices.is_empty() {
        widgets::empty(ui, tr("还没有通知"), tr("操作结果会记录在这里。"), None);
        return;
    }
    let offset = s.job_list().map_or(0, |l| l.utc_offset);
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            // 为滚动条留出位置
            ui.set_max_width(ui.available_width() - 12.0);
            // 最新的在前
            for (i, n) in s.notices.iter().enumerate().rev() {
                ui.separator();
                let p = palette(ui);
                let color = match n.kind {
                    ToastKind::Success => p.ok,
                    ToastKind::Warning => p.warn,
                    ToastKind::Error => p.bad,
                };
                ui.horizontal(|ui| {
                    widgets::led(ui, color);
                    ui.label(RichText::new(&n.server).font(theme::bold(13.0)));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        widgets::muted(ui, super::format::short_time(n.at, offset));
                        if n.detail.is_some() && ui.small_button(tr("详情")).clicked() {
                            view = Some(i);
                        }
                    });
                });
                ui.add(egui::Label::new(RichText::new(&n.message).color(p.muted)).wrap());
            }
        });
    if let Some(n) = view.and_then(|i| s.notices.get(i)) {
        let (title, text) = (n.message.clone(), n.detail.clone().unwrap_or_default());
        s.show_detail(title, text);
    }
    if clear {
        s.clear_notices();
    }
}
