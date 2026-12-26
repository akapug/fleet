//! The owner-asks publication and its reader.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use fleetd_infra::fs::read_regular;
use fleetd_infra::regex::{python, Regex};
use fleetd_infra::shell::{is_py_space, normpath};
use serde_json::{Map, Value};

use super::py_str;
use crate::facts::ownerwords::{content_words as oa_content_words, fold_char as oa_fold_char, withdrawn_path as oa_withdrawn_path};
use crate::facts::truthy;

/// The effective settings a settlement reads.
pub(crate) type Settings = BTreeMap<String, Value>;

pub(crate) const PUBLISHED_DIR: &str = ".state/ownerask";

/// `settings.get(key)`: the effective value (catalog default fallback), or None for an uncatalogued key.
fn oa_setting(settings: &Settings, key: &str) -> Option<Value> {
    settings.get(key).or_else(|| crate::facts::catalog_default(key)).cloned()
}

/// `int(value)`: an integer, a float truncated, a bool, or a numeric text; None where Python's `int()` raises.
fn oa_py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `pk.read_json(path, None)`: a regular file's JSON, or None.
fn oa_read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&read_regular(path).ok()?).ok()
}

/// `owneraskprompt.published_path(seat)`.
pub(crate) fn published_path(global_dir: &Path, seat: &str) -> PathBuf {
    global_dir.join(PUBLISHED_DIR).join(format!("{}.json", fleetd_infra::text::pk_slug(seat, 60)))
}

/// `owneraskprompt.publish` once an accepted prompt's answer has left: the seat's document, written whole (`json.dumps(doc, sort_keys=True)` and a newline).
// writes: fleet's own
pub(crate) fn publish(env: &super::record::Env<'_>, s: &super::Settlement, seat: Option<&str>) {
    if s.payload.get("agent_id").is_some_and(truthy) {
        return;
    }
    let Some(seat) = seat.filter(|s| !s.is_empty()) else { return };
    let cwd = s.payload.get("cwd").and_then(Value::as_str);
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(s.at, fleetd_infra::time::UtcTimestamp::as_unix_f64);
    let Some(mut doc) = build_ownerask_doc(env.global_dir, env.settings, seat, now, cwd, env.home) else { return };
    let path = published_path(env.global_dir, seat);
    // What the seat has now been told: the pairs this answer carried, and the earlier ones whose card still waits.
    let mut told = oa_told(&path, seat);
    let waits = oa_waits(env.global_dir, seat);
    for w in &waits {
        if let Some((_, after)) = s.action.split_once(&w.closes()) {
            let record: String = after.trim_start_matches(|c: char| !c.is_alphanumeric()).trim_start_matches(OA_PROOF).chars().take_while(|c| c.is_alphanumeric() || *c == '-').collect();
            told.insert(w.pair(&record));
        }
    }
    told.retain(|pair| waits.iter().any(|w| pair.starts_with(&w.pair(""))));
    if !told.is_empty() { doc["told"] = Value::from(told.into_iter().collect::<Vec<_>>()); }
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let body = format!("{}\n", fleetd_infra::pyjson::dumps_spaced(&fleetd_infra::pyjson::PyJson::from(&doc)));
    let _ = fleetd_infra::fs::replace_atomic(&path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 });
}

fn oa_expanduser(path: &str, home_dir: Option<&str>) -> String {
    let Some(rest) = path.strip_prefix('~').filter(|r| r.is_empty() || r.starts_with('/')) else {
        return path.to_string();
    };
    let home = home_dir.filter(|h| !h.is_empty()).map(str::to_string).or_else(|| std::env::var("HOME").ok());
    match home { Some(h) if !h.is_empty() => format!("{h}{rest}"), _ => path.to_string() }
}

/// `os.path.abspath`: a relative path joins the process cwd, then normpath.
fn oa_abspath(path: &str) -> String {
    if path.starts_with('/') {
        return normpath(path);
    }
    let joined = std::env::current_dir()
        .map(|cwd| format!("{}/{}", cwd.to_string_lossy().trim_end_matches('/'), path))
        .unwrap_or_else(|_| path.to_string());
    normpath(&joined)
}

/// `registry.project_for_cwd(cwd, projects)` fail-open (`record_for_cwd`'s
/// try swallows every trouble into None): the (len, rank) winner of
/// `scope_match_records` answered as `str(rec.name or key)`.
fn oa_project_for_cwd(cwd: &str, projects: &Map<String, Value>, home_dir: Option<&str>) -> Option<String> {
    let want = oa_abspath(&oa_expanduser(cwd, home_dir));
    let mut best: Option<((usize, i32), String)> = None;
    for (key, rec) in projects {
        let obj = rec.as_object()?;
        let prefixes_v = match obj.get("cv_scope").filter(|v| truthy(v)) {
            Some(v) => v.as_object()?.get("cwd_prefixes").filter(|p| truthy(p)),
            None => None,
        };
        let pres: Vec<String> = match prefixes_v {
            Some(Value::Array(items)) => items.iter().map(|v| oa_str_or_empty(Some(v))).collect(),
            Some(Value::String(s)) => s.chars().map(|c| c.to_string()).collect(),
            Some(Value::Object(m)) => m.keys().cloned().collect(),
            Some(_) => return None,
            None => vec![oa_str_or_empty(obj.get("path"))],
        };
        let own = oa_str_or_empty(obj.get("path")).trim_end_matches('/').to_string();
        for pre_raw in pres {
            let pre = pre_raw.trim_end_matches('/');
            if pre.is_empty() { continue; }
            for (cand, rank) in [(pre.to_string(), if pre == own.as_str() { 2 } else { 1 }), (format!("{pre}-wt"), 0)] {
                if want == cand || want.starts_with(&format!("{cand}/")) {
                    let score = (cand.chars().count(), rank);
                    if best.as_ref().is_none_or(|(b, _)| score > *b) {
                        let name = obj.get("name").filter(|v| truthy(v)).map(py_str).unwrap_or_else(|| key.clone());
                        best = Some((score, name));
                    }
                }
            }
        }
    }
    best.map(|(_, name)| name)
}

/// `owneraskcites.project_root(seat, registry, registry.project_for_cwd(cwd))`.
fn ownerask_project_root(state_root: &Path, seat: &str, cwd: Option<&str>, home_dir: Option<&str>) -> Result<Option<PathBuf>, ()> {
    let reg = fleetd_infra::fs::shared_target(&state_root.join("registry.json")).ok().and_then(|p| oa_read_json(&p))
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()));
    let empty = Map::new();
    let projects: &Map<String, Value> = match reg.get("projects") {
        Some(v) if truthy(v) => v.as_object().ok_or(())?,
        _ => &empty,
    };
    let mut name = cwd.filter(|c| !c.is_empty()).and_then(|c| oa_project_for_cwd(c, projects, home_dir));
    if name.as_deref().is_none_or(str::is_empty) && !seat.is_empty() {
        name = projects
            .keys()
            .filter(|k| seat == k.as_str() || seat.starts_with(&format!("{k}-")))
            .max_by_key(|k| k.chars().count())
            .cloned();
    }
    let Some(name) = name.filter(|n| !n.is_empty()) else { return Ok(None) };
    let path = projects.get(name.as_str()).and_then(Value::as_object).and_then(|o| o.get("path")).and_then(Value::as_str).filter(|p| !p.is_empty());
    Ok(path.map(|p| PathBuf::from(oa_expanduser(p, home_dir))))
}

fn oa_is_hex_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn oa_safe_git_ref(r: &str) -> bool {
    use std::path::Component;
    r.starts_with("refs/")
        && !r.contains(['\\', '\0'])
        && Path::new(r).components().all(|c| matches!(c, Component::Normal(_)))
}

/// `owneraskcites._stamp`: what moves when a clone's HEAD moves (HEAD itself, and either its loose ref or packed-refs).
fn ownerask_stamp(repo: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let git = repo.join(".git");
    let head = String::from_utf8(read_regular(&git.join("HEAD")).ok()?).ok()?.trim().to_string();
    let mut parts = vec![head.clone()];
    if let Some(raw_ref) = head.strip_prefix("ref: ") {
        let r = raw_ref.trim();
        if !oa_safe_git_ref(r) {
            return None;
        }
        match fs::symlink_metadata(git.join(r)).ok().filter(|st| st.file_type().is_file()) {
            Some(st) => {
                // In Git a loose ref always shadows packed-refs; omit packed-refs so unrelated ref packing
                // never triggers false rescans while HEAD is unchanged.
                let ns = st.mtime().saturating_mul(1_000_000_000).saturating_add(st.mtime_nsec());
                parts.push(format!("{r}|{}|{ns}|{}", st.ino(), st.size()));
            }
            None => {
                parts.push(format!("{r}|-"));
                match fs::symlink_metadata(git.join("packed-refs")).ok().filter(|st| st.file_type().is_file()) {
                    Some(st) => {
                        let ns = st.mtime().saturating_mul(1_000_000_000).saturating_add(st.mtime_nsec());
                        parts.push(format!("packed-refs|{}|{ns}|{}", st.ino(), st.size()));
                    }
                    None => parts.push("packed-refs|-".to_string()),
                }
            }
        }
    }
    Some(parts.join("\n"))
}

/// Resolve `HEAD` to its exact commit OID without spawning `git` when `.git/HEAD` is detached or names a loose ref.
fn ownerask_head_oid(repo: &Path) -> Option<String> {
    let git = repo.join(".git");
    if let Some(head_str) = read_regular(&git.join("HEAD")).ok().and_then(|b| String::from_utf8(b).ok()) {
        let head = head_str.trim();
        if oa_is_hex_oid(head) {
            return Some(head.to_string());
        }
        if let Some(raw_ref) = head.strip_prefix("ref: ") {
            let r = raw_ref.trim();
            if !oa_safe_git_ref(r) {
                return None;
            }
            if let Some(ref_str) = read_regular(&git.join(r)).ok().and_then(|b| String::from_utf8(b).ok()) {
                let oid = ref_str.trim();
                if oa_is_hex_oid(oid) {
                    return Some(oid.to_string());
                }
            }
        }
    }
    let (rc, out) = ownerask_git(repo, &["rev-parse", "--verify", "HEAD^{commit}"], None)?;
    if rc != 0 {
        return None;
    }
    let oid = String::from_utf8_lossy(&out).trim().to_string();
    oa_is_hex_oid(&oid).then_some(oid)
}

/// `owneraskcites._git`: `git -C repo ARGS` with optional stdin, global config hidden, no optional locks, 10 s bound.
fn ownerask_git(repo: &Path, args: &[&str], input: Option<&[u8]>) -> Option<(i32, Vec<u8>)> {
    ownerask_git_with_timeout(repo, args, input, Duration::from_secs(10))
}

#[cfg(test)]
#[derive(Default, Clone, Copy, Debug)]
struct TestGitStats {
    total_calls: u64,
    cat_file_calls: u64,
    cat_file_bytes: u64,
}

#[cfg(test)]
fn test_git_stats_map() -> &'static Mutex<HashMap<PathBuf, TestGitStats>> {
    static MAP: OnceLock<Mutex<HashMap<PathBuf, TestGitStats>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(test)]
fn test_git_stats_for(repo: &Path) -> TestGitStats {
    test_git_stats_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(repo)
        .copied()
        .unwrap_or_default()
}

fn ownerask_git_with_timeout(repo: &Path, args: &[&str], input: Option<&[u8]>, timeout: Duration) -> Option<(i32, Vec<u8>)> {
    const OWNERASK_GIT_MAX_BYTES: usize = 16 << 20;
    let mut cmd = std::process::Command::new("git");
    for (name, _) in std::env::vars_os() {
        let n = name.to_string_lossy();
        if n.starts_with("GIT_") && n != "GIT_CEILING_DIRECTORIES" {
            cmd.env_remove(&name);
        }
    }
    cmd.arg("-C")
        .arg(repo)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "protocol.ext.allow=never",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    let got = fleetd_infra::child::capped(&mut cmd, input, timeout, OWNERASK_GIT_MAX_BYTES).ok()?;
    #[cfg(test)]
    {
        let mut map = test_git_stats_map().lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(repo.to_path_buf()).or_default();
        entry.total_calls += 1;
        if args.contains(&"cat-file") {
            entry.cat_file_calls += 1;
            entry.cat_file_bytes += got.out.len() as u64;
        }
    }
    got.code().map(|code| (code, got.out))
}

