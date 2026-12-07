//! 软件管理页与任务队列面板。安装类操作进入服务器上的队列，后台依次执行。

use super::widgets::{self, Tone};
use super::{dock, format};
use crate::app::{Confirm, Intent, Session, Slot, TaskPanel, ToastKind};
use eframe::egui::{self, Align, Layout, Ui};
use egui_extras::Column;
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{
    PackageAction, Request, ServiceAction, Software, SoftwarePlan, SoftwareStatus, SoftwareTask,
    TaskState, FEATURE_SOFTWARE,
};

/// 提交到队列的请求使用同一个目标标识，成功后打开任务队列
pub const SUBMIT: &str = "software:submit";
const LOG_LINES: u32 = 200;
const MAX_NAMES: usize = 15;

pub fn refresh(s: &mut Session) {
    if s.client.supports(FEATURE_SOFTWARE) {
        s.reload(Slot::Software);
        s.fetch_queue();
    }
}

pub fn state_label(state: TaskState) -> (Tone, &'static str) {
    match state {
        TaskState::Queued => (Tone::Idle, tr("排队中")),
        TaskState::Running => (Tone::Warn, tr("执行中")),
        TaskState::Success => (Tone::Ok, tr("成功")),
        TaskState::Failed => (Tone::Bad, tr("失败")),
        TaskState::Cancelled => (Tone::Idle, tr("已取消")),
        TaskState::Lost => (Tone::Bad, tr("结果未知")),
    }
}

/// 任务名称，如“安装 Redis”
pub fn task_title(task: &SoftwareTask) -> String {
    let action = tr(task.action.label());
    match task.software {
        Some(software) => tf!("{} {}", action, software.label()),
        None => action.to_string(),
    }
}

fn submit(s: &mut Session, software: Option<Software>, action: PackageAction) {
    let request = Request::SoftwareApply {
        software,
        action,
        confirmed_remove: Vec::new(),
    };
    s.act(request, SUBMIT, Vec::new());
}

fn names(list: &[String]) -> String {
    let mut text = list
        .iter()
        .take(MAX_NAMES)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(tr("、"));
    if list.len() > MAX_NAMES {
        text.push_str(&tf!(" 等共 {} 个", list.len()));
    }
    text
}

/// 确认框正文：说明将发生什么
fn describe_plan(software: Software, action: PackageAction, plan: &SoftwarePlan) -> String {
    let mut lines = Vec::new();
    if plan.deferred {
        lines.push(tr("队列中还有任务，本任务将排队执行。执行前服务器会重新核对软件包，需要删除未经确认的软件包时自动中止。").to_string());
    }
    for (verb, list) in [
        (tr("安装"), &plan.install),
        (tr("升级"), &plan.upgrade),
        (tr("删除"), &plan.remove),
    ] {
        if !list.is_empty() {
            lines.push(tf!("将{}的软件包：\n{}", verb, names(list)));
        }
    }
    let note = match action {
        PackageAction::Remove if software == Software::Certbot => {
            tr("已签发的证书和续期配置保留，但不再自动续期。")
        }
        PackageAction::Remove => tr("数据和配置文件保留。依赖它的网站和应用将不可用。"),
        PackageAction::Upgrade => match software {
            Software::Certbot => tr("升级不影响已签发的证书。"),
            Software::Mysql | Software::Mariadb => {
                tr("升级时数据库会重启，请先备份并避开业务高峰。")
            }
            Software::Docker => tr("升级时 Docker 会重启，运行中的容器可能中断。"),
            _ => tr("升级时相关服务会重启。"),
        },
        _ if software == Software::Certbot => tr("安装完成后启用自动续期定时器。"),
        _ => tr("安装完成后启动服务并设为开机启动。"),
    };
    lines.push(note.to_string());
    lines.join("\n\n")
}

/// 收到预览结果后请用户确认
pub fn confirm_plan(
    s: &mut Session,
    software: Software,
    action: PackageAction,
    plan: SoftwarePlan,
) {
    let empty = plan.install.is_empty() && plan.upgrade.is_empty() && plan.remove.is_empty();
    if empty && !plan.deferred {
        s.toast(
            ToastKind::Success,
            tf!("{} 没有需要变更的软件包", software.label()),
        );
        return;
    }
    if s.confirm.is_some() {
        return;
    }
    let verb = tr(action.label());
    let title = tf!("{} {}？", verb, software.label());
    let body = describe_plan(software, action, &plan);
    let intent = Intent::Send {
        request: Request::SoftwareApply {
            software: Some(software),
            action,
            confirmed_remove: plan.remove,
        },
        target: SUBMIT.into(),
        refresh: Vec::new(),
    };
    let mut confirm = Confirm::new(title, body, verb, intent);
    if action == PackageAction::Remove {
        confirm = confirm.require(software.label());
    }
    s.confirm = Some(confirm);
}

