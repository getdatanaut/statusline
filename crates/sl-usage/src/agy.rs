//! Google Antigravity CLI (`agy`) usage: discovery of its JSONL conversation
//! transcripts and parsing of their `PLANNER_RESPONSE` lines into the same
//! [`UsageRecord`] Claude's and Codex's produce, so one store design and one
//! set of rollups serve all three.
//!
//! ## Where it lives
//!
//! `$AGY_DATA_DIR` (else `~/.gemini/antigravity-cli`) holds one transcript per
//! conversation at `brain/<uuid>/.system_generated/logs/transcript.jsonl`.
//! Workspace directories (the project path) live beside them in
//! `cache/conversation_metadata.json` and `conversation_summaries.db`.
//!
//! ## What is counted
//!
//! Only lines with `"source": "MODEL"` and `"type": "PLANNER_RESPONSE"`: each
//! carries `step_index`, `created_at`, `model`, `input_tokens` (uncached
//! input), `cache_read_tokens`, and `output_tokens`. Every line is
//! self-contained, so transcripts are read incrementally from `parsed_offset`,
//! just like Claude Code's.
//!
//! Model ids in transcripts carry the reasoning effort suffix
//! (`gemini-4-neon-high`, `claude-opus-5-5-medium`, ...); stripping that
//! suffix groups all effort levels of a model together in rollups and matches
//! the pricing catalogs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use memchr::memmem;
use rusqlite::{Connection, OpenFlags};
use serde::Deserialize;

use crate::pricing::{PricingMap, UsageTokens, calculate_cost, claude_cost, cost_for_usage};
use crate::record::{UsageRecord, local_date};

/// `$AGY_DATA_DIR`, else `~/.gemini/antigravity-cli`, when it is a directory.
pub fn agy_home() -> Option<PathBuf> {
    let home = match std::env::var_os("AGY_DATA_DIR").filter(|value| !value.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => dirs::home_dir()?.join(".gemini").join("antigravity-cli"),
    };
    home.is_dir().then_some(home)
}

/// Every Antigravity transcript under `home`, sorted by path. A missing
/// `brain/` is simply empty.
pub fn agy_files(home: &Path) -> Vec<PathBuf> {
    agy_files_with(home, &mut crate::paths::Walk::new(is_transcript))
}

/// [`agy_files`], re-reading only the directories that changed since `walk`
/// (one made with [`is_transcript`]) last looked.
pub fn agy_files_with(home: &Path, walk: &mut crate::paths::Walk) -> Vec<PathBuf> {
    walk.files(&[home.join("brain")])
}

/// An Antigravity transcript, by path shape.
pub fn is_transcript(path: &Path) -> bool {
    conversation_of(path).is_some()
}

/// The conversation UUID a transcript belongs to:
/// `.../brain/<uuid>/.system_generated/logs/transcript.jsonl`. `None` for
/// anything else (including `transcript_full.jsonl` and chunk files).
pub fn conversation_of(path: &Path) -> Option<String> {
    if path.file_name()?.to_str()? != "transcript.jsonl" {
        return None;
    }
    let logs = path.parent()?;
    if logs.file_name()?.to_str()? != "logs" {
        return None;
    }
    let sys = logs.parent()?;
    if sys.file_name()?.to_str()? != ".system_generated" {
        return None;
    }
    let conv = sys.parent()?;
    let uuid = conv.file_name()?.to_str()?;
    let brain = conv.parent()?;
    if brain.file_name()?.to_str()? != "brain" {
        return None;
    }
    is_uuid(uuid).then(|| uuid.to_ascii_lowercase())
}

fn is_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// Metadata for one Antigravity conversation, merged from
/// `conversation_summaries.db` and `cache/conversation_metadata.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationSummary {
    pub id: String,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub step_count: i64,
    pub running: bool,
    pub hidden: bool,
    pub last_modified_ms: Option<i64>,
    pub last_user_input_ms: Option<i64>,
}

