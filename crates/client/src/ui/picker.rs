//! 选择服务器上的文件夹：面包屑导航、磁盘列表、新建与搜索。
//! 从右侧展开：设置窗口向右加宽出一栏，主窗口中从右边缘盖出面板。

use super::icons::{self, FileIcon, Icon};
use super::theme::{self, palette};
use super::{files, format, rail, widgets};
use crate::app::{Session, Tag};
use eframe::egui::{
    self, accesskit::Role, Align, Align2, CornerRadius, Frame, Key, Layout, Margin, Modifiers,
    Rect, RichText, Sense, Stroke, Ui, Vec2, WidgetInfo,
};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{DiskUsage, FileEntry, FileKind, FileListing, FileOp, Request, FEATURE_FILES};

/// 展开栏的宽度
pub const WIDTH: f32 = 540.0;
const ROW: f32 = 34.0;
const SIDE: f32 = 132.0;
const FOOTER: f32 = 90.0;

/// 选择结果交给谁
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// 设置窗口中的默认建站目录
    SiteDir,
    /// 设置窗口中的默认备份目录
    BackupDir,
    /// 新建站点面板的网站目录
    NewSite(u64),
    /// 站点设置中的网站根目录
    SiteRoot(String),
    /// 解压面板的目标目录
    Extract(u64),
}

impl Target {
    fn in_settings(&self) -> bool {
        matches!(self, Target::SiteDir | Target::BackupDir)
    }
}

struct Creating {
    folder: bool,
    name: String,
    busy: bool,
    focus: bool,
}

pub struct Picker {
    target: Target,
    path: String,
    /// 读取中为 `None`
    listing: Option<Result<FileListing, String>>,
    filter: String,
    /// 确认时使用的路径，可手动修改
    chosen: String,
    creating: Option<Creating>,
    error: Option<String>,
}

impl Picker {
    /// 切换到另一个目录
    fn enter(&mut self, path: String) {
        self.path.clone_from(&path);
        self.chosen = path;
        self.listing = None;
        self.filter.clear();
        self.creating = None;
        self.error = None;
    }
}

impl Session {
    /// 打开文件夹选择栏，从当前填写的目录开始
    pub fn browse(&mut self, target: Target, current: &str) {
        let current = current.trim();
        let path = if current.starts_with('/') {
            current.to_string()
        } else {
            "/".into()
        };
        self.picked = None;
        self.picker = Some(Picker {
            target,
            path: path.clone(),
            listing: None,
            filter: String::new(),
            chosen: path.clone(),
            creating: None,
            error: None,
        });
        self.list_for_picker(path);
    }

    fn list_for_picker(&mut self, path: String) {
        self.pending.retain(|_, t| !matches!(t, Tag::Picker(_)));
        let request = Request::FileList { path: path.clone() };
        self.send(request, Tag::Picker(path));
    }

    /// 取走为 `target` 选好的目录
    pub fn take_picked(&mut self, target: &Target) -> Option<String> {
        if self.picked.as_ref().is_some_and(|(t, _)| t == target) {
            self.picked.take().map(|(_, path)| path)
        } else {
            None
        }
    }

    pub fn picker_listed(&mut self, path: &str, result: Result<FileListing, String>) {
        if let Some(p) = &mut self.picker {
            if p.path == path {
                p.listing = Some(result);
            }
        }
    }

    /// 新建文件或文件夹的结果
    pub fn picker_created(&mut self, created: &str, result: Result<(), String>) {
        let Some(p) = &mut self.picker else {
            return;
        };
        match result {
            Ok(()) => {
                let folder = p.creating.take().is_some_and(|c| c.folder);
                p.error = None;
                // 新建的文件夹直接选中
                if folder && files::parent(created) == p.path {
                    p.chosen = created.to_string();
                }
                let path = p.path.clone();
                self.list_for_picker(path);
            }
            Err(e) => {
                if let Some(c) = &mut p.creating {
                    c.busy = false;
                }
                p.error = Some(e);
            }
        }
    }

    /// 选择栏是否展开在设置窗口里
    pub fn picking_in_settings(&self) -> bool {
        self.picker.as_ref().is_some_and(|p| p.target.in_settings())
    }
}

