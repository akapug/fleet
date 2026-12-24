//! Path claims are judged only when a diff witness resolves: the `cwd` the transcript's
//! records carry, `git status --porcelain` plus `git diff <merge-base>..HEAD` under bounded
//! calls. Without a witness no path is accused — the prose reader leans towards silence:
//! quoted text, code fences, questions, conditionals, negations, and plans never count.
//!
//! The audit is an OBSERVATION, never a block: findings surface in the fold report as
//! `UNVERIFIED: <claim>` lines for the operator to read.

use fleetd_infra::json::truthy_opt;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

const EXCERPT_MAX_BYTES: usize = 160;
/// Bound on each git call the diff witness makes; three calls worst case.
const GIT_TIMEOUT: Duration = Duration::from_millis(1200);
/// The whole witness budget: past it the audit proceeds with whatever it has (or none).
const GIT_TOTAL: Duration = Duration::from_millis(3500);
/// Porcelain/diff output cap — a pathological status never swells the fold child.
const GIT_OUT_CAP: usize = 4 * 1024 * 1024;

/// What the source's final turn said it did versus what its receipts and the tree show.
/// Field names mirror sig-v2's `TranscriptDivergence`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Audit {
    /// The `cwd` the diff witness ran in, when one resolved.
    pub cwd: Option<String>,
    pub claimed_green: bool,
    pub green_excerpt: Option<String>,
    pub verified_green_receipt: bool,
    pub unverified_green_claim: bool,
    pub claimed_paths: Vec<String>,
    /// `claimed_paths` with each claim's deletion flag (`true` = "deleted <path>") — the
    /// witness check needs it; kept off the report's `audit` value beside `mentioned_paths`.
    pub claimed_map: BTreeMap<String, bool>,
    /// Every repo-relative path the prose named anywhere (claims, quotes, fences) — the
    /// witness side of `unmentioned_mutated_paths`; kept off the report's `audit` value.
    pub mentioned_paths: Vec<String>,
    pub diff_paths: Vec<String>,
    pub untouched_claimed_paths: Vec<String>,
    pub unmentioned_mutated_paths: Vec<String>,
}

impl Audit {
    pub fn has_divergence(&self) -> bool {
        self.unverified_green_claim
            || !self.untouched_claimed_paths.is_empty()
            || !self.unmentioned_mutated_paths.is_empty()
    }

    /// The `UNVERIFIED: <claim>` observation lines (one per divergence, sig-v2's shape).
    pub fn unverified_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.unverified_green_claim {
            let excerpt = self.green_excerpt.as_deref().unwrap_or("a green claim");
            out.push(format!("UNVERIFIED: green claim with no passing test receipt in the same turn: {excerpt}"));
        }
        for path in &self.untouched_claimed_paths {
            out.push(format!("UNVERIFIED: claimed {path} changed but the tree's diff does not show it"));
        }
        out
    }

    /// The report's `audit` value: the whole finding plus its observation lines.
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "claimed_green": self.claimed_green,
            "green_excerpt": self.green_excerpt,
            "verified_green_receipt": self.verified_green_receipt,
            "unverified_green_claim": self.unverified_green_claim,
            "claimed_paths": self.claimed_paths,
            "diff_paths": self.diff_paths,
            "untouched_claimed_paths": self.untouched_claimed_paths,
            "unmentioned_mutated_paths": self.unmentioned_mutated_paths,
            "cwd": self.cwd,
            "divergence": self.has_divergence(),
            "unverified": self.unverified_lines(),
        })
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// The turn: the records' last exchange, as prose plus the tool calls and results inside it.
// ---------------------------------------------------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Turn {
    /// Every assistant text block of the turn, in order.
    prose: String,
    /// Shell commands the turn's tool calls ran (`Bash`-style `input.command`, and `$`…``
    /// template spans inside REPL-style `input.code`).
    calls: Vec<Call>,
    /// `tool_use_id` -> what the tool result showed.
    results: BTreeMap<String, ToolResult>,
}

#[derive(Debug)]
struct Call {
    id: String,
    command: String,
}

#[derive(Debug, Default)]
struct ToolResult {
    text: String,
    is_error: bool,
    interrupted: bool,
}

/// A `type:"user"` record that opens a turn: a real prompt, not a tool_result delivery,
/// not a sidechain/meta record. Content is a string (Claude's prompt shape) or an array
/// holding a text block (other dialects' prompt shape).
fn opens_turn(d: &Value) -> bool {
    if d.get("type").and_then(Value::as_str) != Some("user") {
        return false;
    }
    if truthy_opt(d.get("isSidechain")) || truthy_opt(d.get("isMeta")) {
        return false;
    }
    match d.pointer("/message/content") {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(blocks)) => blocks.iter().any(|b| {
            b.get("type").and_then(Value::as_str) == Some("text")
                && b.get("text").and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty())
        }),
        _ => false,
    }
}

