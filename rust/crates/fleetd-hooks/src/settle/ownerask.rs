//! The owner-asks publication and its reader. The gen3 behaviour this file carries, by source: `fleetd/hooks/owneraskprompt.py`
//! (`published`/`publish`, `card_asks`, `stale_cites`, `key_of`, `read_cards`), `fleetd/owneraskcites.py` (the doc
//! grammar and reads: `pattern`, `doc_asks`, `key_text`, `cites`, `project_root`, `clones`, `scan`, `sites_now`),
//! `fleetd/hooks/ownerwords.py` (`words`, the record's `Index` document counts and its `Withdrawals`, `seat_of_caller`),
//! `fleetd/hooks/registry.py` (`project_for_cwd`), `fleetd/ledgerfile.py` (`Fold`) over `fleetd/ownerqueue.py`
//! `_latest_card`, `fleetd/pk.py` (`strict_ts_epoch`, `slug`) and `fleetd/hooks/punt.py` (`owner_hook_prompt`); gen3 ported
//! the publish natively in `rust/crates/fleetd-hooks/src/settle_batch2_wired.rs` `build_ownerask_doc` and the reader in
//! `rust/crates/fleetd-rulehost/src/r1_facts.rs` `read_ownerask_prompt_lines`, which this module carries over.
//!
//! What a seat's next prompt's owner lines read that the prompt does not decide, written once an accepted prompt's
//! answer has left (gen3 `settle.prompt_open`). It is built from the reads gen3 makes, never from whether a file exists:
//! the decision ledger's stamp and its card fold (`<global>/owner-decisions.jsonl`), the project the call's cwd (else the
//! seat's name) resolves to in `<global>/registry.json` and the asking lines committed in its clones' docs
//! (`owner_asks.ask_pattern` over `owner_asks.doc_globs` at HEAD), and the owner-words record's rarity
//! (`quote_check.record_file` and its withdrawals). The document lands at `<global>/.state/ownerask/<slug(seat)>.json`
//! (`json.dumps(doc, sort_keys=True)` and a newline), which `ownerask.prompt_lines` reads (`crate::facts::seat`).
//!
//! Divergence from gen3's native publish: no `ownerask.ops` write journal beside the document (gen5's effects journal
//! holds a settlement's once-ness), and each read is made per settlement rather than held per file version.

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

/// `quote_check.record_file` and its default (gen3 settle_ownerwords.rs:19-23).
/// The publication's folder under the global dir (`owneraskprompt.PUBLISHED_DIR`).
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
    global_dir.join(PUBLISHED_DIR).join(format!("{}.json", super::pk_slug(seat)))
}

