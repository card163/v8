//! 概览：先回答“有什么需要处理”，再给出资源与服务状态。

use super::format;
use super::theme::{self, palette};
use super::widgets::{self, Tone};
use crate::app::{Page, Session, Slot};
use eframe::egui::{self, Align, Layout, RichText, Ui};
use egui_extras::Column;
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{CertInfo, JobView, SystemInfo};

#[derive(Debug, PartialEq, Eq)]
struct Issue {
    tone: Tone,
    text: String,
    page: Option<Page>,
}

fn percent(used: u64, total: u64) -> u64 {
    (used.saturating_mul(100)).checked_div(total).unwrap_or(0)
}

fn usage_tone(p: u64) -> Tone {
    match p {
        90.. => Tone::Bad,
        80.. => Tone::Warn,
        _ => Tone::Ok,
    }
}

/// 启用中的任务最近一次执行没有成功
pub fn failing(view: &JobView) -> bool {
    use ops_proto::RunStatus::{Failed, Lost, Timeout};
    view.job.enabled
        && view
            .last_run
            .as_ref()
            .is_some_and(|r| matches!(r.status, Failed | Timeout | Lost))
}

fn issues(info: &SystemInfo, certs: &[CertInfo], jobs: &[JobView]) -> Vec<Issue> {
    use ops_proto::Service;
    let mut list = Vec::new();
    for s in &info.services {
        // 仅提示设为开机启动却没有运行的服务，主动停用的不打扰
        if s.installed && s.unit.is_some() && s.enabled && !s.active {
            let page = match s.service {
                Service::Nginx | Service::Caddy => Page::Web,
                Service::Mysql => Page::Database,
                Service::Docker => Page::Docker,
                Service::Cron => Page::Cron,
            };
            list.push(Issue {
                tone: Tone::Bad,
                text: tf!("{} 设为开机启动，但当前未运行", s.service.label()),
                page: Some(page),
            });
        }
    }
    for c in certs.iter().filter(|c| c.days_left < 30) {
        let text = if c.days_left < 0 {
            tf!("证书 {} 已过期", c.name)
        } else {
            tf!("证书 {} 将在 {} 天后到期", c.name, c.days_left)
        };
        list.push(Issue {
            tone: if c.days_left < 7 {
                Tone::Bad
            } else {
                Tone::Warn
            },
            text,
            page: Some(Page::Certs),
        });
    }
    for view in jobs.iter().filter(|v| failing(v)) {
        list.push(Issue {
            tone: Tone::Bad,
            text: tf!("任务 {} 最近一次执行失败", view.job.name),
            page: Some(Page::Cron),
        });
    }
    for d in &info.disks {
        let p = percent(d.used_kb, d.total_kb);
        if p >= 80 {
            list.push(Issue {
                tone: usage_tone(p),
                text: tf!("磁盘 {} 已使用 {}%", d.mount, p),
                page: None,
            });
        }
    }
    let used = info.mem_total_kb.saturating_sub(info.mem_available_kb);
    let p = percent(used, info.mem_total_kb);
    if p >= 90 {
        list.push(Issue {
            tone: Tone::Bad,
            text: tf!("内存已使用 {}%", p),
            page: None,
        });
    }
    if info.load[1] > f64::from(info.cpus) {
        list.push(Issue {
            tone: Tone::Warn,
            text: tf!(
                "近 5 分钟负载 {}，超过 {} 个核心",
                format!("{:.2}", info.load[1]),
                info.cpus
            ),
            page: None,
        });
    }
    // 严重的排在前面
    list.sort_by_key(|i| i.tone != Tone::Bad);
    list
}

