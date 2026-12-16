//! Gen5 main's own steps, each read for land evidence (task/13713, the example-project timer).
//!
//! A declared native trunk-source change gives us a pinned tip. The explicitly adopted predecessor
//! cache is updated first, for every tip, without another network read. Its acknowledged cursor and
//! the one room summary are separate: settle, classify, save pending, post by key, then acknowledge.
//! Only a complete destination-bound scripts/land RESULT can prove LANDED. No RESULT is UNKNOWN.
//! Scoped queue files, retained results and break-glass grants are outside the driver-log-only port.

mod handoff;

use super::{Conf, Held, Where, SOURCE};
use crate::land::ports::RoomPost;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::{epoch_ts, Zone};
use handoff::{sweep_key, Git, Handoff};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::secs;
use fleetd_bones::Mounter;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub const MAIN_STEPS: &str = "timer:kernel:sub:main-steps";
const ROOM: &str = "fleet-rebuild";

/// Each `main_watch.*` setting's shipped default (fleetd-store shipped_fleet.json), read by `Conf::read`.
pub mod defaults {
    pub const ENABLED: bool = true;
    /// scripts/land's own default queue (LAND_QUEUE_DIR: `${XDG_STATE_HOME:-~/.local/state}/gen5-land`).
    pub const LAND_QUEUES: &[&str] = &["~/.local/state/gen5-land"];
    /// Shipped default: empty; an estate subscribes specific seats to path globs in `main_watch.seat_paths`.
    pub const SEAT_PATHS: &[&str] = &[];
    pub const SETTLE_S: f64 = 60.0;
    pub const RETRY_S: f64 = 300.0;
    pub const MAX_STEPS: f64 = 500.0;
    pub const MAX_DETAILS: f64 = 12.0;
    pub const LOG_SLACK_S: f64 = 3600.0;
    pub const LOG_FILE_BYTES: f64 = 67_108_864.0;
    pub const LOG_SCAN_BYTES: f64 = 268_435_456.0;
}
/// A driver transcript's header: at most this many `land: ` note lines before its `land: driver N for DEST` line.
const HEADER_LINES: usize = 16;
const HEADER_LINE_BYTES: u64 = 4096;
/// Bounds on one queue's log directory: entries listed, transcripts read.
const LOG_DIR_ENTRIES: usize = 1 << 16;
const LOG_SCAN_ENTRIES: usize = 4096;
/// The body a seat is told: the lead line and the sweep's JSON, cut to this many bytes.
const BODY_BYTES: usize = 8192;
const MAX_PATHS: usize = 8;
const MAX_TEXT_CHARS: usize = 160;

/// One main step: the commit, main's parent, and the other parents it merged (one for a land's --no-ff merge).
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub commit: String,
    pub main: String,
    pub merged: Vec<String>,
}

fn bound(conf: &Conf) -> Duration {
    Duration::from_secs(conf.git_timeout_s.clamp(1, 300))
}

fn git(repo: &Path, args: &[&str], conf: &Conf) -> crate::land::git::Ran {
    Git::new(bound(conf), None).evidence(repo, args)
}

