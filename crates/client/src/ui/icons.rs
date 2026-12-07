//! 导航图标：以线条绘制在 24×24 的网格上，选中时改为实心。

use super::theme::Palette;
use eframe::egui::{pos2, Color32, Painter, Pos2, Rect, Shape, Stroke, StrokeKind};
use ops_client::i18n::tr;
use std::f32::consts::{PI, TAU};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Overview,
    Web,
    Database,
    Docker,
    Certificate,
    Schedule,
    Software,
    Folder,
    Bell,
    Menu,
    Plus,
    Close,
    Expand,
    Shrink,
    PanelHide,
    Person,
    Gear,
    Keyboard,
    Info,
    Globe,
    /// AI 助手
    Sparkle,
    /// 云安全组
    Cloud,
}

const WIDTH: f32 = 1.7;

struct Canvas<'a> {
    painter: &'a Painter,
    area: Rect,
    color: Color32,
    /// 实心图标内部镂空线条的颜色
    hole: Color32,
    filled: bool,
}

impl Canvas<'_> {
    fn at(&self, x: f32, y: f32) -> Pos2 {
        self.area.min + (pos2(x, y).to_vec2() * (self.area.width() / 24.0))
    }

    fn scale(&self) -> f32 {
        self.area.width() / 24.0
    }

    fn path(&self, points: &[(f32, f32)]) -> Vec<Pos2> {
        points.iter().map(|(x, y)| self.at(*x, *y)).collect()
    }

    /// 画在轮廓上的线
    fn line(&self, points: &[(f32, f32)]) {
        let stroke = Stroke::new(WIDTH * self.scale(), self.color);
        self.painter.add(Shape::line(self.path(points), stroke));
    }

    /// 内部细节：实心时用镂空色
    fn detail(&self, points: &[(f32, f32)]) {
        let color = if self.filled { self.hole } else { self.color };
        let stroke = Stroke::new(WIDTH * self.scale(), color);
        self.painter.add(Shape::line(self.path(points), stroke));
    }

    /// 凸多边形外形
    fn shape(&self, points: &[(f32, f32)]) {
        let stroke = Stroke::new(WIDTH * self.scale(), self.color);
        let fill = if self.filled {
            self.color
        } else {
            Color32::TRANSPARENT
        };
        self.painter
            .add(Shape::convex_polygon(self.path(points), fill, stroke));
    }
}

/// 椭圆弧上的点，角度以弧度计，0 指向右侧，顺时针增大
fn arc(cx: f32, cy: f32, rx: f32, ry: f32, from: f32, to: f32) -> Vec<(f32, f32)> {
    const STEPS: usize = 24;
    (0..=STEPS)
        .map(|i| {
            let a = from + (to - from) * i as f32 / STEPS as f32;
            (cx + rx * a.cos(), cy + ry * a.sin())
        })
        .collect()
}

fn circle(cx: f32, cy: f32, r: f32) -> Vec<(f32, f32)> {
    let mut points = arc(cx, cy, r, r, 0.0, TAU);
    points.pop();
    points
}

/// 文件列表中的类型图标
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FileIcon {
    Folder,
    Text,
    /// 脚本、网页与配置
    Code,
    Archive,
    Image,
    /// 套接字、设备或无法识别的二进制文件
    Other,
}

impl FileIcon {
    /// 按扩展名判断普通文件的类型
    pub fn of_name(name: &str) -> FileIcon {
        let lower = name.to_lowercase();
        let any = |list: &[&str]| list.iter().any(|e| lower.ends_with(e));
        if any(&[
            ".zip", ".tar", ".gz", ".tgz", ".bz2", ".xz", ".7z", ".rar", ".zst",
        ]) {
            FileIcon::Archive
        } else if any(&[
            ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".bmp",
        ]) {
            FileIcon::Image
        } else if any(&[
            ".sh", ".py", ".php", ".js", ".ts", ".vue", ".rs", ".go", ".java", ".c", ".h", ".rb",
            ".html", ".htm", ".css", ".scss", ".json", ".xml", ".yml", ".yaml", ".toml", ".ini",
            ".conf", ".cnf", ".env", ".sql",
        ]) {
            FileIcon::Code
        } else if any(&[
            ".so", ".bin", ".exe", ".o", ".a", ".phar", ".db", ".sqlite", ".sock",
        ]) {
            FileIcon::Other
        } else {
            FileIcon::Text
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FileIcon::Folder => tr("目录"),
            FileIcon::Text => tr("文件"),
            FileIcon::Code => tr("代码或配置文件"),
            FileIcon::Archive => tr("压缩包"),
            FileIcon::Image => tr("图片"),
            FileIcon::Other => tr("二进制或特殊文件"),
        }
    }
}

