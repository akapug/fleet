//! THE CLASS: work that goes live is never told to the person who did it. Of 284 rows live in seven days, 38 were ever
//! shown working (13 percent), 163 closed without ever being shown. The LIVE row of a sibling project names shas already and
//! the row clock knows which commits are live (measured by admin: `[live ...]`); this pass composes those readers onto a
//! keyed direct message per author, never one per row.
//!
//!   tick `liveseen`  every `tasks.liveseen.look_s`: duty 8's task rows (the union the other residents read), the estate's
//!   live release commit (`live_release_commit`), and for each open row filed within
//!   `tasks.liveseen.horizon_hours` whose own record carries a measured trunk commit (`observed`, the
//!   land meter's `trunk_cites` observation) an ancestry check against that release (revlist_cache
//!   `is_ancestor`, the one `landed_marks` reads). Each row whose commit is live belongs to its author:
//!   grouped by author, ONE keyed message per author per live version lists every row now live and the
//!   form of the answer (`fab task comment ROW "SEEN: what I did, what came back"`); a row its author has
//!   already SEEN with proof is named with its close command; rows that wait on purpose (a stand-down
//!   hold) are left alone. An answer is read by how the comment BEGINS: "SEEN:" (or "SEEN" and a time or a
//!   word) is seen, "NOT SEEN" is its own answer and its missing part is quoted on the row's line.
//!
//! The reader that decides a commit is live is the one every `[live ...]` mark reads (`landed_marks`), and it is
//! unchanged: a commit git cannot read against the release is never called live.
//!
//! ONCE: a row is asked once for its sha; a new live release alone asks nothing again. A row nobody answered gets one
//! reminder at a later version, then quiet; a newer sha on the row asks again. What was asked is kept in
//! `.state/liveseen/told.json`, since each release restarts the process. The message's key is the author and the live
//! version (`bones/liveseen/<author>@<live>`).
//!
//! OFF: `tasks.liveseen.enabled` false (the rollback).

use super::{mount_row_watch, row_ended, stamp_minute, tell_once, values, Rows, Tell};
use crate::actuator;
use fleetd_bones::clock::Outcome;
use fleetd_bones::Bones;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

pub const TICK: &str = "timer:kernel:tick:liveseen";
pub const ENABLED: &str = "tasks.liveseen.enabled";
pub const LOOK_S: &str = "tasks.liveseen.look_s";
pub const LOOK_S_DEFAULT: f64 = 300.0;
pub const HORIZON_H: &str = "tasks.liveseen.horizon_hours";
pub const HORIZON_H_DEFAULT: f64 = 168.0;
pub const GIT_MAX: &str = "tasks.liveseen.git_max";
pub const GIT_MAX_DEFAULT: f64 = 5000.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Knobs {
    pub enabled: bool,
    pub look_s: f64,
    /// Hours after its filing a live row is still shown; an older row has had its time and is never shown.
    pub horizon_s: f64,
    pub git_max: usize,
}

impl Knobs {
    pub fn of(v: &Map<String, Value>) -> Self {
        use crate::settings::{number, switch};
        let num = |k: &str, d: f64| number(v, k, d, 0.0, 1_000_000.0).unwrap_or(d);
        Self {
            enabled: switch(v, ENABLED, true).unwrap_or(true),
            look_s: num(LOOK_S, LOOK_S_DEFAULT).max(1.0),
            horizon_s: num(HORIZON_H, HORIZON_H_DEFAULT).max(0.0) * 3600.0,
            git_max: num(GIT_MAX, GIT_MAX_DEFAULT).max(1.0) as usize,
        }
    }
}

pub struct Binds {
    pub rows: Rows,
    pub tell: Tell,
}

/// One live row owed a word, and whether its author has already SEEN it.
#[derive(Clone, Debug, PartialEq)]
pub struct Live {
    pub id: String,
    pub author: String,
    pub title: String,
    pub sha: String,
    /// The author's latest answer on the row.
    pub answer: Answer,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    None,
    /// The row is offered for its close.
    Seen,
    /// What the author found missing, one line.
    NotSeen(String),
}

