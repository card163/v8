//! Markdown 渲染：把 agent 的回复显示为标题、列表、代码块、表格等。
//! 先用 pulldown-cmark 解析成简单的块结构，再用 egui 逐块绘制。

use super::theme::{self, palette};
use eframe::egui::{self, Frame, Margin, RichText, Stroke, Ui};
use ops_client::i18n::tr;
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Style {
    bold: bool,
    italic: bool,
    strike: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Inline {
    Text(String, Style),
    Code(String),
    Link { text: String, url: String },
    Break,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Paragraph(Vec<Inline>),
    Heading(u8, Vec<Inline>),
    Code {
        lang: String,
        text: String,
    },
    Quote(Vec<Block>),
    List {
        start: Option<u64>,
        items: Vec<Vec<Block>>,
    },
    Rule,
    Table {
        head: Vec<Vec<Inline>>,
        rows: Vec<Vec<Vec<Inline>>>,
    },
}

enum Container {
    Root(Vec<Block>),
    Quote(Vec<Block>),
    Item(Vec<Block>),
    List(Option<u64>, Vec<Vec<Block>>),
}

#[derive(Default)]
struct TableState {
    head: Vec<Vec<Inline>>,
    rows: Vec<Vec<Vec<Inline>>>,
    row: Vec<Vec<Inline>>,
}

struct Builder {
    stack: Vec<Container>,
    inlines: Vec<Inline>,
    style: Style,
    link: Option<String>,
    code: Option<(String, String)>,
    table: Option<TableState>,
}

impl Builder {
    fn push_block(&mut self, block: Block) {
        if let Some(Container::Root(v) | Container::Quote(v) | Container::Item(v)) =
            self.stack.last_mut()
        {
            v.push(block);
        }
    }

    /// 没有段落标记的文字（紧凑列表项等）在块结束时补成段落
    fn flush_paragraph(&mut self) {
        if !self.inlines.is_empty() {
            let inlines = std::mem::take(&mut self.inlines);
            self.push_block(Block::Paragraph(inlines));
        }
    }

    fn text(&mut self, text: &str) {
        if let Some((_, code)) = &mut self.code {
            code.push_str(text);
        } else if let Some(url) = &self.link {
            self.inlines.push(Inline::Link {
                text: text.to_string(),
                url: url.clone(),
            });
        } else {
            self.inlines
                .push(Inline::Text(text.to_string(), self.style));
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph | Tag::Heading { .. } => {}
            Tag::BlockQuote(_) => {
                self.flush_paragraph();
                self.stack.push(Container::Quote(Vec::new()));
            }
            Tag::CodeBlock(kind) => {
                self.flush_paragraph();
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => l.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
            }
            Tag::List(start) => {
                self.flush_paragraph();
                self.stack.push(Container::List(start, Vec::new()));
            }
            Tag::Item => self.stack.push(Container::Item(Vec::new())),
            Tag::Emphasis => self.style.italic = true,
            Tag::Strong => self.style.bold = true,
            Tag::Strikethrough => self.style.strike = true,
            Tag::Link { dest_url, .. } => self.link = Some(dest_url.to_string()),
            Tag::Table(_) => {
                self.flush_paragraph();
                self.table = Some(TableState::default());
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush_paragraph(),
            TagEnd::Heading(level) => {
                let inlines = std::mem::take(&mut self.inlines);
                self.push_block(Block::Heading(heading(level), inlines));
            }
            TagEnd::BlockQuote(_) => {
                self.flush_paragraph();
                if let Some(Container::Quote(blocks)) = self.stack.pop() {
                    self.push_block(Block::Quote(blocks));
                }
            }
            TagEnd::CodeBlock => {
                if let Some((lang, text)) = self.code.take() {
                    let text = text.trim_end_matches('\n').to_string();
                    self.push_block(Block::Code { lang, text });
                }
            }
            TagEnd::Item => {
                self.flush_paragraph();
                if let Some(Container::Item(blocks)) = self.stack.pop() {
                    if let Some(Container::List(_, items)) = self.stack.last_mut() {
                        items.push(blocks);
                    }
                }
            }
            TagEnd::List(_) => {
                if let Some(Container::List(start, items)) = self.stack.pop() {
                    self.push_block(Block::List { start, items });
                }
            }
            TagEnd::Emphasis => self.style.italic = false,
            TagEnd::Strong => self.style.bold = false,
            TagEnd::Strikethrough => self.style.strike = false,
            TagEnd::Link => self.link = None,
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.inlines);
                if let Some(t) = &mut self.table {
                    t.row.push(cell);
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = &mut self.table {
                    t.head = std::mem::take(&mut t.row);
                }
            }
            TagEnd::TableRow => {
                if let Some(t) = &mut self.table {
                    let row = std::mem::take(&mut t.row);
                    t.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.push_block(Block::Table {
                        head: t.head,
                        rows: t.rows,
                    });
                }
            }
            _ => {}
        }
    }
}

fn heading(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

pub fn parse(source: &str) -> Vec<Block> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut b = Builder {
        stack: vec![Container::Root(Vec::new())],
        inlines: Vec::new(),
        style: Style::default(),
        link: None,
        code: None,
        table: None,
    };
    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(tag) => b.start(tag),
            Event::End(tag) => b.end(tag),
            Event::Text(t) | Event::Html(t) | Event::InlineHtml(t) => b.text(&t),
            Event::Code(t) => b.inlines.push(Inline::Code(t.to_string())),
            Event::SoftBreak => b.text(" "),
            Event::HardBreak => b.inlines.push(Inline::Break),
            Event::Rule => {
                b.flush_paragraph();
                b.push_block(Block::Rule);
            }
            Event::TaskListMarker(done) => b.text(if done { "☑ " } else { "☐ " }),
            _ => {}
        }
    }
    b.flush_paragraph();
    match b.stack.into_iter().next() {
        Some(Container::Root(blocks)) => blocks,
        _ => Vec::new(),
    }
}

