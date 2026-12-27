//! A CONFIRMED FINDING TOO, WHEN THE WORD IS NAMED: with a pass word, a change whose lines name private things is not
//! refused; each finding is written to a record and said on stderr, so a passed wrong answer is auditable after. The
//! record is `<common dir>/private-name-passes.jsonl`, one JSON line per finding, appended (never the name):
//! `{"at": "<UTC ts>", "who": "<the committing identity>", "word": "<the pass word>", "path": "<the masked path>",
//! "line": <n>, "kind": "<the kind a refusal prints>", "head": "<HEAD's sha>"}`. Without the word, a finding still
//! refuses, as before.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::git::{self, show, Repo, GITLINK};
use crate::patch_lines::{self, Row};

const TAG: &str = "[fab private-name]";
pub const SKIP_ENV: &str = "FAB_PRIVATE_NAME_SKIP";
pub const AUDIENCES: [&str; 3] = ["LOCAL", "TEAM", "WORLD"];
pub const AUDIENCE_KEY: &str = "fab.audience";
pub const LEGACY_AUDIENCE_KEY: &str = "fleet.audience";
/// The repository's own git config key naming its allow file on this host (checks/pushed.go reads the same key).
pub const HOST_ALLOW_KEY: &str = "fab.privateNamesAllow";
/// `--change` and `--range` say why, and never drop the flag: a caller that says LOCAL would take a refusal for a name.
const NO_AUDIENCE: &str = "this rung takes no --audience: the repository's own setting decides who reads it (git config fab.audience LOCAL|TEAM|WORLD), so run it again without the flag";
pub const ADMIT_FILE: &str = ".fab/private-names-admit";
const LEGACY_ADMIT_FILE: &str = ".fleet/private-names-admit";
const FAB_PACKAGE_ROOT: &str = "fab/__init__.py";
pub const LIST_AUDIT: &str = "tests/test_no_private_names.py";
const LIST_AUDIT_FILE: &str = "test_no_private_names.py";
const NEVER_ADMITTED: &str = "fab/";
pub const ADMIT_ID_LEN: usize = 8;
const ID_MAX: usize = 64;
pub const MIN_LEN_IN_CODE: usize = 3;
const MIN_LEN_MAX: usize = 32;
const ENTRY_KINDS: [&str; 12] = ["tool", "project", "project", "project", "host", "host", "project", "tool", "project", "project", "host", "host"];
const FAMILIES: [&str; 10] = ["claude", "codex", "gemini", "kimi", "qwen", "opencode", "hermes", "auggie", "gptoss", "opus"];

pub fn names_path(repo: &Repo) -> PathBuf {
    let expand = |p: &str| -> PathBuf {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let p = if p == "~" { home } else if let Some(rest) = p.strip_prefix("~/") { home.join(rest) } else { PathBuf::from(p) };
        if p.is_absolute() { p } else { std::env::current_dir().unwrap_or_default().join(p) }
    };
    if let Some(chosen) = repo.var("FAB_PRIVATE_NAMES_FILE").filter(|v| !v.trim().is_empty()) {
        return expand(&chosen);
    }
    for var in ["FLEET_HOME", "FAB_HOME", "MELD_HOME"] {
        if let Some(got) = repo.var(var).filter(|v| !v.trim().is_empty()) {
            return expand(&got).join("_global").join("local-names.json");
        }
    }
    expand("~").join(".fleet").join("_global").join("local-names.json")
}

/// The `private-names` entries with original trimmed casing preserved (used for case-sensitive matching of short
/// entries in prose/docs paths); empty when the file states none, and why when it does not read.
fn raw_names(repo: &Repo) -> Result<Vec<String>, String> {
    let path = names_path(repo);
    let raw = fleetd_infra::reading::read(&path, 0.0, None, |p| fleetd_infra::fs::read_regular(&fleetd_infra::fs::shared_target(p)?))?;
    let Ok(serde_json::Value::Object(table)) = serde_json::from_slice::<serde_json::Value>(&raw) else {
        return Err(format!("unreadable: {} is not a JSON object", path.display()));
    };
    let Some(serde_json::Value::Array(list)) = table.get("private-names") else { return Ok(Vec::new()) };
    Ok(list.iter().filter_map(|v| v.as_str()).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect())
}

pub fn names(repo: &Repo) -> Vec<String> {
    // fail-open-allow: the callers that judge say an unread list themselves (refuse_with_min_len); this is the plain list.
    raw_names(repo).unwrap_or_default().into_iter().map(|s| s.to_lowercase()).collect()
}

/// Whether a repo-relative path is a prose or docs file where entries shorter than `min_len_in_code` are still judged
/// (with case-sensitive whole-word matching). Code, config, and generated type files return false even under `docs/`.
fn is_prose_path(rel: &str) -> bool {
    const PROSE_EXTS: [&str; 8] = ["md", "markdown", "mdx", "rst", "txt", "adoc", "asciidoc", "org"];
    const DOC_BASENAMES: [&str; 15] = [
        "readme", "changelog", "changes", "contributing", "license", "licence", "copying",
        "notice", "authors", "security", "support", "governance", "code_of_conduct", "roadmap", "faq",
    ];
    let file = rel.rsplit('/').next().unwrap_or(rel);
    if file.is_empty() {
        return false;
    }
    let lower_file = file.to_ascii_lowercase();
    if let Some((_, ext)) = lower_file.rsplit_once('.') {
        if !ext.is_empty() {
            return PROSE_EXTS.contains(&ext);
        }
    }
    if DOC_BASENAMES.contains(&lower_file.as_str()) {
        return true;
    }
    rel.split('/').rev().skip(1).any(|dir| matches!(dir.to_ascii_lowercase().as_str(), "docs" | "doc"))
}

/// Path- and length-aware matching for `--staged`: entries with length `>= min_len_in_code` match case-insensitively
/// as whole words or hyphen pairs in every text path; entries shorter than `min_len_in_code` match only in prose/docs
/// paths (`is_prose_path(rel)`) and only with exact case-sensitive whole-word matching against the list's raw entry.
/// Returns `(start, end, entry_number)` with 1-based entry numbers.
fn spans_in_for_path(
    line: &str,
    raw_names: &[String],
    lower_names: &[String],
    rel: &str,
    min_len_in_code: usize,
) -> Vec<(usize, usize, usize)> {
    let prose = is_prose_path(rel);
    let chars: Vec<char> = line.chars().collect();
    let mut words = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_alphanumeric() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let raw_word: String = chars[start..i].iter().collect();
            let lower_word = raw_word.to_lowercase();
            words.push((raw_word, lower_word, start, i));
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, (raw_word, lower_word, start, end)) in words.iter().enumerate() {
        if let Some(idx) = raw_names.iter().zip(lower_names).position(|(raw, lower)| {
            if lower.contains('-') {
                return false;
            }
            if raw.chars().count() < min_len_in_code {
                prose && raw == raw_word
            } else {
                lower == lower_word
            }
        }) {
            out.push((*start, *end, idx + 1));
        }
        if let Some((raw_next, lower_next, nstart, nend)) = words.get(k + 1) {
            if *nstart == end + 1 && matches!(chars[*end], '-' | '.' | '_') {
                if let Some(idx) = raw_names.iter().zip(lower_names).position(|(raw, lower)| {
                    let Some((la, lb)) = lower.split_once('-') else { return false };
                    if raw.chars().count() < min_len_in_code {
                        prose && raw.split_once('-').is_some_and(|(ra, rb)| ra == raw_word && rb == raw_next)
                    } else {
                        la == lower_word && lb == lower_next
                    }
                }) {
                    out.push((*start, *nend, idx + 1));
                }
            }
        }
    }
    out
}

pub fn spans_in(line: &str, names: &[String]) -> Vec<(usize, usize, String)> {
    let chars: Vec<char> = line.chars().collect();
    let mut words = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_alphanumeric() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphanumeric() {
                i += 1;
            }
            words.push((chars[start..i].iter().collect::<String>().to_lowercase(), start, i));
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, (word, start, end)) in words.iter().enumerate() {
        if names.iter().any(|n| !n.contains('-') && n == word) {
            out.push((*start, *end, word.clone()));
        }
        if let Some((next, nstart, nend)) = words.get(k + 1) {
            if *nstart == end + 1 && matches!(chars[*end], '-' | '.' | '_') {
                let pair = format!("{word}-{next}");
                if names.iter().any(|n| n.split_once('-').is_some_and(|(a, b)| a == word && b == next)) {
                    out.push((*start, *nend, pair));
                }
            }
        }
    }
    out
}

fn entry(name: &str, names: &[String]) -> usize {
    names.iter().position(|n| n == name).map_or(0, |i| i + 1)
}

fn kind_of(number: usize) -> Option<&'static str> {
    (0 < number && number <= ENTRY_KINDS.len()).then(|| ENTRY_KINDS[number - 1])
}

fn lines_of(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    lines
}

/// One finding: (path, line number, list entry, the line's text).
type Hit = (String, usize, usize, String);

fn violations(repo: &Repo, raw_names: &[String], lower_names: &[String], min_len_in_code: usize) -> Result<Vec<Hit>, String> {
    let entries = git::staged_entries(repo)?;
    let blobs = git::index_blobs(repo)?;
    let asked: Vec<&git::Entry> = entries.iter()
        .filter(|e| blobs.get(&e.path).is_none_or(|(m, _)| m != GITLINK)).collect();
    let oids = asked.iter().filter_map(|e| blobs.get(&e.path).map(|(_, o)| o.clone())).collect();
    let read = git::batch_blobs(repo, &oids)?;
    let parents = git::parents_or_head(repo);
    let mut out = Vec::new();
    for e in asked {
        let rel = git::rel(&e.path);
        let (_, oid) = blobs.get(&e.path).ok_or_else(|| format!("no stage-0 blob for {}", show(&e.path)))?;
        let blob = read.get(oid).ok_or_else(|| format!("staged blob unreadable for {}", show(&e.path)))?;
        if blob[..blob.len().min(8192)].contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(blob);
        let ranges = git::diff_ranges(repo, e, &parents)?;
        for (i, line) in lines_of(&text).into_iter().enumerate() {
            let n = i + 1;
            if ranges.as_ref().is_some_and(|r| !r.iter().any(|(lo, hi)| *lo <= n && n <= *hi)) {
                continue;
            }
            let mut numbers: Vec<usize> = spans_in_for_path(line, raw_names, lower_names, &rel, min_len_in_code)
                .into_iter().map(|(_, _, number)| number).collect();
            numbers.sort_unstable();
            numbers.dedup();
            out.extend(numbers.into_iter().map(|number| (rel.clone(), n, number, line.to_owned())));
        }
    }
    Ok(out)
}

pub fn land_gated(repo: &Repo) -> Option<String> {
    let is_audit = |rel: &str| rel == LIST_AUDIT || (rel.starts_with("tests/") && rel.ends_with(&format!("/{LIST_AUDIT_FILE}")));
    fn walk(dir: &Path, root: &Path, found: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => walk(&p, root, found),
                Ok(t) if t.is_file() => {
                    if let Ok(rel) = p.strip_prefix(root) {
                        found.push(rel.to_string_lossy().into_owned());
                    }
                }
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    walk(&repo.root.join("tests"), &repo.root, &mut found);
    if let Some(rel) = found.into_iter().filter(|r| is_audit(r)).min() {
        return Some(rel);
    }
    let mut tracked: Vec<String> = git::index_blobs(repo).ok()?.keys().map(|k| git::rel(k)).collect();
    let o = repo.git(&["--literal-pathspecs", "ls-tree", "-r", "-z", "--name-only", "HEAD", "--", "tests"]);
    if o.ok() {
        tracked.extend(o.out.split(|b| *b == 0).filter(|r| !r.is_empty()).map(git::rel));
    }
    tracked.sort();
    tracked.into_iter().find(|r| is_audit(r))
}

pub fn admit_id(number: usize, names: &[String], id_len: usize) -> Option<String> {
    let name = names.get(number.checked_sub(1)?)?;
    Some(fleetd_infra::crypto::sha256_hex(name.as_bytes())[..id_len.min(ID_MAX)].to_uppercase())
}

pub fn parse_admission(text: &str, names: &[String], id_len: usize) -> Result<BTreeMap<usize, (usize, String)>, String> {
    let mut out: BTreeMap<usize, (usize, String)> = BTreeMap::new();
    for (i, raw) in lines_of(text).into_iter().enumerate() {
        let n = i + 1;
        let line = raw.trim();
        let mut spelled: Vec<usize> = spans_in(line, names).iter().map(|(_, _, name)| entry(name, names)).collect();
        spelled.sort_unstable();
        spelled.dedup();
        if !spelled.is_empty() {
            let list: Vec<String> = spelled.iter().map(usize::to_string).collect();
            return Err(format!("line {n} spells list entry {} in the clear; an admission names an entry by its number only", list.join(", ")));
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, [' ', '\t']);
        let number = parts.next().unwrap_or_default();
        let rest = parts.next().unwrap_or_default().trim_start_matches([' ', '\t']);
        let mut parts = rest.splitn(2, [' ', '\t']);
        let given = parts.next().unwrap_or_default();
        let reason = parts.next().unwrap_or_default().trim_start_matches([' ', '\t']).trim();
        let shaped = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) && !given.is_empty()
            && given.bytes().all(|b| b.is_ascii_hexdigit()) && !reason.is_empty();
        let Some(number) = shaped.then(|| number.parse::<usize>().ok()).flatten() else {
            return Err(format!("line {n} is not `<entry number> <id> <reason>`"));
        };
        let given = given.to_uppercase();
        if !(0 < number && number <= names.len()) {
            return Err(format!("line {n} admits entry {number}; the list carries entries 1-{}", names.len()));
        }
        if given.len() != id_len {
            return Err(format!("line {n} gives entry {number} an id of {} hex digits; an id is {id_len} (private_names.admit_id_len): paste `<number> <id>` from the refusal its hit prints", given.len()));
        }
        if Some(&given) != admit_id(number, names, id_len).as_ref() {
            let moved = (1..=names.len()).find(|k| admit_id(*k, names, id_len).as_ref() == Some(&given));
            let now = moved.map(|k| format!(" (it is entry {k}'s now)")).unwrap_or_default();
            return Err(format!("line {n}: id {given} is not entry {number}'s{now}; the list moved or the line is wrong, and it admits nothing until it names the entry it meant"));
        }
        if !has_three_letters(reason) {
            return Err(format!("line {n} admits entry {number} with no reason"));
        }
        if let Some((first, _)) = out.get(&number) {
            return Err(format!("line {n} admits entry {number} again (first at line {first})"));
        }
        out.insert(number, (n, reason.to_owned()));
    }
    Ok(out)
}

fn has_three_letters(s: &str) -> bool {
    let mut run = 0;
    for c in s.chars() {
        run = if c.is_ascii_alphabetic() { run + 1 } else { 0 };
        if run >= 3 {
            return true;
        }
    }
    false
}

fn carries(repo: &Repo, blobs: &git::IndexBlobs, rel: &str) -> bool {
    blobs.contains_key(rel.as_bytes()) || repo.root.join(rel).is_file() || repo.git(&["cat-file", "-e", &format!("HEAD:{rel}")]).ok()
}

fn fab_own(repo: &Repo, blobs: &git::IndexBlobs) -> Result<bool, String> {
    if carries(repo, blobs, FAB_PACKAGE_ROOT) && carries(repo, blobs, LIST_AUDIT) {
        return Ok(true);
    }
    if !repo.git(&["rev-parse", "--verify", "-q", "HEAD"]).ok() {
        return Ok(false);
    }
    let o = repo.git(&["--literal-pathspecs", "rev-list", "-1", "--full-history", "HEAD", "--", LIST_AUDIT]);
    if !o.ok() {
        return Err(format!("git rev-list for {LIST_AUDIT} failed: {}", show(o.err_text().as_bytes())));
    }
    Ok(!o.text().trim().is_empty())
}

fn admission_selection(repo: &Repo, blobs: &git::IndexBlobs, given: Option<&str>) -> Result<String, String> {
    if let Some(rel) = given {
        return Ok(rel.to_owned());
    }
    if blobs.contains_key(ADMIT_FILE.as_bytes()) {
        return Ok(ADMIT_FILE.into());
    }
    let o = repo.git(&["--literal-pathspecs", "ls-tree", "-z", "HEAD", "--", ADMIT_FILE, LEGACY_ADMIT_FILE]);
    let legacy_staged = blobs.contains_key(LEGACY_ADMIT_FILE.as_bytes());
    if o.ok() {
        let rows: Vec<String> = o.out.split(|b| *b == 0).filter(|r| !r.is_empty())
            .filter_map(|r| r.iter().position(|b| *b == b'\t').map(|t| git::rel(&r[t + 1..]))).collect();
        if rows.iter().any(|r| r == ADMIT_FILE) {
            return Ok(ADMIT_FILE.into());
        }
        return Ok(if rows.iter().any(|r| r == LEGACY_ADMIT_FILE) || legacy_staged { LEGACY_ADMIT_FILE } else { ADMIT_FILE }.into());
    }
    // An unborn branch: only proven absence of HEAD permits the legacy input.
    if repo.git(&["rev-parse", "--verify", "--quiet", "HEAD"]).rc != Some(1) {
        return Err(format!("canonical admission HEAD authority unreadable: {}", show(o.err_text().as_bytes())));
    }
    let b = repo.git(&["symbolic-ref", "-q", "HEAD"]);
    let branch = b.text().trim().to_owned();
    if !b.ok() || !branch.starts_with("refs/heads/") || repo.git(&["show-ref", "--verify", "--quiet", &branch]).rc != Some(1) {
        return Err("canonical admission HEAD absence not proven".into());
    }
    Ok(if legacy_staged { LEGACY_ADMIT_FILE } else { ADMIT_FILE }.into())
}

