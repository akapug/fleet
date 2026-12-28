//! THE HELPERS A LIMIT ENDED, named to their parent once their wall is over. A seat's background helper that ends on its
//! account's usage limit stays ended after the account is changed or its week resets, and only its parent can bring it back
//! (SendMessage to its id). [`rule::resume_line`] names such helpers to a seat that itself stands at a refusal; a seat whose own
//! thread went on, or that stood at another row when the pass looked, was told nothing.
//!
//! ONE SOURCE: the parent's own transcript tail, where Claude Code queues each helper's ending ([`ended`], the reader the
//! resume line uses). ONE RECORD of what was said, `<global>/.state/helpers-told.json` (seat -> helper id -> when), which the pass,
//! the line typed after a limit dialog and the wall door's continue ([`for_continue`]) all read and write, so a helper is named
//! once for one ending. Fleet revives nothing itself.

use super::{cached_walled_notifs, error_text, own_note, real, rule, Pass, NOT_BOUND};
use crate::settings::Settings;
use fleetd_infra::fs::{replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::transcript;
use fleetd_seats::helperdoor;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const HELPERS_LINE: &str = "[fleet] These background helpers of yours ended on a usage limit that is over now, and are not running: {helpers}. SendMessage to each: go on from where you stopped, look at git status first. Never start one again: its context and files carry on.";
pub(super) const HELPER_REFUSAL_WORDS: &[&str] = &["weekly limit", "session limit", "5-hour limit"];
const RESUME_LOOKBACK_S: f64 = 21_600.0;
const RECORD: &str = "helpers-told.json";
const LOCK_WAIT: Duration = Duration::from_secs(5);
/// The most of a helper's filing (`agent-<id>.meta.json`) and of a transcript's first row that is read.
const FILING_MAX_BYTES: u64 = 1 << 20;

/// A helper whose latest ending is a usage limit's: its id, its description, when it ended, and the reset its page states.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Dead {
    pub id: String,
    pub name: Option<String>,
    pub at: f64,
    pub until: Option<f64>,
}

/// The helpers whose latest task notification in these transcripts is a failure on a limit refusal, oldest first, less those
/// `skip(id, at)` drops and those that run again or were started anew.
pub(super) fn ended(s: &Settings, now: f64, paths: &[PathBuf], skip: &dyn Fn(&str, f64) -> bool) -> Vec<Dead> {
    let number = |key: &str| s.number(key).unwrap_or_default().max(0.0);
    let words: Vec<String> = HELPER_REFUSAL_WORDS.iter().map(|w| (*w).to_owned()).collect();
    let (since, max) = (now - RESUME_LOOKBACK_S, number("autoswitch.resume_tail_bytes") as u64);
    let mut latest: BTreeMap<String, (bool, Dead)> = BTreeMap::new();
    let mut seen: BTreeSet<(u64, u64)> = BTreeSet::new();
    for path in paths {
        let Ok(meta) = std::fs::symlink_metadata(path) else { continue };
        if !meta.file_type().is_file() || !seen.insert((meta.dev(), meta.ino())) { continue; }
        for n in cached_walled_notifs(path, max, &words).unwrap_or_default() {
            if n.at >= since && latest.get(&n.id).is_none_or(|(_, prior)| n.at >= prior.at) {
                latest.insert(n.id.clone(), (n.walled, Dead { id: n.id, name: n.name, at: n.at, until: n.until }));
            }
        }
    }
    let mut out: Vec<Dead> = latest.into_values().filter(|(walled, d)| *walled && !skip(&d.id, d.at)).map(|(_, d)| d).collect();
    let dirs: BTreeSet<PathBuf> = paths.iter().map(|p| transcript::plain_name(p).with_extension("").join("subagents")).filter(|d| d.is_dir()).collect();
    out.retain(|d| !dirs.iter().any(|dir| runs_again(dir, d, number("autoswitch.refusal_tail_bytes") as u64)));
    if let Some(first) = out.iter().map(|d| d.at).reduce(f64::min) {
        let anew: Vec<(String, f64)> = dirs.iter().flat_map(|dir| started_since(dir, first)).collect();
        out.retain(|d| !anew.iter().any(|(name, at)| *at > d.at && d.name.as_ref() == Some(name)));
    }
    out.sort_by(|a, b| a.at.total_cmp(&b.at));
    out
}

