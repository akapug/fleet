//! THE CHANGE RUNG (`--change`): one program decides what goes out, the release's own `checks` (checks/pushed.go),
//! at the push and here at the commit. What is staged becomes a commit in a folder outside the repository, over the
//! repository's own objects; `checks --pushed --commit` judges the names and needles in the lines that commit adds,
//! by this host's lists, and names path, line and kind, never the word. The repository gets no object, no ref and
//! no reflog line, and its index is read as a copy, also where the rung is killed in the middle. In a merge the
//! lines of the published trunk are not the commit's (git::trunk_credit); another branch's are. Exit 0 clean, 1
//! refused, 2 not judged, a missing `checks` too: the hook says so and the commit goes on, a publisher stops. A
//! name the project may hold has a row in checks/leak-allow.json, or in the host file its git config
//! fab.privateNamesAllow names.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use super::git::{self, show, Repo, GITLINK};

const TAG: &str = "[fab private-name]";
pub const SKIP_ENV: &str = "FAB_PRIVATE_NAME_SKIP";
pub const AUDIENCES: [&str; 3] = ["LOCAL", "TEAM", "WORLD"];
pub const AUDIENCE_KEY: &str = "fab.audience";
pub const LEGACY_AUDIENCE_KEY: &str = "fleet.audience";
/// `--change` says why, and never drops the flag: a caller that says LOCAL would take a refusal for a name.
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
    let (mut staged, mut change, mut pass, mut audience, mut admit_file, mut id_len, mut min_len_in_code) =
        (false, false, false, "WORLD".to_owned(), None, Some(ADMIT_ID_LEN), Some(MIN_LEN_IN_CODE));
    let (mut it, mut stray) = (args.iter(), false);
    while let Some(w) = it.next() {
        match w.as_str() {
            "--staged" => staged = true,
            "--change" => change = true,
            // Hooks written by an older release still send it; it passes nothing.
            "--pass" => pass = it.next().is_some_and(|p| !p.trim().is_empty()),
            "--audience" => audience = it.next().map(|a| a.to_uppercase()).unwrap_or_default(),
            "--admit-file" => admit_file = it.next().cloned().filter(|a| !a.is_empty()),
            "--admit-id-len" => id_len = it.next().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse().ok()),
            "--min-len-in-code" => min_len_in_code = it.next().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse().ok()),
            _ => stray = true,
        }
    }
    if change && !staged && args.iter().any(|a| a == "--audience") {
        let _ = writeln!(err, "{TAG} NOT JUDGED: {NO_AUDIENCE}");
        return 2;
    }
    if change && !staged {
        if stray {
            let _ = writeln!(err, "usage: fleetd commit-guard private-name --change (run by the fab commit guard; cwd inside the repo)");
            return 2;
        }
        let Some(top) = repo.toplevel() else {
            let _ = writeln!(err, "{TAG} REFUSED: not inside a git work tree");
            return 2;
        };
        if pass {
            let _ = writeln!(err, "{TAG} the pass word is gone and passes nothing: a name this project may hold has a row, with why, in checks/leak-allow.json or in the host file git config fab.privateNamesAllow names");
        }
        // fail-open-allow: a program that does not know its own place names no checks, which is not judged (2).
        let here = std::env::current_exe().unwrap_or_default();
        return judge(&Repo { root: top, env: repo.env.clone() }, &here.with_file_name("checks"), &here, err);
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

/// A caller's own bound for the change rung, in seconds (the hook renders it as CHANGE_TIMEOUT_S unless it is set).
pub const CHANGE_TIME_ENV: &str = "FAB_PRIVATE_NAME_CHANGE_TIME_S";
/// Fleet's own checks/settings.json, as this binary was built with it: what a refusal's path is masked by.
const SHIPPED_POLICY: &str = include_str!("../../../../../checks/settings.json");

/// A folder outside the repository for what the judging needs and nobody keeps, gone when it drops.
struct Room(PathBuf);

impl Room {
    fn make() -> Result<Room, String> {
        use std::os::unix::fs::DirBuilderExt;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
        let room = Room(std::env::temp_dir().join(format!("fleet-change-{}-{now}", std::process::id())));
        std::fs::DirBuilder::new().mode(0o700).create(&room.0).and_then(|()| std::fs::create_dir(room.0.join("objects")))
            .map_err(|e| format!("no scratch folder: {e}"))?;
        Ok(room)
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What is staged as a commit whose objects land in `room`: the repository as git sees it from there, the commit, its first
/// parent, if it has one, and in a merge why main's own lines are not credited, if they are not.
fn scratch_commit(repo: &Repo, room: &Path) -> Result<(Repo, String, Option<String>, Option<String>), String> {
    let ask = |repo: &Repo, args: &[&str]| {
        let said = repo.git(args);
        if said.ok() { Ok(said.text().trim_end_matches('\n').to_owned()) } else { Err(format!("git {}: {}", args[0], show(said.err_text().as_bytes()))) }
    };
    let path = |name: &str| ask(repo, &["rev-parse", "--path-format=absolute", "--git-path", name]);
    let mut objects = format!("\"{}\"", path("objects")?.replace('\\', "\\\\").replace('"', "\\\""));
    if let Some(more) = repo.var("GIT_ALTERNATE_OBJECT_DIRECTORIES") {
        objects = format!("{objects}:{more}");
    }
    let inside = |name: &str| room.join(name).to_string_lossy().into_owned();
    let mut aside = repo.clone();
    aside.env.extend([("GIT_OBJECT_DIRECTORY".to_owned(), inside("objects")), ("GIT_ALTERNATE_OBJECT_DIRECTORIES".to_owned(), objects),
        ("GIT_INDEX_FILE".to_owned(), inside("index"))]);
    // A copy: git writes the trees it finds into the index it reads.
    match std::fs::copy(path("index")?, room.join("index")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(format!("the index cannot be read: {e}")),
        _ => {}
    }
    let mut parents = git::merging_parents(repo);
    let mut uncredited = None;
    if parents.len() > 1 {
        let (credit, why) = git::trunk_credit(repo, &parents);
        uncredited = why;
        parents.truncate(1);
        parents.extend(credit.into_iter().map(|(oid, _)| oid));
        parents.dedup();
    }
    let tree = ask(&aside, &["write-tree"])?;
    let mut args = vec!["commit-tree", &tree, "-m", "staged"];
    parents.iter().for_each(|p| args.extend(["-p", p]));
    let mut nobody = aside.clone(); // The scan asks git who the author is, so only this one call is nobody's.
    for who in ["AUTHOR", "COMMITTER"] {
        nobody.env.extend([(format!("GIT_{who}_NAME"), "staged".to_owned()), (format!("GIT_{who}_EMAIL"), "staged@example.invalid".to_owned())]);
    }
    let commit = ask(&nobody, &args)?;
    Ok((aside, commit, parents.into_iter().next(), uncredited))
}

/// Every address of every remote, fetch and push alike (`remote.<name>.url` and `remote.<name>.pushurl`), each once. An
/// empty set is an error: a repository with no remote is the question before it is made public, and refuses.
fn remote_addresses(repo: &Repo) -> Result<Vec<String>, String> {
    let said = repo.git(&["config", "--local", "--get-regexp", r"^remote\..*\.(push)?url$"]);
    if !matches!(said.rc, Some(0 | 1)) {
        return Err("the repository's own remotes cannot be read".to_owned());
    }
    let mut urls: Vec<String> = said.text().lines().filter_map(|l| l.split_once(' ').map(|(_, u)| u.to_owned())).collect();
    urls.sort();
    urls.dedup();
    if urls.is_empty() {
        return Err("the repository has no remote, so none is proven private".to_owned());
    }
    Ok(urls)
}

/// The one live question the push's `--readers` asks of one address, and nothing kept: `fleetd commit-guard hostpath
/// --readers`. A kept answer is another push's, and this commit is judged now. The word is PRIVATE or the why it is not.
fn readers_word(guard: &Path, repo: &Repo, url: &str, bound: std::time::Duration) -> Result<String, String> {
    let mut ask = std::process::Command::new(guard);
    ask.args(["commit-guard", "hostpath", "--readers", url, url]).current_dir(&repo.root).envs(repo.env.clone());
    let said = fleetd_infra::child::capped_and_ended(&mut ask, None, bound, 1 << 20).map_err(|e| format!("{}: {e}", guard.display()))?;
    if !said.finished() {
        return Err("no answer in time".to_owned());
    }
    let text = String::from_utf8_lossy(&[said.out.as_slice(), &said.err].concat()).lines().next().unwrap_or_default().trim().to_owned();
    if text.is_empty() {
        return Err("it said nothing".to_owned());
    }
    Ok(text)
}

/// `--change`: `checks` judges, and its words are said as they are.
fn judge(repo: &Repo, checks: &Path, guard: &Path, err: &mut dyn Write) -> i32 {
    // The hook's own `timeout` (CHANGE_TIMEOUT_S) counts from the start of this program, so the bound of the question of who
    // can read a remote is taken from HERE, not from after checks has run: checks is the bulk of the time, and a question
    // asked after it would run past the hook's timeout, which lets the commit go on. Two seconds of the bound are left for
    // the words that are said. A caller with a longer FAB_PRIVATE_NAME_CHANGE_TIME_S may stay at the shorter one: it refuses,
    // never passes.
    let started = std::time::Instant::now();
    let mut uncredited = None;
    let asked = Room::make().and_then(|room| {
        let (aside, commit, parent, why) = scratch_commit(repo, &room.0)?;
        uncredited = why;
        let mut ask = std::process::Command::new(checks);
        ask.args(["--pushed", "--commit", &ENTRY_KINDS.join(","), "--tip", &commit, "--old", parent.as_deref().unwrap_or("")])
            .arg("--root").arg(&repo.root).current_dir(&repo.root).envs(aside.env);
        fleetd_infra::child::capped_and_ended(&mut ask, None, std::time::Duration::from_secs(CHANGE_TIMEOUT_MAX_S), 8 << 20)
            .map_err(|e| format!("{}: {e}", checks.display()))
    });
    let code = match asked {
        Ok(said) => {
            for line in String::from_utf8_lossy(&[said.out.as_slice(), &said.err].concat()).lines() {
                let _ = writeln!(err, "{TAG} {line}");
            }
            if said.finished() { said.code() } else { None }
        }
        Err(why) => {
            let _ = writeln!(err, "{TAG} {why}");
            None
        }
    };
    let stand_in = |err: &mut dyn Write, uncredited: &Option<String>| {
        if let Some(why) = uncredited {
            let _ = writeln!(err, "{TAG} {why}");
        }
        let _ = writeln!(err, "{TAG} write a stand-in ('a sibling project', 'the operator's host', 'a teammate', node-a, project-b); the name is never printed here so this refusal can be pasted anywhere");
    };
    match code {
        Some(0) => 0,
        Some(1) => {
            stand_in(err, &uncredited);
            1
        }
        Some(3) => {
            let urls = match remote_addresses(repo) {
                Ok(urls) => urls,
                Err(why) => {
                    let _ = writeln!(err, "{TAG} REFUSED by: export-private-names, {why}; a word marked as a project is noted only on the way to a proven private remote");
                    stand_in(err, &uncredited);
                    return 1;
                }
            };
            for url in &urls {
                // The hook's own `timeout` lets the commit go on when it is passed (CHANGE_TIMEOUT_S), so this bound ends
                // inside it and a question with no answer counts as refused, never as a pass. Two seconds are left of it for
                // the words that are said.
                let left = std::time::Duration::from_secs(CHANGE_TIMEOUT_S - 2).saturating_sub(started.elapsed());
                let bound = left.min(std::time::Duration::from_secs(READERS_TIMEOUT_S));
                if bound.is_zero() {
                    let _ = writeln!(err, "{TAG} REFUSED by: export-private-names, no time was left to ask who can read the remote");
                    stand_in(err, &uncredited);
                    return 1;
                }
                let state = match readers_word(guard, repo, url, bound) {
                    Ok(state) => state,
                    Err(why) => {
                        let _ = writeln!(err, "{TAG} REFUSED by: export-private-names, who can read the remote: {why}");
                        stand_in(err, &uncredited);
                        return 1;
                    }
                };
                if state != "PRIVATE" {
                    let _ = writeln!(err, "{TAG} REFUSED by: export-private-names, who can read the remote: {state}");
                    stand_in(err, &uncredited);
                    return 1;
                }
            }
            let _ = writeln!(err, "{TAG} named, not refused: every remote of this repository is proven private, so what checks noted stands");
            0
        }
        _ => {
            let _ = writeln!(err, "{TAG} NOT JUDGED: private names were not looked for in this change");
            2
        }
    }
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

/// The repository's own names (each lowercased name -> why it belongs to this repository), or why none apply
/// (declared non-private audience, or a public/unreadable remote): the rule of `checks/pushed.go`, for `nevertrack`.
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

/// What this repository calls itself, lower-cased: its name in this host's project registry, the last part and full `owner/name` slug of its origin's address, and by its manifests at `rev` the name of its top package.json and Cargo.toml, and the one scope its packages share ([`shared_package_scope`]; unparseable sub-packages, two scopes, or one that fewer packages carry than carry none, name none, since it may be a neighbour's).
pub(super) fn own_names_at(repo: &Repo, rev: Option<&str>) -> OwnNames {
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

/// The one `@scope` shared by every sub-package down to two folders (`*/package.json`, `*/*/package.json`) at `rev` (and matching the top `package.json`'s own scope when scoped).
fn shared_package_scope(repo: &Repo, rev: &str, top_scope: Option<&str>) -> Option<String> {
    let listed = repo.git(&["ls-tree", "-r", "-z", "--end-of-options", rev]);
    if !listed.ok() {
        return None;
    }
    let mut packages = Vec::new();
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
        packages.push(oid.to_owned());
    }
    let mut scopes = BTreeSet::new();
    if let Some(s) = top_scope {
        scopes.insert(s.to_lowercase());
    }
    let blobs = git::batch_blobs(repo, &packages.iter().cloned().collect()).ok()?;
    let (mut scoped, mut without) = (0, 0);
    for oid in &packages {
        let raw = blobs.get(oid)?;
        let doc: serde_json::Value = serde_json::from_slice(raw).ok()?;
        let name = doc.get("name").and_then(serde_json::Value::as_str)?;
        let Some(scope) = package_scope(name) else {
            without += 1;
            continue;
        };
        scoped += 1;
        scopes.insert(scope.to_lowercase());
        if scopes.len() > 1 {
            return None;
        }
    }
    (scopes.len() == 1 && (without == 0 || scoped > without)).then(|| scopes.into_iter().next().unwrap_or_default())
}

/// The name in a Cargo.toml's `[package]` table.
fn cargo_name(manifest: &str) -> Option<&str> {
    let package = manifest.lines().map(str::trim).skip_while(|l| *l != "[package]").skip(1).take_while(|l| !l.starts_with('['));
    package.filter_map(|l| l.split_once('=')).find(|(key, _)| key.trim() == "name")
        .and_then(|(_, value)| value.trim().strip_prefix('"')?.split('"').next())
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
        let policy: serde_json::Value = serde_json::from_str(SHIPPED_POLICY).unwrap_or_default();
        let keys: Vec<String> = policy["leak"]["names_keys"].as_array().into_iter().flatten().filter_map(|k| k.as_str().map(str::to_owned)).collect();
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

/// The names a refusal's path is masked by: the union of the policy's keys and `private-names`, in key order, each once.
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

/// The e-mail addresses in a path (checks/leak.go leakHitsCore, class EMAIL), which a refusal masks. The pattern and
/// the synthetic endings are fleet's own, as they are for the push, whatever settings the project holds.
struct Addresses {
    patterns: Vec<fleetd_infra::regex::Regex>,
    synthetic: Vec<String>,
}

impl Addresses {
    fn shipped() -> Result<Addresses, String> {
        let doc: serde_json::Value = serde_json::from_str(SHIPPED_POLICY).map_err(|e| e.to_string())?;
        let list = |v: &serde_json::Value| v.as_array().cloned().unwrap_or_default();
        let patterns = list(&doc["leak"]["patterns"]).iter().filter(|p| p["class"] == "EMAIL")
            .map(|p| fleetd_infra::regex::python(p["regex"].as_str().unwrap_or_default())).collect::<Result<_, _>>()?;
        let synthetic = list(&doc["leak"]["synthetic"]["EMAIL"]).iter().filter_map(|s| s.as_str()).map(str::to_lowercase).collect();
        Ok(Addresses { patterns, synthetic })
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
        self.synthetic.iter().any(|s| fleetd_infra::glob::fnmatch_case(&token, &s.to_lowercase()))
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

/// How long the commit's change rung may run before it says CANNOT TELL: measured 0.2-0.4 s on a one-file change of
/// this repository and about 1 s on 1,000 files, so this is the cut for a stuck git (a lock, a cold disk), never a wait. A
/// timeout is never a pass: the commit goes on, and the push asks again. A run that sets
/// `FAB_PRIVATE_NAME_CHANGE_TIME_S` (the land's own commit does) gets its bound, a whole number of seconds, capped at `CHANGE_TIMEOUT_MAX_S`.
pub const CHANGE_TIMEOUT_S: u64 = 25;
/// The cap on a caller's `FAB_PRIVATE_NAME_CHANGE_TIME_S`: minutes of a stuck git is the most a commit waits.
pub const CHANGE_TIMEOUT_MAX_S: u64 = 300;
/// One address's bound for the question of who can read it. The hook's own `timeout` is `CHANGE_TIMEOUT_S`, and a bound
/// passed there lets the commit go on, so this is a small part of it and what is left of it after `checks` has run.
const READERS_TIMEOUT_S: u64 = 6;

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
    fn addresses_synthetic_matches_globs_and_masks_real_domains() {
        let addresses = Addresses::shipped().unwrap();
        let real = format!("{}@{}", "real", "corp.example.com");
        for synthetic in [
            "dev@foo.test",
            "u@door.example",
            "u@sub.invalid",
            "u@box.localhost",
            &format!("{}@{}", "noreply", "corp.com"),
            &format!("{}@{}", "No-Reply", "corp.com"),
        ] {
            assert!(addresses.is_synthetic(synthetic), "{synthetic} must be synthetic");
            assert_eq!(addresses.masked(synthetic, synthetic.to_owned()), synthetic, "{synthetic} must stay unmasked");
        }
        assert!(!addresses.is_synthetic(&real), "{real} must not be synthetic");
        assert_eq!(addresses.masked(&real, real.clone()), "<address>", "{real} must be masked");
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

        let _ = std::fs::remove_dir_all(sroot);
    }


    /// Every file under dir with its bytes: the repository, its index, refs, reflogs and objects.
    fn everything(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut all = BTreeMap::new();
        for entry in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
            if entry.is_dir() { all.extend(everything(&entry)) } else { all.insert(entry.clone(), std::fs::read(&entry).unwrap()); }
        }
        all
    }

    // danger: refusal: a commit judged by checks must leave no object, ref, reflog line or index change, killed in the middle
    // too, and an answer that is neither clean nor refused is never a pass.
    #[test]
    fn what_is_staged_is_judged_outside_the_repository_which_keeps_nothing_of_it() {
        const KILLED: &str = "FLEET_TEST_JUDGE_KILLED";
        let checks = |root: &Path| root.with_extension("bin").join("checks");
        if let Some(root) = std::env::var_os(KILLED).map(PathBuf::from) {
            judge(&Repo::at(&root), &checks(&root), &checks(&root), &mut Vec::new());
            unreachable!("the scan's stand-in kills this process");
        }
        let (root, repo) = scratch("judge", &[], &[("a.md", "staged\n")]);
        std::fs::write(root.join("a.md"), "not staged\n").unwrap();
        let bin = checks(&root);
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        // The scan's stand-in: says what git shows of the commit it is asked about, and answers as told.
        let answers = |how: &str| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&bin, format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --tip ] && tip=$2; shift; done\ngit log -1 --format='parents %P' \"$tip\"\ngit show \"$tip:a.md\"\n{how}\n")).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let ask = || {
            let mut err = Vec::new();
            let rc = judge(&repo, &bin, &bin, &mut err);
            (rc, String::from_utf8(err).unwrap())
        };
        let git = |args: &[&str]| { let said = repo.git(args); assert!(said.ok(), "git {args:?}: {}", said.err_text()); said.text().trim().to_owned() };
        let (head, before) = (git(&["rev-parse", "HEAD"]), everything(&root));
        for (how, want) in [("exit 0", 0), ("exit 1", 1), ("exit 2", 2), ("exit 3", 1), ("kill -9 $$", 2)] {
            answers(how);
            let (rc, said) = ask();
            assert!(rc == want && said.contains(&format!("{TAG} parents {head}\n{TAG} staged\n")), "{how}: {rc} {said}");
            assert_eq!(said.contains("NOT JUDGED"), want == 2, "{how}: {said}");
        }
        // A commit of named files alone has an index of its own, named relative to the work tree.
        answers("exit 0");
        let mut partial = repo.clone();
        partial.env.push(("GIT_INDEX_FILE".into(), format!("../{}.index", root.file_name().unwrap().to_string_lossy())));
        assert!(partial.git(&["read-tree", &head]).ok());
        let mut err = Vec::new();
        judge(&partial, &bin, &bin, &mut err);
        assert!(!String::from_utf8_lossy(&err).contains("staged\n"), "that index is the one judged");
        std::fs::remove_file(&bin).unwrap();
        assert!(matches!(ask(), (2, said) if said.contains("NOT JUDGED")), "no program to ask");
        assert!(everything(&root) == before, "the repository keeps nothing of what was judged");

        answers("kill -9 $PPID; sleep 5");
        let temp = root.with_extension("tmp");
        std::fs::create_dir_all(&temp).unwrap();
        let killed = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "commitguard::rail_private_name::tests::what_is_staged_is_judged_outside_the_repository_which_keeps_nothing_of_it"])
            .env(KILLED, &root).env("TMPDIR", &temp).output().unwrap();
        assert_eq!(std::os::unix::process::ExitStatusExt::signal(&killed.status), Some(9), "{killed:?}");
        assert!(std::fs::read_dir(&temp).unwrap().count() == 1 && everything(&root) == before, "killed in the middle, only the folder outside stays");

        // A merge is held against the published trunk, never against a branch the trunk does not hold.
        answers("exit 0");
        git(&["commit", "-qm", "two"]);
        let two = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/origin/main", &head]);
        git(&["checkout", "-qf", "-b", "other", &head]);
        git(&["commit", "-q", "--allow-empty", "-m", "other"]);
        git(&["checkout", "-q", "-"]);
        git(&["merge", "-q", "--no-ff", "--no-commit", "other"]);
        let (rc, said) = ask();
        assert!(rc == 0 && said.contains(&format!("parents {two} {head}\n")), "{rc} {said}");
        for dir in [root.clone(), root.with_extension("bin"), temp] {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn a_merge_is_held_against_the_main_the_repository_names_and_no_other() {
        let name = "zorbl".to_owned() + "ex";
        let (root, repo) = scratch("named-trunk", &[], &[]);
        let git = |args: &[&str]| { let said = repo.git(args); assert!(said.ok(), "git {args:?}: {}", said.err_text()); said.text().trim().to_owned() };
        let write = |path: &str, text: &str| { std::fs::write(root.join(path), text).unwrap(); git(&["add", path]); };
        let old = git(&["rev-parse", "HEAD"]);
        // Main as published on a remote named github: a line with a name, and a blob over the size line.
        write("a.md", &format!("one\nask {name}\nthree\n"));
        write("big.bin", &"x".repeat((1 << 20) + 5));
        git(&["commit", "-qm", "main"]);
        let main = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", "refs/remotes/github/main", &main]);
        git(&["update-ref", "refs/remotes/origin/main", &old]);
        git(&["checkout", "-q", "-b", "lane", &old]);
        write("b.md", "lane\n");
        git(&["commit", "-qm", "lane"]);
        git(&["merge", "-q", "--no-ff", "--no-commit", &main]);
        // The scan's stand-in: refuses a line with the name that no parent of the commit it is asked about has.
        let bin = root.with_extension("bin").join("checks");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, format!("#!/bin/sh\nwhile [ $# -gt 0 ]; do [ \"$1\" = --tip ] && tip=$2; shift; done\ngit show --cc --format= \"$tip\" | grep -q '^+.*{name}' && exit 1\nexit 0\n")).unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        // Both rungs that credit main, asked of one staged merge: they must answer alike.
        let ask = |why: &str, want: i32, word: &str| {
            let (mut names, mut never) = (Vec::new(), Vec::new());
            let rc = (judge(&repo, &bin, &bin, &mut names), super::super::nevertrack::main(&["--staged".into()], &repo, &mut never));
            let (names, never) = (String::from_utf8(names).unwrap(), String::from_utf8(never).unwrap());
            assert_eq!(rc, (want, want), "{why}: {names}{never}");
            assert!(names.contains(word) && never.contains(word), "{why}, and a refusal says {word}: {names}{never}");
        };
        let missing = "refs/remotes/github/main";
        ask("no trunk is named and origin is old", 1, "");
        git(&["config", "fab.trunkremote", "github"]);
        ask("main's own lines, main being the one that is named", 0, "");
        git(&["config", "fab.trunkref", "refs/heads/main"]);
        ask("the same with its branch named", 0, "");

        write("a.md", &format!("one\nask {name}\nthree\nand {name} again\n"));
        write("own.bin", &"y".repeat((1 << 20) + 5));
        ask("a name and a blob of the merge's own", 1, "");
        git(&["checkout", &main, "--", "a.md"]);
        git(&["rm", "-qf", "own.bin"]);
        ask("both gone again", 0, "");

        // From here origin and the local main both hold it, and neither is the one that is named.
        git(&["update-ref", "refs/remotes/origin/main", &main]);
        git(&["update-ref", "refs/heads/main", &main]);
        git(&["update-ref", "-d", missing]);
        ask("the named one is not here", 1, missing);
        git(&["update-ref", missing, &main]);
        git(&["config", "--add", "fab.trunkremote", "github"]);
        ask("the key stands twice", 1, "holds 2 values");
        for (value, word) in [(".", "local branch main"), ("../heads", "no tracking ref"), ("", "is empty")] {
            git(&["config", "--replace-all", "fab.trunkremote", value]);
            ask("a value that names no remote", 1, word);
        }
        git(&["config", "--replace-all", "fab.trunkremote", "github"]);
        let config = root.join(".git/config");
        std::fs::rename(&config, root.join(".git/config-elsewhere")).unwrap();
        std::os::unix::fs::symlink("config-elsewhere", &config).unwrap();
        ask("git reads the config and this program does not", 1, "does not read");
        std::fs::rename(root.join(".git/config-elsewhere"), &config).unwrap();
        ask("the config is back", 0, "");
        git(&["config", "--unset", "fab.trunkremote"]);
        git(&["config", "--unset", "fab.trunkref"]);
        ask("none is named, and origin holds it", 0, "");
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(root.with_extension("bin"));
    }

    #[test]
    fn a_word_checks_notes_goes_only_where_every_remote_is_proven_private() {
        let (root, repo) = scratch("noted", &[], &[("a.md", "staged\n")]);
        let git = |args: &[&str]| { let said = repo.git(args); assert!(said.ok(), "git {args:?}: {}", said.err_text()); };
        let bin = root.with_extension("bin").join("checks");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, "#!/bin/sh\nprintf 'this commit: EXPORT_PRIVATE_NAMES: 1 private name(s) added\\n'\nexit 3\n").unwrap();
        std::fs::set_permissions(&bin, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let readers = root.with_extension("readers");
        let stand_in = |word: &str, wait: &str| {
            let sleep = if wait.is_empty() { String::new() } else { format!("sleep {wait}\n") };
            std::fs::write(&readers, format!("#!/bin/sh\nprintf '%s\\n' '{word}'\n{sleep}")).unwrap();
            std::fs::set_permissions(&readers, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        };
        let ask = |word: &str, wait: &str| {
            stand_in(word, wait);
            let mut err = Vec::new();
            let rc = judge(&repo, &bin, &readers, &mut err);
            (rc, String::from_utf8(err).unwrap())
        };
        git(&["remote", "add", "origin", "https://example.invalid/private/thing.git"]);
        git(&["config", "--add", "remote.origin.pushurl", "https://example.invalid/private/thing.git"]);
        let (rc, said) = ask("PRIVATE", "");
        assert!(rc == 0 && said.contains("named, not refused"), "PRIVATE: {rc} {said}");
        for (word, wait) in [("PUBLIC", ""), ("UNKNOWN: gh repo view said nothing", ""), ("", ""), ("PRIVATE", "120")] {
            let (rc, said) = ask(word, wait);
            assert!(rc == 1 && said.contains("REFUSED by: export-private-names"), "{word} after {wait}s must refuse, not pass: {rc} {said}");
        }
        git(&["remote", "remove", "origin"]);
        let (rc, said) = ask("PRIVATE", "");
        assert!(rc == 1 && said.contains("REFUSED by: export-private-names"), "no remote: {rc} {said}");
        let _ = std::fs::remove_file(&readers);
        let _ = std::fs::remove_dir_all(root.with_extension("bin"));
        let _ = std::fs::remove_dir_all(root);
    }
}
