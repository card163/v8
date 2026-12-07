//! 站点列表与单个站点的分项设置面板。

use super::widgets::{self, Segment, Tone};
use super::{dock, picker, web, Modal};
use crate::app::{Confirm, Intent, Page, Session, Slot, Tag};
use eframe::egui::{self, Align, Layout, Ui};
use egui_extras::Column;
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{
    AccessMode, AccessRule, Hotlink, RateLimit, Redirect, Request, SiteChange, SiteDetail,
    SiteSummary, SslSetting, WebServer, FEATURE_FILES,
};

const LOG_LINES: u32 = 300;
const MENU_WIDTH: f32 = 84.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    #[default]
    Domains,
    Directory,
    Ssl,
    Php,
    Proxy,
    Rewrite,
    Redirects,
    Access,
    Limit,
    Hotlink,
    Logs,
    Config,
}

const TABS: [(Tab, &str); 12] = [
    (Tab::Domains, "域名管理"),
    (Tab::Directory, "网站目录"),
    (Tab::Ssl, "SSL"),
    (Tab::Php, "PHP"),
    (Tab::Proxy, "反向代理"),
    (Tab::Rewrite, "伪静态"),
    (Tab::Redirects, "重定向"),
    (Tab::Access, "访问限制"),
    (Tab::Limit, "流量限制"),
    (Tab::Hotlink, "防盗链"),
    (Tab::Logs, "网站日志"),
    (Tab::Config, "配置文件"),
];

const REWRITES: [(&str, &str); 4] = [
    ("静态网站", "$uri $uri/ =404"),
    ("单页应用", "$uri $uri/ /index.html"),
    ("PHP 框架", "$uri $uri/ /index.php?$query_string"),
    ("ThinkPHP", "$uri $uri/ /index.php?s=$uri&$args"),
];

/// 各分项表单的当前取值
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Draft {
    domains: String,
    root: String,
    index: String,
    /// (证书路径, 私钥路径)
    cert: Option<(String, String)>,
    force_https: bool,
    /// 粘贴自备证书（不使用上面选择的证书）
    custom: bool,
    custom_key: String,
    custom_cert: String,
    /// 空字符串表示不启用
    php: String,
    proxy: String,
    rewrite: String,
    redirects: Vec<Redirect>,
    access_mode: AccessMode,
    addresses: String,
    limited: bool,
    rate_kb: u32,
    after_kb: u32,
    hotlink: bool,
    extensions: String,
    allowed: String,
    allow_empty: bool,
    content: String,
}

