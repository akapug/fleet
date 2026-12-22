
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::git::{self, show, Repo, GITLINK};

const TAG: &str = "[fab private-name]";
pub const SKIP_ENV: &str = "FAB_PRIVATE_NAME_SKIP";
pub const AUDIENCES: [&str; 3] = ["LOCAL", "TEAM", "WORLD"];
pub const AUDIENCE_KEY: &str = "fab.audience";
pub const LEGACY_AUDIENCE_KEY: &str = "fleet.audience";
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
/// entries in prose/docs paths); empty for an absent or ill-shaped file.
fn raw_names(repo: &Repo) -> Vec<String> {
    let Ok(raw) = fleetd_infra::fs::shared_target(&names_path(repo))
        .and_then(|path| fleetd_infra::fs::read_regular(&path)) else { return Vec::new() };
    let Ok(serde_json::Value::Object(table)) = serde_json::from_slice::<serde_json::Value>(&raw) else { return Vec::new() };
    let Some(serde_json::Value::Array(list)) = table.get("private-names") else { return Vec::new() };
    list.iter().filter_map(|v| v.as_str()).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect()
}

pub fn names(repo: &Repo) -> Vec<String> {
    raw_names(repo).into_iter().map(|s| s.to_lowercase()).collect()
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
        (false, false, None, "WORLD".to_owned(), None, Some(ADMIT_ID_LEN), Some(MIN_LEN_IN_CODE));
    let (mut it, mut stray) = (args.iter(), false);
    while let Some(w) = it.next() {
        match w.as_str() {
            "--staged" => staged = true,
            "--change" => change = true,
            "--pass" => pass = it.next().cloned().filter(|p| !p.trim().is_empty()),
            "--audience" => audience = it.next().map(|a| a.to_uppercase()).unwrap_or_default(),
            "--admit-file" => admit_file = it.next().cloned().filter(|a| !a.is_empty()),
            "--admit-id-len" => id_len = it.next().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse().ok()),
            "--min-len-in-code" => min_len_in_code = it.next().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse().ok()),
            _ => stray = true,
        }
    }
    if change && !staged {
        if stray || !AUDIENCES.contains(&audience.as_str()) {
            let _ = writeln!(err, "usage: fleetd commit-guard private-name --change [--pass WORD] [--audience LOCAL|TEAM|WORLD] (run by the fab commit guard; cwd inside the repo)");
            return 2;
        }
        let Some(top) = repo.toplevel() else {
            let _ = writeln!(err, "{TAG} REFUSED: not inside a git work tree");
            return 2;
        };
        return change_refuse(&Repo { root: top, env: repo.env.clone() }, &audience, pass.as_deref(), err);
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
    let raw = raw_names(repo);
    let names: Vec<String> = raw.iter().map(|s| s.to_lowercase()).collect();
    if names.is_empty() {
        let _ = writeln!(err, "{TAG} WARNING: this host's local-names file lists no private names (the 'private-names' key is unset or the file is unreadable) — the rung scans nothing, and an empty list is not a clean scan");
    }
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
    for n in &notes {
        let _ = writeln!(err, "{n}");
    }
    if let Some(own) = &own {
        let _ = writeln!(err, "{TAG} REFUSED: {own}");
    }
    let shown_admit = show(selected.as_bytes());
    let refused: Vec<&Hit> = found.iter().filter(|f| !admitted.contains_key(&f.2) || f.0.starts_with(NEVER_ADMITTED)).collect();
    for (rel, n, number, _) in &found {
        if let Some((at, _)) = admitted.get(number).filter(|_| !rel.starts_with(NEVER_ADMITTED)) {
            let _ = writeln!(err, "{TAG} WARN: admitted, not refused: {}:{n} — private-names list entry {number}, admitted by {shown_admit}:{at}", show(rel.as_bytes()));
        }
    }
    if refused.is_empty() {
        return if own.is_some() { 1 } else { 0 };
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
    1
}

// -------------------------------------------------------------------------------------------------------- the change rung

/// The word that passes an UNKNOWN change rung: a word, so it can never be the name itself.
pub const CHANGE_PASS_ENV: &str = "FAB_PRIVATE_NAME_CHANGE_PASS";
/// A caller's own bound for the change rung, in seconds (the hook renders it as CHANGE_TIMEOUT_S unless it is set).
pub const CHANGE_TIME_ENV: &str = "FAB_PRIVATE_NAME_CHANGE_TIME_S";
/// The settings a change rung reads its policy from (checks/settings.json's leak section) and the allow rows beside it.
pub const POLICY_FILE: &str = "checks/settings.json";

struct ChangePolicy {
    names_keys: Vec<String>,
    allow_file: String,
    id_len: usize,
    unscanned_dirs: Vec<String>,
}

fn policy(repo: &Repo) -> Result<ChangePolicy, String> {
    let raw = git::blob(repo, &format!("HEAD:{POLICY_FILE}")).ok_or_else(|| format!("HEAD holds no {POLICY_FILE}"))?;
    let doc: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| format!("{POLICY_FILE} does not parse"))?;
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
        unscanned_dirs: strings(doc.get("unscanned_dirs")) })
}

