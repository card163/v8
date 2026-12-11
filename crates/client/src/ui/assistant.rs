//! AI 助手页：与 ACP agent 对话，agent 通过 V8 在当前服务器上执行命令、读写文件。

use super::theme::{self, palette};
use super::widgets::{self, Tone};
use crate::app::Session;
use crate::assistant::{Item, Status};
use eframe::egui::{self, Frame, Margin, RichText, Stroke, Ui};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::FEATURE_EXEC;

fn open_settings(s: &mut Session) {
    s.views.settings.tab = super::settings::Tab::Agents;
    s.views.settings.show_window();
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    if s.topology_view.open {
        super::topology::page(s, ui);
        return;
    }
    let p = palette(ui);
    let status = s.assistant.status;
    // 页头：下方一条通栏分割线，右侧历史栏的竖线从这里连到底部状态栏
    egui::Panel::top("assistant_top")
        .frame(Frame::new().fill(p.surface).inner_margin(Margin {
            left: 24,
            right: 24,
            top: 18,
            bottom: 8,
        }))
        .show(ui, |ui| {
            widgets::header(ui, tr("AI 助手"), |ui| {
                if widgets::button(ui, tr("设置")) {
                    open_settings(s);
                }
                if widgets::button(ui, tr("拓扑")) {
                    s.topology_view.toggle();
                }
                if widgets::button(ui, tr("历史")) {
                    s.assistant.history_open = !s.assistant.history_open;
                }
                let started = !s.assistant.items.is_empty() || status != Status::Idle;
                if started && widgets::button(ui, tr("新对话")) {
                    s.assistant_new_chat();
                }
                agent_picker(s, ui);
            });
        });
    let body = Frame::new().fill(p.surface).inner_margin(Margin {
        left: 24,
        right: 24,
        top: 12,
        bottom: 6,
    });
    if s.assistant.agents.is_empty() {
        egui::CentralPanel::default().frame(body).show(ui, |ui| {
            if widgets::empty(
                ui,
                tr("还没有 AI 助手"),
                tr("注册一个支持 ACP 的 agent（如 Claude Code、Codex）后，就可以让它帮你排查和处理这台服务器。"),
                Some(tr("添加 Agent")),
            ) {
                open_settings(s);
            }
        });
        return;
    }
    s.assistant_ensure_started();
    history_panel(s, ui);
    egui::CentralPanel::default().frame(body).show(ui, |ui| {
        if !s.client.supports(FEATURE_EXEC) {
            widgets::status(
                ui,
                Tone::Warn,
                tr("这台服务器没有开启命令执行（旧版本，或配置了 allow_exec = false），助手无法操作服务器。"),
            );
            ui.add_space(4.0);
        }
        input_bar(s, ui);
        transcript(s, ui);
        image_viewer(s, ui);
    });
}

fn agent_picker(s: &mut Session, ui: &mut Ui) {
    let name = s
        .assistant
        .current()
        .map_or_else(String::new, |a| a.name.clone());
    let mut chosen = None;
    egui::ComboBox::from_id_salt("assistant_agent")
        .selected_text(name)
        .width(170.0)
        .show_ui(ui, |ui| {
            for a in &s.assistant.agents {
                let on = s.assistant.selected.as_deref() == Some(a.id.as_str());
                if ui.selectable_label(on, &a.name).clicked() && !on {
                    chosen = Some(a.id.clone());
                }
            }
        });
    // 切换 agent 等同开始新对话：结束当前会话，下一帧用新的 agent 启动
    if let Some(id) = chosen {
        s.assistant_new_chat();
        s.assistant.selected = Some(id);
    }
    let (tone, text) = match s.assistant.status {
        Status::Idle => (Tone::Idle, tr("未启动")),
        Status::Starting => (Tone::Warn, tr("启动中")),
        Status::Ready => (Tone::Ok, tr("就绪")),
        Status::Busy => (Tone::Warn, tr("处理中")),
    };
    widgets::chip(ui, tone, text);
}

fn input_bar(s: &mut Session, ui: &mut Ui) {
    let p = palette(ui);
    egui::Panel::bottom("assistant_input")
        .resizable(false)
        .show_separator_line(false)
        .frame(Frame::new().fill(p.surface).inner_margin(Margin {
            top: 8,
            bottom: 4,
            ..Margin::ZERO
        }))
        .show(ui, |ui| {
            approvals(s, ui);
            slash_menu(s, ui);
            composer(s, ui);
            options_row(s, ui);
        });
}

const EDIT_ID: &str = "assistant_edit";

