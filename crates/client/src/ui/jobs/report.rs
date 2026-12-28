//! 运行报表：概要数字、按日堆叠柱状图与明细表。

use crate::app::{Session, Slot};
use crate::ui::theme::{self, palette};
use crate::ui::widgets;
use eframe::egui::{self, Align2, CornerRadius, FontId, Rect, RichText, Sense, Stroke, Ui, Vec2};
use egui_extras::Column;
use ops_client::i18n::tr;
use ops_client::tf;
use ops_proto::{DayCount, Response};

const CHART_HEIGHT: f32 = 230.0;
const MAX_BAR: f32 = 28.0;
/// 相邻色块之间露出底色的间隙
const GAP: f32 = 2.0;

/// 纵轴上限取 4 的整数倍附近的整齐数值
fn axis_max(value: u64) -> u64 {
    let mut scale = 1;
    loop {
        for step in [1, 2, 5] {
            let max = step * scale * 4;
            if max >= value {
                return max;
            }
        }
        scale *= 10;
    }
}

/// 成功率（百分数），没有成功或失败记录时为 `None`
fn success_rate(success: u64, failed: u64) -> Option<f64> {
    let total = success + failed;
    (total > 0).then_some(success as f64 * 100.0 / total as f64)
}

fn stat(ui: &mut Ui, title: &str, value: String) {
    widgets::card(ui, |ui| {
        widgets::muted(ui, title);
        ui.label(RichText::new(value).font(theme::bold(24.0)));
    });
}

pub fn show(s: &mut Session, ui: &mut Ui) {
    let before = s.views.jobs.report_days;
    ui.horizontal(|ui| {
        widgets::muted(ui, tr("统计范围"));
        let items = [
            widgets::Segment::new(7, tr("近 7 天")),
            widgets::Segment::new(14, tr("近 14 天")),
            widgets::Segment::new(30, tr("近 30 天")),
        ];
        if let Some(days) = widgets::segments(ui, before, &items) {
            s.views.jobs.report_days = days;
        }
    });
    if before != s.views.jobs.report_days {
        s.reload(Slot::Report);
    }
    if widgets::pending(s, ui, Slot::Report) {
        return;
    }
    let Some(Response::Report(report)) = s.data.get(&Slot::Report).cloned() else {
        return;
    };
    let success: u64 = report.days.iter().map(|d| d.success).sum();
    let failed: u64 = report.days.iter().map(|d| d.failed).sum();
    egui::ScrollArea::vertical()
        .auto_shrink(false)
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width() - 14.0);
            ui.columns(5, |c| {
                let jobs = format!("{} / {}", report.jobs_enabled, report.jobs_total);
                stat(&mut c[0], tr("启动 / 任务总数"), jobs);
                stat(&mut c[1], tr("正在执行"), report.running.to_string());
                stat(&mut c[2], tr("成功次数"), success.to_string());
                stat(&mut c[3], tr("失败次数"), failed.to_string());
                let rate =
                    success_rate(success, failed).map_or("—".to_string(), |r| format!("{r:.1}%"));
                stat(&mut c[4], tr("成功率"), rate);
            });
            ui.add_space(8.0);
            widgets::card(ui, |ui| chart(ui, &report.days));
            ui.add_space(8.0);
            widgets::section(ui, tr("每日明细"));
            table(ui, &report.days);
        });
}

fn legend(ui: &mut Ui, color: egui::Color32, text: &str) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(2), color);
    ui.label(text);
}

