//! ONE judge read by every door (`board::startable_mask`, `lanefill_read_seat` & launch, `rowmove`,
//! `planlead`, and `handoff`).
//!
//! Settings (all `tasks.*` in `shipped_fleet.json`):
//! - `tasks.tier_briefs`: `none=FAM,...` (tier 1, no brief needed), `say=FAM,...` (hand-off notes
//!   what is missing, never stops starts), `brief=FAM,...` / `default=brief` (tier 2/3, and any
//!   unlisted new family by default). Empty `[]` turns the gate off.
//! - `tasks.tier_brief_grace_h`: hours older open rows (created & handed before the door went live)
//!   stand on "needs a brief" with who owes the brief before fleet stops starting them (default 48).
//!   Rows created or handed after the door went live stop immediately.
//! - `tasks.tier_brief_min_pct`: daily floor (%) of tier 2/3 code jobs begun with a brief; below it,
//!   the keeper of agents is told once for that UTC day (default 80, 0 disables).

use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub const TIER_BRIEFS_KEY: &str = "tasks.tier_briefs";

/// Hours older open rows stand on "needs a brief" before fleet stops starting them (formerly `tasks.tier_brief_grace_h`).
pub const DEFAULT_GRACE_H: f64 = 48.0;
/// Daily floor (%) of tier 2/3 code jobs begun with a brief before alerting the keeper (formerly `tasks.tier_brief_min_pct`).
pub const DEFAULT_MIN_PCT: u64 = 80;

pub const LIVE_FILE: &str = "tier-brief-live.json";
pub const STARTS_FILE: &str = "tier-brief-starts.jsonl";
pub const ALARM_FILE: &str = "tier-brief-alarm.json";

/// How the brief gate treats a seat family under `tasks.tier_briefs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// `tasks.tier_briefs` is empty: gate disabled.
    Off,
    /// Tier 1: no brief required and no hand-off note.
    None,
    /// Hand-off says what is missing, but fleet never stops starts.
    Say,
    /// Tier 2/3 (or unlisted new family under `default=brief`): brief required.
    Brief,
}

/// `resident::values_arc` has already merged keyed edits and list deltas. Merging again would
/// restore a deleted `none=` exemption. An explicit `[]` switches the gate off.
pub fn tier_brief_words(values: &Map<String, Value>) -> Vec<String> {
    values.get(TIER_BRIEFS_KEY).and_then(Value::as_array)
        .and_then(|rows| rows.iter().map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_words(TIER_BRIEFS_KEY))
}

/// Shipped grace window in hours for older open rows under the tier-brief gate.
pub fn grace_hours(_values: &Map<String, Value>) -> f64 {
    DEFAULT_GRACE_H
}

/// Shipped daily floor (%) of tier 2/3 code jobs begun with a brief.
pub fn min_pct(_values: &Map<String, Value>) -> u64 {
    DEFAULT_MIN_PCT
}

fn family_matches(family: &str, pat: &str) -> bool {
    if fleetd_infra::seatfamily::same_eyes(family, pat) {
        return true;
    }
    let f = family.trim().to_ascii_lowercase();
    let p = pat.trim().to_ascii_lowercase();
    if f.is_empty() || p.is_empty() {
        return false;
    }
    if f == p {
        return true;
    }
    f.strip_prefix(&p).and_then(|rest| rest.chars().next()).is_some_and(|c| {
        matches!(c, '-' | '_') || c.is_ascii_digit()
    })
}

/// Resolve the policy for `family` from `tasks.tier_briefs` words.
/// Empty `words` -> `Policy::Off`. Unknown/empty `family` -> `Policy::None`.
pub fn policy_for_family(family: Option<&str>, words: &[String]) -> Policy {
    if words.is_empty() {
        return Policy::Off;
    }
    let Some(fam) = family
        .map(str::trim)
        .filter(|f| !f.is_empty() && !f.eq_ignore_ascii_case("unknown") && *f != "?")
    else {
        return Policy::None;
    };
    let mut default_pol = Policy::Brief;
    let mut matched: Option<Policy> = None;
    for raw in words {
        let Some((lhs, rhs)) = raw.split_once('=') else { continue };
        let key = lhs.trim().to_ascii_lowercase();
        let val = rhs.trim();
        if key == "default" {
            default_pol = match val.to_ascii_lowercase().as_str() {
                "none" | "off" => Policy::None,
                "say" | "warn" => Policy::Say,
                _ => Policy::Brief,
            };
            continue;
        }
        let pol = match key.as_str() {
            "none" | "tier1" => Policy::None,
            "say" | "warn" => Policy::Say,
            "brief" | "tier2" | "tier3" => Policy::Brief,
            _ => continue,
        };
        if val.split(',').any(|p| family_matches(fam, p)) {
            matched = Some(pol);
        }
    }
    matched.unwrap_or(default_pol)
}

/// Result of inspecting one task row for the brief parts, read-job exemption, and draft-test presence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BriefCheck {
    pub read_only: bool,
    pub has_input_path: bool,
    pub has_wrong: bool,
    pub has_cause_file_line: bool,
    pub has_must_not_change: bool,
    pub has_test_or_cmd: bool,
    pub has_when_to_ask: bool,
    pub has_draft_test: bool,
    pub has_same_shape: bool,
    /// True when comments/notes written by a brief-requiring seat were ignored because no stronger seat answered on the row.
    pub self_brief_ignored: bool,
}

impl BriefCheck {
    /// Missing brief part names, in the criterion's order.
    /// A read job owes three things only: the input (a path), the command or form that decides, and when to ask.
    /// A code job owes all five parts.
    pub fn missing(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.read_only {
            if !self.has_input_path {
                out.push("the input (a path)");
            }
            if !self.has_test_or_cmd {
                out.push("the command or form that decides");
            }
            if !self.has_when_to_ask {
                out.push("when to ask");
            }
            return out;
        }
        if !self.has_wrong {
            out.push("what is wrong");
        }
        if !self.has_cause_file_line {
            out.push("cause at file:line");
        }
        if !self.has_must_not_change {
            out.push("what must not change");
        }
        if !self.has_test_or_cmd {
            out.push("the test or command that decides");
        }
        if !self.has_when_to_ask {
            out.push("when to ask");
        }
        out
    }

    pub fn complete(&self) -> bool {
        self.missing().is_empty()
    }

    /// Extra explanation appended when a cheap seat's own lines were ignored because no stronger seat answered.
    pub fn self_brief_note(&self) -> &'static str {
        if self.self_brief_ignored {
            " (lines written by a brief-requiring seat do not count until a stronger seat answers on the row)"
        } else {
            ""
        }
    }
}

/// Whether `text` contains the word-bounded phrase `no build` (case-insensitive),
/// excluding build-location cautions like `no build on the hub` or `no build by hand`.
fn contains_no_build(text: &str) -> bool {
    let low = text.to_ascii_lowercase();
    let bytes = low.as_bytes();
    low.match_indices("no build").any(|(start, _)| {
        let end = start + "no build".len();
        let bounded = (start == 0 || !bytes[start - 1].is_ascii_alphanumeric())
            && (end == bytes.len() || !bytes[end].is_ascii_alphanumeric());
        if !bounded {
            return false;
        }
        let after = &low[end..];
        ![" on ", " by ", " locally", " here"].iter().any(|p| after.starts_with(p))
    })
}

/// The same aliases identify a field at the start of a line and after a spaced slash.
fn brief_field(line: &str) -> Option<(&'static str, &str)> {
    let (name, value) = line.split_once(':')?;
    let key = match name.to_ascii_lowercase().as_str() {
        "kind" => "kind",
        "change" => "change",
        "input" | "inputs" => "input",
        "same shape" | "same-shape" => "same shape",
        "what is wrong" | "wrong" | "fault" | "problem" | "symptom" | "bug" => "wrong",
        "cause" | "root cause" | "where" => "cause",
        "what must not change" | "must not change" | "do not change" | "keep" | "untouched"
        | "invariant" | "invariants" | "leave alone" => "keep",
        "done when" | "decide" | "criterion" => "decide",
        "run" | "test" | "deciding test" | "command" | "verify" | "check" => "test",
        "stuck" | "when to ask" | "ask" | "ask if" | "ask when" | "stop if" | "stop when"
        | "escalate" | "if not" | "if-not" => "ask",
        _ => return None,
    };
    Some((key, value))
}

/// Only split a labelled line before another brief label. `read / cure` stays a KIND list.
fn brief_fields(text: &str) -> impl Iterator<Item = (&'static str, &str)> {
    text.lines().flat_map(|raw| {
        let line = raw.trim().trim_start_matches(['-', '*', ' ']).trim();
        let mut next = brief_field(line);
        std::iter::from_fn(move || {
            let (key, value) = next.take()?;
            for (i, sep) in value.match_indices(" / ") {
                if let Some(field) = brief_field(value[i + sep.len()..].trim_start()) {
                    next = Some(field);
                    return Some((key, value[..i].trim()));
                }
            }
            Some((key, value.trim()))
        })
    })
}

/// A change line naming no change: a no-word that ends its clause, or one that says nothing is in the repository.
fn says_no_change(value: &str) -> bool {
    let low = value.to_ascii_lowercase();
    let clause = low.split([',', ';', ':', '.', '(', '[']).next().unwrap_or("").trim();
    matches!(clause.trim_end_matches(" in the repository"), "none" | "no" | "nothing" | "n/a" | "reading only")
}

