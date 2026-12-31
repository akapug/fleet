//! ONE judge read by every door (`board::startable_mask`, `lanefill_read_seat` & launch, `rowmove`,
//! `planlead`, and `handoff`).

use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use crate::git::{Git, How};
use crate::vcs::SELECTION_ENV;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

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
pub(crate) fn brief_field(line: &str) -> Option<(&'static str, &str)> {
    let (name, value) = line.split_once(':')?;
    let key = match name.to_ascii_lowercase().as_str() {
        "kind" => "kind",
        "change" => "change",
        "input" | "inputs" => "input",
        "same shape" | "same-shape" => "same shape",
        "what is wrong" | "wrong" | "fault" | "problem" | "symptom" | "bug" => "wrong",
        "cause" | "root cause" | "where" => "cause",
        "case" | "example" | "instance" => "case",
        "what must not change" | "must not change" | "do not change" | "keep" | "untouched"
        | "invariant" | "invariants" | "leave alone" => "keep",
        "done when" | "decide" | "criterion" => "decide",
        "run" | "test" | "deciding test" | "command" | "verify" | "check" | "proof" | "decides" => "test",
        "stuck" | "when to ask" | "ask" | "ask if" | "ask when" | "stop if" | "stop when"
        | "escalate" | "if not" | "if-not" => "ask",
        _ => return None,
    };
    Some((key, value))
}

