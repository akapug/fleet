//! THE CLASS: work that goes live is never told to the person who did it. Of 284 rows live in seven days, 38 were ever
//! shown working (13 percent), 163 closed without ever being shown. The LIVE row of a sibling project names shas already and
//! the row clock knows which commits are live (measured by admin: `[live ...]`); this pass composes those readers onto a
//! keyed direct message per author, never one per row.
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

use super::lookrun;

pub const TICK: &str = "timer:kernel:tick:liveseen";
pub const ENABLED: &str = "tasks.liveseen.enabled";
/// Seconds between liveseen ticks (formerly `tasks.liveseen.look_s`).
pub const LOOK_S_DEFAULT: f64 = 300.0;
/// Hours after trunk commit that a live row is still reported to its author (formerly `tasks.liveseen.horizon_hours`).
pub const HORIZON_H_DEFAULT: f64 = 168.0;
/// Max git commits walked per liveseen pass (formerly `tasks.liveseen.git_max`).
pub const GIT_MAX_DEFAULT: usize = 5000;
pub const TELL_GAP_S_DEFAULT: f64 = 3600.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Knobs {
    pub enabled: bool,
    pub look_s: f64,
    /// Hours after its commit reached main (`observed.ts`, else the filing) a live row is still shown; an older row
    /// has had its time and is never shown.
    pub horizon_s: f64,
    pub git_max: usize,
    pub tell_gap_s: f64,
}

impl Knobs {
    pub fn of(v: &Map<String, Value>) -> Self {
        use crate::settings::switch;
        Self {
            enabled: switch(v, ENABLED, true).unwrap_or(true),
            look_s: LOOK_S_DEFAULT,
            horizon_s: HORIZON_H_DEFAULT * 3600.0,
            git_max: GIT_MAX_DEFAULT,
            tell_gap_s: TELL_GAP_S_DEFAULT,
        }
    }
}

pub struct Binds {
    pub rows: Rows,
    pub tell: Tell,
    /// The reader of one `fleet q` question IN THE PROCESS, handed in at the mount beside the other seams: the very
    /// reader `fleet q` is served by, so a question look answers without any seat key. `None` is no reader bound, and a
    /// question with no reader COULD NOT RUN (it says so with that reason and stays owed), never a miss.
    pub question: Option<lookrun::QuestionReader>,
    pub close: CloseAsks,
}

/// What follows `[ACT] @<author> ` in every ask of this pass: how the closing door knows its own.
pub const ASK_WORDS: &str = "your rows are live at ";

