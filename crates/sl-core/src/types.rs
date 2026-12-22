use serde::{Deserialize, Serialize};

/// JSON piped to the statusLine command by Claude Code or Antigravity CLI
/// (`agy`) (fields we use).
///
/// Parsed in one pass, so a field of a type this does not expect fails the
/// whole payload and blanks the line: only fields something reads belong here.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StatusPayload {
    pub session_id: Option<String>,
    pub conversation_id: Option<String>,
    pub product: Option<String>,
    pub cwd: Option<String>,
    pub model: Option<Model>,
    pub workspace: Option<Workspace>,
    pub worktree: Option<Worktree>,
    pub cost: Option<Cost>,
    pub context_window: Option<ContextWindow>,
    pub effort: Option<Effort>,
    pub rate_limits: Option<RateLimits>,
    pub quota: Option<std::collections::HashMap<String, QuotaBucket>>,
    pub agent: Option<Agent>,
    pub terminal_width: Option<usize>,
}

impl StatusPayload {
    /// Whether this payload came from Antigravity CLI (`agy`).
    pub fn is_agy(&self) -> bool {
        self.product.as_deref() == Some("antigravity")
    }

    /// The session/conversation id, falling back to `conversation_id`.
    pub fn effective_session_id(&self) -> Option<&str> {
        self.session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .or_else(|| self.conversation_id.as_deref().filter(|id| !id.is_empty()))
    }