fn words(text: &str) -> Vec<String> {
    text.split([' ', ',', '，', '\n', '\r', '\t'])
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

impl Draft {
    fn from(d: &SiteDetail) -> Draft {
        let s = &d.summary;
        let hot = d.hotlink.as_ref();
        Draft {
            domains: s.domains.join("\n"),
            root: s.root.clone().unwrap_or_default(),
            index: d.index.clone(),
            cert: s
                .ssl
                .as_ref()
                .map(|c| (c.cert_path.clone(), c.key_path.clone())),
            // 新开启 HTTPS 时默认强制跳转
            force_https: d.force_https || s.ssl.is_none(),
            custom: false,
            custom_key: String::new(),
            custom_cert: String::new(),
            php: s.php.clone().unwrap_or_default(),
            proxy: s.proxy.clone().unwrap_or_default(),
            rewrite: d.try_files.clone().unwrap_or_default(),
            redirects: d.redirects.clone(),
            access_mode: d.access.mode,
            addresses: d.access.addresses.join("\n"),
            limited: d.rate_limit.is_some(),
            rate_kb: d.rate_limit.as_ref().map_or(512, |l| l.rate_kb),
            after_kb: d.rate_limit.as_ref().map_or(1024, |l| l.after_kb),
            hotlink: hot.is_some(),
            extensions: hot.map_or_else(
                || "jpg jpeg png gif webp mp4".into(),
                |h| h.extensions.join(" "),
            ),
            allowed: hot.map_or_else(String::new, |h| h.allowed.join("\n")),
            allow_empty: hot.is_none_or(|h| h.allow_empty),
            content: d.content.clone(),
        }
    }

    /// 只复制某个分项的字段
    fn take(&mut self, tab: Tab, from: &Draft) {
        let f = from.clone();
        match tab {
            Tab::Domains => self.domains = f.domains,
            Tab::Directory => (self.root, self.index) = (f.root, f.index),
            Tab::Ssl => {
                (self.cert, self.force_https) = (f.cert, f.force_https);
                (self.custom, self.custom_key, self.custom_cert) =
                    (f.custom, f.custom_key, f.custom_cert);
            }
            Tab::Php => self.php = f.php,
            Tab::Proxy => self.proxy = f.proxy,
            Tab::Rewrite => self.rewrite = f.rewrite,
            Tab::Redirects => self.redirects = f.redirects,
            Tab::Access => (self.access_mode, self.addresses) = (f.access_mode, f.addresses),
            Tab::Limit => {
                (self.limited, self.rate_kb, self.after_kb) = (f.limited, f.rate_kb, f.after_kb)
            }
            Tab::Hotlink => {
                self.hotlink = f.hotlink;
                self.extensions = f.extensions;
                self.allowed = f.allowed;
                self.allow_empty = f.allow_empty;
            }
            Tab::Config => self.content = f.content,
            Tab::Logs => {}
        }
    }

    fn changed(&self, tab: Tab, base: &Draft) -> bool {
        let mut other = self.clone();
        other.take(tab, base);
        other != *self
    }

    /// 当前分项要提交的修改；返回错误表示还不能保存
    fn change(&self, tab: Tab) -> Result<SiteChange, &'static str> {
        let optional = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
        Ok(match tab {
            Tab::Domains => {
                let list = words(&self.domains);
                if list.is_empty() {
                    return Err(tr("至少需要一个域名"));
                }
                SiteChange::Domains(list)
            }
            Tab::Directory => {
                if self.root.trim().is_empty() {
                    return Err(tr("请填写网站目录"));
                }
                SiteChange::Directory {
                    root: self.root.trim().to_string(),
                    index: self.index.trim().to_string(),
                }
            }
            Tab::Ssl if self.custom => {
                if self.custom_key.trim().is_empty() || self.custom_cert.trim().is_empty() {
                    return Err(tr("请粘贴密钥和证书内容"));
                }
                SiteChange::SslCustom {
                    cert_pem: self.custom_cert.trim().to_string() + "\n",
                    key_pem: self.custom_key.trim().to_string() + "\n",
                    force_https: self.force_https,
                }
            }
            Tab::Ssl => {
                SiteChange::Ssl(self.cert.clone().map(|(cert_path, key_path)| SslSetting {
                    cert_path,
                    key_path,
                    force_https: self.force_https,
                }))
            }
            Tab::Php => SiteChange::Php(optional(&self.php)),
            Tab::Proxy => SiteChange::Proxy(optional(&self.proxy)),
            Tab::Rewrite => {
                if self.rewrite.trim().is_empty() {
                    return Err(tr("请填写规则"));
                }
                SiteChange::Rewrite(self.rewrite.trim().to_string())
            }
            Tab::Redirects => {
                if self
                    .redirects
                    .iter()
                    .any(|r| r.path.trim().is_empty() || r.target.trim().is_empty())
                {
                    return Err(tr("请填写每条规则的路径和目标"));
                }
                SiteChange::Redirects(self.redirects.clone())
            }
            Tab::Access => {
                let addresses = words(&self.addresses);
                if self.access_mode != AccessMode::Off && addresses.is_empty() {
                    return Err(tr("请填写 IP 或网段"));
                }
                SiteChange::Access(AccessRule {
                    mode: self.access_mode,
                    addresses,
                })
            }
            Tab::Limit => SiteChange::RateLimit(self.limited.then_some(RateLimit {
                rate_kb: self.rate_kb,
                after_kb: self.after_kb,
            })),
            Tab::Hotlink => SiteChange::Hotlink(self.hotlink.then(|| Hotlink {
                extensions: words(&self.extensions),
                allowed: words(&self.allowed),
                allow_empty: self.allow_empty,
            })),
            Tab::Config => SiteChange::Raw(self.content.clone()),
            Tab::Logs => return Err(""),
        })
    }
}

/// 一个站点的设置面板
#[derive(Default)]
pub struct SiteEditor {
    pub path: String,
    pub tab: Tab,
    detail: Option<Box<SiteDetail>>,
    base: Draft,
    draft: Draft,
    /// 正在保存的分项
    saving: Option<Tab>,
    /// 保存成功、等待重新读取的分项
    saved: Option<Tab>,
    pub error: Option<String>,
    log_error: bool,
    log: Option<String>,
}

impl SiteEditor {
    pub fn new(path: String) -> Self {
        SiteEditor {
            path,
            ..SiteEditor::default()
        }
    }

