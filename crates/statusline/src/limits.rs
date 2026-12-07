//! Best-effort capture of the status-line payload's `rate_limits`, for the
//! tray to read.
//!
//! Claude Code hands the status line its rate-limit windows on every turn and
//! nothing else on this machine ever sees them: the tray has no way to ask for
//! them, and asking Anthropic for them would mean a Keychain token and a
//! network call, which this workspace deliberately does not do. So the hook
//! that already receives them writes them down.
//!
//! Two rules shape everything below.
//!
//! 1. **The value is stored verbatim.** It is captured as a raw
//!    `serde_json::Value` straight off the payload, *not* routed through
//!    [`sl_core::types::RateLimits`]: a field this workspace does not model
//!    yet has to survive into the file, or the capture is only ever as good as
//!    the last time somebody updated a struct.
//! 2. **Nothing here may affect the status line.** Every error is swallowed.
//!    A full disk, a read-only cache directory or a payload in a shape nobody
//!    expected all mean "no capture this turn" and nothing else -- the line has
//!    already been printed by the time any of this runs.
//!
//! Every open session writes the same file, each with the limits from its own
//! last API response, so an idle session's old reading would otherwise
//! replace a fresh one whenever its line re-renders. A reading is therefore
//! dated by when its session last heard from the API, not by when its line
//! rendered: Claude Code appends each response to the session's transcript, so
//! the transcript's last write is that time. A window already in the file
//! survives a write that is older: one that resets earlier, or the same window
//! read before the one held.
//!
//! Not "the same window with less used": use can fall within a window, when
//! Anthropic resets a user's limits early and keeps the reset time, and the
//! highest reading would then stand until the window ended. Each window's date
//! is kept beside it in `observed_ms`, since one write can keep one window
//! and replace another. The capture's own date, `captured_at_ms`, is the
//! newest of them, and only ever moves forward, so the tray never shows a
//! frozen percentage as live.
//!
//! Such a reset is written down too, in `forgiven`: each drop, `[before,
//! after]`, against the window it fell in. The tray converts the dollars still
//! to come into percent at the week's own rate, percent used per dollar spent,
//! and a reset lowers the percent but not the dollars behind it; the drops
//! give the points back. A reading from before the reset can still surface
//! once more, from a session idle since then that wakes, and fall again at
//! that session's next response: a drop from where an earlier one fell from is
//! that, not a second reset, and is not counted twice.

use std::path::Path;
use std::time::UNIX_EPOCH;

use serde_json::{Map, Value};

/// Capture the payload's `rate_limits` into `<cache_dir>/limits.json`.
///
/// `raw` is the untouched stdin payload, re-parsed here rather than read off
/// the already-deserialized [`sl_core::types::StatusPayload`] -- that is the
/// whole point (see rule 1 in the module docs), and a second parse of one
/// small JSON document costs nothing next to the render that just ran.
///
/// A payload with no `rate_limits` (an API-key user, or a session that has not
/// made its first API call yet) leaves any existing capture alone rather than
/// overwriting it with nothing: the tray decides what a capture that has
/// stopped being refreshed is worth, and it needs the timestamp to do that.
pub fn capture_rate_limits(cache_dir: &Path, raw: &str, now_ms: i64) {
    let Ok(payload) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    let Some(rate_limits) = payload.get("rate_limits").filter(|value| !value.is_null()) else {
        return;
    };
    let existing = sl_core::paths::read_json::<Value>(&cache_dir.join(sl_core::paths::LIMITS_FILE));
    let observed = observed_at(&payload, now_ms);
    let (merged, observed_ms, drops) = keep_newest(rate_limits, observed, existing.as_ref());
    let forgiven = forgiven(&merged, existing.as_ref(), &drops);
    let captured_at = existing
        .as_ref()
        .and_then(|capture| capture.get("captured_at_ms"))
        .and_then(Value::as_i64)
        .map_or(observed, |previous| previous.clamp(observed, now_ms));
    write_capture(cache_dir, &merged, &observed_ms, &forgiven, captured_at);
}

