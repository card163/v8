// Windows 发布版不弹出控制台窗口
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod acp;
mod acp_bridge;
mod acp_proxy;
mod agents;
mod app;
mod assistant;
mod avatar;
mod cli_bridge;
mod client_update;
mod cloud;
mod fonts;
mod history;
mod ime;
mod mcp;
mod panes;
mod peers;
mod profiles;
mod topology;
mod transfer;
mod ui;
mod upgrade;
mod vault;

use eframe::egui;
use ops_client::i18n::tr;

/// 窗口与任务栏图标（macOS 的 Dock 图标来自 .app 中的 AppIcon.icns）
fn window_icon() -> egui::IconData {
    eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icon-256.png"))
        .expect("embedded icon is valid")
}

fn main() -> eframe::Result {
    // `ops-client --acp-bridge …`：不开窗口，只把标准输入输出转成 WebSocket
    if let Some(code) = acp_bridge::run(&std::env::args().collect::<Vec<_>>()) {
        std::process::exit(code);
    }
    // 窗口标题与首帧界面都使用上次选择的语言
    let language = profiles::load_language();
    ops_client::i18n::set(language);
    let viewport = egui::ViewportBuilder::default()
        .with_title(tr("V8 运维客户端"))
        .with_icon(window_icon())
        // 启动时是登录页：固定大小，进入主界面后才允许缩放
        .with_inner_size([ui::login::WIDTH, ui::login::HEIGHT])
        .with_resizable(false)
        .with_maximize_button(false);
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
