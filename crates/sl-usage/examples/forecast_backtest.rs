//! Replay past weekly windows hour by hour and score ways of forecasting
//! where a week's usage ends, against where it actually ended. Not part of any
//! build; run it by hand:
//!
//! ```sh
//! cargo run --release -p sl-usage --example forecast_backtest -- [usage.sqlite] [a reset, epoch ms]
//! ```
//!
//! The store defaults to the tray's own, opened read-only. Weeks are the
//! 7-day windows that end at the reset given (the weekly limit's
//! `resets_at`) and every week before it, so hour `h` of every week is the
//! same hour of the week.
//!
//! Forecasts are in dollars at API prices: the store has every past message's
//! cost but no record of the limit's percentage. Within a week the percentage
//! goes as the dollars, at a rate that week's own reading gives, so a forecast
//! good in dollars is good in percent: projected % = used % × forecast / spent.
//!
//! Each method sees only the week so far and the weeks before it.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "a measurement tool run by hand: it fails loudly and prints its findings"
)]

use rusqlite::{Connection, OpenFlags};

const HOUR_MS: i64 = 3_600_000;
const HOURS: usize = 168;
const WEEK_MS: i64 = 168 * HOUR_MS;
/// The first hour a forecast is scored at: 5% of the week, as the tray's
/// straight-line projection waits for.
const FIRST_HOUR: usize = 9;
/// How many weeks back the history reaches, and how fast its weight halves.
const HISTORY_WEEKS: usize = 6;
const HALF_LIFE_WEEKS: f64 = 1.0;
/// A week is scored only against a usual week of at least this share of the
/// busiest week seen: weeks while use was ramping up are not a habit to learn
/// from. Relative, so it means the same at any level of use.
const MIN_USUAL_SHARE: f64 = 1.0 / 3.0;

/// One week's spend, hour by hour.
type Week = [f64; HOURS];

/// Every week ending at `reset_ms` and before it: index 0 is the week ending
/// at the reset (still under way, if the reset is ahead), 1 the one before.
fn load(path: &str, reset_ms: i64) -> Vec<Week> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("the store opens");
    let mut statement = conn
        .prepare("SELECT timestamp_ms, cost FROM rows WHERE source = 0 AND counted = 1 AND timestamp_ms < ?1")
        .unwrap();
    let mut weeks: Vec<Week> = Vec::new();
    let rows = statement
        .query_map([reset_ms], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?))
        })
        .unwrap();
    for row in rows {
        let (at, cost) = row.unwrap();
        let back = usize::try_from((reset_ms - 1 - at) / WEEK_MS).unwrap();
        let start = reset_ms - i64::try_from(back + 1).unwrap() * WEEK_MS;
        let hour = usize::try_from((at - start) / HOUR_MS).unwrap();
        if weeks.len() <= back {
            weeks.resize(back + 1, [0.0; HOURS]);
        }
        weeks[back][hour] += cost;
    }
    weeks
}

/// The usual week before week `k`: the weeks before it, averaged hour by
/// hour, each worth half the one after it.
fn profile(weeks: &[Week], k: usize) -> Option<Week> {
    let mut sum = [0.0; HOURS];
    let mut weights = 0.0;
    for (distance, week) in weeks
        .iter()
        .enumerate()
        .skip(k + 1)
        .take(HISTORY_WEEKS)
        .map(|(j, week)| (j - k - 1, week))
    {
        let weight = 0.5_f64.powf(distance as f64 / HALF_LIFE_WEEKS);
        for (total, spent) in sum.iter_mut().zip(week) {
            *total += weight * spent;
        }
        weights += weight;
    }
    (weights > 0.0).then(|| sum.map(|total| total / weights))
}

/// The usual week smoothed over `radius` hours either side: one week's
/// Tuesday 3pm is noise, the afternoons around it less so.
fn smooth(week: &Week, radius: usize) -> Week {
    let mut out = [0.0; HOURS];
    for (hour, slot) in out.iter_mut().enumerate() {
        let from = hour.saturating_sub(radius);
        let to = (hour + radius + 1).min(HOURS);
        *slot = week[from..to].iter().sum::<f64>() / (to - from) as f64;
    }
    // Smoothing keeps the week's total only away from its ends; put it back.
    let (before, after): (f64, f64) = (week.iter().sum(), out.iter().sum());
    if after > 0.0 {
        for slot in &mut out {
            *slot *= before / after;
        }
    }
    out
}

