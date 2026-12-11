//! 服务器拓扑图：每台服务器是一张可拖动的卡片，从卡片右侧的圆点拖到另一张卡片即可连线。
//! 选中卡片或连线后在右侧修改角色、环境、关系类型。这些信息随对话交给 AI 助手。

use super::theme::{self, palette};
use super::widgets;
use crate::app::{Session, ToastKind};
use crate::topology::{self, Link, Topology, ENVS, KINDS, ROLES};
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, FontId, Margin, Pos2, Rect, RichText, Sense,
    Shape, Stroke, StrokeKind, Ui, Vec2,
};
use ops_client::i18n::tr;
use ops_client::tf;

const NODE: Vec2 = vec2(60.0, 60.0);
const LABEL_W: f32 = 130.0;

#[derive(Default, Clone, PartialEq)]
enum Sel {
    #[default]
    None,
    Node(String),
    Link(usize),
}

#[derive(Default)]
pub struct State {
    pub open: bool,
    selected: Sel,
    /// 正在从这台服务器拉出连线
    connecting: Option<String>,
    /// 新连线的关系类型（`KINDS` 序号）
    kind: usize,
    preview: bool,
    /// 当前已登录（已连接）的服务器
    current: String,
    health: Health,
    recheck: bool,
}

/// 服务器连通状态
#[derive(Clone, PartialEq)]
enum Reach {
    Checking,
    /// 已登录的服务器，或探测成功（毫秒）
    Connected,
    Online(u128),
    Offline(String),
}

/// 后台 TCP 探测的结果，按服务器键保存
#[derive(Default, Clone)]
struct Health(
    std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, (Reach, std::time::Instant)>>,
    >,
);

const PROBE_EVERY: std::time::Duration = std::time::Duration::from_secs(30);
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

impl Health {
    fn get(&self, key: &str) -> Reach {
        self.0
            .lock()
            .ok()
            .and_then(|m| m.get(key).map(|e| e.0.clone()))
            .unwrap_or(Reach::Checking)
    }

    /// 超过间隔（或 `force`）的服务器重新探测；结果就绪后唤醒界面
    fn refresh(
        &self,
        ctx: &egui::Context,
        servers: &[(String, String)],
        addrs: &[String],
        force: bool,
    ) {
        for ((key, _), addr) in servers.iter().zip(addrs) {
            {
                let Ok(mut m) = self.0.lock() else { return };
                let due = m
                    .get(key)
                    .is_none_or(|e| force || e.1.elapsed() >= PROBE_EVERY);
                if !due {
                    continue;
                }
                // 先占位，避免下一帧重复发起
                let prev = m.get(key).map_or(Reach::Checking, |e| e.0.clone());
                m.insert(key.clone(), (prev, std::time::Instant::now()));
            }
            let (health, ctx, key, addr) = (self.clone(), ctx.clone(), key.clone(), addr.clone());
            std::thread::spawn(move || {
                let r = probe(&addr);
                if let Ok(mut m) = health.0.lock() {
                    m.insert(key, (r, std::time::Instant::now()));
                }
                ctx.request_repaint();
            });
        }
        ctx.request_repaint_after(PROBE_EVERY);
    }
}

fn probe(address: &str) -> Reach {
    use std::net::ToSocketAddrs;
    let (host, port) = match ops_client::net::normalize_address(address) {
        Ok(v) => v,
        Err(e) => return Reach::Offline(e.to_string()),
    };
    let start = std::time::Instant::now();
    let addrs = match (host.as_str(), port).to_socket_addrs() {
        Ok(a) => a.collect::<Vec<_>>(),
        Err(e) => return Reach::Offline(e.to_string()),
    };
    let mut last = tr("无法解析地址").to_string();
    for a in addrs {
        match std::net::TcpStream::connect_timeout(&a, PROBE_TIMEOUT) {
            Ok(_) => return Reach::Online(start.elapsed().as_millis()),
            Err(e) => last = e.to_string(),
        }
    }
    Reach::Offline(last)
}

impl State {
    pub fn toggle(&mut self) {
        self.open = !self.open;
    }
}

type Servers = [(String, String)];

