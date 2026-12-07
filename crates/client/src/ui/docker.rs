use super::widgets::{self, DialogResult, DialogSpec, Tone};
use super::Modal;
use crate::app::{Confirm, Intent, Session, Slot};
use eframe::egui::{self, Align, Layout, Ui};
use egui_extras::Column;
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{ContainerAction, Request, Response, RunContainer, Service};

#[derive(Default, Clone, Copy, PartialEq)]
enum Tab {
    #[default]
    Containers,
    Images,
    Stats,
    Volumes,
    Networks,
}

#[derive(Default)]
pub struct State {
    tab: Tab,
    filter: String,
}

#[derive(Debug)]
pub struct RunForm {
    image: String,
    name: String,
    ports: String,
    env: String,
    volumes: String,
    restart: &'static str,
}

impl RunForm {
    pub fn image(&self) -> &str {
        &self.image
    }

    pub fn new(image: String) -> Self {
        RunForm {
            image,
            name: String::new(),
            ports: String::new(),
            env: String::new(),
            volumes: String::new(),
            restart: "unless-stopped",
        }
    }
}

const RESTART: [(&str, &str); 4] = [
    ("unless-stopped", "自动重启（手动停止除外）"),
    ("always", "总是自动重启"),
    ("on-failure", "仅异常退出时重启"),
    ("no", "不自动重启"),
];

fn slot(tab: Tab) -> Slot {
    match tab {
        Tab::Containers => Slot::Containers,
        Tab::Images => Slot::Images,
        Tab::Stats => Slot::Stats,
        Tab::Volumes => Slot::Volumes,
        Tab::Networks => Slot::Networks,
    }
}

pub fn refresh(s: &mut Session) {
    s.reload(slot(s.views.docker.tab));
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    let installed = s.service(Service::Docker).is_none_or(|st| st.installed);
    widgets::header(ui, "Docker", |ui| {
        if installed {
            if widgets::primary(ui, tr("运行容器"), true) {
                s.open_modal(Modal::RunContainer(RunForm::new(String::new())));
            }
            if widgets::button(ui, tr("拉取镜像")) {
                s.open_modal(Modal::PullImage(String::new()));
            }
        }
        if widgets::button(ui, tr("刷新")) {
            super::refresh(s);
        }
        widgets::search(ui, &mut s.views.docker.filter, tr("筛选"));
    });
    if super::not_installed(s, ui, Service::Docker) {
        return;
    }
    super::service_strip(s, ui, Service::Docker);
    let items = [
        (Tab::Containers, tr("容器")),
        (Tab::Images, tr("镜像")),
        (Tab::Stats, tr("资源占用")),
        (Tab::Volumes, tr("数据卷")),
        (Tab::Networks, tr("网络")),
    ];
    if widgets::tabs(ui, &mut s.views.docker.tab, &items) {
        s.views.docker.filter.clear();
        refresh(s);
    }
    let tab = s.views.docker.tab;
    if widgets::pending(s, ui, slot(tab)) {
        return;
    }
    let Some(Response::Table(data)) = s.data.get(&slot(tab)).cloned() else {
        return;
    };
    let filter = s.views.docker.filter.clone();
    let rows: Vec<Vec<String>> = data
        .rows
        .iter()
        .filter(|r| widgets::matches(&filter, r))
        .cloned()
        .collect();
    if rows.is_empty() {
        if !data.rows.is_empty() {
            widgets::empty(ui, tr("没有匹配的结果"), tr("换一个关键词试试。"), None);
        } else if tab == Tab::Containers {
            if widgets::empty(ui, tr("还没有容器"), "", Some(tr("运行容器"))) {
                s.open_modal(Modal::RunContainer(RunForm::new(String::new())));
            }
        } else if tab == Tab::Stats {
            widgets::empty(ui, tr("没有正在运行的容器"), "", None);
        } else {
            widgets::empty(ui, tr("暂无数据"), "", None);
        }
        return;
    }
    match tab {
        Tab::Containers => containers(s, ui, &rows),
        Tab::Images => images(s, ui, &rows),
        _ => plain(ui, &data.columns, &rows),
    }
}

fn state_label(state: &str) -> (Tone, &str) {
    match state {
        "running" => (Tone::Ok, tr("运行中")),
        "paused" => (Tone::Warn, tr("已暂停")),
        "restarting" => (Tone::Warn, tr("重启中")),
        "exited" => (Tone::Idle, tr("已停止")),
        "created" => (Tone::Idle, tr("未启动")),
        "dead" => (Tone::Bad, tr("异常")),
        other => (Tone::Idle, other),
    }
}