    pub fn title(&self) -> String {
        let domain = self
            .detail
            .as_ref()
            .and_then(|d| d.summary.domains.first().cloned());
        let file = self.path.rsplit('/').next().unwrap_or(&self.path);
        tf!("设置 {}", domain.unwrap_or_else(|| file.to_string()))
    }

    pub fn dirty(&self) -> bool {
        self.detail.is_some() && self.draft != self.base
    }

    fn readonly(&self) -> Option<&str> {
        self.detail.as_ref()?.summary.readonly.as_deref()
    }

    /// 读到最新内容：刚保存的分项和未改动的分项更新，其他正在填写的保留
    pub fn loaded(&mut self, detail: Box<SiteDetail>) {
        let fresh = Draft::from(&detail);
        if self.detail.is_none() {
            self.draft = fresh.clone();
            if detail.summary.readonly.is_some() {
                self.tab = Tab::Config;
            }
        } else {
            for (tab, _) in TABS {
                if self.saved == Some(tab) || !self.draft.changed(tab, &self.base) {
                    self.draft.take(tab, &fresh);
                }
            }
        }
        self.saved = None;
        self.base = fresh;
        self.detail = Some(detail);
    }

    pub fn save_finished(&mut self, result: Result<(), String>) {
        let tab = self.saving.take();
        match result {
            Ok(()) => {
                self.saved = tab;
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    pub fn set_log(&mut self, error_log: bool, text: String) {
        if self.log_error == error_log {
            self.log = Some(text);
        }
    }
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    let server = s.web_server;
    let service = server.service();
    let installed = s.service(service).is_none_or(|st| st.installed);
    let mut chosen = None;
    widgets::header(ui, tr("网站"), |ui| {
        if installed && widgets::primary(ui, tr("添加站点"), true) {
            s.load(Slot::Certs);
            s.open_modal(Modal::NewSite(web::NewSite::new(server)));
        }
        if installed {
            if widgets::button(ui, tr("配置文件")) {
                s.views.web.files_view = true;
            }
            if widgets::button(ui, tr("测试配置")) {
                s.output(tr("配置测试结果"), Request::WebTest { server });
            }
        }
        if widgets::button(ui, tr("刷新")) {
            super::refresh(s);
        }
    });
    ui.horizontal(|ui| {
        chosen = widgets::segments(
            ui,
            server,
            &[
                Segment::new(WebServer::Nginx, "Nginx"),
                Segment::new(WebServer::Caddy, "Caddy"),
            ],
        );
        widgets::search(ui, &mut s.views.web.filter, tr("按域名或目录搜索"));
    });
    ui.add_space(6.0);
    if let Some(selected) = chosen {
        web::choose_server(s, selected);
        return;
    }
    if super::not_installed(s, ui, service) {
        return;
    }
    super::service_strip(s, ui, service);
    list(s, ui);
}

#[derive(Clone, Copy)]
enum Field {
    Name,
    State,
    Target,
    Php,
    Ssl,
    Actions,
}

fn list(s: &mut Session, ui: &mut Ui) {
    if widgets::pending(s, ui, Slot::Sites) {
        return;
    }
    let filter = s.views.web.filter.clone();
    let all = s.sites();
    let sites: Vec<SiteSummary> = all
        .iter()
        .filter(|v| {
            let mut cells = vec![v.path.clone(), v.domains.join(" ")];
            cells.extend(v.root.clone());
            cells.extend(v.proxy.clone());
            widgets::matches(&filter, &cells)
        })
        .cloned()
        .collect();
    if sites.is_empty() {
        if all.is_empty() {
            widgets::empty(
                ui,
                tr("还没有站点"),
                tr("点击右上角“添加站点”创建第一个。"),
                None,
            );
        } else {
            widgets::empty(ui, tr("没有匹配的站点"), tr("换一个关键词试试。"), None);
        }
        return;
    }
    let wide = widgets::wide(ui, 720.0);
    let mut columns = vec![
        (
            Field::Name,
            tr("网站名"),
            if wide {
                Column::initial(200.0).clip(true)
            } else {
                Column::remainder().at_least(120.0).clip(true)
            },
        ),
        (Field::State, tr("状态"), widgets::exact(48.0)),
    ];
    if wide {
        columns.push((
            Field::Target,
            tr("根目录 / 代理目标"),
            Column::remainder().at_least(160.0).clip(true),
        ));
        columns.push((Field::Php, tr("类型"), widgets::exact(64.0)));
    }
    columns.push((Field::Ssl, tr("SSL 证书"), widgets::exact(84.0)));
    columns.push((Field::Actions, tr("操作"), widgets::exact(124.0)));
    let headers: Vec<(&str, Column)> = columns.iter().map(|(_, t, c)| (*t, *c)).collect();
    widgets::table(ui, "sites", &headers, sites.len(), |ui, i, col| {
        let site = &sites[i];
        match columns[col].0 {
            Field::Name => name_cell(s, ui, site),
            Field::State => state_cell(s, ui, site),
            Field::Target => match (&site.proxy, &site.root) {
                (None, Some(root)) if s.client.supports(FEATURE_FILES) => {
                    let link = ui.add(egui::Link::new(root));
                    if link
                        .on_hover_text(tf!("在文件管理中打开 {}", root))
                        .clicked()
                    {
                        open_in_files(s, root);
                    }
                }
                (proxy, root) => widgets::cell(
                    ui,
                    proxy.as_ref().or(root.as_ref()).map_or("—", String::as_str),
                ),
            },
            Field::Php => {
                let kind = if site.php.is_some() {
                    "PHP"
                } else if site.proxy.is_some() {
                    tr("代理")
                } else if site.root.is_some() {
                    tr("静态")
                } else {
                    "—"
                };
                let label = ui.label(kind);
                if let Some(php) = &site.php {
                    label.on_hover_text(php);
                }
            }
            Field::Ssl => ssl_cell(ui, site),
            Field::Actions => actions(s, ui, site),
        }
    });
}

/// 在文件管理中打开目录
fn open_in_files(s: &mut Session, path: &str) {
    s.page = Page::Files;
    super::files::go(s, path.to_string());
}

fn display_name(site: &SiteSummary) -> String {
    let named = site.domains.iter().find(|d| *d != "_");
    let file = site.path.rsplit('/').next().unwrap_or(&site.path);
    match named {
        Some(d) if site.domains.len() > 1 => tf!("{} 等 {} 个", d, site.domains.len()),
        Some(d) => d.clone(),
        None => file.to_string(),
    }
}

fn open(s: &mut Session, site: &SiteSummary) {
    if s.web_server == WebServer::Nginx {
        s.open_site(site.path.clone());
    } else {
        // Caddy 站点直接编辑配置文件
        s.views.web.files_view = true;
        web::open_checked(s, site.path.clone());
    }
}

fn name_cell(s: &mut Session, ui: &mut Ui, site: &SiteSummary) {
    let hover = tf!(
        "{}\n端口 {}\n{}",
        site.domains.join(" "),
        site.ports.join(", "),
        site.path
    );
    let link = ui.add(egui::Link::new(display_name(site)));
    if link.on_hover_text(hover).clicked() {
        open(s, site);
    }
}

fn state_cell(s: &mut Session, ui: &mut Ui, site: &SiteSummary) {
    let Some(enabled) = site.enabled else {
        widgets::muted(ui, "—").on_hover_text(tr("该文件始终生效，不支持单独停用"));
        return;
    };
    let label = if enabled {
        tr("运行中，点击停用")
    } else {
        tr("已停用，点击启用")
    };
    let target = format!("site:{}", site.path);
    let free = !s.busy(&target);
    if widgets::toggle(ui, enabled, label, free) {
        let request = Request::SiteSetEnabled {
            path: site.path.clone(),
            enabled: !enabled,
        };
        let refresh = vec![Slot::Sites, Slot::WebFiles];
        if enabled {
            let intent = Intent::Send {
                request,
                target,
                refresh,
            };
            s.confirm = Some(Confirm::new(
                tr("停用站点？"),
                tf!("停用后 {} 将无法访问。", display_name(site)),
                tr("停用站点"),
                intent,
            ));
        } else {
            s.act(request, target, refresh);
        }
    }
}

fn ssl_cell(ui: &mut Ui, site: &SiteSummary) {
    let Some(cert) = &site.ssl else {
        widgets::muted(ui, tr("未启用"));
        return;
    };
    let (tone, text) = match cert.days_left {
        Some(d) if d < 0 => (Tone::Bad, tr("已过期").to_string()),
        Some(d) if d < 7 => (Tone::Bad, tf!("剩 {} 天", d)),
        Some(d) if d < 30 => (Tone::Warn, tf!("剩 {} 天", d)),
        Some(d) => (Tone::Ok, tf!("剩 {} 天", d)),
        None => (Tone::Idle, tr("已启用").to_string()),
    };
    widgets::chip(ui, tone, text).on_hover_text(&cert.cert_path);
}

fn actions(s: &mut Session, ui: &mut Ui, site: &SiteSummary) {
    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        if !widgets::row_hot(ui) {
            return;
        }
        if widgets::button(ui, tr("设置")) {
            open(s, site);
        }
        if widgets::button(ui, tr("删除")) {
            let intent = Intent::Send {
                request: Request::WebDelete {
                    server: s.web_server,
                    path: site.path.clone(),
                },
                target: format!("site:{}", site.path),
                refresh: vec![Slot::Sites, Slot::WebFiles],
            };
            s.confirm = Some(
                Confirm::new(
                    tr("删除站点？"),
                    tf!(
                        "将永久删除配置文件 {}，网站目录中的文件保留。重载服务后生效。",
                        site.path
                    ),
                    tr("删除站点"),
                    intent,
                )
                .require(display_name(site)),
            );
        }
    });
}

/// 右侧面板内容
pub fn settings(s: &mut Session, ui: &mut Ui, editor: &mut SiteEditor) {
    dock::pane_title(ui, &editor.title());
    if editor.detail.is_none() {
        if let Some(error) = &editor.error {
            let color = super::theme::palette(ui).bad;
            ui.colored_label(color, error);
            if widgets::button(ui, tr("重试")) {
                editor.error = None;
                s.fetch_site(editor.path.clone());
            }
        } else {
            ui.spinner();
        }
        return;
    }
    let readonly = editor.readonly().map(str::to_string);
    ui.add_space(4.0);
    // 分项名称较长的语言放宽菜单，尽量不换行
    let menu = MENU_WIDTH * (widgets::width_scale() * 2.0 - 1.0);
    ui.horizontal_top(|ui| {
        ui.vertical(|ui| {
            ui.set_width(menu);
            for (tab, label) in TABS {
                if readonly.is_some() && !matches!(tab, Tab::Logs | Tab::Config) {
                    continue;
                }
                let mark = editor.draft.changed(tab, &editor.base);
                let label = tr(label);
                let text = if mark {
                    format!("{label} •")
                } else {
                    label.to_string()
                };
                if ui
                    .add_sized(
                        [menu, 28.0],
                        egui::Button::selectable(editor.tab == tab, text),
                    )
                    .clicked()
                {
                    editor.tab = tab;
                }
            }
        });
        ui.separator();
        ui.vertical(|ui| {
            egui::ScrollArea::vertical()
                .id_salt(("site_tab", editor.tab as u8))
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.set_max_width(ui.available_width() - 12.0);
                    if let Some(reason) = &readonly {
                        widgets::muted(ui, tf!("{}，只能直接编辑配置文件。", reason));
                    }
                    if editor.tab == Tab::Logs {
                        logs(s, ui, editor);
                    } else {
                        form(s, ui, editor);
                    }
                });
        });
    });
}