/// 绘制文件类型图标；`link` 在左下角叠加链接标记
pub fn paint_file(painter: &Painter, area: Rect, icon: FileIcon, link: bool, p: &Palette) {
    let dark = p.surface.r() < 128;
    let c = Canvas {
        painter,
        area,
        color: p.muted,
        hole: p.surface,
        filled: false,
    };
    let stroke = |color: Color32, width: f32| Stroke::new(width * c.scale(), color);
    let line = |points: &[(f32, f32)], color: Color32| {
        painter.add(Shape::line(c.path(points), stroke(color, 1.6)));
    };
    if icon == FileIcon::Folder {
        let (back, front) = if dark {
            (
                Color32::from_rgb(176, 132, 40),
                Color32::from_rgb(214, 168, 66),
            )
        } else {
            (
                Color32::from_rgb(222, 160, 40),
                Color32::from_rgb(246, 196, 76),
            )
        };
        painter.add(Shape::convex_polygon(
            c.path(&[(2.5, 4.0), (9.5, 4.0), (12.0, 7.0), (21.5, 7.0), (2.5, 7.0)]),
            back,
            Stroke::NONE,
        ));
        painter.rect_filled(
            Rect::from_min_max(c.at(2.5, 6.5), c.at(21.5, 20.0)),
            2.0 * c.scale(),
            front,
        );
        painter.rect_filled(
            Rect::from_min_max(c.at(2.5, 6.5), c.at(21.5, 9.0)),
            0.0,
            back,
        );
    } else {
        // 右上角折起的纸张
        painter.add(Shape::convex_polygon(
            c.path(&[
                (5.0, 2.5),
                (14.5, 2.5),
                (19.5, 7.5),
                (19.5, 21.5),
                (5.0, 21.5),
            ]),
            p.surface,
            stroke(p.muted, 1.5),
        ));
        line(&[(14.5, 2.8), (14.5, 7.5), (19.2, 7.5)], p.muted);
        match icon {
            FileIcon::Text => {
                for y in [11.5, 14.5, 17.5] {
                    line(&[(8.0, y), (16.5, y)], p.muted);
                }
            }
            FileIcon::Code => {
                line(&[(10.2, 11.0), (7.8, 14.5), (10.2, 18.0)], p.accent);
                line(&[(14.3, 11.0), (16.7, 14.5), (14.3, 18.0)], p.accent);
            }
            FileIcon::Archive => {
                for (i, y) in [4.5, 7.5, 10.5, 13.5].into_iter().enumerate() {
                    let x = if i % 2 == 0 { 8.4 } else { 10.4 };
                    painter.rect_filled(
                        Rect::from_min_max(c.at(x, y), c.at(x + 2.2, y + 2.2)),
                        0.0,
                        p.warn,
                    );
                }
                painter.rect_filled(
                    Rect::from_min_max(c.at(8.4, 16.2), c.at(12.6, 19.2)),
                    1.0 * c.scale(),
                    p.warn,
                );
            }
            FileIcon::Image => {
                painter.circle_filled(c.at(9.5, 11.5), 1.6 * c.scale(), p.ok);
                line(
                    &[
                        (7.2, 18.5),
                        (11.0, 14.5),
                        (13.2, 16.5),
                        (15.2, 13.8),
                        (17.4, 18.5),
                    ],
                    p.ok,
                );
            }
            FileIcon::Other => {
                for x in [8.8, 12.2, 15.6] {
                    painter.circle_filled(c.at(x, 15.0), 1.2 * c.scale(), p.muted);
                }
            }
            FileIcon::Folder => {}
        }
    }
    if link {
        let center = c.at(6.5, 18.0);
        painter.circle(center, 5.6 * c.scale(), p.surface, stroke(p.accent, 1.2));
        line(&[(4.4, 20.1), (8.4, 16.1)], p.accent);
        line(&[(5.2, 15.8), (8.7, 15.8), (8.7, 19.3)], p.accent);
    }
}

