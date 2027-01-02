//! The lint and blame reading behind `stand`'s red-check tells: finding parsing, prior-job probes, and first-parent blame in each project's land store.

use fleetd_bones::clock::hold;
use fleetd_land::kinds::Oid;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// So many lines of a red check's job go with the telling of it.
pub(super) const TOLD_LINES: usize = 12;
/// Max source lines inspected from a finding's reported line (covers multi-line expressions).
const BLAME_SPAN: usize = 16;
/// Upper bound on one git blame or tree lookup in a project's land store.
const BLAME_LIMIT: Duration = Duration::from_secs(15);
/// Test seam (goal/12): `ls-tree` reads the blame path has spawned, keyed by (store, commit) so a
/// parallel test's reads never count against this one, so a test can prove that the missed paths of
/// one commit share a single tree read.
#[cfg(test)]
static LS_TREE_READS: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());
#[cfg(test)]
pub(super) fn ls_tree_reads(store: &Path, commit: &str) -> usize {
    LS_TREE_READS
        .lock()
        .unwrap()
        .iter()
        .filter(|(s, c)| s == store && c == commit)
        .count()
}
/// Max uncached prior lint job logs read in one cold-start backward walk to locate when a finding first appeared.
pub(super) const PREV_LOG_PROBE_MAX: usize = 16;

#[derive(Debug, Default)]
pub(super) struct ProjectLints {
    pub(super) first: String,
    /// `(intro_commit, finding_key)` already notified during this red stretch.
    pub(super) told: HashSet<(String, String)>,
    /// `(intro_commit, check_name)` -> max reported count notified for truncated `FAIL <check>` blocks.
    pub(super) told_truncated: HashMap<(String, String), usize>,
    /// `(change_id, finding_key)` already asked during this red stretch, so no lane is asked twice for one finding.
    pub(super) asked_lanes: HashSet<(String, String)>,
    /// Told-only finding key -> introduction head. Unlike hard-red state, survives a skipped green.
    pub(super) tells_told: HashMap<String, String>,
    /// Cached parsed findings per fab job id, keeping the hard-red probe budget independent.
    pub(super) jobs: HashMap<String, Option<ParsedFindings>>,
    pub(super) tells_jobs: HashMap<String, Option<ParsedFindings>>,
}

impl ProjectLints {
    pub(super) fn for_stretch(first: String) -> Self {
        Self { first, ..Self::default() }
    }

    pub(super) fn already_told(&self, intro: &str, finding: &LintFinding) -> bool {
        match &finding.kind {
            FindingKind::Truncated { check, count } => self
                .told_truncated
                .get(&(intro.to_owned(), check.clone()))
                .is_some_and(|prev| *prev >= *count),
            FindingKind::Exact { check } => {
                self.told.contains(&(intro.to_owned(), finding.key.clone()))
                    || check
                        .as_deref()
                        .is_some_and(|c| self.told_truncated.contains_key(&(intro.to_owned(), c.to_owned())))
            }
        }
    }