fn head_admission(repo: &Repo, rel: &str, names: &[String], id_len: usize) -> BTreeMap<usize, (usize, String)> {
    let Some(blob) = git::blob(repo, &format!("HEAD:{rel}")) else { return BTreeMap::new() };
    if blob.contains(&0) {
        return BTreeMap::new();
    }
    String::from_utf8(blob).ok().and_then(|t| parse_admission(&t, names, id_len).ok()).unwrap_or_default()
}

#[allow(clippy::type_complexity)]
fn admission(repo: &Repo, rel: &str, names: &[String], id_len: usize) -> Result<(BTreeMap<usize, (usize, String)>, Vec<String>, Option<String>), String> {
    let blobs = git::index_blobs(repo).map_err(|e| format!("index unreadable: {e}"))?;
    let parts: Vec<&str> = rel.split('/').collect();
    if rel.is_empty() || rel.contains('\0') || rel.starts_with('/') || parts.iter().any(|p| matches!(*p, "" | "." | "..")) {
        return Err(format!("the admission file setting private_names.admit_file names '{}', which is no path inside the repository", show(rel.as_bytes())));
    }
    if !(0 < id_len && id_len <= ID_MAX) {
        return Err(format!("the id length setting private_names.admit_id_len is {id_len}; an id is 1-{ID_MAX} hex digits"));
    }
    let shown = show(rel.as_bytes());
    let Some((mode, oid)) = blobs.get(rel.as_bytes()) else {
        let gone = head_admission(repo, rel, names, id_len);
        let notes = if gone.is_empty() { Vec::new() } else {
            let list: Vec<String> = gone.keys().map(usize::to_string).collect();
            vec![format!("{TAG} ADMISSION REMOVED: this commit drops {shown}; it admitted list entries {}, which refuse again", list.join(", "))]
        };
        return Ok((BTreeMap::new(), notes, None));
    };
    match fab_own(repo, &blobs) {
        Err(e) => return Err(format!("{shown} is staged and the history that says whether this is fab's own repository is unreadable: {e}")),
        Ok(true) => return Ok((BTreeMap::new(), Vec::new(), Some(format!("{shown} is staged in fab's own repository (or a fork: its history carries {LIST_AUDIT}), which ships the list and can never admit an entry of it: remove it (git rm --cached -- {shown})")))),
        Ok(false) => {}
    }
    if mode != b"100644" && mode != b"100755" {
        return Err(format!("{shown} is not a regular file in the index"));
    }
    let blob = git::blob(repo, oid).ok_or_else(|| format!("{shown}: staged blob unreadable"))?;
    let text = String::from_utf8(blob).ok().filter(|t| !t.contains('\0')).ok_or_else(|| format!("{shown} is not UTF-8 text"))?;
    let got = parse_admission(&text, names, id_len).map_err(|why| format!("{shown}: {why}"))?;
    let head = head_admission(repo, rel, names, id_len);
    let mut notes = Vec::new();
    if got != head {
        notes.push(format!("{TAG} ADMISSION CHANGED: this commit's {shown} admits {} list entr{}; review each before it lands:", got.len(), if got.len() == 1 { "y" } else { "ies" }));
        for (number, (n, reason)) in &got {
            let mark = match head.get(number) { None => "NEW", Some((_, r)) if r == reason => "kept", Some(_) => "REASON CHANGED" };
            notes.push(format!("{TAG}   {shown}:{n} admits entry {number} ({}) [{mark}]: {}", kind_of(*number).unwrap_or("no kind"), show(reason.as_bytes())));
        }
        for number in head.keys().filter(|k| !got.contains_key(k)) {
            notes.push(format!("{TAG}   entry {number} is no longer admitted"));
        }
    }
    Ok((got, notes, None))
}

fn shape(line: &str, start: usize, end: usize, names: &[String]) -> &'static str {
    let chars: Vec<char> = line.chars().collect();
    let before: String = chars[..start].iter().collect();
    let after: String = chars[end..].iter().collect();
    if before.ends_with('@') || FAMILIES.iter().any(|f| after.to_lowercase().starts_with(&format!("-{f}"))) {
        return "seat handle";
    }
    if before.ends_with('/') || before.ends_with('~') {
        return "path";
    }
    let task_ref = after.strip_prefix('/').is_some_and(|rest| {
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        let tail: Vec<char> = rest.chars().skip(digits).collect();
        let ident = |c: &char| c.is_ascii_alphanumeric() || *c == '_';
        digits > 0 && !(tail.first().is_some_and(|c| ident(c) || *c == '/' || *c == '-') || (tail.first() == Some(&'.') && tail.get(1).is_some_and(ident)))
    });
    let inner: String = chars[start..end].iter().collect();
    if task_ref && spans_in(&inner, names).iter().any(|(_, _, n)| kind_of(entry(n, names)) == Some("project")) {
        return "task ref";
    }
    if after.starts_with('/') {
        return "path";
    }
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let (mut lo, mut hi) = (start, end);
    while lo > 0 && ident(chars[lo - 1]) {
        lo -= 1;
    }
    while hi < chars.len() && ident(chars[hi]) {
        hi += 1;
    }
    if chars[lo..hi].contains(&'_') { "identifier" } else { "prose" }
}

fn cure(rel: &str, kind: Option<&str>, form: &str) -> String {
    let generic = match form {
        "seat handle" => "name the seat by its role ('the reviewing seat') or, in a test, by a fixture (seat-a)",
        "path" => "read the path from this host's local names (fab/localnames.py: localnames.value(KEY)) or write a placeholder (<project-root>)",
        "identifier" => "rename it for what it holds (ROOT, CACHE_DIR), or read the value from fab/localnames.py",
        "task ref" => "write task/<N>: a task id is spelled task/N whichever project files it",
        _ => "say what it stood for: 'the operator's host', 'a sibling project', 'the predecessor tool' or 'a teammate'",
    };
    let (phrase, fixture) = match kind {
        Some("host") => ("a build host", "node-a"),
        Some("project") => ("a sibling project", "project-b"),
        Some("tool") => ("the predecessor tool", "tool-a"),
        _ => return generic.into(),
    };
    if form == "task ref" {
        return generic.into();
    }
    let test = rel.starts_with("tests/");
    match form {
        "seat handle" if test => "write the fixture seat-a (seat-b for a second seat)".into(),
        "seat handle" => format!("name the seat by its role ('the reviewing seat', 'the integrating seat') or as {phrase}'s seat"),
        "path" if kind == Some("tool") => "read it through fab/localnames.py: localnames.legacy_path(...)".into(),
        "path" => format!("write a placeholder (<{}>, ~/<dir>) or read the path from fab/localnames.py", if kind == Some("project") { "project-root" } else { "host" }),
        "identifier" if kind == Some("tool") => "read the variable through fab/localnames.py: localnames.legacy_env(NAME)".into(),
        "identifier" => "rename it for what it holds (ROOT, CACHE_DIR)".into(),
        _ if test => format!("write '{phrase}' (or the fixture {fixture})"),
        _ => format!("write '{phrase}'"),
    }
}

fn quote(s: &str) -> String {
    super::secret::shell_quote(s)
}

/// `fleetd commit-guard private-name --staged [--audience LOCAL|TEAM|WORLD] [--admit-file PATH] [--admit-id-len N] [--min-len-in-code N]`.
pub fn main(args: &[String], repo: &Repo, err: &mut dyn Write) -> i32 {
    let (mut staged, mut change, mut range, mut pass, mut audience, mut admit_file, mut id_len, mut min_len_in_code) =
        (false, false, Vec::new(), None, "WORLD".to_owned(), None, Some(ADMIT_ID_LEN), Some(MIN_LEN_IN_CODE));
    let (mut it, mut stray) = (args.iter(), false);
    while let Some(w) = it.next() {
        match w.as_str() {
            "--staged" => staged = true,
            "--change" => change = true,
            "--range" => range = [it.next(), it.next()].into_iter().flatten().cloned().collect(),
            "--pass" => pass = it.next().cloned().filter(|p| !p.trim().is_empty()),
            "--audience" => audience = it.next().map(|a| a.to_uppercase()).unwrap_or_default(),
            "--admit-file" => admit_file = it.next().cloned().filter(|a| !a.is_empty()),
            "--admit-id-len" => id_len = it.next().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse().ok()),
            "--min-len-in-code" => min_len_in_code = it.next().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse().ok()),
            _ => stray = true,
        }
    }
    if (change || !range.is_empty()) && !staged && args.iter().any(|a| a == "--audience") {
        let _ = writeln!(err, "{TAG} NOT JUDGED: {NO_AUDIENCE}");
        return 2;
    }
    if !range.is_empty() {
        let [base, tip] = range.as_slice() else {
            let _ = writeln!(err, "usage: fleetd commit-guard private-name --range BASE TIP [--pass WORD] (full commit ids, cwd inside the repo)");
            return 2;
        };
        if staged || change || stray {
            let _ = writeln!(err, "usage: fleetd commit-guard private-name --range BASE TIP [--pass WORD] (full commit ids, cwd inside the repo)");
            return 2;
        }
        return range_refuse(repo, base, tip, pass.as_deref(), err);
    }
    if change && !staged {
        if stray {
            let _ = writeln!(err, "usage: fleetd commit-guard private-name --change [--pass WORD] (run by the fab commit guard; cwd inside the repo)");
            return 2;
        }
        let Some(top) = repo.toplevel() else {
            let _ = writeln!(err, "{TAG} REFUSED: not inside a git work tree");
            return 2;
        };
        return change_refuse(&Repo { root: top, env: repo.env.clone() }, pass.as_deref(), err);
    }
    let Some((id_len, min_len_in_code)) = id_len.zip(min_len_in_code).filter(|_| staged && !stray && AUDIENCES.contains(&audience.as_str())) else {
        let _ = writeln!(err, "usage: fleetd commit-guard private-name --staged [--audience LOCAL|TEAM|WORLD] [--admit-file PATH] [--admit-id-len N] [--min-len-in-code N] (run by the fab pre-commit guard; cwd inside the repo)");
        return 2;
    };
    let Some(top) = repo.toplevel() else {
        let _ = writeln!(err, "{TAG} REFUSED: not inside a git work tree");
        return 2;
    };
    let repo = Repo { root: top, env: repo.env.clone() };
    refuse_with_min_len(&repo, &audience, admit_file.as_deref(), id_len, min_len_in_code, err)
}

pub fn refuse(repo: &Repo, audience: &str, admit_file: Option<&str>, id_len: usize, err: &mut dyn Write) -> i32 {
    refuse_with_min_len(repo, audience, admit_file, id_len, MIN_LEN_IN_CODE, err)
}

fn refuse_with_min_len(repo: &Repo, audience: &str, admit_file: Option<&str>, id_len: usize, min_len_in_code: usize, err: &mut dyn Write) -> i32 {
    if !(1..=MIN_LEN_MAX).contains(&min_len_in_code) {
        let _ = writeln!(err, "{TAG} REFUSED: the private-name setting private_names.min_len_in_code is {min_len_in_code}; it must be 1-{MIN_LEN_MAX}");
        return 2;
    }
    let gated = land_gated(repo);
    if audience != "WORLD" && gated.is_none() {
        return 0;
    }
    if let Some(audit) = gated {
        let _ = writeln!(err, "{TAG} REFUSED: staged private-name scan is UNKNOWN — this repository carries the list audit {}, whose land-gated scan (the account's list and the release omit list) has no native port; the commit is not judged, so it is refused rather than passed. One-commit owner override: {SKIP_ENV}=1", show(audit.as_bytes()));
        return 2;
    }
    let raw = match raw_names(repo) {
        Ok(raw) => {
            if raw.is_empty() {
                let _ = writeln!(err, "{TAG} WARNING: this host's local-names file lists no private names (its 'private-names' key is unset or empty) — the rung scans nothing, and an empty list is not a clean scan");
            }
            raw
        }
        Err(why) => {
            let _ = writeln!(err, "{TAG} UNREAD: this host's private names are {why} — the rung scans NOTHING, and this commit is NOT checked for them");
            Vec::new()
        }
    };
    let names: Vec<String> = raw.iter().map(|s| s.to_lowercase()).collect();
    let found = match violations(repo, &raw, &names, min_len_in_code) {
        Ok(f) => f,
        Err(e) => {
            let _ = writeln!(err, "{TAG} REFUSED: staged private-name scan is UNKNOWN — {e}");
            return 2;
        }
    };
    let selected = match git::index_blobs(repo).and_then(|b| admission_selection(repo, &b, admit_file)) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "{TAG} REFUSED: the private-name admission is UNKNOWN — index unreadable: {}", show(e.as_bytes()));
            return 2;
        }
    };
    let (admitted, notes, own) = match admission(repo, &selected, &names, id_len) {
        Ok(a) => a,
        Err(unknown) => {
            let _ = writeln!(err, "{TAG} REFUSED: the private-name admission is UNKNOWN — {unknown}");
            return 2;
        }
    };
    let shown_admit = show(selected.as_bytes());
    let refused: Vec<&Hit> = found.iter().filter(|f| !admitted.contains_key(&f.2) || f.0.starts_with(NEVER_ADMITTED)).collect();
    let mut admitted_lines = Vec::new();
    for (rel, n, number, _) in &found {
        if let Some((at, _)) = admitted.get(number).filter(|_| !rel.starts_with(NEVER_ADMITTED)) {
            admitted_lines.push(format!("{TAG} WARN: admitted, not refused: {}:{n} — private-names list entry {number}, admitted by {shown_admit}:{at}", show(rel.as_bytes())));
        }
    }
    if refused.is_empty() && own.is_none() {
        for n in &notes {
            let _ = writeln!(err, "{n}");
        }
        for line in &admitted_lines {
            let _ = writeln!(err, "{line}");
        }
        return 0;
    }
    if let Some(own) = &own {
        let _ = writeln!(err, "{TAG} REFUSED: {own}");
    }
    if refused.is_empty() {
        if !admitted_lines.is_empty() {
            let _ = writeln!(err, "{TAG} noted, not refused: {} admitted line(s):", admitted_lines.len());
            for line in &admitted_lines {
                let _ = writeln!(err, "{line}");
            }
        }
        for n in &notes {
            let _ = writeln!(err, "{n}");
        }
        return 1;
    }
    let _ = writeln!(err, "{TAG} REFUSED: {} added line(s) in a public-bound path of a published repository name one of the operator's private projects, hosts or people:", refused.len());
    let _ = writeln!(err, "{TAG} write the stand-in each `corrected:` line below names, at the columns it names. The name is not printed here so this refusal can be pasted anywhere. One-commit owner override: {SKIP_ENV}=1");
    for (rel, n, number, _) in &refused {
        let _ = writeln!(err, "{TAG}   {}:{n} — private-names list entry {number}", show(rel.as_bytes()));
    }
    if refused.iter().any(|f| admitted.contains_key(&f.2)) {
        let _ = writeln!(err, "{TAG} an admission never covers {NEVER_ADMITTED}: fab's package stays as clean as its source in every repository");
    }
    // The ready-to-paste admission heads, for a repository other than fab.
    let mut numbers: Vec<usize> = refused.iter().filter(|f| !f.0.starts_with(NEVER_ADMITTED)).map(|f| f.2).collect();
    numbers.sort_unstable();
    numbers.dedup();
    let fab = git::index_blobs(repo).ok().and_then(|b| fab_own(repo, &b).ok()).unwrap_or(true);
    if own.is_none() && !numbers.is_empty() && !fab {
        let _ = writeln!(err, "{TAG} if this repository's OWN operating context names an entry (it is not fab), it may say so here instead of rewriting the line: commit one `<number> <id> <reason>` line per entry to {shown_admit} (each admitted hit is still printed). No owner approves this — the file is this repository's own statement, reviewed in the commit like any other change, and a repository that is not published needs no admission at all:");
        for number in numbers {
            let _ = writeln!(err, "{TAG}   {number} {} <reason>", admit_id(number, &names, id_len).unwrap_or_default());
        }
    }
    for (rel, n, number, text) in &refused {
        for (start, end, hit_number) in spans_in_for_path(text, &raw, &names, rel, min_len_in_code) {
            if hit_number != *number {
                continue;
            }
            let (form, kind) = (shape(text, start, end, &names), kind_of(*number));
            let kinded = kind.map(|k| format!("{k}, ")).unwrap_or_default();
            let _ = writeln!(err, "corrected: {}:{n}:{}-{end} (list entry {number}, {kinded}{form}): {}", show(rel.as_bytes()), start + 1, cure(rel, kind, form));
        }
    }
    let mut paths: Vec<String> = refused.iter().map(|f| quote(&show(f.0.as_bytes()))).collect();
    paths.sort();
    paths.dedup();
    let _ = writeln!(err, "{TAG} next: after writing each stand-in, run: git add -- {} && git commit", paths.join(" "));
    if !admitted_lines.is_empty() {
        let _ = writeln!(err, "{TAG} noted, not refused: {} admitted line(s):", admitted_lines.len());
        for line in &admitted_lines {
            let _ = writeln!(err, "{line}");
        }
    }
    for n in &notes {
        let _ = writeln!(err, "{n}");
    }
    1
}

// -------------------------------------------------------------------------------------------------------- the change rung

/// The word that passes an UNKNOWN change rung: a word, so it can never be the name itself.
pub const CHANGE_PASS_ENV: &str = "FAB_PRIVATE_NAME_CHANGE_PASS";
/// A caller's own bound for the change rung, in seconds (the hook renders it as CHANGE_TIMEOUT_S unless it is set).
pub const CHANGE_TIME_ENV: &str = "FAB_PRIVATE_NAME_CHANGE_TIME_S";
/// The settings a change rung reads its policy from (checks/settings.json's leak section) and the allow rows beside it.
pub const POLICY_FILE: &str = "checks/settings.json";
/// Fleet's own [`POLICY_FILE`], as this binary was built with it: the policy of a project whose commit holds none.
const SHIPPED_POLICY: &str = include_str!("../../../../../checks/settings.json");

struct ChangePolicy {
    names_keys: Vec<String>,
    allow_file: String,
    id_len: usize,
    unscanned_dirs: Vec<String>,
    /// Fleet's defaults judged: the project's commit holds no [`POLICY_FILE`].
    shipped: bool,
}

