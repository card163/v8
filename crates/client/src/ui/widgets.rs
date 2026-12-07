//! 通用界面组件。

use super::theme::{self, palette};
use crate::app::{Session, Slot};
use eframe::egui::{
    self, accesskit::Role, Align, Align2, Color32, CornerRadius, Frame, Layout, Margin, Response,
    RichText, Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo,
};
use egui_extras::{Column, TableBuilder};
use ops_client::i18n::tr;
use ops_client::i18n::{self, Lang};

const ROW_HEIGHT: f32 = 38.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Warn,
    Bad,
    Idle,
}

impl Tone {
    pub fn color(self, ui: &Ui) -> Color32 {
        let p = palette(ui);
        match self {
            Tone::Ok => p.ok,
            Tone::Warn => p.warn,
            Tone::Bad => p.bad,
            Tone::Idle => p.muted,
        }
    }
}

/// 状态指示灯。颜色之外总是配有文字说明。
pub fn led(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), 6.0, color.gamma_multiply(0.22));
    ui.painter().circle_filled(rect.center(), 3.5, color);
}

pub fn status(ui: &mut Ui, tone: Tone, text: &str) {
    let color = tone.color(ui);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        led(ui, color);
        ui.label(RichText::new(text).color(color));
    });
}

pub fn chip(ui: &mut Ui, tone: Tone, text: impl Into<String>) -> Response {
    let color = tone.color(ui);
    // 按文字实际大小绘制，避免在表格单元格中被纵向拉伸
    let font = egui::FontId::proportional(12.0);
    let galley = ui.painter().layout_no_wrap(text.into(), font, color);
    let size = galley.size() + Vec2::new(16.0, 6.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(10), color.gamma_multiply(0.14));
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley.clone(), color);
    response.widget_info(|| WidgetInfo::labeled(Role::Label, true, galley.text()));
    response
}

pub fn muted(ui: &mut Ui, text: impl Into<String>) -> Response {
    let color = palette(ui).muted;
    ui.label(RichText::new(text.into()).color(color))
}

pub fn section(ui: &mut Ui, title: &str) {
    ui.label(RichText::new(title).font(theme::bold(15.0)));
}

/// 页面主要操作，每个区域最多一个
pub fn primary(ui: &mut Ui, text: &str, enabled: bool) -> bool {
    let p = palette(ui);
    let label = RichText::new(text)
        .font(theme::bold(13.5))
        .color(p.on_accent);
    let button = egui::Button::new(label).fill(p.accent).stroke(Stroke::NONE);
    ui.add_enabled(enabled, button).clicked()
}

pub fn danger(ui: &mut Ui, text: &str, enabled: bool) -> bool {
    let p = palette(ui);
    let button = egui::Button::new(RichText::new(text).color(p.surface))
        .fill(p.bad)
        .stroke(Stroke::NONE);
    ui.add_enabled(enabled, button).clicked()
}

pub fn button(ui: &mut Ui, text: &str) -> bool {
    ui.button(text).clicked()
}

/// 菜单中的危险项
pub fn menu_danger(ui: &mut Ui, text: &str) -> bool {
    let color = palette(ui).bad;
    ui.button(RichText::new(text).color(color)).clicked()
}

/// 页面标题行，`actions` 靠右排列（先添加的在最右侧）
pub fn header(ui: &mut Ui, title: &str, actions: impl FnOnce(&mut Ui)) {
    // 文字较长的语言在窄页面上让按钮另起一行，避免盖住标题
    if width_scale() > 1.0 && ui.available_width() < 760.0 {
        ui.heading(title);
        ui.horizontal_wrapped(actions);
    } else {
        ui.horizontal(|ui| {
            ui.set_min_height(32.0);
            ui.heading(title);
            ui.with_layout(Layout::right_to_left(Align::Center), actions);
        });
    }
    ui.add_space(4.0);
}

/// 内容卡片
pub fn card<R>(ui: &mut Ui, content: impl FnOnce(&mut Ui) -> R) -> R {
    card_response(ui, content).inner
}

pub fn card_response<R>(ui: &mut Ui, content: impl FnOnce(&mut Ui) -> R) -> egui::InnerResponse<R> {
    let p = palette(ui);
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(theme::R_BOX))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            content(ui)
        })
}