fn meter(ui: &mut Ui, title: &str, value: &str, ratio: f32, tone: Tone, note: &str) {
    widgets::card(ui, |ui| {
        // 挂载点路径可能很长
        let name = RichText::new(title).color(palette(ui).muted);
        ui.add(egui::Label::new(name).truncate());
        ui.label(RichText::new(value).font(theme::bold(24.0)));
        let color = if tone == Tone::Ok {
            palette(ui).accent
        } else {
            tone.color(ui)
        };
        ui.add(
            egui::ProgressBar::new(ratio.clamp(0.0, 1.0))
                .desired_height(6.0)
                .fill(color),
        );
        ui.add(egui::Label::new(RichText::new(note).small().weak()).truncate());
    });
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    widgets::header(ui, tr("概览"), |ui| {
        if widgets::button(ui, tr("刷新")) {
            super::refresh(s);
        }
        switcher(s, ui);
        if s.loading(Slot::System) {
            ui.spinner();
        }
    });
    if widgets::pending(s, ui, Slot::System) {
        return;
    }
    let Some(info) = s.system().cloned() else {
        return;
    };
    let jobs = s.job_list().map_or(&[][..], |l| &l.jobs);
    let problems = issues(&info, s.certs(), jobs);
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            // 为滚动条留出位置
            ui.set_max_width(ui.available_width() - 14.0);
            widgets::muted(
                ui,
                tf!(
                    "{}，内核 {}，已运行 {}，服务端 {}",
                    info.os,
                    info.kernel,
                    format::uptime(info.uptime_secs),
                    info.server_version
                ),
            );
            ui.add_space(4.0);
            attention(s, ui, &problems);
            ui.add_space(6.0);
            resources(ui, &info);
            ui.add_space(10.0);
            widgets::section(ui, tr("服务"));
            // 窗口较窄（例如展开了右侧面板）时，表格横向滚动而不是被裁掉
            egui::ScrollArea::horizontal()
                .id_salt("services_h")
                .auto_shrink([false, true])
                .show(ui, |ui| services(s, ui, &info));
        });
}

/// 账号切换：展开右侧的服务器选择面板
fn switcher(s: &mut Session, ui: &mut Ui) {
    let open = s.switcher_open;
    let label = if open {
        tr("收起账号列表")
    } else {
        tr("切换账号")
    };
    if widgets::button(ui, label) {
        s.switcher_open = !open;
    }
}

fn attention(s: &mut Session, ui: &mut Ui, problems: &[Issue]) {
    widgets::card(ui, |ui| {
        if problems.is_empty() {
            widgets::status(ui, Tone::Ok, tr("没有需要处理的问题"));
            return;
        }
        widgets::section(ui, &tf!("需要处理（{}）", problems.len()));
        for issue in problems.iter().take(8) {
            ui.horizontal(|ui| {
                let color = issue.tone.color(ui);
                widgets::led(ui, color);
                // 右侧留给操作按钮
                let width = ui.available_width() - 90.0;
                ui.scope(|ui| {
                    ui.set_max_width(width);
                    ui.add(egui::Label::new(&issue.text).truncate());
                });
                if let Some(page) = issue.page {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::button(ui, tr("去处理")) {
                            s.page = page;
                            super::refresh(s);
                        }
                    });
                }
            });
        }
        if problems.len() > 8 {
            widgets::muted(ui, tf!("另有 {} 项", problems.len() - 8));
        }
    });
}

