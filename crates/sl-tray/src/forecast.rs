//! The weekly window's forecast, from its user's own usual week.
//!
//! The straight line ([`predictions::window_projection`]) assumes every hour
//! of the week goes alike. Use does not: workdays, evenings and weekends each
//! go at their own rate, and much the same one week after week. So this
//! learns, from this machine's own usage store, what its user usually spends
//! in each local hour of the week, and expects the hours left before the reset
//! to go the same way -- scaled by how busy this week has been so far. Nothing
//! here is about any one user's habits: all of it is learned from the store.
//!
//! The store measures use in dollars at API prices; the meter is about the
//! limit's percentage. Within a week the percentage goes as the dollars, at a
//! rate this week's own reading gives -- not a rate carried over from another
//! week, since use the store cannot see (another machine, claude.ai) counts
//! toward the limit too and changes from week to week. So the dollars still to
//! come convert at this week's percent per dollar.
//!
//! `sl-usage`'s `examples/forecast_backtest.rs` replays past weeks to score
//! this against the straight line.
//!
//! [`predictions::window_projection`]: crate::predictions::window_projection

use chrono::{Datelike, TimeZone, Timelike};
use serde::{Deserialize, Serialize};
use sl_usage::cache::BlockEntry;

const HOUR_MS: i64 = 3_600_000;
/// Hours in a week: the usual week's slots.
pub const HOURS_IN_WEEK: usize = 168;
const WEEK_MS: i64 = 168 * HOUR_MS;
/// How many finished weeks the usual week is learned from. The latest counts
/// most, each one before it half as much.
const HISTORY_WEEKS: usize = 6;
/// Fewer finished weeks with any use than this is no habit yet: the straight
/// line stands.
const MIN_WEEKS: usize = 2;
/// How far into the week before a forecast: the straight line's own floor, so
/// both start together. Until then this week's percent per dollar rests on too
/// little use to convert by.
const MIN_ELAPSED_SHARE: f64 = crate::predictions::MIN_PROJECTION_ELAPSED_PERCENT / 100.0;

/// What a weekly forecast needs at render time, learned by the refresh.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WeeklyForecast {
    /// The usual spend in each local hour of the week, Monday 00:00 first:
    /// [`HOURS_IN_WEEK`] of them.
    pub usual: Vec<f64>,
    /// This window's spend, as of the refresh.
    pub spent: f64,
    /// When the window this is about resets, epoch ms.
    pub resets_at_ms: i64,
}

/// Where a window is heading.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Outlook {
    /// Percent of the limit used by the reset.
    pub projected: f64,
    /// When the limit runs out, when that is before the reset.
    pub runs_out_at_ms: Option<i64>,
}

/// Where in the week `at_ms` falls in `tz`: Monday 00:00-01:00 is 0.
fn hour_of_week<Tz: TimeZone>(at_ms: i64, tz: &Tz) -> usize {
    chrono::DateTime::from_timestamp_millis(at_ms).map_or(0, |at| {
        let local = at.with_timezone(tz);
        (local.weekday().num_days_from_monday() * 24 + local.hour()) as usize
    })
}

/// How far back the entries [`usual_week`] learns from need to reach.
pub fn lookback_ms(resets_at_ms: i64) -> i64 {
    resets_at_ms.saturating_sub(
        WEEK_MS.saturating_mul(i64::try_from(HISTORY_WEEKS + 1).unwrap_or(i64::MAX)),
    )
}

/// The usual week of the window resetting at `resets_at_ms`: the finished
/// weeks before it, each the same 7 days before the next, hour by local hour,
/// the latest counting most. `None` while there is no habit to learn.
pub fn usual_week<Tz: TimeZone>(
    entries: &[BlockEntry],
    resets_at_ms: i64,
    tz: &Tz,
) -> Option<Vec<f64>> {
    let start = resets_at_ms - WEEK_MS;
    let mut weeks = vec![vec![0.0_f64; HOURS_IN_WEEK]; HISTORY_WEEKS];
    for entry in entries.iter().filter(|entry| entry.timestamp_ms < start) {
        // 0 is the week just before this one.
        let Ok(back) = usize::try_from((start - 1 - entry.timestamp_ms) / WEEK_MS) else {
            continue;
        };
        if let Some(week) = weeks.get_mut(back) {
            week[hour_of_week(entry.timestamp_ms, tz)] += entry.cost;
        }
    }
    let totals: Vec<f64> = weeks.iter().map(|week| week.iter().sum()).collect();
    if totals.iter().filter(|total| **total > 0.0).count() < MIN_WEEKS {
        return None;
    }
    let mut usual = vec![0.0_f64; HOURS_IN_WEEK];
    let (mut weight, mut weights) = (1.0, 0.0);
    for (week, total) in weeks.iter().zip(&totals) {
        // A week with no use at all is before use began, or away: not a habit.
        if *total > 0.0 {
            for (slot, spent) in usual.iter_mut().zip(week) {
                *slot += weight * spent;
            }
            weights += weight;
        }
        weight *= 0.5;
    }
    for slot in &mut usual {
        *slot /= weights;
    }
    Some(usual)
}

