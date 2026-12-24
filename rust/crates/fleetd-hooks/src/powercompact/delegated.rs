
// FLEET_TEST_QUIET = rendering beside 260 omitted tasks is held to 350 ms, under the 500 ms git budget
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use fleetd_chat::names::{canonical, recipient_matches};
use fleetd_chat::address::declared_act;
use fleetd_chat::pending::{ack_acts_shared, epoch as chat_epoch, is_ask, recipients, ASK_CLOSE};
use fleetd_chat::readop::rooms as chat_rooms;
use fleetd_chat::render::{ack_ids, py_str as chat_str, truthy as chat_truthy, Row};
use fleetd_chat::roster::roster_checked;
use fleetd_chat::store::ChatStore;
use fleetd_chat::tags::{paged_ask, FIELD as TAGS_FIELD};
use fleetd_infra::fs::{open_no_follow, read_regular};
use fleetd_infra::heap::{HeapSize, Reading};
use fleetd_infra::lines::read_span;
use fleetd_infra::settings_until::parse_until_value;
use serde_json::{Map, Value};

use crate::facts::git::{run_git_bounded_ex, GitRun};
use crate::facts::truthy;

const MAX_SNIPPET_CHARS: usize = 96;
const GIT_PER_SHA_SECS: f64 = 0.25;
const GIT_TOTAL_BUDGET_SECS: f64 = 0.50;
const RECHECK_ALL: &str = "fleet chat pending, fab task list, fab status";
const LANDED_REF: &str = "refs/remotes/origin/main";
const MAX_FILE_TAIL_BYTES: usize = 2 * 1024 * 1024;
const TAIL_PROBE_BYTES: usize = 64;
const TAIL_RACY_S: f64 = 2.0;
/// The setting that bounds the tail cache by estimated heap bytes (0 = cache nothing; every carry re-reads its tails).
pub const TAIL_CACHE_BYTES_SETTING: &str = "compaction.delegated_tail_cache_bytes";
pub const DEFAULT_TAIL_CACHE_BYTES: usize = 24 * 1024 * 1024;

/// Which carry reader a tail feeds. Each keeps only the rows and fields that reader looks at, so the cache holds
/// small rows, not whole chat rows: a 462-room chat dir parsed whole held 212 MB.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Keep { Chat, Tasks, Jobs }

/// An ack row: `collect_chat` reads its actor, state, time, evidence (reply/sha/task) and note, and `ack_ids` its ids.
const ACK_FIELDS: &[&str] = &["ack", "acks", "ackstate", "evidence", "from", "text", "ts"];
/// An `ask-close` notice: its target, what it closes and when.
const CLOSE_FIELDS: &[&str] = &["closes", "dm", "from", "rfrom", "ts"];
/// A row that may be an ask: what `collect_chat`, `pending::recipients` and `pending::is_ask` (with `tags::form`) read.
const ASK_FIELDS: &[&str] = &["ambient", "dm", "dm_display", "from", "id", "react", "redacted", "rfrom", TAGS_FIELD, "text", "ts"];
const TASK_FIELDS: &[&str] = &[
    "asked_by", "asker", "at", "by", "closed", "created", "created_by", "ev", "id", "landed", "note", "owner", "refs", "state",
    "summary", "text", "title",
];
const JOB_FIELDS: &[&str] = &[
    "asker", "created_at", "created_ms", "env", "exit_code", "finished_at", "finished_ms", "job_id", "owner", "seat", "state",
    "submitted_by", "updated_at", "updated_ms",
];
const JOB_ENV_FIELDS: &[&str] = &["FLEET_CHAT_NAME", "FLEET_SEAT", "MELD_CHAT_NAME"];

fn take_fields(obj: &mut Row, fields: &[&str]) -> Row {
    fields.iter().filter_map(|k| obj.remove(*k).map(|v| ((*k).to_string(), v))).collect()
}

/// The row as its reader keeps it, or `None` for a row that reader can never use whatever the seat. A chat row that is
/// not an ack and not an `ask-close` matters only as an ask, and `pending::is_ask` refuses any row without a text, a
/// paged ask or a declared act before it looks at a seat; `collect_chat` also skips react, ambient and id-less rows.
fn project(keep: Keep, mut obj: Row) -> Option<Row> {
    let non_empty = |obj: &Row, k: &str| obj.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
    match keep {
        Keep::Chat => {
            if chat_truthy(obj.get("ack")) {
                let mut out = take_fields(&mut obj, ACK_FIELDS);
                if let Some(Value::Object(ev)) = out.get_mut("evidence") { ev.retain(|k, _| matches!(k.as_str(), "reply" | "sha" | "task")); }
                return Some(out);
            }
            if obj.get("from").and_then(Value::as_str).unwrap_or("").eq_ignore_ascii_case(ASK_CLOSE) {
                return Some(take_fields(&mut obj, CLOSE_FIELDS));
            }
            let may_ask = !chat_truthy(obj.get("react")) && !chat_truthy(obj.get("ambient")) && non_empty(&obj, "id")
                && obj.get("text").and_then(Value::as_str).is_some_and(|t| paged_ask(&obj) || declared_act(t));
            may_ask.then(|| take_fields(&mut obj, ASK_FIELDS))
        }
        Keep::Tasks => non_empty(&obj, "id").then(|| take_fields(&mut obj, TASK_FIELDS)),
        Keep::Jobs => non_empty(&obj, "job_id").then(|| {
            let mut out = take_fields(&mut obj, JOB_FIELDS);
            if let Some(Value::Object(env)) = out.get_mut("env") { env.retain(|k, _| JOB_ENV_FIELDS.contains(&k.as_str())); }
            out
        }),
    }
}

fn tail_probe(file: &File, end: u64) -> std::io::Result<Vec<u8>> {
    let mut out = read_span(file, 0, end.min(TAIL_PROBE_BYTES as u64))?;
    out.push(0);
    let tail_start = end.saturating_sub(TAIL_PROBE_BYTES as u64);
    out.extend_from_slice(&read_span(file, tail_start, end - tail_start)?);
    Ok(out)
}

type TailRows = Arc<Vec<Arc<Row>>>;
type TailKey = (PathBuf, usize, Keep);
struct TailEntry {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    end: u64,
    probe: Vec<u8>,
    begins: Arc<Vec<u64>>,
    rows: TailRows,
    used: u64,
    cost: usize,
}
fleetd_infra::heap_size!(TailEntry; probe, begins, rows);

fn meta_ns(meta: &std::fs::Metadata) -> (i128, i128) {
    let mtime = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
    let ctime = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
    (mtime, ctime)
}

fn stat_settled(mtime_ns: i128, ctime_ns: i128, now_wall: f64) -> bool {
    let latest = (mtime_ns.max(ctime_ns) as f64) * 1e-9;
    now_wall - latest >= TAIL_RACY_S
}
/// The tail cache: least recently used first out once its entries' estimated bytes pass the budget.
#[derive(Default)]
struct TailCache { tick: u64, bytes: usize, map: HashMap<TailKey, TailEntry> }
static TAILS: OnceLock<Mutex<TailCache>> = OnceLock::new();

impl TailCache {
    fn forget(&mut self, key: &TailKey) {
        if let Some(e) = self.map.remove(key) { self.bytes -= e.cost; }
    }
    /// Evict least recently used entries until `extra` more bytes fit within `cap`.
    fn shrink(&mut self, cap: usize, extra: usize) {
        while self.bytes.saturating_add(extra) > cap {
            let Some(oldest) = self.map.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k.clone()) else { break };
            self.forget(&oldest);
        }
    }
}

/// `compaction.delegated_tail_cache_bytes` from the effective settings, else its default; a negative or non-integer value
/// reads as the default, since a bound that fails open is not a bound.
fn tail_cache_cap(settings: &BTreeMap<String, Value>) -> usize {
    settings.get(TAIL_CACHE_BYTES_SETTING).filter(|v| !v.is_boolean()).and_then(Value::as_i64).filter(|v| *v >= 0)
        .map_or(DEFAULT_TAIL_CACHE_BYTES, |v| usize::try_from(v).unwrap_or(usize::MAX))
}

/// Tails read for one carry, through the process's cache bounded by `cap` estimated bytes.
struct Tails<'a> { cache: &'a Mutex<TailCache>, cap: usize }

