//! 云安全组：管理多家云厂商的安全组规则、云主机绑定的安全组，并守护本机公网 IP 的 22 端口。
//!
//! 请求由本机直接发往云厂商，不经过服务器；云账号随总密码保险库加密保存。

use super::theme::{self, palette};
use super::widgets::{self, Segment, Tone};
use crate::app::App;
use crate::cloud::guard::{self, State as Guard};
use crate::cloud::{Hub, Instance, Load, Perm, Provider, Rule};
use eframe::egui::{self, Align, Layout, RichText, Ui};
use egui_extras::Column;
use ops_client::i18n::tr;
use ops_client::tf;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Tab {
    #[default]
    Groups,
    Instances,
}

#[derive(Default)]
pub struct State {
    tab: Tab,
    filter: String,
    form: Option<Form>,
}

enum Form {
    Account(AccountForm),
    Group(GroupForm),
    Rule(RuleForm),
    Binding(BindingForm),
    Confirm(Confirm),
}

struct AccountForm {
    /// 编辑已有账号时的编号
    uid: Option<String>,
    provider: Provider,
    name: String,
    id: String,
    secret: String,
    /// 已提交，等待验证结果
    submitted: bool,
}

#[derive(Default)]
struct GroupForm {
    name: String,
    description: String,
    vpc: String,
}

struct RuleForm {
    egress: bool,
    protocol: &'static str,
    ports: String,
    cidr: String,
    deny: bool,
    priority: u32,
    intranet: bool,
    description: String,
}

struct BindingForm {
    instance: String,
    name: String,
    selected: Vec<String>,
}

struct Confirm {
    title: String,
    body: String,
    verb: &'static str,
    action: Action,
}

enum Action {
    DeleteGroup(String),
    DeleteAccount(String),
    Revoke(Box<Rule>),
}

const PROTOCOLS: [&str; 5] = ["TCP", "UDP", "ICMP", "GRE", "ALL"];

impl AccountForm {
    fn new() -> Self {
        AccountForm {
            uid: None,
            provider: Provider::Aliyun,
            name: String::new(),
            id: String::new(),
            secret: String::new(),
            submitted: false,
        }
    }
}

impl RuleForm {
    fn new(vpc: bool) -> Self {
        RuleForm {
            egress: false,
            protocol: "TCP",
            ports: "22/22".into(),
            cidr: String::new(),
            deny: false,
            priority: 1,
            intranet: vpc,
            description: String::new(),
        }
    }

    fn rule(&self) -> Rule {
        let ports = if matches!(self.protocol, "TCP" | "UDP") {
            self.ports.trim().to_string()
        } else {
            "-1/-1".to_string()
        };
        Rule {
            direction: if self.egress { "egress" } else { "ingress" }.into(),
            ip_protocol: self.protocol.into(),
            port_range: ports,
            cidr: self.cidr.trim().to_string(),
            policy: Some(if self.deny { "drop" } else { "accept" }.into()),
            priority: Some(self.priority.to_string()),
            nic_type: Some(
                if self.intranet {
                    "intranet"
                } else {
                    "internet"
                }
                .into(),
            ),
            description: Some(self.description.trim().to_string()),
            rule_id: None,
        }
    }
}

/// 隐去 Access Key 中间部分
fn mask(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    if chars.len() <= 8 {
        return "****".into();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}****{tail}")
}

fn direction(d: &str) -> &'static str {
    if d == "egress" {
        tr("出方向")
    } else {
        tr("入方向")
    }
}

fn policy(p: &str) -> &'static str {
    if p == "drop" {
        tr("拒绝")
    } else {
        tr("允许")
    }
}

/// 登录页进入的云安全组：还没连接服务器时，先在云上放行 V8 的端口
pub fn standalone(app: &mut App, ui: &mut Ui) {
    let top = if cfg!(target_os = "macos") { 40 } else { 16 };
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(palette(ui).bg)
                .inner_margin(egui::Margin {
                    left: 24,
                    right: 24,
                    top,
                    bottom: 12,
                }),
        )
        .show(ui, |ui| {
            if widgets::button(ui, tr("← 返回登录")) {
                app.cloud_screen = false;
            }
            show(app, ui);
        });
}

