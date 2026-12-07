use super::widgets::{self, DialogResult, DialogSpec, Tone};
use super::Modal;
use crate::app::{Confirm, Intent, Session, Slot, ToastKind};
use eframe::egui::{self, Align, Layout, Ui};
use egui_extras::Column;
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{CertInfo, CertSource, Request, Response};

const RENEW: &str = "certs:renew";

#[derive(Default)]
pub struct State {
    filter: String,
}

#[derive(Debug, Default)]
pub struct IssueForm {
    domains: String,
    email: String,
    webroot: String,
    standalone: bool,
    staging: bool,
    agree: bool,
}

#[derive(Debug)]
pub struct SelfSignedForm {
    name: String,
    domains: String,
    days: u32,
}

#[derive(Debug, Default)]
pub struct UploadForm {
    name: String,
    cert: String,
    key: String,
}

/// certbot 的续期输出很长且结论在末尾，在开头补一句结论作为通知标题
pub fn summarize(target: &str, response: Response) -> Response {
    let Response::Ok(output) = response else {
        return response;
    };
    if target != RENEW {
        return Response::Ok(output);
    }
    let summary = if output.contains("No renewals were attempted") {
        tr("没有需要续期的证书，均未临近到期")
    } else if output.contains("renewals succeeded") {
        tr("证书续期成功")
    } else {
        tr("续期命令执行完成，请查看详情")
    };
    Response::Ok(format!("{summary}\n{output}"))
}

fn words(text: &str) -> Vec<String> {
    text.split([' ', ',', '，', '\n'])
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    widgets::header(ui, tr("SSL 证书"), |ui| {
        if widgets::primary(ui, tr("申请证书"), true) {
            s.open_modal(Modal::CertIssue(IssueForm::default()));
        }
        ui.menu_button(tr("添加其他证书"), |ui| {
            if widgets::button(ui, tr("上传已有证书…")) {
                s.open_modal(Modal::CertUpload(UploadForm::default()));
                ui.close();
            }
            if widgets::button(ui, tr("生成自签证书…")) {
                s.open_modal(Modal::CertSelfSigned(SelfSignedForm {
                    name: String::new(),
                    domains: String::new(),
                    days: 365,
                }));
                ui.close();
            }
        });
        let busy = s.busy(RENEW);
        if ui
            .add_enabled(!busy, egui::Button::new(tr("续期到期证书")))
            .on_hover_text(tr("让 certbot 续期所有临近到期的 Let's Encrypt 证书"))
            .clicked()
        {
            s.act(Request::CertRenew, RENEW, vec![Slot::Certs]);
        }
        if widgets::button(ui, tr("刷新")) {
            super::refresh(s);
        }
        widgets::search(ui, &mut s.views.certs.filter, tr("按名称或域名筛选"));
    });
    if widgets::pending(s, ui, Slot::Certs) {
        return;
    }
    let filter = s.views.certs.filter.clone();
    let certs: Vec<CertInfo> = s
        .certs()
        .iter()
        .filter(|c| widgets::matches(&filter, &[c.name.clone(), c.domains.join(" ")]))
        .cloned()
        .collect();
    if certs.is_empty() {
        if !s.certs().is_empty() {
            widgets::empty(ui, tr("没有匹配的证书"), tr("换一个关键词试试。"), None);
        } else if widgets::empty(
            ui,
            tr("还没有证书"),
            tr("可申请免费的 Let's Encrypt 证书，或在右上角上传已有证书。"),
            Some(tr("申请证书")),
        ) {
            s.open_modal(Modal::CertIssue(IssueForm::default()));
        }
        return;
    }
    // 窄窗口下隐藏次要列，信息在悬停提示中仍可查看
    let wide = widgets::wide(ui, 860.0);
    let mut columns = vec![
        (Field::Expiry, tr("有效期"), widgets::exact(90.0)),
        (Field::Name, tr("名称"), Column::initial(130.0).clip(true)),
        (
            Field::Domains,
            tr("域名"),
            Column::remainder().at_least(140.0).clip(true),
        ),
    ];
    if wide {
        columns.push((Field::Source, tr("来源"), widgets::exact(90.0)));
        columns.push((Field::Until, tr("到期日期"), widgets::exact(110.0)));
    }
    columns.push((Field::Actions, "", widgets::exact(160.0)));
    let headers: Vec<(&str, Column)> = columns.iter().map(|(_, t, c)| (*t, *c)).collect();
    widgets::table(ui, "certs", &headers, certs.len(), |ui, i, col| {
        let c = &certs[i];
        match columns[col].0 {
            Field::Expiry => {
                let (tone, text) = match c.days_left {
                    d if d < 0 => (Tone::Bad, tr("已过期").to_string()),
                    d if d < 7 => (Tone::Bad, tf!("剩 {} 天", d)),
                    d if d < 30 => (Tone::Warn, tf!("剩 {} 天", d)),
                    d => (Tone::Ok, tf!("剩 {} 天", d)),
                };
                widgets::chip(ui, tone, text).on_hover_text(tf!("到期时间: {}", c.not_after));
            }
            Field::Name => {
                ui.add(egui::Label::new(&c.name).truncate())
                    .on_hover_text(tf!("{}\n签发者: {}", source(c.source), c.issuer));
            }
            Field::Domains => widgets::cell(ui, &c.domains.join(", ")),
            Field::Source => widgets::cell(ui, source(c.source)),
            Field::Until => {
                ui.label(super::format::date(&c.not_after))
                    .on_hover_text(&c.not_after);
            }
            Field::Actions => actions(s, ui, c),
        }
    });
}