/// Code kinds and real changes override any read marker, including in a mixed KIND list.
fn read_only_marker(blocks: &[String]) -> Option<bool> {
    let mut read = None;
    for (key, value) in blocks.iter().flat_map(|block| brief_fields(block)) {
        match key {
            "change" if !says_no_change(value) => return Some(false),
            "change" => read = Some(true),
            "kind" => {
                for seg in value.to_ascii_lowercase().split([',', '/', ';', '+', '|']) {
                    let lead = seg.trim().split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_').next();
                    match lead {
                        Some("build" | "cure" | "guard" | "path" | "login" | "deletion" | "long-build") => return Some(false),
                        Some("read") => read = Some(true),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    read
}

/// Whether `row` is a read, count, or list job that owes three read-job parts (input path, deciding command/form, when to ask).
fn is_read_count_list_in(row: &Map<String, Value>, blocks: &[String]) -> bool {
    if let Some(read_only) = read_only_marker(blocks) {
        return read_only;
    }
    if fleetd_bones::seat_passes::lifecycle::read_only_row(row) {
        return true;
    }
    let has_tag = |vals: Option<&Value>| {
        vals.and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|w| {
                let t = w.trim().to_ascii_lowercase();
                matches!(t.as_str(), "no-test" | "needs:no-test" | "read-only" | "needs:read-only" | "count" | "list")
            })
    };
    if has_tag(row.get("refs")) || has_tag(row.get("labels")) {
        return true;
    }
    if blocks.iter().any(|b| contains_no_build(b)) {
        return true;
    }
    let title = row.get("title").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
    let next = row.get("next").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
    if title.contains("is there lost work")
        || title.contains("does this row still apply")
        || title.starts_with("old lanes, slice")
    {
        return true;
    }
    // A row that opens by saying it only reads keeps that, whatever a later word reads like.
    if [&title, &next].iter().any(|text| {
        let mut t = text.as_str();
        while let Some((_, rest)) = t.strip_prefix('[').and_then(|r| r.split_once(']')) {
            t = rest.trim_start();
        }
        t.starts_with("read-only") || t.starts_with("read only")
    }) {
        return true;
    }
    let edit_verbs = [
        "fix ", "add ", "implement ", "wire ", "refactor ", "delete ", "remove ",
        "patch ", "enforce ", "refuse ", "change ", "rename ", "migrate ",
    ];
    let combined = format!("{title} {next}");
    if edit_verbs.iter().any(|v| combined.contains(v)) {
        return false;
    }
    let starts_read = |text: &str| {
        let stripped = text
            .trim_start_matches(|c: char| !c.is_ascii_alphabetic())
            .trim();
        [
            "read ", "count ", "list ", "audit ", "inventory ", "survey ",
            "inspect ", "measure ", "check whether ", "take the ", "compare ",
        ]
        .iter()
        .any(|p| stripped.starts_with(p))
    };
    starts_read(&next) || starts_read(&title)
}

const SYSTEM_ACTORS: [&str; 7] = [
    "", "admin", "fleetd", "goal-steps", "auto-land", "unknown", "the daily sweep",
];

fn is_system_actor(by: &str) -> bool {
    SYSTEM_ACTORS.contains(&by.trim().to_ascii_lowercase().as_str())
}

/// Collect trusted text blocks on the row (`title`, `next`, `note`, `criterion`, `criteria`, `check`, `comments`),
/// ignoring comments/notes authored by a seat whose own family needs a brief unless a stronger seat answered
/// after them on the row. With `owner_counts` the row owner's own lines are read too. Returns `(blocks, self_brief_ignored)`.
fn row_text_blocks_filtered(
    row: &Map<String, Value>,
    target_family: Option<&str>,
    words: &[String],
    author_family: &mut dyn FnMut(&str) -> Option<String>,
    owner_counts: bool,
) -> (Vec<String>, bool) {
    let owners = |by: Option<&Value>| owner_counts && by.and_then(Value::as_str).is_some_and(|b| b.trim().eq_ignore_ascii_case(row.get("owner").and_then(Value::as_str).unwrap_or("").trim()));
    let row_owner = row.get("owner").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let target_is_brief = policy_for_family(target_family, words) == Policy::Brief;
    let mut is_cheap_author = |by: &str| -> bool {
        let b = by.trim();
        if b.is_empty() || is_system_actor(b) || words.is_empty() {
            return false;
        }
        if let Some(fam) = author_family(b) {
            return policy_for_family(Some(&fam), words) == Policy::Brief;
        }
        target_is_brief && !row_owner.is_empty() && b.eq_ignore_ascii_case(row_owner)
    };

    let comments = row.get("comments").and_then(Value::as_array);
    let comment_cheap: Vec<bool> = comments
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    let by = c.get("by").and_then(Value::as_str).unwrap_or("");
                    is_cheap_author(by)
                })
                .collect()
        })
        .unwrap_or_default();
    let last_stronger_idx = comments.and_then(|arr| {
        arr.iter()
            .enumerate()
            .rev()
            .find_map(|(i, c)| {
                let by = c.get("by").and_then(Value::as_str).unwrap_or("").trim();
                (!by.is_empty() && !is_system_actor(by) && !comment_cheap[i]).then_some(i)
            })
    });

    let mut self_brief_ignored = false;
    let mut blocks = Vec::new();
    for key in ["title", "next", "check", "criterion", "criteria_goal"] {
        if let Some(t) = row.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            blocks.push(t.to_owned());
        }
    }
    if let Some(shape) = stored_same_shape(row) {
        blocks.push(format!("same shape: {shape}"));
    }
    if let Some(note) = row.get("note").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        let note_by = row.get("by").and_then(Value::as_str).unwrap_or("");
        if is_cheap_author(note_by) && last_stronger_idx.is_none() && !owners(row.get("by")) {
            self_brief_ignored = true;
        } else {
            blocks.push(note.to_owned());
        }
    }
    if let Some(criteria) = row.get("criteria").and_then(Value::as_array) {
        for c in criteria {
            if let Some(t) = c.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                blocks.push(t.to_owned());
            }
        }
    }
    if let Some(arr) = comments {
        for (i, c) in arr.iter().enumerate() {
            let Some(t) = c.get("text").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            if comment_cheap[i] && last_stronger_idx.is_none_or(|strong_i| strong_i <= i) && !owners(c.get("by")) {
                self_brief_ignored = true;
                continue;
            }
            blocks.push(t.to_owned());
        }
    }
    if let Some(card) = row.get("card").and_then(Value::as_object) {
        if let Some(t) = card.get("if_not").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            blocks.push(format!("if not: {t}"));
        }
    }
    (blocks, self_brief_ignored)
}

const PLACE_EXTS: [&str; 20] = [
    ".rs", ".go", ".py", ".ts", ".tsx", ".js", ".mjs", ".sh",
    ".toml", ".json", ".jsonl", ".yaml", ".yml", ".md", ".sql", ".txt",
    ".tsv", ".csv", ".log", ".zst",
];

/// Whether a path token names a place by its shape: a `/` with no `//` (a URL or a doubled slash
/// never counts), or a bare name ending in one of [`PLACE_EXTS`].
fn is_place_path(path: &str) -> bool {
    if path.len() <= 3 {
        return false;
    }
    if path.contains('/') {
        return !path.contains("//");
    }
    let low = path.to_ascii_lowercase();
    PLACE_EXTS.iter().any(|ext| low.ends_with(ext))
}

