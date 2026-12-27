mod assistant;
mod certs;
pub mod cli_auth;
pub mod cloud;
mod database;
mod dock;
mod docker;
pub mod files;
pub mod format;
mod highlight;
mod icons;
pub mod jobs;
pub mod login;
mod markdown;
mod overview;
pub mod picker;
pub mod proxy;
mod rail;
pub mod settings;
pub mod shell;
pub mod sites;
pub mod software;
pub mod storage;
mod switcher;
pub mod theme;
pub mod topology;
mod upgrade;
mod web;
mod widgets;

use crate::app::{App, Page, Session, Slot};
use eframe::egui::{self, Ui};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{Service, ServiceAction, ServiceStatus};

pub use certs::summarize;
pub use shell::main_screen;

/// 各页面的界面状态
#[derive(Default)]
pub struct Views {
    pub web: web::State,
    pub database: database::State,
    pub docker: docker::State,
    pub certs: certs::State,
    pub jobs: jobs::State,
    pub settings: settings::State,
    pub files: files::State,
    /// 云安全组页需要重新读取
    pub cloud_refresh: bool,
}

/// 面板中的表单
#[derive(Debug)]
pub enum Modal {
    NewSite(web::NewSite),
    NewDatabase(String),
    NewDbUser(database::UserForm),
    DbPassword(database::UserForm),
    DbGrant(database::GrantForm),
    PullImage(String),
    RunContainer(docker::RunForm),
    CertIssue(certs::IssueForm),
    CertSelfSigned(certs::SelfSignedForm),
    CertUpload(certs::UploadForm),
    Job(Box<jobs::JobForm>),
    Trigger(jobs::TriggerForm),
    ClearRuns(jobs::ClearForm),
    CronImport(jobs::ImportForm),
    File(files::FileForm),
    Storage(Box<storage::StorageForm>),
}

impl Modal {
    pub fn title(&self) -> String {
        match self {
            Modal::NewSite(f) => f.title(),
            Modal::NewDatabase(_) => tr("新建数据库").into(),
            Modal::NewDbUser(_) => tr("新建数据库用户").into(),
            Modal::DbPassword(f) => tf!("改密码 {}", f.account()),
            Modal::DbGrant(f) => tf!("权限 {}", f.account()),
            Modal::PullImage(_) => tr("拉取镜像").into(),
            Modal::RunContainer(_) => tr("运行容器").into(),
            Modal::CertIssue(_) => tr("申请证书").into(),
            Modal::CertSelfSigned(_) => tr("自签证书").into(),
            Modal::CertUpload(_) => tr("上传证书").into(),
            Modal::Job(f) => f.title(),
            Modal::Trigger(f) => tf!("执行 {}", f.name()),
            Modal::ClearRuns(_) => tr("清理记录").into(),
            Modal::CronImport(_) => tr("迁移系统计划任务").into(),
            Modal::File(f) => f.title(),
            Modal::Storage(f) => f.title(),
        }
    }

    /// 相同标识的表单只开一个。返回 `None` 的（新建任务、新建站点）可同时填写多份。
    pub fn key(&self) -> Option<String> {
        Some(match self {
            Modal::NewSite(_) => return None,
            Modal::NewDatabase(_) => "db:new".into(),
            Modal::NewDbUser(_) => "dbuser:new".into(),
            Modal::DbPassword(f) => format!("dbpassword:{}", f.account()),
            Modal::DbGrant(f) => format!("dbgrant:{}", f.account()),
            Modal::PullImage(_) => "image:pull".into(),
            Modal::RunContainer(f) => format!("container:{}", f.image()),
            Modal::CertIssue(_) => "cert:issue".into(),
            Modal::CertSelfSigned(_) => "cert:self".into(),
            Modal::CertUpload(_) => "cert:upload".into(),
            Modal::Job(f) => return f.id().map(|id| format!("job:{id}")),
            Modal::Trigger(f) => format!("trigger:{}", f.name()),
            Modal::ClearRuns(_) => "runs:clear".into(),
            Modal::CronImport(_) => "cron:import".into(),
            Modal::File(f) => format!("fileop:{}", f.title()),
            Modal::Storage(f) => f.key(),
        })
    }

    /// 用户可编辑内容的摘要，只在内存中比较是否改过
    pub fn signature(&self) -> String {
        match self {
            Modal::Job(f) => f.signature(),
            other => format!("{other:?}"),
        }
    }
}

/// 进入页面或手动刷新时重新读取数据
pub fn refresh(s: &mut Session) {
    s.reload(Slot::System);
    match s.page {
        Page::Overview => {
            s.reload(Slot::Certs);
            s.reload(Slot::Jobs);
        }
        Page::Web => {
            s.reload(Slot::WebFiles);
            if s.client.supports(ops_proto::FEATURE_SITES) {
                s.reload(Slot::Sites);
            }
        }
        Page::Database => database::refresh(s),
        Page::Docker => docker::refresh(s),
        Page::Certs => s.reload(Slot::Certs),
        Page::Cron => jobs::refresh(s),
        Page::Software => software::refresh(s),
        Page::Files => files::refresh(s),
        Page::Assistant => {}
        Page::Cloud => s.views.cloud_refresh = true,
    }
}

fn page(app: &mut App, ui: &mut Ui) {
    if app.session.as_ref().is_some_and(|s| s.page == Page::Cloud) {
        return cloud::show(app, ui);
    }
    let Some(s) = app.session.as_mut() else {
        return;
    };
    match s.page {
        Page::Overview => overview::show(s, ui),
        Page::Web if site_list(s) => sites::show(s, ui),
        Page::Web => web::show(s, ui),
        Page::Database => database::show(s, ui),
        Page::Docker => docker::show(s, ui),
        Page::Certs => certs::show(s, ui),
        Page::Cron => jobs::show(s, ui),
        Page::Software => software::show(s, ui),
        Page::Files => files::show(s, ui),
        Page::Assistant => assistant::show(s, ui),
        Page::Cloud => {}
    }
}