/// 目录输入框与右侧的“浏览…”按钮，返回是否点击了浏览
pub fn path_row(ui: &mut Ui, label: &str, value: &mut String, hint: &str, browsable: bool) -> bool {
    ui.label(label);
    let mut open = false;
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 30.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            if browsable {
                open = widgets::button(ui, tr("浏览…"));
            }
            ui.add(
                egui::TextEdit::singleline(value)
                    .hint_text(hint.to_string())
                    .desired_width(ui.available_width()),
            );
        },
    );
    open
}

/// 带“浏览…”按钮的目录输入框，选好后自动回填
pub fn folder_field(
    s: &mut Session,
    ui: &mut Ui,
    label: &str,
    value: &mut String,
    hint: &str,
    target: Target,
) {
    if let Some(path) = s.take_picked(&target) {
        *value = path;
    }
    let browsable = s.client.supports(FEATURE_FILES);
    if path_row(ui, label, value, hint, browsable) {
        s.browse(target, value);
    }
}

/// 磁盘中包含 `path` 的挂载点
fn mount_of<'a>(disks: &'a [DiskUsage], path: &str) -> Option<&'a str> {
    disks
        .iter()
        .map(|d| d.mount.as_str())
        .filter(|m| {
            *m == "/" || path == *m || path.strip_prefix(m).is_some_and(|r| r.starts_with('/'))
        })
        .max_by_key(|m| m.len())
}

enum Action {
    Go(String),
    Reload,
    Choose(String),
    Create,
    /// 关闭选择栏；带路径表示确认
    Done(Option<String>),
}

/// 在发起选择的窗口中绘制。须在该窗口的其他面板之前调用（设置窗口）
/// 或之后调用（主窗口，以遮罩方式盖在内容上）。
pub fn show(s: &mut Session, ui: &mut Ui, in_settings: bool) {
    if s.picker
        .as_ref()
        .is_none_or(|p| p.target.in_settings() != in_settings)
    {
        return;
    }
    let disks = s.system().map(|i| i.disks.clone()).unwrap_or_default();
    let Some(mut p) = s.picker.take() else {
        return;
    };
    let colors = palette(ui);
    let frame = Frame::new()
        .fill(colors.surface)
        .stroke(Stroke::new(1.0, colors.border))
        .inner_margin(Margin {
            left: 14,
            right: 14,
            top: if in_settings {
                rail::TOP.min(20)
            } else {
                rail::TOP
            },
            bottom: 12,
        });
    let mut action = None;
    // 正在输入名称时 Esc 只取消输入
    let escaped = if in_settings {
        let confirming = s.confirm.is_some();
        egui::Panel::right("folder_picker")
            .exact_size(WIDTH)
            .resizable(false)
            .show_separator_line(false)
            .frame(frame)
            .show(ui, |ui| contents(ui, &mut p, &disks, &mut action));
        !confirming
            && !egui::Popup::is_any_open(ui.ctx())
            && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
    } else {
        let ctx = ui.ctx().clone();
        let screen = ctx.content_rect().size();
        let id = egui::Id::unique("folder_drawer");
        let area = egui::Modal::default_area(id).anchor(Align2::RIGHT_TOP, [0.0, 0.0]);
        let modal = egui::Modal::new(id)
            .area(area)
            .frame(frame.shadow(ui.visuals().window_shadow))
            .show(&ctx, |ui| {
                // 内边距与描边占用的尺寸
                let margin = Vec2::new(30.0, f32::from(rail::TOP) + 16.0);
                ui.set_width(WIDTH.min(screen.x - 80.0) - margin.x);
                ui.set_height(screen.y - margin.y);
                contents(ui, &mut p, &disks, &mut action);
            });
        modal.should_close()
    };
    if escaped && action.is_none() {
        if p.creating.is_some() {
            p.creating = None;
        } else {
            action = Some(Action::Done(None));
        }
    }
    let path = p.path.clone();
    match action {
        Some(Action::Done(result)) => {
            if let Some(path) = result {
                match &p.target {
                    Target::SiteDir => s.views.settings.directories.draft_mut().site_dir = path,
                    Target::BackupDir => s.views.settings.directories.draft_mut().backup_dir = path,
                    other => s.picked = Some((other.clone(), path)),
                }
            }
        }
        Some(Action::Go(next)) => {
            p.enter(next.clone());
            s.picker = Some(p);
            s.list_for_picker(next);
        }
        Some(Action::Reload) => {
            p.listing = None;
            s.picker = Some(p);
            s.list_for_picker(path);
        }
        Some(Action::Choose(chosen)) => {
            p.chosen = chosen;
            s.picker = Some(p);
        }
        Some(Action::Create) => {
            let request = p.creating.as_mut().map(|c| {
                c.busy = true;
                let full = files::join(&path, c.name.trim());
                let op = FileOp::Create {
                    path: full.clone(),
                    dir: c.folder,
                };
                (Request::FileOperate(op), full)
            });
            s.picker = Some(p);
            if let Some((request, full)) = request {
                s.send(request, Tag::PickerCreate(full));
            }
        }
        None => s.picker = Some(p),
    }
}