/// Why the ask with these words, sent at this chat stamp, is over, or `None` while it stands.
pub type Over<'a> = dyn Fn(&str, &str) -> Option<String> + 'a;
/// Ack, in `author`'s DM, each open ask of this pass that `over` says is over, with its why.
pub type CloseAsks = Arc<dyn Fn(&str, &Over<'_>) -> Result<(), String> + Send + Sync>;

/// One live row owed a word, and whether its author has already SEEN it.
#[derive(Clone, Debug, PartialEq)]
pub struct Live {
    pub id: String,
    pub author: String,
    pub title: String,
    pub sha: String,
    /// Proof must follow both the measured commit and any prior close.
    pub at: f64,
    /// The author's latest answer on the row.
    pub answer: Answer,
    pub waits_on: Option<String>,
    pub closeable: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    None,
    /// The row is offered for its close.
    Seen,
    /// What the author found missing, one line.
    NotSeen(String),
    Blocked,
}

/// When the trunk commit was made, epoch seconds, in the checkout that holds it (the close door's own read,
/// `verbs/selfclose.rs commit_time`). `None` when git cannot read it: then nothing is measured and the notice asks
/// as it always has. The read goes through `revlist_cache::commit_time_opt` — a commit's time is immutable,
/// so the per-(repo, sha) answer is kept and a pass over the same live rows starts no git (goal/12; the same
/// cache `resident/lanefill.rs lane_tip` already reads its tip time through).
pub(crate) fn commit_time(git: &crate::git::Git, repo: &Path, sha: &str) -> Option<f64> {
    fleetd_infra::revlist_cache::commit_time_opt(repo, sha, || {
        let ran = git.run(repo, &["show", "-s", "--format=%ct", sha]);
        ran.ok().then(|| ran.out.trim().parse::<i64>().ok()).flatten().ok_or(())
    })
}

/// The author a live row belongs to: its owner, or "" when nobody owns it.
fn author(row: &Map<String, Value>) -> String {
    row.get("owner").and_then(Value::as_str).map(str::trim).unwrap_or("").to_owned()
}

/// Words that mark a live command run (git alone is NOT live proof; `fab`/`cargo` exclude disallowed verbs/test runs).
const COMMAND_WORDS: [&str; 4] = ["fleet", "fleetc", "curl", "python3"];
/// Prose verbs immediately following a command word (`fab said Green`) are narration, not a command invocation.
const PROSE_AFTER_CMD: [&str; 4] = ["said", "answered", "printed", "came"];
/// The act phrases that mark something typed or run without a command word.
const ACT_PHRASES: [&str; 3] = ["i ran", "i pressed", "i opened"];
const LAND_VERBS: [&str; 3] = ["where", "heads", "read"];
/// The answer markers that say what came back after an act.
const ANSWER_MARKERS: [&str; 4] = ["said", "answered", "printed", "came back"];
/// The beginnings that are an answer of what lacks, never a whole look.
const NOT_ANSWER_PREFIXES: [&str; 2] = ["NOT SEEN", "NOT MET"];
const DOOR_REFUSAL_PHRASES: [&str; 5] = [
    "not closed, missing:",
    "missing: a seen",
    "written since that version went live",
    "stored, but it does not count yet",
    "that shows the tree;",
];
const SAME_WITHOUT_CHANGE_PHRASE: &str = "would have been the same";
const CANNOT_BE_SEEN_PHRASE: &str = "cannot be seen";
pub(crate) const BARE_SEEN_LACK: &str = "missing: the command and its answer. say what you did and what came back, in its own words";
pub(crate) const DOOR_QUOTE_LACK: &str = "that quotes the closing door's own words, which are no look; leave them out and say what you ran on the live thing and what came back";
pub(crate) const TREE_TEST_LACK: &str = "that shows the tree; what did you type on the live version, and what came back? (missing: a command that reads the live version; your command and its answer are there)";
pub(crate) const SAME_OUTPUT_LACK: &str = "a SEEN that says its output would have been the same without the change is no look; exercise the change itself and say what came back";
pub(crate) const CANNOT_BE_SEEN_LACK: &str = "a SEEN that says the thing cannot be seen is no look; leave out SEEN: to note it, or start with NOT SEEN: <why> to open the row again";
pub(crate) const GIT_ONLY_LACK: &str = "missing: a command that reads the live version. no live command found: git shows that it is on main, not that it ran. Run it and say what came back; where the criterion is its tests: fab job log JOB and its result line";
pub(crate) const LAND_ONLY_LACK: &str = "missing: a command that reads the live version. no live command found: `fleet land where|heads|read` says it is on main; run what the criterion is about and quote what it said";
pub(crate) const NO_ANSWER_LACK: &str = "missing: its answer. no quoted answer found: write what came back in double quotes";
pub(crate) const NO_COMMAND_LACK: &str = "missing: the command. no command found: say what you typed, as you typed it";
pub(crate) const TASK_VERB_LACK: &str = "missing: a command that reads the live version. `fab task show|comment|close` reads or writes the row's own record, it is no run of the change: run what the change changed and say what came back";
pub(crate) const FILE_LOOK: &str = "file_look";
pub(crate) const CLOSE_IS_THE_CHANGE: &str = "close_is_the_change";
/// Trivial status-only words that prove no observed output on their own (in quotes or after `->`).
const TRIVIAL_STATUS_WORDS: [&str; 39] = [
    "live", "done", "ok", "okay", "pass", "passed", "passing", "met", "green", "verified",
    "confirmed", "fixed", "works", "working", "good", "fine", "yes", "true", "complete",
    "completed", "finished", "resolved", "closed", "ready", "shipped", "landed", "criterion",
    "criteria", "seen", "check", "checked", "tested", "all", "is", "it", "now", "on", "in", "the",
];

pub(crate) fn is_bare_hex_sha(s: &str) -> bool {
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

fn word_spans(low: &str) -> Vec<(usize, usize, &str)> {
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
        out.push((start, end, &low[start..end]));
        start = end;
    }
    out
}

fn word_runs(low: &str) -> Vec<&str> {
    word_spans(low).into_iter().map(|s| s.2).collect()
}

/// Whether `words` begins with a tree-only test run (`fab test`, `cargo test`, `go test`, or a shell wrapper around one).
fn is_test_act(words: &[&str]) -> bool {
    matches!(words, ["fab" | "cargo" | "go", "test", ..])
        || (matches!(words, ["sh" | "bash", "c" | "lc", ..])
            && words[2..].windows(2).any(|w| matches!(w, ["fab" | "cargo" | "go", "test"])))
}

/// Whether the row's refs or criterion name the fab client or its crate: `rust/crates/fleetd-fab`, `go/client/internal/fabd`, `fleetd-fab`, `fabclient`, or a path segment naming either.
pub(crate) fn row_names_fab_client(row: &Map<String, Value>) -> bool {
    let mut text = String::new();
    for key in ["refs", "criteria"] {
        if let Some(arr) = row.get(key).and_then(Value::as_array) {
            for v in arr {
                if let Some(s) = v.as_str() {
                    text.push_str(s);
                    text.push('\n');
                }
            }
        }
    }
    if let Some(s) = row.get("criterion").and_then(Value::as_str) {
        text.push_str(s);
    }
    let low = text.to_lowercase();
    let spans = word_spans(&low);
    spans.iter().any(|w| matches!(w.2, "fleetd-fab" | "fabclient"))
        || ["rust/crates/fleetd-fab", "go/client/internal/fabd", "go/fabclient"].iter().any(|place| low.contains(place))
}

fn is_land_act(words: &[&str]) -> bool {
    matches!(words, ["fleet", "land", verb, ..] if LAND_VERBS.contains(&verb))
}

/// Whether the triple at `i` is a `fleet land where|heads|read` that says the commit is on main. A land verb
/// carrying `--at` asks the live engine for one exact commit (docs/landing-at-scale.md:84), so it is a command,
/// not those words: the `--at` is looked for before the answer that follows, not past it.
fn land_act_at(words: &[&str], i: usize) -> bool {
    let end = words.len().min(i + 3);
    is_land_act(&words[i..end]) && !has_at_flag(&words[end..])
}

/// Whether a run carries the `--at` flag. `word_spans` keeps `-` out of a word, so `--at` arrives as `-`, `at`.
fn has_at_flag(words: &[&str]) -> bool {
    words.iter().any(|w| *w == "at" || *w == "--at")
}

/// Whether `words` hold such a triple anywhere.
fn has_land_act(words: &[&str]) -> bool {
    (0..words.len()).any(|i| land_act_at(words, i))
}

fn is_disallowed_act(words: &[&str], allow_test: bool, allow_fab_test: bool) -> bool {
    matches!(
        words,
        ["git", ..]
            | ["fab", "task", "close" | "comment" | "show", ..]
            | ["task", "close" | "comment" | "show", ..]
    ) || is_land_act(words)
        || (!allow_test && !allow_fab_test && is_test_act(words))
}

fn criterion_speaks_of_landing(row: &Map<String, Value>) -> bool {
    const LANDING_WORDS: [&str; 3] = ["landed", "landing", "lands"];
    let low = criterion_text(row).to_lowercase();
    let words = word_runs(&low);
    words.iter().any(|w| LANDING_WORDS.contains(w))
        // "gone from main" asks for the tree; "landed on main" asks for the landing. What asks is what comes
        // after "on main", never what comes before it.
        || words.iter().enumerate().any(|(i, w)| {
            *w == "main"
                && words.get(i + 1).is_some_and(|t| matches!(*t, "landed" | "landing" | "live" | "lives" | "now" | "in"))
        })
        || words.windows(2).any(|w| w == ["live", "since"])
}

/// Whether the row's own criterion speaks of a test (excluding stand-in `test agent`/`test seat`, dead-code
/// `callers are tests`, and path segments like `.../tests/...`).
fn criterion_text(row: &Map<String, Value>) -> String {
    let mut text = String::new();
    if let Some(arr) = row.get("criteria").and_then(Value::as_array) {
        for v in arr {
            if let Some(s) = v.as_str() {
                text.push_str(s);
                text.push('\n');
            }
        }
    }
    if let Some(s) = row.get("criterion").and_then(Value::as_str) {
        text.push_str(s);
    }
    text
}

fn criterion_names_a_test(row: &Map<String, Value>, seen: &str) -> bool {
    let low = criterion_text(row).to_lowercase();
    let seen_low = seen.to_lowercase();
    let file = ["tests.rs", "_test.go"].iter().any(|p| low.match_indices(p).any(|(at, _)| {
        low[..at].chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            && low[at + p.len()..].chars().next().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
    }));
    if file {
        return true;
    }
    let seen_words = word_spans(&seen_low);
    word_spans(&low).iter().any(|&(start, _, w)| {
        let colon = low[..start].ends_with("::");
        (colon || (w.contains('_') && w.chars().any(|c| c.is_ascii_alphabetic()))) && w.len() >= 4 && seen_words.iter().any(|span| span.2 == w)
    })
}

pub(crate) fn criterion_speaks_of_test(row: &Map<String, Value>) -> bool {
    let low = criterion_text(row).to_lowercase();
    let bytes = low.as_bytes();
    let spans = word_spans(&low);
    for (i, &(start, end, word)) in spans.iter().enumerate() {
        if matches!(word, "pytest" | "unittest") {
            return true;
        }
        if !matches!(word, "test" | "tests") {
            continue;
        }
        if (start > 0 && bytes[start - 1] == b'/') || (end < bytes.len() && bytes[end] == b'/') {
            continue;
        }
        if word == "test" && spans.get(i + 1).is_some_and(|w| matches!(w.2, "agent" | "seat")) {
            continue;
        }
        if word == "tests" && i >= 2 && spans[i - 2].2 == "callers" && spans[i - 1].2 == "are" {
            continue;
        }
        return true;
    }
    false
}

fn criterion_speaks_of_a_run(row: &Map<String, Value>) -> bool {
    let low = criterion_text(row).to_lowercase();
    let words = word_runs(&low);
    words.windows(2).any(|w| {
        matches!(w, ["job", "number"] | ["job", "numbers"] | ["run", "back"])
    })
}

/// Whether a word-run of `low` is one of `words`, matched whole (not inside a longer word).
fn has_word_run(low: &str, words: &[&str]) -> bool {
    word_runs(low).into_iter().any(|run| words.contains(&run))
}

/// Whether `low` names a live command (excluding path/identifier substrings like `/fleet/` or `Cargo.toml`,
/// `git` alone, `fab task close|comment|show`, prose like `fab said`, and test runs when `!allow_test`).
fn has_command_word(low: &str, allow_test: bool, allow_fab_test: bool) -> bool {
    let bytes = low.as_bytes();
    let spans = word_spans(low);
    let runs: Vec<&str> = spans.iter().map(|s| s.2).collect();
    for (i, &(start, end, run)) in spans.iter().enumerate() {
        if !COMMAND_WORDS.contains(&run) && !matches!(run, "fab" | "cargo") {
            continue;
        }
        if start > 0 && matches!(bytes[start - 1], b'/' | b'.' | b'-' | b'@' | b'[') {
            continue;
        }
        if end < bytes.len() && matches!(bytes[end], b'/' | b'.' | b'-' | b']') {
            continue;
        }
        if runs.get(i + 1).is_some_and(|w| PROSE_AFTER_CMD.contains(w)) {
            continue;
        }
        let tail = &runs[i..];
        let land = is_land_act(tail) && !has_at_flag(tail);
        if (COMMAND_WORDS.contains(&run) && !land) || !is_disallowed_act(&runs[i..], allow_test, allow_fab_test) {
            return true;
        }
    }
    false
}

/// Whether `low` carries an act phrase (`i ran`, `i pressed`, `i opened`) NOT immediately followed by a disallowed
/// non-live act (`git ...`, `fab task close|comment|show`, `task close|comment|show`, or a test run when `!allow_test`).
fn has_act_phrase(low: &str, allow_test: bool, allow_fab_test: bool) -> bool {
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
            if !is_disallowed_act(&tail, allow_test, allow_fab_test) {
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
/// `git ...` command, `fleet land where|heads|read`, `fab task close|comment|show`, or a test run when `!allow_test`).
fn has_backtick_span(text: &str, allow_test: bool, allow_fab_test: bool) -> bool {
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
            let words = word_runs(&low);
            // A backticked `fleet land where SHA` is the land verb with an argument, and says only that it is on
            // main. `fleet land heads --at SHA` asks the live engine and does count.
            !is_disallowed_act(&words, allow_test, allow_fab_test) && !has_land_act(&words)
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

/// Whether `text` names a runtime log/data artifact (`.jsonl`, `.json`, `.log`, `.txt`, or `job_<hex>` when
/// `allow_test`) or an inspected record paired with non-trivial quoted content. Source files (`.rs`, `.go`, etc.
/// from `git grep`) do not count.
fn has_inspected_record(text: &str, low: &str, allow_test: bool) -> bool {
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
        if allow_test
            && run.split("job_").skip(1).any(|t| t.bytes().take_while(|b| b.is_ascii_hexdigit()).count() >= 6)
        {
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

/// Whether `text` contains `phrase` (ASCII lowercase) outside matched double-quoted spans (`"..."`), so quoting
/// command output that happens to contain those words is never mistaken for the author's own disclaimer.
fn unquoted_contains(text: &str, phrase: &str) -> bool {
    let parts: Vec<&str> = text.split('"').collect();
    parts.iter().enumerate().any(|(i, part)| {
        let outside = i % 2 == 0 || i + 1 == parts.len();
        outside && part.to_ascii_lowercase().contains(phrase)
    })
}

fn seen_with_proof_for(text: &str, allow_test: bool, allow_fab_test: bool) -> bool {
    let low = text.to_lowercase();
    if has_phrase(&low, &DOOR_REFUSAL_PHRASES)
        || low.contains(SAME_WITHOUT_CHANGE_PHRASE)
        || unquoted_contains(text, CANNOT_BE_SEEN_PHRASE)
    {
        return false;
    }
    if matches!(answer_of(text), Some(Answer::NotSeen(_))) {
        return false;
    }
    has_act(text, &low, allow_test, allow_fab_test) && has_answer(text, &low)
}

fn has_act(text: &str, low: &str, allow_test: bool, allow_fab_test: bool) -> bool {
    let act = |text: &str, low: &str| {
        has_backtick_span(text, allow_test, allow_fab_test)
            || has_command_word(low, allow_test, allow_fab_test)
            || has_act_phrase(low, allow_test, allow_fab_test)
            || has_inspected_record(text, low, allow_test)
    };
    if !has_tree_read(low) {
        return act(text, low);
    }

    // A git pattern and its output can both name commands. Only a separate act with its own
    // answer counts alongside the read. Never split a quoted pattern or answer into acts.
    let separate = |part: &str| {
        if has_tree_read(part) {
            return false;
        }
        // Keep a quoted command with its act, never as its own answer. Conversely, do not
        // scan a quoted answer for the command that supposedly produced it.
        let mut end = 0;
        if let Some((before, rest)) = part.split_once('"') {
            if before.trim_end().ends_with("i ran") || before.trim().is_empty() || before.trim() == "seen:" {
                let Some((_, tail)) = rest.split_once('"') else { return false };
                end = part.len() - tail.len();
            }
        }
        let tail = &part[end..];
        let Some(offset) = ANSWER_MARKERS.iter().copied().chain(["->", "\""]).filter_map(|s| tail.find(s)).min() else {
            return false;
        };
        let (command, answer) = part.split_at(end + offset);
        act(command, command) && has_answer(answer, answer)
    };
    let mut start = 0;
    let mut quote = None;
    let mut escaped = false;
    for (i, ch) in low.char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if matches!(ch, '"' | '`') || (ch == '\'' && low[..i].ends_with(char::is_whitespace)) {
            quote = Some(ch);
        } else if matches!(ch, ';' | '\n')
            || (ch == '.' && low[i + 1..].starts_with(char::is_whitespace))
            || (ch == ' ' && low[i..].starts_with(" i ran "))
        {
            if separate(&low[start..i]) {
                return true;
            }
            start = i + 1;
        }
    }
    separate(&low[start..])
}

fn has_answer(text: &str, low: &str) -> bool {
    has_quoted_span(text) || has_arrow_output(text) || has_phrase(low, &ANSWER_MARKERS)
}

fn bare_token(w: &str) -> &str {
    w.trim_matches(|c: char| !c.is_ascii_alphanumeric())
}

fn gone_from_main(words: &[&str]) -> bool {
    let aux = |w: &str| matches!(bare_token(w), "is" | "are" | "were");
    words.iter().enumerate().any(|(i, w)| {
        bare_token(w) == "gone"
            && ((i >= 1 && aux(words[i - 1]))
                || (i >= 2 && aux(words[i - 2])))
            && ((words.get(i + 1).is_some_and(|t| bare_token(t) == "from") && words.get(i + 2).is_some_and(|t| bare_token(t) == "main"))
                || (words.get(i + 2).is_some_and(|t| bare_token(t) == "from") && words.get(i + 3).is_some_and(|t| bare_token(t) == "main")))
    })
}

fn criterion_names_tree(row: &Map<String, Value>) -> bool {
    let entries = match row.get("criteria") {
        Some(Value::Array(entries)) => entries.as_slice(),
        None => &[],
        _ => return false,
    };
    let source = |path: &str| {
        path.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && matches!(ext, "rs" | "go" | "ts" | "py" | "sh" | "toml")
        })
    };
    let mut criteria = entries.iter().chain(row.get("criterion")).peekable();
    criteria.peek().is_some() && criteria.all(|entry| {
        let Some(text) = entry.as_str() else { return false };
        let low = text.trim().trim_end_matches('.').to_ascii_lowercase();
        let words: Vec<&str> = low.split_whitespace().map(|w| w.trim_matches('`')).collect();
        if gone_from_main(&words) {
            return true;
        }
        match words.as_slice() {
            [_, "stands", "in", path] | [_, "is", "gone", "from", path]
            | [path, "holds" | "contains", "no", _] | [path, "contains", _] => source(path),
            ["git", "grep", args @ .., "finds", "nothing"]
            | ["git", "grep", args @ .., "finds", "no" | "zero" | "0", "matches" | "hits" | "lines"] => {
                // Options, one pattern and an optional pathspec, not another clause before “finds”.
                let pattern = args.iter().position(|arg| !arg.starts_with('-')).unwrap_or(args.len());
                matches!(&args[pattern..], [_] | [_, "origin/main"] | [_, "--", _] | [_, "origin/main", "--", _])
            }
            ["git", "show" | "ls-tree", target] | ["git", "show" | "ls-tree", target, "--", _]
            | ["git", "show" | "ls-tree", target, "contains" | "lists" | "shows", _] => !target.is_empty(),
            _ => false,
        }
    })
}

fn has_tree_read(low: &str) -> bool {
    has_phrase(low, &["git grep", "git show", "git ls-tree"])
}

/// [`seen_with_proof_for`] without a test-speaking criterion (`allow_test = false`).
#[cfg(test)]
fn seen_with_proof(text: &str) -> bool {
    seen_with_proof_for(text, false, false)
}

/// What a SEEN comment lacks on `row` (`None` when it is not a SEEN or counts as proof).
pub(crate) fn seen_lack(row: &Map<String, Value>, text: &str) -> Option<&'static str> {
    if answer_of(text) != Some(Answer::Seen) {
        return None;
    }
    if text.to_lowercase().contains(SAME_WITHOUT_CHANGE_PHRASE) {
        return Some(SAME_OUTPUT_LACK);
    }
    if unquoted_contains(text, CANNOT_BE_SEEN_PHRASE) {
        return Some(CANNOT_BE_SEEN_LACK);
    }
    // A blank this program printed, run unfilled: what the door leaves for the closer to say is no look.
    if text.contains("it said \"...\"") || text.contains("it said \"<what came back>\"") {
        return Some(BARE_SEEN_LACK);
    }
    let allow_test = criterion_speaks_of_test(row) || criterion_speaks_of_a_run(row) || criterion_names_a_test(row, text);
    let allow_fab_test = row_names_fab_client(row);
    if seen_with_proof_for(text, allow_test, allow_fab_test) {
        return None;
    }
    let low = text.to_lowercase();
    if has_phrase(&low, &DOOR_REFUSAL_PHRASES) {
        return Some(DOOR_QUOTE_LACK);
    }
    let answer = has_answer(text, &low);
    if answer && !has_tree_read(&low) && low.contains("fab task close task/") && row.get(CLOSE_IS_THE_CHANGE).and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if answer && has_tree_read(&low) && low.contains("origin/main") && criterion_names_tree(row) {
        return None;
    }
    if answer && has_tree_read(&low) && row.get(FILE_LOOK).and_then(Value::as_array)
        .is_some_and(|names| names.iter().filter_map(Value::as_str).any(|n| low.contains(&n.to_lowercase())))
    {
        return None;
    }
    if !allow_test && seen_with_proof_for(text, true, allow_fab_test) {
        return Some(TREE_TEST_LACK);
    }
    let land = has_land_act(&word_runs(&low));
    if land && answer && criterion_speaks_of_landing(row) {
        return None;
    }
    if land && !answer {
        return Some(NO_ANSWER_LACK);
    }
    if answer && crate::finished::trunk_commit(row).is_none() && names_file_line_and_what_stands(text) {
        return None;
    }
    Some(match (has_act(text, &low, allow_test, allow_fab_test), answer) {
        (true, false) => NO_ANSWER_LACK,
        (false, true) if has_word_run(&low, &["git"]) => GIT_ONLY_LACK,
        (false, true) if land => LAND_ONLY_LACK,
        (false, true) if ["task show", "task comment", "task close"].iter().any(|v| low.contains(v)) => TASK_VERB_LACK,
        (false, true) => NO_COMMAND_LACK,
        _ => BARE_SEEN_LACK,
    })
}

fn names_file_line_and_what_stands(text: &str) -> bool {
    let is_path_token = |tok: &str| -> bool {
        if tok.contains('/') {
            return tok.bytes().any(|b| b.is_ascii_alphabetic());
        }
        let Some((stem, ext)) = tok.rsplit_once('.') else { return false };
        !stem.is_empty()
            && !ext.is_empty()
            && ext.len() <= 8
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            && ext.bytes().any(|b| b.is_ascii_alphabetic())
    };
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.' | b'/' | b'-')) {
            i += 1;
        }
        if i == start {
            i += 1;
            continue;
        }
        let token = &text[start..i];
        if i < bytes.len() && bytes[i] == b':' && is_path_token(token) {
            let after_first_colon = i + 1;
            let mut j = after_first_colon;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            let line_ok = j > after_first_colon
                && text[after_first_colon..j].parse::<u64>().is_ok_and(|n| n > 0);
            if line_ok && j < bytes.len() && bytes[j] == b':' {
                let after_second_colon = j + 1;
                let line_end = bytes[after_second_colon..]
                    .iter()
                    .position(|&b| b == b'\n' || b == b'\r')
                    .map_or(bytes.len(), |off| after_second_colon + off);
                let rest = text[after_second_colon..line_end].trim();
                let is_digits_only = !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
                let is_col_diag = rest
                    .split_once(':')
                    .is_some_and(|(col, msg)| {
                        !col.is_empty()
                            && col.bytes().all(|b| b.is_ascii_digit())
                            && {
                                let m = msg.trim_start();
                                m.starts_with("error") || m.starts_with("warning") || m.starts_with("note")
                            }
                    });
                if !rest.is_empty() && !is_digits_only && !is_col_diag {
                    return true;
                }
            }
        }
    }
    false
}