fn ownerask_head_commit_ts(repo: &Path) -> f64 {
    let head_oid = ownerask_head_oid(repo);
    let cached = head_oid.as_deref().zip(OA_REPO_SCANS.get()).and_then(|(oid, cache)| {
        let map = cache.lock().ok()?;
        map.get(repo).filter(|e| e.head_oid == oid).and_then(|e| e.head_commit_ts)
    });
    if let Some(ts) = cached {
        return ts;
    }
    let rev = head_oid.as_deref().unwrap_or("HEAD");
    let ts = ownerask_git(repo, &["log", "-1", "--format=%ct", rev], None)
        .filter(|(rc, _)| *rc == 0)
        .and_then(|(_, o)| String::from_utf8_lossy(&o).trim().parse::<f64>().ok())
        .unwrap_or(0.0);
    if let Some((oid, cache)) = head_oid.as_deref().zip(OA_REPO_SCANS.get()) {
        if let Ok(mut map) = cache.lock() {
            if let Some(entry) = map.get_mut(repo).filter(|e| e.head_oid == oid) {
                entry.head_commit_ts = Some(ts);
            }
        }
    }
    ts
}

/// `owneraskcites.clones(root, limit)`: the root itself when it is a repo, else each child holding a `.git` directory.
fn ownerask_clones(root: &Path, limit: i64) -> Vec<PathBuf> {
    if !root.is_dir() { return Vec::new(); }
    if root.join(".git").exists() { return vec![root.to_path_buf()]; }
    let Ok(rd) = fs::read_dir(root) else { return Vec::new() };
    let mut names: Vec<_> = rd.filter_map(|e| e.ok().map(|e| e.file_name())).collect();
    names.sort();
    let mut out: Vec<(f64, PathBuf)> = names
        .into_iter()
        .map(|n| root.join(n))
        .filter(|p| p.join(".git").is_dir())
        .map(|p| (ownerask_head_commit_ts(&p), p))
        .collect();
    out.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    let take = if limit < 0 { out.len().saturating_sub(limit.unsigned_abs() as usize) } else { (limit as usize).min(out.len()) };
    out.into_iter().take(take).map(|(_, p)| p).collect()
}

// ---------------------------------------------------------------------------
// `owneraskprompt.published`'s reads: the project doc scan
// (`owneraskcites.doc_sites` -> `scan` -> `doc_asks`), the decision-card fold
// (`owneraskprompt.read_cards` over `owner-decisions.jsonl`), and the
// owner-words rarity index (`ownerwords.Index` rows/df with its withdrawal
// sidecar). Everything below is a faithful port; where Python's `re` has a
// construct the engine below does not model, the pattern simply fails to
// compile here and `can_settle_ownerask_natively` defers to Python.
// ---------------------------------------------------------------------------

/// One doc ask site: its location (`<repo>/<path>:<line>`), stripped text, cited card ids, and key words
/// (`owneraskprompt.key_of`: the asking sentence's words and the one before it, the asking phrase's and "owner" left out, stemmed).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OaSite {
    pub(crate) where_str: String,
    pub(crate) text: String,
    pub(crate) cited: BTreeSet<String>,
    pub(crate) words: BTreeSet<String>,
}

/// Settings tuple that invalidates a project's held doc scan when changed.
type OaConfigKey = (i64, String, Vec<String>);

/// One project's held doc read: the ask sites of every clone, its settings key, and each clone's
/// stamp when read (`sites_now`'s `_SITES[root]`).
struct OaHeld {
    config_key: OaConfigKey,
    sites: Vec<OaSite>,
    stamps: Vec<(PathBuf, Option<String>)>,
}

/// Maximum distinct project roots held in `ownerask_held()`.
const OA_HELD_SCANS_MAX: usize = 64;

/// Maximum distinct git clones held in `OA_REPO_SCANS`.
const OA_REPO_SCANS_MAX: usize = 128;

/// Above this many changed doc paths between cached HEAD and new HEAD, run a single full grep instead of literal argv.
const OA_INCREMENTAL_MAX_PATHS: usize = 256;

/// One clone's parsed doc asks cached by exact `(head_oid, rx_pattern, globs)` so unchanged clones spawn 0 git calls
/// and moving HEADs update incrementally via `git diff-tree`.
#[derive(Clone)]
struct OaRepoScan {
    head_oid: String,
    rx_pattern: String,
    globs: Vec<String>,
    asks_by_path: BTreeMap<String, Vec<OaDocAsk>>,
    head_commit_ts: Option<f64>,
}

type OaRepoScansMap = HashMap<PathBuf, OaRepoScan>;
static OA_REPO_SCANS: OnceLock<Mutex<OaRepoScansMap>> = OnceLock::new();

/// The scans held per project root, and the roots a background scan is filling.
type OaHeldScans = Mutex<(HashMap<PathBuf, OaHeld>, BTreeSet<PathBuf>)>;

fn ownerask_held() -> &'static OaHeldScans {
    static HELD: OnceLock<OaHeldScans> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new((HashMap::new(), BTreeSet::new())))
}

// -- the `owner_asks.ask_pattern` regex ------------------------------------------

/// Python's `\w`: `_` and the alphanumerics (less the combining marks Python also admits).
fn oa_word_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// Unicode general category Nd — what Python's `\d` matches. `char::is_numeric`
/// is Nd|Nl|No and would also match '²' or 'Ⅷ', which `\d` does not.
fn oa_is_nd(c: char) -> bool {
    const ND: &[(u32, u32)] = &[
        (0x30, 0x39), (0x660, 0x669), (0x6f0, 0x6f9), (0x7c0, 0x7c9), (0x966, 0x96f),
        (0x9e6, 0x9ef), (0xa66, 0xa6f), (0xae6, 0xaef), (0xb66, 0xb6f), (0xbe6, 0xbef),
        (0xc66, 0xc6f), (0xce6, 0xcef), (0xd66, 0xd6f), (0xde6, 0xdef), (0xe50, 0xe59),
        (0xed0, 0xed9), (0xf20, 0xf29), (0x1040, 0x1049), (0x1090, 0x1099), (0x17e0, 0x17e9),
        (0x1810, 0x1819), (0x1946, 0x194f), (0x19d0, 0x19d9), (0x1a80, 0x1a89), (0x1a90, 0x1a99),
        (0x1b50, 0x1b59), (0x1bb0, 0x1bb9), (0x1c40, 0x1c49), (0x1c50, 0x1c59), (0xa620, 0xa629),
        (0xa8d0, 0xa8d9), (0xa900, 0xa909), (0xa9d0, 0xa9d9), (0xa9f0, 0xa9f9), (0xaa50, 0xaa59),
        (0xabf0, 0xabf9), (0xff10, 0xff19), (0x104a0, 0x104a9), (0x10d30, 0x10d39), (0x11066, 0x1106f),
        (0x110f0, 0x110f9), (0x11136, 0x1113f), (0x111d0, 0x111d9), (0x112f0, 0x112f9), (0x11450, 0x11459),
        (0x114d0, 0x114d9), (0x11650, 0x11659), (0x116c0, 0x116c9), (0x11730, 0x11739), (0x118e0, 0x118e9),
        (0x11950, 0x11959), (0x11c50, 0x11c59), (0x11d50, 0x11d59), (0x11da0, 0x11da9), (0x16a60, 0x16a69),
        (0x16ac0, 0x16ac9), (0x16b50, 0x16b59), (0x1d7ce, 0x1d7ff), (0x1e140, 0x1e149), (0x1e2f0, 0x1e2f9),
        (0x1e4f0, 0x1e4f9), (0x1e950, 0x1e959), (0x1fbf0, 0x1fbf9),
    ];
    let n = c as u32;
    ND.iter().any(|&(lo, hi)| lo <= n && n <= hi)
}

// -- `owneraskcites` fixed grammar -------------------------------------------------

fn oa_strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// `owneraskcites._HEADING`: `^\s{0,3}#{1,6}\s`.
fn oa_heading(line: &str) -> bool {
    let c: Vec<char> = line.chars().collect();
    (0..=3).any(|w| {
        w < c.len() && c[..w].iter().all(|&x| is_py_space(x)) && c[w] == '#' && {
            let h = c[w..].iter().take_while(|&&x| x == '#').count();
            (1..=6).contains(&h) && c.get(w + h).is_some_and(|&x| is_py_space(x))
        }
    })
}

/// `owneraskcites._ITEM`: `^\s*(?:[-*+]|\d+[.)])\s`.
fn oa_item(line: &str) -> bool {
    let c: Vec<char> = line.chars().collect();
    let mut i = c.iter().take_while(|&&x| is_py_space(x)).count();
    let Some(&ch) = c.get(i) else { return false };
    if matches!(ch, '-' | '*' | '+') {
        i += 1;
    } else {
        let d0 = i;
        while c.get(i).is_some_and(|&x| oa_is_nd(x)) { i += 1; }
        if i == d0 || !matches!(c.get(i), Some('.' | ')')) { return false; }
        i += 1;
    }
    c.get(i).is_some_and(|&x| is_py_space(x))
}

/// `owneraskcites._SENTENCES.findall`: `[^.!?;]+(?:[.!?;]+|\Z)`.
fn oa_sentences(line: &str) -> Vec<String> {
    let c: Vec<char> = line.chars().collect();
    let is_delim = |x: char| matches!(x, '.' | '!' | '?' | ';');
    let (mut out, mut i) = (Vec::new(), 0);
    while i < c.len() {
        while i < c.len() && is_delim(c[i]) { i += 1; }
        let start = i;
        while i < c.len() && !is_delim(c[i]) { i += 1; }
        while i < c.len() && is_delim(c[i]) { i += 1; }
        if i > start { out.push(c[start..i].iter().collect()); }
    }
    out
}

/// `owneraskcites.cites`: `decide:<8 lowercase hex>` with `(?<![\w-])`/`(?![\w-])`.
fn oa_cites(text: &str) -> BTreeSet<String> {
    let c: Vec<char> = text.chars().collect();
    let (mut out, mut i) = (BTreeSet::new(), 0);
    let boundary = |idx: Option<usize>| idx.and_then(|j| c.get(j)).is_none_or(|&x| !(oa_word_char(x) || x == '-'));
    while i + 15 <= c.len() {
        if c[i..].starts_with(&['d', 'e', 'c', 'i', 'd', 'e', ':'])
            && boundary(i.checked_sub(1))
            && boundary(Some(i + 15))
            && c[i + 7..i + 15].iter().all(|x| x.is_ascii_digit() || ('a'..='f').contains(x))
        {
            out.insert(c[i + 7..i + 15].iter().collect());
            i += 15;
            continue;
        }
        i += 1;
    }
    out
}

/// `owneraskcites.key_text`: (the matching sentence and the one before it, the asking phrase's own text).
fn oa_key_text(line: &str, rx: &Regex) -> (String, String) {
    let Some(phrase) = rx.find(line).map(|m| m.as_str().to_string()) else { return (line.to_string(), String::new()) };
    let mut sentences = oa_sentences(line);
    if sentences.is_empty() { sentences.push(line.to_string()); }
    let at = sentences.iter().position(|s| rx.is_match(s)).unwrap_or(0);
    (sentences[at.saturating_sub(1)..=at].join(" "), phrase)
}

/// One `doc_asks` row before the repo path is known.
#[derive(Clone, Debug, PartialEq)]
struct OaDocAsk { line: usize, raw: String, cited: BTreeSet<String>, kt: String, kp: String }

/// `owneraskcites.doc_asks`: every place `text` asks the owner.
fn oa_doc_asks(text: &str, rx: &Regex) -> Vec<OaDocAsk> {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if !rx.is_match(line) { continue; }
        if !oa_heading(line) {
            let (kt, kp) = oa_key_text(line, rx);
            out.push(OaDocAsk { line: i + 1, raw: (*line).to_string(), cited: oa_cites(line), kt, kp });
            continue;
        }
        out.push(OaDocAsk { line: i + 1, raw: (*line).to_string(), cited: oa_cites(line), kt: String::new(), kp: String::new() });
        let mut items: Vec<Option<(usize, String)>> = Vec::new();
        for (offset, l) in lines[i + 1..(i + 41).min(lines.len())].iter().enumerate() {
            if oa_heading(l) { break; }
            if oa_strip(l).is_empty() { items.push(None); }
            else if oa_item(l) || items.is_empty() || matches!(items.last(), Some(None)) { items.push(Some((i + 2 + offset, oa_strip(l).to_string()))); }
            else if let Some(Some((_, t))) = items.last_mut() { t.push(' '); t.push_str(oa_strip(l)); }
        }
        let head_cites = oa_cites(line);
        for (n, item) in items.into_iter().flatten() {
            if !rx.is_match(&item) {
                let mut cited = oa_cites(&item);
                cited.extend(head_cites.iter().cloned());
                let (kt, kp) = oa_key_text(&item, rx);
                out.push(OaDocAsk { line: n, raw: item, cited, kt, kp });
            }
        }
    }
    out
}

