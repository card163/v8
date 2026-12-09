//! 新建 / 编辑任务对话框。

use super::period::{self, Period};
use crate::app::{Session, Slot};
use crate::ui::widgets::{self, DialogResult, DialogSpec};
use crate::ui::{format, theme};
use eframe::egui::{self, RichText, Ui};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{Blocking, Job, JobKind, Misfire, Request, Response, Schedule, FEATURE_BACKUP_JOB};
use std::time::{Duration, Instant};

/// 停止输入这么久之后向服务器请求预览
const PREVIEW_DELAY: Duration = Duration::from_millis(500);

const CRON_PRESETS: [(&str, &str); 6] = [
    ("每 10 秒", "*/10 * * * * *"),
    ("每 5 分钟", "0 */5 * * * *"),
    ("每小时", "0 0 * * * *"),
    ("每天 3 点", "0 0 3 * * *"),
    ("每周一", "0 0 3 * * MON"),
    ("每月 1 日", "0 0 3 1 * *"),
];

const SYSTEM_DBS: [&str; 4] = ["mysql", "information_schema", "performance_schema", "sys"];

const KINDS: [(JobKind, &str); 4] = [
    (JobKind::Shell, "Shell 脚本"),
    (JobKind::Python, "Python 脚本"),
    (JobKind::Http, "访问 URL"),
    (JobKind::Backup, "备份数据库"),
];

/// 通过 Webhook 发送哪些执行结果
#[derive(Debug, Clone, Copy, PartialEq)]
enum Notify {
    None,
    Failure,
    Always,
}

const NOTIFIES: [(Notify, &str); 3] = [
    (Notify::None, "不接收任何消息通知"),
    (Notify::Failure, "任务失败时通知"),
    (Notify::Always, "成功和失败都通知"),
];

const UNITS: [(u64, &str); 4] = [(1, "秒"), (60, "分钟"), (3600, "小时"), (86400, "天")];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Period,
    Cron,
    Interval,
    Manual,
}

#[derive(Debug)]
pub struct JobForm {
    job: Job,
    mode: Mode,
    period: Period,
    notify: Notify,
    /// 自动生成的任务名称；用户改过名称后不再覆盖
    auto_name: String,
    cron: String,
    every: u64,
    unit: u64,
    headers: String,
    /// 已请求预览的调度
    requested: Option<Schedule>,
    typed_at: Option<Instant>,
    seen: Option<Schedule>,
    /// 接下来的触发时间与时区偏移，或错误原因
    preview: Option<Result<(Vec<i64>, i32), String>>,
}

impl Default for JobForm {
    fn default() -> Self {
        JobForm::edit(Job::default())
    }
}

impl JobForm {
    pub fn edit(job: Job) -> Self {
        let mut form = JobForm {
            mode: Mode::Cron,
            period: Period::default(),
            notify: match (job.alert_webhook.is_empty(), job.notify_success) {
                (true, _) => Notify::None,
                (false, false) => Notify::Failure,
                (false, true) => Notify::Always,
            },
            auto_name: String::new(),
            cron: "0 0 3 * * *".into(),
            every: 10,
            unit: 60,
            headers: job.http.headers.join("\n"),
            requested: None,
            typed_at: None,
            seen: None,
            preview: None,
            job,
        };
        match &form.job.schedule {
            Schedule::Cron(text) => {
                form.cron = text.clone();
                if let Some(period) = Period::parse(text) {
                    (form.mode, form.period) = (Mode::Period, period);
                }
            }
            Schedule::Interval { secs } => {
                form.mode = Mode::Interval;
                // 选能整除的最大单位
                let unit = UNITS
                    .iter()
                    .rev()
                    .find(|(u, _)| secs % u == 0)
                    .map_or(1, |u| u.0);
                (form.every, form.unit) = (secs / unit, unit);
            }
            Schedule::Manual => form.mode = Mode::Manual,
        }
        // 编辑时名称若仍是自动生成的，继续跟随所选数据库
        if form.job.kind == JobKind::Backup && form.job.name == backup_name(&form.job) {
            form.auto_name.clone_from(&form.job.name);
        }
        form
    }

    fn schedule(&self) -> Schedule {
        match self.mode {
            Mode::Period => Schedule::Cron(self.period.cron()),
            Mode::Cron => Schedule::Cron(self.cron.trim().to_string()),
            Mode::Interval => Schedule::Interval {
                secs: self.every.saturating_mul(self.unit),
            },
            Mode::Manual => Schedule::Manual,
        }
    }