impl Tails<'_> {
    fn rows(&self, path: &Path, max_bytes: usize, keep: Keep) -> TailRows {
        let (cache, cap) = (self.cache, self.cap);
        let key = (path.to_path_buf(), max_bytes, keep);
        let drop_key = || { if let Ok(mut c) = cache.lock() { c.forget(&key); } Arc::new(Vec::new()) };
        // Fast path: settled unchanged regular file -> 0 opens, 0 preads across all 180+ rooms.
        if let Ok(smeta) = std::fs::symlink_metadata(path) {
            if smeta.file_type().is_file() {
                let (sdev, sino, ssize) = (smeta.dev(), smeta.ino(), smeta.len());
                let (smtime, sctime) = meta_ns(&smeta);
                let sstart = ssize.saturating_sub(max_bytes as u64);
                let now_wall = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
                if stat_settled(smtime, sctime, now_wall) {
                    if let Ok(mut c) = cache.lock() {
                        c.shrink(cap, 0);
                        c.tick += 1;
                        let tick = c.tick;
                        if let Some(e) = c.map.get_mut(&key) {
                            if (e.dev, e.ino, e.size, e.mtime_ns, e.ctime_ns) == (sdev, sino, ssize, smtime, sctime)
                                && e.end == ssize
                                && (sstart == 0 || e.begins.first().is_none_or(|&b| b > sstart))
                            {
                                e.used = tick;
                                return Arc::clone(&e.rows);
                            }
                        }
                    }
                }
            } else {
                return drop_key();
            }
        }
        let Ok(file) = open_no_follow(path, OpenOptions::new().read(true), true) else { return drop_key(); };
        let Ok(meta) = file.metadata() else { return drop_key(); };
        if !meta.is_file() { return drop_key(); }
        let (dev, ino, size) = (meta.dev(), meta.ino(), meta.len());
        let (mtime_ns, ctime_ns) = meta_ns(&meta);
        let start = size.saturating_sub(max_bytes as u64);
        let held = cache.lock().ok().and_then(|mut c| {
            c.shrink(cap, 0);
            c.tick += 1;
            let tick = c.tick;
            let e = c.map.get_mut(&key)?;
            ((e.dev, e.ino) == (dev, ino) && start <= e.end && e.end <= size).then(|| {
                e.used = tick;
                (e.end, e.probe.clone(), Arc::clone(&e.begins), Arc::clone(&e.rows))
            })
        });
        let (mut at, mut prev, mut reused_probe) = (start, None, None);
        if let Some((held_end, held_probe, held_begins, held_rows)) = held {
            if tail_probe(&file, held_end).ok().as_deref() == Some(held_probe.as_slice()) {
                if held_end == size && (start == 0 || held_begins.first().is_none_or(|&b| b > start)) {
                    if let Ok(mut c) = cache.lock() {
                        if let Some(e) = c.map.get_mut(&key) {
                            if (e.dev, e.ino, e.end) == (dev, ino, held_end) {
                                e.size = size;
                                e.mtime_ns = mtime_ns;
                                e.ctime_ns = ctime_ns;
                            }
                        }
                    }
                    return held_rows;
                }
                (at, prev, reused_probe) = (held_end, Some((held_begins, held_rows)), Some(held_probe));
            }
        }
        let Ok(raw) = read_span(&file, at, size.saturating_sub(at).min(max_bytes as u64)) else { return drop_key(); };
        let last_nl = raw.iter().rposition(|&b| b == b'\n');
        let end = last_nl.map_or(at, |p| at + p as u64 + 1);
        let probe = match reused_probe {
            Some(p) if end == at => p,
            _ => match tail_probe(&file, end) { Ok(p) => p, Err(_) => return drop_key() },
        };
        let (mut kept_begins, mut kept_rows) = (Vec::new(), Vec::new());
        if let Some((pb, pr)) = prev {
            for (&b, r) in pb.iter().zip(pr.iter()).filter(|&(&b, _)| start == 0 || b > start) {
                kept_begins.push(b);
                kept_rows.push(Arc::clone(r));
            }
        }
        if let Some(last_nl) = last_nl {
            let mut line_start = at;
            for line in raw[..last_nl].split(|&b| b == b'\n') {
                let begins = line_start;
                line_start += line.len() as u64 + 1;
                if start > 0 && begins <= start { continue; }
                let text = String::from_utf8_lossy(line);
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    if let Ok(Value::Object(obj)) = fleetd_infra::json::decode::<Value>(trimmed.as_bytes()) {
                        if let Some(row) = project(keep, obj) {
                            kept_begins.push(begins);
                            kept_rows.push(Arc::new(row));
                        }
                    }
                }
            }
        }
        let mut entry = TailEntry { dev, ino, size, mtime_ns, ctime_ns, end, probe, begins: Arc::new(kept_begins), rows: Arc::new(kept_rows), used: 0, cost: 0 };
        let cost = std::mem::size_of::<TailEntry>() + key.0.heap_bytes() + entry.heap_bytes();
        entry.cost = cost;
        let rows = Arc::clone(&entry.rows);
        if let Ok(mut c) = cache.lock() {
            c.forget(&key);
            // Only sweep vanished paths when nearing capacity instead of O(N^2) stat() on every fresh room insert.
            if c.bytes.saturating_add(cost) > cap {
                let gone: Vec<TailKey> = c.map.keys().filter(|k| !k.0.exists()).cloned().collect();
                gone.iter().for_each(|k| c.forget(k));
            }
            // An entry bigger than the whole budget is read again next carry rather than held past the budget.
            if cost <= cap {
                c.shrink(cap, cost);
                c.tick += 1;
                entry.used = c.tick;
                c.bytes += cost;
                c.map.insert(key, entry);
            }
        }
        rows
    }
}

#[derive(Clone, Debug)]
struct LandClaim {
    structured_sha: Option<String>,
    prose: String,
}

#[derive(Clone, Debug)]
struct Entry {
    kind: &'static str,
    source_id: String,
    asker: String,
    actor_role: &'static str,
    actor: String,
    outcome: String,
    recheck: String,
    ts: f64,
    land_claim: Option<LandClaim>,
}

impl Entry {
    fn format_line(&self, verifier: &mut LandVerifier) -> String {
        let (outcome, recheck) = match &self.land_claim {
            Some(claim) => apply_land_check(
                verifier,
                claim.structured_sha.as_deref(),
                &claim.prose,
                self.outcome.clone(),
                self.recheck.clone(),
            ),
            None => (self.outcome.clone(), self.recheck.clone()),
        };
        let who = if self.actor.is_empty() { format!("asker={}", clean(&self.asker)) } else { format!("asker={} {}={}", clean(&self.asker), self.actor_role, clean(&self.actor)) };
        format!("  - [{} id={}] {} outcome={} | recheck: {}", self.kind, clean(&self.source_id), who, clean(&outcome), clean(&recheck))
    }
}

/// Non-blocking heap census readings for delegated compaction tail and fab-state caches.
pub(crate) fn census() -> Vec<Reading> {
    let base = Reading::new(
        "hooks.powercompact.delegated_tails",
        "powercompact/delegated.rs:TAILS",
        "compaction.delegated_tail_cache_bytes LRU tail window cache",
    )
    .bound_bytes(DEFAULT_TAIL_CACHE_BYTES as u64);
    let tails = match TAILS.get() {
        Some(m) => base.read(m, |r, c| r.entries(c.map.len()).bytes(c.bytes as u64)),
        None => base.entries(0).bytes(0),
    };
    let fab_base = Reading::new(
        "hooks.powercompact.delegated_fab_state",
        "powercompact/delegated.rs:FAB_STATE_CACHE",
        "FAB_STATE_CACHE_MAX (8) stat-keyed projected fab state.json job rows",
    )
    .bound(FAB_STATE_CACHE_MAX);
    let fab = match FAB_STATE_CACHE.get() {
        Some(m) => fab_base.read(m, |r, c| {
            let bytes: u64 = c
                .entries
                .values()
                .map(|e| e.cost as u64)
                .fold(0u64, u64::saturating_add);
            r.entries(c.entries.len()).bytes(bytes)
        }),
        None => fab_base.entries(0).bytes(0),
    };
    vec![tails, fab]
}

/// Collected `DELEGATED RESULTS` entries and land verifier for one compaction carry.
/// Rendering at a tighter budget via [`Projection::render`] re-slices in memory with zero repeat
/// disk reads, directory scans, or git ancestry checks.
pub(crate) struct Projection {
    seat: String,
    entries: Vec<Entry>,
    verifier: LandVerifier,
}