/// `owneraskcites._blobs`: `{path: text}` at `rev` via one `cat-file --batch`.
fn ownerask_blobs(repo: &Path, rev: &str, paths: &[String]) -> Option<BTreeMap<String, String>> {
    if paths.is_empty() { return Some(BTreeMap::new()); }
    let input: String = paths.iter().map(|p| format!("{rev}:{p}\n")).collect();
    let (rc, out) = ownerask_git(repo, &["cat-file", "--batch"], Some(input.as_bytes()))?;
    if rc != 0 { return None; }
    let (mut texts, mut at) = (BTreeMap::new(), 0usize);
    for path in paths {
        let Some(nl) = out[at..].iter().position(|b| *b == b'\n').map(|p| at + p) else { break };
        let head: Vec<&[u8]> = out[at..nl].split(|b| b.is_ascii_whitespace()).filter(|s| !s.is_empty()).collect();
        at = nl + 1;
        if head.len() < 3 || head[1] != b"blob".as_slice() { continue; }
        let size = std::str::from_utf8(head[2]).ok()?.parse::<usize>().ok()?;
        texts.insert(path.clone(), String::from_utf8_lossy(&out[at..at.saturating_add(size).min(out.len())]).into_owned());
        at = at.saturating_add(size).saturating_add(1);
    }
    Some(texts)
}

/// Translate a safe subset of `owner_asks.ask_pattern` into a pure POSIX ERE superset prefilter for
/// `git grep -E -i --all-match`. Works on every `git` build without PCRE2 (`USE_LIBPCRE`): strips leading `(?i)`,
/// turns `(?:` into `(`, and drops `\b` word boundaries (strictly widening the prefilter so false negatives are
/// impossible; Rust's `oa_doc_asks` still applies the exact `fleetd_infra::regex::python` regex to every candidate).
/// Any complex or non-ERE syntax returns `None` and falls back seamlessly to `-F -e owner`.
fn oa_ere_prefilter(raw_pattern: &str) -> Option<String> {
    if raw_pattern.is_empty() || !raw_pattern.is_ascii() {
        return None;
    }
    const ERE_REJECT: &[u8] = b"^$[{\r\n\0";
    const ERE_ESCAPED_METAS: &[u8] = b".?+*()|\\[]{}^$";
    let rest = raw_pattern.strip_prefix("(?i)").unwrap_or(raw_pattern);
    let bytes = rest.as_bytes();
    let mut ere = String::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let cur = bytes[i];
        if ERE_REJECT.contains(&cur) {
            return None;
        }
        match cur {
            b'(' if bytes.get(i + 1) == Some(&b'?') => {
                if bytes.get(i + 2) == Some(&b':') {
                    ere.push('(');
                    i += 3;
                } else {
                    return None;
                }
            }
            b'\\' => {
                let &next = bytes.get(i + 1)?;
                if next == b'b' {
                    if matches!(bytes.get(i + 2), Some(b'?' | b'*' | b'+' | b'{')) {
                        return None;
                    }
                    i += 2;
                } else if ERE_ESCAPED_METAS.contains(&next) {
                    ere.push('\\');
                    ere.push(next as char);
                    i += 2;
                } else {
                    return None;
                }
            }
            b'+' | b'*' | b'?' => {
                if bytes.get(i + 1) == Some(&b'?') {
                    return None;
                }
                ere.push(cur as char);
                i += 1;
            }
            b => {
                ere.push(b as char);
                i += 1;
            }
        }
    }
    if ere.is_empty()
        || ere.starts_with('|')
        || ere.ends_with('|')
        || ere.contains("||")
        || ere.contains("(|")
        || ere.contains("|)")
        || ere.contains("()")
    {
        return None;
    }
    Some(ere)
}

fn oa_parse_grep_z_paths(rev: &str, out: &[u8]) -> Vec<String> {
    let prefix = format!("{rev}:");
    out.split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| String::from_utf8_lossy(entry).strip_prefix(&prefix).map(str::to_string))
        .collect()
}

fn ownerask_grep_candidates(
    repo: &Path,
    rev: &str,
    rx_pattern: &str,
    pathspecs: &[String],
    literal_pathspecs: bool,
) -> Option<Vec<String>> {
    if let Some(ere) = oa_ere_prefilter(rx_pattern) {
        let mut args: Vec<&str> = Vec::with_capacity(pathspecs.len() + 15);
        if literal_pathspecs {
            args.push("--literal-pathspecs");
        }
        args.extend([
            "grep", "-z", "-l", "-I", "-i", "--all-match", "-E",
            "-e", "owner", "-e", ere.as_str(), rev, "--",
        ]);
        args.extend(pathspecs.iter().map(String::as_str));
        if let Some((_, out)) = ownerask_git(repo, &args, None).filter(|(rc, _)| *rc == 0 || *rc == 1) {
            return Some(oa_parse_grep_z_paths(rev, &out));
        }
    }
    let mut args: Vec<&str> = Vec::with_capacity(pathspecs.len() + 11);
    if literal_pathspecs {
        args.push("--literal-pathspecs");
    }
    args.extend(["grep", "-z", "-l", "-I", "-i", "-F", "-e", "owner", rev, "--"]);
    args.extend(pathspecs.iter().map(String::as_str));
    let (rc, out) = ownerask_git(repo, &args, None)?;
    if rc != 0 && rc != 1 {
        return None;
    }
    Some(oa_parse_grep_z_paths(rev, &out))
}

fn ownerask_diff_doc_paths(repo: &Path, prev_oid: &str, head_oid: &str, globs: &[String]) -> Option<Vec<String>> {
    let mut args: Vec<&str> = Vec::with_capacity(globs.len() + 8);
    args.extend(["diff-tree", "--no-commit-id", "-r", "--name-only", "-z", prev_oid, head_oid, "--"]);
    args.extend(globs.iter().map(String::as_str));
    let (rc, out) = ownerask_git(repo, &args, None)?;
    if rc != 0 {
        return None;
    }
    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    for entry in out.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let p = String::from_utf8_lossy(entry).into_owned();
        if seen.insert(p.clone()) {
            paths.push(p);
        }
    }
    Some(paths)
}

fn oa_flatten_asks(asks_by_path: &BTreeMap<String, Vec<OaDocAsk>>) -> Vec<(String, OaDocAsk)> {
    asks_by_path
        .iter()
        .flat_map(|(path, asks)| asks.iter().cloned().map(move |a| (path.clone(), a)))
        .collect()
}

fn oa_store_repo_scan(repo: &Path, scan: OaRepoScan) {
    let cache = OA_REPO_SCANS.get_or_init(Default::default);
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    let preserved_ts = map.get(repo).filter(|e| e.head_oid == scan.head_oid).and_then(|e| e.head_commit_ts);
    let mut scan = scan;
    if scan.head_commit_ts.is_none() {
        scan.head_commit_ts = preserved_ts;
    }
    if map.len() >= OA_REPO_SCANS_MAX && !map.contains_key(repo) {
        map.clear();
    }
    map.insert(repo.to_path_buf(), scan);
}

fn ownerask_scan_incremental(
    repo: &Path,
    prev_oid: &str,
    head_oid: &str,
    rx: &Regex,
    rx_pattern: &str,
    globs: &[String],
    mut asks_by_path: BTreeMap<String, Vec<OaDocAsk>>,
) -> Option<BTreeMap<String, Vec<OaDocAsk>>> {
    let changed = ownerask_diff_doc_paths(repo, prev_oid, head_oid, globs)
        .filter(|c| c.len() <= OA_INCREMENTAL_MAX_PATHS)?;
    if !changed.is_empty() {
        for path in &changed {
            asks_by_path.remove(path);
        }
        let matched = ownerask_grep_candidates(repo, head_oid, rx_pattern, &changed, true)?;
        if !matched.is_empty() {
            let blobs = ownerask_blobs(repo, head_oid, &matched)?;
            for (path, text) in blobs {
                let asks = oa_doc_asks(&text, rx);
                if !asks.is_empty() {
                    asks_by_path.insert(path, asks);
                }
            }
        }
    }
    Some(asks_by_path)
}

/// `owneraskcites.scan` for one clone: every committed doc line matching `rx`, memoized by exact HEAD commit OID
/// with incremental `git diff-tree` updates and PCRE2 candidate narrowing.
fn ownerask_scan_repo(repo: &Path, rx: &Regex, rx_pattern: &str, globs: &[String]) -> Option<Vec<(String, OaDocAsk)>> {
    let head_oid = ownerask_head_oid(repo)?;
    let cached_prev = OA_REPO_SCANS.get().and_then(|cache| {
        let map = cache.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.get(repo)?;
        if entry.rx_pattern != rx_pattern || entry.globs != globs {
            return None;
        }
        Some((entry.head_oid == head_oid, entry.head_oid.clone(), entry.asks_by_path.clone()))
    });

    if let Some((true, _, asks_by_path)) = cached_prev {
        return Some(oa_flatten_asks(&asks_by_path));
    }

    if let Some((false, prev_oid, prev_asks)) = cached_prev {
        if let Some(asks_by_path) = ownerask_scan_incremental(repo, &prev_oid, &head_oid, rx, rx_pattern, globs, prev_asks) {
            let out = oa_flatten_asks(&asks_by_path);
            oa_store_repo_scan(repo, OaRepoScan {
                head_oid,
                rx_pattern: rx_pattern.to_string(),
                globs: globs.to_vec(),
                asks_by_path,
                head_commit_ts: None,
            });
            return Some(out);
        }
    }

    let paths = ownerask_grep_candidates(repo, &head_oid, rx_pattern, globs, false)?;
    let blobs = ownerask_blobs(repo, &head_oid, &paths)?;
    let mut asks_by_path: BTreeMap<String, Vec<OaDocAsk>> = BTreeMap::new();
    for (path, text) in blobs {
        let asks = oa_doc_asks(&text, rx);
        if !asks.is_empty() {
            asks_by_path.insert(path, asks);
        }
    }
    let out = oa_flatten_asks(&asks_by_path);
    oa_store_repo_scan(repo, OaRepoScan {
        head_oid,
        rx_pattern: rx_pattern.to_string(),
        globs: globs.to_vec(),
        asks_by_path,
        head_commit_ts: None,
    });
    Some(out)
}

/// `list(get(owner_asks.doc_globs))`.
fn oa_globs(settings: &Settings) -> Option<Vec<String>> {
    match oa_setting(settings, "owner_asks.doc_globs")? {
        Value::Array(items) => items.iter().map(|v| v.as_str().map(str::to_string)).collect(),
        Value::String(s) => Some(s.chars().map(|c| c.to_string()).collect()),
        Value::Object(m) => Some(m.keys().cloned().collect()),
        _ => None,
    }
}

/// `owneraskcites.pattern(get)`: the compiled `owner_asks.ask_pattern`.
fn oa_rx(settings: &Settings) -> Option<Regex> {
    python(&py_str(&oa_setting(settings, "owner_asks.ask_pattern")?)).ok()
}

fn oa_config_key(settings: &Settings) -> Option<OaConfigKey> {
    let limit = oa_py_int(&oa_setting(settings, "owner_asks.max_repos")?)?;
    let globs = oa_globs(settings)?;
    let raw_pattern = oa_setting(settings, "owner_asks.ask_pattern").map(|v| py_str(&v)).unwrap_or_default();
    Some((limit, raw_pattern, globs))
}

