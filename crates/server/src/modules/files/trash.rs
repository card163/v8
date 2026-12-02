//! 回收站：删除的内容移到 opsd 数据目录下，可恢复到原位置。

use super::{exists, locate, move_path, remove_any, writable};
use crate::modules::Context;
use crate::util;
use anyhow::{bail, Context as _, Result};
use ops_proto::TrashItem;
use std::fs;
use std::path::{Path, PathBuf};

fn root(ctx: &Context) -> PathBuf {
    ctx.paths.data_dir.join("trash")
}

/// 每项占一个目录：`info.json` 与内容 `item`
fn slot(ctx: &Context, id: &str) -> Result<PathBuf> {
    util::check_name("回收站编号", id, "-", 64)?;
    let dir = root(ctx).join(id);
    if !dir.is_dir() {
        bail!("回收站中没有该项目");
    }
    Ok(dir)
}

fn info(dir: &Path) -> Result<TrashItem> {
    Ok(serde_json::from_slice(&fs::read(dir.join("info.json"))?)?)
}

pub fn put(ctx: &Context, path: &Path) -> Result<()> {
    let meta = path.symlink_metadata()?;
    let id = format!("{}-{}", util::unix_now(), util::random_hex(4)?);
    util::ensure_dir(&root(ctx), 0o700)?;
    let dir = root(ctx).join(&id);
    util::ensure_dir(&dir, 0o700)?;
    let item = TrashItem {
        id,
        path: path.to_string_lossy().into_owned(),
        is_dir: meta.is_dir(),
        size: if meta.is_dir() { 0 } else { meta.len() },
        deleted_at: util::unix_now(),
    };
    util::write_atomic(&dir.join("info.json"), &serde_json::to_vec(&item)?, 0o600)?;
    if let Err(e) = move_path(path, &dir.join("item")) {
        let _ = fs::remove_dir_all(&dir);
        return Err(e);
    }
    Ok(())
}

pub fn list(ctx: &Context) -> Result<Vec<TrashItem>> {
    let mut items: Vec<TrashItem> = fs::read_dir(root(ctx))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| info(&e.path()).ok())
        .collect();
    items.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at).then(b.id.cmp(&a.id)));
    Ok(items)
}

pub fn restore(ctx: &Context, id: &str) -> Result<String> {
    let dir = slot(ctx, id)?;
    let item = info(&dir)?;
    let target = locate(ctx, &item.path).context("原目录已不存在，请先重建目录")?;
    writable(&target)?;
    if exists(&target) {
        bail!("{} 已存在，请先改名或移走", item.path);
    }
    move_path(&dir.join("item"), &target)?;
    fs::remove_dir_all(&dir)?;
    Ok(format!("已恢复到 {}", item.path))
}

pub fn purge(ctx: &Context, id: Option<&str>) -> Result<String> {
    let dirs: Vec<PathBuf> = match id {
        Some(id) => vec![slot(ctx, id)?],
        None => list(ctx)?.iter().map(|i| root(ctx).join(&i.id)).collect(),
    };
    for dir in &dirs {
        remove_any(dir)?;
    }
    Ok(format!("已彻底删除 {} 项", dirs.len()))
}
