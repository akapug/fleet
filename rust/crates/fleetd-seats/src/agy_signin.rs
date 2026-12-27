//! `agy` (Antigravity CLI) emits no `StopFailure` hook event and runs as `vendor-cli` (no fleet
//! proxy ledger). When Google refuses an `agy` seat's sign-in, `agy` surfaces it either on its
//! pane (OAuth login prompt, `Error: Please sign in ...`, `You are not logged into Antigravity`,
//! or native `UNAUTHENTICATED (code 401)` / `API Error: 401` warning) or when `agy usage --json`
//! / Orca's Antigravity meter fails with a sign-in refusal.
//!
//! This module owns ONE classifier and ONE durable per-seat record (`<global>/.state/agy-sign-in.json`)
//! shared by `seat-health` (`healthtick`), `fleetd-planner` (`agymeter`), and the Agents board
//! (`fleetd-console` `seat_card` / `pages_people_trace`). No login, token, or vault file is ever
//! opened here.

use fleetd_bones::seat_passes::{is_box_edge, strip_ansi};
use fleetd_infra::fs::open_no_follow;
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

/// Durable per-seat refused-sign-in record under `<global>/.state/`.
pub const AGY_SIGNIN_RECORD: &str = "agy-sign-in.json";
/// Record schema version.
pub const AGY_SIGNIN_V: u64 = 1;
/// The board and sensor phrase for a refused `agy` Google sign-in.
pub const NEEDS_SIGNIN: &str = "needs a sign-in";
/// Default byte bound for reading small state JSON documents.
pub const DEFAULT_MAX_BYTES: usize = 1 << 20;

const MAX_WHY_CHARS: usize = 160;
const PANE_WINDOW_LINES: usize = 12;

/// One active refused-sign-in observation for an `agy` seat.
#[derive(Clone, Debug, PartialEq)]
pub struct AgySignInRefusal {
    pub at: f64,
    pub source: String,
    pub why: String,
}

/// Whether `rec` describes an `agy` (Antigravity CLI) seat, by `cli`, recipe program row, or family.
pub fn is_agy_record(rec: &Map<String, Value>) -> bool {
    let word = rec
        .get("cli")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| crate::recipe::program_row(rec).and_then(|f| f.cli))
        .or_else(|| rec.get("family").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()));
    matches!(word, Some("agy" | "gemini-agy"))
}

/// Path to the durable per-seat `agy` sign-in refusal record (`<global>/.state/agy-sign-in.json`).
pub fn agy_signin_path(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join(AGY_SIGNIN_RECORD)
}

/// Collapse whitespace, strip any `http://`/`https://` URLs (so OAuth callback/state URLs are
/// never persisted), and bound length to [`MAX_WHY_CHARS`].
pub fn sanitize_refusal(text: &str) -> String {
    let clean = text
        .split_whitespace()
        .filter(|tok| {
            let low = tok.to_ascii_lowercase();
            !low.starts_with("http://") && !low.starts_with("https://")
        })
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = clean.trim_end_matches(':').trim();
    if trimmed.chars().count() > MAX_WHY_CHARS {
        format!("{}...", trimmed.chars().take(MAX_WHY_CHARS).collect::<String>())
    } else {
        trimmed.to_owned()
    }
}