/// This window's spend: `entries` from its start to its reset.
pub fn spent_in_window(entries: &[BlockEntry], resets_at_ms: i64) -> f64 {
    let start = resets_at_ms - WEEK_MS;
    entries
        .iter()
        .filter(|entry| (start..resets_at_ms).contains(&entry.timestamp_ms))
        .map(|entry| entry.cost)
        .sum()
}

/// `[from, to)` in pieces that each lie within one clock hour: each piece's
/// start and its share of an hour.
fn pieces(from: i64, to: i64) -> impl Iterator<Item = (i64, f64)> {
    std::iter::successors(Some(from).filter(|at| *at < to), move |at| {
        let next = (at.div_euclid(HOUR_MS) + 1) * HOUR_MS;
        Some(next).filter(|next| *next < to)
    })
    .map(move |at| {
        let end = ((at.div_euclid(HOUR_MS) + 1) * HOUR_MS).min(to);
        (at, (end - at) as f64 / HOUR_MS as f64)
    })
}

impl WeeklyForecast {
    /// What the usual week spends over `[from, to)`.
    fn usual_over<Tz: TimeZone>(&self, from: i64, to: i64, tz: &Tz) -> f64 {
        pieces(from, to)
            .map(|(at, share)| share * self.usual.get(hour_of_week(at, tz)).copied().unwrap_or(0.0))
            .sum()
    }

    /// Where the window is heading from `used` percent at `now_ms`.
    ///
    /// The rest of the week goes as the usual week, times how busy this week
    /// has been against it -- pulled toward "as usual" by how little of the
    /// usual week has gone by yet -- converted to percent at this week's own
    /// rate. `None` (so the straight line stands) outside the window, before
    /// [`MIN_ELAPSED_SHARE`] of it, or with nothing yet to convert by.
    ///
    /// `forgiven` is what early resets in the window gave back: used, so
    /// part of this week's percent per dollar, though no longer counted.
    pub fn outlook<Tz: TimeZone>(
        &self,
        used: f64,
        forgiven: f64,
        now_ms: i64,
        tz: &Tz,
    ) -> Option<Outlook> {
        let start = self.resets_at_ms - WEEK_MS;
        let elapsed = (now_ms - start) as f64 / WEEK_MS as f64;
        if !(MIN_ELAPSED_SHARE..1.0).contains(&elapsed) || self.spent <= 0.0 {
            return None;
        }
        let so_far = self.usual_over(start, now_ms, tz);
        let rest = self.usual_over(now_ms, self.resets_at_ms, tz);
        if so_far <= 0.0 {
            return None;
        }
        let seen = so_far / (so_far + rest);
        let busyness = (1.0 + seen * (self.spent / so_far - 1.0)).max(0.0);
        // Percent of the limit per dollar the usual week would spend.
        let rate = (used + forgiven) / self.spent * busyness;
        let projected = used + rate * rest;
        Some(Outlook {
            projected,
            runs_out_at_ms: self.runs_out(used, rate, now_ms, tz),
        })
    }