pub fn show(app: &mut App, ui: &mut Ui) {
    let App {
        cloud,
        cloud_view: st,
        vault,
        gate,
        session,
        ..
    } = app;
    let refresh = session
        .as_mut()
        .is_some_and(|s| std::mem::take(&mut s.views.cloud_refresh));
    if !cloud.load(vault) {
        widgets::header(ui, tr("云安全组"), |_| {});
        if widgets::empty(
            ui,
            tr("需要输入总密码"),
            tr("云账号的 AccessKey 用总密码加密保存，解锁后才能使用。"),
            Some(tr("输入总密码")),
        ) {
            gate.skipped = false;
            gate.focus = true;
        }
        return;
    }
    // 连接的服务器已关联云主机时，直接进入它的安全组
    let host = session
        .as_ref()
        .and_then(|s| ops_client::net::normalize_address(&s.address).ok())
        .map(|(host, _)| host);
    cloud.set_server(host);
    if std::mem::take(&mut cloud.goto_groups) {
        st.tab = Tab::Groups;
    }
    if refresh && cloud.active.is_some() {
        cloud.load_regions();
        cloud.load_detail();
        cloud.check_now();
    }
    let active = cloud.account().cloned();
    let mut logout = false;
    let mut reload = false;
    widgets::header(ui, tr("云安全组"), |ui| {
        if widgets::primary(ui, tr("添加云账号"), true) {
            st.form = Some(Form::Account(AccountForm::new()));
        }
        if active.is_some() {
            if widgets::button(ui, tr("刷新")) {
                reload = true;
            }
            if widgets::button(ui, tr("切换账号")) {
                logout = true;
            }
        }
    });
    if logout {
        cloud.logout();
    }
    if reload {
        cloud.load_regions();
        cloud.load_detail();
        cloud.check_now();
    }
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            // 为滚动条留出位置
            ui.set_max_width(ui.available_width() - 12.0);
            match &active {
                None => accounts(cloud, st, ui),
                Some(account) => workspace(cloud, st, account, ui),
            }
        });
    forms(cloud, st, ui.ctx());
    cloud.flush(vault);
}

// ---------- 账号列表 ----------

fn accounts(cloud: &mut Hub, st: &mut State, ui: &mut Ui) {
    let list = cloud.accounts().to_vec();
    if list.is_empty() {
        if widgets::empty(
            ui,
            tr("还没有云账号"),
            tr("添加阿里云、腾讯云、AWS 或华为云的 AccessKey 后，可以管理安全组并守护本机公网 IP。"),
            Some(tr("添加云账号")),
        ) {
            st.form = Some(Form::Account(AccountForm::new()));
        }
        return;
    }
    status_line(cloud, ui);
    let columns = [
        (tr("名称"), Column::initial(160.0).clip(true)),
        (tr("云厂商"), Column::initial(160.0).clip(true)),
        (
            tr("Access Key"),
            Column::remainder().at_least(120.0).clip(true),
        ),
        ("", widgets::exact(190.0)),
    ];
    let mut login = None;
    let mut edit = None;
    let mut delete = None;
    widgets::table_with(
        ui,
        "cloud_accounts",
        &columns,
        list.len(),
        false,
        |ui, row, col| {
            let a = &list[row];
            match col {
                0 => widgets::cell(ui, &a.name),
                1 => widgets::cell(ui, a.provider.label()),
                2 => widgets::cell_mono(ui, &mask(&a.id)),
                _ => {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !widgets::row_hot(ui) {
                            return;
                        }
                        if widgets::button(ui, tr("删除")) {
                            delete = Some(a.clone());
                        }
                        if widgets::button(ui, tr("编辑")) {
                            edit = Some(a.clone());
                        }
                        if widgets::primary(ui, tr("登录"), true) {
                            login = Some(a.uid.clone());
                        }
                    });
                }
            }
        },
    );
    if let Some(uid) = login {
        cloud.login(&uid);
    }
    if let Some(a) = edit {
        st.form = Some(Form::Account(AccountForm {
            uid: Some(a.uid),
            provider: a.provider,
            name: a.name,
            id: String::new(),
            secret: String::new(),
            submitted: false,
        }));
    }
    if let Some(a) = delete {
        st.form = Some(Form::Confirm(Confirm {
            title: tf!("删除云账号“{}”？", a.name),
            body: tr("只会从本机移除保存的 AccessKey，不会改动云上的任何资源。").into(),
            verb: tr("删除账号"),
            action: Action::DeleteAccount(a.uid),
        }));
    }
}

/// 最近一次操作的结果
fn status_line(cloud: &Hub, ui: &mut Ui) {
    let Some((level, text)) = &cloud.result else {
        return;
    };
    let tone = match level {
        crate::cloud::Level::Success => Tone::Ok,
        crate::cloud::Level::Warning => Tone::Warn,
        crate::cloud::Level::Error => Tone::Bad,
    };
    if tone == Tone::Bad {
        let color = palette(ui).bad;
        ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
    } else {
        widgets::status(ui, tone, text);
    }
}

// ---------- 已登录 ----------

