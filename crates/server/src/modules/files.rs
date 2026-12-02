//! 服务器文件管理。
//!
//! 能登录的账号本就等同 root，这里的限制用于防止误操作和凭据外泄：
//! opsd 自身的私密目录不可访问；系统关键路径不可删除、移动或改权限。
//! 写入一律“临时文件 + 改名”或独占创建，递归操作不跟随符号链接。

mod transfer;
mod trash;

pub use transfer::{download, upload};
pub use trash::list as trash_list;

use super::Context;
use crate::exec::{self, LONG_TIMEOUT};
use crate::util;
use anyhow::{bail, Context as _, Result};
use ops_proto::{ArchiveFormat, FileEntry, FileKind, FileListing, FileOp, TextFile, MAX_EDIT_SIZE};
use sha2::{Digest, Sha256};
use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

const MAX_ENTRIES: usize = 5000;
const MAX_SEARCH_RESULTS: usize = 500;
const MAX_SEARCH_VISITS: usize = 200_000;
const MAX_PATHS: usize = 1000;

/// 这些伪文件系统只能浏览
const VIRTUAL: [&str; 3] = ["/proc", "/sys", "/dev"];

/// 删除、移动或改权限会让系统无法使用的路径
const CRITICAL: [&str; 9] = [
    "/etc/passwd",
    "/etc/shadow",
    "/etc/group",
    "/etc/gshadow",
    "/etc/fstab",
    "/etc/ssh",
    "/etc/sudoers",
    "/var/lib",
    "/var/log",
];

/// 校验格式并规整路径（不解析符号链接）
fn clean(path: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    if !p.is_absolute() || path.contains('\0') || path.len() > 4096 {
        bail!("需要服务器上的绝对路径");
    }
    if p.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!("路径中不能包含 ..");
    }
    Ok(p.components().collect())
}

fn inside_private(ctx: &Context, path: &Path) -> bool {
    ctx.private_paths()
        .iter()
        .any(|p| path.starts_with(p) || fs::canonicalize(p).is_ok_and(|c| path.starts_with(c)))
}

/// 解析父目录中的符号链接，最后一级保持原样（操作链接本身）
fn locate(ctx: &Context, path: &str) -> Result<PathBuf> {
    let p = clean(path)?;
    let resolved = match (p.parent(), p.file_name()) {
        (Some(parent), Some(name)) => fs::canonicalize(parent)
            .with_context(|| format!("目录 {} 不存在", parent.display()))?
            .join(name),
        _ => PathBuf::from("/"),
    };
    if inside_private(ctx, &resolved) {
        bail!("opsd 自身的数据与凭据目录不开放访问");
    }
    Ok(resolved)
}

/// 解析全部符号链接，用于读取内容或进入目录
fn follow(ctx: &Context, path: &str) -> Result<PathBuf> {
    let located = locate(ctx, path)?;
    let real = fs::canonicalize(&located).with_context(|| format!("{path} 不存在"))?;
    if inside_private(ctx, &real) {
        bail!("opsd 自身的数据与凭据目录不开放访问");
    }
    Ok(real)
}

fn is_virtual(path: &Path) -> bool {
    VIRTUAL.iter().any(|v| path.starts_with(v))
}

/// 可在其中创建或修改内容
fn writable(path: &Path) -> Result<()> {
    if is_virtual(path) {
        bail!("{} 是系统虚拟目录，不能修改", path.display());
    }
    Ok(())
}

/// 可以删除、移动或改权限
fn alterable(ctx: &Context, path: &Path) -> Result<()> {
    writable(path)?;
    // 根目录、一级目录、/usr 下的一级目录
    let depth = path.components().count();
    let system = depth <= 2
        || (path.starts_with("/usr") && depth <= 3)
        || CRITICAL.iter().any(|c| path == Path::new(c));
    // 包含 opsd 私密内容（含程序本身）的上级目录
    let holds_opsd = ctx.private_paths().iter().any(|p| p.starts_with(path));
    if system || holds_opsd {
        bail!("{} 是系统关键路径，不允许此操作", path.display());
    }
    Ok(())
}