    pub(super) fn record_told(&mut self, intro: &str, finding: &LintFinding, lanes: &[(fleetd_land::kinds::ChangeId, String)]) {
        match &finding.kind {
            FindingKind::Truncated { check, count } => {
                self.told_truncated
                    .entry((intro.to_owned(), check.clone()))
                    .and_modify(|prev| *prev = (*prev).max(*count))
                    .or_insert(*count);
            }
            FindingKind::Exact { .. } => {
                self.told.insert((intro.to_owned(), finding.key.clone()));
            }
        }
        for (change, _) in lanes {
            self.asked_lanes.insert((change.0.clone(), finding.key.clone()));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FindingKind {
    Exact { check: Option<String> },
    Truncated { check: String, count: usize },
}

#[derive(Debug, Clone)]
pub(super) struct LintFinding {
    pub(super) key: String,
    pub(super) kind: FindingKind,
    pub(super) display: Vec<String>,
}

impl LintFinding {
    pub(super) fn is_told_only(&self) -> bool {
        match &self.kind {
            FindingKind::Exact { check } => check.as_deref() == Some("told-only"),
            FindingKind::Truncated { check, .. } => check == "told-only",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct ParsedFindings {
    pub(super) findings: Vec<LintFinding>,
    exact_keys: HashSet<String>,
    truncated_checks: HashMap<String, usize>,
    /// Every finding is a `TOLD` line and no other piece of the check ended red.
    pub(super) told_only: bool,
    pub(super) tells_skipped: bool,
}

impl ParsedFindings {
    pub(super) fn holds(&self, finding: &LintFinding) -> bool {
        match &finding.kind {
            FindingKind::Truncated { check, count } => {
                self.truncated_checks.get(check).is_some_and(|prev| *prev >= *count)
            }
            FindingKind::Exact { check } => {
                self.exact_keys.contains(&finding.key)
                    || check.as_deref().is_some_and(|c| self.truncated_checks.contains_key(c))
            }
        }
    }
}

const LEAD_FINDING_NAMES: usize = 3;
const MAX_LEAD_CHARS: usize = 120;

fn clip_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Extracts a short finding token (`NAME`, `NAME file:line`, or `file:line`) from one diagnostic
/// line, cutting before any brace/control char and raw message text, capped at `MAX_LEAD_CHARS`.
fn trim_finding_name(raw: &str) -> String {
    let head = raw.split(['{', '}', '\n', '\r', '\t']).next().unwrap_or("").trim();
    let mut parts = head.split_whitespace();
    let Some(first) = parts.next() else {
        return String::new();
    };
    let first_clean = first.trim_end_matches([':', ',', ';']);
    if first_clean.is_empty() {
        return String::new();
    }
    if !first.contains([':', '/']) {
        if let Some(raw_second) = parts.next() {
            let second = raw_second.trim_end_matches([':', ',', ';']);
            if !second.is_empty() && (first_clean == "FAIL" || second.contains([':', '/', '.'])) {
                return clip_chars(&format!("{first_clean} {second}"), MAX_LEAD_CHARS);
            }
        }
    }
    clip_chars(first_clean, MAX_LEAD_CHARS)
}

pub(super) fn finding_name(f: &LintFinding) -> String {
    if f.key == "unreadable" {
        return "unreadable".to_owned();
    }
    if let Some(name) = f.key.strip_prefix("part:") {
        return name.to_owned();
    }
    if f.key == "nopiece" {
        return String::new();
    }
    if let Some(line) = f.display.iter().find(|l| !l.starts_with("FAIL ")) {
        let name = trim_finding_name(line);
        if !name.is_empty() {
            return name;
        }
    }
    if let Some(header) = f.display.first() {
        let name = trim_finding_name(header);
        if !name.is_empty() {
            return name;
        }
    }
    let fallback = trim_finding_name(f.key.strip_prefix("line:").or_else(|| f.key.strip_prefix("fail:")).unwrap_or(&f.key));
    if fallback.is_empty() { "lint-finding".to_owned() } else { fallback }
}

/// A rule name: an all-caps token with a letter, as fleet's lint codes stand (`STORE_UNDECLARED`, `CUSTOM_JSON`).
fn rule_token(w: &str) -> bool {
    let tok = w.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '\'' | '"' | ',' | ';' | ':'));
    tok.len() > 1
        && tok.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        && tok.chars().any(|c| c.is_ascii_uppercase())
}

/// True when a finding's own lines name something: a source `FILE:LINE` (or the compiler's `-->`), a rule name (`STORE_UNDECLARED`, `CUSTOM_JSON`), or a test name (`m::it_holds`).
pub(super) fn names_a_finding(f: &LintFinding) -> bool {
    if f.key == "unreadable" {
        return true;
    }
    if f.key == "nopiece" || f.key.starts_with("part:") {
        return true;
    }
    f.display.iter().filter(|l| !l.starts_with("FAIL ")).any(|l| {
        let words: Vec<&str> = l.split_whitespace().collect();
        words.first().is_some_and(|w| *w == "-->")
            || words.iter().any(|w| {
                fleetd_land::lints::named_file(w).is_some_and(|(_, line)| line.is_some()) || w.contains("::") || rule_token(w)
            })
    })
}

/// First distinct finding names for a one-line notice or `fleet q main` lead, bounded to at most
/// `LEAD_FINDING_NAMES` items and strictly `<= MAX_LEAD_CHARS` characters overall.
pub(super) fn lead_finding_names(findings: &[LintFinding]) -> String {
    let mut unique: Vec<String> = Vec::new();
    for f in findings {
        let name = finding_name(f);
        if !name.is_empty() && !unique.contains(&name) {
            unique.push(name);
        }
    }
    if unique.is_empty() {
        return String::new();
    }
    let total = unique.len();
    for k in (1..=total.min(LEAD_FINDING_NAMES)).rev() {
        let head = unique[..k].join("; ");
        let extra = total - k;
        let out = if extra > 0 { format!("{head} (+{extra} more)") } else { head };
        if out.chars().count() <= MAX_LEAD_CHARS {
            return out;
        }
    }
    let extra = total - 1;
    let suffix = if extra > 0 { format!(" (+{extra} more)") } else { String::new() };
    let budget = MAX_LEAD_CHARS.saturating_sub(suffix.chars().count());
    format!("{}{suffix}", clip_chars(&unique[0], budget))
}

/// Normalizes a single diagnostic line so line/column/row-number shifts or catalog-wording tweaks do not look like a new finding.
fn normalize_finding_line(line: &str) -> String {
    let trimmed = line.split(": no production source under ").next().unwrap_or(line);
    let trimmed = trimmed.split(BROUGHT_BY).next().unwrap_or(trimmed);
    // Nor is the commit it was read at, another one in every run: with it each check made every open red a new one.
    let trimmed = trimmed.split(" [ran at ").next().unwrap_or(trimmed);
    let no_pos = trimmed
        .split(':')
        .filter(|f| !f.chars().all(|c| c.is_ascii_digit()))
        .collect::<Vec<_>>()
        .join(":");
    let mut words = Vec::new();
    let mut prev_row = false;
    for w in no_pos.split_whitespace() {
        if prev_row && w.trim_end_matches(':').chars().all(|c| c.is_ascii_digit()) {
            if w.ends_with(':') {
                if let Some(last) = words.last_mut() {
                    *last = format!("{last}:");
                }
            }
            prev_row = false;
            continue;
        }
        prev_row = w == "row";
        if w.chars().any(|c| c.is_ascii_digit()) && !w.chars().any(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        words.push(w.to_owned());
    }
    words.join(" ")
}

#[derive(Debug, Clone, Copy, Default)]
struct LintSummary {
    front_ok: bool,
    clippy_ok: bool,
    warnings: usize,
    checks_ok: bool,
    mac_ok: bool,
    tells_skipped: bool,
}

const TELLS_NOT_ASKED: &str = "tells not asked this time";

fn is_lint_summary(line: &str) -> bool {
    line.starts_with("front-starts-once ") && line.contains(", checks/run ")
}

fn parse_lint_summary(line: &str) -> Option<LintSummary> {
    if !is_lint_summary(line) {
        return None;
    }
    let mut s = LintSummary { clippy_ok: true, mac_ok: true, ..LintSummary::default() };
    for part in line.split(',').map(str::trim) {
        if let Some(v) = part.strip_prefix("front-starts-once ") {
            s.front_ok = v == "0";
        } else if let Some(v) = part.strip_prefix("clippy ") {
            s.clippy_ok = v == "0";
        } else if let Some(v) = part.strip_suffix(" warnings") {
            s.warnings = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = part.strip_prefix("checks/run ") {
            s.checks_ok = v == "0";
        } else if let Some(v) = part.strip_prefix("mac ") {
            s.mac_ok = v == "0";
        } else if part == TELLS_NOT_ASKED {
            s.tells_skipped = true;
        }
    }
    Some(s)
}

fn is_compiler_warning(line: &str) -> bool {
    line.contains(": warning:") || line.trim_start().starts_with("warning:")
}

fn is_warning_sum(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("warning:") else { return false };
    let mut words = rest.split_whitespace();
    // The crate stands first (`fleetd-chat`, or `fleetd-chat (lib)`); the sum ends with the count it printed.
    words.next().is_some_and(|head| !head.starts_with('(')) && words.any(|w| w.starts_with("generated"))
}

fn finding_place(line: &str) -> bool {
    line.split_whitespace().any(|w| {
        w == "-->" || fleetd_land::lints::named_file(w).is_some_and(|(_, n)| n.is_some())
    })
}

fn warning_words(line: &str) -> Option<String> {
    if let Some((_, msg)) = line.split_once(": warning:") {
        Some(normalize_finding_line(msg))
    } else {
        line.trim_start().strip_prefix("warning:").map(normalize_finding_line)
    }
}

fn is_lint_noise(line: &str) -> bool {
    let t = line.trim();
    t.is_empty()
        || line.starts_with("fabd-node: ")
        || line.starts_with("fab: ")
        || t.strip_prefix("DEAD_PARTS").is_some_and(|r| r.is_empty() || r.starts_with(char::is_whitespace))
        || (t.starts_with("{\"count\":") && t.contains("\"head\":"))
        || line.starts_with("stage-fleetd: no ")
        || line.starts_with("stage-fleetd: artifact-manifest.json names commit ")
        || line.starts_with("front-starts-once: the front started and answered in ")
        || line.starts_with("mac-check-gate: PASS")
        || t.starts_with("Compiling ")
        || t.starts_with("Checking ")
        || t.starts_with("Finished ")
        || t.starts_with("Blocking ")
        || t.starts_with("Updating ")
        || t.starts_with("Downloading ")
}

fn parse_reported_count(rest: &str) -> Option<usize> {
    let mut parts = rest.split_whitespace();
    let count = parts.next()?.parse::<usize>().ok()?;
    parts.next().filter(|w| w.starts_with("finding(s)"))?;
    Some(count)
}

/// Parses a lint job log into distinct normalized findings, filtering per-commit telemetry/progress noise.
/// The status lines of a leg log, each as `(piece, ended_code, line)`: `LEG fmt ended 1 after 9 s`
/// and `py-sync rc=0 start=... end=...`. A piece stands in this list only by its OWN line's code,
/// so a `rc=0` line never reads as red. A log without such lines is not a leg log and keeps the
/// old tail-of-log reading.
fn leg_statuses(raw: &[&str]) -> Vec<(String, u32, String)> {
    let mut out = Vec::new();
    for line in raw {
        if let Some(rest) = line.strip_prefix("LEG ") {
            let mut it = rest.split_whitespace();
            let Some(name) = it.next() else { continue };
            if it.next() == Some("ended") {
                if let Some(code) = it.next().and_then(|c| c.parse::<u32>().ok()) {
                    out.push((name.to_owned(), code, (*line).to_owned()));
                }
            }
            continue;
        }
        let mut it = line.split_whitespace();
        let Some(name) = it.next() else { continue };
        if let Some(code) = it.next().and_then(|w| w.strip_prefix("rc=")).and_then(|c| c.parse::<u32>().ok()) {
            out.push((name.to_owned(), code, (*line).to_owned()));
        }
    }
    out
}

pub(super) fn parse_findings(log: &str) -> ParsedFindings {
    let raw: Vec<&str> = log.lines().collect();
    let summary = raw.iter().rev().find_map(|line| parse_lint_summary(line));
    let tells_skipped = match summary {
        Some(s) => s.tells_skipped,
        None => raw.iter().rev().find(|line| !is_lint_noise(line)).is_some_and(|line| line.trim() == TELLS_NOT_ASKED),
    };
    let mut out = ParsedFindings { tells_skipped, ..ParsedFindings::default() };
    let mut seen_keys: HashSet<String> = HashSet::new();

    // 1) Structured `FAIL <check>:` blocks from `checks/run`.
    let mut i = 0;
    while i < raw.len() {
        let line = raw[i];
        let Some((check_raw, rest)) = line.strip_prefix("FAIL ").and_then(|s| s.split_once(':')) else {
            i += 1;
            continue;
        };
        let check = check_raw.trim();
        let reported = parse_reported_count(rest);
        let mut items = Vec::new();
        i += 1;
        while i < raw.len() && raw[i].starts_with("  ") {
            let item = raw[i];
            let body = item.trim_start();
            if !body.is_empty() && !body.starts_with("remedy ") && !body.starts_with("WARN ") {
                items.push(item);
            }
            i += 1;
        }
        if let Some(n) = reported.filter(|n| !items.is_empty() && items.len() < *n) {
            let key = format!("fail:{check}:truncated");
            out.truncated_checks.entry(check.to_owned()).and_modify(|prev| *prev = (*prev).max(n)).or_insert(n);
            if seen_keys.insert(key.clone()) {
                let mut display = vec![line.to_owned()];
                display.extend(items.iter().take(TOLD_LINES.saturating_sub(1)).map(|s| (*s).to_owned()));
                out.findings.push(LintFinding { key, kind: FindingKind::Truncated { check: check.to_owned(), count: n }, display });
            }
            continue;
        }
        if items.is_empty() {
            let key = format!("fail:{check}:{}", normalize_finding_line(rest));
            out.exact_keys.insert(key.clone());
            if seen_keys.insert(key.clone()) {
                out.findings.push(LintFinding { key, kind: FindingKind::Exact { check: Some(check.to_owned()) }, display: vec![line.to_owned()] });
            }
            continue;
        }
        let mut need_header = true;
        for item in items {
            let key = format!("fail:{check}:{}", normalize_finding_line(item));
            out.exact_keys.insert(key.clone());
            if seen_keys.insert(key.clone()) {
                let display = if std::mem::take(&mut need_header) { vec![line.to_owned(), item.to_owned()] } else { vec![item.to_owned()] };
                out.findings.push(LintFinding { key, kind: FindingKind::Exact { check: Some(check.to_owned()) }, display });
            }
        }
    }
    if !out.findings.is_empty() {
        // Only the summary says that the pieces printing no `FAIL` block passed too.
        out.told_only = summary.is_some_and(|s| s.front_ok && s.clippy_ok && s.checks_ok && s.mac_ok)
            && out.findings.iter().all(|f| {
                // A bare `FAIL` header with nothing under it says of no rule that it only tells.
                let mut said = f.display.iter().filter(|l| !l.starts_with("FAIL ")).peekable();
                said.peek().is_some() && said.all(|l| l.trim_start().starts_with("TOLD "))
            });
        return out;
    }

    // The leg log names its pieces by their own status lines. A piece is named only when its own line says it ended
    // other than 0 (`LEG x ended 1`, `x rc=1`, `clippy 1`); a log whose every status line reads 0 names no piece, and
    // the pieces that passed are never named.
    let statuses = leg_statuses(&raw);
    if !statuses.is_empty() {
        let mut red: Vec<(String, String)> = statuses.into_iter().filter(|(_, code, _)| *code != 0).map(|(name, _, line)| (name, line)).collect();
        // A leg log that also carries the lint summary names its red summary pieces too.
        if let Some(s) = summary {
            for (name, ok) in [
                ("front-starts-once", s.front_ok),
                ("clippy", s.clippy_ok),
                ("checks/run", s.checks_ok),
                ("mac", s.mac_ok),
            ] {
                if !ok {
                    red.push((name.to_owned(), String::new()));
                }
            }
        }
        if red.is_empty() {
            out.findings.push(LintFinding { key: "nopiece".into(), kind: FindingKind::Exact { check: None }, display: vec!["(every piece's own line says it ended 0)".into()] });
        } else {
            for (name, line) in red {
                let key = format!("part:{name}");
                out.exact_keys.insert(key.clone());
                if seen_keys.insert(key.clone()) {
                    out.findings.push(LintFinding { key, kind: FindingKind::Exact { check: None }, display: vec![line] });
                }
            }
        }
        return out;
    }

    let diag: Vec<&str> = raw
        .iter()
        .copied()
        .filter(|l| !is_lint_noise(l) && !is_lint_summary(l) && !l.starts_with("exit status ") && !is_warning_sum(l))
        .collect();
    let warnings_only = summary.is_some_and(|s| s.front_ok && s.clippy_ok && s.checks_ok && s.mac_ok && s.warnings > 0);
    let warning_lines: Vec<&str> = diag.iter().copied().filter(|l| is_compiler_warning(l)).collect();
    let (kept, from_front): (Vec<&str>, bool) = if warnings_only && !warning_lines.is_empty() {
        (warning_lines, true)
    } else if summary.is_some_and(|s| s.clippy_ok && !(s.checks_ok && s.warnings > 0))
        && diag.iter().any(|l| !is_compiler_warning(l))
    {
        (diag.into_iter().filter(|l| !is_compiler_warning(l)).collect(), false)
    } else if diag.is_empty() {
        (raw.iter().copied().filter(|l| !is_lint_noise(l) && !is_warning_sum(l)).collect(), false)
    } else {
        let all_warnings = !diag.is_empty() && diag.iter().all(|l| is_compiler_warning(l));
        (diag, all_warnings)
    };
    let chosen: &[&str] = if from_front {
        &kept
    } else {
        &kept[kept.len().saturating_sub(TOLD_LINES)..]
    };
    let same_words_placed = |line: &str| {
        let Some(words) = warning_words(line) else { return false };
        chosen.iter().any(|l| !std::ptr::eq(*l, line) && finding_place(l) && warning_words(l).is_some_and(|w| w == words))
    };
    let chosen: Vec<&str> = chosen
        .iter()
        .copied()
        .filter(|l| !is_compiler_warning(l) || finding_place(l) || !same_words_placed(l))
        .collect();
    for line in chosen {
        let key = format!("line:{}", normalize_finding_line(line));
        out.exact_keys.insert(key.clone());
        if seen_keys.insert(key.clone()) {
            out.findings.push(LintFinding { key, kind: FindingKind::Exact { check: None }, display: vec![line.to_owned()] });
        }
    }
    out
}

pub(super) type JobLog = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub(super) fn job_log(from: &Path) -> JobLog {
    let from = from.to_path_buf();
    let name = super::fab_cli_name(&from.join("_global"));
    Arc::new(move |job| super::fab_cli(&name, &from, &["job", "log", job]))
}

pub(super) type BlamedLines = Vec<(String, String)>;
pub(super) type BlameOf = Arc<dyn Fn(&str, &str, &str, usize) -> Option<BlamedLines> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum BlameTarget {
    /// Blame resolved the finding's `FILE:LINE` to specific landing(s) in the window.
    Blamed(Vec<(fleetd_land::kinds::ChangeId, String)>),
    Touched(String, Vec<(fleetd_land::kinds::ChangeId, String)>),
    /// No `FILE:LINE`, unreadable store/blame, or the line did not change since the last clean check.
    Window,
}

/// Extracts `(raw_path, line)` from a finding's diagnostic text when it names a source `FILE:LINE` (or `FILE:LINE:COL`).
pub(super) fn finding_file_line(finding: &LintFinding) -> Option<(String, usize)> {
    if finding.key == "unreadable" || matches!(finding.kind, FindingKind::Truncated { .. }) {
        return None;
    }
    for line in finding.display.iter().filter(|l| !l.starts_with("FAIL ")) {
        if let Some((path, Some(line_no))) = line.split_whitespace().filter_map(fleetd_land::lints::named_file).find(|(_, n)| n.is_some()) {
            return Some((path.to_owned(), line_no));
        }
    }
    None
}

/// The source path a finding's diagnostic text names, whether it says a line or not (`FILE`, `FILE:LINE`, `FILE:LINE:COL`).
pub(super) fn finding_named_path(finding: &LintFinding) -> Option<String> {
    if finding.key == "unreadable" || matches!(finding.kind, FindingKind::Truncated { .. }) {
        return None;
    }
    for line in finding.display.iter().filter(|l| !l.starts_with("FAIL ")) {
        let named: Vec<_> = line.split_whitespace().filter_map(fleetd_land::lints::named_file).collect();
        if let Some((path, _)) = named.iter().find(|(_, n)| n.is_some()).or_else(|| named.first()) {
            return Some((*path).to_owned());
        }
    }
    None
}

/// Whether a landing's touched path `p` is the file a finding names: it IS that path, or it ends with `/` and that path (the finding may name `lanefill.rs` while the landing touched `rust/crates/x/src/lanefill.rs`).
pub(super) fn path_matches(p: &str, named: &str) -> bool {
    p == named || p.ends_with(&format!("/{named}"))
}

/// How `scripts/land-tests` ends a `TOLD` line whose red it can lay to one landing: these words, 40 hex or `HEAD`, `)`.
const BROUGHT_BY: &str = " (brought by ";

/// The commit a finding's own `TOLD` line names as the one that brought it. `HEAD` is the commit the check was asked of: its job
/// runs on a stand-in of that commit, whose id nobody else knows.
pub(super) fn brought_by<'a>(finding: &'a LintFinding, asked: &'a str) -> Option<&'a str> {
    finding.display.iter().filter(|l| l.trim_start().starts_with("TOLD ")).find_map(|line| {
        let commit = line.rsplit_once(BROUGHT_BY)?.1.strip_suffix(')')?;
        match commit {
            "HEAD" => Some(asked),
            _ => (commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit())).then_some(commit),
        }
    })
}

fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            return line[..i].trim();
        }
        i += 1;
    }
    line.trim()
}

fn paren_bracket_depth(lines: &[(String, String)]) -> i32 {
    let mut depth = 0i32;
    for (_, raw) in lines {
        let bytes = strip_line_comment(raw).as_bytes();
        let mut in_str = false;
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if in_str {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_str = false;
                }
                i += 1;
                continue;
            }
            if b == b'"' {
                in_str = true;
                i += 1;
                continue;
            }
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\\') && bytes.get(i + 3) == Some(&b'\'') {
                    i += 4;
                    continue;
                }
                if bytes.get(i + 2) == Some(&b'\'') {
                    i += 3;
                    continue;
                }
            }
            if b == b'(' || b == b'[' {
                depth += 1;
            } else if b == b')' || b == b']' {
                depth -= 1;
            }
            i += 1;
        }
    }
    depth
}

