
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use fleetd_infra::regex::Regex;

use super::git::{self, Repo, GIT_TIMEOUT};

pub const SKIP_ENV: &str = "FAB_NEVER_TRACK_SKIP";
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
const NEEDLES_FILE: &str = "private-needles.txt";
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

pub fn needle_shape(needle: &str) -> &'static str {
    if needle.contains('@') {
        "address"
    } else if needle.contains('/') || needle.starts_with('~') {
        "path"
    } else {
        "word"
    }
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

fn offsets(text: &str, needle: &str) -> Vec<usize> {
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let n: Vec<char> = needle.chars().map(|c| c.to_ascii_lowercase()).collect();
    if n.is_empty() || n.len() > t.len() {
        return Vec::new();
    }
    (0..=t.len() - n.len()).filter(|&i| t[i..i + n.len()] == n[..]).collect()
}

fn context_occurrence(text: &str, at: usize, needle: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let end = at + needle.chars().count();
    (at == 0 || !chars[at - 1].is_alphanumeric()) && (end >= chars.len() || !chars[end].is_alphanumeric())
}

fn needle_spans(full: &[u8], added: Option<&[u8]>, needle: &str) -> Vec<(usize, usize, usize)> {
    let nb = lower(needle.as_bytes());
    let lines: Option<BTreeSet<&[u8]>> = added.map(|a| a.split(|b| *b == b'\n').collect());
    let mut spans = Vec::new();
    for (n, line) in full.split(|b| *b == b'\n').enumerate() {
        if !contains(&lower(line), &nb) || lines.as_ref().is_some_and(|l| !l.contains(line)) {
            continue;
        }
        let text = String::from_utf8_lossy(line);
        for at in offsets(&text, needle) {
            spans.push((n + 1, at + 1, at + needle.chars().count()));
        }
    }
    spans
}

fn private_needle_count(blob: &[u8], needle: &str, own_context: bool) -> usize {
    let text = String::from_utf8_lossy(blob);
    let at = offsets(&text, needle);
    if own_context { at.into_iter().filter(|a| !context_occurrence(&text, *a, needle)).count() } else { at.len() }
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

fn network_identity(url: &str) -> BTreeSet<String> {
    let none = BTreeSet::new();
    if url.is_empty() || url.chars().any(|c| c.is_whitespace() || (c as u32) < 32) {
        return none;
    }
    let url = if url.contains("://") {
        url.to_owned()
    } else {
        // scp form: [user@]host:path
        let (head, path) = match url.split_once(':') { Some(p) => p, None => return none };
        let host = head.rsplit_once('@').map_or(head, |(_, h)| h);
        if head.matches('@').count() > 1 || host.is_empty() || host.contains('/') || path.is_empty() || path.contains(['?', '#'])
            || head.split_once('@').is_some_and(|(u, _)| u.is_empty() || u.contains(['/', ':'])) {
            return none;
        }
        format!("ssh://{host}/{path}")
    };
    let Some((scheme, rest)) = url.split_once("://") else { return none };
    if !matches!(scheme, "https" | "http" | "ssh" | "git") || rest.contains(['?', '#']) {
        return none;
    }
    let (authority, path) = match rest.find('/') { Some(i) => (&rest[..i], &rest[i..]), None => return none };
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (hostport, None),
    };
    if let Some(p) = port {
        if p.parse::<u32>().map_or(true, |n| n == 0 || n >= 65536) {
            return none;
        }
    }
    let host = host.to_ascii_lowercase();
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
        return none;
    }
    let mut parts: Vec<String> = path.trim_matches('/').split('/').map(str::to_owned).collect();
    if parts.iter().any(|p| p.is_empty() || p == "." || p == ".." || !p.chars().all(|c| c.is_ascii_alphanumeric() || "_.~-".contains(c))) {
        return none;
    }
    let last = parts.pop().unwrap_or_default();
    let last = last.strip_suffix(".git").unwrap_or(&last).to_owned();
    if last.is_empty() || last == "." || last == ".." {
        return none;
    }
    parts.push(last);
    let mut out: BTreeSet<String> = parts.into_iter().collect();
    out.insert(host);
    out
}