pub struct Segment<'a, T> {
    pub value: T,
    pub label: &'a str,
}

impl<'a, T> Segment<'a, T> {
    pub fn new(value: T, label: &'a str) -> Self {
        Segment { value, label }
    }
}

/// 分段切换控件。返回被点击且不同于当前值的项。
pub fn segments<T: Copy + PartialEq>(ui: &mut Ui, current: T, items: &[Segment<T>]) -> Option<T> {
    const HEIGHT: f32 = 30.0;
    let p = palette(ui);
    let layouts: Vec<_> = items
        .iter()
        .map(|item| {
            let selected = item.value == current;
            let font = if selected {
                theme::bold(13.5)
            } else {
                egui::FontId::proportional(13.5)
            };
            let color = if selected { p.accent } else { p.text };
            let label = ui
                .painter()
                .layout_no_wrap(item.label.to_string(), font, color);
            let width = label.size().x + 26.0;
            (label, width)
        })
        .collect();
    let total: f32 = layouts.iter().map(|l| l.1).sum();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total, HEIGHT), Sense::hover());
    let radius = CornerRadius::same(theme::R_CONTROL);
    ui.painter().rect_filled(rect, radius, p.surface);
    let mut chosen = None;
    let mut x = rect.left();
    for (index, (item, (label, width))) in items.iter().zip(layouts).enumerate() {
        let cell = egui::Rect::from_min_size(egui::pos2(x, rect.top()), Vec2::new(width, HEIGHT));
        x += width;
        let id = ui.scope_id().with(("segment", item.label, index));
        let response = ui.interact(cell, id, Sense::click());
        let selected = item.value == current;
        response.widget_info(|| WidgetInfo::selected(Role::Button, true, selected, item.label));
        let corner = |on: bool| if on { theme::R_CONTROL } else { 0 };
        let (first, last) = (index == 0, index + 1 == items.len());
        let shape = CornerRadius {
            nw: corner(first),
            sw: corner(first),
            ne: corner(last),
            se: corner(last),
        };
        if selected {
            ui.painter().rect_filled(cell, shape, p.tint);
        } else if response.hovered() {
            ui.painter().rect_filled(cell, shape, p.sunken);
        }
        if !first {
            ui.painter().vline(
                cell.left(),
                cell.y_range(),
                Stroke::new(1.0, p.border_strong),
            );
        }
        if response.has_focus() {
            ui.painter().rect_stroke(
                cell.shrink(1.0),
                shape,
                Stroke::new(1.5, p.accent),
                StrokeKind::Inside,
            );
        }
        let at = egui::pos2(cell.left() + 13.0, cell.center().y - label.size().y / 2.0);
        ui.painter().galley(at, label, p.text);
        if response.clicked() && !selected {
            chosen = Some(item.value);
        }
    }
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, p.border_strong),
        StrokeKind::Inside,
    );
    chosen
}

/// 页面内的分段页签
pub fn tabs<T: Copy + PartialEq>(ui: &mut Ui, current: &mut T, items: &[(T, &str)]) -> bool {
    let items: Vec<Segment<T>> = items.iter().map(|(v, l)| Segment::new(*v, l)).collect();
    let chosen = segments(ui, *current, &items);
    ui.add_space(6.0);
    if let Some(value) = chosen {
        *current = value;
    }
    chosen.is_some()
}

