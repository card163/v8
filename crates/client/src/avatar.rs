//! 账户头像：选择图片后居中裁成正方形并缩小，保存在本机配置目录（每个服务器账号一张）。

use crate::profiles;
use anyhow::{bail, Context, Result};
use eframe::egui::ColorImage;
use image::imageops::{self, FilterType};
use image::RgbaImage;
use ops_client::i18n::tr;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// 头像每次保存或移除后加一，供各处纹理缓存判断是否过期
static GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

/// 保存的边长上限（像素）
const SIZE: u32 = 256;
const MIN_SIDE: u32 = 16;
const MAX_FILE: u64 = 30 * 1024 * 1024;

/// 居中裁成正方形，边长超过上限时缩小
pub fn crop(bytes: &[u8]) -> Result<RgbaImage> {
    let image = image::load_from_memory(bytes)
        .context(tr("无法识别图片格式"))?
        .to_rgba8();
    let (w, h) = image.dimensions();
    if w < MIN_SIDE || h < MIN_SIDE {
        bail!("{}", tr("图片太小，至少需要 16×16 像素"));
    }
    let side = w.min(h);
    let square = imageops::crop_imm(&image, (w - side) / 2, (h - side) / 2, side, side).to_image();
    let target = side.min(SIZE);
    if target == side {
        return Ok(square);
    }
    Ok(imageops::resize(
        &square,
        target,
        target,
        FilterType::Lanczos3,
    ))
}

fn file(address: &str, username: &str) -> Result<PathBuf> {
    let digest = Sha256::digest(format!("{address}\n{username}"));
    let name: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    Ok(profiles::config_dir()?
        .join("avatars")
        .join(format!("{name}.png")))
}

fn color_image(image: &RgbaImage) -> ColorImage {
    let size = [image.width() as usize, image.height() as usize];
    ColorImage::from_rgba_unmultiplied(size, image.as_raw())
}

pub fn load(address: &str, username: &str) -> Option<ColorImage> {
    let bytes = std::fs::read(file(address, username).ok()?).ok()?;
    let image = image::load_from_memory(&bytes).ok()?.to_rgba8();
    Some(color_image(&image))
}

/// 从图片文件生成并保存头像
pub fn save(address: &str, username: &str, source: &Path) -> Result<ColorImage> {
    let meta = std::fs::metadata(source).context(tr("无法读取图片文件"))?;
    if meta.len() > MAX_FILE {
        bail!("{}", tr("图片文件过大，最大 30 MB"));
    }
    let bytes = std::fs::read(source).context(tr("无法读取图片文件"))?;
    let cropped = crop(&bytes)?;
    let path = file(address, username)?;
    std::fs::create_dir_all(path.parent().context(tr("路径无效"))?)?;
    let tmp = path.with_extension("tmp");
    cropped
        .save_with_format(&tmp, image::ImageFormat::Png)
        .context(tr("无法保存头像"))?;
    std::fs::rename(&tmp, &path)?;
    GENERATION.fetch_add(1, Ordering::Relaxed);
    Ok(color_image(&cropped))
}

pub fn remove(address: &str, username: &str) {
    if let Ok(path) = file(address, username) {
        let _ = std::fs::remove_file(path);
    }
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let image = RgbaImage::from_fn(w, h, |x, _| image::Rgba([(x % 256) as u8, 0, 0, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    #[test]
    fn crops_to_centered_square() {
        let wide = crop(&png(200, 100)).unwrap();
        assert_eq!(wide.dimensions(), (100, 100));
        // 取中间一段：左侧起点为 x = 50
        assert_eq!(wide.get_pixel(0, 0).0[0], 50);
        let tall = crop(&png(100, 300)).unwrap();
        assert_eq!(tall.dimensions(), (100, 100));
    }

    #[test]
    fn large_images_are_shrunk_and_tiny_ones_rejected() {
        assert_eq!(crop(&png(1000, 600)).unwrap().dimensions(), (256, 256));
        assert!(crop(&png(8, 8)).is_err());
        assert!(crop(b"not an image").is_err());
    }
}