fn file_name_ok(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\0'])
        || name.len() > 255
    {
        bail!("名称无效: {name:?}");
    }
    Ok(())
}

fn account_name(id: u32, group: bool) -> String {
    let mut buf = vec![0 as libc::c_char; 4096];
    // SAFETY: 指针在调用期间有效，仅在 result 非空时读取名称
    let name = unsafe {
        if group {
            let mut entry = std::mem::MaybeUninit::<libc::group>::uninit();
            let mut result = std::ptr::null_mut();
            let rc = libc::getgrgid_r(
                id,
                entry.as_mut_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            );
            (rc == 0 && !result.is_null()).then(|| {
                std::ffi::CStr::from_ptr(entry.assume_init().gr_name)
                    .to_string_lossy()
                    .into_owned()
            })
        } else {
            let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
            let mut result = std::ptr::null_mut();
            let rc = libc::getpwuid_r(
                id,
                entry.as_mut_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            );
            (rc == 0 && !result.is_null()).then(|| {
                std::ffi::CStr::from_ptr(entry.assume_init().pw_name)
                    .to_string_lossy()
                    .into_owned()
            })
        }
    };
    name.unwrap_or_else(|| id.to_string())
}

/// 用户名与组名缓存，避免每个条目都查询
#[derive(Default)]
struct Names(std::collections::HashMap<(u32, bool), String>);

impl Names {
    fn get(&mut self, id: u32, group: bool) -> String {
        self.0
            .entry((id, group))
            .or_insert_with(|| account_name(id, group))
            .clone()
    }
}

fn entry(path: &Path, name: String, names: &mut Names) -> Option<FileEntry> {
    let own = path.symlink_metadata().ok()?;
    let link = own
        .file_type()
        .is_symlink()
        .then(|| fs::read_link(path).ok())
        .flatten()
        .map(|t| t.to_string_lossy().into_owned());
    let meta = if link.is_some() {
        fs::metadata(path).unwrap_or_else(|_| own.clone())
    } else {
        own.clone()
    };
    let kind = if meta.is_dir() {
        FileKind::Dir
    } else if meta.is_file() {
        FileKind::File
    } else {
        FileKind::Other
    };
    Some(FileEntry {
        name,
        kind,
        link,
        size: meta.len(),
        mode: meta.mode() & 0o7777,
        owner: names.get(own.uid(), false),
        group: names.get(own.gid(), true),
        modified: own.mtime(),
    })
}

/// (可用字节, 总字节)
fn disk(path: &Path) -> (u64, u64) {
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else {
        return (0, 0);
    };
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: 路径以 NUL 结尾，成功时结构体已初始化
    unsafe {
        if libc::statvfs(c.as_ptr(), info.as_mut_ptr()) != 0 {
            return (0, 0);
        }
        let info = info.assume_init();
        #[allow(clippy::unnecessary_cast)]
        let unit = info.f_frsize as u64;
        #[allow(clippy::unnecessary_cast)]
        (
            (info.f_bavail as u64).saturating_mul(unit),
            (info.f_blocks as u64).saturating_mul(unit),
        )
    }
}

pub fn list(ctx: &Context, path: &str) -> Result<FileListing> {
    let dir = follow(ctx, path)?;
    if !dir.is_dir() {
        bail!("{path} 不是目录");
    }
    let mut names = Names::default();
    let mut entries = Vec::new();
    let mut truncated = false;
    for item in fs::read_dir(&dir).with_context(|| format!("无法读取 {}", dir.display()))? {
        let item = item?;
        if entries.len() >= MAX_ENTRIES {
            truncated = true;
            break;
        }
        let name = item.file_name().to_string_lossy().into_owned();
        entries.extend(entry(&item.path(), name, &mut names));
    }
    entries.sort_by_cached_key(|e| (e.kind != FileKind::Dir, e.name.to_lowercase()));
    let (disk_free, disk_total) = disk(&dir);
    Ok(FileListing {
        path: dir.to_string_lossy().into_owned(),
        entries,
        truncated,
        disk_free,
        disk_total,
        utc_offset: chrono::Local::now().offset().local_minus_utc(),
    })
}

