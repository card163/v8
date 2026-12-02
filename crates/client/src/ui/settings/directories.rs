//! 建站目录与备份目录（保存在服务器上）。

use super::{heading, Tab};
use crate::app::{Session, Slot};
use crate::ui::picker::Target;
use crate::ui::{theme, widgets};
use eframe::egui::{self, RichText, Ui};
use ops_client::i18n::tr;
use ops_proto::{Request, Response, ServerSettings, FEATURE_FILES, FEATURE_SETTINGS};

/// 保存请求的标识
pub const SAVE: &str = "settings:directories";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Field {
    Site,
    Backup,
}

#[derive(Default)]
pub struct Directories {
    /// 服务器上的值，用来判断是否修改过
    base: Option<ServerSettings>,
    draft: ServerSettings,
}

impl Directories {
    /// 读到服务器设置；正在编辑的字段保留
    pub fn loaded(&mut self, settings: ServerSettings) {
        let old = self.base.replace(settings.clone()).unwrap_or_default();
        if self.draft.site_dir == old.site_dir {
            self.draft.site_dir = settings.site_dir;
        }
        if self.draft.backup_dir == old.backup_dir {
            self.draft.backup_dir = settings.backup_dir;
        }
    }

    pub fn draft_mut(&mut self) -> &mut ServerSettings {
        &mut self.draft
    }

    fn value(&mut self, field: Field) -> &mut String {
        match field {
            Field::Site => &mut self.draft.site_dir,
            Field::Backup => &mut self.draft.backup_dir,
        }
    }
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    heading(ui, tr("目录"));
    ui.spacing_mut().item_spacing.y = 8.0;
    ui.add_space(10.0);
    if !s.client.supports(FEATURE_SETTINGS) {
        widgets::muted(ui, tr("服务端版本过旧，请先升级服务端。"));
        return;
    }
    if widgets::pending(s, ui, Slot::Settings) {
        return;
    }
    if s.views.settings.directories.base.is_none() {
        if let Some(Response::Settings(value)) = s.data.get(&Slot::Settings) {
            let value = value.clone();
            s.views.settings.directories.loaded(value);
        } else {
            s.load(Slot::Settings);
            return;
        }
    }
    row(
        s,
        ui,
        Field::Site,
        tr("默认建站目录"),
        tr("新建静态站点时，网站目录默认放在该目录下。"),
    );
    ui.add_space(8.0);
    row(
        s,
        ui,
        Field::Backup,
        tr("默认备份目录"),
        tr("数据库手动备份与计划备份都保存在该目录。更改后原有备份不会自动搬移。"),
    );
    let d = &mut s.views.settings.directories;
    let changed = d.base.as_ref() != Some(&d.draft);
    let valid = [&d.draft.site_dir, &d.draft.backup_dir]
        .iter()
        .all(|v| v.trim().starts_with('/'));
    if !valid {
        widgets::muted(ui, tr("请填写以 / 开头的绝对路径。"));
    }
    let draft = d.draft.clone();
    let busy = s.busy(SAVE);
    ui.horizontal(|ui| {
        if widgets::primary(ui, tr("保存"), changed && valid && !busy) {
            s.act(
                Request::SettingsSet(draft),
                SAVE,
                vec![Slot::Settings, Slot::DbBackups],
            );
        }
        if changed && widgets::button(ui, tr("撤销修改")) {
            let d = &mut s.views.settings.directories;
            if let Some(base) = &d.base {
                d.draft = base.clone();
            }
        }
        if busy {
            ui.spinner();
        }
    });
    if let Some(result) = &s.views.settings.result {
        if s.views.settings.tab == Tab::Directories {
            match result {
                Ok(message) => widgets::status(ui, widgets::Tone::Ok, message),
                Err(message) => {
                    let color = theme::palette(ui).bad;
                    ui.add(egui::Label::new(RichText::new(message).color(color)).wrap());
                }
            }
        }
    }
}

fn row(s: &mut Session, ui: &mut Ui, field: Field, title: &str, description: &str) {
    ui.label(title);
    let mut open = false;
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 30.0),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            // 先放按钮，输入框占用剩余宽度，按钮文字长短都不会溢出
            if s.client.supports(FEATURE_FILES) {
                open = widgets::button(ui, tr("浏览…"));
            }
            ui.add(
                egui::TextEdit::singleline(s.views.settings.directories.value(field))
                    .desired_width(ui.available_width()),
            );
        },
    );
    let color = theme::palette(ui).muted;
    ui.add(egui::Label::new(RichText::new(description).small().color(color)).wrap());
    if open {
        let current = s.views.settings.directories.value(field).clone();
        let target = match field {
            Field::Site => Target::SiteDir,
            Field::Backup => Target::BackupDir,
        };
        s.browse(target, &current);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loading_keeps_edits() {
        let value = |a: &str, b: &str| ServerSettings {
            site_dir: a.into(),
            backup_dir: b.into(),
        };
        let mut d = Directories::default();
        d.loaded(value("/a", "/b"));
        assert_eq!(d.draft, value("/a", "/b"));
        d.draft.site_dir = "/typed".into();
        d.loaded(value("/a2", "/b2"));
        assert_eq!(d.draft, value("/typed", "/b2"));
    }
}