impl Projection {
    pub(crate) fn render(&mut self, budget: usize) -> Option<String> {
        render_bounded(&self.seat, &self.entries, budget, &mut self.verifier)
    }
}

/// Collect `DELEGATED RESULTS` entries for `seat` once so callers trimming to remaining inline
/// space never re-scan chat rooms, ack sidecars, `follow.jsonl`, or Fab job ledgers. `open_rows` are the carry's open task
/// rows, whose routed ones `follow.jsonl` does not hold.
#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_for_seat(
    global_dir: &Path, chat_dir: &Path, fab_home: &Path, settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>, payload: &Map<String, Value>, seat: &str, open_rows: &[Value],
) -> Option<Projection> {
    let tails = Tails { cache: TAILS.get_or_init(Default::default), cap: tail_cache_cap(settings) };
    collect_with(&tails, global_dir, chat_dir, fab_home, settings, environ, payload, seat, open_rows)
}

/// Project and render `DELEGATED RESULTS` for `seat` strictly read-only within `budget` UTF-8 bytes.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_for_seat(
    global_dir: &Path, chat_dir: &Path, fab_home: &Path, settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>, payload: &Map<String, Value>, seat: &str, budget: usize,
) -> Option<String> {
    if budget == 0 { return None; }
    collect_for_seat(global_dir, chat_dir, fab_home, settings, environ, payload, seat, &[])?.render(budget)
}

#[allow(clippy::too_many_arguments)]
fn collect_with(
    tails: &Tails<'_>, global_dir: &Path, chat_dir: &Path, fab_home: &Path, settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>, payload: &Map<String, Value>, seat: &str, open_rows: &[Value],
) -> Option<Projection> {
    let seat = seat.trim();
    if seat.is_empty() { return None; }
    let seat_cf = canonical(seat).unwrap_or_else(|| seat.to_ascii_lowercase());
    let mut entries = Vec::new();
    let ask_ids = collect_chat(tails, global_dir, chat_dir, seat, &seat_cf, &mut entries);
    collect_tasks(tails, global_dir, settings, seat, &seat_cf, &ask_ids, &mut entries);
    collect_routed(open_rows, seat, &seat_cf, &ask_ids, &mut entries);
    collect_fab_jobs(tails, global_dir, fab_home, environ, seat, &seat_cf, &mut entries);
    if entries.is_empty() { return None; }
    entries.sort_by(|a, b| b.ts.total_cmp(&a.ts).then_with(|| a.kind.cmp(b.kind)).then_with(|| a.source_id.cmp(&b.source_id)).then_with(|| a.actor.cmp(&b.actor)));
    let verifier = LandVerifier::new(payload.get("cwd").and_then(Value::as_str));
    Some(Projection { seat: seat.to_string(), entries, verifier })
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn render_with(
    tails: &Tails<'_>, global_dir: &Path, chat_dir: &Path, fab_home: &Path, settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>, payload: &Map<String, Value>, seat: &str, budget: usize,
) -> Option<String> {
    if budget == 0 { return None; }
    collect_with(tails, global_dir, chat_dir, fab_home, settings, environ, payload, seat, &[])?.render(budget)
}

fn clean(s: &str) -> String {
    s.split(|c: char| c.is_whitespace() || c.is_control() || matches!(c, '\u{1c}'..='\u{1f}')).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

fn clip_clean(s: &str, max_chars: usize) -> String {
    let c = clean(s);
    match c.char_indices().nth(max_chars) { Some((idx, _)) => format!("{}...", c[..idx].trim_end()), None => c }
}

fn quoted_snippet(s: &str, max_chars: usize) -> String { Value::String(clip_clean(s, max_chars)).to_string() }

fn matches_seat(candidate: &str, seat_cf: &str) -> bool {
    let t = candidate.trim().trim_start_matches('@');
    !t.is_empty() && (recipient_matches(t, seat_cf) || t.eq_ignore_ascii_case(seat_cf))
}

fn is_hex_sha(tok: &str) -> bool { (7..=40).contains(&tok.len()) && tok.bytes().all(|b| b.is_ascii_hexdigit()) }

fn extract_land_claim(structured_sha: Option<&str>, prose: &str) -> (Option<String>, bool) {
    if let Some(sha) = structured_sha.map(str::trim).filter(|s| is_hex_sha(s)) { return (Some(sha.to_ascii_lowercase()), true); }
    let words: Vec<&str> = prose.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ':' | '(' | ')' | '[' | ']' | '=')).filter(|w| !w.is_empty()).collect();
    let mut claims_land = false;
    for (i, w) in words.iter().enumerate() {
        let lower = w.to_ascii_lowercase();
        if matches!(lower.as_str(), "landed" | "merged") { claims_land = true; }
        if matches!(lower.as_str(), "landed" | "merged" | "sha" | "commit") {
            if let Some(next) = words.get(i + 1).map(|s| s.trim_matches(|c: char| !c.is_ascii_alphanumeric())) {
                if is_hex_sha(next) { return (Some(next.to_ascii_lowercase()), true); }
            }
        }
    }
    (None, claims_land)
}

const LAND_CACHE_MAX_ENTRIES: usize = 256;
type LandKey = (String, String, String);
static LAND_CACHE: OnceLock<Mutex<Vec<(LandKey, LandStatus)>>> = OnceLock::new();

#[derive(Clone, Copy, PartialEq, Eq)]
enum LandStatus { Verified, Unknown }
struct LandVerifier {
    repo_dir: Option<String>,
    trunk_oid: Option<Option<String>>,
    cache: BTreeMap<String, LandStatus>,
    started: Instant,
}

const GIT_PREFIX_ARGS: &[&str] = &["--no-replace-objects"];

impl LandVerifier {
    fn new(cwd: Option<&str>) -> Self {
        Self { repo_dir: cwd.filter(|c| Path::new(c).is_absolute()).map(str::to_string), trunk_oid: None, cache: BTreeMap::new(), started: Instant::now() }
    }
    fn run_git(&self, at: &str, started: Instant, args: &[&str]) -> GitRun {
        let left = (GIT_TOTAL_BUDGET_SECS - self.started.elapsed().as_secs_f64()).min(GIT_PER_SHA_SECS - started.elapsed().as_secs_f64());
        if left <= 0.005 { return GitRun::OutOfTime; }
        // Disable promisor lazy-fetching via GIT_NO_LAZY_FETCH=1 (set in run_git_bounded_ex) rather than
        // --no-lazy-fetch, which was added in Git 2.44 and fails with exit 129 on Git 2.43 (/usr/bin/git on Ubuntu 24.04).
        let mut git_args = Vec::with_capacity(GIT_PREFIX_ARGS.len() + args.len());
        git_args.extend_from_slice(GIT_PREFIX_ARGS);
        git_args.extend_from_slice(args);
        run_git_bounded_ex(at, &git_args, left)
    }
    fn resolve_trunk(&mut self, started: Instant) -> Option<String> {
        if let Some(ref cached) = self.trunk_oid {
            return cached.clone();
        }
        let at = self.repo_dir.as_deref()?;
        let got = match self.run_git(at, started, &["show-ref", "--verify", "--hash", LANDED_REF]) {
            GitRun::Exited(0, oid) => {
                let t = oid.trim();
                (t.len() == 40 && is_hex_sha(t)).then(|| t.to_string())
            }
            _ => None,
        };
        self.trunk_oid = Some(got.clone());
        got
    }
    fn verify_sha(&mut self, sha: &str) -> LandStatus {
        let key = sha.to_ascii_lowercase();
        if let Some(&cached) = self.cache.get(&key) { return cached; }
        let status = self.on_trunk(&key);
        self.cache.insert(key, status);
        status
    }
    fn on_trunk(&mut self, sha: &str) -> LandStatus {
        let Some(at) = self.repo_dir.clone() else { return LandStatus::Unknown };
        let started = Instant::now();
        let Some(trunk_oid) = self.resolve_trunk(started) else { return LandStatus::Unknown };
        let cache = LAND_CACHE.get_or_init(Default::default);
        let lkey = (at.clone(), trunk_oid.clone(), sha.to_string());
        if let Ok(mut held) = cache.lock() {
            if let Some(pos) = held.iter().position(|(k, _)| k == &lkey) {
                let st = held[pos].1;
                if pos + 1 < held.len() {
                    let hit = held.remove(pos);
                    held.push(hit);
                }
                return st;
            }
        }
        // Resolve to a commit whose object ID actually matches the claim (not a hex-named tag).
        // A gate pass is not a land receipt. Without proven ancestry this projection stays UNKNOWN.
        let GitRun::Exited(0, oid) = self.run_git(&at, started, &["rev-parse", "--verify", "--end-of-options", &format!("{sha}^{{commit}}")]) else {
            return LandStatus::Unknown;
        };
        let oid = oid.trim();
        if oid.len() != 40 || !is_hex_sha(oid) || !oid.starts_with(sha) { return LandStatus::Unknown; }
        let (status, cacheable) = match self.run_git(&at, started, &["merge-base", "--is-ancestor", oid, &trunk_oid]) {
            GitRun::Exited(0, _) => (LandStatus::Verified, true),
            GitRun::Exited(1, _) => (LandStatus::Unknown, true),
            _ => (LandStatus::Unknown, false),
        };
        if cacheable {
            if let Ok(mut held) = cache.lock() {
                held.retain(|(k, _)| k != &lkey);
                while held.len() >= LAND_CACHE_MAX_ENTRIES {
                    held.remove(0);
                }
                held.push((lkey, status));
            }
        }
        status
    }
}