    pub fn id(&self) -> Option<&str> {
        (!self.job.id.is_empty()).then_some(self.job.id.as_str())
    }

    pub fn title(&self) -> String {
        match self.id() {
            Some(_) => tf!("编辑 {}", self.job.name),
            None => tr("新建任务").into(),
        }
    }

    /// 用户可编辑内容的摘要（不含预览状态）
    pub fn signature(&self) -> String {
        format!(
            "{:?}|{:?}|{:?}|{:?}|{}|{}|{}|{}",
            self.job,
            self.mode,
            self.period,
            self.notify,
            self.cron,
            self.every,
            self.unit,
            self.headers
        )
    }

    /// 只接受与当前内容一致的预览结果
    pub fn previewed(&mut self, schedule: Schedule, result: Result<(Vec<i64>, i32), String>) {
        if schedule == self.schedule() {
            self.preview = Some(result);
        }
    }

    fn result(&self) -> Job {
        let mut job = self.job.clone();
        job.name = job.name.trim().to_string();
        job.schedule = self.schedule();
        job.alert_webhook = job.alert_webhook.trim().to_string();
        if self.notify == Notify::None {
            job.alert_webhook.clear();
        }
        job.notify_success = self.notify == Notify::Always;
        job.http.url = job.http.url.trim().to_string();
        job.http.headers = self
            .headers
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        job
    }

    fn blocked(&self) -> Option<&'static str> {
        let job = &self.job;
        if job.name.trim().is_empty() {
            Some(tr("请填写任务名称"))
        } else if job.user.trim().is_empty() {
            Some(tr("请填写运行用户"))
        } else if self.mode == Mode::Cron && self.cron.trim().is_empty() {
            Some(tr("请填写 cron 表达式"))
        } else if job.kind == JobKind::Http && !job.http.url.trim().starts_with("http") {
            Some(tr("请填写以 http:// 或 https:// 开头的请求地址"))
        } else if matches!(job.kind, JobKind::Shell | JobKind::Python)
            && job.script.trim().is_empty()
        {
            Some(tr("请填写脚本内容"))
        } else if self.notify != Notify::None && !job.alert_webhook.trim().starts_with("http") {
            Some(tr("请填写接收通知的 Webhook 地址"))
        } else {
            None
        }
    }
}

fn backup_name(job: &Job) -> String {
    let target = match job.backup.database.as_str() {
        "" => tr("全部"),
        name => name,
    };
    tf!("备份数据库[{}]", target)
}

/// 备份任务在名称留空或仍为自动名称时，随所选数据库更新名称
fn sync_name(f: &mut JobForm) {
    let automatic = f.job.name.is_empty() || f.job.name == f.auto_name;
    if f.job.kind == JobKind::Backup {
        if automatic {
            f.auto_name = backup_name(&f.job);
            f.job.name.clone_from(&f.auto_name);
        }
    } else if !f.auto_name.is_empty() && automatic {
        f.job.name.clear();
        f.auto_name.clear();
    }
}

fn heading(ui: &mut Ui, text: &str) {
    ui.add_space(8.0);
    ui.label(RichText::new(text).font(theme::bold(14.0)));
}

/// 调度内容稳定后请求服务器计算触发时间
fn request_preview(s: &mut Session, ctx: &eframe::egui::Context, f: &mut JobForm) {
    let schedule = f.schedule();
    if f.seen.as_ref() != Some(&schedule) {
        // 首次打开时立即请求
        f.typed_at = f.seen.is_some().then(Instant::now);
        f.seen = Some(schedule.clone());
        f.preview = None;
    }
    if f.mode == Mode::Manual || f.requested.as_ref() == Some(&schedule) {
        return;
    }
    let waited = f.typed_at.map_or(PREVIEW_DELAY, |t| t.elapsed());
    if waited < PREVIEW_DELAY {
        ctx.request_repaint_after(PREVIEW_DELAY - waited);
        return;
    }
    f.requested = Some(schedule.clone());
    s.preview(schedule);
}