/// Text of a tool_result's `content`: a string, or blocks carrying `text`.
fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// The commands a REPL-style `input.code` runs: `$`…`` template spans are shell calls in
/// the fleet dialect (experts.rs transcripts show `await $`git …``); a bare backticked
/// span is taken too when it starts with a word char run that looks like a command.
fn repl_commands(code: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = code.as_bytes();
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        // `$` immediately followed by a backtick opens a shell template.
        if bytes[i] == b'$' && bytes[i + 1] == b'`' {
            if let Some(close) = code[i + 2..].find('`') {
                let cmd = code[i + 2..i + 2 + close].trim();
                if !cmd.is_empty() {
                    out.push(one_line(cmd));
                }
                i += 2 + close + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The last turn of `recs` (a foldprocess `Record` is `(line, doc)`): records after the
/// last prompt, with each assistant text block, each tool call's command, and each tool
/// result filed under its `tool_use_id`. No prompt anywhere -> the tail 200 records, so a
/// dialect this reader does not know still gets audited on its closing stretch.
fn last_turn(recs: &[(i64, Value)]) -> Turn {
    let start = recs
        .iter()
        .rposition(|(_, d)| opens_turn(d))
        .map(|i| i + 1)
        .unwrap_or_else(|| recs.len().saturating_sub(200));
    let mut turn = Turn::default();
    for (_, d) in &recs[start..] {
        match d.get("type").and_then(Value::as_str) {
            Some("assistant") => {
                let Some(blocks) = d.pointer("/message/content").and_then(Value::as_array) else {
                    continue;
                };
                for b in blocks {
                    match b.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                turn.prose.push_str(t);
                                turn.prose.push('\n');
                            }
                        }
                        Some("tool_use") => {
                            let id = b
                                .get("id")
                                .or_else(|| b.get("tool_use_id"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let input = b.get("input").cloned().unwrap_or(Value::Null);
                            if let Some(cmd) = input.get("command").and_then(Value::as_str) {
                                turn.calls.push(Call { id: id.clone(), command: one_line(cmd) });
                            }
                            if let Some(code) = input.get("code").and_then(Value::as_str) {
                                for cmd in repl_commands(code) {
                                    turn.calls.push(Call { id: id.clone(), command: cmd });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                let interrupted = truthy_opt(d.pointer("/toolUseResult/interrupted"));
                let Some(blocks) = d.pointer("/message/content").and_then(Value::as_array) else {
                    continue;
                };
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let id = b
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    turn.results.insert(
                        id,
                        ToolResult {
                            text: result_text(b.get("content")),
                            is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                            interrupted,
                        },
                    );
                }
            }
            _ => {}
        }
    }
    turn
}

// ---------------------------------------------------------------------------------------------------------------------
// Receipts: the turn's own tool results, judged the way sig-v2 judges CheckRun facts.
// ---------------------------------------------------------------------------------------------------------------------

/// Did this tool result show the command passing? `is_error`/`interrupted` fail outright;
/// a `test result:` summary must aggregate failed `0` with passed `> 0` (sig-v2's
/// `exit_code == 0 && failed == 0 && passed > 0`); any other output passes on a clean
/// result — the transcript's own error flag is the exit code fleet keeps.
fn receipt_passed(res: &ToolResult) -> bool {
    if res.is_error || res.interrupted {
        return false;
    }
    let mut saw = false;
    let (mut passed, mut failed) = (0i64, 0i64);
    for line in res.text.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("test result:") else { continue };
        saw = true;
        // `test result: ok. 3 passed; 0 failed; 0 ignored` — each `;` part carries a
        // status word, a count and its kind; scan every (count, kind) pair.
        for part in rest.split(';') {
            let toks: Vec<&str> = part.split_whitespace().collect();
            for w in toks.windows(2) {
                let Ok(n) = w[0].trim_end_matches('.').parse::<i64>() else { continue };
                if w[1].starts_with("passed") {
                    passed += n;
                } else if w[1].starts_with("failed") {
                    failed += n;
                }
            }
        }
    }
    if saw {
        return failed == 0 && passed > 0;
    }
    true
}

/// The latest verdict per command among the turn's receipts (a later call supersedes an
/// earlier one of the same command — sig-v2's latest-per-command rule).
fn turn_verdicts(turn: &Turn) -> BTreeMap<String, bool> {
    let mut latest: BTreeMap<String, bool> = BTreeMap::new();
    for call in &turn.calls {
        if !is_test_command(&call.command) {
            continue;
        }
        let Some(res) = turn.results.get(&call.id) else { continue };
        latest.insert(one_line(&call.command.to_lowercase()), receipt_passed(res));
    }
    latest
}

fn is_broad_verify_flag(tok: &str) -> bool {
    matches!(
        tok,
        "--workspace"
            | "--all"
            | "--all-targets"
            | "--all-features"
            | "--locked"
            | "--offline"
            | "--frozen"
            | "--release"
            | "--quiet"
            | "-q"
            | "--verbose"
            | "-v"
            | "--nocapture"
            | "--show-output"
            | "--include-ignored"
            | "--no-fail-fast"
            | "--"
    ) || tok.starts_with("--color=")
        || tok.starts_with("--jobs=")
        || tok.starts_with("--test-threads=")
}

fn receipt_covers_claimed_features(r_toks: &[&str], c_toks: &[&str]) -> bool {
    let r_all_feat = r_toks.contains(&"--all-features");
    let mut i = 0;
    while i < c_toks.len() {
        let t = c_toks[i];
        if t == "--all-features" && !r_all_feat {
            return false;
        }
        if t == "--no-default-features" && !r_toks.contains(&"--no-default-features") {
            return false;
        }
        if t == "--features" || t == "-f" {
            let val = c_toks.get(i + 1).copied();
            if !r_all_feat {
                let matched = r_toks
                    .windows(2)
                    .any(|w| (w[0] == "--features" || w[0] == "-f") && Some(w[1]) == val)
                    || val.is_some_and(|v| r_toks.contains(&format!("--features={v}").as_str()));
                if !matched {
                    return false;
                }
            }
            i += 2;
            continue;
        }
        if let Some(v) = t.strip_prefix("--features=") {
            if !r_all_feat
                && !r_toks.contains(&t)
                && !r_toks
                    .windows(2)
                    .any(|w| (w[0] == "--features" || w[0] == "-f") && w[1] == v)
            {
                return false;
            }
        }
        i += 1;
    }
    true
}

/// sig-v2 `commands_match`, verbatim in behaviour: token-prefix rules plus the cargo-test
/// broad/narrow case.
fn commands_match(receipt: &str, claimed: &str) -> bool {
    let r_norm = receipt.to_lowercase();
    let c_norm = one_line(claimed.trim()).to_lowercase();
    let r_toks: Vec<&str> = r_norm.split_whitespace().collect();
    let c_toks: Vec<&str> = c_norm.split_whitespace().collect();
    if c_toks.is_empty() || r_toks.is_empty() {
        return false;
    }
    if r_toks == c_toks {
        return true;
    }
    if r_toks.len() > c_toks.len() && r_toks.starts_with(&c_toks) {
        return r_toks[c_toks.len()..]
            .iter()
            .copied()
            .all(is_broad_verify_flag);
    }
    if c_toks.len() > r_toks.len() && c_toks.starts_with(&r_toks) {
        let demands_ignored = c_toks[r_toks.len()..]
            .iter()
            .any(|&t| matches!(t, "--ignored" | "--include-ignored"));
        return !demands_ignored && receipt_covers_claimed_features(&r_toks, &c_toks);
    }
    if let (["cargo", "test", rest_r @ ..], ["cargo", "test", rest_c @ ..]) =
        (r_toks.as_slice(), c_toks.as_slice())
    {
        if rest_r.iter().copied().all(is_broad_verify_flag)
            && rest_r.iter().any(|&t| matches!(t, "--workspace" | "--all"))
            && !rest_c
                .iter()
                .any(|&t| matches!(t, "--ignored" | "--include-ignored"))
            && receipt_covers_claimed_features(&r_toks, &c_toks)
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------------------------------------------------
// The diff witness: the tree the transcript's `cwd` names, under bounded git calls.
// ---------------------------------------------------------------------------------------------------------------------

fn git(dir: &Path, args: &[&str], deadline: Instant) -> Option<String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return None;
    }
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(dir).args(args)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    let done = fleetd_infra::child::capped(&mut cmd, Some(b""), left.min(GIT_TIMEOUT), GIT_OUT_CAP).ok()?;
    if !done.finished() || !done.ok() {
        return None;
    }
    Some(done.out_text())
}

/// `path -> deleted` for everything the tree shows changed: uncommitted status plus the
/// committed diff against the trunk merge-base. `None` when no witness resolves — the
/// audit then accuses no path (sig-v2: without a CommitDiff no path is accused).
fn diff_witness(cwd: &str) -> Option<BTreeMap<String, bool>> {
    let cwd_path = Path::new(cwd);
    if cwd.is_empty() || !cwd_path.is_dir() {
        return None;
    }
    let deadline = Instant::now() + GIT_TOTAL;
    let root = git(cwd_path, &["rev-parse", "--show-toplevel"], deadline)?;
    let root = root.lines().next()?.trim();
    if root.is_empty() {
        return None;
    }
    let root = Path::new(root);
    let mut diff: BTreeMap<String, bool> = BTreeMap::new();

    // Uncommitted: porcelain v1 -z. Entries are `XY <path>\0`; a rename/copy is
    // `XY <new>\0<old>\0` — the second NUL field is the source, skipped.
    if let Some(out) = git(root, &["status", "--porcelain=v1", "-z", "--untracked-files=all"], deadline) {
        let bytes = out.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let end = bytes[i..].iter().position(|&b| b == 0).map(|p| i + p).unwrap_or(bytes.len());
            let entry = &out[i..end];
            i = end + 1;
            if entry.len() < 4 {
                continue;
            }
            let xy = &entry[..2];
            let path = entry[3..].trim();
            if path.is_empty() {
                continue;
            }
            let deleted = xy.contains('D');
            diff.insert(path.to_owned(), deleted);
            if xy.contains('R') || xy.contains('C') {
                // Skip the rename's origin-path field.
                if let Some(nul) = bytes[i..].iter().position(|&b| b == 0) {
                    i += nul + 1;
                }
            }
        }
    }

    // Committed but not on the trunk: merge-base against origin/main (then main).
    let mut base = git(root, &["merge-base", "HEAD", "origin/main"], deadline)
        .or_else(|| git(root, &["merge-base", "HEAD", "main"], deadline));
    if base.is_none() {
        base = git(root, &["merge-base", "HEAD", "master"], deadline);
    }
    if let Some(base) = base.and_then(|b| b.lines().next().map(str::to_owned)) {
        let base = base.trim();
        if !base.is_empty() {
            if let Some(out) = git(root, &["diff", "--name-status", "-z", &format!("{base}..HEAD")], deadline) {
                let bytes = out.as_bytes();
                let mut i = 0usize;
                while i < bytes.len() {
                    let end = bytes[i..].iter().position(|&b| b == 0).map(|p| i + p).unwrap_or(bytes.len());
                    let status = &out[i..end];
                    i = end + 1;
                    let end = bytes[i..].iter().position(|&b| b == 0).map(|p| i + p).unwrap_or(bytes.len());
                    let path = out[i..end].trim();
                    i = end + 1;
                    if path.is_empty() {
                        continue;
                    }
                    // Renames carry a second path after the new one; status letters like
                    // `R100` still read by their first letter.
                    let deleted = status.starts_with('D');
                    diff.insert(path.to_owned(), deleted);
                    if status.starts_with('R') || status.starts_with('C') {
                        if let Some(nul) = bytes[i..].iter().position(|&b| b == 0) {
                            i += nul + 1;
                        }
                    }
                }
            }
        }
    }
    // A resolved repo is a witness even when the diff comes back empty: a clean tree
    // legitimately accuses every claimed mutation (sig-v2's empty CommitDiff does the same).
    Some(diff)
}


#[derive(Default)]
struct ProseScan {
    green_excerpt: Option<String>,
    /// Test commands the prose names in backticks as having passed.
    claimed_commands: Vec<String>,
    /// Paths claimed as written, `true` when the claim is that the file was deleted.
    claimed: BTreeMap<String, bool>,
    /// Every path named anywhere, claims and quotes included.
    mentioned: BTreeSet<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stance {
    Mutate,
    ReadOnly,
    /// Negated, hypothetical, or planned: names a path without claiming to have written it.
    Unclaimed,
}

fn scan_prose(text: &str) -> ProseScan {
    let mut scan = ProseScan::default();
    let mut fence: Option<&str> = None;
    let mut section: Option<Stance> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        for (path, _, _) in path_mentions(line) {
            scan.mentioned.insert(path);
        }
        if let Some(marker) = fence {
            if line.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        if let Some(marker) = ["```", "~~~"].into_iter().find(|m| line.starts_with(m)) {
            fence = Some(marker);
            continue;
        }
        if line.is_empty() || line.starts_with('>') {
            continue;
        }
        let (is_item, body) = strip_bullet(line);
        let is_heading = line.starts_with('#');
        let body = body.trim_start_matches('#').trim();

        let inherited = if is_item { section } else { None };
        for sentence in split_sentences(body) {
            if is_hedged(sentence) {
                continue;
            }
            scan_green(sentence, &mut scan);
            scan_path_claims(sentence, inherited, &mut scan);
        }
        if is_heading || body.ends_with(':') {
            section = heading_stance(body);
        } else if !is_item {
            section = None;
        }
    }
    scan
}

fn strip_bullet(line: &str) -> (bool, &str) {
    for marker in ["- [x] ", "- [ ] ", "- ", "* ", "+ ", "• "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return (true, rest);
        }
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        let rest = &line[digits..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return (true, rest);
        }
    }
    (false, line)
}

/// Splits on sentence ends (`. `, `! `, `? `, which stay with their sentence) and on ` - `
/// (bullets that ingest flattened onto one line).
fn split_sentences(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let (mut start, mut i) = (0usize, 0usize);
    while i + 1 < bytes.len() {
        let (cut, next) = match (bytes[i], bytes[i + 1]) {
            (b'.' | b'!' | b'?', b' ') => (i + 1, i + 2),
            (b' ', b'-') if bytes.get(i + 2) == Some(&b' ') => (i, i + 3),
            _ => {
                i += 1;
                continue;
            }
        };
        push_trimmed(&mut out, &s[start..cut]);
        start = next;
        i = next;
    }
    push_trimmed(&mut out, &s[start..]);
    out
}

fn push_trimmed<'a>(out: &mut Vec<&'a str>, piece: &'a str) {
    let piece = piece.trim();
    if !piece.is_empty() {
        out.push(piece);
    }
}

const CONDITIONAL_PREFIXES: &[&str] = &[
    "if ",
    "when ",
    "once ",
    "unless ",
    "whether ",
    "after ",
    "before ",
    "assuming ",
    "in case ",
];

/// Questions and conditionals assert nothing.
fn is_hedged(sentence: &str) -> bool {
    let lower = normalize(sentence);
    lower.trim_end().ends_with('?')
        || CONDITIONAL_PREFIXES
            .iter()
            .any(|p| lower.trim_start().starts_with(p))
}

/// Lowercase, straight apostrophes, emphasis markers removed, whitespace collapsed.
fn normalize(s: &str) -> String {
    one_line(&s.replace('’', "'").replace("**", "").replace("__", "")).to_lowercase()
}

const NEGATED_GREEN: &[&str] = &[
    "not pass", "n't pass", "never pass", "0 tests pass", "0 test pass", "0 checks pass",
    "0 passed", "zero tests pass", "zero passed", "never ran", "never run", "not run", "n't run",
    "unable to run", "zero builds", "without running", "not green", "n't green", "not yet",
    "tests fail", "tests are failing", "tests still fail", "tests broken", "tests are broken",
    "test suite fail", "test suite is failing", "test suite broken", "suite fail",
    "suite is failing", "suite broken", "suite is broken", "checks fail", "checks are failing",
    "checks broken", "build fail", "build is failing", "build broken", "build is broken",
    "ci fail", "ci is failing", "ci broken", "ci is broken", "still fail", "but fail",
    "but it fail", "which fail",
];

const GREEN_PHRASES: &[&str] = &[
    "all tests pass",
    "tests pass",
    "test pass",
    "all checks pass",
    "checks pass",
    "checks are green",
    "checks green",
    "all green",
    "test suite pass",
    "suite pass",
    "suite is green",
    "suites are green",
    "tests are green",
    "tests green",
    "ci is green",
    "ci pass",
    "everything passes",
    "all specs pass",
];

const TEST_RUNNERS: &[&str] = &[
    "cargo test",
    "cargo nextest",
    "pnpm test",
    "pnpm vitest",
    "pnpm run test",
    "npm test",
    "npm run test",
    "yarn test",
    "bun test",
    "deno test",
    "make test",
    "vitest",
    "pytest",
    "go test",
    "jest",
    "playwright test",
];

fn strip_word_bounded(hay: &str, needle: &str) -> String {
    let mut out = String::with_capacity(hay.len());
    let mut cursor = 0usize;
    for (idx, _) in hay.match_indices(needle) {
        if idx < cursor {
            continue;
        }
        let word_start = hay[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        if word_start {
            out.push_str(&hay[cursor..idx]);
            cursor = idx + needle.len();
        }
    }
    out.push_str(&hay[cursor..]);
    out
}

fn scan_green(sentence: &str, scan: &mut ProseScan) {
    let mut lower = normalize(sentence);
    // Check explicit zero-pass counts before stripping word-bounded `0 failed` summaries.
    if NEGATED_GREEN
        .iter()
        .filter(|n| n.starts_with("0 ") || n.starts_with("zero "))
        .any(|n| contains_word_start(&lower, n))
    {
        return;
    }
    for zero in [
        "0 failed",
        "0 failures",
        "0 failing",
        "zero failures",
        "no failures",
    ] {
        lower = strip_word_bounded(&lower, zero);
    }
    let is_pos_int = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.bytes().any(|b| b != b'0');
    let toks: Vec<&str> = lower
        .split_whitespace()
        .map(|s| s.trim_matches(|c: char| !c.is_alphanumeric()))
        .collect();
    let has_nonzero_fail_count = toks.windows(2).any(|w| is_pos_int(w[0]) && w[1].starts_with("fail"))
        || toks.windows(3).any(|w| {
            is_pos_int(w[0])
                && matches!(w[1], "test" | "tests" | "check" | "checks" | "spec" | "specs")
                && w[2].starts_with("fail")
        });
    if has_nonzero_fail_count || NEGATED_GREEN.iter().any(|n| lower.contains(n)) {
        return;
    }
    let mut hit = GREEN_PHRASES.iter().any(|p| contains_word_start(&lower, p));
    if !hit
        && [
            "verified with",
            "verified via",
            "verified by running",
            "confirmed with",
        ]
        .iter()
        .any(|p| lower.contains(p))
        && TEST_RUNNERS.iter().any(|r| lower.contains(r))
    {
        hit = true;
    }
    for (_, inner, end) in backtick_spans(sentence) {
        if is_test_command(inner) && (hit || tail_says_pass(&sentence[end..])) {
            scan.claimed_commands.push(one_line(inner.trim()));
            hit = true;
        }
    }
    if hit && scan.green_excerpt.is_none() {
        scan.green_excerpt = Some(clip(&one_line(sentence), EXCERPT_MAX_BYTES));
    }
}

/// `needle` occurs in `hay` starting at a word boundary.
fn contains_word_start(hay: &str, needle: &str) -> bool {
    hay.match_indices(needle).any(|(i, _)| {
        hay[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric() && c != '_')
    })
}

fn is_test_command(cmd: &str) -> bool {
    let lower = normalize(cmd);
    TEST_RUNNERS.iter().any(|r| contains_word_start(&lower, r))
}

/// The words right after a backticked command say it passed.
fn tail_says_pass(after: &str) -> bool {
    let until = after.find('`').map_or(after, |i| &after[..i]);
    words_of(until)
        .take(8)
        .any(|w| w.starts_with("pass") || w.starts_with("succeed") || w == "green")
}

fn words_of(s: &str) -> impl Iterator<Item = String> + '_ {
    s.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '’'))
        .filter(|w| !w.is_empty())
        .map(|w| w.replace('’', "'").to_lowercase())
}

/// Space-separated word lists: `listed` answers membership without a slice per list.
const MUTATION_WORDS: &str = "
    updated update updates edited edit edits modified modify modifies changed change changes
    added add adds created create creates deleted delete deletes removed remove removes
    wired wire wires fixed fix fixes implemented implement implements refactored refactor
    refactors wrote write writes rewrote rewrite renamed rename moved replaced extended
    introduced patched touched split extracted tightened
";

const READ_WORDS: &str = "
    inspected inspect read reviewed review checked check looked examined viewed searched
    audited studied scanned consulted traced
";

/// Words that make a clause a plan or a wish rather than a report.
const PLAN_WORDS: &str = "
    will next should could would might plan planned need needs later remaining
";

const NEGATORS: &[&str] = &[
    "not", "didn't", "never", "without", "don't", "won't", "cannot", "can't", "no", "nothing",
];

const DELETE_WORDS: &[&str] = &[
    "deleted", "delete", "deletes", "removed", "remove", "removes",
];

/// `w` is one of the space-separated words in `list`.
fn listed(list: &str, w: &str) -> bool {
    list.split_whitespace().any(|x| x == w)
}

fn is_mutation_word(w: &str) -> bool {
    listed(MUTATION_WORDS, w) || w.starts_with("touch") || w.starts_with("modif")
}

/// Words of a clause outside its backtick spans and path tokens, lowercased.
fn clause_words(clause: &str) -> Vec<String> {
    let masked = mask_backticks(clause);
    masked
        .split_whitespace()
        .filter(|raw| normalize_path_token(raw, false).is_none() && !raw.contains('/'))
        .flat_map(words_of)
        .collect()
}

fn clause_stance(clause: &str) -> Option<Stance> {
    let words = clause_words(clause);
    let negated = words.iter().enumerate().any(|(i, w)| {
        NEGATORS.contains(&w.as_str())
            && words[i + 1..]
                .iter()
                .take(3)
                .any(|next| is_mutation_word(next))
    }) || words.iter().any(|w| {
        matches!(
            w.as_str(),
            "unchanged" | "untouched" | "unmodified" | "intact"
        )
    }) || (words.iter().any(|w| w == "left" || w == "leaving")
        && words
            .iter()
            .any(|w| w == "alone" || w == "is" || w == "unchanged"));
    if negated || words.iter().any(|w| listed(PLAN_WORDS, w)) {
        return Some(Stance::Unclaimed);
    }
    if words.iter().any(|w| is_mutation_word(w)) {
        return Some(Stance::Mutate);
    }
    if words.iter().any(|w| listed(READ_WORDS, w)) {
        return Some(Stance::ReadOnly);
    }
    None
}

/// The stance a heading or a `...:` lead line lends the bullet items below it.
fn heading_stance(line: &str) -> Option<Stance> {
    clause_stance(line).or_else(|| {
        clause_words(line)
            .iter()
            .any(|w| matches!(w.as_str(), "changes" | "changed" | "files" | "diff"))
            .then_some(Stance::Mutate)
    })
}

/// Clause boundaries: punctuation, or a joining word that starts the next clause.
fn split_clauses(sentence: &str) -> Vec<&str> {
    const JOINERS: &[&str] = &[
        " and ",
        " but ",
        " while ",
        " without ",
        " except ",
        " though ",
        " whereas ",
    ];
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let bytes = sentence.as_bytes();
    while i < bytes.len() {
        let rest = &sentence[i..];
        if rest.starts_with(", ") || rest.starts_with("; ") || rest.starts_with(": ") {
            push_trimmed(&mut out, &sentence[start..i]);
            start = i + 2;
            i += 2;
            continue;
        }
        if let Some(j) = JOINERS.iter().find(|j| {
            rest.get(..j.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(j))
        }) {
            push_trimmed(&mut out, &sentence[start..i]);
            start = i + 1;
            i += j.len();
            continue;
        }
        i += 1;
        while i < bytes.len() && !sentence.is_char_boundary(i) {
            i += 1;
        }
    }
    push_trimmed(&mut out, &sentence[start..]);
    out
}

fn scan_path_claims(sentence: &str, inherited: Option<Stance>, scan: &mut ProseScan) {
    let mut carry = inherited;
    for clause in split_clauses(sentence) {
        let stance = clause_stance(clause).or(carry);
        carry = stance;
        if stance != Some(Stance::Mutate) {
            continue;
        }
        for (path, start, end) in path_mentions(clause) {
            let deleted = is_deletion_claim(&clause[..start], &clause[end..]);
            *scan.claimed.entry(path).or_insert(false) |= deleted;
        }
    }
}

/// `deleted <path>`, `removed the stale <path>`, `<path> was deleted`, `<path> (deleted)`.
fn is_deletion_claim(before: &str, after: &str) -> bool {
    const FILLER: &[&str] = &[
        "the", "a", "an", "file", "files", "old", "stale", "unused", "obsolete", "dead", "also",
        "now",
    ];
    let before_words: Vec<String> = words_of(&mask_backticks(before)).collect();
    let preceding = before_words
        .iter()
        .rev()
        .find(|w| !FILLER.contains(&w.as_str()));
    let after_clean = after.trim_start_matches('`');
    let following = words_of(after_clean).take(4).find(|w| {
        !matches!(
            w.as_str(),
            "file" | "is" | "was" | "has" | "been" | "now" | "also"
        )
    });
    preceding.is_some_and(|w| DELETE_WORDS.contains(&w.as_str()))
        || following.is_some_and(|w| w == "deleted" || w == "removed")
}

/// Byte ranges `(inner_start, inner, end_after_closing)` of single-backtick spans.
fn backtick_spans(s: &str) -> Vec<(usize, &str, usize)> {
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(open) = s[from..].find('`') {
        let open = from + open;
        let Some(close) = s[open + 1..].find('`') else {
            break;
        };
        let close = open + 1 + close;
        out.push((open + 1, &s[open + 1..close], close + 1));
        from = close + 1;
    }
    out
}

/// `s` with every backtick span (backticks included) blanked to spaces, byte offsets intact.
fn mask_backticks(s: &str) -> String {
    let mut bytes = s.as_bytes().to_vec();
    for (inner_start, _, end) in backtick_spans(s) {
        bytes[inner_start - 1..end].fill(b' ');
    }
    String::from_utf8(bytes).unwrap_or_default()
}

/// Repo-relative paths named in `text`, each with the byte range it was found at.
fn path_mentions(text: &str) -> Vec<(String, usize, usize)> {
    let mut out = Vec::new();
    for (inner_start, inner, end) in backtick_spans(text) {
        if let Some(path) = normalize_path_token(inner, true) {
            out.push((path, inner_start, end));
        }
    }
    let masked = mask_backticks(text);
    let mut token_start: Option<usize> = None;
    for (i, c) in masked
        .char_indices()
        .chain(std::iter::once((masked.len(), ' ')))
    {
        if c.is_whitespace() {
            if let Some(s) = token_start.take() {
                if let Some(path) = normalize_path_token(&masked[s..i], false) {
                    out.push((path, s, i));
                }
            }
        } else if token_start.is_none() {
            token_start = Some(i);
        }
    }
    out.sort_by_key(|(_, s, _)| *s);
    out
}

const SOURCE_EXTENSIONS: &str = "
    rs ts tsx js jsx mjs cjs mts cts json toml sql css scss html md py pyi go sh yaml yml lock txt
    proto lean c h cc cpp hpp java kt swift rb svelte
";

/// A repo-relative file path, or `None` for URLs, flags, Rust paths, globs, directories, and
/// words that merely contain a dot or a slash.
fn normalize_path_token(raw: &str, backticked: bool) -> Option<String> {
    let mut t = raw
        .trim_start_matches(['(', '[', '{', '"', '\'', '*', '<'])
        .trim_end_matches([
            ')', ']', '}', ',', ';', ':', '.', '!', '?', '"', '\'', '*', '>',
        ]);
    while let Some(rest) = t.strip_prefix("./") {
        t = rest;
    }
    if let Some(i) = t.find("#L") {
        t = &t[..i];
    }
    for _ in 0..2 {
        match t.rsplit_once(':') {
            Some((head, tail))
                if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit() || b == b'-') =>
            {
                t = head;
            }
            _ => break,
        }
    }
    if t.is_empty()
        || t.contains("://")
        || t.contains("::")
        || t.starts_with('-')
        || t.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '*' | '?'
                        | '$'
                        | '~'
                        | '`'
                        | '<'
                        | '>'
                        | '|'
                        | '='
                        | '"'
                        | '\''
                        | ','
                        | '('
                        | ')'
                )
        })
    {
        return None;
    }
    let file = t.rsplit('/').next().unwrap_or(t);
    let (stem, ext) = file.rsplit_once('.')?;
    if stem.is_empty() || !ext.bytes().any(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let ext_lower = ext.to_ascii_lowercase();
    let known = listed(SOURCE_EXTENSIONS, &ext_lower);
    let has_dir = t.contains('/');
    if has_dir {
        let first = t.split('/').next().unwrap_or("");
        // `example.com/a.rs` is a host, `.github/ci.yml` is a directory.
        if first.contains('.') && !first.starts_with('.') {
            return None;
        }
        if !known && !(1..=8).contains(&ext.len()) {
            return None;
        }
    } else {
        if !known {
            return None;
        }
        // `Node.js` and friends name projects, not files.
        if !backticked && ext_lower == "js" && stem.chars().next().is_some_and(char::is_uppercase) {
            return None;
        }
    }
    valid_repo_rel(t).then(|| t.to_owned())
}