/// Extract the core refusal clause from a meter or CLI `why` string (e.g. stripping Orca's
/// `"Orca last read it ...; its registered home acct2 did not read (...)"` wrapper).
fn unwrap_meter_why(text: &str) -> &str {
    let inner = if let Some((_, tail)) = text.rsplit_once("did not read (") {
        tail.strip_suffix(')').unwrap_or(tail)
    } else {
        text
    };
    if let Some((_, after_exit)) = inner.split_once(" exited ") {
        if let Some((_, msg)) = after_exit.split_once(": ") {
            let trimmed = msg.trim();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    if let Some(after_orca) = inner.strip_prefix("orca antigravity error:") {
        let trimmed = after_orca.trim();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    inner.trim()
}

/// Classify a CLI or meter error (`agy usage --json` stderr/JSON, Orca `rateLimits.error`, or
/// `.state/agy-usage.json` row `why`) as a refused Google sign-in. Returns a sanitized summary
/// when it is an auth/sign-in refusal, or `None` for non-auth errors (429 quota, 500/503, stale
/// age, timeouts, missing binary).
pub fn agy_login_refusal_text(text: &str) -> Option<String> {
    let unwrapped = unwrap_meter_why(text);
    let l = unwrapped.to_ascii_lowercase();
    if l.is_empty() {
        return None;
    }
    let hit = l.contains("please sign in")
        || l.contains("you are not logged into antigravity")
        || l.contains("authentication required")
        || l.contains("unauthenticated")
        || l.contains("invalid_grant")
        || l.contains("token refresh failed")
        || l.contains("token expired")
        || l.contains("expired token")
        || l.contains("authentication expired")
        || l.contains("sign-in expired")
        || l.contains("not signed in")
        || l.contains("login required")
        || l.contains("login_required")
        || l.contains("authentication failed")
        || l.contains("authentication_failed")
        || l.contains("authentication error")
        || l.contains("authentication_error")
        || l.contains("(http 401)")
        || l.contains("(code 401)")
        || l.contains("http 401")
        || l.contains("status 401")
        || l.contains("error 401")
        || l.contains("401 unauthorized")
        || l.contains("api error: 401");
    if !hit {
        return None;
    }
    let summary = sanitize_refusal(unwrapped);
    if summary.is_empty() {
        Some("sign-in refused by agy".to_owned())
    } else {
        Some(summary)
    }
}

fn trim_warning_prefix(line: &str) -> &str {
    line.trim()
        .trim_start_matches('\u{26a0}')
        .trim_start_matches('\u{fe0f}')
        .trim_start()
}

/// Match a line that starts (after ANSI stripping and [`trim_warning_prefix`], plus an optional
/// `Error:` lead) with one of `agy`'s own sign-in refusal sentences. Mid-line prose quoting these
/// sentences never matches. Shared by [`agy_pane_login_refusal`] and `health::is_login`.
pub(crate) fn agy_signin_line_refusal(line: &str) -> Option<String> {
    let stripped = strip_ansi(line);
    let clean = trim_warning_prefix(&stripped);
    let l = clean.to_ascii_lowercase();
    let body = l.strip_prefix("error:").map(str::trim_start).unwrap_or(&l);
    if body.starts_with("authentication required. please visit the url to log in") {
        return Some("Authentication required. Please visit the URL to log in".to_owned());
    }
    if body == "please sign in to view"
        || body.starts_with("please sign in to view ")
        || body.starts_with("launch the cli without arguments to sign in")
        || body.starts_with("you are not logged into antigravity")
    {
        return Some(sanitize_refusal(clean));
    }
    None
}

/// Whether `row` is `agy`'s own working line (spinner line or `esc to cancel` / `esc to interrupt`
/// working footer), never drawn by a sign-in prompt. `host::agy_at_work` asks the same question of a screen
/// read before it calls a pane busy, so the two never disagree.
pub fn working_line(row: &str) -> bool {
    is_agy_working_line(row)
}

fn is_agy_working_line(row: &str) -> bool {
    let trimmed = row.trim();
    if trimmed.is_empty() {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.starts_with("esc to cancel") || low.contains("esc to interrupt") {
        return true;
    }
    if low.starts_with("working...")
        || low.starts_with("working\u{2026}")
        || low.starts_with("thinking...")
        || low.starts_with("thinking\u{2026}")
        || low.starts_with("running...")
        || low.starts_with("running\u{2026}")
        || low.starts_with("running command...")
        || low.starts_with("running command\u{2026}")
    {
        return true;
    }
    let mut chars = trimmed.chars();
    let Some(first) = chars.next() else { return false };
    if matches!(first, '\u{2800}'..='\u{28ff}' | '\u{2722}' | '\u{2733}' | '\u{2736}' | '\u{273b}' | '\u{273d}') {
        let rest = chars
            .as_str()
            .trim_start_matches(|c: char| c.is_whitespace() || ('\u{2800}'..='\u{28ff}').contains(&c));
        return !rest.is_empty() && rest.len() < chars.as_str().len();
    }
    false
}

/// Whether `below` (the trimmed non-blank rows underneath a candidate sign-in line) shows `agy`'s
/// working line or ordinary composer (`>` prompt, ruled `> draft`, or `? for shortcuts` footer).
/// Genuine `agy` sign-in prompts have neither.
fn has_agy_working_or_composer_below(below: &[String]) -> bool {
    below.iter().enumerate().any(|(i, row)| {
        if is_agy_working_line(row) || row == ">" || row == "\u{276f}" {
            return true;
        }
        if row.to_ascii_lowercase().starts_with("? for shortcuts") {
            return true;
        }
        row.starts_with("> ")
            && ((i > 0 && is_box_edge(&below[i - 1]))
                || below.get(i + 1).is_some_and(|next| is_box_edge(next)))
    })
}

fn is_agy_401_warning(line: &str) -> bool {
    let clean = trim_warning_prefix(line);
    let l = clean.to_ascii_lowercase();
    l.starts_with("api error: 401")
        || l.starts_with("api error: http 401")
        || l.contains("unauthenticated (code 401)")
        || l.contains("unauthenticated (http 401)")
}

/// Inspect the bottom window of an `agy` pane tail for a genuine refused-sign-in screen:
/// 1. `agy`'s OAuth login prompt (`Authentication required. Please visit the URL to log in:` /
///    `Waiting for authentication` + `Or, paste the authorization code here and press Enter:`);
/// 2. `agy`'s CLI unauthenticated stderr (`Error: Please sign in to view ...`,
///    `Launch the CLI without arguments to sign in`, `You are not logged into Antigravity`);
/// 3. `agy`'s native 401 warning (`UNAUTHENTICATED (code 401)`, `UNAUTHENTICATED (HTTP 401)`,
///    `API Error: 401`) on the bottom line or right above the composer.
///
/// Only the bottom 12 non-blank ANSI-stripped lines are inspected; sign-in prompt sentences must
/// start the line (after `trim_warning_prefix`) and have no `agy` working line or ordinary
/// composer below them, so chat or code prose discussing "401" or quoting sign-in text does not
/// trigger false positives.
pub fn agy_pane_login_refusal(tail: &str) -> Option<String> {
    let mut rows: Vec<String> = tail
        .lines()
        .rev()
        .map(strip_ansi)
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .take(PANE_WINDOW_LINES)
        .collect();
    rows.reverse();
    if rows.is_empty() {
        return None;
    }
    for (idx, row) in rows.iter().enumerate().rev() {
        if let Some(why) = agy_signin_line_refusal(row) {
            if !has_agy_working_or_composer_below(&rows[idx + 1..]) {
                return Some(why);
            }
        }
    }
    let paste_at = rows
        .iter()
        .rposition(|r| r.to_ascii_lowercase().contains("paste the authorization code here and press enter"));
    let oauth_at = rows.iter().rposition(|r| {
        let l = r.to_ascii_lowercase();
        l.contains("waiting for authentication") || l.contains("accounts.google.com/o/oauth2")
    });
    if let (Some(p), Some(w)) = (paste_at, oauth_at) {
        if !has_agy_working_or_composer_below(&rows[p.max(w) + 1..]) {
            return Some("Waiting for Google sign-in authorization code".to_owned());
        }
    }
    if let Some(last) = rows.last() {
        if is_agy_401_warning(last) {
            return Some(sanitize_refusal(trim_warning_prefix(last)));
        }
    }
    // Check right above agy's composer (`>` row or its top rule), matching `host::agy_failure_screen`.
    if let Some(composer_at) = rows.iter().rposition(|r| r == ">" || r.starts_with("> ")) {
        let from = composer_at.saturating_sub(5);
        for row in rows[from..composer_at].iter().rev() {
            if is_agy_401_warning(row) {
                return Some(sanitize_refusal(trim_warning_prefix(row)));
            }
        }
    }
    None
}

fn read_json_object_bounded(path: &Path, max_bytes: usize) -> Option<Map<String, Value>> {
    let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return None,
        Err(_) => return None,
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut raw = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut raw).ok()?;
    if raw.len() > max_bytes {
        return None;
    }
    match serde_json::from_slice::<Value>(&raw) {
        Ok(Value::Object(map)) => Some(map),
        _ => None,
    }
}

fn read_stored_refusal(global_dir: &Path, seat: &str, max_bytes: usize) -> Option<AgySignInRefusal> {
    let doc = read_json_object_bounded(&agy_signin_path(global_dir), max_bytes)?;
    let entry = doc.get("seats")?.as_object()?.get(seat)?.as_object()?;
    let at = entry.get("at").and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0)?;
    let why = entry.get("why").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    let source = entry.get("source").and_then(Value::as_str).unwrap_or("agy").to_owned();
    Some(AgySignInRefusal { at, source, why: why.to_owned() })
}

/// Record a refused `agy` Google sign-in for `seat` in `<global>/.state/agy-sign-in.json`.
/// Preserves the original `at` timestamp when the same `(source, why)` already stands so `since`
/// stays anchored across ticks, and skips disk writes when nothing changed.
pub fn record_agy_signin_refusal(
    global_dir: &Path,
    seat: &str,
    at: f64,
    source: &str,
    why: &str,
) -> Result<(), String> {
    if seat.trim().is_empty() || !at.is_finite() || at <= 0.0 {
        return Ok(());
    }
    let clean_why = sanitize_refusal(why);
    if clean_why.is_empty() {
        return Ok(());
    }
    let path = agy_signin_path(global_dir);
    let mut seats = match crate::bodies::read_record(&path) {
        Ok(Some(Value::Object(doc))) => doc
            .get("seats")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        _ => Map::new(),
    };
    let effective_at = match seats.get(seat).and_then(Value::as_object) {
        Some(prev)
            if prev.get("source").and_then(Value::as_str) == Some(source)
                && prev.get("why").and_then(Value::as_str) == Some(clean_why.as_str()) =>
        {
            prev.get("at")
                .and_then(Value::as_f64)
                .filter(|t| t.is_finite() && *t > 0.0 && *t <= at)
                .unwrap_or(at)
        }
        _ => at,
    };
    seats.insert(
        seat.to_owned(),
        json!({"at": effective_at, "source": source, "why": clean_why}),
    );
    crate::bodies::keep_record(&path, &json!({"v": AGY_SIGNIN_V, "seats": seats}))
}

/// Remove `seat` from `<global>/.state/agy-sign-in.json` when its sign-in is no longer refused.
/// Returns `Ok(true)` if an entry was removed, `Ok(false)` when none existed.
pub fn clear_agy_signin_refusal(global_dir: &Path, seat: &str) -> Result<bool, String> {
    let path = agy_signin_path(global_dir);
    let mut seats = match crate::bodies::read_record(&path) {
        Ok(Some(Value::Object(doc))) => doc
            .get("seats")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
        _ => return Ok(false),
    };
    if seats.remove(seat).is_none() {
        return Ok(false);
    }
    crate::bodies::keep_record(&path, &json!({"v": AGY_SIGNIN_V, "seats": seats}))?;
    Ok(true)
}

/// The newest request agy sent its model, as its store `<home>/.gemini/antigravity-cli/conversations/<session>.db` keeps it: the
/// system prompt, with the rules file in it, is whole in that row alone.
pub fn newest_request(store: &Path) -> Result<Vec<u8>, String> {
    use rusqlite::{Connection, OpenFlags};
    Connection::open_with_flags(store, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .and_then(|con| con.query_row("select data from gen_metadata order by idx desc limit 1", [], |row| row.get(0)))
        .map_err(|e| format!("its store did not read ({e})"))
}

fn norm_home(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() { "/".to_owned() } else { trimmed.to_owned() }
}

/// Explicit `HOME=` assigned in `rec["agent_cmd"]`, normalized, or `None` for the ambient home.
pub fn agy_seat_home(rec: &Map<String, Value>) -> Option<String> {
    let cmd = rec.get("agent_cmd").and_then(Value::as_str)?.trim();
    if cmd.is_empty() {
        return None;
    }
    crate::recipe::launch_env(cmd)
        .into_iter()
        .rev()
        .find(|(k, v)| k == "HOME" && !v.trim().is_empty())
        .map(|(_, v)| norm_home(&v))
}

fn agy_account_name_for_home(state_root: &Path, global_dir: &Path, seat_home: &str, max_bytes: usize) -> Option<String> {
    let target = norm_home(seat_home);
    for dir in [state_root, global_dir] {
        let Some(doc) = read_json_object_bounded(&dir.join("settings.json"), max_bytes) else { continue };
        let Some(words) = doc.get("autoswitch.agy_accounts").and_then(Value::as_array) else { continue };
        for word in words.iter().filter_map(Value::as_str) {
            let Some((name, rest)) = word.split_once('=') else { continue };
            let name = name.trim();
            if name.is_empty() { continue; }
            let Ok(parts) = crate::recipe::split_words(rest) else { continue };
            for part in parts {
                if let Some(("HOME", val)) = part.split_once('=') {
                    let expanded = if let Some(tail) = val.strip_prefix("~/") {
                        std::env::var_os("HOME")
                            .map(|h| PathBuf::from(h).join(tail).display().to_string())
                            .unwrap_or_else(|| val.to_owned())
                    } else {
                        val.to_owned()
                    };
                    if norm_home(&expanded) == target {
                        return Some(name.to_owned());
                    }
                }
            }
        }
    }
    Path::new(&target)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
}

enum MeterCheck {
    None,
    Refused(AgySignInRefusal),
    Healthy(f64),
}

fn check_agy_usage_record(
    state_root: &Path,
    global_dir: &Path,
    rec: &Map<String, Value>,
    max_bytes: usize,
) -> MeterCheck {
    let doc = read_json_object_bounded(&state_root.join(".state/agy-usage.json"), max_bytes)
        .or_else(|| {
            (global_dir != state_root)
                .then(|| read_json_object_bounded(&global_dir.join(".state/agy-usage.json"), max_bytes))
                .flatten()
        });
    let Some(doc) = doc else { return MeterCheck::None };
    let doc_at = doc.get("at").and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0);
    let Some(rows) = doc.get("accounts").and_then(Value::as_array) else { return MeterCheck::None };

    let matched = match agy_seat_home(rec) {
        None => {
            let active_id = doc.get("active_account_id").and_then(Value::as_str).filter(|s| !s.is_empty());
            active_id
                .and_then(|id| rows.iter().find(|r| r.get("account_id").and_then(Value::as_str) == Some(id)))
                .or_else(|| {
                    let mut amb = rows.iter().filter(|r| r.get("ambient").and_then(Value::as_bool) == Some(true));
                    let first = amb.next()?;
                    amb.next().is_none().then_some(first)
                })
        }
        Some(home) => {
            let name = agy_account_name_for_home(state_root, global_dir, &home, max_bytes);
            name.as_deref().and_then(|acct| {
                rows.iter()
                    .find(|r| r.get("name").and_then(Value::as_str) == Some(acct))
                    .or_else(|| {
                        let needle = format!("its registered home {acct} did not read");
                        rows.iter().find(|r| {
                            r.get("why").and_then(Value::as_str).is_some_and(|w| w.contains(&needle))
                        })
                    })
            })
        }
    };
    let Some(row) = matched else { return MeterCheck::None };
    let read_at = row
        .get("read_at")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0)
        .or(doc_at);
    let Some(at) = read_at else { return MeterCheck::None };
    if let Some(why) = row.get("why").and_then(Value::as_str).filter(|w| !w.trim().is_empty()) {
        if let Some(clean) = agy_login_refusal_text(why) {
            // An Orca row with a stale `read_at` that failed a live home re-read at `doc_at` was refused at `doc_at`.
            let refused_at = doc_at.map_or(at, |d| d.max(at));
            return MeterCheck::Refused(AgySignInRefusal {
                at: refused_at,
                source: "agy-usage".to_owned(),
                why: clean,
            });
        }
        return MeterCheck::None;
    }
    if row
        .get("remaining")
        .and_then(Value::as_f64)
        .is_some_and(|f| f.is_finite() && (0.0..=1.0).contains(&f))
    {
        return MeterCheck::Healthy(at);
    }
    MeterCheck::None
}

fn recovery_epoch(global_dir: &Path, seat: &str, rec: &Map<String, Value>, max_bytes: usize) -> Option<f64> {
    let mut newest: Option<f64> = rec
        .get("started_at")
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0);
    if let Some(session) = rec.get("session").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        let path = crate::gather::counters_path(global_dir, session);
        if let Some(counters) = read_json_object_bounded(&path, max_bytes) {
            if !crate::pytext::py_truthy(counters.get("turn-ended-error")) {
                if let Some(ended) = counters
                    .get("turn-ended-at")
                    .and_then(Value::as_f64)
                    .filter(|t| t.is_finite() && *t > 0.0)
                {
                    newest = Some(newest.map_or(ended, |p| p.max(ended)));
                }
            }
        }
    }
    if let Some(doc) = read_json_object_bounded(&global_dir.join(".state/autoswitch.json"), max_bytes) {
        if let Some(sw) = doc
            .get("agy")
            .and_then(|a| a.get(seat))
            .and_then(|e| e.get("at"))
            .and_then(Value::as_f64)
            .filter(|t| t.is_finite() && *t > 0.0)
        {
            newest = Some(newest.map_or(sw, |p| p.max(sw)));
        }
    }
    newest
}