fn is_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Main's own steps from `cursor` to `tip`, oldest first (the example-project script's `Cache.mainline`): main's parent is the first
/// parent that holds the cursor, except that a merge whose other parent IS the cursor merged main into another branch, so
/// main's parent is the cursor and the branch is the step's merged material.
pub fn mainline(repo: &Path, cursor: &str, tip: &str, max_steps: usize, conf: &Conf) -> Result<Vec<Step>, String> {
    let max_ancestry = max_steps.saturating_mul(20);
    let count = format!("--max-count={}", max_ancestry + 1);
    let not = format!("^{cursor}");
    let got = git(repo, &["rev-list", "--ancestry-path", "--parents", &count, tip, &not], conf);
    if !got.ok() {
        return Err(format!("git rev-list {}..{} failed: {}", &cursor[..12.min(cursor.len())], &tip[..12.min(tip.len())], got.said(200)));
    }
    let rows: Vec<Vec<String>> = got.out.lines().map(|l| l.split_whitespace().map(str::to_owned).collect()).filter(|r: &Vec<String>| !r.is_empty()).collect();
    if rows.len() > max_ancestry {
        return Err(format!("more than {max_ancestry} commits descend from the cursor; main_watch.max_steps bounds a sweep"));
    }
    let held: BTreeMap<&str, &[String]> = rows.iter().map(|r| (r[0].as_str(), &r[1..])).collect();
    let mut steps = Vec::new();
    let mut commit = tip.to_owned();
    while commit != cursor {
        let parents: &[String] = held.get(commit.as_str()).copied().unwrap_or(&[]);
        let main = if parents.iter().skip(1).any(|p| p == cursor) && parents.first().map(String::as_str) != Some(cursor) {
            Some(cursor.to_owned())
        } else {
            parents.iter().find(|p| p.as_str() == cursor || held.contains_key(p.as_str())).cloned()
        };
        let Some(main) = main else {
            return Err("first-parent history loss or a non-fast-forward; the cursor stays".into());
        };
        if steps.len() == max_steps {
            return Err(format!("more than {max_steps} unseen main steps (main_watch.max_steps)"));
        }
        steps.push(Step { commit: commit.clone(), main: main.clone(), merged: parents.iter().filter(|p| **p != main).cloned().collect() });
        commit = main;
    }
    steps.reverse();
    Ok(steps)
}

/// This process's effective uid and gid, as the kernel shows them on /proc/self.
fn me() -> Option<(u32, u32)> {
    fs::metadata("/proc/self").ok().map(|m| (m.uid(), m.gid()))
}

/// Owned by this user and writable by no other user but this user's own group (scripts/land makes its queue under umask
/// 002): a member of that group could forge a line, a foreign group or the world cannot.
fn only_we_write(m: &fs::Metadata, me: (u32, u32)) -> bool {
    m.uid() == me.0 && m.mode() & 0o002 == 0 && (m.mode() & 0o020 == 0 || m.gid() == me.1)
}