pub fn paint(
    painter: &Painter,
    area: Rect,
    icon: Icon,
    color: Color32,
    hole: Color32,
    filled: bool,
) {
    let c = Canvas {
        painter,
        area,
        color,
        hole,
        filled,
    };
    match icon {
        Icon::Overview => {
            for (x, y) in [(3.5, 3.5), (13.5, 3.5), (3.5, 13.5), (13.5, 13.5)] {
                let tile = Rect::from_min_max(c.at(x, y), c.at(x + 7.0, y + 7.0));
                let fill = if filled { color } else { Color32::TRANSPARENT };
                painter.rect(
                    tile,
                    2.0 * c.scale(),
                    fill,
                    Stroke::new(WIDTH * c.scale(), color),
                    StrokeKind::Middle,
                );
            }
        }
        Icon::Web => {
            c.shape(&circle(12.0, 12.0, 9.0));
            c.detail(&[(3.2, 12.0), (20.8, 12.0)]);
            c.detail(&arc(12.0, 12.0, 4.2, 9.0, 0.0, TAU));
        }
        Icon::Database => {
            let mut body = arc(12.0, 6.0, 7.5, 3.0, PI, TAU);
            body.extend(arc(12.0, 18.0, 7.5, 3.0, 0.0, PI));
            c.shape(&body);
            for y in [6.0, 12.0] {
                c.detail(&arc(12.0, y, 7.5, 3.0, 0.0, PI));
            }
        }
        Icon::Docker => {
            c.shape(&[
                (12.0, 2.8),
                (20.0, 7.4),
                (20.0, 16.6),
                (12.0, 21.2),
                (4.0, 16.6),
                (4.0, 7.4),
            ]);
            c.detail(&[(4.6, 7.8), (12.0, 12.0), (19.4, 7.8)]);
            c.detail(&[(12.0, 12.0), (12.0, 20.4)]);
        }
        Icon::Certificate => {
            c.shape(&[
                (12.0, 2.8),
                (19.5, 5.6),
                (19.5, 11.5),
                (17.4, 16.8),
                (12.0, 21.2),
                (6.6, 16.8),
                (4.5, 11.5),
                (4.5, 5.6),
            ]);
            c.detail(&[(8.4, 11.8), (11.0, 14.4), (15.8, 9.4)]);
        }
        Icon::Schedule => {
            c.shape(&circle(12.0, 12.0, 9.0));
            c.detail(&[(12.0, 6.8), (12.0, 12.2), (15.8, 14.4)]);
        }
        Icon::Software => {
            // 装有下载箭头的方盒
            c.shape(&[(3.5, 4.0), (20.5, 4.0), (20.5, 20.0), (3.5, 20.0)]);
            c.detail(&[(12.0, 7.5), (12.0, 15.5)]);
            c.detail(&[(8.4, 12.2), (12.0, 15.8), (15.6, 12.2)]);
        }
        Icon::Folder => {
            c.shape(&[
                (3.0, 5.0),
                (9.5, 5.0),
                (11.8, 7.6),
                (21.0, 7.6),
                (21.0, 19.5),
                (3.0, 19.5),
            ]);
            c.detail(&[(3.8, 10.8), (20.2, 10.8)]);
        }
        Icon::Bell => {
            let mut dome = vec![(4.0, 17.0), (6.2, 14.6), (6.2, 9.4)];
            dome.extend(arc(12.0, 9.4, 5.8, 6.0, PI, TAU));
            dome.extend([(17.8, 14.6), (20.0, 17.0), (4.0, 17.0)]);
            c.line(&dome);
            c.line(&arc(12.0, 19.2, 2.2, 2.0, 0.15, PI - 0.15));
        }
        Icon::Person => {
            c.line(&{
                let mut head = circle(12.0, 7.5, 4.2);
                head.push(head[0]);
                head
            });
            let mut body = arc(12.0, 20.0, 8.0, 6.0, PI, TAU);
            body.extend([(20.0, 20.5), (4.0, 20.5), (4.0, 20.0)]);
            c.line(&body);
        }
        Icon::Gear => {
            // 八个齿交替取内外半径
            let mut teeth: Vec<(f32, f32)> = (0..32)
                .map(|i| {
                    let radius = if (i / 2) % 2 == 0 { 9.5 } else { 7.4 };
                    let angle = TAU * (i as f32 - 0.5) / 32.0;
                    (12.0 + radius * angle.cos(), 12.0 + radius * angle.sin())
                })
                .collect();
            teeth.push(teeth[0]);
            c.line(&teeth);
            let mut hub = circle(12.0, 12.0, 3.0);
            hub.push(hub[0]);
            c.line(&hub);
        }
        Icon::Keyboard => {
            c.line(&[
                (2.5, 6.0),
                (21.5, 6.0),
                (21.5, 18.0),
                (2.5, 18.0),
                (2.5, 6.0),
            ]);
            for x in [6.0, 10.0, 14.0, 18.0] {
                c.line(&[(x - 0.5, 10.0), (x + 0.5, 10.0)]);
            }
            c.line(&[(8.0, 14.5), (16.0, 14.5)]);
        }
        Icon::Info => {
            let mut ring = circle(12.0, 12.0, 9.0);
            ring.push(ring[0]);
            c.line(&ring);
            c.line(&[(12.0, 11.0), (12.0, 16.5)]);
            c.line(&[(12.0, 7.3), (12.0, 8.3)]);
        }
        Icon::Globe => {
            let mut ring = circle(12.0, 12.0, 9.0);
            ring.push(ring[0]);
            c.line(&ring);
            c.line(&[(3.0, 12.0), (21.0, 12.0)]);
            let mut meridian = arc(12.0, 12.0, 4.0, 9.0, 0.0, TAU);
            meridian.push(meridian[0]);
            c.line(&meridian);
        }
        Icon::Cloud => {
            let mut outline = arc(6.5, 14.0, 4.0, 4.0, PI / 2.0, PI * 1.5);
            outline.extend(arc(12.0, 10.0, 5.5, 5.5, PI, TAU));
            outline.extend(arc(17.5, 14.0, 4.0, 4.0, PI * 1.5, PI * 2.5));
            outline.push(outline[0]);
            c.line(&outline);
        }
        Icon::Sparkle => {
            c.line(&[
                (12.0, 3.0),
                (14.3, 9.7),
                (21.0, 12.0),
                (14.3, 14.3),
                (12.0, 21.0),
                (9.7, 14.3),
                (3.0, 12.0),
                (9.7, 9.7),
                (12.0, 3.0),
            ]);
        }
        Icon::Plus => {
            c.line(&[(12.0, 4.0), (12.0, 20.0)]);
            c.line(&[(4.0, 12.0), (20.0, 12.0)]);
        }
        Icon::Close => {
            c.line(&[(5.0, 5.0), (19.0, 19.0)]);
            c.line(&[(19.0, 5.0), (5.0, 19.0)]);
        }
        Icon::Expand => {
            c.line(&[(14.0, 4.0), (20.0, 4.0), (20.0, 10.0)]);
            c.line(&[(20.0, 4.0), (13.5, 10.5)]);
            c.line(&[(10.0, 20.0), (4.0, 20.0), (4.0, 14.0)]);
            c.line(&[(4.0, 20.0), (10.5, 13.5)]);
        }
        Icon::Shrink => {
            c.line(&[(20.0, 10.0), (14.0, 10.0), (14.0, 4.0)]);
            c.line(&[(14.0, 10.0), (20.5, 3.5)]);
            c.line(&[(4.0, 14.0), (10.0, 14.0), (10.0, 20.0)]);
            c.line(&[(10.0, 14.0), (3.5, 20.5)]);
        }
        Icon::PanelHide => {
            c.line(&[
                (3.5, 4.5),
                (20.5, 4.5),
                (20.5, 19.5),
                (3.5, 19.5),
                (3.5, 4.5),
            ]);
            c.line(&[(14.5, 4.5), (14.5, 19.5)]);
        }
        Icon::Menu => {
            for y in [6.5, 12.0, 17.5] {
                c.line(&[(3.5, y), (20.5, y)]);
            }
        }
    }
}