pub fn show(ui: &mut Ui, source: &str) {
    let blocks = parse(source);
    blocks_ui(ui, &blocks, 0);
}

fn blocks_ui(ui: &mut Ui, blocks: &[Block], salt: usize) {
    for (i, block) in blocks.iter().enumerate() {
        if i > 0 {
            ui.add_space(6.0);
        }
        ui.push_id((salt, i), |ui| block_ui(ui, block, salt * 31 + i + 1));
    }
}

fn base_size(ui: &Ui) -> f32 {
    egui::TextStyle::Body.resolve(ui.style()).size
}

fn block_ui(ui: &mut Ui, block: &Block, salt: usize) {
    let p = palette(ui);
    let size = base_size(ui);
    match block {
        Block::Paragraph(inlines) => text_ui(ui, inlines, size, false),
        Block::Heading(level, inlines) => {
            let size = match level {
                1 => size * 1.45,
                2 => size * 1.25,
                3 => size * 1.1,
                _ => size,
            };
            text_ui(ui, inlines, size, true);
        }
        Block::Code { lang, text } => {
            Frame::new()
                .fill(p.sunken)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(theme::R_CONTROL)
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        if !lang.is_empty() {
                            ui.label(RichText::new(lang).small().color(p.muted));
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button(tr("复制")).clicked() {
                                ui.ctx().copy_text(text.clone());
                            }
                        });
                    });
                    egui::ScrollArea::horizontal()
                        .id_salt(("code", salt))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(RichText::new(text).monospace())
                                    .wrap_mode(egui::TextWrapMode::Extend)
                                    .selectable(true),
                            );
                        });
                });
        }
        Block::Quote(blocks) => {
            let frame = Frame::new()
                .inner_margin(Margin {
                    left: 12,
                    ..Margin::ZERO
                })
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    blocks_ui(ui, blocks, salt);
                });
            let r = frame.response.rect;
            ui.painter().rect_filled(
                egui::Rect::from_min_size(r.min, egui::vec2(3.0, r.height())),
                1.5,
                p.border_strong,
            );
        }
        Block::List { start, items } => {
            for (n, item) in items.iter().enumerate() {
                let marker = match start {
                    Some(s) => format!("{}.", s + n as u64),
                    None => "•".to_string(),
                };
                ui.horizontal_top(|ui| {
                    ui.add_space(6.0);
                    ui.label(RichText::new(marker).color(p.muted));
                    ui.vertical(|ui| blocks_ui(ui, item, salt * 7 + n));
                });
            }
        }
        Block::Rule => {
            ui.separator();
        }
        Block::Table { head, rows } => table_ui(ui, head, rows, size, salt),
    }
}

