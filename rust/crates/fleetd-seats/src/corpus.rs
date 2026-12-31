//! ```text
//! corpus backup [--dry] [--dest DIR] [--state-root DIR]
//! ```
//!
//! * COPY-ONLY. A source is opened read-only and never renamed, rewritten or removed. A changed transcript lands in
//!   today's dated dir, or a "<date>.<n>" revision dir when that path is taken: never over another file.
//! * NEVER LOSES A BYTE. An archived snapshot's name goes only when its bytes are proved an exact prefix of the
//!   source's new snapshot: the removal is logged to condense.jsonl and fsynced first. A transcript that only grew
//!   keeps its file, moved into today's dir and appended to (`extend`); any other change is a new whole copy.
//! * FAIL-OPEN per file: an unreadable transcript is reported and the run goes on; the manifest records only landed
//!   copies, so a failure retries next run.
//! * FAIL-SAFE on space: the whole plan must fit the dest filesystem plus a GiB, or nothing is copied.
//! * MOVED IS ARCHIVED. A daily a site mover recorded in "<archive>/.fleet-corpus/moved.jsonl" (copied no later than
//!   the row's ts) is archived where it went and is never copied again.
//! * RETENTION FIRST: every Claude config dir the census finds has its cleanupPeriodDays raised to
//!   corpus.claude_cleanup_days, so Claude Code's own cleanup never deletes a transcript before it is copied. A settings
//!   file outside the fleet home is the user's: it is raised only when their settings name that key, else said and left.

use fleetd_infra::fs::{configwrite, open_no_follow, read_no_follow, statvfs, LockGuard};
use fleetd_infra::text::repr as py_repr;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const GB: u64 = 1 << 30;
/// The dest fs must fit the plan plus this.
const MARGIN: u64 = GB;
const STATE_DIR_NAME: &str = ".fleet-corpus";
const CONDENSED: &str = "condense.jsonl";
const MOVED: &str = "moved.jsonl";
const CURSOR: &str = "scan-cursor.json";
/// Schema 2 caches both `.jsonl` and `.jsonl.zst` transcript names in each directory entry.
const CURSOR_SCHEMA: i64 = 2;
/// A directory whose mtime is this close to the scan's start may still be changing in the same clock tick: its listing
/// is not trusted next run (git's racy-index rule).
const RACY_NS: i128 = 2_000_000_000;
const RETENTION_KEY: &str = "cleanupPeriodDays";
/// The retention state of a settings file of the user's that the pass read and did not raise.
const LEFT: &str = "left";
const LEGACY_ENV_PREFIX: &str = "MELD_";
const VERB: &str = "fleet corpus backup";
pub const USAGE: &str = "usage: fleet corpus backup [--dry] [--dest DIR] [--state-root DIR]";

#[derive(Clone, Debug)]
pub struct Settings {
    /// Bytes read at a time from each file (1 MiB).
    pub compare_buffer_bytes: usize,
    /// corpus.dedup_prefix: a changed transcript's previous snapshot goes when it is a verified prefix of the new one.
    pub dedup_prefix: bool,
    /// corpus.claude_cleanup_days: the cleanupPeriodDays every census dir is raised to.
    pub claude_cleanup_days: i64,
    /// Whether the user's own settings name corpus.claude_cleanup_days: their word to raise it outside the fleet home too.
    pub claude_cleanup_named: bool,
    /// corpus.claude_config_globs: extra Claude config dir globs ({global} the fleet global dir, ~ the user's home).
    pub claude_config_globs: Vec<String>,
    /// ram.work_tmp: the disk TMPDIR default (None when the catalog has no such key).
    pub work_tmp: Option<String>,
}

pub type Environ<'a> = &'a dyn Fn(&str) -> Option<String>;

/// One transcript the scan found.
#[derive(Clone, Debug)]
struct Row {
    label: String,
    rel: String,
    p: String,
    sz: u64,
    mtns: i128,
}

#[derive(Clone, Debug, Default)]
struct Cost {
    roots: u64,
    dirs: u64,
    listed: u64,
    entries: u64,
    files: u64,
    links: u64,
    scan_s: Option<f64>,
    wall_s: Option<f64>,
    read_bytes: Option<u64>,
}

impl Cost {
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        for (k, v) in [("roots", self.roots), ("dirs", self.dirs), ("listed", self.listed), ("entries", self.entries),
                       ("files", self.files), ("links", self.links)] {
            m.insert(k.into(), json!(v));
        }
        if let Some(s) = self.scan_s {
            m.insert("scan_s".into(), json!(s));
        }
        if let Some(b) = self.read_bytes {
            m.insert("read_bytes".into(), json!(b));
        }
        if let Some(s) = self.wall_s {
            m.insert("wall_s".into(), json!(s));
        }
        Value::Object(m)
    }
}

/// The archive's state cannot be used as it stands: nothing is written.
#[derive(Debug)]
struct Refused(String);

// -- the roots -------------------------------------------------------------------------------------------------------

fn env_knob(environ: Environ, name: &str) -> Option<String> {
    // FLEET_<name>, then the older spelling; a present-but-empty FLEET_ one masks the older.
    environ(&format!("FLEET_{name}")).or_else(|| environ(&format!("{LEGACY_ENV_PREFIX}{name}")))
}

fn split_roots(raw: Option<String>) -> Vec<String> {
    raw.unwrap_or_default().split(':').filter(|r| !r.is_empty()).map(str::to_string).collect()
}

fn join(a: &str, b: &str) -> String {
    Path::new(a).join(b).to_string_lossy().into_owned()
}

/// Python's os.path.normpath, posix.
fn normpath(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let initial = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for c in p.split('/') {
        if c.is_empty() || c == "." {
            continue;
        }
        if c != ".." || (!initial && out.is_empty()) || out.last() == Some(&"..") {
            out.push(c);
        } else if !out.is_empty() {
            out.pop();
        }
    }
    let body = out.join("/");
    match (initial, body.is_empty()) {
        (true, _) => format!("/{body}"),
        (false, true) => ".".into(),
        (false, false) => body,
    }
}

/// Python's os.path.realpath: the resolved path, or the normalized one where nothing resolves.
fn realpath(p: &str) -> String {
    fs::canonicalize(p).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| normpath(p))
}

fn expanduser(p: &str, environ: Environ) -> String {
    match (p.strip_prefix('~'), environ("HOME")) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => format!("{home}{rest}"),
        _ => p.to_string(),
    }
}

fn glob_sorted(pattern: &str) -> Vec<String> {
    let mut got: Vec<String> = crate::home::glob(pattern).into_iter().map(|p| p.to_string_lossy().into_owned()).collect();
    got.sort();
    got
}

fn is_dir(p: &str) -> bool {
    Path::new(p).is_dir()
}

fn work_tmp_roots(environ: Environ, st: &Settings) -> Vec<String> {
    let gettempdir = std::env::temp_dir().to_string_lossy().into_owned();
    let mut out: Vec<String> = Vec::new();
    for root in [environ("CLAUDE_CODE_TMPDIR"), environ("TMPDIR"), environ("FLEET_WORK_TMP"), st.work_tmp.clone(),
                 Some(gettempdir), Some("/tmp".into())].into_iter().flatten() {
        if root.starts_with('/') {
            let root = normpath(&root);
            if !out.contains(&root) {
                out.push(root);
            }
        }
    }
    out
}

