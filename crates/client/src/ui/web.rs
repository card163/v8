use super::highlight::{self, Kind};
use super::theme::palette;
use super::widgets::{self, DialogResult, DialogSpec, Segment, Tone};
use super::{picker, Modal};
use crate::app::{Confirm, Intent, Session, Slot, Tag};
use eframe::egui::{
    self, text::LayoutJob, Align, CornerRadius, FontId, Frame, Layout, Margin, RichText, Stroke,
    TextFormat, Ui,
};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{ConfigFile, Request, Response, SiteKind, SiteSpec, WebServer};

#[derive(Default)]
pub struct State {
    pub filter: String,
    /// 查看全部配置文件而不是站点列表
    pub files_view: bool,
}

#[derive(Debug)]
pub struct NewSite {
    /// 打开表单时选择的服务器，之后切换页签不影响本表单
    server: WebServer,
    name: String,
    domains: String,
    proxy: bool,
    root: String,
    upstream: String,
    /// 自动填入的网站目录；用户改过后不再覆盖
    auto_root: String,
    /// 所选证书的 (名称, 证书路径, 私钥路径)
    cert: Option<(String, String, String)>,
}

impl NewSite {
    pub fn new(server: WebServer) -> Self {
        NewSite {
            server,
            name: String::new(),
            domains: String::new(),
            proxy: false,
            root: String::new(),
            upstream: String::new(),
            auto_root: String::new(),
            cert: None,
        }
    }

    pub fn title(&self) -> String {
        let server = match self.server {
            WebServer::Nginx => "Nginx",
            WebServer::Caddy => "Caddy",
        };
        match self.name.trim() {
            "" => tf!("新建 {} 站点", server),
            name => tf!("新建站点 {}", name),
        }
    }
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    let server = s.web_server;
    let service = server.service();
    let installed = s.service(service).is_none_or(|st| st.installed);
    widgets::side_panel(ui, "web_files", |ui| side(s, ui, installed));
    widgets::main_area(ui, |ui| {
        let title = match server {
            WebServer::Nginx => "Nginx",
            WebServer::Caddy => "Caddy",
        };
        widgets::header(ui, title, |ui| {
            if s.client.supports(ops_proto::FEATURE_SITES)
                && widgets::primary(ui, tr("返回站点列表"), true)
            {
                s.views.web.files_view = false;
                super::refresh(s);
            }
            if installed {
                if widgets::button(ui, tr("查看日志")) {
                    let request = Request::WebLogs { server, lines: 500 };
                    s.output(tr("最近日志"), request);
                }
                if widgets::button(ui, tr("测试配置")) {
                    s.output(tr("配置测试结果"), Request::WebTest { server });
                }
            }
            if widgets::button(ui, tr("刷新")) {
                super::refresh(s);
            }
        });
        if super::not_installed(s, ui, service) {
            return;
        }
        super::service_strip(s, ui, service);
        editor(s, ui);
    });
}

fn side(s: &mut Session, ui: &mut Ui, installed: bool) {
    let server = s.web_server;
    let mut chosen = None;
    Frame::new()
        .inner_margin(Margin {
            left: 16,
            right: 16,
            top: 12,
            bottom: 0,
        })
        .show(ui, |ui| {
            chosen = widgets::segments(
                ui,
                server,
                &[
                    Segment::new(WebServer::Nginx, "Nginx"),
                    Segment::new(WebServer::Caddy, "Caddy"),
                ],
            );
        });
    if let Some(selected) = chosen {
        choose_server(s, selected);
        return;
    }
    if installed {
        file_list(s, ui);
    }
}

/// 切换 Web 服务器；有未保存修改时先确认
pub fn choose_server(s: &mut Session, selected: WebServer) {
    if s.dirty() {
        s.confirm = Some(Confirm::new(
            tr("切换服务器？"),
            tr("当前文件有未保存的修改，切换后将丢失。"),
            tr("放弃修改并切换"),
            Intent::SwitchServer(selected),
        ));
    } else {
        s.switch_server(selected);
    }
}

/// 在编辑器中打开文件；有未保存修改时先确认
pub fn open_checked(s: &mut Session, path: String) {
    if s.editor.as_ref().is_some_and(|e| e.path == path) {
        return;
    }
    if s.dirty() {
        s.confirm = Some(Confirm::new(
            tr("打开另一个文件？"),
            tr("当前文件有未保存的修改，打开后将丢失。"),
            tr("放弃修改并打开"),
            Intent::Discard(Some(path)),
        ));
    } else {
        s.open_file(path);
    }
}