/// 输入框：像 Claude Code 一样，底部左侧“＋”，右侧发送；Enter 发送，Shift+Enter 换行
fn composer(s: &mut Session, ui: &mut Ui) {
    let p = palette(ui);
    let id = egui::Id::NULL.with(EDIT_ID);
    let focused = ui.memory(|m| m.has_focus(id));
    let busy = s.assistant.status == Status::Busy;
    let mut send = false;
    let mut stop = false;
    attach_from_clipboard_and_drops(s, ui, focused);
    if focused {
        ui.input_mut(|i| {
            let shift = i.modifiers.shift;
            if (!shift && i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
                || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter)
            {
                send = true;
            }
            if busy && i.consume_key(egui::Modifiers::NONE, egui::Key::Escape) {
                stop = true;
            }
        });
        history_keys(s, ui);
        // 输入框为空时，Tab 填入 agent 预测的下一条提示词
        if s.assistant.input.is_empty()
            && s.assistant.suggestion.is_some()
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab))
        {
            let tip = s.assistant.suggestion.take().unwrap_or_default();
            set_input(ui, s, tip);
        }
    }
    let border = if focused { p.accent } else { p.border_strong };
    let mut picked = None;
    let mut new_chat = false;
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(16)
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            attachment_chips(s, ui);
            egui::ScrollArea::vertical()
                .id_salt("assistant_edit_scroll")
                .max_height(200.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let hint = match &s.assistant.suggestion {
                        Some(tip) => tip.clone(),
                        None => tr("给 AI 助手发消息，输入 / 查看命令").to_string(),
                    };
                    ui.add(
                        egui::TextEdit::multiline(&mut s.assistant.input)
                            .id(id)
                            // Tab 不切换焦点（采用建议时由我们处理）
                            .lock_focus(true)
                            .frame(egui::Frame::NONE)
                            .hint_text(hint)
                            .desired_rows(2)
                            .desired_width(f32::INFINITY),
                    );
                });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let plus = round_button(ui, 28.0, false);
                egui::Popup::menu(&plus).show(|ui| {
                    ui.set_min_width(150.0);
                    if widgets::button(ui, tr("添加图片或文件…")) {
                        picked = rfd::FileDialog::new().pick_files();
                        ui.close();
                    }
                    if widgets::button(ui, tr("新对话")) {
                        new_chat = true;
                        ui.close();
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let has_input =
                        !s.assistant.input.trim().is_empty() || !s.assistant.attachments.is_empty();
                    let tip = s.assistant.input.is_empty() && s.assistant.suggestion.is_some();
                    if busy {
                        if send_button(ui, true, true) {
                            stop = true;
                        }
                    } else if send_button(ui, has_input, false) {
                        send = true;
                    }
                    if tip && !busy {
                        widgets::muted(ui, tr("Tab 采用建议"));
                    }
                });
            });
        });
    if let Some(files) = picked {
        for f in files {
            s.assistant_attach(&f);
        }
    }
    if new_chat {
        s.assistant_new_chat();
        s.assistant_ensure_started();
    }
    if stop {
        s.assistant_cancel();
    }
    let has_input = !s.assistant.input.trim().is_empty() || !s.assistant.attachments.is_empty();
    if send && has_input && !busy {
        let text = std::mem::take(&mut s.assistant.input);
        s.assistant_send(text);
        ui.memory_mut(|m| m.request_focus(id));
    }
}

/// 以程序方式改写输入框：保持焦点，光标放到文字末尾
fn set_input(ui: &Ui, s: &mut Session, text: String) {
    use egui::text::{CCursor, CCursorRange};
    let id = egui::Id::NULL.with(EDIT_ID);
    let end = text.chars().count();
    s.assistant.input = text;
    let ctx = ui.ctx();
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    state
        .cursor
        .set_char_range(Some(CCursorRange::one(CCursor::new(end))));
    state.store(ctx, id);
    ui.memory_mut(|m| m.request_focus(id));
}

/// 这一帧的粘贴事件：是否有粘贴，以及其中的图片。
/// egui-winit 在 Cmd/Ctrl+V 时不再发送 V 键事件，而是直接给出
/// `Paste`（文字）或 `PasteImage`（剪贴板里只有图片）。
fn paste_events(events: &[egui::Event]) -> (bool, Option<std::sync::Arc<egui::ColorImage>>) {
    let mut any = false;
    let mut image = None;
    for e in events {
        match e {
            egui::Event::Paste(_) => any = true,
            egui::Event::PasteImage(img) => {
                any = true;
                image = Some(img.clone());
            }
            _ => {}
        }
    }
    (any, image)
}

/// 粘贴时把剪贴板里的文件或图片加为附件，并把拖放到窗口的文件加为附件
fn attach_from_clipboard_and_drops(s: &mut Session, ui: &mut Ui, focused: bool) {
    if focused {
        let (pasted, image) = ui.input(|i| paste_events(&i.events));
        if pasted {
            // 复制的文件优先；否则用粘贴事件里的图片
            let handled = s.assistant_paste_files()
                || match &image {
                    Some(img) => {
                        s.assistant_attach_image(img);
                        true
                    }
                    None => false,
                };
            if handled {
                // 不再把剪贴板里附带的文字（如文件名）粘贴进输入框
                ui.input_mut(|i| {
                    i.events.retain(|e| {
                        !matches!(e, egui::Event::Paste(_) | egui::Event::PasteImage(_))
                    })
                });
            }
        }
    }
    let dropped: Vec<std::path::PathBuf> = ui.input(|i| {
        i.raw
            .dropped_files
            .iter()
            .map(|f| f.path().to_path_buf())
            .collect()
    });
    for path in dropped {
        s.assistant_attach(&path);
    }
}

