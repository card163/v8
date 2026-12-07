//! 文件管理页：多标签目录浏览、批量操作、上传下载。

mod image;
mod panes;

pub use image::{view as image_view, ImageView};
use ops_client::i18n::tr;
use ops_client::tf;
pub use panes::{editor, form, saved, transfers_view, trash_view, FileEditor, FileForm};

use super::icons::{self, FileIcon};
use super::widgets;
use super::{theme, Modal};
use crate::app::{Confirm, Intent, Session, Slot, Tag};
use eframe::egui::{self, Align, Key, Layout, RichText, Ui};
use egui_extras::Column;
use ops_proto::{
    FileEntry, FileKind, FileListing, FileOp, Request, Response, FEATURE_FILES, FEATURE_STORAGE,
};
use std::collections::BTreeSet;
use std::path::PathBuf;

/// 提交文件操作时使用的目标标识
pub const TARGET: &str = "files:op";

pub struct State {
    /// 各标签页的目录
    pub tabs: Vec<String>,
    pub active: usize,
    pub selected: BTreeSet<String>,
    /// 待粘贴的路径；布尔值表示剪切
    pub clipboard: Option<(Vec<String>, bool)>,
    pub filter: String,
    /// 搜索子目录时的关键字
    pub search: Option<String>,
    pub deep: bool,
    /// 正在手动输入路径
    pub path_edit: Option<String>,
    /// 已计算过的目录大小
    pub sizes: std::collections::HashMap<String, u64>,
}

impl Default for State {
    fn default() -> Self {
        State {
            tabs: vec!["/".into()],
            active: 0,
            selected: BTreeSet::new(),
            clipboard: None,
            filter: String::new(),
            search: None,
            deep: false,
            path_edit: None,
            sizes: Default::default(),
        }
    }
}

impl State {
    pub fn path(&self) -> &str {
        self.tabs.get(self.active).map_or("/", String::as_str)
    }

    pub fn request(&self) -> Request {
        let path = self.path().to_string();
        match &self.search {
            Some(query) => Request::FileSearch {
                path,
                query: query.clone(),
            },
            None => Request::FileList { path },
        }
    }
}

pub fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

pub fn parent(path: &str) -> String {
    match path.trim_end_matches('/').rsplit_once('/') {
        Some(("", _)) | None => "/".into(),
        Some((dir, _)) => dir.into(),
    }
}

pub fn base_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

const ARCHIVES: [&str; 8] = [
    ".zip", ".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tar.xz", ".txz",
];

fn is_archive(name: &str) -> bool {
    let lower = name.to_lowercase();
    ARCHIVES.iter().any(|s| lower.ends_with(s))
}

pub fn go(s: &mut Session, path: String) {
    let f = &mut s.views.files;
    if let Some(tab) = f.tabs.get_mut(f.active) {
        *tab = path;
    }
    changed(s);
}

/// 目录或标签页改变后重新读取
fn changed(s: &mut Session) {
    let f = &mut s.views.files;
    f.selected.clear();
    f.search = None;
    f.filter.clear();
    f.path_edit = None;
    s.data.remove(&Slot::Files);
    s.reload(Slot::Files);
}

pub fn refresh(s: &mut Session) {
    if s.client.supports(FEATURE_FILES) {
        s.views.files.sizes.clear();
        s.reload(Slot::Files);
    }
}

pub fn operate(s: &mut Session, op: FileOp) {
    s.act(Request::FileOperate(op), TARGET, vec![Slot::Files]);
}

fn confirm_delete(s: &mut Session, paths: Vec<String>, permanent: bool) {
    let what = match paths.as_slice() {
        [one] => base_name(one).to_string(),
        many => tf!("选中的 {} 项", many.len()),
    };
    let (title, body, verb) = if permanent {
        (
            tr("永久删除？"),
            tf!("{} 将被永久删除，无法恢复。", what),
            tr("永久删除"),
        )
    } else {
        (
            tr("移入回收站？"),
            tf!("{} 将移入回收站，可以恢复。", what),
            tr("移入回收站"),
        )
    };
    let intent = Intent::Send {
        request: Request::FileOperate(FileOp::Delete { paths, permanent }),
        target: TARGET.into(),
        refresh: vec![Slot::Files],
    };
    let mut confirm = Confirm::new(title, body, verb, intent);
    if permanent {
        confirm = confirm.require(tr("删除"));
    }
    s.confirm = Some(confirm);
}