/// The trunk commit an open row's own record names (the land meter's `measured` observation) and the checkout holding it.
/// The one `landed_marks` reads (verbs.rs `trunk_commit`), reimplemented here so the resident does not reach into verbs.
fn trunk_commit(row: &Map<String, Value>) -> Option<(&str, &str)> {
    let observed = row.get("observed").and_then(Value::as_object)?;
    if observed.get("rank").and_then(Value::as_str).unwrap_or("") != "measured" {
        return None;
    }
    let commit = observed.get("commit").and_then(Value::as_object)?;
    let sha = commit.get("sha").and_then(Value::as_str).unwrap_or("").trim();
    fleetd_seats::record::is_release_commit(sha).then(|| (commit.get("repo").and_then(Value::as_str).unwrap_or(""), sha))
}

/// The author a live row belongs to: its owner, or "" when nobody owns it.
fn author(row: &Map<String, Value>) -> String {
    row.get("owner").and_then(Value::as_str).map(str::trim).unwrap_or("").to_owned()
}

/// Words that mark a live command run (git alone is NOT live proof; `fab` excludes `fab task close|comment|show`).
const COMMAND_WORDS: [&str; 5] = ["fleet", "fleetc", "curl", "cargo", "python3"];
/// The act phrases that mark something typed or run without a command word.
const ACT_PHRASES: [&str; 3] = ["i ran", "i pressed", "i opened"];
/// The answer markers that say what came back after an act.
const ANSWER_MARKERS: [&str; 4] = ["said", "answered", "printed", "came back"];
const DOOR_REFUSAL_PHRASES: [&str; 4] = [
    "not closed, missing:",
    "missing: a seen",
    "written since that version went live",
    "stored, but it does not count yet",
];
/// Trivial status-only words that prove no observed output on their own (in quotes or after `->`).
const TRIVIAL_STATUS_WORDS: [&str; 39] = [
    "live", "done", "ok", "okay", "pass", "passed", "passing", "met", "green", "verified",
    "confirmed", "fixed", "works", "working", "good", "fine", "yes", "true", "complete",
    "completed", "finished", "resolved", "closed", "ready", "shipped", "landed", "criterion",
    "criteria", "seen", "check", "checked", "tested", "all", "is", "it", "now", "on", "in", "the",
];

