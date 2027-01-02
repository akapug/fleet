//! 1. a path under a never-track prefix (the shipped table below, plus the machine-local list
//!    `<fleet global>/never-track.txt` or `$FAB_NEVER_TRACK_LOCAL`);
//! 2. a private needle (`<fleet global>/private-needles.txt` or `$FAB_PRIVATE_NEEDLES`) in the PATH;
//! 3. bulk data: a blob over the 1 MiB ceiling, or bulk-shaped (archive/database magic, a WordPress export, a database dump,
//!    a browser-session snapshot), unless the published trunk already holds that blob or `.gitattributes` declares
//!    `fleet-bulk=ok` (or `=quotes` for source that quotes a dump or export);
//! 4. twenty or more distinct non-reserved e-mail addresses ADDED across the commit;
//! 5. a private needle in the CONTENT this commit adds, with the shared exemptions (the committing identity's own address;
//!    this private repository's own names via `rail_private_name::own_names_at`, matching `checks/pushed.go`; a line that
//!    carries a non-own needle no more often than a parent's copy).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use fleetd_infra::regex::Regex;
use fleetd_release::export::private_lists::{lower_bytes, parse_needle_forms, NeedleForm, NEEDLES_FILE};
pub use fleetd_release::export::private_lists::needle_shape;

use super::git::{self, Repo, GIT_TIMEOUT};

pub const BULK_ATTR: &str = "fleet-bulk";
const CORRECTED: &str = "corrected: ";
const PATHSPEC_MAGIC: &str = ":(top,literal)";
const BULK_CEILING: usize = 1 << 20;
const BULK_ADDRESSES: usize = 20;
const DUMP_ROWS: usize = 100;
const DUMP_ROW_SHARE: f64 = 0.5;
const SNIFF: usize = 1 << 16;
const TEMPLATE_DEPTH: usize = 8;
const NEVER_TRACK_FILE: &str = "never-track.txt";
const SOURCE_SUFFIXES: [&str; 24] = [".py", ".js", ".mjs", ".cjs", ".ts", ".tsx", ".jsx", ".go", ".rs", ".rb", ".java", ".kt", ".c", ".h",
    ".cc", ".cpp", ".hpp", ".cs", ".swift", ".sh", ".html", ".css", ".vue", ".svelte"];
const REGEX_SUFFIXES: [&str; 6] = [".js", ".mjs", ".cjs", ".ts", ".tsx", ".jsx"];
const REGEX_KEYWORDS: [&str; 14] = ["return", "typeof", "instanceof", "in", "of", "new", "delete", "void", "case", "do", "else", "yield",
    "await", "throw"];
const SQL_STATEMENTS: [&str; 28] = ["ALTER", "ANALYZE", "ATTACH", "BEGIN", "COMMIT", "COPY", "CREATE", "DELETE", "DETACH", "DROP", "END",
    "EXPLAIN", "GRANT", "INSERT", "LOCK", "PRAGMA", "REINDEX", "RELEASE", "REPLACE", "ROLLBACK", "SAVEPOINT", "SELECT", "SET",
    "TRUNCATE", "UPDATE", "VALUES", "VACUUM", "WITH"];
const WXR_MARKS: [&[u8]; 2] = [b"wp:wxr_version", b"wordpress.org/export/"];
const DUMP_MARKS: [&[u8]; 4] = [b"-- MySQL dump", b"-- PostgreSQL database dump", b"CREATE TABLE", b"INSERT INTO"];
const SHAPE_ARCHIVE: &str = "an archive or database file";
const SHAPE_WXR: &str = "a WordPress export (WXR)";
const SHAPE_DUMP: &str = "a database dump";
const SHAPE_SESSION: &str = "a browser-session snapshot";
const SELF_DECLARED: [&str; 2] = [SHAPE_WXR, SHAPE_DUMP];

pub const NEVER_TRACK: [(&str, &str); 5] = [
    ("agents/claudecode/skills/fleet-usage/", "irreducibly coupled to a PRIVATE project's MCP surface (its usage tool). Useless to a public installer and it leaks a private project name; no public-integration ruling covers it, unlike the deliberately-kept public deps."),
    ("evals/", "internal BUILD DOCUMENTS, not published artifacts: dated dogfood reports carrying kanban card ids, internal PRD paths under ~/.fleet, internal lane and branch names, and a verbatim owner quote about his private infrastructure and training-data plans. Nothing public links them (the ARCHITECTURE mention of evals/ describes fab's ~/.fleet/<project> shelves, a different thing entirely)."),
    ("agents/claudecode/skills/vendor-as-public/", "a CROSS-PROJECT process skill saturated with other private repos' names plus an internal spec provenance path pinned to a commit. A public fab installer does not need this repo's policy for vendoring into the owner's other private projects."),
    ("agents/claudecode/skills/x/", "a cross-project skill citing internal incidents and ISSUE NUMBERS from private repos as its worked examples."),
    (".local/", "the repo's local-only shelf: owner pages (<repo>/.local/reports/<slug>-<date>.html, opened in Orca's built-in browser instead of a Claude Artifact, which binds to one account) and other working notes that carry internal state and must never enter history."),
];

const PRE_EXISTING: &str = " — ALREADY IN HEAD, so this commit is not the leak and is NOT blocked. It needs its own scrub commit; until then this line prints on every commit that touches the file.";

fn pre_existing(parents: usize) -> String {
    if parents < 2 { PRE_EXISTING.to_owned() } else { PRE_EXISTING.replacen("ALREADY IN HEAD", "ALREADY IN A PARENT OF THIS MERGE", 1) }
}

/// The commit guard setting beside the other commitguard ones (`commit_guard.edit_checks_timeout_s`, shipped in
/// `shipped_fab.json`): how many files of HEAD a needle already standing there may hold before its per-file note
/// collapses to ONE line for the needle, said at most once a day for the repository. Shipped 20.
const PRE_EXISTING_NOTE_FILES: &str = "commit_guard.pre_existing_note_files";
const PRE_EXISTING_NOTE_FILES_SHIPPED: usize = 20;

/// The setting as this fleet reads it: a host or project override, else the shipped 20. A settings authority that
/// does not read falls back to the shipped number — the quieting is a note, never a door.
fn pre_existing_note_files(repo: &Repo) -> usize {
    let global = repo_fleet_global(repo);
    let home = repo.var("FAB_HOME").map_or_else(|| global.parent().unwrap_or(&global).to_path_buf(), PathBuf::from);
    let read = || fleetd_store::settings::products::Product::fab(&home, Some(&global), fleetd_store::settings::catalog::Catalog::shipped_fab())
        .lookup(PRE_EXISTING_NOTE_FILES, None)
        .and_then(|(v, _)| match v {
            fleetd_infra::pyjson::PyJson::Int(digits) => digits.parse::<usize>().ok(),
            _ => None,
        });
    read().unwrap_or(PRE_EXISTING_NOTE_FILES_SHIPPED).max(1)
}

/// How many files of HEAD carry `needle`: ONE `git grep -l` per needle, its word on stdin so no argv carries it.
/// None where HEAD cannot be read (no commit yet, a timeout): the per-file line then stays, never the quieting.
fn head_files_holding(repo: &Repo, needle: &str) -> Option<usize> {
    let out = repo.git_in(&["grep", "-l", "-i", "-F", "-f", "-", "HEAD"], Some(needle.as_bytes()));
    (out.rc == Some(0)).then(|| out.text().lines().filter(|l| !l.trim().is_empty()).count())
}

/// Whether this repository is KNOWN AS private, by the one reading `rail_private_name::own_names_at` makes before it
/// will call a name the repository's own: an audience of LOCAL or TEAM, or none at all, and no remote whose address
/// this fleet knows to be public. Where the reading cannot be made the repository is NOT known private, and the
/// per-file line stays exactly as it was — the quieting is a note, never a door.
fn known_private(repo: &Repo) -> bool {
    let said = repo.git_local(&["config", "--local", "--get", "fab.audience"]);
    let private = match said.rc {
        Some(0) => ["LOCAL", "TEAM"].iter().any(|a| said.text().trim().eq_ignore_ascii_case(a)),
        Some(1) => true,
        _ => false,
    };
    if !private {
        return false;
    }
    let remotes = repo.git_local(&["config", "--local", "--get-regexp", r"^remote\..*\.(push)?url$"]);
    matches!(remotes.rc, Some(0 | 1))
        && !remotes.text().lines().filter_map(|l| l.split_once(' ')).any(|(_, url)| crate::commitguard::hostpath::known_public(repo, url))
}

/// This repository's stamp of the day the quieted line for `needle_index` last printed (its git common dir, so every
/// work tree of one repository shares it, and each needle gets its own stamp). None where the repo has no git dir.
fn quiet_stamped_today(repo: &Repo, needle_index: usize) -> Option<PathBuf> {
    let store = repo.dirs().map(|(_, common)| common)?;
    let name = store.to_string_lossy().chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' }).collect::<String>();
    let at = today_ymd();
    Some(repo_fleet_global(repo).join("never-track-quiet").join(format!("{name}.n{needle_index}.{at}")))
}