fn save_bar(s: &mut Session, ui: &mut Ui, editor: &mut SiteEditor) {
    let tab = editor.tab;
    let changed = editor.draft.changed(tab, &editor.base);
    let change = editor.draft.change(tab);
    // 直接编辑配置与分项设置同时进行会互相覆盖
    let conflict = tab != Tab::Config && editor.draft.changed(Tab::Config, &editor.base);
    let blocked = if conflict {
        Some(tr("“配置文件”页有未保存的修改，请先保存或撤销"))
    } else {
        change.as_ref().err().copied()
    };
    ui.add_space(8.0);
    ui.horizontal_wrapped(|ui| {
        let ready = changed && blocked.is_none() && editor.saving.is_none();
        let clicked = widgets::primary(ui, tr("保存"), ready);
        if changed && widgets::button(ui, tr("撤销修改")) {
            let base = editor.base.clone();
            editor.draft.take(tab, &base);
        }
        if widgets::button(ui, tr("重新读取")) {
            editor.error = None;
            s.fetch_site(editor.path.clone());
        }
        if editor.saving.is_some() {
            ui.spinner();
        }
        if let (true, Ok(change), Some(detail)) = (clicked, change, &editor.detail) {
            editor.saving = Some(tab);
            editor.error = None;
            let request = Request::SiteUpdate {
                path: editor.path.clone(),
                revision: detail.revision.clone(),
                change,
            };
            let tag = Tag::SiteSave(editor.path.clone());
            s.send(request, tag);
        }
    });
    if let Some(reason) = blocked.filter(|r| changed && !r.is_empty()) {
        widgets::muted(ui, reason);
    }
    if let Some(error) = &editor.error {
        let color = super::theme::palette(ui).bad;
        ui.colored_label(color, error);
    }
    widgets::muted(ui, tr("保存时校验配置，出错自动恢复；通过后重载 Nginx。"));
}