fn stamp(row: &Value) -> Option<f64> {
    row["timestamp"].as_str().and_then(UtcTimestamp::parse_iso_utc).map(|t| t.as_unix_f64())
}

fn written_since(meta: &std::fs::Metadata, at: f64) -> bool {
    meta.mtime() as f64 + meta.mtime_nsec() as f64 / 1e9 > at
}

const RUNS_AGAIN_CACHE_MAX: usize = 256;
type RunsAgainEntry = (fleetd_infra::filecache::FileStamp, Option<(bool, Option<f64>)>);

fn runs_again_cache() -> &'static std::sync::Mutex<BTreeMap<(PathBuf, u64), RunsAgainEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<BTreeMap<(PathBuf, u64), RunsAgainEntry>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

/// Whether the helper's own transcript went on after it ended: its newest message is later and is no API error.
fn runs_again(dir: &Path, dead: &Dead, max: u64) -> bool {
    if dead.id.contains(['/', '\\', '\0']) { return false; }
    let Some((path, meta)) = transcript::in_folder(dir, &format!("agent-{}", dead.id)) else { return false };
    if !meta.file_type().is_file() || !written_since(&meta, dead.at) { return false; }
    let (file_stamp, settled) = fleetd_infra::filecache::meta_stamp(&meta);
    let key = (path.clone(), max);
    if settled {
        if let Ok(held) = runs_again_cache().lock() {
            if let Some((cached_stamp, last)) = held.get(&key) {
                if *cached_stamp == file_stamp {
                    return last.is_some_and(|(is_err, at)| !is_err && at.is_some_and(|t| t > dead.at));
                }
            }
        }
    }
    let Ok((rows, _, _)) = Pass::tail_rows(&path, max, "\"message\"", None) else { return false };
    let last = rows
        .iter()
        .rev()
        .find(|r| matches!(r["type"].as_str(), Some("assistant" | "user")) && !own_note(r))
        .map(|r| (r["isApiErrorMessage"] == true, stamp(r)));
    if settled && fleetd_infra::filecache::settled_file(&path).is_some_and(|(after, ok)| ok && after == file_stamp) {
        if let Ok(mut held) = runs_again_cache().lock() {
            if held.len() >= RUNS_AGAIN_CACHE_MAX && !held.contains_key(&key) {
                held.clear();
            }
            held.insert(key, (file_stamp, last));
        }
    }
    last.is_some_and(|(is_err, at)| !is_err && at.is_some_and(|t| t > dead.at))
}

const FIRST_LINE_INITIAL_BYTES: u64 = 8 * 1024;
const FIRST_STAMP_CACHE_MAX: usize = 512;
type FirstStampEntry = (fleetd_infra::filecache::FileStamp, Option<f64>);

fn first_stamp_cache() -> &'static std::sync::Mutex<BTreeMap<PathBuf, FirstStampEntry>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<BTreeMap<PathBuf, FirstStampEntry>>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "planner.autoswitch.first_stamp",
                "autoswitch/helpers.rs:FIRST_STAMP_CACHE",
                "stat-keyed helper transcript first-line timestamp cache",
            )
            .bound(FIRST_STAMP_CACHE_MAX);
            Some(vec![r.read(first_stamp_cache(), |r, c| {
                let bytes: usize = c.keys().map(|p| p.as_os_str().len() + 96).sum();
                r.entries(c.len()).bytes(bytes as u64)
            })])
        });
        std::sync::Mutex::new(BTreeMap::new())
    })
}