fn contents(ui: &mut Ui, p: &mut Picker, disks: &[DiskUsage], action: &mut Option<Action>) {
    ui.spacing_mut().item_spacing.y = 6.0;
    ui.horizontal(|ui| {
        ui.label(RichText::new(tr("选择文件夹")).font(theme::bold(16.0)));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if close_button(ui) {
                *action = Some(Action::Done(None));
            }
        });
    });
    navigation(ui, p, action);
    toolbar(ui, p, action);
    if let Some(error) = &p.error {
        let color = palette(ui).bad;
        ui.add(egui::Label::new(RichText::new(error).color(color)).truncate())
            .on_hover_text(error);
    }
    ui.separator();
    let body = (ui.available_height() - FOOTER).max(100.0);
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), body),
        Layout::left_to_right(Align::Min),
        |ui| {
            ui.set_min_height(body);
            if !disks.is_empty() && ui.available_width() >= 420.0 {
                sidebar(ui, disks, &p.path, body, action);
                ui.separator();
            }
            ui.vertical(|ui| entries(ui, p, body, action));
        },
    );
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(tr("当前选中文件夹："));
        ui.add(egui::TextEdit::singleline(&mut p.chosen).desired_width(ui.available_width()));
    });
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        let ready = p.chosen.trim().starts_with('/');
        if widgets::primary(ui, tr("确认"), ready) {
            *action = Some(Action::Done(Some(p.chosen.trim().to_string())));
        }
        if widgets::button(ui, tr("取消")) {
            *action = Some(Action::Done(None));
        }
    });
}

fn close_button(ui: &mut Ui) -> bool {
    let p = palette(ui);
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, tr("关闭")));
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(theme::R_CONTROL), p.sunken);
    }
    let area = Rect::from_center_size(rect.center(), Vec2::splat(15.0));
    icons::paint(ui.painter(), area, Icon::Close, p.muted, p.surface, false);
    response.clicked()
}

/// 返回、刷新与面包屑
fn navigation(ui: &mut Ui, p: &mut Picker, action: &mut Option<Action>) {
    ui.horizontal(|ui| {
        if ui
            .add_enabled(p.path != "/", egui::Button::new("←"))
            .on_hover_text(tr("上一级"))
            .clicked()
        {
            *action = Some(Action::Go(files::parent(&p.path)));
        }
        if widgets::button(ui, tr("刷新")) {
            *action = Some(Action::Reload);
        }
        let color = palette(ui).border_strong;
        Frame::new()
            .stroke(Stroke::new(1.0, color))
            .corner_radius(CornerRadius::same(theme::R_CONTROL))
            .inner_margin(Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::horizontal()
                    .id_salt("picker_crumbs")
                    .stick_to_right(true)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if ui.link(tr("根目录")).clicked() {
                                *action = Some(Action::Go("/".into()));
                            }
                            let mut prefix = String::new();
                            for part in p.path.split('/').filter(|x| !x.is_empty()) {
                                prefix = files::join(&prefix, part);
                                widgets::muted(ui, "›");
                                if ui.link(part).clicked() {
                                    *action = Some(Action::Go(prefix.clone()));
                                }
                            }
                        });
                    });
            });
    });
}

