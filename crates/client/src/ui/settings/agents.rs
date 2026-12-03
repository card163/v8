//! 设置 → AI 助手：注册支持 ACP（Agent Client Protocol）的 agent。

use super::heading;
use crate::acp_proxy::Listen;
use crate::agents::{self, AgentConfig};
use crate::app::Session;
use crate::ui::{theme, widgets};
use eframe::egui::{self, RichText, Ui};
use ops_client::i18n::tr;
use ops_client::tf;

/// 正在编辑的 agent；`index` 为 `None` 表示新建
pub struct Edit {
    index: Option<usize>,
    draft: AgentConfig,
}

/// 正在后台安装适配器的一键配置
struct Job {
    spec: &'static agents::Spec,
    result: std::sync::mpsc::Receiver<Result<std::path::PathBuf, String>>,
}

/// 正在填写的远程 ACP 代理
#[derive(Default)]
struct Remote {
    name: String,
    address: String,
    token: String,
    agent: String,
    reveal: bool,
}

impl Remote {
    fn new() -> Remote {
        Remote {
            name: tr("远程 ACP 代理").into(),
            ..Remote::default()
        }
    }

    fn problem(&self) -> Option<&'static str> {
        if self.name.trim().is_empty() {
            Some(tr("请填写名称"))
        } else if self.address.trim().is_empty() {
            Some(tr("请填写代理地址"))
        } else {
            None
        }
    }

    /// 用本程序的桥接模式把远程代理伪装成一个本机 agent；令牌放环境变量，不出现在进程参数里
    fn config(&self) -> Result<AgentConfig, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let address = self.address.trim();
        let url = if address.contains("://") {
            address.to_string()
        } else {
            format!("ws://{address}")
        };
        let mut args = vec![crate::acp_bridge::FLAG, url.as_str()];
        if !self.agent.trim().is_empty() {
            args.extend(["--agent", self.agent.trim()]);
        }
        let mut config = AgentConfig::new(self.name.trim(), &exe.to_string_lossy(), &args);
        if !self.token.trim().is_empty() {
            config.env = vec![(
                crate::acp_bridge::TOKEN_ENV.to_string(),
                self.token.trim().to_string(),
            )];
        }
        config.no_mcp = true;
        Ok(config)
    }
}

#[derive(Default)]
pub struct Form {
    editing: Option<Edit>,
    remote: Option<Remote>,
    jobs: Vec<Job>,
    /// 最近一次一键配置失败的原因，按 agent id
    errors: std::collections::HashMap<&'static str, String>,
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    heading(ui, tr("AI 助手"));
    ui.add_space(8.0);
    widgets::muted(
        ui,
        tr("注册支持 Agent Client Protocol（ACP）的编程助手，如 Claude Code、Codex。助手在本机运行，通过 V8 操作当前服务器；修改服务器的操作会先请你确认。"),
    );
    ui.add_space(10.0);
    if s.views.settings.agents.remote.is_some() {
        remote_form(s, ui);
    } else if s.views.settings.agents.editing.is_some() {
        form(s, ui);
    } else {
        list(s, ui);
    }
}

/// 注册（或覆盖）一键配置的 agent，并选为当前助手
fn configure(s: &mut Session, spec: &'static agents::Spec, adapter: &std::path::Path) {
    let mut list = s.assistant.agents.clone();
    agents::upsert(&mut list, agents::config_for(spec, adapter));
    s.save_agents(list);
    if s.assistant.status == crate::assistant::Status::Idle {
        s.assistant.selected = Some(spec.id.into());
    }
    s.toast(crate::app::ToastKind::Success, tf!("{} 已配置", spec.name));
}

/// 收取后台安装的结果
fn poll_jobs(s: &mut Session, ui: &Ui) {
    let form = &mut s.views.settings.agents;
    let mut done = Vec::new();
    form.jobs.retain(|job| match job.result.try_recv() {
        Ok(result) => {
            done.push((job.spec, result));
            false
        }
        Err(std::sync::mpsc::TryRecvError::Empty) => true,
        Err(_) => false,
    });
    if !form.jobs.is_empty() {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(300));
    }
    for (spec, result) in done {
        match result {
            Ok(adapter) => {
                s.views.settings.agents.errors.remove(spec.id);
                configure(s, spec, &adapter);
            }
            Err(e) => {
                s.views.settings.agents.errors.insert(spec.id, e);
            }
        }
    }
}