/// scripts/land's transcript names: `driver.<ticket>.<pid>.log`, `driver.pinned.<12 hex>.<pid>.log`, `driver.recovery.<pid>.log`.
pub fn driver_log_name(name: &str) -> bool {
    let Some(mid) = name.strip_prefix("driver.").and_then(|r| r.strip_suffix(".log")) else { return false };
    let Some((what, pid)) = mid.rsplit_once('.') else { return false };
    if pid.is_empty() || !pid.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let ticket = {
        let parts: Vec<&str> = what.split('-').collect();
        parts.len() == 3 && parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    };
    let pinned = what.strip_prefix("pinned.").is_some_and(|h| h.len() == 12 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    ticket || pinned || what == "recovery"
}

/// A checkout may gain or lose GitHub's optional `.git` without changing repositories.
/// Only plain HTTPS URLs have this alias. Never normalize a local path, user, port or query.
fn github_alternate(url: &str) -> Option<String> {
    let path = url.strip_prefix("https://github.com/")?;
    let slug = crate::commitguard::hostpath::github_slug(url)?;
    if slug.ends_with(".git") { return None; }
    if path == slug {
        Some(format!("{url}.git"))
    } else {
        url.strip_suffix(".git").map(str::to_owned)
    }
}

/// The destinations a driver header may name for this checkout's push remote: its URL, and GitHub's canonical form.
pub fn destinations(url: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if Path::new(url).is_absolute() {
        if let Ok((path, meta)) = Path::new(url).canonicalize().and_then(|path| path.metadata().map(|meta| (path, meta))) {
            out.insert(format!("{}#{}:{}", path.display(), meta.dev(), meta.ino()));
        }
        return out;
    }
    let url = url.trim();
    if url.is_empty() {
        return out;
    }
    out.insert(url.to_owned());
    out.extend(github_alternate(url));
    if let Some(rest) = url.strip_prefix("https://") {
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        if host.eq_ignore_ascii_case("github.com") {
            let path = path.trim_end_matches('/');
            out.insert(format!("https://github.com/{}", path.strip_suffix(".git").unwrap_or(path)));
        }
    }
    out
}

/// `land: RESULT pushed <tip> <head>` (optionally followed by `; ...`).
pub fn pushed_line(line: &str) -> Option<(String, String)> {
    let rest = line.strip_prefix("land: RESULT pushed ")?;
    let (pair, tail) = match rest.split_once(';') {
        Some((p, t)) => (p, Some(t)),
        None => (rest, None),
    };
    if tail.is_some_and(|t| !t.starts_with(' ')) {
        return None;
    }
    let mut it = pair.split(' ');
    let (tip, head) = (it.next()?, it.next()?);
    if it.next().is_some() || tip.len() != 40 || head.len() != 40 || !is_oid(tip) || !is_oid(head) {
        return None;
    }
    Some((tip.to_owned(), head.to_owned()))
}

/// One transcript's `RESULT pushed` lines when its header names one of `dests`, read from its last `file_bytes`.
fn transcript_pushes(f: File, size: u64, file_bytes: u64, dests: &BTreeSet<String>) -> Vec<(String, String)> {
    let mut r = BufReader::new(f);
    let mut start = None;
    let mut pos = 0u64;
    for _ in 0..HEADER_LINES {
        let mut line = String::new();
        if (&mut r).take(HEADER_LINE_BYTES).read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        pos += line.len() as u64;
        let dest = line.strip_prefix("land: driver ").and_then(|t| t.strip_suffix('\n')).and_then(|t| {
            let (n, d) = t.split_once(" for ")?;
            (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())).then(|| d.to_owned())
        });
        if dest.is_some() {
            start = dest;
            break;
        }
        if !(line.starts_with("land: ") || line.starts_with("land-lock-adopt: ")) || !line.ends_with('\n') {
            break;
        }
    }
    let Some(dest) = start else { return Vec::new() };
    if !dests.contains(&dest) {
        return Vec::new();
    }
    let offset = pos.max(size.saturating_sub(file_bytes));
    let mut f = r.into_inner();
    let mut partial = false;
    if offset > pos {
        let mut b = [0u8; 1];
        if f.seek(SeekFrom::Start(offset - 1)).is_err() || f.read_exact(&mut b).is_err() {
            return Vec::new();
        }
        partial = b[0] != b'\n';
    } else if f.seek(SeekFrom::Start(offset)).is_err() {
        return Vec::new();
    }
    let mut data = Vec::new();
    if f.take(size.saturating_sub(offset)).read_to_end(&mut data).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&data);
    let mut lines: Vec<&str> = text.split('\n').collect();
    lines.pop(); // the last piece has no newline yet: a line still being written
    lines.into_iter().skip(usize::from(partial)).filter_map(pushed_line).collect()
}

