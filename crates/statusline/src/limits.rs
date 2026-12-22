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
//! rendered: Claude Code appends each response to the session's transcript,
//! dated, so the transcript's last response line is that time. Not the file's
//! last write: an idle session appends lines of its own bookkeeping too
//! (`session-owner`, `api-request-route`, ...), with no API call behind them,
//! and dated by those a reading from days ago passed for new. A session whose
//! transcript holds no response to date its reading by is not captured at
//! all. A window already in the file survives a write that is older: one that
//! resets earlier, or the same window read before the one held.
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
//! that, not a second reset, and is not counted twice. So is a drop to where an
//! earlier one fell to: a session's stale reading winning again.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::{Map, Value};
use sl_core::types::LimitEvent;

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
    let is_agy = payload.get("product").and_then(Value::as_str) == Some("antigravity");
    let (file, source, owned_limits) = if is_agy {
        let Some(converted) = agy_quota_as_rate_limits(&payload, now_ms) else {
            return;
        };
        (sl_core::paths::AGY_LIMITS_FILE, "agy", converted)
    } else {
        let Some(rate_limits) = payload.get("rate_limits").filter(|value| !value.is_null()) else {
            return;
        };
        (sl_core::paths::LIMITS_FILE, "claude", rate_limits.clone())
    };
    let Some(observed) = observed_at(&payload, is_agy, now_ms) else {
        return;
    };
    let existing = sl_core::paths::read_json::<Value>(&cache_dir.join(file));
    let (merged, observed_ms, drops) = keep_newest(&owned_limits, observed, existing.as_ref());
    let (forgiven, fell) = forgiven(&merged, existing.as_ref(), &drops, observed, source);
    let captured_at = existing
        .as_ref()
        .and_then(|capture| capture.get("captured_at_ms"))
        .and_then(Value::as_i64)
        .map_or(observed, |previous| previous.clamp(observed, now_ms));
    write_capture(
        cache_dir,
        file,
        &merged,
        &observed_ms,
        &forgiven,
        captured_at,
    );
    let mut events = readings(&merged, &observed_ms, existing.as_ref(), source);
    events.extend(fell);
    let lines: Vec<String> = events.iter().filter_map(LimitEvent::to_line).collect();
    sl_core::paths::append_lines(&cache_dir.join(sl_core::paths::LIMITS_HISTORY_FILE), &lines);
}

/// Convert Antigravity's `quota` map into the `five_hour` / `seven_day` shape
/// that [`sl_core::types::LimitsCapture`] reads, while preserving the raw
/// `quota` object verbatim beside it. Prefers the `gemini-*` quota group so
/// switching to a third-party model for one turn does not overwrite the
/// Antigravity Gemini meter with another bucket.
fn agy_quota_as_rate_limits(payload: &Value, now_ms: i64) -> Option<Value> {
    let raw_quota = payload.get("quota").filter(|v| v.is_object())?;
    let quota: std::collections::HashMap<String, sl_core::types::QuotaBucket> =
        serde_json::from_value(raw_quota.clone()).ok()?;
    let limits = sl_core::types::quota_to_rate_limits(&quota, None, now_ms)?;
    let mut map = Map::new();
    let window_val = |window: &sl_core::types::RateLimitWindow| -> Value {
        let mut obj = Map::new();
        if let Some(pct) = window.used_percentage {
            obj.insert("used_percentage".to_owned(), pct.into());
        }
        if let Some(resets_at) = &window.resets_at {
            match resets_at {
                sl_core::types::ResetsAt::Epoch(secs) => {
                    obj.insert("resets_at".to_owned(), (*secs).into());
                }
                sl_core::types::ResetsAt::Iso(iso) => {
                    obj.insert("resets_at".to_owned(), iso.clone().into());
                }
            }
        }
        Value::Object(obj)
    };
    if let Some(five_hour) = &limits.five_hour {
        map.insert("five_hour".to_owned(), window_val(five_hour));
    }
    if let Some(seven_day) = &limits.seven_day {
        map.insert("seven_day".to_owned(), window_val(seven_day));
    }
    map.insert("quota".to_owned(), raw_quota.clone());
    Some(Value::Object(map))
}

/// Whether the window `key` names is a weekly one, whose history is kept.
fn is_weekly(key: &str) -> bool {
    key.starts_with("seven_day")
}