fn schedule_section(ui: &mut Ui, f: &mut JobForm) {
    heading(ui, tr("执行周期"));
    ui.horizontal_wrapped(|ui| {
        let before = f.mode;
        ui.radio_value(&mut f.mode, Mode::Period, tr("常用周期"));
        if before != Mode::Period && f.mode == Mode::Period {
            // 当前表达式能识别时沿用
            if let Some(period) = Period::parse(&f.cron) {
                f.period = period;
            }
        }
        ui.radio_value(&mut f.mode, Mode::Cron, tr("Cron 表达式"));
        ui.radio_value(&mut f.mode, Mode::Interval, tr("固定间隔"));
        ui.radio_value(&mut f.mode, Mode::Manual, tr("仅手动 / 子任务"));
        if before == Mode::Period && f.mode != Mode::Period {
            f.cron = f.period.cron();
        }
    });
    match f.mode {
        Mode::Period => period::show(ui, &mut f.period),
        Mode::Cron => {
            widgets::field(
                ui,
                tr("秒 分 时 日 月 周（也可省略秒）"),
                &mut f.cron,
                "0 0 3 * * *",
            );
            ui.horizontal_wrapped(|ui| {
                for (label, value) in CRON_PRESETS {
                    if ui.selectable_label(f.cron == value, tr(label)).clicked() {
                        f.cron = value.into();
                    }
                }
            });
        }
        Mode::Interval => {
            ui.horizontal(|ui| {
                ui.label(tr("每隔"));
                ui.add(egui::DragValue::new(&mut f.every).range(1..=100_000));
                let current = UNITS
                    .iter()
                    .find(|u| u.0 == f.unit)
                    .map_or(tr("秒"), |u| tr(u.1));
                egui::ComboBox::from_id_salt("interval_unit")
                    .selected_text(current)
                    .width(80.0)
                    .show_ui(ui, |ui| {
                        for (value, label) in UNITS {
                            ui.selectable_value(&mut f.unit, value, tr(label));
                        }
                    });
                ui.label(tr("执行一次"));
            });
        }
        Mode::Manual => {
            widgets::muted(ui, tr("不会定时触发，只能手动执行或由父任务触发。"));
            return;
        }
    }
    match &f.preview {
        Some(Ok((times, offset))) => {
            let list: Vec<String> = times.iter().map(|t| format::time(*t, *offset)).collect();
            widgets::muted(
                ui,
                tf!("接下来的执行时间（服务器时间）:\n{}", list.join("\n")),
            );
        }
        Some(Err(e)) => {
            let color = theme::palette(ui).bad;
            ui.add(egui::Label::new(RichText::new(e).color(color)).wrap());
        }
        None => {
            widgets::muted(ui, tr("正在计算执行时间…"));
        }
    }
    ui.horizontal(|ui| {
        ui.label(tr("错过触发时"));
        ui.radio_value(&mut f.job.misfire, Misfire::Skip, tr("忽略"));
        ui.radio_value(&mut f.job.misfire, Misfire::FireOnce, tr("补执行一次"));
    });
}

fn content_section(ui: &mut Ui, f: &mut JobForm, backup: bool, databases: &Databases) {
    heading(ui, tr("执行内容"));
    ui.label(tr("任务类型"));
    let current = KINDS
        .iter()
        .find(|k| k.0 == f.job.kind)
        .map_or("", |k| tr(k.1));
    egui::ComboBox::from_id_salt("job_kind")
        .selected_text(current)
        .width(180.0)
        .show_ui(ui, |ui| {
            for (value, label) in KINDS {
                // 旧版服务端不认识备份任务
                if value != JobKind::Backup || backup {
                    ui.selectable_value(&mut f.job.kind, value, tr(label));
                }
            }
        });
    if f.job.kind == JobKind::Backup {
        backup_fields(ui, f, databases);
        return;
    }
    if f.job.kind == JobKind::Http {
        ui.label(tr("请求方法"));
        egui::ComboBox::from_id_salt("http_method")
            .selected_text(f.job.http.method.clone())
            .width(110.0)
            .show_ui(ui, |ui| {
                for m in ["GET", "POST", "PUT", "DELETE", "HEAD"] {
                    ui.selectable_value(&mut f.job.http.method, m.to_string(), m);
                }
            });
        widgets::field(
            ui,
            tr("请求地址"),
            &mut f.job.http.url,
            "https://example.com/api/task?p=${param}",
        );
        widgets::area(
            ui,
            tr("请求头，每行一个"),
            &mut f.headers,
            "Authorization: Bearer ...",
            2,
        );
        widgets::area(
            ui,
            tr("请求体"),
            &mut f.job.http.body,
            "{\"p\": \"${param}\"}",
            3,
        );
        widgets::muted(ui, tr("返回 2xx 状态码视为成功。"));
    } else {
        let hint = if f.job.kind == JobKind::Python {
            "import os\nprint(os.environ['OPS_PARAM'])"
        } else {
            tr("echo \"参数: $1\"")
        };
        widgets::area(ui, tr("脚本"), &mut f.job.script, hint, 9);
    }
    widgets::field(ui, tr("默认参数"), &mut f.job.params, tr("可选"));
}