/// 主从布局左栏的列表项：名称、说明，右侧可放指示灯。选中时浅色底加左侧色条。
pub fn list_item(
    ui: &mut Ui,
    title: &str,
    meta: &str,
    selected: bool,
    lamp: Option<Color32>,
    trailing: f32,
) -> (Response, egui::Rect) {
    let p = palette(ui);
    let height = if meta.is_empty() { 40.0 } else { 54.0 };
    let size = Vec2::new(ui.available_width(), height);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    // 右侧留给开关等控件
    let click = rect.with_max_x(rect.right() - trailing);
    let response = ui.interact(
        click,
        ui.scope_id().with(("item", title, meta)),
        Sense::click(),
    );
    response.widget_info(|| WidgetInfo::selected(Role::Button, true, selected, title));
    if selected {
        ui.painter().rect_filled(rect, CornerRadius::ZERO, p.tint);
        let bar = rect.with_max_x(rect.left() + 3.0);
        ui.painter().rect_filled(bar, CornerRadius::ZERO, p.accent);
    } else if response.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::ZERO, p.sunken);
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect.shrink(1.0),
            CornerRadius::ZERO,
            Stroke::new(1.5, p.accent),
            StrokeKind::Inside,
        );
    }
    ui.painter()
        .hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, p.border));
    let reserved = trailing + if lamp.is_some() { 24.0 } else { 0.0 };
    let text = egui::Rect::from_min_max(
        rect.min + Vec2::new(16.0, if meta.is_empty() { 10.0 } else { 8.0 }),
        rect.max - Vec2::new(12.0 + reserved, 4.0),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(text)
            .layout(Layout::top_down(Align::Min)),
    );
    child.spacing_mut().item_spacing.y = 1.0;
    let name = RichText::new(title).font(theme::bold(14.0)).color(p.text);
    child.add(egui::Label::new(name).truncate().selectable(false));
    if !meta.is_empty() {
        let meta = RichText::new(meta).small().color(p.muted);
        child.add(egui::Label::new(meta).truncate().selectable(false));
    }
    if let Some(color) = lamp {
        let center = egui::pos2(rect.right() - trailing - 16.0, rect.center().y);
        ui.painter()
            .circle_filled(center, 6.5, color.gamma_multiply(0.2));
        ui.painter().circle_filled(center, 3.8, color);
    }
    (response, rect)
}

/// 主从布局的左栏
pub fn side_panel<R>(ui: &mut Ui, id: &str, content: impl FnOnce(&mut Ui) -> R) -> R {
    let p = palette(ui);
    egui::Panel::left(egui::Id::unique(id))
        .default_size(264.0)
        .size_range(220.0..=420.0)
        .show_separator_line(true)
        .frame(Frame::new().fill(p.surface))
        .show(ui, content)
        .inner
}

/// 左栏标题行与搜索框
pub fn side_head(
    ui: &mut Ui,
    title: &str,
    count: usize,
    action: &str,
    filter: &mut String,
    hint: &str,
) -> bool {
    let p = palette(ui);
    let mut clicked = false;
    Frame::new()
        .inner_margin(Margin {
            left: 16,
            right: 16,
            top: 12,
            bottom: 10,
        })
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(title).font(theme::bold(14.0)));
                ui.label(RichText::new(count.to_string()).color(p.muted));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    clicked = ui.small_button(action).clicked();
                });
            });
            ui.add(
                egui::TextEdit::singleline(filter)
                    .hint_text(hint.to_string())
                    .margin(Margin::symmetric(10, 6))
                    .desired_width(f32::INFINITY),
            );
        });
    ui.painter().hline(
        ui.max_rect().x_range(),
        ui.cursor().top(),
        Stroke::new(1.0, p.border),
    );
    clicked
}

/// 带内边距的主内容区
pub fn main_area<R>(ui: &mut Ui, content: impl FnOnce(&mut Ui) -> R) -> R {
    let fill = palette(ui).bg;
    main_area_on(ui, fill, content)
}

/// 与 [`main_area`] 相同，底色由调用方指定
pub fn main_area_on<R>(ui: &mut Ui, fill: egui::Color32, content: impl FnOnce(&mut Ui) -> R) -> R {
    egui::CentralPanel::default()
        .frame(
            Frame::new()
                .fill(fill)
                .inner_margin(Margin::symmetric(24, 18)),
        )
        .show(ui, content)
        .inner
}

/// 开关。`label` 供读屏软件与悬停提示使用。
pub fn toggle(ui: &mut Ui, on: bool, label: &str, enabled: bool) -> bool {
    let p = palette(ui);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(34.0, 20.0), sense);
    response.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, on, label));
    let fill = if on { p.accent } else { p.sunken };
    let fill = if enabled {
        fill
    } else {
        fill.gamma_multiply(0.5)
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(10),
        fill,
        Stroke::new(1.0, if on { p.accent } else { p.border }),
        StrokeKind::Inside,
    );
    let x = if on {
        rect.right() - 10.0
    } else {
        rect.left() + 10.0
    };
    let knob = if on { p.on_accent } else { p.muted };
    painter.circle_filled(egui::pos2(x, rect.center().y), 6.5, knob);
    if response.has_focus() {
        painter.rect_stroke(
            rect.expand(2.0),
            CornerRadius::same(12),
            Stroke::new(1.5, p.accent),
            StrokeKind::Outside,
        );
    }
    response.on_hover_text(label).clicked()
}