const SURVEY: &str = "请逐台摸底我已添加的所有服务器（先调用 list_servers）。\
对每台服务器只执行只读命令，了解：系统版本与资源、监听端口、运行中的主要服务（nginx、caddy、mysql、redis、docker、systemd 等）、\
docker 容器、nginx/caddy 反向代理的上游地址、应用配置里数据库/缓存的主机和端口（只记主机和端口，绝不记录密码、密钥）。\
然后调用 update_topology：为每台服务器写入 role、environment、一句话 description 和简明的 facts（Markdown 列表）；\
根据你发现的反向代理上游、数据库连接、主从复制、备份等，添加服务器之间的 links。无法确定的不要猜测。\
已有信息先读（list_servers），在其基础上补充而不是覆盖。完成后用表格总结每台服务器。";

/// 整页的拓扑图，代替 AI 助手的对话区
pub fn page(s: &mut Session, ui: &mut Ui) {
    let p = palette(ui);
    let servers: Vec<(String, String)> = s
        .known
        .iter()
        .map(|p| (topology::key(p), topology::label(p).to_string()))
        .collect();
    let mut topo = s.topology.clone();
    let mut view = std::mem::take(&mut s.topology_view);
    view.current = format!("{}@{}", s.username, s.address);
    let addrs: Vec<String> = s.known.iter().map(|p| p.address.clone()).collect();
    let others: Vec<(String, String)> = servers
        .iter()
        .zip(&addrs)
        .filter(|((k, _), _)| *k != view.current)
        .map(|(sv, _)| sv.clone())
        .collect();
    let other_addrs: Vec<String> = servers
        .iter()
        .zip(&addrs)
        .filter(|((k, _), _)| *k != view.current)
        .map(|(_, a)| a.clone())
        .collect();
    let recheck = std::mem::take(&mut view.recheck);
    view.health
        .refresh(ui.ctx(), &others, &other_addrs, recheck);
    layout_new(&mut topo, &servers);
    let (mut survey, mut copy) = (false, false);
    egui::Panel::top("topology_top")
        .frame(egui::Frame::new().fill(p.surface).inner_margin(Margin {
            left: 24,
            right: 24,
            top: 18,
            bottom: 8,
        }))
        .show(ui, |ui| {
            widgets::header(ui, tr("服务器拓扑"), |ui| {
                if widgets::primary(ui, tr("返回对话"), true) {
                    view.open = false;
                }
                if widgets::button(ui, tr("AI 摸底")) {
                    survey = true;
                }
                if widgets::button(ui, tr("复制知识库")) {
                    copy = true;
                }
                if ui
                    .selectable_label(view.preview, tr("AI 看到的内容"))
                    .clicked()
                {
                    view.preview = !view.preview;
                }
                if widgets::button(ui, tr("检测连通")) {
                    view.recheck = true;
                    ui.ctx().request_repaint();
                }
                if widgets::button(ui, tr("自动排列")) {
                    for n in &mut topo.nodes {
                        n.placed = false;
                    }
                    layout_new(&mut topo, &servers);
                }
                egui::ComboBox::from_id_salt("topology_new_kind")
                    .selected_text(tr(KINDS[view.kind].1))
                    .show_ui(ui, |ui| {
                        for (i, k) in KINDS.iter().enumerate() {
                            ui.selectable_value(&mut view.kind, i, tr(k.1));
                        }
                    });
                ui.label(tr("新连线类型"));
            });
            widgets::muted(
                ui,
                tr("拖动卡片调整位置；从卡片右侧的圆点拖到另一台服务器来建立关系；点击卡片或连线进行编辑。「AI 摸底」让助手逐台了解服务器并写入这里，形成 AI 能读懂的知识库。"),
            );
        });
    egui::Panel::right("topology_inspector")
        .resizable(true)
        .default_size(330.0)
        .size_range(260.0..=520.0)
        .frame(
            egui::Frame::new()
                .fill(p.surface)
                .inner_margin(Margin::symmetric(14, 12)),
        )
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| inspector(ui, &servers, &mut topo, &mut view));
        });
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(p.surface)
                .inner_margin(Margin::same(12)),
        )
        .show(ui, |ui| {
            if servers.is_empty() {
                widgets::muted(ui, tr("还没有添加服务器。"));
            } else if view.preview {
                let text = topo.render(&s.known, "");
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(egui::Label::new(RichText::new(text).monospace().size(12.0)).wrap());
                    });
            } else {
                let size = ui.available_size();
                canvas(ui, size, &servers, &mut topo, &mut view);
            }
        });
    if copy {
        ui.ctx().copy_text(topo.render(&s.known, ""));
        s.toast(ToastKind::Success, tr("已复制拓扑知识库"));
    }
    if survey {
        if s.assistant.current().is_none() {
            s.toast(ToastKind::Error, tr("请先在设置中添加 AI 助手"));
        } else if s.assistant.status == crate::assistant::Status::Busy {
            s.toast(ToastKind::Error, tr("助手正在处理上一条消息"));
        } else {
            view.open = false;
            s.assistant_send(tr(SURVEY).to_string());
        }
    }
    s.topology_view = view;
    if topo != s.topology {
        s.topology = topo;
        let mut saved = s.topology.clone();
        saved.prune(&s.known);
        if let Err(e) = topology::save(&saved) {
            s.toast(ToastKind::Error, tf!("无法保存拓扑: {}", e));
        }
    }
}