/// `owneraskcites.doc_sites` for one project root.
fn ownerask_read(settings: &Settings, root: &Path) -> Option<OaHeld> {
    let (limit, rx_pattern, globs) = oa_config_key(settings)?;
    let rx = (!rx_pattern.is_empty()).then(|| python(&rx_pattern).ok()).flatten().or_else(|| oa_rx(settings));
    let clones = ownerask_clones(root, limit);
    let (mut seen, mut sites) = (HashSet::new(), Vec::new());
    if let Some(rx) = &rx {
        for repo in &clones {
            let Some(rows) = ownerask_scan_repo(repo, rx, &rx_pattern, &globs) else { continue };
            let repo_name = repo.file_name().and_then(|s| s.to_str()).unwrap_or("");
            for (path, ask) in rows {
                if seen.insert((path.clone(), ask.raw.clone())) {
                    sites.push(OaSite {
                        where_str: format!("{repo_name}/{path}:{}", ask.line),
                        text: oa_strip(&ask.raw).to_string(),
                        cited: ask.cited,
                        words: oa_site_words(&ask.kt, &ask.kp),
                    });
                }
            }
        }
    }
    let stamps = clones.iter().map(|c| (c.clone(), ownerask_stamp(c))).collect();
    Some(OaHeld { config_key: (limit, rx_pattern, globs), sites, stamps })
}

/// `owneraskcites.sites_now(root, get, wait)`.
pub(crate) fn ownerask_sites_now(settings: &Settings, root: &Path, wait: bool) -> Option<Vec<OaSite>> {
    if wait {
        let held = ownerask_read(settings, root)?;
        let sites = held.sites.clone();
        if let Ok(mut g) = ownerask_held().lock() {
            if g.0.len() >= OA_HELD_SCANS_MAX && !g.0.contains_key(root) {
                g.0.clear();
            }
            g.0.insert(root.to_path_buf(), held);
        }
        return Some(sites);
    }
    let want_key = oa_config_key(settings);
    let held = ownerask_held().lock().ok()?.0.get(root).map(|h| (h.config_key.clone(), h.sites.clone(), h.stamps.clone()));
    let (stale, sites) = match held {
        Some((key, s, stamps)) => (
            want_key.as_ref().is_some_and(|wk| *wk != key) || stamps.iter().any(|(c, st)| ownerask_stamp(c) != *st),
            Some(s),
        ),
        None => (true, None),
    };
    if stale && ownerask_held().lock().ok()?.1.insert(root.to_path_buf()) {
        let (settings, root_owned) = (settings.clone(), root.to_path_buf());
        if std::thread::Builder::new().name("ownerask-read".into()).stack_size(1 << 30).spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| { fleetd_infra::dutyio::fold("ownerask-read", || ownerask_sites_now(&settings, &root_owned, true)); }));
            if let Ok(mut g) = ownerask_held().lock() { g.1.remove(&root_owned); }
        }).is_err() {
            if let Ok(mut g) = ownerask_held().lock() { g.1.remove(root); }
        }
    }
    sites
}

// -- `ownerwords` words, the card fold, the rarity index -------------------------

/// `owneraskprompt.stem`.
fn oa_stem(w: &str) -> String {
    if w.chars().count() > 4 && w.ends_with('s') && !w.ends_with("ss") { w[..w.len() - 1].to_string() } else { w.to_string() }
}

/// `owneraskprompt.words(text)`: `ownerwords.words` with pasted blocks masked, each word stemmed.
fn oa_prompt_words(text: &str) -> BTreeSet<String> {
    let folded: String = super::owner_provenance::mask_pasted(text).chars().map(oa_fold_char).collect();
    oa_content_words(&folded.to_lowercase()).into_iter().map(|w| oa_stem(&w)).collect()
}

/// `owneraskprompt.key_of` for a doc ask: `words(text) - words(phrase) - {"owner"}`.
fn oa_site_words(kt: &str, kp: &str) -> BTreeSet<String> {
    let mut out = oa_prompt_words(kt);
    for w in oa_prompt_words(kp) { out.remove(&w); }
    out.remove("owner");
    out
}

/// `ownerwords.Index._add`'s `seen`: unstemmed content words of the raw record row.
fn oa_index_seen(text: &str) -> BTreeSet<String> {
    let flat: String = text.chars().map(oa_fold_char).collect();
    oa_content_words(&flat.to_lowercase())
}

type OaStamp = (u64, u64, u64, i64, i64, i64, i64);
const OA_FOLD_PROBE_BYTES: usize = 64;
struct OaFoldEntry {
    stamp: OaStamp,
    parsed_end: u64,
    tail_probe: Vec<u8>,
    bytes: usize,
    value: Arc<dyn std::any::Any + Send + Sync>,
}
type OaHeldFolds = HashMap<(PathBuf, std::any::TypeId), OaFoldEntry>;
const OA_HELD_FOLDS_MAX: usize = 16;

static OA_FOLDS: OnceLock<Mutex<OaHeldFolds>> = OnceLock::new();
static OA_INDEX: OnceLock<Mutex<Option<OaIndexHeld>>> = OnceLock::new();

fn oa_value_bytes(v: &Value) -> usize {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(s) => s.capacity(),
        Value::Array(a) => a.capacity() * std::mem::size_of::<Value>() + a.iter().map(oa_value_bytes).sum::<usize>(),
        Value::Object(m) => {
            m.len() * (std::mem::size_of::<String>() + std::mem::size_of::<Value>() + 32)
                + m.iter().map(|(k, val)| k.capacity() + oa_value_bytes(val)).sum::<usize>()
        }
    }
}

fn oa_site_bytes(s: &OaSite) -> usize {
    let set_bytes = |set: &BTreeSet<String>| -> usize {
        set.len() * (std::mem::size_of::<String>() + 24) + set.iter().map(String::capacity).sum::<usize>()
    };
    s.where_str.capacity() + s.text.capacity() + set_bytes(&s.cited) + set_bytes(&s.words)
}

fn oa_record_rows_bytes(r: &OaRecordRows) -> usize {
    r.ids.capacity() * std::mem::size_of::<String>()
        + r.ids.iter().map(String::capacity).sum::<usize>()
        + r.rows.capacity() * std::mem::size_of::<(String, Box<[u32]>)>()
        + r.rows.iter().map(|(id, words)| id.capacity() + 4 * words.len()).sum::<usize>()
        + r.words.capacity() * std::mem::size_of::<Arc<str>>()
        + r.words.iter().map(|w| w.len() + 16).sum::<usize>()
        + r.places.capacity() * std::mem::size_of::<(Arc<str>, u32)>()
}

fn oa_doc_ask_bytes(a: &OaDocAsk) -> usize {
    let cited_bytes = a.cited.len() * (std::mem::size_of::<String>() + 24)
        + a.cited.iter().map(String::capacity).sum::<usize>();
    a.raw.capacity() + a.kt.capacity() + a.kp.capacity() + cited_bytes
}

fn oa_repo_scans_entries_and_bytes(map: &OaRepoScansMap) -> (usize, usize) {
    let bytes = map.capacity() * std::mem::size_of::<(PathBuf, OaRepoScan)>()
        + map
            .iter()
            .map(|(repo, scan)| {
                let globs_bytes = scan.globs.capacity() * std::mem::size_of::<String>()
                    + scan.globs.iter().map(String::capacity).sum::<usize>();
                let asks_bytes = scan.asks_by_path.len() * (std::mem::size_of::<String>() + std::mem::size_of::<Vec<OaDocAsk>>() + 32)
                    + scan
                        .asks_by_path
                        .iter()
                        .map(|(p, asks)| {
                            p.capacity()
                                + asks.capacity() * std::mem::size_of::<OaDocAsk>()
                                + asks.iter().map(oa_doc_ask_bytes).sum::<usize>()
                        })
                        .sum::<usize>();
                repo.as_os_str().len()
                    + scan.head_oid.capacity()
                    + scan.rx_pattern.capacity()
                    + globs_bytes
                    + asks_bytes
            })
            .sum::<usize>();
    (map.len(), bytes)
}

fn oa_scans_entries_and_bytes(scans: &(HashMap<PathBuf, OaHeld>, BTreeSet<PathBuf>)) -> (usize, usize) {
    let sites: usize = scans.0.values().map(|h| h.sites.len()).sum();
    let bytes: usize = scans.0.capacity() * std::mem::size_of::<(PathBuf, OaHeld)>()
        + scans
            .0
            .iter()
            .map(|(p, h)| {
                let key_bytes = h.config_key.1.capacity()
                    + h.config_key.2.capacity() * std::mem::size_of::<String>()
                    + h.config_key.2.iter().map(String::capacity).sum::<usize>();
                p.as_os_str().len()
                    + key_bytes
                    + h.sites.capacity() * std::mem::size_of::<OaSite>()
                    + h.sites.iter().map(oa_site_bytes).sum::<usize>()
                    + h.stamps.capacity() * std::mem::size_of::<(PathBuf, Option<String>)>()
                    + h.stamps
                        .iter()
                        .map(|(sp, st)| sp.as_os_str().len() + st.as_ref().map_or(0, String::capacity))
                        .sum::<usize>()
            })
            .sum::<usize>();
    (sites, bytes)
}

fn oa_folds_bytes(f: &OaHeldFolds) -> usize {
    f.capacity() * std::mem::size_of::<((PathBuf, std::any::TypeId), OaFoldEntry)>()
        + f.iter()
            .map(|((p, _), e)| p.as_os_str().len().saturating_add(e.tail_probe.capacity()).saturating_add(e.bytes))
            .sum::<usize>()
}

fn oa_index_entries_and_bytes(g: &Option<OaIndexHeld>) -> (usize, u64) {
    match g.as_ref() {
        Some((_, _, idx)) => {
            let df_bytes = idx.1.capacity() * std::mem::size_of::<(String, u64)>()
                + idx.1.keys().map(String::capacity).sum::<usize>();
            (idx.1.len(), df_bytes as u64)
        }
        None => (0, 0),
    }
}

/// Non-blocking heap census of `hooks.ownerask.{scans,folds,index}` with exact non-null byte totals.
pub(crate) fn cache_census() -> (Value, Value, Value) {
    let scans = match ownerask_held().try_lock() {
        Ok(g) => {
            let (sites, bytes) = oa_scans_entries_and_bytes(&g);
            serde_json::json!({
                "entries": sites,
                "roots": g.0.len(),
                "bytes": bytes as u64,
                "bound": OA_HELD_SCANS_MAX,
                "skipped": false,
            })
        }
        Err(_) => serde_json::json!({"entries": 0, "roots": 0, "bytes": 0, "bound": OA_HELD_SCANS_MAX, "skipped": true}),
    };
    let folds = match OA_FOLDS.get() {
        Some(m) => match m.try_lock() {
            Ok(f) => serde_json::json!({
                "entries": f.len(),
                "bytes": oa_folds_bytes(&f) as u64,
                "bound": OA_HELD_FOLDS_MAX,
                "skipped": false,
            }),
            Err(_) => serde_json::json!({"entries": 0, "bytes": 0, "bound": OA_HELD_FOLDS_MAX, "skipped": true}),
        },
        None => serde_json::json!({"entries": 0, "bytes": 0, "bound": OA_HELD_FOLDS_MAX, "skipped": false}),
    };
    let index = match OA_INDEX.get() {
        Some(m) => match m.try_lock() {
            Ok(g) => {
                let (entries, bytes) = oa_index_entries_and_bytes(&g);
                serde_json::json!({"entries": entries, "bytes": bytes, "bound": 1, "skipped": false})
            }
            Err(_) => serde_json::json!({"entries": 0, "bytes": 0, "bound": 1, "skipped": true}),
        },
        None => serde_json::json!({"entries": 0, "bytes": 0, "bound": 1, "skipped": false}),
    };
    (scans, folds, index)
}

/// Non-blocking heap census of `hooks.ownerask.repo_scans` with exact non-null byte totals.
pub(crate) fn repo_scans_cache_census() -> Value {
    match OA_REPO_SCANS.get() {
        Some(m) => match m.try_lock() {
            Ok(g) => {
                let (entries, bytes) = oa_repo_scans_entries_and_bytes(&g);
                serde_json::json!({
                    "entries": entries,
                    "bytes": bytes as u64,
                    "bound": OA_REPO_SCANS_MAX,
                    "skipped": false,
                })
            }
            Err(_) => serde_json::json!({"entries": 0, "bytes": 0, "bound": OA_REPO_SCANS_MAX, "skipped": true}),
        },
        None => serde_json::json!({"entries": 0, "bytes": 0, "bound": OA_REPO_SCANS_MAX, "skipped": false}),
    }
}