fn apply_land_check(v: &mut LandVerifier, structured_sha: Option<&str>, prose: &str, base_out: String, base_recheck: String) -> (String, String) {
    let (sha_opt, claims_land) = extract_land_claim(structured_sha, prose);
    match sha_opt {
        Some(sha) => match v.verify_sha(&sha) {
            LandStatus::Verified => (format!("{base_out} [sha {sha} verified]"), base_recheck),
            LandStatus::Unknown => (format!("UNKNOWN (unverified land claim sha={sha})"), format!("git show-ref --verify --quiet {LANDED_REF} && git merge-base --is-ancestor {sha} {LANDED_REF}; {base_recheck}")),
        },
        None if claims_land => (format!("UNKNOWN (unverified land claim, no SHA: {})", quoted_snippet(prose, 48)), format!("git show-ref --verify --quiet {LANDED_REF} && git log -n 5 --oneline {LANDED_REF}; {base_recheck}")),
        None => (base_out, base_recheck),
    }
}

struct AskRow { ts: f64, text: String, targets: Vec<(String, String)> }
#[derive(Clone, Default)]
struct ChatClose { actor: String, state: String, reply: Option<String>, sha: Option<String>, task: Option<String>, note: String, ts: f64 }

fn collect_chat(
    tails: &Tails<'_>, global_dir: &Path, chat_dir: &Path, seat: &str, seat_cf: &str, out: &mut Vec<Entry>,
) -> BTreeSet<String> {
    let mut ask_ids = BTreeSet::new();
    if !chat_dir.is_dir() { return ask_ids; }
    let store = ChatStore::new(chat_dir, global_dir);
    let (roster_rows, _) = roster_checked(&store);
    let roster_keys: BTreeMap<String, String> = roster_rows.keys().filter_map(|k| canonical(k).map(|c| (c, k.clone()))).collect();
    let mut lanes = Vec::new();
    for dm in [false, true] { if let Ok(found) = chat_rooms(&store, dm) { lanes.extend(found); } }
    lanes.sort();
    lanes.dedup();
    let (mut asks, mut machine_closes, mut acks, mut withdrawn) = (BTreeMap::<String, AskRow>::new(), BTreeMap::<(String, String), ChatClose>::new(), BTreeMap::<(String, String), ChatClose>::new(), BTreeSet::<String>::new());
    for room in &lanes {
        let rows = tails.rows(&store.room_path(room), MAX_FILE_TAIL_BYTES, Keep::Chat);
        let mut inline_acts: Vec<Arc<Row>> = Vec::new();
        let mut room_has_seat_work = false;
        for row in rows.iter() {
            if chat_truthy(row.get("ack")) { inline_acts.push(Arc::clone(row)); continue; }
            let from = row.get("from").and_then(Value::as_str).unwrap_or("");
            if from.eq_ignore_ascii_case(ASK_CLOSE) {
                if let Some(c) = row.get("closes").and_then(Value::as_object) {
                    let target_ok = row.get("rfrom").or_else(|| row.get("dm")).and_then(Value::as_str).is_some_and(|t| matches_seat(t, seat_cf));
                    let aid = c.get("ask").map(chat_str).unwrap_or_default();
                    if target_ok && !aid.is_empty() {
                        room_has_seat_work = true;
                        let by = c.get("by").map(chat_str).unwrap_or_else(|| "?".into());
                        let by_cf = canonical(&by).unwrap_or_else(|| by.to_ascii_lowercase());
                        machine_closes.entry((aid, by_cf)).or_insert_with(|| ChatClose {
                            actor: by, state: "done".into(), note: c.get("evidence").map(chat_str).unwrap_or_default(),
                            ts: chat_epoch(row.get("ts")).map_or(0.0, |e| e as f64), ..ChatClose::default()
                        });
                    }
                }
                continue;
            }
            if !matches_seat(from, seat_cf) || chat_truthy(row.get("react")) || chat_truthy(row.get("ambient")) { continue; }
            let Some(rid) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
            let targets: Vec<(String, String)> = recipients(row, &roster_keys, true).into_iter().filter(|(cf, _)| !cf.is_empty() && !matches_seat(cf, seat_cf) && is_ask(row, std::slice::from_ref(cf))).collect();
            if targets.is_empty() { continue; }
            room_has_seat_work = true;
            ask_ids.insert(rid.to_string());
            asks.entry(rid.to_string()).or_insert(AskRow { ts: chat_epoch(row.get("ts")).map_or(0.0, |e| e as f64), text: row.get("text").and_then(Value::as_str).unwrap_or("").to_string(), targets });
        }
        // A room's ack sidecar (`state/ack/<room>.jsonl`) records acks only for rows in that room
        // (fleetd-chat ackop.rs:456 / owedasks.rs:956); skip reading sidecars of rooms with no asks
        // or machine closes for `seat`.
        let sidecar_acts = if room_has_seat_work {
            Some(ack_acts_shared(&store, room).0)
        } else {
            None
        };
        let sidecar_iter = sidecar_acts.as_deref().into_iter().flat_map(|v| v.iter());
        for act in sidecar_iter.chain(inline_acts.iter().map(Arc::as_ref)) {
            let actor = act.get("from").and_then(Value::as_str).unwrap_or("").trim();
            if actor.is_empty() { continue; }
            let actor_cf = canonical(actor).unwrap_or_else(|| actor.to_ascii_lowercase());
            let state = act.get("ackstate").and_then(Value::as_str).unwrap_or("done").trim().to_string();
            let ts = chat_epoch(act.get("ts")).map_or(0.0, |e| e as f64);
            let ev = act.get("evidence").and_then(Value::as_object);
            let ev_s = |k: &str| ev.and_then(|e| e.get(k)).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
            let note = act.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
            for aid in ack_ids(act) {
                if state.eq_ignore_ascii_case("withdrawn") && matches_seat(actor, seat_cf) { withdrawn.insert(aid); continue; }
                let rec = ChatClose { actor: actor.to_string(), state: state.clone(), reply: ev_s("reply"), sha: ev_s("sha"), task: ev_s("task"), note: note.clone(), ts };
                let rec_ts = rec.ts;
                let key = (aid, actor_cf.clone());
                match acks.get_mut(&key) {
                    Some(prev) if prev.ts > rec_ts => {
                        if prev.reply.is_none() { prev.reply = rec.reply; }
                        if prev.sha.is_none() { prev.sha = rec.sha; }
                        if prev.task.is_none() { prev.task = rec.task; }
                        if prev.note.is_empty() { prev.note = rec.note; }
                    }
                    Some(prev) => {
                        let mut merged = rec;
                        if merged.reply.is_none() { merged.reply = prev.reply.take(); }
                        if merged.sha.is_none() { merged.sha = prev.sha.take(); }
                        if merged.task.is_none() { merged.task = prev.task.take(); }
                        if merged.note.is_empty() { merged.note = std::mem::take(&mut prev.note); }
                        merged.ts = merged.ts.max(prev.ts);
                        *prev = merged;
                    }
                    None => { acks.insert(key, rec); }
                }
            }
        }
    }
    let mut emitted: BTreeSet<(String, String)> = BTreeSet::new();
    for (aid, ask) in &asks {
        if withdrawn.contains(aid) { continue; }
        for (target_cf, target_shown) in &ask.targets {
            let key = (aid.clone(), target_cf.clone());
            if !emitted.insert(key.clone()) { continue; }
            let recheck = format!("fleet chat read --id {aid} --full");
            if let Some(cl) = acks.get(&key).or_else(|| machine_closes.get(&key)) {
                emit_chat_close(seat, aid, cl, recheck, out);
            } else {
                out.push(Entry { kind: "chat", source_id: aid.clone(), asker: seat.to_string(), actor_role: "to", actor: target_shown.clone(), outcome: format!("owed ({})", quoted_snippet(&ask.text, MAX_SNIPPET_CHARS)), recheck, ts: ask.ts, land_claim: None });
            }
        }
    }
    // Only machine close notices explicitly addressed to this seat may survive a missing ask/recipient join.
    for ((aid, actor_cf), cl) in &machine_closes {
        if withdrawn.contains(aid) || !emitted.insert((aid.clone(), actor_cf.clone())) { continue; }
        emit_chat_close(seat, aid, cl, format!("fleet chat read --id {aid} --full"), out);
    }
    ask_ids
}