fn proved_answer(row: &Map<String, Value>, text: &str) -> Option<Answer> {
    if seen_lack(row, text).is_some() { None } else { answer_of(text) }
}

pub(crate) fn is_proved_seen_comment(row: &Map<String, Value>, text: &str) -> bool {
    proved_answer(row, text) == Some(Answer::Seen)
}

pub(crate) fn is_proved_look(row: &Map<String, Value>, text: &str, test_counts: bool) -> bool {
    const MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];
    let stripped = text.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
    stripped.starts_with("SEEN:")
        && answer_of(text) == Some(Answer::Seen)
        && seen_lack(row, text).is_none_or(|lack| test_counts && lack == TREE_TEST_LACK)
}

/// Whether the latest proved answer on `row` after `since` is a `NOT SEEN` / `NOT MET` / `SEEN IN PART`.
pub(crate) fn has_not_seen_since(row: &Map<String, Value>, since: f64) -> bool {
    let Some(comments) = row.get("comments").and_then(Value::as_array) else { return false };
    comments
        .iter()
        .rev()
        .find_map(|c| Some((proved_answer(row, c.get("text")?.as_str()?)?, c)))
        .is_some_and(|(ans, c)| {
            matches!(ans, Answer::NotSeen(_)) && c.get("at").and_then(Value::as_f64).is_some_and(|at| at > since)
        })
}

/// Words that begin an awaited-event look.
const NOT_SEEN_BECAUSE: &str = "not seen because";

/// Whether the delimiter after `because` stands (a colon or a space), and not a word of its own.
fn after_because(tail: &str) -> bool {
    tail.starts_with(|c: char| c == ':' || c.is_whitespace())
}

/// Whether `reason` is the reason of a `"NOT SEEN because..."` look rather than a wrong end.
pub(crate) fn is_because_reason(reason: &str) -> bool {
    const BECAUSE: &str = "because";
    const MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];
    let mut rest = reason;
    for prefix in NOT_ANSWER_PREFIXES {
        if rest.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix)) {
            rest = &rest[prefix.len()..];
            break;
        }
    }
    let low = rest.to_ascii_lowercase();
    let rest = low.trim_start_matches(|c: char| c.is_whitespace() || ":,;.-".contains(c) || MARKUP.contains(&c));
    rest.starts_with(BECAUSE) && after_because(&rest[BECAUSE.len()..])
}

/// Extract the awaited event from a comment starting with `"NOT SEEN because: <event>"` or `"NOT SEEN because
/// <event>"` (leading whitespace/markup aside, case-insensitive, non-empty), rejecting any comment that also carries
/// a failure verdict on a later line.
pub(crate) fn not_seen_because_event(text: &str) -> Option<String> {
    const MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];
    let stripped = text.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
    if !stripped.to_ascii_lowercase().starts_with(NOT_SEEN_BECAUSE) {
        return None;
    }
    let tail = &stripped[NOT_SEEN_BECAUSE.len()..];
    if !after_because(tail) {
        return None;
    }
    if stripped.lines().skip(1).any(|line| wrong_end_reason(line).is_some()) {
        return None;
    }
    // The delimiter is ONE char, and `is_whitespace` admits multi-byte ones (NBSP, U+3000): step over it by char,
    // never by byte, or the slice lands inside a char and panics.
    let line = tail.char_indices().nth(1).map_or("", |(at, _)| &tail[at..]).lines().next().unwrap_or("");
    let cleaned = line.trim_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
    (!cleaned.is_empty()).then(|| cleaned.chars().take(200).collect())
}

/// Latest post-live `"NOT SEEN because: <event>"` comment on `row` written strictly after `since`, unless
/// superseded by a later verdict/failure comment (`NOT SEEN:`, `NOT MET:`, `WRONG END:`, `still broken`, etc.).
pub(crate) fn not_seen_event_since(row: &Map<String, Value>, since: f64) -> Option<(String, f64, String)> {
    let comments = row.get("comments").and_then(Value::as_array)?;
    let (_, latest) = comments
        .iter()
        .filter_map(|c| {
            let at = c.get("at").and_then(Value::as_f64)?;
            if at <= since {
                return None;
            }
            let text = c.get("text").and_then(Value::as_str)?;
            let is_verdict = not_seen_because_event(text).is_some()
                || proved_answer(row, text).is_some()
                || wrong_end_reason(text).is_some();
            is_verdict.then_some((at, c))
        })
        .max_by(|a, b| a.0.total_cmp(&b.0))?;
    let text = latest.get("text").and_then(Value::as_str)?;
    if wrong_end_reason(text).is_some_and(|r| !is_because_reason(&r)) {
        return None;
    }
    let event = not_seen_because_event(text)?;
    let at = latest.get("at").and_then(Value::as_f64)?;
    let by = latest.get("by").and_then(Value::as_str).unwrap_or("").to_owned();
    Some((by, at, event))
}

pub(crate) fn wrong_end_reason(text: &str) -> Option<String> {
    if let Some(Answer::NotSeen(reason)) = answer_of(text) {
        let stripped = text.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
        for prefix in NOT_ANSWER_PREFIXES {
            if let Some(rest) = stripped.strip_prefix(prefix) {
                let after = rest.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
                let first = after.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or("");
                if !(after.is_empty() || after.starts_with([':', '-', ',', '.']) || first.eq_ignore_ascii_case("because")) {
                    return None;
                }
                return Some(stripped.lines().next().unwrap_or("").trim().to_owned());
            }
        }
        let trimmed = reason.trim();
        return Some(if trimmed.is_empty() { text.trim().to_owned() } else { trimmed.to_owned() });
    }
    if answer_of(text) == Some(Answer::Seen) {
        return None;
    }
    const MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];
    let stripped = text.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
    let low = stripped.to_ascii_lowercase();
    for prefix in ["wrong end", "still broken", "no"] {
        if let Some(rest_low) = low.strip_prefix(prefix) {
            // "no" is the verdict only when it stands alone before punctuation: "no regressions seen" is praise.
            let verdict = rest_low.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
            let boundary_ok = rest_low.is_empty()
                || (prefix == "no" && (verdict.is_empty() || verdict.starts_with([':', ',', ';', '.', '!', '-', '—'])))
                || (prefix != "no" && rest_low.starts_with(|c: char| c.is_whitespace() || matches!(c, ':' | ',' | ';' | '.' | '!' | '-' | '—')));
            if boundary_ok {
                let rest = &stripped[prefix.len()..];
                let reason = missing_of(rest, &MARKUP);
                return Some(if reason.is_empty() { stripped.trim().to_owned() } else { reason });
            }
        }
    }
    // Line-anchored "still broken" on any later line (never mid-sentence, so "task/N, another thing, is still broken" does not reopen).
    for line in text.lines().skip(1) {
        let line_stripped = line.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
        let line_low = line_stripped.to_ascii_lowercase();
        if let Some(rest_low) = line_low.strip_prefix("still broken") {
            let boundary_ok = rest_low.is_empty()
                || rest_low.starts_with(|c: char| c.is_whitespace() || matches!(c, ':' | ',' | ';' | '.' | '!' | '-' | '—'));
            if boundary_ok {
                let rest = &line_stripped["still broken".len()..];
                let reason = missing_of(rest, &MARKUP);
                return Some(if reason.is_empty() { line_stripped.trim().to_owned() } else { reason });
            }
        }
    }
    None
}

pub(crate) fn not_prefix_note(text: &str) -> bool {
    const MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];
    let stripped = text.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
    NOT_ANSWER_PREFIXES.iter().any(|&prefix| {
        stripped.strip_prefix(prefix).is_some_and(|rest| {
            !rest.starts_with(char::is_alphanumeric) && {
                let after = rest.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
                after.starts_with(char::is_alphanumeric)
                    && !after
                        .split(|c: char| !c.is_ascii_alphanumeric())
                        .next()
                        .is_some_and(|word| word.eq_ignore_ascii_case("because"))
            }
        })
    })
}

/// Specific refusal for the row's latest SEEN/NOT SEEN comment after `since` (tree-only test run or a SEEN that
/// admits its output would have been the same without the change).
pub(crate) fn specific_seen_lack_since(row: &Map<String, Value>, since: f64) -> Option<&'static str> {
    let comments = row.get("comments").and_then(Value::as_array)?;
    let (text, at) = comments.iter().rev().find_map(|c| {
        let text = c.get("text")?.as_str()?;
        answer_of(text)?;
        Some((text, c.get("at")?.as_f64()?))
    })?;
    if at <= since {
        return None;
    }
    seen_lack(row, text).filter(|&lack| lack == TREE_TEST_LACK || lack == SAME_OUTPUT_LACK)
}