/// 新建与搜索
fn toolbar(ui: &mut Ui, p: &mut Picker, action: &mut Option<Action>) {
    ui.horizontal(|ui| {
        let ready = matches!(p.listing, Some(Ok(_)));
        for (label, folder) in [(tr("新建文件夹"), true), (tr("新建文件"), false)] {
            if ui.add_enabled(ready, egui::Button::new(label)).clicked() {
                p.creating = Some(Creating {
                    folder,
                    name: String::new(),
                    busy: false,
                    focus: true,
                });
                p.error = None;
            }
        }
        ui.add(
            egui::TextEdit::singleline(&mut p.filter)
                .hint_text(tr("搜索文件 / 目录"))
                .desired_width(ui.available_width()),
        );
    });
    let Some(c) = &mut p.creating else {
        return;
    };
    let mut abandon = false;
    ui.horizontal(|ui| {
        let hint = if c.folder {
            tr("文件夹名称")
        } else {
            tr("文件名称")
        };
        let response = ui.add_enabled(
            !c.busy,
            egui::TextEdit::singleline(&mut c.name)
                .hint_text(hint)
                .desired_width(220.0),
        );
        if std::mem::take(&mut c.focus) {
            response.request_focus();
        }
        let name = c.name.trim();
        let valid = !name.is_empty() && !name.contains('/') && name != "." && name != "..";
        let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let create = widgets::primary(ui, tr("创建"), valid && !c.busy);
        if (create || enter) && valid && !c.busy {
            *action = Some(Action::Create);
        }
        if c.busy {
            ui.spinner();
        } else {
            abandon = widgets::button(ui, tr("放弃"));
        }
    });
    if abandon {
        p.creating = None;
    }
}

fn sidebar(ui: &mut Ui, disks: &[DiskUsage], path: &str, height: f32, action: &mut Option<Action>) {
    let current = mount_of(disks, path);
    let mut sorted: Vec<&DiskUsage> = disks.iter().collect();
    sorted.sort_by(|a, b| (a.mount != "/", &a.mount).cmp(&(b.mount != "/", &b.mount)));
    ui.allocate_ui_with_layout(
        Vec2::new(SIDE, height),
        Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(SIDE);
            egui::ScrollArea::vertical()
                .id_salt("picker_disks")
                .auto_shrink(false)
                .show(ui, |ui| {
                    for d in sorted {
                        let name = if d.mount == "/" {
                            tr("根目录")
                        } else {
                            d.mount.as_str()
                        };
                        let free = d.total_kb.saturating_sub(d.used_kb) * 1024;
                        let size = files::size_text(free);
                        let selected = current == Some(d.mount.as_str());
                        let hint = tf!("{}（可用 {}）", d.mount, size);
                        let (response, _) =
                            widgets::list_item(ui, name, &size, selected, None, 0.0);
                        if response.on_hover_text(hint).clicked() {
                            *action = Some(Action::Go(d.mount.clone()));
                        }
                    }
                });
        },
    );
}