fn multiline(ui: &mut Ui, value: &mut String, hint: &str, rows: usize) {
    ui.add(
        egui::TextEdit::multiline(value)
            .hint_text(hint.to_string())
            .desired_rows(rows)
            .desired_width(f32::INFINITY),
    );
}

fn form(s: &mut Session, ui: &mut Ui, editor: &mut SiteEditor) {
    let tab = editor.tab;
    if tab == Tab::Config {
        // 保存按钮放在编辑框上方，长配置无需滚动到底部
        save_bar(s, ui, editor);
        ui.add_space(4.0);
        web::code_editor(ui, ("site_config", &editor.path), &mut editor.draft.content);
        return;
    }
    let certs = s.certs().to_vec();
    let Some(detail) = editor.detail.as_deref() else {
        return;
    };
    let d = &mut editor.draft;
    match tab {
        Tab::Domains => {
            ui.label(tr("域名（每行一个）"));
            multiline(ui, &mut d.domains, "example.com\n*.example.com", 6);
            widgets::muted(
                ui,
                tf!(
                    "当前监听端口：{}。端口在“配置文件”中修改。",
                    detail.summary.ports.join(", ")
                ),
            );
        }
        Tab::Directory => {
            let target = picker::Target::SiteRoot(editor.path.clone());
            picker::folder_field(
                s,
                ui,
                tr("网站根目录"),
                &mut d.root,
                "/var/www/my-site",
                target,
            );
            widgets::field(
                ui,
                tr("默认文档（按顺序，空格分隔）"),
                &mut d.index,
                "index.php index.html",
            );
            let saved_root = detail
                .summary
                .root
                .clone()
                .filter(|_| s.client.supports(FEATURE_FILES));
            if let Some(root) = saved_root {
                ui.add_space(4.0);
                if widgets::button(ui, tr("在文件管理中打开")) {
                    open_in_files(s, &root);
                }
            }
        }
        Tab::Ssl => ssl_form(ui, d, detail, &certs),
        Tab::Php => {
            ui.label("PHP-FPM");
            let current = if d.php.is_empty() {
                tr("纯静态（不启用 PHP）")
            } else {
                d.php.as_str()
            }
            .to_string();
            let mut options = detail.php_sockets.clone();
            options.push("127.0.0.1:9000".into());
            egui::ComboBox::from_id_salt("site_php")
                .selected_text(current)
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut d.php, String::new(), tr("纯静态（不启用 PHP）"));
                    for o in &options {
                        ui.selectable_value(&mut d.php, o.clone(), o);
                    }
                });
            widgets::field(
                ui,
                tr("或手动填写地址"),
                &mut d.php,
                "unix:/run/php/php-fpm.sock",
            );
            if detail.php_sockets.is_empty() {
                widgets::muted(ui, tr("没有发现 PHP-FPM 套接字，可在“软件管理”中安装。"));
            }
        }
        Tab::Proxy => {
            widgets::field(
                ui,
                tr("代理目标（留空表示关闭）"),
                &mut d.proxy,
                "http://127.0.0.1:3000",
            );
            widgets::muted(
                ui,
                tr("把网站根路径的请求转发到该地址。关闭时恢复原来的静态规则。"),
            );
        }
        Tab::Rewrite => {
            ui.label(tr("常用规则"));
            ui.horizontal_wrapped(|ui| {
                for (name, rule) in REWRITES {
                    if ui.selectable_label(d.rewrite == rule, tr(name)).clicked() {
                        d.rewrite = rule.to_string();
                    }
                }
            });
            widgets::field(ui, tr("try_files 规则"), &mut d.rewrite, "$uri $uri/ =404");
        }
        Tab::Redirects => redirect_form(ui, &mut d.redirects),
        Tab::Access => {
            ui.radio_value(&mut d.access_mode, AccessMode::Off, tr("不限制"));
            ui.radio_value(&mut d.access_mode, AccessMode::Deny, tr("拒绝以下地址"));
            ui.radio_value(&mut d.access_mode, AccessMode::Allow, tr("只允许以下地址"));
            if d.access_mode != AccessMode::Off {
                multiline(ui, &mut d.addresses, "1.2.3.4\n10.0.0.0/8", 6);
            }
        }
        Tab::Limit => {
            ui.checkbox(&mut d.limited, tr("限制每个连接的下载速度"));
            if d.limited {
                ui.horizontal(|ui| {
                    ui.label(tr("速度上限"));
                    ui.add(
                        egui::DragValue::new(&mut d.rate_kb)
                            .range(1..=10_000_000)
                            .suffix(" KB/s"),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label(tr("前面不限速"));
                    ui.add(egui::DragValue::new(&mut d.after_kb).suffix(" KB"));
                });
            }
        }
        Tab::Hotlink => {
            ui.checkbox(&mut d.hotlink, tr("启用防盗链"));
            if d.hotlink {
                widgets::field(ui, tr("保护的扩展名"), &mut d.extensions, "jpg png mp4");
                ui.label(tr("额外允许引用的域名（本站域名已包含）"));
                multiline(ui, &mut d.allowed, "cdn.example.com", 3);
                ui.checkbox(&mut d.allow_empty, tr("允许直接访问（没有来源信息的请求）"));
            }
        }
        Tab::Logs | Tab::Config => {}
    }
    save_bar(s, ui, editor);
}