fn resources(ui: &mut Ui, info: &SystemInfo) {
    let used = info.mem_total_kb.saturating_sub(info.mem_available_kb);
    let mem = percent(used, info.mem_total_kb);
    ui.columns(3, |cols| {
        let ratio = (info.load[0] / f64::from(info.cpus.max(1))) as f32;
        let tone = if ratio > 1.0 { Tone::Warn } else { Tone::Ok };
        meter(
            &mut cols[0],
            tr("负载（1 分钟）"),
            &format!("{:.2}", info.load[0]),
            ratio,
            tone,
            &tf!(
                "{} 个核心，5 分钟 {}，15 分钟 {}",
                info.cpus,
                format!("{:.2}", info.load[1]),
                format!("{:.2}", info.load[2])
            ),
        );
        meter(
            &mut cols[1],
            tr("内存"),
            &format!("{mem}%"),
            mem as f32 / 100.0,
            usage_tone(mem),
            &tf!(
                "已用 {}，共 {}",
                format::gib(used),
                format::gib(info.mem_total_kb)
            ),
        );
        // 优先展示最紧张的磁盘
        match info
            .disks
            .iter()
            .max_by_key(|d| percent(d.used_kb, d.total_kb))
        {
            Some(d) => {
                let p = percent(d.used_kb, d.total_kb);
                meter(
                    &mut cols[2],
                    &tf!("磁盘 {}", d.mount),
                    &format!("{p}%"),
                    p as f32 / 100.0,
                    usage_tone(p),
                    &tf!(
                        "已用 {}，共 {}",
                        format::gib(d.used_kb),
                        format::gib(d.total_kb)
                    ),
                );
            }
            None => meter(
                &mut cols[2],
                tr("磁盘"),
                "—",
                0.0,
                Tone::Ok,
                tr("没有读到磁盘信息"),
            ),
        }
    });
    if info.disks.len() > 1 {
        egui::CollapsingHeader::new(tf!("全部磁盘（{}）", info.disks.len())).show(ui, |ui| {
            for d in &info.disks {
                widgets::muted(
                    ui,
                    tf!(
                        "{}：{}%，{} / {}",
                        d.mount,
                        percent(d.used_kb, d.total_kb),
                        format::gib(d.used_kb),
                        format::gib(d.total_kb)
                    ),
                );
            }
        });
    }
}

fn services(s: &mut Session, ui: &mut Ui, info: &SystemInfo) {
    let columns = [
        (tr("服务"), widgets::exact(130.0)),
        (tr("状态"), widgets::exact(100.0)),
        (tr("版本"), widgets::exact(90.0)),
        (tr("开机启动"), widgets::exact(70.0)),
        ("", Column::remainder().at_least(250.0)),
    ];
    widgets::table_with(
        ui,
        "services",
        &columns,
        info.services.len(),
        false,
        |ui, row, col| {
            let st = &info.services[row];
            match col {
                0 => {
                    ui.label(st.service.label());
                }
                1 => {
                    let (tone, text) = match (st.installed, st.unit.is_some(), st.active) {
                        (false, ..) => (Tone::Idle, tr("未安装")),
                        (_, false, _) => (Tone::Idle, tr("未知")),
                        (_, _, true) => (Tone::Ok, tr("运行中")),
                        _ => (Tone::Bad, tr("已停止")),
                    };
                    widgets::status(ui, tone, text);
                }
                2 => widgets::cell(ui, &format::short_version(&st.version)),
                3 => super::boot_toggle(s, ui, st),
                _ => {
                    if st.installed && widgets::row_hot(ui) {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            super::service_actions(s, ui, st);
                        });
                    }
                }
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ops_proto::{CertSource, DiskUsage, Service, ServiceStatus};

    #[test]
    fn collects_issues() {
        let svc = |service, enabled, active| ServiceStatus {
            service,
            installed: true,
            unit: Some("x".into()),
            active,
            enabled,
            version: String::new(),
        };
        let mut info = SystemInfo {
            hostname: "h".into(),
            os: "o".into(),
            kernel: "k".into(),
            uptime_secs: 0,
            cpus: 2,
            load: [0.1, 0.1, 0.1],
            mem_total_kb: 100,
            mem_available_kb: 50,
            disks: vec![DiskUsage {
                mount: "/".into(),
                total_kb: 100,
                used_kb: 10,
            }],
            services: vec![
                svc(Service::Nginx, true, true),
                svc(Service::Caddy, false, false),
            ],
            server_version: "1".into(),
        };
        assert!(issues(&info, &[], &[]).is_empty());
        info.services[0].active = false;
        info.disks[0].used_kb = 85;
        let cert = CertInfo {
            name: "c".into(),
            source: CertSource::Local,
            cert_path: String::new(),
            key_path: String::new(),
            domains: vec![],
            issuer: String::new(),
            not_after: String::new(),
            days_left: 20,
        };
        let list = issues(&info, &[cert], &[]);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].tone, Tone::Bad);
        assert_eq!(list[0].page, Some(Page::Web));
    }
}
