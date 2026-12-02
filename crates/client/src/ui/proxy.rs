//! 代理设置表单，登录页与设置页共用。

use super::widgets::{self, Segment};
use eframe::egui::{self, Margin, Ui};
use ops_client::i18n::tr;
use ops_proto::{ProxyError, ProxyKind, ProxySettings};

/// 设置无法使用时的原因（含已启用但未填写完整的情况）
pub fn problem(p: &ProxySettings) -> Option<&'static str> {
    if !p.enabled {
        return None;
    }
    p.validate().err().map(|e| match e {
        ProxyError::Host => tr("请填写代理地址（主机名或 IP）"),
        ProxyError::Port => tr("请填写代理端口（1–65535）"),
        ProxyError::Credentials => tr("代理的用户名或密码包含无效字符"),
        ProxyError::NoProxy => tr("例外列表只能包含主机名、IP、通配符，以逗号分隔"),
    })
}

/// 绘制表单
pub fn form(ui: &mut Ui, p: &mut ProxySettings) {
    ui.spacing_mut().item_spacing.y = 6.0;
    ui.horizontal(|ui| {
        if widgets::toggle(ui, p.enabled, tr("启用代理"), true) {
            p.enabled = !p.enabled;
            if p.enabled && p.port == 0 {
                p.port = 8080;
            }
        }
        ui.label(tr("启用代理"));
    });
    ui.add_enabled_ui(p.enabled, |ui| {
        ui.label(tr("代理类型"));
        let items = [
            Segment::new(ProxyKind::Http, "HTTP"),
            Segment::new(ProxyKind::Socks5, "SOCKS5"),
        ];
        if let Some(kind) = widgets::segments(ui, p.kind, &items) {
            p.kind = kind;
        }
        ui.label(tr("代理地址与端口"));
        ui.horizontal(|ui| {
            let port_width = 78.0;
            ui.add(
                egui::TextEdit::singleline(&mut p.host)
                    .hint_text(tr("主机名或 IP"))
                    .margin(Margin::symmetric(8, 6))
                    .desired_width((ui.available_width() - port_width - 12.0).max(80.0)),
            );
            ui.label(":");
            ui.add_sized(
                [port_width, 30.0],
                egui::DragValue::new(&mut p.port).range(0..=65535).speed(1),
            );
        });
        widgets::field(ui, tr("用户名（可选）"), &mut p.username, "");
        ui.label(tr("密码（可选）"));
        ui.add(
            egui::TextEdit::singleline(&mut p.password)
                .password(true)
                .margin(Margin::symmetric(8, 6))
                .desired_width(f32::INFINITY),
        );
        widgets::field(
            ui,
            tr("不使用代理的地址（可选）"),
            &mut p.no_proxy,
            "example.com, 10.0.0.1",
        );
    });
    if let Some(text) = problem(p) {
        widgets::muted(ui, text);
    }
}