impl ChangePolicy {
    /// Says whose settings judged, when they are not the project's own.
    fn say_judge(&self, err: &mut dyn Write) {
        if self.shipped {
            let _ = writeln!(err, "{TAG} judged by fleet's defaults, this project has none ({POLICY_FILE})");
        }
    }
}

fn admitted(rows: &[serde_json::Value], wanted: &str, path: &str, token: &str, id_len: usize) -> bool {
    let want = fleetd_infra::crypto::sha256_hex(token.to_ascii_lowercase().as_bytes());
    let len = id_len.max(8);
    rows.iter().any(|a| {
        let field = |k: &str| a.get(k).and_then(|v| v.as_str()).unwrap_or("");
        let (code, apath) = (field("code"), field("path"));
        let covers = apath == path || (apath.ends_with('/') && path.starts_with(apath));
        if code != wanted || !covers { return false; }
        let token_ok = !field("token").is_empty() && field("token").eq_ignore_ascii_case(token);
        let id = field("id").to_ascii_lowercase();
        token_ok || (!id.is_empty() && id.len() >= len && want.starts_with(&id))
    })
}

/// The needle file's entries: one per line, '#' comments and blank lines dropped (nevertrack's reader).
fn needles(repo: &Repo) -> Result<Vec<String>, String> {
    let path = repo.var("FAB_PRIVATE_NEEDLES").map(std::path::PathBuf::from)
        .unwrap_or_else(|| super::nevertrack::fleet_global().join("private-needles.txt"));
    let raw = fleetd_infra::fs::read_regular(&path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => format!("the private needle file {} is MISSING; an empty file declares this machine has none", path.display()),
        _ => format!("the private needle file {} cannot be read", path.display()),
    })?;
    let text = String::from_utf8(raw).map_err(|_| format!("the private needle file {} is not UTF-8", path.display()))?;
    Ok(text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_lowercase).collect())
}

fn own_address(repo: &Repo) -> String {
    repo.git(&["var", "GIT_AUTHOR_IDENT"]).text().split_once('<').and_then(|(_, r)| r.split_once('>'))
        .map(|(a, _)| a.trim().to_lowercase()).unwrap_or_default()
}

/// The repository's own names (each lowercased name -> why it belongs to this repository), or why none apply
/// (declared non-private audience, project-owned `checks/settings.json`, or a public/unreadable remote).
/// Shared by `rail_private_name` and `nevertrack` so both rungs enforce the exact same rule as `checks/pushed.go`.
pub(super) struct OwnNames {
    names: std::collections::BTreeMap<String, &'static str>,
    disabled_why: Option<&'static str>,
}

impl OwnNames {
    /// Whether `needle_lower` is one of this repository's own names (`Ok(why)`), or why it is not (`Err(why)`).
    pub(super) fn reason(&self, needle_lower: &str) -> Result<&'static str, &'static str> {
        if let Some(why) = self.disabled_why {
            return Err(why);
        }
        self.names
            .get(needle_lower)
            .copied()
            .ok_or("not among this repository's own names")
    }

    pub(super) fn hide(&self, text: &[u8], needle: &str) -> Vec<u8> {
        let (low, needle) = (text.to_ascii_lowercase(), needle.as_bytes().to_ascii_lowercase());
        let word = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_' || !b.is_ascii());
        let mut out = text.to_vec();
        for name in self.names.keys().map(String::as_bytes).filter(|_| !needle.is_empty()) {
            for at in (0..low.len()).filter(|&at| low[at..].starts_with(name)) {
                let end = at + name.len();
                if word(at.checked_sub(1).and_then(|i| low.get(i))) || word(low.get(end)) {
                    continue;
                }
                for hit in (at..end).filter(|&i| low[i..end].starts_with(&needle)) {
                    out[hit..hit + needle.len()].fill(1);
                }
            }
        }
        out
    }
}

/// The findings, less each needle that is exactly one of this repository's [`own_names_at`]. Asked only when a needle was found.
/// Each needle hit records `"own name (<why>)"` (admitted note) or `"not own name (<why>)"` (refusal reason).
fn less_own_names(
    repo: &Repo,
    p: &ChangePolicy,
    rev: &str,
    needles: &[String],
    mut found: Vec<Finding>,
    admitted_hits: &mut Vec<String>,
) -> Vec<Finding> {
    if found.iter().any(|f| f.needle > 0) {
        let own = own_names_at(repo, Some(p.shipped), Some(rev));
        found.retain_mut(|f| {
            if f.needle == 0 {
                return true;
            }
            let needle = &needles[f.needle - 1];
            let inside = !String::from_utf8_lossy(&own.hide(f.text.as_bytes(), needle)).to_ascii_lowercase().contains(&needle.to_ascii_lowercase());
            match own.reason(needle).or_else(|why| inside.then_some("inside the repository's own name").ok_or(why)) {
                Ok(why) => {
                    admitted_hits.push(format!("{TAG} {}:{} — own name ({why}), allowed in this private repository", f.path, f.line));
                    false
                }
                Err(why) => {
                    f.said.push_str(&format!(" — not own name ({why})"));
                    true
                }
            }
        });
    }
    found
}

/// What this repository calls itself, lower-cased: its name in this host's project registry, the last part and full `owner/name` slug of its origin's address, and by its manifests at `rev` the name of its top package.json and Cargo.toml, and the one scope its packages share ([`shared_package_scope`]; unscoped or unparseable sub-packages, or two scopes, name none, since one may be a neighbour's).
pub(super) fn own_names_at(repo: &Repo, shipped: Option<bool>, rev: Option<&str>) -> OwnNames {
    let disabled = |why: &'static str| OwnNames {
        names: std::collections::BTreeMap::new(),
        disabled_why: Some(why),
    };
    let private = match own_setting(repo, AUDIENCE_KEY) {
        Ok(None) => true,
        Ok(Some(word)) => ["LOCAL", "TEAM"].iter().any(|a| word.trim().eq_ignore_ascii_case(a)),
        Err(_) => false,
    };
    if !private {
        return disabled("repository audience is not private");
    }
    // `rail_private_name` passes `Some(p.shipped)` because a project with its own `checks/settings.json`
    // is governed by that policy there (and in `checks/pushed.go`). `nevertrack` passes `None` because it
    // has no `checks/settings.json` policy of its own, so a private repo with `checks/settings.json` keeps
    // its own-name exemption in `nevertrack` while non-private audiences and public remotes remain refused.
    let has_own_policy = match shipped {
        Some(false) => true,
        Some(true) => a_trunk_holds_policy(repo),
        None => false,
    };
    if has_own_policy {
        return disabled("repository has its own checks/settings.json");
    }
    let remotes = repo.git(&["config", "--local", "--get-regexp", r"^remote\..*\.(push)?url$"]);
    if !matches!(remotes.rc, Some(0 | 1))
        || remotes.text().lines().filter_map(|l| l.split_once(' ')).any(|(_, url)| super::hostpath::known_public(repo, url))
    {
        return disabled("repository has a public or unreadable remote");
    }
    let mut names = std::collections::BTreeMap::new();
    let mut add = |raw: &str, why: &'static str| {
        let key = raw.trim().to_lowercase();
        if !key.is_empty() {
            names.entry(key).or_insert(why);
        }
    };
    let global = repo.var("FLEET_HOME").map_or_else(super::nevertrack::fleet_global, |home| Path::new(&home).join("_global"));
    // fail-open-allow: a registry that does not read names nothing, so the needle stays one.
    let registry: serde_json::Value = fleetd_infra::fs::read_regular(&global.join("registry.json")).ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default();
    let add_registry = |store: &Path, add: &mut dyn FnMut(&str, &'static str)| {
        if let Some(projects) = registry["projects"].as_object() {
            for (name, _) in projects.iter().filter(|(_, project)| {
                project["path"].as_str().map(Path::new).is_some_and(|path| path == store || path.join(".git") == store)
            }) {
                add(name, "registry project name");
            }
        }
    };
    if let Some((_, store)) = repo.dirs() {
        add_registry(&store, &mut add);
    }
    let add_origin = |url: &str, slug: Option<&str>, add: &mut dyn FnMut(&str, &'static str)| {
        let trimmed = url.trim_end_matches('/');
        if let Some(repo_name) = trimmed.strip_suffix(".git").unwrap_or(trimmed).rsplit(['/', ':']).next() {
            add(repo_name, "origin repository name");
        }
        if let Some(slug) = slug {
            add(slug, "origin owner/name slug");
        }
    };
    // origin's address, else that of the one remote there is, whatever it is called.
    // If that address is a local git repository (e.g. a `--shared` clone), follow one hop only.
    let remotes_text = remotes.text();
    if let Some(url) = own_setting(repo, "remote.origin.url").ok().and_then(|url| url.or_else(|| sole_remote_url(&remotes_text))) {
        if let Some(slug) = origin_slug(&url) {
            add_origin(&url, Some(&slug), &mut add);
        } else if let Some(parent) = local_remote_repo(repo, &url) {
            let parent_private = match own_setting(&parent, AUDIENCE_KEY) {
                Ok(None) => true,
                Ok(Some(word)) => ["LOCAL", "TEAM"].iter().any(|a| word.trim().eq_ignore_ascii_case(a)),
                Err(_) => false,
            };
            if !parent_private {
                return disabled("repository audience is not private");
            }
            let parent_remotes = parent.git(&["config", "--local", "--get-regexp", r"^remote\..*\.(push)?url$"]);
            if !matches!(parent_remotes.rc, Some(0 | 1))
                || parent_remotes.text().lines().filter_map(|l| l.split_once(' ')).any(|(_, u)| super::hostpath::known_public(repo, u))
            {
                return disabled("repository has a public or unreadable remote");
            }
            if let Some((_, parent_store)) = parent.dirs() {
                add_registry(&parent_store, &mut add);
            }
            let parent_remotes_text = parent_remotes.text();
            let hop_url = own_setting(&parent, "remote.origin.url")
                .ok()
                .and_then(|u| u.or_else(|| sole_remote_url(&parent_remotes_text)));
            if let Some((hop_url, slug)) = hop_url.and_then(|u| origin_slug(&u).map(|s| (u, s))) {
                add_origin(&hop_url, Some(&slug), &mut add);
            } else {
                add_origin(&url, None, &mut add);
            }
        } else {
            add_origin(&url, None, &mut add);
        }
    }
    if let Some(rev) = rev {
        let read = |file: &str| git::blob(repo, &format!("{rev}:{file}")).map(|raw| String::from_utf8_lossy(&raw).into_owned());
        if let Some(manifest) = read("package.json") {
            let doc: serde_json::Value = serde_json::from_str(&manifest).unwrap_or_default();
            let name = doc["name"].as_str().unwrap_or("");
            for part in name.strip_prefix('@').unwrap_or(name).split('/') {
                add(part, "package.json name");
            }
            if let Some(scope) = shared_package_scope(repo, rev, package_scope(name)) {
                add(&scope, "shared package scope");
            }
        }
        if let Some(manifest) = read("Cargo.toml") {
            if let Some(crate_name) = cargo_name(&manifest) {
                add(crate_name, "Cargo.toml package name");
            }
        }
    }
    OwnNames { names, disabled_why: None }
}

/// The sole `remote.*.url` from `git config --local --get-regexp '^remote\..*\.(push)?url$'`, if there is exactly one.
fn sole_remote_url(remotes_text: &str) -> Option<String> {
    let mut urls = remotes_text.lines().filter_map(|l| l.split_once(' ')).filter(|(key, _)| key.ends_with(".url"));
    urls.next().filter(|_| urls.next().is_none()).map(|(_, url)| url.to_owned())
}

/// If `url` is a local directory pointing to the root of a git repository (worktree or bare), return a `Repo` at it
/// for a single-hop own-name lookup (e.g. a `--shared` clone whose `origin` is a local path). Never follows non-local
/// URLs or plain subdirectories inside another repository. `checks/pushed.go` `localRemoteRepo` asks the same.
fn local_remote_repo(base: &Repo, url: &str) -> Option<Repo> {
    let url = url.trim();
    if url.is_empty() || origin_slug(url).is_some() || (url.contains(':') && !url.starts_with("file://")) {
        return None;
    }
    let local = url.strip_prefix("file://").unwrap_or(url);
    if local.is_empty() {
        return None;
    }
    let path = base.root.join(local);
    if !path.is_dir() {
        return None;
    }
    let real = std::fs::canonicalize(&path).ok()?;
    let probe = Repo { root: path, env: base.env.clone() };
    for flag in ["--show-toplevel", "--absolute-git-dir"] {
        let o = probe.git(&["rev-parse", flag]);
        let t = o.text();
        if o.ok() && t.ends_with('\n') && std::fs::canonicalize(&t[..t.len() - 1]).ok().as_ref() == Some(&real) {
            return Some(probe);
        }
    }
    None
}

/// The `owner/name` slug of a hosted remote URL (`https://host/owner/repo.git` or `git@host:owner/repo.git`),
/// lowercased; `None` for local paths, `file://`, malformed URLs, or single-segment paths. Never returns bare `owner`.
/// `checks/pushed.go` `originSlug` asks the same.
fn origin_slug(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() || url.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
        return None;
    }
    let (host, raw_path) = if let Some((scheme, rest)) = url.split_once("://") {
        if !matches!(scheme, "https" | "http" | "ssh" | "git") || rest.contains(['?', '#']) {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        let (host, port) = hostport.rsplit_once(':').map_or((hostport, None), |(h, p)| (h, Some(p)));
        if let Some(p) = port {
            if p.parse::<u32>().map_or(true, |n| n == 0 || n >= 65536) {
                return None;
            }
        }
        (host, path)
    } else {
        let (head, path) = url.split_once(':')?;
        if head.matches('@').count() > 1 || path.is_empty() || path.contains(['?', '#'])
            || head.split_once('@').is_some_and(|(u, _)| u.is_empty() || u.contains(['/', ':']))
        {
            return None;
        }
        let host = head.rsplit_once('@').map_or(head, |(_, h)| h);
        (host, path)
    };
    if host.is_empty() || host.contains('/') || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
        return None;
    }
    let path = raw_path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 2
        || parts.iter().any(|p| p.is_empty() || *p == "." || *p == ".." || !p.chars().all(|c| c.is_ascii_alphanumeric() || "_.~-".contains(c)))
    {
        return None;
    }
    Some(parts.join("/").to_lowercase())
}

/// The `@scope` of a package's top-level `"name"` (`"@scope/pkg"` -> `Some("scope")`), or `None` when unscoped/malformed.
fn package_scope(name: &str) -> Option<&str> {
    let (scope, pkg) = name.trim().strip_prefix('@')?.split_once('/')?;
    let (scope, pkg) = (scope.trim(), pkg.trim());
    (!scope.is_empty() && !pkg.is_empty()).then_some(scope)
}

/// The one `@scope` shared by every sub-package down to two folders (`*/package.json`, `*/*/package.json`) at `rev`
/// (and matching the top `package.json`'s own scope when scoped). Only top-level JSON `"name"` fields count; any
/// unscoped, non-blob, or unparseable sub-package, or two different scopes, names none. checks/pushed.go asks the same.
fn shared_package_scope(repo: &Repo, rev: &str, top_scope: Option<&str>) -> Option<String> {
    let listed = repo.git(&["ls-tree", "-r", "-z", "--end-of-options", rev]);
    if !listed.ok() {
        return None;
    }
    let mut oids = BTreeSet::new();
    for entry in listed.out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let tab = entry.iter().position(|b| *b == b'\t')?;
        let Ok(path) = std::str::from_utf8(&entry[tab + 1..]) else { continue };
        if !path.ends_with("/package.json") || path.matches('/').count() > 2 {
            continue;
        }
        let mut parts = std::str::from_utf8(&entry[..tab]).ok()?.split_whitespace();
        let (mode, kind, oid) = (parts.next()?, parts.next()?, parts.next()?);
        if mode == "120000" || kind != "blob" {
            return None;
        }
        oids.insert(oid.to_owned());
    }
    let mut scopes = BTreeSet::new();
    if let Some(s) = top_scope {
        scopes.insert(s.to_lowercase());
    }
    let blobs = git::batch_blobs(repo, &oids).ok()?;
    for oid in &oids {
        let raw = blobs.get(oid)?;
        let doc: serde_json::Value = serde_json::from_slice(raw).ok()?;
        let name = doc.get("name").and_then(serde_json::Value::as_str)?;
        let scope = package_scope(name)?;
        scopes.insert(scope.to_lowercase());
        if scopes.len() > 1 {
            return None;
        }
    }
    (scopes.len() == 1).then(|| scopes.into_iter().next().unwrap_or_default())
}

/// The name in a Cargo.toml's `[package]` table.
fn cargo_name(manifest: &str) -> Option<&str> {
    let package = manifest.lines().map(str::trim).skip_while(|l| *l != "[package]").skip(1).take_while(|l| !l.starts_with('['));
    package.filter_map(|l| l.split_once('=')).find(|(key, _)| key.trim() == "name")
        .and_then(|(_, value)| value.trim().strip_prefix('"')?.split('"').next())
}

/// The record a passed confirmed finding is written to, under the repository's common dir (as provenance's records are):
/// one JSON line per finding, appended.
pub const PASS_RECORD: &str = "private-name-passes.jsonl";

/// The record line for one passed finding: who committed, the word that passed it, the masked path and line, the kind, and
/// HEAD. Never the name. None when the repository's common dir cannot be read (the pass is then said, but not recorded).
fn pass_record_line(repo: &Repo, word: &str, path: &str, line: usize, kind: &str) -> Option<(PathBuf, String)> {
    let common = repo.git(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    if !common.ok() {
        return None;
    }
    let common = PathBuf::from(common.text().trim_end_matches('\n'));
    if !common.is_absolute() {
        return None;
    }
    let head = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let who = repo.git(&["var", "GIT_COMMITTER_IDENT"]).text().trim_end_matches('\n').to_owned();
    let row = serde_json::json!({"at": fleetd_infra::time::epoch_ts(now), "who": who, "word": word, "path": path,
        "line": line, "kind": kind, "head": head});
    Some((common.join(PASS_RECORD), row.to_string()))
}

/// Append one line to a file, creating it owner-only. Err when it cannot be written.
fn append_record(path: &Path, line: &str) -> Result<(), String> {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    // fail-open-allow: a record file that cannot be opened is refused by the caller (it returns 1 rather than a pass), so the error is carried out, never swallowed.
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true);
    let mut file = fleetd_infra::fs::open_no_follow(path, &mut opts, false).map_err(|e| e.to_string())?;
    writeln!(file, "{line}").map_err(|e| e.to_string())
}

