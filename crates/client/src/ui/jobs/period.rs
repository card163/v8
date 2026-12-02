//! 常用执行周期（每天几点几分等），与 cron 表达式相互转换。

use crate::ui::widgets;
use eframe::egui::{self, Ui};
use ops_client::i18n::tr;
use ops_client::tf;

const WEEKDAYS: [(&str, &str); 7] = [
    ("MON", "周一"),
    ("TUE", "周二"),
    ("WED", "周三"),
    ("THU", "周四"),
    ("FRI", "周五"),
    ("SAT", "周六"),
    ("SUN", "周日"),
];

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Cycle {
    #[default]
    Daily,
    EveryDays,
    Hourly,
    EveryHours,
    EveryMinutes,
    Weekly,
    Monthly,
}

const CYCLES: [(Cycle, &str); 7] = [
    (Cycle::Daily, "每天"),
    (Cycle::EveryDays, "N 天"),
    (Cycle::Hourly, "每小时"),
    (Cycle::EveryHours, "N 小时"),
    (Cycle::EveryMinutes, "N 分钟"),
    (Cycle::Weekly, "每星期"),
    (Cycle::Monthly, "每月"),
];

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Period {
    pub cycle: Cycle,
    /// “N 天 / 小时 / 分钟”中的 N
    pub every: u32,
    /// 0 为周一
    pub weekday: usize,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
}

impl Default for Period {
    fn default() -> Self {
        Period {
            cycle: Cycle::Daily,
            every: 3,
            weekday: 0,
            day: 1,
            hour: 3,
            minute: 0,
        }
    }
}

impl Period {
    /// 6 段 cron（秒 分 时 日 月 周）
    pub fn cron(&self) -> String {
        let Period {
            every,
            day,
            hour,
            minute,
            ..
        } = *self;
        match self.cycle {
            Cycle::Daily => format!("0 {minute} {hour} * * *"),
            Cycle::EveryDays => format!("0 {minute} {hour} */{every} * *"),
            Cycle::Hourly => format!("0 {minute} * * * *"),
            Cycle::EveryHours => format!("0 {minute} */{every} * * *"),
            Cycle::EveryMinutes => format!("0 */{every} * * * *"),
            Cycle::Weekly => {
                let name = WEEKDAYS[self.weekday.min(6)].0;
                format!("0 {minute} {hour} * * {name}")
            }
            Cycle::Monthly => format!("0 {minute} {hour} {day} * *"),
        }
    }

    /// 能用周期选项表达的表达式返回对应取值
    pub fn parse(text: &str) -> Option<Period> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [second, minute, hour, day, month, weekday] = fields[..] else {
            return None;
        };
        if second != "0" || month != "*" {
            return None;
        }
        let number = |s: &str, max: u32| s.parse::<u32>().ok().filter(|n| *n <= max);
        let step = |s: &str, max: u32| number(s.strip_prefix("*/")?, max).filter(|n| *n > 0);
        let mut p = Period::default();
        if let Some(n) = step(minute, 59) {
            (p.cycle, p.every) = (Cycle::EveryMinutes, n);
            return (hour == "*" && day == "*" && weekday == "*").then_some(p);
        }
        p.minute = number(minute, 59)?;
        if hour == "*" || hour.starts_with("*/") {
            if day != "*" || weekday != "*" {
                return None;
            }
            if hour == "*" {
                p.cycle = Cycle::Hourly;
            } else {
                (p.cycle, p.every) = (Cycle::EveryHours, step(hour, 23)?);
            }
            return Some(p);
        }
        p.hour = number(hour, 23)?;
        match (day, weekday) {
            ("*", "*") => p.cycle = Cycle::Daily,
            ("*", name) => {
                p.cycle = Cycle::Weekly;
                p.weekday = WEEKDAYS.iter().position(|w| w.0 == name)?;
            }
            (d, "*") => {
                if d.starts_with("*/") {
                    (p.cycle, p.every) = (Cycle::EveryDays, step(d, 31)?);
                } else {
                    p.cycle = Cycle::Monthly;
                    p.day = number(d, 31).filter(|n| *n > 0)?;
                }
            }
            _ => return None,
        }
        Some(p)
    }

    pub fn describe(&self) -> String {
        let time = format!("{:02}:{:02}", self.hour, self.minute);
        let (n, m) = (self.every, self.minute);
        match self.cycle {
            Cycle::Daily => tf!("每天的 {} 执行一次", time),
            Cycle::EveryDays => tf!("每月从 1 日起每隔 {} 天的 {} 执行一次", n, time),
            Cycle::Hourly => tf!("每小时的第 {} 分钟执行一次", m),
            Cycle::EveryHours => tf!("每天从 0 点起每隔 {} 小时的第 {} 分钟执行一次", n, m),
            Cycle::EveryMinutes => tf!("每小时从第 0 分钟起每隔 {} 分钟执行一次", n),
            Cycle::Weekly => {
                let day = tr(WEEKDAYS[self.weekday.min(6)].1);
                tf!("每{}的 {} 执行一次", day, time)
            }
            Cycle::Monthly => tf!("每月 {} 日的 {} 执行一次", self.day, time),
        }
    }
}

