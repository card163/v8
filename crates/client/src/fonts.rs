//! egui 内置字体不含中日韩文字，启动与切换语言时加载系统字体。

use crate::ui::theme;
use eframe::egui::{Context, FontData, FontDefinitions, FontFamily};
use ops_client::i18n::Lang;
use std::sync::Arc;

/// (路径, 字体集合中的序号)
type Face = (&'static str, u32);

const REGULAR: &[Face] = &[
    // macOS
    ("/System/Library/Fonts/PingFang.ttc", 0),
    ("/System/Library/Fonts/Hiragino Sans GB.ttc", 0),
    ("/System/Library/Fonts/STHeiti Light.ttc", 1),
    ("/System/Library/Fonts/Supplemental/Arial Unicode.ttf", 0),
    // Windows
    ("C:\\Windows\\Fonts\\msyh.ttc", 0),
    ("C:\\Windows\\Fonts\\msyh.ttf", 0),
    ("C:\\Windows\\Fonts\\simhei.ttf", 0),
    ("C:\\Windows\\Fonts\\simsun.ttc", 0),
    // Linux（开发调试用）
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 2),
];

const BOLD: &[Face] = &[
    ("/System/Library/Fonts/Hiragino Sans GB.ttc", 2),
    ("/System/Library/Fonts/STHeiti Medium.ttc", 1),
    ("C:\\Windows\\Fonts\\msyhbd.ttc", 0),
    ("C:\\Windows\\Fonts\\simhei.ttf", 0),
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc", 2),
];

/// 繁体中文、日文优先使用各自地区字形的字体
const HANT: &[Face] = &[("C:\\Windows\\Fonts\\msjh.ttc", 0)];
const JAPANESE: &[Face] = &[
    ("C:\\Windows\\Fonts\\YuGothM.ttc", 0),
    ("C:\\Windows\\Fonts\\meiryo.ttc", 0),
    ("C:\\Windows\\Fonts\\msgothic.ttc", 0),
];
/// 中文字体不含谚文，任何语言下都作为后备（语言列表中的“한국어”也需要）
const KOREAN: &[Face] = &[
    ("/System/Library/Fonts/AppleSDGothicNeo.ttc", 0),
    ("C:\\Windows\\Fonts\\malgun.ttf", 0),
    ("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc", 1),
];

/// 部分中文字体基线偏高，按字号向下微调
#[derive(Clone, Copy)]
enum Align {
    /// 界面文字：墨迹在按钮内垂直居中
    Interface,
    /// 等宽字体的后备：与西文等宽字体对齐基线
    Monospace,
}

fn offset(path: &str, align: Align) -> f32 {
    match align {
        // 数值由按钮内汉字墨迹位置实测得出
        Align::Interface if path.contains("Hiragino") => 0.24,
        _ if path.contains("Hiragino") || path.contains("STHeiti") => 0.13,
        _ => 0.0,
    }
}

fn load(faces: &[Face], align: Align) -> Option<FontData> {
    faces.iter().find_map(|(path, index)| {
        let mut data = FontData::from_owned(std::fs::read(path).ok()?);
        data.index = *index;
        data.tweak.y_offset_factor = offset(path, align);
        Some(data)
    })
}

pub fn install(ctx: &Context, lang: Lang) {
    let mut fonts = FontDefinitions::default();
    let mut proportional = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    if let Some(data) = load(REGULAR, Align::Interface) {
        fonts.font_data.insert("cjk".into(), Arc::new(data));
        // 界面文字整体使用中文字体，避免中英文混排时基线错位；等宽字体仅将其作为后备
        proportional.insert(0, "cjk".into());
        if let Some(mono) = load(REGULAR, Align::Monospace) {
            fonts.font_data.insert("cjk-mono".into(), Arc::new(mono));
            fonts
                .families
                .entry(FontFamily::Monospace)
                .or_default()
                .push("cjk-mono".into());
        }
    } else {
        eprintln!("未找到可用的中文字体，界面中文可能无法显示");
    }
    // 当前语言的地区字体放在最前，其余作为缺字时的后备
    let preferred = match lang {
        Lang::Hant => load(HANT, Align::Interface),
        Lang::Ja => load(JAPANESE, Align::Interface),
        _ => None,
    };
    if let Some(data) = preferred {
        fonts.font_data.insert("cjk-local".into(), Arc::new(data));
        proportional.insert(0, "cjk-local".into());
    }
    if let Some(data) = load(KOREAN, Align::Interface) {
        fonts.font_data.insert("cjk-korean".into(), Arc::new(data));
        let after = proportional
            .iter()
            .rposition(|n| n.starts_with("cjk"))
            .map_or(0, |i| i + 1);
        proportional.insert(after, "cjk-korean".into());
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .push("cjk-korean".into());
    }
    fonts
        .families
        .insert(FontFamily::Proportional, proportional.clone());
    // 找不到粗体时退回常规字体，字族本身必须存在
    let mut bold = proportional;
    if let Some(data) = load(BOLD, Align::Interface) {
        fonts.font_data.insert("cjk-bold".into(), Arc::new(data));
        // 地区字体保持在最前，避免标题与正文字形不一致
        let at = usize::from(bold.first().is_some_and(|n| n == "cjk-local"));
        bold.insert(at, "cjk-bold".into());
    }
    fonts
        .families
        .insert(FontFamily::Name(theme::BOLD.into()), bold);
    ctx.set_fonts(fonts);
    theme::apply(ctx);
}
