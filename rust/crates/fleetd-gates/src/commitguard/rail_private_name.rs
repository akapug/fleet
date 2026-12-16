//! THE PRIVATE-NAME RUNG, native (gen3 land/pushhook/scanners/private_names.py `--staged`, the rail pre-commit's refusing leg;
//! task/6603, task/6245, task/7059). A line this commit ADDS to a public-bound path (fab/, docs/, tests/, agents/, bin/,
//! scripts/, changes/, or a top-level README/LICENSE/CHANGELOG/CONTRIBUTING or .md/.rst/.txt) that names one of the operator's
//! private projects, hosts or people refuses, in a repository whose audience is WORLD. The audience was resolved at install and
//! is baked into the hook (`--audience`); a LOCAL or TEAM repository is not the rung's subject and passes unscanned.
//!
//! The list is the `private-names` key of this host's local-names file (FAB_PRIVATE_NAMES_FILE, else
//! <FLEET_HOME|FAB_HOME|MELD_HOME>/_global/local-names.json, else ~/.fleet/_global/local-names.json). A repository other than
//! fab may admit an entry by number in its tracked admission file (.fab/private-names-admit, or the legacy
//! .helm/private-names-admit): `<entry number> <id> <reason>`, the id the first --admit-id-len hex digits of sha256(name);
//! fab's own repository (or a fork) never admits, and nothing admits a hit under fab/. The name is never printed: a refusal
//! names the path, the line, the entry number and the stand-in to write.
//!
//! NOT PORTED, AND REFUSED RATHER THAN DROPPED: the land-gated mode (a repository carrying the list audit
//! tests/test_no_private_names.py, whose own land gate reads the account's list and the release omit list): such a repository's
//! commit is UNKNOWN (exit 2), and the rail installer refuses to install there. Not carried: the advisory leg (warn-only), the
//! per-hit friction rows (the hook's trap counts the refusal once), and gen3's whole-file-revert advice. Exit 0, 1, 2 UNKNOWN.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::git::{self, show, Repo, GITLINK};

const TAG: &str = "[fab private-name]";
pub const SKIP_ENV: &str = "FAB_PRIVATE_NAME_SKIP";
pub const AUDIENCES: [&str; 3] = ["LOCAL", "TEAM", "WORLD"];
pub const AUDIENCE_KEY: &str = "fab.audience";
pub const LEGACY_AUDIENCE_KEY: &str = "helm.audience";
const PUBLIC_DIRS: [&str; 7] = ["fab/", "docs/", "tests/", "agents/", "bin/", "scripts/", "changes/"];
const TOP_DOC_PREFIXES: [&str; 4] = ["README", "LICENSE", "CHANGELOG", "CONTRIBUTING"];
const DOC_EXT: [&str; 3] = [".md", ".rst", ".txt"];
pub const ADMIT_FILE: &str = ".fab/private-names-admit";
const LEGACY_ADMIT_FILE: &str = ".helm/private-names-admit";
const FAB_PACKAGE_ROOT: &str = "fab/__init__.py";
pub const LIST_AUDIT: &str = "tests/test_no_private_names.py";
const LIST_AUDIT_FILE: &str = "test_no_private_names.py";
const NEVER_ADMITTED: &str = "fab/";
pub const ADMIT_ID_LEN: usize = 8;
const ID_MAX: usize = 64;
/// gen3 ENTRY_KINDS: what each list entry names, by position, picking the stand-in a refusal prints.
const ENTRY_KINDS: [&str; 12] = ["tool", "project", "project", "project", "host", "host", "project", "tool", "project", "project", "host", "host"];
const FAMILIES: [&str; 10] = ["claude", "codex", "gemini", "kimi", "qwen", "opencode", "hermes", "auggie", "gptoss", "opus"];

/// The local-names file this host's list is read from (gen3 _local_names_path, snapshot mode).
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

/// gen3 _names_from_file: the private-names key, each entry stripped and lower-cased; () for an absent or ill-shaped file.
pub fn names(repo: &Repo) -> Vec<String> {
    let Ok(raw) = fleetd_infra::fs::shared_target(&names_path(repo))
        .and_then(|path| fleetd_infra::fs::read_regular(&path)) else { return Vec::new() };
    let Ok(serde_json::Value::Object(table)) = serde_json::from_slice::<serde_json::Value>(&raw) else { return Vec::new() };
    let Some(serde_json::Value::Array(list)) = table.get("private-names") else { return Vec::new() };
    list.iter().filter_map(|v| v.as_str()).map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()).collect()
}

/// gen3 spans_in: (start, end, name) for each private name in one line, as character offsets: a whole word, or a hyphen
/// pair written with one '-', '.' or '_' between its two words.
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