    /// When `used` reaches 100% at `rate` per usual dollar, if before the reset.
    fn runs_out<Tz: TimeZone>(&self, used: f64, rate: f64, now_ms: i64, tz: &Tz) -> Option<i64> {
        let mut left = 100.0 - used;
        if left <= 0.0 {
            return Some(now_ms);
        }
        for (at, share) in pieces(now_ms, self.resets_at_ms) {
            let per_hour = rate * self.usual.get(hour_of_week(at, tz)).copied().unwrap_or(0.0);
            let piece = per_hour * share;
            if piece >= left && per_hour > 0.0 {
                return Some(at + sl_core::num::trunc_i64(left / per_hour * HOUR_MS as f64));
            }
            left -= piece;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    /// A Tuesday 19:00 UTC: when the windows here reset.
    const RESET: i64 = 1_796_756_400_000;
    const START: i64 = RESET - WEEK_MS;

    fn entry(at: i64, cost: f64) -> BlockEntry {
        BlockEntry {
            timestamp_ms: at,
            cost,
            tokens: 1,
        }
    }

    /// `weeks` finished weeks before the window, each spending `per_hour`
    /// in every hour that `busy` says is a working one.
    fn history(weeks: i64, per_hour: f64, busy: impl Fn(usize) -> bool) -> Vec<BlockEntry> {
        let mut entries = Vec::new();
        for back in 1..=weeks {
            for hour in 0..168 {
                let at = START - back * WEEK_MS + hour * HOUR_MS + 60_000;
                if busy(hour_of_week(at, &Utc)) {
                    entries.push(entry(at, per_hour));
                }
            }
        }
        entries
    }

    /// Monday to Friday, 9 to 17.
    fn workday(hour: usize) -> bool {
        hour < 5 * 24 && (9..17).contains(&(hour % 24))
    }

    #[test]
    fn hours_of_the_week_start_on_monday() {
        // RESET is a Tuesday 19:00 UTC: 24 + 19.
        assert_eq!(hour_of_week(RESET, &Utc), 43);
        // Five days on, plus 4h 59m: Sunday 23:59, the week's last hour.
        assert_eq!(
            hour_of_week(RESET + 5 * 24 * HOUR_MS + 4 * HOUR_MS + 59 * 60_000, &Utc),
            HOURS_IN_WEEK - 1
        );
    }

    #[test]
    fn the_usual_week_is_learned_hour_by_hour_with_the_latest_week_counting_most() {
        let mut entries = history(1, 10.0, workday);
        // The week before spent twice as much in the same hours.
        entries.extend(
            history(2, 10.0, workday)
                .into_iter()
                .filter(|e| e.timestamp_ms < START - WEEK_MS),
        );
        let usual = usual_week(&entries, RESET, &Utc).expect("two weeks of use");
        // (1 × 10 + 0.5 × 20) / 1.5
        let monday_ten = 10;
        assert!(
            (usual[monday_ten] - 10.0).abs() < 1e-9,
            "{}",
            usual[monday_ten]
        );
        assert_eq!(usual[3], 0.0, "nothing at 3am");
        assert_eq!(usual[5 * 24 + 10], 0.0, "nor on a Saturday");
    }

    #[test]
    fn there_is_no_usual_week_without_two_weeks_of_use() {
        assert_eq!(
            usual_week(&history(1, 10.0, workday), RESET, &Utc),
            None,
            "one week is not a habit"
        );
        // A week away between two: the weeks with use are the habit.
        let mut entries = history(1, 10.0, workday);
        entries.extend(
            history(3, 10.0, workday)
                .into_iter()
                .filter(|e| e.timestamp_ms < START - 2 * WEEK_MS),
        );
        let usual = usual_week(&entries, RESET, &Utc).expect("two weeks of use");
        assert!(
            (usual.iter().sum::<f64>() - 400.0).abs() < 1e-6,
            "not halved by the week away"
        );
        let old = history(9, 10.0, workday)
            .into_iter()
            .filter(|e| e.timestamp_ms < START - 6 * WEEK_MS)
            .collect::<Vec<_>>();
        assert_eq!(
            usual_week(&old, RESET, &Utc),
            None,
            "use more than six weeks back is not looked at"
        );
    }

    fn forecast(spent: f64) -> WeeklyForecast {
        WeeklyForecast {
            usual: usual_week(&history(3, 10.0, workday), RESET, &Utc).unwrap(),
            spent,
            resets_at_ms: RESET,
        }
    }

    /// Saturday noon, in a week reset on Tuesdays at 19:00, of the usual
    /// week's 40 working hours at $10: Wednesday to Friday's ($240) gone,
    /// Monday's and Tuesday's ($160) to come.
    const SATURDAY_NOON: i64 = RESET - 3 * 24 * HOUR_MS - 7 * HOUR_MS;

    #[test]
    fn the_rest_of_the_week_goes_as_the_usual_one() {
        let usual = forecast(0.0);
        assert!((usual.usual_over(START, SATURDAY_NOON, &Utc) - 240.0).abs() < 1e-6);
        assert!((usual.usual_over(SATURDAY_NOON, RESET, &Utc) - 160.0).abs() < 1e-6);
        // Spent as usual, and 48% used for it: 0.2 points a dollar, 160 to come.
        let outlook = WeeklyForecast {
            spent: 240.0,
            ..usual
        }
        .outlook(48.0, 0.0, SATURDAY_NOON, &Utc)
        .unwrap();
        assert!((outlook.projected - 80.0).abs() < 1e-6, "{outlook:?}");
        assert_eq!(outlook.runs_out_at_ms, None);
    }

    #[test]
    fn a_busier_week_than_usual_is_expected_to_stay_busier() {
        // The same 0.125 points a dollar; one week spent as usual, the other twice
        // that. 60% of the usual week gone, so the busier one is taken as 1.6×.
        let as_usual = WeeklyForecast {
            spent: 240.0,
            ..forecast(0.0)
        }
        .outlook(30.0, 0.0, SATURDAY_NOON, &Utc)
        .unwrap();
        let busier = WeeklyForecast {
            spent: 480.0,
            ..forecast(0.0)
        }
        .outlook(60.0, 0.0, SATURDAY_NOON, &Utc)
        .unwrap();
        assert!(
            (as_usual.projected - (30.0 + 0.125 * 160.0)).abs() < 1e-6,
            "{as_usual:?}"
        );
        assert!(
            (busier.projected - (60.0 + 0.125 * 1.6 * 160.0)).abs() < 1e-6,
            "{busier:?}"
        );
    }

    #[test]
    fn it_runs_out_in_the_first_working_hours_that_reach_the_limit() {
        // 90% used for the usual $240: 0.375 points a dollar, 3.75 an hour from
        // Monday 9:00, so the last 10 points go by 11:40.
        let outlook = WeeklyForecast {
            spent: 240.0,
            ..forecast(0.0)
        }
        .outlook(90.0, 0.0, SATURDAY_NOON, &Utc)
        .unwrap();
        assert!(outlook.projected > 100.0);
        let monday_nine = RESET - 34 * HOUR_MS;
        let at = outlook.runs_out_at_ms.expect("runs out before the reset");
        assert!(
            (at - (monday_nine + 2 * HOUR_MS + 40 * 60_000)).abs() < 1_000,
            "{} minutes after 9",
            (at - monday_nine) / 60_000
        );
        let spent = WeeklyForecast {
            spent: 240.0,
            ..forecast(0.0)
        }
        .outlook(100.0, 0.0, SATURDAY_NOON, &Utc)
        .unwrap();
        assert_eq!(spent.runs_out_at_ms, Some(SATURDAY_NOON), "already out");
    }

    #[test]
    fn an_early_reset_does_not_cheapen_the_rest_of_the_week() {
        // 96% used for the usual $240, reset to 48%: still 0.4 points a dollar,
        // so the $160 to come is 64 points, not the 32 that 48% over $240 says.
        let reset = WeeklyForecast {
            spent: 240.0,
            ..forecast(0.0)
        }
        .outlook(48.0, 48.0, SATURDAY_NOON, &Utc)
        .unwrap();
        assert!((reset.projected - 112.0).abs() < 1e-6, "{reset:?}");
        assert!(reset.runs_out_at_ms.is_some(), "it still runs out");
    }

    #[test]
    fn there_is_no_forecast_early_in_the_week_or_without_spend_to_convert() {
        let usual = forecast(50.0);
        assert_eq!(
            usual.outlook(5.0, 0.0, START + HOUR_MS, &Utc),
            None,
            "an hour in"
        );
        assert_eq!(
            usual.outlook(5.0, 0.0, RESET + 1, &Utc),
            None,
            "after the reset"
        );
        let nothing = WeeklyForecast {
            spent: 0.0,
            ..usual
        };
        assert_eq!(
            nothing.outlook(5.0, 0.0, RESET - 24 * HOUR_MS, &Utc),
            None,
            "nothing spent here"
        );
    }

    #[test]
    fn this_windows_spend_is_from_its_start_to_its_reset() {
        let entries = [
            entry(START - 1, 5.0),
            entry(START, 1.0),
            entry(RESET - 1, 2.0),
            entry(RESET, 9.0),
        ];
        assert!((spent_in_window(&entries, RESET) - 3.0).abs() < 1e-9);
    }

    #[test]
    fn pieces_split_at_the_hour() {
        let from = 10 * HOUR_MS + 30 * 60_000;
        let got: Vec<(i64, f64)> = pieces(from, 12 * HOUR_MS + 15 * 60_000).collect();
        assert_eq!(
            got,
            [(from, 0.5), (11 * HOUR_MS, 1.0), (12 * HOUR_MS, 0.25)]
        );
        assert_eq!(pieces(from, from).count(), 0);
    }
}
