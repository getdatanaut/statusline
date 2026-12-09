//! What the Stats window shows, worked out from a [`Snapshot`] with no AppKit
//! in sight: every figure, label and colour slot the view draws. The view in
//! `mod.rs` only lays this out and paints it.

use chrono::NaiveDate;

use crate::predictions;
use crate::snapshot::{
    DayUsage, LatestSession, LimitWeek, ModelTier, Range, SessionStats, Snapshot,
};

/// The ranges the toolbar offers.
pub const RANGES: [Range; 5] = [
    Range::LimitWeek,
    Range::Days(3),
    Range::Days(7),
    Range::Days(30),
    Range::Days(90),
];
pub const DEFAULT_RANGE: Range = Range::LimitWeek;
/// What "Limit week" shows where there is none: under All, or before any
/// weekly limit has been seen.
const LIMIT_WEEK_FALLBACK: Range = Range::Days(7);

const DAY_MS: i64 = 86_400_000;

/// A range's name on the toolbar.
pub fn range_label(range: Range) -> String {
    match range {
        Range::Days(days) => format!("{days} Days"),
        Range::LimitWeek => "Since Reset".to_owned(),
    }
}

/// How many models get a colour of their own; the rest share "Other".
pub const NAMED_SERIES: usize = 4;

/// Colour follows the model, never its rank in the visible range: the four
/// costliest models of the last 30 days -- what is in use now -- keep slots
/// 1-4 whichever range is shown, so switching ranges never repaints a model.
const COLOR_DAYS: usize = 30;

/// At most this many models in the range's cost-by-model list.
const BY_MODEL_ROWS: usize = 8;

/// Which sessions the table lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Latest,
    Top,
}

/// A colour identity: one of the named slots, or the shared "Other".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Series {
    Slot(usize),
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tile {
    pub label: &'static str,
    pub value: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LegendEntry {
    pub name: String,
    pub series: Series,
}

/// One day of the chart: its total, and its cost split over the legend's
/// entries, in legend order.
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    /// `Oct 10`, for the axis.
    pub short: String,
    /// `Fri, Oct 10`, for the hover readout.
    pub long: String,
    pub total: f64,
    pub parts: Vec<f64>,
}

/// One row of a horizontal bar list.
#[derive(Debug, Clone, PartialEq)]
pub struct Bar {
    pub name: String,
    /// A quieter note after the name (a share, say).
    pub note: Option<String>,
    pub value: f64,
    pub label: String,
    /// `None` draws the bar in the neutral colour.
    pub series: Option<Series>,
}

