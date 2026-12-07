//! 纯文本格式化函数。

use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{Request, Schedule};

/// 从版本输出中提取版本号，例如 `nginx version: nginx/1.24.0 (Ubuntu)` -> `1.24.0`
pub fn short_version(full: &str) -> String {
    // MariaDB / MySQL 5.x 的第一个数字是客户端协议版本，发行版本在 Distrib 之后
    let text = full.split_once("Distrib ").map_or(full, |(_, rest)| rest);
    text.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|t| t.trim_matches('.'))
        .find(|t| t.contains('.'))
        .unwrap_or("")
        .to_string()
}

/// 用日常语言描述常见的 cron 表达式；无法概括时返回 `None`
pub fn describe_schedule(schedule: &str) -> Option<String> {
    let mut parts: Vec<&str> = schedule.split_whitespace().collect();
    // 6 段表达式的第一段是秒
    if parts.len() == 6 {
        let second = parts.remove(0);
        if second != "0" {
            if parts.iter().any(|p| !matches!(*p, "*" | "?")) {
                return None;
            }
            return match second {
                "*" => Some(tr("每秒").into()),
                s => s
                    .strip_prefix("*/")
                    .and_then(|n| n.parse::<u32>().ok())
                    .map(|n| tf!("每 {} 秒", n)),
            };
        }
    }
    if let [single] = parts.as_slice() {
        let text = match *single {
            "@reboot" => tr("开机时"),
            "@hourly" => tr("每小时整点"),
            "@daily" => tr("每天 00:00"),
            "@weekly" => tr("每周日 00:00"),
            "@monthly" => tr("每月 1 日 00:00"),
            "@yearly" | "@annually" => tr("每年 1 月 1 日 00:00"),
            _ => return None,
        };
        return Some(text.into());
    }
    let [minute, hour, day, month, weekday] = parts.as_slice() else {
        return None;
    };
    if *month != "*" {
        return None;
    }
    let num = |s: &str, max: u32| s.parse::<u32>().ok().filter(|v| *v <= max);
    let every_day = *day == "*" && *weekday == "*";
    if *hour == "*" && every_day {
        if *minute == "*" {
            return Some(tr("每分钟").into());
        }
        if let Some(n) = minute.strip_prefix("*/").and_then(|n| num(n, 59)) {
            return Some(tf!("每 {} 分钟", n));
        }
        return num(minute, 59).map(|m| tf!("每小时第 {} 分", m));
    }
    let m = num(minute, 59)?;
    if let Some(n) = hour.strip_prefix("*/").and_then(|n| num(n, 23)) {
        return every_day.then(|| tf!("每 {} 小时（第 {} 分）", n, m));
    }
    let time = format!("{:02}:{m:02}", num(hour, 23)?);
    if every_day {
        Some(tf!("每天 {}", time))
    } else if *day == "*" {
        let names = [
            tr("日"),
            tr("一"),
            tr("二"),
            tr("三"),
            tr("四"),
            tr("五"),
            tr("六"),
            tr("日"),
        ];
        let english = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];
        let w = english
            .iter()
            .position(|e| e.eq_ignore_ascii_case(weekday))
            .or_else(|| num(weekday, 7).map(|w| w as usize))?;
        Some(tf!("每周{} {}", names[w], time))
    } else if *weekday == "*" {
        let d = num(day, 31)?;
        Some(tf!("每月 {} 日 {}", d, time))
    } else {
        None
    }
}

pub fn schedule(value: &Schedule) -> String {
    match value {
        Schedule::Manual => tr("仅手动").into(),
        Schedule::Cron(text) => describe_schedule(text).unwrap_or_else(|| text.clone()),
        Schedule::Interval { secs } => {
            let (n, unit) = match *secs {
                s if s % 86400 == 0 => (s / 86400, tr("天")),
                s if s % 3600 == 0 => (s / 3600, tr("小时")),
                s if s % 60 == 0 => (s / 60, tr("分钟")),
                s => (s, tr("秒")),
            };
            tf!("每隔 {} {}", n, unit)
        }
    }
}

pub fn schedule_raw(value: &Schedule) -> String {
    match value {
        Schedule::Cron(text) => format!("cron: {text}"),
        other => schedule(other),
    }
}