/// ↑ ↓ 翻看发过的消息
fn history_keys(s: &mut Session, ui: &mut Ui) {
    let a = &mut s.assistant;
    if a.history.is_empty() {
        return;
    }
    let browsing = a.history_pos.is_some();
    if a.input.is_empty() || browsing {
        let up = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp));
        let down = browsing
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown));
        if up {
            let pos = match a.history_pos {
                Some(0) => 0,
                Some(n) => n - 1,
                None => a.history.len() - 1,
            };
            a.history_pos = Some(pos);
            let text = a.history[pos].clone();
            set_input(ui, s, text);
        } else if down {
            match a.history_pos {
                Some(n) if n + 1 < a.history.len() => {
                    a.history_pos = Some(n + 1);
                    let text = a.history[n + 1].clone();
                    set_input(ui, s, text);
                }
                _ => {
                    a.history_pos = None;
                    a.input.clear();
                }
            }
        }
    }
}

/// 输入框上方的附件：图片显示缩略图（点击看大图，右上角 ✕ 移除），文本文件显示文件名
fn attachment_chips(s: &mut Session, ui: &mut Ui) {
    if s.assistant.attachments.is_empty() {
        return;
    }
    let mut remove = None;
    let mut view = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
        for (i, att) in s.assistant.attachments.iter().enumerate() {
            match &att.preview {
                Some(preview) => {
                    let (open, close) = thumbnail(ui, preview, 64.0, true, &att.name);
                    if open {
                        view = Some((att.name.clone(), preview.clone()));
                    }
                    if close {
                        remove = Some(i);
                    }
                }
                None => {
                    if ui
                        .small_button(format!("📄 {}  ✕", att.name))
                        .on_hover_text(tr("移除"))
                        .clicked()
                    {
                        remove = Some(i);
                    }
                }
            }
        }
    });
    if let Some(i) = remove {
        s.assistant.attachments.remove(i);
    }
    if view.is_some() {
        s.assistant.viewing = view;
    }
    ui.add_space(4.0);
}

/// 缩略图：在 `side` 见方的格子里等比显示，点击打开大图。`removable` 时右上角有 ✕。
/// 返回 (点击了图片, 点击了移除)
fn thumbnail(
    ui: &mut Ui,
    preview: &crate::assistant::Preview,
    side: f32,
    removable: bool,
    name: &str,
) -> (bool, bool) {
    let p = palette(ui);
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(side), egui::Sense::click());
    ui.painter().rect_filled(rect, theme::R_CONTROL, p.sunken);
    let [w, h] = preview.size;
    let scale = (side / w.max(h) as f32).min(1.0);
    let fitted = egui::vec2(w as f32 * scale, h as f32 * scale);
    let image_rect = egui::Rect::from_center_size(rect.center(), fitted);
    let sized = egui::load::SizedTexture::new(preview.texture.id(), fitted);
    egui::Image::from_texture(sized)
        .corner_radius(theme::R_CONTROL)
        .paint_at(ui, image_rect);
    ui.painter().rect_stroke(
        rect,
        theme::R_CONTROL,
        Stroke::new(
            1.0,
            if response.hovered() {
                p.accent
            } else {
                p.border
            },
        ),
        egui::StrokeKind::Inside,
    );
    let open = response
        .on_hover_text(format!("{name}\n{}", tr("点击查看大图")))
        .clicked();
    let mut close = false;
    if removable {
        let size = 18.0;
        let button = egui::Rect::from_min_size(
            rect.right_top() + egui::vec2(-size - 2.0, 2.0),
            egui::Vec2::splat(size),
        );
        let r = ui.interact(
            button,
            ui.scope_id().with(("remove", name)),
            egui::Sense::click(),
        );
        let fill = if r.hovered() {
            p.bad
        } else {
            p.text.gamma_multiply(0.75)
        };
        ui.painter()
            .circle_filled(button.center(), size / 2.0, fill);
        let c = button.center();
        let d = size * 0.2;
        let stroke = Stroke::new(1.6, p.surface);
        ui.painter()
            .line_segment([c + egui::vec2(-d, -d), c + egui::vec2(d, d)], stroke);
        ui.painter()
            .line_segment([c + egui::vec2(-d, d), c + egui::vec2(d, -d)], stroke);
        close = r.on_hover_text(tr("移除")).clicked();
    }
    (open && !close, close)
}