fn workspace(cloud: &mut Hub, st: &mut State, account: &crate::cloud::hub::Account, ui: &mut Ui) {
    let mut region = None;
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(&account.name).font(theme::bold(14.0)));
        widgets::muted(ui, account.provider.label());
        ui.add_space(12.0);
        ui.label(tr("区域"));
        match &cloud.regions {
            Load::Ready(list) => {
                let current = list
                    .iter()
                    .find(|r| r.id == cloud.region)
                    .map_or(cloud.region.clone(), |r| format!("{}  ({})", r.name, r.id));
                egui::ComboBox::from_id_salt("cloud_region")
                    .selected_text(current)
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        for r in list {
                            let text = format!("{}  ({})", r.name, r.id);
                            if ui.selectable_label(r.id == cloud.region, text).clicked() {
                                region = Some(r.id.clone());
                            }
                        }
                    });
            }
            Load::Failed(e) => {
                let color = palette(ui).bad;
                ui.label(RichText::new(e).color(color));
                if widgets::button(ui, tr("重试")) {
                    cloud.load_regions();
                }
            }
            _ => {
                ui.spinner();
            }
        }
    });
    if let Some(r) = region {
        cloud.set_region(r);
    }
    ui.add_space(4.0);
    guard_card(cloud, ui);
    status_line(cloud, ui);
    ui.add_space(4.0);
    widgets::tabs(
        ui,
        &mut st.tab,
        &[(Tab::Groups, tr("安全组")), (Tab::Instances, tr("云主机"))],
    );
    if cloud.region.is_empty() {
        return;
    }
    match st.tab {
        Tab::Groups => groups(cloud, st, ui),
        Tab::Instances => instances(cloud, st, ui),
    }
}

/// IP 守护：本机公网 IP 是否已在守护的安全组放行 22 端口
fn guard_card(cloud: &mut Hub, ui: &mut Ui) {
    let watches = cloud.watches();
    let status = cloud.status.clone();
    let proxy_busy = cloud.busy.contains("proxy:allow");
    let mut check = false;
    let mut allow_proxy = false;
    let mut fix = None;
    widgets::card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(tr("IP 守护")).font(theme::bold(14.0)));
            match (&status.ip, &status.ip_error) {
                (Some(ip), _) => {
                    widgets::muted(ui, tf!("本机公网 IP {}", ip));
                }
                (None, Some(e)) => {
                    let color = palette(ui).bad;
                    ui.label(RichText::new(e).color(color));
                }
                _ => {}
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !watches.is_empty() {
                    if widgets::button(ui, tr("立即检测")) {
                        check = true;
                    }
                    let enabled = !proxy_busy;
                    if ui
                        .add_enabled(enabled, egui::Button::new(tr("放行代理出口 IP")))
                        .on_hover_text(tr(
                            "通过本机代理检测出口 IP，并放行它的 22 端口（对所有已守护的安全组生效）",
                        ))
                        .clicked()
                    {
                        allow_proxy = true;
                    }
                    if proxy_busy {
                        ui.spinner();
                    }
                }
            });
        });
        if watches.is_empty() {
            widgets::muted(
                ui,
                tr("在安全组详情中开启「守护本机公网 IP 的 22 端口」后，这里会持续检测并在未放行时提醒。"),
            );
            return;
        }
        if status.checked_at.is_none() {
            ui.horizontal(|ui| {
                ui.spinner();
                widgets::muted(ui, tr("正在检测…"));
            });
        }
        for item in &status.items {
            ui.horizontal(|ui| {
                let (tone, text) = match item.state {
                    Guard::Ok => (Tone::Ok, tr("已放行").to_string()),
                    Guard::Missing => (Tone::Bad, tr("未放行").to_string()),
                    Guard::Failed => (
                        Tone::Warn,
                        tf!("检查失败：{}", item.error.clone().unwrap_or_default()),
                    ),
                };
                widgets::status(ui, tone, &text);
                ui.label(&item.watch.name);
                widgets::muted(ui, item.watch.region.clone());
                if item.state == Guard::Missing {
                    let key = format!("fix:{}", item.watch.sg_id);
                    let busy = cloud.busy.contains(&key);
                    if ui
                        .add_enabled(!busy, egui::Button::new(tr("一键替换")))
                        .on_hover_text(tr(
                            "放行当前公网 IP 的 22 端口，并撤销本软件创建的旧规则，不会改动其他规则",
                        ))
                        .clicked()
                    {
                        fix = Some((item.watch.region.clone(), item.watch.sg_id.clone()));
                    }
                    if busy {
                        ui.spinner();
                    }
                }
            });
        }
    });
    if check {
        cloud.check_now();
    }
    if allow_proxy {
        cloud.allow_proxy_ip();
    }
    if let Some((region, sg)) = fix {
        cloud.fix_ip(&region, &sg);
    }
}

// ---------- 安全组 ----------