fn is_bare_hex_sha(s: &str) -> bool {
    let t = s.trim();
    let t = t.strip_prefix("commit:").unwrap_or(t);
    (7..=40).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_trivial_status(span: &str) -> bool {
    let low = span.to_lowercase();
    let mut words = low
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .peekable();
    if words.peek().is_none() {
        return true;
    }
    words.all(|w| TRIVIAL_STATUS_WORDS.contains(&w) || is_bare_hex_sha(w))
}

fn word_runs(low: &str) -> Vec<&str> {
    let bytes = low.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < bytes.len() {
        if !bytes[start].is_ascii_alphanumeric() && bytes[start] != b'_' {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        out.push(&low[start..end]);
        start = end;
    }
    out
}

/// Whether `words` begins with a non-live act: `git ...` (being on main is not being seen live) or a task
/// bookkeeping verb on a row (`fab task close|comment|show`, `task close|comment|show`).
fn is_disallowed_act(words: &[&str]) -> bool {
    matches!(
        words,
        ["git", ..]
            | ["fab", "task", "close" | "comment" | "show", ..]
            | ["task", "close" | "comment" | "show", ..]
    )
}

/// Whether a word-run of `low` is one of `words`, matched whole (not inside a longer word).
fn has_word_run(low: &str, words: &[&str]) -> bool {
    word_runs(low).into_iter().any(|run| words.contains(&run))
}

/// Whether `low` names a live command (excluding `git` alone and `fab task close|comment|show`).
fn has_command_word(low: &str) -> bool {
    let runs = word_runs(low);
    for (i, &run) in runs.iter().enumerate() {
        if COMMAND_WORDS.contains(&run) {
            return true;
        }
        if run == "fab" && !is_disallowed_act(&runs[i..]) {
            return true;
        }
    }
    false
}

/// Whether `low` carries an act phrase (`i ran`, `i pressed`, `i opened`) NOT immediately followed by a disallowed
/// non-live act (`git ...`, `fab task close|comment|show`, `task close|comment|show`).
fn has_act_phrase(low: &str) -> bool {
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = low.as_bytes();
    for phrase in ACT_PHRASES {
        let mut from = 0usize;
        while let Some(rel) = low[from..].find(phrase) {
            let at = from + rel;
            let end = at + phrase.len();
            from = end;
            let left_ok = at == 0 || !is_word(bytes[at - 1]);
            let right_ok = end == bytes.len() || !is_word(bytes[end]);
            if !left_ok || !right_ok {
                continue;
            }
            let tail = word_runs(&low[end..]);
            if !is_disallowed_act(&tail) {
                return true;
            }
        }
    }
    false
}

/// Whether `low` carries one of `phrases`, case-insensitively.
fn has_phrase(low: &str, phrases: &[&str]) -> bool {
    phrases.iter().any(|p| low.contains(p))
}

/// Whether `text` holds a backtick span naming a live command or artifact (never a bare hex SHA, status word,
/// `git ...` command, or `fab task close|comment|show`).
fn has_backtick_span(text: &str) -> bool {
    let parts: Vec<&str> = text.split('`').collect();
    // Odd-indexed interior parts are the spans between matched backtick pairs.
    parts.len() >= 3
        && parts.iter().enumerate().any(|(i, part)| {
            if i % 2 != 1 || i + 1 >= parts.len() {
                return false;
            }
            let t = part.trim();
            if t.is_empty() || is_bare_hex_sha(t) || is_trivial_status(t) {
                return false;
            }
            let low = t.to_lowercase();
            !is_disallowed_act(&word_runs(&low))
        })
}

/// Whether `text` holds a quoted span (`"..."`) of at least three characters carrying non-trivial observed output.
fn has_quoted_span(text: &str) -> bool {
    let parts: Vec<&str> = text.split('"').collect();
    // Odd-indexed interior parts are the quoted spans. An apostrophe is not a quote ("the row's seat's").
    parts.len() >= 3
        && parts.iter().enumerate().any(|(i, part)| {
            if i % 2 != 1 || i + 1 >= parts.len() {
                return false;
            }
            let t = part.trim();
            t.chars().count() >= 3 && !is_trivial_status(t)
        })
}

/// Whether `text` reports concrete output after `->` (never empty or status-only boilerplate like `-> criterion met`).
fn has_arrow_output(text: &str) -> bool {
    text.split("->").skip(1).any(|after| {
        let tail = after.lines().next().unwrap_or("").trim();
        !tail.is_empty() && !is_trivial_status(tail)
    })
}

/// Whether `text` names a runtime log/data artifact (`.jsonl`, `.json`, `.log`, `.txt`, `job_<hex>`) or an inspected
/// record paired with non-trivial quoted content. Source files (`.rs`, `.go`, etc. from `git grep`) do not count.
fn has_inspected_record(text: &str, low: &str) -> bool {
    const RUNTIME_EXTS: [&str; 4] = ["jsonl", "json", "log", "txt"];
    let bytes = low.as_bytes();
    let mut start = 0usize;
    while start < bytes.len() {
        if !bytes[start].is_ascii_alphanumeric() && bytes[start] != b'_' {
            start += 1;
            continue;
        }
        let mut end = start;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        let run = &low[start..end];
        if run.split("job_").skip(1).any(|t| t.bytes().take_while(|b| b.is_ascii_hexdigit()).count() >= 6) {
            return true;
        }
        if RUNTIME_EXTS.contains(&run)
            && start >= 2
            && bytes[start - 1] == b'.'
            && (bytes[start - 2].is_ascii_alphanumeric() || matches!(bytes[start - 2], b'_' | b'-' | b'.'))
        {
            return true;
        }
        start = end;
    }
    has_quoted_span(text) && has_word_run(low, &["record", "transcript", "logfile", "jsonl"])
}

pub fn seen_with_proof(text: &str) -> bool {
    let low = text.to_lowercase();
    if has_phrase(&low, &DOOR_REFUSAL_PHRASES) {
        return false;
    }
    let act = has_backtick_span(text)
        || has_command_word(&low)
        || has_act_phrase(&low)
        || has_inspected_record(text, &low);
    if !act {
        return false;
    }
    has_quoted_span(text) || has_arrow_output(text) || has_phrase(&low, &ANSWER_MARKERS)
}

/// Whether `text` begins as a SEEN and names no proof: stored, and counted as no answer.
pub(crate) fn bare_seen(text: &str) -> bool {
    answer_of(text) == Some(Answer::Seen) && !seen_with_proof(text)
}

fn proved_answer(text: &str) -> Option<Answer> {
    if bare_seen(text) { None } else { answer_of(text) }
}

/// Anybody's latest answer on the row written after `since`: who and when, when it is a SEEN with proof.
pub(crate) fn seen_since(row: &Map<String, Value>, since: f64) -> Option<(String, f64)> {
    let comments = row.get("comments").and_then(Value::as_array)?;
    let (answer, c) = comments.iter().rev().find_map(|c| Some((proved_answer(c.get("text")?.as_str()?)?, c)))?;
    let at = c.get("at").and_then(Value::as_f64)?;
    let by = c.get("by").and_then(Value::as_str).unwrap_or("").to_owned();
    (answer == Answer::Seen && at > since).then_some((by, at))
}

/// The row owner's latest proved SEEN comment written after `since` (and not older than the row), unless superseded
/// by a later NOT SEEN from anyone. Used by `verbs/close.rs` for owner self-close of `met-by chat:ROW`.
pub(crate) fn owner_seen_since(
    row: &Map<String, Value>,
    owner: &str,
    since: f64,
    aliases: &BTreeMap<String, String>,
) -> Option<(String, f64)> {
    let comments = row.get("comments").and_then(Value::as_array)?;
    if let Some((Answer::NotSeen(_), c)) = comments.iter().rev().find_map(|c| Some((proved_answer(c.get("text")?.as_str()?)?, c))) {
        if c.get("at").and_then(Value::as_f64).is_some_and(|at| at > since) {
            return None;
        }
    }
    let created_floor = row
        .get("created")
        .and_then(|v| v.as_f64().or_else(|| crate::clock::parse_stamp(v.as_str()?)))
        .filter(|t| t.is_finite() && *t > 0.0)
        .map_or(0.0, f64::floor);
    let (answer, c) = comments.iter().rev().find_map(|c| {
        let by = c.get("by").and_then(Value::as_str)?;
        if !fleetd_bones::seat_passes::lifecycle::same_seat(by, owner, aliases) {
            return None;
        }
        Some((proved_answer(c.get("text")?.as_str()?)?, c))
    })?;
    let at = c.get("at").and_then(Value::as_f64)?;
    let by = c.get("by").and_then(Value::as_str).unwrap_or("").to_owned();
    (answer == Answer::Seen && at > since && at >= created_floor).then_some((by, at))
}

/// The answer a comment BEGINS with, leading markup aside. A "SEEN" further in is prose, not an answer.
fn answer_of(text: &str) -> Option<Answer> {
    const MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];
    let text = text.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
    if let Some(rest) = text.strip_prefix("NOT SEEN") {
        if rest.starts_with(char::is_alphanumeric) {
            return None;
        }
        // "missing:" in any case; ASCII lowering keeps the byte offsets.
        let from = rest.to_ascii_lowercase().find("missing:").map_or(0, |at| at + "missing:".len());
        let line = rest[from..].trim_start_matches(|c: char| c.is_whitespace() || ":,;.-".contains(c) || MARKUP.contains(&c));
        return Some(Answer::NotSeen(line.lines().next().unwrap_or("").trim_end().chars().take(160).collect()));
    }
    let rest = text.strip_prefix("SEEN")?.trim_start_matches(MARKUP);
    let word_follows = rest.starts_with(char::is_whitespace) && rest.trim_start().starts_with(char::is_alphanumeric);
    (rest.starts_with([':', ',']) || word_follows).then_some(Answer::Seen)
}

/// The author's latest answer on this row.
fn answered(row: &Map<String, Value>, author: &str) -> Answer {
    row.get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .rev()
        .filter(|c| c.get("by").and_then(Value::as_str).unwrap_or("").trim().eq_ignore_ascii_case(author))
        .find_map(|c| proved_answer(c.get("text").and_then(Value::as_str).unwrap_or("")))
        .unwrap_or(Answer::None)

}

/// Whether a row waits on purpose (a stand-down hold): named and left alone, never pushed.
fn waits(row: &Map<String, Value>, now: f64, lift_s: f64) -> bool {
    actuator::standdown_hold_map(row, now, lift_s).is_some()
}

/// The row's filing instant, epoch seconds, when it reads.
fn filed(row: &Map<String, Value>) -> Option<f64> {
    [row.get("created"), row.get("ts")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_f64)
        .find(|t| t.is_finite() && *t > 0.0)
}

/// Each live row owed a word at `now`, in row order. A row is live when git knows its measured trunk commit as an
/// ancestor of `live` (the one `landed_marks` reads); a commit git cannot read is never called live.
pub fn live_rows(
    rows: &BTreeMap<String, Arc<Map<String, Value>>>,
    live: &str,
    now: f64,
    k: &Knobs,
    lift_s: f64,
) -> Vec<Live> {
    let git = crate::git::Git { timeout: std::time::Duration::from_secs(30) };
    let mut out: Vec<Live> = Vec::new();
    for (id, row) in rows {
        if row_ended(row) {
            continue;
        }
        if waits(row, now, lift_s) {
            continue;
        }
        let author = author(row);
        if author.is_empty() {
            continue;
        }
        // A row older than its horizon has had its time and is never shown.
        if let Some(at) = filed(row) {
            if k.horizon_s > 0.0 && now - at > k.horizon_s {
                continue;
            }
        }
        let Some((repo, sha)) = trunk_commit(row) else { continue };
        if repo.is_empty() {
            continue;
        }
        let is_live = fleetd_infra::revlist_cache::is_ancestor(Path::new(repo), sha, live, || {
            let ran = git.run(Path::new(repo), &["merge-base", "--is-ancestor", sha, live]);
            match ran.code {
                0 => Ok(true),
                1 => Ok(false),
                _ => Err(ran.err),
            }
        })
        .unwrap_or(false);
        if !is_live {
            continue;
        }
        let title = row.get("title").and_then(Value::as_str).unwrap_or("").trim().to_owned();
        let answer = answered(row, &author);
        out.push(Live {
            id: id.clone(),
            author,
            title: if title.is_empty() { id.clone() } else { title },
            sha: sha[..10].to_owned(),
            answer,
        });
    }
    out
}

/// Build the message text for one author's live rows: the rows now live and the form of the answer.
pub fn message_text(author: &str, live: &str, rows: &[&Live], at: f64) -> String {
    let mut text = format!("[ACT] @{author} your rows are live at {} (release {}):\n", stamp_minute(at), &live[..10]);
    for row in rows {
        let form = format!("answer with the form fab task comment {} \"SEEN: what I did, what came back\"", row.id);
        let ask = match &row.answer {
            Answer::Seen => format!("already SEEN, close it yourself: fab task close {}", row.id),
            Answer::NotSeen(missing) => format!("NOT SEEN, missing: {missing}; once it is there, {form}"),
            Answer::None => form,
        };
        text.push_str(&format!("- {} ({}) sha {}: {ask}\n", row.id, row.title, row.sha));
    }
    text.push_str("One answer per row; a row with SEEN is offered for its close in the same answer.");
    text
}

/// `told`'s marks for one row at one sha: asked, and reminded.
fn marks(row: &Live) -> (String, String) {
    (format!("asked/{}@{}", row.id, row.sha), format!("reminded/{}@{}", row.id, row.sha))
}

/// Whether this row at this sha is still owed an ask: the first one, or the one reminder while nobody answered.
fn owed(row: &Live, told: &BTreeSet<String>) -> bool {
    let (asked, reminded) = marks(row);
    !told.contains(&reminded) && (!told.contains(&asked) || row.answer == Answer::None)
}

/// [`pass`] over what was already asked as kept on disk, so a restart (each release is one) asks nothing again.
pub fn kept_pass(global: &Path, live_rows: &[Live], told: &mut BTreeSet<String>, tell: &Tell, live: &str, at: f64) -> Result<Vec<String>, String> {
    let path = global.join(".state/liveseen/told.json");
    let why = |e: String| format!("what was asked, {}: {e}", path.display());
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => told.extend(serde_json::from_slice::<Vec<String>>(&bytes).map_err(|e| why(e.to_string()))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(why(e.to_string())),
    }
    let before = told.len();
    let sent = pass(live_rows, told, tell, live, at);
    if told.len() != before {
        let bytes = serde_json::to_vec(&told).map_err(|e| why(e.to_string()))?;
        path.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(|e| why(e.to_string()))?;
        fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| why(format!("{e:?}")))?;
    }
    sent
}