/// The owner-ask scans held per project root, per-repo HEAD-OID scan cache, held record folds, and owner-words DF index, all with exact bytes.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let scans = Reading::new("hooks.ownerask.scans", "settle/ownerask.rs:HELD", "OA_HELD_SCANS_MAX")
        .bound(OA_HELD_SCANS_MAX)
        .read(ownerask_held(), |r, scans| {
            let (sites, bytes) = oa_scans_entries_and_bytes(scans);
            r.entries(sites).bytes(bytes as u64)
        });
    let repo_scans_base = Reading::new("hooks.ownerask.repo_scans", "settle/ownerask.rs:OA_REPO_SCANS", "OA_REPO_SCANS_MAX")
        .bound(OA_REPO_SCANS_MAX);
    let repo_scans = match OA_REPO_SCANS.get() {
        Some(m) => repo_scans_base.read(m, |r, map| {
            let (entries, bytes) = oa_repo_scans_entries_and_bytes(map);
            r.entries(entries).bytes(bytes as u64)
        }),
        None => repo_scans_base.entries(0).bytes(0),
    };
    let folds_base = Reading::new("hooks.ownerask.folds", "settle/ownerask.rs:OA_FOLDS", "OA_HELD_FOLDS_MAX")
        .bound(OA_HELD_FOLDS_MAX);
    let folds = match OA_FOLDS.get() {
        Some(m) => folds_base.read(m, |r, f| r.entries(f.len()).bytes(oa_folds_bytes(f) as u64)),
        None => folds_base.entries(0).bytes(0),
    };
    let index_base = Reading::new("hooks.ownerask.index", "settle/ownerask.rs:OA_INDEX", "single active owner-words index")
        .bound(1);
    let index = match OA_INDEX.get() {
        Some(m) => index_base.read(m, |r, g| {
            let (entries, bytes) = oa_index_entries_and_bytes(g);
            r.entries(entries).bytes(bytes)
        }),
        None => index_base.entries(0).bytes(0),
    };
    vec![scans, repo_scans, folds, index]
}

fn oa_stamp_of(meta: &fs::Metadata) -> OaStamp {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino(), meta.size(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec())
}

/// `f(&mut state, lines)` of the open regular file version at `path`, held until that version changes and advanced
/// incrementally on append-only growth (`(dev, ino)` unchanged, `size > prev_size`, 64-byte tail probe verified),
/// with exact byte accounting. On rotate/truncate/shrink/same-len mtime change, resets and re-reads from byte 0.
/// On symlink/non-regular/error, evicts and returns `None`.
fn oa_held_fold<T: Clone + Default + Send + Sync + 'static>(
    path: &Path,
    f: impl Fn(&mut T, &mut dyn Iterator<Item = String>),
    bytes_of: impl FnOnce(&T) -> usize,
) -> Option<Arc<Option<T>>> {
    let key = (path.to_path_buf(), std::any::TypeId::of::<T>());
    let held = OA_FOLDS.get_or_init(Default::default);
    let meta = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            held.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
            return None;
        }
    };
    let stamp = oa_stamp_of(&meta);
    let append_candidate = {
        let mut map = held.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(&key) {
            if entry.stamp == stamp {
                if let Ok(folded) = entry.value.clone().downcast::<Option<T>>() {
                    return Some(folded);
                }
            }
            if entry.stamp.0 == stamp.0
                && entry.stamp.1 == stamp.1
                && stamp.2 > entry.stamp.2
                && entry.parsed_end <= stamp.2
            {
                Some((entry.stamp, entry.parsed_end, entry.tail_probe.clone(), entry.value.clone()))
            } else {
                map.remove(&key);
                None
            }
        } else {
            None
        }
    };

    // fail-open-allow: the held fold needs the opened version's stamp beside its bytes; unopened, nothing is published
    let file = match fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(_) => {
            held.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
            return None;
        }
    };
    let Ok(fmeta) = file.metadata() else {
        held.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        return None;
    };
    if !fmeta.is_file() {
        held.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        return None;
    }
    let fstamp = oa_stamp_of(&fmeta);
    let probe_fh = file.try_clone().ok()?;

    let (start_offset, mut val, prev_probe) = match append_candidate {
        Some((prev_stamp, prev_end, prev_probe, prev_any))
            if fstamp.0 == prev_stamp.0 && fstamp.1 == prev_stamp.1 && fstamp.2 >= prev_end =>
        {
            let probe_ok = if prev_probe.is_empty() {
                prev_end == 0
            } else {
                prev_end
                    .checked_sub(prev_probe.len() as u64)
                    .and_then(|at| fleetd_infra::lines::read_span(&probe_fh, at, prev_probe.len() as u64).ok())
                    .is_some_and(|got| got == prev_probe)
            };
            if probe_ok {
                match prev_any.downcast::<Option<T>>() {
                    Ok(prev_arc) => match prev_arc.as_ref() {
                        Some(prev_val) => (prev_end, prev_val.clone(), prev_probe),
                        None => (0, T::default(), Vec::new()),
                    },
                    Err(_) => (0, T::default(), Vec::new()),
                }
            } else {
                (0, T::default(), Vec::new())
            }
        }
        _ => (0, T::default(), Vec::new()),
    };

    let mut lines = fleetd_infra::lines::Lines::from_offset(file, start_offset).ok()?;
    let mut failed = false;
    let mut parsed_end = start_offset;
    let mut each = std::iter::from_fn(|| loop {
        match lines.next_line() {
            Err(_) => {
                failed = true;
                return None;
            }
            Ok(None) => return None,
            Ok(Some(line)) if line.terminated => {
                parsed_end = line.at.saturating_add(line.len);
                if !line.over_long && !line.bytes().is_empty() {
                    if let Ok(text) = std::str::from_utf8(line.bytes()) {
                        return Some(text.to_string());
                    }
                }
            }
            Ok(Some(_)) => {}
        }
    });
    f(&mut val, &mut each);
    if failed {
        return None;
    }
    let tail_probe = if parsed_end > start_offset {
        let keep = (OA_FOLD_PROBE_BYTES as u64).min(parsed_end);
        fleetd_infra::lines::read_span(&probe_fh, parsed_end - keep, keep).ok()?
    } else {
        prev_probe
    };
    let val_bytes = std::mem::size_of::<Option<T>>().saturating_add(bytes_of(&val));
    let folded = Arc::new(Some(val));
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && oa_stamp_of(&m) == fstamp) {
        let mut map = held.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= OA_HELD_FOLDS_MAX && !map.contains_key(&key) {
            map.clear();
        }
        map.insert(
            key,
            OaFoldEntry {
                stamp: fstamp,
                parsed_end,
                tail_probe,
                bytes: val_bytes,
                value: folded.clone() as Arc<dyn std::any::Any + Send + Sync>,
            },
        );
    }
    Some(folded)
}

/// The ids a withdrawal stands on now (`Withdrawals.lines`/`ids`).
fn oa_withdrawn_ids(record: &Path) -> Arc<Option<HashSet<String>>> {
    static ABSENT: OnceLock<Arc<Option<HashSet<String>>>> = OnceLock::new();
    oa_held_fold(
        &oa_withdrawn_path(record),
        |withdrawn: &mut HashSet<String>, lines| {
            for line in lines {
                let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&line) else { continue };
                let (Some(id), Some(act)) = (obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()), obj.get("act").and_then(Value::as_str)) else { continue };
                match act {
                    "withdraw" => { withdrawn.insert(id.to_string()); }
                    "restore" => { withdrawn.remove(id); }
                    _ => {}
                }
            }
        },
        |set| set.capacity() * std::mem::size_of::<String>() + set.iter().map(String::capacity).sum::<usize>(),
    )
    .unwrap_or_else(|| ABSENT.get_or_init(|| Arc::new(None)).clone())
}

#[derive(Clone, Default)]
struct OaRecordRows {
    ids: HashSet<String>,
    /// Each word once; a row names its words by their place here.
    words: Vec<Arc<str>>,
    places: HashMap<Arc<str>, u32>,
    rows: Vec<(String, Box<[u32]>)>,
}

impl OaRecordRows {
    fn take(&mut self, id: &str, text: &str) {
        if !self.ids.insert(id.to_owned()) { return; }
        let of = oa_index_seen(text).into_iter().map(|w| match self.places.get(w.as_str()) {
            Some(at) => *at,
            None => {
                let (word, at) = (Arc::<str>::from(w), self.words.len() as u32);
                self.words.push(Arc::clone(&word));
                self.places.insert(word, at);
                at
            }
        }).collect();
        self.rows.push((id.to_owned(), of));
    }
}
type OaIndexHeld = (Arc<Option<OaRecordRows>>, Arc<Option<HashSet<String>>>, Arc<(usize, HashMap<String, u64>)>);

/// `(len(index.rows), index.df)` of `ownerwords.current()`, held per (record, withdrawals) version.
pub(crate) fn oa_index(settings: &Settings, state_root: &Path, home_dir: Option<&str>) -> Arc<(usize, HashMap<String, u64>)> {
    let path = fleetd_infra::ownerwords::record_path(state_root, settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str), home_dir);
    let withdrawn = oa_withdrawn_ids(&path);
    let Some(record) = oa_held_fold(
        &path,
        |rec: &mut OaRecordRows, lines| {
            for line in lines {
                let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&line) else { continue };
                let (Some(id), Some(text)) = (obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()), obj.get("text").and_then(Value::as_str)) else { continue };
                rec.take(id, text);
            }
        },
        oa_record_rows_bytes,
    ) else { return Arc::new((0, HashMap::new())) };
    let mut held = OA_INDEX.get_or_init(|| Mutex::new(None)).lock().unwrap_or_else(|e| e.into_inner());
    if let Some((r, w, index)) = held.as_ref() {
        if Arc::ptr_eq(r, &record) && Arc::ptr_eq(w, &withdrawn) { return index.clone(); }
    }
    let (mut df, mut n) = (HashMap::<String, u64>::new(), 0usize);
    if let Some(rows) = record.as_ref() {
        let mut counts = vec![0u64; rows.words.len()];
        for (id, words) in &rows.rows {
            if withdrawn.as_ref().as_ref().is_some_and(|w| w.contains(id)) { continue; }
            n += 1;
            for w in words { counts[*w as usize] += 1; }
        }
        df = rows.words.iter().zip(counts).filter(|(_, c)| *c > 0).map(|(w, c)| (w.to_string(), c)).collect();
    }
    let index = Arc::new((n, df));
    *held = Some((record, withdrawn, index.clone()));
    index
}

fn oa_recipient_matches(seat: &str, asker: Option<&Value>) -> bool {
    fleetd_chat::names::recipient_matches(seat, &oa_str_or_empty(asker))
}

fn oa_str_or_empty(v: Option<&Value>) -> String {
    match v { Some(x) if truthy(x) => py_str(x), _ => String::new() }
}

struct OaCandidate { where_str: String, text: String, words: BTreeSet<String> }

/// Something that waits for him on his page and that words typed in this seat's pane may answer.
struct OaWait { rid: String, says: String, at: f64, card: bool }

/// What the evidence of a card closed on his words in a pane says before their record id.
const OA_PROOF: &str = "answered in record ";

impl OaWait {
    /// The command that closes it, up to its evidence.
    fn closes(&self) -> String {
        if self.card { format!("fleet decide withdraw {} --because ", self.rid) } else { format!("fleet asks done {} ", self.rid) }
    }

    /// This card beside one record of his words, as the publication keeps what the seat was told.
    fn pair(&self, record: &str) -> String { format!("{} {} {record}", if self.card { "decide" } else { "ask" }, self.rid) }
}