/// Only split a labelled line before another brief label.
fn brief_fields(text: &str) -> Box<dyn Iterator<Item = (&'static str, &str)> + '_> {
    let is_brief = text
        .trim_start()
        .split(|c: char| !c.is_alphanumeric())
        .next()
        .is_some_and(|w| w.eq_ignore_ascii_case("BRIEF"));
    let by_line = text.lines().flat_map(|raw| {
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
    });
    if is_brief {
        return Box::new(by_line.chain(brief_fields_prose(text).into_iter()));
    }
    Box::new(by_line)
}

fn brief_fields_prose(text: &str) -> Vec<(&'static str, &str)> {
    let mut out = Vec::new();
    for segment in text.split(|c| c == '.' || c == ';' || c == '\n') {
        let seg = segment.trim();
        if seg.is_empty() {
            continue;
        }
        let low = seg.to_ascii_lowercase();
        // Try each label in order; the first match wins for this segment. Case-insensitive:
        // the ASCII labels have the same byte length in any case, so seg[n..] slices by prefix length.
        if let Some(_) = low.strip_prefix("keep:") {
            out.push(("keep", seg[5..].trim()));
        } else if let Some(_) = low.strip_prefix("test:") {
            out.push(("test", seg[5..].trim()));
        } else if let Some(_) = low.strip_prefix("decides:") {
            out.push(("test", seg[8..].trim()));
        } else if let Some(_) = low.strip_prefix("proof:") {
            out.push(("test", seg[6..].trim()));
        } else if let Some(_) = low.strip_prefix("proof is") {
            out.push(("test", seg[8..].trim()));
        } else if let Some(_) = low.strip_prefix("ask:") {
            out.push(("ask", seg[4..].trim()));
        } else if let Some(_) = low.strip_prefix("ask when") {
            out.push(("ask", seg[8..].trim()));
        } else if let Some(_) = low.strip_prefix("change:") {
            out.push(("change", seg[7..].trim()));
        }
    }
    out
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

pub struct PlaceCite {
    /// The path as written, without the `:line`.
    pub path: String,
    /// The line the token cites, when it names one.
    pub line: Option<usize>,
}

/// Whether a token names a file: its LAST part ends in one of [`PLACE_EXTS`].
fn is_file_place(tok: &str) -> bool {
    if tok.is_empty() || tok.starts_with('/') || tok.starts_with('~') {
        return false;
    }
    let last = tok.rsplit('/').next().unwrap_or(tok);
    let low = last.to_ascii_lowercase();
    PLACE_EXTS.iter().any(|ext| low.ends_with(ext))
}

/// Every place a brief text cites — a `path:line` or a bare `path` — in order, each path once.
pub fn cited_places(text: &str) -> Vec<PlaceCite> {
    let mut out: Vec<PlaceCite> = Vec::new();
    let mut push = |path: String, line: Option<usize>| {
        match out.iter_mut().find(|c| c.path == path) {
            // Prefer the occurrence that carries a line number (the more specific citation).
            Some(held) => held.line = held.line.or(line),
            None => out.push(PlaceCite { path, line }),
        }
    };
    for token in text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`' | ',' | ';')) {
        let tok = token.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
        if let Some((path, line_part)) = tok.rsplit_once(':') {
            let digits = line_part.split('-').next().unwrap_or("");
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if is_file_place(path) {
                push(path.to_owned(), digits.parse::<usize>().ok());
            }
            continue;
        }
        // A bare token with no `:` is a place when its last part names a file.
        if is_file_place(tok) {
            push(tok.to_owned(), None);
        }
    }
    out
}

/// The most places one brief verifies against main, so a long brief cannot read a whole repository.
const MAX_CITED_PLACES: usize = 8;

/// The main ref a checkout verifies against, tried in git's own spelling order. `None` when the
/// checkout names no main this computer holds (a project whose main is not here: verify nothing).
fn main_ref_of(checkout: &Path, git: &Git) -> Option<String> {
    for spec in ["origin/main", "origin/master", "main", "master"] {
        if let Some(sha) = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(checkout, spec) {
            if crate::gitread::oid(&sha) {
                return Some(spec.to_owned());
            }
        }
        let ran = git.call(checkout, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{spec}^{{commit}}")],
            How { unset: &SELECTION_ENV, ..How::default() });
        if ran.ok() && crate::gitread::oid(ran.out.trim()) {
            return Some(spec.to_owned());
        }
    }
    None
}

/// How a blob reads against `main_ref:path`.
enum BlobRead {
    Absent,
    Unread,
    Lines(usize),
}

fn main_tree_names(checkout: &Path, main_ref: &str, git: &Git) -> Option<BTreeSet<String>> {
    let ran = git.call(checkout, &["ls-tree", "-r", "--name-only", "--end-of-options", main_ref],
        How { raw: true, unset: &SELECTION_ENV, ..How::default() });
    if !ran.ok() {
        return None;
    }
    Some(ran.out.lines()
        .map(|line| line.rsplit('/').next().unwrap_or(line).to_owned())
        .filter(|name| !name.is_empty())
        .collect())
}

fn main_root_folders(checkout: &Path, main_ref: &str, git: &Git) -> Option<BTreeSet<String>> {
    let ran = git.call(checkout, &["ls-tree", "-d", "--name-only", "--end-of-options", main_ref],
        How { raw: true, unset: &SELECTION_ENV, ..How::default() });
    ran.ok().then(|| ran.out.lines().map(str::to_owned).collect())
}

/// How many lines a blob holds, as `wc -l` counts them (a final line with no newline still counts).
fn blob_read(checkout: &Path, main_ref: &str, path: &str, git: &Git) -> BlobRead {
    let spec = format!("{main_ref}:{path}");
    let ran = git.call(checkout, &["cat-file", "blob", "--end-of-options", &spec],
        How { raw: true, unset: &SELECTION_ENV, ..How::default() });
    if ran.ok() {
        return BlobRead::Lines(ran.out.lines().count());
    }
    // git names a missing path "does not exist"; any other failure is unread, not absent.
    let err = ran.err.to_ascii_lowercase();
    if err.contains("does not exist") || err.contains("exists on disk") || err.contains("not exist") {
        BlobRead::Absent
    } else {
        BlobRead::Unread
    }
}

pub fn verify_cited_places(checkouts: &[PathBuf], git: &Git, places: &[PlaceCite], text: &str, went_in: &str) -> Vec<String> {
    let has_cause_field = text.lines().any(|raw| {
        let line = raw.trim();
        let low = line.to_ascii_lowercase();
        if low.contains("<path>") || low.contains("<cause:") || low.contains("< cause:") {
            return false;
        }
        // The word `cause:` stands on its own: at the start of a line, or glued to a word in front of it
        // (a title's last word) — never inside another word ("because:"), and never a mention inside a line.
        low.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`' | ',' | ';' | '='))
            .any(|token| {
                let tok = token.trim_matches(|c: char| matches!(c, '.' | ':' | '!' | '?'));
                tok.eq_ignore_ascii_case("cause")
            })
    });
    if !has_cause_field {
        return Vec::new();
    }
    // A bare name that is the last part of a longer path in the same text is that path.
    let mut cited: Vec<PlaceCite> = Vec::new();
    for place in places {
        let longer = (!place.path.contains('/'))
            .then(|| places.iter().find(|p| p.path.rsplit_once('/').is_some_and(|(_, last)| last == place.path)))
            .flatten();
        let path = longer.map_or(&place.path, |p| &p.path);
        match cited.iter_mut().find(|c| c.path == *path) {
            Some(held) => held.line = held.line.max(place.line),
            None => cited.push(PlaceCite { path: path.clone(), line: place.line }),
        }
    }
    cited.truncate(MAX_CITED_PLACES);
    if cited.is_empty() {
        return Vec::new();
    }
    // Every repository's main must read: one that does not may hold any of these.
    let Some(repos) = checkouts.iter()
        .map(|c| c.is_dir().then(|| main_ref_of(c, git)).flatten().map(|main_ref| (c.as_path(), main_ref)))
        .collect::<Option<Vec<_>>>()
    else {
        return Vec::new();
    };
    if repos.is_empty() {
        return Vec::new();
    }
    for (checkout, _) in &repos {
        let _ = git.run_remote(checkout, &["fetch", "--quiet", "--no-tags", "origin"]);
    }
    let looked_in = repos.iter()
        .map(|(checkout, _)| checkout.file_name().and_then(|n| n.to_str()).unwrap_or("main").to_owned())
        .collect::<Vec<_>>()
        .join(", ");
    let mut tree_names: Option<Option<Vec<BTreeSet<String>>>> = None;
    let mut root_folders: Option<Option<Vec<BTreeSet<String>>>> = None;
    let mut notes = Vec::new();
    for place in &cited {
        let line_of_place = place.line
            .and_then(|num| text.lines().find(|raw| raw.contains(&place.path) && raw.contains(&format!("{}:{}", place.path, num))))
            .or_else(|| text.lines().find(|raw| raw.contains(&place.path)));
        if let Some(line) = line_of_place {
            let names_commit_or_lane = line
                .split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`' | ',' | ';' | ':'))
                .any(|token| {
                    let tok = token.trim_matches(|c: char| matches!(c, '.' | '!' | '?'));
                    (7..=40).contains(&tok.len()) && tok.bytes().all(|b| b.is_ascii_hexdigit()) || tok.starts_with("lane/")
                });
            if names_commit_or_lane {
                continue;
            }
        }
        let reads: Vec<BlobRead> = repos.iter().map(|(c, main_ref)| blob_read(c, main_ref, &place.path, git)).collect();
        if reads.iter().any(|r| matches!(r, BlobRead::Unread)) {
            continue;
        }
        let longest = reads.iter().filter_map(|r| match r { BlobRead::Lines(total) => Some(*total), _ => None }).max();
        if let Some(total) = longest {
            if let Some(line) = place.line.filter(|line| *line > total) {
                notes.push(format!("note, {went_in}: {}:{}, main holds {total} lines (looked in: {looked_in})", place.path, line));
            }
            continue;
        }
        let gone = if let Some((first, _)) = place.path.split_once('/') {
            root_folders
                .get_or_insert_with(|| repos.iter().map(|(c, main_ref)| main_root_folders(c, main_ref, git)).collect())
                .as_ref()
                .is_some_and(|roots| roots.iter().any(|set| set.contains(first)))
        } else {
            // A bare name found nowhere is silent unless it stands with a line: then the author cited a line
            // of a file no main has.
            place.line.is_some() && tree_names
                .get_or_insert_with(|| repos.iter().map(|(c, main_ref)| main_tree_names(c, main_ref, git)).collect())
                .as_ref()
                .is_some_and(|names| !names.iter().any(|set| set.contains(&place.path)))
        };
        if gone {
            notes.push(format!("note, {went_in}: main has no file {} (looked in: {looked_in})", place.path));
        }
    }
    notes
}

/// Whether a `case:` field's words name a day, a job, a row, or quoted words — the witness of the case.
fn case_names_a_witness(value: &str) -> bool {
    // Quoted words: "..." or '...' with something inside.
    if value.contains('"') || value.contains('\'') || value.contains('“') || value.contains('‘') {
        return true;
    }
    // A row or a job: task/123 or job_123.
    if value.contains("task/") || value.contains("job_") || value.contains("fab task") {
        return true;
    }
    // A day: a date shape, a day name, or a bare number that reads as a day.
    let low = value.to_ascii_lowercase();
    for day in ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday", "today", "yesterday", "tomorrow"] {
        if low.contains(day) {
            return true;
        }
    }
    value.bytes().any(|b| b.is_ascii_digit()) && (value.contains('-') || low.contains("20"))
}

pub fn case_witness_notes(text: &str) -> Vec<String> {
    let mut notes = Vec::new();
    for (key, value) in brief_fields(text) {
        if key == "case" && !value.is_empty() && !case_names_a_witness(value) {
            notes.push("the case names nobody who saw it: when, where, which words?".to_owned());
            break;
        }
    }
    notes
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

fn change_is_move_only(value: &str) -> bool {
    let low = value.to_ascii_lowercase().replace('-', " ");
    ["move only", "split only", "cut only"]
        .iter()
        .any(|phrase| has_word_bounded_phrase(&low, phrase))
}

/// Whether `text` holds `phrase` with a non-alphanumeric byte (or the ends) on both sides.
fn has_word_bounded_phrase(text: &str, phrase: &str) -> bool {
    let bytes = text.as_bytes();
    let pb = phrase.as_bytes();
    let mut start = 0;
    while let Some(pos) = text[start..].find(phrase) {
        let at = start + pos;
        let before_ok = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let end = at + pb.len();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = at + 1;
    }
    false
}

fn bare_file_name_in(text: &str) -> Option<&str> {
    for token in text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`')) {
        let tok = token.trim_matches(|c: char| matches!(c, '.' | '!' | '?'));
        // A bare name: no slash, ends in one of PLACE_EXTS, len > 3.
        if tok.contains('/') || tok.len() <= 3 {
            continue;
        }
        let low = tok.to_ascii_lowercase();
        if PLACE_EXTS.iter().any(|ext| low.ends_with(ext)) {
            return Some(tok);
        }
    }
    None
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
    takes_away: Option<bool>,
    acts: HashMap<String, Option<TakesAway>>,
    roles: HashMap<String, Option<String>>,
    leads: HashMap<String, Option<String>>,
    owners: std::sync::OnceLock<Vec<String>>,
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

    /// Whether the takes-away hold is on under `global`'s settings, read once per pass.
    fn takes_away_switch(&mut self, global: &Path) -> bool {
        if let Some(on) = self.takes_away {
            return on;
        }
        let on = takes_away_on(&crate::resident::values_arc(global));
        self.takes_away = Some(on);
        on
    }

    /// [`takes_away`] of `row`, once per pass for a row at its revision.
    fn takes_away_of(&mut self, row: &Map<String, Value>) -> Option<TakesAway> {
        let id = row.get("id").and_then(Value::as_str).unwrap_or("");
        let rev = row.get("rev").and_then(Value::as_u64).unwrap_or(0);
        let key = format!("{id}@{rev}");
        if let Some(hit) = self.acts.get(&key) {
            return hit.clone();
        }
        let got = takes_away(row);
        self.acts.insert(key, got.clone());
        got
    }

    /// Whether `by` is the owner (a person), by the home's owner names; read once per pass.
    fn is_owner(&self, global: &Path, by: &str) -> bool {
        let owners = self.owners.get_or_init(|| fleetd_seats::wake::rest::owner_names(global));
        fleetd_seats::wake::rest::is_owner_name(by, owners)
    }

    /// Whether `by` leads: a seat whose record says `lead`, or the authored lead of `project`; each read once per pass.
    fn is_lead(&mut self, global: &Path, by: &str, project: &str) -> bool {
        let seat = by.trim().to_ascii_lowercase();
        let role = match self.roles.get(&seat) {
            Some(hit) => hit.clone(),
            None => {
                let role = fleetd_seats::keycheck::recorded_role(global, global, by.trim()).ok().flatten();
                self.roles.insert(seat.clone(), role.clone());
                role
            }
        };
        if role.as_deref().is_some_and(|r| r == "lead") {
            return true;
        }
        if project.is_empty() {
            return false;
        }
        let lead = match self.leads.get(project) {
            Some(hit) => hit.clone(),
            None => {
                let lead = fleetd_seats::standin::lead_now(global, project, crate::clock::now()).ok().flatten();
                self.leads.insert(project.to_owned(), lead.clone());
                lead
            }
        };
        lead.as_deref().is_some_and(|l| l.trim().eq_ignore_ascii_case(by.trim()))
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
        || any_cause_field(|v| has_file_line_citation(v) || has_path_fn_citation(v))
        || blocks.iter().any(|b| change_is_move_only(b) && bare_file_name_in(b).is_some());

    let has_must_not_change = field("keep").is_some()
        || [
            "must not change", "do not change", "must stay", "leave untouched",
            "keep unchanged", "stays untouched", "do not touch",
        ]
        .iter()
        .any(|p| all_lower.contains(p));

    // For code jobs, a row's prose `criterion` / `criteria` never satisfies part 4 on its own (every row has one);
    // part 4 requires `check`, a `test:` field (including `decides:`), a test file, or a command.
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


/// `tasks.tier_brief_takes_away`: whether the brief gate holds, for a tier 2 or 3 seat, a row whose ACT takes away folders, branches, files or data that somebody else may still use.
pub const TAKES_AWAY_KEY: &str = "tasks.tier_brief_takes_away";
pub const TAKES_AWAY_DEFAULT: bool = true;

/// Whether the takes-away hold is on: the bool `values` carries under [`TAKES_AWAY_KEY`], else the shipped default.
pub fn takes_away_on(values: &Map<String, Value>) -> bool {
    values.get(TAKES_AWAY_KEY).and_then(Value::as_bool).unwrap_or(TAKES_AWAY_DEFAULT)
}

/// The one line the gate says where it holds a row for taking away: what the row lacks, why, and who lets it through.
/// Every door prints it after its own "needs a brief (missing: ...)" or "not started until it has ..."; the setting's
/// key stands in it, so a week's count of the times it spoke is a count of that key.
pub const TAKES_AWAY_HOLD: &str = "a line may-delete: yes in a comment on the row by the owner or a lead by name lets it through, and a later may-delete: no takes that back (its act takes away folders, branches, files or data that somebody else may still use, so a tier 2 or 3 seat is not offered it and starts no helper on it; a seat outside tiers 2 and 3 may do it; tasks.tier_brief_takes_away)";

/// The words of taking away an act may say. A clause needs one of these AND a thing of [`TAKEN_THINGS`].
const TAKES_AWAY_WORDS: [&str; 51] = [
    "delete", "deletes", "deleted", "deleting",
    "remove", "removes", "removed", "removing",
    "clean up", "cleans up", "cleaned up", "cleaning up", "cleanup", "clean-up", "cleaning", "cleans", "cleaned", "clean",
    "prune", "prunes", "pruned", "pruning",
    "purge", "purges", "purged", "purging",
    "wipe", "wipes", "wiped", "wiping",
    "retire", "retires", "retired", "retiring",
    "supersede", "supersedes", "superseded", "superseding",
    "take away", "takes away", "taken away", "taking away",
    "take out", "takes out", "taken out", "taking out",
    "move", "moves", "moved", "moving",
    "gc",
];
/// The things an act may name as taken: what somebody else may still use.
const TAKEN_THINGS: [&str; 23] = [
    "folder", "folders", "branch", "branches", "file", "files", "volume", "volumes", "room", "rooms",
    "record", "records", "worktree", "worktrees", "lane", "lanes", "home", "homes", "data",
    "dir", "dirs", "directory", "directories",
];
/// `move` and its forms take a place somebody else may still use, never a file or a datum the code designs.
const MOVE_FORMS: [&str; 4] = ["move", "moves", "moved", "moving"];
const MOVE_THINGS: [&str; 18] = [
    "folder", "folders", "branch", "branches", "volume", "volumes", "room", "rooms", "worktree", "worktrees",
    "lane", "lanes", "home", "homes", "dir", "dirs", "directory", "directories",
];
/// The sweepers that read each room first: a clause naming them takes nothing away by its own hand.
const SWEEPERS: [&str; 2] = ["fab work gc", "fab work release"];
/// One's own lane and scratch.
const OWN_MARKS: [&str; 11] = [
    "my lane", "own lane", "one's lane", "one's own", "my own", "its own", "their own", "scratch", "scratchpad", "tmpdir", "/tmp",
];
/// An article before a taking-away word makes it a noun (the cleanup, a delete), not the act.
const ARTICLES: [&str; 12] = ["a", "an", "the", "this", "that", "one", "each", "every", "its", "their", "another", "no"];
/// A participle right behind one of these, or right behind the thing itself, says what happens, not what to do.
const PASSIVE: [&str; 13] = ["is", "are", "was", "were", "be", "being", "been", "has", "have", "had", "get", "gets", "got"];
pub const MAY_LINE: &str = "may-delete:";
/// The labelled lines of a brief that state the act.
const ACT_LABELS: [&str; 4] = ["act:", "do:", "change:", "ops:"];
/// `room` meaning capacity ("gets room again", "has room", "room for") is no room of anybody's.
const ROOM_BEFORE: [&str; 11] = ["get", "gets", "have", "has", "had", "with", "without", "no", "enough", "more", "less"];
const ROOM_AFTER: [&str; 4] = ["again", "for", "to", "left"];

/// What a row's act says it takes away: the words of taking away and the things named, with the clauses that said
/// both, and whether the row's own act (its title or next) is among them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TakesAway {
    pub takes: Vec<String>,
    pub things: Vec<String>,
    pub own: bool,
    pub clauses: Vec<String>,
}

/// Whether `c` continues a word: a letter, a digit, `_` or `-` (so `room-moved` is one word, and `cleanup` is not `clean`).
fn word_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
}

/// Offsets where `word` stands in `low` (already lowercased) at word bounds.
fn word_hits(low: &str, word: &str) -> Vec<usize> {
    let bytes = low.as_bytes();
    if word.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = low[from..].find(word) {
        let at = from + i;
        let end = at + word.len();
        if (at == 0 || !word_char(bytes[at - 1])) && (end == bytes.len() || !word_char(bytes[end])) {
            out.push(at);
        }
        from = end;
    }
    out
}

/// Whether `s` ends with the word `w` at a word bound.
fn ends_with_word(s: &str, w: &str) -> bool {
    let Some(rest) = s.trim_end().strip_suffix(w) else { return false };
    rest.is_empty() || !rest.as_bytes()[rest.len() - 1].is_ascii_alphanumeric()
}

/// The first token of `text` naming a file of the repository: a path or bare name ending in one of [`PLACE_EXTS`]
/// (a `file.rs:line` counts by its path). A url never counts.
fn names_code_file(text: &str) -> Option<&str> {
    for token in text.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`' | ';')) {
        let tok = token.trim_matches(|c: char| matches!(c, '.' | ',' | ':' | '!' | '?' | '"'));
        if tok.starts_with("http://") || tok.starts_with("https://") || tok.is_empty() {
            continue;
        }
        let path = tok
            .rsplit_once(':')
            .filter(|(_, line)| {
                let d = line.split('-').next().unwrap_or("");
                !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())
            })
            .map_or(tok, |(p, _)| p);
        let low = path.to_ascii_lowercase();
        if PLACE_EXTS.iter().any(|ext| low.ends_with(ext)) {
            return Some(path);
        }
    }
    None
}

/// The row's own act lines (title, next) and the act lines of its comments (`ACT:`, `DO:`, `CHANGE:`, `OPS:`).
fn act_lines(row: &Map<String, Value>) -> (String, String) {
    let own = ["title", "next"]
        .iter()
        .filter_map(|key| row.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let mut brief = Vec::new();
    for c in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        for raw in c.get("text").and_then(Value::as_str).unwrap_or("").lines() {
            let line = raw.trim().trim_start_matches(['-', '*', ' ']).trim();
            let low = line.to_ascii_lowercase();
            if ACT_LABELS.iter().any(|l| low.starts_with(l)) {
                brief.push(line);
            }
        }
    }
    (own, brief.join("\n"))
}

/// All the words of the row's comments: a brief names the code it is about on its cause line as on its act lines.
fn comments_text(row: &Map<String, Value>) -> String {
    row.get("comments").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|c| c.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The clauses of `text`: split at `;`, `,`, `|` and a line end, and at a dot that ends a sentence (a dot inside
/// `x.rs` or `v1.2` is none).
fn clauses(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        let cut = matches!(c, b';' | b',' | b'|' | b'\n')
            || (c == b'.' && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace()));
        if cut {
            let clause = text[start..i].trim();
            if !clause.is_empty() {
                out.push(clause);
            }
            start = i + 1;
        }
        i += 1;
    }
    let clause = text[start..].trim();
    if !clause.is_empty() {
        out.push(clause);
    }
    out
}

/// Whether the `room` at `at` in `low` means capacity, not a room of somebody's.
fn room_is_capacity(low: &str, at: usize, word: &str) -> bool {
    let before = low[..at].trim_end();
    let prev = before.rsplit(|c: char| c.is_whitespace()).next().unwrap_or("");
    let after = low[at + word.len()..].trim_start();
    let next = after
        .split(|c: char| c.is_whitespace())
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | ')' | '!'));
    ROOM_BEFORE.contains(&prev) || ROOM_AFTER.contains(&next)
}

/// `(takes, things)` one clause says as an ACT of taking away: None when it says none, when it names a sweeper, one's
/// own lane or scratch, or a file of the repository (code a landing changes), or when it has only one of the halves.
fn clause_takes(clause: &str) -> Option<(Vec<String>, Vec<String>)> {
    let low = clause.to_ascii_lowercase();
    if SWEEPERS.iter().any(|s| low.contains(s))
        || OWN_MARKS.iter().any(|s| low.contains(s))
        || names_code_file(clause).is_some()
    {
        return None;
    }
    // Every hit of every word, longest first where they start together, so `clean up` stands and the `clean` inside it
    // does not count twice.
    let mut hits: Vec<(usize, &'static str)> = TAKES_AWAY_WORDS
        .iter()
        .flat_map(|word| word_hits(&low, word).into_iter().map(move |at| (at, *word)))
        .collect();
    hits.sort_by_key(|(at, word)| (*at, std::cmp::Reverse(word.len())));
    let mut takes: Vec<String> = Vec::new();
    let mut covered_to = 0;
    for (at, word) in hits {
        if at < covered_to {
            continue;
        }
        let before = low[..at].trim_end();
        // A noun behind an article (the cleanup, a delete) is not the act; neither is a participle that says what
        // happens ("has their data deleted", "is removed at landing").
        let noun = ARTICLES.iter().any(|a| ends_with_word(before, a));
        let said = word.ends_with("ed")
            && (PASSIVE.iter().any(|p| ends_with_word(before, p)) || TAKEN_THINGS.iter().any(|t| ends_with_word(before, t)));
        covered_to = at + word.len();
        if !noun && !said {
            takes.push(word.to_owned());
        }
    }
    if takes.is_empty() {
        return None;
    }
    let mut things: Vec<String> = Vec::new();
    for word in TAKEN_THINGS {
        if word_hits(&low, word).iter().any(|&at| !room_is_capacity(&low, at, word)) {
            things.push(word.to_owned());
        }
    }
    if takes.iter().any(|t| MOVE_FORMS.contains(&t.as_str())) {
        things.retain(|t| MOVE_THINGS.contains(&t.as_str()));
    }
    (!things.is_empty()).then_some((takes, things))
}

pub fn takes_away(row: &Map<String, Value>) -> Option<TakesAway> {
    let (own, brief) = act_lines(row);
    if own.is_empty() && brief.is_empty() {
        return None;
    }
    let mut out = TakesAway::default();
    for (text, is_own) in [(&own, true), (&brief, false)] {
        for clause in clauses(text) {
            if let Some((takes, things)) = clause_takes(clause) {
                out.takes.extend(takes);
                out.things.extend(things);
                out.own |= is_own;
                out.clauses.push(clause.to_owned());
            }
        }
    }
    if out.takes.is_empty() {
        return None;
    }
    let refs: Vec<&str> = row
        .get("refs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    // A row whose own act or refs name a file of the repository changes code a landing carries: never held. When only
    // the brief's act lines say it, code named anywhere in the brief says the same: on its cause line as on its act
    // lines.
    let said = (!out.own).then(|| comments_text(row));
    let code = names_code_file(&own)
        .or_else(|| refs.iter().find_map(|r| names_code_file(r)))
        .or_else(|| said.as_deref().and_then(names_code_file));
    if code.is_some() {
        return None;
    }
    out.takes.sort();
    out.takes.dedup();
    out.things.sort();
    out.things.dedup();
    Some(out)
}

/// The project a row is filed under: its `project`, else its `about`.
fn row_project(row: &Map<String, Value>) -> &str {
    row.get("project")
        .or_else(|| row.get("about"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or("")
}

/// Who on the row said a held row may go: the author of a comment holding a line that begins with [`MAY_LINE`] and
/// says yes, when the author is the owner (a person) or a lead by name: the row's own `lead`, a seat whose record says
/// `lead`, or the lead of the row's project. The last such line of theirs decides, so a later no takes back an earlier
/// yes. No other word is read: a line in the title or the next line is the seat's own writing, and a sentence of any
/// kind is nobody's word. None when nobody did, or when a reading that decides it did not read.
fn may_line(global: &Path, row: &Map<String, Value>, cache: &mut PassCache) -> Option<String> {
    let project = row_project(row);
    let (mut last_lets, mut last_by) = (None, String::new());
    for c in row.get("comments").and_then(Value::as_array).into_iter().flatten() {
        let Some(by) = c.get("by").and_then(Value::as_str).map(str::trim).filter(|b| !b.is_empty()) else { continue };
        let low = c.get("text").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
        let Some(lets) = line_lets(&low) else { continue };
        let named_lead = row.get("lead").and_then(Value::as_str).is_some_and(|l| l.trim().eq_ignore_ascii_case(by));
        if named_lead || cache.is_owner(global, by) || cache.is_lead(global, by, project) {
            last_lets = Some(lets);
            last_by = by.to_owned();
        }
    }
    last_lets.filter(|lets| *lets).map(|_| last_by)
}

/// What the last line of `low` (already lowercased) that begins with [`MAY_LINE`] says: None when no line does; true
/// when it says yes, false when it says no.
fn line_lets(low: &str) -> Option<bool> {
    low.lines().into_iter().filter_map(|line| {
        let word = line.trim_start().strip_prefix(MAY_LINE)?.trim_start();
        let first = word.split_whitespace().next()?;
        match first.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | '!' | ')')) {
            "yes" => Some(true),
            "no" => Some(false),
            _ => None,
        }
    }).next_back()
}

/// Why `row` is held for a seat of `family` because its act takes away what somebody else may still use: the one line
/// [`TAKES_AWAY_HOLD`]. None for a seat outside tiers 2 and 3, a switched-off hold ([`TAKES_AWAY_KEY`]), an act that
/// takes nothing away, and a row carrying the fixed line of the owner's or a lead's in a comment.
pub fn takes_away_hold_cached(
    global: &Path,
    row: &Map<String, Value>,
    family: Option<&str>,
    words: &[String],
    cache: &mut PassCache,
) -> Option<&'static str> {
    if policy_for_family(family, words) != Policy::Brief
        || !cache.takes_away_switch(global)
        || cache.takes_away_of(row).is_none()
    {
        return None;
    }
    may_line(global, row, cache).is_none().then_some(TAKES_AWAY_HOLD)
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
    if policy_for_family(family, words) != Policy::Brief {
        return (check, GateVerdict::Allow);
    }
    if let Some(hold) = takes_away_hold_cached(global, row, family, words, cache) {
        let age_s = row_entry_at(row).map_or(0.0, |t| (now - t).max(0.0));
        return (check, GateVerdict::Stop { missing: vec![hold], age_s });
    }
    if finished.row(row) || crate::finished::trunk_commit(row).is_some() || live_look_sha(global, row).is_some() {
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


/// The comment that ends a row, as [`no_cure_hold`] names it.
#[derive(Clone, Debug)]
pub struct NoCure {
    /// Who wrote the verdict (`by` of the comment).
    pub by: String,
    /// The comment's `at` epoch, 0 when it carries none.
    pub at: f64,
    /// The words that carry the verdict, clipped for a one-line reason.
    pub said: String,
}

impl NoCure {
    /// The hold's one sentence, naming who ended the row, the words that say so, and how the hold lifts.
    pub fn why(&self) -> String {
        format!(
            "a comment by {} ends the row: \"{}\" — a later GO or new brief of the same seat lifts it",
            self.by, self.said
        )
    }
}

/// What one comment's newest verdict says for its row: the row ends, or the same person's later word takes a
/// standing end back. `Ends` carries the words that say so, for the hold's reason.
enum RowVerdict {
    Ends(String),
    Lifts,
}

/// The verdict `text` carries as a row comment, None when it judges nothing: quoted spans never count (a
/// `"NO CURE"` inside somebody else's sentence is talk, not a verdict), and `NO on <sha>` names a commit,
/// never the row.
fn row_verdict(text: &str) -> Option<RowVerdict> {
    let plain = unquote_spans(text);
    let t = plain.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(said) = ends_row_said(t) {
        return Some(RowVerdict::Ends(said));
    }
    if says_go(t) || is_new_brief(t) {
        return Some(RowVerdict::Lifts);
    }
    None
}

/// Whether `text` — one comment — is a NO verdict that ends its row (the `Ends` arm of [`row_verdict`]). The
/// comment door asks this of the comment just written to tell the owner once (`comment_ask`).
pub fn no_cure_verdict(text: &str) -> bool {
    matches!(row_verdict(text), Some(RowVerdict::Ends(_)))
}

/// Whether `text` — one comment — moves the row's end verdict either way: a sentence-opening NO CURE / END THE ROW / CLOSE THIS ROW, a GO, or a new BRIEF (the `Lifts` arm).
pub fn verdict_comment(text: &str) -> bool {
    row_verdict(text).is_some()
}

/// `text` with every `"..."` span replaced by a space: a quoted no inside somebody else's sentence does not
/// hold, and a quoted GO does not lift. An unclosed quote is literal (it ends nothing it did not open).
fn unquote_spans(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let (n, mut out, mut i) = (chars.len(), String::with_capacity(text.len()), 0);
    while i < n {
        if chars[i] == '"' {
            if let Some(close) = chars[i + 1..].iter().position(|&c| c == '"') {
                out.push(' ');
                i += close + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// `low` (already lowercased) starts with `word` at a word boundary.
fn starts_word(low: &str, word: &str) -> bool {
    low.starts_with(word)
        && low[word.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric())
}

fn no_on_commit(low: &str) -> bool {
    let Some(rest) = low.strip_prefix("no on ") else { return false };
    let word: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
    word.len() >= 7
        && word.chars().all(|c| c.is_ascii_hexdigit())
        && word.chars().any(|c| c.is_ascii_digit())
        && rest[word.len()..].chars().next().is_none_or(|c| !c.is_ascii_alphanumeric())
}

/// The byte offsets where a sentence of `t` opens: the text's own first word and the first word after each
/// `.`, `!`, `?` or newline, each past whitespace and markdown bullets (`-`, `*`, `>`), so "- end the row"
/// still opens with the verdict. A `;` or `:` does not open one — "No: the test passes" and "read it; NO
/// CURE." keep the verdict inside the sentence, where it is talk.
fn sentence_starts(t: &str) -> Vec<usize> {
    let b = t.as_bytes();
    let open = |mut j: usize| {
        loop {
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < b.len() && matches!(b[j], b'-' | b'*' | b'>') {
                j += 1;
                continue;
            }
            return j;
        }
    };
    let mut out = vec![open(0)];
    let mut i = 0;
    while i < b.len() {
        if matches!(b[i], b'.' | b'!' | b'?' | b'\n') {
            let j = open(i + 1);
            if j < b.len() {
                out.push(j);
            }
        }
        i += 1;
    }
    out
}

fn follows_allows_verdict(tail: &str) -> bool {
    let tail = tail.trim_start();
    let Some(first) = tail.chars().next() else {
        return true;
    };
    if !first.is_alphanumeric() {
        return true;
    }
    ["with this", "now", "here"].iter().any(|w| starts_word(tail, w))
}

/// The words of `t` that carry an end verdict, or None: a sentence of `t` that OPENS with the verdict — `NO CURE`, `END THE ROW` or `CLOSE THIS ROW` as its first words ([`sentence_starts`], [`follows_allows_verdict`]).
fn ends_row_said(t: &str) -> Option<String> {
    let low = t.to_ascii_lowercase();
    if no_on_commit(&low) {
        return None;
    }
    for at in sentence_starts(t) {
        let rest = &low[at..];
        for phrase in ["no cure", "end the row", "close this row"] {
            if starts_word(rest, phrase) && follows_allows_verdict(&rest[phrase.len()..]) {
                return Some(phrase_said(t, at, phrase.len()));
            }
        }
    }
    None
}

/// Whether `t` says GO: a line that opens with the word (GO, GO:, go ahead), the lift a later comment of the
/// same person carries.
fn says_go(t: &str) -> bool {
    t.lines().any(|line| {
        let l = line.trim().trim_start_matches(['-', '*', ' ']).trim_start().to_ascii_lowercase();
        l == "go" || (l.starts_with("go") && l[2..].chars().next().is_some_and(|c| !c.is_ascii_alphanumeric()))
    })
}

/// Whether `t` is a new brief: a labelled line of the diagnostic core (`wrong:`, `cause:`, `change:`) — a
/// comment carrying one takes a standing end back, as the gate's own brief fields read it.
fn is_new_brief(t: &str) -> bool {
    brief_fields(t).any(|(key, _)| matches!(key, "wrong" | "cause" | "change"))
}

/// The sentence of `t` around the phrase at `at..at+len`, clipped — for a verdict's quote.
fn phrase_said(t: &str, at: usize, len: usize) -> String {
    let bytes = t.as_bytes();
    let mut start = at;
    while start > 0 && !matches!(bytes[start - 1], b'.' | b'!' | b'?' | b'\n') {
        start -= 1;
    }
    let mut end = at + len;
    while end < bytes.len() && !matches!(bytes[end], b'.' | b'!' | b'?' | b'\n') {
        end += 1;
    }
    clip_words(t[start..end].trim(), 160)
}

/// `s` as one line of at most `max` chars.
fn clip_words(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(max).collect()
}

fn newest_verdict<'a>(
    comments: &'a [Value],
    person: &str,
    aliases: &std::collections::BTreeMap<String, String>,
) -> Option<(bool, &'a Map<String, Value>, String)> {
    for c in comments.iter().rev().filter_map(Value::as_object) {
        let Some(by) = c.get("by").and_then(Value::as_str) else { continue };
        if !fleetd_bones::seat_passes::lifecycle::same_seat(person, by, aliases) {
            continue;
        }
        let Some(text) = c.get("text").and_then(Value::as_str) else { continue };
        match row_verdict(text) {
            Some(RowVerdict::Ends(said)) => return Some((true, c, said)),
            Some(RowVerdict::Lifts) => return Some((false, c, String::new())),
            None => {}
        }
    }
    None
}

pub fn no_cure_hold(global: Option<&Path>, row: &Map<String, Value>) -> Option<NoCure> {
    let comments = row.get("comments").and_then(Value::as_array).filter(|a| !a.is_empty())?;
    let aliases = global.map(fleetd_seats::record::current_names).unwrap_or_default();
    let aliases = aliases.as_ref();
    let owner = crate::record::owner_of(row);
    let lead = global.and_then(|g| crate::actuator::project_lead(g, crate::verbs::tagged_project(row)));
    for person in [lead.as_deref(), (!owner.is_empty()).then_some(owner)].into_iter().flatten() {
        if let Some((true, c, said)) = newest_verdict(comments, person, aliases) {
            return Some(NoCure {
                by: c.get("by").and_then(Value::as_str).unwrap_or(person).to_owned(),
                at: c.get("at").and_then(Value::as_f64).unwrap_or(0.0),
                said,
            });
        }
    }
    None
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
        // Frontier digit-suffixed families (e.g. live demotd seat, gpt5) stay tier 1 (Policy::None),
        // while gptoss must NOT match gpt and stays Policy::Brief.
        assert_eq!(policy_for_family(Some("demotd"), &words), Policy::None);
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
            "owner": "fleet-demovc-qwen-2",
            "priority": "P2",
            "created": now,
            "title": "Switches that ship off, first 35: does the help text say what ends that?",
            "next": "One local helper reads /srv/fleet/journal/2026-12-25-qwen-supply/jobs/08-off-switches-a/input.md and writes answers.tsv beside it; no build. Brief in the first comment.",
            "criterion": "python3 /srv/fleet/journal/2026-12-25-qwen-supply/grade.py 08-off-switches-a ends with both parts kept, and one comment on task/24079 names the findings file and the counts",
            "refs": ["task/24079"],
            "comments": [{
                "by": "fleet-demohd-expert",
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
            "owner": "fleet-demovc-qwen-2",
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
            "owner": "fleet-demovc-qwen-2",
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
            "owner": "fleet-demovc-qwen-2",
            "created": now,
            "title": "Fix parser",
            "next": "patch it",
            "comments": [{
                "by": "fleet-demovc-qwen-2",
                "at": now + 1.0,
                "text": "wrong: parser drops blank lines\ncause: rust/crates/foo/src/bar.rs:42\nkeep: CLI flags must not change\nrun: cargo test -p foo\nstuck: if schema differs"
            }]
        }));
        let (ck_self, v_self) = gate_row(&dir, &self_briefed, Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(ck_self.self_brief_ignored, "cheap seat self-briefing must set self_brief_ignored");
        assert!(v_self.blocks_start(), "fleet-demovc-qwen-2 writing the 5 labels on its own row must STILL stop: {v_self:?}");
        let self_note = handoff_note("task/25061", &self_briefed, "fleet-demovc-qwen-2", Some("qwen4"), &words, "lead-a").unwrap();
        assert!(
            self_note.contains("do not count until a stronger seat answers"),
            "handoff note must explain why cheap-seat lines did not count: {self_note}"
        );

        // Once a stronger seat answers on the row AFTER fleet-demovc-qwen-2's brief comment, it counts and passes!
        let mut endorsed = self_briefed.clone();
        endorsed.get_mut("comments").unwrap().as_array_mut().unwrap().push(json!({
            "by": "fleet-demohd-expert",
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
            let mut m = json!({"id": id, "kind": "task", "owner": "fleet-demovc-qwen-2", "created": now,
                "title": "Fix parser timeout", "next": "patch parser", "comments": [{"by": by, "at": now, "text": text}]});
            if let Some(c) = crit { m["criterion"] = json!(c); }
            row_map(m)
        };

        // (1) Prose criterion alone must stop code jobs; concrete command in criterion passes.
        let base_txt = "wrong: loops on trailing bytes\ncause: rust/crates/foo/src/bar.rs:42\nkeep: CLI flags\nask: if schema differs";
        let (ck1, v1) = gate_row(&dir, &mk("task/25062", Some("parser stops timing out"), "fleet-demohd-expert", base_txt), Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(!ck1.read_only && v1.blocks_start() && ck1.missing() == vec!["the test or command that decides"]);
        let (ck1_ok, v1_ok) = gate_row(&dir, &mk("task/25062", Some("cargo test -p fleetd-tasks passes"), "fleet-demohd-expert", base_txt), Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(!ck1_ok.read_only && ck1_ok.complete() && !v1_ok.blocks_start());

        // (2) KIND: cure/long-build, change:, or "no build on the hub" must stay a CODE job; KIND: read (no build) stays read.
        for (id, body) in [
            ("task/25063", "KIND: cure\nINPUT: /srv/jobs/bar.rs\nRUN: fab test -p fleetd-tasks (no build on the hub)\nSTUCK: ask"),
            ("task/25064", "KIND: cure, path\nINPUT: /srv/jobs/bar.rs\nRUN: fab test -p fleetd-tasks (no build on the hub)\nSTUCK: ask"),
            ("task/25065", "KIND: long-build\nINPUT: /srv/jobs/bar.rs\nRUN: fab test -p fleetd-tasks (no build on the hub)\nSTUCK: ask"),
            ("task/25066", "change: update bar.rs\nINPUT: /srv/jobs/bar.rs\nRUN: fab test -p fleetd-tasks (no build on the hub)\nSTUCK: ask"),
            ("task/25069", "wrong: bug\ncause: rust/crates/foo/src/bar.rs:42\nrun: fab test -p foo (no build on the hub)\nask: if unclear"),
        ] {
            let (ck, v) = gate_row(&dir, &mk(id, None, "fleet-demohd-expert", body), Some("qwen4"), &words, 48.0, now + 10.0);
            assert!(!ck.read_only && v.blocks_start(), "{id} must stay a stopped CODE job: {ck:?} {v:?}");
        }
        let read_txt = "KIND: read (no build)\nINPUT: /srv/jobs/items.md\nDONE WHEN: counts printed\nSTUCK: ask";
        let (ck_rp, v_rp) = gate_row(&dir, &mk("task/25067", None, "fleet-demohd-expert", read_txt), Some("qwen4"), &words, 48.0, now + 10.0);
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
            "id": "task/25167", "kind": "task", "owner": "fleet-demovc-qwen-2", "created": now,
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
            "id": "task/25168", "kind": "task", "owner": "fleet-demovc-qwen-2", "created": now,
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
            row_map(json!({"id": "task/25723", "kind": "task", "owner": "fleet-demovc-qwen-2", "title": title, "next": next,
                "comments": [{"by": "fleet-demovc-qwen-2", "text": text}]}))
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
            "id": "task/25071", "kind": "task", "state": "open", "owner": "fleet-demovc-qwen-2", "project": "proj",
            "created": now, "title": "Fix bug", "next": "fix", "refs": [], "comments": [],
            "ev": "close_proposal", "by": "fleet-demovc-qwen-2", "at": now,
            "close_proposal": {"by": "fleet-demovc-qwen-2", "project": "proj", "at": now, "reason": "met", "hold_until": 1e15},
        }));
        assert!(matches!(gate_row(&dir, &held_close, Some("qwen4"), &words, 48.0, now + 10.0).1, GateVerdict::Allow));

        let superseded = row_map(json!({
            "id": "task/25072", "kind": "task", "state": "open", "owner": "fleet-demovc-qwen-2", "project": "proj", "lead": "lead-a",
            "created": now, "title": "Fix bug", "next": "fix", "refs": [],
            "ev": "comment", "by": "lead-a", "at": now + 5.0,
            "comments": [{"by": "lead-a", "at": now + 5.0, "text": "needs fix"}],
            "close_proposal": {"by": "fleet-demovc-qwen-2", "project": "proj", "at": now, "reason": "met", "hold_until": 1e15},
        }));
        assert!(gate_row(&dir, &superseded, Some("qwen4"), &words, 48.0, now + 10.0).1.blocks_start());

        let sha = "c".repeat(40);
        let cured = row_map(json!({
            "id": "task/25073", "kind": "task", "state": "open", "owner": "fleet-demovc-qwen-2", "project": "proj",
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
            let mut m = json!({"id": "task/26691", "kind": "task", "state": "open", "owner": "fleet-demovc-qwen-2",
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
        words.push("writer=fleet-demosc".to_owned());
        assert_eq!(owed_by(Some("admin"), Some("lead-a"), None, &words, "worker-q"), "fleet-demosc",
            "a service maker with a writer word owes the writer");
        assert_eq!(owed_by(Some("admin"), Some("lead-a"), None, &[], "worker-q"), "lead-a",
            "a service maker with no writer word owes the lead");
        // The writer rests when it is the row's own owner or a system seat: fall to the lead.
        assert_eq!(owed_by(Some("admin"), Some("lead-a"), None, &words, "fleet-demosc"), "lead-a",
            "a writer that is the row's own owner rests, falling to the lead");
        // policy_for_family passes a `writer=` word over without a complaint: the families still read.
        assert_eq!(policy_for_family(Some("qwen4"), &words), Policy::Brief);
        assert_eq!(policy_for_family(Some("codex"), &words), Policy::None);
    }

    #[test]
    fn takes_away_reads_both_halves_of_one_clause_and_spares_what_is_never_held() {
        let row = |title: &str, next: &str| row_map(json!({"id": "task/1", "kind": "task", "title": title, "next": next}));
        let words = |r: &Map<String, Value>| takes_away(r).map(|t| (t.takes.clone(), t.things.clone(), t.own));
        let case = words(&row(
            "Superseded branches and work folders go, and new ones end with their work",
            "count branches and folders again a day after 12-30 3:15 PM PT; folders go only by fab work gc",
        ));
        assert_eq!(case, Some((vec!["superseded".to_owned()], vec!["branches".to_owned(), "folders".to_owned()], true)), "the row of the case takes away");
        // Both halves, one clause: a word of taking away AND a thing taken.
        assert_eq!(words(&row("The old rooms", "delete every folder of fleet-wt not on the lane board")).map(|t| t.0), Some(vec!["delete".to_owned()]));
        assert_eq!(words(&row("Clean up the work folders", "count them")).map(|t| t.0), Some(vec!["clean up".to_owned()]));
        assert!(words(&row("The old rooms", "delete every one of them")).is_none(), "the halves in two clauses, a pronoun between, are not read");
        assert!(words(&row("Delete nothing yet", "count the old rooms")).is_none(), "a taking word with no thing in its clause");
        assert!(words(&row("The work folders of ended lanes", "count them")).is_none(), "a thing with no taking word");
        assert!(takes_away(&row_map(json!({"id": "task/2", "comments": []}))).is_none(), "no act and no title");
        // A rule, a noun, a passive: said, not done.
        assert!(words(&row("A clean-up never takes a landed lane whose folder a timer still runs from", "write the timer here")).is_none(), "a rule about taking away");
        assert!(words(&row("A page that says how a member has their Facebook data deleted", "write it")).is_none(), "what happens, not what to do");
        assert!(words(&row("demobb-opus gets room again: it moves to another account", "look")).is_none(), "room meaning capacity");
        // `move` takes a place, never a file or a datum of the code.
        assert!(words(&row("Uploads", "let staged files expire or move them once")).is_none());
        assert!(words(&row("Release train", "events data drop Aug 22")).is_none());
        assert_eq!(words(&row("The rooms", "move the folder of each ended lane to the archive")).map(|t| t.0), Some(vec!["move".to_owned()]));
        // Never held: the sweepers, one's own lane and scratch.
        assert!(words(&row("The old rooms", "fab work release --superseded takes the ended lanes")).is_none());
        assert!(words(&row("Before landing", "remove the draft test file from my lane")).is_none());
        assert!(words(&row("Before landing", "clean up the scratch files under /tmp")).is_none());
        // Never held: code a landing changes, named by the row's own act, by its refs, or by the brief when only the
        // brief's act lines say it.
        let cleaner = row_map(json!({"id": "task/3", "title": "workgc: the names pass deletes local branches a worktree still has checked out",
            "next": "fix rust/crates/fleetd-tasks/src/workgc_names.rs so in_use() reads both prefixes"}));
        assert!(takes_away(&cleaner).is_none(), "a row whose own act names a file of the repository changes code");
        let by_ref = row_map(json!({"id": "task/4", "title": "the names pass deletes local branches", "next": "land read-first",
            "refs": ["rust/crates/fleetd-tasks/src/workgc_names.rs"]}));
        assert!(takes_away(&by_ref).is_none(), "a ref naming the file says the same");
        let brief_only = row_map(json!({"id": "task/5", "title": "The old rooms", "next": "count them",
            "comments": [{"by": "lead-a", "text": "change: delete the folders of ended lanes (workgc.rs, the names pass)"}]}));
        assert!(takes_away(&brief_only).is_none(), "only the brief's act lines say it, and the brief names code");
        let brief_act = row_map(json!({"id": "task/6", "title": "The old rooms", "next": "count them",
            "comments": [{"by": "lead-a", "text": "change: delete the folders of ended lanes by a script of your own"}]}));
        assert_eq!(words(&brief_act).map(|t| (t.0, t.2)), Some((vec!["delete".to_owned()], false)), "the brief's act line alone says it, and no code is named");
        // Words inside a lane name or a longer word are not words.
        assert!(words(&row("Step 8 of the shared rooms", "a person frees the chain (shared-room-moved-projects-1230)")).is_none());
        assert!(words(&row("The names pass", "workgc reads refs/heads/lane/ alone")).is_none());
    }

    #[test]
    fn a_code_row_whose_brief_names_its_file_anywhere_is_never_held() {
        let row = |text: &str| row_map(json!({"id": "task/8", "kind": "task", "title": "The engine takes away its old look texts", "next": "Brief on the row; land read-first",
            "comments": [{"by": "lead-a", "text": text}]}));
        let takes = |text: &str| takes_away(&row(text)).map(|t| t.takes);
        let brief = "wrong: files pile up in the landing folder\ncause: PLACE writes them\nchange: in the engine's hourly part, delete the old files\nkeep: running lanes\ntest: cargo test";
        let no_file = brief.replace("PLACE", "the engine");
        assert_eq!(takes(&no_file).as_deref(), Some(&["delete".to_owned()][..]), "no file of the repository named: the brief's act line alone says it, so the row is held");
        for place in ["rust/crates/fleetd-land/src/rollup.rs:120", "rollup.rs"] {
            let named = brief.replace("PLACE", place);
            assert!(takes(&named).is_none(), "{place}: a file of the repository named on the cause line makes it a code row");
        }
        // A path with no ending is no file of code to the measure, on the cause line as on an act line.
        let script = brief.replace("PLACE", "scripts/stage-fleetd");
        assert!(takes(&script).is_some(), "a path that ends in nothing is read as no code");
    }

    #[test]
    fn takes_away_hold_is_for_tiers_2_and_3_and_yields_to_the_owners_or_a_leads_comment() {
        let words = tier_brief_words(&Map::new());
        let dir = std::env::temp_dir().join(format!("g5-17905-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("seats")).unwrap();
        let now = 1_800_000_000.0;
        let _ = live_since(&dir, now - 60.0);
        // The case's row with a whole brief, so a Stop can only be the takes-away hold.
        let brief = json!({"by": "fleet-demohd-expert", "at": now, "text": "wrong: old rooms stand\ncause: rust/crates/fleetd-tasks/src/workgc_names.rs:438\nkeep: running lanes\ntest: fab work gc says kept=0\nask: if a room is in use"});
        let case = |extra: Value| {
            let mut m = json!({"id": "task/25482", "kind": "task", "state": "open", "owner": "fleet-demovc-qwen-2", "project": "fleet-dev",
                "created": now, "title": "Superseded branches and work folders go, and new ones end with their work",
                "next": "count them again a day later", "refs": [], "comments": [brief.clone()]});
            for (k, v) in extra.as_object().cloned().unwrap_or_default() { m[k] = v; }
            row_map(m)
        };
        let line = |r: &Map<String, Value>, fam: &str| {
            match gate_row(&dir, r, Some(fam), &words, 48.0, now + 10.0).1 {
                GateVerdict::Stop { missing, .. } => Some(missing.join("; ")),
                _ => None,
            }
        };
        let held = line(&case(json!({})), "qwen4").unwrap();
        assert!(held.contains(TAKES_AWAY_HOLD) && held.contains("tasks.tier_brief_takes_away"), "{held}");
        assert!(line(&case(json!({})), "claude").is_none(), "a tier 1 seat is never held");
        assert!(line(&case(json!({})), "gemini-agy").is_none(), "a say-only family is never held");
        // The finished-row exemptions ask only for a brief: the hold comes first.
        assert!(line(&case(json!({"observed": {"by": "admin", "rank": "measured", "ts": now, "commit": {"repo": "/repo", "sha": "c".repeat(40), "trunk": "origin/main"}}})), "qwen4").is_some(), "a row with a trunk commit is still held for a tier 3 seat");
        // The owner's line, or a lead's by name in a comment, lets it through; a line in the act does not; nor another seat's.
        let said = |by: &str, text: &str| json!({"comments": [brief.clone(), {"by": by, "at": now, "text": text}]});
        assert!(line(&case(said("owner", "may-delete: yes")), "qwen4").is_none(), "the fixed form by the owner");
        assert!(line(&case(said("owner", "owner: may")), "qwen4").is_some(), "a may in a sentence is read by nobody");
        let lead_said = json!({"lead": "fleet-demomc", "comments": [brief.clone(), {"by": "fleet-demomc", "at": now, "text": "may-delete: yes"}]});
        assert!(line(&case(lead_said), "qwen4").is_none(), "the lead named on the row");
        std::fs::write(dir.join("seats").join("lead-seat.json"), json!({"seat": "lead-seat", "role": "lead"}).to_string()).unwrap();
        assert!(line(&case(said("lead-seat", "looked.\nmay-delete: yes")), "qwen4").is_none(), "a seat whose record says lead, the form at the start of a line");
        assert!(line(&case(said("lead-seat", "I read it. may-delete: yes")), "qwen4").is_some(), "the form inside a sentence is no word");
        assert!(line(&case(said("lead-seat", "looked, nothing to say")), "qwen4").is_some(), "a lead's comment with no word of may");
        assert!(line(&case(said("fleet-demohd-expert", "may")), "qwen4").is_some(), "a tier 1 seat that is not a lead");
        assert!(line(&case(json!({"next": "count them again; fleet-demomc: may"})), "qwen4").is_some(), "a may in the act is the seat's own writing");
        // The setting switches it off; its read falls back to the shipped default.
        assert!(takes_away_on(&Map::new()) && takes_away_on(&row_map(json!({"tasks.tier_brief_takes_away": "x"}))));
        assert!(!takes_away_on(&row_map(json!({"tasks.tier_brief_takes_away": false}))));
        std::fs::write(dir.join("settings.json"), json!({"tasks.tier_brief_takes_away": false}).to_string()).unwrap();
        assert!(line(&case(json!({})), "qwen4").is_none(), "the setting off holds nothing");
        std::fs::write(dir.join("settings.json"), json!({"tasks.tier_brief_takes_away": true}).to_string()).unwrap();
        assert!(line(&case(json!({})), "qwen4").is_some(), "the setting on holds the row");
        // Two rows in one pass over one cache: each answers for itself, and the measured act is read once per revision.
        let mut cache = PassCache::default();
        let free = row_map(json!({"id": "task/7", "title": "Fix the parser", "next": "patch it"}));
        assert!(takes_away_hold_cached(&dir, &case(json!({})), Some("qwen4"), &words, &mut cache).is_some());
        assert!(takes_away_hold_cached(&dir, &free, Some("qwen4"), &words, &mut cache).is_none());
        assert!(takes_away_hold_cached(&dir, &case(json!({})), Some("qwen4"), &words, &mut cache).is_some());
        assert_eq!(cache.acts.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decides_label_allows_the_first_brief_to_start() {
        let words = tier_brief_words(&Map::new());
        let dir = std::env::temp_dir().join(format!("g5-18185-brief-decides-{}", std::process::id()));
        let now = 1_798_706_082.0172172;
        // The original first comment's shape, with stand-in project and seat names and no later test: addition.
        let brief = "kind: scale (doubled code, take out). Repository demo-app.
wrong: the same 21 lines stand three times.
cause: packages/llm-router/src/providers/openai.ts:85, opencode-go.ts:143, openrouter.ts:115.
change: one exported function in a file under providers/; the three import it.
keep: every caller gets the same answer as today. what must not change: responses, stored data, logs, secrets handling; no new package.
decides: the llm-router tests of the three providers.
when to ask: app-lead, before landing and if a copy differs. check both ways. rollback: fleet land undo LANE WHY, only if it breaks something.";
        let decide = "decides: the llm-router tests of the three providers.";
        let gate = |text: &str| {
            let row = row_map(json!({
                "id": "task/28185", "kind": "task", "state": "open", "project": "demo-app",
                "owner": "worker-q", "created": now, "title": "One normalizeToolCalls for the OpenAI-shaped providers",
                "next": "Share normalizeToolCalls between openai, opencode-go and openrouter",
                "refs": ["7e777c0cfe91"], "criteria": ["one definition in packages/llm-router, its tests green by job number"],
                "comments": [{"by": "lead-a", "at": now + 0.24, "text": text}]
            }));
            gate_row(&dir, &row, Some("qwen4"), &words, 0.0, now + 10.0)
        };
        let prose = format!("BRIEF. {}", brief.replace(decide, "The check is simple; DeCiDeS: the llm-router tests of the three providers."));
        for (shape, text) in [("original", brief), ("slash", &brief.replace('\n', " / ")), ("prose", &prose)] {
            let (check, verdict) = gate(text);
            assert_eq!(verdict, GateVerdict::Allow, "{shape}: {:?}", check.missing());
        }
        for missing in ["decides:", "decide: the llm-router tests", "the llm-router tests decide"] {
            let (check, verdict) = gate(&brief.replace(decide, missing));
            assert!(verdict.blocks_start(), "{missing}: {verdict:?}");
            assert_eq!(check.missing(), ["the test or command that decides"], "{missing}");
        }
    }

    #[test]
    fn brief_first_word_prose_labels_count_mid_line() {
        let words = tier_brief_words(&Map::new());
        let dir = std::env::temp_dir().join(format!("g5-17946-brief-prose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_800_000_000.0;
        let _ = live_since(&dir, now - 60.0);

        let prose_brief = "BRIEF, lead, 3:50 PM PT. The way of task/27822 again, move only: census.rs first, alone in its landing, cut by what its parts are about into pieces of 1,500 lines or less; then autoswitch/mod.rs, modes.rs, board.rs, one file a landing. keep: every pub path (re-export), no line rewritten, tests unchanged; proof is your content-multiset check in the row. NOT in this row: gathering the root's files into folders, it moves 80,000 lines under everybody's open lanes for no reader; the criterion's second half falls away. When: only with a free helper, after 17682's table and what is P1. Ask when a move needs a new pub.";
        let row = row_map(json!({
            "id": "task/27946", "kind": "task", "owner": "fleet-demovc-qwen-2", "created": now,
            "title": "census.rs is 7,818 lines and 253 functions", "next": "cut census.rs by what its parts are about",
            "comments": [{"by": "fleet-demomc", "at": now, "text": prose_brief}]
        }));
        let (ck, v) = gate_row(&dir, &row, Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(ck.has_must_not_change, "keep: mid-line must count: {ck:?}");
        assert!(ck.has_test_or_cmd, "proof is / test: mid-line must count: {ck:?}");
        assert!(ck.has_when_to_ask, "Ask when mid-line must count: {ck:?}");
        assert!(ck.has_cause_file_line, "move-only brief with bare file name must count as cause: {ck:?}");
        assert!(ck.complete(), "the prose brief counts as a whole brief: {:?}", ck.missing());
        assert!(!v.blocks_start(), "the prose brief must allow start: {v:?}");

        // The same text without "keep:" and without any keep prose phrase: keep is named as missing.
        let no_keep = prose_brief
            .replace("keep: every pub path (re-export), no line rewritten, tests unchanged; ", "")
            .replace("no line rewritten", "each line moved")
            .replace("tests unchanged", "tests split");
        let row_no_keep = row_map(json!({
            "id": "task/17946b", "kind": "task", "owner": "fleet-demovc-qwen-2", "created": now,
            "title": "census.rs is 7,818 lines and 253 functions", "next": "cut census.rs by what its parts are about",
            "comments": [{"by": "fleet-demomc", "at": now, "text": no_keep}]
        }));
        let (ck2, _) = gate_row(&dir, &row_no_keep, Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(!ck2.has_must_not_change, "without keep: the keep part must be missing: {ck2:?}");
        assert!(ck2.missing().contains(&"what must not change"), "keep must be named missing: {ck2:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_only_brief_bare_file_name_is_the_cause() {
        assert!(change_is_move_only("move only: census.rs first"));
        assert!(change_is_move_only("split only"));
        assert!(change_is_move_only("cut only"));
        assert!(change_is_move_only("move-only"), "the hyphen reads the same as the space");
        assert!(!change_is_move_only("fix the parser"));
        assert!(!change_is_move_only("rewrite the code"));

        // A bare file name that exists once in the tree.
        assert_eq!(bare_file_name_in("census.rs"), Some("census.rs"));
        assert_eq!(bare_file_name_in("board.rs:1648"), Some("board.rs"));
        assert_eq!(bare_file_name_in("rust/crates/foo/bar.rs"), None, "a path with / is not a bare name");
        assert_eq!(bare_file_name_in("the parser"), None, "a word with no extension is not a file");

        // A substring of another word is not the phrase: "remove", "executed" and "cuticle" are not moves.
        assert!(!change_is_move_only("remove the dead code"), "remove is not a move: the substring must not count");
        assert!(!change_is_move_only("executed the plan"), "executed is not a cut: the substring must not count");
        assert!(!change_is_move_only("cuticle care"), "cuticle is not a cut: the substring must not count");
        // The reader's find: an incidental verb without "only" is not a move-only change.
        assert!(!change_is_move_only("the name is cut at 80 characters"), "an incidental cut is not move-only");
        assert!(!change_is_move_only("split the file into pieces"), "split without only is not move-only");
        assert!(!change_is_move_only("the move of census.rs"), "move without only is not move-only");
    }

    #[test]
    fn incidental_verb_and_file_elsewhere_do_not_carry_the_cause() {
        let words = tier_brief_words(&Map::new());
        let dir = std::env::temp_dir().join(format!("g5-17946-cause-scoped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let now = 1_800_000_000.0;
        let _ = live_since(&dir, now - 60.0);

        // "fix the parser in board.rs, the name is cut at 80" with keep/test/ask: no cause owed.
        let incidental = row_map(json!({
            "id": "task/17946c", "kind": "task", "owner": "fleet-demovc-qwen-2", "created": now,
            "title": "fix the parser in board.rs, the name is cut at 80", "next": "patch it",
            "comments": [{"by": "fleet-demomc", "at": now, "text": "wrong: parser hangs\nkeep: CLI flags\ntest: cargo test\nask: if schema differs"}]
        }));
        let (ck, _) = gate_row(&dir, &incidental, Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(!ck.has_cause_file_line, "an incidental verb and a file elsewhere must not carry the cause: {ck:?}");
        assert!(ck.missing().contains(&"cause at file:line"), "the row must still miss its cause: {ck:?}");

        // One block that says move only AND names the file carries the cause.
        let one_block = row_map(json!({
            "id": "task/17946d", "kind": "task", "owner": "fleet-demovc-qwen-2", "created": now,
            "title": "census.rs is too long", "next": "cut it by its parts",
            "comments": [{"by": "fleet-demomc", "at": now, "text": "wrong: census.rs is 7,818 lines\nchange: move only census.rs into a folder\nkeep: CLI flags\ntest: cargo test\nask: if a move needs a new pub"}]
        }));
        let (ck2, _) = gate_row(&dir, &one_block, Some("qwen4"), &words, 48.0, now + 10.0);
        assert!(ck2.has_cause_file_line, "one move-only block naming the file carries the cause: {ck2:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn brief_fields_prose_reads_mid_line_labels() {
        let text = "BRIEF, lead. keep: every pub path; proof is your content-multiset check; ask when a move needs a new pub.";
        let fields: Vec<_> = brief_fields_prose(text).into_iter().collect();
        assert!(fields.iter().any(|(k, v)| *k == "keep" && v.contains("every pub path")));
        assert!(fields.iter().any(|(k, v)| *k == "test" && v.contains("content-multiset")));
        assert!(fields.iter().any(|(k, v)| *k == "ask" && v.contains("new pub")));

        // A label with any case counts: "Keep:" and "TEST:" read like "keep:" and "test:".
        let mixed = "BRIEF. Keep: every pub path; TEST: the multiset; Change: move only; Ask when stuck.";
        let fields_mixed: Vec<_> = brief_fields_prose(mixed).into_iter().collect();
        assert!(fields_mixed.iter().any(|(k, v)| *k == "keep" && v.contains("every pub path")), "Keep: must count: {fields_mixed:?}");
        assert!(fields_mixed.iter().any(|(k, v)| *k == "test" && v.contains("multiset")), "TEST: must count: {fields_mixed:?}");
        assert!(fields_mixed.iter().any(|(k, v)| *k == "change" && v.contains("move only")), "Change: must count: {fields_mixed:?}");
        assert!(fields_mixed.iter().any(|(k, v)| *k == "ask" && v.contains("stuck")), "Ask when must count: {fields_mixed:?}");

        // A non-BRIEF comment is read as today (line by line).
        let non_brief = "keep: every pub path\nproof is your content-multiset check";
        let fields2: Vec<_> = brief_fields(non_brief).collect();
        // The first line "keep: every pub path" is read as a keep field.
        assert!(fields2.iter().any(|(k, v)| *k == "keep" && v.contains("every pub path")));
        // The second line "proof is your content-multiset check" is NOT read as a test field
        // because it is not at the start of a line in a BRIEF comment.
        assert!(!fields2.iter().any(|(k, _)| *k == "test"), "non-BRIEF comments must not read mid-line labels");

        // A BRIEF comment written as labelled lines still reads its labels line by line:
        // the prose path must not drop the line reading.
        let labelled = "BRIEF\nkeep: every pub path\ntest: cargo test\nask when stuck";
        let fields3: Vec<_> = brief_fields(labelled).collect();
        assert!(fields3.iter().any(|(k, v)| *k == "keep" && v.contains("every pub path")), "labelled BRIEF keep must count: {fields3:?}");
        assert!(fields3.iter().any(|(k, v)| *k == "test" && v.contains("cargo test")), "labelled BRIEF test must count: {fields3:?}");
        assert!(fields3.iter().any(|(k, v)| *k == "ask" && v.contains("stuck")), "labelled BRIEF ask must count: {fields3:?}");
    }

    #[test]
    fn cited_places_take_path_line_tokens() {
        let places = cited_places("cause: rust/crates/foo/src/bar.rs:42 and board.rs:7, see 12:30, host:80");
        let paths: Vec<&str> = places.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, vec!["rust/crates/foo/src/bar.rs", "board.rs"]);
        assert_eq!(places[0].line, Some(42));
        assert_eq!(places[1].line, Some(7));
        // A path with no line still counts as a place (its line is None).
        let places = cited_places("cause: rust/crates/foo/src/bar.rs");
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].line, None);
        assert!(cited_places("cause: task/123 and lane/foo and origin/main and and/or").is_empty());
        assert!(cited_places("cause: /etc/hosts and ~/home").is_empty());
        // A folder (no ending) is not a place; a file under it is.
        assert!(cited_places("cause: rust/crates/foo").is_empty());
        assert_eq!(cited_places("cause: rust/crates/foo/src/bar.rs").len(), 1);
    }

    #[test]
    fn case_witness_names_a_day_or_a_row_or_words() {
        assert!(case_names_a_witness("on 2026-12-30 the parser hung"));
        assert!(case_names_a_witness("yesterday at job_123 it failed"));
        assert!(case_names_a_witness("the row task/27900 shows it"));
        assert!(case_names_a_witness(r#"it said "cannot read" then died"#));
        assert!(!case_names_a_witness("it hung"));
        assert!(!case_names_a_witness("the parser fails sometimes"));
    }

    #[test]
    fn case_witness_notes_fire_only_without_a_witness() {
        let notes = case_witness_notes("case: it hung\nkeep: the error codes");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0], "the case names nobody who saw it: when, where, which words?");
        assert!(case_witness_notes("case: on 2026-12-30 it hung").is_empty());
        assert!(case_witness_notes("cause: a/b.rs:3\ncase: task/12 saw it").is_empty());
    }

    #[test]
    fn verify_cited_places_against_a_real_main() {
        let base = std::env::temp_dir().join(format!("brief-verify-17920-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let git = Git { timeout: std::time::Duration::from_secs(30) };
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&base)
                .args(["-c", "user.name=T", "-c", "user.email=t@e.invalid"]).args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(base.join("a.rs"), "one\ntwo\nthree\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        std::fs::write(base.join("sub/b.rs"), "x\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "add sub"]);

        let checkouts = vec![base.clone()];
        // A right path and line: silent.
        let text = "cause: a.rs:2 and sub/b.rs:1";
        let places = cited_places(text);
        assert!(verify_cited_places(&checkouts, &git, &places, text, "the comment went in").is_empty(), "a right path and line must be silent");
        // A missing bare name with a line: named (the line cannot live in a file main lacks).
        let text = "cause: nofile.rs:3";
        let places = cited_places(text);
        let notes = verify_cited_places(&checkouts, &git, &places, text, "the comment went in");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("nofile.rs") && notes[0].contains("no file"), "got: {notes:?}");
        // A line past the end: named with the count.
        let text = "cause: a.rs:99";
        let places = cited_places(text);
        let notes = verify_cited_places(&checkouts, &git, &places, text, "the comment went in");
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("a.rs:99") && notes[0].contains("3 lines"), "got: {notes:?}");
        // A project whose main is not here: silent.
        let nowhere = vec![base.join("not-a-checkout")];
        let text = "cause: a.rs:99";
        let places = cited_places(text);
        assert!(verify_cited_places(&nowhere, &git, &places, text, "the comment went in").is_empty(), "a project not here must be silent");
        let text = "keep: the fix is in nofile.rs:3";
        let places = cited_places(text);
        assert!(verify_cited_places(&checkouts, &git, &places, text, "the comment went in").is_empty(), "a comment without a cause: field must be silent");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_cited_places_reads_a_bare_name_by_its_last_part() {
        let base = std::env::temp_dir().join(format!("brief-verify-17967-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("rust/crates/x/src")).unwrap();
        std::fs::create_dir_all(base.join("pages")).unwrap();
        let git = Git { timeout: std::time::Duration::from_secs(30) };
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&base)
                .args(["-c", "user.name=T", "-c", "user.email=t@e.invalid"]).args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        // The six names of the case: start.rs, engine.rs, idle_claims.rs under folders; state.json,
        // board.json, history.json of a running machine, nowhere in the tree.
        std::fs::write(base.join("rust/crates/x/src/start.rs"), "one\n").unwrap();
        std::fs::write(base.join("rust/crates/x/src/engine.rs"), "two\n").unwrap();
        std::fs::write(base.join("rust/crates/x/src/idle_claims.rs"), "three\n").unwrap();
        std::fs::write(base.join("pages/state.json"), "{}\n").unwrap();
        std::fs::write(base.join("pages/board.json"), "{}\n").unwrap();
        std::fs::write(base.join("pages/history.json"), "{}\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-qm", "init"]);

        let checkouts = vec![base.clone()];
        // The six names above give no line: start.rs, engine.rs and idle_claims.rs are found by their
        // last part under a folder; state.json, board.json and history.json stand with no line, so
        // a bare name found nowhere is silence too.
        let text = "cause: start.rs and engine.rs and idle_claims.rs and state.json and board.json and history.json";
        let places = cited_places(text);
        let notes = verify_cited_places(&checkouts, &git, &places, text, "the comment went in");
        assert!(notes.is_empty(), "got: {notes:?}");
        // One path with a folder that main lacks gives the line (keep).
        let text = "cause: rust/crates/x/src/gone.rs:12";
        let places = cited_places(text);
        let notes = verify_cited_places(&checkouts, &git, &places, text, "the comment went in");
        assert_eq!(notes.len(), 1, "got: {notes:?}");
        assert!(notes[0].contains("gone.rs") && notes[0].contains("no file"), "got: {notes:?}");
        let text = "see wallet-gui/mobile/scripts/android-emu-loop.sh and journal/2026-12-29-brief-lot-count.py:3";
        let places = cited_places(text);
        assert_eq!(places.len(), 2);
        let notes = verify_cited_places(&checkouts, &git, &places, text, "the comment went in");
        assert!(notes.is_empty(), "got: {notes:?}");
        // A bare name found nowhere WITH a line is named too (the cited line has no file to live in).
        let text = "cause: nowhere-else.json:4";
        let places = cited_places(text);
        let notes = verify_cited_places(&checkouts, &git, &places, text, "the comment went in");
        assert_eq!(notes.len(), 1, "got: {notes:?}");
        assert!(notes[0].contains("nowhere-else.json") && notes[0].contains("no file"), "got: {notes:?}");
        let other = base.with_extension("other");
        let _ = std::fs::remove_dir_all(&other);
        std::fs::create_dir_all(other.join("rust/scripts")).unwrap();
        std::fs::write(other.join("rust/scripts/gate.sh"), "one\n").unwrap();
        for args in [&["init", "-q", "-b", "master"][..], &["add", "."], &["commit", "-qm", "init"]] {
            let out = std::process::Command::new("git").arg("-C").arg(&other)
                .args(["-c", "user.name=T", "-c", "user.email=t@e.invalid"]).args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        let both = vec![base.clone(), other.clone()];
        let looked = format!("{}, {}",
            base.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
            other.file_name().and_then(|n| n.to_str()).unwrap_or("?"));
        let said = |checkouts: &[PathBuf], text: &str| verify_cited_places(checkouts, &git, &cited_places(text), text, "the comment went in");
        assert_eq!(said(&both, "cause: rust/scripts/gate.sh:1 and rust/crates/x/src/start.rs"), Vec::<String>::new());
        assert_eq!(said(&both, "cause: rust/scripts/gone.sh"), [format!("note, the comment went in: main has no file rust/scripts/gone.sh (looked in: {looked})")]);
        // A line past the end: the repository that has the file speaks, and a bare name beside its longer path is that path.
        assert_eq!(said(&both, "cause: rust/scripts/gate.sh, then gate.sh:9"), [format!("note, the comment went in: rust/scripts/gate.sh:9, main holds 1 lines (looked in: {looked})")]);
        // One repository that does not read says nothing.
        assert_eq!(said(&[base.clone(), base.join("not-a-checkout")], "cause: rust/scripts/gone.sh"), Vec::<String>::new());
        assert!(said(&both, "cause: rust/scripts/gone.sh at 3e0ce640136").is_empty(), "a path with a sha beside it must be silent");
        assert!(said(&both, "cause: rust/scripts/gone.sh on lane/helper-x").is_empty(), "a path with a lane beside it must be silent");
        assert!(said(&both, "keep: the fix is in rust/scripts/gone.sh").is_empty(), "a comment without a cause: field must be silent");
        assert_eq!(said(&both, "saw this break at 3e0ce640136 in rust/scripts/gate.sh\ncause: rust/scripts/gate.sh:99"), [format!("note, the comment went in: rust/scripts/gate.sh:99, main holds 1 lines (looked in: {looked})")]);
        let _ = std::fs::remove_dir_all(&other);
        let _ = std::fs::remove_dir_all(&base);
    }
}
