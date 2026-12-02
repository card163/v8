// Windows 发布版不弹出控制台窗口
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod fonts;
mod panes;
mod profiles;
mod transfer;
mod ui;

use eframe::egui;
use ops_client::i18n::tr;

fn main() -> eframe::Result {
    // 窗口标题与首帧界面都使用上次选择的语言
    let language = profiles::load_language();
    ops_client::i18n::set(language);
    let viewport = egui::ViewportBuilder::default()
        .with_title(tr("OpsPanel 运维客户端"))
        .with_inner_size([1240.0, 800.0])
        .with_min_inner_size([980.0, 620.0]);
    // macOS：内容延伸到标题栏区域，窗口按钮悬浮在左侧导航栏上
    #[cfg(target_os = "macos")]
    let viewport = viewport
        .with_fullsize_content_view(true)
        .with_titlebar_shown(false)
        .with_title_shown(false);
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "ops-client",
        options,
        Box::new(|cc| {
            fonts::install(&cc.egui_ctx, language);
            Ok(Box::new(app::App::new(cc.egui_ctx.clone())?))
        }),
    )
}