fn ssl_form(ui: &mut Ui, d: &mut Draft, detail: &SiteDetail, certs: &[ops_proto::CertInfo]) {
    match &detail.summary.ssl {
        Some(c) => {
            let left = c
                .days_left
                .map_or_else(|| tr("有效期未知").into(), |n| tf!("剩 {} 天", n));
            widgets::muted(ui, tf!("当前证书：{}（{}）", c.cert_path, left));
        }
        None => {
            widgets::muted(ui, tr("当前未启用 HTTPS。"));
        }
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.radio_value(&mut d.custom, false, tr("选择已有证书"));
        ui.radio_value(&mut d.custom, true, tr("粘贴自备证书"));
    });
    ui.add_space(4.0);
    if d.custom {
        custom_form(ui, d);
        return;
    }
    ui.label(tr("证书"));
    let selected = match &d.cert {
        None => tr("不启用 HTTPS").to_string(),
        Some((path, _)) => certs
            .iter()
            .find(|c| &c.cert_path == path)
            .map_or_else(|| path.clone(), |c| c.name.clone()),
    };
    egui::ComboBox::from_id_salt("site_ssl")
        .selected_text(selected)
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut d.cert, None, tr("不启用 HTTPS"));
            for c in certs {
                let value = Some((c.cert_path.clone(), c.key_path.clone()));
                let text = tf!("{}（{}）", c.name, c.domains.join(", "));
                ui.selectable_value(&mut d.cert, value, text);
            }
        });
    if certs.is_empty() {
        widgets::muted(ui, tr("还没有证书，可先在“SSL 证书”页面申请或生成。"));
    }
    if d.cert.is_some() {
        ui.checkbox(
            &mut d.force_https,
            tr("强制 HTTPS（HTTP 请求跳转到 HTTPS）"),
        );
    } else if detail.summary.ssl.is_some() {
        widgets::muted(ui, tr("关闭后同时移除到 HTTPS 的跳转。"));
    }
}