/// Every (admitted tip, train head) a trusted driver transcript in `queues` names, from transcripts touched at or after
/// `since` (newest first, within `main_watch.log_scan_bytes`). Positive hints only: no file proves a step was not landed.
pub fn driver_pushes(queues: &[PathBuf], dests: &BTreeSet<String>, since: f64, file_bytes: u64, scan_bytes: u64) -> Vec<(String, String)> {
    let Some(me) = me() else { return Vec::new() };
    let mut out = Vec::new();
    for queue in queues {
        let dir = queue.join("logs");
        let Ok(dm) = fs::symlink_metadata(&dir) else { continue };
        if !dm.is_dir() || !only_we_write(&dm, me) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        let mut recent = Vec::new();
        for (count, entry) in entries.flatten().enumerate() {
            if count >= LOG_DIR_ENTRIES {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !driver_log_name(&name) {
                continue;
            }
            let Ok(m) = entry.path().symlink_metadata() else { continue };
            if m.file_type().is_file() && (m.mtime() as f64) >= since {
                recent.push((m.mtime_nsec() + m.mtime() * 1_000_000_000, entry.path()));
            }
        }
        recent.sort_unstable();
        let mut budget = scan_bytes;
        for (_, path) in recent.into_iter().rev().take(LOG_SCAN_ENTRIES) {
            // fail-open-allow: unreadable proof proves nothing. Inspect the opened inode, not an earlier path stat.
            let Ok(file) = fleetd_infra::fs::open_no_follow(&path, OpenOptions::new().read(true), true) else { continue };
            let Ok(m) = file.metadata() else { continue };
            let read = m.len().min(file_bytes);
            if !m.file_type().is_file() || m.nlink() != 1 || !only_we_write(&m, me) || read == 0 || read > budget {
                continue;
            }
            budget -= read;
            out.extend(transcript_pushes(file, m.len(), file_bytes, dests));
        }
    }
    out
}

fn regen_subject(s: &str) -> bool {
    const HEAD: &str = "ledger: regenerated over the land train (";
    const TAIL: &str = "; scripts/land, .gitattributes land-regen)";
    s.len() > HEAD.len() + TAIL.len() && s.starts_with(HEAD) && s.ends_with(TAIL)
}

/// The steps with positive land evidence, each with its proof (the example-project script's `landed_steps`).
pub fn landed_steps(repo: &Path, steps: &[Step], evidence: &BTreeMap<String, BTreeSet<String>>, conf: &Conf) -> BTreeMap<String, Value> {
    let positions: BTreeMap<&str, usize> = steps.iter().enumerate().map(|(i, s)| (s.commit.as_str(), i)).collect();
    let mut barriers = vec![0usize];
    for s in steps {
        let last = *barriers.last().unwrap_or(&0);
        barriers.push(last + usize::from(s.merged.len() != 1));
    }
    let mut landed = BTreeMap::new();
    for (i, step) in steps.iter().enumerate() {
        let [admitted] = step.merged.as_slice() else { continue };
        let Some(heads) = evidence.get(admitted) else { continue };
        if heads.len() != 1 {
            continue; // conflicting delivery evidence is not a positive
        }
        let Some(head) = heads.iter().next() else { continue };
        let Some(&j) = positions.get(head.as_str()) else { continue };
        if j < i || barriers[j] != barriers[i] {
            continue;
        }
        let end = &steps[j];
        if end.merged.len() != 1 {
            let subject = git(repo, &["show", "-s", "--format=%s", head], conf);
            if !(end.merged.is_empty() && subject.ok() && regen_subject(subject.out.trim_end_matches('\n'))) {
                continue;
            }
        }
        // A merge would not make this step if main already held the admitted tip.
        let anc = git(repo, &["merge-base", "--is-ancestor", admitted, &step.main], conf);
        if anc.code != 1 {
            continue;
        }
        landed.insert(step.commit.clone(), json!({"admitted_tip": admitted, "train_head": head}));
    }
    landed
}

/// `fnmatch.fnmatchcase`: `*` any run (slashes included), `?` one character, `[...]` a set (`!` negates).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    fn set(p: &[char], c: char) -> Option<(bool, usize)> {
        let mut i = 1;
        let neg = p.get(i) == Some(&'!');
        if neg {
            i += 1;
        }
        let first = i;
        let mut hit = false;
        while i < p.len() && (p[i] != ']' || i == first) {
            if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                hit |= p[i] <= c && c <= p[i + 2];
                i += 3;
            } else {
                hit |= p[i] == c;
                i += 1;
            }
        }
        (i < p.len()).then_some((hit != neg, i + 1))
    }
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len()).any(|k| go(&p[1..], &t[k..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some('[') => match (t.first(), set(p, t.first().copied().unwrap_or('\0'))) {
                (Some(_), Some((true, n))) => go(&p[n..], &t[1..]),
                (Some(c), None) => *c == '[' && go(&p[1..], &t[1..]),
                _ => false,
            },
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}

/// The seats (in `main_watch.seat_paths` order) owning any of `paths`.
pub fn owners_of(paths: &[String], seat_paths: &[(String, String)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (seat, g) in seat_paths {
        if !out.contains(seat) && paths.iter().any(|p| glob_match(g, p)) {
            out.push(seat.clone());
        }
    }
    out
}

/// A durable room post waiting for acknowledgement. Its text and key never change on retry.
#[derive(Clone, Debug, PartialEq)]
struct Pending {
    from: String,
    to: String,
    key: String,
    text: String,
}

fn object<const N: usize>(fields: [(&str, PyJson); N]) -> PyJson {
    PyJson::Object(fields.into_iter().map(|(key, value)| (key.into(), value)).collect())
}

fn render(lead: &str, summary: &PyJson) -> String {
    format!("{lead}{}\n", pyjson::dumps_spaced(summary).replace('@', "\\u0040"))
}

fn pacific(at: i64) -> Result<String, String> {
    static LA: OnceLock<Option<Zone>> = OnceLock::new();
    let zone = LA.get_or_init(|| Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles").ok())
        .as_ref().ok_or("main-steps: Pacific timezone data is unavailable")?;
    let local = at.checked_add(zone.offset_at(at)).ok_or("main-steps: commit time outside supported range")?;
    let iso = epoch_ts(local);
    let (date, clock) = iso.strip_suffix('Z').and_then(|s| s.split_once('T')).ok_or("main-steps: invalid commit time")?;
    Ok(format!("{date} {clock} {}", zone.abbr_at(at)))
}

fn sweep(repo: &Path, steps: &[Step], landed: &BTreeMap<String, Value>, cursor: &str, tip: &str, scope: &str, conf: &Conf) -> Result<(Pending, PyJson), String> {
    let mut changed = Vec::with_capacity(steps.len());
    for s in steps {
        let got = git(repo, &["diff-tree", "-r", "--no-commit-id", "--no-renames", "--name-only", "-z", &s.main, &s.commit], conf);
        if !got.ok() {
            return Err("main-steps: cannot read changed paths; cursor unchanged".into());
        }
        changed.push(got.out.split('\0').filter(|p| !p.is_empty()).map(str::to_owned).collect::<Vec<String>>());
    }
    let owners: Vec<Vec<String>> = changed.iter().map(|p| owners_of(p, &conf.main_watch_seat_paths)).collect();
    let mut woken: Vec<String> = Vec::new();
    for (seat, _) in &conf.main_watch_seat_paths {
        let wakes = steps.iter().zip(&owners).any(|(s, o)| !landed.contains_key(&s.commit) && o.contains(seat));
        if wakes && !woken.contains(seat) {
            woken.push(seat.clone());
        }
    }
    let unknown = steps.len() - landed.len();
    let key = sweep_key(scope, cursor, tip);
    let lead = format!("{}origin/main: {} new main steps; {} LANDED, {unknown} UNKNOWN.\n",
        woken.iter().map(|s| format!("@{s} ")).collect::<String>(), steps.len(), landed.len());
    let val = |v: Value| PyJson::from(&v);
    let make = |rows: &[PyJson]| object([
        ("id", val(json!(key))), ("from", val(json!(cursor))), ("to", val(json!(tip))),
        ("counts", object([("LANDED", val(json!(landed.len()))), ("UNKNOWN", val(json!(unknown)))])),
        ("commits", PyJson::Array(rows.to_vec())), ("commits_omitted", val(json!(steps.len() - rows.len()))),
        ("room", val(json!(ROOM))), ("targets", val(json!(woken))), ("pusher_seat", PyJson::Null),
    ]);
    let mut rows = Vec::new();
    for (i, s) in steps.iter().take(conf.main_watch_max_details).enumerate() {
        let info = git(repo, &["show", "-s", "--format=%T%x00%an%x00%ct", &s.commit], conf);
        let mut fields = info.out.trim_end_matches('\n').split('\0');
        let (Some(tree), Some(author), Some(at), None) = (fields.next(), fields.next(), fields.next(), fields.next()) else {
            return Err("main-steps: cannot read commit details; cursor unchanged".into());
        };
        if !info.ok() || !is_oid(tree) {
            return Err("main-steps: cannot read commit tree; cursor unchanged".into());
        }
        let at = at.parse::<i64>().map_err(|_| "main-steps: invalid committer time")?;
        let paths = &changed[i];
        let files: Vec<String> = paths.iter().take(MAX_PATHS).map(|p| p.chars().take(MAX_TEXT_CHARS).collect()).collect();
        let status = if landed.contains_key(&s.commit) { "LANDED" } else { "UNKNOWN" };
        let mut row = object([
            ("commit", val(json!(s.commit))), ("tree", val(json!(tree))), ("status", val(json!(status))),
            ("git_author", val(json!(author.chars().take(MAX_TEXT_CHARS).collect::<String>()))),
            ("git_author_truncated", val(json!(author.chars().count() > MAX_TEXT_CHARS))),
            ("git_committer_time_pacific", val(json!(pacific(at)?))), ("files", val(json!(files))),
            ("files_truncated", val(json!(paths.len() > MAX_PATHS || paths.iter().any(|p| p.chars().count() > MAX_TEXT_CHARS)))),
            ("owners", val(json!(owners[i]))),
        ]);
        if let Some(proof) = landed.get(&s.commit) {
            row.set("evidence", val(proof.clone()));
        }
        rows.push(row);
        if render(&lead, &make(&rows)).len() > BODY_BYTES {
            rows.pop();
        }
    }
    let summary = make(&rows);
    let text = render(&lead, &summary);
    if text.len() > BODY_BYTES {
        return Err("main-steps: configured mentions exceed the summary bound".into());
    }
    Ok((Pending { from: cursor.into(), to: tip.into(), key, text }, summary))
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or_else(|| PathBuf::from(p)),
        None => PathBuf::from(p),
    }
}

fn validate_owners(owners: &[(String, String)]) -> Result<(), String> {
    let mut per_seat = BTreeMap::new();
    for (seat, glob) in owners {
        if seat.len() > 64 || !seat.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            || !seat.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || glob.is_empty() || glob.chars().count() > MAX_TEXT_CHARS
        {
            return Err("main-steps: invalid seat name or path glob".into());
        }
        *per_seat.entry(seat).or_insert(0) += 1;
    }
    if per_seat.len() > 64 || per_seat.values().any(|n| *n > 64) {
        return Err("main-steps: too many configured seats or globs".into());
    }
    Ok(())
}

struct Sub {
    land: Held,
    conf: Conf,
    room: Option<Arc<dyn RoomPost>>,
    seen: Option<(String, f64)>,
}

impl Sub {
    fn deliver(&self, state: &mut Handoff, p: &Pending, ctx: &mut Ctx) -> Result<(), String> {
        let room = self.room.as_ref().ok_or("main-steps: no room door is bound")?;
        // A previous pending rename may have returned a directory sync error. Make it durable before delivery.
        state.sync_pending()?;
        room.post(ROOM, &p.text, &p.key).map_err(|_| "main-steps: room did not acknowledge the pending summary")?;
        state.acknowledge(p)?;
        ctx.emit("main.steps.told", &p.key, json!({"key": p.key, "to": p.to, "room": ROOM}));
        Ok(())
    }

    fn pass(&mut self, dir: &Path, w: &Where, tip: &str, now: f64, ctx: &mut Ctx) -> Result<Outcome, String> {
        let uid = me().ok_or("main-steps: cannot resolve process ownership")?.0;
        let source = crate::land::lander::common_gitdir(&w.repo).ok_or("main-steps: no measured git directory")?
            .canonicalize().map_err(|e| format!("main-steps: measured git directory: {e}"))?;
        let commands = Git::new(bound(&self.conf), ctx.job_budget_until);
        let origin = commands.origin(&source, &w.trunk_ref)?;
        let mut state = Handoff::open(dir, &commands, &origin, uid)?;
        let mut moved = state.mirror(&commands, &source, tip)?;
        if moved {
            ctx.emit("main.steps.fetched", tip, json!({"tip": tip, "ref": "refs/gen5-main-watch/fetched"}));
        }
        if let Some(p) = state.pending.take() {
            if p.to == state.cursor {
                state.clear_pending()?;
            } else {
                self.deliver(&mut state, &p, ctx)?;
            }
            moved = true;
        }
        let idle = if moved { Outcome::Changed } else { Outcome::Unchanged };
        if tip == state.cursor {
            return Ok(idle);
        }
        if self.seen.as_ref().map(|s| s.0.as_str()) != Some(tip) {
            self.seen = Some((tip.into(), now));
        }
        let due = self.seen.as_ref().map_or(now, |s| s.1) + self.conf.main_watch_settle_s;
        if now < due {
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(due - now + 0.001));
            return Ok(idle);
        }
        validate_owners(&self.conf.main_watch_seat_paths)?;
        let repo = state.repo();
        let cursor = &state.cursor;
        let steps = mainline(repo, cursor, tip, self.conf.main_watch_max_steps, &self.conf)?;
        let commits: Vec<&str> = steps.iter().map(|s| s.commit.as_str()).collect();
        let mut args = vec!["show", "-s", "--format=%ct"];
        args.extend(commits.iter().copied());
        let times = git(repo, &args, &self.conf);
        let oldest = times.out.lines().filter_map(|l| l.trim().parse::<f64>().ok()).fold(f64::INFINITY, f64::min);
        if !times.ok() || !oldest.is_finite() {
            return Err("main-steps: cannot read step times; cursor unchanged".into());
        }
        let since = oldest - self.conf.main_watch_log_slack_s;
        let dests = destinations(&origin);
        let queues: Vec<PathBuf> = self.conf.main_watch_land_queues.iter().map(|q| expand(q)).collect();
        let wanted: BTreeSet<&str> = commits.iter().copied().collect();
        let mut evidence: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (admitted, head) in driver_pushes(&queues, &dests, since, self.conf.main_watch_log_file_bytes, self.conf.main_watch_log_scan_bytes) {
            if wanted.contains(head.as_str()) {
                evidence.entry(admitted).or_default().insert(head);
            }
        }
        let landed = landed_steps(repo, &steps, &evidence, &self.conf);
        let (pending, summary) = sweep(repo, &steps, &landed, cursor, tip, &state.scope, &self.conf)?;
        state.store(&pending)?;
        let summary = serde_json::from_str(&pyjson::dumps(&summary)).map_err(|_| "main-steps: cannot encode summary event")?;
        ctx.emit("main.steps", &pending.key, summary);
        self.deliver(&mut state, &pending, ctx)?;
        Ok(Outcome::Changed)
    }
}

impl Body for Sub {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let Some(dir) = self.conf.main_watch_handover_dir.clone().filter(|_| self.conf.main_watch_enabled) else {
            return Outcome::Unchanged;
        };
        let now = secs(ctx.now);
        let (where_, tip) = { let land = hold(&self.land); (land.where_.clone(), land.current_tip.clone()) };
        let (Some(w), Some(tip)) = (where_, tip) else { return Outcome::Unchanged };
        match self.pass(Path::new(&dir), &w, &tip, now, ctx) {
            Ok(o) => o,
            Err(why) => {
                ctx.wake_in(fleetd_infra::time::safe_duration_secs(self.conf.main_watch_retry_s));
                Outcome::Failed(why)
            }
        }
    }
}

pub(super) fn mount(m: &Mounter, land: &Held, conf: &Conf, room: Option<Arc<dyn RoomPost>>) -> Result<(), String> {
    let body = Sub { land: Arc::clone(land), conf: conf.clone(), room, seen: None };
    m.mount(MAIN_STEPS, Mount {
        inputs: vec![Input::Job(SOURCE.into())],
        due_in: None,
        at_start: false,
        doc: "each new main step read for land evidence; a step without it that touches main_watch.seat_paths tells that seat".into(),
        body: Box::new(body),
    })
}