/// 把本地文件加入上传队列；与现有文件同名时先确认覆盖
pub fn upload(s: &mut Session, locals: Vec<PathBuf>) {
    let dir = s.views.files.path().to_string();
    let existing: Vec<String> = s
        .listing()
        .filter(|_| s.views.files.search.is_none())
        .map(|l| l.entries.iter().map(|e| e.name.clone()).collect())
        .unwrap_or_default();
    let (mut fresh, mut replace, mut skipped) = (Vec::new(), Vec::new(), 0);
    for local in locals {
        let meta = std::fs::metadata(&local);
        let name = local.file_name().and_then(|n| n.to_str());
        match (meta, name) {
            (Ok(m), Some(name)) if m.is_file() => {
                let remote = join(&dir, name);
                if existing.iter().any(|e| e == name) {
                    replace.push((local.clone(), remote, m.len()));
                } else {
                    fresh.push((local.clone(), remote, m.len()));
                }
            }
            _ => skipped += 1,
        }
    }
    if skipped > 0 {
        s.toast(
            crate::app::ToastKind::Warning,
            tf!("跳过 {} 项：只能上传文件，目录请先打包", skipped),
        );
    }
    let any = !fresh.is_empty();
    for (local, remote, size) in fresh {
        s.transfers.upload(local, remote, size, false);
    }
    if !replace.is_empty() {
        let names: Vec<&str> = replace.iter().take(8).map(|r| base_name(&r.1)).collect();
        s.confirm = Some(Confirm::new(
            tr("覆盖同名文件？"),
            tf!(
                "服务器上已有 {} 个同名文件：{}。覆盖后原内容无法恢复。",
                replace.len(),
                names.join(tr("、"))
            ),
            tr("覆盖"),
            Intent::Upload(replace),
        ));
    }
    if any {
        s.open_transfers();
        s.pump_transfers();
    }
}

fn pick_uploads(s: &mut Session) {
    if let Some(files) = rfd::FileDialog::new()
        .set_title(tr("选择要上传的文件"))
        .pick_files()
    {
        upload(s, files);
    }
}

/// 下载选中的文件；单个文件选择保存位置，多个文件选择目录
fn download(s: &mut Session, items: Vec<(String, u64)>) {
    let targets: Vec<(String, u64, PathBuf)> = match items.as_slice() {
        [] => return,
        [(remote, size)] => rfd::FileDialog::new()
            .set_title(tr("保存到"))
            .set_file_name(base_name(remote))
            .save_file()
            .map(|local| vec![(remote.clone(), *size, local)])
            .unwrap_or_default(),
        many => match rfd::FileDialog::new()
            .set_title(tr("选择保存目录"))
            .pick_folder()
        {
            Some(dir) => many
                .iter()
                .map(|(remote, size)| {
                    let local = unused(dir.join(base_name(remote)));
                    (remote.clone(), *size, local)
                })
                .collect(),
            None => Vec::new(),
        },
    };
    if targets.is_empty() {
        return;
    }
    for (remote, size, local) in targets {
        s.transfers.download(remote, local, size);
    }
    s.open_transfers();
    s.pump_transfers();
}

/// 本地已有同名文件时追加序号
fn unused(path: PathBuf) -> PathBuf {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    std::iter::once(path.clone())
        .chain((1..1000).map(|i| path.with_file_name(format!("{i}-{name}"))))
        .find(|p| !p.exists())
        .unwrap_or(path)
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    if !s.client.supports(FEATURE_FILES) {
        widgets::header(ui, tr("文件"), |_| {});
        widgets::empty(
            ui,
            tr("服务端版本过旧"),
            tr("这台服务器上的 opsd 不支持文件管理，请先升级服务端。"),
            None,
        );
        return;
    }
    // 拖入窗口的文件上传到当前目录
    let dropped: Vec<PathBuf> = ui.input(|i| {
        i.raw
            .dropped_files
            .iter()
            .map(|f| f.path().to_path_buf())
            .collect()
    });
    if !dropped.is_empty() && s.confirm.is_none() {
        upload(s, dropped);
    }
    tab_bar(s, ui);
    path_bar(s, ui);
    toolbar(s, ui);
    if widgets::pending(s, ui, Slot::Files) {
        return;
    }
    let Some(listing) = s.listing().cloned() else {
        return;
    };
    table(s, ui, &listing);
}

