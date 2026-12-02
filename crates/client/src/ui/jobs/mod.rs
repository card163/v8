//! 任务调度页面：左栏任务列表，右侧为单个任务或全部任务的记录与报表。

mod detail;
mod editor;
mod import;
mod list;
mod log;
mod period;
mod report;
mod runs;

use super::widgets::{self, Tone};
use super::Modal;
use crate::app::{Session, Slot};
use eframe::egui::Ui;
use ops_client::i18n::tr;
use ops_proto::{Request, RunFilter, RunStatus};

pub use detail::{trigger, TriggerForm};
pub use editor::{edit, JobForm};
pub use import::{import, ImportForm};
pub use log::show as log_view;
pub use runs::{clear, ClearForm};

/// 查看全部任务时的页签
#[derive(Default, Clone, Copy, PartialEq)]
pub enum Tab {
    #[default]
    Runs,
    Report,
}

pub struct State {
    pub tab: Tab,
    filter: String,
    /// 选中的任务（同时作为执行记录的筛选条件）；`None` 表示全部任务
    pub run_job: Option<String>,
    pub run_filter: RunFilter,
    pub run_offset: u64,
    pub report_days: u32,
}

impl Default for State {
    fn default() -> Self {
        State {
            tab: Tab::default(),
            filter: String::new(),
            run_job: None,
            run_filter: RunFilter::All,
            run_offset: 0,
            report_days: 14,
        }
    }
}

pub const PAGE_SIZE: u32 = 50;

pub fn shows_runs(state: &State) -> bool {
    state.run_job.is_some() || state.tab == Tab::Runs
}

pub fn status_label(status: RunStatus) -> (Tone, &'static str) {
    match status {
        RunStatus::Queued => (Tone::Idle, tr("排队中")),
        RunStatus::Running => (Tone::Warn, tr("执行中")),
        RunStatus::Success => (Tone::Ok, tr("成功")),
        RunStatus::Failed => (Tone::Bad, tr("失败")),
        RunStatus::Timeout => (Tone::Bad, tr("超时")),
        RunStatus::Killed => (Tone::Idle, tr("已终止")),
        RunStatus::Discarded => (Tone::Idle, tr("已丢弃")),
        RunStatus::Lost => (Tone::Bad, tr("结果未知")),
    }
}

pub fn refresh(s: &mut Session) {
    s.reload(Slot::Jobs);
    if shows_runs(&s.views.jobs) {
        s.reload(Slot::Runs);
    } else {
        s.reload(Slot::Report);
    }
}

/// 选择左栏中的任务
fn select(s: &mut Session, job: Option<String>) {
    if s.views.jobs.run_job == job {
        return;
    }
    s.views.jobs.run_job = job;
    s.views.jobs.run_offset = 0;
    s.views.jobs.run_filter = RunFilter::All;
    s.data.remove(&Slot::Runs);
    refresh(s);
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    widgets::side_panel(ui, "job_list", |ui| list::show(s, ui));
    widgets::main_area(ui, |ui| {
        let selected = s.views.jobs.run_job.clone();
        let view = selected.as_ref().and_then(|id| {
            s.job_list()
                .and_then(|l| l.jobs.iter().find(|v| &v.job.id == id))
                .cloned()
        });
        match view {
            Some(view) => detail::show(s, ui, &view),
            None => {
                // 选中的任务已被删除
                if selected.is_some() && s.job_list().is_some() && !s.loading(Slot::Jobs) {
                    select(s, None);
                }
                overview(s, ui);
            }
        }
    });
}

fn overview(s: &mut Session, ui: &mut Ui) {
    widgets::header(ui, tr("任务调度"), |ui| {
        if widgets::primary(ui, tr("新建任务"), true) {
            s.open_modal(Modal::Job(Box::default()));
        }
        if widgets::button(ui, tr("迁移系统计划任务")) {
            s.reload(Slot::CronEntries);
            s.open_modal(Modal::CronImport(ImportForm::new()));
        }
        if widgets::button(ui, tr("系统 crontab")) {
            s.output(tr("系统中的 crontab（只读）"), Request::CronSystem);
        }
        if widgets::button(ui, tr("刷新")) {
            super::refresh(s);
        }
    });
    let items = [(Tab::Runs, tr("执行记录")), (Tab::Report, tr("运行报表"))];
    if widgets::tabs(ui, &mut s.views.jobs.tab, &items) {
        refresh(s);
    }
    match s.views.jobs.tab {
        Tab::Runs => runs::show(s, ui),
        Tab::Report => report::show(s, ui),
    }
}