/// 去掉 `/etc/<软件名>/` 前缀后分为目录与文件名
fn split_path(path: &str) -> (&str, &str) {
    let relative = path
        .strip_prefix("/etc/")
        .and_then(|p| p.split_once('/'))
        .map_or(path, |(_, rest)| rest);
    relative.rsplit_once('/').unwrap_or(("", relative))
}

/// 主配置与站点目录排在前面
fn group_rank(dir: &str) -> u8 {
    match dir {
        "" => 0,
        "sites-available" => 1,
        "conf.d" | "sites" => 2,
        "sites-enabled" => 3,
        _ => 4,
    }
}

fn file_list(s: &mut Session, ui: &mut Ui) {
    if widgets::pending(s, ui, Slot::WebFiles) {
        return;
    }
    let Some(Response::Files(mut files)) = s.data.get(&Slot::WebFiles).cloned() else {
        return;
    };
    let total = files.len();
    if widgets::side_head(
        ui,
        tr("配置文件"),
        total,
        tr("新建站点"),
        &mut s.views.web.filter,
        tr("按路径搜索"),
    ) {
        s.load(Slot::Certs);
        s.open_modal(Modal::NewSite(NewSite::new(s.web_server)));
    }
    let filter = s.views.web.filter.clone();
    files.retain(|f| widgets::matches(&filter, &[&f.path]));
    files.sort_by_cached_key(|f| {
        let (dir, name) = split_path(&f.path);
        let main = name == "nginx.conf" || name == "Caddyfile";
        (group_rank(dir), dir.to_string(), !main, name.to_string())
    });
    let current = s
        .editor
        .as_ref()
        .map(|e| e.path.clone())
        .unwrap_or_default();
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            if files.is_empty() {
                ui.add_space(12.0);
                ui.vertical_centered(|ui| widgets::muted(ui, tr("没有匹配的文件")));
            }
            for f in &files {
                file_row(s, ui, f, current == f.path);
            }
        });
}

fn file_row(s: &mut Session, ui: &mut Ui, f: &ConfigFile, selected: bool) {
    let (dir, name) = split_path(&f.path);
    let place = if dir.is_empty() { tr("主目录") } else { dir };
    let meta = match f.enabled {
        Some(true) => tf!("{}，已启用", place),
        Some(false) => tf!("{}，已停用", place),
        None => place.to_string(),
    };
    let trailing = if f.enabled.is_some() { 60.0 } else { 0.0 };
    let (response, rect) = widgets::list_item(ui, name, &meta, selected, None, trailing);
    if response.on_hover_text(&f.path).clicked() && !selected {
        open_checked(s, f.path.clone());
    }
    let Some(enabled) = f.enabled else {
        return;
    };
    let slot = egui::Rect::from_center_size(
        egui::pos2(rect.right() - 32.0, rect.center().y),
        egui::vec2(34.0, 20.0),
    );
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(slot).id_salt(&f.path));
    let label = if enabled {
        tr("已启用，点击停用")
    } else {
        tr("已停用，点击启用")
    };
    let target = format!("site:{}", f.path);
    let free = !s.busy(&target);
    if widgets::toggle(&mut child, enabled, label, free) {
        let request = Request::WebSetEnabled {
            path: f.path.clone(),
            enabled: !enabled,
        };
        s.act(request, target, vec![Slot::WebFiles]);
    }
}

/// 带语法着色、不自动换行的排版
fn layout(ui: &Ui, text: &str) -> std::sync::Arc<egui::Galley> {
    let p = palette(ui);
    let mut job = LayoutJob::default();
    for line in text.split_inclusive('\n') {
        for (part, kind) in highlight::spans(line) {
            let color = match kind {
                Kind::Plain => p.text,
                Kind::Directive => p.accent,
                Kind::Comment => p.muted,
                Kind::Text => p.string,
            };
            job.append(
                part,
                0.0,
                TextFormat::simple(FontId::monospace(13.0), color),
            );
        }
    }
    job.wrap.max_width = f32::INFINITY;
    ui.fonts_mut(|f| f.layout_job(job))
}