/// 按服务器时区显示 `YYYY-MM-DD HH:MM:SS`
pub fn time(unix: i64, utc_offset: i32) -> String {
    let local = unix.saturating_add(i64::from(utc_offset));
    let (days, rem) = (local.div_euclid(86400), local.rem_euclid(86400));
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
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// 省略年份：`MM-DD HH:MM:SS`
pub fn short_time(unix: i64, utc_offset: i32) -> String {
    let full = time(unix, utc_offset);
    full.get(5..).unwrap_or(&full).to_string()
}

pub fn duration(secs: i64) -> String {
    match secs.max(0) {
        0 => tr("不到 1 秒").into(),
        s if s < 60 => tf!("{} 秒", s),
        s if s < 3600 => tf!("{} 分 {} 秒", s / 60, s % 60),
        s => tf!("{} 时 {} 分", s / 3600, s % 3600 / 60),
    }
}

/// 将指纹分为每行 8 组，便于人工核对
pub fn group_fingerprint(fingerprint: &str) -> String {
    fingerprint
        .split(':')
        .collect::<Vec<_>>()
        .chunks(8)
        .map(|line| line.join(":"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn uptime(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs % 86400 / 3600, secs % 3600 / 60);
    if d > 0 {
        tf!("{} 天 {} 小时", d, h)
    } else if h > 0 {
        tf!("{} 小时 {} 分钟", h, m)
    } else {
        tf!("{} 分钟", m)
    }
}

pub fn gib(kb: u64) -> String {
    format!("{:.1} GB", kb as f64 / 1048576.0)
}

/// 将 `Dec 21 04:11:50 2026 +00:00` 转为 `2026-12-21`；无法识别时原样返回
pub fn date(text: &str) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = text.split_whitespace().collect();
    if let [month, day, _, year, ..] = parts.as_slice() {
        let month = MONTHS.iter().position(|m| m == month);
        if let (Some(m), Ok(d), Ok(y)) = (month, day.parse::<u32>(), year.parse::<u32>()) {
            return format!("{y:04}-{:02}-{d:02}", m + 1);
        }
    }
    text.to_string()
}

/// 进行中操作的说明
pub fn describe(request: &Request) -> String {
    use Request::*;
    match request {
        ChangePassword { .. } => tr("修改登录密码").into(),
        ServiceControl { service, .. } => tf!("控制 {}", service.label()),
        WebWrite { .. } => tr("保存配置").into(),
        WebDelete { .. } => tr("删除配置").into(),
        WebSetEnabled { enabled: true, .. } => tr("启用站点").into(),
        WebSetEnabled { .. } => tr("停用站点").into(),
        WebCreateSite { .. } => tr("创建站点").into(),
        DbCreate { .. } => tr("创建数据库").into(),
        DbDrop { .. } => tr("删除数据库").into(),
        DbBackup { name } => tf!("备份 {}", name),
        DbRestore { .. } => tr("恢复数据库").into(),
        DockerPull { image } => tf!("拉取 {}", image),
        DockerRun(_) => tr("启动新容器").into(),
        DockerContainerAction { .. } => tr("操作容器").into(),
        CertIssue { .. } => tr("申请证书").into(),
        CertRenew => tr("续期证书").into(),
        SettingsSet(_) => tr("保存设置").into(),
        FileOperate(op) => tr(op.label()).into(),
        SiteUpdate { change, .. } => tf!("保存{}", tr(change.label())),
        SiteSetEnabled { enabled: true, .. } => tr("启用站点").into(),
        SiteSetEnabled { .. } => tr("停用站点").into(),
        SoftwareApply { .. } => tr("提交软件任务").into(),
        SoftwareService { software, .. } => tf!("控制 {}", software.label()),
        SoftwareTaskCancel { .. } => tr("取消任务").into(),
        SoftwareTaskClear => tr("清理记录").into(),
        StorageSave(_) => tr("保存对象存储").into(),
        StorageDelete { .. } => tr("删除对象存储").into(),
        StorageMount { .. } => tr("挂载对象存储").into(),
        StorageUnmount { .. } => tr("卸载对象存储").into(),
        StorageInstall => tr("安装 rclone").into(),
        StorageUseAsBackup { .. } => tr("设为备份目录").into(),
        StorageTest { .. } => tr("测试连接").into(),
        JobSave(_) => tr("保存任务").into(),
        JobDelete { .. } => tr("删除任务").into(),
        JobTrigger { .. } => tr("触发任务").into(),
        RunKill { .. } => tr("终止执行").into(),
        RunClear { .. } => tr("清理记录").into(),
        _ => tr("提交更改").into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(
            short_version("nginx version: nginx/1.24.0 (Ubuntu)"),
            "1.24.0"
        );
        assert_eq!(
            short_version("/usr/bin/mariadb  Ver 15.1 Distrib 10.11.14-MariaDB, for x"),
            "10.11.14"
        );
        assert_eq!(
            short_version("Docker version 27.3.1, build ce12230"),
            "27.3.1"
        );
        assert_eq!(short_version("v2.8.4 h1:q3pe="), "2.8.4");
        assert_eq!(short_version(""), "");
    }

    #[test]
    fn schedules() {
        let d = |s| describe_schedule(s);
        assert_eq!(d("*/5 * * * *").unwrap(), "每 5 分钟");
        assert_eq!(d("0 3 * * *").unwrap(), "每天 03:00");
        assert_eq!(d("30 4 * * 1").unwrap(), "每周一 04:30");
        assert_eq!(d("0 3 1 * *").unwrap(), "每月 1 日 03:00");
        assert_eq!(d("15 * * * *").unwrap(), "每小时第 15 分");
        assert_eq!(d("0 */6 * * *").unwrap(), "每 6 小时（第 0 分）");
        assert_eq!(d("@daily").unwrap(), "每天 00:00");
        for unknown in ["0 3 * 1 *", "0 3 1 * 1", "1,2 3 * * *", "99 3 * * *", "x"] {
            assert_eq!(d(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn job_times() {
        assert_eq!(time(0, 8 * 3600), "1970-01-01 08:00:00");
        assert_eq!(short_time(951_827_696, 0), "02-29 12:34:56");
        assert_eq!(duration(125), "2 分 5 秒");
        assert_eq!(schedule(&Schedule::Interval { secs: 7200 }), "每隔 2 小时");
        assert_eq!(describe_schedule("*/10 * * * * *").unwrap(), "每 10 秒");
        assert_eq!(describe_schedule("0 0 3 * * MON").unwrap(), "每周一 03:00");
        assert_eq!(describe_schedule("30 * * * * 1"), None);
    }

    #[test]
    fn dates() {
        assert_eq!(date("Dec 21 04:11:50 2026 +00:00"), "2026-12-21");
        assert_eq!(date("Jan  3 00:00:00 2027 +00:00"), "2027-01-03");
        assert_eq!(date("unknown"), "unknown");
    }

    #[test]
    fn fingerprint_lines() {
        let f = vec!["AB"; 32].join(":");
        let grouped = group_fingerprint(&f);
        assert_eq!(grouped.lines().count(), 4);
        assert_eq!(grouped.replace('\n', ":"), f);
    }
}
