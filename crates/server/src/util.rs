use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn random_hex(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("系统随机数不可用: {e}"))?;
    Ok(hex::encode(buf))
}

/// 校验名称：非空、限长、仅含字母数字与 `extra` 中的字符，且不以 `-` 或 `.` 开头。
pub fn check_name(what: &str, s: &str, extra: &str, max: usize) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= max
        && !s.starts_with(['-', '.'])
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c));
    if !ok {
        bail!("{what}无效: {s:?}（仅允许字母、数字和 {extra}，长度 1-{max}）");
    }
    Ok(())
}

/// 原子写入：同目录临时文件 + rename。
pub fn write_atomic(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    let dir = path.parent().context("路径缺少父目录")?;
    let name = path.file_name().context("路径缺少文件名")?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        name.to_string_lossy(),
        random_hex(6)?
    ));
    let res = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        f.write_all(data)?;
        // open() 的 mode 受 umask 影响，这里显式设置
        f.set_permissions(fs::Permissions::from_mode(mode))?;
        f.sync_all()?;
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.with_context(|| format!("写入 {} 失败", path.display()))
}

pub fn ensure_dir(path: &Path, mode: u32) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("创建目录 {} 失败", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// 读取文件末尾最多 `lines` 行（最多回看 512 KiB）。
pub fn tail_file(path: &Path, lines: u32) -> Result<String> {
    const WINDOW: u64 = 512 * 1024;
    let mut f = fs::File::open(path).with_context(|| format!("打开 {} 失败", path.display()))?;
    let len = f.metadata()?.len();
    let start = len.saturating_sub(WINDOW);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.take(WINDOW).read_to_end(&mut buf)?;
    Ok(last_lines(&String::from_utf8_lossy(&buf), lines))
}

pub fn last_lines(text: &str, lines: u32) -> String {
    let all: Vec<&str> = text.lines().collect();
    let skip = all.len().saturating_sub(lines.clamp(1, 5000) as usize);
    all[skip..].join("\n")
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// UTC 时间戳，格式 `YYYYmmdd-HHMMSS`
pub fn timestamp(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    // Howard Hinnant 的 civil_from_days 算法
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps() {
        assert_eq!(timestamp(0), "19700101-000000");
        assert_eq!(timestamp(951_827_696), "20000229-123456");
    }

    #[test]
    fn names() {
        assert!(check_name("名称", "my_app-1", "_-", 32).is_ok());
        for bad in ["", "-x", ".x", "a b", "a;b", "a/b", "中文"] {
            assert!(check_name("名称", bad, "_-.", 32).is_err(), "{bad}");
        }
    }

    #[test]
    fn lines() {
        assert_eq!(last_lines("a\nb\nc\n", 2), "b\nc");
    }
}