/// 一段文字排成一个整体，宽度不够自动换行；含链接时改用可点击的逐段排版
fn text_ui(ui: &mut Ui, inlines: &[Inline], size: f32, bold_all: bool) {
    if inlines.iter().any(|i| matches!(i, Inline::Link { .. })) {
        inlines_ui(ui, inlines, size, bold_all);
    } else {
        let job = layout(ui, inlines, size, bold_all);
        ui.add(egui::Label::new(job).wrap().selectable(true));
    }
}

/// 把行内元素合成一个带格式的文本布局
fn layout(ui: &Ui, inlines: &[Inline], size: f32, bold_all: bool) -> egui::text::LayoutJob {
    use egui::text::{LayoutJob, TextFormat};
    let p = palette(ui);
    let color = ui.visuals().text_color();
    let mut job = LayoutJob::default();
    // 统一行高并让不同字体垂直居中，行内代码与正文不会错位
    let line_height = Some(size * 1.5);
    for inline in inlines {
        let (text, mut format) = match inline {
            Inline::Text(text, style) => (
                text.as_str(),
                TextFormat {
                    font_id: if style.bold || bold_all {
                        theme::bold(size)
                    } else {
                        egui::FontId::proportional(size)
                    },
                    color,
                    italics: style.italic,
                    strikethrough: if style.strike {
                        Stroke::new(1.0, color)
                    } else {
                        Stroke::NONE
                    },
                    ..TextFormat::default()
                },
            ),
            Inline::Code(code) => (
                code.as_str(),
                TextFormat {
                    font_id: egui::FontId::monospace(size * 0.92),
                    color,
                    background: p.sunken,
                    ..TextFormat::default()
                },
            ),
            // 表格单元格里的链接：显示为链接样式，不可点击
            Inline::Link { text, .. } => (
                text.as_str(),
                TextFormat {
                    font_id: egui::FontId::proportional(size),
                    color: p.accent,
                    underline: Stroke::new(1.0, p.accent),
                    ..TextFormat::default()
                },
            ),
            Inline::Break => ("\n", TextFormat::default()),
        };
        format.line_height = line_height;
        format.valign = egui::Align::Center;
        job.append(text, 0.0, format);
    }
    job
}