fn first_line_stamp(tpath: &Path, tmeta: &std::fs::Metadata) -> Option<f64> {
    if !tmeta.file_type().is_file() {
        return None;
    }
    let (file_stamp, settled) = fleetd_infra::filecache::meta_stamp(tmeta);
    if settled {
        if let Ok(held) = first_stamp_cache().lock() {
            if let Some((cached_stamp, at)) = held.get(tpath) {
                if *cached_stamp == file_stamp {
                    return *at;
                }
            }
        }
    }
    let mut bytes = transcript::head(tpath, FIRST_LINE_INITIAL_BYTES).ok()?;
    if bytes.len() as u64 >= FIRST_LINE_INITIAL_BYTES && !bytes.contains(&b'\n') {
        bytes = transcript::head(tpath, FILING_MAX_BYTES).ok()?;
    }
    let row = bytes.split(|&b| b == b'\n').next().unwrap_or(&bytes);
    let at = serde_json::from_slice::<Value>(row).ok().as_ref().and_then(stamp);
    if settled && fleetd_infra::filecache::settled_file(tpath).is_some_and(|(after, ok)| ok && after == file_stamp) {
        if let Ok(mut held) = first_stamp_cache().lock() {
            if held.len() >= FIRST_STAMP_CACHE_MAX && !held.contains_key(tpath) {
                held.clear();
            }
            held.insert(tpath.to_path_buf(), (file_stamp, at));
        }
    }
    at
}

/// The helpers in `dir` whose first row is later than `since`: (description, when). Only filings written since then are opened.
fn started_since(dir: &Path, since: f64) -> Vec<(String, f64)> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".meta.json") else { continue };
        if !entry.metadata().is_ok_and(|m| m.is_file() && written_since(&m, since)) { continue; }
        let Ok(bytes) = fleetd_infra::filecache::read_bounded(&entry.path(), FILING_MAX_BYTES) else { continue }; // fail-open-allow: an unread filing proves no replacement, so the dead helper stays named
        let Some(description) = serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v["description"].as_str().map(str::to_owned)) else { continue }; // fail-open-allow: as above, no description proves no replacement
        let Some((tpath, tmeta)) = transcript::in_folder(dir, stem) else { continue };
        if let Some(at) = first_line_stamp(&tpath, &tmeta).filter(|at| *at > since) {
            out.push((description, at));
        }
    }
    out
}

fn record_path(root: &Path) -> PathBuf {
    super::state_dir(root).join(RECORD)
}

/// What was said, by seat. Err when it does not read: nothing is said then, so nothing is said twice.
fn told(root: &Path) -> Result<Map<String, Value>, String> {
    match fleetd_infra::filecache::read_bounded(&record_path(root), FILING_MAX_BYTES) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v.as_object().cloned()).ok_or_else(|| format!("{RECORD} does not read")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("{RECORD} does not read ({e})")),
    }
}

/// Record that `seat` was told of `ids` at `at`, or (None) that it was not after all. Entries past the look-back go.
// writes: fleet's own
pub(super) fn record(root: &Path, _s: &Settings, seat: &str, ids: &[String], at: Option<f64>, now: f64) -> Result<(), String> {
    let path = record_path(root);
    fleetd_infra::fs::create_private_dirs(&super::state_dir(root)).map_err(|e| e.to_string())?;
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    let _held = LockGuard::exclusive_until(&lock, Instant::now() + LOCK_WAIT, Duration::from_millis(20)).map_err(|e| format!("its lock was not taken: {e}"))?;
    let mut doc = told(root)?;
    let since = now - RESUME_LOOKBACK_S;
    for row in doc.values_mut().filter_map(Value::as_object_mut) { row.retain(|_, at| at.as_f64().is_some_and(|at| at >= since)); }
    let mut row = doc.remove(seat).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    for id in ids {
        match at { Some(at) => { row.insert(id.clone(), json!(at)); } None => { row.remove(id); } }
    }
    doc.insert(seat.to_owned(), Value::Object(row));
    doc.retain(|_, row| row.as_object().is_some_and(|r| !r.is_empty()));
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
    replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}