fn tab_bar(s: &mut Session, ui: &mut Ui) {
    let (mut select, mut close, mut add, mut storage) = (None, None, false, false);
    // 右上角固定放“对象存储”，标签在剩余宽度内排列
    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
        let supported = s.client.supports(FEATURE_STORAGE);
        let hint = if supported {
            tr("把阿里云 OSS、腾讯云 COS、华为云 OBS 挂载到服务器目录，可一键用作备份目录")
        } else {
            tr("这台服务器上的 opsd 版本过旧，请先升级服务端")
        };
        if ui
            .add_enabled(supported, egui::Button::new(tr("对象存储")))
            .on_hover_text(hint)
            .on_disabled_hover_text(hint)
            .clicked()
        {
            storage = true;
        }
        ui.with_layout(Layout::left_to_right(Align::Min), |ui| {
            ui.horizontal_wrapped(|ui| {
                let f = &s.views.files;
                for (i, path) in f.tabs.iter().enumerate() {
                    let name = match base_name(path) {
                        "" => tr("根目录"),
                        n => n,
                    };
                    if ui
                        .selectable_label(i == f.active, name)
                        .on_hover_text(path)
                        .clicked()
                    {
                        select = Some(i);
                    }
                    if f.tabs.len() > 1 && i == f.active && ui.small_button("×").clicked() {
                        close = Some(i);
                    }
                }
                if ui
                    .small_button("+")
                    .on_hover_text(tr("新建标签页"))
                    .clicked()
                {
                    add = true;
                }
            });
        });
    });
    if storage {
        s.open_storage();
    }
    if let Some(i) = select.filter(|i| *i != s.views.files.active) {
        s.views.files.active = i;
        changed(s);
    }
    if let Some(i) = close {
        s.views.files.tabs.remove(i);
        s.views.files.active = i.saturating_sub(1);
        changed(s);
    }
    if add {
        let path = s.views.files.path().to_string();
        s.views.files.tabs.push(path);
        s.views.files.active = s.views.files.tabs.len() - 1;
        changed(s);
    }
}

fn path_bar(s: &mut Session, ui: &mut Ui) {
    let path = s.views.files.path().to_string();
    let mut target = None;
    ui.horizontal_wrapped(|ui| {
        if ui
            .add_enabled(path != "/", egui::Button::new("←"))
            .on_hover_text(tr("上一级"))
            .clicked()
        {
            target = Some(parent(&path));
        }
        if widgets::button(ui, tr("刷新")) {
            super::refresh(s);
        }
        if s.views.files.path_edit.is_none() && widgets::button(ui, tr("编辑路径")) {
            s.views.files.path_edit = Some(path.clone());
        }
        if let Some(mut text) = s.views.files.path_edit.take() {
            let response = ui.add(
                egui::TextEdit::singleline(&mut text)
                    .desired_width((ui.available_width() - 150.0).max(160.0)),
            );
            let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            if enter || widgets::button(ui, tr("转到")) {
                if text.trim().starts_with('/') {
                    target = Some(text.trim().to_string());
                }
            } else if !widgets::button(ui, tr("取消")) {
                if !response.has_focus() && !response.lost_focus() {
                    response.request_focus();
                }
                s.views.files.path_edit = Some(text);
            }
        } else {
            if ui.link(tr("根目录")).clicked() {
                target = Some("/".into());
            }
            let mut prefix = String::new();
            for part in path.split('/').filter(|p| !p.is_empty()) {
                prefix = join(&prefix, part);
                widgets::muted(ui, "/");
                if ui.link(part).clicked() {
                    target = Some(prefix.clone());
                }
            }
        }
    });
    if let Some(path) = target {
        go(s, path);
    }
}

