use super::{status_label, PAGE_SIZE};
use crate::app::{Confirm, Intent, Session, Slot};
use crate::ui::widgets::{self, DialogResult, DialogSpec, Segment};
use crate::ui::{format, Modal};
use eframe::egui::{self, Align, Layout, Ui};
use egui_extras::Column;
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{Request, Response, Run, RunFilter, Trigger};

const FILTERS: [(RunFilter, &str); 4] = [
    (RunFilter::All, "全部"),
    (RunFilter::Active, "进行中"),
    (RunFilter::Success, "成功"),
    (RunFilter::Problem, "失败"),
];

#[derive(Debug)]
pub struct ClearForm {
    job_id: Option<String>,
    days: u32,
}

impl ClearForm {
    pub fn new(job_id: Option<String>) -> Self {
        ClearForm { job_id, days: 7 }
    }
}

pub fn trigger_label(trigger: Trigger) -> &'static str {
    match trigger {
        Trigger::Schedule => tr("定时"),
        Trigger::Manual => tr("手动"),
        Trigger::Retry => tr("重试"),
        Trigger::Parent => tr("父任务"),
        Trigger::Misfire => tr("补执行"),
    }
}

fn job_names(s: &Session) -> Vec<(String, String)> {
    s.job_list()
        .map(|l| {
            l.jobs
                .iter()
                .map(|v| (v.job.id.clone(), v.job.name.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// 状态分段筛选与清理按钮
fn filters(s: &mut Session, ui: &mut Ui) {
    let current = s.views.jobs.run_filter;
    ui.horizontal(|ui| {
        let items: Vec<Segment<RunFilter>> = FILTERS
            .iter()
            .map(|(value, label)| Segment::new(*value, tr(label)))
            .collect();
        if let Some(value) = widgets::segments(ui, current, &items) {
            s.views.jobs.run_filter = value;
            s.views.jobs.run_offset = 0;
            s.data.remove(&Slot::Runs);
            s.reload(Slot::Runs);
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::button(ui, tr("清理记录")) {
                let job = s.views.jobs.run_job.clone();
                s.open_modal(Modal::ClearRuns(ClearForm::new(job)));
            }
        });
    });
    ui.add_space(4.0);
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    filters(s, ui);
    if widgets::pending(s, ui, Slot::Runs) {
        return;
    }
    let Some(Response::Runs(page)) = s.data.get(&Slot::Runs).cloned() else {
        return;
    };
    if page.runs.is_empty() {
        // 清理后当前页可能超出范围
        if page.total > 0 && s.views.jobs.run_offset > 0 {
            s.views.jobs.run_offset = 0;
            s.reload(Slot::Runs);
        }
        widgets::empty(
            ui,
            tr("没有符合条件的执行记录"),
            tr("任务被触发后会显示在这里。"),
            None,
        );
        return;
    }
    // 分页栏固定在底部
    egui::Panel::bottom("run_pages")
        .show_separator_line(false)
        .frame(egui::Frame::NONE.inner_margin(egui::Margin {
            top: 8,
            ..egui::Margin::ZERO
        }))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let size = u64::from(PAGE_SIZE);
                let current = page.offset / size + 1;
                let pages = page.total.div_ceil(size).max(1);
                let mut go = None;
                if ui
                    .add_enabled(page.offset > 0, egui::Button::new(tr("上一页")))
                    .clicked()
                {
                    go = Some(page.offset.saturating_sub(size));
                }
                if ui
                    .add_enabled(current < pages, egui::Button::new(tr("下一页")))
                    .clicked()
                {
                    go = Some(page.offset + size);
                }
                widgets::muted(
                    ui,
                    tf!("第 {} / {} 页，共 {} 条", current, pages, page.total),
                );
                if let Some(offset) = go {
                    s.views.jobs.run_offset = offset;
                    s.reload(Slot::Runs);
                }
            });
        });
    table(s, ui, &page.runs, page.utc_offset);
}

#[derive(Clone, Copy)]
enum Field {
    Status,
    Job,
    Trigger,
    Start,
    Duration,
    Message,
    Actions,
}