fn number(ui: &mut Ui, value: &mut u32, range: std::ops::RangeInclusive<u32>, unit: &str) {
    ui.add(egui::DragValue::new(value).range(range));
    ui.label(unit);
}

pub fn show(ui: &mut Ui, p: &mut Period) {
    ui.horizontal_wrapped(|ui| {
        let current = CYCLES
            .iter()
            .find(|c| c.0 == p.cycle)
            .map_or("", |c| tr(c.1));
        egui::ComboBox::from_id_salt("cycle")
            .selected_text(current)
            .width(80.0)
            .show_ui(ui, |ui| {
                for (value, label) in CYCLES {
                    if ui
                        .selectable_value(&mut p.cycle, value, tr(label))
                        .changed()
                    {
                        // 切换单位后保证取值仍在范围内
                        p.every = match value {
                            Cycle::EveryMinutes => 5,
                            Cycle::EveryHours => 2,
                            _ => 3,
                        };
                    }
                }
            });
        match p.cycle {
            Cycle::EveryDays => number(ui, &mut p.every, 1..=31, tr("天")),
            Cycle::EveryHours => number(ui, &mut p.every, 1..=23, tr("小时")),
            Cycle::EveryMinutes => number(ui, &mut p.every, 1..=59, tr("分钟")),
            Cycle::Weekly => {
                egui::ComboBox::from_id_salt("weekday")
                    .selected_text(tr(WEEKDAYS[p.weekday.min(6)].1))
                    .width(64.0)
                    .show_ui(ui, |ui| {
                        for (i, (_, label)) in WEEKDAYS.iter().enumerate() {
                            ui.selectable_value(&mut p.weekday, i, tr(label));
                        }
                    });
            }
            Cycle::Monthly => number(ui, &mut p.day, 1..=31, tr("号")),
            Cycle::Daily | Cycle::Hourly => {}
        }
        if !matches!(
            p.cycle,
            Cycle::Hourly | Cycle::EveryHours | Cycle::EveryMinutes
        ) {
            number(ui, &mut p.hour, 0..=23, tr("小时"));
        }
        if p.cycle != Cycle::EveryMinutes {
            number(ui, &mut p.minute, 0..=59, tr("分钟"));
        }
    });
    widgets::muted(ui, p.describe());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cron_round_trip() {
        for (cycle, _) in CYCLES {
            let p = Period {
                cycle,
                every: 7,
                weekday: 4,
                day: 15,
                hour: 1,
                minute: 30,
            };
            let back = Period::parse(&p.cron()).unwrap();
            assert_eq!(back.cron(), p.cron());
            assert_eq!(back.cycle, cycle);
        }
        assert_eq!(
            Period::parse("0 30 1 * * *").unwrap().describe(),
            "每天的 01:30 执行一次"
        );
        for custom in [
            "*/10 * * * * *",
            "0 0,30 * * * *",
            "0 0 3 1 6 *",
            "0 0 3 1 * MON",
            "0 */5 3 * * *",
            "0 0 3 * * MON-FRI",
            "0 0 3 * *",
        ] {
            assert!(Period::parse(custom).is_none(), "{custom}");
        }
    }
}
