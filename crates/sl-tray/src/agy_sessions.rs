//! The Antigravity CLI (`agy`) conversations open right now, as
//! [`OpenSession`]s beside Claude Code's and Codex's.
//!
//! Read off the filesystem, read-only:
//!
//! - An active conversation holds `presence/<uuid>.lock`, an open lock file
//!   held by the running `agy` process. A lock file nobody holds is a stale
//!   one a previous session left behind; one batched `lsof` finds the holders.
//! - Conversation metadata (title, workspace directory, step count, running
//!   state, subagent/internal flags) comes from `conversation_summaries.db`
//!   and `cache/conversation_metadata.json`.
//! - Conversations with no turns yet (`step_count == 0`), subagents, and
//!   internal/archived conversations are left out.
//! - Context use comes from `~/.cache/statusline/context/<id>.json` when
//!   `statusline` is configured in `agy`, falling back to the latest
//!   `PLANNER_RESPONSE` in `brain/<id>/.system_generated/logs/transcript.jsonl`.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;
use sl_core::types::ContextCapture;

use crate::sessions::{Activity, OpenSession};
use crate::view_prefs::Source;

/// How much of a transcript's start holds its first line's `created_at`.
const HEAD_BYTES: u64 = 16 * 1024;
/// How much of its end is searched for the latest `PLANNER_RESPONSE`.
const TAIL_BYTES: u64 = 256 * 1024;
const LSOF_TIMEOUT: Duration = Duration::from_secs(5);
/// How long what `lsof` said is reused while lock files and holders stay
/// unchanged.
const ASKED_MAX_AGE: Duration = Duration::from_secs(30);
/// How long the last `lsof` answer stands if a fresh call fails.
const ASKED_STANDS_FOR: Duration = Duration::from_mins(2);

/// Default context window (tokens) when falling back to transcript token counts
/// without a statusline context capture.
const GEMINI_CONTEXT_WINDOW: i64 = 1_000_000;
const CLAUDE_CONTEXT_WINDOW: i64 = 200_000;

#[derive(Debug)]
struct Asked<T> {
    at: Instant,
    answer: T,
    pids: Vec<(u32, Option<u64>)>,
}

impl<T: Clone> Asked<T> {
    fn new(at: Instant, answer: T, pids: impl IntoIterator<Item = u32>) -> Self {
        Self {
            at,
            answer,
            pids: pids
                .into_iter()
                .map(|pid| (pid, sl_macos::process::started_at(pid)))
                .collect(),
        }
    }

    fn holding(&self, now: Instant, started: impl Fn(u32) -> Option<u64>) -> Option<T> {
        (now.duration_since(self.at) < ASKED_MAX_AGE
            && self.pids.iter().all(|(pid, at)| started(*pid) == *at))
        .then(|| self.answer.clone())
    }

    fn standing(&self, now: Instant) -> Option<T> {
        (now.duration_since(self.at) < ASKED_STANDS_FOR).then(|| self.answer.clone())
    }
}

#[derive(Debug, Clone, Default)]
struct TranscriptFacts {
    started_ms: Option<i64>,
    last_activity_ms: Option<i64>,
    context: Option<ContextCapture>,
}

#[derive(Debug)]
struct Held {
    size: u64,
    mtime: i64,
    facts: TranscriptFacts,
}

type Locks = Vec<(String, PathBuf)>;
type Holders = Vec<(String, u32)>;

/// What is kept between session passes.
#[derive(Debug)]
pub struct AgySessions {
    facts: HashMap<PathBuf, Held>,
    walk: sl_usage::paths::Walk,
    holders: Option<(Locks, Asked<Holders>)>,
}

impl Default for AgySessions {
    fn default() -> Self {
        Self {
            facts: HashMap::new(),
            walk: sl_usage::paths::Walk::new(sl_usage::agy::is_transcript)
                .ringing(|| crate::sessions::SESSIONS_BELL.ring()),
            holders: None,
        }
    }
}