#[derive(Clone, Copy)]
enum Field {
    Expiry,
    Name,
    Domains,
    Source,
    Until,
    Actions,
}

fn source(source: CertSource) -> &'static str {
    match source {
        CertSource::Local => tr("手动添加"),
        CertSource::LetsEncrypt => "certbot",
        CertSource::Caddy => tr("Caddy 自动"),
        CertSource::Panel => tr("宝塔面板"),
        CertSource::Site => tr("站点配置引用"),
    }
}

fn actions(s: &mut Session, ui: &mut Ui, c: &CertInfo) {
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        let target = format!("cert:{}", c.cert_path);
        if s.busy(&target) {
            ui.spinner();
            return;
        }
        if !widgets::row_hot(ui) {
            return;
        }
        if !matches!(
            c.source,
            CertSource::Caddy | CertSource::Panel | CertSource::Site
        ) {
            ui.menu_button(tr("更多"), |ui| {
                if widgets::menu_danger(ui, tr("删除证书…")) {
                    let intent = Intent::Send {
                        request: Request::CertDelete {
                            name: c.name.clone(),
                            source: c.source,
                        },
                        target: target.clone(),
                        refresh: vec![Slot::Certs],
                    };
                    s.confirm = Some(Confirm::new(
                        tr("删除证书？"),
                        tf!("{} 的证书和私钥将永久删除。", c.name),
                        tr("删除证书"),
                        intent,
                    ));
                    ui.close();
                }
            });
        }
        if widgets::button(ui, tr("复制配置")) {
            ui.ctx().copy_text(format!(
                "ssl_certificate {};\nssl_certificate_key {};",
                c.cert_path, c.key_path
            ));
            s.toast(ToastKind::Success, tr("已复制 Nginx 证书配置"));
        }
    });
}

