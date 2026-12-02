//! 网络代理：本机连接服务器时使用的代理。服务器对外访问始终直连。

use super::{heading, Outcome, Tab};
use crate::app::Session;
use crate::ui::{proxy, theme, widgets};
use eframe::egui::{self, RichText, Ui};
use ops_client::i18n::tr;
use ops_proto::ProxySettings;

fn note(ui: &mut Ui, text: &str) {
    let color = theme::palette(ui).muted;
    ui.add(egui::Label::new(RichText::new(text).small().color(color)).wrap());
}

pub fn show(s: &mut Session, ui: &mut Ui, current: &ProxySettings, out: &mut Outcome) {
    heading(ui, tr("本机代理"));
    ui.add_space(10.0);
    note(
        ui,
        tr("连接服务器时通过代理转发。代理只转发加密数据，看不到账号与密码，也无法冒充服务器。"),
    );
    ui.add_space(10.0);
    let draft = s
        .views
        .settings
        .local_proxy
        .get_or_insert_with(|| current.clone());
    proxy::form(ui, draft);
    let changed = draft != current;
    let ready = proxy::problem(draft).is_none();
    let value = draft.clone();
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if widgets::primary(ui, tr("保存"), changed && ready) {
            out.proxy = Some(value);
        }
        if changed && widgets::button(ui, tr("撤销修改")) {
            s.views.settings.local_proxy = Some(current.clone());
        }
    });
    result(s, ui);
    note(ui, tr("代理密码以明文保存在本机配置目录，仅当前用户可读。"));
}

fn result(s: &Session, ui: &mut Ui) {
    // 结果提示与其他页面共用，只显示本页保存的结果
    if !s.views.settings.result_local || s.views.settings.tab != Tab::Network {
        return;
    }
    match &s.views.settings.result {
        Some(Ok(message)) => widgets::status(ui, widgets::Tone::Ok, message),
        Some(Err(message)) => {
            let color = theme::palette(ui).bad;
            ui.add(egui::Label::new(RichText::new(message).color(color)).wrap());
        }
        None => {}
    }
}