/// The recipes map of the newest resume live-set record that carries one, or empty.
fn newest_recipes(global_dir: &str) -> Vec<(String, Map<String, Value>)> {
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
    for path in crate::home::glob(&join(&join(global_dir, ".state/resume-live-set"), "*.json")) {
        if let Ok(m) = fs::metadata(&path).and_then(|m| m.modified()) {
            found.push((m, path));
        }
    }
    found.sort();
    for (_, path) in found.into_iter().rev() {
        let Some(Value::Object(doc)) = read_json(&path) else { continue };
        if let Some(Value::Object(recipes)) = doc.get("recipes") {
            let mut out: Vec<(String, Map<String, Value>)> =
                recipes.iter().filter_map(|(s, r)| r.as_object().map(|r| (s.clone(), r.clone()))).collect();
            out.sort_by(|a, b| a.0.cmp(&b.0));
            return out;
        }
    }
    Vec::new()
}

fn labeled_config_dirs(user_home: &str, fleet_home: &str, out: &mut Vec<(String, String)>, seen: &mut HashSet<String>) {
    let entries = |path: &str| -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(path)
            .map(|d| d.flatten().filter_map(|e| e.file_name().into_string().ok()).collect())
            .unwrap_or_default();
        names.sort();
        names
    };
    let mut add = |label: String, path: String, link_ok: bool| {
        let real = realpath(&path);
        let link = fs::symlink_metadata(&path).map(|m| m.file_type().is_symlink()).unwrap_or(false);
        if (!link_ok && link) || !is_dir(&real) || seen.contains(&real) {
            return;
        }
        seen.insert(real.clone());
        out.push((label, real));
    };
    let claude_root = join(user_home, ".claude-homes");
    for name in entries(&claude_root) {
        add(name.clone(), join(&claude_root, &name), false);
    }
    add("default-claude".into(), join(user_home, ".claude"), true);
    let seats = join(fleet_home, "_global/seats");
    for family in entries(&seats) {
        add(format!("seat:{family}"), join(&join(&seats, &family), "claude"), true);
        let instances = join(&join(&seats, &family), "instances");
        for instance in entries(&instances) {
            add(format!("seat:{family}/{instance}"), join(&join(&instances, &instance), "claude"), true);
        }
    }
}

/// THE census of Claude config dirs -> [(label, realpath)]: the credhomes, the default home, every seat and seat-instance
/// dir, each corpus.claude_config_globs match holding .claude.json or a projects/ dir, and each CLAUDE_CONFIG_DIR a seat
/// recipe captured.
fn claude_config_dirs(user_home: &str, global_dir: &str, st: &Settings) -> Vec<(String, String)> {
    let (mut census, mut seen) = (Vec::new(), HashSet::new());
    let fleet_home = Path::new(global_dir).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    labeled_config_dirs(user_home, &fleet_home, &mut census, &mut seen);
    let mut add = |label: String, path: &str, shaped: bool| {
        let real = realpath(path);
        if seen.contains(&real) || !is_dir(&real) {
            return;
        }
        if shaped && !(Path::new(&real).join(".claude.json").exists() || Path::new(&real).join("projects").is_dir()) {
            return;
        }
        seen.insert(real.clone());
        census.push((label, real));
    };
    for pattern in &st.claude_config_globs {
        let mut pattern = pattern.replace("{global}", global_dir);
        if pattern == "~" || pattern.starts_with("~/") {
            pattern = format!("{user_home}{}", &pattern[1..]);
        }
        for path in glob_sorted(&pattern) {
            add(format!("glob:{}", path.replacen(user_home, "~", 1)), &path, true);
        }
    }
    for (seat, rec) in newest_recipes(global_dir) {
        if let Some(Value::String(cdir)) = rec.get("env").and_then(Value::as_object).and_then(|e| e.get("CLAUDE_CONFIG_DIR")) {
            if !cdir.is_empty() {
                add(format!("recipe:{seat}"), cdir, false);
            }
        }
    }
    census
}

fn is_transcript_name(name: &str) -> bool {
    name.ends_with(".jsonl") || name.ends_with(".jsonl.zst")
}

fn plain_transcript_path(path: &str) -> Option<&str> {
    path.strip_suffix(".zst").filter(|p| p.ends_with(".jsonl"))
}

#[derive(Clone, Copy)]
enum Match {
    Transcript,
    Rollout,
    UnderTranscriptDir,
}

impl Match {
    fn takes(self, name: &str, reldir: &[String]) -> bool {
        match self {
            Match::Transcript => is_transcript_name(name),
            Match::Rollout => name.starts_with("rollout-") && is_transcript_name(name),
            Match::UnderTranscriptDir => {
                is_transcript_name(name) && reldir.iter().any(|p| p == "projects" || p == "subagents")
            }
        }
    }
}

struct Spec {
    label: &'static str,
    roots: Vec<(String, String)>,
    takes: Match,
}

fn label_word(label: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for c in label.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            out.push(c);
            gap = false;
        } else if !gap {
            out.push('-');
            gap = true;
        }
    }
    out.trim_matches('-').to_string()
}

fn source_specs(user_home: &str, global_dir: &str, environ: Environ, st: &Settings, tmp_roots: Option<&[String]>) -> Vec<Spec> {
    let expand = |patterns: Vec<String>| -> Vec<(String, String)> {
        patterns.iter().flat_map(|p| glob_sorted(p)).map(|r| (r, String::new())).collect()
    };
    let mut claude_globs = vec![join(user_home, ".claude/projects"), join(user_home, ".claude-homes/*/projects")];
    claude_globs.extend(split_roots(env_knob(environ, "CLAUDE_ROOTS")));
    let claude = expand(claude_globs);
    let fixed: HashSet<String> = claude.iter().map(|(r, _)| realpath(r)).collect();
    let mut config = Vec::new();
    for (label, path) in claude_config_dirs(user_home, global_dir, st) {
        let proj = join(&path, "projects");
        if !fixed.contains(&realpath(&proj)) && is_dir(&proj) {
            config.push((proj, label_word(&label)));
        }
    }
    let homes_dir = env_knob(environ, "CODEX_HOMES_DIR").unwrap_or_else(|| join(user_home, ".codex-homes"));
    let homes = realpath(&expanduser(&homes_dir, environ));
    let mut codex_globs = vec![join(user_home, ".codex/sessions"), join(user_home, ".codex-homes"), homes];
    codex_globs.extend(split_roots(env_knob(environ, "CODEX_ROOTS")));
    let tmp_roots: Vec<String> = match tmp_roots {
        Some(t) => t.to_vec(),
        None => work_tmp_roots(environ, st),
    };
    let tmp = tmp_roots.iter().map(|r| join(r, "claude-*")).collect();
    vec![
        Spec { label: "claude", roots: claude, takes: Match::Transcript },
        Spec { label: "claude-config", roots: config, takes: Match::Transcript },
        Spec { label: "codex", roots: expand(codex_globs), takes: Match::Rollout },
        Spec { label: "tmp", roots: expand(tmp), takes: Match::UnderTranscriptDir },
    ]
}

// -- the scan --------------------------------------------------------------------------------------------------------