/// The allow rows at HEAD: {code, path, token|id, why} each, admitted by an id (the first `id_len` hex of the sha256 of
/// the lower-cased token) as export::land admits at the land. A malformed row admits nothing.
fn allow_rows(repo: &Repo, p: &ChangePolicy) -> Vec<serde_json::Value> {
    git::blob(repo, &format!("HEAD:{}", p.allow_file)).and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|doc| doc.get("rows").and_then(|r| r.as_array()).cloned()).unwrap_or_default()
}

fn admitted(rows: &[serde_json::Value], path: &str, token: &str, id_len: usize) -> bool {
    let want = fleetd_infra::crypto::sha256_hex(token.to_ascii_lowercase().as_bytes());
    let len = id_len.max(8);
    rows.iter().any(|a| {
        let field = |k: &str| a.get(k).and_then(|v| v.as_str()).unwrap_or("");
        let (code, apath) = (field("code"), field("path"));
        let covers = apath == path || (apath.ends_with('/') && path.starts_with(apath));
        if code != "PRIVATE_NAME" || !covers { return false; }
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

/// The path with each name and needle written as its number, so a refusal may be pasted anywhere.
fn shown(path: &str, names: &[String], needles: &[String]) -> String {
    let mut out = path.to_owned();
    let mut spans = spans_in(path, names);
    spans.sort_unstable_by_key(|s| std::cmp::Reverse(s.0));
    for (start, end, _) in spans {
        out.replace_range(start..end, &format!("<private-name {}>", entry(&out[start..end], names)));
    }
    for (number, needle) in needles.iter().enumerate() {
        while let Some(at) = out.to_lowercase().find(needle) {
            out.replace_range(at..at + needle.len(), &format!("<needle {}>", number + 1));
        }
    }
    out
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

/// The change's added lines: (path, line number, text) of the staged tree against HEAD, the lines the commit about to be
/// made adds (the pre-commit and pre-merge-commit doors, where a refusal still stops it). A path in unscanned_dirs is
/// skipped; a binary change is named so the caller refuses it as unreadable.
fn added_lines(repo: &Repo, unscanned: &[String]) -> Result<Vec<(String, usize, String)>, String> {
    let diff = repo.git(&["-c", "core.quotePath=false", "diff", "--no-color", "--no-ext-diff", "--no-renames", "--text", "-U0", "--cached", "HEAD"]);
    if !diff.ok() {
        return Err(format!("the change cannot be read: {}", show(diff.err_text().as_bytes())));
    }
    let (mut path, mut at, mut out) = (String::new(), 0usize, Vec::new());
    for raw in diff.out.split(|b| *b == b'\n') {
        if let Some(p) = raw.strip_prefix(b"+++ ") {
            let p = String::from_utf8_lossy(p).into_owned();
            path = p.strip_prefix("b/").unwrap_or(&p).to_owned();
            continue;
        }
        if raw.starts_with(b"@@ ") {
            let text = String::from_utf8_lossy(raw);
            at = text.split(' ').find_map(|w| w.strip_prefix('+')).and_then(|w| w.split(',').next()).and_then(|n| n.parse().ok()).unwrap_or(0);
            continue;
        }
        if raw.starts_with(b"Binary files ") || raw.starts_with(b"GIT binary patch") {
            return Err(format!("the change to {} is binary: the rung reads text lines only", shown(&path, &[], &[])));
        }
        let Some(line) = raw.strip_prefix(b"+") else { continue };
        if path.is_empty() || path == "/dev/null" || in_any(&path, unscanned) { at += 1; continue; }
        out.push((path.clone(), at, String::from_utf8_lossy(line).into_owned()));
        at += 1;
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

/// `--change`: 0 clean or passed, 1 refused, 2 UNKNOWN.
pub fn change_refuse(repo: &Repo, audience: &str, pass: Option<&str>, err: &mut dyn Write) -> i32 {
    let mut pass = pass.map(str::to_owned);
    if pass.is_none() {
        pass = repo.var(CHANGE_PASS_ENV).map(|p| p.trim().to_owned()).filter(|p| !p.is_empty());
    }
    let unknown = |why: String, err: &mut dyn Write| -> i32 {
        match pass.as_deref() {
            Some(word) if word.chars().all(|c| c.is_ascii_alphabetic()) => {
                let _ = writeln!(err, "{TAG} PASSED by {CHANGE_PASS_ENV}={word}: the change scan could not judge this commit ({why})");
                0
            }
            Some(_) => {
                let _ = writeln!(err, "{TAG} REFUSED: the pass word is not a word of letters; it passes nothing. The change scan could not judge this commit ({why})");
                2
            }
            None => {
                let _ = writeln!(err, "{TAG} REFUSED: the change scan could not judge this commit ({why}). Set {CHANGE_PASS_ENV}=<word> (recorded by your commit message) only if you know it is clean");
                2
            }
        }
    };
    let audience = audience.to_uppercase();
    if audience != "WORLD" && repo.git(&["config", "--get", AUDIENCE_KEY]).ok() {
        return 0;
    }
    let p = match policy(repo) {
        Ok(p) => p,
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
    let rows = allow_rows(repo, &p);
    let lines = match added_lines(repo, &p.unscanned_dirs) {
        Ok(l) => l,
        Err(why) => return unknown(why, err),
    };
    let mut refused = Vec::new();
    let mut admitted_hits = Vec::new();
    for (path, n, text) in &lines {
        let seen = shown(path, &names, &needles);
        for (kind, entry, needle) in line_hits(text, &names, &needles) {
            let token = if needle > 0 { needles[needle - 1].clone() } else { names[entry - 1].clone() };
            let say = format!("{TAG} {seen}:{n} carries a {}", kind_of_hit(kind, entry, needle, &needles));
            if needle == 0 && admitted(&rows, path, &token, p.id_len) {
                admitted_hits.push(format!("{TAG} admitted, not refused: {say}"));
                continue;
            }
            refused.push(format!("{TAG} REFUSED: {say}"));
        }
    }
    // An admitted hit is said, as the staged rung says it, so a reader knows why the commit went on.
    if refused.is_empty() {
        for line in &admitted_hits {
            let _ = writeln!(err, "{line}");
        }
        return 0;
    }
    let _ = writeln!(err, "{TAG} the lines this change adds name private things ({CHANGE_PASS_ENV}=<word> passes only an unreadable change, never a finding):");
    for line in admitted_hits.iter().chain(refused.iter()) {
        let _ = writeln!(err, "{line}");
    }
    let _ = writeln!(err, "{TAG} write a stand-in ('a sibling project', 'the operator's host', 'a teammate', node-a, project-b); the name is never printed here so this refusal can be pasted anywhere");
    1
}

/// How long the commit's change rung may run before it says CANNOT TELL: measured 0.02-0.10 s on a one-file change of
/// this repository, and up to ~15 s on the land's own commit (the whole fleet tree, all 2,724 tracked files, every name
/// key and the needle file), so this is the cut for a stuck git (a lock, a cold disk), never a wait. A timeout is never a
/// pass: the commit goes on and the land door still judges it. A run that sets `FAB_PRIVATE_NAME_CHANGE_TIME_S` (the land's
/// own commit does) gets its bound, a whole number of seconds, capped at `CHANGE_TIMEOUT_MAX_S`.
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

    #[test]
    fn a_planted_needle_refuses_and_the_pass_word_is_recorded() {
        let name = "zorbl".to_owned() + "ex";
        let (root, repo) = scratch("needle", &[&name], &[("README", "one\ntwo zorblex\n")]);
        let (rc, said) = run_change(&repo, &[]);
        assert_eq!(rc, 1, "{said}");
        assert!(said.contains("README:2") && !said.contains(&name), "{said}");
        // An unreadable change (no policy) is UNKNOWN, and the pass word says so on stderr rather than passing silently.
        std::fs::remove_file(repo.root.join("checks/settings.json")).unwrap();
        assert!(repo.git(&["add", "-A"]).ok());
        assert!(repo.git(&["commit", "-qm", "no policy"]).ok());
        let (rc, said) = run_change(&repo, &[]);
        assert_eq!(rc, 2, "{said}");
        let (rc, said) = run_change(&repo, &["--pass", "substrate"]);
        assert_eq!(rc, 0, "{said}");
        assert!(said.contains("PASSED by FAB_PRIVATE_NAME_CHANGE_PASS=substrate"), "{said}");
        let (rc, said) = run_change(&repo, &["--pass", "notaword!"]);
        assert_eq!(rc, 2, "{said}");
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
}