/// Anybody's latest answer on the row written after `since`: who and when, when it is a SEEN with proof.
pub(crate) fn seen_since(row: &Map<String, Value>, since: f64) -> Option<(String, f64)> {
    let comments = row.get("comments").and_then(Value::as_array)?;
    let (answer, c) = comments.iter().rev().find_map(|c| Some((proved_answer(row, c.get("text")?.as_str()?)?, c)))?;
    let at = c.get("at").and_then(Value::as_f64)?;
    let by = c.get("by").and_then(Value::as_str).unwrap_or("").to_owned();
    (answer == Answer::Seen && at > since).then_some((by, at))
}

pub fn has_proved_seen(row: &Map<String, Value>, at: f64) -> bool {
    seen_since(row, at).is_some_and(|(by, _)| by.trim() == lookrun::LOOK_BY_PUB)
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
    if let Some((Answer::NotSeen(_), c)) = comments.iter().rev().find_map(|c| Some((proved_answer(row, c.get("text")?.as_str()?)?, c))) {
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
        Some((proved_answer(row, c.get("text")?.as_str()?)?, c))
    })?;
    let at = c.get("at").and_then(Value::as_f64)?;
    let by = c.get("by").and_then(Value::as_str).unwrap_or("").to_owned();
    (answer == Answer::Seen && at > since && at >= created_floor).then_some((by, at))
}

fn other_family_floor(row: &Map<String, Value>, since: f64) -> f64 {
    let latest_not_seen = row
        .get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let at = c.get("at").and_then(Value::as_f64)?;
            let text = c.get("text").and_then(Value::as_str)?;
            matches!(proved_answer(row, text), Some(Answer::NotSeen(_))).then_some(at)
        })
        .fold(f64::NEG_INFINITY, f64::max);
    since.max(latest_not_seen)
}