/// 在目录及其子目录中按名称查找，不进入符号链接与虚拟目录
pub fn search(ctx: &Context, path: &str, query: &str) -> Result<FileListing> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        bail!("请填写要搜索的名称");
    }
    let mut listing = list(ctx, path)?;
    let root = PathBuf::from(&listing.path);
    let mut names = Names::default();
    let mut found = Vec::new();
    let mut visited = 0;
    let mut queue = std::collections::VecDeque::from([root]);
    listing.truncated = false;
    'walk: while let Some(dir) = queue.pop_front() {
        let Ok(items) = fs::read_dir(&dir) else {
            continue;
        };
        for item in items.flatten() {
            visited += 1;
            let child = item.path();
            if visited > MAX_SEARCH_VISITS || found.len() >= MAX_SEARCH_RESULTS {
                listing.truncated = true;
                break 'walk;
            }
            if inside_private(ctx, &child) || is_virtual(&child) {
                continue;
            }
            let name = item.file_name().to_string_lossy().to_lowercase();
            if name.contains(&needle) {
                let full = child.to_string_lossy().into_owned();
                found.extend(entry(&child, full, &mut names));
            }
            if item.file_type().is_ok_and(|t| t.is_dir()) {
                queue.push_back(child);
            }
        }
    }
    listing.entries = found;
    Ok(listing)
}

fn revision(data: &[u8]) -> String {
    hex::encode(&Sha256::digest(data)[..16])
}