/// (subdirectory names, transcript-shaped file names, entries read, links) of one directory, never following a link to
/// a directory and skipping every name that starts with a dot. A link is kept only when it is named like a transcript.
fn list_dir(path: &str) -> io::Result<(Vec<String>, Vec<String>, u64, u64)> {
    let (mut subdirs, mut files, mut entries, mut links) = (Vec::new(), Vec::new(), 0u64, 0u64);
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        entries += 1;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if name.starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            subdirs.push(name);
        } else if is_transcript_name(&name) {
            files.push(name);
        } else if kind.is_symlink() {
            links += 1;
        }
    }
    subdirs.sort();
    files.sort();
    Ok((subdirs, files, entries, links))
}

fn mtime_ns(m: &fs::Metadata) -> i128 {
    i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec())
}

fn names(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().filter_map(|n| n.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// Each .jsonl or .jsonl.zst under root as (directory, reldir parts, name). A directory whose (inode, mtime) matches
/// old's entry reuses that entry's names; every other is listed. new gets each visited directory's entry.
fn walk(root: &str, old: &Map<String, Value>, new: &mut Map<String, Value>, cost: &mut Cost, started_ns: i128) -> Vec<(String, Vec<String>, String)> {
    let mut found = Vec::new();
    let mut stack: Vec<(String, Vec<String>)> = vec![(root.to_string(), Vec::new())];
    while let Some((path, rel)) = stack.pop() {
        let st = if rel.is_empty() { fs::metadata(&path) } else { fs::symlink_metadata(&path) };
        let Ok(st) = st else { continue };
        if !st.is_dir() {
            continue;
        }
        cost.dirs += 1;
        let mtns = mtime_ns(&st);
        let was = old.get(&path).and_then(Value::as_array).filter(|w| w.len() == 5);
        let kept = was.filter(|w| {
            w[0].as_u64() == Some(st.ino()) && !w[1].is_null() && w[1].as_i64().map(i128::from) == Some(mtns)
        });
        let (subdirs, files, links) = match kept {
            Some(w) => (names(w.get(2)), names(w.get(3)), w[4].as_u64().unwrap_or(0)),
            None => {
                let Ok((subdirs, files, entries, links)) = list_dir(&path) else { continue };
                cost.listed += 1;
                cost.entries += entries;
                (subdirs, files, links)
            }
        };
        cost.links += links;
        let racy = mtns >= started_ns - RACY_NS;
        let mt = if racy { Value::Null } else { json!(mtns as i64) };
        new.insert(path.clone(), json!([st.ino(), mt, subdirs, files, links]));
        for name in &files {
            found.push((path.clone(), rel.clone(), name.clone()));
        }
        for name in subdirs.iter().rev() {
            let mut r = rel.clone();
            r.push(name.clone());
            stack.push((join(&path, name), r));
        }
    }
    found
}

/// A path's claim to a file two paths reach: one the manifest knows beats one it doesn't, the later copy beats the
/// earlier, and a tie keeps the first met.
fn rank(known: &Map<String, Value>, path: &str) -> (u8, String) {
    if let Some(ent) = known.get(path).and_then(Value::as_object) {
        return (2, ent.get("ts").and_then(Value::as_str).unwrap_or("").to_string());
    }
    if let Some(ent) = plain_transcript_path(path).and_then(|p| known.get(p)).and_then(Value::as_object) {
        return (1, ent.get("ts").and_then(Value::as_str).unwrap_or("").to_string());
    }
    (0, String::new())
}

/// Every transcript under the specs' roots -> (rows, the new cursor), inode-deduped with the first root winning.
fn scan(specs: &[Spec], cursor: Option<&Value>, cost: &mut Cost, known: &Map<String, Value>) -> (Vec<Row>, Value) {
    let empty = Map::new();
    let old = cursor.and_then(|c| c.get("dirs")).and_then(Value::as_object).unwrap_or(&empty);
    let mut new = Map::new();
    let started_ns = fleetd_infra::time::unix_now_ns().unwrap_or(0);
    // The inode key a transcript is deduped on, the paths once walked, the rows found, and the (label, dev, ino) roots
    // already entered: kept as separate bindings so each names its own type rather than a four-tuple clippy flags.
    let mut seen: HashMap<(u64, u64), usize> = HashMap::new();
    let mut rels: HashSet<String> = HashSet::new();
    let mut rows: Vec<Row> = Vec::new();
    let mut walked: HashSet<(&str, u64, u64)> = HashSet::new();
    for spec in specs {
        for (root, sub) in &spec.roots {
            let Ok(rst) = fs::metadata(root) else { continue };
            if !rst.is_dir() || !walked.insert((spec.label, rst.dev(), rst.ino())) {
                continue;
            }
            cost.roots += 1;
            for (directory, reldir, name) in walk(root, old, &mut new, cost, started_ns) {
                if name.contains(".flat.") || !spec.takes.takes(&name, &reldir) {
                    continue;
                }
                let p = join(&directory, &name);
                cost.files += 1;
                let Ok(st) = fs::metadata(&p) else { continue };
                if !st.is_file() {
                    continue;
                }
                let key = (st.dev(), st.ino());
                if let Some(&at) = seen.get(&key) {
                    if rank(known, &p) <= rank(known, &rows[at].p) {
                        continue;
                    }
                }
                let mut relpath = reldir.join("/");
                relpath = if relpath.is_empty() { name.clone() } else { format!("{relpath}/{name}") };
                let mut rel = join(&join(spec.label, sub), &relpath);
                if rels.contains(&rel) {
                    // two roots, one relpath, different bytes
                    let tag: String = fleetd_infra::crypto::sha256_hex(root.as_bytes()).chars().take(8).collect();
                    rel = join(&join(&join(spec.label, sub), &tag), &relpath);
                }
                rels.insert(rel.clone());
                let row = Row { label: spec.label.to_string(), rel, p, sz: st.len(), mtns: mtime_ns(&st) };
                match seen.get(&key) {
                    Some(&at) => rows[at] = row,
                    None => {
                        seen.insert(key, rows.len());
                        rows.push(row);
                    }
                }
            }
        }
    }
    (rows, json!({"schema": CURSOR_SCHEMA, "dirs": Value::Object(new)}))
}

// -- the archive's state ---------------------------------------------------------------------------------------------

fn read_json(path: &Path) -> Option<Value> {
    let bytes = read_no_follow(path, u64::MAX, false).ok()?.0;
    serde_json::from_slice(&bytes).ok()
}

/// <dest>/.fleet-corpus/<name>. An archive whose state sits only under an older spelling (.<word>-corpus) refuses: a
/// fresh state there would copy the whole estate again.
fn state_path(dest: &str, name: &str) -> Result<PathBuf, Refused> {
    let state = Path::new(dest).join(STATE_DIR_NAME);
    if !state.is_dir() {
        let mut older: Vec<String> = fs::read_dir(dest)
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|n| n.starts_with('.') && n.ends_with("-corpus") && n != STATE_DIR_NAME && Path::new(dest).join(n).is_dir())
                    .collect()
            })
            .unwrap_or_default();
        if !older.is_empty() {
            older.sort();
            return Err(Refused(format!(
                "the archive's state is under {} only; run \u{60}fleet corpus status --dest {dest}\u{60} with an earlier archive layout once to migrate it",
                older.join(", ")
            )));
        }
    }
    Ok(state.join(name))
}