impl AgySessions {
    /// The open Antigravity sessions under `home`, unenriched (no branch/PR yet).
    pub fn load(&mut self, home: &Path) -> Vec<OpenSession> {
        let mut locks = lock_files(home);
        if locks.is_empty() {
            self.facts.clear();
            self.holders = None;
            return Vec::new();
        }
        locks.sort();
        let holders = self.holders_of(locks, Instant::now());
        if holders.is_empty() {
            return Vec::new();
        }

        // Keep the watched walk alive so transcript edits ring SESSIONS_BELL.
        let transcripts: HashMap<String, PathBuf> =
            sl_usage::agy::agy_files_with(home, &mut self.walk)
                .into_iter()
                .filter_map(|path| Some((sl_usage::agy::conversation_of(&path)?, path)))
                .collect();
        let summaries = sl_usage::agy::conversation_summaries(home);

        let mut sessions = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for (conv_id, pid) in holders {
            let Some(summary) = summaries.get(&conv_id) else {
                continue;
            };
            if summary.hidden {
                continue;
            }
            let Some(cwd) = summary.cwd.as_deref().filter(|cwd| !cwd.is_empty()) else {
                continue;
            };
            let facts = match transcripts.get(&conv_id) {
                Some(path) => {
                    seen.insert(path.clone());
                    self.facts_of(path)
                }
                None => TranscriptFacts::default(),
            };
            if summary.step_count <= 0 && facts.last_activity_ms.is_none() {
                continue;
            }
            let name = summary
                .title
                .clone()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| dir_name(cwd));
            let last_activity_ms = facts
                .last_activity_ms
                .or(summary.last_modified_ms)
                .or(summary.last_user_input_ms);
            let started_ms = facts
                .started_ms
                .or(summary.last_user_input_ms)
                .or(summary.last_modified_ms)
                .unwrap_or(0);
            let context = crate::sessions::read_context(&sl_core::paths::cache_dir(), &conv_id)
                .or(facts.context);

            sessions.push(OpenSession {
                session_id: conv_id,
                name,
                project: String::new(),
                cwd: cwd.to_owned(),
                activity: if summary.running {
                    Activity::Busy
                } else {
                    Activity::Idle
                },
                started_ms,
                branch: None,
                gh: None,
                cache: None,
                remote_control: None,
                pid: Some(pid),
                context,
                linear: None,
                provider: Source::Agy,
                last_activity_ms,
            });
        }
        self.facts.retain(|path, _| seen.contains(path));
        sessions
    }

    fn holders_of(&mut self, locks: Locks, now: Instant) -> Holders {
        if let Some((asked_for, asked)) = &self.holders
            && *asked_for == locks
            && let Some(holders) = asked.holding(now, sl_macos::process::started_at)
        {
            return holders;
        }
        match lock_holders(&locks) {
            Some(holders) => {
                let pids: Vec<u32> = holders.iter().map(|(_, pid)| *pid).collect();
                self.holders = Some((locks, Asked::new(now, holders.clone(), pids)));
                holders
            }
            None => self
                .holders
                .as_ref()
                .and_then(|(_, asked)| asked.standing(now))
                .unwrap_or_default(),
        }
    }

    fn facts_of(&mut self, path: &Path) -> TranscriptFacts {
        let Some((size, mtime)) = stat(path) else {
            return TranscriptFacts::default();
        };
        if let Some(held) = self.facts.get(path)
            && held.size == size
            && held.mtime == mtime
        {
            return held.facts.clone();
        }
        let facts = read_facts(path, size).unwrap_or_default();
        self.facts.insert(
            path.to_path_buf(),
            Held {
                size,
                mtime,
                facts: facts.clone(),
            },
        );
        facts
    }
}

fn stat(path: &Path) -> Option<(u64, i64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let mtime = i64::try_from(
        metadata
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .unwrap_or(i64::MAX);
    Some((metadata.len(), mtime))
}

fn dir_name(cwd: &str) -> String {
    cwd.rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or(cwd)
        .to_owned()
}

/// Every `presence/<uuid>.lock` file under `home`.
fn lock_files(home: &Path) -> Locks {
    let Ok(entries) = std::fs::read_dir(home.join("presence")) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name
                .strip_suffix(".lock")
                .filter(|id| !id.starts_with('.'))?
                .to_ascii_lowercase();
            Some((id, entry.path()))
        })
        .collect()
}

fn lock_holders(locks: &[(String, PathBuf)]) -> Option<Holders> {
    let mut args: Vec<String> = vec![
        "-n".into(),
        "-P".into(),
        "-F".into(),
        "pn".into(),
        "--".into(),
    ];
    args.extend(locks.iter().map(|(_, path)| path.display().to_string()));
    Some(holders_in(locks, &lsof(&args)?))
}

fn holders_in(locks: &[(String, PathBuf)], output: &str) -> Holders {
    let by_path: HashMap<PathBuf, &str> = locks
        .iter()
        .map(|(id, path)| {
            let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
            (path, id.as_str())
        })
        .collect();
    let mut held = Vec::new();
    for (pid, name) in lsof_fields(output) {
        if let Some(id) = by_path.get(Path::new(&name)) {
            held.push(((*id).to_owned(), pid));
        }
    }
    held.sort();
    held.dedup_by(|a, b| a.0 == b.0);
    held
}

fn lsof_fields(output: &str) -> Vec<(u32, String)> {
    let mut pairs = Vec::new();
    let mut pid = None;
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix('p') {
            pid = rest.parse().ok();
        } else if let (Some(name), Some(pid)) = (line.strip_prefix('n'), pid) {
            pairs.push((pid, name.to_owned()));
        }
    }
    pairs
}