/// 给还没有位置的服务器按网格排位
fn layout_new(topo: &mut Topology, servers: &Servers) {
    for (i, (key, _)) in servers.iter().enumerate() {
        let n = topo.node_mut(key);
        if !n.placed {
            n.x = 40.0 + (i % 5) as f32 * 150.0;
            n.y = 30.0 + (i / 5) as f32 * 120.0;
            n.placed = true;
        }
    }
}

fn role_color(role: &str) -> Color32 {
    match role {
        "gateway" => Color32::from_rgb(0xFF, 0xA9, 0x3A),
        "web" => Color32::from_rgb(0x0D, 0x6E, 0xFD),
        "app" => Color32::from_rgb(0x6F, 0x42, 0xC1),
        "db" => Color32::from_rgb(0x28, 0xA7, 0x45),
        "cache" => Color32::from_rgb(0xDC, 0x35, 0x45),
        "storage" => Color32::from_rgb(0x20, 0xC9, 0x97),
        "bastion" => Color32::from_rgb(0x34, 0x3A, 0x40),
        "monitor" => Color32::from_rgb(0x0D, 0xCA, 0xF0),
        _ => Color32::from_rgb(0x9A, 0xA1, 0xAB),
    }
}

fn role_label(role: &str) -> &'static str {
    ROLES
        .iter()
        .find(|r| r.0 == role && !r.0.is_empty())
        .map_or("", |r| tr(r.1))
}

fn env_label(env: &str) -> &'static str {
    ENVS.iter()
        .find(|e| e.0 == env && !e.0.is_empty())
        .map_or("", |e| tr(e.1))
}

/// 从矩形中心朝 `toward` 方向，与矩形边的交点
fn edge_point(rect: Rect, toward: Pos2) -> Pos2 {
    let c = rect.center();
    let d = toward - c;
    if d.x == 0.0 && d.y == 0.0 {
        return c;
    }
    let tx = if d.x != 0.0 {
        rect.width() / 2.0 / d.x.abs()
    } else {
        f32::MAX
    };
    let ty = if d.y != 0.0 {
        rect.height() / 2.0 / d.y.abs()
    } else {
        f32::MAX
    };
    c + d * tx.min(ty)
}

fn distance_to_segment(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let len2 = ab.length_sq();
    if len2 == 0.0 {
        return (p - a).length();
    }
    let t = ((p - a).dot(ab) / len2).clamp(0.0, 1.0);
    (p - (a + ab * t)).length()
}