fn load_manifest(dest: &str) -> Result<Map<String, Value>, Refused> {
    Ok(match read_json(&state_path(dest, "manifest.json")?) {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    })
}

/// json.dumps(doc) through one atomic rename.
// writes: ~/corpus-archive; asked fleet corpus backup
fn save_json(path: &Path, doc: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let text = fleetd_infra::pyjson::dumps_value(doc, None, false);
    fleetd_infra::fs::replace_atomic(path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| io::Error::other(e.to_string()))
}

/// {daily: its newest move row} from moved.jsonl. No file is no move; a row without a plain daily name and a ts is
/// skipped; an unreadable file refuses the pass, since reading it as empty would copy every moved daily back.
fn load_moved(dest: &str) -> Result<HashMap<String, Map<String, Value>>, Refused> {
    let mut out: HashMap<String, Map<String, Value>> = HashMap::new();
    let path = state_path(dest, MOVED)?;
    let bytes = match read_no_follow(&path, u64::MAX, false) {
        Ok((b, _)) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(Refused(format!("{MOVED} is unreadable ({e}); without it every moved daily would be copied back"))),
    };
    let text = String::from_utf8(bytes)
        .map_err(|e| Refused(format!("{MOVED} is unreadable ({e}); without it every moved daily would be copied back")))?;
    for line in text.lines() {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
        let daily = row.get("daily").and_then(Value::as_str).unwrap_or("").to_string();
        let ts = row.get("ts").and_then(Value::as_str).unwrap_or("").to_string();
        if daily.is_empty() || daily.contains('/') || daily == "." || daily == ".." || ts.is_empty() {
            continue;
        }
        let newer = out.get(&daily).map(|r| ts.as_str() >= r.get("ts").and_then(Value::as_str).unwrap_or("")).unwrap_or(true);
        if newer {
            out.insert(daily, row);
        }
    }
    Ok(out)
}

fn load_cursor(dest: &str) -> Result<Option<Value>, Refused> {
    let doc = read_json(&state_path(dest, CURSOR)?);
    Ok(doc.filter(|d| d.get("schema").and_then(Value::as_i64) == Some(CURSOR_SCHEMA) && d.get("dirs").is_some_and(Value::is_object)))
}

/// The archive's one-writer lock, taken without waiting: a pass while another writer holds it refuses.
fn take_lock(dest: &str) -> Result<LockGuard, Refused> {
    let path = state_path(dest, "lock")?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| Refused(format!("{}: {e}", parent.display())))?;
    }
    if fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
        return Err(Refused(format!("{} is not a regular file", path.display())));
    }
    LockGuard::try_exclusive(&path).map_err(|e| match e.kind() {
        io::ErrorKind::WouldBlock => Refused(format!("another writer holds {}", path.display())),
        _ => Refused(format!("{}: {e}", path.display())),
    })
}

// -- the copy --------------------------------------------------------------------------------------------------------

fn ent_str<'a>(ent: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    ent.get(key).and_then(Value::as_str)
}

/// (pending, unchanged, elsewhere): pending is new or grown, plus rows whose archived copy is gone with no move row for
/// its daily dated at or after the copy; elsewhere is rows whose copy went with a recorded move. A packed `.jsonl.zst`
/// not yet recorded under its own path is covered when its plain `.jsonl` is recorded with the same mtime (in-place
/// compression preserves mtime) and that archived copy is still on disk or recorded moved.
fn plan(rows: &[Row], man: &Map<String, Value>, dest: &str, moved: &HashMap<String, Map<String, Value>>) -> (Vec<Row>, Vec<Row>, Vec<Row>) {
    let (mut pending, mut unchanged, mut elsewhere) = (Vec::new(), Vec::new(), Vec::new());
    for r in rows {
        let ent = match man.get(&r.p).and_then(Value::as_object) {
            Some(e) => {
                let same = e.get("sz").and_then(Value::as_u64) == Some(r.sz)
                    && e.get("mtns").and_then(Value::as_i64).map(i128::from) == Some(r.mtns);
                same.then_some(e)
            }
            None => plain_transcript_path(&r.p)
                .and_then(|plain| man.get(plain))
                .and_then(Value::as_object)
                .filter(|e| e.get("mtns").and_then(Value::as_i64).map(i128::from) == Some(r.mtns)),
        };
        let Some(ent) = ent else {
            pending.push(r.clone());
            continue;
        };
        let dest_rel = ent_str(ent, "dest").unwrap_or("");
        if Path::new(dest).join(dest_rel).exists() {
            unchanged.push(r.clone());
            continue;
        }
        let daily = ent.get("dest").map(|d| d.as_str().map(str::to_string).unwrap_or_else(|| "None".into())).unwrap_or_else(|| "None".into());
        let daily = daily.split('/').next().unwrap_or("").to_string();
        let ts = ent_str(ent, "ts").unwrap_or("");
        match moved.get(&daily) {
            Some(went) if ts <= went.get("ts").and_then(Value::as_str).unwrap_or("") => elsewhere.push(r.clone()),
            _ => pending.push(r.clone()),
        }
    }
    (pending, unchanged, elsewhere)
}

fn now_ts() -> String {
    fleetd_infra::time::UtcTimestamp::now().map(|t| t.format_utc_seconds()).unwrap_or_default()
}

fn relpath(path: &Path, dest: &str) -> String {
    path.strip_prefix(dest).unwrap_or(path).to_string_lossy().into_owned()
}

/// fsync one directory, opened read-only through its own name.
fn fsync_dir(dir: &Path) -> io::Result<()> {
    open_no_follow(dir, OpenOptions::new().read(true), true)?.sync_all()
}

/// Read up to want bytes, as a file's read(n) answers.
fn read_up_to(f: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        let n = f.read(&mut buf[got..])?;
        if n == 0 {
            break;
        }
        got += n;
    }
    Ok(got)
}

/// sha256 of old when its bytes are an exact prefix of new's, else None. An unreadable file is an error.
fn prefix_sha(old: &Path, new: &Path, buf: usize) -> io::Result<Option<String>> {
    let mut a = File::open(old)?;
    // fail-open-allow: as above, the newer snapshot.
    let mut b = File::open(new)?;
    if a.metadata()?.len() > b.metadata()?.len() {
        return Ok(None);
    }
    let mut h = fleetd_infra::crypto::Sha256Running::new();
    let (mut ca, mut cb) = (vec![0u8; buf.max(1)], vec![0u8; buf.max(1)]);
    loop {
        let n = read_up_to(&mut a, &mut ca)?;
        if n == 0 {
            break;
        }
        let m = read_up_to(&mut b, &mut cb[..n])?;
        if m != n || ca[..n] != cb[..n] {
            return Ok(None);
        }
        h.update(&ca[..n]);
    }
    Ok(Some(h.hexdigest()))
}