/// All conversation summaries under `home`, keyed by lowercase conversation id.
/// Reads `conversation_summaries.db` (read-only) and merges fresher fields from
/// `cache/conversation_metadata.json`. Missing or unreadable files simply yield
/// whatever the other source had.
pub fn conversation_summaries(home: &Path) -> HashMap<String, ConversationSummary> {
    let mut map = summaries_from_db(home);
    merge_metadata_json(home, &mut map);
    map
}

fn parse_agy_timestamp(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("0001-01-01") {
        return None;
    }
    let normalized = if trimmed.contains(' ') && !trimmed.contains('T') {
        trimmed.replacen(' ', "T", 1)
    } else {
        trimmed.to_owned()
    };
    sl_core::format::parse_iso8601_to_epoch_ms(&normalized).filter(|&ms| ms > 0)
}

fn summaries_from_db(home: &Path) -> HashMap<String, ConversationSummary> {
    let mut out = HashMap::new();
    let db_path = home.join("conversation_summaries.db");
    let Ok(conn) = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return out;
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT conversation_id, title, step_count, last_modified_time, workspace_uris,
                status, parent_conversation_id, nesting_depth, not_fully_idle, killed,
                last_user_input_time
         FROM conversation_summaries",
    ) else {
        return out;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, String>(5)?,
            row.get::<_, String>(6)?,
            row.get::<_, i64>(7)?,
            row.get::<_, i64>(8)?,
            row.get::<_, i64>(9)?,
            row.get::<_, String>(10)?,
        ))
    }) else {
        return out;
    };
    for row in rows.flatten() {
        let (
            id,
            title,
            step_count,
            last_modified,
            uris_json,
            status,
            parent_id,
            nesting_depth,
            not_fully_idle,
            killed,
            last_user_input,
        ) = row;
        let id = id.to_ascii_lowercase();
        let cwd = serde_json::from_str::<Vec<String>>(&uris_json)
            .ok()
            .and_then(|uris| uris.iter().find_map(|uri| file_uri_to_path(uri)));
        let title = (!title.trim().is_empty()).then_some(title);
        let running = status == "CASCADE_RUN_STATUS_RUNNING" || not_fully_idle != 0;
        let hidden = !parent_id.is_empty() || nesting_depth > 0 || killed != 0;
        out.insert(
            id.clone(),
            ConversationSummary {
                id,
                title,
                cwd,
                step_count,
                running,
                hidden,
                last_modified_ms: parse_agy_timestamp(&last_modified),
                last_user_input_ms: parse_agy_timestamp(&last_user_input),
            },
        );
    }
    out
}

fn merge_metadata_json(home: &Path, map: &mut HashMap<String, ConversationSummary>) {
    #[derive(Deserialize)]
    struct MetadataFile {
        #[serde(default)]
        conversations: HashMap<String, MetadataEntry>,
    }
    #[derive(Deserialize)]
    struct MetadataEntry {
        summary: Option<MetadataSummary>,
        #[serde(default)]
        is_internal: bool,
        last_modified_time: Option<String>,
    }
    #[derive(Deserialize)]
    struct MetadataSummary {
        #[serde(rename = "Title", default)]
        title: String,
        #[serde(rename = "NumSteps", default)]
        num_steps: i64,
        #[serde(rename = "UpdatedAt", default)]
        updated_at: String,
        #[serde(rename = "WorkspaceURIs", default)]
        workspace_uris: Vec<String>,
        #[serde(rename = "Archived", default)]
        archived: bool,
        #[serde(rename = "Internal", default)]
        internal: bool,
        #[serde(rename = "Bot", default)]
        bot: bool,
    }

    let Ok(text) = std::fs::read_to_string(home.join("cache/conversation_metadata.json")) else {
        return;
    };
    let Ok(parsed) = serde_json::from_str::<MetadataFile>(&text) else {
        return;
    };
    for (raw_id, entry) in parsed.conversations {
        let id = raw_id.to_ascii_lowercase();
        let slot = map
            .entry(id.clone())
            .or_insert_with(|| ConversationSummary {
                id,
                ..ConversationSummary::default()
            });
        if entry.is_internal {
            slot.hidden = true;
        }
        if let Some(ts) = entry
            .last_modified_time
            .as_deref()
            .and_then(parse_agy_timestamp)
        {
            slot.last_modified_ms = Some(slot.last_modified_ms.map_or(ts, |prev| prev.max(ts)));
        }
        if let Some(summary) = entry.summary {
            if !summary.title.trim().is_empty() {
                slot.title = Some(summary.title);
            }
            slot.step_count = slot.step_count.max(summary.num_steps);
            if slot.cwd.is_none() {
                slot.cwd = summary
                    .workspace_uris
                    .iter()
                    .find_map(|uri| file_uri_to_path(uri));
            }
            if summary.archived || summary.internal || summary.bot {
                slot.hidden = true;
            }
            if let Some(ts) = parse_agy_timestamp(&summary.updated_at) {
                slot.last_modified_ms = Some(slot.last_modified_ms.map_or(ts, |prev| prev.max(ts)));
            }
        }
    }
}