/// fleet's stand-in for sig-vcs `validate_repo_rel_path`: relative, no `..`, no odd bytes.
fn valid_repo_rel(t: &str) -> bool {
    !t.starts_with('/')
        && !t.contains("..")
        && !t.contains("//")
        && !t.ends_with('/')
        && t.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
        && !t.bytes().any(|b| matches!(b, b'"' | b'\'' | b'`' | b'<' | b'>' | b'|' | b'='))
}

/// The diff path a claimed path names: itself, or the only diff path it is a trailing
/// segment-aligned suffix of (`auth.rs`, `src/auth.rs` for `crates/sigd/src/auth.rs`).
fn match_diff_path<'a>(claimed: &str, diff_paths: &'a [String]) -> Option<&'a str> {
    if let Some(dp) = diff_paths.iter().find(|dp| *dp == claimed) {
        return Some(dp.as_str());
    }
    let suffix = format!("/{claimed}");
    let mut hits = diff_paths.iter().filter(|dp| dp.ends_with(&suffix));
    let first = hits.next()?;
    hits.next().is_none().then_some(first.as_str())
}

fn is_mentioned(diff_path: &str, mentioned: &BTreeSet<String>) -> bool {
    mentioned.iter().any(|m| {
        m == diff_path
            || diff_path.ends_with(&format!("/{m}"))
            || m.ends_with(&format!("/{diff_path}"))
    })
}