fn start_install(s: &mut Session, ui: &Ui, spec: &'static agents::Spec) {
    let (tx, rx) = std::sync::mpsc::channel();
    let ctx = ui.ctx().clone();
    std::thread::spawn(move || {
        let _ = tx.send(agents::install(spec).map_err(|e| format!("{e:#}")));
        ctx.request_repaint();
    });
    let form = &mut s.views.settings.agents;
    form.errors.remove(spec.id);
    form.jobs.push(Job { spec, result: rx });
}

/// 一键配置：自动检测本机的 Claude Code、Codex，找到适配器就直接注册，否则先安装
fn quick_setup(s: &mut Session, ui: &mut Ui) {
    ui.label(RichText::new(tr("一键配置")).font(theme::bold(14.0)));
    widgets::muted(
        ui,
        tr("自动检测本机环境并完成配置：找到适配器就直接使用，否则安装到 V8 的私有目录。"),
    );
    ui.add_space(6.0);
    let mut action = None;
    for d in agents::detect(&s.assistant.agents) {
        let installing = s
            .views
            .settings
            .agents
            .jobs
            .iter()
            .any(|j| j.spec.id == d.spec.id);
        widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(d.spec.name).font(theme::bold(14.0)));
                if d.configured {
                    widgets::chip(ui, widgets::Tone::Ok, tr("已配置"));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if installing {
                        ui.spinner();
                        widgets::muted(ui, tr("正在安装…"));
                    } else {
                        let ready = d.adapter.is_some() || d.npm.is_some();
                        let label = if d.configured {
                            tr("重新配置")
                        } else {
                            tr("一键配置")
                        };
                        let clicked = if d.configured {
                            ui.add_enabled(ready, egui::Button::new(label)).clicked()
                        } else {
                            widgets::primary(ui, label, ready)
                        };
                        if clicked {
                            action = Some(d.spec);
                        }
                    }
                });
            });
            let note = match (&d.adapter, &d.npm) {
                (Some(path), _) => tf!("适配器：{}", path.display()),
                (None, Some(_)) => tf!("将通过 npm 安装 {}", d.spec.package),
                (None, None) => tr("需要先安装 Node.js（npm）").to_string(),
            };
            widgets::muted(ui, note);
            let cli = match &d.cli {
                Some(path) => tf!("已检测到 {}：{}", d.spec.cli, path.display()),
                None => tf!("未找到 {} 命令行程序", d.spec.cli),
            };
            widgets::muted(ui, cli);
            if d.signed_in {
                widgets::muted(ui, tr("已检测到登录信息"));
            } else {
                widgets::muted(
                    ui,
                    tf!(
                        "未检测到登录信息，首次使用前请在终端运行 {} 登录",
                        d.spec.cli
                    ),
                );
            }
            if let Some(e) = s.views.settings.agents.errors.get(d.spec.id) {
                let color = theme::palette(ui).bad;
                ui.add(egui::Label::new(RichText::new(e).color(color)).wrap());
            }
        });
        ui.add_space(6.0);
    }
    if let Some(spec) = action {
        let adapter = agents::detect(&s.assistant.agents)
            .into_iter()
            .find(|d| d.spec.id == spec.id)
            .and_then(|d| d.adapter);
        match adapter {
            Some(path) => configure(s, spec, &path),
            None => start_install(s, ui, spec),
        }
    }
    ui.add_space(8.0);
}

fn list(s: &mut Session, ui: &mut Ui) {
    poll_jobs(s, ui);
    quick_setup(s, ui);
    let mut edit = None;
    let agents = s.assistant.agents.clone();
    if !agents.is_empty() {
        ui.label(RichText::new(tr("已注册的 Agent")).font(theme::bold(14.0)));
        ui.add_space(4.0);
    }
    for (i, a) in agents.iter().enumerate() {
        widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(&a.name).font(theme::bold(14.0)));
                    let (program, args) = a.command();
                    widgets::muted(ui, format!("{program} {}", args.join(" ")).trim());
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if widgets::button(ui, tr("编辑")) {
                        edit = Some(Edit {
                            index: Some(i),
                            draft: a.clone(),
                        });
                    }
                });
            });
        });
        ui.add_space(6.0);
    }
    ui.label(RichText::new(tr("手动添加")).font(theme::bold(14.0)));
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        if widgets::button(ui, tr("自定义…")) {
            edit = Some(Edit {
                index: None,
                draft: AgentConfig::new("", "", &[]),
            });
        }
        if widgets::button(ui, tr("远程 ACP 代理…")) {
            s.views.settings.agents.remote = Some(Remote::new());
        }
        for preset in agents::presets() {
            if agents.iter().any(|a| a.name == preset.name) {
                continue;
            }
            if widgets::button(ui, &preset.name) {
                edit = Some(Edit {
                    index: None,
                    draft: preset,
                });
            }
        }
    });
    ui.add_space(6.0);
    widgets::muted(
        ui,
        tr("用于其他支持 ACP 的 agent，或连接另一台电脑上 V8 提供的 ACP 代理服务；添加后可以修改。"),
    );
    ui.add_space(18.0);
    proxy_section(s, ui);
    if edit.is_some() {
        s.views.settings.agents.editing = edit;
    }
}