fn groups(cloud: &mut Hub, st: &mut State, ui: &mut Ui) {
    if matches!(cloud.groups, Load::Idle) {
        cloud.load_groups();
    }
    ui.horizontal(|ui| {
        widgets::search(ui, &mut st.filter, tr("按名称或 ID 筛选"));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::primary(ui, tr("新建安全组"), !cloud.busy.contains("group:create")) {
                st.form = Some(Form::Group(GroupForm::default()));
            }
        });
    });
    let list = match &cloud.groups {
        Load::Ready(list) => list.clone(),
        Load::Failed(e) => {
            if widgets::empty(ui, tr("读取失败"), e, Some(tr("重新读取"))) {
                cloud.groups = Load::Idle;
            }
            return;
        }
        _ => {
            ui.vertical_centered(|ui| {
                ui.add_space(24.0);
                ui.spinner();
            });
            return;
        }
    };
    let filter = st.filter.clone();
    let shown: Vec<_> = list
        .iter()
        .filter(|g| widgets::matches(&filter, &[g.name.clone(), g.id.clone()]))
        .cloned()
        .collect();
    if shown.is_empty() {
        widgets::empty(
            ui,
            if list.is_empty() {
                tr("这个区域还没有安全组")
            } else {
                tr("没有匹配的安全组")
            },
            "",
            None,
        );
        return;
    }
    let wide = widgets::wide(ui, 860.0);
    let mut columns = vec![
        (tr("名称"), Column::initial(170.0).clip(true)),
        (tr("ID"), Column::initial(190.0).clip(true)),
        (tr("描述"), Column::remainder().at_least(120.0).clip(true)),
    ];
    if wide {
        columns.push((tr("VPC"), widgets::exact(160.0)));
    }
    columns.push(("", widgets::exact(110.0)));
    let last = columns.len() - 1;
    let selected = cloud.selected.clone();
    let mut open = None;
    widgets::table_selected(
        ui,
        "cloud_groups",
        shown
            .iter()
            .position(|g| selected.as_deref() == Some(g.id.as_str())),
    );
    widgets::table_with(
        ui,
        "cloud_groups",
        &columns,
        shown.len(),
        false,
        |ui, row, col| {
            let g = &shown[row];
            match col {
                0 => {
                    let mut text = RichText::new(&g.name);
                    if selected.as_deref() == Some(g.id.as_str()) {
                        text = text.font(theme::bold(14.0));
                    }
                    ui.add(egui::Label::new(text).truncate());
                }
                1 => widgets::cell_mono(ui, &g.id),
                2 => widgets::cell(ui, &g.description),
                c if c == last => {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !widgets::row_hot(ui) {
                            return;
                        }
                        if widgets::button(ui, tr("查看规则")) {
                            open = Some(g.id.clone());
                        }
                    });
                }
                _ => widgets::cell_mono(ui, &g.vpc_id),
            }
        },
    );
    if let Some(id) = open {
        cloud.select(&id);
    }
    if cloud.selected.is_some() {
        ui.add_space(8.0);
        detail(cloud, st, ui);
    }
}