/// The helpers of `session`, run from `home`, that ended on a wall now over and were not named yet. A wall is over once the
/// fleet home moved off the account that refused (an ending up to `autoswitch.refusal_window_s` after the move is the old
/// account's, as the resume line reads it), or once the reset its own page states has passed. `old`: the home it moved off.
fn owed(p: &Pass, told: &Map<String, Value>, seat: &str, session: &str, home: &Path, old: Option<&Path>) -> Vec<Dead> {
    let alias = p.alias();
    let on_fleet = alias.as_ref().is_some_and(|a| home == a || (real(home).is_some() && real(home) == p.alias_target()));
    let moved = alias.filter(|_| on_fleet).and_then(|a| a.symlink_metadata().ok()).map(|m| m.mtime() as f64);
    let mut paths: Vec<PathBuf> = [old.filter(|_| on_fleet).map(Path::to_path_buf), Some(real(home).unwrap_or_else(|| home.to_path_buf()))]
        .into_iter().flatten().flat_map(|h| Pass::session_files(&h, session, false)).collect();
    paths.dedup();
    let said = |id: &str, at: f64| told.get(seat).and_then(|r| r.get(id)).and_then(Value::as_f64).is_some_and(|told| told >= at);
    let grace = p.num("autoswitch.refusal_window_s");
    let mut dead = ended(&p.s, p.now, &paths, &said);
    dead.retain(|d| moved.is_some_and(|m| m <= p.now && d.at < m + grace) || d.until.is_some_and(|until| until <= p.now));
    dead
}

/// [`HELPERS_LINE`] with `{helpers}` as each helper's id and description, on one line.
fn sentence(_s: &Settings, dead: &[Dead]) -> Option<String> {
    let named: Vec<String> = dead.iter().map(|d| d.name.as_ref().map_or_else(|| d.id.clone(), |n| format!("{} (\"{n}\")", d.id))).collect();
    let line = HELPERS_LINE.replace("{helpers}", &named.join(", ")).split_whitespace().collect::<Vec<_>>().join(" ");
    (!line.is_empty()).then_some(line)
}

fn ids(dead: &[Dead]) -> Vec<String> {
    dead.iter().map(|d| d.id.clone()).collect()
}

