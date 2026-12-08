//! 服务端在线升级对话框：检查最新版本、确认并显示升级进度。

use super::theme::{self, palette};
use super::widgets;
use crate::app::Session;
use crate::upgrade::Phase;
use eframe::egui::{self, Align, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui};
use ops_client::i18n::tr;
use ops_client::tf;

/// 版本信息卡片里的一行：左侧名称，右侧版本号
fn version_row(ui: &mut Ui, name: &str, value: &str, highlight: bool) {
    let p = palette(ui);
    ui.horizontal(|ui| {
        ui.label(RichText::new(name).color(p.muted));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let mut text = RichText::new(if value.is_empty() { "—" } else { value });
            text = if highlight {
                text.font(theme::bold(14.0)).color(p.accent)
            } else {
                text.font(theme::bold(14.0))
            };
            ui.label(text);
        });
    });
}

/// 进行中的步骤：转圈加说明
fn working(ui: &mut Ui, text: &str) {
    ui.horizontal(|ui| {
        ui.spinner();
        ui.add(egui::Label::new(text).wrap());
    });
}

pub fn dialog(s: &mut Session, ctx: &egui::Context) {
    s.poll_upgrade();
    if !s.upgrade.open {
        return;
    }
    let current = s
        .system()
        .map(|i| i.server_version.clone())
        .unwrap_or_default();
    let phase = s.upgrade.phase.clone();
    let latest = s.upgrade.latest.clone();
    let (mut close, mut recheck, mut start) = (false, false, false);
    let frame = Frame::popup(&ctx.global_style()).inner_margin(Margin::same(22));
    let modal = egui::Modal::new(egui::Id::unique("server_upgrade"))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_width(420.0);
            let p = palette(ui);
            ui.label(RichText::new(tr("服务端升级")).font(theme::bold(17.0)));
            ui.add_space(14.0);

            // 版本信息
            Frame::new()
                .fill(p.sunken)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(theme::R_BOX))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    version_row(ui, tr("当前版本"), &current, false);
                    let checked = !matches!(phase, Phase::Idle | Phase::Checking);
                    version_row(
                        ui,
                        tr("最新版本"),
                        if checked { &latest } else { "" },
                        phase == Phase::Available,
                    );
                });
            ui.add_space(14.0);

            // 状态与说明
            match &phase {
                Phase::Idle | Phase::Checking => working(ui, tr("正在检查最新版本…")),
                Phase::Current => {
                    widgets::status(ui, widgets::Tone::Ok, tr("已是最新版本"));
                }
                Phase::Available => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(tr(
                                "将从 GitHub 下载安装包，校验后上传到服务器并重启服务端。",
                            ))
                            .color(p.text),
                        )
                        .wrap(),
                    );
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(tr(
                                "配置、证书和账号会保留；重启期间连接会断开，需要重新登录。",
                            ))
                            .small()
                            .color(p.muted),
                        )
                        .wrap(),
                    );
                }
                Phase::Arch => working(ui, tr("正在确认服务器架构…")),
                Phase::Downloading => working(ui, &tf!("正在下载 {}…", latest)),
                Phase::Uploading { done, total } => {
                    let fraction = *done as f32 / (*total).max(1) as f32;
                    ui.label(tr("正在上传到服务器…"));
                    ui.add_space(6.0);
                    ui.add(egui::ProgressBar::new(fraction).show_percentage());
                }
                Phase::Installing => {
                    working(ui, tr("正在安装并重启服务端，连接将断开，请稍后重新登录…"))
                }
                Phase::Manual => {
                    ui.add(
                        egui::Label::new(tr(
                            "新版本已安装，但没有 systemd，请在服务器上手动重启 opsd。",
                        ))
                        .wrap(),
                    );
                }
                Phase::Failed(error) => {
                    ui.add(egui::Label::new(RichText::new(error).color(p.bad)).wrap());
                }
            }

            ui.add_space(18.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if phase == Phase::Available
                    && widgets::primary(ui, &tf!("升级到 {}", latest), true)
                {
                    start = true;
                }
                if matches!(phase, Phase::Current | Phase::Failed(_) | Phase::Manual)
                    && widgets::button(ui, tr("重新检查"))
                {
                    recheck = true;
                }
                if widgets::button(ui, tr("关闭")) {
                    close = true;
                }
            });
        });
    if modal.should_close() {
        close = true;
    }
    if close {
        s.upgrade.open = false;
    } else if start {
        s.start_upgrade();
    } else if recheck {
        s.check_upgrade();
    }
}

/// 客户端更新对话框
pub fn client_dialog(s: &mut Session, ctx: &egui::Context) {
    use crate::client_update::Phase;
    s.poll_client_update();
    if !s.client_update.open {
        return;
    }
    let phase = s.client_update.phase.clone();
    let latest = s.client_update.latest.clone();
    let (mut close, mut recheck, mut download, mut install) = (false, false, false, false);
    let frame = Frame::popup(&ctx.global_style()).inner_margin(Margin::same(22));
    let modal = egui::Modal::new(egui::Id::unique("client_update"))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_width(420.0);
            let p = palette(ui);
            ui.label(RichText::new(tr("客户端更新")).font(theme::bold(17.0)));
            ui.add_space(14.0);
            Frame::new()
                .fill(p.sunken)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(theme::R_BOX))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    version_row(ui, tr("当前版本"), env!("CARGO_PKG_VERSION"), false);
                    let checked = !matches!(phase, Phase::Idle | Phase::Checking);
                    let newer =
                        matches!(phase, Phase::Available | Phase::Downloading | Phase::Ready);
                    version_row(
                        ui,
                        tr("最新版本"),
                        if checked { &latest } else { "" },
                        newer,
                    );
                });
            ui.add_space(14.0);
            match &phase {
                Phase::Idle | Phase::Checking => working(ui, tr("正在检查最新版本…")),
                Phase::Current => {
                    widgets::status(ui, widgets::Tone::Ok, tr("已是最新版本"));
                }
                Phase::Available => {
                    ui.add(
                        egui::Label::new(tr(
                            "将从 GitHub 下载安装包并校验，下载完成后由你确认再重启。",
                        ))
                        .wrap(),
                    );
                }
                Phase::Downloading => working(ui, &tf!("正在下载 {}…", latest)),
                Phase::Ready => {
                    ui.add(egui::Label::new(tr("安装包已下载并通过校验。")).wrap());
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(tr(
                                "更新会关闭当前窗口并自动重新打开，需要重新登录服务器。",
                            ))
                            .small()
                            .color(p.muted),
                        )
                        .wrap(),
                    );
                }
                Phase::Failed(error) => {
                    ui.add(egui::Label::new(RichText::new(error).color(p.bad)).wrap());
                }
            }
            ui.add_space(18.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if phase == Phase::Available && widgets::primary(ui, &tf!("下载 {}", latest), true)
                {
                    download = true;
                }
                if phase == Phase::Ready && widgets::primary(ui, tr("重启并更新"), true) {
                    install = true;
                }
                if matches!(phase, Phase::Current | Phase::Failed(_))
                    && widgets::button(ui, tr("重新检查"))
                {
                    recheck = true;
                }
                if widgets::button(ui, tr("关闭")) {
                    close = true;
                }
            });
        });
    if modal.should_close() {
        close = true;
    }
    if close {
        s.client_update.open = false;
    } else if download {
        s.download_client_update();
    } else if install {
        s.install_client_update();
    } else if recheck {
        s.check_client_update();
    }
}