/// 打开普通文件读取。非阻塞打开可避免在管道上挂起。
fn open_regular(path: &Path) -> Result<(fs::File, fs::Metadata)> {
    if is_virtual(path) {
        bail!("不支持读取系统虚拟目录中的文件");
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("无法打开 {}", path.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("只能读取普通文件");
    }
    Ok((file, meta))
}

fn read_bytes(path: &Path) -> Result<Vec<u8>> {
    let (file, meta) = open_regular(path)?;
    if meta.len() > MAX_EDIT_SIZE {
        bail!("文件超过 1 MB，请下载后编辑");
    }
    let mut data = Vec::new();
    file.take(MAX_EDIT_SIZE + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_EDIT_SIZE {
        bail!("文件超过 1 MB，请下载后编辑");
    }
    Ok(data)
}

pub fn read(ctx: &Context, path: &str) -> Result<TextFile> {
    let real = follow(ctx, path)?;
    let data = read_bytes(&real)?;
    let revision = revision(&data);
    let content = String::from_utf8(data)
        .ok()
        .filter(|t| !t.contains('\0'))
        .context("不是文本文件，无法在线编辑")?;
    Ok(TextFile {
        path: path.to_string(),
        content,
        revision,
    })
}

fn save(ctx: &Context, path: &str, content: &str, expected: &str) -> Result<String> {
    if content.len() as u64 > MAX_EDIT_SIZE {
        bail!("内容超过 1 MB");
    }
    // 编辑链接时写入它指向的文件，保留链接
    let real = follow(ctx, path)?;
    writable(&real)?;
    let meta = real.metadata()?;
    if revision(&read_bytes(&real)?) != expected {
        bail!("文件已被其他操作修改，请重新打开后再编辑");
    }
    let mode = meta.mode() & 0o7777;
    util::write_atomic(&real, content.as_bytes(), mode)?;
    // 改名替换会换成当前用户所有，恢复原属主
    let _ = std::os::unix::fs::lchown(&real, Some(meta.uid()), Some(meta.gid()));
    fs::set_permissions(&real, fs::Permissions::from_mode(mode))?;
    Ok("已保存".into())
}

pub async fn size(ctx: &Context, path: &str) -> Result<String> {
    let real = follow(ctx, path)?;
    let target = real.to_str().context("路径无效")?;
    let out = exec::run("du", &["-skx", "--", target], LONG_TIMEOUT).await?;
    let kb: u64 = out
        .stdout
        .split_whitespace()
        .next()
        .and_then(|v| v.parse().ok())
        .context("无法计算大小")?;
    Ok((kb * 1024).to_string())
}

fn each(paths: &[String]) -> Result<()> {
    if paths.is_empty() || paths.len() > MAX_PATHS {
        bail!("请选择 1 到 {MAX_PATHS} 项");
    }
    Ok(())
}

/// 递归复制，符号链接按链接复制
fn copy_tree(from: &Path, to: &Path, depth: u32) -> Result<()> {
    if depth > 200 {
        bail!("目录层级过深");
    }
    let meta = from.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
    } else if meta.is_dir() {
        fs::create_dir(to).with_context(|| format!("创建 {} 失败", to.display()))?;
        for item in fs::read_dir(from)? {
            let item = item?;
            copy_tree(&item.path(), &to.join(item.file_name()), depth + 1)?;
        }
        fs::set_permissions(to, meta.permissions())?;
    } else if meta.is_file() {
        let (mut source, _) = open_regular(from)?;
        let mut target = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(meta.mode() & 0o7777)
            .open(to)
            .with_context(|| format!("创建 {} 失败", to.display()))?;
        std::io::copy(&mut source, &mut target)?;
        target.set_permissions(meta.permissions())?;
    } else {
        bail!("{} 不是普通文件或目录，无法复制", from.display());
    }
    // 非 root 时改属主会失败，忽略
    let _ = std::os::unix::fs::lchown(to, Some(meta.uid()), Some(meta.gid()));
    Ok(())
}

fn remove_any(path: &Path) -> Result<()> {
    let meta = path.symlink_metadata()?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
    .with_context(|| format!("删除 {} 失败", path.display()))
}

/// 移动；跨文件系统时复制后删除
fn move_path(from: &Path, to: &Path) -> Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            if let Err(e) = copy_tree(from, to, 0) {
                let _ = remove_any(to);
                return Err(e);
            }
            remove_any(from)
        }
        Err(e) => Err(e).with_context(|| format!("移动 {} 失败", from.display())),
    }
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn transfer_items(ctx: &Context, paths: &[String], target: &str, remove: bool) -> Result<String> {
    each(paths)?;
    let into = follow(ctx, target)?;
    writable(&into)?;
    if !into.is_dir() {
        bail!("目标不是目录");
    }
    // 先全部校验，避免做到一半才发现问题
    let mut plan = Vec::new();
    for path in paths {
        let from = locate(ctx, path)?;
        if !exists(&from) {
            bail!("{path} 不存在");
        }
        if remove {
            alterable(ctx, &from)?;
        } else {
            writable(&from)?;
            // 复制目录时不能把 opsd 的私密内容一起带出来
            if ctx.private_paths().iter().any(|p| p.starts_with(&from)) {
                bail!("{path} 包含 opsd 的私密目录，不能整体复制");
            }
        }
        if into.starts_with(&from) {
            bail!("不能把目录放进它自身");
        }
        let mut to = into.join(from.file_name().context("路径无效")?);
        if exists(&to) {
            if remove {
                bail!("{} 已存在", to.display());
            }
            to = free_name(&to)?;
        }
        plan.push((from, to));
    }
    for (from, to) in &plan {
        if remove {
            move_path(from, to)?;
        } else {
            copy_tree(from, to, 0)?;
        }
    }
    let verb = if remove { "移动" } else { "复制" };
    Ok(format!("已{verb} {} 项", plan.len()))
}

/// 同名时追加“副本”序号
fn free_name(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("名称无效")?;
    for i in 1..1000 {
        let candidate = path.with_file_name(format!("{name}.副本{i}"));
        if !exists(&candidate) {
            return Ok(candidate);
        }
    }
    bail!("同名文件过多")
}