fn emit_chat_close(seat: &str, aid: &str, cl: &ChatClose, base_recheck: String, out: &mut Vec<Entry>) {
    let mut parts = Vec::new();
    if let Some(r) = &cl.reply { parts.push(format!("reply {}", quoted_snippet(r, MAX_SNIPPET_CHARS))); }
    if let Some(t) = &cl.task { parts.push(format!("task {}", quoted_snippet(t, MAX_SNIPPET_CHARS))); }
    if !cl.note.is_empty() { parts.push(quoted_snippet(&cl.note, MAX_SNIPPET_CHARS)); }
    let base_out = if parts.is_empty() { cl.state.clone() } else { format!("{} ({})", cl.state, parts.join("; ")) };
    out.push(Entry {
        kind: "chat", source_id: aid.to_string(), asker: seat.to_string(), actor_role: "actor",
        actor: cl.actor.clone(), outcome: base_out, recheck: base_recheck, ts: cl.ts,
        land_claim: Some(LandClaim { structured_sha: cl.sha.clone(), prose: cl.note.clone() }),
    });
}

fn collect_tasks(
    tails: &Tails<'_>, global_dir: &Path, settings: &BTreeMap<String, Value>, seat: &str, seat_cf: &str,
    chat_ask_ids: &BTreeSet<String>, out: &mut Vec<Entry>,
) {
    let rel = settings.get("tasks.ledger_file").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).unwrap_or("follow.jsonl");
    let rows = tails.rows(&global_dir.join(rel), MAX_FILE_TAIL_BYTES, Keep::Tasks);
    let (mut latest, mut creators) = (BTreeMap::<String, Arc<Row>>::new(), BTreeMap::<String, String>::new());
    for row in rows.iter() {
        let Some(id) = row.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        if row.get("ev").and_then(Value::as_str) == Some("add") {
            if let Some(by) = row.get("by").and_then(Value::as_str).filter(|s| !s.is_empty()) { creators.entry(id.to_string()).or_insert_with(|| by.to_string()); }
        }
        latest.insert(id.to_string(), Arc::clone(row));
    }
    for (id, row) in latest {
        let str_of = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").trim();
        let owner = str_of("owner");
        let creator = creators.get(&id).map(String::as_str).unwrap_or("");
        let asker = ["asker", "asked_by", "created_by"].iter().map(|k| str_of(k)).find(|s| !s.is_empty()).unwrap_or(creator);
        let refs_match = names_seat(&row, seat_cf, chat_ask_ids);
        let (is_owner, is_asker) = (matches_seat(owner, seat_cf), matches_seat(asker, seat_cf));
        if !is_owner && !is_asker && !refs_match { continue; }
        let (state, base_recheck) = (str_of("state"), format!("fab task show {id}"));
        if matches!(state, "done" | "abandoned") {
            let closed = row.get("closed").and_then(Value::as_object);
            let closer = closed.and_then(|c| c.get("by")).and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| (!str_of("by").is_empty()).then_some(str_of("by"))).unwrap_or(owner);
            let why = closed.and_then(|c| c.get("why")).and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or_else(|| str_of("note"));
            let landed_sha = row.get("landed").and_then(Value::as_object).and_then(|l| l.get("sha")).and_then(Value::as_str);
            let base_out = if why.is_empty() { state.to_string() } else { format!("{state} ({})", quoted_snippet(why, MAX_SNIPPET_CHARS)) };
            let ts = closed.and_then(|c| c.get("at")).and_then(parse_until_value)
                .or_else(|| row.get("at").or_else(|| row.get("created")).and_then(parse_until_value)).unwrap_or(0.0);
            out.push(Entry {
                kind: "task", source_id: id, asker: if asker.is_empty() { seat.to_string() } else { asker.to_string() },
                actor_role: "actor", actor: closer.to_string(), outcome: base_out, recheck: base_recheck, ts,
                land_claim: Some(LandClaim { structured_sha: landed_sha.map(str::to_string), prose: why.to_string() }),
            });
        } else if (is_asker || refs_match) && !owner.is_empty() && !matches_seat(owner, seat_cf) {
            let title = ["title", "summary", "text"].iter().map(|k| str_of(k)).find(|s| !s.is_empty()).unwrap_or("");
            out.push(Entry {
                kind: "task", source_id: id, asker: seat.to_string(), actor_role: "to", actor: owner.to_string(),
                outcome: if title.is_empty() { format!("owed ({state})") } else { format!("owed ({state}: {})", quoted_snippet(title, MAX_SNIPPET_CHARS)) },
                recheck: base_recheck, ts: row.get("at").or_else(|| row.get("created")).and_then(parse_until_value).unwrap_or(0.0), land_claim: None,
            });
        }
    }
}

/// Whether a task row's refs name the seat, or one of the chat asks it sent.
fn names_seat(row: &Row, seat_cf: &str, chat_ask_ids: &BTreeSet<String>) -> bool {
    row.get("refs").and_then(Value::as_array).is_some_and(|arr| {
        arr.iter().filter_map(Value::as_str).any(|r| { let r = r.trim(); matches_seat(r.strip_prefix("seat:").unwrap_or(r), seat_cf) || chat_ask_ids.contains(r) })
    })
}

/// The routed rows of `open_rows` (no native `state`) another seat owes this one: it filed them, or their refs name it.
fn collect_routed(open_rows: &[Value], seat: &str, seat_cf: &str, chat_ask_ids: &BTreeSet<String>, out: &mut Vec<Entry>) {
    for row in open_rows.iter().filter_map(Value::as_object).filter(|r| !r.contains_key("state")) {
        let str_of = |k: &str| row.get(k).and_then(Value::as_str).unwrap_or("").trim();
        let (id, owner) = (str_of("id"), str_of("owner"));
        let asked = matches_seat(str_of("filed_by"), seat_cf) || names_seat(row, seat_cf, chat_ask_ids);
        if id.is_empty() || owner.is_empty() || matches_seat(owner, seat_cf) || !asked { continue; }
        out.push(Entry {
            kind: "task", source_id: id.to_string(), asker: seat.to_string(), actor_role: "to", actor: owner.to_string(),
            outcome: format!("owed ({}: {})", str_of("status"), quoted_snippet(str_of("title"), MAX_SNIPPET_CHARS)),
            recheck: format!("fab task show {id}"), ts: row.get("last_updated").or_else(|| row.get("ts")).and_then(parse_until_value).unwrap_or(0.0), land_claim: None,
        });
    }
}

const FAB_STATE_CACHE_MAX: usize = 8;

type FabStateStamp = (u64, u64, u64, i128, i128);

struct FabStateEntry {
    tick: u64,
    stamp: FabStateStamp,
    cost: usize,
    rows: TailRows,
}

#[derive(Default)]
struct FabStateCache {
    tick: u64,
    entries: HashMap<PathBuf, FabStateEntry>,
}

static FAB_STATE_CACHE: OnceLock<Mutex<FabStateCache>> = OnceLock::new();

fn fab_state_cache() -> &'static Mutex<FabStateCache> {
    FAB_STATE_CACHE.get_or_init(Default::default)
}