/// The usual week in local time: a row a day, a column an hour, each cell
/// that hour's usual spend as a bar against the busiest hour's; and each
/// day's usual total. `start_ms` is when the week's hour 0 is.
fn print_usual_week(usual: &Week, start_ms: i64) {
    use chrono::{Datelike, Timelike};
    const BARS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let mut grid = [[0.0_f64; 24]; 7];
    for (hour, spent) in usual.iter().enumerate() {
        let at = start_ms + i64::try_from(hour).unwrap() * HOUR_MS;
        let local = chrono::DateTime::from_timestamp_millis(at)
            .unwrap()
            .with_timezone(&chrono::Local);
        grid[local.weekday().num_days_from_monday() as usize][local.hour() as usize] += spent;
    }
    let busiest = grid.iter().flatten().copied().fold(0.0, f64::max);
    println!(
        "\nyour usual week, local time (each bar is that hour's usual spend; █ = ${busiest:.0}/h):"
    );
    println!(
        "       {}",
        (0..24)
            .map(|hour| if hour % 3 == 0 {
                format!("{hour:<3}")
            } else {
                String::new()
            })
            .collect::<String>()
    );
    let total: f64 = usual.iter().sum();
    for (day, name) in ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
        .iter()
        .enumerate()
    {
        let bars: String = grid[day]
            .iter()
            .map(|spent| {
                if *spent <= 0.0 || busiest <= 0.0 {
                    return '·';
                }
                let level = (spent / busiest * 8.0).ceil().clamp(1.0, 8.0);
                BARS[usize::try_from(sl_core::num::trunc_i64(level)).unwrap()]
            })
            .collect();
        let day_total: f64 = grid[day].iter().sum();
        println!(
            "  {name}  {bars}  ${day_total:>6.0}  {:>3.0}%",
            100.0 * day_total / total
        );
    }
    println!("  week total ${total:.0}");
}

/// What a method knows at hour `t` of a week.
struct Seen<'a> {
    week: &'a Week,
    t: usize,
    usual: &'a Week,
}

impl Seen<'_> {
    fn so_far(&self) -> f64 {
        self.week[..self.t].iter().sum()
    }
    fn usual_so_far(&self) -> f64 {
        self.usual[..self.t].iter().sum()
    }
    fn usual_rest(&self) -> f64 {
        self.usual[self.t..].iter().sum()
    }
    /// How this week compares with the usual one so far, pulled toward "the
    /// same" by how little of the usual week has been seen yet.
    fn busyness(&self) -> f64 {
        let (expected, total) = (self.usual_so_far(), self.usual.iter().sum::<f64>());
        if expected <= 0.0 || total <= 0.0 {
            return 1.0;
        }
        let seen = expected / total;
        1.0 + seen * (self.so_far() / expected - 1.0)
    }
    /// The same over the last `hours`, unshrunk.
    fn recent_busyness(&self, hours: usize) -> Option<f64> {
        let from = self.t.saturating_sub(hours);
        let usual: f64 = self.usual[from..self.t].iter().sum();
        let spent: f64 = self.week[from..self.t].iter().sum();
        (usual > 0.0).then(|| spent / usual)
    }
}