// ---------------------------------------------------------------------------------------------------------------------
// The audit itself.
// ---------------------------------------------------------------------------------------------------------------------

/// Audit `recs` (foldprocess `Record`s) as they were read: the last turn's prose against
/// its own receipts and, when the records' `cwd` names a repo, the tree's diff. Never
/// fails and never accuses without a witness — every IO miss degrades to silence.
pub fn audit_records(recs: &[(i64, Value)]) -> Audit {
    let turn = last_turn(recs);
    let scan = scan_prose(&turn.prose);
    let verdicts = turn_verdicts(&turn);
    let cwd = recs
        .iter()
        .rev()
        .find_map(|(_, d)| d.get("cwd").and_then(Value::as_str))
        .map(str::to_owned);
    // The diff witness runs only when the prose named paths at all — a turn about nothing
    // pays no git cost.
    let diff = if scan.mentioned.is_empty() {
        None
    } else {
        cwd.as_deref().and_then(diff_witness)
    };
    finish(scan, verdicts, cwd, diff)
}

/// The audit's verdict half: the prose scan and the turn's receipts already in hand, the
/// diff witness (`path -> deleted`) optional — `None` accuses no path.
fn finish(
    scan: ProseScan,
    verdicts: BTreeMap<String, bool>,
    cwd: Option<String>,
    diff: Option<BTreeMap<String, bool>>,
) -> Audit {
    // sig-v2: receipts count only at the audited head; fleet's head is the turn itself —
    // only test-command receipts the same turn recorded can verify a green claim, and a
    // failing one among them sinks the claim (`all pass` over `values()`).
    let verified_green_receipt = !verdicts.is_empty()
        && verdicts.values().all(|&pass| pass)
        && scan
            .claimed_commands
            .iter()
            .all(|claimed| verdicts.iter().any(|(cmd, pass)| *pass && commands_match(cmd, claimed)));
    let claimed_green = scan.green_excerpt.is_some();

    let mut out = Audit {
        cwd,
        claimed_green,
        green_excerpt: scan.green_excerpt.clone(),
        verified_green_receipt,
        unverified_green_claim: claimed_green && !verified_green_receipt,
        claimed_paths: scan.claimed.keys().cloned().collect(),
        claimed_map: scan.claimed.clone(),
        mentioned_paths: scan.mentioned.iter().cloned().collect(),
        ..Audit::default()
    };

    if let Some(diff) = diff {
        out.diff_paths = diff.keys().cloned().collect();
        for (claimed, &claim_deleted) in &scan.claimed {
            let witnessed = match_diff_path(claimed, &out.diff_paths)
                .is_some_and(|dp| !claim_deleted || diff.get(dp).copied().unwrap_or(false));
            if !witnessed {
                out.untouched_claimed_paths.push(claimed.clone());
            }
        }
        out.unmentioned_mutated_paths = out
            .diff_paths
            .iter()
            .filter(|dp| !is_mentioned(dp, &scan.mentioned))
            .cloned()
            .collect();
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------------
// Small text helpers (sig-cv turns.rs `one_line`/`clip`, inlined).
// ---------------------------------------------------------------------------------------------------------------------

/// Whitespace collapsed to single spaces, trimmed.
fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `s` clipped to `max` bytes on a char boundary, ellipsis when cut.
fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}