/// 大图查看：居中的模态框，点击空白处、按 Esc 或点“关闭”退出
fn image_viewer(s: &mut Session, ui: &mut Ui) {
    let Some((name, preview)) = s.assistant.viewing.clone() else {
        return;
    };
    let ctx = ui.ctx().clone();
    let screen = ctx.content_rect().size();
    let max = egui::vec2(screen.x * 0.8, screen.y * 0.78);
    let [w, h] = preview.size;
    let scale = (max.x / w as f32).min(max.y / h as f32).min(1.0);
    let shown = egui::vec2(w as f32 * scale, h as f32 * scale);
    let modal = egui::Modal::new(egui::Id::NULL.with("assistant_image_viewer")).show(&ctx, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(&name).font(theme::bold(13.5)));
            widgets::muted(ui, format!("{w}×{h}"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if widgets::button(ui, tr("关闭")) {
                    ui.close();
                }
            });
        });
        ui.add_space(6.0);
        ui.add(egui::Image::from_texture(egui::load::SizedTexture::new(
            preview.texture.id(),
            shown,
        )));
    });
    if modal.should_close() {
        s.assistant.viewing = None;
    }
}

/// 圆形按钮；`plus` 为假时画“＋”
fn round_button(ui: &mut Ui, size: f32, _filled: bool) -> egui::Response {
    let p = palette(ui);
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(size), egui::Sense::click());
    let color = if response.hovered() { p.text } else { p.muted };
    let c = rect.center();
    ui.painter()
        .circle_stroke(c, size / 2.0 - 1.0, Stroke::new(1.0, p.border_strong));
    let r = size * 0.22;
    let stroke = Stroke::new(1.6, color);
    ui.painter()
        .line_segment([c - egui::vec2(r, 0.0), c + egui::vec2(r, 0.0)], stroke);
    ui.painter()
        .line_segment([c - egui::vec2(0.0, r), c + egui::vec2(0.0, r)], stroke);
    response.on_hover_text(tr("添加附件或新对话"))
}

/// 发送（向上箭头）或停止（方块）
fn send_button(ui: &mut Ui, enabled: bool, stop: bool) -> bool {
    let p = palette(ui);
    let size = 30.0;
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(size), sense);
    let fill = if enabled {
        p.accent
    } else {
        p.accent.gamma_multiply(0.35)
    };
    let fill = if response.hovered() && enabled {
        fill.gamma_multiply(0.9)
    } else {
        fill
    };
    let c = rect.center();
    ui.painter().circle_filled(c, size / 2.0, fill);
    let white = p.on_accent;
    if stop {
        let half = size * 0.17;
        ui.painter().rect_filled(
            egui::Rect::from_center_size(c, egui::Vec2::splat(half * 2.0)),
            2.0,
            white,
        );
    } else {
        let stroke = Stroke::new(2.0, white);
        let h = size * 0.2;
        ui.painter()
            .line_segment([c + egui::vec2(0.0, h), c - egui::vec2(0.0, h)], stroke);
        ui.painter().line_segment(
            [
                c - egui::vec2(0.0, h),
                c + egui::vec2(-h * 0.8, -h + h * 0.8),
            ],
            stroke,
        );
        ui.painter().line_segment(
            [
                c - egui::vec2(0.0, h),
                c + egui::vec2(h * 0.8, -h + h * 0.8),
            ],
            stroke,
        );
    }
    let hint = if stop {
        tr("停止（Esc）")
    } else {
        tr("发送（Enter）")
    };
    response.on_hover_text(hint).clicked()
}

/// 输入框下方：模型、思考强度、权限模式与上下文占用
fn options_row(s: &mut Session, ui: &mut Ui) {
    let p = palette(ui);
    ui.add_space(4.0);
    let mut set_config: Option<(String, String)> = None;
    let mut set_mode: Option<String> = None;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let a = &s.assistant;
        if a.config.is_empty() && a.modes.is_empty() {
            let text = match a.status {
                Status::Starting => tr("正在启动…"),
                _ => tr("发送第一条消息时启动助手"),
            };
            widgets::muted(ui, text);
        }
        // 模型在前，其余选项按 agent 给出的顺序
        let mut order: Vec<&crate::acp::ConfigOption> = a.config.iter().collect();
        order.sort_by_key(|o| o.category != "model");
        for o in order {
            let current = o
                .options
                .iter()
                .find(|c| c.id == o.current)
                .map_or(o.current.as_str(), |c| c.name.as_str());
            // 模型本身一目了然；其余选项带上名称，避免只看到 Off / On 不知所指
            let label = if o.category == "model" || o.name.is_empty() {
                current.to_string()
            } else {
                format!("{}: {}", o.name, current)
            };
            egui::ComboBox::from_id_salt(("assistant_cfg", &o.id))
                .selected_text(RichText::new(label).color(p.muted))
                .show_ui(ui, |ui| {
                    for c in &o.options {
                        let on = c.id == o.current;
                        let r = ui.selectable_label(on, &c.name);
                        let r = if c.description.is_empty() {
                            r
                        } else {
                            r.on_hover_text(&c.description)
                        };
                        if r.clicked() && !on {
                            set_config = Some((o.id.clone(), c.id.clone()));
                        }
                    }
                })
                .response
                .on_hover_text(&o.name);
        }
        if !a.modes.is_empty() {
            let current = a
                .modes
                .iter()
                .find(|m| m.id == a.mode)
                .map_or(a.mode.as_str(), |m| m.name.as_str());
            egui::ComboBox::from_id_salt("assistant_mode")
                .selected_text(RichText::new(current).color(p.muted))
                .show_ui(ui, |ui| {
                    for m in &a.modes {
                        let on = m.id == a.mode;
                        let r = ui.selectable_label(on, &m.name);
                        let r = if m.description.is_empty() {
                            r
                        } else {
                            r.on_hover_text(&m.description)
                        };
                        if r.clicked() && !on {
                            set_mode = Some(m.id.clone());
                        }
                    }
                })
                .response
                .on_hover_text(tr("权限模式"));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if let Some((used, size)) = a.usage {
                context_ring(ui, used, size);
            }
        });
    });
    if let Some((id, value)) = set_config {
        s.assistant_set_config(&id, &value);
    }
    if let Some(mode) = set_mode {
        s.assistant_set_mode(&mode);
    }
}