/// 表格：有边框的圆角卡片，表头带底色，行之间有分隔线；每格有内边距。
/// 先按内容算出各列宽度（放不下时按比例收窄、格内换行），再按各格实际高度定行高。
fn table_ui(ui: &mut Ui, head: &[Vec<Inline>], rows: &[Vec<Vec<Inline>>], size: f32, _salt: usize) {
    use egui::text::LayoutJob;
    const PAD_X: f32 = 12.0;
    const PAD_Y: f32 = 7.0;
    const MIN: f32 = 96.0;
    let p = palette(ui);
    let cols = head.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if cols == 0 {
        return;
    }
    let mut cells: Vec<Vec<LayoutJob>> = Vec::new();
    cells.push(head.iter().map(|c| layout(ui, c, size, true)).collect());
    for row in rows {
        cells.push(row.iter().map(|c| layout(ui, c, size, false)).collect());
    }
    for row in &mut cells {
        row.resize_with(cols, LayoutJob::default);
    }
    // 各列的自然宽度（单行显示所需）
    let mut natural = vec![MIN.min(48.0); cols];
    for row in &cells {
        for (i, job) in row.iter().enumerate() {
            let width = ui.painter().layout_job(job.clone()).size().x;
            natural[i] = natural[i].max(width + 2.0 * PAD_X + 2.0);
        }
    }
    let budget = ui.available_width().max(MIN * cols as f32 * 0.5);
    let total: f32 = natural.iter().sum();
    let widths: Vec<f32> = if total <= budget {
        natural
    } else {
        let mins: Vec<f32> = natural.iter().map(|n| n.min(MIN)).collect();
        let extra: f32 = natural.iter().zip(&mins).map(|(n, m)| n - m).sum();
        let room = (budget - mins.iter().sum::<f32>()).max(0.0);
        let share = if extra > 0.0 {
            (room / extra).min(1.0)
        } else {
            0.0
        };
        natural
            .iter()
            .zip(&mins)
            .map(|(n, m)| m + (n - m) * share)
            .collect()
    };
    // 各行高度：该行所有格子换行后最高的一个
    let heights: Vec<f32> = cells
        .iter()
        .map(|row| {
            let tallest = row
                .iter()
                .enumerate()
                .map(|(i, job)| {
                    let mut job = job.clone();
                    job.wrap.max_width = widths[i] - 2.0 * PAD_X;
                    ui.painter().layout_job(job).size().y
                })
                .fold(0.0f32, f32::max);
            tallest + 2.0 * PAD_Y
        })
        .collect();
    let size_all = egui::vec2(widths.iter().sum(), heights.iter().sum());
    let (rect, _) = ui.allocate_exact_size(size_all, egui::Sense::hover());
    let radius = egui::CornerRadius::same(theme::R_CONTROL);
    let painter = ui.painter();
    painter.rect_filled(rect, radius, p.surface);
    // 表头底色（只圆上面两个角）
    let head_rect = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), heights[0]));
    painter.rect_filled(
        head_rect,
        egui::CornerRadius {
            nw: theme::R_CONTROL,
            ne: theme::R_CONTROL,
            sw: 0,
            se: 0,
        },
        p.sunken,
    );
    let mut y = rect.top();
    for (r, h) in heights.iter().enumerate() {
        if r > 0 {
            painter.hline(
                rect.x_range(),
                y,
                Stroke::new(1.0, if r == 1 { p.border_strong } else { p.border }),
            );
        }
        y += h;
    }
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, p.border_strong),
        egui::StrokeKind::Inside,
    );
    // 文字放进各自的格子（仍可选择、复制）
    let mut y = rect.top();
    for (r, row) in cells.into_iter().enumerate() {
        let mut x = rect.left();
        for (i, job) in row.into_iter().enumerate() {
            let cell = egui::Rect::from_min_size(
                egui::pos2(x + PAD_X, y + PAD_Y),
                egui::vec2(widths[i] - 2.0 * PAD_X, heights[r] - 2.0 * PAD_Y),
            );
            ui.put(cell, egui::Label::new(job).wrap().selectable(true));
            x += widths[i];
        }
        y += heights[r];
    }
}