/// 服务器上的数据库列表；读取失败时给出原因
type Databases = Option<Result<Vec<String>, String>>;

fn backup_fields(ui: &mut Ui, f: &mut JobForm, databases: &Databases) {
    ui.label(tr("数据库类型"));
    egui::ComboBox::from_id_salt("backup_engine")
        .selected_text("MySQL / MariaDB")
        .width(180.0)
        .show_ui(ui, |ui| {
            let _ = ui.selectable_label(true, "MySQL / MariaDB");
        });
    ui.label(tr("数据库"));
    let selected = match f.job.backup.database.as_str() {
        "" => tr("全部[所有数据库]"),
        name => name,
    }
    .to_string();
    egui::ComboBox::from_id_salt("backup_database")
        .selected_text(selected)
        .width(ui.available_width().min(320.0))
        .show_ui(ui, |ui| {
            let value = &mut f.job.backup.database;
            ui.selectable_value(value, String::new(), tr("全部[所有数据库]"));
            if let Some(Ok(names)) = databases {
                for name in names {
                    ui.selectable_value(value, name.clone(), name);
                }
            }
        });
    match databases {
        None => {
            widgets::muted(ui, tr("正在读取数据库列表…"));
        }
        Some(Err(e)) => {
            let color = theme::palette(ui).bad;
            let text = tf!("读取数据库列表失败：{}", e);
            ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
        }
        Some(Ok(_)) => {}
    }
    ui.label(tr("备份到"));
    egui::ComboBox::from_id_salt("backup_target")
        .selected_text(tr("服务器磁盘"))
        .width(180.0)
        .show_ui(ui, |ui| {
            let _ = ui.selectable_label(true, tr("服务器磁盘"));
        });
    ui.horizontal(|ui| {
        ui.label(tr("保留最新"));
        ui.add(egui::DragValue::new(&mut f.job.backup.keep).range(1..=365));
        ui.label(tr("份"));
    });
    widgets::muted(
        ui,
        tr("每个数据库单独备份为压缩文件，可在“数据库 - 备份”中恢复。超出份数时只删除本任务生成的旧备份。"),
    );
}

fn notify_section(ui: &mut Ui, f: &mut JobForm) {
    heading(ui, tr("消息通知"));
    let current = NOTIFIES
        .iter()
        .find(|n| n.0 == f.notify)
        .map_or("", |n| tr(n.1));
    egui::ComboBox::from_id_salt("job_notify")
        .selected_text(current)
        .width(180.0)
        .show_ui(ui, |ui| {
            for (value, label) in NOTIFIES {
                ui.selectable_value(&mut f.notify, value, tr(label));
            }
        });
    if f.notify != Notify::None {
        widgets::field(
            ui,
            tr("Webhook 地址"),
            &mut f.job.alert_webhook,
            tr("钉钉、企业微信、飞书机器人或自定义地址"),
        );
        widgets::muted(
            ui,
            tr("失败通知在重试用尽后发送。钉钉机器人如设置关键词，请包含 opsd。"),
        );
    }
}

fn advanced_section(ui: &mut Ui, f: &mut JobForm, others: &[(String, String)]) {
    egui::CollapsingHeader::new(tr("失败处理、阻塞策略与子任务"))
        .default_open(false)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(tr("超时（秒，0 为不限）"));
                ui.add(egui::DragValue::new(&mut f.job.timeout_secs).range(0..=604_800));
            });
            ui.horizontal(|ui| {
                ui.label(tr("失败重试次数"));
                ui.add(egui::DragValue::new(&mut f.job.retries).range(0..=5));
                if f.job.retries > 0 {
                    ui.label(tr("间隔（秒）"));
                    ui.add(egui::DragValue::new(&mut f.job.retry_interval_secs).range(1..=86_400));
                }
            });
            ui.label(tr("上一次还没结束时"));
            ui.radio_value(&mut f.job.blocking, Blocking::Serial, tr("排队等待"));
            ui.radio_value(&mut f.job.blocking, Blocking::DiscardLater, tr("丢弃本次"));
            ui.radio_value(
                &mut f.job.blocking,
                Blocking::CoverEarlier,
                tr("终止上一次，执行本次"),
            );
            ui.radio_value(
                &mut f.job.blocking,
                Blocking::Parallel,
                tr("放后台并发处理"),
            );
            if f.job.blocking == Blocking::Parallel {
                ui.horizontal(|ui| {
                    ui.label(tr("最多同时跑"));
                    ui.add(egui::DragValue::new(&mut f.job.max_parallel).range(1..=200));
                    ui.label(tr("个实例"));
                });
            }
            ui.label(tr("成功后触发的子任务"));
            if others.is_empty() {
                widgets::muted(ui, tr("还没有其他任务。"));
            }
            for (id, name) in others {
                let mut on = f.job.children.contains(id);
                if ui.checkbox(&mut on, name).changed() {
                    if on {
                        f.job.children.push(id.clone());
                    } else {
                        f.job.children.retain(|c| c != id);
                    }
                }
            }
        });
}