fn canvas(ui: &mut Ui, size: Vec2, servers: &Servers, topo: &mut Topology, view: &mut State) {
    let p = palette(ui);
    let (rect, bg) = ui.allocate_exact_size(size, Sense::click());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, theme::R_CONTROL, p.bg);
    painter.rect_stroke(
        rect,
        theme::R_CONTROL,
        Stroke::new(1.0, p.border),
        StrokeKind::Inside,
    );
    let mut y = rect.top() + 14.0;
    while y < rect.bottom() {
        let mut x = rect.left() + 14.0;
        while x < rect.right() {
            painter.circle_filled(pos2(x, y), 0.9, p.border);
            x += 24.0;
        }
        y += 24.0;
    }
    if bg.clicked() {
        view.selected = Sel::None;
    }

    let rect_of = |topo: &Topology, key: &str| {
        topo.node(key)
            .map(|n| Rect::from_min_size(rect.min + vec2(n.x, n.y), NODE))
    };

    // 连线：同一对服务器之间有多条时错开
    let pointer = ui.input(|i| i.pointer.interact_pos());
    let mut hit: Option<(usize, f32)> = None;
    for (i, l) in topo.links.iter().enumerate() {
        let (Some(ra), Some(rb)) = (rect_of(topo, &l.from), rect_of(topo, &l.to)) else {
            continue;
        };
        let same_pair =
            |o: &Link| (o.from == l.from && o.to == l.to) || (o.from == l.to && o.to == l.from);
        let total = topo.links.iter().filter(|o| same_pair(o)).count();
        let order = topo.links[..i].iter().filter(|o| same_pair(o)).count();
        let (u, v) = if l.from <= l.to { (ra, rb) } else { (rb, ra) };
        let d = (v.center() - u.center()).normalized();
        let perp = vec2(-d.y, d.x);
        let off = perp * ((order as f32 - (total as f32 - 1.0) / 2.0) * 16.0);
        let sign = if l.from <= l.to { 1.0 } else { -1.0 };
        let (ca, cb) = (ra.center() + off * sign, rb.center() + off * sign);
        let (a, b) = (
            edge_point(ra.translate(off * sign), cb),
            edge_point(rb.translate(off * sign), ca),
        );
        let selected = view.selected == Sel::Link(i);
        let color = if selected { p.accent } else { p.muted };
        let width = if selected { 2.5 } else { 1.6 };
        painter.line_segment([a, b], Stroke::new(width, color));
        let dir = (b - a).normalized();
        let side = vec2(-dir.y, dir.x);
        painter.add(Shape::convex_polygon(
            vec![b, b - dir * 11.0 + side * 5.0, b - dir * 11.0 - side * 5.0],
            color,
            Stroke::NONE,
        ));
        let mid = a + (b - a) * 0.5;
        let mut label = topology::kind_name(&l.kind).to_string();
        if !l.note.trim().is_empty() {
            label.push_str(&format!(" · {}", l.note.trim()));
        }
        let galley = painter.layout_no_wrap(label, FontId::proportional(11.5), color);
        let box_ = Rect::from_center_size(mid, galley.size() + vec2(10.0, 4.0));
        painter.rect_filled(box_, CornerRadius::same(8), p.surface);
        painter.rect_stroke(
            box_,
            CornerRadius::same(8),
            Stroke::new(1.0, color),
            StrokeKind::Inside,
        );
        painter.galley(box_.center() - galley.size() / 2.0, galley, color);
        if let Some(pt) = pointer {
            let dist = distance_to_segment(pt, a, b).min((pt - mid).length());
            if dist < 8.0 && hit.is_none_or(|(_, d)| dist < d) {
                hit = Some((i, dist));
            }
        }
    }
    if bg.clicked() {
        if let Some((i, _)) = hit {
            view.selected = Sel::Link(i);
        }
    }

    // 卡片
    let mut dropped: Option<(String, Pos2)> = None;
    for (key, name) in servers {
        let Some(node) = topo.node(key).cloned() else {
            continue;
        };
        let nrect = Rect::from_min_size(rect.min + vec2(node.x, node.y), NODE);
        let id = ui.scope_id().with(("topology_node", key));
        let r = ui.interact(nrect, id, Sense::click_and_drag());
        if r.dragged() {
            let n = topo.node_mut(key);
            n.x = (n.x + r.drag_delta().x)
                .clamp(LABEL_W / 2.0 - NODE.x / 2.0, (size.x - NODE.x).max(0.0));
            n.y = (n.y + r.drag_delta().y).clamp(0.0, (size.y - NODE.y - 24.0).max(0.0));
        }
        if r.clicked() || r.drag_started() {
            view.selected = Sel::Node(key.clone());
        }
        let nrect = Rect::from_min_size(
            rect.min
                + vec2(
                    topo.node(key).map_or(0.0, |n| n.x),
                    topo.node(key).map_or(0.0, |n| n.y),
                ),
            NODE,
        );
        let selected = view.selected == Sel::Node(key.clone());
        let target = view.connecting.as_ref().is_some_and(|c| c != key)
            && pointer.is_some_and(|pt| nrect.contains(pt));
        let reach = if *key == view.current {
            Reach::Connected
        } else {
            view.health.get(key)
        };
        let down = matches!(reach, Reach::Offline(_));
        let color = if down {
            role_color(&node.role).gamma_multiply(0.45)
        } else {
            role_color(&node.role)
        };
        let radius = CornerRadius::same(14);
        painter.rect_filled(nrect, radius, p.surface);
        painter.rect_filled(nrect, radius, color.gamma_multiply(0.14));
        let stroke = if selected || target {
            Stroke::new(2.5, p.accent)
        } else {
            Stroke::new(1.5, color)
        };
        painter.rect_stroke(nrect, radius, stroke, StrokeKind::Inside);
        // 服务器图标：三层机架，右侧是指示灯
        for i in 0..3 {
            let bar = Rect::from_center_size(
                nrect.center() + vec2(0.0, (i as f32 - 1.0) * 12.0),
                vec2(34.0, 9.0),
            );
            painter.rect_filled(bar, CornerRadius::same(3), color);
            painter.circle_filled(bar.right_center() - vec2(5.0, 0.0), 1.6, p.surface);
            painter.line_segment(
                [
                    bar.left_center() + vec2(5.0, 0.0),
                    bar.left_center() + vec2(14.0, 0.0),
                ],
                Stroke::new(1.5, p.surface),
            );
        }
        // 环境角标
        if let Some(c) = match node.env.as_str() {
            "prod" => Some(Color32::from_rgb(0xDC, 0x35, 0x45)),
            "staging" => Some(Color32::from_rgb(0xFF, 0xA9, 0x3A)),
            "test" => Some(Color32::from_rgb(0x0D, 0x6E, 0xFD)),
            "dev" => Some(Color32::from_rgb(0x28, 0xA7, 0x45)),
            _ => None,
        } {
            let at = nrect.right_top() + vec2(-2.0, 2.0);
            painter.circle_filled(at, 6.0, p.surface);
            painter.circle_filled(at, 4.5, c);
        }
        // 连通状态：右下角的圆点
        {
            let c = match reach {
                Reach::Connected | Reach::Online(_) => Color32::from_rgb(0x28, 0xA7, 0x45),
                Reach::Offline(_) => Color32::from_rgb(0xDC, 0x35, 0x45),
                Reach::Checking => p.muted,
            };
            let at = nrect.right_bottom() + vec2(-3.0, -3.0);
            painter.circle_filled(at, 7.5, p.surface);
            painter.circle_filled(at, 5.5, c);
        }
        // 名称
        let label = Rect::from_center_size(
            pos2(nrect.center().x, nrect.bottom() + 12.0),
            vec2(LABEL_W, 18.0),
        );
        painter.with_clip_rect(label).text(
            label.center(),
            Align2::CENTER_CENTER,
            name,
            theme::bold(12.5),
            p.text,
        );
        // 右侧的连线圆点
        let port = nrect.right_center();
        let port_rect = Rect::from_center_size(port, vec2(20.0, 20.0));
        let pr = ui.interact(port_rect, id.with("port"), Sense::drag());
        let lit = pr.hovered() || pr.dragged();
        painter.circle(
            port,
            if lit { 6.5 } else { 5.0 },
            if lit { p.accent } else { p.surface },
            Stroke::new(1.5, p.accent),
        );
        if pr.hovered() || pr.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
        if pr.drag_started() {
            view.connecting = Some(key.clone());
        }
        if pr.dragged() {
            if let Some(pt) = pointer {
                painter.line_segment([port, pt], Stroke::new(2.0, p.accent));
                painter.circle_filled(pt, 3.5, p.accent);
            }
        }
        if pr.drag_stopped() {
            if let Some(pt) = pointer {
                dropped = Some((key.clone(), pt));
            }
            view.connecting = None;
        }
        if view.connecting.is_none() && !r.dragged() {
            r.on_hover_ui(|ui| tooltip(ui, key, name, &reach, servers, topo));
        }
    }
    if let Some((from, pt)) = dropped {
        let to = servers
            .iter()
            .map(|(k, _)| k)
            .find(|k| **k != from && rect_of(topo, k).is_some_and(|r| r.contains(pt)));
        if let Some(to) = to {
            let kind = KINDS[view.kind].0.to_string();
            if let Some(i) = topo
                .links
                .iter()
                .position(|l| l.from == from && l.to == *to && l.kind == kind)
            {
                view.selected = Sel::Link(i);
            } else {
                topo.links.push(Link {
                    from,
                    to: to.clone(),
                    kind,
                    note: String::new(),
                });
                view.selected = Sel::Link(topo.links.len() - 1);
            }
        }
    }
}