/// Web 页显示站点列表（旧版服务端只有配置文件视图）
fn site_list(s: &Session) -> bool {
    s.client.supports(ops_proto::FEATURE_SITES) && !s.views.web.files_view
}

/// 页面是否自带左栏
fn has_side_panel(s: &Session) -> bool {
    match s.page {
        Page::Cron | Page::Assistant => true,
        Page::Web => !site_list(s),
        _ => false,
    }
}

fn install_hint(s: &Session, service: Service) -> String {
    let os = s.system().map(|i| i.os.to_lowercase()).unwrap_or_default();
    let debian = ["debian", "ubuntu", "deepin", "uos"]
        .iter()
        .any(|n| os.contains(n));
    let manager = if debian { "apt" } else { "dnf" };
    let package = match service {
        Service::Nginx => "nginx",
        Service::Caddy => "caddy",
        Service::Mysql => "mariadb-server",
        Service::Docker if debian => "docker.io",
        Service::Docker => "docker-ce",
        Service::Cron if debian => "cron",
        Service::Cron => "cronie",
    };
    let note = match service {
        Service::Caddy => tr("（需要先添加 Caddy 软件源）"),
        Service::Docker if !debian => tr("（需要先添加 Docker 软件源）"),
        _ => "",
    };
    tf!(
        "在服务器上执行 sudo {} install {} {}",
        manager,
        package,
        note
    )
}

/// 软件未安装时显示安装指引并返回 `true`
fn not_installed(s: &mut Session, ui: &mut Ui, service: Service) -> bool {
    if s.service(service).is_none_or(|st| st.installed) {
        return false;
    }
    let title = tf!("此服务器未安装 {}", service.label());
    let managed = s.client.supports(ops_proto::FEATURE_SOFTWARE) && service != Service::Cron;
    if managed {
        if widgets::empty(
            ui,
            &title,
            tr("可以在软件管理中一键安装。"),
            Some(tr("打开软件管理")),
        ) {
            s.page = Page::Software;
            refresh(s);
        }
    } else if widgets::empty(ui, &title, &install_hint(s, service), Some(tr("重新检测"))) {
        refresh(s);
    }
    true
}

fn control(s: &mut Session, service: Service, action: ServiceAction) {
    use crate::app::{Confirm, Intent};
    use ServiceAction::*;
    let request = ops_proto::Request::ServiceControl { service, action };
    let target = format!("service:{service:?}");
    let name = service.label();
    let (title, body, verb) = match action {
        Stop => (
            tf!("停止 {}？", name),
            tr("停止后依赖它的网站或任务将不可用。"),
            tr("停止服务"),
        ),
        Restart => (
            tf!("重启 {}？", name),
            tr("重启期间现有连接会中断。"),
            tr("重启服务"),
        ),
        _ => {
            s.act(request, target, vec![Slot::System]);
            return;
        }
    };
    let intent = Intent::Send {
        request,
        target,
        refresh: vec![Slot::System],
    };
    s.confirm = Some(Confirm::new(title, body, verb, intent));
}

/// 按当前状态给出可用的服务操作（从右向左排列）
fn service_actions(s: &mut Session, ui: &mut Ui, st: &ServiceStatus) {
    use ServiceAction::*;
    if st.unit.is_none() {
        widgets::muted(ui, tr("未找到 systemd 服务"));
        return;
    }
    if s.busy(&format!("service:{:?}", st.service)) {
        ui.spinner();
        return;
    }
    if st.active {
        if widgets::button(ui, tr("停止")) {
            control(s, st.service, Stop);
        }
        if widgets::button(ui, tr("重启")) {
            control(s, st.service, Restart);
        }
        let reloadable = matches!(st.service, Service::Nginx | Service::Caddy);
        if reloadable && widgets::button(ui, tr("重载配置")) {
            control(s, st.service, Reload);
        }
    } else if widgets::button(ui, tr("启动")) {
        control(s, st.service, Start);
    }
}

fn boot_toggle(s: &mut Session, ui: &mut Ui, st: &ServiceStatus) {
    if st.unit.is_none() {
        return;
    }
    let label = tf!("{} 开机启动", st.service.label());
    let free = !s.busy(&format!("service:{:?}", st.service));
    if widgets::toggle(ui, st.enabled, &label, free) {
        let action = if st.enabled {
            ServiceAction::Disable
        } else {
            ServiceAction::Enable
        };
        control(s, st.service, action);
    }
}

/// 页面顶部的服务状态条
fn service_strip(s: &mut Session, ui: &mut Ui, service: Service) {
    let Some(st) = s.service(service).cloned() else {
        return;
    };
    ui.horizontal(|ui| {
        let (tone, text) = match (st.unit.is_some(), st.active) {
            (true, true) => (widgets::Tone::Ok, tr("运行中")),
            (true, false) => (widgets::Tone::Bad, tr("已停止")),
            (false, _) => (widgets::Tone::Idle, tr("状态未知")),
        };
        widgets::status(ui, tone, text);
        let version = format::short_version(&st.version);
        if !version.is_empty() {
            widgets::muted(ui, tf!("版本 {}", version)).on_hover_text(&st.version);
        }
        if st.unit.is_some() {
            ui.add_space(12.0);
            widgets::muted(ui, tr("开机启动"));
            boot_toggle(s, ui, &st);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            service_actions(s, ui, &st);
        });
    });
    ui.add_space(6.0);
}