/// THE removal of an archived snapshot that another file supersedes: old goes only when prefix_sha proves its bytes an
/// exact prefix of new, a different file. -> the removed size, or None when old stays.
fn drop_superseded(dest: &str, old: &Path, new: &Path, why: &str, buf: usize) -> Option<u64> {
    let size = fs::symlink_metadata(old).ok()?.len();
    let sha = prefix_sha(old, new, buf).ok()??;
    let (ma, mb) = (fs::metadata(old).ok()?, fs::metadata(new).ok()?);
    if (ma.dev(), ma.ino()) == (mb.dev(), mb.ino()) {
        return None;
    }
    record_then_remove(dest, old, new, (size, &sha), why).then_some(size)
}

/// THE ONE removal of a name in the archive, of bytes the caller has proved `new` to hold at its start. The removal row
/// is appended to condense.jsonl and fsynced, with every directory from the kept snapshot and the log to the root,
/// BEFORE the remove.
// writes: ~/corpus-archive; asked fleet corpus backup
fn record_then_remove(dest: &str, old: &Path, new: &Path, (size, sha): (u64, &str), why: &str) -> bool {
    let Ok(receipt) = state_path(dest, CONDENSED) else { return false };
    let row = json!({"ts": now_ts(), "path": relpath(old, dest), "size": size, "sha256": sha, "by": relpath(new, dest), "why": why});
    let logged = (|| -> io::Result<()> {
        open_no_follow(new, OpenOptions::new().read(true), true)?.sync_all()?;
        if let Some(parent) = receipt.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut f = open_no_follow(&receipt, OpenOptions::new().read(true).append(true).create(true).mode(0o666), false)?;
        let end = f.seek(SeekFrom::End(0))?;
        let mut line = Vec::new();
        if end > 0 {
            let mut last = [0u8; 1];
            f.seek(SeekFrom::End(-1))?;
            f.read_exact(&mut last)?;
            if last[0] != b'\n' {
                line.push(b'\n');
            }
        }
        line.extend_from_slice(fleetd_infra::pyjson::dumps_value(&row, None, false).as_bytes());
        line.push(b'\n');
        f.write_all(&line)?;
        f.flush()?;
        f.sync_all()?;
        for path in [new, receipt.as_path()] {
            let mut dir = fs::canonicalize(path)?.parent().map(Path::to_path_buf);
            while let Some(d) = dir {
                fsync_dir(&d)?;
                dir = d.parent().map(Path::to_path_buf);
            }
        }
        Ok(())
    })();
    logged.is_ok() && fs::remove_file(old).is_ok()
}

/// A grown transcript whose archived snapshot is still its exact beginning gets only its new end written: that file
/// moves (a second name in today's dated dir, then the old name's removal, so a whole dated dir another program carries
/// away is never written into) and only then is appended to. -> (its path, the sha256 of its bytes); None: not such a
/// file, to be copied whole. A file with a second name (a cut between the two steps, a removal that failed) is never
/// written, and the caller keeps one two sources share from here. Bytes in the archive are only ever added: a cut
/// mid-way leaves a longer beginning, which a later run finishes.
// writes: ~/corpus-archive; asked fleet corpus backup
fn extend(row: &Row, prior: &Path, dest: &str, date: &str, cost: &mut Cost, buf: usize) -> io::Result<Option<(PathBuf, String)>> {
    let Ok(mut old) = open_no_follow(prior, OpenOptions::new().read(true).append(true), false) else { return Ok(None) };
    let meta = old.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Ok(None);
    }
    let old_len = meta.len();
    // fail-open-allow: as copy_one's full copy opens its source.
    let mut src = File::open(&row.p)?;
    let mut h = fleetd_infra::crypto::Sha256Running::new();
    let (mut held, mut chunk) = (vec![0u8; buf], vec![0u8; buf]);
    let mut left = old_len;
    while left > 0 {
        let want = left.min(buf as u64) as usize;
        let n = read_up_to(&mut old, &mut held[..want])?;
        if n == 0 || read_up_to(&mut src, &mut chunk[..n])? != n || held[..n] != chunk[..n] {
            return Ok(None);
        }
        h.update(&chunk[..n]);
        cost.read_bytes = Some(cost.read_bytes.unwrap_or(0) + n as u64);
        left -= n as u64;
    }
    let mut n = src.read(&mut chunk)?;
    if n == 0 {
        return Ok(Some((prior.to_path_buf(), h.hexdigest())));
    }
    let old_sha = h.clone().hexdigest();
    let today = prior.strip_prefix(dest).ok().and_then(|p| p.components().next())
        .and_then(|d| d.as_os_str().to_str())
        .is_some_and(|d| d == date || d.strip_prefix(date).is_some_and(|r| r.starts_with('.')));
    let at = if today {
        prior.to_path_buf()
    } else {
        let Ok(at) = land(prior, dest, date, &row.rel) else { return Ok(None) };
        if !record_then_remove(dest, prior, &at, (old_len, &old_sha), &format!("backup {}", row.p)) {
            return Ok(None);
        }
        at
    };
    if old.metadata()?.nlink() != 1 {
        return Ok(None);
    }
    while n > 0 {
        old.write_all(&chunk[..n])?;
        h.update(&chunk[..n]);
        cost.read_bytes = Some(cost.read_bytes.unwrap_or(0) + n as u64);
        n = src.read(&mut chunk)?;
    }
    old.sync_all()?;
    let when = UNIX_EPOCH + Duration::from_nanos(row.mtns.max(0) as u64);
    old.set_times(fs::FileTimes::new().set_accessed(when).set_modified(when))?;
    Ok(Some((at, h.hexdigest())))
}

/// Link scratch tmp into <dest>/<date>/<rel>, or the first free <date>.<n>/<rel>: never over another file.
// writes: ~/corpus-archive; asked fleet corpus backup
fn land(tmp: &Path, dest: &str, date: &str, rel: &str) -> io::Result<PathBuf> {
    for n in 0u64.. {
        let daily = if n == 0 { date.to_string() } else { format!("{date}.{n}") };
        let dst = Path::new(dest).join(daily).join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::hard_link(tmp, &dst) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
        if let Some(parent) = dst.parent() {
            fsync_dir(parent)?;
        }
        return Ok(dst);
    }
    Err(io::Error::other("no free revision dir"))
}

enum Landed {
    Copied,
    Refreshed,
    Superseded,
}