fn toolbar(s: &mut Session, ui: &mut Ui) {
    let dir = s.views.files.path().to_string();
    let selected: Vec<String> = s.views.files.selected.iter().cloned().collect();
    ui.horizontal_wrapped(|ui| {
        if widgets::primary(ui, tr("上传"), true) {
            pick_uploads(s);
        }
        ui.menu_button(tr("新建"), |ui| {
            for (label, is_dir) in [(tr("目录"), true), (tr("文件"), false)] {
                if widgets::button(ui, label) {
                    s.open_modal(Modal::File(FileForm::create(&dir, is_dir)));
                    ui.close();
                }
            }
        });
        if let Some((paths, cut)) = s.views.files.clipboard.clone() {
            let label = tf!("粘贴（{}）", paths.len());
            let verb = if cut { tr("移动") } else { tr("复制") };
            if ui
                .button(label)
                .on_hover_text(tf!("{}到当前目录:\n{}", verb, paths.join("\n")))
                .clicked()
            {
                operate(
                    s,
                    FileOp::Transfer {
                        paths,
                        target: dir.clone(),
                        remove_source: cut,
                    },
                );
                if cut {
                    s.views.files.clipboard = None;
                }
            }
            if ui.small_button(tr("清除")).clicked() {
                s.views.files.clipboard = None;
            }
        }
        if widgets::button(ui, tr("回收站")) {
            s.open_trash();
        }
        let running = s.transfers.pending();
        let label = match running {
            0 => tr("传输列表").to_string(),
            n => tf!("传输列表（{}）", n),
        };
        if widgets::button(ui, &label) {
            s.open_transfers();
        }
        let f = &mut s.views.files;
        let response = ui.add(
            egui::TextEdit::singleline(&mut f.filter)
                .hint_text(tr("搜索文件 / 目录"))
                .desired_width(150.0),
        );
        let enter = response.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        ui.checkbox(&mut f.deep, tr("包含子目录"));
        let wanted = (f.deep && !f.filter.trim().is_empty()).then(|| f.filter.trim().to_string());
        let submit = f.deep && (enter || ui.button(tr("搜索")).clicked());
        if submit && wanted != f.search {
            f.search = wanted;
            f.selected.clear();
            s.data.remove(&Slot::Files);
            s.reload(Slot::Files);
        } else if f.search.is_some() && (!f.deep || f.filter.trim().is_empty()) {
            f.search = None;
            f.selected.clear();
            s.data.remove(&Slot::Files);
            s.reload(Slot::Files);
        }
    });
    if !selected.is_empty() {
        ui.horizontal_wrapped(|ui| {
            widgets::muted(ui, tf!("已选 {} 项", selected.len()));
            if widgets::button(ui, tr("复制")) {
                s.views.files.clipboard = Some((selected.clone(), false));
            }
            if widgets::button(ui, tr("剪切")) {
                s.views.files.clipboard = Some((selected.clone(), true));
            }
            if widgets::button(ui, tr("下载")) {
                let files: Vec<(String, u64)> = s
                    .listing()
                    .map(|l| {
                        l.entries
                            .iter()
                            .filter(|e| e.kind == FileKind::File)
                            .map(|e| (full_path(&dir, e), e.size))
                            .filter(|(p, _)| selected.contains(p))
                            .collect()
                    })
                    .unwrap_or_default();
                if files.len() < selected.len() {
                    s.toast(
                        crate::app::ToastKind::Warning,
                        tr("目录不能直接下载，请先压缩"),
                    );
                }
                download(s, files);
            }
            if widgets::button(ui, tr("压缩")) {
                s.open_modal(Modal::File(FileForm::compress(&dir, selected.clone())));
            }
            if widgets::button(ui, tr("权限")) {
                s.open_modal(Modal::File(FileForm::permissions(selected.clone(), None)));
            }
            if widgets::button(ui, tr("删除")) {
                confirm_delete(s, selected.clone(), false);
            }
            if widgets::button(ui, tr("永久删除")) {
                confirm_delete(s, selected.clone(), true);
            }
        });
    }
}

/// 列表项的完整路径；搜索结果的名称本身就是路径
fn full_path(dir: &str, e: &FileEntry) -> String {
    if e.name.starts_with('/') {
        e.name.clone()
    } else {
        join(dir, &e.name)
    }
}

#[derive(Clone, Copy)]
enum Field {
    Check,
    Name,
    Owner,
    Size,
    Modified,
    Actions,
}