/// `owneraskprompt.publish` once an accepted prompt's answer has left: the seat's document, written whole
/// (`json.dumps(doc, sort_keys=True)` and a newline). Off, a subagent's prompt, no seat, or a read that would raise in
/// gen3: nothing is written. Fail-open: a document that cannot be written is lost, never the answer.
pub(crate) fn publish(env: &super::record::Env<'_>, s: &super::Settlement, seat: Option<&str>) {
    if s.payload.get("agent_id").is_some_and(truthy) {
        return;
    }
    let Some(seat) = seat.filter(|s| !s.is_empty()) else { return };
    let cwd = s.payload.get("cwd").and_then(Value::as_str);
    let now = fleetd_infra::time::UtcTimestamp::now().map_or(s.at, fleetd_infra::time::UtcTimestamp::as_unix_f64);
    let Some(doc) = build_ownerask_doc(env.global_dir, env.settings, seat, now, cwd, env.home) else { return };
    let path = published_path(env.global_dir, seat);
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

/// `owneraskcites._stamp`: what moves when a clone's HEAD moves (HEAD itself, the ref it names, packed-refs).
fn ownerask_stamp(repo: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    use std::path::Component;
    let git = repo.join(".git");
    let head = String::from_utf8(read_regular(&git.join("HEAD")).ok()?).ok()?.trim().to_string();
    let mut parts = vec![head.clone()];
    let mut names: Vec<String> = Vec::new();
    if let Some(raw_ref) = head.strip_prefix("ref: ") {
        let r = raw_ref.trim();
        let safe = r.starts_with("refs/")
            && !r.contains(['\\', '\0'])
            && Path::new(r).components().all(|c| matches!(c, Component::Normal(_)));
        if !safe {
            return None;
        }
        names.push(r.to_string());
    }
    names.push("packed-refs".to_string());
    for name in names {
        match fs::symlink_metadata(git.join(&name)).ok().filter(|st| st.file_type().is_file()) {
            Some(st) => {
                let ns = st.mtime().saturating_mul(1_000_000_000).saturating_add(st.mtime_nsec());
                parts.push(format!("{name}|{ns}|{}", st.size()));
            }
            None => parts.push(format!("{name}|-")),
        }
    }
    Some(parts.join("\n"))
}

/// `owneraskcites._git`: `git -C repo ARGS` with optional stdin, global config hidden, no optional locks, 10 s bound.
fn ownerask_git(repo: &Path, args: &[&str], input: Option<&[u8]>) -> Option<(i32, Vec<u8>)> {
    ownerask_git_with_timeout(repo, args, input, Duration::from_secs(10))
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
    got.code().map(|code| (code, got.out))
}

/// `owneraskcites.clones(root, limit)`: the root itself when it is a repo, else each child holding a `.git` directory.
fn ownerask_clones(root: &Path, limit: i64) -> Vec<PathBuf> {
    if !root.is_dir() { return Vec::new(); }
    if root.join(".git").exists() { return vec![root.to_path_buf()]; }
    let Ok(rd) = fs::read_dir(root) else { return Vec::new() };
    let mut names: Vec<_> = rd.filter_map(|e| e.ok().map(|e| e.file_name())).collect();
    names.sort();
    let mut out: Vec<(f64, PathBuf)> = names.into_iter().map(|n| root.join(n)).filter(|p| p.join(".git").is_dir()).map(|p| {
        let when = ownerask_git(&p, &["log", "-1", "--format=%ct", "HEAD"], None)
            .filter(|(rc, _)| *rc == 0)
            .and_then(|(_, o)| String::from_utf8_lossy(&o).trim().parse::<f64>().ok())
            .unwrap_or(0.0);
        (when, p)
    }).collect();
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

/// One project's held doc read: the ask sites of every clone, and each clone's
/// stamp when read (`sites_now`'s `_SITES[root]`).
struct OaHeld {
    sites: Vec<OaSite>,
    stamps: Vec<(PathBuf, Option<String>)>,
}

/// Maximum distinct project roots held in `ownerask_held()`.
const OA_HELD_SCANS_MAX: usize = 64;

/// The scans held per project root, and the roots a background scan is filling.
type OaHeldScans = Mutex<(HashMap<PathBuf, OaHeld>, BTreeSet<PathBuf>)>;

fn ownerask_held() -> &'static OaHeldScans {
    static HELD: OnceLock<OaHeldScans> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new((HashMap::new(), BTreeSet::new())))
}

// -- the `owner_asks.ask_pattern` regex ------------------------------------------
//
// Compiled by fleetd-infra's one engine for the patterns a setting holds (`fleetd_infra::regex::python`, Python's `re`
// dialect), never by an engine of this module's own. A pattern it refuses (lookaround, backreferences) builds nothing,
// where gen3's Python would have deferred. Divergence, documented: Python reads `\w \d \s \b` and `(?i)` over Unicode
// and that engine over ASCII, so only a non-ASCII letter beside an asking phrase moves a match (the shipped pattern is
// ASCII words). The fixed grammar below keeps Python's Unicode classes by hand.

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

