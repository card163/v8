//! 左栏任务列表。

use super::{select, status_label};
use crate::app::{Session, Slot};
use crate::ui::theme::{palette, Palette};
use crate::ui::{format, widgets, Modal};
use eframe::egui::{self, Color32, Ui};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::JobView;

fn lamp(p: &Palette, view: &JobView) -> Color32 {
    use ops_proto::RunStatus::{Failed, Lost, Success, Timeout};
    if view.running > 0 {
        return p.warn;
    }
    match view.last_run.as_ref().map(|r| r.status) {
        Some(Success) => p.ok,
        Some(Failed | Timeout | Lost) => p.bad,
        _ => p.border_strong,
    }
}

fn meta(view: &JobView, offset: i32) -> String {
    let schedule = format::schedule(&view.job.schedule);
    if !view.job.enabled {
        return tf!("{}，已停止调度", schedule);
    }
    match view.next_fire {
        Some(t) => tf!("{}，下次 {}", schedule, format::short_time(t, offset)),
        None => schedule,
    }
}

fn state_text(view: &JobView) -> String {
    if view.running > 0 {
        return tr("执行中").into();
    }
    match &view.last_run {
        Some(run) => tf!("最近一次{}", status_label(run.status).1),
        None => tr("尚未执行").into(),
    }
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    if widgets::pending(s, ui, Slot::Jobs) {
        return;
    }
    let Some(list) = s.job_list().cloned() else {
        return;
    };
    if widgets::side_head(
        ui,
        tr("任务"),
        list.jobs.len(),
        tr("新建"),
        &mut s.views.jobs.filter,
        tr("按名称或描述搜索"),
    ) {
        s.open_modal(Modal::Job(Box::default()));
    }
    let filter = s.views.jobs.filter.clone();
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let all = s.views.jobs.run_job.is_none();
            let (response, _) =
                widgets::list_item(ui, tr("全部任务"), tr("执行记录与运行报表"), all, None, 0.0);
            if response.clicked() {
                select(s, None);
            }
            let p = palette(ui);
            for view in &list.jobs {
                if !widgets::matches(&filter, &[&view.job.name, &view.job.description]) {
                    continue;
                }
                let selected = s.views.jobs.run_job.as_ref() == Some(&view.job.id);
                let (response, _) = widgets::list_item(
                    ui,
                    &view.job.name,
                    &meta(view, list.utc_offset),
                    selected,
                    Some(lamp(p, view)),
                    0.0,
                );
                if response.on_hover_text(state_text(view)).clicked() {
                    select(s, Some(view.job.id.clone()));
                }
            }
            if list.jobs.is_empty() {
                ui.add_space(16.0);
                ui.vertical_centered(|ui| widgets::muted(ui, tr("还没有任务")));
            }
        });
}