/// 一行内的文字、代码与链接；超出宽度自动换行
fn inlines_ui(ui: &mut Ui, inlines: &[Inline], size: f32, bold_all: bool) {
    let p = palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for inline in inlines {
            match inline {
                Inline::Text(text, style) => {
                    let mut t = RichText::new(text);
                    t = if style.bold || bold_all {
                        t.font(theme::bold(size))
                    } else {
                        t.size(size)
                    };
                    if style.italic {
                        t = t.italics();
                    }
                    if style.strike {
                        t = t.strikethrough();
                    }
                    ui.label(t);
                }
                Inline::Code(code) => {
                    ui.label(
                        RichText::new(format!(" {code} "))
                            .monospace()
                            .size(size * 0.92)
                            .background_color(p.sunken),
                    );
                }
                Inline::Link { text, url } => {
                    ui.hyperlink_to(RichText::new(text).size(size), url);
                }
                Inline::Break => ui.end_row(),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(inlines: &[Inline]) -> String {
        inlines
            .iter()
            .map(|i| match i {
                Inline::Text(t, _) | Inline::Code(t) => t.clone(),
                Inline::Link { text, .. } => text.clone(),
                Inline::Break => "\n".into(),
            })
            .collect()
    }

    #[test]
    fn headings_paragraphs_and_styles() {
        let blocks = parse("# Title\n\nHello **bold** and `code` and [site](https://x.y).\n");
        assert!(matches!(&blocks[0], Block::Heading(1, i) if text(i) == "Title"));
        let Block::Paragraph(inl) = &blocks[1] else {
            panic!()
        };
        assert!(inl
            .iter()
            .any(|i| matches!(i, Inline::Text(t, s) if t == "bold" && s.bold)));
        assert!(inl
            .iter()
            .any(|i| matches!(i, Inline::Code(c) if c == "code")));
        assert!(inl
            .iter()
            .any(|i| matches!(i, Inline::Link { url, .. } if url == "https://x.y")));
    }

    #[test]
    fn code_blocks_lists_and_quotes() {
        let blocks = parse("```bash\nls -la\necho hi\n```\n\n1. one\n2. two\n   - nested\n\n- a\n- b\n\n> quote\n\n---\n");
        assert_eq!(
            blocks[0],
            Block::Code {
                lang: "bash".into(),
                text: "ls -la\necho hi".into()
            }
        );
        let Block::List { start, items } = &blocks[1] else {
            panic!("{blocks:?}")
        };
        assert_eq!((*start, items.len()), (Some(1), 2));
        // 第二项里嵌套了一个无序列表
        assert!(items[1]
            .iter()
            .any(|b| matches!(b, Block::List { start: None, .. })));
        assert!(matches!(&blocks[2], Block::List { start: None, items } if items.len() == 2));
        assert!(matches!(&blocks[3], Block::Quote(q) if matches!(&q[0], Block::Paragraph(_))));
        assert_eq!(blocks[4], Block::Rule);
    }

    #[test]
    fn tables_and_tasks() {
        let blocks =
            parse("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\n- [x] done\n- [ ] todo\n");
        let Block::Table { head, rows } = &blocks[0] else {
            panic!("{blocks:?}")
        };
        assert_eq!((head.len(), rows.len()), (2, 2));
        assert_eq!(text(&rows[1][1]), "4");
        let Block::List { items, .. } = &blocks[1] else {
            panic!()
        };
        let Block::Paragraph(first) = &items[0][0] else {
            panic!()
        };
        assert!(text(first).starts_with('☑'));
    }

    /// 在 900×700 的界面里排版，返回内容占用的大小
    fn laid_out(source: &str) -> egui::Vec2 {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx, ops_client::i18n::Lang::Hans);
        let mut size = egui::Vec2::ZERO;
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let used = ui.scope(|ui| show(ui, source));
                    size = used.response.rect.size();
                });
            });
            // 测试里不上传纹理
            output.textures_delta.clear();
        }
        size
    }

    #[test]
    fn tables_keep_a_sensible_shape() {
        let table = "| 组件 | 说明 |\n|---|---|\n| Nginx (80/443) | 反向代理和静态站点 |\n| api-86.dwj.la | 代理到本机 8787 |\n| admin-86.dwj.la | 的静态文件在 /www/wwwroot/admin-86.dwj.la，同时也代理到后端 |\n";
        let size = laid_out(table);
        // 4 行表格，不应被压成窄窄的一长条
        assert!(size.y < 200.0, "table too tall: {size:?}");
        assert!(size.x <= 900.0, "table too wide: {size:?}");
        let narrow = laid_out("| a | b |\n|---|---|\n| 1 | 2 |\n");
        assert!(narrow.y < 110.0, "{narrow:?}");
        // 带代码、数字与说明的表格：宽度不超出，每行高度合理（单行约 40 像素）
        let db = "| 库名 | 大小 | 表数 | 说明 |\n|---|---|---|---|\n| `nf-shop` | 0.89 MB | 23 | 业务库，已在备份范围内 |\n| `mysql` | 2.67 MB | 38 | 系统库，存用户和权限 |\n| `information_schema`、`performance_schema`、`sys` | 约 0 | — | 系统自带的虚拟库，不需要备份 |\n";
        let size = laid_out(db);
        assert!(
            size.x <= 900.0 && size.y > 120.0 && size.y < 220.0,
            "{size:?}"
        );
    }

    #[test]
    fn unfinished_streaming_text_does_not_panic() {
        for partial in [
            "```bash\nls",
            "| a | b |\n|--",
            "**bold",
            "- ",
            "> ",
            "[x](",
            "",
        ] {
            let _ = parse(partial);
        }
    }
}
