//! 单个任务：标题、配置摘要与它的执行记录。

use super::{editor::JobForm, runs};
use crate::app::{Confirm, Intent, Session, Slot};
use crate::ui::widgets::{self, DialogResult, DialogSpec};
use crate::ui::{format, Modal};
use eframe::egui::{self, Align, Layout, RichText, Ui};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{Blocking, Job, JobKind, JobView, Misfire, Request, Schedule};

#[derive(Debug)]
pub struct TriggerForm {
    id: String,
    name: String,
    params: String,
}

impl TriggerForm {
    pub fn name(&self) -> &str {
        &self.name
    }
}

fn kind(job: &Job) -> &'static str {
    match job.kind {
        JobKind::Shell => tr("Shell 脚本"),
        JobKind::Python => tr("Python 脚本"),
        JobKind::Http => tr("HTTP 请求"),
        JobKind::Backup => tr("备份数据库"),
    }
}

fn facts(job: &Job, view: &JobView, offset: i32, children: String) -> Vec<(&'static str, String)> {
    let next = view
        .next_fire
        .map_or("—".to_string(), |t| format::time(t, offset));
    let timeout = match job.timeout_secs {
        0 => tr("不限时").to_string(),
        s => format::duration(s as i64),
    };
    let retry = match job.retries {
        0 => tr("不重试").to_string(),
        n => tf!("最多 {} 次，间隔 {} 秒", n, job.retry_interval_secs),
    };
    let blocking = match job.blocking {
        Blocking::Serial => tr("排队等待").to_string(),
        Blocking::DiscardLater => tr("丢弃本次").to_string(),
        Blocking::CoverEarlier => tr("终止上一次").to_string(),
        Blocking::Parallel => tf!("后台并发，最多 {} 个", job.max_parallel),
    };
    let mut list = vec![
        (tr("触发方式"), format::schedule_raw(&job.schedule)),
        (tr("下次执行"), next),
        (tr("超时"), timeout),
        (tr("失败重试"), retry),
        (tr("上次未结束时"), blocking.to_string()),
    ];
    if job.schedule != Schedule::Manual {
        let missed = match job.misfire {
            Misfire::Skip => tr("忽略"),
            Misfire::FireOnce => tr("补执行一次"),
        };
        list.push((tr("错过触发时"), missed.to_string()));
    }
    if job.kind == JobKind::Backup {
        let target = match job.backup.database.as_str() {
            "" => tr("全部数据库"),
            name => name,
        };
        list.push((
            tr("备份内容"),
            tf!("{}，保留最新 {} 份", target, job.backup.keep),
        ));
    }
    if !children.is_empty() {
        list.push((tr("成功后触发"), children));
    }
    if !job.alert_webhook.is_empty() {
        // 地址中通常带有机器人密钥，不直接展示
        let when = if job.notify_success {
            tr("成功和失败都通知")
        } else {
            tr("失败时通知")
        };
        list.push((tr("消息通知"), when.to_string()));
    }
    list
}

pub fn show(s: &mut Session, ui: &mut Ui, view: &JobView) {
    let job = &view.job;
    let offset = s.job_list().map_or(0, |l| l.utc_offset);
    let target = format!("job:{}", job.id);
    widgets::header(ui, &job.name, |ui| {
        if widgets::primary(ui, tr("执行一次"), true) {
            s.open_modal(Modal::Trigger(TriggerForm {
                id: job.id.clone(),
                name: job.name.clone(),
                params: job.params.clone(),
            }));
        }
        ui.menu_button(tr("更多"), |ui| {
            if widgets::button(ui, tr("复制为新任务…")) {
                let copy = Job {
                    id: String::new(),
                    name: tf!("{} 副本", job.name),
                    enabled: false,
                    ..job.clone()
                };
                s.open_modal(Modal::Job(Box::new(JobForm::edit(copy))));
                ui.close();
            }
            if widgets::menu_danger(ui, tr("删除任务…")) {
                let intent = Intent::Send {
                    request: Request::JobDelete { id: job.id.clone() },
                    target: target.clone(),
                    refresh: vec![Slot::Jobs],
                };
                s.confirm = Some(Confirm::new(
                    tr("删除任务？"),
                    tf!("任务 {} 及其全部执行记录和日志将永久删除。", job.name),
                    tr("删除任务"),
                    intent,
                ));
                ui.close();
            }
        });
        if widgets::button(ui, tr("编辑")) {
            s.open_modal(Modal::Job(Box::new(JobForm::edit(job.clone()))));
        }
        if widgets::button(ui, tr("刷新")) {
            crate::ui::refresh(s);
        }
    });
    ui.horizontal(|ui| {
        let free = !s.busy(&target);
        if widgets::toggle(ui, job.enabled, tr("启动调度"), free) {
            let request = Request::JobSetEnabled {
                id: job.id.clone(),
                enabled: !job.enabled,
            };
            s.act(request, target.clone(), vec![Slot::Jobs]);
        }
        ui.label(if job.enabled {
            tr("调度中")
        } else {
            tr("已停止调度")
        });
        let mut about = tf!("{}，以 {} 身份运行", kind(job), job.user);
        if !job.description.is_empty() {
            about.push_str(&tf!("，{}", job.description));
        }
        ui.add_space(10.0);
        let color = crate::ui::theme::palette(ui).muted;
        ui.add(egui::Label::new(RichText::new(about).color(color)).truncate());
    });
    let children = s
        .job_list()
        .map(|l| {
            job.children
                .iter()
                .filter_map(|id| l.jobs.iter().find(|v| &v.job.id == id))
                .map(|v| v.job.name.clone())
                .collect::<Vec<_>>()
                .join(tr("、"))
        })
        .unwrap_or_default();
    let list = facts(job, view, offset, children);
    ui.add_space(4.0);
    widgets::card(ui, |ui| {
        // 宽度足够时分两列排列
        let columns = if ui.available_width() > 640.0 { 2 } else { 1 };
        egui::Grid::new("job_facts")
            .num_columns(columns * 2)
            .spacing([18.0, 4.0])
            .show(ui, |ui| {
                for (i, (name, value)) in list.iter().enumerate() {
                    widgets::muted(ui, *name);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.set_min_width(220.0);
                        ui.label(value);
                    });
                    if (i + 1) % columns == 0 {
                        ui.end_row();
                    }
                }
            });
    });
    ui.add_space(8.0);
    runs::show(s, ui);
}

pub fn trigger(s: &mut Session, ui: &mut Ui, f: &mut TriggerForm) -> bool {
    let title = tf!("执行一次：{}", f.name);
    let spec = DialogSpec {
        title: &title,
        verb: tr("立即执行"),
        busy: s.submitting(),
        blocked: None,
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        widgets::field(ui, tr("本次参数（可选）"), &mut f.params, "");
        widgets::muted(ui, tr("脚本中通过 $1 或环境变量 OPS_PARAM 读取。"));
    });
    if result == DialogResult::Submit {
        let request = Request::JobTrigger {
            id: f.id.clone(),
            params: Some(f.params.clone()),
        };
        s.submit(request, vec![Slot::Jobs, Slot::Runs]);
    }
    result != DialogResult::Close
}
