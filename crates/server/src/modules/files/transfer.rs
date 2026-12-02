//! 分块上传与下载。

use super::{exists, follow, locate, open_regular, writable};
use crate::modules::Context;
use crate::util;
use anyhow::{bail, Context as _, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ops_proto::{FileChunk, FILE_CHUNK};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 超过这个时间没有继续写入的半成品视为放弃
const STALE: Duration = Duration::from_secs(24 * 3600);

pub fn download(ctx: &Context, path: &str, offset: u64) -> Result<FileChunk> {
    let real = follow(ctx, path)?;
    let (mut file, meta) = open_regular(&real)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::with_capacity(FILE_CHUNK);
    file.take(FILE_CHUNK as u64).read_to_end(&mut data)?;
    Ok(FileChunk {
        data: STANDARD.encode(data),
        offset,
        size: meta.len(),
        modified: meta.mtime(),
    })
}

fn partial(target: &Path, id: &str) -> Result<PathBuf> {
    util::check_name("上传编号", id, "", 32)?;
    let name = target
        .file_name()
        .and_then(|n| n.to_str())
        .context("文件名无效")?;
    // 文件名可能很长，半成品名只保留一部分
    let short: String = name.chars().take(60).collect();
    Ok(target.with_file_name(format!(".{short}.{id}.opsd-upload")))
}

/// 清理同一目录里长时间未完成的上传
fn sweep(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let ours = entry
            .file_name()
            .to_string_lossy()
            .ends_with(".opsd-upload");
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| SystemTime::now().duration_since(t).is_ok_and(|a| a > STALE));
        if ours && old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// 写入一块数据。`done` 为最后一块，届时改名为目标文件。
pub fn upload(
    ctx: &Context,
    path: &str,
    id: &str,
    offset: u64,
    data: &str,
    done: bool,
    overwrite: bool,
) -> Result<String> {
    let target = locate(ctx, path)?;
    writable(&target)?;
    let part = partial(&target, id)?;
    let existing = target.symlink_metadata().ok();
    if let Some(meta) = &existing {
        if !overwrite {
            bail!("{path} 已存在");
        }
        if !meta.is_file() {
            bail!("只能覆盖普通文件");
        }
    }
    let bytes = STANDARD.decode(data).context("数据编码错误")?;
    if bytes.len() > FILE_CHUNK {
        bail!("数据块过大");
    }
    let mut file = if offset == 0 {
        if let Some(dir) = target.parent() {
            sweep(dir);
        }
        // 独占创建，不会写到事先放置的链接上
        let _ = fs::remove_file(&part);
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&part)
            .with_context(|| format!("无法写入 {path}"))?
    } else {
        fs::OpenOptions::new()
            .append(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&part)
            .context("上传已中断，请重新开始")?
    };
    if file.metadata()?.len() != offset {
        bail!("数据块顺序错误，请重新上传");
    }
    file.write_all(&bytes)?;
    if !done {
        return Ok(String::new());
    }
    file.sync_all()?;
    // 覆盖时沿用原权限与属主
    let mode = existing.as_ref().map_or(0o644, |m| m.mode() & 0o7777);
    if let Some(meta) = &existing {
        let _ = std::os::unix::fs::fchown(&file, Some(meta.uid()), Some(meta.gid()));
    }
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    if !overwrite && exists(&target) {
        bail!("{path} 已存在");
    }
    fs::rename(&part, &target).context("保存上传文件失败")?;
    Ok(format!("已上传 {path}"))
}

/// 放弃上传，删除半成品
pub fn abort(ctx: &Context, path: &str, id: &str) -> Result<String> {
    let target = locate(ctx, path)?;
    let _ = fs::remove_file(partial(&target, id)?);
    Ok("已取消上传".into())
}