/// Whether the expression/statement started at `so_far[0]` continues onto `rest[0]` (e.g. Rust method chains
/// where clippy points at the expression start line while a later `.map_or_else(...)` line changed).
fn continues_statement(so_far: &[(String, String)], rest: &[(String, String)]) -> bool {
    if rest.is_empty() {
        return false;
    }
    if paren_bracket_depth(so_far) > 0 {
        return true;
    }
    let Some(last) = so_far.iter().rev().map(|(_, l)| strip_line_comment(l)).find(|l| !l.is_empty()) else {
        return false;
    };
    if last.ends_with(';') || last.ends_with('{') || last.ends_with('}') {
        return false;
    }
    if rest[0].1.trim().is_empty() {
        return false;
    }
    let Some(next) = rest.iter().take_while(|(_, l)| !l.trim().is_empty()).map(|(_, l)| strip_line_comment(l)).find(|l| !l.is_empty()) else {
        return false;
    };
    if next.starts_with('}') {
        return false;
    }
    let next_cont = next.starts_with('.')
        || next.starts_with('?')
        || next.starts_with("&&")
        || next.starts_with("||")
        || next.starts_with("->")
        || next.starts_with("=>")
        || next.starts_with("::")
        || next.starts_with("+ ")
        || next.starts_with("* ")
        || next.starts_with("/ ")
        || next.starts_with("==")
        || next.starts_with("!=")
        || next.starts_with("<=")
        || next.starts_with(">=")
        || next.starts_with("where ");
    let last_cont = last.ends_with('\\')
        || last.ends_with('.')
        || last.ends_with("::")
        || last.ends_with("->")
        || last.ends_with("=>")
        || last.ends_with('=')
        || last.ends_with("&&")
        || last.ends_with("||")
        || last.ends_with('+')
        || last.ends_with('*')
        || last.ends_with('/')
        || last.ends_with('&')
        || last.ends_with('|');
    next_cont || last_cont
}