/// For the history, each weekly window of `merged` whose reading is not what
/// the `existing` capture held: a new window, or a percentage moved. A
/// window the capture kept, its reading being newer, is unchanged.
fn readings(
    merged: &Value,
    observed_ms: &Map<String, Value>,
    existing: Option<&Value>,
    source: &str,
) -> Vec<LimitEvent> {
    let Some(windows) = merged.as_object() else {
        return Vec::new();
    };
    let old = existing
        .and_then(|capture| capture.get("rate_limits"))
        .and_then(Value::as_object);
    windows
        .iter()
        .filter(|(key, _)| is_weekly(key))
        .filter_map(|(key, window)| {
            let resets_at_ms = window_reset(window)?;
            let used = window_used(window)?;
            let at_ms = observed_ms.get(key).and_then(Value::as_i64)?;
            let same = old.and_then(|old| old.get(key)).is_some_and(|kept| {
                window_reset(kept).is_some_and(|at| (at - resets_at_ms).abs() <= SAME_WINDOW_MS)
                    && window_used(kept).is_some_and(|was| (was - used).abs() < 0.5)
            });
            (!same).then(|| LimitEvent {
                source: source.to_owned(),
                window: key.clone(),
                resets_at_ms,
                at_ms,
                used: Some(used),
                drop: None,
            })
        })
        .collect()
}

/// When the payload's session last heard from the API: its transcript's last
/// response, no later than now. `now_ms` for a payload that names no
/// transcript it can read, as nothing then says the reading is any older.
/// `None` for one whose transcript has no response to date it by: a reading
/// that cannot be dated is not captured, since dated by anything else -- the
/// transcript's last write, say -- an old one passes for new.
fn observed_at(payload: &Value, is_agy: bool, now_ms: i64) -> Option<i64> {
    let Some(path) = payload
        .get("transcript_path")
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
    else {
        return Some(now_ms);
    };
    match last_response_ms(Path::new(path), is_agy) {
        Ok(heard) => heard.map(|ms| ms.min(now_ms)),
        Err(_) => Some(now_ms),
    }
}

/// How much of a transcript is read at a time, from its end back, looking for
/// its last response.
const BLOCK_BYTES: u64 = 256 * 1024;

/// How far back from a transcript's end its last response is looked for: a
/// session whose last response is further back than this has not been heard
/// from in a long while, and the status line renders on every turn, so the
/// rest of a transcript of hundreds of MB is never read.
const BACK_BYTES: u64 = 32 * BLOCK_BYTES;

/// When the transcript at `path` last recorded an API response: its last
/// `assistant` line's `timestamp` (or `PLANNER_RESPONSE` line's `created_at`
/// for Antigravity). A synthetic one (an interruption, a local error) heard
/// nothing from the API and is passed over. `Ok(None)` for a transcript with
/// none in its last [`BACK_BYTES`]; an error for one that cannot be read.
fn last_response_ms(path: &Path, is_agy: bool) -> std::io::Result<Option<i64>> {
    last_response_within(path, BACK_BYTES, is_agy)
}

/// [`last_response_ms`], looking no further back than `back` bytes: read a
/// block at a time from the end, each block searched once, and the line it
/// starts in the middle of carried over to be finished by the block before.
/// A line is carried whole however long it is -- a response with a large
/// tool input runs past a block -- since passing over it would find an older
/// response instead; `back` bounds it.
fn last_response_within(path: &Path, back: u64, is_agy: bool) -> std::io::Result<Option<i64>> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let floor = size.saturating_sub(back);
    let mut end = size;
    let mut carry: Vec<u8> = Vec::new();
    while end > floor {
        let from = end.saturating_sub(BLOCK_BYTES).max(floor);
        file.seek(SeekFrom::Start(from))?;
        let mut block = Vec::new();
        file.by_ref().take(end - from).read_to_end(&mut block)?;
        block.extend_from_slice(&carry);
        // The first line is cut short, unless the block starts the file or
        // the cut fell on a line's end.
        let start = if from == 0 {
            0
        } else {
            block
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(block.len(), |at| at + 1)
        };
        let found = if is_agy {
            last_agy_response_in(&block[start..])
        } else {
            last_response_in(&block[start..])
        };
        if let Some(at) = found {
            return Ok(Some(at));
        }
        block.truncate(start);
        carry = block;
        end = from;
    }
    Ok(None)
}