fn control(s: &mut Session, software: Software, action: ServiceAction) {
    let request = Request::SoftwareService { software, action };
    let target = std::format!("software:{software:?}");
    let refresh = vec![Slot::Software, Slot::System];
    let name = software.label();
    let (title, body, verb) = match action {
        ServiceAction::Stop => (
            tf!("停止 {}？", name),
            tr("停止后依赖它的网站或任务将不可用。"),
            tr("停止服务"),
        ),
        ServiceAction::Restart => (
            tf!("重启 {}？", name),
            tr("重启期间现有连接会中断。"),
            tr("重启服务"),
        ),
        _ => {
            s.act(request, target, refresh);
            return;
        }
    };
    let intent = Intent::Send {
        request,
        target,
        refresh,
    };
    s.confirm = Some(Confirm::new(title, body, verb, intent));
}

#[derive(Clone, Copy)]
enum Field {
    Name,
    State,
    Version,
    Boot,
    Actions,
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    if !s.client.supports(FEATURE_SOFTWARE) {
        widgets::header(ui, tr("软件管理"), |_| {});
        widgets::empty(
            ui,
            tr("服务端版本过旧"),
            tr("这台服务器上的 opsd 不支持软件管理，请先升级服务端。"),
            None,
        );
        return;
    }
    let pending = s.pending_tasks();
    widgets::header(ui, tr("软件管理"), |ui| {
        let label = match pending {
            0 => tr("任务队列").to_string(),
            n => tf!("任务队列（{}）", n),
        };
        if widgets::primary(ui, &label, true) {
            s.open_tasks(None);
        }
        let queued_refresh = s
            .tasks
            .iter()
            .any(|t| t.software.is_none() && !t.state.finished());
        if ui
            .add_enabled(
                !queued_refresh && !s.busy(SUBMIT),
                egui::Button::new(tr("刷新软件源")),
            )
            .on_hover_text(tr("更新软件包索引（apt-get update / dnf makecache）"))
            .clicked()
        {
            submit(s, None, PackageAction::Refresh);
        }
        if widgets::button(ui, tr("刷新")) {
            super::refresh(s);
        }
    });
    if widgets::pending(s, ui, Slot::Software) {
        return;
    }
    let Some(list) = s.software().cloned() else {
        return;
    };
    widgets::muted(
        ui,
        tf!("使用服务器已配置的软件源（{}）。安装、升级、卸载在后台按提交顺序执行，关闭客户端不影响。", list.manager),
    );
    ui.add_space(6.0);
    // 与任务队列并排时空间有限：压缩列宽，服务操作收进菜单
    let wide = widgets::wide(ui, 720.0);
    let (name, state, actions_width) = if wide {
        (96.0, 96.0, 200.0)
    } else {
        (72.0, 72.0, 96.0)
    };
    let mut columns = vec![
        (Field::Name, tr("软件"), widgets::exact(name)),
        (Field::State, tr("状态"), widgets::exact(state)),
        (
            Field::Version,
            tr("版本"),
            Column::remainder().at_least(90.0).clip(true),
        ),
    ];
    if wide {
        columns.push((Field::Boot, tr("开机启动"), widgets::exact(70.0)));
    }
    columns.push((Field::Actions, "", widgets::exact(actions_width)));
    let headers: Vec<(&str, Column)> = columns.iter().map(|(_, t, c)| (*t, *c)).collect();
    widgets::table(ui, "software", &headers, list.items.len(), |ui, i, col| {
        let item = &list.items[i];
        let task = s
            .tasks
            .iter()
            .find(|t| t.software == Some(item.software) && !t.state.finished())
            .cloned();
        match columns[col].0 {
            Field::Name => {
                ui.label(item.software.label());
            }
            Field::State => state_cell(ui, item, task.as_ref()),
            Field::Version => version_cell(ui, item),
            Field::Boot => boot_cell(s, ui, item),
            Field::Actions => actions(s, ui, item, task.as_ref(), wide),
        }
    });
}