/// Maps first-parent blamed lines starting at the finding's `line` to landing(s) inside `window`.
/// Exact line `lines[0]` wins immediately; if it predates the window, continuation lines of the same
/// multi-line expression/statement are checked. Returns `None` when nothing in the statement changed in `window`.
pub(super) fn blamed_window_lanes(
    window: &[(fleetd_land::kinds::ChangeId, String, Oid, Vec<String>)],
    lines: &[(String, String)],
) -> Option<Vec<(fleetd_land::kinds::ChangeId, String)>> {
    let first = lines.first()?;
    let by_commit: HashMap<&str, (&fleetd_land::kinds::ChangeId, &str)> = window
        .iter()
        .map(|(change, author, commit, _)| (commit.as_str(), (change, author.as_str())))
        .collect();
    if let Some((change, author)) = by_commit.get(first.0.as_str()) {
        return Some(vec![((*change).clone(), (*author).to_owned())]);
    }
    let mut matched: Vec<(fleetd_land::kinds::ChangeId, String)> = Vec::new();
    let mut i = 0;
    while i + 1 < lines.len() && continues_statement(&lines[..=i], &lines[i + 1..]) {
        if let Some((change, author)) = by_commit.get(lines[i + 1].0.as_str()) {
            if !matched.iter().any(|(c, _)| c == *change) {
                matched.push(((*change).clone(), (*author).to_owned()));
            }
        }
        i += 1;
    }
    (!matched.is_empty()).then_some(matched)
}