type Method = (&'static str, fn(&Seen) -> f64);

const METHODS: &[Method] = &[
    // Today's tray: the week so far, continued at its average rate.
    ("straight line", |seen| {
        seen.so_far() * HOURS as f64 / seen.t as f64
    }),
    // The rest of the week as the usual week spent it.
    ("usual week", |seen| seen.so_far() + seen.usual_rest()),
    // The same, scaled by how busy this week has been.
    ("usual × this week", |seen| {
        seen.so_far() + seen.busyness() * seen.usual_rest()
    }),
    // Halfway between the straight line and the usual week, scaled.
    ("half and half", |seen| {
        let line = seen.so_far() * HOURS as f64 / seen.t as f64;
        f64::midpoint(line, seen.so_far() + seen.busyness() * seen.usual_rest())
    }),
    // The same, leaning on the last day for how busy it is now.
    ("usual × this week, last day", |seen| {
        let week = seen.busyness();
        let k = seen
            .recent_busyness(24)
            .map_or(week, |day| f64::midpoint(week, day));
        seen.so_far() + k * seen.usual_rest()
    }),
];

struct Score {
    /// Absolute and signed errors as fractions of the actual total, by day.
    abs: [Vec<f64>; 7],
    signed: [Vec<f64>; 7],
    /// Absolute errors in the order scored: week by week, hour by hour.
    flat: Vec<f64>,
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        f64::NAN
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let default_store = dirs::home_dir()
        .unwrap()
        .join(".cache/statusline/usage.sqlite");
    let path = args
        .get(1)
        .cloned()
        .unwrap_or_else(|| default_store.to_string_lossy().into_owned());
    // The weekly window's reset as the status line last captured it.
    let reset_ms: i64 = args.get(2).map_or_else(
        || {
            let capture: sl_core::types::LimitsCapture =
                sl_core::paths::read_json(&sl_core::paths::limits_path())
                    .expect("a capture in limits.json, or a reset given");
            let window = capture
                .rate_limits
                .and_then(|limits| limits.seven_day)
                .expect("a weekly window in the capture");
            sl_core::format::resets_at_ms(window.resets_at.as_ref().expect("a reset time"))
                .expect("a reset time that parses")
        },
        |arg| arg.parse().expect("a reset in epoch ms"),
    );
    let now_ms = chrono::Utc::now().timestamp_millis();
    let weeks = load(&path, reset_ms);

    println!("weeks (ending at the reset, newest first):");
    for (k, week) in weeks.iter().enumerate().take(HISTORY_WEEKS + 4) {
        let end =
            chrono::DateTime::from_timestamp_millis(reset_ms - i64::try_from(k).unwrap() * WEEK_MS)
                .unwrap();
        println!(
            "  {k}: ends {}  ${:>8.2}",
            end.format("%a %b %d %H:%MZ"),
            week.iter().sum::<f64>()
        );
    }

    // A week is scored once it is over and has a history worth the name.
    let busiest = weeks
        .iter()
        .skip(1)
        .map(|week| week.iter().sum::<f64>())
        .fold(0.0, f64::max);
    let scored: Vec<usize> = (0..weeks.len())
        .filter(|&k| reset_ms - i64::try_from(k).unwrap() * WEEK_MS <= now_ms)
        .filter(|&k| {
            profile(&weeks, k)
                .is_some_and(|usual| usual.iter().sum::<f64>() >= MIN_USUAL_SHARE * busiest)
        })
        .collect();
    println!("\nscored weeks: {scored:?}");
    if let Some(usual) = profile(&weeks, 0) {
        print_usual_week(&usual, reset_ms - WEEK_MS);
    }

    for radius in [0, 2] {
        println!(
            "\nusual week smoothed over ±{radius}h. mean |error| as % of the week's actual total (signed bias in brackets), by day of the week:"
        );
        print!("  {:<30}", "method");
        for day in 1..=7 {
            print!("  day {day:<9}");
        }
        println!("  all");
        for (name, method) in METHODS {
            let mut score = Score {
                abs: Default::default(),
                signed: Default::default(),
                flat: Vec::new(),
            };
            for &k in &scored {
                let usual = smooth(&profile(&weeks, k).unwrap(), radius);
                let actual: f64 = weeks[k].iter().sum();
                for t in FIRST_HOUR..HOURS {
                    let forecast = method(&Seen {
                        week: &weeks[k],
                        t,
                        usual: &usual,
                    });
                    let error = (forecast - actual) / actual;
                    score.abs[t / 24].push(error.abs());
                    score.signed[t / 24].push(error);
                    score.flat.push(error.abs());
                }
            }
            print!("  {name:<30}");
            for day in 0..7 {
                print!(
                    "  {:>4.0}% ({:>+4.0})",
                    100.0 * mean(&score.abs[day]),
                    100.0 * mean(&score.signed[day])
                );
            }
            print!("  {:>4.0}%   by week:", 100.0 * mean(&score.abs.concat()));
            for (i, &k) in scored.iter().enumerate() {
                let per: Vec<f64> = (0..HOURS - FIRST_HOUR)
                    .map(|j| score.flat[i * (HOURS - FIRST_HOUR) + j])
                    .collect();
                print!(" {k}:{:.0}%", 100.0 * mean(&per));
            }
            println!();
        }
    }

    // The week under way, if the reset is ahead.
    if reset_ms > now_ms
        && let Some(usual) = profile(&weeks, 0)
    {
        let t = usize::try_from((now_ms - (reset_ms - WEEK_MS)) / HOUR_MS)
            .unwrap()
            .clamp(1, HOURS);
        let usual = smooth(&usual, 2);
        let seen = Seen {
            week: &weeks[0],
            t,
            usual: &usual,
        };
        println!(
            "\nthis week, {t}h in, ${:.2} so far; forecast total:",
            seen.so_far()
        );
        for (name, method) in METHODS {
            println!("  {name:<30} ${:>8.2}", method(&seen));
        }
    }
}