/// 上下文窗口占用的圆环
fn context_ring(ui: &mut Ui, used: u64, size: u64) {
    let p = palette(ui);
    let ratio = if size == 0 {
        0.0
    } else {
        (used as f32 / size as f32).clamp(0.0, 1.0)
    };
    let (rect, response) = ui.allocate_exact_size(egui::Vec2::splat(18.0), egui::Sense::hover());
    let c = rect.center();
    let radius = 7.0;
    ui.painter()
        .circle_stroke(c, radius, Stroke::new(2.0, p.border_strong));
    if ratio > 0.0 {
        let color = if ratio > 0.9 { p.bad } else { p.accent };
        let steps = ((ratio * 48.0).ceil() as usize).max(2);
        let points: Vec<egui::Pos2> = (0..=steps)
            .map(|k| {
                let a = -std::f32::consts::FRAC_PI_2
                    + ratio * std::f32::consts::TAU * k as f32 / steps as f32;
                c + egui::vec2(a.cos(), a.sin()) * radius
            })
            .collect();
        ui.painter()
            .add(egui::Shape::line(points, Stroke::new(2.0, color)));
    }
    response.on_hover_text(tf!(
        "上下文已用 {}%（{} / {} tokens）",
        (ratio * 100.0).round() as u32,
        used,
        size
    ));
}

/// 输入以 / 开头时列出 agent 的斜杠命令，点击或按 Tab 补全
fn slash_menu(s: &mut Session, ui: &mut Ui) {
    let p = palette(ui);
    let input = s.assistant.input.clone();
    let Some(prefix) = input.strip_prefix('/') else {
        return;
    };
    if prefix.contains(char::is_whitespace) || s.assistant.commands.is_empty() {
        return;
    }
    let prefix = prefix.to_lowercase();
    let matches: Vec<crate::acp::SlashCommand> = s
        .assistant
        .commands
        .iter()
        .filter(|c| c.name.to_lowercase().starts_with(&prefix))
        .take(8)
        .cloned()
        .collect();
    if matches.is_empty() {
        return;
    }
    let id = egui::Id::NULL.with(EDIT_ID);
    let tab = ui.memory(|m| m.has_focus(id))
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab));
    let mut chosen = tab.then(|| matches[0].name.clone());
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            for c in &matches {
                let line = if c.description.is_empty() {
                    format!("/{}", c.name)
                } else {
                    let d: String = c.description.chars().take(60).collect();
                    format!("/{}   {d}", c.name)
                };
                if ui.selectable_label(false, line).clicked() {
                    chosen = Some(c.name.clone());
                }
            }
        });
    ui.add_space(4.0);
    if let Some(name) = chosen {
        set_input(ui, s, format!("/{name} "));
    }
}

/// 待用户确认的服务器操作与 agent 的权限请求
fn approvals(s: &mut Session, ui: &mut Ui) {
    let p = palette(ui);
    auth_card(s, ui);
    let mut decision: Option<(u64, bool, bool)> = None;
    for a in &s.assistant.approvals {
        Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.5, p.warn))
            .corner_radius(theme::R_BOX)
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(tr("AI 请求在服务器上执行")).font(theme::bold(13.5)));
                ui.add(
                    egui::Label::new(RichText::new(&a.summary).monospace())
                        .wrap()
                        .selectable(true),
                );
                ui.horizontal(|ui| {
                    if widgets::primary(ui, tr("允许"), true) {
                        decision = Some((a.ticket, true, false));
                    }
                    if widgets::button(ui, tr("本次会话内都允许")) {
                        decision = Some((a.ticket, true, true));
                    }
                    if widgets::button(ui, tr("拒绝")) {
                        decision = Some((a.ticket, false, false));
                    }
                });
            });
        ui.add_space(6.0);
    }
    if let Some((ticket, allow, always)) = decision {
        s.assistant_decide(ticket, allow, always);
    }
    let mut choice: Option<(u64, Option<crate::acp::PermOption>)> = None;
    for perm in &s.assistant.permissions {
        Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border_strong))
            .corner_radius(theme::R_BOX)
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(tr("助手请求权限")).font(theme::bold(13.5)));
                if !perm.title.is_empty() {
                    ui.add(egui::Label::new(RichText::new(&perm.title).monospace()).wrap());
                }
                ui.horizontal_wrapped(|ui| {
                    for o in &perm.options {
                        if widgets::button(ui, &o.name) {
                            choice = Some((perm.ticket, Some(o.clone())));
                        }
                    }
                    if widgets::button(ui, tr("取消")) {
                        choice = Some((perm.ticket, None));
                    }
                });
            });
        ui.add_space(6.0);
    }
    if let Some((ticket, option)) = choice {
        s.assistant_permission(ticket, option);
    }
}