/// The pairs of card and record the seat's prompts have carried already, as its last publication holds them.
fn oa_told(path: &Path, seat: &str) -> BTreeSet<String> {
    let Ok(Some(doc)) = crate::facts::seat::read_json_cached(path) else { return BTreeSet::new() };
    if doc.get("seat").and_then(Value::as_str) != Some(seat) { return BTreeSet::new(); }
    doc.get("told").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

/// The open cards and asks this seat filed, and the asks that name this seat as the place to answer (another seat's `--where "..., seat-b"`), newest first.
fn oa_waits(global_dir: &Path, seat: &str) -> Vec<OaWait> {
    let names_seat = |text: String| text.split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .any(|word| word.trim_matches('.').eq_ignore_ascii_case(seat));
    let mut out = Vec::new();
    for (ledger, card) in [("owner-decisions.jsonl", true), ("owner-asks.jsonl", false)] {
        let held = oa_cards(global_dir, ledger);
        for (rid, row) in held.as_ref().iter().flatten() {
            let Some(obj) = row.as_object() else { continue };
            let text = |key: &str| oa_str_or_empty(obj.get(key));
            let mine = oa_recipient_matches(seat, obj.get(if card { "asker" } else { "source" }))
                || !card && ["where", "do", "needs"].iter().any(|key| names_seat(text(key)));
            if text("filed_by") == "owner" || text("status") != "open" || !mine { continue; }
            let says = if card { text("title") } else if text("do").is_empty() { text("ask") } else { text("do") };
            let at = fleetd_infra::time::UtcTimestamp::parse_iso_utc(&text("ts")).map_or(0.0, |t| t.as_unix_f64());
            out.push(OaWait { rid: rid.clone(), says, at, card });
        }
    }
    out.sort_by(|a, b| b.at.total_cmp(&a.at));
    out
}

/// How many of them one prompt names.
const OA_WAITS_SHOWN: usize = 3;

/// He wrote in this pane after a card of this seat's went to his page: the seat is given his words' record id, each card
/// still open, and the command that closes it. Whether the words answer it is the seat's to judge, never a word match. Each
/// pair of card and record is said once, on the first prompt whose answer carried it; new words of his speak again.
fn answered_here(ctx: &crate::facts::LiveFactContext, seat: &str) -> Option<String> {
    let mut waits = oa_waits(&ctx.global_dir, seat);
    if waits.is_empty() { return None; }
    let (record, at, words) = crate::facts::ownerwords::newest_here(ctx, seat)?;
    let told = oa_told(&published_path(&ctx.global_dir, seat), seat);
    waits.retain(|w| w.at < at && !told.contains(&w.pair(&record)));
    waits.truncate(OA_WAITS_SHOWN);
    if waits.is_empty() { return None; }
    let list = waits.iter().map(|w| {
        format!("{} \"{}\": {}\"{OA_PROOF}{record}\"", w.rid, oa_excerpt(&w.says, 80), w.closes())
    }).collect::<Vec<_>>().join("; ");
    Some(format!("[fleet owner] he wrote here {} ago (record {record}: \"{}\"), and his page still shows him as owing: {list}. \
        If his words answer one, run its command this turn; if not, leave it.", oa_age(ctx.now_epoch - at), oa_excerpt(&words, 90)))
}

/// `owneraskprompt._how_closed(row)`.
fn oa_how_closed(obj: &Map<String, Value>) -> String {
    if let Some(v) = obj.get("verdict").filter(|v| truthy(v)).and_then(Value::as_object) {
        let label = v.get("label").filter(|x| truthy(x)).or_else(|| v.get("choice")).map(py_str).unwrap_or_else(|| "None".into());
        return format!("ruled {label}");
    }
    if obj.get("status").and_then(Value::as_str) == Some("withdrawn") {
        let because: String = obj.get("withdrawn").and_then(Value::as_object).and_then(|w| w.get("because")).filter(|x| truthy(x)).map(py_str).unwrap_or_default().chars().take(80).collect();
        return format!("withdrawn: {because}");
    }
    obj.get("status").map(py_str).unwrap_or_else(|| "None".into())
}

/// `owneraskprompt.stale_cites(cards, sites, seat, now, get)`: total count plus the first stale cite's render metadata.
fn oa_stale(cards: &Map<String, Value>, sites: &[OaSite], seat: &str, now: f64, stale_days: f64, due_h: f64) -> (i64, Option<Value>) {
    let horizon = stale_days * 86400.0;
    let mut by_id: HashMap<&str, Vec<&OaSite>> = HashMap::new();
    for site in sites { for rid in &site.cited { by_id.entry(rid.as_str()).or_default().push(site); } }
    let (mut count, mut first) = (0i64, None);
    for (rid, row) in cards {
        let (Some(matched), Some(obj)) = (by_id.get(rid.as_str()), row.as_object()) else { continue };
        if obj.get("status").and_then(Value::as_str) == Some("open") || !oa_recipient_matches(seat, obj.get("asker")) { continue; }
        let Some(closed) = fleetd_infra::time::strict_ts_epoch(&oa_str_or_empty(obj.get("last_updated"))).filter(|c| now - c <= horizon) else { continue };
        if first.is_none() {
            if let Some(site) = matched.first() {
                let due_at = obj.get("update_due").filter(|v| truthy(v)).map_or(Some(closed + due_h * 3600.0), |v| fleetd_infra::time::strict_ts_epoch(&py_str(v)));
                first = Some(serde_json::json!({
                    "id": obj.get("id").map(py_str).unwrap_or_else(|| "None".into()),
                    "title": obj.get("title").map(py_str).unwrap_or_else(|| "None".into()),
                    "how_closed": oa_how_closed(obj), "where": site.where_str, "text": site.text, "due_at": due_at,
                }));
            }
        }
        count += matched.len() as i64;
    }
    (count, first)
}

/// `owneraskprompt.read_cards`: `{id: latest row}` over one of his two ledgers under the global dir.
fn oa_cards(global_dir: &Path, ledger: &str) -> Arc<Option<Map<String, Value>>> {
    let path = global_dir.join(ledger);
    if !fs::symlink_metadata(&path).is_ok_and(|m| !m.file_type().is_symlink() && m.is_file()) {
        return Arc::new(None);
    }
    oa_held_fold(
        &path,
        |out: &mut Map<String, Value>, lines| {
            for line in lines {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                let Some(obj) = v.as_object() else { continue };
                let kind_ok = matches!(obj.get("kind"), None | Some(Value::Null)) || obj.get("kind").and_then(Value::as_str) == Some("decision");
                if let Some(idv) = obj.get("id").filter(|id| kind_ok && !id.is_null()) { out.insert(py_str(idv), v); }
            }
        },
        |cards| {
            cards.len() * (std::mem::size_of::<String>() + std::mem::size_of::<Value>() + 32)
                + cards.iter().map(|(k, v)| k.capacity() + oa_value_bytes(v)).sum::<usize>()
        },
    )
    .unwrap_or_else(|| Arc::new(None))
}

/// `owneraskprompt._ledger_stamp`: `[size, mtime_ns]` of the decision ledger, or null.
fn oa_ledger_stamp(global_dir: &Path) -> Value {
    let Ok(meta) = fs::metadata(global_dir.join("owner-decisions.jsonl")) else { return Value::Null };
    #[cfg(unix)]
    let mtime_ns = { use std::os::unix::fs::MetadataExt; meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec()) };
    #[cfg(not(unix))]
    let mtime_ns = 0i64;
    Value::Array(vec![Value::from(meta.len()), Value::from(mtime_ns)])
}

/// `owneraskprompt.published(payload)`: the whole snapshot, or `None` where Python would raise.
pub(crate) fn build_ownerask_doc(
    state_root: &Path, settings: &Settings, seat: &str, at: f64, cwd: Option<&str>, home_dir: Option<&str>,
) -> Option<Value> {
    if !truthy(&oa_setting(settings, "owner_asks.enabled")?) { return None; }
    oa_rx(settings)?;
    let ledger = oa_ledger_stamp(state_root);
    let cards_held = oa_cards(state_root, "owner-decisions.jsonl");
    let no_cards = Map::new();
    let cards: &Map<String, Value> = cards_held.as_ref().as_ref().unwrap_or(&no_cards);
    let root = ownerask_project_root(state_root, seat, cwd, home_dir).ok()?;
    let sites = root.as_ref().and_then(|r| ownerask_sites_now(settings, r, false)).unwrap_or_default();
    let stale_days = fleetd_infra::json::py_float(oa_setting(settings, "owner_asks.stale_days").as_ref())?;
    let due_h = fleetd_infra::json::py_float(oa_setting(settings, "owner_asks.update_due_h").as_ref()).unwrap_or(24.0);
    let (stale, stale_meta) = oa_stale(cards, &sites, seat, at, stale_days, due_h);
    let candidates: Vec<OaCandidate> = sites.iter().filter(|s| s.cited.is_empty()).map(|s| OaCandidate {
        where_str: s.where_str.clone(), text: s.text.clone(), words: s.words.clone(),
    }).collect();
    let min_idf = fleetd_infra::json::py_float(oa_setting(settings, "owner_asks.match_min_idf").as_ref())?;
    let (mut asks, mut ask_meta) = (Vec::new(), Vec::new());
    if !candidates.is_empty() {
        let index = oa_index(settings, state_root, home_dir);
        let (nf, df) = (index.0 as f64, &index.1);
        for cand in &candidates {
            let (mut kept_words, mut idf_map) = (Vec::new(), Map::new());
            for w in &cand.words {
                let d = df.get(w.as_str()).copied().unwrap_or(0) as f64 + df.get(format!("{w}s").as_str()).copied().unwrap_or(0) as f64;
                let w_idf = ((nf + 1.0) / (d + 1.0)).ln();
                if w_idf >= min_idf { kept_words.push(Value::String(w.clone())); idf_map.insert(w.clone(), Value::from(w_idf)); }
            }
            if !kept_words.is_empty() {
                asks.push(Value::Array(kept_words));
                ask_meta.push(serde_json::json!({ "where": cand.where_str, "text": cand.text, "idf": idf_map }));
            }
        }
    }
    let min_shared = oa_py_int(&oa_setting(settings, "owner_asks.match_min_shared")?)?;
    let mut doc = Map::from_iter([
        ("v".into(), Value::from(1)), ("seat".into(), Value::String(seat.to_string())), ("at".into(), Value::from(at)),
        ("ledger".into(), ledger), ("stale".into(), Value::from(stale)), ("min_shared".into(), Value::from(min_shared)),
        ("asks".into(), Value::Array(asks)),
    ]);
    doc.insert("ask_meta".into(), Value::Array(ask_meta));
    if let Some(meta) = stale_meta { doc.insert("stale_meta".into(), meta); }
    Some(Value::Object(doc))
}


fn empty_lines() -> Value { serde_json::json!({ "text": "" }) }

/// `directives.age(seconds)`.
pub(crate) fn oa_age(seconds: f64) -> String {
    let m = (seconds / 60.0).floor().max(0.0) as u64;
    if m < 60 { format!("{m}m") } else if m < 48 * 60 { format!("{}h{:02}m", m / 60, m % 60) } else { format!("{}d", m / 1440) }
}

/// `owneraskprompt._excerpt(text, width)`.
fn oa_excerpt(text: &str, width: usize) -> String {
    let joined: String = text.split(is_py_space).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    if joined.chars().count() <= width { joined } else { format!("{}…", joined.chars().take(width.saturating_sub(1)).collect::<String>()) }
}

/// Render `owneraskprompt._prompt_lines`'s stale-cite line from `stale_meta` and live `now`.
fn oa_render_stale(meta: &Map<String, Value>, count: i64, now: f64) -> Option<String> {
    let (id, where_str) = (meta.get("id").and_then(Value::as_str)?, meta.get("where").and_then(Value::as_str)?);
    let (title, how_closed, text) = (
        meta.get("title").and_then(Value::as_str).unwrap_or(""),
        meta.get("how_closed").and_then(Value::as_str).unwrap_or(""),
        meta.get("text").and_then(Value::as_str).unwrap_or(""),
    );
    let due = match meta.get("due_at").and_then(Value::as_f64) {
        None => "due unknown".to_string(),
        Some(at) if now > at => format!("OVERDUE by {}", oa_age(now - at)),
        Some(at) => format!("due in {}", oa_age(at - now)),
    };
    let more = if count > 1 { format!(" (+{} more)", count - 1) } else { String::new() };
    Some(format!(
        "[fleet owner] decide:{id} \"{}\" closed ({how_closed}), and {where_str} still asks the owner: \"{}\". Rewrite the line to his answer, {due}{more}.",
        oa_excerpt(title, 60), oa_excerpt(text, 90),
    ))
}