fn entries(ui: &mut Ui, p: &mut Picker, height: f32, action: &mut Option<Action>) {
    let colors = palette(ui);
    let scale = widgets::width_scale();
    let width = ui.available_width();
    // 空间不足时省略权限列
    let time = 104.0 * scale;
    let owner = if width >= 330.0 * scale {
        84.0 * scale
    } else {
        0.0
    };
    let name = (width - time - owner - 4.0).max(110.0);
    let (header, _) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::hover());
    ui.painter()
        .rect_filled(header, CornerRadius::ZERO, colors.sunken);
    let mut titles = vec![(8.0, tr("名称")), (name, tr("修改时间"))];
    if owner > 0.0 {
        titles.push((name + time, tr("权限 / 所有者")));
    }
    for (x, text) in titles {
        ui.painter().with_clip_rect(header).text(
            header.left_center() + Vec2::new(x, 0.0),
            Align2::LEFT_CENTER,
            text,
            egui::FontId::proportional(12.0),
            colors.muted,
        );
    }
    let listing = match &p.listing {
        None => {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| ui.spinner());
            return;
        }
        Some(Err(e)) => {
            ui.add_space(12.0);
            ui.add(egui::Label::new(RichText::new(e).color(colors.bad)).wrap());
            if p.path != "/" && widgets::button(ui, tr("上一级")) {
                *action = Some(Action::Go(files::parent(&p.path)));
            }
            return;
        }
        Some(Ok(l)) => l,
    };
    // 目录排在前面（服务端已排序）；文件只展示，不能选择
    let shown: Vec<&FileEntry> = listing
        .entries
        .iter()
        .filter(|e| widgets::matches(&p.filter, &[&e.name]))
        .collect();
    if shown.is_empty() {
        let text = if p.filter.trim().is_empty() {
            tr("目录为空")
        } else {
            tr("没有匹配的内容")
        };
        ui.add_space(24.0);
        ui.vertical_centered(|ui| widgets::muted(ui, text));
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt(("picker_rows", &p.path))
        .max_height(height - 32.0)
        .auto_shrink(false)
        .show_rows(ui, ROW, shown.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for e in &shown[range] {
                let folder = e.kind == FileKind::Dir;
                let full = files::join(&p.path, &e.name);
                let selected = folder && p.chosen == full;
                let sense = if folder {
                    Sense::click()
                } else {
                    Sense::hover()
                };
                let (rect, row) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW), sense);
                row.widget_info(|| WidgetInfo::selected(Role::Row, folder, selected, &e.name));
                if selected {
                    ui.painter()
                        .rect_filled(rect, CornerRadius::ZERO, colors.tint);
                } else if folder && row.hovered() {
                    ui.painter()
                        .rect_filled(rect, CornerRadius::ZERO, colors.sunken);
                }
                ui.painter().hline(
                    rect.x_range(),
                    rect.bottom() - 0.5,
                    Stroke::new(1.0, colors.border),
                );
                let icon = if folder {
                    FileIcon::Folder
                } else {
                    FileIcon::of_name(&e.name)
                };
                let area = Rect::from_center_size(
                    rect.left_center() + Vec2::new(16.0, 0.0),
                    Vec2::splat(19.0),
                );
                icons::paint_file(ui.painter(), area, icon, e.link.is_some(), colors);
                // 名称单独可点击：点名称进入目录，点行的其他位置只选中
                let slot = Rect::from_min_max(
                    rect.min + Vec2::new(30.0, 0.0),
                    egui::pos2(rect.left() + name - 6.0, rect.bottom()),
                );
                let mut child = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(slot)
                        .layout(Layout::left_to_right(Align::Center))
                        .id_salt(&e.name),
                );
                let color = if folder { colors.text } else { colors.muted };
                let label = egui::Label::new(RichText::new(&e.name).color(color))
                    .truncate()
                    .selectable(false)
                    .sense(if folder {
                        Sense::click()
                    } else {
                        Sense::hover()
                    });
                let entered = child.add(label).on_hover_text(&e.name).clicked();
                let mut cells = vec![(name, format::short_time(e.modified, listing.utc_offset))];
                if owner > 0.0 {
                    cells.push((name + time, std::format!("{:o} / {}", e.mode, e.owner)));
                }
                for (x, text) in cells {
                    ui.painter().with_clip_rect(rect).text(
                        rect.left_center() + Vec2::new(x, 0.0),
                        Align2::LEFT_CENTER,
                        text,
                        egui::FontId::proportional(12.0),
                        colors.muted,
                    );
                }
                if folder && (entered || row.double_clicked()) {
                    *action = Some(Action::Go(full));
                } else if folder && row.clicked() {
                    *action = Some(Action::Choose(full));
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_containing_path() {
        let disk = |m: &str| DiskUsage {
            mount: m.into(),
            total_kb: 10,
            used_kb: 1,
        };
        let disks = [disk("/"), disk("/www"), disk("/www/data")];
        assert_eq!(mount_of(&disks, "/www/data/x"), Some("/www/data"));
        assert_eq!(mount_of(&disks, "/www"), Some("/www"));
        assert_eq!(mount_of(&disks, "/wwwroot"), Some("/"));
        assert_eq!(mount_of(&[], "/a"), None);
    }
}