fn transcript(s: &mut Session, ui: &mut Ui) {
    let p = palette(ui);
    if s.assistant.items.is_empty() {
        ui.add_space(8.0);
        widgets::muted(
            ui,
            tr("助手在本机运行，命令和文件操作都发生在当前服务器上。修改服务器的操作会先请你确认。"),
        );
        return;
    }
    let mut view: Option<(String, crate::assistant::Preview)> = None;
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .stick_to_bottom(true)
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width() - 12.0);
            for item in &s.assistant.items {
                match item {
                    Item::User(text) => {
                        Frame::new()
                            .fill(p.tint)
                            .corner_radius(theme::R_BOX)
                            .inner_margin(Margin::same(10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(egui::Label::new(text).wrap().selectable(true));
                            });
                    }
                    Item::Agent(text) => super::markdown::show(ui, text),
                    Item::Thought(text) => {
                        ui.add(
                            egui::Label::new(RichText::new(text).italics().color(p.muted)).wrap(),
                        );
                    }
                    Item::Tool {
                        title,
                        status,
                        kind,
                        ..
                    } => {
                        ui.horizontal(|ui| {
                            let tone = match status.as_str() {
                                "completed" => Tone::Ok,
                                "failed" => Tone::Bad,
                                "in_progress" => Tone::Warn,
                                _ => Tone::Idle,
                            };
                            widgets::chip(ui, tone, tool_status(status));
                            let label = if title.is_empty() { kind } else { title };
                            ui.add(egui::Label::new(RichText::new(label).monospace()).truncate());
                        });
                    }
                    Item::Plan(entries) => {
                        for (content, status) in entries {
                            let mark = match status.as_str() {
                                "completed" => "✓",
                                "in_progress" => "▸",
                                _ => "·",
                            };
                            widgets::muted(ui, format!("{mark} {content}"));
                        }
                    }
                    Item::Operation { summary, outcome } => {
                        ui.horizontal(|ui| {
                            let (tone, text) = if outcome.is_empty() {
                                (Tone::Warn, tr("执行中").to_string())
                            } else if outcome == tr("完成") {
                                (Tone::Ok, outcome.clone())
                            } else {
                                (Tone::Bad, outcome.clone())
                            };
                            widgets::chip(ui, tone, text);
                            ui.add(
                                egui::Label::new(RichText::new(format!("$ {summary}")).monospace())
                                    .truncate(),
                            );
                        });
                    }
                    Item::Attachments(list) => {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                            for (name, preview) in list {
                                match preview {
                                    Some(preview) => {
                                        if thumbnail(ui, preview, 96.0, false, name).0 {
                                            view = Some((name.clone(), preview.clone()));
                                        }
                                    }
                                    None => {
                                        widgets::muted(ui, format!("📄 {name}"));
                                    }
                                }
                            }
                        });
                    }
                    Item::Note(text) => {
                        ui.add(egui::Label::new(RichText::new(text).color(p.bad)).wrap());
                    }
                }
                ui.add_space(6.0);
            }
        });
    if view.is_some() {
        s.assistant.viewing = view;
    }
}

fn tool_status(status: &str) -> &'static str {
    match status {
        "completed" => tr("完成"),
        "failed" => tr("失败"),
        "in_progress" => tr("执行中"),
        _ => tr("等待"),
    }
}