fn detail(cloud: &mut Hub, st: &mut State, ui: &mut Ui) {
    let Some(id) = cloud.selected.clone() else {
        return;
    };
    let region = cloud.region.clone();
    let caps = cloud.account().map(|a| a.provider.caps());
    let busy_delete = cloud.busy.contains("group:delete");
    let mut reload = false;
    let mut close = false;
    let mut watch = None;
    let mut revoke = None;
    let detail = match &cloud.detail {
        Load::Ready(d) => Some(d.clone()),
        _ => None,
    };
    let watching = cloud.watching(&region, &id);
    let failed = match &cloud.detail {
        Load::Failed(e) => Some(e.clone()),
        _ => None,
    };
    let loading = matches!(cloud.detail, Load::Loading | Load::Idle);
    widgets::card(ui, |ui| {
        ui.horizontal(|ui| {
            let title = detail
                .as_ref()
                .map_or(id.clone(), |d| format!("{}  ·  {}", d.name, d.id));
            ui.label(RichText::new(title).font(theme::bold(15.0)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if widgets::button(ui, tr("关闭")) {
                    close = true;
                }
                if widgets::button(ui, tr("刷新")) {
                    reload = true;
                }
                if let Some(d) = &detail {
                    if widgets::primary(ui, tr("添加规则"), !cloud.busy.contains("rule:add")) {
                        st.form = Some(Form::Rule(RuleForm::new(!d.vpc_id.is_empty())));
                        // 公网 IP 可能已变：每次打开都重新检测，不沿用上次的结果
                        cloud.local_ip = None;
                        cloud.detect_local_ip();
                    }
                    if widgets::danger(ui, tr("删除安全组"), !busy_delete) {
                        st.form = Some(Form::Confirm(Confirm {
                            title: tf!("删除安全组“{}”？", d.name),
                            body: tr("仍被云主机使用的安全组无法删除。").into(),
                            verb: tr("删除安全组"),
                            action: Action::DeleteGroup(d.id.clone()),
                        }));
                    }
                }
            });
        });
        if loading {
            ui.vertical_centered(|ui| ui.spinner());
            return;
        }
        if let Some(e) = &failed {
            let color = palette(ui).bad;
            ui.label(RichText::new(e).color(color));
            return;
        }
        let Some(d) = &detail else {
            return;
        };
        ui.horizontal(|ui| {
            if widgets::toggle(ui, watching, tr("守护本机公网 IP 的 22 端口"), true) {
                watch = Some((d.name.clone(), !watching));
            }
            ui.label(tr("守护本机公网 IP 的 22 端口"))
                .on_hover_text(tr(
                    "定时检测本机公网 IP 是否已放行 22 端口，未放行时提醒，并可一键替换。只会修改描述为守护标记的规则。",
                ));
        });
        if !d.description.is_empty() {
            widgets::muted(ui, &d.description);
        }
        ui.add_space(4.0);
        if d.permissions.is_empty() {
            widgets::muted(ui, tr("没有规则"));
            return;
        }
        let priority = caps.is_some_and(|c| c.priority);
        let mut columns = vec![
            (tr("方向"), widgets::exact(70.0)),
            (tr("协议"), widgets::exact(70.0)),
            (tr("端口"), widgets::exact(100.0)),
            (tr("授权对象"), Column::initial(160.0).clip(true)),
            (tr("策略"), widgets::exact(60.0)),
        ];
        if priority {
            columns.push((tr("优先级"), widgets::exact(70.0)));
        }
        columns.push((tr("描述"), Column::remainder().at_least(100.0).clip(true)));
        columns.push(("", widgets::exact(70.0)));
        let last = columns.len() - 1;
        let revoking = cloud.busy.contains("rule:revoke");
        widgets::table_with(
            ui,
            "cloud_rules",
            &columns,
            d.permissions.len(),
            false,
            |ui, row, col| {
                let p: &Perm = &d.permissions[row];
                let col = if !priority && col >= 5 { col + 1 } else { col };
                match col {
                    0 => widgets::cell(ui, direction(&p.direction)),
                    1 => widgets::cell(ui, &p.ip_protocol),
                    2 => widgets::cell_mono(ui, &p.port_range),
                    3 => widgets::cell_mono(ui, &p.cidr),
                    4 => {
                        let tone = if p.policy == "drop" {
                            Tone::Bad
                        } else {
                            Tone::Ok
                        };
                        widgets::chip(ui, tone, policy(&p.policy));
                    }
                    5 => widgets::cell(ui, &p.priority),
                    6 => {
                        if p.description == guard::TAG || p.description == guard::PROXY_TAG {
                            ui.horizontal(|ui| {
                                widgets::chip(ui, Tone::Idle, tr("守护"));
                                widgets::cell(ui, &p.description);
                            });
                        } else {
                            widgets::cell(ui, &p.description);
                        }
                    }
                    c if c == last + usize::from(!priority) => {
                        if !widgets::row_hot(ui) {
                            return;
                        }
                        let removable = p.ip_protocol != "TEMPLATE";
                        if ui
                            .add_enabled(removable && !revoking, egui::Button::new(tr("删除")))
                            .clicked()
                        {
                            let mut rule = p.to_rule();
                            if p.nic_type.is_empty() {
                                let nic = if d.vpc_id.is_empty() {
                                    "internet"
                                } else {
                                    "intranet"
                                };
                                rule.nic_type = Some(nic.into());
                            }
                            revoke = Some(Box::new(rule));
                        }
                    }
                    _ => {}
                }
            },
        );
    });
    if close {
        cloud.selected = None;
        cloud.detail = Load::Idle;
    }
    if reload {
        cloud.load_detail();
    }
    if let Some((name, on)) = watch {
        cloud.set_watch(region, id, name, on);
        cloud.check_now();
    }
    if let Some(rule) = revoke {
        st.form = Some(Form::Confirm(Confirm {
            title: tr("删除这条规则？").into(),
            body: tf!(
                "{} {} {} {}",
                direction(&rule.direction),
                rule.ip_protocol,
                rule.port_range,
                rule.cidr
            ),
            verb: tr("删除规则"),
            action: Action::Revoke(rule),
        }));
    }
}

// ---------- 云主机 ----------