/// One transcript into the dated archive: stream-copied hashing en route into scratch, fsynced, then linked no-clobber
/// into the first free slot. A hash equal to the recorded one means the bytes are archived already (mtime churn): the
/// scratch goes and the cursor is refreshed.
// writes: ~/corpus-archive; asked fleet corpus backup
fn copy_one(row: &Row, dest: &str, date: &str, man: &mut Map<String, Value>, shared: &HashSet<String>,
            cost: &mut Cost, st: &Settings) -> io::Result<(Landed, u64)> {
    let prev = man.get(&row.p).and_then(Value::as_object).cloned().unwrap_or_default();
    let prev_dest = ent_str(&prev, "dest").filter(|d| !d.is_empty()).map(str::to_string);
    let prior = prev_dest.as_ref().map(|d| Path::new(dest).join(d));
    // A snapshot the manifest names for a second source too is kept as it stands: neither written nor removed.
    let supersede = st.dedup_prefix && prev_dest.as_ref().is_some_and(|d| !shared.contains(d));
    let first = Path::new(dest).join(date).join(&row.rel);
    if let Some(parent) = first.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.{}.part", first.display(), std::process::id()));
    let buf = st.compare_buffer_bytes.max(1);
    let mut owned = false;
    let result = (|| -> io::Result<(Landed, u64, String, String)> {
        if let (Some(prior), true) = (&prior, supersede) {
            if let Some((at, sha)) = extend(row, prior, dest, date, cost, buf)? {
                let state = if &at != prior {
                    Landed::Superseded
                } else if ent_str(&prev, "sha") == Some(sha.as_str()) {
                    Landed::Refreshed
                } else {
                    Landed::Copied
                };
                return Ok((state, 0, relpath(&at, dest), sha));
            }
        }
        let mut src = File::open(&row.p)?;
        let mut out = open_no_follow(&tmp, OpenOptions::new().write(true).create_new(true).mode(0o666), false)?;
        owned = true;
        let mut h = fleetd_infra::crypto::Sha256Running::new();
        let mut chunk = vec![0u8; buf];
        loop {
            let n = src.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            h.update(&chunk[..n]);
            out.write_all(&chunk[..n])?;
            cost.read_bytes = Some(cost.read_bytes.unwrap_or(0) + n as u64);
        }
        out.flush()?;
        out.sync_all()?;
        let sha = h.hexdigest();
        if ent_str(&prev, "sha") == Some(sha.as_str()) && prior.as_ref().is_some_and(|p| p.exists()) {
            return Ok((Landed::Refreshed, 0, prev_dest.clone().unwrap_or_default(), sha));
        }
        let when = UNIX_EPOCH + Duration::from_nanos(row.mtns.max(0) as u64);
        out.set_times(fs::FileTimes::new().set_accessed(when).set_modified(when))?;
        drop(out);
        let dst = land(&tmp, dest, date, &row.rel)?;
        let dest_rel = relpath(&dst, dest);
        let gone = match (&prior, supersede) {
            (Some(prior), true) => drop_superseded(dest, prior, &dst, &format!("backup {}", row.p), buf),
            _ => None,
        };
        Ok(match gone {
            Some(freed) => (Landed::Superseded, freed, dest_rel, sha),
            None => (Landed::Copied, 0, dest_rel, sha),
        })
    })();
    if owned && fs::symlink_metadata(&tmp).is_ok() {
        let _ = fs::remove_file(&tmp); // dest-side scratch only
    }
    let (state, freed, dest_rel, sha) = result?;
    man.insert(row.p.clone(), json!({"sz": row.sz, "mtns": row.mtns as i64, "sha": sha, "dest": dest_rel, "ts": now_ts()}));
    Ok((state, freed))
}

fn human(n: u64) -> String {
    let mut v = n as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if v < 1024.0 || unit == "GB" {
            return if unit == "B" { format!("{n}{unit}") } else { format!("{v:.1}{unit}") };
        }
        v /= 1024.0;
    }
    format!("{n}B")
}

// -- retention -------------------------------------------------------------------------------------------------------

/// A cleanupPeriodDays value that is a number (never a bool).
fn days(v: &fleetd_infra::pyjson::PyJson) -> Option<f64> {
    use fleetd_infra::pyjson::PyJson;
    match v {
        PyJson::Int(d) => d.parse::<f64>().ok(),
        PyJson::Float(f) => Some(*f),
        _ => None,
    }
}

fn py_str(v: Option<&fleetd_infra::pyjson::PyJson>) -> String {
    use fleetd_infra::pyjson::PyJson;
    match v {
        None | Some(PyJson::Null) => "None".into(),
        Some(PyJson::Bool(b)) => if *b { "True".into() } else { "False".into() },
        Some(PyJson::Int(d)) => d.clone(),
        Some(PyJson::Float(f)) => fleetd_infra::pyjson::float_repr(*f),
        Some(PyJson::Str(s)) => s.clone(),
        Some(other) => fleetd_infra::pyjson::dumps_spaced(other),
    }
}

/// (state, held) for one config dir, read only: ok, low, absent, invalid or unreadable.
fn retention_reading(config_dir: &str, want: i64) -> (&'static str, String) {
    use fleetd_infra::pyjson::PyJson;
    let raw = match File::open(Path::new(config_dir).join("settings.json")).and_then(|mut f| {
        let mut b = Vec::new();
        f.read_to_end(&mut b).map(|_| b)
    }) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return ("absent", "None".into()),
        Err(e) => return ("unreadable", format!("OSError: {e}")),
    };
    let text = if raw.is_empty() { "{}".to_string() } else { String::from_utf8_lossy(&raw).into_owned() };
    let Some(body) = fleetd_infra::pyjson::loads(&text) else {
        return ("unreadable", "JSONDecodeError: settings.json does not parse".into());
    };
    if !matches!(body, PyJson::Object(_)) {
        return ("unreadable", "settings.json root is not an object".into());
    }
    let Some(held) = body.get(RETENTION_KEY) else { return ("absent", "None".into()) };
    match days(held) {
        None => ("invalid", py_str(Some(held))),
        Some(d) => (if d >= want as f64 { "ok" } else { "low" }, py_str(Some(held))),
    }
}

/// Raise one config dir's settings.json cleanupPeriodDays to at least want; never lowers a larger value, keeps every
/// other key and the mode, writes through a symlinked settings.json -> (state, detail). `copy` first leaves the one copy
/// fleet keeps beside a file of the user's (crate::seathooks::BACKUP_SUFFIX).
/// It goes through the config writer, as every other writer of a home's settings.json does.
// writes: <claude home>/settings.json; named corpus.claude_cleanup_days
fn ensure_claude_retention(config_dir: &str, want: i64, copy: bool, backups: &Path) -> (&'static str, String) {
    use fleetd_infra::pyjson::PyJson;
    if !is_dir(config_dir) {
        return ("fail", format!("{config_dir} is not a directory"));
    }
    let path = PathBuf::from(realpath(&join(config_dir, "settings.json")));
    let shown = path.display().to_string();
    let (mut said, mut locked) = (("fail", String::new()), false);
    let saved = configwrite::update(&path, "json", backups, |got| {
        let mut body = if got.content.is_empty() { PyJson::Object(Vec::new()) } else {
            fleetd_infra::pyjson::loads(&got.content).ok_or_else(|| format!("{shown} does not parse; left untouched"))?
        };
        if !matches!(body, PyJson::Object(_)) {
            return Err(format!("{shown} root is not an object; left untouched"));
        }
        let held = body.get(RETENTION_KEY).cloned();
        if held.as_ref().and_then(days).is_some_and(|d| d >= want as f64) {
            said = ("ok", format!("{shown} {RETENTION_KEY}={}", py_str(held.as_ref())));
            return Ok(None);
        }
        // The first look is before the lock: the copy waits for the second.
        if copy && locked && got.exists && !crate::seathooks::has_copy(&path) {
            crate::seathooks::keep_copy(&path, &got.content)?;
        }
        locked = true;
        body.set(RETENTION_KEY, PyJson::int(want));
        let was = held.as_ref().map_or_else(|| "absent".to_string(), fleetd_infra::pyjson::dumps_spaced);
        said = (if got.exists { "raised" } else { "created" }, format!("{shown} {RETENTION_KEY} {was} -> {want}"));
        Ok(Some(fleetd_infra::pyjson::dumps_indented_utf8(&body, 2) + "\n"))
    });
    match saved {
        Ok(_) => said,
        Err(why) => ("fail", format!("{config_dir}: {why}")),
    }
}