/// The pass's own step, run only once it read room on the fleet home's account: each running Claude seat with such helpers
/// gets one keyed row. A seat that stands at a refusal itself, owes a limit dialog's line, is held, or is the wall door's to
/// resume is left to that line, which names them; a later pass names what that line did not.
pub(super) fn tell(p: &Pass, old: Option<&Path>) -> Vec<String> {
    if HELPERS_LINE.trim().is_empty() { return vec![]; }
    let procs = match p.pass_census() {
        Ok(procs) => procs,
        Err(e) if e == NOT_BOUND => return vec![],
        Err(e) => return vec![format!("helpers a limit ended UNKNOWN (the census is {e})")],
    };
    let told = match told(&p.root) { Ok(told) => told, Err(e) => return vec![format!("helpers a limit ended: {e}; nobody is told")] };
    let door = fleetd_seats::walldoor::Door::new(&p.root);
    let (mut lines, mut looked) = (Vec::new(), BTreeSet::new());
    for proc in procs.iter().filter(|c| c.claude && !c.child) {
        let (Some(seat), Some(session), Some(home)) = (&proc.seat, proc.session.as_ref().filter(|s| !s.is_empty()), &proc.home) else { continue };
        if !looked.insert((seat, session)) { continue; }
        let home = Path::new(home);
        let dead = owed(p, &told, seat, session, home, old);
        let (Some(text), false) = (sentence(&p.s, &dead), dead.is_empty()) else { continue };
        let n = dead.len();
        if stands_at_a_limit(p, home, session) || !p.get("dialog_pending")[seat].is_null() || door.wall_end_of(seat).is_some() {
            lines.push(format!("helpers {seat}: {n} ended on a limit; the line that continues it names them"));
            continue;
        }
        match p.seams.held(seat) {
            Ok(None) => {}
            Ok(Some(why)) => { lines.push(format!("helpers {seat}: {n} ended on a limit; it is held ({why}), so it is told after")); continue; }
            Err(e) => { lines.push(format!("helpers {seat}: {n} ended on a limit; its hold did not read ({e}), so it is not told yet")); continue; }
        }
        let ids = ids(&dead);
        if p.dry {
            lines.push(format!("helpers {seat}: WOULD tell it: {text}"));
            continue;
        }
        // Recorded first: a row that posts under a record that did not write would be said again on every pass.
        if let Err(e) = record(&p.root, &p.s, seat, &ids, Some(p.now), p.now) {
            lines.push(format!("helpers {seat}: {n} ended on a limit; not told ({e})"));
            continue;
        }
        let episode = dead.iter().map(|d| format!("{}@{}", d.id, d.at)).collect::<Vec<_>>().join(",");
        let key = format!("autoswitch/helpers/{seat}/{}", &fleetd_infra::crypto::sha256_hex(episode.as_bytes())[..16]);
        lines.push(match p.seams.say(&p.s.text("autoswitch.chat_room"), &text, Some(seat), Some(&key)) {
            Ok(()) => format!("helpers {seat}: told of {n} that ended on a limit and are not running ({})", ids.join(", ")),
            Err(e) => {
                let undone = record(&p.root, &p.s, seat, &ids, None, p.now).map_or_else(|why| format!("; that it was not told did not write ({why})"), |()| String::new());
                format!("helpers {seat}: {n} ended on a limit; the row did not post ({e}){undone}")
            }
        });
    }
    lines
}

/// The helpers of `session`, whose account question is about to be answered with a copy: those that run
/// ([`helperdoor::living`], by Claude Code's own files: the copy ends their process) and those a usage limit ended and nobody brought back ([`ended`]; Claude Code's own file calls such a one
/// finished, so the first reader passes it over). Written down before the first key, as the copy takes few of them along
/// ([`helperdoor::bring`]). None when the session never had one. A helper silent for [`RESUME_LOOKBACK_S`] is no running one.
pub(super) fn before_copy(p: &Pass, rec: &Value, session: &str, lines: &mut Vec<String>) -> Option<Value> {
    let rec = rec.as_object()?;
    let since = rec.get("started_at").and_then(Value::as_f64).unwrap_or(0.0).max(p.now - RESUME_LOOKBACK_S);
    let dirs = helperdoor::folders(rec, session, since).filter(|dirs| dirs[0].is_dir())?;
    let ck = crate::census::Knobs::of(&p.s);
    let stop = helperdoor::StopSettings {
        stop_statuses: ck.stop_statuses,
        waiting_marker: ck.waiting_marker,
        interrupt_marker: ck.interrupt_marker,
        notify_window_bytes: ck.notify_window_bytes,
        tail_bytes: ck.tail_bytes,
        count_budget_s: ck.count_budget_s,
        live_max_age_s: ck.live_max_age_s,
    };
    let found = helperdoor::living_brief_with(&dirs, since, None, &stop);
    if let Some(why) = found.unknown() { lines.push(format!("helpers of session {session} before its copy: {why}")); }
    let home = Path::new(rec.get("config_home").and_then(Value::as_str).unwrap_or_default());
    let paths = Pass::session_files(&real(home).unwrap_or_else(|| home.to_path_buf()), session, false);
    let mut ran: Vec<Value> = found.helpers.iter().map(|h| json!({"id": h.id, "what": h.what, "lane": h.lane})).collect();
    for d in ended(&p.s, p.now, &paths, &|_, _| false) {
        if ran.iter().any(|h| h["id"] == d.id.as_str()) { continue; }
        ran.push(json!({"id": d.id, "what": d.name, "lane": helperdoor::named_brief(&dirs, &d.id).and_then(|h| h.lane)}));
    }
    Some(json!(ran))
}

