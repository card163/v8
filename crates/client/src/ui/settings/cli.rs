//! 设置 → 命令行授权：查看并撤销已授权的命令行工具。

use super::heading;
use crate::app::Session;
use crate::ui::widgets;
use eframe::egui::{RichText, Ui};
use ops_client::i18n::tr;
use ops_client::tf;

fn time_text(seconds: i64) -> String {
    if seconds == 0 {
        return tr("从未使用").to_string();
    }
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    heading(ui, tr("命令行授权"));
    ui.add_space(8.0);
    widgets::muted(
        ui,
        tr("v8ctl 等命令行工具在命令行里运行 `v8ctl register` 申请授权，在这里批准后即可直接管理所选服务器、调用 AI 助手。服务器密码只保存在 V8 里。"),
    );
    ui.add_space(10.0);
    let Some(bridge) = s.cli_bridge.clone() else {
        widgets::muted(ui, tr("授权服务没有启动（无法在本机监听）。"));
        return;
    };
    let grants = bridge.grants();
    if grants.is_empty() {
        widgets::muted(ui, tr("还没有授权任何命令行工具。"));
        return;
    }
    for grant in grants {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(&grant.name).font(crate::ui::theme::bold(14.0)));
            if widgets::danger(ui, tr("撤销"), true) {
                bridge.revoke(&grant.id);
            }
        });
        let servers: Vec<&str> = grant.servers.iter().map(|x| x.name.as_str()).collect();
        let mut scope = vec![if servers.is_empty() {
            tr("无服务器").to_string()
        } else {
            servers.join("、")
        }];
        if grant.ai {
            scope.push(tr("可用 AI 助手").to_string());
        }
        if grant.read_only {
            scope.push(tr("只读").to_string());
        }
        widgets::muted(ui, scope.join(" · "));
        widgets::muted(
            ui,
            tf!(
                "授权于 {}，最近使用 {}",
                time_text(grant.created),
                time_text(grant.last_used)
            ),
        );
    }
}