/// Where a weekly limit reset, on the chart: `column` is the day, `fraction`
/// how far through it.
#[derive(Debug, Clone, PartialEq)]
pub struct ResetMark {
    pub column: usize,
    pub fraction: f64,
    /// For an early reset, what it gave back: "−41%". `None` for the
    /// week's own.
    pub early: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionRow {
    pub project: String,
    pub session: String,
    /// Within the range.
    pub cost: String,
    /// Of the range's whole cost: `42%`.
    pub share: String,
    /// Over all time, where that is more than `cost`; empty where it is not.
    pub lifetime: String,
    pub tokens: String,
    pub messages: String,
    pub last_active: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelRow {
    pub model: String,
    pub series: Series,
    pub tier: &'static str,
    pub cost: String,
    pub tokens: String,
    pub output: String,
    /// No catalog price matched, so its cost reads $0.
    pub missing_pricing: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StatsModel {
    pub tiles: Vec<Tile>,
    /// The range shown: the one asked for, or [`LIMIT_WEEK_FALLBACK`] for a
    /// limit week there is none of.
    pub range: Range,
    /// Whether there is a limit week to show.
    pub has_limit_week: bool,
    /// The weekly limit's resets within the chart.
    pub resets: Vec<ResetMark>,
    /// The range in words, for headings: `last 7 days`, `since Tue 14:00`.
    pub range_note: String,
    /// `$3,448.05 over 30 days · $114.93 a day`.
    pub range_summary: String,
    pub legend: Vec<LegendEntry>,
    pub columns: Vec<Column>,
    /// The chart's y-axis: a nice step, and the top of the scale.
    pub step: f64,
    pub top: f64,
    pub by_model: Vec<Bar>,
    pub by_kind: Vec<Bar>,
    pub session_stats: Vec<(&'static str, String)>,
    pub tab: Tab,
    pub sessions: Vec<SessionRow>,
    pub models: Vec<ModelRow>,
}

impl StatsModel {
    pub fn build(snapshot: &Snapshot, range: Range, tab: Tab, now_ms: i64) -> Self {
        let slots = color_slots(snapshot);
        let week = snapshot.limit_week.as_ref();
        let range = match range {
            Range::LimitWeek if week.is_none() => LIMIT_WEEK_FALLBACK,
            range => range,
        };
        // The week, when it is what is shown.
        let in_week = week.filter(|_| range == Range::LimitWeek);
        let shown: Vec<DayUsage> = if let Some(week) = in_week {
            limit_week_days(&snapshot.history, week)
        } else {
            let days = match range {
                Range::Days(days) => days as usize,
                Range::LimitWeek => 7,
            };
            snapshot.history[snapshot.history.len().saturating_sub(days)..].to_vec()
        };
        let shown = shown.as_slice();
        let (cost, range_summary, range_note, by_model) = if let Some(week) = in_week {
            let since = local_time(week.start_ms, "%a %H:%M");
            // A day's rate once a day has gone by; until then, an hour's.
            let elapsed = (now_ms - week.start_ms).max(1);
            let rate = if elapsed >= DAY_MS {
                format!(
                    "{} a day",
                    money(week.cost / (elapsed as f64 / DAY_MS as f64))
                )
            } else {
                format!(
                    "{} an hour",
                    money(week.cost / (elapsed as f64 / 3_600_000.0))
                )
            };
            (
                week.cost,
                format!("{} since the reset {since} · {rate}", money(week.cost)),
                format!("since {since}"),
                week.models
                    .iter()
                    .take(BY_MODEL_ROWS)
                    .map(|(model, cost)| model_bar(model, *cost, &slots))
                    .collect(),
            )
        } else {
            let cost: f64 = shown.iter().map(|day| day.cost).sum();
            (
                cost,
                format!(
                    "{} over {} days · {} a day",
                    money(cost),
                    shown.len(),
                    money(cost / shown.len().max(1) as f64)
                ),
                format!("last {} days", shown.len()),
                by_model(shown, &slots),
            )
        };
        let stats = snapshot
            .ranged_sessions
            .iter()
            .find(|ranged| ranged.range == range)
            .map_or(&snapshot.sessions, |ranged| &ranged.stats);
        let (legend, mut columns) = chart(shown, &slots);
        // The week's first day counts only from the reset: say so.
        if let Some(week) = in_week
            && let Some(first) = columns.first_mut()
            && shown
                .first()
                .is_some_and(|day| day.date == sl_usage::local_date(week.start_ms))
        {
            let at = local_time(week.start_ms, "%H:%M");
            first.short = format!("{} {at}", first.short);
            first.long = format!("{} from {at}", first.long);
        }
        let max = columns
            .iter()
            .map(|column| column.total)
            .fold(0.0, f64::max);
        let step = nice_step(max / 4.0);
        let top = (step * (max / step).ceil()).max(step);
        Self {
            tiles: tiles(snapshot),
            range,
            has_limit_week: week.is_some(),
            resets: week.map_or_else(Vec::new, |week| reset_marks(week, shown, in_week.is_some())),
            range_note,
            range_summary,
            legend,
            columns,
            step,
            top,
            by_model,
            by_kind: by_kind(snapshot),
            session_stats: session_stats(stats),
            tab,
            sessions: sessions(stats, tab, cost, now_ms),
            models: snapshot
                .models
                .iter()
                .map(|usage| ModelRow {
                    model: usage.model.clone(),
                    series: slots.of(&usage.model),
                    tier: ModelTier::of(&usage.model).label(),
                    cost: money(usage.cost),
                    tokens: compact(usage.tokens as f64),
                    output: compact(usage.output_tokens as f64),
                    missing_pricing: usage.missing_pricing,
                })
                .collect(),
        }
    }
}

/// The named models, in slot order, and whether any model is left over.
struct Slots {
    named: Vec<String>,
    more: bool,
}

impl Slots {
    fn of(&self, model: &str) -> Series {
        self.named
            .iter()
            .position(|named| named == model)
            .map_or(Series::Other, Series::Slot)
    }
}

fn color_slots(snapshot: &Snapshot) -> Slots {
    let recent = &snapshot.history[snapshot.history.len().saturating_sub(COLOR_DAYS)..];
    let mut ranked = costs_by_model(recent);
    if ranked.is_empty() {
        ranked = snapshot
            .models
            .iter()
            .map(|usage| (usage.model.clone(), usage.cost))
            .collect();
    }
    let more =
        ranked.len() > NAMED_SERIES || snapshot.models.len() > ranked.len().min(NAMED_SERIES);
    Slots {
        named: ranked
            .into_iter()
            .take(NAMED_SERIES)
            .map(|(model, _)| model)
            .collect(),
        more,
    }
}

/// Each model's cost over `days`, costliest first, models with no cost left
/// out. Ties go by name, so the order is stable.
fn costs_by_model(days: &[DayUsage]) -> Vec<(String, f64)> {
    let mut totals: Vec<(String, f64)> = Vec::new();
    for model in days.iter().flat_map(|day| &day.models) {
        match totals.iter_mut().find(|(name, _)| *name == model.model) {
            Some((_, cost)) => *cost += model.cost,
            None => totals.push((model.model.clone(), model.cost)),
        }
    }
    totals.retain(|(_, cost)| *cost > 0.0);
    totals.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    totals
}

fn tiles(snapshot: &Snapshot) -> Vec<Tile> {
    // Today and this week are still running, so a percentage against the whole
    // of yesterday or last week would read "down" nearly every time. Name the
    // earlier period's amount instead.
    let projection = predictions::monthly_projection(snapshot.month.cost, &snapshot.today_date);
    vec![
        Tile {
            label: "Today",
            value: money(snapshot.today.cost),
            detail: format!("yesterday {}", money(snapshot.prev_day.cost)),
        },
        Tile {
            label: "This week",
            value: money(snapshot.week.cost),
            detail: format!("last week {}", money(snapshot.prev_week.cost)),
        },
        Tile {
            label: "This month",
            value: money(snapshot.month.cost),
            detail: projection
                .map(|p| format!("on track for {}", money(p)))
                .unwrap_or_default(),
        },
        Tile {
            label: "All time",
            value: money(snapshot.total_cost),
            detail: format!("{} records", whole(snapshot.record_count as u64)),
        },
    ]
}

fn chart(range: &[DayUsage], slots: &Slots) -> (Vec<LegendEntry>, Vec<Column>) {
    let mut legend: Vec<LegendEntry> = slots
        .named
        .iter()
        .enumerate()
        .map(|(i, name)| LegendEntry {
            name: name.clone(),
            series: Series::Slot(i),
        })
        .collect();
    if slots.more {
        legend.push(LegendEntry {
            name: "Other".to_owned(),
            series: Series::Other,
        });
    }
    let columns = range
        .iter()
        .map(|day| {
            let mut parts = vec![0.0; legend.len()];
            for model in &day.models {
                let index = match slots.of(&model.model) {
                    Series::Slot(i) => Some(i),
                    Series::Other => slots.more.then_some(legend.len() - 1),
                };
                if let Some(index) = index {
                    parts[index] += model.cost;
                }
            }
            let date = NaiveDate::parse_from_str(&day.date, "%Y-%m-%d").ok();
            Column {
                short: date.map_or_else(|| day.date.clone(), |d| d.format("%b %-d").to_string()),
                long: date.map_or_else(|| day.date.clone(), |d| d.format("%a, %b %-d").to_string()),
                total: day.cost,
                parts,
            }
        })
        .collect();
    (legend, columns)
}

fn by_model(range: &[DayUsage], slots: &Slots) -> Vec<Bar> {
    costs_by_model(range)
        .into_iter()
        .take(BY_MODEL_ROWS)
        .map(|(model, cost)| model_bar(&model, cost, slots))
        .collect()
}

fn model_bar(model: &str, cost: f64, slots: &Slots) -> Bar {
    Bar {
        series: Some(slots.of(model)),
        name: model.to_owned(),
        note: None,
        value: cost,
        label: money(cost),
    }
}

/// The limit week's days, from the one it began on, which it shares with the
/// last week: that day only from the reset on, by what the week has spent on
/// each model less what the days after it have.
fn limit_week_days(history: &[DayUsage], week: &LimitWeek) -> Vec<DayUsage> {
    let first = sl_usage::local_date(week.start_ms);
    let from = history
        .iter()
        .position(|day| day.date >= first)
        .unwrap_or(history.len());
    let mut days = history[from..].to_vec();
    let Some((head, rest)) = days.split_first_mut() else {
        return days;
    };
    if head.date != first {
        return days;
    }
    let later = |model: &str| -> f64 {
        rest.iter()
            .flat_map(|day| &day.models)
            .filter(|day_model| day_model.model == model)
            .map(|day_model| day_model.cost)
            .sum()
    };
    for day_model in &mut head.models {
        let in_week = week
            .models
            .iter()
            .find(|(model, _)| *model == day_model.model)
            .map_or(0.0, |(_, cost)| *cost);
        // What the store rounds can leave a hair below zero.
        day_model.cost = (in_week - later(&day_model.model)).clamp(0.0, day_model.cost);
    }
    head.models.retain(|day_model| day_model.cost > 0.0);
    head.cost = head.models.iter().map(|day_model| day_model.cost).sum();
    days
}

/// `at_ms` in local time, as `format` has it.
fn local_time(at_ms: i64, format: &str) -> String {
    chrono::DateTime::from_timestamp_millis(at_ms)
        .map(|at| at.with_timezone(&chrono::Local).format(format).to_string())
        .unwrap_or_default()
}

/// The `week`'s resets within `days`, and its early resets; within the
/// week itself (`in_week`), only its early resets, as it starts at its reset.
fn reset_marks(week: &LimitWeek, days: &[DayUsage], in_week: bool) -> Vec<ResetMark> {
    let resets = week
        .resets
        .iter()
        .filter(|_| !in_week)
        .filter_map(|at| place(*at, days, None));
    let early = week.early.iter().filter_map(|drop| {
        let given = format!("−{:.0}%", drop.before - drop.after);
        place(drop.at_ms, days, Some(given))
    });
    resets.chain(early).collect()
}

/// Where `at` falls among `days`, if within them.
fn place(at: i64, days: &[DayUsage], early: Option<String>) -> Option<ResetMark> {
    let local = chrono::DateTime::from_timestamp_millis(at)?.with_timezone(&chrono::Local);
    let date = local.format("%Y-%m-%d").to_string();
    let column = days.iter().position(|day| day.date == date)?;
    let midnight = local
        .date_naive()
        .and_hms_opt(0, 0, 0)?
        .and_local_timezone(chrono::Local)
        .earliest()?
        .timestamp_millis();
    Some(ResetMark {
        column,
        fraction: ((at - midnight) as f64 / DAY_MS as f64).clamp(0.0, 1.0),
        early,
    })
}

fn by_kind(snapshot: &Snapshot) -> Vec<Bar> {
    let total: u64 = snapshot.token_breakdown.iter().map(|(_, n)| n).sum();
    snapshot
        .token_breakdown
        .iter()
        .map(|(name, n)| Bar {
            name: name.clone(),
            note: (total > 0).then(|| format!("{:.1}%", *n as f64 / total as f64 * 100.0)),
            value: *n as f64,
            label: compact(*n as f64),
            series: None,
        })
        .collect()
}

fn session_stats(stats: &SessionStats) -> Vec<(&'static str, String)> {
    let dash = || "—".to_owned();
    vec![
        ("Sessions", whole(stats.count as u64)),
        ("Avg cost / session", money(stats.avg_cost)),
        ("Avg tokens / session", compact(stats.avg_tokens as f64)),
        (
            "Output / input",
            stats
                .output_input_ratio
                .map_or_else(dash, |r| format!("{r:.2}")),
        ),
        (
            "Cost per output MTok",
            stats.cost_per_output_mtok.map_or_else(dash, money),
        ),
        (
            "Most efficient",
            stats.most_efficient.as_ref().map_or_else(dash, |m| {
                format!("{} · {}/MTok", m.model, money(m.cost_per_output_mtok))
            }),
        ),
    ]
}

/// The tab's sessions, each with its share of `total`, the range's cost.
fn sessions(stats: &SessionStats, tab: Tab, total: f64, now_ms: i64) -> Vec<SessionRow> {
    let list: &[LatestSession] = match tab {
        Tab::Latest => &stats.latest,
        Tab::Top => &stats.top,
    };
    list.iter()
        .map(|session| SessionRow {
            project: session.project.clone(),
            session: session.session_id.chars().take(8).collect(),
            cost: money(session.cost),
            share: if total > 0.0 {
                format!("{:.0}%", session.cost / total * 100.0)
            } else {
                String::new()
            },
            // Half a cent either way is the same money.
            lifetime: if session.lifetime_cost - session.cost >= 0.005 {
                money(session.lifetime_cost)
            } else {
                String::new()
            },
            tokens: compact(session.total_tokens as f64),
            messages: whole(session.messages as u64),
            last_active: ago(now_ms.saturating_sub(session.last_activity_ms)),
        })
        .collect()
}

/// A round step for an axis whose ticks should be about `raw` apart.
pub fn nice_step(raw: f64) -> f64 {
    if raw.is_nan() || raw <= 0.0 {
        return 1.0;
    }
    let power = 10f64.powf(raw.log10().floor());
    [1.0, 2.0, 2.5, 5.0, 10.0]
        .into_iter()
        .map(|f| f * power)
        .find(|step| raw <= *step)
        .unwrap_or(10.0 * power)
}

pub use sl_core::format::money;
use sl_core::format::{compact_number as compact, trim_decimals};

/// An axis label: `$0`, `$250`, `$1.5K`.
pub fn axis_money(value: f64) -> String {
    if value.abs() >= 1_000.0 {
        format!("${}", compact(value))
    } else {
        format!("${}", trim_decimals(value, 2))
    }
}

/// `429,344`.
pub fn whole(n: u64) -> String {
    sl_core::format::group_thousands(n, ',')
}

/// How long ago, to the minute: a table that ticked every second would be
/// redrawn every second for nothing.
pub fn ago(ms: i64) -> String {
    if ms < 60_000 {
        "just now".to_owned()
    } else {
        format!("{} ago", sl_core::format::ago_short(ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{DayModel, EarlyReset, ModelUsage, RangedSessions};

    const NOW: i64 = 1_788_200_000_000;

    fn day(date: &str, models: &[(&str, f64)]) -> DayUsage {
        DayUsage {
            date: date.to_owned(),
            cost: models.iter().map(|(_, cost)| cost).sum(),
            tokens: 0,
            messages: 0,
            models: models
                .iter()
                .map(|(model, cost)| DayModel {
                    model: (*model).to_owned(),
                    cost: *cost,
                    tokens: 0,
                })
                .collect(),
        }
    }

    fn snapshot(history: Vec<DayUsage>) -> Snapshot {
        let mut snapshot = Snapshot::empty(NOW);
        snapshot.history = history;
        snapshot
    }

    #[test]
    fn axis_labels_are_short() {
        assert_eq!(axis_money(0.0), "$0");
        assert_eq!(axis_money(250.0), "$250");
        assert_eq!(axis_money(2.5), "$2.5");
        assert_eq!(axis_money(1_500.0), "$1.5K");
    }

    #[test]
    fn nice_steps_are_round() {
        assert_eq!(nice_step(77.0), 100.0);
        assert_eq!(nice_step(30.0), 50.0);
        assert_eq!(nice_step(21.0), 25.0);
        assert_eq!(nice_step(0.0), 1.0);
    }

    #[test]
    fn ago_counts_minutes_hours_and_days() {
        assert_eq!(ago(30_000), "just now");
        assert_eq!(ago(5 * 60_000), "5m ago");
        assert_eq!(ago(3 * 3_600_000 + 60_000), "3h ago");
        assert_eq!(ago(2 * 86_400_000), "2d ago");
        assert_eq!(ago(-5), "just now");
    }

    #[test]
    fn colours_go_to_the_costliest_recent_models_and_stay_put_across_ranges() {
        let mut history: Vec<DayUsage> = (0..60)
            .map(|i| {
                day(
                    &format!("2026-09-{:02}", 1 + i % 28),
                    &[("old-model", 100.0)],
                )
            })
            .collect();
        history.extend((0..30).map(|i| {
            day(
                &format!("2026-10-{:02}", 1 + i),
                &[("a", 5.0), ("b", 4.0), ("c", 3.0), ("d", 2.0), ("e", 1.0)],
            )
        }));
        let snapshot = snapshot(history);

        for range in RANGES {
            let model = StatsModel::build(&snapshot, range, Tab::Latest, NOW);
            let names: Vec<_> = model
                .legend
                .iter()
                .map(|entry| entry.name.as_str())
                .collect();
            assert_eq!(names, ["a", "b", "c", "d", "Other"], "{range:?}");
        }
        let model = StatsModel::build(&snapshot, Range::Days(90), Tab::Latest, NOW);
        let old = model
            .by_model
            .iter()
            .find(|bar| bar.name == "old-model")
            .expect("in range");
        assert_eq!(
            old.series,
            Some(Series::Other),
            "a model out of use shares Other even when it tops the range"
        );
    }

    #[test]
    fn a_column_splits_its_cost_over_the_legend() {
        let snapshot = snapshot(vec![day(
            "2026-10-10",
            &[
                ("a", 5.0),
                ("b", 4.0),
                ("c", 3.0),
                ("d", 2.0),
                ("e", 1.0),
                ("f", 0.5),
            ],
        )]);
        let model = StatsModel::build(&snapshot, Range::Days(7), Tab::Latest, NOW);
        let column = &model.columns[0];
        assert_eq!(column.parts, [5.0, 4.0, 3.0, 2.0, 1.5]);
        assert_eq!(column.total, 15.5);
        assert_eq!(
            (column.short.as_str(), column.long.as_str()),
            ("Oct 10", "Sat, Oct 10")
        );
        assert_eq!((model.step, model.top), (5.0, 20.0));
    }

    #[test]
    fn with_four_models_or_fewer_there_is_no_other() {
        let mut snapshot = snapshot(vec![day("2026-10-10", &[("a", 5.0), ("b", 4.0)])]);
        snapshot.models = vec![
            ModelUsage {
                model: "a".into(),
                ..ModelUsage::default()
            },
            ModelUsage {
                model: "b".into(),
                ..ModelUsage::default()
            },
        ];
        let model = StatsModel::build(&snapshot, Range::Days(7), Tab::Latest, NOW);
        assert_eq!(model.legend.len(), 2);
        assert_eq!(model.columns[0].parts, [5.0, 4.0]);
    }

    #[test]
    fn the_range_is_the_newest_days_and_its_summary_averages_over_them() {
        let snapshot = snapshot(
            (1..=10)
                .map(|d| day(&format!("2026-10-{d:02}"), &[("a", f64::from(d))]))
                .collect(),
        );
        let model = StatsModel::build(&snapshot, Range::Days(7), Tab::Latest, NOW);
        assert_eq!(model.columns.len(), 7);
        assert_eq!(model.columns[0].short, "Oct 4");
        assert_eq!(model.range_summary, "$49.00 over 7 days · $7.00 a day");
    }

    #[test]
    fn the_session_table_follows_the_tab() {
        let session = |id: &str, cost: f64| LatestSession {
            session_id: id.to_owned(),
            project: "Developer-statusline".to_owned(),
            cost,
            total_tokens: 1_500_000,
            messages: 1_234,
            first_seen_ms: 0,
            last_activity_ms: NOW - 2 * 3_600_000,
            lifetime_cost: cost,
        };
        let mut snapshot = snapshot(Vec::new());
        snapshot.sessions.latest = vec![session("0123456789abcdef", 1.0)];
        snapshot.sessions.top = vec![session("fedcba9876543210", 99.0)];
        snapshot.ranged_sessions = vec![RangedSessions {
            range: Range::Days(7),
            stats: snapshot.sessions.clone(),
        }];
        let latest = StatsModel::build(&snapshot, Range::Days(7), Tab::Latest, NOW).sessions;
        assert_eq!(
            latest[0],
            SessionRow {
                project: "Developer-statusline".into(),
                session: "01234567".into(),
                cost: "$1.00".into(),
                share: String::new(),
                lifetime: String::new(),
                tokens: "1.5M".into(),
                messages: "1,234".into(),
                last_active: "2h ago".into(),
            }
        );
        assert_eq!(
            StatsModel::build(&snapshot, Range::Days(7), Tab::Top, NOW).sessions[0].session,
            "fedcba98"
        );
    }

    #[test]
    fn token_kinds_carry_their_share() {
        let mut snapshot = snapshot(Vec::new());
        snapshot.token_breakdown = vec![("Cache Read".into(), 979), ("Output".into(), 21)];
        let bars = StatsModel::build(&snapshot, Range::Days(7), Tab::Latest, NOW).by_kind;
        assert_eq!(bars[0].note.as_deref(), Some("97.9%"));
        assert_eq!(bars[1].label, "21");
    }

    /// Local midnight of `date`, plus `hours`.
    fn local_ms(date: &str, hours: f64) -> i64 {
        NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .earliest()
            .unwrap()
            .timestamp_millis()
            + sl_core::num::trunc_i64(hours * 3_600_000.0)
    }

    fn ranged_session(id: &str, cost: f64, lifetime_cost: f64) -> LatestSession {
        LatestSession {
            session_id: id.to_owned(),
            project: "p".to_owned(),
            cost,
            total_tokens: 0,
            messages: 0,
            first_seen_ms: 0,
            last_activity_ms: NOW,
            lifetime_cost,
        }
    }

    #[test]
    fn sessions_are_ranked_and_shared_within_the_range() {
        let mut snapshot = snapshot(
            (1..=10)
                .map(|d| day(&format!("2026-10-{d:02}"), &[("a", 10.0)]))
                .collect(),
        );
        // All time, an old session tops the list; it is not in these 3 days.
        snapshot.sessions.top = vec![ranged_session("old", 500.0, 500.0)];
        let stats = SessionStats {
            top: vec![
                ranged_session("big", 15.0, 15.0),
                ranged_session("long", 9.0, 200.0),
            ],
            ..SessionStats::default()
        };
        snapshot.ranged_sessions = vec![RangedSessions {
            range: Range::Days(3),
            stats,
        }];
        let model = StatsModel::build(&snapshot, Range::Days(3), Tab::Top, NOW);
        let rows: Vec<(&str, &str, &str, &str)> = model
            .sessions
            .iter()
            .map(|s| {
                (
                    s.session.as_str(),
                    s.cost.as_str(),
                    s.share.as_str(),
                    s.lifetime.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("big", "$15.00", "50%", ""),
                ("long", "$9.00", "30%", "$200.00")
            ],
            "a share of the range's $30, and all time only where it says more"
        );
        assert_eq!(model.range_note, "last 3 days");
        assert_eq!(
            StatsModel::build(&snapshot, Range::Days(7), Tab::Top, NOW).sessions[0].session,
            "old",
            "a range with no sessions of its own falls back to all time"
        );
    }

    #[test]
    fn the_limit_week_runs_from_its_reset_and_marks_the_resets_before() {
        let mut snapshot = snapshot(
            (1..=20)
                .map(|d| day(&format!("2026-10-{d:02}"), &[("a", 10.0)]))
                .collect(),
        );
        let now = local_ms("2026-10-20", 9.0);
        // Reset Tuesdays at 14:00: the week began on the 13th.
        let resets_at_ms = local_ms("2026-10-20", 14.0);
        snapshot.limit_week = Some(LimitWeek {
            start_ms: resets_at_ms - predictions::WEEKLY_WINDOW_MS,
            resets_at_ms,
            // 7 days after the 13th at $10, and $5 of the 13th's $10.
            cost: 75.0,
            models: vec![("a".into(), 75.0)],
            resets: vec![
                resets_at_ms - 2 * predictions::WEEKLY_WINDOW_MS,
                resets_at_ms - predictions::WEEKLY_WINDOW_MS,
            ],
            // Given back on the 16th, from 80% to 40%.
            early: vec![EarlyReset {
                at_ms: local_ms("2026-10-16", 10.0),
                before: 80.0,
                after: 40.0,
            }],
        });
        let model = StatsModel::build(&snapshot, Range::LimitWeek, Tab::Latest, now);
        assert_eq!(model.range, Range::LimitWeek);
        assert_eq!(model.columns.len(), 8, "the 13th to the 20th");
        assert_eq!(model.columns[1].short, "Oct 14");
        assert!(
            model.range_summary.starts_with("$75.00 since the reset "),
            "{}",
            model.range_summary
        );
        assert_eq!(
            model.by_model[0].label, "$75.00",
            "on the clock, not the days'"
        );
        assert_eq!(
            model.columns[0].total, 5.0,
            "the first day from the reset on"
        );
        assert_eq!(model.columns[0].short, "Oct 13 14:00");
        assert_eq!(model.columns[0].long, "Tue, Oct 13 from 14:00");
        // $75 over the 6 days and 19 hours since.
        assert!(
            model.range_summary.ends_with("$11.04 a day"),
            "{}",
            model.range_summary
        );
        let early = StatsModel::build(
            &snapshot,
            Range::LimitWeek,
            Tab::Latest,
            resets_at_ms - predictions::WEEKLY_WINDOW_MS + 5 * 3_600_000,
        );
        assert!(
            early.range_summary.ends_with("$15.00 an hour"),
            "under a day: {}",
            early.range_summary
        );
        assert_eq!(model.columns[1].total, 10.0);
        let early = |marks: &[ResetMark]| -> Vec<(usize, Option<String>)> {
            marks
                .iter()
                .map(|mark| (mark.column, mark.early.clone()))
                .collect()
        };
        assert_eq!(
            early(&model.resets),
            [(3, Some("\u{2212}40%".to_owned()))],
            "it starts at its reset: only the early one, on the 16th"
        );
        let eight = StatsModel::build(&snapshot, Range::Days(8), Tab::Latest, now);
        assert_eq!(
            early(&eight.resets),
            [(0, None), (3, Some("\u{2212}40%".to_owned()))],
            "the 13th, first of 8 days, and the 16th"
        );
        assert!((eight.resets[0].fraction - 14.0 / 24.0).abs() < 0.05);
        assert!((eight.resets[1].fraction - 10.0 / 24.0).abs() < 0.05);

        let month = StatsModel::build(&snapshot, Range::Days(30), Tab::Latest, now);
        assert_eq!(
            early(&month.resets),
            [(5, None), (12, None), (15, Some("\u{2212}40%".to_owned()))],
            "the 6th, the 13th and the 16th"
        );

        snapshot.limit_week = None;
        let none = StatsModel::build(&snapshot, Range::LimitWeek, Tab::Latest, now);
        assert_eq!(
            (none.range, none.has_limit_week, none.resets.len()),
            (Range::Days(7), false, 0),
            "no limit week: the last 7 days stand in"
        );
    }
}