fn remote_urls(base: &Repo, root: &Path) -> Vec<String> {
    let repo = Repo { root: root.to_path_buf(), env: base.env.clone() };
    let o = repo.git(&["config", "-z", "--show-scope", "--get-regexp", r"^remote\..*\.url$"]);
    if !o.ok() {
        return Vec::new();
    }
    let text = o.text();
    let mut fields: Vec<&str> = text.split('\0').collect();
    if fields.last() == Some(&"") {
        fields.pop();
    }
    if !fields.len().is_multiple_of(2) {
        return Vec::new();
    }
    let mut names = BTreeSet::new();
    for pair in fields.chunks(2) {
        let (scope, entry) = (pair[0], pair[1]);
        if let Some((key, _)) = entry.split_once('\n') {
            if matches!(scope, "local" | "worktree") && key.starts_with("remote.") && key.ends_with(".url") {
                let name = &key["remote.".len()..key.len() - ".url".len()];
                if !name.is_empty() {
                    names.insert(name.to_owned());
                }
            }
        }
    }
    names.into_iter().filter_map(|name| {
        let o = repo.git(&["remote", "get-url", "--", &name]);
        let t = o.text();
        (o.ok() && t.ends_with('\n')).then(|| t[..t.len() - 1].to_owned())
    }).collect()
}

