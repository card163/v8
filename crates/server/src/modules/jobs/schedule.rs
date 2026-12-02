//! 触发时间计算。cron 表达式按服务器本地时间解释。

use anyhow::{bail, Result};
use chrono::{DateTime, Local};
use croner::parser::{CronParser, Seconds, Year};
use croner::Cron;
use ops_proto::Schedule;

const MAX_INTERVAL: u64 = 366 * 86400;

pub enum Compiled {
    Cron(Box<Cron>),
    Interval(i64),
    Manual,
}

pub fn compile(schedule: &Schedule) -> Result<Compiled> {
    Ok(match schedule {
        Schedule::Manual => Compiled::Manual,
        Schedule::Interval { secs } => {
            if !(1..=MAX_INTERVAL).contains(secs) {
                bail!("间隔需在 1 秒到 366 天之间");
            }
            Compiled::Interval(*secs as i64)
        }
        Schedule::Cron(text) => {
            let fields = text.split_whitespace().count();
            let nickname = text.trim().starts_with('@') && fields == 1;
            if text.len() > 200 || !(nickname || fields == 5 || fields == 6) {
                bail!("cron 表达式需要 5 段（分 时 日 月 周）或 6 段（秒 分 时 日 月 周）");
            }
            let parser = CronParser::builder()
                .seconds(Seconds::Optional)
                .year(Year::Disallowed)
                .build();
            let cron = parser
                .parse(text)
                .map_err(|e| anyhow::anyhow!("cron 表达式无效: {e}"))?;
            let compiled = Compiled::Cron(Box::new(cron));
            if compiled.next_after(crate::util::unix_now()).is_none() {
                bail!("该表达式永远不会触发");
            }
            compiled
        }
    })
}

impl Compiled {
    /// `after` 之后（不含）的下一次触发时间
    pub fn next_after(&self, after: i64) -> Option<i64> {
        match self {
            Compiled::Manual => None,
            Compiled::Interval(secs) => after.checked_add(*secs),
            Compiled::Cron(cron) => {
                let from: DateTime<Local> =
                    DateTime::from_timestamp(after, 0)?.with_timezone(&Local);
                cron.find_next_occurrence(&from, false)
                    .ok()
                    .map(|t| t.timestamp())
                    .filter(|t| *t > after)
            }
        }
    }
}

pub fn utc_offset() -> i32 {
    Local::now().offset().local_minus_utc()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike;

    fn cron(text: &str) -> Result<Compiled> {
        compile(&Schedule::Cron(text.into()))
    }

    #[test]
    fn five_and_six_fields() {
        let base = 1_700_000_000;
        let minute = cron("*/5 * * * *").unwrap();
        let next = minute.next_after(base).unwrap();
        assert!(next > base && next - base <= 300 && next % 60 == 0);
        let second = cron("*/10 * * * * *").unwrap();
        assert_eq!(second.next_after(base).unwrap(), base + 10);
        let daily = cron("0 30 3 * * *").unwrap().next_after(base).unwrap();
        let local = DateTime::from_timestamp(daily, 0)
            .unwrap()
            .with_timezone(&Local);
        assert_eq!((local.hour(), local.minute(), local.second()), (3, 30, 0));
        assert!(cron("@daily").is_ok());
        assert!(cron("0 0 12 ? * MON-FRI").is_ok());
    }

    #[test]
    fn rejects_invalid() {
        for bad in [
            "",
            "* * * *",
            "61 * * * *",
            "* * * * * * *",
            "@reboot",
            "0 0 30 2 *",
            "a b c d e",
        ] {
            assert!(cron(bad).is_err(), "{bad}");
        }
        assert!(compile(&Schedule::Interval { secs: 0 }).is_err());
        let every = compile(&Schedule::Interval { secs: 30 }).unwrap();
        assert_eq!(every.next_after(100), Some(130));
        assert_eq!(compile(&Schedule::Manual).unwrap().next_after(1), None);
    }
}