fn oa_render_matches(ask_meta: &[Value], said: &BTreeSet<String>, min_shared: i64) -> Option<String> {
    struct Hit<'a> { score: f64, where_str: &'a str, text: &'a str, shared: Vec<String> }
    let mut hits: Vec<Hit<'_>> = Vec::new();
    for item in ask_meta {
        let Some(obj) = item.as_object() else { continue };
        let (Some(where_str), Some(idf_map)) = (obj.get("where").and_then(Value::as_str), obj.get("idf").and_then(Value::as_object)) else { continue };
        let mut shared: Vec<(String, f64)> = idf_map.iter()
            .filter(|(w, _)| said.contains(w.as_str()))
            .filter_map(|(w, v)| v.as_f64().filter(|f| f.is_finite()).map(|f| (w.clone(), f)))
            .collect();
        if (shared.len() as i64) >= min_shared {
            shared.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let (mut sum, mut corr) = (0.0f64, 0.0f64);
            for &(_, w) in &shared {
                let next = sum + w;
                corr += if sum.abs() >= w.abs() { (sum - next) + w } else { (w - next) + sum };
                sum = next;
            }
            hits.push(Hit {
                score: sum + corr, where_str, text: obj.get("text").and_then(Value::as_str).unwrap_or(""),
                shared: shared.into_iter().map(|(w, _)| w).collect(),
            });
        }
    }
    if hits.is_empty() { return None; }
    hits.sort_by(|a, b| b.score.total_cmp(&a.score));
    hits.truncate(2);
    let places = hits.iter().map(|h| {
        let top3: Vec<&str> = h.shared.iter().take(3).map(String::as_str).collect();
        format!(r#"{} "{}" (shared: {})"#, h.where_str, oa_excerpt(h.text, 80), top3.join(", "))
    }).collect::<Vec<_>>().join("; ");
    Some(format!("[fleet owner] his words may answer an open owner question: {places}. If they do, record it this turn: \
        rewrite the line to his answer; a question still open goes on a card (fleet decide file) cited in the line as decide:<id>."))
}

/// `ownerask.prompt_lines`: what he may have answered in this pane, the stale cites, and the doc lines his prompt may answer.
pub(crate) fn prompt_lines(ctx: &crate::facts::LiveFactContext) -> Result<Value, String> {
    if !oa_setting(&ctx.settings, "owner_asks.enabled").is_none_or(|v| truthy(&v)) || ctx.payload.get("agent_id").is_some_and(truthy) {
        return Ok(empty_lines());
    }
    let Some(seat) = crate::facts::seat::chat_name(&ctx.environ, &ctx.global_dir, ctx.front_state_root()).filter(|s| !s.is_empty()) else { return Ok(empty_lines()) };
    let said = answered_here(ctx, &seat).into_iter().chain(doc_lines(ctx, &seat)).collect::<Vec<_>>();
    Ok(serde_json::json!({ "text": said.join("\n") }))
}

fn doc_lines(ctx: &crate::facts::LiveFactContext, seat: &str) -> Vec<String> {
    let (cwd, home, mut fresh) = (ctx.payload.get("cwd").and_then(Value::as_str), ctx.environ.get("HOME").map(String::as_str), false);
    let mut doc = match current_publication(ctx, seat) {
        Ok(doc) => doc,
        Err(_) => {
            fresh = true;
            let Some(doc) = build_ownerask_doc(&ctx.global_dir, &ctx.settings, seat, ctx.now_epoch, cwd, home) else { return Vec::new() };
            doc
        }
    };
    let mut refresh = |doc: &mut Value| {
        if !fresh {
            fresh = true;
            if let Some(rebuilt) = build_ownerask_doc(&ctx.global_dir, &ctx.settings, seat, ctx.now_epoch, cwd, home) { *doc = rebuilt; }
        }
    };
    let mut said = Vec::new();
    if doc.get("stale").and_then(Value::as_i64).unwrap_or(0) > 0 {
        if doc.get("stale_meta").and_then(Value::as_object).is_none() { refresh(&mut doc); }
        let n = doc.get("stale").and_then(Value::as_i64).unwrap_or(0);
        if n > 0 {
            if let Some(line) = doc.get("stale_meta").and_then(Value::as_object).and_then(|m| oa_render_stale(m, n, ctx.now_epoch)) {
                said.push(line);
            }
        }
    }
    if doc.get("min_shared").and_then(Value::as_i64).is_none() || doc.get("asks").and_then(Value::as_array).is_none() { refresh(&mut doc); }
    if let (Some(min_shared), Some(asks)) = (doc.get("min_shared").and_then(Value::as_i64), doc.get("asks").and_then(Value::as_array)) {
        let text = ctx.payload.get("prompt").and_then(Value::as_str).unwrap_or("");
        if !asks.is_empty() && !text.trim_matches(is_py_space).is_empty() {
            let said_words = oa_prompt_words(text);
            let any_match = asks.iter().any(|a| a.as_array().is_some_and(|ws| ws.iter().filter(|w| w.as_str().is_some_and(|w| said_words.contains(w))).count() as i64 >= min_shared));
            if any_match && is_proven_owner(ctx, text) {
                if doc.get("ask_meta").and_then(Value::as_array).is_none() { refresh(&mut doc); }
                if let Some(line) = doc.get("ask_meta").and_then(Value::as_array).and_then(|m| oa_render_matches(m, &said_words, min_shared)) {
                    said.push(line);
                }
            }
        }
    }
    said
}

fn current_publication(ctx: &crate::facts::LiveFactContext, seat: &str) -> Result<Value, &'static str> {
    let path = published_path(&ctx.global_dir, seat);
    // Reuse the stat-validated, symlink-refusing, 2s-settle-guarded cache (bounded at 1 MiB,
    // matching PUBLISHED_CAP) so settled publications read 0 B on repeat UserPromptSubmit calls.
    let doc = crate::facts::seat::read_json_cached(&path)
        .map_err(|_| "unpublished")?
        .ok_or("unpublished")?;
    if doc.get("v").and_then(Value::as_i64) != Some(1) || doc.get("seat").and_then(Value::as_str) != Some(seat) { return Err("unpublished"); }
    let at = doc.get("at").and_then(Value::as_f64).ok_or("unpublished")?;
    let max_age = oa_setting(&ctx.settings, "owner_asks.published_max_age_s").and_then(|v| v.as_f64()).unwrap_or(900.0);
    if !(0.0..=max_age).contains(&(ctx.now_epoch - at)) { return Err("publication_old"); }
    if doc.get("ledger").cloned().unwrap_or(Value::Null) != oa_ledger_stamp(&ctx.global_dir) { return Err("cards_moved"); }
    Ok((*doc).clone())
}