/// UTC calendar date as `YYYY-MM-DD` for an epoch second count.
fn ymd_from_secs(secs: i64) -> String {
    let (y, m, d) = fleetd_infra::time::civil_from_days(secs.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

/// Today's date as YYYY-MM-DD, UTC.
fn today_ymd() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    ymd_from_secs(secs)
}

fn repo_fleet_global(repo: &Repo) -> PathBuf {
    repo.var("FLEET_HOME").filter(|v| !v.is_empty()).map_or_else(fleet_global, |home| Path::new(&home).join("_global"))
}

pub fn fleet_global() -> PathBuf {
    let home = std::env::var_os("FLEET_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".fleet"));
    home.join("_global")
}

fn name_file(repo: &Repo, variable: &str, name: &str) -> PathBuf {
    repo.var(variable).map(PathBuf::from).unwrap_or_else(|| fleet_global().join(name))
}

fn name_lines(text: &str) -> Vec<String> {
    text.lines().map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_owned).collect()
}

pub fn never_track_set(repo: &Repo) -> (Vec<(String, String)>, PathBuf) {
    let path = name_file(repo, "FAB_NEVER_TRACK_LOCAL", NEVER_TRACK_FILE);
    let why = format!("listed in the machine-local never-track file {}", path.display());
    // fail-open-allow: missing or unreadable local path additions leave the shipped path table in place.
    let mut table: Vec<(String, String)> = fleetd_infra::fs::read_regular(&path).ok()
        .map(|bytes| name_lines(&String::from_utf8_lossy(&bytes))).unwrap_or_default().into_iter().map(|l| (l, why.clone())).collect();
    let mut seen = BTreeSet::new();
    table.retain(|(k, _)| seen.insert(k.clone()));
    for (prefix, why) in NEVER_TRACK {
        match table.iter_mut().find(|(k, _)| k == prefix) {
            Some(row) => row.1 = why.to_owned(),
            None => table.push((prefix.to_owned(), why.to_owned())),
        }
    }
    (table, path)
}

fn private_needles(repo: &Repo) -> Result<(Vec<String>, PathBuf), String> {
    let path = name_file(repo, "FAB_PRIVATE_NEEDLES", NEEDLES_FILE);
    let needles = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => name_lines(std::str::from_utf8(&bytes)
            .map_err(|_| format!("the private needle file {} is not UTF-8", path.display()))?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!("the private needle file {} is MISSING — refusing rather than scanning for nothing. Create it (one entry per line, '#' comments; an EMPTY file declares this machine has none) or point $FAB_PRIVATE_NEEDLES at one", path.display()));
        }
        Err(e) => return Err(format!("the private needle file {} cannot be read ({:?})", path.display(), e.kind())),
    };
    Ok((needles, path))
}

fn loose_note(path: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).ok()?.permissions().mode();
    (mode & 0o077 != 0).then(|| format!("note: {} carries group or other permissions (mode {:o}) and it lists what this guard keeps private; chmod 600 it", path.display(), mode & 0o777))
}

fn rewrite(shape: &str) -> &'static str {
    match shape {
        "path" => "write ~ or $HOME instead of the absolute path (a service unit reads it from an EnvironmentFile kept outside the tree)",
        "address" => "use a reserved example address (someone@example.com), or read it from an EnvironmentFile or config kept outside the tree",
        _ => "say what it stood for without naming it, or use a reserved example name (example, alice)",
    }
}

fn lower(b: &[u8]) -> Vec<u8> {
    b.to_ascii_lowercase()
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

fn form_hit(forms: &[NeedleForm], number: usize, folded: &[u8]) -> bool {
    forms.iter().any(|(n, bytes, _)| *n == number && contains(folded, bytes))
}

fn offsets(text: &str, needle: &str) -> Vec<usize> {
    let t: Vec<char> = text.chars().flat_map(|c| c.to_lowercase()).collect();
    let n: Vec<char> = needle.chars().flat_map(|c| c.to_lowercase()).collect();
    if n.is_empty() || n.len() > t.len() {
        return Vec::new();
    }
    (0..=t.len() - n.len()).filter(|&i| t[i..i + n.len()] == n[..]).collect()
}

fn needle_spans(full: &[u8], added: Option<&[u8]>, needle: &str) -> Vec<(usize, usize, usize)> {
    let nb = lower_bytes(needle.as_bytes());
    let lines: Option<BTreeSet<&[u8]>> = added.map(|a| a.split(|b| *b == b'\n').collect());
    let mut spans = Vec::new();
    for (n, line) in full.split(|b| *b == b'\n').enumerate() {
        if !contains(&lower_bytes(line), &nb) || lines.as_ref().is_some_and(|l| !l.contains(line)) {
            continue;
        }
        let text = String::from_utf8_lossy(line);
        for at in offsets(&text, needle) {
            spans.push((n + 1, at + 1, at + needle.chars().count()));
        }
    }
    spans
}

fn private_needle_count(blob: &[u8], form: &NeedleForm) -> usize {
    let needle = String::from_utf8_lossy(&form.1);
    offsets(&String::from_utf8_lossy(blob), &needle).len()
}

fn identity_emails(repo: &Repo) -> BTreeSet<String> {
    let mut emails = BTreeSet::new();
    for var in ["GIT_COMMITTER_IDENT", "GIT_AUTHOR_IDENT"] {
        let o = repo.git(&["var", var]);
        let t = o.text();
        if let (true, Some(open)) = (o.ok(), t.find('<')) {
            if let Some(close) = t[open + 1..].find('>') {
                let inner = &t[open + 1..open + 1 + close];
                if !inner.is_empty() && !inner.contains('<') {
                    emails.insert(inner.to_owned());
                }
            }
        }
    }
    emails
}

// The fixed patterns of the bulk shapes, each compiled once: they judge every staged blob, and compiling them for each one was
// most of what a merge of many lanes cost at the commit.
static SQL_COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"--[^\n]*").expect("fixed pattern"));
static SQL_FIRST_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*([A-Za-z_]+)").expect("fixed pattern"));
static ROW_INSERT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^[ \t]*INSERT[ \t]+(?:IGNORE[ \t]+)?INTO\b").expect("fixed pattern"));
static ROW_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r";[ \t]*(?:\r?\n|\z)").expect("fixed pattern"));
static ROW_VALUES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bVALUES\b").expect("fixed pattern"));
static ROW_GAP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\)\s*,\s*\(").expect("fixed pattern"));
static ROW_COPY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?im)^[ \t]*COPY\b[^\n;]*\bFROM[ \t]+stdin\b[^\n]*\n").expect("fixed pattern"));
static ROW_COPY_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\\\.[ \t]*$").expect("fixed pattern"));
static SOURCE_ASSIGNS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b[A-Za-z_$][\w$]*\s*(?:[=(]|:=)").expect("fixed pattern"));

type Payload = (Vec<u8>, Option<Vec<u8>>);

struct View<'a> {
    repo: &'a Repo,
    parents: Vec<String>,
    entries: Vec<(String, String, String)>,
    trees: BTreeMap<String, BTreeMap<String, String>>,
    /// Every staged blob by oid, and against each parent the patch of each path that commit adds to: read in one git each, so a
    /// commit of many files starts no git for each one.
    blobs: BTreeMap<String, Vec<u8>>,
    patches: BTreeMap<String, git::Patches>,
}

impl<'a> View<'a> {
    /// `credit`: the commits whose files are published. A file staged as one of them holds it is left out, and counted.
    fn new(repo: &'a Repo, parents: &[String], credit: &[(String, String)]) -> Result<(View<'a>, usize), String> {
        let o = repo.git(&["diff", "--cached", "--raw", "-z", "--no-abbrev", "--diff-filter=ACMRT"]);
        if !o.ok() {
            return Err(format!("git diff --cached failed: {}", o.err_text()));
        }
        let text = o.text();
        let fields: Vec<&str> = text.split('\0').collect();
        let (mut entries, mut i) = (Vec::new(), 0);
        while i < fields.len() && !fields[i].is_empty() {
            let meta: Vec<&str> = fields[i].split(' ').collect();
            if meta.len() < 5 {
                return Err("git diff --raw record is malformed".into());
            }
            let step = if meta[4].starts_with(['R', 'C']) { 3 } else { 2 };
            let Some(rel) = fields.get(i + step - 1) else { return Err("git diff --raw record is truncated".into()) };
            entries.push(((*rel).to_owned(), meta[1].to_owned(), meta[3].to_owned()));
            i += step;
        }
        let mut view = View { repo, parents: parents.to_vec(), entries, trees: BTreeMap::new(), blobs: BTreeMap::new(), patches: BTreeMap::new() };
        for p in parents {
            view.tree(p)?;
        }
        let staged = view.entries.len();
        for (r, _) in credit {
            if view.entries.is_empty() {
                break;
            }
            view.tree(r)?;
            let held = &view.trees[r];
            view.entries.retain(|(rel, _, oid)| held.get(rel) != Some(oid));
        }
        let skipped = staged - view.entries.len();
        view.blobs = git::batch_blobs(repo, &view.entries.iter().map(|(_, _, o)| o.clone()).collect())?;
        let own: Vec<&str> = view.entries.iter().filter(|(r, _, o)| view.blobs.contains_key(o) && !view.whole_in_a_parent(r, o)).map(|(r, _, _)| r.as_str()).collect();
        let bases: Vec<&str> = if parents.len() < 2 { vec![""] } else { parents.iter().map(String::as_str).collect() };
        let patches = bases.iter().map(|b| Ok(((*b).to_owned(), git::staged_patches(repo, b, &own)?))).collect::<Result<_, String>>()?;
        view.patches = patches;
        Ok((view, skipped))
    }

    /// A merge's file that a parent holds as it is staged: the merge adds no line to it.
    fn whole_in_a_parent(&self, rel: &str, oid: &str) -> bool {
        self.parents.len() > 1 && self.parents.iter().any(|p| self.trees.get(p).and_then(|t| t.get(rel)).is_some_and(|o| o == oid))
    }

    fn tree(&mut self, reference: &str) -> Result<&BTreeMap<String, String>, String> {
        if !self.trees.contains_key(reference) {
            let o = self.repo.git(&["ls-tree", "-r", "-t", "-z", "--full-tree", reference]);
            if !o.ok() {
                return Err(format!("git ls-tree {reference} failed: {}", o.err_text()));
            }
            let mut tree = BTreeMap::new();
            for item in o.out.split(|b| *b == 0).filter(|i| !i.is_empty()) {
                let Some(tab) = item.iter().position(|b| *b == b'\t') else { continue };
                let meta = String::from_utf8_lossy(&item[..tab]);
                if let Some(oid) = meta.split(' ').nth(2) {
                    tree.insert(git::rel(&item[tab + 1..]), oid.to_owned());
                }
            }
            self.trees.insert(reference.to_owned(), tree);
        }
        Ok(&self.trees[reference])
    }

    fn oid(&self, rel: &str) -> Option<&str> {
        self.entries.iter().find(|(r, _, _)| r == rel).map(|(_, _, o)| o.as_str())
    }