/// ensure_claude_retention over the census; apply=false plans read only. A settings file whose real path is outside
/// `fleet_home` is the user's and is only read, unless their settings name the key (0.1.2 raised every one).
fn retention_heal(dirs: &[(String, String)], fleet_home: &str, st: &Settings, apply: bool, backups: Result<&Path, &str>) -> Vec<(String, String, String, String)> {
    let (want, own) = (st.claude_cleanup_days, realpath(fleet_home));
    dirs.iter()
        .map(|(label, path)| {
            let users = !Path::new(&realpath(&join(path, "settings.json"))).starts_with(&own);
            let (reading, held) = retention_reading(path, want);
            if users && !st.claude_cleanup_named && reading != "ok" {
                let detail = format!("{path}/settings.json is yours, left as it is ({RETENTION_KEY}={held})");
                (label.clone(), path.clone(), LEFT.to_string(), detail)
            } else if apply {
                let (state, detail) = backups.map_or_else(|why| ("fail", why.to_owned()), |dir| ensure_claude_retention(path, want, users, dir));
                (label.clone(), path.clone(), state.to_string(), detail)
            } else {
                let state = if reading == "ok" { "ok" } else { "would-raise" };
                (label.clone(), path.clone(), state.to_string(), format!("{path} {RETENTION_KEY}={held}"))
            }
        })
        .collect()
}

// -- the pass --------------------------------------------------------------------------------------------------------

struct Report {
    rows: Vec<Row>,
    pending: Vec<Row>,
    unchanged: Vec<Row>,
    elsewhere: Vec<Row>,
    date: String,
    bytes: u64,
    copied: u64,
    refreshed: u64,
    superseded: u64,
    freed: u64,
    errors: Vec<String>,
    aborted: Option<String>,
    retention: Vec<(String, String, String, String)>,
    cost: Cost,
}

/// The last part of a path: a transcript's own name, which holds its session's or helper's id.
fn file_name(p: &str) -> String {
    p.rsplit('/').next().unwrap_or(p).to_string()
}

/// The verb's engine; copies only when not dry. Per-file fail-open; the manifest is saved even on a partial run, and
/// errored files stay out of it so they retry.
// writes: ~/corpus-archive; asked fleet corpus backup
fn backup(dest: &str, specs: &[Spec], dirs: &[(String, String)], global_dir: &str, st: &Settings, dry: bool, now: f64) -> Result<Report, Refused> {
    state_path(dest, "manifest.json")?; // refuse an older-only state before any write
    let words = crate::duty::hook_settings(Path::new(global_dir));
    let backups = crate::seathooks::backups_dir(&words);
    let heal = retention_heal(dirs, &parent(global_dir), st, !dry, backups.as_deref().map_err(String::as_str));
    let started = Instant::now();
    let mut cost = Cost::default();
    if !dry {
        fs::create_dir_all(dest).map_err(|e| Refused(format!("{dest}: {e}")))?;
    }
    let _lock = if dry { None } else { Some(take_lock(dest)?) };
    let mut man = load_manifest(dest)?;
    let cursor = load_cursor(dest)?;
    let (rows, cursor) = scan(specs, cursor.as_ref(), &mut cost, &man);
    cost.scan_s = Some(round3(started.elapsed().as_secs_f64()));
    let (pending, unchanged, elsewhere) = plan(&rows, &man, dest, &load_moved(dest)?);
    let (y, m, d) = fleetd_infra::time::Zone::local().date_at(now as i64);
    let date = format!("{y:04}-{m:02}-{d:02}");
    let bytes = pending.iter().map(|r| r.sz).sum();
    let mut rep = Report { rows, pending, unchanged, elsewhere, date, bytes, copied: 0, refreshed: 0, superseded: 0, freed: 0,
                           errors: Vec::new(), aborted: None, retention: heal, cost: Cost::default() };
    if dry {
        rep.cost = cost;
        return Ok(rep);
    }
    if let Ok(path) = state_path(dest, CURSOR) {
        let _ = save_json(&path, &cursor);
    }
    if !rep.pending.is_empty() {
        let free = statvfs(Path::new(dest)).map(|space| space.avail).unwrap_or(0);
        if rep.bytes + MARGIN > free {
            rep.aborted = Some(format!(
                "plan {} + {} margin exceeds free {} on {dest}; point FLEET_CORPUS_DEST at a larger mount",
                human(rep.bytes), human(MARGIN), human(free)
            ));
            rep.cost = cost;
            return Ok(rep);
        }
        let (mut named, mut shared) = (HashSet::new(), HashSet::new());
        for d in man.values().filter_map(|e| e.as_object().and_then(|e| ent_str(e, "dest"))).filter(|d| !d.is_empty()) {
            if !named.insert(d.to_string()) {
                shared.insert(d.to_string());
            }
        }
        cost.read_bytes = Some(0);
        // A seat that moves takes its transcripts with it, also while the copy runs: what is gone from where the scan met
        // it is looked for once more, and copied from where it is now.
        let mut gone: HashMap<String, String> = HashMap::new();
        for again in [false, true] {
            let round = if !again { rep.pending.clone() } else if gone.is_empty() { break } else {
                let (now_there, _) = scan(specs, Some(&cursor), &mut cost, &man);
                now_there.into_iter().filter(|r| gone.remove(&file_name(&r.p)).is_some()).collect()
            };
            for r in round {
                match copy_one(&r, dest, &rep.date, &mut man, &shared, &mut cost, st) {
                    Ok((Landed::Copied, _)) => rep.copied += 1,
                    Ok((Landed::Refreshed, _)) => rep.refreshed += 1,
                    Ok((Landed::Superseded, freed)) => {
                        rep.superseded += 1;
                        rep.freed += freed;
                    }
                    Err(e) if !again && e.kind() == io::ErrorKind::NotFound && !Path::new(&r.p).exists() => {
                        gone.insert(file_name(&r.p), format!("{} ({e})", r.p));
                    }
                    Err(e) => rep.errors.push(format!("{} ({e})", r.p)),
                }
            }
        }
        rep.errors.extend(gone.into_values());
        if let Ok(path) = state_path(dest, "manifest.json") {
            if let Err(e) = save_json(&path, &Value::Object(man)) {
                rep.errors.push(format!("{} ({e})", path.display()));
            }
        }
    }
    drop(_lock);
    cost.wall_s = Some(round3(started.elapsed().as_secs_f64()));
    let run = json!({"ts": now_ts(), "date": rep.date, "copied": rep.copied + rep.superseded, "refreshed": rep.refreshed,
                     "superseded": rep.superseded, "freed": rep.freed, "unchanged": rep.unchanged.len(),
                     "elsewhere": rep.elsewhere.len(), "bytes": rep.bytes, "errors": rep.errors.len(), "gen": 5,
                     "cost": cost.to_json()});
    if let Ok(path) = state_path(dest, "runs.jsonl") {
        // trail trouble never fails the backup it describes
        if let Ok(mut f) = open_no_follow(&path, OpenOptions::new().append(true).create(true).mode(0o666), false) {
            let _ = f.write_all(format!("{}\n", fleetd_infra::pyjson::dumps_value(&run, None, false)).as_bytes());
        }
    }
    rep.cost = cost;
    Ok(rep)
}

fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

fn cost_line(c: &Cost) -> String {
    format!(
        "scan: {} root(s), {} dir(s) stated, {} listed ({} entries read), {} transcript(s) stated, {} link(s) not followed, \
         {:.2}s; copy: {} read from sources, {:.2}s wall in all",
        c.roots, c.dirs, c.listed, c.entries, c.files, c.links, c.scan_s.unwrap_or(0.0), human(c.read_bytes.unwrap_or(0)),
        c.wall_s.or(c.scan_s).unwrap_or(0.0)
    )
}

fn retention_lines(heal: &[(String, String, String, String)], want: i64) -> Vec<String> {
    let mut by: std::collections::BTreeMap<&str, u64> = std::collections::BTreeMap::new();
    for (_, _, state, _) in heal {
        *by.entry(state.as_str()).or_default() += 1;
    }
    let dirs = heal.iter().filter(|(_, path, state, _)| !path.is_empty() && state != "unlisted").count();
    let counted = by.iter().map(|(s, n)| format!("{s} {n}")).collect::<Vec<_>>().join(", ");
    let mut out = vec![format!(
        "  retention: {dirs} Claude config dir(s): {} (cleanupPeriodDays >= {want})",
        if counted.is_empty() { "none found".to_string() } else { counted }
    )];
    for (label, _, state, detail) in heal {
        if state != "ok" {
            out.push(format!("    {:<11} {label}: {detail}", state.to_uppercase()));
        }
    }
    if by.contains_key(LEFT) {
        out.push(format!(
            "    Claude Code deletes a transcript after that many days, 30 when it says none. To let fleet raise it in your own \
             Claude folders: fleet settings set corpus.claude_cleanup_days {want} --because WHY"
        ));
    }
    out
}

fn by_label(rows: &[Row]) -> std::collections::BTreeMap<String, (u64, u64)> {
    let mut out: std::collections::BTreeMap<String, (u64, u64)> = std::collections::BTreeMap::new();
    for r in rows {
        let e = out.entry(r.label.clone()).or_default();
        e.0 += 1;
        e.1 += r.sz;
    }
    out
}

/// The verb, as the timer and the front run it: corpus.py main. fleet_home is the client's answer (FLEET_HOME,
/// MELD_HOME, ~/.fleet), settings reads the fleet's settings under a state root, tmp_roots overrides the work-tmp roots
/// (a test's), now is the wall clock the dated dir is named from.
#[allow(clippy::too_many_arguments)]
pub fn main(args: &[String], environ: Environ, fleet_home: Option<PathBuf>, settings: &dyn Fn(&Path) -> Settings,
            tmp_roots: Option<&[String]>, now: f64, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let mut args: Vec<String> = args.to_vec();
    if args.first().map(String::as_str) == Some(VERB) {
        args[0] = "backup".into(); // the front's script exec: the verb's spelling first
    }
    if args.first().map(String::as_str) != Some("backup") {
        let _ = writeln!(err, "{USAGE}");
        return 2;
    }
    let (mut dry, mut dest_flag, mut state_root) = (false, None::<String>, None::<String>);
    let mut rest = args[1..].iter().peekable();
    while let Some(word) = rest.next() {
        match word.as_str() {
            "--dry" => dry = true,
            "--dest" | "--state-root" if rest.peek().is_some_and(|v| !v.starts_with('-')) => {
                let v = rest.next().cloned();
                if word == "--dest" { dest_flag = v } else { state_root = v }
            }
            "-h" | "--help" => {
                let _ = writeln!(out, "{USAGE}");
                return 0;
            }
            _ => {
                let _ = writeln!(err, "{USAGE}\nfleet corpus backup: {} is not a word it takes", py_repr(word));
                return 2;
            }
        }
    }
    let state_root = match state_root {
        Some(s) => s,
        None => match fleet_home {
            Some(h) => h.join("_global").to_string_lossy().into_owned(),
            None => {
                let _ = writeln!(err, "fleet corpus backup: no fleet home: set FLEET_HOME or pass --state-root");
                return 2;
            }
        },
    };
    let state_root = absolute(&state_root);
    let st = settings(Path::new(&state_root));
    let fleet_home = parent(&state_root);
    let user_home = parent(&fleet_home);
    let dest_raw = dest_flag
        .or_else(|| env_knob(environ, "CORPUS_DEST"))
        .unwrap_or_else(|| join(&user_home, "corpus-archive"));
    let dest = absolute(&expanduser(&dest_raw, environ));
    let dirs = claude_config_dirs(&user_home, &state_root, &st);
    let specs = source_specs(&user_home, &state_root, environ, &st, tmp_roots);
    let rep = match backup(&dest, &specs, &dirs, &state_root, &st, dry, now) {
        Ok(rep) => rep,
        Err(Refused(why)) => {
            let _ = writeln!(err, "fleet corpus backup: REFUSED: {why}");
            return 1;
        }
    };
    let mut say = |line: String| {
        let _ = writeln!(out, "{line}");
    };
    say(format!("fleet corpus backup: {} transcripts on the estate ({}) -> {dest}", rep.rows.len(),
                if dry { "dry-run, reporting only" } else { "copying" }));
    for line in retention_lines(&rep.retention, st.claude_cleanup_days) {
        say(line);
    }
    let pending = by_label(&rep.pending);
    for (label, (n, b)) in by_label(&rep.rows) {
        let (pn, pb) = pending.get(&label).copied().unwrap_or((0, 0));
        say(format!("  {label:<13} {n:>5} transcripts  {}, {pn} new or changed ({})", human(b), human(pb)));
    }
    if !rep.elsewhere.is_empty() {
        say(format!(
            "  elsewhere     {:>5} transcripts  {}, archived in dailies {MOVED} recorded moved off this disk (never copied again)",
            rep.elsewhere.len(), human(rep.elsewhere.iter().map(|r| r.sz).sum())
        ));
    }
    say(format!("  cost: {}", cost_line(&rep.cost)));
    if let Some(why) = &rep.aborted {
        say(format!("fleet corpus: ABORTED before any copy: {why}"));
        return 1;
    }
    if dry {
        say(format!("fleet corpus: {} would be copied ({}) into {dest}/{}; nothing copied (--dry)", rep.pending.len(),
                    human(rep.bytes), rep.date));
        return 0;
    }
    for e in &rep.errors {
        say(format!("  ERR {e}"));
    }
    say(format!(
        "fleet corpus: copied {} ({}), refreshed {}, {} unchanged, {} errors -> {dest}/{}; {} prior snapshot(s) superseded as verified prefixes ({} freed)",
        rep.copied + rep.superseded, human(rep.bytes), rep.refreshed, rep.unchanged.len(), rep.errors.len(), rep.date,
        rep.superseded, human(rep.freed)
    ));
    i32::from(!rep.errors.is_empty())
}

fn absolute(p: &str) -> String {
    if p.starts_with('/') {
        normpath(p)
    } else {
        let cwd = std::env::current_dir().map(|c| c.to_string_lossy().into_owned()).unwrap_or_else(|_| "/".into());
        normpath(&join(&cwd, p))
    }
}

fn parent(p: &str) -> String {
    Path::new(p).parent().map(|q| q.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string())
}