pub(super) fn git_in_store(store: &Path, args: &[&str], input: Option<&[u8]>) -> Option<Vec<u8>> {
    #[cfg(test)]
    if args.first() == Some(&"ls-tree") {
        if let Some(commit) = args.last() {
            LS_TREE_READS.lock().unwrap().push((store.to_path_buf(), commit.to_string()));
        }
    }
    let mut cmd = std::process::Command::new("git");
    for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE"] {
        cmd.env_remove(name);
    }
    cmd.arg("--git-dir").arg(store).args(args);
    // fail-open-allow: an unreadable or slow store falls back to asking all window lanes
    let out = fleetd_infra::child::bounded(&mut cmd, input, BLAME_LIMIT).ok()?;
    out.status.is_some_and(|s| s.success()).then_some(out.out)
}


/// The `ls-tree -r --name-only` listing of each commit already read, per store: a path that misses `cat-file
/// --batch-check` shares its commit's one listing instead of walking the whole tree again. A commit's tree is
/// immutable, so an entry never stales; only the newest few of each store are kept.
type StoreTrees = HashMap<PathBuf, HashMap<String, Arc<HashSet<String>>>>;
/// Tree listings kept per store: a red stretch blames its newest commit and a handful beside it.
const STORE_TREE_COMMITS: usize = 8;