fn table(s: &mut Session, ui: &mut Ui, listing: &FileListing) {
    let dir = s.views.files.path().to_string();
    let searching = s.views.files.search.is_some();
    let filter = if searching {
        String::new()
    } else {
        s.views.files.filter.clone()
    };
    let entries: Vec<&FileEntry> = listing
        .entries
        .iter()
        .filter(|e| widgets::matches(&filter, &[&e.name]))
        .collect();
    let dirs = entries.iter().filter(|e| e.kind == FileKind::Dir).count();
    let bytes: u64 = entries
        .iter()
        .filter(|e| e.kind == FileKind::File)
        .map(|e| e.size)
        .sum();
    let mut summary = tf!(
        "共 {} 个目录，{} 个文件，文件大小 {}；磁盘可用 {} / {}",
        dirs,
        entries.len() - dirs,
        size_text(bytes),
        size_text(listing.disk_free),
        size_text(listing.disk_total)
    );
    if listing.truncated {
        summary.push_str(tr("。结果过多，只显示一部分"));
    }
    if entries.is_empty() {
        widgets::muted(ui, summary);
        let title = if searching || !filter.is_empty() {
            tr("没有匹配的内容")
        } else {
            tr("目录为空")
        };
        widgets::empty(ui, title, tr("可以上传文件或新建目录。"), None);
        return;
    }
    let wide = widgets::wide(ui, 760.0);
    let mut columns = vec![
        (Field::Check, "", widgets::exact(22.0)),
        (
            Field::Name,
            tr("文件名称"),
            Column::remainder().at_least(140.0).clip(true),
        ),
    ];
    if wide {
        columns.push((Field::Owner, tr("权限 / 所有者"), widgets::exact(110.0)));
    }
    columns.push((Field::Size, tr("大小"), widgets::exact(80.0)));
    if wide {
        columns.push((Field::Modified, tr("修改时间"), widgets::exact(150.0)));
    }
    columns.push((
        Field::Actions,
        tr("操作"),
        widgets::exact(if wide { 150.0 } else { 70.0 }),
    ));
    let headers: Vec<(&str, Column)> = columns.iter().map(|(_, t, c)| (*t, *c)).collect();
    let all_selected = entries
        .iter()
        .all(|e| s.views.files.selected.contains(&full_path(&dir, e)));
    ui.horizontal_wrapped(|ui| {
        let mut every = all_selected;
        if ui.checkbox(&mut every, tr("全选")).changed() {
            s.views.files.selected = if every {
                entries.iter().map(|e| full_path(&dir, e)).collect()
            } else {
                BTreeSet::new()
            };
        }
        widgets::muted(ui, summary);
    });
    // 换目录后不保留上一个目录里点过的行
    let table_id = format!("files:{dir}");
    widgets::table(ui, &table_id, &headers, entries.len(), |ui, i, col| {
        let e = entries[i];
        let path = full_path(&dir, e);
        match columns[col].0 {
            Field::Check => {
                let mut on = s.views.files.selected.contains(&path);
                if ui.checkbox(&mut on, "").changed() {
                    if on {
                        s.views.files.selected.insert(path);
                    } else {
                        s.views.files.selected.remove(&path);
                    }
                }
            }
            Field::Name => name_cell(s, ui, e, &path),
            Field::Owner => widgets::cell(ui, &format!("{:o} / {}", e.mode, e.owner)),
            Field::Size => size_cell(s, ui, e, &path),
            Field::Modified => {
                ui.label(super::format::time(e.modified, listing.utc_offset));
            }
            Field::Actions => actions(s, ui, e, &path, wide),
        }
    });
}

fn open_entry(s: &mut Session, e: &FileEntry, path: &str) {
    match e.kind {
        FileKind::Dir => go(s, path.to_string()),
        FileKind::File if image::is_image(path) => {
            if e.size > image::MAX_SIZE {
                s.toast(
                    crate::app::ToastKind::Warning,
                    tf!("图片过大（{}），请下载后查看", size_text(e.size)),
                );
            } else {
                s.open_image(path.to_string());
            }
        }
        FileKind::File if e.size <= ops_proto::MAX_EDIT_SIZE && !is_archive(path) => {
            s.open_editor(path.to_string());
        }
        FileKind::File => s.toast(
            crate::app::ToastKind::Warning,
            tr("该文件不能在线编辑（超过 1 MB 或为压缩包），可以下载"),
        ),
        FileKind::Other => {}
    }
}

fn file_icon(ui: &mut Ui, e: &FileEntry) {
    let icon = match e.kind {
        FileKind::Dir => FileIcon::Folder,
        FileKind::File => FileIcon::of_name(base_name(&e.name)),
        FileKind::Other => FileIcon::Other,
    };
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(20.0), egui::Sense::hover());
    let link = e.link.is_some();
    let label = if link {
        tf!("链接（指向{}）", tr(icon.label()))
    } else {
        tr(icon.label()).to_string()
    };
    response.widget_info(|| egui::WidgetInfo::labeled(egui::accesskit::Role::Image, true, &label));
    icons::paint_file(ui.painter(), rect, icon, link, theme::palette(ui));
    response.on_hover_text(label);
}

fn name_cell(s: &mut Session, ui: &mut Ui, e: &FileEntry, path: &str) {
    file_icon(ui, e);
    let text = if e.kind == FileKind::Dir {
        RichText::new(&e.name).font(theme::bold(13.5))
    } else {
        RichText::new(&e.name)
    };
    let mut hover = path.to_string();
    if let Some(target) = &e.link {
        hover.push_str(&tf!("\n链接到 {}", target));
    }
    let label = egui::Label::new(text)
        .truncate()
        .sense(egui::Sense::click());
    if ui.add(label).on_hover_text(hover).clicked() {
        open_entry(s, e, path);
    }
}

