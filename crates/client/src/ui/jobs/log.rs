//! 执行日志查看，执行中自动追加。

use super::{runs::kill_confirm, runs::trigger_label, status_label};
use crate::app::{LogView, Session};
use crate::ui::{dock, format, widgets};
use eframe::egui::Ui;
use ops_client::i18n::tr;
use ops_client::tf;

pub fn show(s: &mut Session, ui: &mut Ui, view: &mut LogView) {
    dock::pane_title(ui, &view.title());
    let mut kill = false;
    ui.horizontal_wrapped(|ui| {
        if let Some(run) = &view.run {
            let (tone, text) = status_label(run.status);
            widgets::chip(ui, tone, text);
        }
        widgets::search(ui, &mut view.filter, tr("筛选行"));
        if widgets::button(ui, tr("复制全部")) {
            ui.ctx().copy_text(view.text.clone());
        }
        if view.run.as_ref().is_some_and(|r| !r.status.finished()) {
            kill = widgets::button(ui, tr("终止执行"));
        }
    });
    if let Some(run) = &view.run {
        let offset = view.utc_offset;
        let mut info = tf!(
            "{}触发，第 {} 次尝试，{}",
            trigger_label(run.trigger),
            run.attempt,
            format::time(run.started_at.unwrap_or(run.queued_at), offset)
        );
        if let (Some(a), Some(b)) = (run.started_at, run.finished_at) {
            info.push_str(&tf!("，耗时 {}", format::duration(b - a)));
        }
        if !run.message.is_empty() {
            info.push_str(&tf!("，{}", run.message));
        }
        widgets::muted(ui, info);
    }
    if !view.complete {
        ui.horizontal(|ui| {
            ui.spinner();
            widgets::muted(ui, tr("日志自动更新中，关闭标签不会终止任务。"));
        });
    }
    ui.add_space(4.0);
    let shown = if view.filter.trim().is_empty() {
        view.text.clone()
    } else {
        view.text
            .lines()
            .filter(|l| widgets::matches(&view.filter, &[l]))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let hint = if view.text.is_empty() {
        tr("还没有输出")
    } else {
        tr("没有匹配的内容")
    };
    crate::ui::shell::code_box(ui, &shown, hint);
    if let Some(run) = view.run.as_ref().filter(|_| kill) {
        s.confirm = Some(kill_confirm(run, format!("run:{}", run.id)));
    }
}