pub fn issue(s: &mut Session, ui: &mut Ui, f: &mut IssueForm) -> bool {
    let blocked = if words(&f.domains).is_empty() {
        Some(tr("请填写域名"))
    } else if !f.email.contains('@') {
        Some(tr("请填写接收到期提醒的邮箱"))
    } else if !f.standalone && f.webroot.trim().is_empty() {
        Some(tr("请填写网站根目录"))
    } else if !f.agree {
        Some(tr("需要同意服务条款"))
    } else {
        None
    };
    let spec = DialogSpec {
        title: tr("申请 Let's Encrypt 证书"),
        verb: tr("申请证书"),
        busy: s.submitting(),
        blocked,
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        widgets::muted(
            ui,
            tr("域名需已解析到这台服务器，且服务器已安装 certbot（可在软件管理中安装）。"),
        );
        widgets::field(
            ui,
            tr("域名（多个用空格分隔）"),
            &mut f.domains,
            "example.com",
        );
        widgets::field(ui, tr("邮箱"), &mut f.email, "ops@example.com");
        ui.label(tr("验证方式"));
        ui.radio_value(
            &mut f.standalone,
            false,
            tr("使用现有网站目录（网站保持在线）"),
        );
        ui.radio_value(
            &mut f.standalone,
            true,
            tr("临时占用 80 端口（需先停止 Web 服务）"),
        );
        if !f.standalone {
            widgets::field(ui, tr("网站根目录"), &mut f.webroot, "/var/www/html");
        }
        ui.checkbox(&mut f.staging, tr("先用测试环境演练（证书不受浏览器信任）"));
        ui.checkbox(&mut f.agree, tr("我同意 Let's Encrypt 服务条款"));
    });
    if result == DialogResult::Submit {
        let request = Request::CertIssue {
            domains: words(&f.domains),
            email: f.email.trim().to_string(),
            webroot: (!f.standalone).then(|| f.webroot.trim().to_string()),
            staging: f.staging,
        };
        s.submit(request, vec![Slot::Certs]);
    }
    result != DialogResult::Close
}

pub fn self_signed(s: &mut Session, ui: &mut Ui, f: &mut SelfSignedForm) -> bool {
    let blocked = if words(&f.domains).is_empty() {
        Some(tr("请填写域名或 IP"))
    } else if f.name.trim().is_empty() {
        Some(tr("请填写证书名称"))
    } else {
        None
    };
    let spec = DialogSpec {
        title: tr("生成自签证书"),
        verb: tr("生成证书"),
        busy: s.submitting(),
        blocked,
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        widgets::muted(ui, tr("自签证书不受浏览器信任，适合内网和测试环境。"));
        widgets::field(
            ui,
            tr("域名或 IP（多个用空格分隔）"),
            &mut f.domains,
            "intranet.local",
        );
        widgets::field(ui, tr("证书名称"), &mut f.name, "intranet");
        ui.label(tr("有效天数"));
        ui.add(egui::DragValue::new(&mut f.days).range(1..=3650));
    });
    if result == DialogResult::Submit {
        let request = Request::CertSelfSigned {
            name: f.name.trim().to_string(),
            domains: words(&f.domains),
            days: f.days,
        };
        s.submit(request, vec![Slot::Certs]);
    }
    result != DialogResult::Close
}

pub fn upload(s: &mut Session, ui: &mut Ui, f: &mut UploadForm) -> bool {
    let blocked = if f.name.trim().is_empty() {
        Some(tr("请填写证书名称"))
    } else if !f.cert.contains("BEGIN CERTIFICATE") {
        Some(tr("请粘贴 PEM 格式的证书链"))
    } else if !f.key.contains("PRIVATE KEY") {
        Some(tr("请粘贴 PEM 格式的私钥"))
    } else {
        None
    };
    let spec = DialogSpec {
        title: tr("上传证书"),
        verb: tr("上传证书"),
        busy: s.submitting(),
        blocked,
        error: s.pane_error.as_deref(),
    };
    let result = widgets::dialog(ui, spec, |ui| {
        widgets::field(ui, tr("证书名称"), &mut f.name, "my-cert");
        widgets::area(
            ui,
            tr("证书链"),
            &mut f.cert,
            "-----BEGIN CERTIFICATE-----",
            6,
        );
        widgets::area(ui, tr("私钥"), &mut f.key, "-----BEGIN PRIVATE KEY-----", 6);
    });
    if result == DialogResult::Submit {
        let request = Request::CertUpload {
            name: f.name.trim().to_string(),
            cert_pem: f.cert.clone(),
            key_pem: f.key.clone(),
        };
        s.submit(request, vec![Slot::Certs]);
    }
    result != DialogResult::Close
}
