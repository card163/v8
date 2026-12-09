//! 把系统 crontab 中的计划任务迁移到任务调度。

use crate::app::{Session, Slot};
use crate::ui::widgets::{self, DialogResult, DialogSpec};
use eframe::egui::{self, RichText, Ui};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{CronEntry, Request};
use std::collections::BTreeSet;

#[derive(Debug)]
pub struct ImportForm {
    selected: BTreeSet<String>,
    /// 已经按读到的内容预选过
    initialized: bool,
    comment_out: bool,
}

impl ImportForm {
    pub fn new() -> Self {
        ImportForm {
            selected: BTreeSet::new(),
            initialized: false,
            // 不注释掉原来的行，迁移后同一个任务会被 cron 和调度各执行一次
            comment_out: true,
        }
    }
}

impl Default for ImportForm {
    fn default() -> Self {
        Self::new()
    }
}

/// 预选：能迁移、且不是系统软件包自带的
fn preselect(entries: &[CronEntry]) -> BTreeSet<String> {
    entries
        .iter()
        .filter(|e| e.unsupported.is_none() && !e.packaged)
        .map(|e| e.id.clone())
        .collect()
}

pub fn import(s: &mut Session, ui: &mut Ui, f: &mut ImportForm) -> bool {
    let loaded = s.data.contains_key(&Slot::CronEntries);
    let entries: Vec<CronEntry> = s.cron_entries().to_vec();
    if loaded && !f.initialized {
        f.initialized = true;
        f.selected = preselect(&entries);
    }
    // 重新读取后不存在的条目不再保留选择
    f.selected.retain(|id| entries.iter().any(|e| &e.id == id));
    let blocked = if !loaded {
        Some(tr("正在读取…"))
    } else if f.selected.is_empty() {
        Some(tr("请选择要迁移的计划任务"))
    } else {
        None
    };
    let spec = DialogSpec {
        title: tr("迁移系统计划任务"),
        verb: tr("迁移所选任务"),
        busy: s.submitting(),
        blocked,
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        widgets::muted(
            ui,
            tr("把系统 crontab 里的任务变成任务调度中的任务：保持原来的用户、时间和命令，可以查看执行记录、失败重试和通知。系统软件包自带的计划任务（如 certbot、php）默认不选。"),
        );
        ui.add_space(6.0);
        if !loaded {
            ui.spinner();
            return;
        }
        if entries.is_empty() {
            widgets::muted(ui, tr("没有发现可迁移的计划任务。"));
            return;
        }
        let mut file = "";
        for e in &entries {
            if e.file != file {
                file = &e.file;
                ui.add_space(6.0);
                ui.label(RichText::new(file).strong());
            }
            ui.horizontal_wrapped(|ui| {
                let mut on = f.selected.contains(&e.id);
                let enabled = e.unsupported.is_none();
                if ui
                    .add_enabled(enabled, egui::Checkbox::without_text(&mut on))
                    .changed()
                {
                    if on {
                        f.selected.insert(e.id.clone());
                    } else {
                        f.selected.remove(&e.id);
                    }
                }
                ui.label(RichText::new(format!("{}  {}", e.schedule, e.user)).monospace());
                if e.packaged {
                    widgets::chip(ui, widgets::Tone::Idle, tr("系统自带"));
                }
                if let Some(name) = &e.name {
                    ui.label(RichText::new(name).strong());
                }
                ui.add(egui::Label::new(RichText::new(&e.command).monospace()).wrap());
            });
            if let Some(why) = &e.unsupported {
                widgets::status(ui, widgets::Tone::Warn, why);
            }
        }
        ui.add_space(10.0);
        ui.checkbox(
            &mut f.comment_out,
            tr("迁移后注释掉原来的行（推荐，原文件会备份为 .opsd-bak）"),
        );
        if !f.comment_out {
            widgets::status(
                ui,
                widgets::Tone::Warn,
                tr("不注释的话，同一个任务会被 cron 和任务调度各执行一次。"),
            );
        }
        widgets::muted(
            ui,
            tf!(
                "已选 {} 个。迁移后的任务不限制执行时长，上一次没结束时丢弃新的触发。",
                f.selected.len()
            ),
        );
    });
    if result == DialogResult::Submit {
        let request = Request::CronImport {
            ids: f.selected.iter().cloned().collect(),
            comment_out: f.comment_out,
        };
        s.submit(request, vec![Slot::Jobs, Slot::CronEntries]);
    }
    result != DialogResult::Close
}