/// 居中的空状态，返回操作按钮是否被点击
pub fn empty(ui: &mut Ui, title: &str, body: &str, action: Option<&str>) -> bool {
    let mut clicked = false;
    ui.vertical_centered(|ui| {
        ui.add_space(56.0);
        ui.label(RichText::new(title).font(theme::bold(17.0)));
        if !body.is_empty() {
            muted(ui, body);
        }
        if let Some(text) = action {
            ui.add_space(8.0);
            clicked = primary(ui, text, true);
        }
    });
    clicked
}

/// 数据尚不可用时显示加载中或错误原因。返回 `true` 表示已显示占位内容。
pub fn pending(s: &mut Session, ui: &mut Ui, slot: Slot) -> bool {
    if s.data.contains_key(&slot) {
        return false;
    }
    if let Some(error) = s.errors.get(&slot).cloned() {
        if empty(ui, tr("读取失败"), &error, Some(tr("重新读取"))) {
            s.reload(slot);
        }
    } else {
        ui.vertical_centered(|ui| {
            ui.add_space(56.0);
            ui.spinner();
            muted(ui, tr("正在读取…"));
        });
        s.load(slot);
    }
    true
}

pub fn search(ui: &mut Ui, value: &mut String, hint: &str) {
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint.to_string())
            .margin(Margin::symmetric(8, 5))
            .desired_width(220.0),
    );
}

/// 不区分大小写地匹配任一单元格
pub fn matches<S: AsRef<str>>(filter: &str, cells: &[S]) -> bool {
    let needle = filter.trim().to_lowercase();
    needle.is_empty()
        || cells
            .iter()
            .any(|c| c.as_ref().to_lowercase().contains(&needle))
}

/// 单元格文字：过长时截断，悬停查看全文
pub fn cell(ui: &mut Ui, text: &str) {
    // 被截断的文字，egui 会自动在悬停时显示全文
    ui.add(egui::Label::new(text).truncate());
}

pub fn cell_mono(ui: &mut Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).monospace()).truncate());
}

/// 数据表。最后一列通常是操作列。
pub fn table(
    ui: &mut Ui,
    id: &str,
    columns: &[(&str, Column)],
    rows: usize,
    cell: impl FnMut(&mut Ui, usize, usize),
) {
    table_with(ui, id, columns, rows, true, cell);
}

/// 固定列宽按语言放宽：中文以外的按钮和表头文字更长
pub fn exact(width: f32) -> Column {
    Column::exact((width * width_scale()).round())
}

pub fn width_scale() -> f32 {
    match i18n::current() {
        Lang::Hans | Lang::Hant => 1.0,
        Lang::Ko => 1.1,
        Lang::Ja => 1.2,
        Lang::En => 1.25,
    }
}

/// 宽度是否够显示表格的全部列
pub fn wide(ui: &Ui, threshold: f32) -> bool {
    ui.available_width() > threshold * width_scale()
}