/// THE ONE READER of an `agy` seat's active Google sign-in refusal, shared by `seat-health`
/// (`healthtick`), `seat_card` (the red `cred_home` dot), and the Agents board.
///
/// Combines the durable per-seat record (`<global>/.state/agy-sign-in.json`) with the seat's
/// matching row in `<state_root>/.state/agy-usage.json`, and clears any refusal superseded by a
/// newer successful `agy-usage` read, finished turn (`turn-ended-at`), seat relaunch
/// (`started_at`), or account switch (`autoswitch.json` `agy.<seat>.at`). Opens no login file.
pub fn active_agy_signin_refusal(
    state_root: &Path,
    global_dir: &Path,
    seat: &str,
    rec: &Map<String, Value>,
    max_bytes: usize,
) -> Option<AgySignInRefusal> {
    if !is_agy_record(rec) {
        return None;
    }
    let stored = read_stored_refusal(global_dir, seat, max_bytes);
    let meter = check_agy_usage_record(state_root, global_dir, rec, max_bytes);
    let candidate = match (stored, meter) {
        (Some(s), MeterCheck::Healthy(ok_at)) if ok_at > s.at => return None,
        (Some(s), MeterCheck::Refused(m)) => if m.at >= s.at { m } else { s },
        (Some(s), _) => s,
        (None, MeterCheck::Refused(m)) => m,
        (None, _) => return None,
    };
    if recovery_epoch(global_dir, seat, rec, max_bytes).is_some_and(|ok| ok > candidate.at) {
        return None;
    }
    Some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("g5-agy-signin-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    // danger: login: without real agy CLI/pane refusal classification, a refused Google sign-in stays silent or leaks OAuth URLs.
    #[test]
    fn classifies_real_agy_refusal_outputs_and_ignores_non_auth_errors() {
        // Real `agy 1.6.4 usage --json` stderr on an unauthenticated home.
        let usage = "agy usage --json exited 1: Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.";
        let got = agy_login_refusal_text(usage).expect("usage refusal");
        assert!(got.contains("Please sign in to view account usage"), "{got}");

        // Real Orca reread_old wrapped error.
        let wrapped = "Orca last read it 2.0h ago; Orca does not re-read an inactive Antigravity account; its registered home acct2 did not read (agy usage --json exited 1: Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.)";
        let got_w = agy_login_refusal_text(wrapped).expect("wrapped refusal");
        assert!(got_w.starts_with("Error: Please sign in to view account usage"), "{got_w}");

        // Real `agy -p` OAuth prompt strips OAuth URL/query params.
        let pane_oauth = "Authentication required. Please visit the URL to log in:\n  https://accounts.google.com/o/oauth2/auth?client_id=secret&state=xyz\n\nWaiting for authentication (timeout 60s)...\nOr, paste the authorization code here and press Enter:\n";
        let got_p = agy_pane_login_refusal(pane_oauth).expect("oauth pane refusal");
        assert!(!got_p.contains("https://") && !got_p.contains("state=xyz"), "URL must be stripped: {got_p}");

        // Native 401 warning above idle agy composer.
        let pane_401 = "⚠ UNAUTHENTICATED (code 401): Request had invalid authentication credentials.\n────────────────────────────────\n> \n────────────────────────────────\n? for shortcuts\n";
        let got_401 = agy_pane_login_refusal(pane_401).expect("401 above composer");
        assert!(got_401.contains("UNAUTHENTICATED (code 401)"), "{got_401}");

        // Non-auth errors must NOT classify as sign-in refusals.
        for benign in [
            "RESOURCE_EXHAUSTED (HTTP 429)",
            "agy usage --json exited 1",
            "agy usage --json passed its 60s bound",
            "Orca last read it 2.0h ago; Orca does not re-read an inactive Antigravity account",
            "INTERNAL (HTTP 500)",
        ] {
            assert!(agy_login_refusal_text(benign).is_none(), "must not trigger on {benign:?}");
        }
        let chat_prose = "Let's check why HTTP 401 happened in the proxy test.\n────────────────────────────────\n> \n────────────────────────────────\n? for shortcuts\n";
        assert!(agy_pane_login_refusal(chat_prose).is_none(), "chat prose mentioning 401 must not trigger");
    }

    // danger: login: quoting agy's sign-in sentences in agent prose or above a live working line / composer must never flip a seat red.
    #[test]
    fn agy_pane_login_refusal_requires_line_start_and_no_working_line_or_composer_below() {
        const IDLE_COMPOSER: &str = "────────────────────────────────\n> \n────────────────────────────────\n? for shortcuts\n";
        const TYPED_COMPOSER: &str = "────────────────────────────────\n> check the next row\n────────────────────────────────\n? for shortcuts\n";
        const WORKING_SCREEN: &str = "⣻ Running command... 2s\n────────────────────────────────\n> \n────────────────────────────────\nesc to cancel     Gemini Neon · high · 1 task(s) · /tasks\n";

        // Mid-line prose quoting any of the sign-in sentences must NOT trigger (above composer OR bare).
        for prose in [
            "I cured the case where agy says: You are not logged into Antigravity",
            "Handled: Authentication required. Please visit the URL to log in",
            "Note: Launch the CLI without arguments to sign in is printed on stderr",
            "When agy says Error: Please sign in to view account usage, mark red",
        ] {
            let above_composer = format!("{prose}\n{IDLE_COMPOSER}");
            assert!(
                agy_pane_login_refusal(&above_composer).is_none(),
                "mid-line prose above composer must not trigger: {prose:?}"
            );
            assert!(
                agy_pane_login_refusal(prose).is_none(),
                "bare mid-line prose must not trigger: {prose:?}"
            );
        }

        // Even a line STARTING with a sign-in sentence (or OAuth wait+paste) must NOT trigger when agy's
        // working line or an ordinary composer sits below it (the real sign-in prompt has neither).
        for quoted_start in [
            "You are not logged into Antigravity.",
            "⚠ You are not logged into Antigravity.",
            "Authentication required. Please visit the URL to log in:",
            "Launch the CLI without arguments to sign in.",
            "Error: Please sign in to view account usage.",
            "Waiting for authentication (timeout 60s)...\nOr, paste the authorization code here and press Enter:",
        ] {
            for (label, below) in [
                ("idle composer", IDLE_COMPOSER),
                ("typed composer", TYPED_COMPOSER),
                ("bare prompt", "> \n"),
                ("working screen", WORKING_SCREEN),
                ("spinner line", "⠋ Thinking... 5s\n"),
                ("working footer", "esc to cancel     Gemini Neon · high\n"),
            ] {
                let tail = format!("{quoted_start}\n{below}");
                assert!(
                    agy_pane_login_refusal(&tail).is_none(),
                    "{label} below {quoted_start:?} must not trigger"
                );
            }
        }

        // Genuine sign-in prompts (line starts with the sentence after trim_warning_prefix, with no
        // working line or ordinary composer below it) still trigger cleanly.
        for genuine in [
            "Authentication required. Please visit the URL to log in:\n  https://accounts.google.com/o/oauth2/auth?state=xyz\n\nWaiting for authentication (timeout 60s)...\nOr, paste the authorization code here and press Enter:\n",
            "⚠ Authentication required. Please visit the URL to log in:\n",
            "You are not logged into Antigravity.\n",
            "⚠ You are not logged into Antigravity.\n",
            "Launch the CLI without arguments to sign in.\n",
            "⚠ Launch the CLI without arguments to sign in.\n",
            "Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.\n",
            "You are not logged into Antigravity.\nLaunch the CLI without arguments to sign in.\nuser@host:~$\n",
            "Waiting for authentication (timeout 60s)...\nOr, paste the authorization code here and press Enter:\n",
        ] {
            assert!(
                agy_pane_login_refusal(genuine).is_some(),
                "genuine agy sign-in prompt must trigger: {genuine:?}"
            );
        }
    }

    // danger: login: without durable refusal matching and turn/switch recovery, a refused agy seat never shows red or stays stuck red after sign-in.
    #[test]
    fn durable_record_and_agy_usage_match_seat_and_clear_on_recovery() {
        let root = tmp("lifecycle");
        let rec: Map<String, Value> = json!({
            "seat": "seat-agy",
            "harness": "vendor-cli",
            "family": "gemini-agy",
            "agent_cmd": "env HOME=/h/agy-homes/acct2 /opt/bin/agy --dangerously-skip-permissions",
            "session": "sess-1",
            "started_at": 1000.0
        }).as_object().cloned().unwrap();

        // 1. agy-usage.json refusal on acct2 surfaces immediately for seat-agy.
        fs::create_dir_all(root.join(".state")).unwrap();
        fs::write(root.join(".state/agy-usage.json"), json!({
            "v": 1, "at": 1200.0, "bucket": "gemini-weekly", "source": "orca", "active_account_id": "id-1",
            "accounts": [
                {"name": "acct1", "account_id": "id-1", "ambient": true, "remaining": 0.5, "read_at": 1200.0, "why": null},
                {"name": "acct2", "account_id": "id-2", "ambient": false, "read_at": 1100.0, "why": "Orca last read it 2.0h ago; its registered home acct2 did not read (agy usage --json exited 1: Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.)"}
            ]
        }).to_string()).unwrap();

        let r = active_agy_signin_refusal(&root, &root, "seat-agy", &rec, DEFAULT_MAX_BYTES).expect("acct2 refusal");
        assert_eq!(r.at, 1200.0);
        assert!(r.why.contains("Please sign in to view account usage"), "{r:?}");

        // Ambient seat (acct1) is NOT affected by acct2's refusal.
        let amb_rec: Map<String, Value> = json!({
            "seat": "seat-ambient", "harness": "vendor-cli", "family": "gemini-agy",
            "agent_cmd": "/opt/bin/agy --dangerously-skip-permissions", "started_at": 1000.0
        }).as_object().cloned().unwrap();
        assert!(active_agy_signin_refusal(&root, &root, "seat-ambient", &amb_rec, DEFAULT_MAX_BYTES).is_none());

        // 2. Recording in agy-sign-in.json persists and preserves `at` on repeat writes.
        record_agy_signin_refusal(&root, "seat-agy", 1210.0, "pane", "Authentication required").unwrap();
        record_agy_signin_refusal(&root, "seat-agy", 1270.0, "pane", "Authentication required").unwrap();
        let stored = read_stored_refusal(&root, "seat-agy", DEFAULT_MAX_BYTES).expect("stored");
        assert_eq!(stored.at, 1210.0, "repeat pane refusal must preserve original since");

        // 3. A finished turn after refusal clears it.
        let counters = crate::gather::counters_path(&root, "sess-1");
        fs::create_dir_all(counters.parent().unwrap()).unwrap();
        fs::write(&counters, json!({"turn-ended-at": 1300.0}).to_string()).unwrap();
        assert!(active_agy_signin_refusal(&root, &root, "seat-agy", &rec, DEFAULT_MAX_BYTES).is_none());

        // 4. Clearing removes entry from agy-sign-in.json.
        assert!(clear_agy_signin_refusal(&root, "seat-agy").unwrap());
        assert!(!clear_agy_signin_refusal(&root, "seat-agy").unwrap());
        let _ = fs::remove_dir_all(&root);
    }
}