fn form(s: &mut Session, ui: &mut Ui) {
    let Some(edit) = s.views.settings.agents.editing.as_mut() else {
        return;
    };
    let d = &mut edit.draft;
    widgets::field(ui, tr("名称"), &mut d.name, "Claude Code");
    ui.add_space(6.0);
    widgets::field(
        ui,
        tr("可执行文件"),
        &mut d.executable,
        "/usr/local/bin/codex-acp",
    );
    if widgets::button(ui, tr("选择文件…")) {
        if let Some(path) = rfd::FileDialog::new().pick_file() {
            d.executable = path.to_string_lossy().into_owned();
        }
    }
    ui.add_space(6.0);
    widgets::field(
        ui,
        tr("解释器（可选）"),
        &mut d.interpreter,
        "/opt/homebrew/bin/node",
    );
    widgets::muted(ui, tr("可执行文件是脚本时填写。解释器会以它为参数运行。"));
    ui.add_space(10.0);

    ui.label(RichText::new(tr("参数")).font(theme::bold(13.5)));
    let mut remove = None;
    for (i, arg) in d.args.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(arg).desired_width(ui.available_width() - 70.0));
            if widgets::button(ui, tr("移除")) {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        d.args.remove(i);
    }
    if d.args.is_empty() {
        widgets::muted(ui, tr("没有参数"));
    }
    if widgets::button(ui, tr("＋ 添加参数")) {
        d.args.push(String::new());
    }
    ui.add_space(10.0);

    ui.label(RichText::new(tr("环境变量")).font(theme::bold(13.5)));
    let mut remove = None;
    for (i, (key, value)) in d.env.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(key)
                    .desired_width(140.0)
                    .hint_text("KEY"),
            );
            ui.add(
                egui::TextEdit::singleline(value)
                    .desired_width(ui.available_width() - 70.0)
                    .hint_text("VALUE"),
            );
            if widgets::button(ui, tr("移除")) {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        d.env.remove(i);
    }
    if d.env.is_empty() {
        widgets::muted(ui, tr("没有环境变量"));
    }
    if widgets::button(ui, tr("＋ 添加变量")) {
        d.env.push((String::new(), String::new()));
    }
    ui.add_space(6.0);
    widgets::muted(
        ui,
        tr("环境变量（例如 API 密钥）以明文保存在本机配置目录，仅当前用户可读。"),
    );
    ui.add_space(10.0);

    ui.label(RichText::new(tr("模型提供商")).font(theme::bold(13.5)));
    let mut custom = d.provider.is_some();
    if ui
        .checkbox(&mut custom, tr("使用自定义模型提供商"))
        .changed()
    {
        d.provider = custom.then(agents::ProviderConfig::default);
    }
    if let Some(p) = d.provider.as_mut() {
        widgets::field(ui, tr("接口地址"), &mut p.url, "https://api.host.com");
        ui.add_space(6.0);
        widgets::field(ui, tr("API 密钥（可选）"), &mut p.api_key, "");
        ui.add_space(6.0);
        widgets::field(ui, tr("密钥请求头"), &mut p.key_header, "Authorization");
        ui.add_space(6.0);
        widgets::muted(
            ui,
            tr("请求头为 Authorization 时会自动加上 Bearer 前缀。Codex 使用 OpenAI 兼容接口（地址通常以 /v1 结尾），Claude Code 使用 Anthropic 兼容接口（地址不要带 /v1）。密钥以明文保存在本机配置目录，仅当前用户可读。"),
        );
    } else {
        widgets::muted(ui, tr("不勾选时使用 agent 自带的登录与默认服务。"));
    }
    ui.add_space(12.0);

    let problem = d.problem();
    let existing = edit.index.is_some();
    let (mut save, mut cancel, mut delete) = (false, false, false);
    ui.horizontal(|ui| {
        save = widgets::primary(ui, tr("保存"), problem.is_none());
        cancel = widgets::button(ui, tr("取消"));
        if existing {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                delete = widgets::danger(ui, tr("删除 Agent"), true);
            });
        }
    });
    if let Some(p) = problem {
        widgets::muted(ui, p);
    }
    let Some(edit) = s.views.settings.agents.editing.take() else {
        return;
    };
    let mut list = s.assistant.agents.clone();
    if save {
        let mut draft = edit.draft;
        draft.name = draft.name.trim().to_string();
        draft.env.retain(|(k, _)| !k.trim().is_empty());
        match edit.index {
            Some(i) if i < list.len() => list[i] = draft,
            _ => list.push(draft),
        }
        s.save_agents(list);
    } else if delete {
        if let Some(i) = edit.index.filter(|i| *i < list.len()) {
            list.remove(i);
            s.save_agents(list);
        }
    } else if !cancel {
        s.views.settings.agents.editing = Some(edit);
    }
}