fn lookup_group(name: &str) -> Result<u32> {
    util::check_name("用户组", name, "_.-", 32)?;
    let c = CString::new(name)?;
    let mut entry = std::mem::MaybeUninit::<libc::group>::uninit();
    let mut result = std::ptr::null_mut();
    let mut buf = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: 指针在调用期间有效，仅在 result 非空时读取
    unsafe {
        let rc = libc::getgrnam_r(
            c.as_ptr(),
            entry.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if rc != 0 || result.is_null() {
            bail!("用户组 {name} 不存在");
        }
        Ok(entry.assume_init().gr_gid)
    }
}

fn apply_permissions(path: &Path, mode: u32, uid: u32, gid: u32, recursive: bool) -> Result<u64> {
    let meta = path.symlink_metadata()?;
    if meta.file_type().is_symlink() {
        // 链接本身没有权限位，只改属主，绝不跟随
        std::os::unix::fs::lchown(path, Some(uid), Some(gid))?;
        return Ok(1);
    }
    if !meta.is_dir() && !meta.is_file() {
        return Ok(0);
    }
    let mut count = 0;
    if recursive && meta.is_dir() {
        for item in fs::read_dir(path)? {
            count += apply_permissions(&item?.path(), mode, uid, gid, true)?;
        }
    }
    // 通过不跟随链接打开的描述符修改，避免被替换成链接后改到别处
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("无法打开 {}", path.display()))?;
    if meta.uid() != uid || meta.gid() != gid {
        std::os::unix::fs::fchown(&file, Some(uid), Some(gid))
            .with_context(|| format!("修改 {} 的属主失败", path.display()))?;
    }
    // 改属主会清除特殊权限位，因此权限最后设置
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    Ok(count + 1)
}