/// 带行号和语法着色的配置编辑框
pub fn code_editor(ui: &mut Ui, id: impl std::hash::Hash + std::fmt::Debug, content: &mut String) {
    let p = palette(ui);
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            egui::ScrollArea::both()
                .id_salt(id)
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.horizontal_top(|ui| {
                        let lines = content.split('\n').count();
                        let width = lines.to_string().len();
                        let numbers = (1..=lines)
                            .map(|n| format!("{n:>width$}"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        ui.vertical(|ui| {
                            ui.add(
                                egui::Label::new(RichText::new(numbers).monospace().color(p.muted))
                                    .selectable(false)
                                    .extend(),
                            );
                        });
                        let mut layouter = |ui: &Ui, text: &dyn egui::TextBuffer, _: f32| {
                            layout(ui, text.as_str())
                        };
                        ui.add(
                            egui::TextEdit::multiline(content)
                                .code_editor()
                                .frame(Frame::NONE)
                                .margin(Margin::symmetric(6, 2))
                                .layouter(&mut layouter)
                                .desired_rows(20)
                                .desired_width(f32::INFINITY),
                        );
                    });
                });
        });
}

fn editor(s: &mut Session, ui: &mut Ui) {
    let server = s.web_server;
    let opening = s.pending.values().any(|t| matches!(t, Tag::Editor(..)));
    let saving = s.pending.values().any(|t| matches!(t, Tag::Saved { .. }));
    let Some(ed) = s.editor.as_mut() else {
        if opening {
            ui.vertical_centered(|ui| {
                ui.add_space(56.0);
                ui.spinner();
            });
        } else {
            widgets::empty(
                ui,
                tr("选择一个配置文件"),
                tr("保存时会自动校验配置，出错则恢复原内容。"),
                None,
            );
        }
        return;
    };
    let dirty = ed.dirty();
    let path = ed.path.clone();
    let (mut save, mut delete, mut revert) = (None, false, false);
    ui.horizontal(|ui| {
        ui.set_min_height(30.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::primary(ui, tr("保存并重载"), !saving) {
                save = Some(true);
            }
            if ui
                .add_enabled(dirty && !saving, egui::Button::new(tr("保存")))
                .clicked()
            {
                save = Some(false);
            }
            if dirty && widgets::button(ui, tr("撤销修改")) {
                revert = true;
            }
            ui.menu_button(tr("更多"), |ui| {
                if widgets::button(ui, tr("复制文件路径")) {
                    ui.ctx().copy_text(path.clone());
                    ui.close();
                }
                if widgets::menu_danger(ui, tr("删除文件…")) {
                    delete = true;
                    ui.close();
                }
            });
            if saving {
                ui.spinner();
            } else if dirty {
                widgets::chip(ui, Tone::Warn, tr("未保存"));
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(&path).monospace()).truncate());
            });
        });
    });
    if revert {
        ed.content = ed.original.clone();
    }
    ui.add_enabled_ui(!saving, |ui| {
        code_editor(ui, ("editor", &path), &mut ed.content);
    });
    if let Some(reload) = save {
        s.save_file(reload);
    }
    if delete {
        let intent = Intent::Send {
            request: Request::WebDelete {
                server,
                path: path.clone(),
            },
            target: format!("file:{path}"),
            refresh: vec![Slot::WebFiles],
        };
        s.confirm = Some(Confirm::new(
            tr("删除配置文件？"),
            tf!("{} 将被永久删除，指向它的启用链接也会一并移除。", path),
            tr("删除文件"),
            intent,
        ));
    }
    // 文件已从列表中消失时关闭编辑器
    if let (Some(Response::Files(files)), Some(ed)) = (s.data.get(&Slot::WebFiles), &s.editor) {
        if !s.loading(Slot::WebFiles) && !files.iter().any(|f| f.path == ed.path) && !ed.dirty() {
            s.editor = None;
        }
    }
}

/// 以第一个域名作为目录名；`*.` 等不能出现在路径中的部分去掉
fn default_root(base: &str, domains: &str) -> Option<String> {
    let first = domains.split_whitespace().next()?;
    let name: String = first
        .split(':')
        .next()?
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
        .collect();
    let name = name.trim_matches(['.', '-']);
    (!name.is_empty()).then(|| format!("{}/{name}", base.trim_end_matches('/')))
}

