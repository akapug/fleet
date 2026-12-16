//! `fleet prune` (consolidated into `cv prune`) and `gc.protected_paths` bidirectional fence.
//!
//! Gen3 references: `fleetd/prunefold.py` and `fleetd/gcprotect.py`.

use crate::CommandOutput;
use fleetd_infra::argv::asks_help;
use serde_json::json;
use std::path::{Component, Path, PathBuf};

// ---------------------------------------------------------------------------
// `fleet prune` (`fleetd/prunefold.py`)
// ---------------------------------------------------------------------------

/// Replacement command for the retired `fleet prune` verb.
pub const PRUNE_REPLACEMENT: &str = "cv prune";

/// One-line usage header printed for `--help` / `-h`.
pub const PRUNE_USAGE: &str = "usage: fleet prune    (consolidated; `cv prune <ID>` derives a smaller copy of a session)";

/// Exact consolidation message naming `cv prune` and the flags gen 1's presets expanded to.
pub const PRUNE_TEXT: &str = "fleet prune is consolidated into cv prune, the same verb, with cv's own flags and output: `cv prune <ID>` (--preset lean expands to --drop-thinking, window20k to --window 20000, and --tokens N to --window N), a dry run is cv's --dry-run and the report its --json. Nothing is pruned here and no transcript is read.";

/// Serve `fleet prune`:
/// - `--help` / `-h` (before `--`) -> rc `0` (usage + consolidation text naming `cv prune`)
/// - every other invocation -> rc `2` (refusal text naming `cv prune`), never reading a transcript.
pub fn serve_prune(args: &[&str]) -> CommandOutput {
    if asks_help(args) {
        return CommandOutput::ok(
            format!("{PRUNE_USAGE}\n{PRUNE_TEXT}"),
            json!({"rc": 0, "usage": PRUNE_USAGE, "replacement": PRUNE_REPLACEMENT, "status": "consolidated"}),
        );
    }
    CommandOutput::err(2, PRUNE_TEXT, json!({"rc": 2, "replacement": PRUNE_REPLACEMENT, "status": "consolidated"}))
}

// ---------------------------------------------------------------------------
// `gc.protected_paths` (`fleetd/gcprotect.py`)
// ---------------------------------------------------------------------------

/// Settings key for protected paths that no cleanup may remove.
pub const PROTECTED_PATHS_KEY: &str = "gc.protected_paths";

/// Shipped fail-closed default: a project's pin directory beside the fleet's own data.
/// Never permanently empty: a missing, unreadable, or empty setting falls back here.
pub const DEFAULT_PROTECTED_PATHS: [&str; 1] = ["~/.local/share/gt-keeper-hub"];

/// Expand a leading `~` or `~/` using `HOME`.
pub fn expand_tilde(raw: &str) -> PathBuf { fleetd_infra::fs::configwrite::expand_path(raw, None) }

/// Normalize a path lexically (collapsing `.` and `..` without requiring existence).
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp { Component::CurDir => {} Component::ParentDir => { out.pop(); } other => out.push(other.as_os_str()) }
    }
    out
}

/// Lenient `realpath`: canonicalize the longest existing prefix and append remaining components.
pub fn lenient_realpath(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) { return canon; }
    let normalized = normalize_lexical(path);
    let (mut tail, mut cur) = (Vec::new(), normalized.as_path());
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() { tail.push(name.to_os_string()); }
        if let Ok(mut out) = std::fs::canonicalize(parent) {
            for name in tail.iter().rev() { out.push(name); }
            return out;
        }
        cur = parent;
    }
    normalized
}

/// Resolve `gc.protected_paths` fences (`~` expanded and realpath'd).
/// Fail-closed: `None`, empty slice, or all-blank entries fall back to `DEFAULT_PROTECTED_PATHS`.
pub fn fences(configured: Option<&[String]>) -> Vec<PathBuf> {
    let resolve = |w: &str| lenient_realpath(&expand_tilde(w));
    let out: Vec<PathBuf> = configured.unwrap_or(&[]).iter().map(|w| w.trim()).filter(|w| !w.is_empty()).map(resolve).collect();
    if out.is_empty() { DEFAULT_PROTECTED_PATHS.iter().map(|w| resolve(w)).collect() } else { out }
}

fn overlaps(a: &Path, b: &Path) -> bool { a == b || a.starts_with(b) || b.starts_with(a) }

/// Bidirectional fence check: true when `path` IS a fence, sits UNDER one, or HOLDS one
/// (i.e. a fence sits inside `path`). Empty path is blocked fail-closed.
pub fn is_protected(path: &Path, fences_list: &[PathBuf]) -> bool {
    if path.as_os_str().is_empty() { return true; }
    let (real, lex) = (lenient_realpath(path), normalize_lexical(path));
    fences_list.iter().any(|f| overlaps(&real, f) || overlaps(&lex, f))
}

/// The exact Gen3 refusal line (`PROTECTED <path> (gc.protected_paths)`), or `None` when allowed.
pub fn refusal(path: &Path, configured: Option<&[String]>) -> Option<String> {
    is_protected(path, &fences(configured)).then(|| format!("PROTECTED {} ({PROTECTED_PATHS_KEY})", path.display()))
}

/// Guard a removal/move site: returns `Err("PROTECTED <path> (gc.protected_paths)")` when blocked.
pub fn guard(path: &Path, configured: Option<&[String]>) -> Result<(), String> { refusal(path, configured).map_or(Ok(()), Err) }