/// Resolve a conversation's workspace directory from Antigravity's own
/// metadata (`cache/conversation_metadata.json`, then
/// `conversation_summaries.db`), given the path to its `transcript.jsonl`.
pub fn conversation_cwd(transcript_path: &Path) -> Option<String> {
    let conversation_id = conversation_of(transcript_path)?;
    // `<home>/brain/<uuid>/.system_generated/logs/transcript.jsonl` -> 5 parents up.
    let home = transcript_path
        .parent()?
        .parent()?
        .parent()?
        .parent()?
        .parent()?;
    cwd_from_metadata_json(home, &conversation_id)
        .or_else(|| cwd_from_summaries_db(home, &conversation_id))
}

fn cwd_from_metadata_json(home: &Path, conversation_id: &str) -> Option<String> {
    #[derive(Deserialize)]
    struct MetadataFile {
        #[serde(default)]
        conversations: HashMap<String, MetadataEntry>,
    }
    #[derive(Deserialize)]
    struct MetadataEntry {
        summary: Option<MetadataSummary>,
    }
    #[derive(Deserialize)]
    struct MetadataSummary {
        #[serde(rename = "WorkspaceURIs", default)]
        workspace_uris: Vec<String>,
    }

    let text = std::fs::read_to_string(home.join("cache/conversation_metadata.json")).ok()?;
    let parsed: MetadataFile = serde_json::from_str(&text).ok()?;
    let entry = parsed.conversations.get(conversation_id)?;
    entry
        .summary
        .as_ref()?
        .workspace_uris
        .iter()
        .find_map(|uri| file_uri_to_path(uri))
}

fn cwd_from_summaries_db(home: &Path, conversation_id: &str) -> Option<String> {
    let db_path = home.join("conversation_summaries.db");
    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let uris_json: String = conn
        .query_row(
            "SELECT workspace_uris FROM conversation_summaries WHERE conversation_id = ?1",
            [conversation_id],
            |row| row.get(0),
        )
        .ok()?;
    let uris: Vec<String> = serde_json::from_str(&uris_json).ok()?;
    uris.iter().find_map(|uri| file_uri_to_path(uri))
}

/// Convert a `file:///Users/foo/bar` URI (with percent-encoding) to a local
/// filesystem path.
pub fn file_uri_to_path(uri: &str) -> Option<String> {
    let raw = uri.strip_prefix("file://")?;
    if raw.is_empty() {
        return None;
    }
    Some(percent_decode(raw))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Deserialize)]
struct PlannerLine {
    step_index: Option<u64>,
    source: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    created_at: Option<String>,
    model: Option<String>,
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cache_read_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
}

const HEAD_BYTES: usize = 256;