/// `scroll` 为 `false` 时表格完整展开，用于嵌在可滚动页面中
pub fn table_with(
    ui: &mut Ui,
    id: &str,
    columns: &[(&str, Column)],
    rows: usize,
    scroll: bool,
    mut cell: impl FnMut(&mut Ui, usize, usize),
) {
    let p = palette(ui);
    const GAP: f32 = 14.0;
    let selected_key = egui::Id::NULL.with(("table_selected", id));
    let hot_key = egui::Id::NULL.with(("table_hot_row", id));
    // 调用方用 `table_selected` 指定过选中行（含“无选中”）时以它为准
    let explicit: Option<Option<usize>> = ui.data_mut(|d| d.get_temp(selected_key));
    let selected: Option<usize> = explicit.flatten();
    // 最近点击过的行：没有调用方指定选中行时保持高亮。行数变了（数据刷新、换了目录）就失效。
    let clicked_key = egui::Id::NULL.with(("table_clicked", id));
    let clicked: Option<usize> = ui
        .data_mut(|d| d.get_temp::<(usize, usize)>(clicked_key))
        .filter(|(_, count)| *count == rows && explicit.is_none())
        .map(|(row, _)| row);
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(theme::R_BOX))
        .inner_margin(Margin {
            left: 12,
            right: 12,
            top: 1,
            bottom: 4,
        })
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(GAP, 0.0);
            let table_x = ui.max_rect().x_range();
            let mut builder = TableBuilder::new(ui)
                .id_salt(id)
                .sense(Sense::hover())
                .vscroll(scroll)
                .auto_shrink([false, true])
                .cell_layout(Layout::left_to_right(Align::Center));
            for (_, c) in columns {
                // 不裁剪时，表格库会把列用过的最大宽度当作最小宽度：靠右排列的操作列
                // 总是占满整列，窗口放大后就再也缩不回去
                builder = builder.column(c.clip(true));
            }
            builder
                .header(32.0, |mut row| {
                    for (title, _) in columns {
                        row.col(|ui| {
                            let area = ui.max_rect().expand2(Vec2::new(GAP / 2.0 + 5.0, 0.0));
                            let backdrop = across_gaps(ui);
                            backdrop.rect_filled(area, CornerRadius::ZERO, p.sunken);
                            backdrop.hline(
                                area.x_range(),
                                area.bottom() - 0.5,
                                Stroke::new(1.0, p.border),
                            );
                            // 标题盖在底色之上
                            ui.label(RichText::new(*title).small().color(p.muted));
                        });
                    }
                })
                .body(|body| {
                    body.rows(ROW_HEIGHT, rows, |mut row| {
                        let i = row.index();
                        for c in 0..columns.len() {
                            row.col(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                // 鼠标经过的行：改变底色，并显示操作按钮
                                let cell_rect = ui.max_rect();
                                let over = ui.input(|x| x.pointer.hover_pos()).is_some_and(|pos| {
                                    pos.y >= cell_rect.top()
                                        && pos.y < cell_rect.bottom()
                                        && table_x.contains(pos.x)
                                        && ui.clip_rect().y_range().contains(pos.y)
                                        && ui.ctx().layer_id_at(pos) == Some(ui.layer_id())
                                });
                                if over {
                                    ui.data_mut(|d| d.insert_temp(hot_key, i));
                                    if ui.input(|x| x.pointer.primary_clicked()) {
                                        ui.data_mut(|d| d.insert_temp(clicked_key, (i, rows)));
                                        ui.ctx().request_repaint();
                                    }
                                }
                                // 正在展开菜单时，菜单所属的行保持高亮
                                let sticky = egui::Popup::is_any_open(ui.ctx())
                                    && ui.data_mut(|d| d.get_temp::<usize>(hot_key)) == Some(i);
                                let hot = over || sticky;
                                ui.data_mut(|d| d.insert_temp(ROW_HOT, hot));
                                let shade = if selected.or(clicked) == Some(i) {
                                    Some(p.tint)
                                } else {
                                    hot.then_some(p.sunken)
                                };
                                if let Some(color) = shade {
                                    let area = cell_rect.expand2(Vec2::new(GAP / 2.0 + 0.5, 0.0));
                                    across_gaps(ui).rect_filled(area, CornerRadius::ZERO, color);
                                }
                                if i + 1 < rows {
                                    let area =
                                        ui.max_rect().expand2(Vec2::new(GAP / 2.0 + 0.5, 0.0));
                                    across_gaps(ui).hline(
                                        area.x_range(),
                                        area.bottom() - 0.5,
                                        Stroke::new(1.0, p.border),
                                    );
                                }
                                cell(ui, i, c);
                            });
                        }
                    });
                });
        });
}

const ROW_HOT: egui::Id = egui::Id::NULL;

/// 标出下一次绘制的表格里被选中的行（整行改变底色）
pub fn table_selected(ui: &Ui, id: &str, row: Option<usize>) {
    ui.data_mut(|d| d.insert_temp(egui::Id::NULL.with(("table_selected", id)), row));
}

/// 当前单元格所在的行是否被鼠标经过。操作按钮只在这时显示；表格之外总是 `true`。
pub fn row_hot(ui: &Ui) -> bool {
    ui.data_mut(|d| d.get_temp::<bool>(ROW_HOT)).unwrap_or(true)
}

/// 裁剪范围向左右放宽的画笔，用于铺满单元格之间的间隙
fn across_gaps(ui: &Ui) -> egui::Painter {
    let mut painter = ui.painter().clone();
    painter.set_clip_rect(ui.clip_rect().expand2(Vec2::new(14.0, 0.0)));
    painter
}