fn resolve_path_in_store(trees: &Mutex<StoreTrees>, store: &Path, commit: &str, raw_path: &str) -> Option<String> {
    let rust_path = format!("rust/{raw_path}");
    let query = format!("{commit}:{raw_path}\n{commit}:{rust_path}\n");
    if let Some(out) = git_in_store(store, &["cat-file", "--batch-check=%(objecttype)"], Some(query.as_bytes())) {
        let mut lines = String::from_utf8_lossy(&out).lines().map(str::to_owned).collect::<Vec<_>>().into_iter();
        if lines.next().as_deref() == Some("blob") {
            return Some(raw_path.to_owned());
        }
        if lines.next().as_deref() == Some("blob") {
            return Some(rust_path);
        }
    }
    let listed = {
        let mut all = hold(trees);
        let per_store = all.entry(store.to_path_buf()).or_default();
        match per_store.get(commit) {
            Some(hit) => Arc::clone(hit),
            None => {
                let tree = git_in_store(store, &["ls-tree", "-r", "--name-only", commit], None)?;
                let paths: HashSet<String> = String::from_utf8_lossy(&tree).lines().map(str::to_owned).collect();
                if per_store.len() >= STORE_TREE_COMMITS {
                    per_store.clear();
                }
                let hit = Arc::new(paths);
                per_store.insert(commit.to_owned(), Arc::clone(&hit));
                hit
            }
        }
    };
    let suffix = format!("/{raw_path}");
    let mut found: Option<String> = None;
    for path in listed.iter() {
        if path.as_str() == raw_path || path.ends_with(suffix.as_str()) {
            if found.is_some() {
                return None;
            }
            found = Some(path.clone());
        }
    }
    found
}