/// The path with each name and needle written as its number, so a refusal may be pasted anywhere. Where two overlap the
/// first one's number stands for both.
fn shown(path: &str, names: &[String], needles: &[String]) -> String {
    use fleetd_release::export::scrub::{name_parts, word_name_spans};
    let mut spans: Vec<(usize, usize, String)> = word_name_spans(path.as_bytes(), &name_parts(names)).into_iter()
        .map(|(start, end, entry)| (start, end, format!("<private-name {entry}>"))).collect();
    let folded = path.to_ascii_lowercase();
    for (number, needle) in needles.iter().enumerate() {
        spans.extend(folded.match_indices(needle.as_str()).map(|(at, hit)| (at, at + hit.len(), format!("<needle {}>", number + 1))));
    }
    spans.sort();
    let (mut out, mut done) = (String::new(), 0);
    for (start, end, kind) in spans {
        if start >= done {
            out.push_str(&path[done..start]);
            out.push_str(&kind);
        }
        done = done.max(end);
    }
    out + &path[done..]
}

/// What a push's refusal may say of a path: [`shown`], and its addresses masked too. A list this host does not have masks nothing.
pub(super) struct Mask {
    names: Vec<String>,
    needles: Vec<String>,
    addresses: Option<Addresses>,
}

impl Mask {
    pub(super) fn of(repo: &Repo) -> Mask {
        let keys = parse_policy(SHIPPED_POLICY.as_bytes(), true).map(|p| p.names_keys).unwrap_or_default();
        Mask { names: change_names(repo, &keys).unwrap_or_default(), needles: needles(repo).unwrap_or_default(), addresses: Addresses::shipped().ok() }
    }

    pub(super) fn shown(&self, path: &str) -> String {
        let seen = shown(path, &self.names, &self.needles);
        match &self.addresses {
            Some(addresses) => addresses.masked(path, seen),
            None => seen,
        }
    }
}

/// One line's findings: (kind, the name's entry number or 0, the needle's number or 0) per distinct hit.
fn line_hits(text: &str, names: &[String], needles: &[String]) -> Vec<(&'static str, usize, usize)> {
    let mut out = Vec::new();
    let mut entries: Vec<usize> = spans_in(text, names).into_iter().map(|(_, _, name)| entry(&name, names)).collect();
    entries.sort_unstable();
    entries.dedup();
    out.extend(entries.into_iter().map(|n| ("private name", n, 0)));
    let folded = text.to_ascii_lowercase();
    let mut found: Vec<usize> = needles.iter().enumerate()
        .filter(|(_, n)| folded.contains(n.as_str())).map(|(i, _)| i + 1).collect();
    found.sort_unstable();
    found.dedup();
    out.extend(found.into_iter().map(|n| ("private needle", 0, n)));
    out
}

/// The kind a name stands in as: the list entry's kind (host, project, tool...) when the table has it, else the shape the
/// name's words have (a path, an address, a word).
fn kind_of_hit(kind: &str, entry: usize, needle: usize, needles: &[String]) -> String {
    if needle > 0 {
        let n = needles.get(needle - 1).map(String::as_str).unwrap_or("");
        let shape = if n.contains('@') { "address" } else if n.contains('/') || n.starts_with('~') { "path" } else { "word" };
        return format!("{kind} ({shape}, entry {needle})");
    }
    let named = kind_of(entry).unwrap_or("name");
    format!("{kind} ({named}, entry {entry})")
}

/// What a commit's lines are read against: HEAD, or the empty tree for a repository's first commit. A HEAD that is there and
/// does not resolve reads the same here, and git itself makes no commit on one.
fn change_base(repo: &Repo) -> Result<String, String> {
    if !git::commit_parents(repo).is_empty() {
        return Ok("HEAD".to_owned());
    }
    let empty = repo.git_in(&["hash-object", "-t", "tree", "--stdin"], Some(b""));
    if empty.ok() { Ok(empty.text().trim().to_owned()) } else { Err("there is no HEAD, and git names no empty tree".to_owned()) }
}

/// The change's added lines: (path, line number, text) of the staged tree against `base` ([`change_base`]), the lines the commit about to be
/// made adds (the pre-commit door, where a refusal still stops it). In a merge a line main already has is not brought in by
/// it: a line stays only when the staged tree also adds it to each commit of [`git::trunk_credit`]. A path in unscanned_dirs
/// is skipped; a binary change is named so the caller refuses it as unreadable.
fn added_lines(repo: &Repo, base: &str, unscanned: &[String]) -> Result<Vec<(String, usize, String)>, String> {
    let mut out = added_cached(repo, base, unscanned)?;
    let parents = git::commit_parents(repo);
    if parents.len() > 1 {
        for (oid, _) in git::trunk_credit(repo, &parents) {
            // A commit that cannot be compared takes no line off.
            let Ok(new) = added_cached(repo, &oid, unscanned) else { continue };
            let new: BTreeSet<(String, usize)> = new.into_iter().map(|(path, at, _)| (path, at)).collect();
            out.retain(|(path, at, _)| new.contains(&(path.clone(), *at)));
        }
    }
    Ok(out)
}

/// The staged tree against one commit (`git diff --cached <base>`): the pre-commit door's own change, and each
/// trunk-credit comparison's.
fn added_cached(repo: &Repo, base: &str, unscanned: &[String]) -> Result<Vec<(String, usize, String)>, String> {
    let diff = repo.git(&["-c", "core.quotePath=false", "diff", "--no-color", "--no-ext-diff", "--no-renames", "--text", "-U0", "--cached", base]);
    added_rows(&diff, unscanned)
}

/// `added_lines` for a lane's whole range: `base` is the diff's revision arguments (`BASE TIP` for `--range`), a
/// tree-to-tree diff with no `--cached` (the range is read between two commits, not the index).
fn added_lines_against(repo: &Repo, unscanned: &[String], base: &[&str]) -> Result<Vec<(String, usize, String)>, String> {
    let mut args = vec!["-c", "core.quotePath=false", "diff", "--no-color", "--no-ext-diff", "--no-renames", "--text", "-U0"];
    args.extend_from_slice(base);
    let diff = repo.git(&args);
    added_rows(&diff, unscanned)
}

/// The added lines of one diff's output: (path, line number, text), a path in unscanned_dirs skipped; a binary change
/// is named so the caller refuses it as unreadable.
fn added_rows(diff: &git::Out, unscanned: &[String]) -> Result<Vec<(String, usize, String)>, String> {
    if !diff.ok() {
        return Err(format!("the change cannot be read: {}", show(diff.err_text().as_bytes())));
    }
    let (mut path, mut out) = (String::new(), Vec::new());
    for row in patch_lines::added(&diff.out).map_err(|why| format!("the change cannot be read: {why}"))? {
        match row {
            Row::File(p) => path = p,
            Row::Binary => return Err(format!("the change to {} is binary: the rung reads text lines only", shown(&path, &[], &[]))),
            Row::Line(at, line) => if !in_any(&path, unscanned) { out.push((path.clone(), at, String::from_utf8_lossy(line).into_owned())) },
        }
    }
    Ok(out)
}

fn in_any(rel: &str, dirs: &[String]) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    parts[..parts.len().saturating_sub(1)].iter().any(|p| dirs.iter().any(|d| d == p))
}

/// The names a change rung scans for: the union of the policy's keys and `private-names`, in key order, each once.
fn change_names(repo: &Repo, keys: &[String]) -> Result<Vec<String>, String> {
    let path = names_path(repo);
    let raw = fleetd_infra::fs::read_regular(&path)
        .map_err(|_| format!("the names table {} cannot be read; a scan with no list is not clean", path.display()))?;
    let table: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| format!("the names table {} is not a JSON object", path.display()))?;
    let mut wanted: Vec<String> = keys.to_vec();
    for key in ["private-names", "export-private-names"] {
        if !wanted.iter().any(|k| k == key) {
            wanted.push(key.to_owned());
        }
    }
    let mut out: Vec<String> = Vec::new();
    for key in &wanted {
        match table.get(key.as_str()) {
            Some(serde_json::Value::Array(items)) => for item in items {
                if let Some(n) = item.as_str().map(str::trim).map(str::to_lowercase).filter(|n| !n.is_empty()) {
                    if !out.contains(&n) { out.push(n); }
                }
            },
            Some(serde_json::Value::String(n)) => {
                let n = n.trim().to_lowercase();
                if !n.is_empty() && !out.contains(&n) { out.push(n); }
            }
            _ => {}
        }
    }
    Ok(out)
}

/// The e-mail addresses in a line or a path, which the push refuses unless `leak.push_passes` names them (checks/leak.go leakHitsCore, class EMAIL). The pattern and
/// the synthetic endings are fleet's own, as they are for the push, whatever settings the project holds.
struct Addresses {
    patterns: Vec<fleetd_infra::regex::Regex>,
    synthetic: Vec<String>,
    /// `leak.push_passes` names their class: the push lets them go.
    push_passes: bool,
}

impl Addresses {
    fn shipped() -> Result<Addresses, String> {
        let doc: serde_json::Value = serde_json::from_str(SHIPPED_POLICY).map_err(|e| e.to_string())?;
        let list = |v: &serde_json::Value| v.as_array().cloned().unwrap_or_default();
        let patterns = list(&doc["leak"]["patterns"]).iter().filter(|p| p["class"] == "EMAIL")
            .map(|p| fleetd_infra::regex::python(p["regex"].as_str().unwrap_or_default())).collect::<Result<_, _>>()?;
        let synthetic = list(&doc["leak"]["synthetic"]["EMAIL"]).iter().filter_map(|s| s.as_str()).map(str::to_lowercase).collect();
        let push_passes = list(&doc["leak"]["push_passes"]).iter().any(|class| class == "EMAIL");
        Ok(Addresses { patterns, synthetic, push_passes })
    }

    fn in_text<'t>(&self, text: &'t str) -> Vec<&'t str> {
        if !text.contains('@') {
            return Vec::new();
        }
        self.patterns.iter().flat_map(|re| re.captures_iter(text)).filter_map(|c| c.get(1).or(c.get(0))).map(|m| m.as_str())
            .filter(|token| !self.is_synthetic(token) && !systemd_unit(token)).collect()
    }

    /// `seen`, the path as [`shown`] has it, with the path's addresses masked.
    fn masked(&self, path: &str, seen: String) -> String {
        self.in_text(path).into_iter().fold(seen, |seen, token| seen.replace(token, "<address>"))
    }

    fn is_synthetic(&self, token: &str) -> bool {
        let token = token.to_lowercase();
        self.synthetic.iter().any(|s| token == *s || s.strip_prefix('*').is_some_and(|end| token.ends_with(end)))
    }
}

/// `<name>@<instance>.<unit type>`, or its drop-in folder ending in `.d` (checks/leak.go systemdUnit).
fn systemd_unit(token: &str) -> bool {
    let mut parts: Vec<&str> = token.rsplit('@').next().unwrap_or_default().split('.').collect();
    if parts.len() > 2 && parts.last() == Some(&"d") {
        parts.pop();
    }
    parts.len() > 1 && matches!(parts.last(), Some(&("service" | "socket" | "timer" | "target" | "mount" | "automount" | "path"
        | "slice" | "scope" | "device" | "swap")))
}

/// The findings of a change's or a range's added lines, and what is said of each admitted one. An address is only said: the
/// push refuses it, and honest commits hold them (the author line of a patch file, a git remote).
fn judge(lines: &[(String, usize, String)], names: &[String], needles: &[String], rows: &AllowRows, p: &ChangePolicy,
    err: &mut dyn Write) -> (Vec<Finding>, Vec<String>) {
    let (mut refused, mut admitted_hits, mut addressed) = (Vec::new(), Vec::new(), Vec::new());
    let parts = fleetd_release::export::scrub::name_parts(names);
    let addresses = Addresses::shipped().unwrap_or_else(|why| {
        let _ = writeln!(err, "{TAG} e-mail addresses were not looked for: fleet's own pattern does not read ({why})");
        Addresses { patterns: Vec::new(), synthetic: Vec::new(), push_passes: false }
    });
    // The allow file holds the addresses its rows admit.
    let open = |path: &str, text: &str| path != p.allow_file
        && addresses.in_text(text).iter().any(|token| !admitted(&rows.judged, "EMAIL", path, token, p.id_len));
    let mut last = "";
    for (path, n, text) in lines {
        let seen = addresses.masked(path, shown(path, names, needles));
        if path != last && open(path, path) {
            addressed.push(format!("{seen} (its name)"));
        }
        last = path;
        if open(path, text) {
            addressed.push(format!("{seen}:{n}"));
        }
        // The names this line hits, read by the land's own span reader (scrub::word_name_spans over name_parts): any
        // number of a name's words joined by one '-', '.' or '_', where this rung's spans_in knows only '-'. So a name
        // written 'a.b' or 'a_b' is refused here, not at the land door. Once listed, a hit is refused unless an allow
        // row admits it (said, not refused, as the staged rung says it).
        let entries: BTreeSet<usize> = fleetd_release::export::scrub::word_name_spans(text.as_bytes(), &parts)
            .iter().map(|(_, _, entry)| *entry).collect();
        // A needle is the rung's own hit, as at the land, which reads needles for the export's other classes.
        let needles_hit = line_hits(text, names, needles).into_iter().filter(|(_, _, needle)| *needle > 0);
        for (kind, entry, needle) in entries.into_iter().map(|entry| ("private name", entry, 0)).chain(needles_hit) {
            let token = if needle > 0 { &needles[needle - 1] } else { &names[entry - 1] };
            let kind = kind_of_hit(kind, entry, needle, needles);
            let say = format!("{TAG} {seen}:{n} carries a {kind}");
            if let Some(by) = rows.admit(path, token, p.id_len).filter(|_| needle == 0) {
                admitted_hits.push(format!("{TAG} admitted, not refused: {say}{by}"));
                continue;
            }
            refused.push(Finding { path: seen.clone(), line: *n, text: text.clone(), needle, kind, said: format!("{TAG} REFUSED: {say}") });
        }
    }
    if !addressed.is_empty() {
        let more = if addressed.len() > ADDRESSES_SAID { format!(" and {} more", addressed.len() - ADDRESSES_SAID) } else { String::new() };
        let then = if addresses.push_passes { "The push does not refuse it either" } else { "A release with a push scan (checks --pushed) refuses it at the push" };
        let _ = writeln!(err, "{TAG} WARNING, not refused here: an e-mail address in {}{more}. {then}: write someone@example.invalid, or admit it by an EMAIL row in {} with why",
            addressed[..addressed.len().min(ADDRESSES_SAID)].join(", "), p.allow_file);
    }
    (refused, admitted_hits)
}

/// How many places the warning of an address names; the rest are counted.
const ADDRESSES_SAID: usize = 10;

/// `--change`: 0 clean or passed, 1 refused, 2 UNKNOWN.
pub fn change_refuse(repo: &Repo, pass: Option<&str>, err: &mut dyn Write) -> i32 {
    let mut pass = pass.map(str::to_owned);
    if pass.is_none() {
        pass = repo.var(CHANGE_PASS_ENV).map(|p| p.trim().to_owned()).filter(|p| !p.is_empty());
    }
    let unknown = |why: String, err: &mut dyn Write| -> i32 {
        match pass.as_deref() {
            Some(word) if valid_pass(word) => {
                let _ = writeln!(err, "{TAG} PASSED by {CHANGE_PASS_ENV}={word}: the change scan could not judge this commit ({why})");
                0
            }
            Some(_) => {
                let _ = writeln!(err, "{TAG} NOT JUDGED: the change scan could not judge this commit ({why}), and the pass word is not a word of letters, so it passes nothing");
                2
            }
            None => {
                let _ = writeln!(err, "{TAG} NOT JUDGED: private names were not looked for in this commit ({why})");
                2
            }
        }
    };
    let (base, p) = match change_base(repo).and_then(|base| policy_at(repo, &base).map(|p| (base, p))) {
        Ok(got) => got,
        Err(why) => return unknown(why, err),
    };
    let names = match change_names(repo, &p.names_keys) {
        Ok(n) if n.is_empty() => return unknown(format!("the names table lists no name under {}", p.names_keys.join(" or ")), err),
        Ok(n) => n,
        Err(why) => return unknown(why, err),
    };
    let needles = match needles(repo) {
        Ok(n) => n,
        Err(why) => return unknown(why, err),
    };
    let own = own_address(repo);
    let needles: Vec<String> = needles.into_iter().filter(|n| *n != own).collect();
    let mut notes = Vec::new();
    let rows = allow_rows_at(repo, &base, "", &p, |s| shown(s, &names, &needles), &mut notes);
    let lines = match added_lines(repo, &base, &p.unscanned_dirs) {
        Ok(l) => l,
        Err(why) => {
            let _ = err.write_all(&notes);
            return unknown(why, err);
        }
    };
    p.say_judge(&mut notes);
    let (refused, mut admitted_hits) = judge(&lines, &names, &needles, &rows, &p, &mut notes);
    let refused = less_own_names(repo, &p, &base, &needles, refused, &mut admitted_hits);
    // An admitted hit is said, as the staged rung says it, so a reader knows why the commit went on.
    if refused.is_empty() {
        let _ = err.write_all(&notes);
        for line in &admitted_hits {
            let _ = writeln!(err, "{line}");
        }
        return 0;
    }
    if let Some(why) = only_named(repo, &p) {
        let _ = err.write_all(&notes);
        return say_named(why, &refused, &admitted_hits, err);
    }
    // A confirmed finding is passed only by a named pass word, and each pass is written to the record first, so a passed
    // wrong answer is auditable after. A word that is no word of letters passes nothing. A record that cannot be written
    // refuses: a pass nobody can audit is not a pass.
    if let Some(word) = pass.as_deref().filter(|w| valid_pass(w)) {
        let mut unrecorded = 0;
        for f in &refused {
            match pass_record_line(repo, word, &f.path, f.line, &f.kind) {
                Some((path, row)) => match append_record(&path, &row) {
                    Ok(()) => { let _ = writeln!(err, "{TAG} PASSED by {CHANGE_PASS_ENV}={word}, recorded in {}: {}:{} carries a {}", path.display(), f.path, f.line, f.kind); }
                    Err(why) => { let _ = writeln!(err, "{TAG} the pass was not recorded ({} {why}): {}", path.display(), f.said); unrecorded += 1; }
                },
                None => { let _ = writeln!(err, "{TAG} the pass was not recorded (the repository's common dir does not read): {}", f.said); unrecorded += 1; }
            }
        }
        for line in &admitted_hits {
            let _ = writeln!(err, "{line}");
        }
        let _ = err.write_all(&notes);
        if unrecorded == 0 {
            return 0;
        }
        return 1;
    }
    let _ = writeln!(err, "{TAG} the lines this change adds name private things ({CHANGE_PASS_ENV}=<word> passes an unreadable change, or a finding it records):");
    for f in &refused {
        let _ = writeln!(err, "{}", f.said);
    }
    let _ = writeln!(err, "{TAG} write a stand-in ('a sibling project', 'the operator's host', 'a teammate', node-a, project-b); the name is never printed here so this refusal can be pasted anywhere");
    if !admitted_hits.is_empty() {
        let _ = writeln!(err, "{TAG} noted, not refused: {} line(s) admitted or own name:", admitted_hits.len());
        for line in &admitted_hits {
            let _ = writeln!(err, "{line}");
        }
    }
    let _ = err.write_all(&notes);
    1
}