/// 带标签的单行输入框
pub fn field(ui: &mut Ui, label: &str, value: &mut String, hint: &str) -> Response {
    ui.label(label);
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(hint.to_string())
            .margin(Margin::symmetric(8, 6))
            .desired_width(f32::INFINITY),
    )
}

pub fn password(ui: &mut Ui, label: &str, value: &mut String, reveal: bool) -> Response {
    ui.label(label);
    let response = ui.add(
        egui::TextEdit::singleline(value)
            .password(!reveal)
            .margin(Margin::symmetric(8, 6))
            .desired_width(f32::INFINITY),
    );
    if response.has_focus() {
        crate::ime::password_focused(ui.ctx());
    }
    response
}

pub fn area(ui: &mut Ui, label: &str, value: &mut String, hint: &str, rows: usize) {
    ui.label(label);
    egui::ScrollArea::vertical()
        .id_salt(label)
        .max_height(rows as f32 * 18.0 + 12.0)
        .show(ui, |ui| {
            ui.add(
                egui::TextEdit::multiline(value)
                    .hint_text(hint.to_string())
                    .font(egui::TextStyle::Monospace)
                    .margin(Margin::symmetric(8, 6))
                    .desired_rows(rows)
                    .desired_width(f32::INFINITY),
            );
        });
}

#[derive(PartialEq, Eq)]
pub enum DialogResult {
    Open,
    Submit,
    Close,
}

pub struct DialogSpec<'a> {
    pub title: &'a str,
    pub verb: &'a str,
    /// 提交后等待服务器返回
    pub busy: bool,
    /// 尚不能提交的原因
    pub blocked: Option<&'a str>,
    /// 服务器返回的错误
    pub error: Option<&'a str>,
}

/// 面板中的表单：标题在上，内容可滚动，错误与按钮固定在底部。
pub fn dialog(ui: &mut Ui, spec: DialogSpec, content: impl FnOnce(&mut Ui)) -> DialogResult {
    let mut result = DialogResult::Open;
    let p = palette(ui);
    super::dock::pane_title(ui, spec.title);
    ui.add_space(4.0);
    egui::Panel::bottom(ui.scope_id().with("form_footer"))
        .show_separator_line(true)
        .frame(Frame::new().inner_margin(Margin {
            top: 8,
            ..Margin::ZERO
        }))
        .show(ui, |ui| {
            if let Some(error) = spec.error {
                ui.add(egui::Label::new(RichText::new(error).color(p.bad)).wrap());
            } else {
                // 始终占一行，避免提示出现或消失时按钮上下跳动
                muted(ui, spec.blocked.unwrap_or(" "));
            }
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary(ui, spec.verb, !spec.busy && spec.blocked.is_none()) {
                        result = DialogResult::Submit;
                    }
                    if button(ui, tr("取消")) {
                        result = DialogResult::Close;
                    }
                    if spec.busy {
                        ui.spinner();
                    }
                });
            });
        });
    egui::CentralPanel::default()
        .frame(Frame::NONE)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    // 为滚动条留出位置
                    ui.set_max_width(ui.available_width() - 12.0);
                    content(ui);
                });
        });
    result
}

/// 右下角的浮动层位置
pub fn bottom_right(id: &str) -> egui::Area {
    egui::Area::new(egui::Id::unique(id))
        .anchor(Align2::RIGHT_BOTTOM, [-16.0, -44.0])
        .order(egui::Order::Foreground)
}

/// 软件标志：绿底白色 V，与应用图标一致
pub fn logo(ui: &mut Ui, size: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        size * 0.225,
        egui::Color32::from_rgb(0x22, 0xB0, 0x55),
    );
    let at = |x: f32, y: f32| rect.min + egui::vec2(x, y) * size;
    let (left, bottom, right) = (at(0.31, 0.33), at(0.5, 0.70), at(0.69, 0.33));
    let width = size * 0.15;
    let stroke = egui::Stroke::new(width, egui::Color32::WHITE);
    painter.line_segment([left, bottom], stroke);
    painter.line_segment([bottom, right], stroke);
    // 圆头
    for p in [left, bottom, right] {
        painter.circle_filled(p, width / 2.0, egui::Color32::WHITE);
    }
}
