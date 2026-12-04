//! 设计令牌与全局样式。
//!
//! 约定：绿 / 黄 / 红只表示状态，蓝色只表示可操作或已选中。

use eframe::egui::{
    Color32, Context, CornerRadius, FontFamily, FontId, Stroke, Style, TextStyle, Theme, Ui, Vec2,
};

/// 粗体字族名称，由 `fonts` 模块注册
pub const BOLD: &str = "bold";

pub struct Palette {
    /// 页面底色
    pub bg: Color32,
    /// 栏目、卡片、控件
    pub surface: Color32,
    /// 表头与悬停
    pub sunken: Color32,
    /// 左侧图标导航栏
    pub rail: Color32,
    pub rail_hover: Color32,
    pub border: Color32,
    /// 控件描边
    pub border_strong: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub on_accent: Color32,
    /// 选中项底色
    pub tint: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub bad: Color32,
    /// 实心提示条底色（配白字）
    pub ok_solid: Color32,
    pub warn_solid: Color32,
    pub bad_solid: Color32,
    /// 编辑器中字符串的颜色
    pub string: Color32,
    /// 图表中的成功 / 失败（经色觉差异校验的一组）
    pub chart_ok: Color32,
    pub chart_bad: Color32,
}

const fn rgb(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

// 与 aliwf 一致；次要文字与警告色略加深以满足 WCAG AA
pub const LIGHT: Palette = Palette {
    bg: rgb(0xEDF0F4),
    surface: rgb(0xFFFFFF),
    sunken: rgb(0xF6F8FA),
    rail: rgb(0xDFE2E7),
    rail_hover: rgb(0xCFD4DC),
    border: rgb(0xD9DFE7),
    border_strong: rgb(0xC3CBD6),
    text: rgb(0x18212C),
    muted: rgb(0x566272),
    accent: rgb(0x2956D6),
    on_accent: rgb(0xFFFFFF),
    tint: rgb(0xE8EEFC),
    ok: rgb(0x0F7251),
    warn: rgb(0x8A5A12),
    bad: rgb(0xB4332F),
    ok_solid: rgb(0x12805C),
    warn_solid: rgb(0x8A5A12),
    bad_solid: rgb(0xB4332F),
    string: rgb(0x0F6F6A),
    chart_ok: rgb(0x1A9E77),
    chart_bad: rgb(0xB3261E),
};

pub const DARK: Palette = Palette {
    bg: rgb(0x0F1319),
    surface: rgb(0x171D26),
    sunken: rgb(0x1C232D),
    rail: rgb(0x0A0D12),
    rail_hover: rgb(0x1C232D),
    border: rgb(0x2A3340),
    border_strong: rgb(0x3A4554),
    text: rgb(0xE5EAF1),
    muted: rgb(0x9BA6B5),
    accent: rgb(0x6F93FF),
    on_accent: rgb(0x0B1220),
    tint: rgb(0x1D2A4A),
    ok: rgb(0x3FBF93),
    warn: rgb(0xE0A94A),
    bad: rgb(0xEE7777),
    ok_solid: rgb(0x12805C),
    warn_solid: rgb(0x8A5A12),
    bad_solid: rgb(0xB4332F),
    string: rgb(0x6FD0CF),
    chart_ok: rgb(0x17A589),
    chart_bad: rgb(0xE5534B),
};

/// 控件、容器、对话框的圆角
pub const R_CONTROL: u8 = 6;
pub const R_BOX: u8 = 8;
pub const R_DIALOG: u8 = 12;

pub fn palette(ui: &Ui) -> &'static Palette {
    if ui.visuals().dark_mode {
        &DARK
    } else {
        &LIGHT
    }
}

pub fn palette_ctx(ctx: &eframe::egui::Context) -> &'static Palette {
    if ctx.theme() == eframe::egui::Theme::Dark {
        &DARK
    } else {
        &LIGHT
    }
}

pub fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(BOLD.into()))
}

fn style(style: &mut Style, p: &Palette) {
    style.text_styles = [
        (TextStyle::Heading, bold(20.0)),
        (TextStyle::Body, FontId::proportional(14.0)),
        (TextStyle::Button, FontId::proportional(13.5)),
        (TextStyle::Small, FontId::proportional(12.0)),
        (TextStyle::Monospace, FontId::monospace(13.0)),
    ]
    .into();
    let s = &mut style.spacing;
    s.item_spacing = Vec2::new(8.0, 8.0);
    s.button_padding = Vec2::new(12.0, 5.0);
    s.interact_size.y = 28.0;
    s.icon_width = 16.0;
    s.menu_margin = 6.0.into();

    let v = &mut style.visuals;
    v.panel_fill = p.bg;
    v.window_fill = p.surface;
    v.window_stroke = Stroke::new(1.0, p.border);
    v.window_corner_radius = CornerRadius::same(R_DIALOG);
    v.menu_corner_radius = CornerRadius::same(R_BOX);
    v.extreme_bg_color = p.surface;
    v.faint_bg_color = p.sunken;
    v.code_bg_color = p.sunken;
    v.hyperlink_color = p.accent;
    v.warn_fg_color = p.warn;
    v.error_fg_color = p.bad;
    v.weak_text_color = Some(p.muted);
    v.selection.bg_fill = p.tint;
    v.selection.stroke = Stroke::new(1.0, p.accent);

    let radius = CornerRadius::same(R_CONTROL);
    let w = &mut v.widgets;
    // 控件为白底细边框，悬停时换为下沉底色
    for (state, fill, border) in [
        (&mut w.noninteractive, p.surface, p.border),
        (&mut w.inactive, p.surface, p.border_strong),
        (&mut w.hovered, p.sunken, p.border_strong),
        (&mut w.active, p.tint, p.accent),
        (&mut w.open, p.sunken, p.border_strong),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0, border);
        state.fg_stroke = Stroke::new(1.0, p.text);
        state.corner_radius = radius;
        state.expansion = 0.0;
    }
}

pub fn apply(ctx: &Context) {
    ctx.style_mut_of(Theme::Light, |s| style(s, &LIGHT));
    ctx.style_mut_of(Theme::Dark, |s| style(s, &DARK));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contrast(a: Color32, b: Color32) -> f32 {
        let lum = |c: Color32| {
            let f = |v: u8| {
                let v = f32::from(v) / 255.0;
                if v <= 0.03928 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * f(c.r()) + 0.7152 * f(c.g()) + 0.0722 * f(c.b())
        };
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    /// WCAG AA：正文对比度不低于 4.5
    #[test]
    fn text_contrast() {
        for p in [&LIGHT, &DARK] {
            for bg in [p.surface, p.sunken] {
                for fg in [p.text, p.muted, p.accent, p.ok, p.warn, p.bad, p.string] {
                    assert!(contrast(fg, bg) >= 4.5, "{fg:?} on {bg:?}");
                }
            }
            assert!(contrast(p.muted, p.bg) >= 4.5);
            // 图标等非文字元素要求不低于 3
            for fg in [p.muted, p.accent] {
                assert!(contrast(fg, p.rail) >= 3.0, "{fg:?} on rail");
            }
            assert!(contrast(p.accent, p.tint) >= 4.5);
            assert!(contrast(p.on_accent, p.accent) >= 4.5);
            for solid in [p.ok_solid, p.warn_solid, p.bad_solid] {
                assert!(contrast(Color32::WHITE, solid) >= 4.5, "{solid:?}");
            }
        }
    }
}