fn lsof(args: &[String]) -> Option<String> {
    let mut command = std::process::Command::new("/usr/sbin/lsof");
    command.arg("-w").args(args).current_dir("/");
    let ran = sl_core::process::run(command, LSOF_TIMEOUT).ok()?;
    (ran.success || ran.stderr.trim().is_empty() || ran.stdout.starts_with('p'))
        .then_some(ran.stdout)
}

#[derive(Deserialize)]
struct TranscriptLine {
    source: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    created_at: Option<String>,
    model: Option<String>,
    input_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    output_tokens: Option<i64>,
}

fn read_facts(path: &Path, size: u64) -> Option<TranscriptFacts> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut head = Vec::new();
    file.by_ref()
        .take(HEAD_BYTES.min(size))
        .read_to_end(&mut head)
        .ok()?;
    let started_ms = head.split(|byte| *byte == b'\n').find_map(|line| {
        let parsed = serde_json::from_slice::<TranscriptLine>(line).ok()?;
        parsed
            .created_at
            .as_deref()
            .and_then(sl_core::format::parse_iso8601_to_epoch_ms)
    });

    let from = size.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut tail = Vec::new();
    file.take(size - from).read_to_end(&mut tail).ok()?;
    let start = if from == 0 {
        0
    } else {
        tail.iter()
            .position(|byte| *byte == b'\n')
            .map_or(tail.len(), |at| at + 1)
    };
    let (last_activity_ms, context) = scan_tail(&tail[start..]);
    Some(TranscriptFacts {
        started_ms,
        last_activity_ms,
        context,
    })
}

fn scan_tail(tail: &[u8]) -> (Option<i64>, Option<ContextCapture>) {
    let mut last_activity_ms = None;
    let mut context = None;
    for line in tail.rsplit(|byte| *byte == b'\n') {
        if last_activity_ms.is_some() && context.is_some() {
            break;
        }
        if line.is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_slice::<TranscriptLine>(line) else {
            continue;
        };
        let ts = parsed
            .created_at
            .as_deref()
            .and_then(sl_core::format::parse_iso8601_to_epoch_ms);
        if last_activity_ms.is_none() && ts.is_some() {
            last_activity_ms = ts;
        }
        if context.is_none()
            && parsed.source.as_deref() == Some("MODEL")
            && parsed.kind.as_deref() == Some("PLANNER_RESPONSE")
            && let Some(input) = parsed.input_tokens
        {
            let used = input
                .saturating_add(parsed.cache_read_tokens.unwrap_or(0))
                .saturating_add(parsed.output_tokens.unwrap_or(0));
            if used > 0 {
                let limit = model_context_window(parsed.model.as_deref());
                context = Some(ContextCapture {
                    percent: used as f64 / limit as f64 * 100.0,
                    used_tokens: Some(used),
                    limit_tokens: Some(limit),
                    captured_at_ms: ts.unwrap_or(0),
                });
            }
        }
    }
    (last_activity_ms, context)
}

fn model_context_window(model: Option<&str>) -> i64 {
    match model {
        Some(m) if m.to_ascii_lowercase().contains("claude") => CLAUDE_CONTEXT_WINDOW,
        _ => GEMINI_CONTEXT_WINDOW,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_tail_reads_latest_activity_and_context_from_planner_response() {
        let lines = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","created_at":"2026-12-22T14:36:05Z"}"#,
            r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","created_at":"2026-12-22T14:36:32Z","model":"gemini-4-neon-high","input_tokens":50000,"cache_read_tokens":150000,"output_tokens":500}"#,
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","created_at":"2026-12-22T14:36:37Z"}"#,
        ]
        .join("\n");
        let (last, ctx) = scan_tail(lines.as_bytes());
        assert_eq!(
            last,
            sl_core::format::parse_iso8601_to_epoch_ms("2026-12-22T14:36:37Z")
        );
        let ctx = ctx.expect("context");
        assert_eq!(ctx.used_tokens, Some(200_500));
        assert_eq!(ctx.limit_tokens, Some(1_000_000));
        assert!((ctx.percent - 20.05).abs() < 1e-6);
    }

    #[test]
    fn holders_in_matches_canonicalized_lock_paths() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("abc.lock");
        std::fs::write(&lock, "").unwrap();
        let canonical = std::fs::canonicalize(&lock).unwrap();
        let output = format!("p40206\nn{}\n", canonical.display());
        let locks = vec![("abc".to_owned(), lock)];
        assert_eq!(holders_in(&locks, &output), vec![("abc".to_owned(), 40206)]);
    }
}