/// 粘贴证书内容：左侧私钥，右侧证书链
fn custom_form(ui: &mut Ui, d: &mut Draft) {
    ui.columns(2, |cols| {
        cols[0].label(tr("密钥(KEY)"));
        multiline(
            &mut cols[0],
            &mut d.custom_key,
            "-----BEGIN PRIVATE KEY-----",
            16,
        );
        cols[1].label(tr("证书(PEM格式)"));
        multiline(
            &mut cols[1],
            &mut d.custom_cert,
            "-----BEGIN CERTIFICATE-----",
            16,
        );
    });
    ui.add_space(4.0);
    ui.checkbox(
        &mut d.force_https,
        tr("强制 HTTPS（HTTP 请求跳转到 HTTPS）"),
    );
    widgets::muted(
        ui,
        tr("粘贴 *.key 与 *.pem 的内容后保存。保存时会校验证书与私钥是否匹配。"),
    );
    widgets::muted(
        ui,
        tr("PEM 格式证书 = 域名证书 + 中间证书（root_bundle），按此顺序拼接；浏览器提示证书链不完整时请检查。"),
    );
    widgets::muted(ui, tr("证书保存为本站专用，之后重新粘贴会替换它。"));
}

fn redirect_form(ui: &mut Ui, list: &mut Vec<Redirect>) {
    let mut remove = None;
    for (i, r) in list.iter_mut().enumerate() {
        ui.push_id(i, |ui| {
            widgets::card(ui, |ui| {
                widgets::field(ui, tr("来源路径"), &mut r.path, "/old-page");
                widgets::field(
                    ui,
                    tr("目标地址"),
                    &mut r.target,
                    tr("/new-page 或 https://example.com/"),
                );
                ui.horizontal(|ui| {
                    ui.radio_value(&mut r.code, 301, tr("301 永久"));
                    ui.radio_value(&mut r.code, 302, tr("302 临时"));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::button(ui, tr("移除")) {
                            remove = Some(i);
                        }
                    });
                });
            });
        });
        ui.add_space(6.0);
    }
    if let Some(i) = remove {
        list.remove(i);
    }
    if widgets::button(ui, tr("添加规则")) {
        list.push(Redirect {
            path: String::new(),
            target: String::new(),
            code: 301,
        });
    }
}