fn chart(ui: &mut Ui, days: &[DayCount]) {
    let p = palette(ui);
    ui.horizontal(|ui| {
        widgets::section(ui, tr("每日执行结果"));
        ui.add_space(16.0);
        legend(ui, p.chart_ok, tr("成功"));
        ui.add_space(8.0);
        legend(ui, p.chart_bad, tr("失败和超时"));
    });
    let size = Vec2::new(ui.available_width(), CHART_HEIGHT);
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    let plot = Rect::from_min_max(
        rect.min + Vec2::new(40.0, 10.0),
        rect.max - Vec2::new(4.0, 22.0),
    );
    let max = axis_max(days.iter().map(|d| d.success + d.failed).max().unwrap_or(0));
    let painter = ui.painter_at(rect);
    let small = FontId::proportional(11.0);
    for step in 0..=4u64 {
        let y = plot.bottom() - plot.height() * step as f32 / 4.0;
        let alpha = if step == 0 { 1.0 } else { 0.5 };
        painter.hline(
            plot.x_range(),
            y,
            Stroke::new(1.0, p.border.gamma_multiply(alpha)),
        );
        painter.text(
            egui::pos2(plot.left() - 8.0, y),
            Align2::RIGHT_CENTER,
            max * step / 4,
            small.clone(),
            p.muted,
        );
    }
    if days.is_empty() {
        return;
    }
    let slot = plot.width() / days.len() as f32;
    let bar = (slot * 0.6).min(MAX_BAR);
    // 日期标签过密时隔几天显示一个，最后一天总是显示
    let every = (52.0 / slot).ceil().max(1.0) as usize;
    let hovered = response
        .hover_pos()
        .filter(|pos| plot.x_range().contains(pos.x))
        .map(|pos| (((pos.x - plot.left()) / slot) as usize).min(days.len() - 1));
    for (i, day) in days.iter().enumerate() {
        let x = plot.left() + slot * (i as f32 + 0.5);
        if hovered == Some(i) {
            let column = Rect::from_center_size(
                egui::pos2(x, plot.center().y),
                Vec2::new(slot, plot.height()),
            );
            painter.rect_filled(column, CornerRadius::ZERO, p.sunken);
        }
        let height = |n: u64| {
            if n == 0 {
                0.0
            } else {
                // 少量记录也要看得见
                (plot.height() * n as f32 / max as f32).max(3.0)
            }
        };
        let mut bottom = plot.bottom();
        let parts = [(day.success, p.chart_ok), (day.failed, p.chart_bad)];
        for (index, (count, color)) in parts.into_iter().enumerate() {
            let h = height(count);
            if h == 0.0 {
                continue;
            }
            // 只有最上面的色块带圆角
            let top = index == 1 || day.failed == 0;
            let radius = CornerRadius {
                nw: if top { 4 } else { 0 },
                ne: if top { 4 } else { 0 },
                sw: 0,
                se: 0,
            };
            let segment = Rect::from_min_max(
                egui::pos2(x - bar / 2.0, bottom - h),
                egui::pos2(x + bar / 2.0, bottom),
            );
            painter.rect_filled(segment, radius, color);
            bottom -= h + GAP;
        }
        if (days.len() - 1 - i).is_multiple_of(every) {
            let label = day.date.get(5..).unwrap_or(&day.date);
            painter.text(
                egui::pos2(x, plot.bottom() + 6.0),
                Align2::CENTER_TOP,
                label,
                small.clone(),
                p.muted,
            );
        }
    }
    if let Some(day) = hovered.and_then(|i| days.get(i)) {
        response.on_hover_ui_at_pointer(|ui| {
            ui.label(RichText::new(&day.date).font(theme::bold(13.0)));
            ui.label(tf!("成功 {}", day.success));
            ui.label(tf!("失败和超时 {}", day.failed));
            ui.label(tf!("终止和丢弃 {}", day.other));
        });
    }
}

fn table(ui: &mut Ui, days: &[DayCount]) {
    let columns = [
        (tr("日期"), widgets::exact(120.0)),
        (tr("成功"), widgets::exact(90.0)),
        (tr("失败和超时"), widgets::exact(100.0)),
        (tr("终止和丢弃"), widgets::exact(100.0)),
        (tr("成功率"), Column::remainder()),
    ];
    // 最近的日期在前
    widgets::table_with(
        ui,
        "report_days",
        &columns,
        days.len(),
        false,
        |ui, i, c| {
            let d = &days[days.len() - 1 - i];
            let text = match c {
                0 => d.date.clone(),
                1 => d.success.to_string(),
                2 => d.failed.to_string(),
                3 => d.other.to_string(),
                _ => success_rate(d.success, d.failed)
                    .map_or("—".to_string(), |r| format!("{r:.1}%")),
            };
            widgets::cell(ui, &text);
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn axis_and_rate() {
        for (value, expected) in [(0, 4), (4, 4), (5, 8), (17, 20), (21, 40), (801, 2000)] {
            assert_eq!(axis_max(value), expected, "{value}");
        }
        assert_eq!(success_rate(0, 0), None);
        assert_eq!(success_rate(3, 1), Some(75.0));
    }
}