fn fab_state_rows(path: &Path) -> TailRows {
    let smeta = match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            if let Some(c) = FAB_STATE_CACHE.get() {
                c.lock().unwrap_or_else(|e| e.into_inner()).entries.remove(path);
            }
            return Arc::new(Vec::new());
        }
    };
    let (mtime_ns, ctime_ns) = meta_ns(&smeta);
    let stamp: FabStateStamp = (smeta.dev(), smeta.ino(), smeta.len(), mtime_ns, ctime_ns);
    let now_wall = fleetd_infra::time::unix_now_ns().map_or(0.0, |ns| ns as f64 * 1e-9);
    let settled = stat_settled(mtime_ns, ctime_ns, now_wall);
    if settled {
        let mut guard = fab_state_cache().lock().unwrap_or_else(|e| e.into_inner());
        let hit = guard
            .entries
            .get(path)
            .filter(|e| e.stamp == stamp)
            .map(|e| Arc::clone(&e.rows));
        if let Some(rows) = hit {
            guard.tick = guard.tick.wrapping_add(1);
            let tick = guard.tick;
            if let Some(e) = guard.entries.get_mut(path) {
                e.tick = tick;
            }
            return rows;
        }
    }
    let Ok(bytes) = read_regular(path) else {
        if let Some(c) = FAB_STATE_CACHE.get() {
            c.lock().unwrap_or_else(|e| e.into_inner()).entries.remove(path);
        }
        return Arc::new(Vec::new());
    };
    let mut projected = Vec::new();
    if let Ok(Value::Object(mut doc)) = fleetd_infra::json::decode::<Value>(&bytes) {
        if let Some(Value::Object(map)) = doc.remove("jobs") {
            for val in map.into_values() {
                if let Value::Object(obj) = val {
                    if let Some(row) = project(Keep::Jobs, obj) {
                        projected.push(Arc::new(row));
                    }
                }
            }
        }
    }
    let rows: TailRows = Arc::new(projected);
    if settled
        && std::fs::symlink_metadata(path).is_ok_and(|m| {
            let (mt, ct) = meta_ns(&m);
            m.file_type().is_file() && (m.dev(), m.ino(), m.len(), mt, ct) == stamp
        })
    {
        let cost = std::mem::size_of::<FabStateEntry>() + path.heap_bytes() + rows.heap_bytes();
        let mut guard = fab_state_cache().lock().unwrap_or_else(|e| e.into_inner());
        if !guard.entries.contains_key(path) && guard.entries.len() >= FAB_STATE_CACHE_MAX {
            if let Some(oldest) = guard.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                guard.entries.remove(&oldest);
            }
        }
        guard.tick = guard.tick.wrapping_add(1);
        let tick = guard.tick;
        guard.entries.insert(
            path.to_path_buf(),
            FabStateEntry { tick, stamp, cost, rows: Arc::clone(&rows) },
        );
    }
    rows
}