fn state_cell(ui: &mut Ui, item: &SoftwareStatus, task: Option<&SoftwareTask>) {
    let (tone, text) = if let Some(t) = task {
        match t.state {
            TaskState::Running => (Tone::Warn, tf!("{}中", tr(t.action.label()))),
            _ => (Tone::Idle, tf!("排队{}", tr(t.action.label()))),
        }
    } else if item.installed && item.software == Software::Certbot {
        // 没有常驻服务：状态表示自动续期定时器是否在运行
        match (item.unit.is_some(), item.active) {
            (true, true) => (Tone::Ok, tr("自动续期").into()),
            (true, false) => (Tone::Warn, tr("续期未启用").into()),
            (false, _) => (Tone::Idle, tr("已安装").into()),
        }
    } else if item.installed {
        match (item.unit.is_some(), item.active) {
            (true, true) => (Tone::Ok, tr("运行中").into()),
            (true, false) => (Tone::Bad, tr("已停止").into()),
            (false, _) => (Tone::Idle, tr("已安装").into()),
        }
    } else if item.external.is_some() {
        (Tone::Idle, tr("外部安装").into())
    } else {
        (Tone::Idle, tr("未安装").into())
    };
    widgets::chip(ui, tone, text);
}

fn version_cell(ui: &mut Ui, item: &SoftwareStatus) {
    if item.installed {
        let text = match &item.candidate {
            Some(new) if item.upgradable => tf!("{}，可升级到 {}", item.version, new),
            _ => item.version.clone(),
        };
        widgets::cell(ui, &text);
    } else if let Some(reason) = &item.blocked {
        let color = super::theme::palette(ui).muted;
        ui.add(egui::Label::new(egui::RichText::new(reason).color(color)).truncate())
            .on_hover_text(reason);
    } else if let Some(v) = &item.candidate {
        widgets::cell(ui, &tf!("可安装 {}", v));
    }
}

fn boot_cell(s: &mut Session, ui: &mut Ui, item: &SoftwareStatus) {
    if !item.installed || item.unit.is_none() {
        return;
    }
    let label = if item.software == Software::Certbot {
        tf!("{} 自动续期", item.software.label())
    } else {
        tf!("{} 开机启动", item.software.label())
    };
    let free = !s.busy(&std::format!("software:{:?}", item.software));
    if widgets::toggle(ui, item.enabled, &label, free) {
        let action = if item.enabled {
            ServiceAction::Disable
        } else {
            ServiceAction::Enable
        };
        control(s, item.software, action);
    }
}

fn actions(
    s: &mut Session,
    ui: &mut Ui,
    item: &SoftwareStatus,
    task: Option<&SoftwareTask>,
    wide: bool,
) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        // 有进行中的任务时一直显示进度入口
        if task.is_none() && !widgets::row_hot(ui) {
            return;
        }
        let software = item.software;
        if let Some(task) = task {
            if widgets::button(
                ui,
                if wide {
                    tr("查看进度")
                } else {
                    tr("进度")
                },
            ) {
                s.open_tasks(Some(task.id));
            }
            return;
        }
        if s.busy(&std::format!("software:{software:?}")) || s.planning(software) {
            ui.spinner();
            return;
        }
        if !item.installed {
            if item.external.is_some() {
                return;
            }
            let reason = item.blocked.clone().unwrap_or_default();
            if ui
                .add_enabled(item.blocked.is_none(), egui::Button::new(tr("安装")))
                .on_disabled_hover_text(reason)
                .clicked()
            {
                s.plan(software, PackageAction::Install);
            }
            return;
        }
        ui.menu_button(tr("更多"), |ui| {
            if !wide && item.unit.is_some() && software != Software::Certbot {
                service_buttons(s, ui, item);
                ui.separator();
            }
            if ui
                .add_enabled(item.upgradable, egui::Button::new(tr("升级…")))
                .on_disabled_hover_text(tr("软件源中没有更新的版本"))
                .clicked()
            {
                s.plan(software, PackageAction::Upgrade);
                ui.close();
            }
            if item.unit.is_some() && widgets::button(ui, tr("服务日志")) {
                let request = Request::SoftwareLogs {
                    software,
                    lines: LOG_LINES,
                };
                s.output(tf!("{} 日志", software.label()), request);
                ui.close();
            }
            if widgets::menu_danger(ui, tr("卸载…")) {
                s.plan(software, PackageAction::Remove);
                ui.close();
            }
        });
        if wide && item.unit.is_some() {
            service_buttons(s, ui, item);
        }
    });
}