fn permissions(
    ctx: &Context,
    paths: &[String],
    mode: &str,
    owner: &str,
    group: &str,
    recursive: bool,
) -> Result<String> {
    each(paths)?;
    let valid = matches!(mode.len(), 3 | 4) && mode.chars().all(|c| ('0'..='7').contains(&c));
    if !valid {
        bail!("权限需为 3 到 4 位八进制数字，如 755");
    }
    let mode = u32::from_str_radix(mode, 8)?;
    let uid = super::jobs::user_id(owner)?;
    let gid = lookup_group(group)?;
    let targets = paths
        .iter()
        .map(|p| {
            let t = locate(ctx, p)?;
            alterable(ctx, &t)?;
            if recursive && ctx.private_paths().iter().any(|x| x.starts_with(&t)) {
                bail!("{p} 包含 opsd 的私密目录");
            }
            Ok(t)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut count = 0;
    for t in &targets {
        count += apply_permissions(t, mode, uid, gid, recursive)?;
    }
    Ok(format!("已修改 {count} 项的权限"))
}

async fn compress(
    ctx: &Context,
    paths: &[String],
    archive: &str,
    format: ArchiveFormat,
) -> Result<String> {
    each(paths)?;
    let output = locate(ctx, archive)?;
    writable(&output)?;
    if exists(&output) {
        bail!("{} 已存在", output.display());
    }
    let mut parent: Option<PathBuf> = None;
    let mut names = Vec::new();
    for path in paths {
        let item = locate(ctx, path)?;
        writable(&item)?;
        if ctx.private_paths().iter().any(|p| p.starts_with(&item)) {
            bail!("{path} 包含 opsd 的私密目录，不能打包");
        }
        if !exists(&item) || output.starts_with(&item) {
            bail!("{path} 不存在，或压缩包位于被压缩的目录内");
        }
        let dir = item.parent().context("路径无效")?.to_path_buf();
        if parent.get_or_insert_with(|| dir.clone()) != &dir {
            bail!("一次只能压缩同一目录中的项目");
        }
        let name = item
            .file_name()
            .and_then(|n| n.to_str())
            .context("名称无效")?;
        // 以 ./ 开头，避免文件名被当作命令选项
        names.push(format!("./{name}"));
    }
    let parent = parent.context("没有可压缩的项目")?;
    let output_text = output.to_str().context("路径无效")?;
    let (program, mut args): (&str, Vec<&str>) = match format {
        ArchiveFormat::TarGz => ("tar", vec!["-czf", output_text]),
        // -y 保留符号链接
        ArchiveFormat::Zip => ("zip", vec!["-qry", output_text]),
    };
    args.extend(names.iter().map(String::as_str));
    let mut cmd = exec::command(program)?;
    cmd.args(&args).current_dir(&parent);
    let result = exec::run_command(cmd, None, LONG_TIMEOUT)
        .await
        .and_then(|out| exec::ensure_success(program, &out));
    if let Err(e) = result {
        let _ = fs::remove_file(&output);
        return Err(e);
    }
    Ok(format!("已生成 {}", output.display()))
}

async fn extract(ctx: &Context, archive: &str, target: &str) -> Result<String> {
    let source = follow(ctx, archive)?;
    let into = locate(ctx, target)?;
    writable(&into)?;
    if !exists(&into) {
        fs::create_dir(&into).with_context(|| format!("创建 {} 失败", into.display()))?;
    }
    let into = follow(ctx, into.to_str().context("路径无效")?)?;
    // 解压到系统目录会覆盖系统文件
    alterable(ctx, &into)?;
    let name = source.to_string_lossy().to_lowercase();
    let source_text = source.to_str().context("路径无效")?;
    let into_text = into.to_str().context("路径无效")?;
    let tar = [
        ".tar", ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tar.xz", ".txz",
    ];
    let (program, args): (&str, Vec<&str>) = if tar.iter().any(|s| name.ends_with(s)) {
        (
            "tar",
            vec![
                "-xf",
                source_text,
                "--no-same-owner",
                "--keep-old-files",
                "-C",
                into_text,
            ],
        )
    } else if name.ends_with(".zip") {
        // -n 不覆盖已有文件
        ("unzip", vec!["-qn", source_text, "-d", into_text])
    } else {
        bail!("只支持 zip 与 tar 系列压缩包");
    };
    let out = exec::run(program, &args, LONG_TIMEOUT).await?;
    exec::ensure_success(program, &out).context("解压失败（已有同名文件时不会覆盖）")?;
    Ok(format!("已解压到 {}", into.display()))
}

pub async fn operate(ctx: &Context, op: FileOp) -> Result<String> {
    match op {
        FileOp::Create { path, dir } => {
            let target = locate(ctx, &path)?;
            writable(&target)?;
            file_name_ok(target.file_name().and_then(|n| n.to_str()).unwrap_or(""))?;
            if exists(&target) {
                bail!("{path} 已存在");
            }
            if dir {
                fs::create_dir(&target)?;
                fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
            } else {
                util::write_atomic(&target, b"", 0o644)?;
            }
            Ok(format!("已创建 {path}"))
        }
        FileOp::Rename { path, name } => {
            file_name_ok(&name)?;
            let from = locate(ctx, &path)?;
            alterable(ctx, &from)?;
            let to = locate(
                ctx,
                from.with_file_name(&name).to_str().context("路径无效")?,
            )?;
            if exists(&to) {
                bail!("{name} 已存在");
            }
            fs::rename(&from, &to).context("重命名失败")?;
            Ok(format!("已重命名为 {name}"))
        }
        FileOp::Transfer {
            paths,
            target,
            remove_source,
        } => transfer_items(ctx, &paths, &target, remove_source),
        FileOp::Delete { paths, permanent } => {
            each(&paths)?;
            let targets = paths
                .iter()
                .map(|p| {
                    let t = locate(ctx, p)?;
                    alterable(ctx, &t)?;
                    if !exists(&t) {
                        bail!("{p} 不存在");
                    }
                    Ok(t)
                })
                .collect::<Result<Vec<_>>>()?;
            for t in &targets {
                if permanent {
                    remove_any(t)?;
                } else {
                    trash::put(ctx, t)?;
                }
            }
            let how = if permanent {
                "永久删除"
            } else {
                "移入回收站"
            };
            Ok(format!("已{how} {} 项", targets.len()))
        }
        FileOp::Permissions {
            paths,
            mode,
            owner,
            group,
            recursive,
        } => permissions(ctx, &paths, &mode, &owner, &group, recursive),
        FileOp::Compress {
            paths,
            archive,
            format,
        } => compress(ctx, &paths, &archive, format).await,
        FileOp::Extract { archive, target } => extract(ctx, &archive, &target).await,
        FileOp::Save {
            path,
            content,
            revision,
        } => save(ctx, &path, &content, &revision),
        FileOp::Restore { id } => trash::restore(ctx, &id),
        FileOp::Purge { id } => trash::purge(ctx, id.as_deref()),
        FileOp::AbortUpload { path, id } => transfer::abort(ctx, &path, &id),
    }
}

#[cfg(test)]
mod tests;