fn instances(cloud: &mut Hub, st: &mut State, ui: &mut Ui) {
    if matches!(cloud.instances, Load::Idle) {
        cloud.load_instances();
    }
    // 显示安全组名称需要先读取安全组
    if matches!(cloud.groups, Load::Idle) {
        cloud.load_groups();
    }
    let list: Vec<Instance> = match &cloud.instances {
        Load::Ready(list) => list.clone(),
        Load::Failed(e) => {
            if widgets::empty(ui, tr("读取失败"), e, Some(tr("重新读取"))) {
                cloud.instances = Load::Idle;
            }
            return;
        }
        _ => {
            ui.vertical_centered(|ui| {
                ui.add_space(24.0);
                ui.spinner();
            });
            return;
        }
    };
    if list.is_empty() {
        widgets::empty(ui, tr("这个区域没有云主机"), "", None);
        return;
    }
    let names: std::collections::HashMap<String, String> = cloud
        .groups
        .ready()
        .map(|g| g.iter().map(|g| (g.id.clone(), g.name.clone())).collect())
        .unwrap_or_default();
    let wide = widgets::wide(ui, 980.0);
    let mut columns = vec![
        (tr("名称"), Column::initial(150.0).clip(true)),
        (tr("ID"), Column::initial(150.0).clip(true)),
        (tr("状态"), widgets::exact(80.0)),
        (tr("公网 IP"), Column::initial(130.0).clip(true)),
    ];
    if wide {
        columns.push((tr("内网 IP"), Column::initial(130.0).clip(true)));
    }
    columns.push((tr("安全组"), Column::remainder().at_least(140.0).clip(true)));
    columns.push(("", widgets::exact(220.0)));
    let last = columns.len() - 1;
    let busy = cloud.busy.contains("instance:groups");
    let mut edit = None;
    let mut rules: Option<String> = None;
    widgets::table_with(
        ui,
        "cloud_instances",
        &columns,
        list.len(),
        false,
        |ui, row, col| {
            let i = &list[row];
            let col = if !wide && col >= 4 { col + 1 } else { col };
            match col {
                0 => widgets::cell(ui, &i.name),
                1 => widgets::cell_mono(ui, &i.id),
                2 => {
                    let tone = match i.status.as_str() {
                        "running" => Tone::Ok,
                        "stopped" => Tone::Idle,
                        _ => Tone::Warn,
                    };
                    widgets::chip(ui, tone, &i.status);
                }
                3 => widgets::cell_mono(ui, &i.public_ips.join(", ")),
                4 => widgets::cell_mono(ui, &i.private_ips.join(", ")),
                5 => {
                    let text: Vec<String> = i
                        .group_ids
                        .iter()
                        .map(|id| names.get(id).cloned().unwrap_or_else(|| id.clone()))
                        .collect();
                    widgets::cell(ui, &text.join(", "));
                }
                c if c == last + usize::from(!wide) => {
                    if !widgets::row_hot(ui) {
                        return;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let response = ui.add_enabled(
                            !busy && i.locked.is_empty(),
                            egui::Button::new(tr("修改安全组")),
                        );
                        let response = if i.locked.is_empty() {
                            response
                        } else {
                            response.on_disabled_hover_text(&i.locked)
                        };
                        if response.clicked() {
                            edit = Some(i.clone());
                        }
                        match i.group_ids.as_slice() {
                            [] => {}
                            [only] => {
                                if widgets::button(ui, tr("配置规则")) {
                                    rules = Some(only.clone());
                                }
                            }
                            many => {
                                ui.menu_button(tr("配置规则"), |ui| {
                                    for id in many {
                                        let name = names.get(id).unwrap_or(id);
                                        if widgets::button(ui, name) {
                                            rules = Some(id.clone());
                                            ui.close();
                                        }
                                    }
                                });
                            }
                        }
                    });
                }
                _ => {}
            }
        },
    );
    if let Some(id) = rules {
        st.tab = Tab::Groups;
        cloud.select(&id);
    }
    if let Some(i) = edit {
        st.form = Some(Form::Binding(BindingForm {
            instance: i.id,
            name: if i.name.is_empty() { i.vpc_id } else { i.name },
            selected: i.group_ids,
        }));
    }
}

// ---------- 表单 ----------

fn modal_frame(ctx: &egui::Context) -> egui::Frame {
    let p = theme::palette_ctx(ctx);
    egui::Frame::new()
        .fill(p.surface)
        .stroke(egui::Stroke::new(1.0, p.border))
        .corner_radius(egui::CornerRadius::same(theme::R_DIALOG))
        .inner_margin(egui::Margin::same(22))
}

/// 底部的提交与取消按钮，返回 `Some(true)` 提交、`Some(false)` 取消
fn buttons(ui: &mut Ui, verb: &str, ready: bool, busy: bool) -> Option<bool> {
    let mut choice = None;
    ui.add_space(12.0);
    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
        if widgets::primary(ui, verb, ready && !busy) {
            choice = Some(true);
        }
        if widgets::button(ui, tr("取消")) {
            choice = Some(false);
        }
        if busy {
            ui.spinner();
        }
    });
    choice
}