fn service_buttons(s: &mut Session, ui: &mut Ui, item: &SoftwareStatus) {
    let software = item.software;
    // Certbot 只有定时器，启停由“开机启动”开关（自动续期）控制
    if software == Software::Certbot {
        return;
    }
    if item.active {
        if widgets::button(ui, tr("停止")) {
            control(s, software, ServiceAction::Stop);
        }
        if widgets::button(ui, tr("重启")) {
            control(s, software, ServiceAction::Restart);
        }
    } else if widgets::button(ui, tr("启动")) {
        control(s, software, ServiceAction::Start);
    }
}

/// 右侧面板：队列、历史与所选任务的实时日志
pub fn tasks_view(s: &mut Session, ui: &mut Ui, panel: &mut TaskPanel) {
    dock::pane_title(ui, tr("任务队列"));
    if s.tasks.is_empty() {
        widgets::empty(
            ui,
            tr("还没有任务"),
            tr("安装、升级和卸载会在这里排队执行。"),
            None,
        );
        return;
    }
    let offset = s.job_list().map_or(0, |l| l.utc_offset);
    let shown = panel.target(&s.tasks);
    let (mut select, mut cancel) = (None, None);
    // 执行中和排队的在上（按执行顺序），历史按新到旧
    let (mut order, done): (Vec<_>, Vec<_>) = s.tasks.iter().partition(|t| !t.state.finished());
    order.extend(done.iter().rev().copied());
    egui::ScrollArea::vertical()
        .id_salt("task_list")
        .max_height((ui.available_height() * 0.4).max(120.0))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width() - 12.0);
            for task in &order {
                ui.horizontal(|ui| {
                    let (tone, text) = state_label(task.state);
                    widgets::chip(ui, tone, text);
                    if ui
                        .selectable_label(shown == Some(task.id), task_title(task))
                        .clicked()
                    {
                        select = Some(task.id);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        widgets::muted(ui, format::short_time(task.queued_at, offset));
                        if task.state == TaskState::Queued && ui.small_button(tr("取消")).clicked()
                        {
                            cancel = Some(task.id);
                        }
                    });
                });
            }
        });
    let has_history = !done.is_empty();
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(has_history, egui::Button::new(tr("清理记录")))
            .clicked()
        {
            s.act(Request::SoftwareTaskClear, "software:queue", Vec::new());
        }
        if widgets::button(ui, tr("复制日志")) {
            ui.ctx().copy_text(panel.text.clone());
        }
    });
    if let Some(id) = cancel {
        s.act(
            Request::SoftwareTaskCancel { id },
            "software:queue",
            Vec::new(),
        );
    }
    if let Some(id) = select {
        panel.selected = Some(id);
    }
    let Some(task) = shown.and_then(|id| s.tasks.iter().find(|t| t.id == id)) else {
        return;
    };
    ui.separator();
    ui.horizontal_wrapped(|ui| {
        if task.state == TaskState::Running {
            ui.add(egui::Spinner::new().size(14.0));
        }
        let mut info = task_title(task);
        if let (Some(a), Some(b)) = (task.started_at, task.finished_at) {
            info.push_str(&tf!("，耗时 {}", format::duration(b - a)));
        }
        if !task.message.is_empty() {
            info.push_str(&tf!("。{}", task.message));
        }
        widgets::muted(ui, info);
    });
    ui.add_space(4.0);
    let text = if panel.loaded == Some(task.id) {
        panel.text.as_str()
    } else {
        ""
    };
    let hint = match task.state {
        TaskState::Queued => tr("等待前面的任务完成后开始执行"),
        TaskState::Cancelled => tr("任务已取消，没有执行"),
        _ => tr("还没有输出"),
    };
    crate::ui::shell::code_box(ui, text, hint);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_description() {
        let plan = SoftwarePlan {
            remove: (0..20).map(|i| std::format!("p{i}")).collect(),
            ..SoftwarePlan::default()
        };
        let text = describe_plan(Software::Nginx, PackageAction::Remove, &plan);
        assert!(text.contains("将删除的软件包：\np0、") && text.contains("等共 20 个"));
        assert!(!text.contains("p19"));
        assert!(text.contains("数据和配置文件保留"));
    }
}