fn size_cell(s: &mut Session, ui: &mut Ui, e: &FileEntry, path: &str) {
    if e.kind != FileKind::Dir {
        ui.label(size_text(e.size));
        return;
    }
    if let Some(bytes) = s.views.files.sizes.get(path) {
        ui.label(size_text(*bytes));
        return;
    }
    let waiting = s
        .pending
        .values()
        .any(|t| matches!(t, Tag::FileSize(p) if p == path));
    if waiting {
        ui.spinner();
    } else if ui.link(tr("计算")).clicked() {
        let request = Request::FileSize { path: path.into() };
        s.send(request, Tag::FileSize(path.into()));
    }
}

fn actions(s: &mut Session, ui: &mut Ui, e: &FileEntry, path: &str, wide: bool) {
    let path = path.to_string();
    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        if !widgets::row_hot(ui) {
            return;
        }
        let editable = e.kind == FileKind::File;
        if wide {
            if editable {
                if widgets::button(ui, tr("编辑")) {
                    open_entry(s, e, &path);
                }
            } else if e.kind == FileKind::Dir && widgets::button(ui, tr("打开")) {
                go(s, path.clone());
            }
        }
        ui.menu_button(tr("更多"), |ui| {
            if !wide && widgets::button(ui, if editable { tr("编辑") } else { tr("打开") }) {
                open_entry(s, e, &path);
                ui.close();
            }
            if editable && widgets::button(ui, tr("下载")) {
                download(s, vec![(path.clone(), e.size)]);
                ui.close();
            }
            if widgets::button(ui, tr("复制")) {
                s.views.files.clipboard = Some((vec![path.clone()], false));
                ui.close();
            }
            if widgets::button(ui, tr("剪切")) {
                s.views.files.clipboard = Some((vec![path.clone()], true));
                ui.close();
            }
            if widgets::button(ui, tr("重命名…")) {
                s.open_modal(Modal::File(FileForm::rename(&path)));
                ui.close();
            }
            if widgets::button(ui, tr("权限…")) {
                let form = FileForm::permissions(vec![path.clone()], Some(e));
                s.open_modal(Modal::File(form));
                ui.close();
            }
            if widgets::button(ui, tr("压缩…")) {
                let form = FileForm::compress(&parent(&path), vec![path.clone()]);
                s.open_modal(Modal::File(form));
                ui.close();
            }
            if editable && is_archive(&path) && widgets::button(ui, tr("解压…")) {
                s.open_modal(Modal::File(FileForm::extract(&path)));
                ui.close();
            }
            if widgets::button(ui, tr("复制路径")) {
                ui.ctx().copy_text(path.clone());
                ui.close();
            }
            ui.separator();
            if widgets::menu_danger(ui, tr("删除…")) {
                confirm_delete(s, vec![path.clone()], false);
                ui.close();
            }
            if widgets::menu_danger(ui, tr("永久删除…")) {
                confirm_delete(s, vec![path.clone()], true);
                ui.close();
            }
        });
    });
}

impl Session {
    pub fn listing(&self) -> Option<&FileListing> {
        match self.data.get(&Slot::Files) {
            Some(Response::Listing(l)) => Some(l),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_by_name() {
        assert_eq!(FileIcon::of_name("a.TAR.GZ"), FileIcon::Archive);
        assert_eq!(FileIcon::of_name("logo.PNG"), FileIcon::Image);
        assert_eq!(FileIcon::of_name("php.ini"), FileIcon::Code);
        assert_eq!(FileIcon::of_name("README"), FileIcon::Text);
        assert_eq!(FileIcon::of_name("libx.so"), FileIcon::Other);
    }

    #[test]
    fn paths() {
        assert_eq!(join("/", "etc"), "/etc");
        assert_eq!(join("/etc/", "nginx"), "/etc/nginx");
        assert_eq!(parent("/etc/nginx"), "/etc");
        assert_eq!(parent("/etc"), "/");
        assert_eq!(parent("/"), "/");
        assert_eq!(base_name("/www/a.txt"), "a.txt");
        assert_eq!(size_text(530), "530 B");
        assert_eq!(size_text(74383), "72.64 KB");
        assert!(is_archive("A.TAR.GZ") && !is_archive("a.gz.txt"));
    }
}