/// Parse Antigravity JSONL transcript lines into `(byte_offset, UsageRecord)`
/// pairs, mirroring [`crate::record::parse_lines`].
pub fn parse_lines(
    content: &[u8],
    conversation_id: &str,
    project: &str,
    pricing: &PricingMap,
) -> Vec<(u64, UsageRecord)> {
    let mut records = Vec::new();
    let mut offset = 0usize;
    for line in content.split(|byte| *byte == b'\n') {
        let at = offset as u64;
        offset += line.len() + 1;
        let head = &line[..line.len().min(HEAD_BYTES)];
        if memmem::find(head, br#""PLANNER_RESPONSE""#).is_none() {
            continue;
        }
        let Ok(parsed) = serde_json::from_slice::<PlannerLine>(line) else {
            continue;
        };
        if parsed.source.as_deref() != Some("MODEL")
            || parsed.kind.as_deref() != Some("PLANNER_RESPONSE")
        {
            continue;
        }
        let tokens = UsageTokens {
            input: parsed.input_tokens,
            output: parsed.output_tokens,
            cache_create_5m: 0,
            cache_create_1h: 0,
            cache_read: parsed.cache_read_tokens,
        };
        if tokens.total() == 0 {
            continue;
        }
        let Some(timestamp_ms) = parsed
            .created_at
            .as_deref()
            .and_then(sl_core::format::parse_iso8601_to_epoch_ms)
        else {
            continue;
        };
        let model = parsed
            .model
            .as_deref()
            .filter(|m| !m.is_empty())
            .map(normalize_model);
        let (cost, missing_pricing) = agy_cost(pricing, model.as_deref(), &tokens);
        records.push((
            at,
            UsageRecord {
                timestamp_ms,
                date: local_date(timestamp_ms),
                session_id: conversation_id.to_owned(),
                project_path: project.to_owned(),
                input_tokens: tokens.input,
                output_tokens: tokens.output,
                cache_creation_5m_tokens: 0,
                cache_creation_1h_tokens: 0,
                cache_read_tokens: tokens.cache_read,
                model,
                message_id: parsed.step_index.map(|idx| format!("step-{idx}")),
                request_id: None,
                is_sidechain: false,
                speed: None,
                cost,
                missing_pricing,
            },
        ));
    }
    records
}

/// Strip Antigravity's trailing reasoning-effort suffix (`-low`, `-medium`,
/// `-high`, `-xhigh`, `-max`) so all effort levels of one model roll up
/// together and match standard catalog keys.
pub fn normalize_model(raw: &str) -> String {
    let trimmed = raw.trim();
    for suffix in ["-xhigh", "-high", "-medium", "-low", "-max"] {
        if let Some(base) = trimmed.strip_suffix(suffix)
            && !base.is_empty()
        {
            return base.to_owned();
        }
    }
    trimmed.to_owned()
}