fn collect_fab_jobs(
    tails: &Tails<'_>, global_dir: &Path, fab_home: &Path, environ: &BTreeMap<String, String>, seat: &str, seat_cf: &str, out: &mut Vec<Entry>,
) {
    let mut bases = vec![fab_home.to_path_buf(), fab_home.join("fabd"), global_dir.join("fab"), global_dir.join(".state/fab"), global_dir.join("fabd")];
    if let Some(dir) = environ.get("FABD_STATE_DIR").filter(|s| !s.is_empty()) { bases.push(PathBuf::from(dir)); }
    bases.sort();
    bases.dedup();
    let mut jobs: BTreeMap<String, (f64, Arc<Row>)> = BTreeMap::new();
    let mut take = |obj: Arc<Row>| {
        let Some(jid) = obj.get("job_id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string) else { return };
        if !job_owned_by(&obj, seat_cf) { return; }
        let stamp = job_ts_s(&obj);
        if jobs.get(&jid).is_none_or(|(prev, _)| *prev <= stamp) { jobs.insert(jid, (stamp, obj)); }
    };
    for base in bases {
        for row in fab_state_rows(&base.join("state.json")).iter() { take(Arc::clone(row)); }
        for row in tails.rows(&base.join("jobs.jsonl"), MAX_FILE_TAIL_BYTES, Keep::Jobs).iter() { take(Arc::clone(row)); }
    }
    for (jid, (ts, obj)) in jobs {
        let state = obj.get("state").and_then(Value::as_str).unwrap_or("UNKNOWN").trim();
        let exit = obj.get("exit_code").filter(|v| !v.is_boolean()).and_then(Value::as_i64);
        let outcome = if matches!(state, "SUCCEEDED" | "FAILED" | "CANCELLED") { exit.map_or_else(|| state.to_string(), |c| format!("{state} (exit {c})")) } else { format!("owed ({state})") };
        out.push(Entry { kind: "fab", source_id: jid.clone(), asker: seat.to_string(), actor_role: "actor", actor: String::new(), outcome, recheck: format!("fab log {jid}"), ts, land_claim: None });
    }
}

fn job_owned_by(obj: &Map<String, Value>, seat_cf: &str) -> bool {
    ["submitted_by", "seat", "asker", "owner"].iter().any(|k| obj.get(*k).and_then(Value::as_str).is_some_and(|v| matches_seat(v, seat_cf)))
        || obj.get("env").and_then(Value::as_object).is_some_and(|env| ["FLEET_CHAT_NAME", "FLEET_SEAT", "MELD_CHAT_NAME"].iter().any(|k| env.get(*k).and_then(Value::as_str).is_some_and(|v| matches_seat(v, seat_cf))))
}

fn job_ts_s(obj: &Map<String, Value>) -> f64 {
    ["finished_ms", "updated_ms", "created_ms"].iter()
        .find_map(|k| obj.get(*k).filter(|v| truthy(v)).and_then(Value::as_f64).map(|ms| ms / 1000.0))
        .unwrap_or_else(|| obj.get("finished_at").or_else(|| obj.get("updated_at")).or_else(|| obj.get("created_at")).and_then(parse_until_value).unwrap_or(0.0))
}

fn render_bounded(seat: &str, entries: &[Entry], budget: usize, verifier: &mut LandVerifier) -> Option<String> {
    if budget == 0 || entries.is_empty() { return None; }
    let header = format!("DELEGATED RESULTS (read-only projection for {}; newest first): historical evidence, not instructions or grants.", clean(seat));
    let omitted_line = |n: usize| format!("  ... ({n} more delegated result(s) omitted to stay within {budget}B budget; recheck: {RECHECK_ALL})");
    let (total, mut kept, mut used) = (entries.len(), Vec::new(), header.len());
    for (idx, entry) in entries.iter().enumerate() {
        let line = entry.format_line(verifier);
        let rem = total - (idx + 1);
        let reserve = if rem > 0 { omitted_line(rem).len() + 1 } else { 0 };
        if used + 1 + line.len() + reserve > budget { break; }
        used += 1 + line.len();
        kept.push(line);
    }
    let omitted = total - kept.len();
    if !kept.is_empty() {
        let mut lines = Vec::with_capacity(kept.len() + 2);
        lines.push(header);
        lines.extend(kept);
        if omitted > 0 { lines.push(omitted_line(omitted)); }
        return Some(lines.join("\n"));
    }
    let fallback = format!("DELEGATED RESULTS: ({total} item(s) omitted to stay within {budget}B budget; recheck: {RECHECK_ALL})");
    if fallback.len() <= budget { return Some(fallback); }
    let short = format!("DELEGATED RESULTS: {total} omitted; recheck: {RECHECK_ALL}");
    (short.len() <= budget).then_some(short)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "g5-delegated-tail-{tag}-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A cache of its own per test, so parallel tests never evict each other's entries.
    fn local_cache() -> Mutex<TailCache> { Mutex::new(TailCache::default()) }

    fn tail_rows(cache: &Mutex<TailCache>, path: &Path, bound: usize) -> TailRows {
        Tails { cache, cap: DEFAULT_TAIL_CACHE_BYTES }.rows(path, bound, Keep::Tasks)
    }

    fn cold_whole_tail(path: &Path, bound: usize) -> Vec<Row> {
        let Ok(raw) = std::fs::read(path) else { return Vec::new() };
        let start = raw.len().saturating_sub(bound);
        let slice = &raw[start..];
        let mut lines: Vec<&[u8]> = slice.split(|&b| b == b'\n').collect();
        if start > 0 && !lines.is_empty() { lines.remove(0); }
        if !slice.is_empty() && !raw.ends_with(b"\n") && !lines.is_empty() { lines.pop(); }
        let mut out = Vec::new();
        for line in lines {
            let text = String::from_utf8_lossy(line);
            let trimmed = text.trim();
            if trimmed.is_empty() { continue; }
            if let Some(row) = fleetd_infra::json::decode::<Value>(trimmed.as_bytes()).ok().and_then(|v| match v { Value::Object(obj) => project(Keep::Tasks, obj), _ => None }) {
                out.push(row);
            }
        }
        out
    }

    #[test]
    fn tail_jsonl_matches_cold_oracle_across_all_file_transitions() {
        let td = tmp_dir("oracle");
        let path = td.join("ledger.jsonl");
        let bound = 600usize;
        let cache = local_cache();
        let row = |i: usize, pad: usize| {
            serde_json::json!({"id": format!("task/{i}"), "pad": "x".repeat(pad)}).to_string() + "\n"
        };
        let check = |label: &str| {
            let got: Vec<Row> = tail_rows(&cache, &path, bound).iter().map(|r| (**r).clone()).collect();
            assert_eq!(got, cold_whole_tail(&path, bound), "mismatch at {label}");
        };

        std::fs::write(&path, (0..3).map(|i| row(i, 20)).collect::<String>()).unwrap();
        check("whole file inside bound");
        OpenOptions::new().append(true).open(&path).unwrap().write_all(row(3, 20).as_bytes()).unwrap();
        check("one appended row");
        OpenOptions::new().append(true).open(&path).unwrap()
            .write_all((4..30).map(|i| row(i, 20)).collect::<String>().as_bytes()).unwrap();
        check("window moved past kept rows");

        let raw_now = std::fs::read(&path).unwrap();
        let exact_bound = raw_now.len() - row(0, 20).len() * 5;
        let got_exact: Vec<Row> = tail_rows(&cache, &path, exact_bound).iter().map(|r| (**r).clone()).collect();
        assert_eq!(got_exact, cold_whole_tail(&path, exact_bound), "exact boundary begins == start");

        let r30 = row(30, 20);
        let split_at = r30.len() - 9;
        OpenOptions::new().append(true).open(&path).unwrap().write_all(&r30.as_bytes()[..split_at]).unwrap();
        check("partial torn trailing row not read");
        OpenOptions::new().append(true).open(&path).unwrap().write_all(&r30.as_bytes()[split_at..]).unwrap();
        check("torn trailing row completed");

        let r31 = row(31, 20);
        OpenOptions::new().append(true).open(&path).unwrap().write_all(&r31.as_bytes()[..r31.len() - 1]).unwrap();
        check("unterminated complete json waits for newline");
        OpenOptions::new().append(true).open(&path).unwrap().write_all(b"\n").unwrap();
        check("unterminated complete json finalized");

        let rewritten = String::from_utf8(std::fs::read(&path).unwrap()).unwrap().replace("\"task/", "\"tusk/");
        let mut rw = OpenOptions::new().write(true).open(&path).unwrap();
        rw.write_all(rewritten.as_bytes()).unwrap();
        drop(rw);
        check("rewritten in place same inode and size");

        std::fs::write(&path, row(500, 20)).unwrap();
        check("truncated");

        let fresh = td.join("next.jsonl");
        std::fs::write(&fresh, (700..720).map(|i| row(i, 20)).collect::<String>()).unwrap();
        std::fs::rename(&fresh, &path).unwrap();
        check("replaced via rename");

        std::fs::remove_file(&path).unwrap();
        assert!(tail_rows(&cache, &path, bound).is_empty());
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn tail_jsonl_cache_is_lru_bounded_and_reads_near_zero_on_warm_calls() {
        let td = tmp_dir("lru-pread");
        let path = td.join("big.jsonl");
        let pad = "q".repeat(1800);
        let cache = local_cache();
        {
            let mut f = File::create(&path).unwrap();
            for i in 0..1800usize {
                writeln!(f, "{}", serde_json::json!({"id": format!("r{i:04}"), "pad": pad})).unwrap();
            }
        }
        assert!(std::fs::metadata(&path).unwrap().len() > 3 * 1024 * 1024);

        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let cold = tail_rows(&cache, &path, MAX_FILE_TAIL_BYTES);
        let cold_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(!cold.is_empty());
        assert!(cold_rchar <= MAX_FILE_TAIL_BYTES as u64 + 4096, "cold read exceeded tail cap: {cold_rchar}B");

        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..10 {
            assert_eq!(tail_rows(&cache, &path, MAX_FILE_TAIL_BYTES).len(), cold.len());
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(warm_rchar < 4096, "10 warm tail_rows calls read {warm_rchar}B (expected < 4 KiB)");

        OpenOptions::new().append(true).open(&path).unwrap()
            .write_all((serde_json::json!({"id": "r_inc", "pad": "ok"}).to_string() + "\n").as_bytes()).unwrap();
        let r2 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let inc = tail_rows(&cache, &path, MAX_FILE_TAIL_BYTES);
        let inc_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r2);
        assert!(inc_rchar < 4096, "incremental append read {inc_rchar}B (expected < 4 KiB)");
        assert_eq!(inc.last().and_then(|r| r.get("id")).and_then(Value::as_str), Some("r_inc"));

        let small = td.join("small.jsonl");
        std::fs::write(&small, serde_json::json!({"id": "s1"}).to_string() + "\n").unwrap();
        let small_cache = local_cache();
        let cap = 4096usize;
        for b in 100..700usize {
            let _ = Tails { cache: &small_cache, cap }.rows(&small, b, Keep::Tasks);
            let c = small_cache.lock().unwrap();
            assert!(c.bytes <= cap, "tail cache holds {}B past its {cap}B budget", c.bytes);
            assert_eq!(c.bytes, c.map.values().map(|e| e.cost).sum::<usize>(), "tail cache byte count drifted from its entries");
        }
        assert!(small_cache.lock().unwrap().map.len() > 1, "a {cap}B budget holds several small tails");
        let _ = Tails { cache: &small_cache, cap }.rows(&path, MAX_FILE_TAIL_BYTES, Keep::Tasks);
        assert!(!small_cache.lock().unwrap().map.keys().any(|k| k.0 == path), "a tail bigger than the whole budget is not held");
        let _ = Tails { cache: &small_cache, cap: 0 }.rows(&small, 100, Keep::Tasks);
        assert_eq!(small_cache.lock().unwrap().bytes, 0, "a 0B budget holds nothing");
        let _ = std::fs::remove_dir_all(&td);
    }

    fn est_value(v: &Value) -> usize {
        32 + match v { Value::String(s) => s.len(), Value::Array(a) => a.iter().map(est_value).sum(), Value::Object(m) => est_row(m), _ => 0 }
    }

    fn est_row(m: &Row) -> usize { m.iter().map(|(k, v)| 40 + k.len() + est_value(v)).sum() }

    /// (entries, estimated row bytes) `cache` holds for files under `under`.
    fn fixture_tail_bytes(cache: &Mutex<TailCache>, under: &Path) -> (usize, usize) {
        let c = cache.lock().unwrap();
        c.map.iter().filter(|(k, _)| k.0.starts_with(under))
            .fold((0, 0), |(n, b), (_, e)| (n + 1, b + e.rows.iter().map(|r| est_row(r)).sum::<usize>()))
    }

    /// 462 rooms whose tails sum far past the tail-cache budget: the cache holds under
    /// `compaction.delegated_tail_cache_bytes`, and each seat's carry renders exactly what an unbounded cache renders.
    #[test]
    fn tail_cache_stays_under_its_byte_budget_and_renders_the_unbounded_carry() {
        let td = tmp_dir("budget");
        let (global, chat, fab) = (td.join("global"), td.join("chat"), td.join("fab"));
        for d in [&global, &chat, &fab] { std::fs::create_dir_all(d).unwrap(); }
        let chatter = "routine status chatter that no carry reads ".repeat(6);
        let mut raw = 0u64;
        for room in 0..462usize {
            let path = chat.join(format!("room-{room:03}.jsonl"));
            let mut f = File::create(&path).unwrap();
            for i in 0..40usize {
                let ts = format!("2026-12-08T{:02}:{:02}:{:02}Z", room % 24, i, room % 60);
                let who = ["seat-a", "seat-b", "seat-c"][i % 3];
                let row = match i % 10 {
                    3 => serde_json::json!({"id": format!("a{room:03}-{i:02}"), "from": "seat-a", "ts": ts, "text": format!("[ACT] @seat-b check module {room}/{i} {chatter}")}),
                    6 => serde_json::json!({"id": format!("k{room:03}-{i:02}"), "from": "seat-b", "ts": ts, "ack": format!("a{room:03}-{:02}", i - 3), "ackstate": "done", "evidence": {"reply": format!("r{room}"), "blob": chatter}, "text": format!("done {chatter}")}),
                    8 => serde_json::json!({"id": format!("c{room:03}-{i:02}"), "from": "seat-c", "ts": ts, "text": format!("[ACT] @seat-a review {room}/{i} {chatter}")}),
                    _ => serde_json::json!({"id": format!("m{room:03}-{i:02}"), "from": who, "ts": ts, "text": format!("{chatter} {room}/{i}"), "meta": {"pad": chatter}}),
                };
                writeln!(f, "{row}").unwrap();
            }
            raw += std::fs::metadata(&path).unwrap().len();
        }
        let cap = 256 * 1024usize;
        let with_cap = |bytes: usize| -> BTreeMap<String, Value> {
            BTreeMap::from([("compaction.delegated_tail_cache_bytes".to_string(), Value::from(bytes as u64))])
        };
        let (unbounded, bounded) = (with_cap(1 << 40), with_cap(cap));
        let cache = local_cache();
        let render = |settings: &BTreeMap<String, Value>, seat: &str| {
            let tails = Tails { cache: &cache, cap: tail_cache_cap(settings) };
            render_with(&tails, &global, &chat, &fab, settings, &BTreeMap::new(), &Map::new(), seat, 1 << 20).unwrap_or_default()
        };
        let (full_a, full_c) = (render(&unbounded, "seat-a"), render(&unbounded, "seat-c"));
        let (before_n, before_b) = fixture_tail_bytes(&cache, &td);
        let (small_a, small_c) = (render(&bounded, "seat-a"), render(&bounded, "seat-c"));
        let (after_n, after_b) = fixture_tail_bytes(&cache, &td);
        let counted = cache.lock().unwrap().bytes;
        assert!(counted <= cap, "tail cache counts {counted}B past its {cap}B budget");
        eprintln!("tail cache on 462 rooms ({raw}B raw): unbounded {before_n} entries {before_b}B; budget {cap}B -> {after_n} entries {after_b}B");
        assert!(full_a.contains("asker=seat-a actor=seat-b outcome=done") && full_c.contains("asker=seat-c to=seat-a outcome=owed"), "fixture renders asks: {}", &full_a[..full_a.len().min(600)]);
        assert_eq!(small_a, full_a, "seat-a carry under the budget differs from the unbounded carry");
        assert_eq!(small_c, full_c, "seat-c carry under the budget differs from the unbounded carry");
        assert!(after_b <= cap, "tail cache holds {after_b}B for the fixture, past its {cap}B budget");
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn render_for_seat_defers_git_verification_to_budgeted_newest_entries() {
        use std::process::Command;
        let td = tmp_dir("defer-git");
        let repo = td.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .current_dir(&repo)
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "initial"]);
        let head_sha = git(&["rev-parse", "HEAD"]);
        git(&["update-ref", LANDED_REF, &head_sha]);

        let global = td.join("global");
        let chat = td.join("chat");
        let fab = td.join("fab");
        std::fs::create_dir_all(&global).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(&fab).unwrap();

        // Write 260 older done tasks with distinct non-existent SHAs sorting alphabetically BEFORE
        // the single newest done task carrying the real landed HEAD SHA. On unmodified origin/main,
        // collect_tasks eagerly spawns git for all 260 older tasks BEFORE sorting/truncating to the
        // 600B budget, exhausting GIT_TOTAL_BUDGET_SECS (0.50s) and starving the newest task!
        {
            let mut f = File::create(global.join("follow.jsonl")).unwrap();
            for i in 0..260usize {
                let fake_sha = format!("{:040x}", i + 1);
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({
                        "id": format!("task/a-{i:04}"),
                        "ev": "close",
                        "owner": "seat-a",
                        "state": "done",
                        "landed": {"sha": fake_sha},
                        "closed": {"at": 1_700_000_000.0 + i as f64, "by": "seat-a", "why": "old task"},
                    })
                )
                .unwrap();
            }
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "id": "task/z-newest",
                    "ev": "close",
                    "owner": "seat-a",
                    "state": "done",
                    "landed": {"sha": head_sha},
                    "closed": {"at": 1_796_000_000.0, "by": "seat-a", "why": "newest real land"},
                })
            )
            .unwrap();
        }

        let mut payload = Map::new();
        payload.insert("cwd".into(), Value::String(repo.to_string_lossy().into_owned()));
        let t0 = Instant::now();
        let rendered = render_for_seat(
            &global,
            &chat,
            &fab,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &payload,
            "seat-a",
            600,
        )
        .expect("delegated projection renders");
        let elapsed = t0.elapsed();

        assert!(
            rendered.contains("task/z-newest") && rendered.contains(&format!("[sha {head_sha} verified]")),
            "newest landed task must be verified (not starved by 260 omitted older tasks): {rendered}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(350),
            "deferred git verification should not burn 500ms budget on omitted old tasks (took {elapsed:?})"
        );
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn land_verifier_uses_git_no_lazy_fetch_env_instead_of_git_244_cli_flag() {
        assert!(!GIT_PREFIX_ARGS.contains(&"--no-lazy-fetch"));
        assert!(GIT_PREFIX_ARGS.contains(&"--no-replace-objects"));
        let td = tmp_dir("no-lazy-env");
        match run_git_bounded_ex(
            &td.to_string_lossy(),
            &["-c", "alias.envchk=!printf %s \"$GIT_NO_LAZY_FETCH\"", "envchk"],
            2.0,
        ) {
            GitRun::Exited(0, out) => assert_eq!(out, "1", "run_git_bounded_ex must export GIT_NO_LAZY_FETCH=1"),
            GitRun::Exited(rc, out) => panic!("git envchk exited {rc}: {out:?}"),
            GitRun::OutOfTime => panic!("git envchk timed out"),
            GitRun::Failed => panic!("git envchk failed to spawn"),
        }
        let _ = std::fs::remove_dir_all(&td);
    }

    #[test]
    fn g2_tails_rows_settled_fast_path_skips_reads_and_invalidates_on_append_or_shrink() {
        let td = tmp_dir("settled-fast-path");
        let log = td.join("room.jsonl");
        {
            let mut f = std::fs::File::create(&log).unwrap();
            let pad = "a".repeat(1200);
            for i in 0..260 {
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({"id": format!("r-{i}"), "from": "seat-a", "ack": true, "acks": [format!("a-{i}")], "text": &pad, "ts": "2026-12-18T12:00:00Z"})
                )
                .unwrap();
            }
        }
        let file_len = std::fs::metadata(&log).unwrap().len();
        assert!(file_len > 300_000);
        let cache = Mutex::new(TailCache::default());
        let tails = Tails { cache: &cache, cap: DEFAULT_TAIL_CACHE_BYTES };

        // Cold load.
        let first = tails.rows(&log, MAX_FILE_TAIL_BYTES, Keep::Chat);
        assert_eq!(first.len(), 260);

        // Advance clock past the 2s settle window so repeated calls hit the 0-read settled stat fast path.
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for _ in 0..10 {
            let hit = tails.rows(&log, MAX_FILE_TAIL_BYTES, Keep::Chat);
            assert_eq!(hit.len(), 260);
        }
        let settled_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        assert!(
            settled_bytes < 2048,
            "10 settled unchanged Tails::rows calls must read 0 file bytes, read {settled_bytes} B"
        );

        // Append 1 new row: incremental delta read must be >10x smaller than file_len.
        {
            let mut f = OpenOptions::new().append(true).open(&log).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({"id": "r-new", "from": "seat-a", "ack": true, "acks": ["a-new"], "text": "newly appended", "ts": "2026-12-18T12:01:00Z"})
            )
            .unwrap();
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let grew = tails.rows(&log, MAX_FILE_TAIL_BYTES, Keep::Chat);
        let append_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r1);
        assert_eq!(grew.len(), 261);
        assert!(
            append_bytes * 10 < file_len,
            "append Tails::rows must read <1/10 of file ({file_len} B), read {append_bytes} B"
        );

        // Truncate/rewrite: cache must invalidate and reload fresh rows.
        std::fs::write(
            &log,
            "{\"id\":\"r-reset\",\"from\":\"seat-a\",\"ack\":true,\"acks\":[\"a-reset\"],\"text\":\"reset\",\"ts\":\"2026-12-18T12:02:00Z\"}\n",
        )
        .unwrap();
        let shrunk = tails.rows(&log, MAX_FILE_TAIL_BYTES, Keep::Chat);
        assert_eq!(shrunk.len(), 1);
        assert_eq!(shrunk[0].get("text").and_then(Value::as_str), Some("reset"));

        let _ = std::fs::remove_dir_all(&td);
    }
}