    fn in_parents(&mut self, refs: &[String], rel: &str) -> Result<bool, String> {
        for r in refs {
            if self.tree(r)?.contains_key(rel) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn payload(&mut self, rel: &str) -> Result<Option<Payload>, String> {
        let Some(oid) = self.oid(rel).map(str::to_owned) else { return Ok(None) };
        let Some(full) = self.blobs.get(&oid).cloned() else { return Ok(None) };
        let added_for = |base: &str| -> Result<Option<Vec<u8>>, String> {
            match self.patches.get(base).and_then(|of| of.get(rel)) {
                Some(patch) => Ok(git::parse_added(patch)),
                None => Ok(git::parse_added(&git::staged_patch(self.repo, base, &[rel])?)),
            }
        };
        if self.parents.len() < 2 {
            return Ok(Some((full, added_for("")?)));
        }
        if self.whole_in_a_parent(rel, &oid) {
            return Ok(Some((full, Some(Vec::new()))));
        }
        let mut per = Vec::new();
        for p in &self.parents {
            if let Some(lines) = added_for(p)? {
                per.push(if lines.is_empty() { Vec::new() } else { lines.split(|b| *b == b'\n').map(<[u8]>::to_vec).collect() });
            }
        }
        Ok(Some((full, git::intersect_added(&per))))
    }
}

fn lex(text: &[char], mut i: usize, in_expr: bool, depth: usize, hash_comments: bool, regex: bool) -> Option<(usize, String, usize)> {
    let (mut code, mut stack, mut strings) = (String::new(), Vec::new(), 0usize);
    let (mut value, mut word) = (false, String::new());
    let n = text.len();
    let starts = |at: usize, s: &str| s.chars().enumerate().all(|(k, c)| text.get(at + k) == Some(&c));
    while i < n {
        let c = text[i];
        if in_expr && c == '}' && stack.is_empty() {
            return Some((i + 1, code, strings));
        }
        if (hash_comments && c == '#') || starts(i, "//") {
            i = (i..n).find(|&k| text[k] == '\n').unwrap_or(n);
            code.push('\n');
            continue;
        }
        if starts(i, "/*") {
            let end = (i + 2..n.saturating_sub(1)).find(|&k| text[k] == '*' && text[k + 1] == '/')?;
            code.push(' ');
            i = end + 2;
            continue;
        }
        if c == '"' || c == '\'' || c == '`' {
            let triple: String = text[i..(i + 3).min(n)].iter().collect();
            let quote: Vec<char> = if triple == "\"\"\"" || triple == "'''" { triple.chars().collect() } else { vec![c] };
            i += quote.len();
            let at_quote = |k: usize| quote.iter().enumerate().all(|(j, q)| text.get(k + j) == Some(q));
            while i < n && !at_quote(i) {
                if c == '`' && starts(i, "${") {
                    if depth >= TEMPLATE_DEPTH {
                        return None;
                    }
                    let (end, inner, inner_strings) = lex(text, i + 2, true, depth + 1, hash_comments, regex)?;
                    i = end;
                    code.push(' ');
                    code.push_str(&inner);
                    code.push(' ');
                    strings += inner_strings;
                    continue;
                }
                if text[i] == '\\' {
                    i += 2;
                } else if text[i] == '\n' && quote.len() == 1 && c != '`' {
                    return None;
                } else {
                    i += 1;
                }
            }
            if i >= n {
                return None;
            }
            i += quote.len();
            strings += 1;
            code.push(' ');
            value = true;
            word.clear();
            continue;
        }
        if regex && c == '/' && i > 0 && text[i - 1] == '<' {
            code.push(c);
            value = false;
            word.clear();
            i += 1;
            continue;
        }
        if regex && c == '/' && (!value || REGEX_KEYWORDS.contains(&word.as_str())) {
            i += 1;
            let mut in_class = false;
            let mut closed = false;
            while i < n {
                let ch = text[i];
                if ch == '\\' {
                    i += 2;
                    continue;
                }
                if ch == '\n' {
                    return None;
                }
                if in_class {
                    if ch == ']' {
                        in_class = false;
                    }
                } else if ch == '[' {
                    in_class = true;
                } else if ch == '/' {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return None;
            }
            code.push(' ');
            value = true;
            word.clear();
            continue;
        }
        if "([{".contains(c) {
            stack.push(c);
        }
        if ")]}".contains(c) {
            let open = match c { ')' => '(', ']' => '[', _ => '{' };
            if stack.pop() != Some(open) {
                return None;
            }
        }
        code.push(c);
        if c == ' ' || c == '\t' || c == '\r' || c == '\n' {
        } else if c.is_alphanumeric() || c == '_' || c == '$' {
            if value { word.push(c) } else { word = c.to_string() }
            value = true;
        } else if ")]}".contains(c) {
            value = true;
            word.clear();
        } else if (c == '+' || c == '-') && value && text.get(i + 1) == Some(&c) {
            code.push(c);
            i += 1;
        } else {
            value = false;
            word.clear();
        }
        i += 1;
    }
    if in_expr || !stack.is_empty() {
        return None;
    }
    Some((i, code, strings))
}

fn suffix_of(rel: &str) -> String {
    let low = rel.to_lowercase();
    let name = low.rsplit('/').next().unwrap_or(&low);
    match name.rfind('.') {
        Some(0) | None => String::new(),
        Some(i) => name[i..].to_owned(),
    }
}

fn sql_source(rel: &str, blob: &[u8]) -> bool {
    let suffix = suffix_of(rel);
    if !SOURCE_SUFFIXES.contains(&suffix.as_str()) || blob.len() > BULK_CEILING || blob.contains(&0) || suffix == ".py" {
        return false;
    }
    let Ok(text) = std::str::from_utf8(blob.strip_prefix(b"\xef\xbb\xbf").unwrap_or(blob)) else { return false };
    let chars: Vec<char> = text.chars().collect();
    let Some((_end, code, strings)) = lex(&chars, 0, false, 0, suffix == ".rb" || suffix == ".sh", REGEX_SUFFIXES.contains(&suffix.as_str()))
    else {
        return false;
    };
    if DUMP_MARKS[2..].iter().any(|m| code.contains(std::str::from_utf8(m).unwrap_or(""))) {
        return false;
    }
    if code.trim().is_empty() {
        return strings == 0;
    }
    let code = SQL_COMMENT.replace_all(&code, "").into_owned();
    for statement in code.split(';') {
        if let Some(w) = SQL_FIRST_WORD.captures(statement).and_then(|c| c.get(1)) {
            if SQL_STATEMENTS.contains(&w.as_str().to_uppercase().as_str()) {
                return false;
            }
        }
    }
    SOURCE_ASSIGNS.is_match(&code)
}

fn data_rows(blob: &[u8]) -> (usize, usize) {
    let text = String::from_utf8_lossy(&blob[..blob.len().min(BULK_CEILING)]).into_owned();
    let (mut rows, mut size, mut at) = (0usize, 0usize, 0usize);
    while let Some(start) = ROW_INSERT.find_at(&text, at) {
        at = ROW_END.find_at(&text, start.end()).map_or(text.len(), |e| e.end());
        if let Some(v) = ROW_VALUES.find_at(&text[..at], start.end()) {
            rows += 1 + ROW_GAP.find_iter(&text[v.end()..at]).count();
            size += at - start.start();
        }
        if at <= start.start() {
            break;
        }
    }
    at = 0;
    while let Some(start) = ROW_COPY.find_at(&text, at) {
        let end = ROW_COPY_END.find_at(&text, start.end());
        at = end.map_or(text.len(), |e| e.end());
        let stop = end.map_or(at, |e| e.start());
        rows += text[start.end()..stop].matches('\n').count();
        size += at - start.start();
        if at <= start.start() {
            break;
        }
    }
    (rows, size)
}

fn bulk_rows(blob: &[u8]) -> bool {
    let (rows, size) = data_rows(blob);
    rows >= DUMP_ROWS && (size as f64) >= DUMP_ROW_SHARE * (blob.len().min(BULK_CEILING) as f64)
}

pub fn bulk_shape(rel: &str, blob: &[u8], waived: &[&str]) -> Option<&'static str> {
    let head = &blob[..blob.len().min(SNIFF)];
    let magic: [&[u8]; 5] = [b"PK\x03\x04", b"\x1f\x8b", b"SQLite format 3\x00", b"7z\xbc\xaf\x27\x1c", b"BZh"];
    let hit = |reason: &str| -> bool {
        match reason {
            SHAPE_ARCHIVE => magic.iter().any(|m| head.starts_with(m)) || blob.get(257..262) == Some(b"ustar"),
            SHAPE_WXR => WXR_MARKS.iter().any(|m| contains(head, m)),
            SHAPE_DUMP => DUMP_MARKS[..2].iter().any(|m| contains(head, m)) || (bulk_rows(blob) && !sql_source(rel, blob)),
            _ => format!("/{rel}").contains("/.playwright-mcp/"),
        }
    };
    [SHAPE_ARCHIVE, SHAPE_WXR, SHAPE_DUMP, SHAPE_SESSION].into_iter().find(|reason| !waived.contains(reason) && hit(reason))
}

fn reserved_address(addr: &[u8]) -> bool {
    let at = addr.iter().rposition(|b| *b == b'@').map_or(0, |i| i + 1);
    let mut domain = lower(&addr[at..]);
    while domain.last() == Some(&b'.') {
        domain.pop();
    }
    let tld = domain.rsplit(|b| *b == b'.').next().unwrap_or(&[]);
    if [&b"example"[..], b"test", b"invalid", b"localhost"].contains(&tld) {
        return true;
    }
    [&b"example.com"[..], b"example.net", b"example.org"].iter().any(|d| domain == *d || domain.ends_with(&[b".", *d].concat()))
}

fn addresses_in(added: &[u8]) -> BTreeSet<Vec<u8>> {
    let local_ok = |c: u8| c.is_ascii_alphanumeric() || b"._%+-".contains(&c);
    let mut seen = BTreeSet::new();
    for (at, _) in added.iter().enumerate().filter(|(_, b)| **b == b'@') {
        let lo = at.saturating_sub(64);
        let mut start = at;
        while start > lo && local_ok(added[start - 1]) {
            start -= 1;
        }
        if start == at {
            continue;
        }
        if let Some(domain) = domain_at(&added[at + 1..]) {
            seen.insert(lower(&[&added[start..at], b"@", domain].concat()));
        }
    }
    seen
}

fn domain_at(s: &[u8]) -> Option<&[u8]> {
    let label = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    let mut labels: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    loop {
        let start = i;
        while i < s.len() && label(s[i]) && i - start < 63 {
            i += 1;
        }
        if i == start {
            break;
        }
        labels.push((start, i));
        if i < s.len() && s[i] == b'.' && labels.len() < 10 {
            i += 1;
        } else {
            break;
        }
    }
    for k in (2..=labels.len()).rev() {
        let (ts, te) = labels[k - 1];
        let tld = &s[ts..te];
        if !(2..=24).contains(&tld.len()) || !tld.iter().all(u8::is_ascii_alphabetic) {
            continue;
        }
        if s.get(te).is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'.' || *b == b'-') {
            continue;
        }
        return Some(&s[..te]);
    }
    None
}

fn bulk_declaration(repo: &Repo, rel: &str, notes: &mut Vec<String>) -> Option<&'static str> {
    let (gitdir, common) = repo.dirs()?;
    let index = std::env::var_os("GIT_INDEX_FILE").map(PathBuf::from).unwrap_or_else(|| gitdir.join("index"));
    let objfmt = repo.git(&["config", "--get", "extensions.objectformat"]).text().trim().to_owned();
    let sandbox = std::env::temp_dir().join(format!("fleet-attr-{}-{}", std::process::id(), rel.len() ^ (rel.as_ptr() as usize)));
    let made = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(sandbox.join("refs"))?;
        std::fs::create_dir_all(sandbox.join("objects"))?;
        std::fs::write(sandbox.join("HEAD"), "ref: refs/heads/main\n")?;
        let mut config = format!("[core]\n\trepositoryformatversion = {}\n", if objfmt.is_empty() { "0" } else { "1" });
        if !objfmt.is_empty() {
            config.push_str(&format!("[extensions]\n\tobjectformat = {objfmt}\n"));
        }
        std::fs::write(sandbox.join("config"), config)?;
        for entry in std::fs::read_dir(&gitdir)?.flatten() {
            if entry.file_name().to_string_lossy().starts_with("sharedindex.") {
                std::os::unix::fs::symlink(entry.path(), sandbox.join(entry.file_name()))?;
            }
        }
        Ok(())
    })();
    let answer = made.as_ref().ok().map(|_| {
        let mut env: Vec<(String, String)> = Vec::new();
        for (k, _) in std::env::vars() {
            if k.starts_with("GIT_") && k != "GIT_CEILING_DIRECTORIES" {
                env.push((k, String::new()));
            }
        }
        let mut cmd = std::process::Command::new("git");
        cmd.args(["-c", "core.attributesFile=/dev/null", "check-attr", "--cached", BULK_ATTR, "--", rel]).current_dir(&repo.root);
        for (k, _) in &env {
            cmd.env_remove(k);
        }
        for (k, v) in &repo.env {
            if !k.starts_with("GIT_") || k == "GIT_CONFIG_GLOBAL" || k == "GIT_CONFIG_NOSYSTEM" {
                cmd.env(k, v);
            }
        }
        cmd.env("GIT_DIR", &sandbox).env("GIT_WORK_TREE", &repo.root).env("GIT_INDEX_FILE", &index)
            .env("GIT_OBJECT_DIRECTORY", common.join("objects")).env("GIT_ATTR_NOSYSTEM", "1");
        fleetd_infra::child::bounded(&mut cmd, None, GIT_TIMEOUT).ok()
    });
    let _ = std::fs::remove_dir_all(&sandbox);
    let done = answer.flatten();
    let Some(done) = done.as_ref().filter(|d| d.ok()) else {
        let why = match (&made, &done) {
            (Err(e), _) => e.to_string(),
            (_, Some(d)) => d.err_text(),
            _ => "did not run".to_owned(),
        };
        notes.push(format!("note: {rel} — the staged-attributes sandbox could not decide {BULK_ATTR} (git: {}); treated as NOT declared", done_err(Some(why.trim().to_owned()))));
        return None;
    };
    let out = done.out_text();
    let value = out.rsplit(':').next().unwrap_or("").trim().to_owned();
    match value.as_str() {
        "set" | "ok" => Some("ok"),
        "quotes" => Some("quotes"),
        "unspecified" | "unset" => None,
        other => {
            notes.push(format!("note: {rel} — {BULK_ATTR}={other} is not a value this guard knows (ok | quotes); treated as NOT declared"));
            None
        }
    }
}