/// Strict owner provenance (`punt.owner_hook_prompt`), tail-bounded by `punt.prompt_tail_bytes`: the one reader the
/// posture lane shares (`owner_provenance::hook_prompt`).
fn is_proven_owner(ctx: &crate::facts::LiveFactContext, prompt_text: &str) -> bool {
    super::owner_provenance::hook_prompt(&ctx.payload, prompt_text, &ctx.global_dir, &ctx.settings)
        == super::owner_provenance::HookPrompt::Owner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ownerask_held_scans_is_bounded_at_cap() {
        let base = std::env::temp_dir().join(format!("g5-oa-scan-cap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let mut settings = Settings::new();
        settings.insert("owner_asks.max_repos".into(), serde_json::json!(1));
        settings.insert("owner_asks.doc_globs".into(), serde_json::json!(["*.md"]));
        settings.insert("owner_asks.ask_pattern".into(), serde_json::json!(r"\?"));
        for i in 0..70 {
            let root = base.join(format!("proj-{i}"));
            fs::create_dir_all(&root).unwrap();
            let _ = ownerask_sites_now(&settings, &root, true);
        }
        let len = ownerask_held().lock().unwrap().0.len();
        let _ = fs::remove_dir_all(&base);
        assert!(len <= 64, "ownerask_held scans must stay bounded at <= 64 roots, got {len}");
    }

    #[test]
    fn ownerask_equal_rarity_at_cutoff_keeps_card_in_publication_order() {
        let ask = |place: &str, words: [(&str, f64); 3]| {
            let idf: Map<String, Value> = words.iter().map(|(word, df_plus_one)| ((*word).to_owned(), Value::from((4621.0 / df_plus_one).ln()))).collect();
            serde_json::json!({"where": place, "text": "Which work comes next?", "idf": idf})
        };
        // At these ordinary document frequencies Python's float sum ties the first and the last; the second scores highest.
        let asks = [
            ask("repo/First.md:1", [("orchard", 1.0), ("harvest", 2.0), ("grain", 2.0)]),
            ask("repo/Plan.md:10", [("schedule", 1.0), ("backup", 1.0), ("queue", 1.0)]),
            ask("repo/Plan.md:20", [("orchard", 1.0), ("backup", 1.0), ("review", 4.0)]),
        ];
        let said: BTreeSet<String> = ["orchard", "harvest", "grain", "schedule", "backup", "queue", "review"]
            .into_iter().map(str::to_owned).collect();
        let line = oa_render_matches(&asks, &said, 2).expect("matching requests");
        assert!(line.contains("repo/First.md:1") && line.contains("repo/Plan.md:10") && !line.contains("repo/Plan.md:20"), "{line}");
    }

    #[test]
    fn build_ownerask_doc_reads_python_underscored_float_settings() {
        let dir = std::env::temp_dir().join(format!("ownerask-pyfloat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::new();
        settings.insert("owner_asks.enabled".into(), Value::from(true));
        settings.insert("owner_asks.ask_pattern".into(), Value::from(r"\?"));
        settings.insert("owner_asks.stale_days".into(), Value::from("1_0.5"));
        settings.insert("owner_asks.update_due_h".into(), Value::from("2_4.0"));
        settings.insert("owner_asks.match_min_idf".into(), Value::from("1_0.5"));
        settings.insert("owner_asks.match_min_shared".into(), Value::from(2));
        let doc = build_ownerask_doc(&dir, &settings, "lead", 100.0, None, None);
        assert!(doc.is_some(), "shared py_float must accept Python underscored float strings in settings");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ownerask_git_kills_grandchild_holding_stdout_at_timeout() {
        let dir = std::env::temp_dir().join(format!("fleetd-ownerask-git-hang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let started = std::time::Instant::now();
        let got = ownerask_git_with_timeout(
            &dir,
            &["-c", "alias.hang=!sleep 60 & echo early; exit 0", "hang"],
            None,
            Duration::from_millis(250),
        );
        let took = started.elapsed();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(got.is_none(), "grandchild holding stdout past timeout must return None: {got:?}");
        assert!(took < Duration::from_secs(30), "must not hang waiting on grandchild: {took:?}");
    }
}

#[cfg(test)]
mod ledger_stream_tooth {
    use super::*;
    use crate::teeth::{peak, tooth_ledger, TOOTH_PEAK_MAX};

    fn dir() -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("fleet-ledger-tooth-ownerask-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// One kilobyte that is no JSON row.
    fn line() -> Vec<u8> {
        format!("{}\n", "t".repeat(1023)).into_bytes()
    }

    #[test]
    fn a_64_mib_decision_ledger_folds_a_line_at_a_time() {
        let d = dir();
        tooth_ledger(&d.join("owner-decisions.jsonl"), &line()).unwrap();
        let (got, held) = peak(|| oa_cards(&d, "owner-decisions.jsonl"));
        assert!(got.as_ref().as_ref().is_some_and(Map::is_empty), "no line is a card");
        assert!(held < TOOTH_PEAK_MAX, "oa_cards held {held} bytes over a 64 MiB ledger");
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fresh_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-ownerask-hardening-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ownerask_stamp_rejects_head_ref_traversal_and_symlink() {
        let dir = fresh_dir("stamp-traversal");
        let outside = dir.join("outside.txt");
        fs::write(&outside, "secret").unwrap();

        let repo = dir.join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join(".git").join("HEAD"), "ref: ../../outside.txt\n").unwrap();
        let traversal_stamp = ownerask_stamp(&repo);

        let repo_link = dir.join("repo-link");
        let refs_heads = repo_link.join(".git").join("refs").join("heads");
        fs::create_dir_all(&refs_heads).unwrap();
        fs::write(repo_link.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        symlink(&outside, refs_heads.join("main")).unwrap();
        let link_stamp = ownerask_stamp(&repo_link);

        let _ = fs::remove_dir_all(&dir);
        assert!(traversal_stamp.is_none(), "traversal ref in .git/HEAD must be rejected, got {traversal_stamp:?}");
        assert!(
            link_stamp.as_deref().is_some_and(|s| s.contains("refs/heads/main|-") && !s.contains("|6")),
            "symlinked ref must not be followed, got {link_stamp:?}"
        );
    }

    #[test]
    fn ownerask_git_hardens_repo_config_overrides() {
        let dir = fresh_dir("git-cfg");
        let git = dir.join(".git");
        fs::create_dir_all(git.join("objects")).unwrap();
        fs::create_dir_all(git.join("refs")).unwrap();
        fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n\tfsmonitor = /bin/true\n\thooksPath = /tmp/evil-hooks\n[protocol \"ext\"]\n\tallow = always\n",
        )
        .unwrap();
        let fsm = ownerask_git(&dir, &["config", "--get", "core.fsmonitor"], None);
        let hooks = ownerask_git(&dir, &["config", "--get", "core.hooksPath"], None);
        let proto = ownerask_git(&dir, &["config", "--get", "protocol.ext.allow"], None);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(fsm, Some((0, b"false\n".to_vec())));
        assert_eq!(hooks, Some((0, b"/dev/null\n".to_vec())));
        assert_eq!(proto, Some((0, b"never\n".to_vec())));
    }

    #[test]
    fn g2_oa_held_fold_incremental_append_and_at_rest_zero_read() {
        use std::io::Write as _;
        let dir = fresh_dir("g2-oa-fold");
        fs::create_dir_all(dir.join(".state")).unwrap();
        let record = dir.join(".state/owner-words.jsonl");
        let pad = "alpha beta gamma delta epsilon ".repeat(14);
        {
            let mut f = fs::File::create(&record).unwrap();
            for i in 0..2000 {
                writeln!(f, "{}", serde_json::json!({"id": format!("oa-{i:04}"), "text": format!("{pad} row{i}")})).unwrap();
            }
        }
        let file_len = fs::metadata(&record).unwrap().len();
        assert!(file_len > 900_000, "fixture should be ~1 MiB, got {file_len}");
        let settings = Settings::new();

        let idx1 = oa_index(&settings, &dir, None);
        assert_eq!(idx1.0, 2000);

        // At rest: 3 repeat oa_index calls must read 0 bytes.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..3 {
            let hit = oa_index(&settings, &dir, None);
            assert_eq!(hit.0, 2000);
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(rest_rchar < 1024, "at-rest oa_index must read 0 file bytes (only procfs self-read), got {rest_rchar}");

        // Append 1 new row: oa_held_fold must read only the appended delta, not re-read the entire 1 MiB file.
        {
            let mut f = fs::OpenOptions::new().append(true).open(&record).unwrap();
            writeln!(f, "{}", serde_json::json!({"id": "oa-appended", "text": "quuxincremental token"})).unwrap();
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let idx2 = oa_index(&settings, &dir, None);
        let append_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert_eq!(idx2.0, 2001);
        assert_eq!(idx2.1.get("quuxincremental"), Some(&1));
        assert!(
            append_rchar < 128 << 10,
            "incremental append in oa_held_fold must read < 128 KiB (not full {file_len} B), got {append_rchar}"
        );

        // Truncate/replace inode: must reset and re-read from byte 0.
        let tmp_rep = dir.join(".state/owner-words.tmp");
        fs::write(&tmp_rep, format!("{}\n", serde_json::json!({"id": "oa-fresh", "text": "xylophonefresh"}))).unwrap();
        fs::rename(&tmp_rep, &record).unwrap();
        let idx3 = oa_index(&settings, &dir, None);
        assert_eq!(idx3.0, 1);
        assert_eq!(idx3.1.get("xylophonefresh"), Some(&1));
        assert_eq!(idx3.1.get("quuxincremental"), None);

        // Symlink fails closed.
        let link = dir.join(".state/link-words.jsonl");
        symlink(&record, &link).unwrap();
        let mut link_settings = Settings::new();
        link_settings.insert(
            fleetd_infra::ownerwords::RECORD_KEY.to_string(),
            Value::String(link.to_string_lossy().into_owned()),
        );
        let idx_link = oa_index(&link_settings, &dir, None);
        assert_eq!(idx_link.0, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn part13d_ownerask_narrows_cat_file_caches_head_and_updates_incrementally() {
        let dir = fresh_dir("part13d-io");
        let repo = dir.join("proj");
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        // 32 large noise docs mentioning "owner" (~640 KiB total) that do NOT match ask_pattern.
        let noise_body = format!("# Notes\nThe owner reviewed this doc.\n{}\n", "ordinary prose line about owner context.\n".repeat(480));
        for i in 0..32 {
            fs::write(repo.join(format!("noise-{i:02}.md")), &noise_body).unwrap();
        }
        // 1 small doc that DOES match ask_pattern (both inline ask and heading + sub-item + citation).
        let plan_md = "\
# Plan
Ship policy is pending the owner (decide:a1b2c3d4).

## Open owner decisions
- Pick retention horizon for logs.
";
        fs::write(repo.join("PLAN.md"), plan_md).unwrap();
        git(&["add", "."]);
        git(&["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-q", "-m", "init"]);

        let settings = Settings::new(); // uses catalog defaults for owner_asks.*

        // 1. Cold scan: must find exact asks AND must NOT dump all 32 noise docs (~640 KiB) via cat-file --batch.
        let s1 = ownerask_sites_now(&settings, &repo, true).expect("cold scan");
        assert!(s1.iter().any(|s| s.where_str.ends_with("/PLAN.md:2") && s.cited.contains("a1b2c3d4")), "missing inline ask: {s1:?}");
        assert!(s1.iter().any(|s| s.where_str.ends_with("/PLAN.md:5") && s.text.contains("retention horizon")), "missing heading item: {s1:?}");
        let st_cold = test_git_stats_for(&repo);
        assert!(
            st_cold.cat_file_bytes < 16 * 1024,
            "cold scan must narrow cat-file --batch to matching docs (< 16 KiB), not all 32 noise docs (~640 KiB): {st_cold:?}"
        );

        // 2. Repeat call on unchanged HEAD: ZERO git spawns, ZERO cat-file calls, ZERO bytes.
        let s2 = ownerask_sites_now(&settings, &repo, true).expect("repeat scan");
        assert_eq!(s2, s1);
        let st_repeat = test_git_stats_for(&repo);
        assert_eq!(st_repeat.total_calls, st_cold.total_calls, "unchanged HEAD must spawn 0 git processes: {st_cold:?} -> {st_repeat:?}");
        assert_eq!(st_repeat.cat_file_calls, st_cold.cat_file_calls, "unchanged HEAD must run 0 cat-file calls");

        // 3. packed-refs churn while loose refs/heads/main is unchanged: stamp must NOT change and scan spawns 0 git procs.
        let stamp_before = ownerask_stamp(&repo);
        fs::write(repo.join(".git/packed-refs"), "# pack-refs with: peeled fully-peeled sorted \n0123456789abcdef0123456789abcdef01234567 refs/remotes/origin/unrelated\n").unwrap();
        let stamp_after = ownerask_stamp(&repo);
        assert_eq!(stamp_before, stamp_after, "packed-refs churn must not invalidate a repo with a loose HEAD ref");
        let s3 = ownerask_sites_now(&settings, &repo, true).expect("after packed-refs churn");
        assert_eq!(s3, s1);
        let st_packed_churn = test_git_stats_for(&repo);
        assert_eq!(st_packed_churn.total_calls, st_repeat.total_calls, "packed-refs churn must spawn 0 git calls");

        // 4. Non-doc commit advances HEAD: incremental diff-tree sees 0 changed doc files -> 0 cat-file calls & 0 bytes.
        fs::write(repo.join("code.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
        git(&["add", "code.rs"]);
        git(&["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-q", "-m", "code only"]);
        assert_ne!(ownerask_stamp(&repo), stamp_after, "new commit must move ownerask_stamp");
        let s4 = ownerask_sites_now(&settings, &repo, true).expect("after code-only commit");
        assert_eq!(s4, s1);
        let st_code_only = test_git_stats_for(&repo);
        assert_eq!(st_code_only.cat_file_calls, st_packed_churn.cat_file_calls, "non-doc commit must spawn 0 cat-file calls");
        assert_eq!(st_code_only.cat_file_bytes, st_packed_churn.cat_file_bytes, "non-doc commit must read 0 cat-file bytes");

        // 5. Doc commit adds a new ask: immediate invalidation, reading ONLY the 1 changed doc blob.
        fs::write(repo.join("NEW.md"), "Cache eviction policy needs the owner's ruling.\n").unwrap();
        git(&["add", "NEW.md"]);
        git(&["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-q", "-m", "add doc ask"]);
        let s5 = ownerask_sites_now(&settings, &repo, true).expect("after doc add");
        assert!(s5.iter().any(|s| s.where_str.ends_with("/NEW.md:1")), "new doc ask must appear immediately: {s5:?}");
        assert!(s5.iter().any(|s| s.where_str.ends_with("/PLAN.md:2")), "existing doc ask must remain: {s5:?}");
        let st_doc_add = test_git_stats_for(&repo);
        let add_bytes = st_doc_add.cat_file_bytes.saturating_sub(st_code_only.cat_file_bytes);
        assert!(add_bytes < 4 * 1024, "incremental doc add must only cat-file the 1 changed doc (< 4 KiB), got {add_bytes}");

        // 6. Doc commit deletes NEW.md: deleted ask disappears immediately with 0 cat-file calls.
        git(&["rm", "-q", "NEW.md"]);
        git(&["-c", "user.name=test", "-c", "user.email=test@example.com", "commit", "-q", "-m", "rm doc ask"]);
        let s6 = ownerask_sites_now(&settings, &repo, true).expect("after doc rm");
        assert!(!s6.iter().any(|s| s.where_str.ends_with("/NEW.md:1")), "deleted doc ask must disappear: {s6:?}");
        assert!(s6.iter().any(|s| s.where_str.ends_with("/PLAN.md:2")), "remaining doc ask must stay: {s6:?}");
        let st_doc_rm = test_git_stats_for(&repo);
        assert_eq!(st_doc_rm.cat_file_calls, st_doc_add.cat_file_calls, "doc deletion must spawn 0 cat-file calls");

        // 7. Packed HEAD ref (loose ref packed away) + unrelated packed-refs churn: rev-parse resolves identical OID -> 0 cat-file calls.
        git(&["pack-refs", "--all"]);
        let _ = ownerask_sites_now(&settings, &repo, true).expect("after pack-refs");
        let st_packed_once = test_git_stats_for(&repo);
        let mut pr = fs::read_to_string(repo.join(".git/packed-refs")).unwrap();
        pr.push_str("0123456789abcdef0123456789abcdef01234567 refs/remotes/origin/extra\n");
        fs::write(repo.join(".git/packed-refs"), pr).unwrap();
        let s7 = ownerask_sites_now(&settings, &repo, true).expect("after packed-refs append");
        assert_eq!(s7, s6);
        let st_packed_after = test_git_stats_for(&repo);
        assert_eq!(st_packed_after.cat_file_calls, st_packed_once.cat_file_calls, "unrelated packed-refs append with unchanged HEAD OID must run 0 cat-file calls");

        // 8. Custom pattern with bracket class (bypasses PCRE2 prefilter -> falls back to -F -e owner) still works.
        let mut custom = Settings::new();
        custom.insert("owner_asks.ask_pattern".into(), Value::String(r"pending [a-z]+ owner".into()));
        let s8 = ownerask_sites_now(&custom, &repo, true).expect("custom bracket pattern");
        assert!(s8.iter().any(|s| s.where_str.ends_with("/PLAN.md:2")), "fallback path must match custom bracket pattern: {s8:?}");

        // 9. heap_census reports bounded hooks.ownerask.repo_scans with non-zero bytes.
        let repo_scans = crate::census_row::of("hooks.ownerask.repo_scans", crate::heap_census);
        assert!(repo_scans.bound.is_some_and(|b| b > 0), "hooks.ownerask.repo_scans must have finite bound: {repo_scans:?}");
        assert!(repo_scans.bytes.is_some_and(|b| b > 0), "hooks.ownerask.repo_scans must report live bytes > 0: {repo_scans:?}");

        let _ = fs::remove_dir_all(&dir);
    }
}
