#![forbid(unsafe_code)]
#![expect(clippy::print_stdout, reason = "the status line is what this prints")]
use statusline::context::capture_context;
use statusline::gh;
use statusline::git::current_branch;
use statusline::limits::capture_rate_limits;
use statusline::render::{RenderInputs, RenderOptions, render};
use statusline::settings::resolve_auto_compact_window;
use statusline::state::{bump_session_state, default_state_dir, read_session_state};
use statusline::types::{HookPayload, StatusPayload};
use std::io::Read;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    if run().is_err() {
        // A broken statusline must never spam the UI with stack traces.
        println!("statusline error");
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--gh-refresh") {
        // Detached child spawned by a render while no tray is asking GitHub;
        // see `gh::sync`. Only this process uses `gh`'s token.
        if let (Some(dir), Some(branch), Some(claim)) = (
            args.get(2),
            args.get(3),
            args.get(4).and_then(|c| c.parse().ok()),
        ) {
            gh::api::use_token_source(gh_cli_token);
            gh::run_refresh(dir, branch, gh::store::Claim(claim), now_ms());
        }
        return Ok(());
    }

    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let now_ms = now_ms();

    if std::env::args().any(|arg| arg == "--hook") {
        if let Ok(hook) = serde_json::from_str::<HookPayload>(&raw) {
            if let Some(session_id) = hook.effective_session_id() {
                bump_session_state(
                    &default_state_dir(),
                    session_id,
                    hook.effective_tool_name(),
                    now_ms,
                );
            }
            if hook.is_agy() {
                // Antigravity parses PostToolUse stdout strictly as protojson.
                println!("{{}}");
            }
        }
        return Ok(()); // Claude Code hooks must stay silent
    }

    let payload: StatusPayload = serde_json::from_str(&raw).unwrap_or_default();
    let dir = payload
        .workspace
        .as_ref()
        .and_then(|w| w.current_dir.clone())
        .or_else(|| payload.cwd.clone());
    let columns: Option<usize> = std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse().ok())
        .filter(|&c| c > 0)
        .or_else(|| payload.terminal_width.filter(|&w| w > 0));

    let session_state = payload
        .effective_session_id()
        .and_then(|id| read_session_state(&default_state_dir(), id));
    // The repository's own HEAD first: the payload's worktree branch is the one
    // the worktree was made on, which a `git switch` inside it leaves behind.
    let branch = current_branch(dir.as_deref())
        .or_else(|| payload.worktree.as_ref().and_then(|w| w.branch.clone()));
    let project_dir = payload
        .workspace
        .as_ref()
        .and_then(|w| w.project_dir.clone())
        .or_else(|| dir.clone());
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    let auto_compact_window = if payload.is_agy() {
        None
    } else {
        resolve_auto_compact_window(project_dir.as_deref(), &home)
    };

    let gh = match (dir.as_deref(), branch.as_deref()) {
        (Some(dir), Some(branch)) => gh::load_and_refresh(dir, branch, now_ms),
        _ => None,
    };

    let agent_name = if payload.is_agy() {
        payload
            .agent
            .as_ref()
            .and_then(|agent| agent.name.clone())
            .filter(|name| !name.is_empty())
    } else {
        payload
            .effective_session_id()
            .and_then(|id| statusline::agent::session_name(&home, id))
    };

    let options = RenderOptions {
        hidden: flag(&args, "--hide")
            .map(|names| names.split(',').map(|s| s.trim().to_string()).collect())
            .unwrap_or_default(),
        user: std::env::var("USER").ok(),
        linear_workspace: flag(&args, "--linear-workspace").map(String::from),
    };

    let inputs = RenderInputs {
        now_ms,
        session_state,
        branch,
        auto_compact_window,
        gh,
        agent_name,
        options,
    };
    println!("{}", render(&payload, &inputs, columns));

    // Last, and after the line has been printed: the tray's rate-limit capture
    // is a side effect of the status line running, never a precondition of it
    // printing. `println!` writes through a `LineWriter`, so the line is
    // already flushed by the time this touches the filesystem, and everything
    // in `capture_rate_limits` is best-effort and silent (see its module docs).
    // Not reached on the `--hook` path above, which returns early and must
    // stay silent -- and which is handed a different payload anyway.
    capture_rate_limits(&sl_core::paths::cache_dir(), &raw, now_ms);
    // And each session's context use, for the ring on its row in the tray.
    capture_context(
        &sl_core::paths::cache_dir(),
        &payload,
        auto_compact_window,
        now_ms,
    );
    Ok(())
}

/// `gh auth token`, for when no tray is asking GitHub: the status line never
/// reads the tray's own token, which is the tray's alone.
///
/// # Errors
///
/// `gh` not installed or not signed in: the status line then asks nothing,
/// and notes why in the store.
fn gh_cli_token() -> Result<Option<String>, String> {
    let mut command = std::process::Command::new("gh");
    command
        .args(["auth", "token", "--hostname", "github.com"])
        .env("PATH", statusline::process::tool_path());
    match statusline::process::run(command, std::time::Duration::from_secs(5)) {
        Ok(ran) if ran.success => Ok(Some(ran.stdout.trim().to_owned()).filter(|t| !t.is_empty())),
        Ok(ran) => Err(format!("gh auth token: {}", ran.stderr.trim())),
        Err(error) => Err(format!("cannot run gh: {error:?}")),
    }
}

/// The value after `name`: `--hide cache,api` gives `cache,api`.
fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].as_str())
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}