pub fn edit(s: &mut Session, ui: &mut Ui, f: &mut JobForm) -> bool {
    request_preview(s, ui.ctx(), f);
    let creating = f.job.id.is_empty();
    let others: Vec<(String, String)> = s
        .job_list()
        .map(|l| {
            l.jobs
                .iter()
                .filter(|v| v.job.id != f.job.id)
                .map(|v| (v.job.id.clone(), v.job.name.clone()))
                .collect()
        })
        .unwrap_or_default();
    let backup = s.client.supports(FEATURE_BACKUP_JOB);
    if f.job.kind == JobKind::Backup
        && !s.data.contains_key(&Slot::Databases)
        && !s.errors.contains_key(&Slot::Databases)
    {
        s.load(Slot::Databases);
    }
    let databases: Databases = match (s.data.get(&Slot::Databases), s.errors.get(&Slot::Databases))
    {
        (Some(Response::Table(table)), _) => Some(Ok(table
            .rows
            .iter()
            .filter_map(|row| row.first().cloned())
            .filter(|name| !SYSTEM_DBS.contains(&name.as_str()))
            .collect())),
        (_, Some(e)) => Some(Err(e.clone())),
        _ => None,
    };
    let spec = DialogSpec {
        title: if creating {
            tr("新建任务")
        } else {
            tr("编辑任务")
        },
        verb: if creating {
            tr("创建任务")
        } else {
            tr("保存任务")
        },
        busy: s.submitting(),
        blocked: f.blocked(),
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        content_section(ui, f, backup, &databases);
        sync_name(f);
        heading(ui, tr("基本信息"));
        widgets::field(ui, tr("任务名称"), &mut f.job.name, tr("每日备份"));
        widgets::field(ui, tr("描述"), &mut f.job.description, tr("可选"));
        if f.job.kind != JobKind::Backup {
            widgets::field(ui, tr("运行用户"), &mut f.job.user, "root");
        }
        schedule_section(ui, f);
        notify_section(ui, f);
        advanced_section(ui, f, &others);
        ui.add_space(4.0);
        ui.checkbox(&mut f.job.enabled, tr("启动调度"));
    });
    if result == DialogResult::Submit {
        s.submit(Request::JobSave(Box::new(f.result())), vec![Slot::Jobs]);
    }
    result != DialogResult::Close
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_round_trip() {
        for secs in [1, 90, 120, 7200, 172_800] {
            let job = Job {
                schedule: Schedule::Interval { secs },
                ..Job::default()
            };
            assert_eq!(JobForm::edit(job).schedule(), Schedule::Interval { secs });
        }
        let form = JobForm::edit(Job {
            schedule: Schedule::Manual,
            ..Job::default()
        });
        assert_eq!(form.result().schedule, Schedule::Manual);
    }

    #[test]
    fn backup_name_and_notification() {
        let mut f = JobForm::default();
        assert_eq!(f.mode, Mode::Period);
        f.job.kind = JobKind::Backup;
        sync_name(&mut f);
        assert_eq!(f.job.name, "备份数据库[全部]");
        assert!(f.blocked().is_none());
        f.job.backup.database = "shop".into();
        sync_name(&mut f);
        assert_eq!(f.job.name, "备份数据库[shop]");
        f.job.name = "夜间备份".into();
        f.job.backup.database.clear();
        sync_name(&mut f);
        assert_eq!(f.job.name, "夜间备份");

        f.notify = Notify::Always;
        assert!(f.blocked().is_some());
        f.job.alert_webhook = "https://example.test/hook".into();
        let saved = f.result();
        assert!(saved.notify_success && !saved.alert_webhook.is_empty());
        let mut again = JobForm::edit(saved);
        assert_eq!(again.notify, Notify::Always);
        again.notify = Notify::None;
        assert!(again.result().alert_webhook.is_empty());
    }
}