fn containers(s: &mut Session, ui: &mut Ui, rows: &[Vec<String>]) {
    let columns = [
        (
            tr("名称"),
            Column::initial(140.0).at_least(100.0).clip(true),
        ),
        (tr("状态"), widgets::exact(90.0)),
        (tr("镜像"), Column::initial(160.0).clip(true)),
        (tr("端口"), Column::remainder().at_least(100.0).clip(true)),
        ("", widgets::exact(200.0)),
    ];
    let get = |r: &[String], i: usize| r.get(i).cloned().unwrap_or_default();
    widgets::table(ui, "containers", &columns, rows.len(), |ui, i, col| {
        let row = &rows[i];
        // 服务端列顺序：ID、名称、镜像、状态、详情、端口
        let (id, name, state) = (get(row, 0), get(row, 1), get(row, 3));
        match col {
            0 => widgets::cell(ui, &name),
            1 => {
                let (tone, text) = state_label(&state);
                ui.scope(|ui| widgets::status(ui, tone, text))
                    .response
                    .on_hover_text(get(row, 4));
            }
            2 => widgets::cell(ui, &get(row, 2)),
            3 => widgets::cell_mono(ui, &get(row, 5)),
            _ => container_actions(s, ui, id, name, &state),
        }
    });
}

fn container_actions(s: &mut Session, ui: &mut Ui, id: String, name: String, state: &str) {
    let running = matches!(state, "running" | "restarting" | "paused");
    let target = format!("container:{id}");
    let request = |action| Request::DockerContainerAction {
        id: id.clone(),
        action,
    };
    let ask = |title: &str, body: String, verb: &str, action| {
        let intent = Intent::Send {
            request: request(action),
            target: target.clone(),
            refresh: vec![Slot::Containers],
        };
        Confirm::new(title, body, verb, intent)
    };
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if s.busy(&target) {
            ui.spinner();
            return;
        }
        if !widgets::row_hot(ui) {
            return;
        }
        ui.menu_button(tr("更多"), |ui| {
            if running && widgets::button(ui, tr("重启…")) {
                s.confirm = Some(ask(
                    tr("重启容器？"),
                    tf!("{} 重启期间服务会中断。", name),
                    tr("重启容器"),
                    ContainerAction::Restart,
                ));
                ui.close();
            }
            if widgets::button(ui, tr("查看详情")) {
                let r = Request::DockerInspect { id: id.clone() };
                s.output(tf!("{} 详情", name), r);
                ui.close();
            }
            if !running && widgets::menu_danger(ui, tr("删除容器…")) {
                s.confirm = Some(ask(
                    tr("删除容器？"),
                    tf!("{} 中未挂载到数据卷的数据会丢失。", name),
                    tr("删除容器"),
                    ContainerAction::Remove,
                ));
                ui.close();
            }
        });
        if widgets::button(ui, tr("日志")) {
            let r = Request::DockerLogs {
                id: id.clone(),
                lines: 500,
            };
            s.output(tf!("{} 日志", name), r);
        }
        if running {
            if widgets::button(ui, tr("停止")) {
                s.confirm = Some(ask(
                    tr("停止容器？"),
                    tf!("{} 提供的服务将不可用。", name),
                    tr("停止容器"),
                    ContainerAction::Stop,
                ));
            }
        } else if widgets::button(ui, tr("启动")) {
            s.act(
                request(ContainerAction::Start),
                target.clone(),
                vec![Slot::Containers],
            );
        }
    });
}