fn logs(s: &mut Session, ui: &mut Ui, editor: &mut SiteEditor) {
    let mut reload = false;
    // 面板较窄时换行，避免把面板撑宽
    ui.horizontal_wrapped(|ui| {
        let items = [
            Segment::new(false, tr("访问日志")),
            Segment::new(true, tr("错误日志")),
        ];
        if let Some(value) = widgets::segments(ui, editor.log_error, &items) {
            editor.log_error = value;
            editor.log = None;
            reload = true;
        }
        if widgets::button(ui, tr("刷新")) {
            reload = true;
        }
        if let Some(text) = &editor.log {
            if widgets::button(ui, tr("复制")) {
                ui.ctx().copy_text(text.clone());
            }
        }
    });
    let waiting = s
        .pending
        .values()
        .any(|t| matches!(t, Tag::SiteLog { path, .. } if *path == editor.path));
    if reload || (editor.log.is_none() && !waiting) {
        let (path, error) = (editor.path.clone(), editor.log_error);
        let request = Request::SiteLogs {
            path: path.clone(),
            error,
            lines: LOG_LINES,
        };
        s.send(request, Tag::SiteLog { path, error });
    }
    ui.add_space(4.0);
    let text = editor.log.as_deref().unwrap_or("");
    let hint = if editor.log.is_some() {
        tr("日志为空")
    } else {
        tr("正在读取…")
    };
    super::shell::code_box(ui, text, hint);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detail(domain: &str, root: &str) -> Box<SiteDetail> {
        Box::new(SiteDetail {
            summary: SiteSummary {
                path: "/etc/nginx/conf.d/a.conf".into(),
                domains: vec![domain.into()],
                root: Some(root.into()),
                ..SiteSummary::default()
            },
            content: format!("{domain} {root}"),
            ..SiteDetail::default()
        })
    }

    #[test]
    fn saving_one_tab_keeps_other_drafts() {
        let mut e = SiteEditor::new("/etc/nginx/conf.d/a.conf".into());
        e.loaded(detail("a.test", "/a"));
        assert!(!e.dirty());
        assert_eq!(e.title(), "设置 a.test");
        e.draft.domains = "b.test".into();
        e.draft.rate_kb = 9;
        assert!(e.draft.changed(Tab::Domains, &e.base));
        assert!(!e.draft.changed(Tab::Directory, &e.base));
        e.saving = Some(Tab::Domains);
        e.save_finished(Ok(()));
        e.loaded(detail("b.test", "/a"));
        assert!(!e.draft.changed(Tab::Domains, &e.base));
        assert!(e.draft.changed(Tab::Limit, &e.base) && e.dirty());
        // 保存失败时保留填写内容
        e.draft.root = "/new".into();
        e.saving = Some(Tab::Directory);
        e.save_finished(Err("x".into()));
        e.loaded(detail("b.test", "/a"));
        assert_eq!(e.draft.root, "/new");
    }

    #[test]
    fn changes_from_draft() {
        let mut d = Draft::from(&detail("a.test", "/a"));
        d.domains = "a.test,\n b.test".into();
        assert!(matches!(d.change(Tab::Domains), Ok(SiteChange::Domains(l)) if l.len() == 2));
        assert!(matches!(d.change(Tab::Proxy), Ok(SiteChange::Proxy(None))));
        assert!(matches!(d.change(Tab::Ssl), Ok(SiteChange::Ssl(None))));
        d.custom = true;
        assert!(d.change(Tab::Ssl).is_err());
        d.custom_key = "k".into();
        d.custom_cert = "c".into();
        assert!(matches!(
            d.change(Tab::Ssl),
            Ok(SiteChange::SslCustom { .. })
        ));
        d.custom = false;
        d.access_mode = AccessMode::Allow;
        assert!(d.change(Tab::Access).is_err());
        d.root.clear();
        assert!(d.change(Tab::Directory).is_err());
    }
}