/// Price an Antigravity record. Shared with the store's reprice.
///
/// Strips any effort suffix, maps Orchestrator aliases if present, and tries
/// LiteLLM's exact `gemini/<base>` key first for Gemini models so Google's
/// standard rate wins over third-party reseller entries (`databricks/...`,
/// `kyma/...`) that a fuzzy scan could pick as a longer substring.
pub fn agy_cost(pricing: &PricingMap, model: Option<&str>, tokens: &UsageTokens) -> (f64, bool) {
    if tokens.total() == 0 {
        return (0.0, false);
    }
    let Some(raw) = model else {
        return (0.0, true);
    };
    let normalized = normalize_model(raw);
    let base = match normalized.as_str() {
        "gemini-pro-orchestrator-neon" => "gemini-4-neon",
        "gemini-pro-orchestrator" => "gemini-4-carbon",
        other => other,
    };
    if base.starts_with("gemini-") {
        if let Some(found) = pricing
            .find_exact(&format!("gemini/{base}"))
            .or_else(|| pricing.find_exact(base))
        {
            return (calculate_cost(found, tokens), false);
        }
        return cost_for_usage(pricing, Some(base), tokens);
    }
    claude_cost(pricing, Some(base), tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONV: &str = "ec5635fc-5791-4556-b2e2-b70e0e7a235a";

    #[test]
    fn conversation_of_matches_only_compact_transcript_paths() {
        let path = PathBuf::from(format!(
            "/Users/marc/.gemini/antigravity-cli/brain/{CONV}/.system_generated/logs/transcript.jsonl"
        ));
        assert_eq!(conversation_of(&path).as_deref(), Some(CONV));
        assert!(is_transcript(&path));

        let full = PathBuf::from(format!(
            "/Users/marc/.gemini/antigravity-cli/brain/{CONV}/.system_generated/logs/transcript_full.jsonl"
        ));
        assert_eq!(conversation_of(&full), None);

        let chunk = PathBuf::from(format!(
            "/Users/marc/.gemini/antigravity-cli/brain/{CONV}/.system_generated/logs/chunks/0.jsonl"
        ));
        assert_eq!(conversation_of(&chunk), None);
    }

    #[test]
    fn planner_responses_parse_and_price_gemini_4_models() {
        let lines = [
            r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-22T14:36:05Z","content":"hi"}"#,
            r#"{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-22T14:36:32Z","model":"gemini-4-neon-high","input_tokens":10000,"cache_read_tokens":20000,"output_tokens":500}"#,
            r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-22T14:36:37Z","content":"tool output"}"#,
            r#"{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-22T14:36:40Z","model":"gemini-4-carbon-medium","input_tokens":1000,"cache_read_tokens":0,"output_tokens":100}"#,
            r#"{"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-22T14:36:45Z","model":"gemini-helium-low","input_tokens":1000,"cache_read_tokens":0,"output_tokens":100}"#,
            r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-22T14:36:50Z","model":"gemini-4-hydrogen-xhigh","input_tokens":1000,"cache_read_tokens":0,"output_tokens":100}"#,
            r#"{"step_index":7,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-22T14:36:55Z","model":"claude-opus-5-5-high","input_tokens":1000,"cache_read_tokens":0,"output_tokens":100}"#,
        ]
        .join("\n");

        let pricing = PricingMap::new();
        let parsed = parse_lines(lines.as_bytes(), CONV, "/repo", &pricing);
        assert_eq!(parsed.len(), 5, "only PLANNER_RESPONSE lines count");

        let (_, neon) = &parsed[0];
        assert_eq!(neon.model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(neon.message_id.as_deref(), Some("step-2"));
        assert_eq!(
            (
                neon.input_tokens,
                neon.cache_read_tokens,
                neon.output_tokens
            ),
            (10_000, 20_000, 500)
        );
        assert!(!neon.missing_pricing, "gemini-4-neon is priced");
        // $3/M input, $0.15/M cache read, $15/M output
        let expected_neon = (10_000.0 * 3.0 + 20_000.0 * 0.15 + 500.0 * 15.0) / 1e6;
        assert!(
            (neon.cost - expected_neon).abs() < 1e-12,
            "{} vs {expected_neon}",
            neon.cost
        );

        for (_, rec) in &parsed {
            assert!(!rec.missing_pricing, "{:?} should have pricing", rec.model);
            assert!(rec.cost > 0.0, "{:?} should cost > 0", rec.model);
        }
    }

    #[test]
    fn file_uri_decodes_spaces() {
        assert_eq!(
            file_uri_to_path("file:///Users/marc/My%20Repo").as_deref(),
            Some("/Users/marc/My Repo")
        );
        assert_eq!(file_uri_to_path("https://example.com"), None);
    }

    #[test]
    fn conversation_cwd_reads_metadata_json() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let logs = home.join(format!("brain/{CONV}/.system_generated/logs"));
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::create_dir_all(home.join("cache")).unwrap();
        let transcript = logs.join("transcript.jsonl");
        std::fs::write(&transcript, "").unwrap();
        std::fs::write(
            home.join("cache/conversation_metadata.json"),
            format!(
                r#"{{"conversations":{{"{CONV}":{{"summary":{{"WorkspaceURIs":["file:///Users/marc/dev/statusline"]}}}}}}}}"#
            ),
        )
        .unwrap();
        assert_eq!(
            conversation_cwd(&transcript).as_deref(),
            Some("/Users/marc/dev/statusline")
        );
    }
}