fn images(s: &mut Session, ui: &mut Ui, rows: &[Vec<String>]) {
    let columns = [
        (tr("仓库"), Column::remainder().at_least(200.0).clip(true)),
        (tr("标签"), Column::initial(120.0).clip(true)),
        (tr("大小"), widgets::exact(90.0)),
        (tr("创建时间"), Column::initial(130.0).clip(true)),
        ("", widgets::exact(160.0)),
    ];
    widgets::table(ui, "images", &columns, rows.len(), |ui, i, col| {
        let get = |n: usize| rows[i].get(n).cloned().unwrap_or_default();
        // 服务端列顺序：ID、仓库、标签、大小、创建时间
        if col < 4 {
            widgets::cell(ui, &get(col + 1));
            return;
        }
        let (repo, tag) = (get(1), get(2));
        // 有标签时按标签操作，避免同一镜像多标签时删除报错
        let reference = if repo != "<none>" && tag != "<none>" {
            format!("{repo}:{tag}")
        } else {
            get(0)
        };
        let target = format!("image:{reference}");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if s.busy(&target) {
                ui.spinner();
                return;
            }
            if !widgets::row_hot(ui) {
                return;
            }
            ui.menu_button(tr("更多"), |ui| {
                if widgets::menu_danger(ui, tr("删除镜像…")) {
                    let intent = Intent::Send {
                        request: Request::DockerImageRemove {
                            id: reference.clone(),
                        },
                        target: target.clone(),
                        refresh: vec![Slot::Images],
                    };
                    s.confirm = Some(Confirm::new(
                        tr("删除镜像？"),
                        tf!("{} 删除后需要重新拉取才能使用。", reference),
                        tr("删除镜像"),
                        intent,
                    ));
                    ui.close();
                }
            });
            if widgets::button(ui, tr("运行")) {
                s.open_modal(Modal::RunContainer(RunForm::new(reference.clone())));
            }
        });
    });
}

fn plain(ui: &mut Ui, titles: &[String], rows: &[Vec<String>]) {
    let columns: Vec<(&str, Column)> = titles
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let column = if i + 1 == titles.len() {
                Column::remainder().at_least(100.0)
            } else {
                Column::initial(150.0)
            };
            (t.as_str(), column.clip(true))
        })
        .collect();
    widgets::table(ui, "plain", &columns, rows.len(), |ui, i, col| {
        widgets::cell(ui, rows[i].get(col).map_or("", String::as_str));
    });
}

pub fn pull(s: &mut Session, ui: &mut Ui, image: &mut String) -> bool {
    let spec = DialogSpec {
        title: tr("拉取镜像"),
        verb: tr("拉取镜像"),
        busy: s.submitting(),
        blocked: image.trim().is_empty().then_some(tr("请填写镜像名")),
        error: s.pane_error.as_deref(),
    };
    let busy = spec.busy;
    let result = widgets::dialog(ui, spec, |ui| {
        widgets::field(ui, tr("镜像名"), image, "nginx:latest");
        if busy {
            widgets::muted(
                ui,
                tr("正在下载，大镜像可能需要几分钟。关闭窗口不会中断下载。"),
            );
        }
    });
    if result == DialogResult::Submit {
        let image = image.trim().to_string();
        s.submit(Request::DockerPull { image }, vec![Slot::Images]);
    }
    result != DialogResult::Close
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn run(s: &mut Session, ui: &mut Ui, f: &mut RunForm) -> bool {
    let spec = DialogSpec {
        title: tr("运行容器"),
        verb: tr("运行容器"),
        busy: s.submitting(),
        blocked: f.image.trim().is_empty().then_some(tr("请填写镜像名")),
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        widgets::field(ui, tr("镜像"), &mut f.image, "nginx:latest");
        widgets::field(ui, tr("容器名（可选）"), &mut f.name, "web");
        widgets::area(ui, tr("端口映射，每行一个"), &mut f.ports, "8080:80", 2);
        widgets::area(ui, tr("环境变量，每行一个"), &mut f.env, "KEY=VALUE", 2);
        widgets::area(
            ui,
            tr("目录挂载，每行一个"),
            &mut f.volumes,
            "/srv/data:/data",
            2,
        );
        ui.label(tr("重启策略"));
        let current = RESTART
            .iter()
            .find(|(v, _)| *v == f.restart)
            .map_or(f.restart, |(_, l)| tr(l));
        egui::ComboBox::from_id_salt("restart")
            .selected_text(current)
            .width(ui.available_width())
            .show_ui(ui, |ui| {
                for (value, label) in RESTART {
                    ui.selectable_value(&mut f.restart, value, tr(label));
                }
            });
    });
    if result == DialogResult::Submit {
        let spec = RunContainer {
            image: f.image.trim().to_string(),
            name: f.name.trim().to_string(),
            ports: lines(&f.ports),
            env: lines(&f.env),
            volumes: lines(&f.volumes),
            restart: f.restart.to_string(),
        };
        s.submit(
            Request::DockerRun(spec),
            vec![Slot::Containers, Slot::Images],
        );
    }
    result != DialogResult::Close
}