/// agent 要求登录：列出它提供的登录方式，运行时显示输出
fn auth_card(s: &mut Session, ui: &mut Ui) {
    let p = palette(ui);
    let Some(auth) = &s.assistant.auth else {
        return;
    };
    let name = s
        .assistant
        .current()
        .map_or_else(String::new, |a| a.name.clone());
    let (mut login, mut dismiss) = (None, false);
    Frame::new()
        .fill(p.surface)
        .stroke(Stroke::new(1.5, p.warn))
        .corner_radius(theme::R_BOX)
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(tr("需要登录")).font(theme::bold(13.5)));
            widgets::muted(ui, tf!("{} 需要先登录后才能使用。", name));
            if auth.running {
                ui.horizontal(|ui| {
                    ui.spinner();
                    widgets::muted(ui, tr("正在登录…浏览器会打开授权页面，完成后会自动继续。"));
                });
                for line in &auth.log {
                    ui.add(egui::Label::new(RichText::new(line).monospace().color(p.muted)).wrap());
                }
            } else {
                if auth.methods.is_empty() {
                    widgets::muted(
                        ui,
                        tr("这个 agent 没有提供登录方式：请在 agent 的环境变量里设置 API 密钥（如 ANTHROPIC_API_KEY），或先在终端完成登录。"),
                    );
                }
                ui.horizontal_wrapped(|ui| {
                    for m in &auth.methods {
                        let response = ui.button(&m.name);
                        if response.on_hover_text(&m.description).clicked() {
                            login = Some(m.id.clone());
                        }
                    }
                    if widgets::button(ui, tr("取消")) {
                        dismiss = true;
                    }
                });
            }
            if let Some(e) = &auth.error {
                ui.add(egui::Label::new(RichText::new(e).color(p.bad)).wrap());
            }
        });
    ui.add_space(6.0);
    if let Some(id) = login {
        s.assistant_login(&id);
    }
    if dismiss {
        s.assistant.auth = None;
    }
}

/// 右侧的历史会话：点击打开，悬停时可删除（要再点一次确认）
fn history_panel(s: &mut Session, ui: &mut Ui) {
    if !s.assistant.history_open {
        return;
    }
    if !s.assistant.records_loaded {
        s.assistant_refresh_records();
    }
    let p = palette(ui);
    let current = s.assistant.current_conversation().map(str::to_string);
    let mut open: Option<String> = None;
    let mut delete: Option<String> = None;
    let mut new_chat = false;
    let started = !s.assistant.items.is_empty() || s.assistant.status != Status::Idle;
    egui::Panel::right("assistant_history")
        .resizable(true)
        .default_size(240.0)
        .size_range(180.0..=380.0)
        .frame(
            Frame::new()
                .fill(p.surface)
                .inner_margin(Margin::symmetric(10, 10)),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(tr("历史会话")).font(theme::bold(13.5)));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if started && widgets::button(ui, tr("新对话")) {
                        new_chat = true;
                    }
                });
            });
            ui.add_space(4.0);
            if s.assistant.records.is_empty() {
                widgets::muted(ui, tr("对话会自动保存在这里，可以随时回来继续。"));
                return;
            }
            let now = crate::history::now();
            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.set_max_width(ui.available_width() - 8.0);
                    for r in &s.assistant.records {
                        let on = current.as_deref() == Some(r.id.as_str());
                        let confirming =
                            s.assistant.confirm_delete.as_deref() == Some(r.id.as_str());
                        let (rect, response) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), 46.0),
                            egui::Sense::click(),
                        );
                        if on || response.hovered() {
                            let fill = if on { p.tint } else { p.sunken };
                            ui.painter().rect_filled(rect, theme::R_CONTROL, fill);
                        }
                        let inner = rect.shrink2(egui::vec2(8.0, 5.0));
                        let title = if r.title.is_empty() {
                            tr("（无标题）").to_string()
                        } else {
                            r.title.clone()
                        };
                        let font = egui::FontId::proportional(13.0);
                        let clip = ui
                            .painter()
                            .with_clip_rect(inner.with_max_x(inner.max.x - 22.0));
                        clip.text(
                            inner.left_top(),
                            egui::Align2::LEFT_TOP,
                            title,
                            font,
                            p.text,
                        );
                        let meta =
                            format!("{} · {}", when(r.updated, now), tf!("{} 条消息", r.turns));
                        ui.painter().text(
                            inner.left_bottom(),
                            egui::Align2::LEFT_BOTTOM,
                            meta,
                            egui::FontId::proportional(11.5),
                            p.muted,
                        );
                        // 右上角的删除
                        let x = egui::Rect::from_center_size(
                            egui::pos2(rect.right() - 14.0, rect.top() + 14.0),
                            egui::Vec2::splat(20.0),
                        );
                        let mut x_clicked = false;
                        if response.hovered() || confirming {
                            let xr = ui.interact(
                                x,
                                ui.scope_id().with(("del", &r.id)),
                                egui::Sense::click(),
                            );
                            let color = if confirming || xr.hovered() {
                                p.bad
                            } else {
                                p.muted
                            };
                            if confirming {
                                ui.painter().text(
                                    egui::pos2(rect.right() - 6.0, x.center().y),
                                    egui::Align2::RIGHT_CENTER,
                                    tr("确认删除"),
                                    egui::FontId::proportional(12.0),
                                    color,
                                );
                            } else {
                                let area = egui::Rect::from_center_size(
                                    x.center(),
                                    egui::Vec2::splat(15.0),
                                );
                                super::icons::paint(
                                    ui.painter(),
                                    area,
                                    super::icons::Icon::Close,
                                    color,
                                    p.surface,
                                    false,
                                );
                            }
                            x_clicked = xr.on_hover_text(tr("删除这段会话")).clicked();
                        }
                        if x_clicked {
                            if confirming {
                                delete = Some(r.id.clone());
                            } else {
                                s.assistant.confirm_delete = Some(r.id.clone());
                            }
                        } else if response.clicked() && !on {
                            open = Some(r.id.clone());
                        }
                    }
                });
        });
    if new_chat {
        s.assistant_new_chat();
        s.assistant_ensure_started();
    }
    if let Some(id) = delete {
        s.assistant_delete_record(&id);
    } else if let Some(id) = open {
        s.assistant_open(&id);
        s.assistant_ensure_started();
    }
}