fn done_err(why: Option<String>) -> String {
    why.unwrap_or_default().chars().take(120).collect()
}

fn parent_blob(repo: &Repo, r: &str, rel: &str) -> Option<Vec<u8>> {
    git::blob(repo, &format!("{r}:{rel}"))
}

fn already_over(repo: &Repo, parents: &[String], rel: &str) -> bool {
    parents.iter().any(|r| {
        let o = repo.git(&["cat-file", "-s", &format!("{r}:{rel}")]);
        o.ok() && o.text().trim().parse::<usize>().is_ok_and(|n| n > BULK_CEILING)
    })
}

fn already_shaped(repo: &Repo, parents: &[String], rel: &str, shape: &str, waived: &[&str]) -> bool {
    parents.iter().any(|r| parent_blob(repo, r, rel).is_some_and(|b| bulk_shape(rel, &b, waived) == Some(shape)))
}

fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn mib(n: usize) -> String {
    format!("{:.1} MiB", n as f64 / (1u64 << 20) as f64)
}

fn size_finding(rel: &str, size: usize) -> String {
    let (amount, ceiling) = if size <= BULK_CEILING * 11 / 10 {
        (format!("{}-byte", thousands(size)), format!("{} bytes, over by {}", thousands(BULK_CEILING), thousands(size - BULK_CEILING)))
    } else {
        (mib(size), mib(BULK_CEILING))
    };
    if SOURCE_SUFFIXES.iter().any(|s| rel.to_lowercase().ends_with(s)) {
        return format!("{rel} — a {amount} source file (ceiling {ceiling}): split the module; until the split lands, declare `{rel} {BULK_ATTR}=ok` in .gitattributes naming the split task");
    }
    format!("{rel} — a {amount} blob (ceiling {ceiling}): not source")
}

type BulkFindings = (Vec<String>, Vec<String>, BTreeSet<Vec<u8>>);

fn bulk_findings(repo: &Repo, rel: &str, full: &[u8], added: &[u8], new_path: bool, notes: &mut Vec<String>, parents: &[String]) -> Result<BulkFindings, String> {
    let mut hits: Vec<(bool, String)> = Vec::new();
    if full.len() > BULK_CEILING {
        hits.push((new_path || !already_over(repo, parents, rel), size_finding(rel, full.len())));
    }
    let shape = bulk_shape(rel, full, &[]);
    if let Some(shape) = shape {
        hits.push((new_path || !already_shaped(repo, parents, rel, shape, &[]), format!("{rel} — its content is {shape}")));
    }
    let addrs: BTreeSet<Vec<u8>> = addresses_in(added).into_iter().filter(|a| !reserved_address(a)).collect();
    if hits.is_empty() && addrs.is_empty() {
        return Ok((Vec::new(), Vec::new(), BTreeSet::new()));
    }
    let declared = bulk_declaration(repo, rel, notes);
    if declared == Some("ok") {
        let kept = hits.iter().map(|(_, t)| format!("{} — declared {BULK_ATTR}=ok in .gitattributes, so it lands (a tracked decision; revisit it if the file changed purpose)",
            t.split(" — ").next().unwrap_or(t))).collect();
        return Ok((Vec::new(), kept, BTreeSet::new()));
    }
    let mut waived = Vec::new();
    if let (Some("quotes"), Some(shape)) = (declared, shape.filter(|s| SELF_DECLARED.contains(s))) {
        hits.retain(|(_, t)| !t.ends_with(shape));
        waived.push(format!("{rel} — declared {BULK_ATTR}=quotes in .gitattributes: source that quotes {shape}; the ceiling, magic bytes and addresses still judge it"));
        if let Some(rest) = bulk_shape(rel, full, &SELF_DECLARED) {
            hits.push((new_path || !already_shaped(repo, parents, rel, rest, &SELF_DECLARED), format!("{rel} — its content is {rest}")));
        }
    }
    let pre = pre_existing(parents.len());
    let violations = hits.iter().filter(|(adds, _)| *adds).map(|(_, t)| format!("{t}, ADDED BY THIS COMMIT")).collect();
    let mut kept = waived;
    kept.extend(hits.iter().filter(|(adds, _)| !*adds).map(|(_, t)| format!("{t}{pre}")));
    Ok((violations, kept, addrs))
}

fn needle_census(needles: &[String]) -> String {
    let total = needles.len();
    let has_addr = needles.iter().any(|n| n.contains('@'));
    let has_path = needles.iter().any(|n| n.contains('/') || n.starts_with('~'));
    let mut absent = Vec::new();
    if !has_addr {
        absent.push("address-shaped (@)");
    }
    if !has_path {
        absent.push("path-shaped");
    }
    if absent.is_empty() {
        return format!("note: {total} private needles loaded — address and path shapes present (guard is not obviously thin)");
    }
    format!("note: {total} private needles loaded — shape census: no {} among them; the guard is armed against what IS listed but cannot see what shape-class is missing", absent.join(" and no "))
}

/// The scan's answer: (violations, notes, offending paths, rewrite lines).
pub struct Scan {
    pub violations: Vec<String>,
    pub notes: Vec<String>,
    pub paths: Vec<String>,
    pub rewrites: Vec<String>,
}