/// `owneraskcites._blobs`: `{path: text}` at HEAD via one `cat-file --batch`.
fn ownerask_blobs(repo: &Path, paths: &[String]) -> Option<BTreeMap<String, String>> {
    if paths.is_empty() { return Some(BTreeMap::new()); }
    let input: String = paths.iter().map(|p| format!("HEAD:{p}\n")).collect();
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

/// `owneraskcites.scan` for one clone: every committed doc line matching `rx`.
fn ownerask_scan_repo(repo: &Path, rx: &Regex, globs: &[String]) -> Option<Vec<(String, OaDocAsk)>> {
    let mut args = vec!["grep", "-l", "-I", "-i", "-F", "-e", "owner", "HEAD", "--"];
    args.extend(globs.iter().map(String::as_str));
    let (rc, out) = ownerask_git(repo, &args, None)?;
    if rc != 0 && rc != 1 { return None; }
    let paths: Vec<String> = String::from_utf8_lossy(&out).lines().filter_map(|l| l.split_once(':').map(|(_, p)| p.to_string())).collect();
    let blobs = ownerask_blobs(repo, &paths)?;
    Some(blobs.into_iter().flat_map(|(path, text)| oa_doc_asks(&text, rx).into_iter().map(move |a| (path.clone(), a))).collect())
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

/// `owneraskcites.doc_sites` for one project root.
fn ownerask_read(settings: &Settings, root: &Path) -> Option<OaHeld> {
    let (limit, globs, rx) = (oa_py_int(&oa_setting(settings, "owner_asks.max_repos")?)?, oa_globs(settings)?, oa_rx(settings));
    let clones = ownerask_clones(root, limit);
    let (mut seen, mut sites) = (HashSet::new(), Vec::new());
    if let Some(rx) = &rx {
        for repo in &clones {
            let Some(rows) = ownerask_scan_repo(repo, rx, &globs) else { continue };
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
    Some(OaHeld { sites, stamps })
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
    let held = ownerask_held().lock().ok()?.0.get(root).map(|h| (h.sites.clone(), h.stamps.clone()));
    let (stale, sites) = match held {
        Some((s, stamps)) => (stamps.iter().any(|(c, s)| ownerask_stamp(c) != *s), Some(s)),
        None => (true, None),
    };
    if stale && ownerask_held().lock().ok()?.1.insert(root.to_path_buf()) {
        let (settings, root_owned) = (settings.clone(), root.to_path_buf());
        if std::thread::Builder::new().name("ownerask-read".into()).stack_size(1 << 30).spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| { ownerask_sites_now(&settings, &root_owned, true); }));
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
        + r.rows.capacity() * std::mem::size_of::<(String, BTreeSet<String>)>()
        + r.rows
            .iter()
            .map(|(id, words)| {
                id.capacity()
                    + words.len() * (std::mem::size_of::<String>() + 24)
                    + words.iter().map(String::capacity).sum::<usize>()
            })
            .sum::<usize>()
}

fn oa_scans_entries_and_bytes(scans: &(HashMap<PathBuf, OaHeld>, BTreeSet<PathBuf>)) -> (usize, usize) {
    let sites: usize = scans.0.values().map(|h| h.sites.len()).sum();
    let bytes: usize = scans.0.capacity() * std::mem::size_of::<(PathBuf, OaHeld)>()
        + scans
            .0
            .iter()
            .map(|(p, h)| {
                p.as_os_str().len()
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

/// The owner-ask scans held per project root, the held record folds, and the owner-words DF index, all with exact bytes.
pub(crate) fn census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let scans = Reading::new("hooks.ownerask.scans", "settle/ownerask.rs:HELD", "OA_HELD_SCANS_MAX")
        .bound(OA_HELD_SCANS_MAX)
        .read(ownerask_held(), |r, scans| {
            let (sites, bytes) = oa_scans_entries_and_bytes(scans);
            r.entries(sites).bytes(bytes as u64)
        });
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
    vec![scans, folds, index]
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
    rows: Vec<(String, BTreeSet<String>)>,
}
type OaIndexHeld = (Arc<Option<OaRecordRows>>, Arc<Option<HashSet<String>>>, Arc<(usize, HashMap<String, u64>)>);

/// `(len(index.rows), index.df)` of `ownerwords.current()`, held per (record, withdrawals) version.
fn oa_index(settings: &Settings, state_root: &Path, home_dir: Option<&str>) -> Arc<(usize, HashMap<String, u64>)> {
    let path = fleetd_infra::ownerwords::record_path(state_root, settings.get(fleetd_infra::ownerwords::RECORD_KEY).and_then(Value::as_str), home_dir);
    let withdrawn = oa_withdrawn_ids(&path);
    let Some(record) = oa_held_fold(
        &path,
        |rec: &mut OaRecordRows, lines| {
            for line in lines {
                let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&line) else { continue };
                let (Some(id), Some(text)) = (obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()), obj.get("text").and_then(Value::as_str)) else { continue };
                if rec.ids.insert(id.to_string()) { rec.rows.push((id.to_string(), oa_index_seen(text))); }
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
        for (id, words) in &rows.rows {
            if withdrawn.as_ref().as_ref().is_some_and(|w| w.contains(id)) { continue; }
            n += 1;
            for w in words { *df.entry(w.clone()).or_default() += 1; }
        }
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

struct OaCandidate { where_str: String, text: String, card: bool, words: BTreeSet<String> }

/// `owneraskprompt.card_asks(cards, seat)` in `sorted(cards.items())` order (`Map` iterates sorted).
fn oa_card_asks(cards: &Map<String, Value>, seat: &str) -> Vec<OaCandidate> {
    let mut out = Vec::new();
    for (rid, row) in cards {
        let Some(obj) = row.as_object() else { continue };
        if obj.get("filed_by").and_then(Value::as_str) == Some("owner")
            || obj.get("status").and_then(Value::as_str) != Some("open")
            || !oa_recipient_matches(seat, obj.get("asker"))
        {
            continue;
        }
        let (title, context) = (oa_str_or_empty(obj.get("title")), oa_str_or_empty(obj.get("context")));
        out.push(OaCandidate { where_str: format!("decide:{rid}"), text: title.clone(), card: true, words: oa_prompt_words(&format!("{title} {context}")) });
    }
    out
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

/// `owneraskprompt.read_cards`: `{id: latest card}` over `<global>/owner-decisions.jsonl` (fleetd-chat `DECISIONS_LEDGER`).
fn oa_cards(global_dir: &Path) -> Arc<Option<Map<String, Value>>> {
    let path = global_dir.join("owner-decisions.jsonl");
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
    let cards_held = oa_cards(state_root);
    let no_cards = Map::new();
    let cards: &Map<String, Value> = cards_held.as_ref().as_ref().unwrap_or(&no_cards);
    let root = ownerask_project_root(state_root, seat, cwd, home_dir).ok()?;
    let sites = root.as_ref().and_then(|r| ownerask_sites_now(settings, r, false)).unwrap_or_default();
    let stale_days = fleetd_infra::json::py_float(oa_setting(settings, "owner_asks.stale_days").as_ref())?;
    let due_h = fleetd_infra::json::py_float(oa_setting(settings, "owner_asks.update_due_h").as_ref()).unwrap_or(24.0);
    let (stale, stale_meta) = oa_stale(cards, &sites, seat, at, stale_days, due_h);
    let mut candidates = oa_card_asks(cards, seat);
    candidates.extend(sites.iter().filter(|s| s.cited.is_empty()).map(|s| OaCandidate {
        where_str: s.where_str.clone(), text: s.text.clone(), card: false, words: s.words.clone(),
    }));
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
                ask_meta.push(serde_json::json!({ "where": cand.where_str, "text": cand.text, "card": cand.card, "idf": idf_map }));
            }
        }
    }
    let min_shared = oa_py_int(&oa_setting(settings, "owner_asks.match_min_shared")?)?;
    let mut doc = Map::from_iter([
        ("v".into(), Value::from(1)), ("seat".into(), Value::String(seat.to_string())), ("at".into(), Value::from(at)),
        ("ledger".into(), ledger), ("stale".into(), Value::from(stale)), ("min_shared".into(), Value::from(min_shared)),
        ("asks".into(), Value::Array(asks)),
    ]);
    // gen3 `published` emits `ask_meta` unconditionally (parallel to `asks`, empty asks included).
    doc.insert("ask_meta".into(), Value::Array(ask_meta));
    if let Some(meta) = stale_meta { doc.insert("stale_meta".into(), meta); }
    Some(Value::Object(doc))
}

// ---------------------------------------------------------------------------
// The reader: `ownerask.prompt_lines` (gen3 `owneraskprompt.py` + `r1_facts.rs`)
// ---------------------------------------------------------------------------

const PUBLISHED_CAP: usize = 1 << 20;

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

/// Render `owneraskprompt._prompt_lines`'s possible-answer line from `ask_meta` (gen3 `r1_facts.rs:ownerask_render_matches`).
fn oa_render_matches(ask_meta: &[Value], said: &BTreeSet<String>, min_shared: i64) -> Option<String> {
    struct Hit<'a> { score: f64, where_str: &'a str, text: &'a str, card: bool, shared: Vec<String> }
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
                card: obj.get("card").is_some_and(truthy), shared: shared.into_iter().map(|(w, _)| w).collect(),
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
    let how = if hits.iter().any(|h| h.card) {
        "for a card: fleet decide comment <id> with his words, or withdraw it --because \"ruled in his words\", then update every line citing it; for a doc line: rewrite it to his answer"
    } else {
        "rewrite the line to his answer; a question still open goes on a card (fleet decide file) cited in the line as decide:<id>"
    };
    Some(format!("[fleet owner] his words may answer an open owner question: {places}. If they do, record it this turn: {how}."))
}

/// `ownerask.prompt_lines`: renders stale cites and proven owner-prompt matches natively (no `not_moved:ownerask.*`).
pub(crate) fn prompt_lines(ctx: &crate::facts::LiveFactContext) -> Result<Value, String> {
    if !oa_setting(&ctx.settings, "owner_asks.enabled").is_none_or(|v| truthy(&v)) || ctx.payload.get("agent_id").is_some_and(truthy) {
        return Ok(empty_lines());
    }
    let Some(seat) = crate::facts::seat::chat_name(&ctx.environ).filter(|s| !s.is_empty()) else { return Ok(empty_lines()) };
    let (cwd, home, mut fresh) = (ctx.payload.get("cwd").and_then(Value::as_str), ctx.environ.get("HOME").map(String::as_str), false);
    let mut doc = match current_publication(ctx, &seat) {
        Ok(doc) => doc,
        Err(_) => {
            fresh = true;
            let Some(doc) = build_ownerask_doc(&ctx.global_dir, &ctx.settings, &seat, ctx.now_epoch, cwd, home) else { return Ok(empty_lines()) };
            doc
        }
    };
    let mut refresh = |doc: &mut Value| {
        if !fresh {
            fresh = true;
            if let Some(rebuilt) = build_ownerask_doc(&ctx.global_dir, &ctx.settings, &seat, ctx.now_epoch, cwd, home) { *doc = rebuilt; }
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
    Ok(serde_json::json!({ "text": said.join("\n") }))
}

fn current_publication(ctx: &crate::facts::LiveFactContext, seat: &str) -> Result<Value, &'static str> {
    let raw = read_regular(&published_path(&ctx.global_dir, seat)).map_err(|_| "unpublished")?;
    if raw.len() > PUBLISHED_CAP { return Err("unpublished"); }
    let doc: Value = serde_json::from_slice(&raw).map_err(|_| "unpublished")?;
    if doc.get("v").and_then(Value::as_i64) != Some(1) || doc.get("seat").and_then(Value::as_str) != Some(seat) { return Err("unpublished"); }
    let at = doc.get("at").and_then(Value::as_f64).ok_or("unpublished")?;
    let max_age = oa_setting(&ctx.settings, "owner_asks.published_max_age_s").and_then(|v| v.as_f64()).unwrap_or(900.0);
    if !(0.0..=max_age).contains(&(ctx.now_epoch - at)) { return Err("publication_old"); }
    if doc.get("ledger").cloned().unwrap_or(Value::Null) != oa_ledger_stamp(&ctx.global_dir) { return Err("cards_moved"); }
    Ok(doc)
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

    /// Gen3 `443511d41831` oracle (`r1_facts.rs` `ownerask_render_matches`): at a rarity tie at the two-hit
    /// cutoff the compensated float sum keeps the card and the second doc in publication order, so the card's
    /// recording advice is not hidden.
    #[test]
    fn ownerask_equal_rarity_at_cutoff_keeps_card_in_publication_order() {
        let ask = |place: &str, card: bool, words: [(&str, f64); 3]| {
            let mut idf = Map::new();
            for (word, df_plus_one) in words {
                idf.insert(word.to_owned(), Value::from((4621.0 / df_plus_one).ln()));
            }
            let mut row = Map::new();
            row.insert("where".into(), Value::from(place));
            row.insert("text".into(), Value::from("Which work comes next?"));
            row.insert("card".into(), Value::from(card));
            row.insert("idf".into(), Value::Object(idf));
            Value::Object(row)
        };
        // At these ordinary document frequencies Python's float sum ties the card and the second doc.
        // The first doc has the highest score. At the two-hit cutoff the card wins the tie, so its
        // recording instructions must not disappear from the callback.
        let asks = [
            ask("decide:card", true, [("orchard", 1.0), ("harvest", 2.0), ("grain", 2.0)]),
            ask("repo/Plan.md:10", false, [("schedule", 1.0), ("backup", 1.0), ("queue", 1.0)]),
            ask("repo/Plan.md:20", false, [("orchard", 1.0), ("backup", 1.0), ("review", 4.0)]),
        ];
        let said: BTreeSet<String> = ["orchard", "harvest", "grain", "schedule", "backup", "queue", "review"]
            .into_iter().map(str::to_owned).collect();
        let line = oa_render_matches(&asks, &said, 2).expect("matching requests");
        assert!(line.contains("decide:card") && line.contains("fleet decide comment"), "{line}");
        assert!(line.contains("repo/Plan.md:10") && !line.contains("repo/Plan.md:20"), "{line}");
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
        assert!(took < Duration::from_secs(2), "must not hang waiting on grandchild: {took:?}");
    }
}

#[cfg(test)]
mod ledger_stream_tooth {
    //! The 12-07 memory tooth: this reader over a 64 MiB ledger whose answer is small holds at most a quarter of the file
    //! at once (the thread's heap high water, crate::teeth::PeakCounting); read whole, it held the file and more.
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
        let (got, held) = peak(|| oa_cards(&d));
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
}