/// `--range BASE TIP [--pass WORD]`: the change rung over a lane's whole range, asked before the queue instead of at it.
/// It reads the same lists, needles, allow rows and span reader as `--change`, over the lines BASE..TIP adds, and the
/// policy and allow rows at BASE (the tip merged onto BASE is judged there, so a lane's own edit to them is not what
/// admits its own line). 0 clean or passed, 1 refused, 2 UNKNOWN. A refusal names the (masked) path, the line and the
/// kind, never the name.
pub fn range_refuse(repo: &Repo, base: &str, tip: &str, pass: Option<&str>, err: &mut dyn Write) -> i32 {
    let mut pass = pass.map(str::to_owned);
    if pass.is_none() {
        pass = repo.var(CHANGE_PASS_ENV).map(|p| p.trim().to_owned()).filter(|p| !p.is_empty());
    }
    let unknown = |why: String, err: &mut dyn Write| -> i32 {
        match pass.as_deref() {
            Some(word) if valid_pass(word) => {
                let _ = writeln!(err, "{TAG} PASSED by {CHANGE_PASS_ENV}={word}: the range scan could not judge this lane ({why})");
                0
            }
            Some(_) => {
                let _ = writeln!(err, "{TAG} REFUSED: the pass word is not a word of letters; it passes nothing. The range scan could not judge this lane ({why})");
                2
            }
            None => {
                let _ = writeln!(err, "{TAG} REFUSED: the range scan could not judge this lane ({why}). Set {CHANGE_PASS_ENV}=<word> only if you know it is clean");
                2
            }
        }
    };
    let hex = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    if !hex(base) || !hex(tip) {
        let _ = writeln!(err, "usage: fleetd commit-guard private-name --range BASE TIP [--pass WORD] (full commit ids, cwd inside the repo)");
        return 2;
    }
    let Some(top) = repo.toplevel() else {
        let _ = writeln!(err, "{TAG} REFUSED: not inside a git work tree");
        return 2;
    };
    let repo = Repo { root: top, env: repo.env.clone() };
    let at = |rev: &str| -> Result<(), String> {
        // fail-open-allow: an unreadable id is a read that failed, so it is refused as UNKNOWN (the Err), never taken as clean.
        let o = repo.git(&["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")]);
        match o.text().trim() {
            t if o.ok() && t == rev => Ok(()),
            _ => Err(format!("{rev} names no commit")),
        }
    };
    if let Err(why) = at(base).and_then(|()| at(tip)) {
        return unknown(why, err);
    }
    let p = match policy_at(&repo, base) {
        Ok(p) => p,
        Err(why) => return unknown(why, err),
    };
    let names = match change_names(&repo, &p.names_keys) {
        Ok(n) if n.is_empty() => return unknown(format!("the names table lists no name under {}", p.names_keys.join(" or ")), err),
        Ok(n) => n,
        Err(why) => return unknown(why, err),
    };
    let needles = match needles(&repo) {
        Ok(n) => n,
        Err(why) => return unknown(why, err),
    };
    let own = own_address(&repo);
    let needles: Vec<String> = needles.into_iter().filter(|n| *n != own).collect();
    let mut notes = Vec::new();
    let rows = allow_rows_at(&repo, base, tip, &p, |s| shown(s, &names, &needles), &mut notes);
    let lines = match added_lines_against(&repo, &p.unscanned_dirs, &[base, tip]) {
        Ok(l) => l,
        Err(why) => {
            let _ = err.write_all(&notes);
            return unknown(why, err);
        }
    };
    p.say_judge(&mut notes);
    let (refused, mut admitted_hits) = judge(&lines, &names, &needles, &rows, &p, &mut notes);
    let refused = less_own_names(&repo, &p, base, &needles, refused, &mut admitted_hits);
    if refused.is_empty() {
        let _ = err.write_all(&notes);
        for line in &admitted_hits {
            let _ = writeln!(err, "{line}");
        }
        return 0;
    }
    if let Some(why) = only_named(&repo, &p) {
        let _ = err.write_all(&notes);
        return say_named(why, &refused, &admitted_hits, err);
    }
    if let Some(word) = pass.as_deref().filter(|w| valid_pass(w)) {
        let mut unrecorded = 0;
        for f in &refused {
            match pass_record_line(&repo, word, &f.path, f.line, &f.kind) {
                Some((path, row)) => match append_record(&path, &row) {
                    Ok(()) => { let _ = writeln!(err, "{TAG} PASSED by {CHANGE_PASS_ENV}={word}, recorded in {}: {}:{} carries a {}", path.display(), f.path, f.line, f.kind); }
                    Err(why) => { let _ = writeln!(err, "{TAG} the pass was not recorded ({} {why}): {}", path.display(), f.said); unrecorded += 1; }
                },
                None => { let _ = writeln!(err, "{TAG} the pass was not recorded (the repository's common dir does not read): {}", f.said); unrecorded += 1; }
            }
        }
        for line in &admitted_hits {
            let _ = writeln!(err, "{line}");
        }
        let _ = err.write_all(&notes);
        return if unrecorded == 0 { 0 } else { 1 };
    }
    let _ = writeln!(err, "{TAG} the lines {base}..{tip} add name private things ({CHANGE_PASS_ENV}=<word> passes an unreadable range, or a finding it records):");
    for f in &refused {
        let _ = writeln!(err, "{}", f.said);
    }
    let _ = writeln!(err, "{TAG} write a stand-in ('a sibling project', 'the operator's host', 'a teammate', node-a, project-b); the name is never printed here so this refusal can be pasted anywhere");
    if !admitted_hits.is_empty() {
        let _ = writeln!(err, "{TAG} noted, not refused: {} line(s) admitted or own name:", admitted_hits.len());
        for line in &admitted_hits {
            let _ = writeln!(err, "{line}");
        }
    }
    let _ = err.write_all(&notes);
    1
}

/// What the repository's own git config says for `key`, None when it says nothing. A user-wide setting, `git -c` and GIT_CONFIG_*
/// are not its own; GIT_CONFIG, which turns `--local` into an error git gives every key, is dropped.
fn own_setting(repo: &Repo, key: &str) -> Result<Option<String>, String> {
    let said = repo.git_local(&["config", "--local", "--get", key]);
    match said.rc {
        Some(0) => Ok(Some(said.text().trim_end_matches('\n').to_owned())),
        Some(1) => Ok(None),
        _ => Err("the repository's git config cannot be read".to_owned()),
    }
}

/// Why this project's findings are named and not refused, None when they refuse. Only a project fleet's defaults judged can
/// be: one with a settings file of its own, at the commit judged or on any trunk, is judged by that file alone, and
/// no git config loosens it. Its own `fab.audience` decides (LOCAL names, any other word refuses; a user-wide or one-command
/// setting is not read), and without one a repository that has no remote is read by nobody else.
fn only_named(repo: &Repo, p: &ChangePolicy) -> Option<&'static str> {
    if !p.shipped || a_trunk_holds_policy(repo) {
        return None;
    }
    if let Some(declared) = own_setting(repo, AUDIENCE_KEY).ok()? {
        return declared.trim().eq_ignore_ascii_case("LOCAL").then_some("its fab.audience is LOCAL");
    }
    let remotes = repo.git(&["remote"]);
    (remotes.ok() && remotes.text().trim().is_empty()).then_some("this repository has no remote")
}

/// The findings of a project that is only named: how many and in which (masked) files. The commit goes on.
fn say_named(why: &str, found: &[Finding], admitted: &[String], err: &mut dyn Write) -> i32 {
    for line in admitted {
        let _ = writeln!(err, "{line}");
    }
    let files: BTreeSet<&str> = found.iter().map(|f| f.path.as_str()).collect();
    let _ = writeln!(err, "{TAG} named, not refused: {why}: {} in {}", found.len(), files.into_iter().collect::<Vec<_>>().join(", "));
    0
}

/// Whether any trunk here, the repository's own or a remote's of any name, holds a [`POLICY_FILE`]. Refs or a tree that do not
/// read count as holding one: git only warns of a ref it cannot read, so a warning is no answer either.
fn a_trunk_holds_policy(repo: &Repo) -> bool {
    let refs = repo.git(&["for-each-ref", "--format=%(objectname)", "refs/heads/main", "refs/heads/master",
        "refs/remotes/**/HEAD", "refs/remotes/**/main", "refs/remotes/**/master"]);
    let trunks: BTreeSet<String> = refs.text().lines().map(str::to_owned).collect();
    !refs.ok() || !refs.err_text().trim().is_empty() || trunks.iter().any(|trunk| holds_policy(repo, trunk) != Ok(false))
}

/// Whether the tree at `rev` holds a [`POLICY_FILE`].
fn holds_policy(repo: &Repo, rev: &str) -> Result<bool, String> {
    let listed = repo.git(&["ls-tree", "-z", "--full-tree", "--end-of-options", rev, POLICY_FILE]);
    if listed.ok() { Ok(!listed.out.is_empty()) } else { Err(format!("{rev} cannot be read for its {POLICY_FILE}")) }
}

/// The policy at `rev` (HEAD for a commit, the base for a range, so a lane's own edit to the policy is not what judges it).
/// A tree that holds no [`POLICY_FILE`] is judged by fleet's own: outside fleet no land door judges the commit later. One
/// that cannot be listed, or whose file does not read or lacks a key, stays an Err: a policy nobody read passes nothing.
fn policy_at(repo: &Repo, rev: &str) -> Result<ChangePolicy, String> {
    if !holds_policy(repo, rev)? {
        return parse_policy(SHIPPED_POLICY.as_bytes(), true);
    }
    parse_policy(&git::blob(repo, &format!("{rev}:{POLICY_FILE}")).ok_or_else(|| format!("{rev}'s {POLICY_FILE} cannot be read"))?, false)
}

fn parse_policy(raw: &[u8], shipped: bool) -> Result<ChangePolicy, String> {
    let doc: serde_json::Value = serde_json::from_slice(raw).map_err(|_| format!("{POLICY_FILE} does not parse"))?;
    let leak = doc.get("leak").ok_or_else(|| format!("{POLICY_FILE} names no leak section"))?;
    let strings = |v: Option<&serde_json::Value>| -> Vec<String> {
        v.and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default()
    };
    let names_keys = strings(leak.get("names_keys"));
    let allow_file = leak.get("allow_file").and_then(|v| v.as_str()).unwrap_or("").to_owned();
    if names_keys.is_empty() || allow_file.is_empty() {
        return Err(format!("{POLICY_FILE}'s leak section names no names_keys or allow_file"));
    }
    Ok(ChangePolicy { names_keys, allow_file, id_len: leak.get("id_len").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
        unscanned_dirs: strings(doc.get("unscanned_dirs")), shipped })
}

/// The rows that admit a name: the project's tracked ones, and those of the host file its own git config names.
struct AllowRows {
    tracked: Vec<serde_json::Value>,
    /// The tracked rows of the tree judged, which admit an address: the push reads its tip's, so a row may come with its line.
    judged: Vec<serde_json::Value>,
    host: Vec<serde_json::Value>,
    /// What an admission by a host row adds to its line: the (masked) file.
    by_host: String,
}

impl AllowRows {
    /// What the line of an admitted name ends in, None when no row admits it.
    fn admit(&self, path: &str, token: &str, id_len: usize) -> Option<&str> {
        if admitted(&self.tracked, "PRIVATE_NAME", path, token, id_len) { return Some(""); }
        admitted(&self.host, "PRIVATE_NAME", path, token, id_len).then_some(self.by_host.as_str())
    }
}

/// The allow rows a change or a range is judged with: {code, path, token|id, why} each, admitted by an id (the first `id_len`
/// hex of the sha256 of the lower-cased token) as export::land admits at the land. A malformed row admits nothing. The
/// tracked rows are `rev`'s, those for an address `tip`'s ("" is the index); a host file that cannot be used, or a row of it, is said here, through `mask`.
fn allow_rows_at(repo: &Repo, rev: &str, tip: &str, p: &ChangePolicy, mask: impl Fn(&str) -> String, err: &mut dyn Write) -> AllowRows {
    // fail-open-allow: an allow file that does not read (or is absent, as it may be) admits nothing, so every hit stays
    // refused: the default is the strict side, never a pass.
    let rows_of = |rev: &str| git::blob(repo, &format!("{rev}:{}", p.allow_file)).and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|doc| doc.get("rows").and_then(|r| r.as_array()).cloned()).unwrap_or_default();
    let mut rows = AllowRows { tracked: rows_of(rev), judged: rows_of(tip), host: Vec::new(), by_host: String::new() };
    let (file, read) = match own_setting(repo, HOST_ALLOW_KEY) {
        Ok(None) => return rows,
        Ok(Some(file)) => { let read = host_rows(repo, Path::new(&file)); (file, read) }
        Err(why) => (String::new(), Err(why)),
    };
    let at = show(mask(&file).as_bytes());
    match read {
        Ok(found) => {
            let all = found.len();
            rows.host = found.iter().filter_map(|row| host_row(row, p.id_len)).collect();
            rows.by_host = format!(" (by {at})");
            if rows.host.len() < all {
                let _ = writeln!(err, "{TAG} {} row(s) of {at} ({HOST_ALLOW_KEY}) admit nothing: each needs code PRIVATE_NAME, id (or token), path and why", all - rows.host.len());
            }
        }
        Err(why) => { let _ = writeln!(err, "{TAG} the allow file {at} ({HOST_ALLOW_KEY}) admits nothing: {why}"); }
    }
    rows
}

/// The rows of a host allow file, or why it cannot be used. A file in any work tree of the repository, a link's either end
/// included, is one a commit can publish.
fn host_rows(repo: &Repo, file: &Path) -> Result<Vec<serde_json::Value>, String> {
    if !file.is_absolute() {
        return Err("it is not an absolute path".to_owned());
    }
    let real = std::fs::canonicalize(file).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => "it is missing".to_owned(),
        _ => "it cannot be read".to_owned(),
    })?;
    let linked = file.parent().and_then(|dir| std::fs::canonicalize(dir).ok()).ok_or("it cannot be read")?;
    let listed = repo.git(&["worktree", "list", "--porcelain", "-z"]);
    if !listed.ok() {
        return Err("the repository's work trees cannot be listed".to_owned());
    }
    let text = listed.text();
    let trees = text.split('\0').filter_map(|l| l.strip_prefix("worktree ")).map(PathBuf::from).chain([repo.root.clone()]);
    for tree in trees {
        // A listed tree whose folder is gone holds no file.
        let Ok(tree) = std::fs::canonicalize(tree) else { continue };
        if real.starts_with(&tree) || linked.starts_with(&tree) {
            return Err("it is inside this repository's work tree, where a commit can publish it".to_owned());
        }
    }
    let raw = fleetd_infra::fs::read_regular(&real).map_err(|_| "it cannot be read")?;
    let doc: Option<serde_json::Value> = serde_json::from_slice(&raw).ok();
    doc.as_ref().and_then(|d| d.get("rows")?.as_array().cloned()).ok_or_else(|| "it is malformed: it is not {\"rows\": [...]}".to_owned())
}