    /// Rate-limit windows from Claude Code's `rate_limits`, or converted from
    /// Antigravity's `quota` map.
    pub fn effective_rate_limits(&self, now_ms: i64) -> Option<RateLimits> {
        if let Some(limits) = &self.rate_limits {
            return Some(limits.clone());
        }
        let quota = self.quota.as_ref()?;
        quota_to_rate_limits(quota, self.model.as_ref(), now_ms)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Agent {
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Model {
    pub id: Option<String>,
    pub display_name: Option<String>,
    /// Antigravity puts the active effort level (`low`..`max`) on `model`.
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Workspace {
    pub current_dir: Option<String>,
    pub project_dir: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Worktree {
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Cost {
    pub total_cost_usd: Option<f64>,
    /// Antigravity's estimated session spend in USD.
    pub total_usd: Option<f64>,
    pub total_duration_ms: Option<f64>,
    pub total_api_duration_ms: Option<f64>,
    pub total_lines_added: Option<i64>,
    pub total_lines_removed: Option<i64>,
}

impl Cost {
    pub fn usd(&self) -> Option<f64> {
        self.total_cost_usd.or(self.total_usd)
    }
}

/// One bucket in Antigravity CLI's `quota` map (`gemini-5h`, `gemini-weekly`,
/// `3p-5h`, `3p-weekly`, ...).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct QuotaBucket {
    pub remaining_fraction: Option<f64>,
    pub reset_time: Option<String>,
    pub reset_in_seconds: Option<f64>,
    pub disabled: Option<bool>,
}

impl QuotaBucket {
    /// Convert an Antigravity quota bucket into a [`RateLimitWindow`].
    pub fn to_window(&self, now_ms: i64) -> Option<RateLimitWindow> {
        if self.disabled == Some(true) {
            return None;
        }
        let remaining = self.remaining_fraction?;
        let used = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
        let resets_at = self
            .reset_time
            .as_deref()
            .filter(|s| !s.is_empty())
            .filter(|s| crate::format::parse_iso8601_to_epoch_ms(s).is_some_and(|ms| ms > 0))
            .map(|s| ResetsAt::Iso(s.to_owned()))
            .or_else(|| {
                self.reset_in_seconds
                    .filter(|secs| secs.is_finite() && *secs > 0.0)
                    .map(|secs| ResetsAt::Epoch((now_ms as f64 / 1000.0) + secs))
            });
        Some(RateLimitWindow {
            used_percentage: Some(used),
            utilization: None,
            resets_at,
        })
    }
}

/// Whether `model` is a third-party (Claude/GPT) model inside Antigravity.
pub fn is_third_party_model(model: Option<&Model>) -> bool {
    let Some(model) = model else {
        return false;
    };
    let matches_3p = |s: &str| {
        let lower = s.to_ascii_lowercase();
        lower.contains("claude")
            || lower.contains("gpt")
            || lower.contains("opus")
            || lower.contains("sonnet")
            || lower.contains("haiku")
    };
    model.id.as_deref().is_some_and(matches_3p)
        || model.display_name.as_deref().is_some_and(matches_3p)
}

/// Fold Antigravity's `quota` bucket map into [`RateLimits`], preferring the
/// bucket group (`gemini-` vs `3p-`) that matches the active model.
pub fn quota_to_rate_limits<S: std::hash::BuildHasher>(
    quota: &std::collections::HashMap<String, QuotaBucket, S>,
    model: Option<&Model>,
    now_ms: i64,
) -> Option<RateLimits> {
    let prefixes: [&str; 2] = if is_third_party_model(model) {
        ["3p-", "gemini-"]
    } else {
        ["gemini-", "3p-"]
    };
    let pick = |suffixes: &[&str]| -> Option<RateLimitWindow> {
        for prefix in prefixes {
            for suffix in suffixes {
                if let Some(bucket) = quota.get(&format!("{prefix}{suffix}"))
                    && let Some(window) = bucket.to_window(now_ms)
                {
                    return Some(window);
                }
            }
        }
        // Fallback: any bucket whose key ends with one of the suffixes
        // (sorted by key for determinism).
        let mut keys: Vec<&String> = quota.keys().collect();
        keys.sort();
        for key in keys {
            let lower = key.to_ascii_lowercase();
            if suffixes
                .iter()
                .any(|suffix| lower == *suffix || lower.ends_with(&format!("-{suffix}")))
                && let Some(window) = quota[key].to_window(now_ms)
            {
                return Some(window);
            }
        }
        None
    };

    let five_hour = pick(&["5h", "five_hour", "five-hour"]);
    let seven_day = pick(&["weekly", "7d", "seven_day", "seven-day"]);
    (five_hour.is_some() || seven_day.is_some()).then_some(RateLimits {
        five_hour,
        seven_day,
    })
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ContextWindow {
    pub total_input_tokens: Option<i64>,
    pub total_output_tokens: Option<i64>,
    pub context_window_size: Option<i64>,
    pub used_percentage: Option<f64>,
    /// Last API call's token breakdown; absent before the first call.
    pub current_usage: Option<CurrentUsage>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CurrentUsage {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_creation_input_tokens: Option<i64>,
    pub cache_read_input_tokens: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Effort {
    pub level: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RateLimits {
    pub five_hour: Option<RateLimitWindow>,
    pub seven_day: Option<RateLimitWindow>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct RateLimitWindow {
    /// Documented name, and what Claude Code 2.1.258 actually sends (it
    /// multiplies the header's 0-1 utilization by 100 on the way out).
    pub used_percentage: Option<f64>,
    /// ...but real payloads have been seen using this one.
    pub utilization: Option<f64>,
    /// Epoch seconds (what 2.1.258 sends) or an ISO 8601 string, depending on
    /// version. [`crate::format::resets_at_ms`] normalises both.
    pub resets_at: Option<ResetsAt>,
}

impl RateLimitWindow {
    /// How much of the window is used, 0-100: `used_percentage` first, then
    /// `utilization`, so the status line and the tray can never disagree.
    pub fn used_percent(&self) -> Option<f64> {
        self.used_percentage.or(self.utilization)
    }
}

/// One session's context use, as the status line last showed it: written by
/// the status line to [`crate::paths::context_file`], read by the tray for
/// the ring on each idle session's row. The same numbers as the status line's
/// own Context bar, so the two never disagree.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ContextCapture {
    /// Of the effective limit (the window, or the auto-compact window when
    /// that is smaller), 0-100 and beyond.
    pub percent: f64,
    pub used_tokens: Option<i64>,
    pub limit_tokens: Option<i64>,
    pub captured_at_ms: i64,
}

/// `limits.json`: the status-line payload's `rate_limits` value, exactly as
/// Claude Code sent it, plus when the hook saw it.
///
/// Deliberately asymmetric with its writer. `statusline::limits` keeps the
/// value as a raw `serde_json::Value` so that fields this workspace does not
/// model yet still survive into the file; this is the *reader's* view, which
/// only has to model what the tray uses. The two sides agree on the file's two
/// key names and nothing else -- `statusline::limits`'s tests round-trip a
/// written file through this struct to keep them agreeing.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LimitsCapture {
    /// Epoch milliseconds the hook wrote the file. `None` for a file written
    /// by some other tool, which is not a capture this workspace can date and
    /// so not one it will present as live.
    pub captured_at_ms: Option<i64>,
    pub rate_limits: Option<RateLimits>,
    /// Early resets within each window, by window name (`seven_day`): see
    /// [`Forgiven`]. Absent from captures written before they were kept.
    #[serde(default)]
    pub forgiven: std::collections::HashMap<String, Forgiven>,
}

/// One line of the weekly limits' history (`limits-history.jsonl`): a window's
/// reading, when it changed, or an early reset seen in it.
///
/// Kept so what `limits.json` forgets at each reset -- when the last window
/// reset, what fell when -- can still be drawn weeks later. Appended by
/// processes that may write the same event twice; readers take it once.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitEvent {
    /// Whose limit: `claude`, `codex`, or `agy`.
    pub source: String,
    /// The window's name, as the capture has it: `seven_day`.
    pub window: String,
    /// When the window resets, epoch ms.
    pub resets_at_ms: i64,
    /// When this was seen: the reading's own time.
    pub at_ms: i64,
    /// Percent used, for a reading.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used: Option<f64>,
    /// `(before, after)`, for an early reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop: Option<(f64, f64)>,
}

impl LimitEvent {
    /// As a line of the history.
    pub fn to_line(&self) -> Option<String> {
        serde_json::to_string(self).ok()
    }
}

/// The early resets one window has had: each a drop in its percentage,
/// `(before, after)`, as `statusline::limits` saw them.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Forgiven {
    /// Which window they fell in: its reset, epoch ms.
    pub resets_at_ms: i64,
    pub drops: Vec<(f64, f64)>,
}

impl Forgiven {
    /// The points given back, if these drops are about the window resetting
    /// at `resets_at_ms` (within a minute: an ISO reset can wobble).
    pub fn points_for(&self, resets_at_ms: i64) -> f64 {
        if (self.resets_at_ms - resets_at_ms).abs() > 60_000 {
            return 0.0;
        }
        self.drops
            .iter()
            .map(|(before, after)| (before - after).max(0.0))
            .sum()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ResetsAt {
    Epoch(f64),
    Iso(String),
}

/// JSON piped to PostToolUse hook commands (fields we use).
///
/// Supports both Claude Code (`session_id`, `tool_name`) and Antigravity CLI
/// (`conversationId`, `toolCall.name`).
#[derive(Debug, Clone, Deserialize)]
pub struct HookPayload {
    pub session_id: Option<String>,
    pub tool_name: Option<String>,
    #[serde(rename = "conversationId")]
    pub conversation_id: Option<String>,
    #[serde(rename = "toolCall")]
    pub tool_call: Option<HookToolCall>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HookToolCall {
    pub name: Option<String>,
}

impl HookPayload {
    /// Whether this hook payload came from Antigravity CLI (camelCase
    /// protojson).
    pub fn is_agy(&self) -> bool {
        self.conversation_id.is_some()
    }

    pub fn effective_session_id(&self) -> Option<&str> {
        self.session_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .or_else(|| self.conversation_id.as_deref().filter(|id| !id.is_empty()))
    }

    pub fn effective_tool_name(&self) -> Option<&str> {
        self.tool_name
            .as_deref()
            .or_else(|| self.tool_call.as_ref().and_then(|tc| tc.name.as_deref()))
    }
}

/// Per-session counters, persisted under the state dir keyed by session_id.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    pub tool_count: u64,
    /// Epoch milliseconds of the first tracked tool use.
    pub session_start: i64,
    pub last_tool: Option<String>,
    /// Epoch milliseconds of the most recent tracked tool use.
    pub last_refresh: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_documented_percentage_wins_over_utilization() {
        let window = |used_percentage, utilization| RateLimitWindow {
            used_percentage,
            utilization,
            resets_at: None,
        };
        assert_eq!(window(Some(12.5), Some(99.0)).used_percent(), Some(12.5));
        assert_eq!(window(None, Some(40.0)).used_percent(), Some(40.0));
        assert_eq!(window(None, None).used_percent(), None);
    }

    #[test]
    fn fields_nothing_reads_cannot_fail_the_payload() {
        // Shapes nobody expects, in fields the status line has no use for:
        // the windows and the session still parse.
        let payload: StatusPayload = serde_json::from_str(
            r#"{
              "session_id": "abc",
              "version": 2,
              "worktree": {"name": 5, "branch": "feat/x"},
              "pr": "https://github.com/o/r/pull/1",
              "rate_limits": {
                "five_hour": {"used_percentage": 12.5, "resets_at": 1787580599},
                "limits": [{"is_active": 1, "scope": {"surface": {"display_name": "web"}}}],
                "spend_limit": {"used_percentage": 3, "period": "month"}
              }
            }"#,
        )
        .expect("parses");
        assert_eq!(payload.session_id.as_deref(), Some("abc"));
        assert_eq!(
            payload
                .rate_limits
                .and_then(|limits| limits.five_hour)
                .and_then(|window| window.used_percentage),
            Some(12.5)
        );
    }

    #[test]
    fn a_capture_file_parses_and_a_broken_one_does_not_take_the_payload_with_it() {
        let capture: LimitsCapture =
            serde_json::from_str(r#"{"captured_at_ms": 1788200392112, "rate_limits": {"five_hour": {"used_percentage": 7}}}"#)
                .expect("parses");
        assert_eq!(capture.captured_at_ms, Some(1_788_200_392_112));
        assert_eq!(
            capture
                .rate_limits
                .expect("rate_limits")
                .five_hour
                .expect("five_hour")
                .used_percentage,
            Some(7.0)
        );

        // Both halves are independently optional: a file with neither is a
        // capture that says nothing, not a parse error.
        let empty: LimitsCapture = serde_json::from_str("{}").expect("parses");
        assert!(empty.captured_at_ms.is_none() && empty.rate_limits.is_none());
    }
}