/// How long after the answer Claude Code's own copy of the helpers is waited for: what it still copies then, it does not copy.
const COPY_ENDS_S: f64 = 60.0;

/// THE HELPERS FOLLOW THE COPY: once the copied session stands on `now_on`, the helper files it lacks are brought beside it, and the
/// seat is told once who ran before. `row` is the answered question's, `helpers` in it what [`before_copy`] wrote. False while it is
/// too early, or the row did not post: a later pass does the rest.
pub(super) fn follow_copy(p: &Pass, seat: &str, rec: &Value, now_on: &str, row: &Value, lines: &mut Vec<String>) -> bool {
    let (Some(rec), Some(old)) = (rec.as_object(), row["binding"]["session"].as_str().filter(|old| *old != now_on)) else { return false };
    let (Some(from), Some(to)) = (helperdoor::helpers_dir(rec, old), helperdoor::helpers_dir(rec, now_on)) else { return false };
    // Two writers of one name would spoil Claude Code's own copy, so it goes first.
    let early = row["at"].as_f64().is_none_or(|at| p.now - at < COPY_ENDS_S);
    if early && !helperdoor::copy_ended(&from, &to) { return false; }
    if p.dry {
        lines.push(format!("helpers {seat}: WOULD bring what its copied session lacks and tell it who ran before the copy"));
        return false;
    }
    let copied_from_it = to.parent().map(|session| session.with_extension("jsonl")).ok_or_else(|| "it has no transcript".to_owned())
        .and_then(|transcript| super::account_question::provenance(&transcript))
        .map(|rows| rows.iter().filter(|r| r["type"] == "derived-from").filter_map(|r| r["sessions"].as_array()).flatten().any(|s| s["id"] == old));
    if early && copied_from_it != Ok(true) { return false; }
    let brought = match copied_from_it {
        Ok(true) => helperdoor::bring(&from, &to).map_err(|e| e.to_string()),
        Ok(false) => Err("its transcript does not say it was copied from the session that was asked".to_owned()),
        Err(why) => Err(format!("its transcript did not read ({why})")),
    };
    match &brought {
        Ok(b) => {
            let left = if b.left.is_empty() { String::new() } else { format!("; not brought: {}", b.left.join(", ")) };
            lines.push(format!("helpers {seat}: {} file(s), {} bytes, brought beside its copied session{left}", b.files.len(), b.bytes));
        }
        Err(why) => lines.push(format!("helpers {seat}: nothing was brought beside its session: {why}")),
    }
    let ran: Vec<&Value> = row["helpers"].as_array().into_iter().flatten().collect();
    if ran.is_empty() { return true; }
    let say = |h: &&Value| {
        let about: Vec<String> = [h["what"].as_str().map(|w| format!("\"{w}\"")), h["lane"].as_str().map(|l| format!("branch {l}"))].into_iter().flatten().collect();
        let id = h["id"].as_str().unwrap_or_default();
        if about.is_empty() { id.to_owned() } else { format!("{id} ({})", about.join(", ")) }
    };
    let (stand, lost): (Vec<&Value>, Vec<&Value>) = ran.iter().partition(|h| h["id"].as_str().is_some_and(|id| helperdoor::continues_in(&to, id)));
    let mut text = format!("[fleet] Your session was copied to another account. These {} helper(s) of yours ran before the copy, or had ended on a usage limit.", ran.len());
    if !stand.is_empty() {
        text.push_str(&format!(" Resume each that does not run now, by SendMessage to its id, its context is there; it looks at git status first: {}.", stand.iter().map(say).collect::<Vec<_>>().join(", ")));
    }
    if !lost.is_empty() {
        text.push_str(&format!(" The transcript of these did not come along, so if SendMessage is refused, start each anew on its branch: {}.", lost.iter().map(say).collect::<Vec<_>>().join(", ")));
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match p.seams.say(&p.s.text("autoswitch.chat_room"), &text, Some(seat), Some(&format!("autoswitch/helpers-copy/{seat}/{now_on}"))) {
        Ok(()) => {
            let ids: Vec<String> = ran.iter().filter_map(|h| h["id"].as_str().map(str::to_owned)).collect();
            lines.push(format!("helpers {seat}: told of {} that ran before the copy ({})", ids.len(), ids.join(", ")));
            // Named here, a limit's own line does not name them again.
            if let Err(e) = record(&p.root, &p.s, seat, &ids, Some(p.now), p.now) { lines.push(format!("helpers {seat}: that it was told did not record ({e})")); }
            true
        }
        Err(e) => { lines.push(format!("helpers {seat}: who ran before the copy is not told yet: the row did not post ({e})")); false }
    }
}

/// The last message of the seat's own thread is a usage limit's refusal: its turn is owed a continue.
fn stands_at_a_limit(p: &Pass, home: &Path, session: &str) -> bool {
    let words: Vec<String> = HELPER_REFUSAL_WORDS.iter().map(|w| (*w).to_owned()).collect();
    p.last_word(&real(home).unwrap_or_else(|| home.to_path_buf()), session).is_some_and(|(last, _)| last["type"] == "assistant" && last["isApiErrorMessage"] == true
        && rule::is_refusal(&words, &error_text(&last), last["error"].as_str(), last["apiErrorStatus"].as_i64()))
}

/// The doors of a read of the pass's own files: it types to nobody, and says so to whoever asks.
struct ReadsOnly;
impl super::Seams for ReadsOnly {
    fn held(&self, seat: &str) -> Result<Option<String>, String> {
        Ok(Some(format!("this read names {seat}'s helpers and types nothing")))
    }
}

/// The names for the one line duty 2 types when a seat's wall is over ([`fleetd_seats::SeatsDuty::bind_helpers`]).
pub fn for_continue(root: &Path) -> fleetd_seats::duty::HelpersFn {
    let root = root.to_path_buf();
    std::sync::Arc::new(move |seat, record_of| {
        let word = |key: &str| record_of.get(key).and_then(Value::as_str).filter(|v| !v.is_empty());
        let (session, home) = (word("session")?, word("config_home")?);
        let s = Settings::load(&root).ok()?;
        let now = UtcTimestamp::now()?.as_unix_f64();
        let p = Pass::new(&root, s, &ReadsOnly, now, true);
        let old = p.get("fleet_target").as_str().map(PathBuf::from);
        let dead = owed(&p, &told(&root).ok()?, seat, session, Path::new(home), old.as_deref());
        if dead.is_empty() { return None; }
        let words = sentence(&p.s, &dead)?;
        let (root, s, seat, ids) = (root.clone(), p.s, seat.to_owned(), ids(&dead));
        Some(fleetd_seats::duty::HelpersOwed { words, told: Box::new(move || { let _ = record(&root, &s, &seat, &ids, Some(now), now); }) })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: stuck: uncached read_json and runs_again re-read settled autoswitch docs and dead helper transcripts every pass
    #[test]
    fn runs_again_and_read_json_cache_settled_files() {
        let dir = std::env::temp_dir().join(format!("g5-asw-helpers-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dead = Dead { id: "h1".into(), name: None, at: 100.0, until: None };
        let doc_path = dir.join("usage.json");
        std::fs::write(&doc_path, json!({"ok": true, "pad": "u".repeat(32_000)}).to_string()).unwrap();
        let body: String = (0..64)
            .map(|i| {
                format!(
                    "{}\n",
                    json!({"type": "assistant", "isSidechain": true, "timestamp": "2026-12-24T00:00:00Z", "message": {"content": format!("{i}:{}", "x".repeat(900))}})
                )
            })
            .collect();
        std::fs::write(dir.join("agent-h1.jsonl"), body).unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));
        assert_eq!(super::super::read_json(&doc_path, 1 << 20).unwrap()["ok"], true);
        assert!(runs_again(&dir, &dead, 1 << 20));
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..20 {
            assert_eq!(super::super::read_json(&doc_path, 1 << 20).unwrap()["ok"], true);
        }
        for _ in 0..10 {
            assert!(runs_again(&dir, &dead, 1 << 20));
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
        assert!(delta < 4096, "warm read_json + runs_again on settled files must hit cache (< 4 KiB), read {delta} B");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: stuck: autoswitch started_since reads 1 MiB per helper transcript to parse line 1 and re-reads uncached every pass (0.24-0.30 MB/s in autoswitch-pass)
    #[test]
    fn started_since_reads_progressive_first_line_and_caches_settled_helpers() {
        let dir = std::env::temp_dir().join(format!(
            "g5-asw-started-since-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pad = "p".repeat(4000);
        let mut body = String::with_capacity(600_000);
        body.push_str(&json!({"type": "user", "timestamp": "2026-12-24T12:00:00Z", "message": {"content": "brief"}}).to_string());
        body.push('\n');
        for _ in 0..140 {
            body.push_str(&json!({"type": "progress", "pad": pad}).to_string());
            body.push('\n');
        }
        for i in 0..12 {
            std::fs::write(dir.join(format!("agent-h{i:02}.meta.json")), json!({"description": format!("desc {i}")}).to_string()).unwrap();
            std::fs::write(dir.join(format!("agent-h{i:02}.jsonl")), &body).unwrap();
        }
        let since = fleetd_infra::time::UtcTimestamp::parse_iso_utc("2026-12-24T11:00:00Z").unwrap().as_unix_f64();
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(10));

        // Cold pass: progressive 8 KiB head read must avoid reading 12 x 580 KiB (~7 MiB).
        let mark_cold = fleetd_infra::proc::thread_read_mark();
        let found = started_since(&dir, since);
        let cold_delta = fleetd_infra::proc::thread_read_delta(mark_cold).expect("/proc/thread-self/io rchar");
        assert_eq!(found.len(), 12);
        assert!(cold_delta < 512 * 1024, "cold started_since over 12 x 580 KiB helpers must read only first line (< 512 KiB, got {cold_delta} B)");

        // Warm repeat passes over settled helpers must hit cache (< 16 KiB across 5 calls).
        let mark_warm = fleetd_infra::proc::thread_read_mark();
        for _ in 0..5 {
            assert_eq!(started_since(&dir, since).len(), 12);
        }
        let warm_delta = fleetd_infra::proc::thread_read_delta(mark_warm).expect("/proc/thread-self/io rchar");
        assert!(warm_delta < 16 * 1024, "5 warm started_since calls over 12 settled helpers must hit cache (< 16 KiB, got {warm_delta} B)");

        // Long first line (> 8 KiB) must still expand and parse cleanly.
        let long_first = format!(
            "{}\n",
            json!({"type": "user", "timestamp": "2026-12-24T12:05:00Z", "message": {"content": "L".repeat(12_000)}})
        );
        std::fs::write(dir.join("agent-long01.meta.json"), json!({"description": "long brief"}).to_string()).unwrap();
        std::fs::write(dir.join("agent-long01.jsonl"), long_first).unwrap();
        let after = started_since(&dir, since);
        assert!(after.iter().any(|(d, _)| d == "long brief"), "long first line (> 8 KiB) must expand and parse: {after:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