/// A host row as [`admitted`] matches it, None when it admits nothing: the code exactly, a why, a path, and the name's id
/// (hex, `id_len` and at least 8 to 64 long). A token counts only where no id stands. No field is repaired: one with blanks
/// around it, or that is no text, is not it. A token's ASCII letters match in either case, any other only itself; a path is
/// the file, or a folder ending in '/', case and all. checks/pushed.go hostRow is the same rule; one table tests both.
fn host_row(row: &serde_json::Value, id_len: usize) -> Option<serde_json::Value> {
    let text = |k: &str| row.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let whole = |s: &str| !s.is_empty() && s == s.trim();
    let (code, path, id, token) = (text("code"), text("path"), text("id"), text("token"));
    if code != "PRIVATE_NAME" || !whole(path) || text("why").trim().is_empty() {
        return None;
    }
    if row.get("id").is_none() {
        return whole(token).then(|| serde_json::json!({"code": code, "path": path, "token": token}));
    }
    ((id_len.max(8)..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| serde_json::json!({"code": code, "path": path, "id": id}))
}

/// A pass word: the same rule for a finding as for an unreadable change, a word of ASCII letters, so it can never be the
/// name itself.
fn valid_pass(word: &str) -> bool {
    !word.is_empty() && word.chars().all(|c| c.is_ascii_alphabetic())
}

/// One refused hit the change made: the masked path, its line, the kind a refusal prints.
struct Finding {
    path: String,
    line: usize,
    /// The needle's number, 0 for a name.
    needle: usize,
    kind: String,
    said: String,
    /// The added line itself, never printed.
    text: String,
}

/// How long the commit's change rung may run before it says CANNOT TELL: measured 0.02-0.10 s on a one-file change of
/// this repository, and up to ~15 s on the land's own commit (the whole fleet tree, all 2,724 tracked files, every name
/// key and the needle file), so this is the cut for a stuck git (a lock, a cold disk), never a wait. A timeout is never a
/// pass: the commit goes on, and a project with a land door is judged there. A run that sets
/// `FAB_PRIVATE_NAME_CHANGE_TIME_S` (the land's own commit does) gets its bound, a whole number of seconds, capped at `CHANGE_TIMEOUT_MAX_S`.
pub const CHANGE_TIMEOUT_S: u64 = 25;
/// The cap on a caller's `FAB_PRIVATE_NAME_CHANGE_TIME_S`: minutes of a stuck git is the most a commit waits.
pub const CHANGE_TIMEOUT_MAX_S: u64 = 300;

#[cfg(test)]
mod tests {
    use super::*;

    fn n(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn spans_match_words_and_hyphen_pairs_only() {
        let names = n(&["zorbl", "quux-frob"]);
        assert_eq!(spans_in("a Zorbl b", &names), vec![(2, 7, "zorbl".to_owned())]);
        assert!(spans_in("zorblet", &names).is_empty(), "a word inside a longer word is no hit");
        assert_eq!(spans_in("the quux_frob x", &names), vec![(4, 13, "quux-frob".to_owned())]);
        assert!(spans_in("quux  frob", &names).is_empty());
    }

    #[test]
    fn an_admission_names_its_entry_by_number_and_id() {
        let names = n(&["zorbl", "quux"]);
        let id = admit_id(2, &names, 8).unwrap();
        let ok = parse_admission(&format!("# why\n2 {id} our own build host\n"), &names, 8).unwrap();
        assert_eq!(ok.get(&2).map(|r| r.0), Some(2));
        assert!(parse_admission(&format!("1 {id} wrong entry\n"), &names, 8).unwrap_err().contains("it is entry 2's now"));
        assert!(parse_admission("2 zorbl spelled\n", &names, 8).unwrap_err().contains("spells list entry 1"));
        assert!(parse_admission(&format!("2 {id} x\n"), &names, 8).unwrap_err().contains("with no reason"));
        assert_eq!(shape("see ~/zorbl/x", 6, 11, &names), "path");
        assert_eq!(shape("MY_zorbl = 1", 3, 8, &names), "identifier");
        assert_eq!(shape("@zorbl hi", 1, 6, &names), "seat handle");
    }

    /// The scan is still nothing, and it says so by cause.
    #[test]
    fn an_unread_list_says_so_by_cause_and_an_empty_one_differently() {
        let (root, mut repo) = scratch("unread", &[], &[("a.md", "text\n")]);
        let list = root.join("local-names.json");
        repo.env.push(("FAB_PRIVATE_NAMES_FILE".into(), list.to_string_lossy().into_owned()));
        let ask = |repo: &Repo| {
            let mut err = Vec::new();
            let rc = refuse(repo, "WORLD", None, ADMIT_ID_LEN, &mut err);
            (rc, String::from_utf8(err).unwrap())
        };
        let (rc, said) = ask(&repo);
        assert!(rc == 0 && said.contains("WARNING: this host's local-names file lists no private names"), "{rc} {said}");
        std::fs::remove_file(&list).unwrap();
        let (rc, said) = ask(&repo);
        assert!(rc == 0 && said.contains("UNREAD: this host's private names are absent: no file at") && said.contains("NOT checked"), "{rc} {said}");
        std::fs::write(&list, "[]").unwrap();
        assert!(ask(&repo).1.contains("UNREAD: this host's private names are unreadable"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A scratch repository: the policy, an allow file, one commit, and `files` staged on top of it (what a commit
    /// would add).
    fn scratch(tag: &str, names: &[&str], files: &[(&str, &str)]) -> (std::path::PathBuf, Repo) {
        let root = std::env::temp_dir().join(format!("pn-{tag}-{}-{}", std::process::id(), std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let repo = Repo::at(&root);
        let run = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.name", "fixture"]);
        run(&["config", "user.email", "fixture@example.invalid"]);
        let names_file = root.join("local-names.json");
        std::fs::write(&names_file, serde_json::json!({"private-names": names}).to_string()).unwrap();
        let needles = root.join("needles.txt");
        std::fs::write(&needles, "").unwrap();
        // A settings file's own text carries the names table's keys, so this fixture names no entry in it.
        let policy = serde_json::json!({"leak": {"names_keys": ["names"], "allow_file": "checks/leak-allow.json", "id_len": 8}});
        for (path, text) in [("checks/settings.json".to_owned(), policy.to_string()), ("checks/leak-allow.json".to_owned(), r#"{"rows": []}"#.to_owned())] {
            let full = root.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, text).unwrap();
        }
        run(&["add", "-A"]);
        run(&["commit", "-qm", "one"]);
        for (path, text) in files {
            let full = root.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, text).unwrap();
        }
        run(&["add", "-A"]);
        let mut repo = repo;
        repo.env.push(("FAB_PRIVATE_NAMES_FILE".into(), names_file.to_string_lossy().into_owned()));
        repo.env.push(("FAB_PRIVATE_NEEDLES".into(), needles.to_string_lossy().into_owned()));
        repo.env.push(("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()));
        repo.env.push(("GIT_CONFIG_NOSYSTEM".into(), "1".into()));
        (root, repo)
    }

    fn run_change(repo: &Repo, extra: &[&str]) -> (i32, String) {
        let mut argv = vec!["--change".to_owned()];
        argv.extend(extra.iter().map(|s| (*s).to_owned()));
        let mut err: Vec<u8> = Vec::new();
        let rc = main(&argv, repo, &mut err);
        (rc, String::from_utf8(err).unwrap())
    }

    fn run_range(repo: &Repo, base: &str, tip: &str, extra: &[&str]) -> (i32, String) {
        let mut argv = vec!["--range".to_owned(), base.to_owned(), tip.to_owned()];
        argv.extend(extra.iter().map(|s| (*s).to_owned()));
        let mut err: Vec<u8> = Vec::new();
        let rc = main(&argv, repo, &mut err);
        (rc, String::from_utf8(err).unwrap())
    }

    #[test]
    fn the_range_rung_names_a_planted_name_at_its_commit_and_never_prints_it() {
        let name = "zorbl".to_owned() + "ex";
        let (root, repo) = scratch("range", &[&name], &[]);
        let base = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "fn a() {}\n// the host zorblex builds\n").unwrap();
        assert!(repo.git(&["add", "-A"]).ok());
        assert!(repo.git(&["commit", "-qm", "two"]).ok());
        let tip = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        let (rc, said) = run_range(&repo, &base, &tip, &[]);
        assert_eq!(rc, 1, "{said}");
        assert!(said.contains("src/a.rs:2 carries a private name"), "{said}");
        assert!(!said.contains(&name), "the refusal never prints the name: {said}");
        // The same range with the line unwritten is clean and silent.
        assert!(repo.git(&["reset", "-q", "--hard", &base]).ok());
        let (rc, said) = run_range(&repo, &base, &base, &[]);
        assert_eq!((rc, said.as_str()), (0, ""), "an empty range is clean: {said}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A name planted after BASE and removed again is not in the range: the rung reads the diff, not the tip's tree.
    #[test]
    fn the_range_rung_reads_only_the_lines_the_range_adds() {
        let name = "zorbl".to_owned() + "ex";
        let (root, repo) = scratch("rangemid", &[&name], &[]);
        let base = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        std::fs::write(root.join("note.md"), format!("the host {name} builds\n")).unwrap();
        assert!(repo.git(&["add", "-A"]).ok());
        assert!(repo.git(&["commit", "-qm", "two"]).ok());
        let tip = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        assert!(repo.git(&["reset", "-q", "--hard", &base]).ok());
        let (rc, said) = run_range(&repo, &base, &tip, &[]);
        assert_eq!(rc, 1, "{said}");
        assert!(said.contains("note.md:1") && !said.contains(&name), "{said}");
        // BASE already carrying the line: the range adds nothing, so nothing refuses.
        assert!(repo.git(&["reset", "-q", "--hard", &tip]).ok());
        let (rc, said) = run_range(&repo, &tip, &tip, &[]);
        assert_eq!((rc, said.as_str()), (0, ""), "{said}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The export's measure counts any number of a name's words; this rung reads the same measure, so a two-word name is
    /// a hit here too, written with any one separator (this rung's own spans know only '-').
    #[test]
    fn a_multi_word_name_the_land_counts_is_a_hit_here() {
        for (tag, sep) in [("dash", "-"), ("dot", "."), ("under", "_")] {
            let name = format!("zorbl{sep}ex");
            let (root, repo) = scratch(tag, &[&name], &[("src/a.rs", "// the host zorbl_ex builds\n")]);
            let (rc, said) = run_change(&repo, &[]);
            assert_eq!(rc, 1, "{name}: the land's own measure counts a multi-word name: {said}");
            assert!(said.contains("src/a.rs:1") && !said.contains(&name), "{said}");
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn the_change_rung_names_file_line_and_kind_but_never_the_name() {
        let name = "zorbl".to_owned() + "ex";
        let (root, repo) = scratch("hit", &[&name], &[("src/a.rs", "fn a() {}\n// the host zorblex builds\n")]);
        let (rc, said) = run_change(&repo, &[]);
        assert_eq!(rc, 1, "{said}");
        assert!(said.contains("src/a.rs:2") && said.contains("private name"), "{said}");
        assert!(!said.contains(&name), "the refusal never prints the name: {said}");
        // The same line unwritten: the staged change is clean.
        std::fs::write(repo.root.join("src/a.rs"), "fn a() {}\n").unwrap();
        assert!(repo.git(&["add", "src/a.rs"]).ok());
        assert_eq!(run_change(&repo, &[]), (0, String::new()));
        let _ = std::fs::remove_dir_all(root);
    }

    fn merging(tag: &str, lane: &str) -> (std::path::PathBuf, Repo) {
        let name = "zorbl".to_owned() + "ex";
        let base = "fn a() {}\n\n\n\n\nfn b() {}\n";
        let (root, repo) = scratch(tag, &[&name], &[("src/a.rs", base)]);
        let run = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        run(&["commit", "-qm", "two"]);
        run(&["branch", "lane"]);
        std::fs::write(root.join("src/a.rs"), format!("// the host {name} builds\n{base}")).unwrap();
        run(&["commit", "-qam", "main's own line"]);
        run(&["update-ref", "refs/remotes/origin/main", "main"]);
        run(&["switch", "-q", "lane"]);
        std::fs::write(root.join("b.md"), "lane\n").unwrap();
        run(&["add", "b.md"]);
        run(&["commit", "-qm", "three"]);
        run(&["merge", "-q", "--no-commit", "main"]);
        let merged = std::fs::read_to_string(root.join("src/a.rs")).unwrap();
        std::fs::write(root.join("src/a.rs"), format!("{merged}{lane}")).unwrap();
        run(&["add", "src/a.rs"]);
        (root, repo)
    }

    #[test]
    fn a_line_main_already_has_is_not_brought_in_by_its_merge() {
        let (root, repo) = merging("main-line", "// the lane's own word\n");
        let (rc, said) = run_change(&repo, &[]);
        assert_eq!((rc, said.as_str()), (0, ""));
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: secret: a private name written while main is merged in must still be refused.
    #[test]
    fn a_new_line_in_a_merge_of_main_is_still_refused() {
        let (root, repo) = merging("new-line", &format!("// ask {} first\n", "zorbl".to_owned() + "ex"));
        let (rc, said) = run_change(&repo, &[]);
        assert_eq!(rc, 1, "{said}");
        assert_eq!(said.matches("REFUSED:").count(), 1, "main's own line is not in the refusal: {said}");
        assert!(said.contains("src/a.rs:8 carries a private name"), "{said}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn every_added_line_is_read_under_its_own_path_by_both_scans() {
        let name = "zorbl".to_owned() + "ex";
        for header in ["/dev/null", "b/elsewhere.rs"] {
            let text = format!("one\n{} {header}\nthe host {name} builds\n", "+".repeat(2));
            let (root, repo) = scratch("hunk", &[&name], &[("src/a.rs", &text)]);
            let (rc, said) = run_change(&repo, &[]);
            assert_eq!(rc, 1, "{header}: {said}");
            assert!(said.contains("src/a.rs:3 ") && !said.contains(&name), "{header}: {said}");
            assert!(repo.git(&["commit", "-qm", "two"]).ok());
            let global = root.join("lists");
            std::fs::create_dir_all(&global).unwrap();
            std::fs::copy(root.join("local-names.json"), global.join("local-names.json")).unwrap();
            std::fs::write(global.join("private-needles.txt"), "").unwrap();
            let lists = crate::land::pushhook::export::ExportLists::load(&global, None);
            let found = crate::land::pushhook::export::scan_lines(&root, Some("HEAD~1"), "HEAD", &lists, Default::default()).unwrap();
            assert!(found.iter().any(|f| f.starts_with("PRIVATE_NAME: src/a.rs:3 ")), "{header}: {found:?}");
            let _ = std::fs::remove_dir_all(root);
        }
    }

    /// No settings file: fleet's shipped defaults judge, and the rung says so. A file that is there and does not say
    /// what it must is still UNKNOWN. The name sits under the last key those defaults list, so they are what found it.
    #[test]
    fn a_project_without_settings_is_judged_by_fleets_defaults_and_a_broken_file_is_still_unknown() {
        let name = "zorbl".to_owned() + "ex";
        let (root, repo) = scratch("nosettings", &[], &[]);
        let shipped: serde_json::Value = serde_json::from_str(SHIPPED_POLICY).unwrap();
        let key = shipped["leak"]["names_keys"].as_array().unwrap().last().unwrap().as_str().unwrap();
        std::fs::write(root.join("local-names.json"), serde_json::json!({key: [&name]}).to_string()).unwrap();
        let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        let stage = |path: &str, text: &str| {
            std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            std::fs::write(root.join(path), text).unwrap();
            git(&["add", path]);
        };
        let says = "judged by fleet's defaults, this project has none";
        git(&["rm", "-q", "-r", "checks"]);
        git(&["commit", "-qm", "no settings"]);
        let base = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        stage("src/a.rs", "fn a() {}\n");
        let (rc, said) = run_change(&repo, &[]);
        assert!(rc == 0 && said.contains(says), "a clean change passes: {rc} {said}");
        stage("src/a.rs", &format!("fn a() {{}}\n// the host {name} builds\n"));
        // Who can read it decides: no remote, or a declared LOCAL, and the finding is named and the commit goes on.
        let named = |(rc, said): (i32, String), why: &str| assert!(rc == 0 && said.contains(&format!("named, not refused: {why}: 1 in src/a.rs"))
            && !said.contains(&name), "{rc} {said}");
        named(run_change(&repo, &[]), "this repository has no remote");
        git(&["config", "fab.audience", "WORLD"]);
        assert_eq!(run_change(&repo, &[]).0, 1, "a declared WORLD refuses with no remote");
        git(&["remote", "add", "origin", "https://example.invalid/x.git"]);
        git(&["config", "fab.audience", "LOCAL"]);
        named(run_change(&repo, &[]), "its fab.audience is LOCAL");
        git(&["config", "--unset", "fab.audience"]);
        let (rc, said) = run_change(&repo, &[]);
        assert!(rc == 1 && said.contains("src/a.rs:2 carries a private name") && said.contains(says) && !said.contains(&name), "{rc} {said}");
        git(&["commit", "-qm", "planted"]);
        let tip = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        let (rc, said) = run_range(&repo, &base, &tip, &[]);
        assert!(rc == 1 && said.contains("src/a.rs:2") && said.contains(says) && !said.contains(&name), "{rc} {said}");
        // The first commit of all has no HEAD: every line it stages is its own.
        git(&["checkout", "-q", "--orphan", "first"]);
        let (rc, said) = run_change(&repo, &[]);
        assert!(rc == 1 && said.contains("src/a.rs:2 carries a private name") && said.contains(says) && !said.contains(&name), "{rc} {said}");
        // From here both ways out are open, and a project with a settings file of its own takes neither.
        git(&["config", "fab.audience", "LOCAL"]);
        git(&["remote", "remove", "origin"]);
        for (broken, why) in [("{", "does not parse"), ("{}", "names no leak section"), (r#"{"leak": {"id_len": 12}}"#, "names no names_keys or allow_file")] {
            stage("checks/settings.json", broken);
            git(&["commit", "-qm", "broken settings"]);
            let (rc, said) = run_change(&repo, &[]);
            assert!(rc == 2 && said.contains(why) && !said.contains(says), "{broken}: {rc} {said}");
        }
        stage("checks/settings.json", &serde_json::json!({"leak": {"names_keys": [key], "allow_file": "checks/leak-allow.json"}}).to_string());
        git(&["commit", "-qm", "its own settings"]);
        let base = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        let refuses = |(rc, said): (i32, String), at: &str| assert!(rc == 1 && said.contains(&format!("REFUSED: [fab private-name] {at} carries a private name"))
            && !said.contains("named, not refused") && !said.contains(&name), "{rc} {said}");
        stage("src/b.rs", &format!("// {name}\n"));
        refuses(run_change(&repo, &[]), "src/b.rs:1");
        git(&["commit", "-qm", "planted again"]);
        let tip = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        refuses(run_range(&repo, &base, &tip, &[]), "src/b.rs:1");
        // Nor does a branch that took the file out while a trunk holds it, whatever the remote is called and with none at all.
        git(&["update-ref", "refs/remotes/origin/main", &base]);
        git(&["remote", "add", "origin", "https://example.invalid/x.git"]);
        git(&["rm", "-q", "checks/settings.json"]);
        git(&["commit", "-qm", "settings gone on the branch"]);
        stage("src/c.rs", &format!("// {name}\n"));
        refuses(run_change(&repo, &[]), "src/c.rs:1");
        git(&["remote", "rename", "origin", "upstream"]);
        refuses(run_change(&repo, &[]), "src/c.rs:1");
        git(&["remote", "remove", "upstream"]);
        for trunk in ["refs/heads/main", "refs/heads/master"] {
            git(&["update-ref", trunk, &base]);
            refuses(run_change(&repo, &[]), "src/c.rs:1");
            git(&["update-ref", "-d", trunk]);
        }
        // A trunk that does not read counts as one that holds the file; with no trunk at all the project has none.
        let broken = root.join(".git/refs/heads/master");
        std::fs::write(&broken, "junk\n").unwrap();
        refuses(run_change(&repo, &[]), "src/c.rs:1");
        std::fs::remove_file(&broken).unwrap();
        assert!(run_change(&repo, &[]).1.contains("named, not refused: its fab.audience is LOCAL"));
        let _ = std::fs::remove_dir_all(root);
    }

    // danger: refusal: a project's own name is no needle in it, and stays one where the world reads, as a neighbour's does everywhere.
    #[test]
    fn a_repositorys_own_names_are_no_needles_in_it() {
        let table: serde_json::Value = serde_json::from_str(include_str!("../../tests/fixtures/commitguard/scan-lines.json")).unwrap();
        let table = &table["own_names"];
        let mut wrong = Vec::new();
        for state in table["states"].as_array().unwrap() {
            let (root, mut repo) = scratch("own", &["quokkazzz"], &[]);
            let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
            let head = || repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
            git(&["rm", "-q", "--cached", "local-names.json", "needles.txt"]);
            std::fs::write(root.join(".git/info/exclude"), "/local-names.json\n/needles.txt\n/home/\n").unwrap();
            if state["settings"] == true {
                git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
            }
            git(&["rm", "-q", "-r", "checks"]);
            let mut files = table["files"].as_object().unwrap().clone();
            files.extend(state["files"].as_object().cloned().unwrap_or_default());
            for (path, text) in files.iter().filter_map(|(path, text)| Some((path, text.as_str()?))) {
                std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
                std::fs::write(root.join(path), text).unwrap();
            }
            git(&["add", "-A"]);
            git(&["commit", "-qm", "two"]);
            git(&["remote", "add", "origin", table["origin"].as_str().unwrap()]);
            if let Some(audience) = state["audience"].as_str() {
                git(&["config", "fab.audience", audience]);
            }
            let needles: Vec<&str> = table["needles"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
            std::fs::write(root.join("needles.txt"), needles.join("\n")).unwrap();
            let global = root.join("home/_global");
            std::fs::create_dir_all(&global).unwrap();
            let store = repo.dirs().unwrap().1;
            std::fs::write(global.join("registry.json"), serde_json::json!({"projects": {"zorblnear": {"path": "/nowhere"},
                (table["registry"].as_str().unwrap()): {"path": store.parent().unwrap()}}}).to_string()).unwrap();
            let public: Vec<&str> = state["public"].as_str().into_iter().collect();
            std::fs::write(global.join("settings.json"), serde_json::json!({"judge.public_repos": public}).to_string()).unwrap();
            let base = head();
            for key in ["FLEET_HOME", "FAB_HOME"] {
                repo.env.push((key.into(), root.join("home").to_string_lossy().into_owned()));
            }
            for case in table["lines"].as_array().unwrap() {
                std::fs::write(root.join("a.ts"), format!("{}\n", case["line"].as_str().unwrap())).unwrap();
                assert!(repo.git(&["add", "a.ts"]).ok());
                let free = case["own"].is_string() && state["frees"].as_array().unwrap().contains(&case["own"]);
                let at_commit = run_change(&repo, &[]);
                assert!(repo.git(&["commit", "-qm", "case"]).ok());
                let tip = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
                for (rc, said) in [at_commit, run_range(&repo, &base, &tip, &[])] {
                    let label_ok = if free {
                        said.contains("own name (") && !said.contains("not own name (")
                    } else {
                        said.contains("not own name (")
                    };
                    if rc != i32::from(!free) || said.contains("carries a private needle") == free || !label_ok || said.contains("zorbl") {
                        wrong.push(format!("{}, {}: exit {rc}, said: {said}", state["what"], case["what"]));
                    }
                }
                assert!(repo.git(&["reset", "-q", "--hard", &base]).ok());
            }
            clear(&root);
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_planted_needle_refuses_and_the_pass_word_is_recorded() {
        let name = "zorbl".to_owned() + "ex";
        let (root, repo) = scratch("needle", &[&name], &[("README", "one\ntwo zorblex\n")]);
        let (rc, said) = run_change(&repo, &[]);
        assert_eq!(rc, 1, "{said}");
        assert!(said.contains("README:2") && !said.contains(&name), "{said}");
        // An unreadable change (a broken policy) is UNKNOWN, and the pass word says so on stderr rather than passing silently.
        std::fs::write(repo.root.join("checks/settings.json"), "{").unwrap();
        assert!(repo.git(&["add", "-A"]).ok());
        assert!(repo.git(&["commit", "-qm", "broken policy"]).ok());
        let (rc, said) = run_change(&repo, &[]);
        assert_eq!(rc, 2, "{said}");
        let (rc, said) = run_change(&repo, &["--pass", "substrate"]);
        assert_eq!(rc, 0, "{said}");
        assert!(said.contains("PASSED by FAB_PRIVATE_NAME_CHANGE_PASS=substrate"), "{said}");
        let (rc, said) = run_change(&repo, &["--pass", "notaword!"]);
        assert_eq!(rc, 2, "{said}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// A confirmed finding is passed only by a named word, and the pass is recorded (who, the word, the masked path:line,
    /// the kind, HEAD), never the name; without the word it still refuses.
    #[test]
    fn a_confirmed_finding_passes_with_the_word_and_the_pass_is_recorded() {
        let name = "zorbl".to_owned() + "ex";
        let (root, mut repo) = scratch("passhit", &[&name], &[("src/a.rs", "fn a() {}\n// the host zorblex builds\n")]);
        // No word: refused, as before.
        let (rc, said) = run_change(&repo, &[]);
        assert_eq!(rc, 1, "{said}");
        assert!(!repo.root.join(".git").join(PASS_RECORD).exists(), "a refusal records nothing");
        // A word that is no word of letters passes nothing.
        let (rc, said) = run_change(&repo, &["--pass", "notaword!"]);
        assert_eq!(rc, 1, "{said}");
        // The word: passed, and the record says which path, line, kind, word, identity and HEAD.
        let (rc, said) = run_change(&repo, &["--pass", "substrate"]);
        assert_eq!(rc, 0, "{said}");
        assert!(said.contains("PASSED by FAB_PRIVATE_NAME_CHANGE_PASS=substrate") && said.contains("src/a.rs:2") && !said.contains(&name), "{said}");
        let record = repo.root.join(".git").join(PASS_RECORD);
        let text = std::fs::read_to_string(&record).unwrap_or_default();
        let rows: Vec<serde_json::Value> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        assert_eq!(rows.len(), 1, "one recorded row: {text}");
        let row = &rows[0];
        let field = |k: &str| row.get(k).and_then(|v| v.as_str()).unwrap_or("");
        let head = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        assert_eq!(field("word"), "substrate");
        assert_eq!(field("path"), "src/a.rs");
        assert_eq!(row.get("line").and_then(|v| v.as_u64()), Some(2));
        assert!(field("kind").starts_with("private name"), "{text}");
        assert!(field("who").contains("fixture") && field("at").ends_with('Z') && field("head") == head, "{text}");
        assert!(!text.contains(&name), "the record never prints the name: {text}");
        // A second pass appends, and the environment word passes too (the hook's own route).
        repo.env.push((CHANGE_PASS_ENV.into(), "substrate".into()));
        let (rc, said) = run_change(&repo, &[]);
        assert_eq!(rc, 0, "{said}");
        let text = std::fs::read_to_string(&record).unwrap_or_default();
        assert_eq!(text.lines().count(), 2, "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_admitted_name_goes_on_and_says_so() {
        let name = "zorbl".to_owned() + "ex";
        let id = fleetd_infra::crypto::sha256_hex(name.to_lowercase().as_bytes())[..8].to_owned();
        let allow = serde_json::json!({"rows": [{"code": "PRIVATE_NAME", "id": id, "path": "README"}]}).to_string();
        let (root, repo) = scratch("admit", &[&name], &[("README", "one zorblex\n")]);
        // The admission is read at HEAD, as the land reads it: commit it alone, then stage the line it admits.
        assert!(repo.git(&["reset", "-q"]).ok());
        std::fs::write(root.join("checks/leak-allow.json"), allow).unwrap();
        assert!(repo.git(&["add", "checks/leak-allow.json"]).ok());
        assert!(repo.git(&["commit", "-qm", "admission"]).ok());
        assert!(repo.git(&["add", "README"]).ok());
        let (rc, said) = run_change(&repo, &[]);
        assert_eq!(rc, 0, "{said}");
        // The line itself is the doubly prefixed one the rung's own messages make; the hit after it is the one said admitted.
        let why = format!("rc {rc}: {said:?}");
        assert!(said.contains("admitted, not refused:") && said.contains("README:1 carries a private name") && !said.contains(&name), "{why}");
        let _ = std::fs::remove_dir_all(root);
    }

    /// The host file's fixture: a published project with no settings file, `text` staged as notes/a.md, and a folder outside
    /// the work tree for the allow file.
    fn host_scratch(tag: &str, text: &str) -> (std::path::PathBuf, std::path::PathBuf, Repo) {
        let (root, repo) = scratch(tag, &["zorblex"], &[]);
        let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        git(&["rm", "-q", "-r", "checks"]);
        git(&["commit", "-qm", "no settings"]);
        git(&["config", "fab.audience", "WORLD"]);
        std::fs::create_dir_all(root.join("notes")).unwrap();
        std::fs::write(root.join("notes/a.md"), text).unwrap();
        git(&["add", "notes/a.md"]);
        let host = root.with_extension("host");
        std::fs::create_dir_all(&host).unwrap();
        (root, host.join("allow.json"), repo)
    }

    fn host_row(why: &str) -> serde_json::Value {
        let id = fleetd_infra::crypto::sha256_hex(b"zorblex")[..12].to_owned();
        serde_json::json!({"code": "PRIVATE_NAME", "id": id, "path": "notes/", "why": why})
    }

    fn put_rows(file: &Path, rows: &[serde_json::Value]) {
        std::fs::write(file, serde_json::json!({"rows": rows}).to_string()).unwrap();
    }

    fn name_host_file(repo: &Repo, file: &Path) {
        assert!(repo.git(&["config", "--local", "fab.privateNamesAllow", &file.to_string_lossy()]).ok());
    }

    fn clear(root: &Path) {
        let _ = std::fs::remove_dir_all(root.with_extension("host"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// The row comes from the host's file its own git config names, for a commit and for a range, and is said.
    #[test]
    fn a_host_allow_file_admits_a_name_and_says_which_file_did() {
        let (root, file, repo) = host_scratch("hostok", "about zorblex\n");
        let base = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        put_rows(&file, &[host_row("the project's public subject")]);
        assert_eq!(run_change(&repo, &[]).0, 1, "a file no config names admits nothing");
        name_host_file(&repo, &file);
        let admitted = |(rc, said): (i32, String)| {
            assert!(rc == 0 && said.contains("admitted, not refused:") && said.contains("notes/a.md:1 carries a private name"), "{rc} {said}");
            assert!(said.contains(&*file.to_string_lossy()) && !said.contains("zorblex"), "{said}");
        };
        admitted(run_change(&repo, &[]));
        // A row that does not say why admits nothing, and neither does one for another path; the scan stays whole.
        let mut elsewhere = host_row("another folder");
        elsewhere["path"] = "docs/".into();
        for row in [host_row(" "), elsewhere] {
            put_rows(&file, &[row]);
            let (rc, said) = run_change(&repo, &[]);
            assert!(rc == 1 && said.contains("REFUSED:") && !said.contains("zorblex"), "{rc} {said}");
        }
        put_rows(&file, &[host_row("the project's public subject")]);
        assert!(repo.git(&["commit", "-qm", "two"]).ok());
        let tip = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        admitted(run_range(&repo, &base, &tip, &[]));
        clear(&root);
    }

    /// One table for the two readers of a host row: TestPushedReadsTheHostsAllowFile (checks/pushed_test.go) reads it too. A
    /// `broken` row is said to admit nothing; one that is neither admitted nor broken is for another name or path.
    #[test]
    fn a_host_row_admits_what_the_shared_table_says() {
        let table: serde_json::Value = serde_json::from_str(include_str!("../../tests/fixtures/commitguard/host-allow-rows.json")).unwrap();
        let name = table["name"].as_str().unwrap();
        let (root, file, repo) = host_scratch("hosttable", &format!("about {name}\n"));
        std::fs::write(root.join("local-names.json"), serde_json::json!({"private-names": [name]}).to_string()).unwrap();
        name_host_file(&repo, &file);
        let mut wrong = Vec::new();
        for case in table["rows"].as_array().unwrap() {
            put_rows(&file, &[case["row"].clone()]);
            let (rc, said) = run_change(&repo, &[]);
            assert!(rc == i32::from(!said.contains("admitted, not refused")) && !said.contains(name), "{}: {rc} {said}", case["what"]);
            if (rc == 0) != case["admit"].as_bool().unwrap() || case["broken"].as_bool().unwrap() != said.contains("1 row(s) of") {
                wrong.push(format!("{case}: exit {rc}, said: {said}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        clear(&root);
    }

    /// The commit and the push judge a line alike: TestPushedJudgesALineAsTheSharedTableSays (checks/pushed_test.go) reads this
    /// table too. A needle refuses at both; an address is refused at the push and said here.
    #[test]
    fn the_commit_judges_a_line_as_the_shared_table_says() {
        let text = include_str!("../../tests/fixtures/commitguard/scan-lines.json").replace("{at}", "@");
        let table: serde_json::Value = serde_json::from_str(&text).unwrap();
        let (root, mut repo) = scratch("lines", &["quokkazzz"], &[]);
        let git = |repo: &Repo, args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        // Stand-ins for the host's files, out of the tree this test stages.
        git(&repo, &["rm", "-q", "--cached", "local-names.json", "needles.txt"]);
        std::fs::write(root.join(".git/info/exclude"), "/local-names.json\n/needles.txt\n").unwrap();
        std::fs::write(root.join("checks/leak-allow.json"), table["allow"].to_string()).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "two"]);
        let needles: Vec<&str> = table["needles"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
        std::fs::write(root.join("needles.txt"), needles.join("\n")).unwrap();
        repo.env.push(("GIT_AUTHOR_EMAIL".into(), table["own"].as_str().unwrap().into()));
        let mut wrong = Vec::new();
        for case in table["lines"].as_array().unwrap() {
            let file = root.join(case["path"].as_str().unwrap_or("notes/a.md"));
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, format!("{}\n", case["line"].as_str().unwrap())).unwrap();
            git(&repo, &["add", "-A"]);
            let (rc, said) = run_change(&repo, &[]);
            let (needle, address) = (case["needle"].as_bool().unwrap(), case["address"].as_bool().unwrap());
            if rc != i32::from(needle) || said.contains("carries a private needle") != needle || said.contains("e-mail address") != address
                || said.to_lowercase().contains("frob@") {
                wrong.push(format!("{}: exit {rc}, said: {said}", case["what"]));
            }
            git(&repo, &["reset", "-q", "--hard"]);
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        clear(&root);
    }

    #[test]
    fn a_host_allow_file_that_is_missing_or_malformed_admits_nothing_and_is_said() {
        let (root, file, repo) = host_scratch("hostbad", "about zorblex\n");
        let refused = |why: &str| {
            let (rc, said) = run_change(&repo, &[]);
            assert!(rc == 1 && said.contains("admits nothing") && said.contains(why) && !said.contains("zorblex"), "{why}: {rc} {said}");
        };
        name_host_file(&repo, &file);
        refused("missing");
        for broken in ["{", "[]", r#"{"rows": 1}"#] {
            std::fs::write(&file, broken).unwrap();
            refused("malformed");
        }
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        refused("cannot be read");
        name_host_file(&repo, Path::new("allow.json"));
        refused("absolute");
        clear(&root);
    }

    /// A row file any work tree of the repository holds is one a commit can carry out, a link's either end included.
    #[test]
    fn a_host_allow_file_inside_a_work_tree_admits_nothing() {
        let (root, file, repo) = host_scratch("hostin", "about zorblex\n");
        let side = file.with_file_name("side");
        assert!(repo.git(&["worktree", "add", "-q", "--detach", &side.to_string_lossy()]).ok());
        put_rows(&file, &[host_row("the project's public subject")]);
        let (inside, link_in, link_out) = (root.join("allow.json"), root.join("link.json"), file.with_file_name("link.json"));
        for at in [&inside, &side.join("allow.json"), &root.join(".git/allow.json")] {
            put_rows(at, &[host_row("the project's public subject")]);
        }
        std::os::unix::fs::symlink(&file, &link_in).unwrap();
        std::os::unix::fs::symlink(&inside, &link_out).unwrap();
        for at in [inside, side.join("allow.json"), root.join(".git/allow.json"), link_in, link_out] {
            name_host_file(&repo, &at);
            let (rc, said) = run_change(&repo, &[]);
            assert!(rc == 1 && said.contains("inside this repository") && !said.contains("zorblex"), "{}: {rc} {said}", at.display());
        }
        clear(&root);
    }

    #[test]
    fn a_host_allow_file_never_admits_a_needle() {
        let (root, file, repo) = host_scratch("hostneedle", "about zorblex\nmail frob@example.invalid\n");
        std::fs::write(root.join("needles.txt"), "frob@example.invalid\n").unwrap();
        let needle = serde_json::json!({"code": "PRIVATE_NAME", "token": "frob@example.invalid", "path": "notes/a.md", "why": "try it"});
        put_rows(&file, &[host_row("the project's public subject"), needle]);
        name_host_file(&repo, &file);
        let (rc, said) = run_change(&repo, &[]);
        assert!(rc == 1 && said.contains("notes/a.md:2 carries a private needle"), "{rc} {said}");
        assert!(said.contains("admitted, not refused: [fab private-name] notes/a.md:1") && !said.contains("REFUSED: [fab private-name] notes/a.md:1"), "{said}");
        assert!(!said.contains("frob@"), "{said}");
        clear(&root);
    }

    /// One command cannot bring its own allow file: `git -c` (GIT_CONFIG_PARAMETERS to a hook), GIT_CONFIG_COUNT, GIT_CONFIG
    /// and a user-wide config are not the repository's own.
    #[test]
    fn only_the_repositorys_own_config_names_a_host_allow_file() {
        let (root, file, repo) = host_scratch("hostc", "about zorblex\n");
        put_rows(&file, &[host_row("the project's public subject")]);
        let (at, conf) = (file.to_string_lossy().into_owned(), file.with_file_name("conf").to_string_lossy().into_owned());
        std::fs::write(&conf, format!("[fab]\n\tprivateNamesAllow = {at}\n")).unwrap();
        let ways: [&[(&str, &str)]; 4] = [
            &[("GIT_CONFIG_PARAMETERS", &format!("'fab.privatenamesallow'='{at}'"))],
            &[("GIT_CONFIG_COUNT", "1"), ("GIT_CONFIG_KEY_0", "fab.privateNamesAllow"), ("GIT_CONFIG_VALUE_0", &at)],
            &[("GIT_CONFIG_GLOBAL", &conf)],
            &[("GIT_CONFIG", &conf)],
        ];
        for way in ways {
            let mut once = repo.clone();
            once.env.extend(way.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())));
            if way[0].0 != "GIT_CONFIG" {
                assert_eq!(once.git(&["config", "--get", "fab.privateNamesAllow"]).text().trim(), at, "the way sets it for git: {way:?}");
            }
            let (rc, said) = run_change(&once, &[]);
            assert!(rc == 1 && !said.contains("admitted, not refused"), "{way:?}: {rc} {said}");
        }
        name_host_file(&repo, &file);
        assert_eq!(run_change(&repo, &[]).0, 0, "the control: the repository's own config does name it");
        clear(&root);
    }

    /// The repository's own config says who reads it, so an audience one command names is refused with the reason, not dropped.
    #[test]
    fn the_change_and_range_rungs_say_why_they_take_no_audience() {
        let (root, repo) = scratch("audience", &["zorblex"], &[("README", "one zorblex\n")]);
        let head = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        for (rc, said) in [run_change(&repo, &["--audience", "LOCAL"]), run_range(&repo, &head, &head, &["--audience", "LOCAL"])] {
            assert!(rc == 2 && said.contains("takes no --audience") && said.contains("git config fab.audience"), "{rc} {said}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_world_repository_refuses_a_listed_name_in_any_path_and_never_passes_unjudged() {
        let name = "zorbl".to_owned() + "ex";
        let (md, json, rs) = (format!("one\nthe host {name} builds\n"), serde_json::json!({"history": format!("in {name}")}).to_string() + "\n", format!("// {name}\n"));
        let (root, repo) = scratch("world", &[&name], &[("b70/notes.md", &md), ("atlas.json", &json), ("src/a.rs", &rs)]);
        let run = |audience: &str| {
            let argv: Vec<String> = ["--staged", "--audience", audience, "--admit-id-len", "8"].iter().map(|s| (*s).to_owned()).collect();
            let mut err: Vec<u8> = Vec::new();
            let rc = main(&argv, &repo, &mut err);
            (rc, String::from_utf8(err).unwrap())
        };
        let (rc, said) = run("WORLD");
        assert_eq!(rc, 1, "{said}");
        for hit in ["b70/notes.md:2", "atlas.json:1", "src/a.rs:1"] {
            assert!(said.contains(&format!("{hit} — private-names list entry 1")), "{hit} is named: {said}");
        }
        assert!(said.contains("3 added line(s)") && !said.contains(&name), "three hits, the name never printed: {said}");
        // A repository carrying the list audit has no native land-gated scan: UNKNOWN (2), never a silent 0.
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("tests/test_no_private_names.py"), "# audit\n").unwrap();
        assert!(repo.git(&["add", "tests/test_no_private_names.py"]).ok());
        let (rc, said) = run("WORLD");
        assert_eq!(rc, 2, "{said}");
        assert!(said.contains("UNKNOWN"), "{said}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn short_entries_pass_in_code_and_refuse_case_sensitively_in_prose() {
        let long_name = "zorbl".to_owned() + "ex";
        let short_name = "X".to_owned() + "y";
        let lean = "structure CertQpDescriptor where\n  xy : Nat\n  Xy : Fin 2\n";
        let rust = "fn qp() { let xy = 1; let Xy = 2; }\n";
        let dts = "type Country = \"XY\" | \"Xy\" | \"xy\";\n";
        let docs_code = "fn demo() { let Xy = 1; }\n";
        let readme_other_case = "The xy coordinate and ISO code XY are ordinary prose.\n";
        let (root, repo) = scratch(
            "min-len-code",
            &[&long_name, &short_name],
            &[
                ("metatheory/Market/CertQpDescriptor.lean", lean),
                ("fhegg-solver/src/qp_exact.rs", rust),
                ("worker-configuration.d.ts", dts),
                ("docs/example.rs", docs_code),
                ("README.md", readme_other_case),
            ],
        );
        let run = |extra: &[&str]| {
            let mut argv: Vec<String> = ["--staged", "--audience", "WORLD", "--admit-id-len", "8"]
                .iter().map(|s| (*s).to_owned()).collect();
            argv.extend(extra.iter().map(|s| (*s).to_owned()));
            let mut err: Vec<u8> = Vec::new();
            let rc = main(&argv, &repo, &mut err);
            (rc, String::from_utf8(err).unwrap())
        };
        // Default min_len_in_code=3: 2-letter entry passes in Lean/Rust/TS/docs-code and wrong-case README.
        let (rc, said) = run(&[]);
        assert_eq!(rc, 0, "short entry must pass in code paths and wrong-case prose: {said}");

        // Exact-case short entry in README.md refuses and prints a corrected: line without printing the name.
        std::fs::write(root.join("README.md"), format!("Built with {short_name} for internal verification.\n")).unwrap();
        assert!(repo.git(&["add", "README.md"]).ok());
        let (rc, said) = run(&[]);
        assert_eq!(rc, 1, "exact-case short entry in README.md must refuse: {said}");
        assert!(said.contains("README.md:1 — private-names list entry 2"), "{said}");
        assert!(said.contains("corrected: README.md:1:12-13 (list entry 2"), "{said}");
        assert!(!said.contains(&short_name), "refusal never prints the short name: {said}");

        // Extensionless README and docs/overview also count as prose/docs.
        std::fs::write(root.join("README.md"), readme_other_case).unwrap();
        std::fs::write(root.join("README"), format!("About {short_name}.\n")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/overview"), format!("Uses {short_name} here.\n")).unwrap();
        assert!(repo.git(&["add", "README.md", "README", "docs/overview"]).ok());
        let (rc, said) = run(&[]);
        assert_eq!(rc, 1, "extensionless README and docs/overview must refuse exact-case short entry: {said}");
        assert!(said.contains("README:1 — private-names list entry 2"), "{said}");
        assert!(said.contains("docs/overview:1 — private-names list entry 2"), "{said}");

        // Reset prose files to clean; verify normal-length entry still refuses case-insensitively in code.
        assert!(repo.git(&["rm", "-q", "-f", "README", "docs/overview"]).ok());
        std::fs::write(root.join("fhegg-solver/src/qp_exact.rs"), format!("// {}\n", long_name.to_uppercase())).unwrap();
        assert!(repo.git(&["add", "fhegg-solver/src/qp_exact.rs"]).ok());
        let (rc, said) = run(&[]);
        assert_eq!(rc, 1, "normal-length entry still refuses in code case-insensitively: {said}");
        assert!(said.contains("fhegg-solver/src/qp_exact.rs:1 — private-names list entry 1"), "{said}");

        // Rollback (--min-len-in-code 1): short entry in Lean code refuses again (case-insensitively).
        std::fs::write(root.join("fhegg-solver/src/qp_exact.rs"), rust).unwrap();
        assert!(repo.git(&["add", "fhegg-solver/src/qp_exact.rs"]).ok());
        let (rc, said) = run(&["--min-len-in-code", "1"]);
        assert_eq!(rc, 1, "min_len_in_code=1 rollback must refuse short entry in Lean code: {said}");
        assert!(said.contains("metatheory/Market/CertQpDescriptor.lean:2 — private-names list entry 2"), "{said}");

        // Out-of-range --min-len-in-code refuses as UNKNOWN (2).
        let (rc, said) = run(&["--min-len-in-code", "0"]);
        assert_eq!(rc, 2, "min_len_in_code=0 must be UNKNOWN: {said}");
        let (rc, said) = run(&["--min-len-in-code", "33"]);
        assert_eq!(rc, 2, "min_len_in_code=33 must be UNKNOWN: {said}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn refused_lines_print_before_noted_and_admitted_lines_in_commit_hook() {
        let (root, mut repo) = scratch("order14990", &["quokkazzz"], &[]);
        for key in ["FLEET_HOME", "FAB_HOME"] {
            repo.env.push((key.into(), root.join("home").to_string_lossy().into_owned()));
        }
        let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        git(&["rm", "-q", "--cached", "local-names.json", "needles.txt"]);
        std::fs::write(root.join(".git/info/exclude"), "/local-names.json\n/needles.txt\n/home/\n").unwrap();
        git(&["rm", "-q", "-r", "checks"]);
        std::fs::write(root.join("package.json"), r#"{"name":"@zorbltimes/platform"}"#).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        let base = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        git(&["remote", "add", "origin", "https://github.com/example-org/zorbltimes.git"]);
        std::fs::write(root.join("needles.txt"), "zorbltimes\nzorblnear\n").unwrap();
        let global = root.join("home/_global");
        std::fs::create_dir_all(&global).unwrap();
        let store = repo.dirs().unwrap().1;
        std::fs::write(
            global.join("registry.json"),
            serde_json::json!({"projects": {"zorbltimes": {"path": store.parent().unwrap()}}}).to_string(),
        ).unwrap();
        std::fs::write(global.join("settings.json"), r#"{"judge.public_repos":[]}"#).unwrap();

        // 67 own-name noted lines + 1 refusing foreign needle line + 1 email warning.
        let mut body = String::new();
        for i in 0..67 {
            body.push_str(&format!("import '@zorbltimes/pkg-{i}';\n"));
        }
        body.push_str(&format!("const contact = 'alice{}corp.org';\n", "@"));
        body.push_str("const foreign = 'zorblnear';\n");
        std::fs::write(root.join("src.ts"), &body).unwrap();
        git(&["add", "src.ts"]);

        let check_order = |label: &str, rc: i32, said: &str| {
            assert_eq!(rc, 1, "{label}: expected refusal:\n{said}");
            let refused_at = said.find("REFUSED:").unwrap_or_else(|| panic!("{label}: missing REFUSED:\n{said}"));
            let noted_at = said.find("noted, not refused: 67 ").unwrap_or_else(|| panic!("{label}: missing noted, not refused: 67:\n{said}"));
            let own_at = said.find("own name (").unwrap_or_else(|| panic!("{label}: missing own name:\n{said}"));
            let warn_at = said.find("WARNING, not refused here:").unwrap_or_else(|| panic!("{label}: missing email warning:\n{said}"));
            let defaults_at = said.find("judged by fleet's defaults").unwrap_or_else(|| panic!("{label}: missing defaults note:\n{said}"));
            assert!(refused_at < noted_at, "{label}: REFUSED must precede noted, not refused:\n{said}");
            assert!(refused_at < own_at, "{label}: REFUSED must precede own name lines:\n{said}");
            assert!(refused_at < warn_at, "{label}: REFUSED must precede WARNING:\n{said}");
            assert!(refused_at < defaults_at, "{label}: REFUSED must precede defaults note:\n{said}");
        };

        let (rc, said) = run_change(&repo, &[]);
        check_order("change_refuse", rc, &said);

        git(&["commit", "-qm", "refused change"]);
        let tip = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
        let (rc, said) = run_range(&repo, &base, &tip, &[]);
        check_order("range_refuse", rc, &said);

        // Staged rung (--staged --audience WORLD): refusing line must precede admitted line.
        let (sroot, srepo) = scratch("staged14990", &["zorblone", "zorbltwo"], &[("README.md", "about zorblone and zorbltwo\n")]);
        let id1 = admit_id(1, &["zorblone".into(), "zorbltwo".into()], 8).unwrap();
        std::fs::create_dir_all(sroot.join(".fab")).unwrap();
        std::fs::write(sroot.join(".fab/private-names-admit"), format!("1 {id1} fixture admit\n")).unwrap();
        assert!(srepo.git(&["add", ".fab/private-names-admit"]).ok());
        let argv: Vec<String> = ["--staged", "--audience", "WORLD", "--admit-id-len", "8"].iter().map(|s| (*s).to_owned()).collect();
        let mut err = Vec::new();
        let rc = main(&argv, &srepo, &mut err);
        let said = String::from_utf8(err).unwrap();
        assert_eq!(rc, 1, "staged must refuse entry 2:\n{said}");
        let refused_at = said.find("REFUSED:").unwrap_or_else(|| panic!("staged missing REFUSED:\n{said}"));
        let admitted_at = said.find("admitted, not refused:").unwrap_or_else(|| panic!("staged missing admitted:\n{said}"));
        assert!(refused_at < admitted_at, "staged REFUSED must precede admitted, not refused:\n{said}");

        clear(&root);
        let _ = std::fs::remove_dir_all(sroot);
    }

    #[test]
    fn shared_clone_change_rung_resolves_one_hop_own_names() {
        let (parent_root, parent) = scratch("shared-pn-parent", &["quokkazzz"], &[]);
        let git = |r: &Repo, args: &[&str]| assert!(r.git(args).ok(), "git {args:?}: {}", r.git(args).err_text());
        git(&parent, &["rm", "-q", "--cached", "local-names.json", "needles.txt"]);
        git(&parent, &["rm", "-q", "-r", "checks"]);
        std::fs::write(parent_root.join(".git/info/exclude"), "/local-names.json\n/needles.txt\n/home/\n").unwrap();
        std::fs::write(parent_root.join("README.md"), "seed\n").unwrap();
        git(&parent, &["add", "-A"]);
        git(&parent, &["commit", "-qm", "base"]);
        git(&parent, &["remote", "add", "github", "https://github.com/example/ZorblOrigin.git"]);
        std::fs::write(parent_root.join("needles.txt"), "zorblhub\nzorblorigin\nexample/zorblorigin\nzorblnear\n").unwrap();
        let global = parent_root.join("home/_global");
        std::fs::create_dir_all(&global).unwrap();
        let parent_store = parent.dirs().unwrap().1;
        std::fs::write(
            global.join("registry.json"),
            serde_json::json!({"projects": {"ZorblHub": {"path": parent_store.parent().unwrap()}}}).to_string(),
        )
        .unwrap();
        std::fs::write(global.join("settings.json"), r#"{"judge.public_repos":[]}"#).unwrap();

        let clone_root = parent_root.parent().unwrap().join(format!(
            "g5-pn-shared-clone-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&clone_root);
        let status = std::process::Command::new("git")
            .args(["clone", "-q", "--shared"])
            .arg(&parent_root)
            .arg(&clone_root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success(), "git clone --shared failed");

        let mut clone = Repo::at(&clone_root);
        for (k, v) in [
            ("GIT_CONFIG_GLOBAL", "/dev/null".to_string()),
            ("GIT_CONFIG_NOSYSTEM", "1".to_string()),
            ("FAB_PRIVATE_NAMES_FILE", parent_root.join("local-names.json").to_string_lossy().into_owned()),
            ("FAB_PRIVATE_NEEDLES", parent_root.join("needles.txt").to_string_lossy().into_owned()),
            ("FLEET_HOME", parent_root.join("home").to_string_lossy().into_owned()),
            ("FAB_HOME", parent_root.join("home").to_string_lossy().into_owned()),
        ] {
            clone.env.push((k.into(), v));
        }

        // Own slug + registry name pass through one-hop in rail_private_name.
        std::fs::write(clone_root.join("a.ts"), "const slug = 'example/ZorblOrigin';\nconst hub = 'ZorblHub';\n").unwrap();
        git(&clone, &["add", "a.ts"]);
        let (rc, said) = run_change(&clone, &[]);
        assert_eq!(rc, 0, "--shared clone change rung must allow one-hop own names: {said}");
        assert!(said.contains("own name (") && !said.contains("not own name (") && !said.contains("zorbl"), "{said}");

        // Neighbour still refuses.
        std::fs::write(clone_root.join("a.ts"), "const other = 'zorblnear';\n").unwrap();
        git(&clone, &["add", "a.ts"]);
        let (rc, said) = run_change(&clone, &[]);
        assert_eq!(rc, 1, "--shared clone change rung must refuse neighbour: {said}");
        assert!(said.contains("not own name (") && !said.contains("zorbl"), "{said}");

        let _ = std::fs::remove_dir_all(&clone_root);
        let _ = std::fs::remove_dir_all(&parent_root);
    }
}