fn network_repository_identity(base: &Repo) -> BTreeSet<String> {
    let root = base.root.as_path();
    let mut identity = BTreeSet::new();
    for url in remote_urls(base, root) {
        let direct = network_identity(&url);
        if !direct.is_empty() {
            identity.extend(direct);
            continue;
        }
        let local = url.strip_prefix("file://").map(str::to_owned).unwrap_or(url.clone());
        if url.contains(':') && !url.starts_with("file://") {
            continue;
        }
        let path = root.join(&local);
        if !path.is_dir() {
            continue;
        }
        let real = std::fs::canonicalize(&path).ok();
        let probe = Repo { root: path.clone(), env: base.env.clone() };
        for flag in ["--show-toplevel", "--absolute-git-dir"] {
            let o = probe.git(&["rev-parse", flag]);
            let t = o.text();
            if o.ok() && t.ends_with('\n') && std::fs::canonicalize(&t[..t.len() - 1]).ok() == real {
                for remote in remote_urls(base, &path) {
                    identity.extend(network_identity(&remote));
                }
                break;
            }
        }
    }
    identity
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
    let (never_track, local_path) = never_track_set(repo);
    let shown = needles_path.display().to_string();
    let (mut violations, mut notes, mut paths, mut rewrites) = (Vec::new(), Vec::new(), Vec::<String>::new(), Vec::new());
    let idents = if needles.iter().any(|n| n.contains('@')) { identity_emails(repo) } else { BTreeSet::new() };
    let network = if needles.iter().any(|n| needle_shape(n) == "word") { network_repository_identity(repo) } else { BTreeSet::new() };
    let own_words: BTreeSet<&String> = needles.iter().filter(|n| needle_shape(n) == "word" && network.iter().any(|c| c.contains(n.as_str()))).collect();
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
    if parents.len() > 1 {
        notes.push(format!("note: merge in progress — added-ness is measured against all {} parents ({}), so content any parent already carries is not this commit's; a blob's size and bulk shape are measured against HEAD ({}), the branch the merge lands on, and against the published trunk",
            parents.len(), parents.iter().map(|p| &p[..p.len().min(12)]).collect::<Vec<_>>().join(", "), &parents[0][..parents[0].len().min(12)]));
    }
    let bulk_base: Vec<String> = parents.iter().take(1).cloned().collect();
    let credit = git::trunk_credit(repo, &parents);
    let pre = pre_existing(parents.len());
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
            if !contains(&lower(rel.as_bytes()), &lower(needle.as_bytes())) {
                continue;
            }
            let at = offsets(rel, needle);
            if own_words.contains(needle) && at.iter().all(|a| context_occurrence(rel, *a, needle)) {
                notes.push(format!("{rel} — its PATH carries private needle #{i} of {shown} as its own network repository identity; context only, not a machine-wide exemption"));
            } else {
                if new_path {
                    offending(rel, &mut paths);
                }
                let row = format!("{rel} — its PATH carries private needle #{i} of {shown}{}", if new_path { String::new() } else { pre.clone() });
                if new_path { violations.push(row) } else { notes.push(row) }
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
        let folded = lower(added_bytes);
        let full_low = lower(&full);
        let mut prior: Option<Vec<Vec<u8>>> = None;
        for (i, needle) in needles.iter().enumerate() {
            let i = i + 1;
            let nb = lower(needle.as_bytes());
            if contains(&folded, &nb) {
                let kind = needle_shape(needle);
                let spans = needle_spans(&full, added.as_deref(), needle);
                let place = |spans: &[(usize, usize, usize)]| -> Vec<String> {
                    let w: Vec<String> = spans.iter().map(|(n, a, b)| format!("{rel}:{n}:{a}-{b}")).collect();
                    if w.is_empty() { vec![rel.clone()] } else { w }
                };
                let mut wh = place(&spans);
                if idents.contains(needle) {
                    notes.push(format!("{rel} — its staged CONTENT carries private needle #{i} of {shown} ({kind}-shaped) at {} place(s): the e-mail this commit's own author or committer header carries, so the commit publishes it anyway and it is NOT blocked", wh.len()));
                    continue;
                }
                let own = own_words.contains(needle);
                if own {
                    let text = String::from_utf8_lossy(&full).into_owned();
                    let lines: Vec<&str> = text.split('\n').collect();
                    let (mut guarded, mut contextual) = (Vec::new(), Vec::new());
                    for span in &spans {
                        let (n, a, _) = *span;
                        if context_occurrence(lines.get(n - 1).copied().unwrap_or(""), a - 1, needle) { contextual.push(*span) } else { guarded.push(*span) }
                    }
                    if !contextual.is_empty() {
                        notes.push(format!("{rel} — its staged CONTENT carries private needle #{i} of {shown} ({kind}-shaped) at {} place(s) as its own network repository identity; context only, not a machine-wide exemption", contextual.len()));
                    }
                    if guarded.is_empty() {
                        continue;
                    }
                    wh = guarded.iter().map(|(n, a, b)| format!("{rel}:{n}:{a}-{b}")).collect();
                }
                if !new_path {
                    let prior = prior.get_or_insert_with(|| parents.iter().filter_map(|p| parent_blob(repo, p, rel)).collect());
                    let mine = private_needle_count(&full, needle, own);
                    if mine <= prior.iter().map(|b| private_needle_count(b, needle, own)).max().unwrap_or(0) {
                        notes.push(format!("{rel} — its staged CONTENT carries private needle #{i} of {shown} ({kind}-shaped) on a line this commit edits, no more often than a parent's copy already does{pre}"));
                        continue;
                    }
                }
                for at in wh {
                    violations.push(format!("{at} — its staged CONTENT carries private needle #{i} of {shown} ({kind}-shaped), ADDED BY THIS COMMIT"));
                    rewrites.push(format!("{CORRECTED}{at} (needle #{i}, {kind}-shaped): {}", rewrite(kind)));
                }
            } else if contains(&full_low, &nb) {
                notes.push(format!("{rel} — its staged CONTENT carries private needle #{i} of {shown}{pre}"));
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
    for note in &s.notes {
        w(err, note);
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
        assert_eq!(network_identity(&format!("{}@{}:Org/Repo.git", "git", "github.com")), ["Org", "Repo", "github.com"].iter().map(|s| s.to_string()).collect());
        assert_eq!(network_identity("https://example.com:8443/a/b"), ["a", "b", "example.com"].iter().map(|s| s.to_string()).collect());
        assert!(network_identity("/local/path").is_empty());
        assert_eq!(size_finding("big.bin", (1 << 20) + 5), "big.bin — a 1,048,581-byte blob (ceiling 1,048,576 bytes, over by 5): not source");
        assert!(sql_source("t.js", b"const q = \"INSERT INTO t VALUES (1)\";\nrun(q);\n"));
        assert!(!sql_source("t.py", b"x = 1\n"));
    }
}