/// Whether `text` contains a `file:line` citation (e.g. `board.rs:1648`, `checks/README.md:92`,
/// `tools/prior-art:48` — a path holding a `/` counts whatever its ending; a bare name wants one
/// of [`PLACE_EXTS`]; a time, a `host:port` address and a url never count).
pub fn has_file_line_citation(text: &str) -> bool {
    for token in text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`' | ',' | ';')) {
        let tok = token.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
        let Some((path, line_part)) = tok.rsplit_once(':') else { continue };
        let digits = line_part.split('-').next().unwrap_or("");
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if is_place_path(path) {
            return true;
        }
    }
    false
}

const PROSE_AFTER_FN: [&str; 16] = [
    "of", "is", "the", "a", "an", "in", "for", "to", "on", "at", "as", "it", "be", "this", "that", "with",
];

fn has_path_fn_citation(text: &str) -> bool {
    let mut saw_path = false;
    let mut tokens = text
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '[' | ']' | '<' | '>' | '"' | '\'' | '`'))
        .peekable();
    while let Some(token) = tokens.next() {
        let tok = token.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
        if !saw_path {
            let bare = tok.trim_matches(|c: char| matches!(c, '(' | ')'));
            if is_place_path(bare) {
                saw_path = true;
            }
            if fn_or_kw(tok) {
                let mut ahead = tokens.clone();
                let name = ahead
                    .next()
                    .map(|t| t.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?')))
                    .unwrap_or("");
                if name.chars().next().is_some_and(|c| c.is_alphabetic())
                    && !PROSE_AFTER_FN.contains(&name.to_ascii_lowercase().as_str())
                {
                    let in_word = ahead
                        .next()
                        .map(|t| t.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?')))
                        .unwrap_or("");
                    if in_word.eq_ignore_ascii_case("in") {
                        if let Some(path) = ahead.next() {
                            let path = path.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?' | '(' | ')'));
                            if is_place_path(path) {
                                return true;
                            }
                        }
                    }
                }
            }
            continue;
        }
        if fn_or_kw(tok) {
            let next = tokens
                .peek()
                .map(|t| t.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?')))
                .unwrap_or("");
            if next.chars().next().is_some_and(|c| c.is_alphabetic())
                && !PROSE_AFTER_FN.contains(&next.to_ascii_lowercase().as_str())
            {
                return true;
            }
        } else if let Some(name) = tok.strip_suffix("()") {
            if name.chars().next().is_some_and(|c| c.is_alphabetic()) {
                return true;
            }
        }
    }
    false
}

/// Whether a token is one of the function keywords a cause may cite (`fn`, `func`, `def`).
fn fn_or_kw(tok: &str) -> bool {
    tok.eq_ignore_ascii_case("fn") || tok.eq_ignore_ascii_case("func") || tok.eq_ignore_ascii_case("def")
}

/// Whether `text` or `refs` names a test file path (e.g. `tests/foo.rs`, `bar_test.go`, `test_baz.py`).
fn has_test_file(blocks: &[String], refs: &[&str]) -> bool {
    let ref_is_test = |r: &str| {
        let low = r.to_ascii_lowercase();
        low.contains("/tests/")
            || low.starts_with("tests/")
            || low.contains("_test.")
            || low.contains("_tests.")
            || low.contains("/test_")
            || low.starts_with("test_")
            || low.starts_with("draft-test:")
    };
    if refs.iter().any(|r| ref_is_test(r)) {
        return true;
    }
    for block in blocks {
        let low = block.to_ascii_lowercase();
        for tok in low.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '"' | '\'' | '`' | ',' | ';')) {
            if ref_is_test(tok) {
                return true;
            }
        }
    }
    false
}

/// Whether `text` names a concrete input file or directory path (e.g. `/srv/.../input.md`, `rust/crates/foo/src/bar.rs`).
fn has_path_token(text: &str) -> bool {
    for token in text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`' | ',' | ';')) {
        let tok = token.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
        if tok.starts_with("http://") || tok.starts_with("https://") || tok.starts_with("task/") {
            continue;
        }
        let path_part = tok
            .rsplit_once(':')
            .filter(|(_, line)| {
                let d = line.split('-').next().unwrap_or("");
                !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())
            })
            .map_or(tok, |(p, _)| p);
        if !path_part.contains('/') || path_part.len() <= 3 {
            continue;
        }
        let low = path_part.to_ascii_lowercase();
        if PLACE_EXTS.iter().any(|ext| low.ends_with(ext)) {
            return true;
        }
        let segs: Vec<&str> = path_part.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
        if (path_part.starts_with('/') || path_part.starts_with("~/")) && segs.len() >= 2 {
            return true;
        }
    }
    false
}

/// Whether `text` or `refs` names a test file or test/grader command.
fn has_test_file_or_cmd(blocks: &[String], refs: &[&str]) -> bool {
    if has_test_file(blocks, refs) {
        return true;
    }
    let cmds = [
        "fab test ", "cargo test ", "go test ", "pytest ", "npm test", "pnpm test",
        "python3 ", "python ",
    ];
    blocks.iter().any(|b| {
        let low = b.to_ascii_lowercase();
        cmds.iter().any(|c| low.contains(c))
    })
}

/// Whether `row` carries a failing/draft test citation or test file (counted for the daily number; never stops a start).
fn detects_draft_test(blocks: &[String], refs: &[&str]) -> bool {
    let markers = [
        "draft only", "draft test", "draft-test", "failing test", "red test", "red_base", "red sha",
    ];
    for block in blocks {
        let low = block.to_ascii_lowercase();
        if markers.iter().any(|m| low.contains(m)) {
            return true;
        }
    }
    has_test_file(blocks, refs)
}

/// The danger words of the test growth gate: `test_size.dangers` of the checks' own settings, the one list it reads.
fn danger_words() -> &'static [String] {
    static WORDS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    WORDS.get_or_init(|| {
        let settings: Value = serde_json::from_str(include_str!("../../../../checks/settings.json")).unwrap_or(Value::Null);
        settings["test_size"]["dangers"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
    })
}

pub(crate) fn red_first_hint(row: &Map<String, Value>) -> Option<String> {
    let text = ["title", "next", "do", "criterion", "criteria"]
        .iter()
        .filter_map(|key| row.get(*key))
        .flat_map(|v| v.as_array().map_or_else(|| std::slice::from_ref(v), Vec::as_slice))
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    if !["red first", "red-first", "failing test first"].iter().any(|ask| text.contains(ask)) {
        return None;
    }
    let words = danger_words();
    if text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').any(|token| words.iter().any(|word| word == token)) {
        return None;
    }
    Some(format!(
        "red first is for a fault that would hurt; name it (danger: {}) or write: shown live by COMMAND",
        words.join(", ")
    ))
}

fn row_shape_text(row: &Map<String, Value>) -> String {
    ["title", "next", "criterion", "criteria"]
        .iter()
        .filter_map(|key| row.get(*key))
        .flat_map(|v| v.as_array().map_or_else(|| std::slice::from_ref(v), Vec::as_slice))
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn text_has_same_shape(text: &str) -> bool {
    brief_fields(text).any(|(key, value)| key == "same shape" && !value.is_empty())
}

fn same_shape_matches<'a>(
    row: &Map<String, Value>,
    open_rows: impl IntoIterator<Item = &'a Map<String, Value>>,
    limit: usize,
) -> Vec<(String, String, String, Vec<String>)> {
    if limit == 0 {
        return Vec::new();
    }
    let self_id = row.get("id").and_then(Value::as_str).unwrap_or("");
    let query = row_shape_text(row);
    if query.is_empty() {
        return Vec::new();
    }
    let mut candidates: Vec<&Map<String, Value>> = Vec::new();
    let mut docs: Vec<String> = Vec::new();
    for other in open_rows {
        let id = other.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() || id == self_id {
            continue;
        }
        let kind = other.get("kind").and_then(Value::as_str).unwrap_or("task");
        if !kind.is_empty() && kind != "task" {
            continue;
        }
        let text = row_shape_text(other);
        if text.is_empty() {
            continue;
        }
        candidates.push(other);
        docs.push(text);
    }
    fleetd_chat::askedbefore::nearest_texts(&query, &docs, limit)
        .into_iter()
        .map(|hit| {
            let other = candidates[hit.index];
            let id = other.get("id").and_then(Value::as_str).unwrap_or("?").to_owned();
            let pri = other.get("priority").and_then(Value::as_str).filter(|p| !p.is_empty()).unwrap_or("-").to_owned();
            let raw_title = other.get("title").and_then(Value::as_str).unwrap_or("").trim();
            let title = if raw_title.chars().count() > 80 {
                format!("{}...", raw_title.chars().take(77).collect::<String>())
            } else {
                raw_title.to_owned()
            };
            (id, pri, title, hit.shared)
        })
        .collect()
}

/// The up-to `limit` open tasks nearest in meaning to `row`, ranked by the existing ask reader (`fleetd_chat::askedbefore::nearest_texts`), as `(id, priority, title, shared words)`.
pub fn same_shape_hits<'a>(
    row: &Map<String, Value>,
    open_rows: impl IntoIterator<Item = &'a Map<String, Value>>,
    limit: usize,
) -> Vec<(String, String, String, Vec<String>)> {
    same_shape_matches(row, open_rows, limit)
}

pub fn same_shape_ids(hits: &[(String, String, String, Vec<String>)]) -> Option<String> {
    if hits.is_empty() {
        return None;
    }
    Some(hits.iter().map(|(id, _, _, _)| id.as_str()).collect::<Vec<_>>().join(", "))
}

pub fn same_shape_note_from_hits(hits: &[(String, String, String, Vec<String>)]) -> Option<String> {
    if hits.is_empty() {
        return None;
    }
    let mut lines = vec![
        "same shape? open tasks nearest in meaning (note, never a refusal — add \"same shape: <ids or search>\" to the brief):".to_owned(),
    ];
    for (id, pri, title, shared) in hits {
        lines.push(format!("  {id} [{pri}] {title} (shares: {})", shared.join(", ")));
    }
    Some(lines.join("\n"))
}

pub fn stored_same_shape(row: &Map<String, Value>) -> Option<&str> {
    row.get("same_shape")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn same_shape_line<'a>(
    row: &Map<String, Value>,
    open_rows: impl IntoIterator<Item = &'a Map<String, Value>>,
    limit: usize,
) -> Option<String> {
    let hits = same_shape_matches(row, open_rows, limit);
    if hits.is_empty() {
        return None;
    }
    let items: Vec<String> = hits
        .into_iter()
        .map(|(id, pri, title, shared)| format!("{id} [{pri}] {title} (shares: {})", shared.join(", ")))
        .collect();
    Some(format!(
        "same shape? open tasks nearest in meaning (note, never a refusal — add \"same shape: <ids or search>\" to the brief): {}",
        items.join("; ")
    ))
}

#[derive(Default)]
pub struct PassCache {
    families: HashMap<String, Option<String>>,
    live: Option<f64>,
}

impl PassCache {
    /// Seed from an in-memory `seat -> family` iterator already built by the caller.
    pub fn from_families<'a>(iter: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut cache = Self::default();
        cache.seed_families(iter);
        cache
    }

    /// Add in-memory `seat -> family` entries so those seats never hit disk during this pass.
    pub fn seed_families<'a>(&mut self, iter: impl IntoIterator<Item = (&'a str, &'a str)>) {
        for (seat, fam) in iter {
            let key = seat.trim().to_ascii_lowercase();
            let val = fam.trim();
            if !key.is_empty() && !val.is_empty() {
                self.families.insert(key, Some(val.to_owned()));
            }
        }
    }

    /// Resolve `seat`'s recorded family at most once per pass (memory hit first, else one `recorded_family` read).
    pub fn family(&mut self, global: &Path, state_root: &Path, seat: &str) -> Option<String> {
        let key = seat.trim().to_ascii_lowercase();
        if key.is_empty() {
            return None;
        }
        if let Some(hit) = self.families.get(&key) {
            return hit.clone();
        }
        let fam = fleetd_seats::keycheck::recorded_family(global, state_root, seat.trim()).ok().flatten();
        self.families.insert(key, fam.clone());
        fam
    }

    fn live_since(&mut self, global: &Path, now: f64) -> f64 {
        if let Some(ts) = self.live {
            return ts;
        }
        let ts = live_since(global, now);
        self.live = Some(ts);
        ts
    }
}

/// Inspect a task row for the brief parts without seat-family comment filtering.
pub fn inspect(row: &Map<String, Value>) -> BriefCheck {
    inspect_with_authors(row, None, &[], &mut |_| None)
}

/// Inspect a task row under `global`'s seat register using `cache` so each author seat is resolved at most once per pass.
pub fn inspect_cached(
    global: &Path,
    row: &Map<String, Value>,
    target_family: Option<&str>,
    words: &[String],
    cache: &mut PassCache,
) -> BriefCheck {
    inspect_with_authors(row, target_family, words, &mut |who| cache.family(global, global, who))
}

fn inspect_with_authors(
    row: &Map<String, Value>,
    target_family: Option<&str>,
    words: &[String],
    author_family: &mut dyn FnMut(&str) -> Option<String>,
) -> BriefCheck {
    let (mut blocks, mut self_brief_ignored) = row_text_blocks_filtered(row, target_family, words, author_family, false);
    // Read or code is judged without the owner's own lines; only a job that reads may then brief itself.
    let read_only = is_read_count_list_in(row, &blocks);
    if read_only && self_brief_ignored {
        (blocks, self_brief_ignored) = row_text_blocks_filtered(row, target_family, words, author_family, true);
    }
    let refs: Vec<&str> = row
        .get("refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let all_text = format!("{} {}", blocks.join("\n"), refs.join(" "));
    let all_lower = all_text.to_ascii_lowercase();

    let title = row.get("title").and_then(Value::as_str).unwrap_or("").trim();
    let next = row.get("next").and_then(Value::as_str).unwrap_or("").trim();

    let fields: Vec<_> = blocks.iter().flat_map(|block| brief_fields(block))
        .filter(|(_, value)| !value.is_empty()).collect();
    let field = |name: &str| fields.iter().find_map(|&(key, value)| (key == name).then_some(value));
    let any_cause_field = |pred: fn(&str) -> bool| {
        fields.iter().any(|&(key, value)| key == "cause" && pred(value))
    };
    let has_input_path = field("input").is_some_and(|v| has_path_token(v) || v.contains('/'))
        || has_path_token(&all_text);

    let has_wrong = field("wrong").is_some()
        || (title.chars().count() >= 15 && next.chars().count() >= 15);

    let has_cause_file_line = has_file_line_citation(&all_text)
        || any_cause_field(|v| has_file_line_citation(v) || has_path_fn_citation(v));

    let has_must_not_change = field("keep").is_some()
        || [
            "must not change", "do not change", "must stay", "leave untouched",
            "keep unchanged", "stays untouched", "do not touch",
        ]
        .iter()
        .any(|p| all_lower.contains(p));

    // For code jobs, a row's prose `criterion` / `criteria` never satisfies part 4 on its own (every row has one);
    // part 4 requires `check`, a `test:`/`run:`/`check:`/`command:`/`verify:` line, a test file, or a command.
    // Prose `criterion` / `criteria` / `done when:` counts for read jobs only.
    let has_test_or_cmd = row.get("check").and_then(Value::as_str).is_some_and(|c| !c.trim().is_empty())
        || (read_only
            && (row.get("criterion").and_then(Value::as_str).is_some_and(|c| !c.trim().is_empty())
                || row
                    .get("criteria")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| arr.iter().any(|c| c.as_str().is_some_and(|s| !s.trim().is_empty())))
                || field("decide").is_some()))
        || field("test").is_some()
        || has_test_file_or_cmd(&blocks, &refs);

    let has_when_to_ask = field("ask").is_some()
        || [
            "when to ask", "stop and ask", "stop and say so",
            "ask before", "ask if ", "ask when ", "escalate if",
        ]
        .iter()
        .any(|p| all_lower.contains(p));

    let has_draft_test = !read_only && detects_draft_test(&blocks, &refs);
    let has_same_shape = field("same shape").is_some();

    BriefCheck {
        read_only,
        has_input_path,
        has_wrong,
        has_cause_file_line,
        has_must_not_change,
        has_test_or_cmd,
        has_when_to_ask,
        has_draft_test,
        has_same_shape,
        self_brief_ignored,
    }
}

/// Gate verdict for a row on a `Policy::Brief` seat.
#[derive(Clone, Debug, PartialEq)]
pub enum GateVerdict {
    /// Brief is complete (or policy is not `Policy::Brief`).
    Allow,
    /// Older open row inside `tasks.tier_brief_grace_h`: stands on "needs a brief" but is not stopped yet.
    Grace { missing: Vec<&'static str>, remaining_s: f64, age_s: f64 },
    /// Missing brief parts and enforced (new/re-handed row or grace expired): must not start.
    Stop { missing: Vec<&'static str>, age_s: f64 },
}

impl GateVerdict {
    pub fn blocks_start(&self) -> bool {
        matches!(self, GateVerdict::Stop { .. })
    }
}

/// Newest timestamp when `row` was filed or handed to its current owner.
pub fn row_entry_at(row: &Map<String, Value>) -> Option<f64> {
    let parse = fleetd_bones::seat_passes::parse_ts_epoch;
    let filed = row.get("created").and_then(parse).or_else(|| row.get("ts").and_then(parse));
    let handoff_ev = row
        .get("ev")
        .and_then(Value::as_str)
        .filter(|ev| matches!(*ev, "handoff" | "add"))
        .and_then(|_| row.get("at").and_then(parse));
    [
        filed,
        handoff_ev,
        row.get("custody_updated").and_then(parse),
        row.get("custody").and_then(|c| c.get("updated")).and_then(parse),
        row.get("handoff_at").and_then(parse),
        row.get("takeover").and_then(|t| t.get("ts")).and_then(parse),
    ]
    .into_iter()
    .flatten()
    .filter(|t| t.is_finite())
    .reduce(f64::max)
}

/// Read `<global>/.state/tier-brief-live.json`, initializing it to `now` on first run.
/// An unreadable file fails closed (`0.0`, enforcing immediately rather than extending grace).
pub fn live_since(global: &Path, now: f64) -> f64 {
    let path = global.join(".state").join(LIVE_FILE);
    match read_regular(&path) {
        Ok(bytes) => {
            if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                if let Some(ts) = v.get("live_since").and_then(Value::as_f64).filter(|t| t.is_finite()) {
                    return ts;
                }
            }
            return 0.0;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return 0.0,
    }
    let dir = global.join(".state");
    if std::fs::create_dir_all(&dir).is_ok() {
        let body = json!({"live_since": now}).to_string();
        let _ = replace_atomic(&path, body.as_bytes(), ReplaceOptions { mode: 0o600 });
    }
    now
}

/// The full 40-hex sha a `live:SHA` wait item carries, when it is one. A short sha never satisfies a look.
fn live_item_sha(item: &str) -> Option<&str> {
    let sha = item.strip_prefix("live:")?;
    fleetd_seats::record::is_release_commit(sha).then_some(sha)
}

/// Whether the wait `row` stands on has freed (its `after_freed` stamp, the one the after-free tick writes).
fn freed_now(row: &Map<String, Value>) -> bool {
    row.get("after_freed").and_then(Value::as_f64).is_some_and(|t| t.is_finite())
}

/// Whether any comment after the landing of `row` names more work: a `PART:` header line, or a `cause:` / `change:`
/// line that stands at the start of one. A landing that was one part of several keeps its brief; a landing that
/// ended the row owes none.
fn names_more_work_after(row: &Map<String, Value>, at: f64) -> bool {
    let parse = fleetd_bones::seat_passes::parse_ts_epoch;
    let comments = row.get("comments").and_then(Value::as_array).into_iter().flatten();
    comments
        .filter_map(|c| Some((parse(c.get("at")?)?, c.get("text").and_then(Value::as_str))))
        .filter(|(ts, _)| *ts > at)
        .filter_map(|(_, text)| text)
        .flat_map(|text| text.split('\n'))
        .any(|line| {
            let trimmed = line.trim();
            fleetd_infra::helperplaces::stated_part(trimmed).is_some()
                || trimmed.to_ascii_lowercase().starts_with("cause:")
                || trimmed.to_ascii_lowercase().starts_with("change:")
        })
}

/// The live sha of `row` when the row owes only a look and close: it waited on `live:SHA`, its wait freed, its
/// commit on main and inside the live release, and no later comment names more work. None for a row of any other
/// shape, a short sha, a landing git cannot read, or one whose landing was one part of several.
pub fn live_look_sha<'a>(global: &Path, row: &'a Map<String, Value>) -> Option<&'a str> {
    if !freed_now(row) {
        return None;
    }
    let repo = row
        .get("after_repo")
        .and_then(Value::as_str)
        .filter(|r| !r.is_empty())
        .or_else(|| row.get("observed").and_then(|o| o.pointer("/commit/repo")).and_then(Value::as_str))
        .unwrap_or("");
    if repo.is_empty() {
        return None;
    }
    let freed = row.get("after_freed").and_then(Value::as_f64)?;
    if row
        .get("reopened_wrong_end")
        .and_then(|r| r.get("at"))
        .and_then(Value::as_f64)
        .is_some_and(|reopened_at| reopened_at >= freed)
    {
        return None;
    }
    let sha = crate::resident::after::items_of(row).iter().filter_map(|i| live_item_sha(i)).next()?;
    let git = crate::git::Git { timeout: std::time::Duration::from_secs(30) };
    let live = fleetd_seats::duty::live_release_commit(global)?;
    let on_main = fleetd_infra::revlist_cache::is_ancestor(Path::new(repo), sha, &live, || {
        let ran = git.run(Path::new(repo), &["merge-base", "--is-ancestor", sha, &live]);
        match ran.code {
            0 => Ok(true),
            1 => Ok(false),
            _ => Err(ran.err),
        }
    })
    .unwrap_or(false);
    if !on_main || names_more_work_after(row, freed) {
        return None;
    }
    Some(sha)
}

/// Evaluate whether `row` may start on a seat of `family` at `now`, reusing `finished` and `cache` across a pass.
#[allow(clippy::too_many_arguments)]
pub fn gate_row_cached(
    global: &Path,
    row: &Map<String, Value>,
    family: Option<&str>,
    words: &[String],
    grace_h: f64,
    now: f64,
    finished: &crate::finished::Finished,
    cache: &mut PassCache,
) -> (BriefCheck, GateVerdict) {
    let check = inspect_cached(global, row, family, words, cache);
    if policy_for_family(family, words) != Policy::Brief
        || finished.row(row)
        || crate::finished::trunk_commit(row).is_some()
        || live_look_sha(global, row).is_some()
    {
        return (check, GateVerdict::Allow);
    }
    let missing = check.missing();
    if missing.is_empty() {
        return (check, GateVerdict::Allow);
    }
    let entry = row_entry_at(row);
    let age_s = entry.map_or(0.0, |t| (now - t).max(0.0));
    if grace_h <= 0.0 {
        return (check, GateVerdict::Stop { missing, age_s });
    }
    let live = cache.live_since(global, now);
    if entry.is_some_and(|t| t >= live) {
        return (check, GateVerdict::Stop { missing, age_s });
    }
    let grace_end = live + grace_h * 3600.0;
    if now < grace_end {
        (check, GateVerdict::Grace { missing, remaining_s: (grace_end - now).max(0.0), age_s })
    } else {
        (check, GateVerdict::Stop { missing, age_s })
    }
}

/// Evaluate whether `row` may start on a seat of `family` at `now`.
pub fn gate_row(
    global: &Path,
    row: &Map<String, Value>,
    family: Option<&str>,
    words: &[String],
    grace_h: f64,
    now: f64,
) -> (BriefCheck, GateVerdict) {
    let mut cache = PassCache::default();
    let finished = crate::finished::Finished::of(
        global,
        std::iter::once(row),
        now,
        std::time::Duration::from_secs(30),
        None,
    );
    gate_row_cached(global, row, family, words, grace_h, now, &finished, &mut cache)
}

fn writer_word(tier_words: &[String]) -> Option<&str> {
    tier_words.iter().find_map(|w| {
        let (lhs, rhs) = w.split_once('=')?;
        (lhs.trim().eq_ignore_ascii_case("writer")).then(|| rhs.trim()).filter(|s| !s.is_empty())
    })
}

pub fn owed_by(
    maker: Option<&str>,
    project_lead: Option<&str>,
    maker_family: Option<&str>,
    tier_words: &[String],
    row_owner: &str,
) -> String {
    const SYSTEM: [&str; 7] = [
        "", "admin", "fleetd", "goal-steps", "auto-land", "unknown", "the daily sweep",
    ];
    let is_system = |name: &str| SYSTEM.contains(&name.to_ascii_lowercase().as_str());
    if let Some(m) = maker.map(str::trim).filter(|m| !m.is_empty()) {
        let is_owner = !row_owner.is_empty() && m.eq_ignore_ascii_case(row_owner);
        let maker_needs_brief = policy_for_family(maker_family, tier_words) == Policy::Brief;
        let known_seat = maker_family.is_some() || project_lead.is_none();
        if !is_system(m) && !is_owner && !maker_needs_brief && known_seat {
            return m.to_owned();
        }
    }
    if let Some(w) = writer_word(tier_words) {
        let is_owner = !row_owner.is_empty() && w.eq_ignore_ascii_case(row_owner);
        if !is_system(w) && !is_owner {
            return w.to_owned();
        }
    }
    if let Some(lead) = project_lead.map(str::trim).filter(|l| !l.is_empty()) {
        return lead.to_owned();
    }
    "project lead".to_owned()
}

/// Compact human-readable age (e.g. `12m`, `3h`, `2d`).
pub fn format_age(secs: f64) -> String {
    fleetd_infra::time::ago_words((secs as u64).max(60))
}

pub const BRIEF_LIST_MIN_AGE_S: f64 = 600.0;

/// Hand-off note when handing a row to `to` (family `family`), or None when `Policy::None`/`Off`
/// or nothing to say.
#[cfg(test)]
fn handoff_note(
    id: &str,
    row: &Map<String, Value>,
    to: &str,
    family: Option<&str>,
    words: &[String],
    owed: &str,
) -> Option<String> {
    handoff_note_with(id, row, to, family, words, owed, &mut |_| None)
}

/// [`handoff_note`] with seat-family lookup so lines written by a brief-requiring seat are ignored unless
/// a stronger seat answered them on the row, and the note says so.
pub fn handoff_note_with(
    id: &str,
    row: &Map<String, Value>,
    to: &str,
    family: Option<&str>,
    words: &[String],
    owed: &str,
    author_family: &mut dyn FnMut(&str) -> Option<String>,
) -> Option<String> {
    let pol = policy_for_family(family, words);
    let fam = family.unwrap_or("?");
    let check = inspect_with_authors(row, family, words, author_family);
    let missing = check.missing();
    let self_note = check.self_brief_note();
    match pol {
        Policy::Off | Policy::None => None,
        Policy::Say => {
            if missing.is_empty() {
                None
            } else {
                Some(format!(
                    "note: {to} ({fam}) — brief parts missing on {id} ({}){self_note}; hand-off is not stopped.",
                    missing.join(", ")
                ))
            }
        }
        Policy::Brief => {
            if !missing.is_empty() {
                let draft_ask = if !check.read_only && !check.has_draft_test {
                    " Code change: include a failing draft test marked DRAFT ONLY (builder keeps it only if it guards a fault that would hurt, else leaves it out on land)."
                } else {
                    ""
                };
                let form = if check.read_only {
                    "Add a comment with labelled lines (INPUT: path, DONE WHEN: / RUN:, STUCK:). What a helper works from stands in the row's comment, not in a file; a later change is a new comment."
                } else {
                    "Add a comment with labelled lines (wrong:, cause: file:line, change:, keep:, test:/run:/check:, ask:/stuck:; note — same shape: ids or the search that found none). What a helper works from stands in the row's comment, not in a file; a later change is a new comment."
                };
                Some(format!(
                    "note: {to} ({fam}) needs a brief before fleet starts {id} (missing: {}){self_note}; owed by {owed} — stands on \"needs a brief\". {form}{draft_ask}",
                    missing.join(", ")
                ))
            } else if !check.read_only && !check.has_draft_test {
                Some(format!(
                    "note: code change {id} for {to} ({fam}) has a brief but no draft test — a failing draft test marked DRAFT ONLY helps (left out on land unless it guards a fault that would hurt); start is not stopped."
                ))
            } else {
                None
            }
        }
    }
}

// ---- Daily code-job counter & clean-land join -------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StartRecord {
    pub ts: f64,
    pub day: String,
    pub seat: String,
    pub family: String,
    pub project: String,
    pub row: String,
    pub brief: bool,
    pub draft_test: bool,
    #[serde(default = "default_owed")]
    pub owed: bool,
}

fn default_owed() -> bool {
    true
}

/// One landing outcome from `fleetd-land` logs, projected for the daily counter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandOutcome {
    pub branch: String,
    pub author: String,
    pub at_ms: u64,
    /// True if taken out of main (`out.is_some()`) or sent back (`Back`).
    pub came_back: bool,
    /// For a change that entered main, when it was taken out again (0 while it stands); None for one sent back.
    pub out_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DailySummary {
    pub day: String,
    pub begun: usize,
    pub with_brief: usize,
    pub with_draft_test: usize,
    pub without_brief: usize,
    #[serde(default)]
    pub owing: usize,
    #[serde(default)]
    pub owing_none: usize,
    pub landed_clean_brief: usize,
    pub landed_clean_draft_test: usize,
    pub landed_clean_unbriefed: usize,
    pub brief_pct: Option<u64>,
    pub min_pct: u64,
    pub below_floor: bool,
    pub unread: Option<String>,
}

/// UTC `YYYY-MM-DD` for an epoch second timestamp.
pub fn utc_day(now: f64) -> String {
    UtcTimestamp::from_unix_parts(now.floor() as i64, 0)
        .map(|t| t.format_utc_seconds()[..10].to_owned())
        .unwrap_or_else(|| "1970-01-01".to_owned())
}

/// Append one begun tier-2/3 code job to `<global>/.state/tier-brief-starts.jsonl`.
#[allow(clippy::too_many_arguments)]
pub fn record_code_start(
    global: &Path,
    now: f64,
    seat: &str,
    family: &str,
    project: &str,
    row_id: &str,
    check: &BriefCheck,
    owed: bool,
) -> Result<(), String> {
    if check.read_only {
        return Ok(());
    }
    let dir = global.join(".state");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(STARTS_FILE);
    let rec = StartRecord {
        ts: now,
        day: utc_day(now),
        seat: seat.to_owned(),
        family: family.to_owned(),
        project: project.to_owned(),
        row: row_id.to_owned(),
        brief: check.complete(),
        draft_test: check.has_draft_test,
        owed,
    };
    let mut line = serde_json::to_string(&rec).map_err(|e| e.to_string())?;
    line.push('\n');
    let mut file = open_no_follow(
        &path,
        OpenOptions::new().create(true).append(true).mode(0o600),
        false,
    )
    .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(line.as_bytes())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Compute the daily summary for `utc_day(now)` by joining `<global>/.state/tier-brief-starts.jsonl`
/// against `lands` (None = lands reader unbound -> landed counts stay 0 and `unread` names it).
pub fn daily_summary(
    global: &Path,
    now: f64,
    min_pct_floor: u64,
    lands: Option<&[LandOutcome]>,
) -> DailySummary {
    let day = utc_day(now);
    let path = global.join(".state").join(STARTS_FILE);
    let mut out = DailySummary {
        day: day.clone(),
        min_pct: min_pct_floor,
        unread: lands.is_none().then(|| "land logs not bound".to_owned()),
        ..DailySummary::default()
    };
    let raw = match open_no_follow(&path, OpenOptions::new().read(true), true) {
        Ok(mut f) => {
            let mut s = String::new();
            match f.read_to_string(&mut s) {
                Ok(_) => s,
                Err(e) => {
                    out.unread = Some(format!("{} did not read: {e}", path.display()));
                    return out;
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return out,
        Err(e) => {
            out.unread = Some(format!("{} did not read: {e}", path.display()));
            return out;
        }
    };
    // Deduplicate per (seat, row) within the UTC day, keeping the first start record of that job.
    let mut seen: BTreeMap<(String, String), StartRecord> = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<StartRecord>(trimmed) else { continue };
        if rec.day != day {
            continue;
        }
        let key = (rec.seat.to_ascii_lowercase(), rec.row.clone());
        seen.entry(key).or_insert(rec);
    }
    // Index land outcomes by task id referenced in branch name.
    let mut by_task: BTreeMap<String, Vec<&LandOutcome>> = BTreeMap::new();
    if let Some(outcomes) = lands {
        for o in outcomes {
            for tid in crate::custody::lane_task_ids(&o.branch) {
                by_task.entry(tid).or_default().push(o);
            }
        }
    }
    for rec in seen.values() {
        out.begun += 1;
        if rec.owed {
            out.owing += 1;
            if rec.brief {
                out.with_brief += 1;
            } else {
                out.without_brief += 1;
            }
        } else {
            out.owing_none += 1;
        }
        if rec.draft_test {
            out.with_draft_test += 1;
        }
        if lands.is_some() {
            let min_ms = ((rec.ts - 60.0).max(0.0) * 1000.0) as u64;
            let matches: Vec<&LandOutcome> = by_task
                .get(&rec.row)
                .into_iter()
                .flatten()
                .copied()
                .filter(|o| o.at_ms >= min_ms && o.author.eq_ignore_ascii_case(&rec.seat))
                .collect();
            let landed_clean = !matches.is_empty()
                && matches.iter().any(|o| !o.came_back)
                && !matches.iter().any(|o| o.came_back);
            if landed_clean {
                if rec.brief {
                    out.landed_clean_brief += 1;
                } else {
                    out.landed_clean_unbriefed += 1;
                }
                if rec.draft_test {
                    out.landed_clean_draft_test += 1;
                }
            }
        }
    }
    if out.owing > 0 {
        let pct = ((out.with_brief as u64) * 100) / (out.owing as u64);
        out.brief_pct = Some(pct);
        out.below_floor = min_pct_floor > 0 && pct < min_pct_floor;
    }
    out
}

/// Format the one-line board summary for `DailySummary`.
pub fn daily_line(s: &DailySummary) -> String {
    if s.begun == 0 {
        return format!(
            "  tier 2/3 code jobs today ({}): 0 begun (floor {}%)",
            s.day, s.min_pct
        );
    }
    if s.owing == 0 {
        return format!(
            "  tier 2/3 code jobs today ({}): {} begun, none owes a brief",
            s.day, s.begun
        );
    }
    let pct = s.brief_pct.unwrap_or(0);
    let floor_flag = if s.below_floor {
        format!(" [BELOW {}% FLOOR]", s.min_pct)
    } else {
        String::new()
    };
    let land_tail = match &s.unread {
        Some(why) => format!("landed clean: UNKNOWN ({why})"),
        None => format!(
            "landed clean: {} briefed, {} draft-test, {} unbriefed",
            s.landed_clean_brief, s.landed_clean_draft_test, s.landed_clean_unbriefed
        ),
    };
    let owed_tail = if s.owing_none > 0 {
        format!(", {} begun owed no brief", s.owing_none)
    } else {
        String::new()
    };
    format!(
        "  tier 2/3 code jobs today ({}): {} begun, {} of {} owing a brief with one ({}%{}), {} with draft test{owed_tail}; {}",
        s.day, s.begun, s.with_brief, s.owing, pct, floor_flag, s.with_draft_test, land_tail
    )
}

/// Whether the daily below-floor alarm has already been sent for `day`.
pub fn alarm_already_sent(global: &Path, day: &str) -> bool {
    let path = global.join(".state").join(ALARM_FILE);
    let bytes = match read_regular(&path) {
        Ok(b) => b,
        Err(_) => return false, // fail-open-allow: unreadable alarm state sends the floor alarm rather than silencing it
    };
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|v| v.get("day").and_then(Value::as_str).map(|d| d == day))
        .unwrap_or(false)
}

/// Mark the daily below-floor alarm sent for `day`.
pub fn mark_alarm_sent(global: &Path, day: &str, now: f64) -> Result<(), String> {
    let dir = global.join(".state");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let path = dir.join(ALARM_FILE);
    let body = json!({"day": day, "at": now}).to_string();
    replace_atomic(&path, body.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Whether an added source/test line is a comment marker starting with `DRAFT ONLY` (case-insensitive, word boundary).
/// Matches `// DRAFT ONLY`, `# DRAFT ONLY`, `/* DRAFT ONLY`, `* DRAFT ONLY` — never string literals inside test assertions.
fn is_draft_only_comment(added_line: &str) -> bool {
    let trimmed = added_line.trim_start();
    let rest = if let Some(r) = trimmed.strip_prefix("//") {
        r.trim_start_matches('/')
    } else if let Some(r) = trimmed.strip_prefix('#') {
        r
    } else if let Some(r) = trimmed.strip_prefix("/*") {
        r
    } else if let Some(r) = trimmed.strip_prefix('*') {
        r
    } else {
        return false;
    };
    let rest = rest.trim_start();
    let lower = rest.to_ascii_lowercase();
    let Some(after_draft) = lower.strip_prefix("draft") else {
        return false;
    };
    if !after_draft.starts_with(char::is_whitespace) {
        return false;
    }
    let after_ws = after_draft.trim_start();
    let Some(after_only) = after_ws.strip_prefix("only") else {
        return false;
    };
    after_only.chars().next().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
}

pub fn draft_only_diff_hits(diff: &str) -> Vec<(String, String)> {
    const CODE_EXTS: [&str; 8] = [".rs", ".go", ".py", ".ts", ".tsx", ".js", ".mjs", ".sh"];
    let mut current_file: Option<String> = None;
    let mut hits = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            current_file = Some(rest.trim().to_owned());
            continue;
        }
        if line.starts_with("+++ ") || line.starts_with("--- ") {
            continue;
        }
        if let Some(added) = line.strip_prefix('+') {
            if let Some(file) = &current_file {
                let low_file = file.to_ascii_lowercase();
                let is_code = CODE_EXTS.iter().any(|ext| low_file.ends_with(ext));
                if is_code && is_draft_only_comment(added) && seen.insert(file.clone()) {
                    hits.push((file.clone(), added.trim().to_owned()));
                }
            }
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row_map(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn tier_brief_policy_five_parts_grace_maker_and_draft_only() {
        let words = tier_brief_words(&Map::new());
        assert_eq!(policy_for_family(Some("claude"), &words), Policy::None);
        assert_eq!(policy_for_family(Some("codex"), &words), Policy::None);
        assert_eq!(policy_for_family(Some("gpt-5"), &words), Policy::None);
        assert_eq!(policy_for_family(Some("gemini-agy"), &words), Policy::Say);
        assert_eq!(policy_for_family(Some("qwen4"), &words), Policy::Brief);
        assert_eq!(policy_for_family(Some("brand-new-cheap-fam"), &words), Policy::Brief);
        assert_eq!(policy_for_family(Some("qwen4"), &[]), Policy::Off);
        // The resident resolves a keyed edit once. A new tier keeps the other rows; deleting none= ends the exemption.
        let resolved = |edit: Value| {
            let mut values = row_map(json!({TIER_BRIEFS_KEY: edit}));
            crate::settings::by_word(&mut values);
            tier_brief_words(&values)
        };
        assert_eq!(policy_for_family(Some("codex"), &resolved(json!(["none="]))), Policy::Brief);
        let exemption = words.iter().find(|w| w.starts_with("none=")).unwrap();
        assert_eq!(policy_for_family(Some("codex"), &resolved(json!({"drop": [exemption]}))), Policy::Brief);
        let keyed_over = resolved(json!(["tier1=anthropic"]));
        assert_eq!(policy_for_family(Some("codex"), &keyed_over), Policy::None);
        assert_eq!(policy_for_family(Some("gemini-agy"), &keyed_over), Policy::Say);
        assert_eq!(policy_for_family(Some("qwen4"), &keyed_over), Policy::Brief);
        assert!(tier_brief_words(json!({"tasks.tier_briefs": []}).as_object().unwrap()).is_empty());

        let bare = row_map(json!({
            "id": "task/9001", "kind": "task", "title": "Fix bug", "next": "do it",
            "created": 1_800_000_100.0
        }));
        assert_eq!(inspect(&bare).missing().len(), 5);

        let briefed = row_map(json!({
            "id": "task/9002", "kind": "task", "title": "Fix timeout bug", "next": "update parser",
            "comments": [{"by": "lead-a", "text": "wrong: parser hangs on empty input\ncause: rust/crates/foo/src/bar.rs:42\nkeep: existing error codes must not change\ntest: fab test --crate fleetd-tasks\nask: if schema differs from prior"}]
        }));
        let bc = inspect(&briefed);
        assert!(bc.complete(), "missing: {:?}", bc.missing());
        assert!(!bc.has_draft_test);

        let readonly = row_map(json!({
            "id": "task/9003", "kind": "task", "title": "Count stale rows in ledger", "next": "count open rows",
            "comments": [{"by": "lead-a", "text": "wrong: unknown stale count\ncause: rust/crates/foo/src/bar.rs:10\nkeep: read-only, change no files\ndone when: prints open row count\nask: if ledger is unread"}]
        }));
        let rc = inspect(&readonly);
        assert!(rc.read_only && rc.complete(), "read/count/list needs no test: {:?}", rc.missing());

        let no_ending_cause = row_map(json!({
            "id": "task/9006", "kind": "task", "title": "Fix stale lane", "next": "patch",
            "comments": [{"by": "lead-a", "text": "wrong: lane stuck\ncause: tools/prior-art:48\nkeep: the sweep\nask: if empty"}]
        }));
        assert!(inspect(&no_ending_cause).has_cause_file_line, "cause: tools/prior-art:48 must count as the cause citation");
        for (text, counts) in [
            ("cause: tools/prior-art:48", true),
            ("cause: checks/settings.json:12", true),
            ("cause: checks/run:92", true),
            ("cause: x/y.json:5", true),
            ("cause: a.toml:3", true),
            ("cause: board.rs:1648", true),
            ("cause: prior-art:48", false),
            ("see 12:30", false),
            ("host:80", false),
            ("http://x:80", false),
            ("http://x/y.md:1", false),
        ] {
            assert_eq!(has_file_line_citation(text), counts, "text: {text}");
        }

        let fn_cause = row_map(json!({
            "id": "task/9009", "kind": "task", "title": "Fix the wall front", "next": "patch",
            "comments": [{"by": "lead-a", "text": "wrong: drift names a release that is none\ncause: rust/crates/fleetd-seats/src/wallfront.rs, fn drift, the line \"if resolved.is_dir() && resolved.parent()? != releases.as_path() { return None; }\" and the one like it above for releases\nkeep: the same-release answer\ntest: fab test --crate fleetd-seats\nask: if the live estate has no releases folder"}]
        }));
        assert!(inspect(&fn_cause).has_cause_file_line, "the 16675 sentence (path + fn, no line) must count as the cause place");
        let bare_path_cause = row_map(json!({
            "id": "task/9010", "kind": "task", "title": "Fix the wall front", "next": "patch",
            "comments": [{"by": "lead-a", "text": "wrong: drift names a release that is none\ncause: the path a/b.rs is wrong\nkeep: the same-release answer\ntest: fab test --crate fleetd-seats\nask: if the live estate has no releases folder"}]
        }));
        assert!(!inspect(&bare_path_cause).has_cause_file_line, "a cause with a path alone does not count");
        assert!(inspect(&bare_path_cause).missing().contains(&"cause at file:line"), "the bare path must leave the cause missing");

        let weak_then_good = row_map(json!({
            "id": "task/9011", "kind": "task", "title": "Fix the wall front", "next": "patch",
            "comments": [
                {"by": "lead-a", "text": "wrong: drift names a release that is none\ncause: the release lookup\nkeep: the same-release answer\ntest: fab test --crate fleetd-seats\nask: if the live estate has no releases folder"},
                {"by": "lead-b", "text": "cause: rust/crates/fleetd-seats/src/wallfront.rs, fn drift\nkeep: the same-release answer"}
            ]
        }));
        assert!(inspect(&weak_then_good).has_cause_file_line, "a good cause in a later comment must count even when the first cause line names no place");
        for (text, counts) in [
            ("rust/crates/fleetd-seats/src/wallfront.rs, fn drift, the line", true),
            ("rust/crates/foo/src/bar.rs func bar", true),
            ("rust/crates/foo/src/bar.rs def bar", true),
            ("rust/crates/foo/src/bar.rs, def of the release pin is wrong", false),
            ("rust/crates/foo/src/bar.rs bar()", true),
            ("board.rs fn drift", true),
            ("a/b.rs", false),
            ("the path a/b.rs is wrong", false),
            ("http://x/y.md fn drift", false),
            ("see 12:30 fn drift", false),
            ("host:80 fn drift", false),
            ("fn drift", false),
            ("fn drift in rust/crates/foo/src/bar.rs", true),
            ("rust/crates/foo/src/bar.rs, fn drift (the pinned line)", true),
        ] {
            assert_eq!(has_path_fn_citation(text), counts, "text: {text}");
        }

        for (title, criterion, hinted) in [
            ("Fix the page", "red first on the empty list", true),
            ("Failing test first: the page", "it shows", true),
            ("Fix the sign-in", "red first; danger: login", false),
            ("Fix the page", "shown live by fleet q main", false),
        ] {
            let row = row_map(json!({"title": title, "next": "fix", "criterion": criterion}));
            assert_eq!(red_first_hint(&row).is_some(), hinted, "{title} | {criterion}");
        }

        let dir = std::env::temp_dir().join(format!("g5-15046-brief-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_800_000_000.0;
        let _ = live_since(&dir, now);
        let old_row = row_map(json!({"id": "task/9004", "title": "Fix old", "next": "fix", "created": now - 1000.0}));
        let new_row = row_map(json!({"id": "task/9005", "title": "Fix new", "next": "fix", "created": now + 10.0}));
        assert!(matches!(gate_row(&dir, &old_row, Some("qwen4"), &words, 48.0, now + 60.0).1, GateVerdict::Grace { .. }));
        assert!(gate_row(&dir, &old_row, Some("qwen4"), &words, 48.0, now + 49.0 * 3600.0).1.blocks_start());
        assert!(gate_row(&dir, &new_row, Some("qwen4"), &words, 48.0, now + 60.0).1.blocks_start());

        assert_eq!(owed_by(Some("maker-a"), Some("lead-a"), Some("claude"), &words, "worker-q"), "maker-a");
        assert_eq!(owed_by(Some("worker-q"), Some("lead-a"), Some("qwen4"), &words, "worker-q"), "lead-a");
        assert_eq!(owed_by(Some("admin"), Some("lead-a"), None, &words, "worker-q"), "lead-a");

        let note = handoff_note("task/9001", &bare, "worker-q", Some("qwen4"), &words, "lead-a").unwrap();
        assert!(note.contains("needs a brief") && note.contains("owed by lead-a") && note.contains("DRAFT ONLY") && note.contains("same shape:"));
        let say_note = handoff_note("task/9001", &bare, "worker-g", Some("gemini-agy"), &words, "lead-a").unwrap();
        assert!(say_note.contains("not stopped"));
        assert!(handoff_note("task/9001", &bare, "lead-c", Some("claude"), &words, "lead-a").is_none());
        assert!(!bc.has_same_shape && bc.complete());
        let with_shape = row_map(json!({
            "id": "task/9007", "kind": "task", "title": "Fix timeout bug", "next": "update parser",
            "comments": [{"by": "lead-a", "text": "wrong: parser hangs\ncause: rust/crates/foo/src/bar.rs:42\nkeep: error codes\ntest: fab test -p foo\nask: if unclear\nsame shape: task/9002"}]
        }));
        assert!(inspect(&with_shape).has_same_shape);
        assert!(text_has_same_shape("Work row task/9007\nsame shape: task/9002"));
        assert!(!text_has_same_shape("Work row task/9007\nno shape line here"));
        let filed = row_map(json!({"id": "task/9008", "kind": "task", "title": "Fix timeout bug", "next": "update parser", "same_shape": "task/9002"}));
        assert!(inspect(&filed).has_same_shape, "a row carrying same_shape must read as naming its shape");
        let hits = same_shape_hits(&filed, [&briefed, &readonly], 3);
        let ids = same_shape_ids(&hits).unwrap();
        assert!(ids.contains("task/9002") && !ids.contains("task/9003"), "{ids}");
        let note = same_shape_note_from_hits(&hits).unwrap();
        assert!(note.contains("same shape? open tasks nearest in meaning") && note.contains("task/9002"), "{note}");
        assert_eq!(same_shape_note_from_hits(&hits).unwrap(), note, "one search serves the note and the ids");
        let inline = same_shape_line(&with_shape, [&briefed, &readonly], 3).unwrap();
        assert!(!inline.contains('\n') && inline.contains("task/9002") && !inline.contains("task/9003"), "{inline}");

        let diff = "+++ b/rust/crates/foo/tests/draft_check.rs\n+// DRAFT ONLY: red test for task/9001\n";
        assert_eq!(draft_only_diff_hits(diff).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daily_counter_tracks_brief_draft_test_and_clean_lands() {
        let dir = std::env::temp_dir().join(format!("g5-15046-daily-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_800_000_000.0;
        let with_brief = BriefCheck {
            read_only: false, has_input_path: true, has_wrong: true, has_cause_file_line: true,
            has_must_not_change: true, has_test_or_cmd: true, has_when_to_ask: true, has_draft_test: true,
            has_same_shape: false, self_brief_ignored: false,
        };
        let no_brief = BriefCheck {
            read_only: false, has_input_path: false, has_wrong: false, has_cause_file_line: false,
            has_must_not_change: false, has_test_or_cmd: false, has_when_to_ask: false, has_draft_test: false,
            has_same_shape: false, self_brief_ignored: false,
        };
        record_code_start(&dir, now, "worker-q", "qwen4", "project-a", "task/101", &with_brief, true).unwrap();
        record_code_start(&dir, now + 5.0, "worker-q", "qwen4", "project-a", "task/102", &no_brief, true).unwrap();
        let lands = vec![
            LandOutcome { branch: "lane/helper-worker-q-task-101".into(), author: "worker-q".into(), at_ms: (now as u64 + 60) * 1000, came_back: false, out_at_ms: Some(0) },
            LandOutcome { branch: "lane/helper-worker-q-task-102".into(), author: "worker-q".into(), at_ms: (now as u64 + 60) * 1000, came_back: true, out_at_ms: None },
        ];
        let sum = daily_summary(&dir, now + 120.0, 80, Some(&lands));
        assert_eq!((sum.begun, sum.with_brief, sum.with_draft_test, sum.without_brief), (2, 1, 1, 1));
        assert_eq!((sum.owing, sum.owing_none), (2, 0), "both starts owe a brief: no reading job, no landed-commit row");
        assert_eq!((sum.landed_clean_brief, sum.landed_clean_draft_test, sum.landed_clean_unbriefed), (1, 1, 0));
        assert_eq!(sum.brief_pct, Some(50));
        assert!(sum.below_floor);
        assert!(!alarm_already_sent(&dir, &sum.day));
        mark_alarm_sent(&dir, &sum.day, now + 120.0).unwrap();
        assert!(alarm_already_sent(&dir, &sum.day));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daily_share_counts_only_starts_that_owe_a_brief() {
        let dir = std::env::temp_dir().join(format!("g5-15319-owed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_800_000_000.0;
        let with_brief = BriefCheck {
            read_only: false, has_input_path: true, has_wrong: true, has_cause_file_line: true,
            has_must_not_change: true, has_test_or_cmd: true, has_when_to_ask: true, has_draft_test: false,
            has_same_shape: false, self_brief_ignored: false,
        };
        record_code_start(&dir, now, "worker-q", "qwen4", "project-a", "task/201", &with_brief, true).unwrap();
        record_code_start(&dir, now + 1.0, "worker-q", "qwen4", "project-a", "task/202", &BriefCheck { read_only: false, has_input_path: false, has_wrong: false, has_cause_file_line: false, has_must_not_change: false, has_test_or_cmd: false, has_when_to_ask: false, has_draft_test: false, has_same_shape: false, self_brief_ignored: false }, true).unwrap();
        record_code_start(&dir, now + 2.0, "worker-q", "qwen4", "project-a", "task/203", &with_brief, false).unwrap();
        record_code_start(&dir, now + 3.0, "worker-q", "qwen4", "project-a", "task/204", &with_brief, false).unwrap();
        let sum = daily_summary(&dir, now + 120.0, 80, Some(&[]));
        // Four begun, but only two owe a brief; one of those two had one. The share is 50% of the two that
        // owe, never 50% of the four; the two that owed none are said, and never lower the share.
        assert_eq!((sum.begun, sum.with_brief, sum.owing, sum.owing_none), (4, 1, 2, 2));
        assert_eq!(sum.brief_pct, Some(50));
        assert!(sum.below_floor, "50% of the two that owe is still below the 80 floor");
        let line = daily_line(&sum);
        assert!(line.contains("1 of 2 owing a brief with one (50%"), "the line names begun, owing and with one: {line}");
        assert!(line.contains("2 begun owed no brief"), "the line says how many owed none: {line}");
        let _ = std::fs::remove_dir_all(&dir);
        let quiet = std::env::temp_dir().join(format!("g5-16676-quiet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&quiet);
        record_code_start(&quiet, now, "worker-q", "qwen4", "project-a", "task/205", &with_brief, false).unwrap();
        record_code_start(&quiet, now + 1.0, "worker-q", "qwen4", "project-a", "task/206", &with_brief, false).unwrap();
        let none = daily_summary(&quiet, now + 120.0, 80, Some(&[]));
        assert_eq!((none.begun, none.owing, none.owing_none), (2, 0, 2));
        assert_eq!(none.brief_pct, None, "nothing owed a brief: there is no share");
        assert!(!none.below_floor, "a day with nothing owed keeps the alarm quiet");
        let quiet_line = daily_line(&none);
        assert!(quiet_line.contains("2 begun, none owes a brief"), "the line names the day and that nothing owed: {quiet_line}");
        assert!(!quiet_line.contains('%'), "a day with nothing owed prints no percent: {quiet_line}");
        let _ = std::fs::remove_dir_all(&quiet);
    }

    #[test]
    fn draft_only_comment_markers_and_frontier_digit_families() {
        let words = tier_brief_words(&Map::new());
        // Frontier digit-suffixed families (e.g. live demosd seat, gpt5) stay tier 1 (Policy::None),
        // while gptoss must NOT match gpt and stays Policy::Brief.
        assert_eq!(policy_for_family(Some("demosd"), &words), Policy::None);
        assert_eq!(policy_for_family(Some("gpt5"), &words), Policy::None);
        assert_eq!(policy_for_family(Some("gptoss"), &words), Policy::Brief);

        // String literal mentioning "DRAFT ONLY" in a test file must NOT be falsely refused at land.
        let literal_diff = "+++ b/rust/crates/foo/tests/brief_test.rs\n+    assert!(note.contains(\"DRAFT ONLY\"));\n";
        assert!(
            draft_only_diff_hits(literal_diff).is_empty(),
            "string literal in test file must not trigger draft-only refusal: {:?}",
            draft_only_diff_hits(literal_diff)
        );

        // Inline #[cfg(test)] comment marker inside src/*.rs and lowercase comments MUST be caught.
        let inline_diff = "+++ b/rust/crates/foo/src/parser.rs\n+    // draft only: temporary repro\n";
        assert_eq!(
            draft_only_diff_hits(inline_diff).len(),
            1,
            "inline #[cfg(test)] DRAFT ONLY comment in src/*.rs must be caught"
        );
        let py_diff = "+++ b/scripts/check.py\n+# DRAFT ONLY: repro\n";
        assert_eq!(draft_only_diff_hits(py_diff).len(), 1);
    }

    #[test]
    fn compact_brief_matches_multiline_at_start() {
        let dir = std::env::temp_dir().join(format!("brief-slash-{}", std::process::id()));
        let words = tier_brief_words(&Map::new());
        let gate = |by: &str, text: &str| {
            let row = row_map(json!({"id":"task/24873", "owner":"worker", "title":"Parser",
                "comments":[{"by":by, "text":text}]}));
            gate_row(&dir, &row, Some("qwen4"), &words, 0.0, 1_800_000_000.0)
        };
        let code = "KIND: cure\nwrong: hangs\ncause: src/parser.rs:42\nchange: exit\nkeep: flags\ntest: smoke\nask: unclear";
        let read = "INPUT: /srv/jobs/items.md\nKIND: read\nCHANGE: none\nRUN: count\nSTUCK: unclear";
        for (text, read_only, stop) in [
            (code.to_owned(), false, false),
            (code.replace("keep: flags", "keep:"), false, true),
            (read.to_owned(), true, false),
            (read.replace("none", "edit parser"), false, true),
            (read.replace("read", "read / cure"), false, true),
            (read.replace("/srv/jobs/items.md", "items"), true, true),
        ] {
            let multiline = gate("lead", &text);
            assert_eq!((multiline.0.read_only, multiline.1.blocks_start()), (read_only, stop), "{text}");
            assert_eq!(gate("lead", &text.replace('\n', " / ")), multiline, "{text}");
        }
        let (check, verdict) = gate("worker", &code.replace('\n', " / "));
        assert!(check.self_brief_ignored && verdict.blocks_start());
        assert!(!gate("lead", "compare x / ask: unclear").0.has_when_to_ask);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn read_job_and_kind_read_three_parts() {
        let words = tier_brief_words(&Map::new());
        let dir = std::env::temp_dir().join(format!("g5-15046-read-15058-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_800_000_000.0;
        let _ = live_since(&dir, now - 60.0);

        let task_15058 = row_map(json!({
            "id": "task/25058",
            "kind": "task",
            "state": "open",
            "owner": "fleet-demotc-qwen-2",
            "priority": "P2",
            "created": now,
            "title": "Switches that ship off, first 35: does the help text say what ends that?",
            "next": "One local helper reads /srv/fleet/journal/2026-12-25-qwen-supply/jobs/08-off-switches-a/input.md and writes answers.tsv beside it; no build. Brief in the first comment.",
            "criterion": "python3 /srv/fleet/journal/2026-12-25-qwen-supply/grade.py 08-off-switches-a ends with both parts kept, and one comment on task/24079 names the findings file and the counts",
            "refs": ["task/24079"],
            "comments": [{
                "by": "fleet-demogd-expert",
                "at": now,
                "text": "ROW: task/25058. task/24079 waits: 71 overdue switches, \"end\" = check whether it has happened, \"nothing\" = delete or turn on.\n\
INPUT: /srv/fleet/journal/2026-12-25-qwen-supply/jobs/08-off-switches-a/input.md, 35 items in parts A and B. All you need stands in it; run none of the commands in it.\n\
KNOWN: the question, the words and the form stand at its top.\n\
PRIOR-ART: /srv/docs/61-qwen-helpers.md:1 | earlier attempts: none-found, ls /srv/fleet/journal/2026-12-25-qwen-supply\n\
DO: one helper, no build. For each item: one word (end, why, nothing) and a quote copied letter for letter.\n\
OUTPUT: /srv/fleet/journal/2026-12-25-qwen-supply/jobs/08-off-switches-a/answers.tsv, one line an item: ID<tab>ANSWER<tab>QUOTE. Write after every ten items.\n\
DONE WHEN: python3 /srv/fleet/journal/2026-12-25-qwen-supply/grade.py 08-off-switches-a prints \"kept\" for both parts. Some items have answers known beforehand. One wrong throws its whole part away: a fresh helper reads that part once more. Wrong again: stop and say so here, the question is bad then. Do not open the folder key.\n\
RETURN: the grader's lines, then one comment on task/24079: findings/08-off-switches-a.tsv and the counts. No new rows from the findings: the holder of task/24079 reads the file with a stronger model."
            }]
        }));
        let (check_15058, verdict_15058) = gate_row(&dir, &task_15058, Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(check_15058.read_only, "task/25058 must be recognized as a read job");
        assert!(check_15058.complete(), "task/25058 read job must pass with 3 parts; missing={:?}", check_15058.missing());
        assert!(!verdict_15058.blocks_start(), "task/25058 must NOT be stopped: {verdict_15058:?}");

        // KIND: read + RUN: + STUCK: aliases satisfy a read job without cause/keep; missing STUCK: stops it.
        let kind_read_ok = row_map(json!({
            "id": "task/25059",
            "kind": "task",
            "owner": "fleet-demotc-qwen-2",
            "created": now,
            "title": "Classify 40 items",
            "next": "follow comment",
            "comments": [{
                "by": "lead-a",
                "at": now,
                "text": "KIND: read\nINPUT: /srv/jobs/items.md\nRUN: python3 /srv/jobs/grade.py\nSTUCK: if an item is blank, stop and ask"
            }]
        }));
        let (ck_ok, v_ok) = gate_row(&dir, &kind_read_ok, Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(ck_ok.read_only && ck_ok.complete() && !v_ok.blocks_start(), "KIND: read + RUN + STUCK must pass: {ck_ok:?} {v_ok:?}");

        let kind_read_missing_stuck = row_map(json!({
            "id": "task/25060",
            "kind": "task",
            "owner": "fleet-demotc-qwen-2",
            "created": now,
            "title": "Classify 40 items",
            "next": "follow comment",
            "comments": [{
                "by": "lead-a",
                "at": now,
                "text": "KIND: read\nINPUT: /srv/jobs/items.md\nDONE WHEN: answers.tsv written"
            }]
        }));
        let (ck_miss, v_miss) = gate_row(&dir, &kind_read_missing_stuck, Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(ck_miss.read_only && v_miss.blocks_start(), "read job missing STUCK/when-to-ask must stop");
        assert_eq!(ck_miss.missing(), vec!["when to ask"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: refusal: without this test a cheap seat bypasses the brief door by writing the five labels on its own row without a stronger seat answering.
    #[test]
    fn cheap_seat_self_brief_ignored_until_stronger_seat_answers() {
        let words = tier_brief_words(&Map::new());
        let dir = std::env::temp_dir().join(format!("g5-15046-self-brief-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_800_000_000.0;
        let _ = live_since(&dir, now - 60.0);

        // Cheap seat writing all 5 labels on its own row must STILL be stopped until a stronger seat answers!
        let self_briefed = row_map(json!({
            "id": "task/25061",
            "kind": "task",
            "owner": "fleet-demotc-qwen-2",
            "created": now,
            "title": "Fix parser",
            "next": "patch it",
            "comments": [{
                "by": "fleet-demotc-qwen-2",
                "at": now + 1.0,
                "text": "wrong: parser drops blank lines\ncause: rust/crates/foo/src/bar.rs:42\nkeep: CLI flags must not change\nrun: cargo test -p foo\nstuck: if schema differs"
            }]
        }));
        let (ck_self, v_self) = gate_row(&dir, &self_briefed, Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(ck_self.self_brief_ignored, "cheap seat self-briefing must set self_brief_ignored");
        assert!(v_self.blocks_start(), "fleet-demotc-qwen-2 writing the 5 labels on its own row must STILL stop: {v_self:?}");
        let self_note = handoff_note("task/25061", &self_briefed, "fleet-demotc-qwen-2", Some("qwen4"), &words, "lead-a").unwrap();
        assert!(
            self_note.contains("do not count until a stronger seat answers"),
            "handoff note must explain why cheap-seat lines did not count: {self_note}"
        );

        // Once a stronger seat answers on the row AFTER fleet-demotc-qwen-2's brief comment, it counts and passes!
        let mut endorsed = self_briefed.clone();
        endorsed.get_mut("comments").unwrap().as_array_mut().unwrap().push(json!({
            "by": "fleet-demogd-expert",
            "at": now + 5.0,
            "text": "confirmed, go ahead"
        }));
        let (ck_end, v_end) = gate_row(&dir, &endorsed, Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(ck_end.complete() && !v_end.blocks_start(), "stronger seat answering after cheap-seat brief endorses it: {ck_end:?} {v_end:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn code_job_rejects_prose_criterion_and_code_kind_beats_no_build() {
        let words = tier_brief_words(&Map::new());
        let dir = std::env::temp_dir().join(format!("g5-15046-tighten-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_800_000_000.0;
        let _ = live_since(&dir, now - 60.0);
        let mk = |id: &str, crit: Option<&str>, by: &str, text: &str| {
            let mut m = json!({"id": id, "kind": "task", "owner": "fleet-demotc-qwen-2", "created": now,
                "title": "Fix parser timeout", "next": "patch parser", "comments": [{"by": by, "at": now, "text": text}]});
            if let Some(c) = crit { m["criterion"] = json!(c); }
            row_map(m)
        };

        // (1) Prose criterion alone must stop code jobs; concrete command in criterion passes.
        let base_txt = "wrong: loops on trailing bytes\ncause: rust/crates/foo/src/bar.rs:42\nkeep: CLI flags\nask: if schema differs";
        let (ck1, v1) = gate_row(&dir, &mk("task/25062", Some("parser stops timing out"), "fleet-demogd-expert", base_txt), Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(!ck1.read_only && v1.blocks_start() && ck1.missing() == vec!["the test or command that decides"]);
        let (ck1_ok, v1_ok) = gate_row(&dir, &mk("task/25062", Some("cargo test -p fleetd-tasks passes"), "fleet-demogd-expert", base_txt), Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(!ck1_ok.read_only && ck1_ok.complete() && !v1_ok.blocks_start());

        // (2) KIND: cure/long-build, change:, or "no build on the hub" must stay a CODE job; KIND: read (no build) stays read.
        for (id, body) in [
            ("task/25063", "KIND: cure\nINPUT: /srv/jobs/bar.rs\nRUN: fab test -p fleetd-tasks (no build on the hub)\nSTUCK: ask"),
            ("task/25064", "KIND: cure, path\nINPUT: /srv/jobs/bar.rs\nRUN: fab test -p fleetd-tasks (no build on the hub)\nSTUCK: ask"),
            ("task/25065", "KIND: long-build\nINPUT: /srv/jobs/bar.rs\nRUN: fab test -p fleetd-tasks (no build on the hub)\nSTUCK: ask"),
            ("task/25066", "change: update bar.rs\nINPUT: /srv/jobs/bar.rs\nRUN: fab test -p fleetd-tasks (no build on the hub)\nSTUCK: ask"),
            ("task/25069", "wrong: bug\ncause: rust/crates/foo/src/bar.rs:42\nrun: fab test -p foo (no build on the hub)\nask: if unclear"),
        ] {
            let (ck, v) = gate_row(&dir, &mk(id, None, "fleet-demogd-expert", body), Some("qwen4"), &words, 48.0, now + 10.0);
            assert!(!ck.read_only && v.blocks_start(), "{id} must stay a stopped CODE job: {ck:?} {v:?}");
        }
        let read_txt = "KIND: read (no build)\nINPUT: /srv/jobs/items.md\nDONE WHEN: counts printed\nSTUCK: ask";
        let (ck_rp, v_rp) = gate_row(&dir, &mk("task/25067", None, "fleet-demogd-expert", read_txt), Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(ck_rp.read_only && ck_rp.complete() && !v_rp.blocks_start());

        // (3) PassCache reads each author seat at most once per pass (and pre-seeded hits memory directly).
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        let peer_seat = dir.join("seats").join("peer-qwen.json");
        std::fs::write(&peer_seat, json!({"seat": "peer-qwen", "family": "qwen4"}).to_string()).unwrap();
        let peer_row = mk("task/25068", None, "peer-qwen", &format!("{base_txt}\ntest: cargo test -p foo"));
        let mut cache = PassCache::default();
        let finished = crate::finished::Finished::empty(&dir, now + 10.0);
        assert!(gate_row_cached(&dir, &peer_row, Some("qwen4"), &words, 48.0, now + 10.0, &finished, &mut cache).0.self_brief_ignored);
        std::fs::remove_file(&peer_seat).unwrap();
        assert!(gate_row_cached(&dir, &peer_row, Some("qwen4"), &words, 48.0, now + 10.0, &finished, &mut cache).0.self_brief_ignored);
        let mut seeded = PassCache::from_families([("peer-qwen", "qwen4")]);
        assert!(gate_row_cached(&dir, &peer_row, Some("qwen4"), &words, 48.0, now + 10.0, &finished, &mut seeded).0.self_brief_ignored);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn anthropic_brief_counts_for_qwen4_row_but_qwen4_brief_does_not() {
        let words = tier_brief_words(&Map::new());
        let dir = std::env::temp_dir().join(format!("g5-15167-anthropic-brief-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_800_000_000.0;
        let _ = live_since(&dir, now - 60.0);

        let brief = "wrong: parser drops blank lines\ncause: rust/crates/foo/src/bar.rs:42\nkeep: CLI flags must not change\nrun: cargo test -p foo\nstuck: if schema differs";

        // A Claude agent (memo family `anthropic`) writes the brief on a qwen4 row: it counts, the row may start.
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        let claude_seat = dir.join("seats").join("claude-writer.json");
        std::fs::write(&claude_seat, json!({"seat": "claude-writer", "family": "anthropic"}).to_string()).unwrap();
        let claude_row = row_map(json!({
            "id": "task/25167", "kind": "task", "owner": "fleet-demotc-qwen-2", "created": now,
            "title": "Fix parser", "next": "patch it",
            "comments": [{"by": "claude-writer", "at": now + 1.0, "text": brief}]
        }));
        let mut cache = PassCache::default();
        let finished = crate::finished::Finished::empty(&dir, now + 10.0);
        let (ck, v) = gate_row_cached(&dir, &claude_row, Some("qwen4"), &words, 48.0, now + 10.0, &finished, &mut cache);
        assert!(!ck.self_brief_ignored, "an anthropic memo is a Claude seat, its brief must count: {ck:?}");
        assert!(ck.complete() && !v.blocks_start(), "claude brief on a qwen4 row must allow start: {ck:?} {v:?}");

        // A qwen4 agent writes its own brief: it does not count, the row is held.
        let qwen_seat = dir.join("seats").join("qwen-writer.json");
        std::fs::write(&qwen_seat, json!({"seat": "qwen-writer", "family": "qwen4"}).to_string()).unwrap();
        let qwen_row = row_map(json!({
            "id": "task/25168", "kind": "task", "owner": "fleet-demotc-qwen-2", "created": now,
            "title": "Fix parser", "next": "patch it",
            "comments": [{"by": "qwen-writer", "at": now + 1.0, "text": brief}]
        }));
        let mut cache2 = PassCache::default();
        let (ck2, v2) = gate_row_cached(&dir, &qwen_row, Some("qwen4"), &words, 48.0, now + 10.0, &finished, &mut cache2);
        assert!(ck2.self_brief_ignored, "a qwen4 seat's own brief must not count: {ck2:?}");
        assert!(v2.blocks_start(), "qwen4 self-brief must still hold: {v2:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_only_row_is_a_read_job_and_its_owners_brief_counts() {
        let words = tier_brief_words(&Map::new());
        let row = |title: &str, next: &str, text: &str| {
            row_map(json!({"id": "task/25723", "kind": "task", "owner": "fleet-demotc-qwen-2", "title": title, "next": next,
                "comments": [{"by": "fleet-demotc-qwen-2", "text": text}]}))
        };
        let check = |r: &Map<String, Value>| inspect_with_authors(r, Some("qwen4"), &words, &mut |_| None);
        let read = check(&row(
            "[probe] t15703 pile-3 batch 1/33: twenty kept branches with a part missing on main, ranks 1-20 newest first",
            "read-only triage of twenty kept pile-3 branches of task/25703, branches with a part missing on main, ranks 1-20 newest first by tip committer date. For each branch: (1) the missing part; (2) does main do it today another way, with file:line; (3) still wanted by an open task or a word of the owner, yes or no and why. MUST NOT CHANGE: no branch deleted, nothing landed, read only.",
            "input: /home/op/journal/t15703/piles.tsv (pile==3, status==kept), read only.\ncheck: twenty lines with a sha each\nask: the lead when a branch holds something that looks lost and good",
        ));
        assert!(read.read_only && read.complete() && !read.self_brief_ignored, "{read:?}");
        // Behind its tags, and with a later word that reads like an edit, the title still says read.
        assert!(check(&row("[probe] Read only: which rows would we delete or change first", "see the comment", "")).read_only);
        for (change, reads) in [("nothing; reading only", true), ("nothing in the repository: reading only, no lane", true), ("nothing but the text of the refusal", false), ("no longer print the sha", false)] {
            assert_eq!(check(&row("which test still sees it, table 01", &format!("change: {change}"), "")).read_only, reads, "{change}");
        }
        // The owner's own comment never makes its code job a read job.
        let code = check(&row("Fix parser", "patch it", "KIND: read\ninput: /srv/a.md\ncheck: one line\nask: if unclear"));
        assert!(!code.read_only && code.self_brief_ignored && code.missing().len() == 5, "{code:?}");
    }

    #[test]
    fn finished_rows_pass_brief_gate_without_second_done_test() {
        let words = tier_brief_words(&Map::new());
        let dir = std::env::temp_dir().join(format!("brief-finished-gate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_800_000_000.0;
        let _ = live_since(&dir, now - 60.0);

        let held_close = row_map(json!({
            "id": "task/25071", "kind": "task", "state": "open", "owner": "fleet-demotc-qwen-2", "project": "proj",
            "created": now, "title": "Fix bug", "next": "fix", "refs": [], "comments": [],
            "ev": "close_proposal", "by": "fleet-demotc-qwen-2", "at": now,
            "close_proposal": {"by": "fleet-demotc-qwen-2", "project": "proj", "at": now, "reason": "met", "hold_until": 1e15},
        }));
        assert!(matches!(gate_row(&dir, &held_close, Some("qwen4"), &words, 48.0, now + 10.0).1, GateVerdict::Allow));

        let superseded = row_map(json!({
            "id": "task/25072", "kind": "task", "state": "open", "owner": "fleet-demotc-qwen-2", "project": "proj", "lead": "lead-a",
            "created": now, "title": "Fix bug", "next": "fix", "refs": [],
            "ev": "comment", "by": "lead-a", "at": now + 5.0,
            "comments": [{"by": "lead-a", "at": now + 5.0, "text": "needs fix"}],
            "close_proposal": {"by": "fleet-demotc-qwen-2", "project": "proj", "at": now, "reason": "met", "hold_until": 1e15},
        }));
        assert!(gate_row(&dir, &superseded, Some("qwen4"), &words, 48.0, now + 10.0).1.blocks_start());

        let sha = "c".repeat(40);
        let cured = row_map(json!({
            "id": "task/25073", "kind": "task", "state": "open", "owner": "fleet-demotc-qwen-2", "project": "proj",
            "created": now, "title": "Fix bug", "next": "fix", "refs": [], "comments": [],
            "observed": {"by": "trunk-meter", "rank": "measured", "ts": now,
                         "commit": {"repo": "/repo", "sha": sha, "trunk": "origin/main"}},
        }));
        let mut waits = crate::finished::VersionWaits::new();
        waits.insert("/repo".to_owned(), [sha].into_iter().collect());
        let waiting = crate::finished::Finished::of(&dir, std::iter::empty(), now + 10.0, std::time::Duration::from_secs(1), Some(waits));
        let live = crate::finished::Finished::empty(&dir, now + 10.0);
        let mut cache = PassCache::default();
        assert!(matches!(gate_row_cached(&dir, &cured, Some("qwen4"), &words, 48.0, now + 10.0, &waiting, &mut cache).1, GateVerdict::Allow));
        assert!(matches!(gate_row_cached(&dir, &cured, Some("qwen4"), &words, 48.0, now + 10.0, &live, &mut cache).1, GateVerdict::Allow));

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An estate whose `live` release link names `sha` of `repo`, with `repo` holding that commit.
    fn estate_with_live(root: &Path, repo: &Path) -> String {
        let sha = {
            let out = std::process::Command::new("git").current_dir(repo).args(["rev-parse", "HEAD"]).output().unwrap();
            assert!(out.status.success(), "git rev-parse: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let estate = root.join("estate");
        let rel_live = estate.join("releases").join(&sha);
        std::fs::create_dir_all(&rel_live).unwrap();
        std::os::unix::fs::symlink(&rel_live, estate.join("live")).unwrap();
        std::fs::write(
            root.join("settings.json"),
            json!({fleetd_seats::seathooks::ESTATE_ROOT_KEY: estate.to_string_lossy()}).to_string(),
        )
        .unwrap();
        sha
    }

    fn git_repo(root: &Path) -> std::path::PathBuf {
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(&repo).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q"]);
        run(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "cure"]);
        repo
    }

    #[test]
    fn a_row_freed_by_a_live_commit_owes_no_brief_and_a_later_comment_restores_it() {
        let words = tier_brief_words(&Map::new());
        let dir = std::env::temp_dir().join(format!("g5-16691-live-look-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_800_000_000.0;
        let _ = live_since(&dir, now - 60.0);
        let repo = git_repo(&dir);
        let sha = estate_with_live(&dir, &repo);
        let repo_str = repo.to_string_lossy().into_owned();

        let row = |extra: Value| {
            let mut m = json!({"id": "task/26691", "kind": "task", "state": "open", "owner": "fleet-demotc-qwen-2",
                "project": "fleet", "created": now, "title": "Fix", "next": "fix", "refs": [], "comments": []});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() { m[k] = v; }
            row_map(m)
        };

        // Waits on live:SHA, freed, commit on main and live: no brief owed.
        let freed_live = row(json!({"after": [format!("live:{sha}")], "after_repo": repo_str, "after_freed": now - 10.0}));
        assert_eq!(live_look_sha(&dir, &freed_live).map(str::to_owned), Some(sha.clone()));
        assert!(!gate_row(&dir, &freed_live, Some("qwen4"), &words, 48.0, now + 10.0).1.blocks_start(),
            "a row freed by a live commit owes no brief");

        // The same row with a later comment that names a new part: the brief is owed again.
        let later = row(json!({"after": [format!("live:{sha}")], "after_repo": repo_str, "after_freed": now - 10.0,
            "comments": [{"by": "lead-a", "at": now - 5.0, "text": "PART: second-half still to build"}]}));
        assert!(live_look_sha(&dir, &later).is_none(), "a later comment naming a part restores the brief");
        assert!(gate_row(&dir, &later, Some("qwen4"), &words, 48.0, now + 10.0).1.blocks_start(),
            "the same row with a later part comment must still stop");

        // Not freed: no look, the brief is owed.
        let not_freed = row(json!({"after": [format!("live:{sha}")], "after_repo": repo_str}));
        assert!(live_look_sha(&dir, &not_freed).is_none(), "an unfreed row owes its brief");

        let reopened_after_free = row(json!({
            "after": [format!("live:{sha}")],
            "after_repo": repo_str,
            "after_freed": now - 10.0,
            "reopened_wrong_end": {"by": "reviewer-codex", "at": now - 5.0, "reason": "still broken"},
        }));
        assert!(
            live_look_sha(&dir, &reopened_after_free).is_none(),
            "a wait freed before a wrong-end reopening owes no live look"
        );
        assert!(
            gate_row(&dir, &reopened_after_free, Some("qwen4"), &words, 48.0, now + 10.0).1.blocks_start(),
            "a row reopened as a wrong end after its free must still stop for a brief"
        );

        // A NEW live wait freed strictly after an earlier wrong-end reopening still gives its look.
        let newer_wait_after_reopen = row(json!({
            "after": [format!("live:{sha}")],
            "after_repo": repo_str,
            "after_freed": now - 5.0,
            "reopened_wrong_end": {"by": "reviewer-codex", "at": now - 20.0, "reason": "earlier wrong end"},
        }));
        assert_eq!(
            live_look_sha(&dir, &newer_wait_after_reopen).map(str::to_owned),
            Some(sha.clone()),
            "a newer wait freed after an earlier wrong-end reopening still gives its sha"
        );

        let legacy_note_only = row(json!({
            "after": [format!("live:{sha}")],
            "after_repo": repo_str,
            "after_freed": now - 10.0,
            "note": format!("free: live:{sha} was taken out of main, so it is not live"),
        }));
        assert_eq!(
            live_look_sha(&dir, &legacy_note_only).map(str::to_owned),
            Some(sha.clone()),
            "legacy rows still carrying live:SHA behave as today without parsing note"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owed_by_writer_word_over_lead_and_policy_passes_writer_over() {
        // A `writer=SEAT` word in `tasks.tier_briefs` names the brief writer; no word falls to the lead.
        let mut words = tier_brief_words(&Map::new());
        words.push("writer=fleet-demorc".to_owned());
        assert_eq!(owed_by(Some("admin"), Some("lead-a"), None, &words, "worker-q"), "fleet-demorc",
            "a service maker with a writer word owes the writer");
        assert_eq!(owed_by(Some("admin"), Some("lead-a"), None, &[], "worker-q"), "lead-a",
            "a service maker with no writer word owes the lead");
        // The writer rests when it is the row's own owner or a system seat: fall to the lead.
        assert_eq!(owed_by(Some("admin"), Some("lead-a"), None, &words, "fleet-demorc"), "lead-a",
            "a writer that is the row's own owner rests, falling to the lead");
        // policy_for_family passes a `writer=` word over without a complaint: the families still read.
        assert_eq!(policy_for_family(Some("qwen4"), &words), Policy::Brief);
        assert_eq!(policy_for_family(Some("codex"), &words), Policy::None);
    }
}