/// The last API response among whole Antigravity JSONL `lines`.
fn last_agy_response_in(lines: &[u8]) -> Option<i64> {
    lines
        .split(|byte| *byte == b'\n')
        .rev()
        .filter(|line| line.windows(18).any(|w| w == b"\"PLANNER_RESPONSE\""))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|line| {
            line.get("type").and_then(Value::as_str) == Some("PLANNER_RESPONSE")
                && line.get("source").and_then(Value::as_str) == Some("MODEL")
        })
        .find_map(|line| {
            sl_core::format::parse_iso8601_to_epoch_ms(line.get("created_at")?.as_str()?)
        })
}

/// The last API response among whole JSONL `lines`: see [`last_response_ms`].
fn last_response_in(lines: &[u8]) -> Option<i64> {
    lines
        .split(|byte| *byte == b'\n')
        .rev()
        // Only lines that can be a response are parsed.
        .filter(|line| line.windows(11).any(|w| w == b"\"assistant\""))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .filter(|line| line.get("type").and_then(Value::as_str) == Some("assistant"))
        .filter(|line| {
            line.pointer("/message/model").and_then(Value::as_str) != Some("<synthetic>")
        })
        .find_map(|line| {
            sl_core::format::parse_iso8601_to_epoch_ms(line.get("timestamp")?.as_str()?)
        })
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
/// from, which is a reading from before that reset surfacing again, nor one to
/// where an earlier one fell to, which is a stale reading winning again. And
/// for the history, each of `drops` taken, in a weekly window, as seen at
/// `at_ms`.
fn forgiven(
    merged: &Value,
    existing: Option<&Value>,
    drops: &[Drop],
    at_ms: i64,
    source: &str,
) -> (Map<String, Value>, Vec<LimitEvent>) {
    let mut out = Map::new();
    let mut fell = Vec::new();
    let Some(windows) = merged.as_object() else {
        return (out, fell);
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
            if !list.iter().any(|(before, after)| {
                (before - drop.before).abs() < 0.5 || (after - drop.after).abs() < 0.5
            }) {
                list.push((drop.before, drop.after));
                if is_weekly(key) {
                    fell.push(LimitEvent {
                        source: source.to_owned(),
                        window: key.clone(),
                        resets_at_ms: reset,
                        at_ms,
                        used: None,
                        drop: Some((drop.before, drop.after)),
                    });
                }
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
    (out, fell)
}

/// Write the capture atomically -- the tray reads this file on its own
/// schedule and must never catch a half-written one.
fn write_capture(
    cache_dir: &Path,
    file: &str,
    rate_limits: &Value,
    observed_ms: &Map<String, Value>,
    forgiven: &Map<String, Value>,
    now_ms: i64,
) {
    // The two key names are the file's whole contract with
    // `sl_core::types::LimitsCapture`; `capture_round_trips_through_the_readers_view`
    // below is what keeps the two ends agreeing.
    let capture = serde_json::json!({ "captured_at_ms": now_ms, "rate_limits": rate_limits, "observed_ms": observed_ms, "forgiven": forgiven });
    sl_core::paths::write_json_atomic(&cache_dir.join(file), &capture);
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

    /// `at_ms` as Claude Code writes a transcript line's `timestamp`.
    fn iso(at_ms: i64) -> String {
        let (days, ms) = (at_ms.div_euclid(86_400_000), at_ms.rem_euclid(86_400_000));
        // Howard Hinnant's `civil_from_days`.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        let (h, m, s, frac) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
        format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{frac:03}Z")
    }

    /// An API response's transcript line, answered at `at_ms`.
    fn response(at_ms: i64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"model":"claude-opus-5-5"}}}}"#,
            iso(at_ms)
        )
    }

    /// A transcript at `<guard>/<name>` of `lines`, last written at `at_ms`.
    fn transcript_of(
        guard: &tempfile::TempDir,
        name: &str,
        lines: &[String],
        at_ms: i64,
    ) -> PathBuf {
        let path = guard.path().join(name);
        fs::write(&path, lines.join("\n") + "\n").unwrap();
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

    /// A transcript at `<guard>/<name>` whose last response, and last write,
    /// was at `at_ms`.
    fn transcript(guard: &tempfile::TempDir, name: &str, at_ms: i64) -> PathBuf {
        transcript_of(guard, name, &[response(at_ms)], at_ms)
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
    fn the_iso_helper_writes_what_the_reader_reads() {
        for at in [0, ANSWERED, 1_796_826_103_521, 951_782_400_000] {
            assert_eq!(
                sl_core::format::parse_iso8601_to_epoch_ms(&iso(at)),
                Some(at)
            );
        }
    }

    #[test]
    fn a_reading_is_dated_by_its_sessions_last_response_not_its_last_write() {
        // Seen live: idle sessions append their own bookkeeping, no API call
        // behind it, and a session last answered just after the weekly reset
        // passed its 2% off as newer than an active session's 13%, again and
        // again, each time a drop.
        let (dir_guard, dir) = temp_dir();
        let active = transcript(&dir_guard, "active.jsonl", ANSWERED);
        capture_rate_limits(
            &dir,
            &from_session(&active, 30.0, 1_000, 13.0, 9_000),
            ANSWERED + MINUTE,
        );
        let idle = transcript_of(
            &dir_guard,
            "idle.jsonl",
            &[
                response(ANSWERED - 600 * MINUTE),
                r#"{"type":"session-owner","sessionId":"x"}"#.to_owned(),
                r#"{"type":"api-request-route","sessionId":"x"}"#.to_owned(),
            ],
            ANSWERED + 2 * MINUTE,
        );
        capture_rate_limits(
            &dir,
            &from_session(&idle, 1.0, 1_000, 2.0, 9_000),
            ANSWERED + 3 * MINUTE,
        );
        assert_eq!(
            used(&dir),
            (30.0, 13.0),
            "the idle session's reading is older"
        );
        assert!(forgiven_drops(&dir, "seven_day").is_empty());
    }

    #[test]
    fn a_synthetic_response_heard_nothing_from_the_api() {
        let (dir_guard, dir) = temp_dir();
        let active = transcript(&dir_guard, "active.jsonl", ANSWERED);
        capture_rate_limits(
            &dir,
            &from_session(&active, 30.0, 1_000, 13.0, 9_000),
            ANSWERED + MINUTE,
        );
        let interrupted = transcript_of(
            &dir_guard,
            "interrupted.jsonl",
            &[
                response(ANSWERED - 600 * MINUTE),
                format!(
                    r#"{{"type":"assistant","timestamp":"{}","message":{{"model":"<synthetic>"}}}}"#,
                    iso(ANSWERED + 2 * MINUTE)
                ),
            ],
            ANSWERED + 2 * MINUTE,
        );
        capture_rate_limits(
            &dir,
            &from_session(&interrupted, 1.0, 1_000, 2.0, 9_000),
            ANSWERED + 3 * MINUTE,
        );
        assert_eq!(used(&dir), (30.0, 13.0));
    }

    #[test]
    fn a_response_further_back_than_a_block_is_still_found() {
        let (dir_guard, _dir) = temp_dir();
        let big = "x".repeat(usize::try_from(BLOCK_BYTES).unwrap() + 10);
        let path = transcript_of(
            &dir_guard,
            "big.jsonl",
            &[
                response(ANSWERED - 600 * MINUTE),
                format!(r#"{{"type":"user","content":"{big}"}}"#),
            ],
            ANSWERED,
        );
        assert_eq!(
            last_response_ms(&path, false).unwrap(),
            Some(ANSWERED - 600 * MINUTE)
        );
        // And within the tail, the last of several.
        let path = transcript_of(
            &dir_guard,
            "several.jsonl",
            &[
                format!(r#"{{"type":"user","content":"{big}"}}"#),
                response(ANSWERED - 2 * MINUTE),
                response(ANSWERED - MINUTE),
                r#"{"type":"user","content":"says \"assistant\""}"#.to_owned(),
            ],
            ANSWERED,
        );
        assert_eq!(
            last_response_ms(&path, false).unwrap(),
            Some(ANSWERED - MINUTE)
        );
    }

    #[test]
    fn a_response_longer_than_a_block_is_found_across_blocks() {
        let (dir_guard, _dir) = temp_dir();
        let block = usize::try_from(BLOCK_BYTES).unwrap();
        // A response carrying a large tool input, split over three blocks,
        // after an older one that a dropped line would find instead.
        let long = format!(
            r#"{{"type":"assistant","timestamp":"{}","message":{{"model":"claude-opus-5-5","content":"{}"}}}}"#,
            iso(ANSWERED - MINUTE),
            "x".repeat(2 * block)
        );
        let path = transcript_of(
            &dir_guard,
            "long.jsonl",
            &[
                response(ANSWERED - 600 * MINUTE),
                long,
                format!(r#"{{"type":"user","content":"{}"}}"#, "y".repeat(block / 2)),
            ],
            ANSWERED,
        );
        assert_eq!(
            last_response_ms(&path, false).unwrap(),
            Some(ANSWERED - MINUTE)
        );
    }

    #[test]
    fn a_response_further_back_than_the_limit_is_not_looked_for() {
        let (dir_guard, _dir) = temp_dir();
        let block = usize::try_from(BLOCK_BYTES).unwrap();
        let filler = format!(r#"{{"type":"user","content":"{}"}}"#, "y".repeat(block));
        let path = transcript_of(
            &dir_guard,
            "far.jsonl",
            &[response(ANSWERED - 600 * MINUTE), filler.clone(), filler],
            ANSWERED,
        );
        assert_eq!(
            last_response_within(&path, 2 * BLOCK_BYTES, false).unwrap(),
            None,
            "the response is past two blocks back"
        );
        assert_eq!(
            last_response_within(&path, 3 * BLOCK_BYTES, false).unwrap(),
            Some(ANSWERED - 600 * MINUTE)
        );
    }

    #[test]
    fn a_reading_with_no_response_to_date_it_by_is_not_captured() {
        let (dir_guard, dir) = temp_dir();
        let active = transcript(&dir_guard, "active.jsonl", ANSWERED);
        capture_rate_limits(
            &dir,
            &from_session(&active, 30.0, 1_000, 13.0, 9_000),
            ANSWERED + MINUTE,
        );
        let before = read_file(&dir).unwrap();
        // Written to just now, by bookkeeping and a synthetic line, never
        // answered by the API.
        let unanswered = transcript_of(
            &dir_guard,
            "unanswered.jsonl",
            &[
                r#"{"type":"session-owner"}"#.to_owned(),
                format!(
                    r#"{{"type":"assistant","timestamp":"{}","message":{{"model":"<synthetic>"}}}}"#,
                    iso(ANSWERED + 2 * MINUTE)
                ),
            ],
            ANSWERED + 2 * MINUTE,
        );
        assert_eq!(last_response_ms(&unanswered, false).unwrap(), None);
        capture_rate_limits(
            &dir,
            &from_session(&unanswered, 1.0, 1_000, 2.0, 9_000),
            ANSWERED + 3 * MINUTE,
        );
        assert_eq!(read_file(&dir).unwrap(), before, "the capture is untouched");
        // Nor is a first capture made from one.
        let (_fresh_guard, fresh) = temp_dir();
        capture_rate_limits(
            &fresh,
            &from_session(&unanswered, 1.0, 1_000, 2.0, 9_000),
            ANSWERED + 3 * MINUTE,
        );
        assert!(read_file(&fresh).is_none());
    }

    #[test]
    fn a_stale_reading_winning_again_is_not_another_reset() {
        let (dir_guard, dir) = temp_dir();
        let at =
            |name: &str, minutes: i64| transcript(&dir_guard, name, ANSWERED + minutes * MINUTE);
        // Use climbs in one session; another, somehow newer each time, says 2%.
        for (minutes, week) in [(0, 9.0), (2, 10.0), (4, 11.0)] {
            capture_rate_limits(
                &dir,
                &from_session(&at("a.jsonl", minutes), 40.0, 1_000, week, 9_000),
                ANSWERED + (minutes + 1) * MINUTE,
            );
            capture_rate_limits(
                &dir,
                &from_session(&at("b.jsonl", minutes + 1), 40.0, 1_000, 2.0, 9_000),
                ANSWERED + (minutes + 2) * MINUTE,
            );
        }
        assert_eq!(forgiven_drops(&dir, "seven_day"), [(9.0, 2.0)]);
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

    fn history(dir: &Path) -> Vec<LimitEvent> {
        std::fs::read_to_string(dir.join(sl_core::paths::LIMITS_HISTORY_FILE))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn the_weekly_history_holds_each_new_reading_and_each_reset_when_seen() {
        let (dir_guard, dir) = temp_dir();
        let at =
            |name: &str, minutes: i64| transcript(&dir_guard, name, ANSWERED + minutes * MINUTE);
        let reading = |minutes: i64, used: f64| LimitEvent {
            source: "claude".to_owned(),
            window: "seven_day".to_owned(),
            resets_at_ms: 9_000_000,
            at_ms: ANSWERED + minutes * MINUTE,
            used: Some(used),
            drop: None,
        };
        capture_rate_limits(
            &dir,
            &from_session(&at("a.jsonl", 0), 40.0, 1_000, 99.0, 9_000),
            ANSWERED + MINUTE,
        );
        // The five-hour window moves; the week does not: nothing to keep.
        capture_rate_limits(
            &dir,
            &from_session(&at("a.jsonl", 2), 45.0, 1_000, 99.0, 9_000),
            ANSWERED + 2 * MINUTE,
        );
        capture_rate_limits(
            &dir,
            &from_session(&at("a.jsonl", 5), 46.0, 1_000, 73.0, 9_000),
            ANSWERED + 6 * MINUTE,
        );
        // A session idle since before the reset loses to the newer reading.
        capture_rate_limits(
            &dir,
            &from_session(&at("idle.jsonl", -30), 35.0, 1_000, 99.0, 9_000),
            ANSWERED + 7 * MINUTE,
        );
        assert_eq!(
            history(&dir),
            [
                reading(0, 99.0),
                reading(5, 73.0),
                LimitEvent {
                    used: None,
                    drop: Some((99.0, 73.0)),
                    ..reading(5, 0.0)
                },
            ]
        );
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

    #[test]
    fn agy_quota_captures_to_its_own_file_dated_by_planner_response() {
        let (dir_guard, dir) = temp_dir();
        let transcript = transcript_of(
            &dir_guard,
            "agy-transcript.jsonl",
            &[
                format!(
                    r#"{{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"{}"}}"#,
                    iso(ANSWERED - 2 * MINUTE)
                ),
                format!(
                    r#"{{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"{}","model":"gemini-4-neon-high","input_tokens":100,"output_tokens":20}}"#,
                    iso(ANSWERED)
                ),
                format!(
                    r#"{{"step_index":2,"source":"MODEL","type":"GENERIC","created_at":"{}"}}"#,
                    iso(ANSWERED + MINUTE)
                ),
            ],
            ANSWERED + MINUTE,
        );
        let agy_payload = serde_json::json!({
            "product": "antigravity",
            "transcript_path": transcript.to_str().unwrap(),
            "quota": {
                "gemini-5h": {
                    "remaining_fraction": 0.85,
                    "reset_time": "2026-12-22T19:36:05Z"
                },
                "gemini-weekly": {
                    "remaining_fraction": 0.62,
                    "reset_time": "2026-12-29T14:36:05Z"
                },
                "3p-5h": {
                    "remaining_fraction": 1.0
                }
            }
        })
        .to_string();
        capture_rate_limits(&dir, &agy_payload, ANSWERED + 2 * MINUTE);

        assert!(
            read_file(&dir).is_none(),
            "Claude Code's limits.json is untouched"
        );
        let agy_text = fs::read_to_string(dir.join(sl_core::paths::AGY_LIMITS_FILE))
            .expect("agy-limits.json is written");
        let capture: LimitsCapture = serde_json::from_str(&agy_text).expect("reader parses");
        assert_eq!(
            capture.captured_at_ms,
            Some(ANSWERED),
            "dated by PLANNER_RESPONSE, not GENERIC or render"
        );
        let limits = capture.rate_limits.expect("rate_limits");
        assert!(
            (limits
                .five_hour
                .expect("five_hour")
                .used_percentage
                .unwrap()
                - 15.0)
                .abs()
                < 1e-6,
            "1 - 0.85 = 15%"
        );
        assert!(
            (limits
                .seven_day
                .expect("seven_day")
                .used_percentage
                .unwrap()
                - 38.0)
                .abs()
                < 1e-6,
            "1 - 0.62 = 38%"
        );
        let events = history(&dir);
        assert_eq!(events.len(), 1, "one weekly reading in history");
        assert_eq!(events[0].source, "agy");
        assert_eq!(events[0].window, "seven_day");
    }
}