fn listen_label(listen: Listen) -> &'static str {
    match listen {
        Listen::Local => tr("仅本机"),
        Listen::Lan => tr("局域网"),
        Listen::All => tr("所有网络"),
        Listen::Custom => tr("指定 IP"),
    }
}

/// ACP 代理服务：让其他 ACP 客户端通过 WebSocket 使用本机已配置的 agent
fn proxy_section(s: &mut Session, ui: &mut Ui) {
    ui.label(RichText::new(tr("ACP 代理服务")).font(theme::bold(14.0)));
    widgets::muted(
        ui,
        tr("把这里注册的 agent 以 WebSocket 提供给其他 ACP 客户端使用。agent 在这台电脑上运行，服务器由对方客户端自己管理；V8 连接的服务器不会被它操作。这是客户端的全局设置，随 V8 启动，与是否连接服务器无关。"),
    );
    ui.add_space(6.0);
    let agents = s.assistant.agents.clone();
    let mut h = s.acp_proxy.lock().unwrap();
    let h = &mut *h;
    widgets::card(ui, |ui| {
        ui.checkbox(&mut h.draft.enabled, tr("启用 ACP 代理服务"));
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(tr("监听范围"));
            egui::ComboBox::from_id_salt("acp_proxy_listen")
                .selected_text(listen_label(h.draft.listen))
                .show_ui(ui, |ui| {
                    for l in [Listen::Local, Listen::Lan, Listen::All, Listen::Custom] {
                        ui.selectable_value(&mut h.draft.listen, l, listen_label(l));
                    }
                });
            ui.label(tr("端口"));
            ui.add(egui::DragValue::new(&mut h.draft.port).range(1..=65535));
        });
        if h.draft.listen == Listen::Custom {
            ui.add_space(4.0);
            widgets::field(ui, tr("监听 IP"), &mut h.draft.custom_ip, "192.168.1.8");
        }
        ui.add_space(4.0);
        match h.draft.listen {
            Listen::Local => {
                widgets::muted(ui, tr("只有这台电脑上的程序能连接。"));
            }
            Listen::Lan => {
                widgets::muted(ui, tr("只接受局域网与本机的连接，外网来源会被拒绝。"));
            }
            Listen::All => {
                widgets::status(
                    ui,
                    widgets::Tone::Warn,
                    tr("任何网络都能访问，持有令牌即可操作服务器；建议只在受信网络使用，并定期更换令牌。"),
                );
            }
            Listen::Custom => {
                widgets::muted(ui, tr("只监听这个本机 IP。"));
            }
        }
        ui.add_space(6.0);
        widgets::password(ui, tr("访问令牌"), &mut h.draft.token, h.reveal_token);
        ui.horizontal(|ui| {
            let label = if h.reveal_token {
                tr("隐藏")
            } else {
                tr("显示")
            };
            if widgets::button(ui, label) {
                h.reveal_token = !h.reveal_token;
            }
            if widgets::button(ui, tr("重新生成")) {
                h.draft.token = crate::mcp::token();
            }
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(tr("默认 agent"));
            let name = agents
                .iter()
                .find(|a| a.id == h.draft.agent)
                .or(agents.first())
                .map_or_else(String::new, |a| a.name.clone());
            egui::ComboBox::from_id_salt("acp_proxy_agent")
                .selected_text(name)
                .show_ui(ui, |ui| {
                    for a in &agents {
                        ui.selectable_value(&mut h.draft.agent, a.id.clone(), &a.name);
                    }
                });
        });
        ui.add_space(8.0);
        let problem = h.draft.problem();
        let changed = h.draft != h.settings;
        ui.horizontal(|ui| {
            if widgets::primary(ui, tr("应用"), changed && problem.is_none()) {
                if let Err(e) = h.apply(&agents) {
                    h.error = Some(format!("{e:#}"));
                }
            }
            if let Some(p) = &problem {
                widgets::muted(ui, p.as_str());
            }
        });
    });
    ui.add_space(6.0);
    if let Some(service) = &h.service {
        let clients = service.clients.load(std::sync::atomic::Ordering::Relaxed);
        widgets::status(
            ui,
            widgets::Tone::Ok,
            &tf!("正在监听 {}，已连接 {} 个客户端", service.addr, clients),
        );
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_secs(1));
        ui.add_space(4.0);
        widgets::muted(ui, tr("其他客户端的连接地址（令牌放在 token 参数里，也可用 Authorization: Bearer 请求头）："));
        for url in h.settings.urls() {
            let full = format!("{url}/?token={}", h.settings.token);
            ui.horizontal(|ui| {
                ui.monospace(format!("{url}/?token=…"));
                if widgets::button(ui, tr("复制")) {
                    ui.ctx().copy_text(full);
                }
            });
        }
        widgets::muted(
            ui,
            tr("多个 agent 时可加 &agent=名称 指定；不加则用默认 agent。"),
        );
    } else if let Some(e) = &h.error {
        widgets::status(ui, widgets::Tone::Bad, e);
    } else if h.settings.enabled {
        widgets::muted(ui, tr("正在启动…"));
    } else {
        widgets::muted(ui, tr("未启用"));
    }
}