/// Deliver one keyed live-version page once per author, over the rows still owed an ask. Returns the keys sent.
pub fn pass(live_rows: &[Live], told: &mut BTreeSet<String>, tell: &Tell, live: &str, at: f64) -> Result<Vec<String>, String> {
    let (mut sent, mut failed) = (Vec::new(), Vec::new());
    let mut by_author: BTreeMap<&str, Vec<&Live>> = BTreeMap::new();
    for row in live_rows.iter().filter(|r| owed(r, told)) {
        by_author.entry(&row.author).or_default().push(row);
    }
    for (author, rows) in &by_author {
        let key = format!("bones/liveseen/{author}@{live}");
        if told.contains(&key) {
            continue;
        }
        let text = message_text(author, live, rows, at);
        match tell_once(tell, told, author, &text, key, rows[0].id.as_str()) {
            Ok(Some(key)) => {
                sent.push(key);
                for row in rows {
                    let (asked, reminded) = marks(row);
                    if !told.insert(asked) {
                        told.insert(reminded);
                    }
                }
            }
            Ok(None) => {}
            Err(why) => failed.push(why),
        }
    }
    if failed.is_empty() {
        Ok(sent)
    } else {
        Err(failed.join("; "))
    }
}

/// Mount the tick.
pub fn mount(bones: &Bones, global: &Path, binds: Binds) -> Result<(), String> {
    let global = global.to_path_buf();
    let Binds { rows, tell } = binds;
    let k = Knobs::of(&values(&global));
    let look_s = k.look_s;
    mount_row_watch(
        bones,
        TICK,
        "each live task row is asked once of its author per sha (one reminder if unanswered): one keyed message per author per live release lists every row owed an ask and the form of the answer",
        look_s,
        move |_root, now, told| {
            let k = Knobs::of(&values(&global));
            if !k.enabled {
                told.clear();
                return (k.look_s, Outcome::Unchanged);
            }
            let rows = match rows() {
                Ok(r) => r,
                Err(why) => return (k.look_s, Outcome::Failed(format!("the task rows did not read ({why})"))),
            };
            let Some(live) = fleetd_seats::duty::live_release_commit(&global) else {
                return (k.look_s, Outcome::Unchanged);
            };
            let lift_s = super::idleassigned::standdown_lift_s(&values(&global));
            let shown_rows = live_rows(&rows, &live, now, &k, lift_s);
            match kept_pass(&global, &shown_rows, told, &tell, &live, now) {
                Ok(sent) if sent.is_empty() => (k.look_s, Outcome::Unchanged),
                Ok(_) => (k.look_s, Outcome::Changed),
                Err(why) => (k.look_s, Outcome::Failed(why)),
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn knobs_read_and_refuse_junk() {
        let k = Knobs::of(&Map::new());
        assert!(k.enabled, "default on");
        assert_eq!(k.look_s, LOOK_S_DEFAULT);
        assert_eq!(k.horizon_s, HORIZON_H_DEFAULT * 3600.0);
        let k = Knobs::of(&Map::from_iter([
            (ENABLED.to_owned(), json!(false)),
            (LOOK_S.to_owned(), json!(60)),
            (HORIZON_H.to_owned(), json!(24)),
        ]));
        assert!(!k.enabled);
        assert_eq!(k.look_s, 60.0);
        assert_eq!(k.horizon_s, 24.0 * 3600.0);
    }

    /// danger: false-green: without this a bare SEEN closes work nobody tried.
    #[test]
    fn a_seen_is_proof_only_with_an_act_and_an_answer() {
        let bad = [
            "SEEN: 5764fd81d6 live in 63dced3466. Came back: live, criterion met.",
            "NOT SEEN: the commit is not live",
            "SEEN: live release holds 5764fd81d6 -> criterion met",
            "SEEN: `5764fd81d6` is \"live\"",
            "SEEN: live release reads 5764fd81d6 -> done",
            "SEEN: I ran fab test -> criterion met",
            "SEEN: fleet doctor \"live\"",
            "SEEN: fleet doctor \"verified\"",
            "SEEN: `5764fd81d6` -> exit 0",
            "SEEN: I ran fab task close task/24601 a5095f86e9, it said \"task/24601 is not closed, missing: a SEEN with what you typed and what came back, written since that version went live\".",
            "SEEN: I ran git merge-base --is-ancestor 5e734a6b868a43c24533a2f839392a2e24b5e3ae origin/main, it said ON_MAIN; git grep of the guard test found rust/crates/fleetd-front/tests/tasks/standdown_end.rs:242. I ran fab task close task/25166, it said: \"task/25166 is not closed, missing: a SEEN\".",
            "SEEN: I ran git merge-base --is-ancestor 5e734a6b origin/main, it said ON_MAIN",
            "SEEN: I ran git log -1, it printed \"fix(tasks): done\"",
            "SEEN: `git grep standdown` -> rust/crates/fleetd-tasks/src/update.rs:373",
            "SEEN: I ran fab task show task/24601, it said \"open\"",
            "SEEN: I ran fab task comment task/24601 'hi', it said \"commented on task/24601\"",
            "SEEN: I ran task close task/24601, it said \"refused\"",
        ];
        for s in bad {
            assert!(!seen_with_proof(s), "must reject zero-proof SEEN: {s}");
        }
        let good = [
            "SEEN: I ran fab test, it said exit 0",
            "SEEN: I ran X, it said \"Y\"",
            "SEEN: `fleet doctor` -> 0 faults",
            "SEEN: ran fleet capacity board -> 0 stuck seats",
            "SEEN: ran fleetc hook status -> 3 hooks active",
            "SEEN: ran python3 scripts/probe.py -> 42 rows",
            "SEEN: ran curl -s localhost:8080/health -> 200 healthy",
            "SEEN: ran fab release export --check -> 0 diffs",
            "SEEN: ran fleet store noise -> 0 noisy keys",
        ];
        for s in good {
            assert!(seen_with_proof(s), "must accept real SEEN: {s}");
        }
    }
}