fn forms(cloud: &mut Hub, st: &mut State, ctx: &egui::Context) {
    let Some(form) = st.form.take() else {
        return;
    };
    let frame = modal_frame(ctx);
    let next = match form {
        Form::Account(mut f) => {
            let busy = cloud.busy.contains("account:save");
            let mut choice = None;
            let editing = f.uid.is_some();
            let title = if editing {
                tr("编辑云账号")
            } else {
                tr("添加云账号")
            };
            // 提交后等待验证：成功就关闭，失败留在表单里并显示原因
            if f.submitted && !busy {
                f.submitted = false;
                if matches!(cloud.result, Some((crate::cloud::Level::Success, _))) {
                    choice = Some(false);
                }
            }
            let m = egui::Modal::new(egui::Id::NULL.with("cloud_account"))
                .frame(frame)
                .show(ctx, |ui| {
                    ui.set_width(380.0);
                    ui.label(RichText::new(title).font(theme::bold(16.0)));
                    ui.add_space(6.0);
                    if !editing {
                        ui.label(tr("云厂商"));
                        egui::ComboBox::from_id_salt("cloud_provider")
                            .selected_text(f.provider.label())
                            .width(ui.available_width())
                            .show_ui(ui, |ui| {
                                for p in Provider::ALL {
                                    ui.selectable_value(&mut f.provider, p, p.label());
                                }
                            });
                    }
                    let (id_label, secret_label) = f.provider.key_labels();
                    widgets::field(ui, tr("名称（可选）"), &mut f.name, "");
                    let hint = if editing { tr("留空表示不修改") } else { "" };
                    widgets::field(ui, id_label, &mut f.id, hint);
                    widgets::password(ui, secret_label, &mut f.secret, false);
                    if editing {
                        widgets::muted(ui, tr("Access Key 与 Secret 留空表示不修改。"));
                    }
                    widgets::muted(
                        ui,
                        tr("保存前会用它读取区域列表来验证。建议使用只授予安全组与云主机权限的子账号 Key。"),
                    );
                    if !busy {
                        status_line(cloud, ui);
                    }
                    let ready = editing || (!f.id.trim().is_empty() && !f.secret.trim().is_empty());
                    let pressed = buttons(ui, tr("保存"), ready, busy);
                    if pressed == Some(true) {
                        f.submitted = true;
                        match &f.uid {
                            Some(uid) => cloud.update_account(
                                uid,
                                f.name.clone(),
                                f.id.clone(),
                                f.secret.clone(),
                            ),
                            None => cloud.add_account(
                                f.provider,
                                f.name.clone(),
                                f.id.clone(),
                                f.secret.clone(),
                            ),
                        }
                    } else {
                        choice = choice.or(pressed);
                    }
                });
            if m.should_close() {
                choice = Some(false);
            }
            match choice {
                Some(_) => None,
                None => Some(Form::Account(f)),
            }
        }
        Form::Group(mut f) => {
            let vpc = cloud.account().is_some_and(|a| a.provider.caps().vpc);
            let mut choice = None;
            let m = egui::Modal::new(egui::Id::NULL.with("cloud_group"))
                .frame(frame)
                .show(ctx, |ui| {
                    ui.set_width(380.0);
                    ui.label(RichText::new(tr("新建安全组")).font(theme::bold(16.0)));
                    ui.add_space(6.0);
                    widgets::field(ui, tr("名称"), &mut f.name, "");
                    widgets::field(ui, tr("描述（可选）"), &mut f.description, "");
                    if vpc {
                        widgets::field(ui, tr("VPC ID（可选）"), &mut f.vpc, "");
                    }
                    choice = buttons(ui, tr("创建"), !f.name.trim().is_empty(), false);
                });
            if m.should_close() {
                choice = Some(false);
            }
            match choice {
                Some(true) => {
                    cloud.create_group(f.name, f.description, f.vpc);
                    None
                }
                Some(false) => None,
                None => Some(Form::Group(f)),
            }
        }
        Form::Rule(mut f) => {
            let caps = cloud.account().map(|a| a.provider.caps());
            let my_ip = match &cloud.local_ip {
                Some(Ok(ip)) => Some(ip.clone()),
                // 正在重新检测时不用可能已过期的守护结果
                _ if cloud.detecting => None,
                _ => cloud.status.ip.clone(),
            };
            let detect_failed = matches!(cloud.local_ip, Some(Err(_))) && my_ip.is_none();
            let detecting = cloud.detecting;
            let mut detect = my_ip.is_none() && !detecting && !detect_failed;
            let mut choice = None;
            let m = egui::Modal::new(egui::Id::NULL.with("cloud_rule"))
                .frame(frame)
                .show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.label(RichText::new(tr("添加规则")).font(theme::bold(16.0)));
                    ui.add_space(6.0);
                    ui.label(tr("方向"));
                    let dirs = [
                        Segment::new(false, tr("入方向")),
                        Segment::new(true, tr("出方向")),
                    ];
                    if let Some(v) = widgets::segments(ui, f.egress, &dirs) {
                        f.egress = v;
                    }
                    ui.label(tr("协议"));
                    egui::ComboBox::from_id_salt("cloud_protocol")
                        .selected_text(f.protocol)
                        .show_ui(ui, |ui| {
                            for p in PROTOCOLS {
                                ui.selectable_value(&mut f.protocol, p, p);
                            }
                        });
                    if matches!(f.protocol, "TCP" | "UDP") {
                        widgets::field(ui, tr("端口范围（起/止）"), &mut f.ports, "22/22");
                    }
                    widgets::field(ui, tr("授权对象（CIDR）"), &mut f.cidr, "1.2.3.4/32");
                    ui.horizontal(|ui| {
                        if widgets::button(ui, tr("V8 端口 7810")) {
                            f.protocol = "TCP";
                            f.ports = "7810/7810".into();
                        }
                        match &my_ip {
                            Some(ip) => {
                                if widgets::button(ui, &tf!("本机公网 IP {}", ip)) {
                                    f.cidr = format!("{ip}/32");
                                }
                            }
                            None if detecting => {
                                ui.spinner();
                                widgets::muted(ui, tr("正在检测本机公网 IP…"));
                            }
                            None => {
                                if widgets::button(ui, tr("本机公网 IP（检测失败，重试）"))
                                {
                                    detect = true;
                                }
                            }
                        }
                        if widgets::button(ui, tr("所有 IPv4")) {
                            f.cidr = "0.0.0.0/0".into();
                        }
                    });
                    if caps.is_some_and(|c| c.drop) {
                        ui.label(tr("策略"));
                        let items = [
                            Segment::new(false, tr("允许")),
                            Segment::new(true, tr("拒绝")),
                        ];
                        if let Some(v) = widgets::segments(ui, f.deny, &items) {
                            f.deny = v;
                        }
                    }
                    if caps.is_some_and(|c| c.priority) {
                        ui.label(tr("优先级（1–100，数字越小越优先）"));
                        ui.add(egui::DragValue::new(&mut f.priority).range(1..=100));
                    }
                    if caps.is_some_and(|c| c.nic_type) {
                        ui.label(tr("网卡类型"));
                        let items = [
                            Segment::new(true, tr("内网")),
                            Segment::new(false, tr("公网")),
                        ];
                        if let Some(v) = widgets::segments(ui, f.intranet, &items) {
                            f.intranet = v;
                        }
                    }
                    widgets::field(ui, tr("描述（可选）"), &mut f.description, "");
                    choice = buttons(ui, tr("添加"), !f.cidr.trim().is_empty(), false);
                });
            if m.should_close() {
                choice = Some(false);
            }
            if detect {
                cloud.detect_local_ip();
            }
            match choice {
                Some(true) => {
                    cloud.add_rule(f.rule());
                    None
                }
                Some(false) => None,
                None => Some(Form::Rule(f)),
            }
        }
        Form::Binding(mut f) => {
            let groups = cloud.groups.ready().cloned().unwrap_or_default();
            let mut choice = None;
            let m = egui::Modal::new(egui::Id::NULL.with("cloud_binding"))
                .frame(frame)
                .show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.label(RichText::new(tf!("修改安全组 · {}", f.name)).font(theme::bold(16.0)));
                    ui.add_space(6.0);
                    widgets::muted(ui, tr("勾选要绑定的安全组，至少保留一个。"));
                    egui::ScrollArea::vertical()
                        .max_height(260.0)
                        .show(ui, |ui| {
                            if groups.is_empty() {
                                ui.spinner();
                            }
                            for g in &groups {
                                let mut on = f.selected.contains(&g.id);
                                if ui
                                    .checkbox(&mut on, format!("{}  ({})", g.name, g.id))
                                    .changed()
                                {
                                    if on {
                                        f.selected.push(g.id.clone());
                                    } else {
                                        f.selected.retain(|id| id != &g.id);
                                    }
                                }
                            }
                        });
                    let busy = cloud.busy.contains("instance:groups");
                    choice = buttons(ui, tr("保存"), !f.selected.is_empty(), busy);
                });
            if m.should_close() {
                choice = Some(false);
            }
            match choice {
                Some(true) => {
                    cloud.set_instance_groups(f.instance, f.selected);
                    None
                }
                Some(false) => None,
                None => Some(Form::Binding(f)),
            }
        }
        Form::Confirm(c) => {
            let mut choice = None;
            let m = egui::Modal::new(egui::Id::NULL.with("cloud_confirm"))
                .frame(frame)
                .show(ctx, |ui| {
                    ui.set_width(380.0);
                    ui.add(
                        egui::Label::new(RichText::new(&c.title).font(theme::bold(16.0))).wrap(),
                    );
                    ui.add_space(4.0);
                    ui.add(egui::Label::new(&c.body).wrap());
                    ui.add_space(12.0);
                    ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                        if widgets::danger(ui, c.verb, true) {
                            choice = Some(true);
                        }
                        if widgets::button(ui, tr("取消")) {
                            choice = Some(false);
                        }
                    });
                });
            if m.should_close() {
                choice = Some(false);
            }
            match choice {
                Some(true) => {
                    match c.action {
                        Action::DeleteGroup(id) => cloud.delete_group(id),
                        Action::DeleteAccount(uid) => cloud.remove_account(&uid),
                        Action::Revoke(rule) => cloud.revoke_rule(*rule),
                    }
                    None
                }
                Some(false) => None,
                None => Some(Form::Confirm(c)),
            }
        }
    };
    st.form = next;
}