/// 连接另一台电脑上 V8 提供的 ACP 代理服务
fn remote_form(s: &mut Session, ui: &mut Ui) {
    let Some(r) = s.views.settings.agents.remote.as_mut() else {
        return;
    };
    ui.label(RichText::new(tr("远程 ACP 代理")).font(theme::bold(14.0)));
    widgets::muted(
        ui,
        tr("填写对方 V8 设置页里显示的地址与令牌。agent 在对方电脑上运行，命令和文件操作仍由这里的 V8 在当前服务器上执行。"),
    );
    ui.add_space(8.0);
    widgets::field(ui, tr("名称"), &mut r.name, "Codex @ office");
    ui.add_space(6.0);
    widgets::field(ui, tr("代理地址"), &mut r.address, "192.168.1.8:8765");
    ui.add_space(6.0);
    widgets::password(ui, tr("访问令牌"), &mut r.token, r.reveal);
    if widgets::button(ui, if r.reveal { tr("隐藏") } else { tr("显示") }) {
        r.reveal = !r.reveal;
    }
    ui.add_space(6.0);
    widgets::field(ui, tr("agent 名称（可选）"), &mut r.agent, "Codex");
    widgets::muted(
        ui,
        tr("对方有多个 agent 时填写；留空使用对方的默认 agent。"),
    );
    ui.add_space(6.0);
    widgets::muted(
        ui,
        tr("令牌保存在本机配置目录，仅当前用户可读。连接不加密，跨网络请先建立 VPN 或 SSH 隧道。"),
    );
    ui.add_space(12.0);
    let problem = r.problem();
    let (mut save, mut cancel) = (false, false);
    ui.horizontal(|ui| {
        save = widgets::primary(ui, tr("添加"), problem.is_none());
        cancel = widgets::button(ui, tr("取消"));
    });
    if let Some(p) = problem {
        widgets::muted(ui, p);
    }
    if save {
        let Some(r) = s.views.settings.agents.remote.take() else {
            return;
        };
        match r.config() {
            Ok(config) => {
                let mut list = s.assistant.agents.clone();
                list.push(config);
                s.save_agents(list);
            }
            Err(e) => {
                s.views.settings.agents.remote = Some(r);
                s.toast(crate::app::ToastKind::Error, e);
            }
        }
    } else if cancel {
        s.views.settings.agents.remote = None;
    }
}
