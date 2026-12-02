//! 设置 → AI 助手：注册支持 ACP（Agent Client Protocol）的 agent。

use super::heading;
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

#[derive(Default)]
pub struct Form {
    editing: Option<Edit>,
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
    if s.views.settings.agents.editing.is_some() {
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
    widgets::muted(ui, tr("用于其他支持 ACP 的 agent；添加后可以修改。"));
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