/// When the payload's session last heard from the API: its transcript's last
/// write, no later than now. `now_ms` for a payload that names no
/// transcript it can read, as nothing then says the reading is any older.
fn observed_at(payload: &Value, now_ms: i64) -> i64 {
    payload
        .get("transcript_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .and_then(|path| std::fs::metadata(path).ok()?.modified().ok())
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .map_or(now_ms, |ms| ms.min(now_ms))
}

/// Two `resets_at` this close are the same window: an ISO form can differ in
/// its fractions of a second from one response to the next.
const SAME_WINDOW_MS: i64 = 60_000;

/// A fall smaller than this is two sessions' readings arriving out of order,
/// not a reset.
const MIN_DROP: f64 = 2.0;

/// A window's percentage, if it says.
fn window_used(window: &Value) -> Option<f64> {
    window
        .get("used_percentage")
        .or_else(|| window.get("utilization"))?
        .as_f64()
}

/// A reading that fell within its window: which, and from what to what.
struct Drop {
    key: String,
    before: f64,
    after: f64,
}

/// When a window resets, if it says.
fn window_reset(window: &Value) -> Option<i64> {
    let resets =
        serde_json::from_value::<sl_core::types::ResetsAt>(window.get("resets_at")?.clone())
            .ok()?;
    sl_core::format::resets_at_ms(&resets)
}

/// When the capture's reading of `key` was observed: its own date in
/// `observed_ms`, or for a file written before those were kept, the
/// capture's date.
fn kept_observed(capture: &Value, key: &str) -> Option<i64> {
    capture
        .get("observed_ms")
        .and_then(|observed| observed.get(key))
        .or_else(|| capture.get("captured_at_ms"))
        .and_then(Value::as_i64)
}

/// `incoming`, observed at `observed`, verbatim, but with each window that
/// the `existing` capture holds a newer reading of taken from it instead;
/// when each window that results was observed; and the windows whose newer
/// reading is lower than the one it replaces.
fn keep_newest(
    incoming: &Value,
    observed: i64,
    existing: Option<&Value>,
) -> (Value, Map<String, Value>, Vec<Drop>) {
    let mut merged = incoming.clone();
    let mut observed_ms = Map::new();
    let mut drops = Vec::new();
    let Some(out) = merged.as_object_mut() else {
        return (merged, observed_ms, drops);
    };
    let old = existing
        .and_then(|capture| capture.get("rate_limits"))
        .and_then(Value::as_object);
    for (key, window) in out.iter_mut() {
        observed_ms.insert(key.clone(), observed.into());
        let (Some(new_reset), Some(kept)) =
            (window_reset(window), old.and_then(|old| old.get(key)))
        else {
            continue;
        };
        let (Some(old_reset), Some(kept_at)) = (
            window_reset(kept),
            existing.and_then(|capture| kept_observed(capture, key)),
        ) else {
            continue;
        };
        let same_window = (old_reset - new_reset).abs() <= SAME_WINDOW_MS;
        let newer = if same_window {
            kept_at > observed
        } else {
            old_reset > new_reset
        };
        if newer {
            *window = kept.clone();
            observed_ms.insert(key.clone(), kept_at.into());
        } else if let (true, Some(before), Some(after)) =
            (same_window, window_used(kept), window_used(window))
            && before - after >= MIN_DROP
        {
            drops.push(Drop {
                key: key.clone(),
                before,
                after,
            });
        }
    }
    (merged, observed_ms, drops)
}

/// The drops each window of `merged` has had: the `existing` capture's for
/// the same window, and `drops` -- but not one from where an earlier one fell
/// from, which is a reading from before that reset surfacing again.
fn forgiven(merged: &Value, existing: Option<&Value>, drops: &[Drop]) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(windows) = merged.as_object() else {
        return out;
    };
    for (key, window) in windows {
        let Some(reset) = window_reset(window) else {
            continue;
        };
        let held = existing
            .and_then(|capture| capture.get("forgiven"))
            .and_then(|forgiven| forgiven.get(key))
            .filter(|held| {
                held.get("resets_at_ms")
                    .and_then(Value::as_i64)
                    .is_some_and(|at| (at - reset).abs() <= SAME_WINDOW_MS)
            });
        let mut list: Vec<(f64, f64)> = held
            .and_then(|held| held.get("drops"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|drop| Some((drop.get(0)?.as_f64()?, drop.get(1)?.as_f64()?)))
            .collect();
        for drop in drops.iter().filter(|drop| drop.key == *key) {
            if !list
                .iter()
                .any(|(before, _)| (before - drop.before).abs() < 0.5)
            {
                list.push((drop.before, drop.after));
            }
        }
        if !list.is_empty() {
            let drops: Vec<Value> = list
                .into_iter()
                .map(|(before, after)| serde_json::json!([before, after]))
                .collect();
            out.insert(
                key.clone(),
                serde_json::json!({ "resets_at_ms": reset, "drops": drops }),
            );
        }
    }
    out
}

/// Write the capture atomically -- the tray reads this file on its own
/// schedule and must never catch a half-written one.
fn write_capture(
    cache_dir: &Path,
    rate_limits: &Value,
    observed_ms: &Map<String, Value>,
    forgiven: &Map<String, Value>,
    now_ms: i64,
) {
    // The two key names are the file's whole contract with
    // `sl_core::types::LimitsCapture`; `capture_round_trips_through_the_readers_view`
    // below is what keeps the two ends agreeing.
    let capture = serde_json::json!({ "captured_at_ms": now_ms, "rate_limits": rate_limits, "observed_ms": observed_ms, "forgiven": forgiven });
    sl_core::paths::write_json_atomic(&cache_dir.join(sl_core::paths::LIMITS_FILE), &capture);
}

#[cfg(test)]
mod tests {
    use super::*;
    use sl_core::types::LimitsCapture;
    use std::fs;
    use std::path::PathBuf;

    /// A scratch directory that does *not* exist yet, inside one removed
    /// when the guard is dropped: every test also covers the "cache dir has
    /// never been created" path.
    fn temp_dir() -> (tempfile::TempDir, PathBuf) {
        let guard = tempfile::tempdir().unwrap();
        let dir = guard.path().join("cache");
        (guard, dir)
    }

    fn read_file(dir: &Path) -> Option<String> {
        fs::read_to_string(dir.join(sl_core::paths::LIMITS_FILE)).ok()
    }

    /// The shape Claude Code 2.1.258 actually sends: `used_percentage` (the
    /// header's 0-1 utilization times 100) and `resets_at` as epoch seconds.
    const PAYLOAD: &str = r#"{
      "session_id": "abc",
      "rate_limits": {
        "five_hour": {"used_percentage": 12.5, "resets_at": 1787580599},
        "seven_day": {"used_percentage": 15.0, "resets_at": 1787889599}
      }
    }"#;

    #[test]
    fn capture_creates_the_directory_and_writes_valid_json() {
        let (_dir_guard, dir) = temp_dir();
        assert!(!dir.exists(), "the fixture directory must not exist yet");
        capture_rate_limits(&dir, PAYLOAD, 1_788_200_392_112);

        let written: Value =
            serde_json::from_str(&read_file(&dir).expect("limits.json is written"))
                .expect("valid JSON");
        assert_eq!(written["captured_at_ms"], 1_788_200_392_112i64);
        assert_eq!(written["rate_limits"]["five_hour"]["used_percentage"], 12.5);
        assert_eq!(
            written["rate_limits"]["seven_day"]["resets_at"],
            1_787_889_599i64
        );
    }

    #[test]
    fn capture_round_trips_through_the_readers_view() {
        let (_dir_guard, dir) = temp_dir();
        capture_rate_limits(&dir, PAYLOAD, 1_788_200_392_112);

        let capture: LimitsCapture =
            serde_json::from_str(&read_file(&dir).expect("limits.json is written"))
                .expect("reader parses");
        assert_eq!(capture.captured_at_ms, Some(1_788_200_392_112));
        let limits = capture
            .rate_limits
            .expect("rate_limits survives the round trip");
        assert_eq!(
            limits.five_hour.expect("five_hour").used_percentage,
            Some(12.5)
        );
        assert_eq!(
            limits.seven_day.expect("seven_day").used_percentage,
            Some(15.0)
        );
    }

    #[test]
    fn unmodelled_fields_survive_verbatim() {
        // The point of capturing a raw `Value`: `limits[]` is not in any
        // payload this workspace has seen, and a field nobody has thought of
        // yet must still land in the file.
        let payload = r#"{"rate_limits": {"five_hour": {"used_percentage": 1},
            "limits": [{"kind": "weekly_scoped", "scope": {"model": {"display_name": "Fable"}}}],
            "something_invented_next_year": {"nested": [1, 2, 3]}}}"#;
        let (_dir_guard, dir) = temp_dir();
        capture_rate_limits(&dir, payload, 1);

        let written: Value =
            serde_json::from_str(&read_file(&dir).expect("limits.json is written"))
                .expect("valid JSON");
        assert_eq!(
            written["rate_limits"]["limits"][0]["scope"]["model"]["display_name"],
            "Fable"
        );
        assert_eq!(
            written["rate_limits"]["something_invented_next_year"]["nested"][2],
            3
        );
    }

    fn payload(five_used: f64, five_resets: i64, week_used: f64, week_resets: i64) -> String {
        format!(
            r#"{{"rate_limits": {{"five_hour": {{"used_percentage": {five_used}, "resets_at": {five_resets}}}, "seven_day": {{"used_percentage": {week_used}, "resets_at": {week_resets}}}}}}}"#
        )
    }

    fn used(dir: &Path) -> (f64, f64) {
        let written: Value = serde_json::from_str(&read_file(dir).unwrap()).unwrap();
        (
            written["rate_limits"]["five_hour"]["used_percentage"]
                .as_f64()
                .unwrap(),
            written["rate_limits"]["seven_day"]["used_percentage"]
                .as_f64()
                .unwrap(),
        )
    }

    /// A transcript at `<guard>/<name>`, last written at `at_ms`.
    fn transcript(guard: &tempfile::TempDir, name: &str, at_ms: i64) -> PathBuf {
        let path = guard.path().join(name);
        fs::write(&path, "{}\n").unwrap();
        let at =
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(u64::try_from(at_ms).unwrap());
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(at)
            .unwrap();
        path
    }

    /// [`payload`], from the session whose transcript is `path`.
    fn from_session(
        path: &Path,
        five_used: f64,
        five_resets: i64,
        week_used: f64,
        week_resets: i64,
    ) -> String {
        let mut value: Value =
            serde_json::from_str(&payload(five_used, five_resets, week_used, week_resets)).unwrap();
        value["transcript_path"] = path.to_str().unwrap().into();
        value.to_string()
    }

    const ANSWERED: i64 = 1_788_200_000_000;
    const MINUTE: i64 = 60_000;

    #[test]
    fn an_idle_sessions_older_reading_does_not_replace_a_newer_one() {
        let (dir_guard, dir) = temp_dir();
        let active = transcript(&dir_guard, "active.jsonl", ANSWERED);
        let idle = transcript(&dir_guard, "idle.jsonl", ANSWERED - 30 * MINUTE);
        capture_rate_limits(
            &dir,
            &from_session(&active, 63.0, 1_000, 35.0, 9_000),
            ANSWERED + MINUTE,
        );
        // Seen live: a session idle since the window was at 16% re-rendered.
        capture_rate_limits(
            &dir,
            &from_session(&idle, 16.0, 1_000, 29.0, 9_000),
            ANSWERED + 2 * MINUTE,
        );
        assert_eq!(
            used(&dir),
            (63.0, 35.0),
            "a reading observed earlier is older"
        );
    }

    #[test]
    fn a_window_reset_early_shows_its_lower_reading() {
        // Anthropic resets a week's use early and keeps its reset time: the
        // next response says less used in the same window, and is the truth.
        let (dir_guard, dir) = temp_dir();
        let session = transcript(&dir_guard, "session.jsonl", ANSWERED);
        capture_rate_limits(
            &dir,
            &from_session(&session, 40.0, 1_000, 99.0, 9_000),
            ANSWERED + MINUTE,
        );
        let session = transcript(&dir_guard, "session.jsonl", ANSWERED + 5 * MINUTE);
        capture_rate_limits(
            &dir,
            &from_session(&session, 41.0, 1_000, 73.0, 9_000),
            ANSWERED + 6 * MINUTE,
        );
        assert_eq!(used(&dir), (41.0, 73.0));

        // A session idle since before the reset still holds 99%.
        let idle = transcript(&dir_guard, "idle.jsonl", ANSWERED - 30 * MINUTE);
        capture_rate_limits(
            &dir,
            &from_session(&idle, 35.0, 1_000, 99.0, 9_000),
            ANSWERED + 7 * MINUTE,
        );
        assert_eq!(
            used(&dir),
            (41.0, 73.0),
            "the reading from before the reset is older"
        );
    }

    fn forgiven_drops(dir: &Path, key: &str) -> Vec<(f64, f64)> {
        let written: Value = serde_json::from_str(&read_file(dir).unwrap()).unwrap();
        written["forgiven"][key]["drops"]
            .as_array()
            .map(|drops| {
                drops
                    .iter()
                    .map(|d| (d[0].as_f64().unwrap(), d[1].as_f64().unwrap()))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn an_early_reset_is_written_down_once() {
        let (dir_guard, dir) = temp_dir();
        let at =
            |name: &str, minutes: i64| transcript(&dir_guard, name, ANSWERED + minutes * MINUTE);
        capture_rate_limits(
            &dir,
            &from_session(&at("a.jsonl", 0), 40.0, 1_000, 99.0, 9_000),
            ANSWERED + MINUTE,
        );
        assert!(forgiven_drops(&dir, "seven_day").is_empty());
        // The reset: 99% to 73%.
        capture_rate_limits(
            &dir,
            &from_session(&at("a.jsonl", 5), 41.0, 1_000, 73.0, 9_000),
            ANSWERED + 6 * MINUTE,
        );
        assert_eq!(forgiven_drops(&dir, "seven_day"), [(99.0, 73.0)]);
        assert!(
            forgiven_drops(&dir, "five_hour").is_empty(),
            "40 to 41 is no drop"
        );
        // A session idle since before it wakes: its 99% shows until it answers.
        capture_rate_limits(
            &dir,
            &from_session(&at("idle.jsonl", 7), 35.0, 1_000, 99.0, 9_000),
            ANSWERED + 7 * MINUTE,
        );
        capture_rate_limits(
            &dir,
            &from_session(&at("idle.jsonl", 8), 42.0, 1_000, 74.0, 9_000),
            ANSWERED + 8 * MINUTE,
        );
        assert_eq!(
            forgiven_drops(&dir, "seven_day"),
            [(99.0, 73.0)],
            "the same reset, not a second"
        );
        // A second reset, later in the week, is one.
        capture_rate_limits(
            &dir,
            &from_session(&at("a.jsonl", 20), 42.0, 1_000, 90.0, 9_000),
            ANSWERED + 20 * MINUTE,
        );
        capture_rate_limits(
            &dir,
            &from_session(&at("a.jsonl", 21), 42.0, 1_000, 50.0, 9_000),
            ANSWERED + 21 * MINUTE,
        );
        assert_eq!(
            forgiven_drops(&dir, "seven_day"),
            [(99.0, 73.0), (90.0, 50.0)]
        );
        // Readings a point apart out of order are not a reset.
        capture_rate_limits(
            &dir,
            &from_session(&at("b.jsonl", 22), 42.0, 1_000, 49.0, 9_000),
            ANSWERED + 22 * MINUTE,
        );
        assert_eq!(forgiven_drops(&dir, "seven_day").len(), 2);
        let capture: LimitsCapture = serde_json::from_str(&read_file(&dir).unwrap()).unwrap();
        assert!(
            (capture.forgiven["seven_day"].points_for(9_000_000) - 66.0).abs() < 1e-9,
            "the reader's view"
        );
        assert_eq!(
            capture.forgiven["seven_day"].points_for(19_000_000),
            0.0,
            "another window's"
        );
        // The next week starts with none.
        capture_rate_limits(
            &dir,
            &from_session(&at("a.jsonl", 30), 42.0, 1_000, 1.0, 19_000),
            ANSWERED + 30 * MINUTE,
        );
        assert!(forgiven_drops(&dir, "seven_day").is_empty());
    }

    #[test]
    fn a_capture_from_before_windows_were_dated_is_dated_by_the_capture() {
        let (dir_guard, dir) = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let old = format!(
            r#"{{"captured_at_ms": {ANSWERED}, "rate_limits": {{"seven_day": {{"used_percentage": 99, "resets_at": 9000}}}}}}"#
        );
        fs::write(dir.join(sl_core::paths::LIMITS_FILE), old).unwrap();
        let idle = transcript(&dir_guard, "idle.jsonl", ANSWERED - MINUTE);
        capture_rate_limits(
            &dir,
            &from_session(&idle, 1.0, 1_000, 70.0, 9_000),
            ANSWERED + MINUTE,
        );
        assert_eq!(
            used(&dir).1,
            99.0,
            "observed before the capture was written"
        );
        let session = transcript(&dir_guard, "session.jsonl", ANSWERED + MINUTE);
        capture_rate_limits(
            &dir,
            &from_session(&session, 1.0, 1_000, 73.0, 9_000),
            ANSWERED + 2 * MINUTE,
        );
        assert_eq!(used(&dir).1, 73.0, "observed after it");
    }

    #[test]
    fn each_window_keeps_its_own_date() {
        let (dir_guard, dir) = temp_dir();
        // The newer session is in a new 5-hour window; the other's newer
        // response is still in the last one.
        let fresh = transcript(&dir_guard, "fresh.jsonl", ANSWERED);
        capture_rate_limits(
            &dir,
            &from_session(&fresh, 2.0, 19_000, 35.0, 9_000),
            ANSWERED + MINUTE,
        );
        let stale = transcript(&dir_guard, "stale.jsonl", ANSWERED + 2 * MINUTE);
        capture_rate_limits(
            &dir,
            &from_session(&stale, 95.0, 1_000, 36.0, 9_000),
            ANSWERED + 3 * MINUTE,
        );
        assert_eq!(
            used(&dir),
            (2.0, 36.0),
            "the new window, and the newest weekly reading"
        );
        let written: Value = serde_json::from_str(&read_file(&dir).unwrap()).unwrap();
        assert_eq!(written["observed_ms"]["five_hour"], ANSWERED);
        assert_eq!(written["observed_ms"]["seven_day"], ANSWERED + 2 * MINUTE);

        // So a reading of the new window observed between the two still wins.
        let between = transcript(&dir_guard, "between.jsonl", ANSWERED + MINUTE);
        capture_rate_limits(
            &dir,
            &from_session(&between, 3.0, 19_000, 30.0, 9_000),
            ANSWERED + 4 * MINUTE,
        );
        assert_eq!(used(&dir), (3.0, 36.0));
    }

    fn captured_at(dir: &Path) -> i64 {
        let written: Value = serde_json::from_str(&read_file(dir).unwrap()).unwrap();
        written["captured_at_ms"].as_i64().unwrap()
    }

    #[test]
    fn a_capture_is_dated_by_its_sessions_last_response_not_its_last_render() {
        let (dir_guard, dir) = temp_dir();
        let transcript = |name: &str, at_ms: i64| transcript(&dir_guard, name, at_ms);
        let rendered = |path: &Path| {
            format!(
                r#"{{"transcript_path": {:?}, "rate_limits": {{"five_hour": {{"used_percentage": 16, "resets_at": 1000}}}}}}"#,
                path.to_str().unwrap()
            )
        };
        let minute = 60_000;
        let answered = 1_788_200_000_000;
        let session = transcript("session.jsonl", answered);

        capture_rate_limits(&dir, &rendered(&session), answered + minute);
        assert_eq!(captured_at(&dir), answered, "the response, not the render");
        capture_rate_limits(&dir, &rendered(&session), answered + 10 * minute);
        assert_eq!(
            captured_at(&dir),
            answered,
            "an idle session re-rendering the same reading"
        );
        let older = transcript("older.jsonl", answered - 30 * minute);
        capture_rate_limits(&dir, &rendered(&older), answered + 11 * minute);
        assert_eq!(captured_at(&dir), answered, "never moved back");

        // The session answers again with the same percentage: a new reading.
        let again = transcript("session.jsonl", answered + 12 * minute);
        capture_rate_limits(&dir, &rendered(&again), answered + 12 * minute + 500);
        assert_eq!(captured_at(&dir), answered + 12 * minute);

        let now = answered + 13 * minute;
        capture_rate_limits(&dir, &payload(16.0, 1_000, 1.0, 9_000), now);
        assert_eq!(captured_at(&dir), now, "no transcript to read: now");
    }

    #[test]
    fn a_new_window_replaces_the_old_one_and_an_old_window_does_not() {
        let (_dir_guard, dir) = temp_dir();
        capture_rate_limits(&dir, &payload(90.0, 1_000, 35.0, 9_000), 1);
        capture_rate_limits(&dir, &payload(2.0, 19_000, 35.0, 9_000), 2);
        assert_eq!(
            used(&dir).0,
            2.0,
            "a later reset is a newer window, however little is used"
        );
        capture_rate_limits(&dir, &payload(95.0, 1_000, 35.0, 9_000), 3);
        assert_eq!(
            used(&dir).0,
            2.0,
            "a session still in the last window is stale"
        );
    }

    #[test]
    fn iso_resets_in_the_same_second_are_one_window() {
        let (_dir_guard, dir) = temp_dir();
        let iso = |used: f64, at: &str| {
            format!(
                r#"{{"rate_limits": {{"five_hour": {{"utilization": {used}, "resets_at": "{at}"}}}}}}"#
            )
        };
        // Read the other way round, the later reset would be a newer window.
        capture_rate_limits(&dir, &iso(40.0, "2026-08-24T14:09:59.402000+00:00"), 2);
        capture_rate_limits(&dir, &iso(30.0, "2026-08-24T14:09:59.911461+00:00"), 1);
        let written: Value = serde_json::from_str(&read_file(&dir).unwrap()).unwrap();
        assert_eq!(written["rate_limits"]["five_hour"]["utilization"], 40.0);
    }

    #[test]
    fn a_payload_without_rate_limits_leaves_an_existing_capture_alone() {
        let (_dir_guard, dir) = temp_dir();
        capture_rate_limits(&dir, PAYLOAD, 100);
        for absent in [r#"{"session_id": "abc"}"#, r#"{"rate_limits": null}"#] {
            capture_rate_limits(&dir, absent, 200);
            let written: Value =
                serde_json::from_str(&read_file(&dir).expect("the old capture is still there"))
                    .expect("valid JSON");
            assert_eq!(
                written["captured_at_ms"], 100,
                "{absent} must not overwrite a real capture"
            );
        }
    }

    #[test]
    fn every_failure_is_silent_and_writes_nothing() {
        let (_dir_guard, dir) = temp_dir();
        capture_rate_limits(&dir, "{not json", 1);
        capture_rate_limits(&dir, "", 1);
        capture_rate_limits(&dir, "[]", 1);
        capture_rate_limits(&dir, "42", 1);
        assert!(
            read_file(&dir).is_none(),
            "nothing parseable, so nothing written"
        );

        // An unwritable destination: `limits.json` already exists as a
        // directory, so both the temp write and the rename fail.
        let (_blocked_guard, blocked) = temp_dir();
        fs::create_dir_all(blocked.join(sl_core::paths::LIMITS_FILE)).unwrap();
        capture_rate_limits(&blocked, PAYLOAD, 1);
        assert!(
            read_file(&blocked).is_none(),
            "a blocked write is a no-op, not a panic"
        );
    }
}