/// gen3 public_bound: a path this repository publishes as source or documentation.
pub fn public_bound(rel: &str) -> bool {
    if PUBLIC_DIRS.iter().any(|d| rel.starts_with(d)) {
        return true;
    }
    if rel.contains('/') {
        return false;
    }
    let upper = rel.to_uppercase();
    let lower = rel.to_lowercase();
    TOP_DOC_PREFIXES.iter().any(|p| upper.starts_with(p)) || DOC_EXT.iter().any(|e| lower.ends_with(e))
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

/// gen3 staged_added + violations: every added line of a public-bound staged text file that names a list entry.
fn violations(repo: &Repo, names: &[String]) -> Result<Vec<Hit>, String> {
    let entries = git::staged_entries(repo)?;
    let blobs = git::index_blobs(repo)?;
    let asked: Vec<&git::Entry> = entries.iter()
        .filter(|e| public_bound(&git::rel(&e.path)) && blobs.get(&e.path).is_none_or(|(m, _)| m != GITLINK)).collect();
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
        // A rename or copy INTO a public-bound path adds every line it carries.
        let entered = matches!(e.status, 'R' | 'C') && e.old.as_ref().is_some_and(|o| !public_bound(&git::rel(o)));
        let ranges = if entered { None } else { git::diff_ranges(repo, e, &parents)? };
        for (i, line) in lines_of(&text).into_iter().enumerate() {
            let n = i + 1;
            if ranges.as_ref().is_some_and(|r| !r.iter().any(|(lo, hi)| *lo <= n && n <= *hi)) {
                continue;
            }
            let mut numbers: Vec<usize> = spans_in(line, names).iter().map(|(_, _, name)| entry(name, names)).collect();
            numbers.sort_unstable();
            numbers.dedup();
            out.extend(numbers.into_iter().map(|number| (rel.clone(), n, number, line.to_owned())));
        }
    }
    Ok(out)
}

/// gen3 land_gated: the list audit this repository carries (worktree, index or HEAD), or None.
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

/// gen3 admit_id: the first id_len hex digits of sha256(name), upper case.
pub fn admit_id(number: usize, names: &[String], id_len: usize) -> Option<String> {
    let name = names.get(number.checked_sub(1)?)?;
    Some(fleetd_infra::crypto::sha256_hex(name.as_bytes())[..id_len.min(ID_MAX)].to_uppercase())
}

/// gen3 parse_admission: entry number -> (line number, reason), or why the file does not say what it admits.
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

/// gen3 _fab_own: fab's own repository or a fork (the package root and the list audit now, or the audit ever in history).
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

/// gen3 _admission_selection: which admission file this repository reads.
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

/// gen3 admission: (admitted, notes, fab-own refusal) or why it is UNKNOWN.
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

/// gen3 shape: which rewrite fits the name at line[start..end] (character offsets).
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

/// gen3 cure: the stand-in to write for a name of `kind` in shape `form` on an added line of `rel`.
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

/// `fleetd commit-guard private-name --staged [--audience LOCAL|TEAM|WORLD] [--admit-file PATH] [--admit-id-len N]`.
pub fn main(args: &[String], repo: &Repo, err: &mut dyn Write) -> i32 {
    let (mut staged, mut audience, mut admit_file, mut id_len) = (false, "WORLD".to_owned(), None, Some(ADMIT_ID_LEN));
    let (mut it, mut stray) = (args.iter(), false);
    while let Some(w) = it.next() {
        match w.as_str() {
            "--staged" => staged = true,
            "--audience" => audience = it.next().map(|a| a.to_uppercase()).unwrap_or_default(),
            "--admit-file" => admit_file = it.next().cloned().filter(|a| !a.is_empty()),
            "--admit-id-len" => id_len = it.next().filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).and_then(|n| n.parse().ok()),
            _ => stray = true,
        }
    }
    let Some(id_len) = id_len.filter(|_| staged && !stray && AUDIENCES.contains(&audience.as_str())) else {
        let _ = writeln!(err, "usage: fleetd commit-guard private-name --staged [--audience LOCAL|TEAM|WORLD] [--admit-file PATH] [--admit-id-len N] (run by the fab pre-commit guard; cwd inside the repo)");
        return 2;
    };
    let Some(top) = repo.toplevel() else {
        let _ = writeln!(err, "{TAG} REFUSED: not inside a git work tree");
        return 2;
    };
    let repo = Repo { root: top, env: repo.env.clone() };
    refuse(&repo, &audience, admit_file.as_deref(), id_len, err)
}

/// gen3 refuse: 0 clean, skipped or every hit admitted, 1 refused, 2 UNKNOWN.
pub fn refuse(repo: &Repo, audience: &str, admit_file: Option<&str>, id_len: usize, err: &mut dyn Write) -> i32 {
    let gated = land_gated(repo);
    if audience != "WORLD" && gated.is_none() {
        return 0;
    }
    if let Some(audit) = gated {
        let _ = writeln!(err, "{TAG} REFUSED: staged private-name scan is UNKNOWN — this repository carries the list audit {}, whose land-gated scan (the account's list and the release omit list) has no native port; the commit is not judged, so it is refused rather than passed. One-commit owner override: {SKIP_ENV}=1", show(audit.as_bytes()));
        return 2;
    }
    let names = names(repo);
    if names.is_empty() {
        let _ = writeln!(err, "{TAG} WARNING: this host's local-names file lists no private names (the 'private-names' key is unset or the file is unreadable) — the rung scans nothing, and an empty list is not a clean scan");
    }
    let found = match violations(repo, &names) {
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
        for (start, end, name) in spans_in(text, &names) {
            if entry(&name, &names) != *number {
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
        assert!(public_bound("docs/a.md") && public_bound("README") && public_bound("notes.txt") && !public_bound("src/a.rs"));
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
}