fn inspector(ui: &mut Ui, servers: &Servers, topo: &mut Topology, view: &mut State) {
    let p = palette(ui);
    let name = |k: &str| {
        servers
            .iter()
            .find(|(key, _)| key == k)
            .map_or(k, |(_, n)| n.as_str())
            .to_string()
    };
    match view.selected.clone() {
        Sel::Node(key) if servers.iter().any(|(k, _)| *k == key) => {
            widgets::section(ui, &name(&key));
            widgets::muted(ui, key.clone());
            ui.add_space(6.0);
            let n = topo.node_mut(&key);
            ui.label(tr("角色"));
            pick(ui, "role", &mut n.role, &ROLES.map(|r| (r.0, tr(r.1))));
            ui.add_space(4.0);
            ui.label(tr("环境"));
            pick(ui, "env", &mut n.env, &ENVS.map(|e| (e.0, tr(e.1))));
            ui.add_space(4.0);
            ui.label(tr("描述"));
            ui.add(
                egui::TextEdit::multiline(&mut n.desc)
                    .hint_text(tr("运行的服务、注意事项，如：Nginx + PHP-FPM，承载官网"))
                    .margin(Margin::symmetric(8, 6))
                    .desired_rows(4)
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(4.0);
            ui.label(tr("AI 记录的信息"));
            ui.add(
                egui::TextEdit::multiline(&mut n.facts)
                    .hint_text(tr("点「AI 摸底」自动生成，也可以手工补充（Markdown 列表）"))
                    .font(egui::TextStyle::Monospace)
                    .margin(Margin::symmetric(8, 6))
                    .desired_rows(8)
                    .desired_width(f32::INFINITY),
            );
            let related: Vec<usize> = topo
                .links
                .iter()
                .enumerate()
                .filter(|(_, l)| l.from == key || l.to == key)
                .map(|(i, _)| i)
                .collect();
            if !related.is_empty() {
                ui.add_space(8.0);
                widgets::section(ui, tr("关系"));
                for i in related {
                    let l = &topo.links[i];
                    let text = format!(
                        "{}  {}  {}",
                        name(&l.from),
                        topology::kind_name(&l.kind),
                        name(&l.to)
                    );
                    if ui.selectable_label(false, text).clicked() {
                        view.selected = Sel::Link(i);
                    }
                }
            }
        }
        Sel::Link(i) if i < topo.links.len() => {
            let mut delete = false;
            let mut reverse = false;
            {
                let l = &mut topo.links[i];
                widgets::section(ui, tr("关系"));
                ui.label(
                    RichText::new(format!("{}  →  {}", name(&l.from), name(&l.to))).color(p.text),
                );
                ui.add_space(6.0);
                ui.label(tr("类型"));
                pick(ui, "kind", &mut l.kind, &KINDS.map(|k| (k.0, tr(k.1))));
                ui.add_space(4.0);
                ui.label(tr("说明"));
                ui.add(
                    egui::TextEdit::singleline(&mut l.note)
                        .hint_text(tr("端口、协议，可空"))
                        .margin(Margin::symmetric(8, 6))
                        .desired_width(f32::INFINITY),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    reverse = widgets::button(ui, tr("反向"));
                    delete = widgets::danger(ui, tr("删除连线"), true);
                });
            }
            if reverse {
                let l = &mut topo.links[i];
                std::mem::swap(&mut l.from, &mut l.to);
            }
            if delete {
                topo.links.remove(i);
                view.selected = Sel::None;
            }
        }
        _ => {
            view.selected = Sel::None;
            widgets::section(ui, tr("整体说明"));
            ui.add(
                egui::TextEdit::multiline(&mut topo.notes)
                    .hint_text(tr("业务背景、变更约定、注意事项……"))
                    .margin(Margin::symmetric(8, 6))
                    .desired_rows(8)
                    .desired_width(f32::INFINITY),
            );
            ui.add_space(8.0);
            widgets::muted(
                ui,
                tr("提示：AI 会按关系的方向理解依赖顺序，例如“应用 依赖 数据库”表示重启前应先确认数据库正常。"),
            );
        }
    }
}