fn table(s: &mut Session, ui: &mut Ui, runs: &[Run], offset: i32) {
    let single = s.views.jobs.run_job.is_some();
    let wide = widgets::wide(ui, 760.0);
    let name = Column::remainder().at_least(60.0).clip(true);
    let mut columns = vec![(Field::Status, tr("状态"), widgets::exact(80.0))];
    if !single {
        columns.push((Field::Job, tr("任务"), name));
    }
    // 打开右侧面板后列表变窄，隐藏次要列
    let narrow = ui.available_width() < 600.0;
    if !narrow {
        columns.push((Field::Trigger, tr("触发"), widgets::exact(56.0)));
    }
    columns.push((Field::Start, tr("时间"), widgets::exact(120.0)));
    if !narrow {
        columns.push((Field::Duration, tr("耗时"), widgets::exact(80.0)));
    }
    if single {
        columns.push((Field::Message, tr("说明"), name));
    } else if wide {
        columns.push((
            Field::Message,
            tr("说明"),
            Column::initial(120.0).clip(true),
        ));
    }
    columns.push((Field::Actions, "", widgets::exact(120.0)));
    let headers: Vec<(&str, Column)> = columns.iter().map(|(_, t, c)| (*t, *c)).collect();
    widgets::table(ui, "runs", &headers, runs.len(), |ui, i, col| {
        let run = &runs[i];
        match columns[col].0 {
            Field::Status => {
                let (tone, text) = status_label(run.status);
                widgets::chip(ui, tone, text).on_hover_text(&run.message);
            }
            Field::Job => {
                let name = if run.attempt > 1 {
                    tf!("{}（第 {} 次）", run.job_name, run.attempt)
                } else {
                    run.job_name.clone()
                };
                ui.add(egui::Label::new(name).truncate()).on_hover_text(tf!(
                    "记录 #{}\n参数: {}",
                    run.id,
                    run.params
                ));
            }
            Field::Trigger => widgets::cell(ui, trigger_label(run.trigger)),
            Field::Start => {
                let at = run.started_at.unwrap_or(run.queued_at);
                ui.label(format::short_time(at, offset))
                    .on_hover_text(format::time(at, offset));
            }
            Field::Duration => match (run.started_at, run.finished_at) {
                (Some(a), Some(b)) => widgets::cell(ui, &format::duration(b - a)),
                _ => {
                    widgets::muted(ui, "—");
                }
            },
            Field::Message => {
                let note = if run.attempt > 1 && single {
                    tf!("第 {} 次尝试 {}", run.attempt, run.message)
                } else {
                    run.message.clone()
                };
                widgets::cell(ui, &note);
            }
            Field::Actions => actions(s, ui, run),
        }
    });
}

fn actions(s: &mut Session, ui: &mut Ui, run: &Run) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        let target = format!("run:{}", run.id);
        if s.busy(&target) {
            ui.spinner();
            return;
        }
        if !widgets::row_hot(ui) {
            return;
        }
        if !run.status.finished() && widgets::button(ui, tr("终止")) {
            s.confirm = Some(kill_confirm(run, target));
        }
        if widgets::button(ui, tr("日志")) {
            s.open_log(run.id);
        }
    });
}

pub fn kill_confirm(run: &Run, target: String) -> Confirm {
    let intent = Intent::Send {
        request: Request::RunKill { run_id: run.id },
        target,
        refresh: vec![Slot::Runs, Slot::Jobs],
    };
    Confirm::new(
        tr("终止执行？"),
        tf!(
            "将终止 {} 的记录 #{}，脚本启动的子进程也会一并结束。",
            run.job_name,
            run.id
        ),
        tr("终止执行"),
        intent,
    )
}

pub fn clear(s: &mut Session, ui: &mut Ui, f: &mut ClearForm) -> bool {
    let scope = f
        .job_id
        .as_ref()
        .and_then(|id| job_names(s).into_iter().find(|j| &j.0 == id))
        .map_or(tr("全部任务").to_string(), |j| tf!("任务 {}", j.1));
    let spec = DialogSpec {
        title: tr("清理执行记录"),
        verb: tr("清理记录"),
        busy: s.submitting(),
        blocked: None,
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        ui.label(tf!("范围：{}", scope));
        for (days, label) in [
            (30, tr("30 天以前的记录")),
            (7, tr("7 天以前的记录")),
            (1, tr("1 天以前的记录")),
            (0, tr("全部已结束的记录")),
        ] {
            ui.radio_value(&mut f.days, days, label);
        }
        widgets::muted(ui, tr("记录和日志删除后无法找回。"));
    });
    if result == DialogResult::Submit {
        let request = Request::RunClear {
            job_id: f.job_id.clone(),
            before_days: f.days,
        };
        s.submit(request, vec![Slot::Runs, Slot::Jobs]);
    }
    result != DialogResult::Close
}
