//! 文件相关的右侧面板：表单、文本编辑、回收站、传输列表。

use super::{base_name, join, parent, size_text, TARGET};
use crate::app::{Confirm, Intent, Session, Slot, Tag};
use crate::transfer::State as TransferState;
use crate::ui::widgets::{self, DialogResult, DialogSpec, Tone};
use crate::ui::{dock, format, picker, theme, web};
use eframe::egui::{self, Align, Layout, RichText, Ui};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{ArchiveFormat, FileEntry, FileOp, Request, Response, TextFile};

#[derive(Debug)]
pub enum FileForm {
    Create {
        dir: String,
        name: String,
        is_dir: bool,
    },
    Rename {
        path: String,
        name: String,
    },
    Permissions {
        paths: Vec<String>,
        mode: String,
        owner: String,
        group: String,
        recursive: bool,
    },
    Compress {
        dir: String,
        paths: Vec<String>,
        name: String,
        zip: bool,
    },
    Extract {
        archive: String,
        target: String,
    },
}

impl FileForm {
    pub fn create(dir: &str, is_dir: bool) -> Self {
        FileForm::Create {
            dir: dir.into(),
            name: String::new(),
            is_dir,
        }
    }

    pub fn rename(path: &str) -> Self {
        FileForm::Rename {
            path: path.into(),
            name: base_name(path).into(),
        }
    }

    pub fn permissions(paths: Vec<String>, current: Option<&FileEntry>) -> Self {
        FileForm::Permissions {
            paths,
            mode: current.map_or_else(|| "755".into(), |e| format!("{:o}", e.mode)),
            owner: current.map_or_else(|| "root".into(), |e| e.owner.clone()),
            group: current.map_or_else(|| "root".into(), |e| e.group.clone()),
            recursive: false,
        }
    }

    pub fn compress(dir: &str, paths: Vec<String>) -> Self {
        let name = match paths.as_slice() {
            [one] => base_name(one).to_string(),
            _ => "archive".into(),
        };
        FileForm::Compress {
            dir: dir.into(),
            paths,
            name,
            zip: false,
        }
    }

    pub fn extract(archive: &str) -> Self {
        FileForm::Extract {
            archive: archive.into(),
            target: parent(archive),
        }
    }

    pub fn title(&self) -> String {
        match self {
            FileForm::Create { is_dir: true, .. } => tr("新建目录").into(),
            FileForm::Create { .. } => tr("新建文件").into(),
            FileForm::Rename { path, .. } => tf!("重命名 {}", base_name(path)),
            FileForm::Permissions { .. } => tr("修改权限").into(),
            FileForm::Compress { .. } => tr("压缩").into(),
            FileForm::Extract { archive, .. } => tf!("解压 {}", base_name(archive)),
        }
    }

    fn op(&self) -> Result<FileOp, &'static str> {
        let plain = |name: &str| {
            let name = name.trim();
            if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                Err(tr("请填写名称（不能包含 /）"))
            } else {
                Ok(name.to_string())
            }
        };
        Ok(match self {
            FileForm::Create { dir, name, is_dir } => FileOp::Create {
                path: join(dir, &plain(name)?),
                dir: *is_dir,
            },
            FileForm::Rename { path, name } => FileOp::Rename {
                path: path.clone(),
                name: plain(name)?,
            },
            FileForm::Permissions {
                paths,
                mode,
                owner,
                group,
                recursive,
            } => {
                let mode = mode.trim();
                if !(3..=4).contains(&mode.len()) || !mode.chars().all(|c| ('0'..='7').contains(&c))
                {
                    return Err(tr("权限需为 3 到 4 位八进制数字，如 755"));
                }
                if owner.trim().is_empty() || group.trim().is_empty() {
                    return Err(tr("请填写所有者和用户组"));
                }
                FileOp::Permissions {
                    paths: paths.clone(),
                    mode: mode.into(),
                    owner: owner.trim().into(),
                    group: group.trim().into(),
                    recursive: *recursive,
                }
            }
            FileForm::Compress {
                dir,
                paths,
                name,
                zip,
            } => {
                let format = if *zip {
                    ArchiveFormat::Zip
                } else {
                    ArchiveFormat::TarGz
                };
                let name = format!("{}.{}", plain(name)?, format.extension());
                FileOp::Compress {
                    paths: paths.clone(),
                    archive: join(dir, &name),
                    format,
                }
            }
            FileForm::Extract { archive, target } => {
                if !target.trim().starts_with('/') {
                    return Err(tr("请填写绝对路径"));
                }
                FileOp::Extract {
                    archive: archive.clone(),
                    target: target.trim().into(),
                }
            }
        })
    }
}