fn pick(ui: &mut Ui, id: &str, value: &mut String, options: &[(&'static str, &'static str)]) {
    let shown = options
        .iter()
        .find(|(i, _)| i == value)
        .map_or("", |(_, n)| *n);
    egui::ComboBox::from_id_salt(id)
        .selected_text(shown)
        .width(ui.available_width() - 8.0)
        .show_ui(ui, |ui| {
            for (i, n) in options {
                if ui.selectable_label(value == i, *n).clicked() {
                    *value = (*i).to_string();
                }
            }
        });
}

/// 鼠标移到图标上时显示的详细信息
fn tooltip(ui: &mut Ui, key: &str, name: &str, reach: &Reach, servers: &Servers, topo: &Topology) {
    let p = palette(ui);
    ui.set_max_width(340.0);
    ui.label(RichText::new(name).font(theme::bold(14.0)));
    if name != key {
        ui.label(RichText::new(key).color(p.muted).size(12.0));
    }
    let (text, c) = match reach {
        Reach::Connected => (
            tr("已连接（当前登录）").to_string(),
            Color32::from_rgb(0x28, 0xA7, 0x45),
        ),
        Reach::Online(ms) => (
            tf!("可连通 · {} ms", ms),
            Color32::from_rgb(0x28, 0xA7, 0x45),
        ),
        Reach::Offline(e) => (tf!("无法连通：{}", e), Color32::from_rgb(0xDC, 0x35, 0x45)),
        Reach::Checking => (tr("检测中…").to_string(), p.muted),
    };
    ui.label(RichText::new(format!("● {text}")).color(c).size(12.0));
    let Some(n) = topo.node(key) else {
        return;
    };
    let tags: Vec<&str> = [role_label(&n.role), env_label(&n.env)]
        .into_iter()
        .filter(|t| !t.is_empty())
        .collect();
    ui.label(if tags.is_empty() {
        tr("未设置").to_string()
    } else {
        tags.join(" · ")
    });
    if !n.desc.trim().is_empty() {
        ui.add_space(2.0);
        ui.label(n.desc.trim());
    }
    if !n.facts.trim().is_empty() {
        ui.add_space(4.0);
        let lines: Vec<&str> = n.facts.trim().lines().collect();
        let mut text = lines
            .iter()
            .take(10)
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        if lines.len() > 10 {
            text.push_str("\n…");
        }
        ui.label(RichText::new(text).monospace().size(11.5).color(p.muted));
    }
    let name_of = |k: &str| {
        servers
            .iter()
            .find(|(key, _)| key == k)
            .map_or(k, |(_, n)| n.as_str())
            .to_string()
    };
    let links: Vec<String> = topo
        .links
        .iter()
        .filter(|l| l.from == key || l.to == key)
        .map(|l| {
            format!(
                "{}  {}  {}",
                name_of(&l.from),
                topology::kind_name(&l.kind),
                name_of(&l.to)
            )
        })
        .collect();
    if !links.is_empty() {
        ui.add_space(4.0);
        for l in links {
            ui.label(RichText::new(l).size(12.0));
        }
    }
}