/// The newest other-family SEEN-looking comment on `row` written strictly after `since`, unless superseded by a
/// later NOT SEEN / NOT MET from anyone. Returns who wrote it, when, and what [`seen_lack`] says it lacks
/// (`None` when it proves). `proved` selects the proved look (`true`) or the unproved one (`false`); the scan
/// keeps only comments whose proof status matches, so the newest is taken among the wanted kind alone.
fn newest_other_family_seen(
    row: &Map<String, Value>,
    since: f64,
    mut is_other_family: impl FnMut(&str) -> bool,
    proved: bool,
) -> Option<(String, f64, Option<&'static str>)> {
    let comments = row.get("comments").and_then(Value::as_array)?;
    let floor = other_family_floor(row, since);
    comments
        .iter()
        .filter_map(|c| {
            let at = c.get("at").and_then(Value::as_f64)?;
            if at <= floor {
                return None;
            }
            let text = c.get("text").and_then(Value::as_str)?;
            if answer_of(text) != Some(Answer::Seen) {
                return None;
            }
            let lack = seen_lack(row, text);
            if proved != lack.is_none() {
                return None;
            }
            let by = c.get("by").and_then(Value::as_str).unwrap_or("").trim();
            (!by.is_empty() && is_other_family(by)).then(|| (by.to_owned(), at, lack))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

pub(crate) fn other_family_seen_since(
    row: &Map<String, Value>,
    since: f64,
    is_other_family: impl FnMut(&str) -> bool,
) -> Option<(String, f64)> {
    newest_other_family_seen(row, since, is_other_family, true).map(|(by, at, _)| (by, at))
}

pub(crate) fn unproved_other_family_seen_since(
    row: &Map<String, Value>,
    since: f64,
    is_other_family: impl FnMut(&str) -> bool,
) -> Option<(String, f64, &'static str)> {
    newest_other_family_seen(row, since, is_other_family, false)
        .and_then(|(by, at, lack)| lack.map(|lack| (by, at, lack)))
}

/// The answer a comment BEGINS with, leading markup aside. A "SEEN" further in is prose, not an answer.
fn answer_of(text: &str) -> Option<Answer> {
    const MARKUP: [char; 5] = ['*', '_', '`', '#', '>'];
    let text = text.trim_start_matches(|c: char| c.is_whitespace() || MARKUP.contains(&c));
    for prefix in NOT_ANSWER_PREFIXES {
        if let Some(rest) = text.strip_prefix(prefix) {
            if rest.starts_with(char::is_alphanumeric) {
                return None;
            }
            return Some(Answer::NotSeen(missing_of(rest, &MARKUP)));
        }
    }
    if let Some(after) = text.to_ascii_lowercase().strip_prefix("blocked") {
        if after.is_empty() || after.starts_with([':', ',', '-', ' ']) {
            return Some(Answer::Blocked);
        }
    }
    let rest = text.strip_prefix("SEEN")?.trim_start_matches(MARKUP);
    let word_follows = rest.starts_with(char::is_whitespace) && rest.trim_start().starts_with(char::is_alphanumeric);
    if !(rest.starts_with([':', ',']) || word_follows) {
        return None;
    }
    // "SEEN IN PART ..." is the look that stops short of its own criterion: what lacks, never a whole look. Only the
    // words right after "SEEN" count, so "SEEN: the fix is in part live" stays the look it is.
    if word_runs(&rest.to_ascii_lowercase()).starts_with(&["in", "part"]) {
        return Some(Answer::NotSeen(missing_of(rest, &MARKUP)));
    }
    Some(Answer::Seen)
}

/// How many characters of what lacks the notice quotes.
const MISSING_MAX: usize = 160;

/// The first line of what lacks: what follows its own "missing:" when it says one, in any case.
fn missing_of(rest: &str, markup: &[char; 5]) -> String {
    // ASCII lowering keeps the byte offsets.
    let from = rest.to_ascii_lowercase().find("missing:").map_or(0, |at| at + "missing:".len());
    let line = rest[from..].trim_start_matches(|c: char| c.is_whitespace() || ":,;.-".contains(c) || markup.contains(&c));
    line.lines().next().unwrap_or("").trim_end().chars().take(MISSING_MAX).collect()
}

/// Only the author's own reply ends the reminder. A program's proof can satisfy `seen_since`
/// without speaking for the author. Both readers require proof strictly newer than the floor.
fn answered(row: &Map<String, Value>, author: &str, since: f64) -> Answer {
    let latest = row
        .get("comments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .rev()
        .filter(|c| c.get("by").and_then(Value::as_str).unwrap_or("").trim().eq_ignore_ascii_case(author))
        .find_map(|c| Some((proved_answer(row, c.get("text").and_then(Value::as_str).unwrap_or(""))?, c)));
    let Some((answer, c)) = latest else { return Answer::None };
    if c.get("at").and_then(Value::as_f64).unwrap_or(0.0) <= since {
        return Answer::None;
    }
    answer
}

/// Whether a row waits on purpose (a stand-down hold): named and left alone, never pushed.
fn waits(row: &Map<String, Value>, now: f64, lift_s: f64) -> bool {
    actuator::standdown_hold_map(row, now, lift_s).is_some()
}

/// What the row's own fields say it waits for, or `None` when it names nothing.
pub fn waits_on(row: &Map<String, Value>, now: f64) -> Option<String> {
    super::offer::is_waiting(row, now)
}

/// The row's filing instant, epoch seconds, when it reads.
fn filed(row: &Map<String, Value>) -> Option<f64> {
    [row.get("created"), row.get("ts")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_f64)
        .find(|t| t.is_finite() && *t > 0.0)
}

/// The moment the row's commit reached main, epoch seconds, when it reads: the trunk meter's own observation time
/// (`observed.ts`, the same record `trunk_commit` reads its commit from). `None` when the row carries no such time.
fn reached_main(row: &Map<String, Value>) -> Option<f64> {
    row.get("observed")
        .and_then(Value::as_object)
        .and_then(|o| o.get("ts"))
        .and_then(Value::as_f64)
        .filter(|t| t.is_finite() && *t > 0.0)
}

fn cured_by_words(row: &Map<String, Value>) -> Option<(String, Option<f64>)> {
    let owner = author(row);
    if owner.is_empty()
        || crate::finished::trunk_commit(row).is_some()
        || row.get("reopened_wrong_end").is_some_and(|v| !v.is_null())
        || row.get("after_freed").is_some_and(|v| !v.is_null())
        || matches!(answered(row, &owner, 0.0), Answer::NotSeen(_))
    {
        return None;
    }
    let sha = |text: &str| -> Option<String> {
        let text = text.trim_start().to_ascii_lowercase();
        let sha: String = text.strip_prefix("cured on main by ")?.chars().take_while(char::is_ascii_hexdigit).collect();
        (7..=40).contains(&sha.len()).then_some(sha)
    };
    let finite_pos = |v: Option<&Value>| v.and_then(Value::as_f64).filter(|t| t.is_finite() && *t > 0.0);
    if let Some(s) = row.get("next").and_then(Value::as_str).and_then(sha) {
        let at = finite_pos(row.get("next_at")).or_else(|| filed(row));
        return Some((s, at));
    }
    let last = row.get("comments").and_then(Value::as_array).into_iter().flatten().rev()
        .find(|c| c.get("by").and_then(Value::as_str).is_some_and(|by| by.trim().eq_ignore_ascii_case(&owner)));
    let s = last.and_then(|c| c.get("text")).and_then(Value::as_str).and_then(sha)?;
    let at = finite_pos(last.and_then(|c| c.get("at"))).or_else(|| filed(row));
    Some((s, at))
}

pub fn ask_after(rows: &BTreeMap<String, Arc<Map<String, Value>>>, told: &mut BTreeSet<String>, tell: &Tell) -> Result<(), String> {
    for (id, row) in rows {
        let owner = author(row);
        if row_ended(row) || owner.is_empty() || super::after::items_of(row).iter().any(|item| item.starts_with("live:")) {
            continue;
        }
        let Some((sha, _)) = cured_by_words(row) else { continue };
        let key = format!("bones/cured/{id}@{sha}");
        if !told.contains(&key) {
            let text = format!("[ACT] @{owner} {id} says its cure {sha} is on main and waits for nothing: fab task update {id} --after live:{sha}");
            tell_once(tell, told, &owner, &text, key, id)?;
        }
    }
    Ok(())
}

/// Whether only the look at the live version is left of `row`: its commit is on main, inside the look's own horizon, and
/// its owner has not answered that something is missing, nor was it opened again as a wrong end since the commit — or
/// its owner's words say it is cured on main ([`cured_by_words`]) inside the same horizon.
pub fn awaits_look(row: &Map<String, Value>, now: f64) -> bool {
    if let Some((_, at)) = cured_by_words(row) {
        return at.is_some_and(|at| now - at <= HORIZON_H_DEFAULT * 3600.0);
    }
    let reopened = row.get("reopened_wrong_end").and_then(|r| r.get("at")).and_then(Value::as_f64);
    crate::finished::trunk_commit(row).is_some()
        && reached_main(row).is_some_and(|at| now - at <= HORIZON_H_DEFAULT * 3600.0 && reopened.is_none_or(|r| r <= at)
            && !matches!(answered(row, &author(row), at), Answer::NotSeen(_)))
}

/// Each live row owed a word at `now`, in row order. A row is live when git knows its measured trunk commit as an
/// ancestor of `live` (the one `landed_marks` reads); a commit git cannot read is never called live.
pub fn live_rows(
    global: &Path,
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
        if let Some(at) = reached_main(row).or_else(|| filed(row)) {
            if k.horizon_s > 0.0 && now - at > k.horizon_s {
                continue;
            }
        }
        let Some((repo, sha)) = crate::finished::trunk_commit(row) else { continue };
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
        match crate::commitproof::taken_out_at(Path::new(repo), sha, live) {
            None | Some(true) => continue,
            Some(false) => {}
        }
        if crate::fabd_follows(global, Path::new(repo), sha).is_some() {
            continue;
        }
        let title = row.get("title").and_then(Value::as_str).unwrap_or("").trim().to_owned();
        let since = commit_time(&git, Path::new(repo), sha).unwrap_or(0.0).max(crate::duetruth::closed_at(row).unwrap_or(0.0));
        let answer = answered(row, &author, since);
        let closeable = answer == Answer::Seen && crate::verbs::close::self_closeable(global, row);
        out.push(Live {
            id: id.clone(),
            author,
            title: if title.is_empty() { id.clone() } else { title },
            sha: sha[..10].to_owned(),
            at: since,
            answer,
            waits_on: waits_on(row, now),
            closeable,
        });
    }
    out
}

/// Build the message text for one author's live rows: the rows now live and the form of the answer.
pub fn message_text(author: &str, live: &str, rows: &[&Live], at: f64) -> String {
    let mut text = format!("[ACT] @{author} {ASK_WORDS}{} (release {}):\n", stamp_minute(at), &live[..10]);
    for row in rows {
        // The closing door's own form (verbs/selfclose.rs `look`): the notice asks for what the close takes.
        let form = format!("answer with the form fab task comment {} 'SEEN: I ran <what you typed>, it said \"<what came back>\"'", row.id);
        let ask = match &row.answer {
            Answer::Seen if row.closeable => format!("already SEEN, close it yourself: fab task close {}", row.id),
            Answer::Seen => "already SEEN; the close is not ready yet (the door does not hold its proof)".to_string(),
            Answer::NotSeen(missing) => format!("NOT SEEN, missing: {missing}; once it is there, {form}"),
            Answer::Blocked => "blocked, left alone until the row changes; no reminder, no close offered".to_string(),
            Answer::None => form,
        };
        text.push_str(&format!("- {} ({}) sha {}: {ask}\n", row.id, row.title, row.sha));
    }
    text.push_str("One answer per row, from exactly the thing its criterion names (whose record, which app, which crate, all or one), not from the landing or the row itself; out of your reach: 'NOT SEEN: <why>' is a good answer too. ");
    text.push_str("ONLY TIME CAN SHOW THE REST (a day live, a later count): fab task update ROW --after at:YYYY-MM-DDTHH:MM:SSZ, and stop. ");
    text.push_str("A row with SEEN is offered for its close in the same answer. ");
    text.push_str(
        "Then close this ask: fleet chat ack ID done --task task/N (ID is this row's).",
    );
    text
}

const REMINDER_GAP_S: f64 = 86_400.0;

/// `told`'s marks for one row at one sha: the ask (fixed, so a second ask is the reminder), the ask's time, and the
/// reminder.
fn marks(row: &Live, at: f64) -> (String, String, String) {
    (
        format!("asked/{}@{}", row.id, row.sha),
        format!("asked_at/{}@{}/{}", row.id, row.sha, at.floor()),
        format!("reminded/{}@{}", row.id, row.sha),
    )
}

fn owed(row: &Live, told: &BTreeSet<String>, at: f64) -> bool {
    let (asked, _, reminded) = marks(row, at);
    if told.contains(&reminded) {
        return false;
    }
    if !told.contains(&asked) {
        return true;
    }
    let prefix = format!("asked_at/{}@{}/", row.id, row.sha);
    let asked_at = told
        .range(prefix.clone()..)
        .take_while(|k| k.starts_with(&prefix))
        .filter_map(|k| k[prefix.len()..].parse::<f64>().ok())
        .max_by(|a, b| a.total_cmp(b));
    asked_at.is_some_and(|asked_at| row.answer == Answer::None && at - asked_at >= REMINDER_GAP_S)
}

/// [`pass`] over what was already asked as kept on disk, so a restart (each release is one) asks nothing again.
pub fn kept_pass(global: &Path, live_rows: &[Live], told: &mut BTreeSet<String>, tell: &Tell, live: &str, at: f64, gap_s: f64) -> Result<Vec<String>, String> {
    let path = global.join(".state/liveseen/told.json");
    let why = |e: String| format!("what was asked, {}: {e}", path.display());
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => told.extend(serde_json::from_slice::<Vec<String>>(&bytes).map_err(|e| why(e.to_string()))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(why(e.to_string())),
    }
    let before = told.len();
    let sent = pass(live_rows, told, tell, live, at, gap_s);
    persist_told(global, told, before)?;
    sent
}

/// Write `told` back to disk when it grew, so a restart (each release is one) asks nothing again and a look already
/// run at a version is not run again.
fn persist_told(global: &Path, told: &BTreeSet<String>, before: usize) -> Result<(), String> {
    if told.len() == before {
        return Ok(());
    }
    let path = global.join(".state/liveseen/told.json");
    let why = |e: String| format!("what was asked, {}: {e}", path.display());
    let bytes = serde_json::to_vec(told).map_err(|e| why(e.to_string()))?;
    path.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(|e| why(e.to_string()))?;
    fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| why(format!("{e:?}")))?;
    Ok(())
}

/// The mark one told message leaves for its author's gap.
fn gap_mark(author: &str, at: f64) -> String {
    format!("told/{author}@{:.0}", at.floor())
}

/// Whether `author` was told within the last `gap_s` seconds: the newest mark at or before `at`.
fn within_gap(told: &BTreeSet<String>, author: &str, at: f64, gap_s: f64) -> bool {
    if gap_s <= 0.0 {
        return false;
    }
    let prefix = format!("told/{author}@");
    told.range(prefix.clone()..)
        .take_while(|k| k.starts_with(&prefix))
        .filter_map(|k| k[prefix.len()..].parse::<f64>().ok())
        .max_by(|a, b| a.total_cmp(b))
        .is_some_and(|last| at - last < gap_s)
}

fn look_mark(id: &str, live: &str) -> String {
    format!("looked/{}@{}", id, live)
}

/// The exact native revision selected before the read-only run, not a later view of the same id.
pub struct OwedLook {
    pub(super) look: lookrun::Look,
    mark: String,
    pub(super) revision: String,
    pub(super) at: f64,
}

/// The cap is applied to the LIVE rows (`shown`), whose ids come from `live_rows`: a row whose commit git cannot read
/// against the release, one past its horizon, one that waits on purpose, or one with no author is never here. A newly
/// filed row with no commit is therefore NOT looked immediately; it is looked once its commit is measured and live.
pub fn owed_looks(
    rows: &BTreeMap<String, Arc<Map<String, Value>>>,
    shown: &[Live],
    owners: &[String],
    told: &BTreeSet<String>,
    live: &str,
    max: usize,
) -> Vec<OwedLook> {
    let mut out: Vec<OwedLook> = Vec::new();
    for live_row in shown {
        if out.len() >= max {
            break;
        }
        let Some(row) = rows.get(&live_row.id) else { continue };
        if row_ended(row) || lookrun::is_owner_row(row, owners) {
            continue;
        }
        // A prior attempt on this release cannot discharge a reopened row.
        let mut mark = look_mark(&live_row.id, live);
        if let Some(at) = crate::duetruth::closed_at(row) {
            mark.push_str(&format!("/after-{at}"));
        }
        if told.contains(&mark) {
            continue;
        }
        if has_proved_seen(row, live_row.at) {
            continue;
        }
        let Some(revision) = row.get("native_revision").and_then(Value::as_str) else { continue };
        if let Some(look) = lookrun::look_of(row) {
            out.push(OwedLook { look, mark, revision: revision.to_owned(), at: live_row.at });
        }
    }
    out
}

/// A look that COULD NOT RUN returns `None` whatever its comment write did: the reason stands on the row and the mark
/// is left out, so the row is owed and the look is tried again at the next version. Only a look that RAN and answered
/// is told.
///
/// A `count` or `event` reading whose window is NOT YET FULL also returns `None` and writes NOTHING (the lead's keep:
/// "a window not yet full stays owed"): there is no answer to open on the row until the window has run its length.
pub fn run_one_look(
    global: &Path,
    settings: &crate::settings::Settings,
    owed: &OwedLook,
    _live: &str,
    now: f64,
    question: Option<&lookrun::QuestionReader>,
) -> Result<Option<String>, String> {
    let look = &owed.look;
    let reading = lookrun::reading_of(look);
    let at = owed.at;
    // The reason a LEDGER reading answered otherwise: it RAN and counted, and what it counted is not what the row
    // said. Its own line, never "could not run": the reading worked, and the count is what disagrees.
    let mut otherwise: Option<String> = None;
    // An `Err` or a non-zero `rc` is a look that COULD NOT RUN: its reason stands whole on the row and nothing is told.
    let ran: Result<Option<lookrun::Ran>, String> = match &reading {
        None => Ok(None),
        Some(lookrun::Reading::Cli(argv)) => {
            let timeout = std::time::Duration::from_secs(settings.liveseen.look_timeout_s);
            let dir = lookrun::look_dir(global).map_err(|e| format!("the look folder did not open: {e}"))?;
            lookrun::run_look(argv, &dir, timeout).map(Some)
        }
        Some(lookrun::Reading::Question(name)) => match question {
            Some(reader) => {
                let timeout = std::time::Duration::from_secs(settings.liveseen.look_timeout_s);
                lookrun::ask_question(reader, name, timeout).map(Some)
            }
            None => Err(lookrun::NO_READER.to_owned()),
        },
        // (3) count and (4) event: read the named ledger in this process, over the window from the row's own live
        // commit time (`owed.at`, the proof floor [`live_rows`] already reads) to now. Read only, bounded.
        Some(lookrun::Reading::Count(read, window)) if !lookrun::window_full(now, at, window) => {
            return Ok(None);
        }
        Some(lookrun::Reading::Count(read, window)) => match lookrun::ledger_count(global, read, now - window.span, now) {
            Err(why) => Err(why),
            Ok((cases, _)) => {
                let out = lookrun::count_answer_text(window, now - window.span, now, cases);
                // The row named a bound and the count broke it: the reading RAN and counted, and the count disagrees.
                if let Some(at_most) = window.at_most.filter(|at_most| cases > *at_most) {
                    otherwise = Some(format!("{cases} cases, its row says at most {at_most}"));
                }
                Ok(Some(lookrun::Ran { rc: 0, out, err: String::new() }))
            }
        },
        Some(lookrun::Reading::Event(read)) => match lookrun::ledger_count(global, read, at, now) {
            Err(why) => Err(why),
            // Zero cases is never a pass: nothing having happened is not seen, never good. The reason stands on the
            // row and closes nothing; the liveseen ask calls the owner.
            Ok((0, _)) => {
                otherwise = Some("nothing has happened since the row's commit went live".to_owned());
                Ok(Some(lookrun::Ran { rc: 0, out: lookrun::event_answer_text(0, None), err: String::new() }))
            }
            Ok((cases, newest)) => Ok(Some(lookrun::Ran { rc: 0, out: lookrun::event_answer_text(cases, newest), err: String::new() })),
        },
    };
    // Three outcomes, never two: could not run (an `Err`, no reading, or a non-zero `rc`) is NOT a run that missed.
    let text = match &ran {
        Err(why) => lookrun::could_not_run_text(look, why),
        Ok(None) => lookrun::moment_look_not_run_text(look)
            .or_else(|| lookrun::unholdable_look_not_run_text(look))
            .unwrap_or_else(|| lookrun::reason_text(look, &None, "the reading cannot be run as written")),
        Ok(Some(r)) if r.rc != 0 => lookrun::failed_run_text(look, r),
        // A ledger that RAN and counted, and whose count is not what the row said: its own reason, with what it
        // counted named. Never "could not run" — the reading worked.
        Ok(_) if otherwise.is_some() => lookrun::reason_text(look, &None, &otherwise.take().unwrap_or_default()),
        Ok(Some(r)) if !lookrun::answer_holds(&r.out, r.rc, &look.must) => {
            lookrun::reason_text(look, &Some(r.clone()), "the answer did not hold the words its row names")
        }
        Ok(Some(r)) => lookrun::seen_text(look, r),
    };
    let wrote = lookrun::write_comment(global, settings, owed, &text, now)?;
    // The mark is the look's attempt at this live version. A guard refusal leaves it out, so the look stands owed and
    // is tried again at the next version. A repeat of the same answer (Written::Same) still tells this version: the
    // words are already on the row, so nothing is written again, but the look is not run a second time within it.
    Ok(matches!(wrote, lookrun::Written::Wrote | lookrun::Written::Same).then(|| owed.mark.clone()))
}

/// Deliver one keyed live-version page once per author, over the rows still owed an ask.
pub fn pass(live_rows: &[Live], told: &mut BTreeSet<String>, tell: &Tell, live: &str, at: f64, gap_s: f64) -> Result<Vec<String>, String> {
    let (mut sent, mut failed) = (Vec::new(), Vec::new());
    let mut by_author: BTreeMap<&str, Vec<&Live>> = BTreeMap::new();
    for row in live_rows.iter().filter(|r| owed(r, told, at) && r.waits_on.is_none()) {
        by_author.entry(&row.author).or_default().push(row);
    }
    for (author, rows) in &by_author {
        let key = format!("bones/liveseen/{author}@{live}");
        if told.contains(&key) || within_gap(told, author, at, gap_s) {
            continue;
        }
        let text = message_text(author, live, rows, at);
        match tell_once(tell, told, author, &text, key, rows[0].id.as_str()) {
            Ok(Some(key)) => {
                sent.push(key);
                if gap_s > 0.0 {
                    told.insert(gap_mark(author, at));
                }
                for row in rows {
                    let (asked, asked_at, reminded) = marks(row, at);
                    if told.insert(asked.clone()) {
                        told.insert(asked_at);
                    } else {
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

/// The rows an ask of this pass names, each with the short sha it was asked for: its own `- ID (title) sha SHA:` lines.
fn asked_rows(text: &str) -> Vec<(&str, &str)> {
    text.lines()
        .filter_map(|line| {
            let (id, rest) = line.strip_prefix("- ")?.split_once(" (")?;
            let sha = rest.split(") sha ").skip(1).filter_map(|after| after.split_once(':')).map(|(sha, _)| sha).find(|sha| is_bare_hex_sha(sha))?;
            Some((id, sha))
        })
        .collect()
}

fn ask_done(rows: &BTreeMap<String, Arc<Map<String, Value>>>, author: &str, text: &str, sent: &str) -> Option<String> {
    let sent = crate::clock::parse_stamp(sent)?;
    let named = asked_rows(text);
    let done = |(id, sha): &(&str, &str)| {
        rows.get(*id).is_some_and(|row| {
            row_ended(row) || !crate::finished::trunk_commit(row).is_some_and(|(_, full)| full.starts_with(sha)) || answered(row, author, sent) != Answer::None
        })
    };
    (!named.is_empty() && named.iter().all(done)).then(|| {
        let ids: Vec<&str> = named.iter().map(|(id, _)| *id).collect();
        format!("bones: each row this ask names is answered or closed: {}", ids.join(", "))
    })
}

pub fn close_answered(rows: &BTreeMap<String, Arc<Map<String, Value>>>, told: &BTreeSet<String>, close: &CloseAsks) -> Result<(), String> {
    let authors: BTreeSet<&str> = told.iter().filter_map(|key| Some(key.strip_prefix("bones/liveseen/")?.split_once('@')?.0)).collect();
    let failed: Vec<String> = authors
        .into_iter()
        .filter_map(|author| close(author, &|text, sent| ask_done(rows, author, text, sent)).err().map(|why| format!("{author}: {why}")))
        .collect();
    if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
}

/// Mount the tick.
pub fn mount(bones: &Bones, global: &Path, binds: Binds) -> Result<(), String> {
    let global = global.to_path_buf();
    let Binds { rows, tell, question, close } = binds;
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
            let shown_rows = live_rows(&global, &rows, &live, now, &k, super::idleassigned::STANDDOWN_LIFT_S);
            let told_before = told.len();
            let mut changed = false;
            let mut faults = Vec::new();
            match kept_pass(&global, &shown_rows, told, &tell, &live, now, k.tell_gap_s) {
                Ok(sent) if sent.is_empty() => {}
                Ok(_) => changed = true,
                Err(why) => faults.push(why),
            }
            let told_asks = told.len();
            if let Err(why) = ask_after(&rows, told, &tell) {
                faults.push(why);
            }
            changed |= told.len() != told_asks;
            if let Err(why) = close_answered(&rows, told, &close) {
                faults.push(format!("an answered ask did not close ({why})"));
            }
            match crate::settings::Settings::load(&global) {
                Ok(settings) => {
                    let owners: Vec<String> = settings.owner_names.clone();
                    let looks = owed_looks(&rows, &shown_rows, &owners, told, &live, settings.liveseen.look_max_rows);
                    for look in &looks {
                        match run_one_look(&global, &settings, look, &live, now, question.as_ref()) {
                            Ok(Some(mark)) => {
                                told.insert(mark);
                                changed = true;
                            }
                            Ok(None) => {}
                            Err(why) => faults.push(format!("a look did not run ({why})")),
                        }
                    }
                    match crate::close_proposal::drop_expired_event_looks(&global, &settings, &rows, now) {
                        Ok(dropped) if !dropped.is_empty() => changed = true,
                        Ok(_) => {}
                        Err(why) => faults.push(format!("expired event looks did not drop ({why})")),
                    }
                }
                Err(why) => faults.push(format!("the settings did not read ({why})")),
            }
            if let Err(why) = persist_told(&global, told, told_before) {
                faults.push(why);
            }
            if !faults.is_empty() {
                return (k.look_s, Outcome::Failed(faults.join("; ")));
            }
            if changed {
                (k.look_s, Outcome::Changed)
            } else {
                (k.look_s, Outcome::Unchanged)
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
        let k = Knobs::of(&Map::from_iter([(ENABLED.to_owned(), json!(false))]));
        assert!(!k.enabled);
        assert_eq!(k.look_s, LOOK_S_DEFAULT);
        assert_eq!(k.horizon_s, HORIZON_H_DEFAULT * 3600.0);
    }

    const PART_SEEN: &str = "SEEN IN PART on a test agent, server live 3cd00404b322 (the agent's process started under 9b7cac6d9cf7). Plant 1: watch stopped 7:00:34 PM PT 12-25, keeper typed 7:01:18, agent did not arm (my stop order said \"do nothing else\"; my fault), armed 7:03:47 on my ask. Plant 2 (order without that): stopped 7:06:54; through 7:17:17 the keeper typed nothing, no sign in seat-dots.json, watch dead. At 7:11:59 the census wrote beacons/demobf-1225.stopped.json \"beacon reached its own declared cap and exited (cap expiry) inside the re-arm grace\": wrong, it was ended by TaskStop. INFERRED, not proven: the keeper's one line per spell was used by plant 1 (rearm_verify_s 1800). Told: room seats got \"DEAF SEAT demobf-1225 — unreachable for 4m\" (header 7:01 PM) and a mend \"FYI, nothing to do ... no longer PROVEN unreachable (WAKING)\" at 7:11 PM. NOT MET.";
    const NOT_MET: &str = "NOT MET: helper of fleet-demokd-expert, one restart of test agent demobf-1225, asked 8:11:32 PM PT 12-25, live 737f9e4f16e3, I ran \"fleet seat relaunch demobf-1225 --why test\" on it idle, reading where, state and the default Agents page about every 3 s. where/state: \"Listening\" 8:11:32-8:12:37 (exit dialog confirmed 8:12:08); \"Restarting - it is restarting since 2026-12-26T04:11:37Z, asked by fleet-demokd-expert\" 8:12:40-8:12:43; \"Restarting - it is restarting since 2026-12-26T04:12:42Z, asked by seat-wake\" 8:12:46 (the since and asker change); \"Unknown (unresolved: program) - could not resolve program - no process runs under its name, but it was seen in chat 101 s ago (chat.roster_quiet_s 900), so it is not called dead\" 8:12:49-8:12:58, while the new process was already up (first turn 8:12:49, first answer 8:12:51); \"Working\" from 8:13:01, Listening from 8:13:16. Page: no row 8:11:32-8:12:01 (idle, before the exit), then \"Listening\" at every read 8:12:04-8:14:01, never \"Restarting\", also while where and state said Restarting. Never Crashed or Asleep. Not tried: a restart that does not come back.";

    const PART_SEEN_LINE: &str = "IN PART on a test agent, server live 3cd00404b322 (the agent's process started under 9b7cac6d9cf7). Plant 1: watch stopped 7:00:34 PM PT 12-25, keeper typed 7:0";
    const NOT_MET_LINE: &str = "helper of fleet-demokd-expert, one restart of test agent demobf-1225, asked 8:11:32 PM PT 12-25, live 737f9e4f16e3, I ran \"fleet seat relaunch restart";

    #[test]
    fn a_partial_look_and_a_seen_before_the_commit_are_no_answer() {
        for text in [PART_SEEN, NOT_MET] {
            assert!(matches!(answer_of(text), Some(Answer::NotSeen(_))), "must read as what lacks: {text}");
        }
        let Answer::NotSeen(missing) = answer_of(PART_SEEN).unwrap() else { unreachable!() };
        assert_eq!(missing, PART_SEEN_LINE);
        let Answer::NotSeen(missing) = answer_of(NOT_MET).unwrap() else { unreachable!() };
        assert_eq!(missing, NOT_MET_LINE);
        // A whole SEEN after the commit still counts, and so does what lacks after it.
        let whole = "SEEN: I ran fleet seat where, it said \"Restarting\"";
        assert_eq!(answer_of(whole), Some(Answer::Seen));
        for text in ["blocked", "blocked: waiting on the release", "blocked --note the door refused", "BLOCKED"] {
            assert_eq!(answer_of(text), Some(Answer::Blocked), "must read as blocked: {text}");
        }
        assert_eq!(answer_of("blocker: not this"), None, "a word merely starting with blocked is no answer");
        // answered() reads the answer the closing door reads, and only one written since the commit it names.
        let row = |by: &str, comments: Vec<(&str, f64)>| {
            let mut rec = serde_json::Map::new();
            rec.insert("comments".into(), json!(comments.into_iter().map(|(text, at)| json!({"by": by, "at": at, "text": text})).collect::<Vec<_>>()));
            rec
        };
        let commit_at = 1_000.0;
        // At the commit or prior close itself, neither the close nor the reminder has newer proof.
        let equal = row("seat-o", vec![(whole, commit_at)]);
        assert!(!has_proved_seen(&equal, commit_at));
        assert_eq!(answered(&equal, "seat-o", commit_at), Answer::None);
        // A program can supply evidence for the seat to close on, never the seat's own reply.
        let mut program = row(lookrun::LOOK_BY_PUB, vec![("SEEN: I ran question main, it said \"green\"", commit_at + 1.0)]);
        program.insert("look".into(), json!("question main"));
        program.insert("look_must".into(), json!("green"));
        assert!(has_proved_seen(&program, commit_at));
        assert_eq!(answered(&program, "seat-o", commit_at), Answer::None);
        let hand = row("seat-o", vec![(whole, commit_at + 1.0)]);
        assert!(!has_proved_seen(&hand, commit_at), "a hand-written SEEN proves nothing of the program's look");
        // The hand SEEN still does what it always did: it is the author's answer, so the ask offers the close.
        assert_eq!(answered(&hand, "seat-o", commit_at), Answer::Seen);
        let cases: Vec<(Map<String, Value>, &str, f64, Answer)> = vec![
            // An old SEEN of the author stands no longer: the commit is newer than it.
            (row("seat-o", vec![("SEEN: I ran it, it said \"ok\"", 900.0)]), "seat-o", commit_at, Answer::None),
            // The same SEEN after the commit is a whole look, as it was before.
            (row("seat-o", vec![("SEEN: I ran it, it said \"ok\"", 1_100.0)]), "seat-o", commit_at, Answer::Seen),
            // A "NOT MET:" after the commit takes the row back, whatever stood before it.
            (row("seat-o", vec![("SEEN: I ran it, it said \"ok\"", 900.0), (NOT_MET, 1_100.0)]), "seat-o", commit_at, Answer::NotSeen(NOT_MET_LINE.into())),
            // "SEEN IN PART" is what lacks, never a look offered for its close.
            (row("seat-o", vec![(PART_SEEN, 1_100.0)]), "seat-o", commit_at, Answer::NotSeen(PART_SEEN_LINE.into())),
            // Another seat's SEEN is not this author's answer.
            (row("seat-p", vec![("SEEN: I ran it, it said \"ok\"", 1_100.0)]), "seat-o", commit_at, Answer::None),
            (row("seat-o", vec![("blocked --note the door refused", 1_100.0)]), "seat-o", commit_at, Answer::Blocked),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .enumerate()
            .filter(|(_, (row, by, since, want))| answered(row, by, *since) != *want)
            .map(|(i, (row, by, since, want))| format!("case {i} since {since}: want {want:?} got {:?}", answered(row, by, *since)))
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
        // With no commit time at hand the notice asks as before, only never a partial look.
        assert_eq!(answered(&row("seat-o", vec![(PART_SEEN, 900.0)]), "seat-o", 0.0), Answer::NotSeen(PART_SEEN_LINE.into()));

        // cured_by_words / awaits_look: unowned, after_freed, and past-horizon rows must not stay hidden forever.
        let now = 2_000_000.0;
        let cured = |extra: Value| {
            let mut rec = json!({"owner": "seat-o", "next": "cured on main by d88a8fb9c63: done", "created": now - 60.0});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() { rec[k] = v; }
            let Value::Object(rec) = rec else { unreachable!() };
            rec
        };
        assert!(awaits_look(&cured(json!({})), now), "owned fresh cured-by-words row awaits its look");
        assert!(!awaits_look(&cured(json!({"owner": ""})), now), "unowned cured-by-words row must not hide");
        assert!(!awaits_look(&cured(json!({"after_freed": now - 10.0})), now), "freed --after live:<sha> row must not hide");
        assert!(!awaits_look(&cured(json!({"created": now - HORIZON_H_DEFAULT * 3600.0 - 1.0})), now), "stale cured-by-words row past horizon must not hide");
        assert!(!awaits_look(&cured(json!({"created": now - HORIZON_H_DEFAULT * 3600.0 - 1.0, "touched": now})), now), "a touch must not restart the horizon of a cured `next` written past it");
        // The same row with the stamp the door writes when it changes `next`: fresh words still await their look.
        assert!(awaits_look(&cured(json!({"created": now - HORIZON_H_DEFAULT * 3600.0 - 1.0, "touched": now, "next_at": now - 60.0})), now), "cured `next` written inside the horizon awaits its look");
    }

    #[test]
    fn a_not_seen_note_on_an_ended_row_is_no_wrong_end() {
        assert_eq!(wrong_end_reason("NOT SEEN live (no SEEN recorded)"), None);
        assert_eq!(wrong_end_reason("NOT SEEN: the button is gone"), Some("NOT SEEN: the button is gone".to_owned()));
        // Kept: the awaited event, the bare prefix, and every punctuation verdict still read as a wrong end.
        let because = wrong_end_reason("NOT SEEN because the deploy is live").unwrap();
        assert!(is_because_reason(&because), "{because}");
        assert_eq!(because, "NOT SEEN because the deploy is live");
        for text in ["NOT SEEN", "NOT SEEN ", "NOT MET", "NOT SEEN, the button is gone", "NOT SEEN - the button is gone", "NOT SEEN. the button is gone"] {
            assert!(wrong_end_reason(text).is_some(), "must stay a wrong end: {text}");
        }
        // The close door's reader is unchanged: the note still reads as a NOT SEEN answer on an open row.
        assert!(matches!(answer_of("NOT SEEN live (no SEEN recorded)"), Some(Answer::NotSeen(_))));
        // The note answer names only the plain-word form.
        assert!(not_prefix_note("NOT SEEN live (no SEEN recorded)"));
        assert!(not_prefix_note("NOT MET the page never loaded"));
        for text in ["NOT SEEN: the button is gone", "NOT SEEN because the deploy is live", "NOT SEEN", "SEEN: I ran it, it said \"ok\"", "a plain comment"] {
            assert!(!not_prefix_note(text), "must not read as a note: {text}");
        }
    }

    /// danger: reached-people: without this a bare SEEN closes work nobody tried.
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
            PART_SEEN, NOT_MET,
            // Tree-only test runs (14965, 14601, 15154, 15194, 15206): test runs prove the tree, not the live version.
            "SEEN: I ran fab test, it said exit 0",
            "SEEN: I ran `fab test --repo . -- cargo test -p fleetd-tasks`, it said \"86 passed, 0 failed\"",
            "SEEN: I ran `fab test --repo . -- sh -c \"cd checks && go test -run TestDeadPart ./...\"` (job job_cb7783069348d4ad55a48c63), it said \"ok github.com/akapug/fleet/checks 4.525s\"",
            "SEEN: I ran `fab test --repo . -- cargo test -p fleetd-tasks --test suite a_probe` (job_3ed85f6e951e03a74ba3ca8c), it printed \"ok\", 1 passed 0 failed",
            "SEEN: I ran `fab test --repo . -- cargo test -p fleetd-tasks`, it said \"test result: ok. 172 passed\" and fab said Green",
            "SEEN: I ran `go test ./...`, it said \"ok checks 1.2s\"",
        ];
        for s in bad {
            assert!(!seen_with_proof(s), "must reject zero-proof SEEN: {s}");
        }
        let good = [
            "SEEN: I ran X, it said \"Y\"",
            "SEEN: `fleet doctor` -> 0 faults",
            "SEEN: ran fleet capacity board -> 0 stuck seats",
            "SEEN: ran fleetc hook status -> 3 hooks active",
            "SEEN: ran python3 scripts/probe.py -> 42 rows",
            "SEEN: ran curl -s localhost:8080/health -> 200 healthy",
            "SEEN: ran fab release export --check -> 0 diffs",
            "SEEN: ran fleet store noise -> 0 noisy keys",
            // Mixed: fab test mentioned alongside a real live command/artifact still counts.
            "SEEN: I ran `fab test --repo . -- cargo test`, it said \"1 passed\". I ran `python3 -I probe.py`, it said \"0 faults\"",
        ];
        for s in good {
            assert!(seen_with_proof(s), "must accept real SEEN: {s}");
        }
        // Criterion-gated test run: rejected with TREE_TEST_LACK on non-test rows, accepted when criterion speaks of a test.
        let non_test = Map::from_iter([("criteria".into(), json!(["reach also names code whose only callers are tests; fleet q shows the count"]))]);
        let test_row = Map::from_iter([("criteria".into(), json!(["passes cargo test -p fleetd-tasks --lib paused"]))]);
        let tree_seen = "SEEN: I ran `fab test --repo . -- cargo test -p fleetd-tasks`, it said \"86 passed, 0 failed\"";
        assert_eq!(seen_lack(&non_test, tree_seen), Some(TREE_TEST_LACK));
        assert_eq!(seen_lack(&test_row, tree_seen), None);

        // A SEEN that says of itself "would have been the same" (any case) is no look, even with an act+output or a test criterion.
        for same in [
            r#"SEEN: I ran `fleet doctor`, it said "0 faults" (would have been the same without the fix)"#,
            r#"SEEN: I ran `fleet q dead-parts`, it said "207" — WOULD HAVE BEEN THE SAME before this change"#,
            r#"SEEN: I ran `fab test --repo . -- cargo test -p fleetd-tasks`, it said "86 passed" (Would Have Been The Same)"#,
        ] {
            assert!(!seen_with_proof(same), "must reject SEEN saying would have been the same: {same}");
            for row in [&non_test, &test_row] {
                let lack = seen_lack(row, same).expect("must return a lack reason");
                assert!(lack.contains("would have been the same"), "lack must explain why: {lack:?}");
            }
        }
        assert_eq!(seen_lack(&non_test, "NOT SEEN: output would have been the same without the change"), None);
        assert_eq!(seen_lack(&non_test, "note: output would have been the same before"), None);
    }

    #[test]
    fn a_land_where_seen_alone_is_no_look() {
        let row = Map::from_iter([("criteria".into(), json!(["the watch names the slow call and its p95"]))]);
        for only in [
            "SEEN: fleet land where 829ae312f316: landed on main",
            r#"SEEN: I ran "fleet land where 829ae312f316", it said "landed as 829ae312f316 on main""#,
            "SEEN: `fleet land where 829ae312f316` -> landed on main",
            "SEEN: fleet land heads 829ae312f316 -> on main, tests behind green",
            "SEEN: I ran fleet land read 829ae312f316, it said \"on main\"",
        ] {
            assert!(!seen_with_proof(only), "must reject a land-where-only SEEN: {only}");
        }
        // The same, with an answer: what it lacks is named as the land words it is.
        for answered in [
            r#"SEEN: I ran "fleet land where 829ae312f316", it said "landed as 829ae312f316 on main""#,
            "SEEN: fleet land heads 829ae312f316 -> on main, tests behind green",
            "SEEN: I ran fleet land read 829ae312f316, it said \"on main\"",
        ] {
            assert_eq!(seen_lack(&row, answered), Some(LAND_ONLY_LACK), "{answered}");
        }
        // Keep: this act AND another one.
        for both in [
            r#"SEEN: I ran "fleet land where 829ae312f316", it said "landed on main". I ran fab job log job_abc, it said "1 passed""#,
            "SEEN: fleet land where 829ae312f316 says on main; `fleet doctor` -> 0 faults",
        ] {
            assert_eq!(seen_lack(&row, both), None, "{both}");
            assert!(seen_with_proof(both), "must accept a land act beside another act: {both}");
        }
        // Other `fleet` verbs are untouched: only `land where|heads|read` say nothing.
        assert_eq!(seen_lack(&row, r#"SEEN: I ran "fleet land status 829ae312f316", it said "held""#), None);
        assert_eq!(seen_lack(&row, r#"SEEN: I ran "fleet land enter lane/x", it said "entered""#), None);
        // `fleet land heads --at SHA` reads the live engine for that commit: it is a live command, not the words
        // that say it is on main.
        let engine = r#"SEEN: I ran "fleet land heads 829ae312f316 --at 829ae312f316", it said "no test red""#;
        assert_eq!(seen_lack(&row, engine), None, "{engine}");
        // A row whose criterion is about the landing itself takes the land words as its look.
        let landing = Map::from_iter([("criteria".into(), json!(["the lane landed on main and its tests are green"]))]);
        for seen in [
            r#"SEEN: I ran "fleet land heads 829ae312f316", it said "on main""#,
            "SEEN: fleet land where 829ae312f316 -> landed on main",
        ] {
            assert_eq!(seen_lack(&landing, seen), None, "{seen}");
        }
        // What it owes is still its answer: a land SEEN on a landing row that says nothing of what came back
        // owes that, and is refused, not passed.
        for noanswer in ["SEEN: fleet land where 829ae312f316", "SEEN: fleet land where 829ae312f316: landed on main"] {
            assert_eq!(seen_lack(&landing, noanswer), Some(NO_ANSWER_LACK), "{noanswer}");
        }
        // A row whose criterion is about something else is not answered by the land words, whatever word of the
        // landing rides along in it: "live" there names the endpoint, not the landing.
        for p95 in [
            "the live endpoint's p95 stays under 200ms",
            "the main endpoint's p95 stays under 200ms",
            "the p95 on main stays under 200ms",
        ] {
            let row = Map::from_iter([("criteria".into(), json!([p95]))]);
            for seen in [
                "SEEN: fleet land where 829ae312f316: on main",
                "SEEN: fleet land heads 829ae312f316 -> on main",
            ] {
                assert!(seen_lack(&row, seen).is_some(), "must refuse a land SEEN on {p95}: {seen}");
            }
        }
    }

    #[test]
    fn a_run_time_criterion_accepts_a_test_run_seen() {
        let tree_seen = "SEEN: I ran `fab test --repo . -- cargo test -p fleetd-tasks`, it said \"86 passed, 0 failed\"";
        let run_row = Map::from_iter([(
            "criterion".into(),
            json!("the row names why the run takes 194 s instead of 39 s, with the two job numbers read, and either the run is back under 60 s or the row says why the cost is right"),
        )]);
        assert_eq!(seen_lack(&run_row, tree_seen), None, "a run-time criterion must accept the test run SEEN");
        // What it refuses still: a criterion speaking of neither a test nor a run.
        let plain = Map::from_iter([("criteria".into(), json!(["reach also names code whose only callers are tests; fleet q shows the count"]))]);
        assert_eq!(seen_lack(&plain, tree_seen), Some(TREE_TEST_LACK), "a non-run-time criterion still refuses");
        assert!(!criterion_speaks_of_a_run(&plain));
        assert!(criterion_speaks_of_a_run(&run_row));
        let back = Map::from_iter([("criteria".into(), json!(["the two job numbers are read, the run is back under 60 s"]))]);
        assert!(criterion_speaks_of_a_run(&back));
        let readme = Map::from_iter([("criteria".into(), json!(["the README names every verb"]))]);
        assert!(!criterion_speaks_of_a_run(&readme));
        // A bare run-time figure names a latency bound, not a test run: it still refuses the SEEN.
        let bound = Map::from_iter([("criteria".into(), json!(["a message reaches the woken agent in 30 s"]))]);
        assert!(!criterion_speaks_of_a_run(&bound));
        assert_eq!(seen_lack(&bound, "SEEN: I ran `cargo test -p fleetd-chat`, it said \"9 passed\""), Some(TREE_TEST_LACK));

    }

    #[test]
    fn fab_client_row_accepts_a_fab_test_seen() {
        let tree_seen = "SEEN: I ran `fab test --repo . -- cargo test -p fleetd-fab`, it said \"86 passed, 0 failed\"";
        let fab_ref = Map::from_iter([("refs".into(), json!(["rust/crates/fleetd-fab/src/lib.rs"]))]);
        let fab_criterion = Map::from_iter([("criterion".into(), json!("the go/fabclient client runs `fab test` on the landed tip"))]);
        let plain = Map::from_iter([("refs".into(), json!(["rust/crates/fleetd-chat/src/stopread.rs"]))]);
        assert_eq!(seen_lack(&fab_ref, tree_seen), None, "a ref naming fleetd-fab accepts the fab test SEEN");
        assert_eq!(seen_lack(&fab_criterion, tree_seen), None, "a criterion naming go/fabclient accepts the fab test SEEN");
        assert_eq!(seen_lack(&plain, tree_seen), Some(TREE_TEST_LACK), "a row naming neither refuses the fab test SEEN");
        assert!(row_names_fab_client(&fab_ref));
        assert!(row_names_fab_client(&fab_criterion));
        assert!(!row_names_fab_client(&plain));
    }

    #[test]
    fn a_tree_criterion_takes_a_git_read_of_main_as_seen() {
        let tree = Map::from_iter([("criteria".into(), json!(["git grep -n record_census -- rust/crates/fleetd-hooks finds nothing"]))]);
        let live = Map::from_iter([("criteria".into(), json!(["fab task close in rust/crates/fleetd-tasks/src/verbs.rs answers in words"]))]);
        for seen in [
            r#"SEEN: I ran git grep -n record_census origin/main -- rust/crates/fleetd-hooks, it said nothing, rc=1"#,
            r#"SEEN: I ran git show origin/main:scripts/a.py, it said "if hit.get(changed_main)""#,
        ] {
            assert_eq!(seen_lack(&tree, seen), None, "{seen}");
            assert_eq!(seen_lack(&live, seen), Some(GIT_ONLY_LACK), "{seen}");
        }
    }

    #[test]
    fn a_tree_criterion_must_account_for_every_requirement() {
        let git = r#"SEEN: I ran git show origin/main:queue.rs, it said "fn restore()""#;
        let live = r#"SEEN: I ran fleet q queue, it said "3 pending after restart""#;
        let restart = "After restart queue.rs restores pending work";
        let tree = "restore stands in queue.rs";
        for row in [
            json!({"criterion": restart}),
            json!({"criterion": "queue.rs:42"}),
            json!({"refs": ["queue.rs"]}),
            json!({"criteria": [tree, restart]}),
            json!({"criteria": [tree], "criterion": restart}),
            json!({"criteria": [tree, null]}),
            json!({"criterion": "restore stands in queue.rs and pending work resumes"}),
            json!({"criterion": "git grep old finds nothing; pending work resumes"}),
            json!({"criterion": "git grep old finds nothing and cargo test passes"}),
            json!({"criteria": ["git grep old finds nothing", "cargo test passes"]}),
        ] {
            let row = row.as_object().unwrap();
            assert_eq!(seen_lack(row, git), Some(GIT_ONLY_LACK), "{row:?}");
            assert_eq!(seen_lack(row, live), None, "{row:?}");
        }
        let mixed = json!({"criteria": ["git grep old finds nothing", "cargo test passes"]});
        let tested = format!("{git}. I ran cargo test, it printed \"86 passed\"");
        assert_eq!(seen_lack(mixed.as_object().unwrap(), &tested), None);
        for row in [
            json!({"criterion": tree}),
            json!({"criteria": ["scripts/a.py holds no old_name", "OLD is gone from x.go."]}),
            json!({"criterion": "git show origin/main:queue.rs contains restore"}),
            json!({"criterion": "git ls-tree origin/main lists queue.rs"}),
        ] {
            assert_eq!(seen_lack(row.as_object().unwrap(), git), None, "{row}");
        }
    }

    #[test]
    fn a_gone_from_main_criterion_counts_a_look_that_read_main() {
        let cut = json!({"criterion": "the listed 150 files (4934 lines) of piece-03.txt are gone from main and nothing else is deleted, landed with its checks green"});
        let cut = cut.as_object().unwrap();
        let seen = r#"SEEN: I ran git ls-tree -r --name-only origin/main | grep -c -F -x -f piece-03.txt, it said "0""#;
        assert_eq!(seen_lack(cut, seen), None, "{seen}");
        let live = json!({"criterion": "fleet q shows no such row"});
        let live = live.as_object().unwrap();
        assert_eq!(seen_lack(live, seen), Some(GIT_ONLY_LACK), "{seen}");
        // fleet-demofc-devin's read on the first cut: a token carrying punctuation ("main,"), an adverb between the
        // words ("are now gone from main") and "were" for the aux all missed a bare-token match.
        for cut in [
            "the listed files are gone from main, and nothing else is deleted",
            "the listed files are now gone from main",
            "the listed files were gone from main",
        ] {
            let row = json!({"criterion": cut});
            assert_eq!(seen_lack(row.as_object().unwrap(), seen), None, "{cut}");
        }
    }

    #[test]
    fn a_tree_read_cannot_supply_a_second_act_or_its_answer() {
        let row = |criteria| Map::from_iter([("criteria".into(), criteria)]);
        let live = row(json!(["After restart queue.rs restores pending work"]));
        let tree = row(json!(["git grep old finds nothing"]));
        let both = row(json!(["git grep old finds nothing", "cargo test passes"]));
        for git in [
            r#"SEEN: I ran git grep 'fleet q queue' origin/main, it said "fleet q queue""#,
            r#"SEEN: I ran git show origin/main:queue.rs, it said "fleet q queue""#,
            r#"SEEN: `git grep 'fleet q queue' origin/main` -> queue.rs:32"#,
            r#"SEEN: I ran git show origin/main:queue.rs, it said "a; I ran cargo test, it printed 86 passed""#,
        ] {
            assert_eq!(seen_lack(&live, git), Some(GIT_ONLY_LACK), "{git}");
            assert_eq!(seen_lack(&tree, git), None, "{git}");
            assert_eq!(seen_lack(&both, git), Some(GIT_ONLY_LACK), "{git}");
            assert!(seen_lack(&live, &format!("{git}. I ran fleet q queue")).is_some());
            assert!(seen_lack(&live, &format!(r#"{git}; I ran "fleet q queue""#)).is_some());
            let run = r#"I ran "fleet q queue", it said "3 pending""#;
            assert_eq!(seen_lack(&live, &format!("{git}, then {run}")), None);
            assert_eq!(seen_lack(&live, &format!(r#"{git}; "fleet q queue" -> 3 pending"#)), None);
            assert_eq!(seen_lack(&live, &format!("{git}. {run}")), None);
            assert_eq!(seen_lack(&live, &format!("SEEN: {run}; {git}")), None);
            assert_eq!(seen_lack(&both, &format!(r#"{git}; I ran "cargo test", it printed "86 passed""#)), None);
        }
    }

    #[test]
    fn a_refused_seen_names_the_part_it_could_not_read() {
        let row = Map::new();
        let git = r#"SEEN: I ran git for-each-ref, it said "warning: ignoring broken ref refs/heads/main" on stderr. Exit 0."#;
        assert_eq!(seen_lack(&row, git), Some(GIT_ONLY_LACK));
        assert_eq!(seen_lack(&row, "SEEN: I ran fleet status on it"), Some(NO_ANSWER_LACK));
        assert_eq!(seen_lack(&row, r#"SEEN: the page read "seven rows""#), Some(NO_COMMAND_LACK));
        assert_eq!(seen_lack(&row, "SEEN: live, criterion met"), Some(BARE_SEEN_LACK));
    }

    #[test]
    fn a_reading_row_closes_with_file_line_and_a_sha_row_is_refused() {
        // A reading row: no observed trunk commit (trunk_commit returns None).
        let reading_row = json!({"criteria": ["the file at src/main.rs:42 says hello"]});
        let reading_row = reading_row.as_object().unwrap();
        // grep's own output line: path:line:content. This is the tester's case (RUN 2).
        let grep = r#"SEEN: I ran "git grep CHAT_QUIET_DAYS origin/main -- rust/crates/fleetd-console/src/chat.rs", it said "rust/crates/fleetd-console/src/chat.rs:2356:const CHAT_QUIET_DAYS: f64 = 1.0;""#;
        assert_eq!(seen_lack(reading_row, grep), None, "grep's path:line:content line closes a reading row");

        // A row that names a sha (has observed trunk commit): the guard does not fire, so the git read is refused.
        let sha_row = json!({
            "criteria": ["the file at src/main.rs:42 says hello"],
            "observed": {"rank": "measured", "commit": {"repo": "/repo", "sha": "abcdef1234567890abcdef1234567890abcdef12"}}
        });
        let sha_row = sha_row.as_object().unwrap();
        assert_eq!(seen_lack(sha_row, grep), Some(GIT_ONLY_LACK), "a sha row still owes the live command");

        // A bare path:line is no citation of what stands there (tester RUN 3): a time and a grep arrow.
        let bare = Map::new();
        assert_eq!(seen_lack(&bare, r#"SEEN: `git grep 'fleet q queue' origin/main` -> queue.rs:32"#), Some(GIT_ONLY_LACK));
        assert_eq!(seen_lack(&bare, r#"SEEN: the log said "12:30""#), Some(NO_COMMAND_LACK));
        // Clock times, ISO timestamps, compiler col:error lines, and cross-line empty citations must NOT pass.
        assert_eq!(seen_lack(reading_row, r#"SEEN: checked at 10:39:12, it said "ok""#), Some(NO_COMMAND_LACK));
        assert_eq!(seen_lack(reading_row, r#"SEEN: checked at 2026-12-31T06:39:56, it said "ok""#), Some(NO_COMMAND_LACK));
        assert_eq!(seen_lack(reading_row, r#"SEEN: build said "src/main.rs:42:5: error: mismatched types""#), Some(NO_COMMAND_LACK));
        assert_eq!(seen_lack(reading_row, "SEEN: it said \"src/main.rs:42:\nnext line\""), Some(NO_COMMAND_LACK));
    }

    /// goal/12: the per-row commit-time read is the shared immutable `revlist_cache::commit_time_opt` — the same
    /// epochs `git show -s --format=%ct` answers, and a repeat look over the same shas starts no git at all
    /// (the per-pass loop's items x time cost is gone; a first sight still reads once).
    #[test]
    fn commit_time_reads_the_same_epochs_and_repeats_start_no_git() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-live-ct-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&dir)
                .args(["-c", "user.email=t@t", "-c", "user.name=t"]).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        let mut shas = Vec::new();
        for (i, epoch) in [1_700_000_000i64, 1_700_000_100].iter().enumerate() {
            let mut cmd = std::process::Command::new("git");
            cmd.arg("-C").arg(&dir).args(["-c", "user.email=t@t", "-c", "user.name=t", "commit", "--allow-empty", "-m"]).arg(format!("c{i}"))
                .env("GIT_AUTHOR_DATE", format!("@{epoch} +0000")).env("GIT_COMMITTER_DATE", format!("@{epoch} +0000"));
            assert!(cmd.output().unwrap().status.success());
            shas.push(git(&["rev-parse", "HEAD"]));
        }
        let g = crate::git::Git { timeout: std::time::Duration::from_secs(30) };
        // Identical to the bare per-sha read it replaces (the epoch set above is what `git show` prints).
        for (sha, epoch) in shas.iter().zip([1_700_000_000f64, 1_700_000_100.0]) {
            assert_eq!(commit_time(&g, &dir, sha), Some(epoch));
        }
        let before = crate::git::thread_git_execs();
        for sha in &shas {
            assert!(commit_time(&g, &dir, sha).is_some());
        }
        assert_eq!(crate::git::thread_git_execs() - before, 0, "a repeat pass over the same shas still spawned git");
        assert_eq!(commit_time(&g, &dir, &"f".repeat(40)), None, "a sha the repo does not know reads None");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