pub fn form(s: &mut Session, ui: &mut Ui, f: &mut FileForm) -> bool {
    let title = f.title();
    let verb = match f {
        FileForm::Create { .. } => tr("创建"),
        FileForm::Rename { .. } => tr("重命名"),
        FileForm::Permissions { .. } => tr("修改权限"),
        FileForm::Compress { .. } => tr("开始压缩"),
        FileForm::Extract { .. } => tr("开始解压"),
    };
    let picking = picker::Target::Extract(s.pane_id);
    if let FileForm::Extract { target, .. } = f {
        if let Some(path) = s.take_picked(&picking) {
            *target = path;
        }
    }
    let mut browse = None;
    let blocked = f.op().err();
    let spec = DialogSpec {
        title: &title,
        verb,
        busy: s.submitting(),
        blocked,
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| match f {
        FileForm::Create { dir, name, .. } => {
            widgets::muted(ui, tf!("位置：{}", dir));
            widgets::field(ui, tr("名称"), name, tr("名称"));
        }
        FileForm::Rename { name, .. } => {
            widgets::field(ui, tr("新名称"), name, tr("名称"));
        }
        FileForm::Permissions {
            paths,
            mode,
            owner,
            group,
            recursive,
        } => {
            widgets::muted(ui, paths.join("\n"));
            widgets::field(ui, tr("权限（八进制）"), mode, "755");
            widgets::field(ui, tr("所有者"), owner, "www-data");
            widgets::field(ui, tr("用户组"), group, "www-data");
            ui.checkbox(recursive, tr("同时应用到子目录和文件"));
        }
        FileForm::Compress {
            paths, name, zip, ..
        } => {
            widgets::muted(ui, paths.join("\n"));
            widgets::field(ui, tr("压缩包名称"), name, "archive");
            ui.horizontal(|ui| {
                ui.radio_value(zip, false, "tar.gz");
                ui.radio_value(zip, true, tr("zip（服务器需安装 zip）"));
            });
        }
        FileForm::Extract { target, .. } => {
            if picker::path_row(ui, tr("解压到"), target, "/www/wwwroot", true) {
                browse = Some(target.clone());
            }
            widgets::muted(ui, tr("目录不存在时自动创建；已有的同名文件不会被覆盖。"));
        }
    });
    if let Some(current) = browse {
        s.browse(picking, &current);
    }
    if result == DialogResult::Submit {
        if let Ok(op) = f.op() {
            s.submit(Request::FileOperate(op), vec![Slot::Files]);
        }
    }
    result != DialogResult::Close
}

/// 在线编辑一个文本文件
pub struct FileEditor {
    pub path: String,
    content: String,
    original: String,
    revision: String,
    pub loaded: bool,
    saving: bool,
    pub error: Option<String>,
}

impl FileEditor {
    pub fn new(path: String) -> Self {
        FileEditor {
            path,
            content: String::new(),
            original: String::new(),
            revision: String::new(),
            loaded: false,
            saving: false,
            error: None,
        }
    }

    pub fn title(&self) -> String {
        base_name(&self.path).to_string()
    }

    pub fn dirty(&self) -> bool {
        self.loaded && self.content != self.original
    }

    /// 读到内容。保存后重新读取时，保留保存期间新输入的修改。
    pub fn loaded(&mut self, file: TextFile) {
        if !self.loaded || self.content == self.original || self.content == file.content {
            self.content.clone_from(&file.content);
        }
        self.original = file.content;
        self.revision = file.revision;
        self.loaded = true;
        self.saving = false;
        self.error = None;
    }

    pub fn failed(&mut self, error: String) {
        self.saving = false;
        self.error = Some(error);
    }
}

pub fn editor(s: &mut Session, ui: &mut Ui, e: &mut FileEditor) {
    dock::pane_title(ui, &e.title());
    widgets::muted(ui, &e.path);
    if !e.loaded {
        if let Some(error) = &e.error {
            let color = theme::palette(ui).bad;
            ui.colored_label(color, error);
            if widgets::button(ui, tr("重试")) {
                e.error = None;
                s.fetch_text(e.path.clone());
            }
        } else {
            ui.spinner();
        }
        return;
    }
    let save_key = ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S));
    ui.horizontal_wrapped(|ui| {
        let ready = e.dirty() && !e.saving;
        if (widgets::primary(ui, tr("保存"), ready) || save_key) && ready {
            e.saving = true;
            e.error = None;
            let op = FileOp::Save {
                path: e.path.clone(),
                content: e.content.clone(),
                revision: e.revision.clone(),
            };
            s.send(Request::FileOperate(op), Tag::FileSave(e.path.clone()));
        }
        if e.dirty() && widgets::button(ui, tr("撤销修改")) {
            e.content.clone_from(&e.original);
        }
        if !e.dirty() && widgets::button(ui, tr("重新读取")) {
            s.fetch_text(e.path.clone());
        }
        if e.saving {
            ui.spinner();
        } else if e.dirty() {
            widgets::chip(ui, Tone::Warn, tr("未保存"));
        }
    });
    if let Some(error) = &e.error {
        let color = theme::palette(ui).bad;
        ui.colored_label(color, error);
    }
    ui.add_space(4.0);
    web::code_editor(ui, ("file_editor", &e.path), &mut e.content);
}