pub fn scan(repo: &Repo) -> Result<Scan, String> {
    let (needles, needles_path) = private_needles(repo)?;
    let needle_forms = parse_needle_forms(&needles.join("\n"), "");
    let (never_track, local_path) = never_track_set(repo);
    let shown = needles_path.display().to_string();
    let (mut violations, mut notes, mut paths, mut rewrites) = (Vec::new(), Vec::new(), Vec::<String>::new(), Vec::new());
    let idents = if needles.iter().any(|n| n.contains('@')) { identity_emails(repo) } else { BTreeSet::new() };
    let offending = |p: &str, paths: &mut Vec<String>| {
        if !paths.iter().any(|x| x == p) {
            paths.push(p.to_owned());
        }
    };
    for private in [&needles_path, &local_path] {
        if let Some(loose) = loose_note(private) {
            notes.push(loose);
        }
    }
    let mut addresses: BTreeMap<String, BTreeSet<Vec<u8>>> = BTreeMap::new();
    let parents = git::commit_parents(repo);
    let mut own_names: Option<super::rail_private_name::OwnNames> = None;
    if parents.len() > 1 {
        notes.push(format!("note: merge in progress — added-ness is measured against all {} parents ({}), so content any parent already carries is not this commit's; a blob's size and bulk shape are measured against HEAD ({}), the branch the merge lands on, and against the published trunk",
            parents.len(), parents.iter().map(|p| &p[..p.len().min(12)]).collect::<Vec<_>>().join(", "), &parents[0][..parents[0].len().min(12)]));
    }
    let bulk_base: Vec<String> = parents.iter().take(1).cloned().collect();
    let (credit, uncredited) = git::trunk_credit(repo, &parents);
    let pre = pre_existing(parents.len());
    // The QUIETING, and only the note it quiets: a needle already standing in many files of HEAD of a private
    // repository speaks once for the commit, at most once a day for the repository. Every refusal below is untouched.
    let note_files = pre_existing_note_files(repo);
    let quietable = known_private(repo);
    let counted: RefCell<BTreeMap<usize, Option<usize>>> = RefCell::new(BTreeMap::new());
    let said: RefCell<BTreeSet<usize>> = RefCell::new(BTreeSet::new());
    // The note for a needle HEAD already carries, in a repository known as private: the per-file line, or — where that
    // holds in more than `note_files` files of HEAD — the one line for the needle, said once a day. None where the
    // day's line is already said, or where the repository cannot be stamped.
    let quiet_note = |i: usize, needle: &str, row: String| -> Option<String> {
        if !quietable { return Some(row); }
        let Some(files) = *counted.borrow_mut().entry(i).or_insert_with(|| head_files_holding(repo, needle)) else { return Some(row) };
        if files <= note_files { return Some(row); }
        if !said.borrow_mut().insert(i) { return None; }
        let Some(at) = quiet_stamped_today(repo, i) else { return Some(row); };
        if std::fs::create_dir_all(at.parent()?).is_err() {
            return Some(row);
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true).mode(0o600);
        match fleetd_infra::fs::open_no_follow(&at, &mut opts, false) {
            Ok(mut f) => {
                if writeln!(f, "needle #{i}: {files} file(s) of HEAD").is_err() {
                    let _ = std::fs::remove_file(&at);
                    return Some(row);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if std::fs::symlink_metadata(&at).is_ok_and(|m| m.is_file()) {
                    return None;
                }
                return Some(row);
            }
            Err(_) => return Some(row),
        }
        Some(format!("note: private needle #{i} of {shown} already stands in {files} file(s) of HEAD — ordinary text of this private repository. It is NOT blocked by this commit, and this repository prints it at most once a day; it needs its own scrub commit."))
    };
    let (mut view, skipped) = View::new(repo, &parents, &credit)?;
    if skipped > 0 {
        let held: Vec<&str> = credit.iter().map(|(_, label)| label.as_str()).collect();
        notes.push(format!("note: {skipped} staged file(s) not read: the SAME blob is already at the same path in {}, so this commit publishes nothing new there", held.join(" or ")));
    }
    let rels: Vec<String> = view.entries.iter().map(|(r, _, _)| r.clone()).collect();
    for rel in &rels {
        let new_path = !view.in_parents(&parents, rel)?;
        if let Some((prefix, why)) = never_track.iter().find(|(p, _)| {
            let bare = p.trim_end_matches('/');
            rel == bare || rel.starts_with(&format!("{bare}/"))
        }) {
            offending(rel, &mut paths);
            let row = format!("{rel} — under never-track path '{prefix}': {why}{}", if new_path { String::new() } else { pre.clone() });
            if new_path { violations.push(row) } else { notes.push(row) }
        }
        for (i, needle) in needles.iter().enumerate() {
            let i = i + 1;
            if !form_hit(&needle_forms, i, &lower_bytes(rel.as_bytes())) {
                continue;
            }
            let own = own_names.get_or_insert_with(|| super::rail_private_name::own_names_at(repo, parents.first().map(String::as_str)));
            match own.reason(&needle.to_lowercase()) {
                Ok(why) => {
                    notes.push(format!("{rel} — its PATH carries private needle #{i} of {shown} — own name ({why}), allowed in this private repository"));
                }
                Err(_) if !form_hit(&needle_forms, i, &lower_bytes(&own.hide(rel.as_bytes(), needle))) => {
                    notes.push(format!("{rel} — its PATH carries private needle #{i} of {shown} — own name (inside the repository's own name), allowed in this private repository"));
                }
                Err(why) => {
                    if new_path {
                        offending(rel, &mut paths);
                        let row = format!("{rel} — its PATH carries private needle #{i} of {shown}");
                        violations.push(row);
                        notes.push(format!("{rel} — needle #{i}: not own name ({why})"));
                    } else if let Some(row) = quiet_note(i, needle, format!("{rel} — its PATH carries private needle #{i} of {shown}{pre}")) {
                        notes.push(row);
                    }
                }
            }
        }
        let Some((full, added)) = view.payload(rel)? else {
            notes.push(format!("note: {rel} is not a readable blob (submodule?) — content scan skipped for it"));
            continue;
        };
        let bulk_new = if bulk_base == parents { new_path } else { !view.in_parents(&bulk_base, rel)? };
        let added_bytes: &[u8] = added.as_deref().unwrap_or(&full);
        let (bulk_v, bulk_n, addrs) = bulk_findings(repo, rel, &full, added_bytes, bulk_new, &mut notes, &bulk_base)?;
        if !bulk_v.is_empty() {
            offending(rel, &mut paths);
        }
        violations.extend(bulk_v);
        notes.extend(bulk_n);
        addresses.insert(rel.clone(), addrs);
        if needles.is_empty() {
            continue;
        }
        let folded = lower_bytes(added_bytes);
        let full_low = lower_bytes(&full);
        let mut prior: Option<Vec<Vec<u8>>> = None;
        for (i, needle) in needles.iter().enumerate() {
            let i = i + 1;
            if form_hit(&needle_forms, i, &folded) {
                let kind = needle_shape(needle);
                let spans = needle_spans(&full, added.as_deref(), needle);
                let place = |spans: &[(usize, usize, usize)]| -> Vec<String> {
                    let w: Vec<String> = spans.iter().map(|(n, a, b)| format!("{rel}:{n}:{a}-{b}")).collect();
                    if w.is_empty() { vec![rel.clone()] } else { w }
                };
                let wh = place(&spans);
                if idents.contains(needle) {
                    notes.push(format!("{rel} — its staged CONTENT carries private needle #{i} of {shown} ({kind}-shaped) at {} place(s): the e-mail this commit's own author or committer header carries, so the commit publishes it anyway and it is NOT blocked", wh.len()));
                    continue;
                }
                let own = own_names.get_or_insert_with(|| super::rail_private_name::own_names_at(repo, parents.first().map(String::as_str)));
                let not_own_why = match own.reason(&needle.to_lowercase()) {
                    Ok(why) => {
                        notes.push(format!("{rel} — its staged CONTENT carries private needle #{i} of {shown} ({kind}-shaped) at {} place(s) — own name ({why}), allowed in this private repository", wh.len()));
                        continue;
                    }
                    Err(why) => why,
                };
                // The places inside the repository's own name, written whole, are that name: they are neither named nor counted.
                let hidden_added = added.as_deref().map(|a| own.hide(a, needle));
                let hidden_full = own.hide(&full, needle);
                let spans = needle_spans(&hidden_full, hidden_added.as_deref(), needle);
                if spans.is_empty() && !form_hit(&needle_forms, i, &lower_bytes(&own.hide(added_bytes, needle))) {
                    notes.push(format!("{rel} — its staged CONTENT carries private needle #{i} of {shown} ({kind}-shaped) — own name (inside the repository's own name), allowed in this private repository"));
                    continue;
                }
                let wh = place(&spans);
                if !new_path {
                    let prior = prior.get_or_insert_with(|| parents.iter().filter_map(|p| parent_blob(repo, p, rel)).collect());
                    let hidden_prior: Vec<Vec<u8>> = prior.iter().map(|b| own.hide(b, needle)).collect();
                    let quiet = needle_forms.iter().filter(|(n, _, _)| *n == i).all(|form| {
                        private_needle_count(&hidden_full, form)
                            <= hidden_prior.iter().map(|b| private_needle_count(b, form)).max().unwrap_or(0)
                    });
                    if quiet {
                        if let Some(row) = quiet_note(i, needle, format!("{rel} — its staged CONTENT carries private needle #{i} of {shown} ({kind}-shaped) on a line this commit edits, no more often than a parent's copy already does{pre}")) {
                            notes.push(row);
                        }
                        continue;
                    }
                }
                for at in wh {
                    violations.push(format!("{at} — its staged CONTENT carries private needle #{i} of {shown} ({kind}-shaped), ADDED BY THIS COMMIT"));
                    rewrites.push(format!("{CORRECTED}{at} (needle #{i}, {kind}-shaped): {}", rewrite(kind)));
                }
                notes.push(format!("{rel} — needle #{i}: not own name ({not_own_why})"));
            } else if form_hit(&needle_forms, i, &full_low) {
                if let Some(row) = quiet_note(i, needle, format!("{rel} — its staged CONTENT carries private needle #{i} of {shown}{pre}")) {
                    notes.push(row);
                }
            }
        }
    }
    let union: BTreeSet<&Vec<u8>> = addresses.values().flatten().collect();
    if union.len() >= BULK_ADDRESSES {
        let files: Vec<&String> = addresses.iter().filter(|(_, a)| !a.is_empty()).map(|(r, _)| r).collect();
        violations.push(format!("{} — this commit adds {} distinct e-mail addresses across {} file(s): a subscriber or customer list, ADDED BY THIS COMMIT",
            files.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "), union.len(), files.len()));
        for f in files {
            offending(f, &mut paths);
        }
    }
    if needles.is_empty() {
        notes.push(format!("note: no private needles configured ({shown}) — the content scan is a NO-OP on this estate, not a pass"));
    } else {
        notes.push(needle_census(&needles));
    }
    if !violations.is_empty() {
        notes.extend(uncredited);
    }
    Ok(Scan { violations, notes, paths, rewrites })
}

/// `fleetd commit-guard never-track --staged`.
pub fn main(args: &[String], repo: &Repo, err: &mut dyn Write) -> i32 {
    if args != ["--staged"] {
        let _ = writeln!(err, "usage: fleetd commit-guard never-track --staged  (run by the fab pre-commit guard; cwd must be inside the repo)");
        return 2;
    }
    let Some(top) = repo.toplevel() else {
        let _ = writeln!(err, "[fab never-track] REFUSED: not inside a git work tree — cannot scan the staged set");
        return 2;
    };
    let repo = Repo { root: top, env: repo.env.clone() };
    let s = match scan(&repo) {
        Ok(s) => s,
        Err(why) => {
            let _ = writeln!(err, "[fab never-track] REFUSED: staged-set scan failed — {why}");
            return 2;
        }
    };
    let w = |err: &mut dyn Write, line: &str| {
        let _ = writeln!(err, "[fab never-track] {line}");
    };
    if s.violations.is_empty() {
        for note in &s.notes {
            w(err, note);
        }
        return 0;
    }
    w(err, "REFUSED: this commit stages material that must never enter history:");
    if repo.var("FAB_NEVER_TRACK_DOOR").is_some_and(|v| v == "merge") {
        w(err, "MERGE DOOR: the staged set is this merge's result and this door credits HEAD alone — the incoming parent's own history is invisible here, so content it already carries reads as new. The way out depends on WHERE the named material lives:");
        w(err, "- already in the incoming parent's history (the ordinary trunk-merge case): conclude THIS merge with `git commit` — that door sees MERGE_HEAD and credits EVERY parent, so parent-carried needles, conflict markers and addresses are admitted there. NOT bulk: a blob over the size line or bulk-shaped is judged against HEAD at both doors, so `git commit` refuses it too unless the published trunk already holds it; a legitimate one is declared fleet-bulk=ok (below). This merge stays in progress until then; `git merge --abort` backs it out whole.");
        w(err, "- genuinely new on the incoming side: refused at BOTH doors. Fix it on that branch (or --abort and fix there), or drop the named paths from THIS merge's result with the corrected line below — restore --staged here resets each named path to HEAD's copy (or removes it when HEAD has none), dropping exactly that much of the incoming change; the branch itself is untouched.");
    } else if !s.paths.is_empty() {
        w(err, "unstage with `git restore --staged <path>` — the file STAYS on disk and keeps working locally.");
    }
    if !s.rewrites.is_empty() {
        w(err, "rewrite each line named below without the private value (it is not printed here, so this refusal can be pasted anywhere); every occurrence is listed.");
    }
    for v in &s.violations {
        w(err, &format!("  {v}"));
    }
    if !s.paths.is_empty() {
        let quoted: Vec<String> = s.paths.iter().map(|p| super::secret::shell_quote(&format!("{PATHSPEC_MAGIC}{p}"))).collect();
        let _ = writeln!(err, "{CORRECTED}git restore --staged -- {}", quoted.join(" "));
    }
    for line in &s.rewrites {
        let _ = writeln!(err, "{line}");
    }
    w(err, "bulk data (exports, dumps, snapshots, archives, address lists, anything over the ceiling) lives OUTSIDE the tree: gitignore its directory. A legitimately large or export-shaped tracked file is declared `<path> fleet-bulk=ok` in .gitattributes; source that QUOTES an export or dump header (a parser test, a fixture builder) is declared `<path> fleet-bulk=quotes`.");
    w(err, "already in history? untracking is NOT a scrub — the scrub ladder is in the devops skill (Repository hygiene).");
    w(err, "scanner: fleetd commit-guard never-track");
    w(err, "false positive? FAB_NEVER_TRACK_SKIP=1 skips this scan for one commit, honoured only under the bypass lease naming it (land.bnw_lease skips=).");
    if !s.notes.is_empty() {
        w(err, &format!("noted, not refused: {} note(s):", s.notes.len()));
        for note in &s.notes {
            w(err, note);
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_addresses_and_identity() {
        assert_eq!(bulk_shape("a.zip", b"PK\x03\x04rest", &[]), Some(SHAPE_ARCHIVE));
        assert_eq!(bulk_shape("x/.playwright-mcp/s.json", b"{}", &[]), Some(SHAPE_SESSION));
        assert_eq!(bulk_shape("d.sql", b"-- MySQL dump 10.13\n", &[]), Some(SHAPE_DUMP));
        assert_eq!(bulk_shape("d.sql", b"-- MySQL dump 10.13\n", &SELF_DECLARED), None);
        // Assembled at run time, so this source carries no address of its own.
        let corp = [&b"ann"[..], b"@", b"corp.io"].concat();
        let got = addresses_in(&[&b"mail "[..], &corp, b" and bob@example.com and x@y"].concat());
        assert!(got.contains(&corp) && got.contains(b"bob@example.com".as_slice()) && got.len() == 2);
        assert!(reserved_address(b"bob@example.com") && reserved_address(&[&b"a"[..], b"@", b"b.test"].concat()) && !reserved_address(&corp));
        assert_eq!(size_finding("big.bin", (1 << 20) + 5), "big.bin — a 1,048,581-byte blob (ceiling 1,048,576 bytes, over by 5): not source");
        assert!(sql_source("t.js", b"const q = \"INSERT INTO t VALUES (1)\";\nrun(q);\n"));
        assert!(!sql_source("t.py", b"x = 1\n"));
    }

    fn nt_scratch(tag: &str) -> (PathBuf, Repo) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("g5-nt-{tag}-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut repo = Repo::at(&root);
        for (k, v) in [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")] {
            repo.env.push((k.into(), v.into()));
        }
        assert!(repo.git(&["init", "-q", "-b", "main"]).ok());
        assert!(repo.git(&["config", "user.name", "Test User"]).ok());
        assert!(repo.git(&["config", "user.email", "test@example.invalid"]).ok());
        (root, repo)
    }

    fn nt_env(repo: &mut Repo, root: &Path) {
        for (k, v) in [
            ("FAB_PRIVATE_NEEDLES", root.join("needles.txt")),
            ("FAB_NEVER_TRACK_LOCAL", root.join("never-track.txt")),
            ("FLEET_HOME", root.join("home")),
            ("FAB_HOME", root.join("home")),
        ] {
            repo.env.push((k.into(), v.to_string_lossy().into_owned()));
        }
    }

    fn run_nt(repo: &Repo) -> (i32, String) {
        let mut err = Vec::new();
        let rc = main(&["--staged".into()], repo, &mut err);
        (rc, String::from_utf8(err).unwrap())
    }

    #[test]
    fn never_track_reads_the_same_own_names_table() {
        let table: serde_json::Value = serde_json::from_str(include_str!("../../tests/fixtures/commitguard/scan-lines.json")).unwrap();
        let table = &table["own_names"];
        let mut wrong = Vec::new();
        for state in table["states"].as_array().unwrap() {
            let (root, mut repo) = nt_scratch("table");
            let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
            std::fs::write(root.join(".git/info/exclude"), "/needles.txt\n/never-track.txt\n/home/\n").unwrap();
            let mut files = table["files"].as_object().unwrap().clone();
            files.extend(state["files"].as_object().cloned().unwrap_or_default());
            for (path, text) in files.iter().filter_map(|(path, text)| Some((path, text.as_str()?))) {
                std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
                std::fs::write(root.join(path), text).unwrap();
            }
            if state["settings"] == true {
                std::fs::create_dir_all(root.join("checks")).unwrap();
                std::fs::write(root.join("checks/settings.json"), "{}\n").unwrap();
            }
            git(&["add", "-A"]);
            git(&["commit", "-qm", "base"]);
            if state["settings"] == true {
                git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
            }
            git(&["remote", "add", "origin", table["origin"].as_str().unwrap()]);
            if let Some(audience) = state["audience"].as_str() {
                git(&["config", "fab.audience", audience]);
            }
            let needles: Vec<&str> = table["needles"].as_array().unwrap().iter().map(|n| n.as_str().unwrap()).collect();
            std::fs::write(root.join("needles.txt"), needles.join("\n")).unwrap();
            std::fs::write(root.join("never-track.txt"), "").unwrap();
            let global = root.join("home/_global");
            std::fs::create_dir_all(&global).unwrap();
            let store = repo.dirs().unwrap().1;
            std::fs::write(global.join("registry.json"), serde_json::json!({"projects": {"zorblnear": {"path": "/nowhere"},
                (table["registry"].as_str().unwrap()): {"path": store.parent().unwrap()}}}).to_string()).unwrap();
            let public: Vec<&str> = state["public"].as_str().into_iter().collect();
            std::fs::write(global.join("settings.json"), serde_json::json!({"judge.public_repos": public}).to_string()).unwrap();
            let base = repo.git(&["rev-parse", "HEAD"]).text().trim().to_owned();
            nt_env(&mut repo, &root);
            for case in table["lines"].as_array().unwrap() {
                std::fs::write(root.join("a.ts"), format!("{}\n", case["line"].as_str().unwrap())).unwrap();
                assert!(repo.git(&["add", "a.ts"]).ok());
                // never-track has no checks/settings.json policy of its own: a private repository with
                // checks/settings.json still frees its own names here (unlike checks/pushed.go),
                // while WORLD, unknown audience, and public remotes remain refused.
                let free = if state["settings"] == true {
                    case["own"].is_string()
                } else {
                    case["own"].is_string() && state["frees"].as_array().unwrap().contains(&case["own"])
                };
                let (rc, said) = run_nt(&repo);
                let label_ok = if free {
                    said.contains("own name (") && !said.contains("not own name (")
                } else {
                    said.contains("not own name (")
                };
                if rc != i32::from(!free) || !label_ok || said.contains("zorbl") {
                    wrong.push(format!("{}, {}: exit {rc} (want {}), said: {said}", state["what"], case["what"], i32::from(!free)));
                }
                assert!(repo.git(&["reset", "-q", "--hard", &base]).ok());
            }
            let _ = std::fs::remove_dir_all(&root);
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn split_test_file_with_own_slug_passes_while_neighbour_still_refuses() {
        let (root, mut repo) = nt_scratch("split");
        let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        std::fs::write(root.join(".git/info/exclude"), "/needles.txt\n/never-track.txt\n/home/\n").unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::write(root.join("package.json"), r#"{"name": "@zorblscope/app"}"#).unwrap();
        std::fs::write(root.join("tests/all.test.ts"), "const slug = 'example/ZorblOrigin';\nconst client = 'ZorblOrigin.client';\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        // The remote is not called origin: the repository that reported this calls its own `github`.
        git(&["remote", "add", "github", "https://github.com/example/ZorblOrigin.git"]);
        std::fs::write(root.join("needles.txt"), "zorblorigin\nblorig\nzorblscope\nzorblnear\n").unwrap();
        std::fs::write(root.join("never-track.txt"), "").unwrap();
        std::fs::create_dir_all(root.join("home/_global")).unwrap();
        nt_env(&mut repo, &root);

        // Move lines from tests/all.test.ts into a NEW split test file carrying the full owner/name slug and compound identifier.
        std::fs::write(root.join("tests/all.test.ts"), "// split out\n").unwrap();
        std::fs::write(root.join("tests/split_part.test.ts"), "import '@zorblscope/shared';\nconst slug = 'example/ZorblOrigin';\nconst client = 'ZorblOrigin.client';\n").unwrap();
        assert!(repo.git(&["add", "tests/all.test.ts", "tests/split_part.test.ts"]).ok());
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 0, "new split test file with own slug must pass: {said}");
        assert!(said.contains("own name ("), "must explain own name hit: {said}");
        assert!(!said.contains("zorbl"), "must never print private needle text: {said}");

        // Same commit also introducing another listed name (`zorblnear`) MUST still be refused with "not own name".
        std::fs::write(root.join("tests/split_part.test.ts"), "const slug = 'example/ZorblOrigin';\nconst other = 'zorblnear';\n").unwrap();
        assert!(repo.git(&["add", "tests/split_part.test.ts"]).ok());
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 1, "neighbour needle in same commit must still refuse: {said}");
        assert!(said.contains("own name (") && said.contains("not own name ("), "each hit must say own name / not own name and why: {said}");
        assert!(!said.contains("zorbl"), "must never print private needle text: {said}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn private_repo_with_own_checks_settings_keeps_own_names_while_public_and_world_stay_refused() {
        let (root, mut repo) = nt_scratch("own-settings");
        nt_env(&mut repo, &root);
        let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        std::fs::write(root.join(".git/info/exclude"), "/needles.txt\n/never-track.txt\n/home/\n").unwrap();
        std::fs::create_dir_all(root.join("checks")).unwrap();
        std::fs::write(root.join("checks/settings.json"), "{\"leak\":{}}\n").unwrap();
        std::fs::write(root.join("package.json"), r#"{"name": "@zorblscope/app"}"#).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(&["remote", "add", "origin", "https://github.com/example/ZorblOrigin.git"]);
        std::fs::write(root.join("needles.txt"), "zorblorigin\nexample/zorblorigin\nzorblscope\nzorblnear\n").unwrap();
        std::fs::write(root.join("never-track.txt"), "").unwrap();
        let global = root.join("home/_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(global.join("settings.json"), r#"{"judge.public_repos":[]}"#).unwrap();

        // Private repo with checks/settings.json: own slug + package scope pass in never-track.
        std::fs::write(root.join("a.ts"), "import '@zorblscope/shared';\nconst slug = 'example/ZorblOrigin';\n").unwrap();
        git(&["add", "a.ts"]);
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 0, "private repo with checks/settings.json must allow own names in never-track: {said}");
        assert!(said.contains("own name (") && !said.contains("not own name (") && !said.contains("zorbl"), "{said}");

        // Neighbour needle in the same repo still refuses.
        std::fs::write(root.join("a.ts"), "const other = 'zorblnear';\n").unwrap();
        git(&["add", "a.ts"]);
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 1, "neighbour needle must still refuse: {said}");
        assert!(said.contains("not own name (") && !said.contains("zorbl"), "{said}");

        // WORLD audience refuses own names even with checks/settings.json.
        std::fs::write(root.join("a.ts"), "const slug = 'example/ZorblOrigin';\n").unwrap();
        git(&["add", "a.ts"]);
        git(&["config", "fab.audience", "WORLD"]);
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 1, "WORLD audience must refuse own names: {said}");
        assert!(said.contains("not own name (repository audience is not private)"), "{said}");

        // Known public remote refuses own names even when audience is TEAM.
        git(&["config", "fab.audience", "TEAM"]);
        std::fs::write(global.join("settings.json"), r#"{"judge.public_repos":["example/zorblorigin"]}"#).unwrap();
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 1, "known public remote must refuse own names: {said}");
        assert!(said.contains("not own name (repository has a public or unreadable remote)"), "{said}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_clone_resolves_one_hop_own_names_and_refuses_public_world_and_two_hop() {
        let (parent_root, parent) = nt_scratch("shared-parent");
        let global = parent_root.join("home/_global");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::write(parent_root.join(".git/info/exclude"), "/needles.txt\n/never-track.txt\n/home/\n").unwrap();
        std::fs::write(parent_root.join("README.md"), "seed\n").unwrap();
        assert!(parent.git(&["add", "-A"]).ok());
        assert!(parent.git(&["commit", "-qm", "base"]).ok());
        // Parent's sole remote is named `github` (not `origin`), and it is registered as `ZorblHub`.
        assert!(parent.git(&["remote", "add", "github", "https://github.com/example/ZorblOrigin.git"]).ok());
        std::fs::write(parent_root.join("needles.txt"), "zorblhub\nzorblorigin\nexample/zorblorigin\nzorblnear\n").unwrap();
        std::fs::write(parent_root.join("never-track.txt"), "").unwrap();
        let parent_store = parent.dirs().unwrap().1;
        std::fs::write(
            global.join("registry.json"),
            serde_json::json!({"projects": {"ZorblHub": {"path": parent_store.parent().unwrap()}}}).to_string(),
        )
        .unwrap();
        std::fs::write(global.join("settings.json"), r#"{"judge.public_repos":[]}"#).unwrap();

        let clone_root = parent_root.parent().unwrap().join(format!(
            "g5-nt-shared-clone-{}-{}",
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
            ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ("GIT_CONFIG_NOSYSTEM", "1"),
        ] {
            clone.env.push((k.into(), v.into()));
        }
        nt_env(&mut clone, &parent_root);
        assert!(clone.git(&["config", "user.name", "Test User"]).ok());
        assert!(clone.git(&["config", "user.email", "test@example.invalid"]).ok());

        // One-hop resolves parent's owner/name slug + repo name + registry name in the --shared clone.
        std::fs::write(clone_root.join("split.test.ts"), "const slug = 'example/ZorblOrigin';\nconst hub = 'ZorblHub';\n").unwrap();
        assert!(clone.git(&["add", "split.test.ts"]).ok());
        let (rc, said) = run_nt(&clone);
        assert_eq!(rc, 0, "--shared clone must resolve one-hop own slug and registry name: {said}");
        assert!(said.contains("own name (") && !said.contains("not own name (") && !said.contains("zorbl"), "{said}");

        // Neighbour needle in the same commit still refuses.
        std::fs::write(clone_root.join("split.test.ts"), "const slug = 'example/ZorblOrigin';\nconst other = 'zorblnear';\n").unwrap();
        assert!(clone.git(&["add", "split.test.ts"]).ok());
        let (rc, said) = run_nt(&clone);
        assert_eq!(rc, 1, "neighbour needle in --shared clone must still refuse: {said}");
        assert!(said.contains("own name (") && said.contains("not own name (") && !said.contains("zorbl"), "{said}");

        // Two-hop clone (clone of clone) must NOT resolve parent's hosted slug (one hop only).
        let hop2_root = parent_root.parent().unwrap().join(format!(
            "g5-nt-shared-hop2-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&hop2_root);
        let status = std::process::Command::new("git")
            .args(["clone", "-q", "--shared"])
            .arg(&clone_root)
            .arg(&hop2_root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success(), "second git clone --shared failed");
        let mut hop2 = Repo::at(&hop2_root);
        for (k, v) in [("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")] {
            hop2.env.push((k.into(), v.into()));
        }
        nt_env(&mut hop2, &parent_root);
        std::fs::write(hop2_root.join("a.ts"), "const slug = 'example/ZorblOrigin';\n").unwrap();
        assert!(hop2.git(&["add", "a.ts"]).ok());
        let (rc, said) = run_nt(&hop2);
        assert_eq!(rc, 1, "two-hop local clone must not inherit grandparent slug: {said}");
        assert!(said.contains("not own name (") && !said.contains("zorbl"), "{said}");

        // Parent with WORLD audience refuses own names in --shared clone.
        std::fs::write(clone_root.join("split.test.ts"), "const slug = 'example/ZorblOrigin';\n").unwrap();
        assert!(clone.git(&["add", "split.test.ts"]).ok());
        assert!(parent.git(&["config", "fab.audience", "WORLD"]).ok());
        let (rc, said) = run_nt(&clone);
        assert_eq!(rc, 1, "--shared clone of WORLD parent must refuse own names: {said}");
        assert!(said.contains("not own name (repository audience is not private)"), "{said}");

        // Parent with known public remote refuses own names in --shared clone.
        assert!(parent.git(&["config", "fab.audience", "TEAM"]).ok());
        std::fs::write(global.join("settings.json"), r#"{"judge.public_repos":["example/zorblorigin"]}"#).unwrap();
        let (rc, said) = run_nt(&clone);
        assert_eq!(rc, 1, "--shared clone of public parent must refuse own names: {said}");
        assert!(said.contains("not own name (repository has a public or unreadable remote)"), "{said}");

        let _ = std::fs::remove_dir_all(&hop2_root);
        let _ = std::fs::remove_dir_all(&clone_root);
        let _ = std::fs::remove_dir_all(&parent_root);
    }

    #[test]
    fn a_pre_existing_needle_over_the_setting_prints_one_line_once_a_day_and_a_new_one_still_refuses() {
        assert_eq!(ymd_from_secs(0), "1970-01-01");
        assert_eq!(ymd_from_secs(1_798_254_663), "2026-12-26");
        let day = today_ymd();
        assert_eq!(day.len(), 10, "stamp date must be YYYY-MM-DD with no hour:minute suffix: {day}");
        assert!(!day.contains(':') && !day.contains(' '), "stamp date must not vary by minute: {day}");

        let (root, mut repo) = nt_scratch("quiet");
        nt_env(&mut repo, &root);
        let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        std::fs::write(root.join(".git/info/exclude"), "/needles.txt\n/never-track.txt\n").unwrap();
        for n in 1..=30 {
            std::fs::write(root.join(format!("f{n}.txt")), format!("ordinary text mentioning zorblword and quuxword here {n}\n")).unwrap();
        }
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        std::fs::write(root.join("needles.txt"), "zorblword\nquuxword\n").unwrap();
        std::fs::write(root.join("never-track.txt"), "").unwrap();
        std::fs::create_dir_all(root.join("home/_global")).unwrap();

        // One of the thirty edited: each needle over the threshold gets ONE quieted line, and the commit is not blocked.
        std::fs::write(root.join("f3.txt"), "ordinary text mentioning zorblword and quuxword here three\n").unwrap();
        git(&["add", "f3.txt"]);
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 0, "a pre-existing needle must not block the commit: {said}");
        assert_eq!(said.lines().filter(|l| l.contains("30 file(s) of HEAD")).count(), 2, "one line per needle over threshold, with its count: {said}");
        assert!(said.contains("private needle #1") && said.contains("private needle #2"), "needle #1's stamp must not silence needle #2: {said}");
        assert!(!said.contains("zorbl") && !said.contains("quux"), "must never print the needle text: {said}");
        assert!(!said.contains("ALREADY IN HEAD"), "the per-file line must give way to the one line: {said}");

        // Stamps live inside repo's FLEET_HOME/_global/never-track-quiet with YYYY-MM-DD names (never host ~/.fleet).
        use std::os::unix::fs::PermissionsExt;
        let quiet_dir = root.join("home/_global/never-track-quiet");
        let stamps: Vec<String> = std::fs::read_dir(&quiet_dir).unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(stamps.len(), 2, "expected one stamp per needle in {}: {stamps:?}", quiet_dir.display());
        assert!(stamps.iter().all(|s| s.ends_with(&format!(".{day}"))), "stamps must end with .{day}: {stamps:?}");
        for s in &stamps {
            let mode = std::fs::symlink_metadata(quiet_dir.join(s)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "quiet stamp {s} must be mode 0600, got {mode:o}");
        }

        // A second commit the same day: no quieted line and no per-file line (only the normal needle census).
        std::fs::write(root.join("f4.txt"), "ordinary text mentioning zorblword and quuxword here four\n").unwrap();
        git(&["add", "f4.txt"]);
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 0, "a pre-existing needle must not block the second commit either: {said}");
        assert!(!said.contains("file(s) of HEAD") && !said.contains("ALREADY IN HEAD"), "the quieted line prints at most once a day for the repository: {said}");

        // A dangling symlink at the stamp path must never be followed and must not silence the per-file note.
        let stamp_path = quiet_dir.join(&stamps[0]);
        let outside = root.join("outside-target.txt");
        std::fs::remove_file(&stamp_path).unwrap();
        std::os::unix::fs::symlink(&outside, &stamp_path).unwrap();
        std::fs::write(root.join("f5.txt"), "ordinary text mentioning zorblword and quuxword here five\n").unwrap();
        git(&["add", "f5.txt"]);
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 0, "dangling symlink at stamp path must not block commit: {said}");
        assert!(!outside.exists(), "dangling symlink target must never be created or written");
        assert!(said.contains("ALREADY IN HEAD"), "dangling symlink at stamp path must fall back to per-file note: {said}");

        // The same word NEW in a file is still refused, with the word never printed.
        std::fs::write(root.join("f_new.txt"), "a new file carrying zorblword\n").unwrap();
        git(&["add", "f_new.txt"]);
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 1, "a needle NEW in a file must still refuse: {said}");
        assert!(said.contains("ADDED BY THIS COMMIT") && !said.contains("zorbl"), "{said}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_dashed_path_form_of_a_non_own_needle_is_refused() {
        let (root, mut repo) = nt_scratch("dashpath");
        nt_env(&mut repo, &root);
        let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        std::fs::write(root.join(".git/info/exclude"), "/needles.txt\n/never-track.txt\nhome/\n").unwrap();
        std::fs::write(root.join("README.md"), "seed\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        // A private repository (no audience, no remote) whose own names do not include the needle.
        std::fs::write(root.join("needles.txt"), "/srv/zorbl/data\n").unwrap();
        std::fs::write(root.join("never-track.txt"), "").unwrap();
        std::fs::create_dir_all(root.join("home/_global")).unwrap();

        // `notes/-srv-zorbl-data.md` carries only the dash-encoded form of the path needle: the
        // plain `/srv/zorbl/data` never appears in the path. Before the cure the own-name guard
        // asked only for the plain form, found none after `hide`, and allowed the file as
        // "own name (inside the repository's own name)".
        std::fs::create_dir_all(root.join("notes")).unwrap();
        std::fs::write(root.join("notes/-srv-zorbl-data.md"), "dash form only\n").unwrap();
        git(&["add", "notes/-srv-zorbl-data.md"]);
        let (rc, said) = run_nt(&repo);
        assert_eq!(rc, 1, "a non-own needle's dash form in a staged path must refuse: {said}");
        assert!(said.contains("not own name ("), "{said}");
        assert!(!said.contains("inside the repository's own name"), "{said}");
    {
            let (root, mut repo) = nt_scratch("formswap");
            nt_env(&mut repo, &root);
            let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
            std::fs::write(root.join(".git/info/exclude"), "/needles.txt\n/never-track.txt\n/home/\n").unwrap();
            // A file already on main holding the dash-encoded form of the path needle exactly once.
            std::fs::write(root.join("notes.md"), "the old spelling -srv-zorbl-data lives here\n").unwrap();
            git(&["add", "-A"]);
            git(&["commit", "-qm", "base"]);
            // A private repository (no audience, no remote) whose own names do not include the needle.
            std::fs::write(root.join("needles.txt"), "/srv/zorbl/data\n").unwrap();
            std::fs::write(root.join("never-track.txt"), "").unwrap();
            std::fs::create_dir_all(root.join("home/_global")).unwrap();

            // The commit rewrites that place to the plain path. The summed count is level (1 against
            // the parent's 1) but the plain form goes 0 -> 1 against the parent's 0: main refuses it.
            std::fs::write(root.join("notes.md"), "the old spelling /srv/zorbl/data lives here\n").unwrap();
            git(&["add", "notes.md"]);
            let (rc, said) = run_nt(&repo);
            assert_eq!(rc, 1, "a dash form rewritten to the plain path must refuse: {said}");
            assert!(said.contains("ADDED BY THIS COMMIT") && !said.contains("zorbl"), "{said}");
            let _ = std::fs::remove_dir_all(&root);
    }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn known_private_matches_local_and_team_and_rejects_world_public_and_survives_git_config_env() {
        let (root, mut repo) = nt_scratch("known-private");
        nt_env(&mut repo, &root);
        let git = |args: &[&str]| assert!(repo.git(args).ok(), "git {args:?}: {}", repo.git(args).err_text());
        std::fs::create_dir_all(root.join("home/_global")).unwrap();

        // No audience and no remotes: private.
        assert!(known_private(&repo), "unset audience with no remote is private");

        // LOCAL and TEAM audiences are private, even when GIT_CONFIG is set in the environment.
        for aud in ["LOCAL", "TEAM", "local", "team"] {
            git(&["config", "--local", "fab.audience", aud]);
            assert!(known_private(&repo), "fab.audience={aud} must be private");
            let mut with_git_config = repo.clone();
            with_git_config.env.push(("GIT_CONFIG".into(), "/dev/null".into()));
            assert!(known_private(&with_git_config), "fab.audience={aud} must survive GIT_CONFIG env");
        }

        // WORLD (or any non-LOCAL/TEAM) audience is NOT private.
        git(&["config", "--local", "fab.audience", "WORLD"]);
        assert!(!known_private(&repo), "fab.audience=WORLD must not be private");

        // Known public remote is NOT private even with fab.audience=TEAM.
        git(&["config", "--local", "fab.audience", "TEAM"]);
        git(&["remote", "add", "origin", "https://github.com/example/zorblpub.git"]);
        std::fs::write(root.join("home/_global/settings.json"), r#"{"judge.public_repos":["example/zorblpub"]}"#).unwrap();
        assert!(!known_private(&repo), "known public remote must not be private");

        let _ = std::fs::remove_dir_all(&root);
    }
}