pub fn new_site(s: &mut Session, ui: &mut Ui, form: &mut NewSite) -> bool {
    if s.client.supports(ops_proto::FEATURE_SETTINGS) && s.site_dir().is_none() {
        if !s.errors.contains_key(&Slot::Settings) {
            s.load(Slot::Settings);
        }
    } else if let Some(base) = s.site_dir() {
        if form.root.is_empty() || form.root == form.auto_root {
            form.auto_root = default_root(base, &form.domains).unwrap_or_default();
            form.root.clone_from(&form.auto_root);
        }
    }
    let server = form.server;
    let nginx = server == WebServer::Nginx;
    let target = if form.proxy {
        &form.upstream
    } else {
        &form.root
    };
    let blocked = if form.domains.trim().is_empty() {
        Some(tr("请填写至少一个域名"))
    } else if form.name.trim().is_empty() {
        Some(tr("请填写配置名称"))
    } else if target.trim().is_empty() {
        Some(if form.proxy {
            tr("请填写上游地址")
        } else {
            tr("请填写网站目录")
        })
    } else {
        None
    };
    let certs = s.certs().to_vec();
    let target = picker::Target::NewSite(s.pane_id);
    if let Some(path) = s.take_picked(&target) {
        form.root = path;
    }
    let mut browse = false;
    let browsable = s.client.supports(ops_proto::FEATURE_FILES);
    let spec = DialogSpec {
        title: if nginx {
            tr("新建 Nginx 站点")
        } else {
            tr("新建 Caddy 站点")
        },
        verb: tr("创建站点"),
        busy: s.submitting(),
        blocked,
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        widgets::field(
            ui,
            tr("域名（多个用空格分隔）"),
            &mut form.domains,
            "example.com www.example.com",
        );
        widgets::field(ui, tr("配置名称"), &mut form.name, "my-site");
        ui.label(tr("站点类型"));
        ui.horizontal(|ui| {
            ui.radio_value(&mut form.proxy, false, tr("静态网站"));
            ui.radio_value(&mut form.proxy, true, tr("反向代理"));
        });
        if form.proxy {
            widgets::field(
                ui,
                tr("转发到"),
                &mut form.upstream,
                "http://127.0.0.1:3000",
            );
        } else {
            browse = picker::path_row(
                ui,
                tr("网站目录"),
                &mut form.root,
                "/var/www/my-site",
                browsable,
            );
        }
        if nginx {
            ui.label(tr("HTTPS 证书"));
            let selected = form
                .cert
                .as_ref()
                .map_or(tr("不启用 HTTPS"), |(name, ..)| name.as_str())
                .to_string();
            egui::ComboBox::from_id_salt("site_cert")
                .selected_text(selected)
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut form.cert, None, tr("不启用 HTTPS"));
                    for c in &certs {
                        let value = (c.name.clone(), c.cert_path.clone(), c.key_path.clone());
                        let text = tf!("{}（{}）", c.name, c.domains.join(", "));
                        ui.selectable_value(&mut form.cert, Some(value), text);
                    }
                });
            if certs.is_empty() {
                widgets::muted(ui, tr("还没有证书，可先在“SSL 证书”页面申请或生成。"));
            }
        } else {
            widgets::muted(ui, tr("Caddy 会为公网域名自动申请并续期证书。"));
        }
        widgets::muted(ui, tr("创建后需重载服务才会生效。"));
    });
    if browse {
        s.browse(target, &form.root);
    }
    if result == DialogResult::Submit {
        let target = if form.proxy {
            form.upstream.trim()
        } else {
            form.root.trim()
        }
        .to_string();
        let cert = form.cert.clone().filter(|_| nginx);
        let site = SiteSpec {
            name: form.name.trim().to_string(),
            domains: form.domains.trim().to_string(),
            kind: if form.proxy {
                SiteKind::Proxy { upstream: target }
            } else {
                SiteKind::Static { root: target }
            },
            tls_cert: cert.as_ref().map(|c| c.1.clone()),
            tls_key: cert.map(|c| c.2),
        };
        let mut refresh = vec![Slot::WebFiles];
        if s.client.supports(ops_proto::FEATURE_SITES) {
            refresh.push(Slot::Sites);
        }
        s.submit(Request::WebCreateSite { server, site }, refresh);
    }
    result != DialogResult::Close
}

#[cfg(test)]
mod root_tests {
    use super::*;

    #[test]
    fn default_site_root() {
        assert_eq!(
            default_root("/www/wwwroot/", "*.a.test b.test").unwrap(),
            "/www/wwwroot/a.test"
        );
        assert_eq!(default_root("/w", "a.test:8080").unwrap(), "/w/a.test");
        assert!(default_root("/w", "  ").is_none());
        assert!(default_root("/w", "..").is_none());
    }
}