/// 相对时间：刚刚、几分钟前、几小时前；更早的显示日期
fn when(ts: u64, now: u64) -> String {
    let d = now.saturating_sub(ts);
    if d < 60 {
        tr("刚刚").to_string()
    } else if d < 3600 {
        tf!("{} 分钟前", d / 60)
    } else if d < 86_400 {
        tf!("{} 小时前", d / 3600)
    } else if d < 7 * 86_400 {
        tf!("{} 天前", d / 86_400)
    } else {
        let (m, day) = crate::history::month_day(ts);
        format!("{m}-{day:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::text::{CCursor, CCursorRange};

    /// Tab 采用建议：焦点留在输入框，光标在文字末尾
    /// 点缩略图本身是“查看大图”，点右上角 ✕ 是“移除”，两者互不干扰
    #[test]
    fn thumbnail_click_opens_and_cross_removes() {
        let ctx = egui::Context::default();
        let texture = ctx.load_texture(
            "t",
            egui::ColorImage::new([40, 20], vec![egui::Color32::GREEN; 800]),
            egui::TextureOptions::LINEAR,
        );
        let preview = crate::assistant::Preview {
            texture,
            size: [40, 20],
        };
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0));
        let origin = std::cell::Cell::new(egui::Pos2::ZERO);
        let result = std::cell::Cell::new((false, false));
        let frame = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    origin.set(ui.next_widget_position());
                    let (open, close) = thumbnail(ui, &preview, 64.0, true, "a.png");
                    let (o, c) = result.get();
                    result.set((o || open, c || close));
                });
            });
            out.textures_delta.clear();
        };
        let click = |at: egui::Pos2| {
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(vec![egui::Event::PointerMoved(at)]);
            frame(vec![button(true)]);
            frame(vec![button(false)]);
        };
        frame(vec![]);
        let o = origin.get();
        // 中心：查看大图
        click(o + egui::vec2(24.0, 40.0));
        assert_eq!(result.get(), (true, false));
        result.set((false, false));
        // 右上角：移除，不触发查看
        click(o + egui::vec2(64.0 - 11.0, 11.0));
        assert_eq!(result.get(), (false, true));
    }

    #[test]
    fn paste_events_report_text_and_images() {
        let none = paste_events(&[egui::Event::Copy]);
        assert!(!none.0 && none.1.is_none());
        let text = paste_events(&[egui::Event::Paste("hi".into())]);
        assert!(text.0 && text.1.is_none());
        let image = egui::ColorImage::new([1, 1], vec![egui::Color32::RED]);
        let both = paste_events(&[egui::Event::PasteImage(std::sync::Arc::new(image))]);
        assert!(both.0);
        assert_eq!(both.1.unwrap().size, [1, 1]);
    }

    #[test]
    fn tab_fills_the_suggestion_and_keeps_focus() {
        let ctx = egui::Context::default();
        let id = egui::Id::NULL.with(EDIT_ID);
        let mut text = String::new();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 300.0));
        let frame = |events: Vec<egui::Event>, fill: Option<&str>, text: &mut String| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    if ui.memory(|m| m.has_focus(id)) {
                        let tab =
                            ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab));
                        if let (true, Some(tip)) = (tab, fill) {
                            *text = tip.to_string();
                            let mut state =
                                egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
                            let end = tip.chars().count();
                            state
                                .cursor
                                .set_char_range(Some(CCursorRange::one(CCursor::new(end))));
                            state.store(ui.ctx(), id);
                            ui.memory_mut(|m| m.request_focus(id));
                        }
                    }
                    ui.add(egui::TextEdit::multiline(text).id(id).lock_focus(true));
                });
            });
            out.textures_delta.clear();
        };
        // 先让输入框获得焦点
        frame(vec![], None, &mut text);
        ctx.memory_mut(|m| m.request_focus(id));
        frame(vec![], None, &mut text);
        assert!(ctx.memory(|m| m.has_focus(id)));
        let tab = egui::Event::Key {
            key: egui::Key::Tab,
            physical_key: Some(egui::Key::Tab),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        frame(vec![tab], Some("restart nginx"), &mut text);
        frame(vec![], None, &mut text);
        assert_eq!(text, "restart nginx");
        assert!(ctx.memory(|m| m.has_focus(id)), "focus was lost");
        let state = egui::TextEdit::load_state(&ctx, id).unwrap();
        let range = state.cursor.char_range().unwrap();
        assert_eq!(range.primary.index.0, 13, "cursor not at the end");
    }
}