pub fn trash_view(s: &mut Session, ui: &mut Ui) {
    dock::pane_title(ui, tr("回收站"));
    if widgets::pending(s, ui, Slot::Trash) {
        return;
    }
    let Some(Response::Trash(items)) = s.data.get(&Slot::Trash).cloned() else {
        return;
    };
    ui.horizontal(|ui| {
        if widgets::button(ui, tr("刷新")) {
            s.reload(Slot::Trash);
        }
        if ui
            .add_enabled(!items.is_empty(), egui::Button::new(tr("清空回收站…")))
            .clicked()
        {
            let intent = Intent::Send {
                request: Request::FileOperate(FileOp::Purge { id: None }),
                target: TARGET.into(),
                refresh: vec![Slot::Trash],
            };
            s.confirm = Some(
                Confirm::new(
                    tr("清空回收站？"),
                    tf!("回收站中的 {} 项将永久删除。", items.len()),
                    tr("清空"),
                    intent,
                )
                .require(tr("删除")),
            );
        }
    });
    if items.is_empty() {
        widgets::empty(ui, tr("回收站是空的"), tr("删除的文件会先放在这里。"), None);
        return;
    }
    let offset = s.listing().map_or(0, |l| l.utc_offset);
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width() - 12.0);
            for item in &items {
                ui.separator();
                ui.add(egui::Label::new(&item.path).wrap());
                ui.horizontal(|ui| {
                    let kind = if item.is_dir {
                        tr("目录").to_string()
                    } else {
                        size_text(item.size)
                    };
                    widgets::muted(
                        ui,
                        tf!("{}，{}", kind, format::short_time(item.deleted_at, offset)),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button(tr("彻底删除")).clicked() {
                            let intent = Intent::Send {
                                request: Request::FileOperate(FileOp::Purge {
                                    id: Some(item.id.clone()),
                                }),
                                target: TARGET.into(),
                                refresh: vec![Slot::Trash],
                            };
                            s.confirm = Some(Confirm::new(
                                tr("彻底删除？"),
                                tf!("{} 将永久删除。", item.path),
                                tr("彻底删除"),
                                intent,
                            ));
                        }
                        if ui.small_button(tr("恢复")).clicked() {
                            let op = FileOp::Restore {
                                id: item.id.clone(),
                            };
                            s.act(
                                Request::FileOperate(op),
                                TARGET,
                                vec![Slot::Trash, Slot::Files],
                            );
                        }
                    });
                });
            }
        });
}

pub fn transfers_view(s: &mut Session, ui: &mut Ui) {
    dock::pane_title(ui, tr("传输列表"));
    if s.transfers.list.is_empty() {
        widgets::empty(
            ui,
            tr("没有传输任务"),
            tr("上传或下载文件后在这里查看进度，也可以把文件拖进窗口上传。"),
            None,
        );
        return;
    }
    if ui
        .add_enabled(
            s.transfers.list.iter().any(|t| t.state.finished()),
            egui::Button::new(tr("清除已结束")),
        )
        .clicked()
    {
        s.transfers.clear_finished();
    }
    let mut cancel = None;
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width() - 12.0);
            for t in s.transfers.list.iter().rev() {
                ui.separator();
                ui.horizontal(|ui| {
                    let (tone, text) = match &t.state {
                        TransferState::Waiting => (Tone::Idle, tr("等待")),
                        TransferState::Active => (Tone::Warn, tr("进行中")),
                        TransferState::Done => (Tone::Ok, tr("完成")),
                        TransferState::Failed(_) => (Tone::Bad, tr("失败")),
                        TransferState::Cancelled => (Tone::Idle, tr("已取消")),
                    };
                    widgets::chip(ui, tone, text);
                    let verb = if t.upload { tr("上传") } else { tr("下载") };
                    ui.add(egui::Label::new(format!("{verb} {}", base_name(&t.remote))).truncate())
                        .on_hover_text(tf!("服务器: {}\n本机: {}", t.remote, t.local.display()));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !t.state.finished() && ui.small_button(tr("取消")).clicked() {
                            cancel = Some(t.id);
                        }
                    });
                });
                if let TransferState::Failed(error) = &t.state {
                    let color = theme::palette(ui).bad;
                    ui.add(egui::Label::new(RichText::new(error).color(color)).wrap());
                } else {
                    let fraction = match (t.total, &t.state) {
                        (0, TransferState::Done) => 1.0,
                        (0, _) => 0.0,
                        (total, _) => t.done as f32 / total as f32,
                    };
                    ui.add(egui::ProgressBar::new(fraction).text(format!(
                        "{} / {}",
                        size_text(t.done),
                        size_text(t.total)
                    )));
                }
            }
        });
    if let Some(id) = cancel {
        s.cancel_transfer(id);
    }
}

/// 保存成功后刷新列表
pub fn saved(s: &mut Session, path: String) {
    s.fetch_text(path);
    if s.data.contains_key(&Slot::Files) {
        s.reload(Slot::Files);
    }
}