fn parse_blame_porcelain(out: &[u8], start_line: usize) -> Option<Vec<(String, String)>> {
    let text = String::from_utf8_lossy(out);
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        if let Some(code) = line.strip_prefix('\t') {
            let oid = current.take()?;
            entries.push((oid, code.strip_suffix('\r').unwrap_or(code).to_owned()));
            continue;
        }
        if current.is_some() {
            continue;
        }
        let mut words = line.split_whitespace();
        let oid = words.next()?;
        let _orig = words.next()?;
        let final_line = words.next()?.parse::<usize>().ok()?;
        if oid.len() != 40 || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        if final_line != start_line + entries.len() {
            return None;
        }
        current = Some(oid.to_owned());
    }
    (!entries.is_empty()).then_some(entries)
}

pub(super) fn blame_in_store(fleet_home: &Path) -> BlameOf {
    let fleet_home = fleet_home.to_path_buf();
    let trees: Arc<Mutex<StoreTrees>> = Arc::new(Mutex::new(HashMap::new()));
    Arc::new(move |project, commit, raw_path, line| {
        let store = fleetd_land::desk::store_of(&fleet_home, project).join(".git");
        if !store.exists() {
            return None;
        }
        let path = resolve_path_in_store(&trees, &store, commit, raw_path)?;
        let range = format!("{line},+{BLAME_SPAN}");
        let out = git_in_store(&store, &["blame", "--first-parent", "--porcelain", "-L", &range, commit, "--", &path], None)?;
        parse_blame_porcelain(&out, line)
    })
}

/// The lints hold no landing, so each new red finding is told once to the lanes landed after the last check without it.
pub(super) struct RedLints {
    pub(super) project: String,
    pub(super) first: String,
    /// The NEWEST failed answer's job and commit: where the red stands now.
    pub(super) job: String,
    pub(super) newest: String,
    pub(super) runs: Arc<[fleetd_land::lints::RedRun]>,
    pub(super) hard_start: usize,
    /// How many failed answers this red rests on: 1 is one box so far, and a second one is being asked.
    pub(super) failed: u32,
}

impl RedLints {
    pub(super) fn of(project: &str, red: &Option<fleetd_land::lints::RedOwned>) -> Option<Self> {
        let red = red.as_ref()?;
        Some(Self {
            project: project.to_owned(),
            first: red.first.to_string(),
            job: red.newest_job.clone(),
            newest: red.newest_commit.to_string(),
            runs: Arc::clone(&red.runs),
            hard_start: red.hard_start,
            failed: red.failed,
        })
    }
}
