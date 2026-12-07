//! 图片预览：双击图片文件时用分块下载取回内容，在右侧面板中显示。

use super::{base_name, size_text};
use crate::app::Session;
use crate::ui::{dock, theme, widgets};
use base64::Engine as _;
use eframe::egui::{self, ColorImage, TextureHandle, Ui};
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::FileChunk;

/// 预览的图片大小上限
pub const MAX_SIZE: u64 = 30 * 1024 * 1024;
/// 贴图的最长边，超过时缩小，避免占用过多显存
const MAX_SIDE: u32 = 4096;

const EXTENSIONS: [&str; 6] = [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"];

pub fn is_image(path: &str) -> bool {
    let lower = path.to_lowercase();
    EXTENSIONS.iter().any(|e| lower.ends_with(e))
}

pub struct ImageView {
    pub path: String,
    bytes: Vec<u8>,
    done: bool,
    error: Option<String>,
    texture: Option<(TextureHandle, [usize; 2])>,
    /// 缩小到窗口内显示；否则按原始大小
    fit: bool,
}

impl ImageView {
    pub fn new(path: String) -> Self {
        ImageView {
            path,
            bytes: Vec::new(),
            done: false,
            error: None,
            texture: None,
            fit: true,
        }
    }

    pub fn title(&self) -> String {
        base_name(&self.path).to_string()
    }

    /// 已收到的字节数，也是下一块的起点
    pub fn received(&self) -> u64 {
        self.bytes.len() as u64
    }

    /// 收到一块数据；返回是否还需要继续读取
    pub fn push(&mut self, chunk: &FileChunk) -> bool {
        if chunk.size > MAX_SIZE {
            self.failed(tf!("图片过大（{}），请下载后查看", size_text(chunk.size)));
            return false;
        }
        let data = base64::engine::general_purpose::STANDARD.decode(&chunk.data);
        match data {
            Ok(data) if chunk.offset == self.received() && !data.is_empty() => {
                self.bytes.extend_from_slice(&data);
            }
            _ => {
                self.failed(tr("服务器响应异常").into());
                return false;
            }
        }
        if self.received() >= chunk.size {
            self.done = true;
            return false;
        }
        true
    }

    pub fn failed(&mut self, error: String) {
        self.error = Some(error);
    }

    fn decode(&mut self, ctx: &egui::Context) {
        let image = image::load_from_memory(&self.bytes).map(|i| {
            if i.width().max(i.height()) > MAX_SIDE {
                i.thumbnail(MAX_SIDE, MAX_SIDE)
            } else {
                i
            }
        });
        match image {
            Ok(i) => {
                let size = [i.width() as usize, i.height() as usize];
                let pixels = ColorImage::from_rgba_unmultiplied(size, i.to_rgba8().as_raw());
                let texture = ctx.load_texture(
                    format!("preview:{}", self.path),
                    pixels,
                    egui::TextureOptions::LINEAR,
                );
                self.texture = Some((texture, size));
                // 解码后不再需要原始数据
                self.bytes = Vec::new();
            }
            Err(_) => self.error = Some(tr("无法预览此图片，格式不支持或文件已损坏").into()),
        }
    }
}

pub fn view(_s: &mut Session, ui: &mut Ui, v: &mut ImageView) {
    dock::pane_title(ui, &v.title());
    widgets::muted(ui, &v.path);
    if let Some(error) = &v.error {
        let color = theme::palette(ui).bad;
        ui.add(egui::Label::new(egui::RichText::new(error).color(color)).wrap());
        return;
    }
    if v.done && v.texture.is_none() {
        v.decode(ui.ctx());
        if v.error.is_some() {
            return;
        }
    }
    let Some((texture, size)) = v.texture.clone() else {
        ui.horizontal(|ui| {
            ui.spinner();
            widgets::muted(ui, tr("正在读取图片…"));
        });
        return;
    };
    ui.horizontal_wrapped(|ui| {
        widgets::muted(ui, tf!("{} × {} 像素", size[0], size[1]));
        ui.radio_value(&mut v.fit, true, tr("适应窗口"));
        ui.radio_value(&mut v.fit, false, tr("原始大小"));
    });
    ui.add_space(4.0);
    let natural = egui::vec2(size[0] as f32, size[1] as f32);
    egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
        let shown = if v.fit {
            let room = ui.available_size() - egui::vec2(12.0, 12.0);
            natural * (room.x / natural.x).min(room.y / natural.y).clamp(0.0, 1.0)
        } else {
            natural
        };
        ui.image(egui::load::SizedTexture::new(texture.id(), shown));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(data: &[u8], offset: u64, size: u64) -> FileChunk {
        FileChunk {
            data: base64::engine::general_purpose::STANDARD.encode(data),
            offset,
            size,
            modified: 0,
        }
    }

    #[test]
    fn recognises_images_and_assembles_chunks() {
        assert!(is_image("/a/B.PNG") && is_image("x.jpeg") && !is_image("x.txt"));
        let mut v = ImageView::new("/a.png".into());
        assert!(v.push(&chunk(b"ab", 0, 4)));
        assert_eq!(v.received(), 2);
        // 偏移不连续视为异常
        assert!(!v.push(&chunk(b"cd", 3, 4)));
        assert!(v.error.is_some());
        let mut v = ImageView::new("/a.png".into());
        assert!(v.push(&chunk(b"ab", 0, 4)));
        assert!(!v.push(&chunk(b"cd", 2, 4)));
        assert!(v.done && v.error.is_none());
        let mut big = ImageView::new("/b.png".into());
        assert!(!big.push(&chunk(b"a", 0, MAX_SIZE + 1)) && big.error.is_some());
    }
}
