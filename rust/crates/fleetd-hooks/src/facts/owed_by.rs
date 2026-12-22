//! One reading serves both: the due refocus prompt reads it fresh (or within `refocus.owed_cache_s`) on the answer
//! path, once every `refocus.every_turns` prompts; the every-prompt `[fleet state]` count reads the last reading of
//! any age and, when it is older than `refocus.owed_cache_s`, refreshes it on a thread of its own, off the answer
//! path, so a typed prompt pays the chat, meld, land and git reads only when the seat has never been read.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use fleetd_chat::pending::{epoch as chat_epoch, Pending, ProjectionCache};
use fleetd_chat::store::ChatStore;
use fleetd_infra::time::ago_words;
use serde_json::Value;

/// Asks, melds and tips that wait on one seat, each already rendered as a short clause.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct OwedBy {
    pub asks: Vec<String>,
    pub melds: Vec<String>,
    pub tips: Vec<String>,
    /// True when the pending land queue directory was read cleanly (empty or populated); false when unread/corrupt,
    /// so `line` never asserts "not requeued" on terminal `land_runs` evidence alone.
    pub queue_checked: bool,
}

impl OwedBy {
    pub(crate) fn count(&self) -> usize {
        self.asks.len() + self.melds.len() + self.tips.len()
    }

    /// The `[fleet owed]` line, at most `max_chars` characters; None when nothing waits.
    pub(crate) fn line(&self, max_chars: usize) -> Option<String> {
        if self.count() == 0 || max_chars == 0 {
            return None;
        }
        let part = |what: &str, items: &[String]| -> Option<String> {
            (!items.is_empty()).then(|| {
                let shown: Vec<&str> = items.iter().take(3).map(String::as_str).collect();
                let more = if items.len() > 3 { format!(" (+{} more)", items.len() - 3) } else { String::new() };
                format!("{} {what}: {}{more}", items.len(), shown.join("; "))
            })
        };
        let tips_label = if self.queue_checked {
            "tips red or conflicted, not requeued (land_runs, tickets, Git, retirement receipts)"
        } else {
            "tips red or conflicted (queue unread; land_runs, Git, retirement receipts)"
        };
        let parts: Vec<String> = [
            part("asks you sent, unanswered (fleet chat pending)", &self.asks),
            part("melds waiting on you (fleet chat meld status)", &self.melds),
            part(tips_label, &self.tips),
        ]
        .into_iter()
        .flatten()
        .collect();
        let line = format!(
            "[fleet owed] {} waiting on you, started or sent by you: {}. Each stays yours until you chase, reroute or close it.",
            self.count(),
            parts.join(" | ")
        );
        Some(clip(&line, max_chars))
    }
}

fn clip(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
        None => text.to_string(),
    }
}

const FOLLOW_LAND_RUNS_KEY: &str = "release.follow.land_runs";
const FOLLOW_LAND_RUNS_LEGACY: &str = "release.follow.land_runs";
const FOLLOW_REPO_KEY: &str = "release.follow.repo";
const FOLLOW_REPO_LEGACY: &str = "release.follow.repo";

/// A setting as the call sees it now: the fleet global's `settings.json` (via the shared stat-validated
/// `live_settings_doc` cache) over the call's loaded settings.
fn setting(global_dir: &Path, settings: &BTreeMap<String, Value>, key: &str) -> Option<Value> {
    super::seat::live_settings_doc(global_dir)
        .and_then(|v| v.get(key).cloned())
        .or_else(|| settings.get(key).cloned())
}

fn setting_alias(global_dir: &Path, settings: &BTreeMap<String, Value>, key: &str, legacy: &str) -> Option<Value> {
    super::seat::live_settings_doc(global_dir)
        .and_then(|v| v.get(key).or_else(|| v.get(legacy)).cloned())
        .or_else(|| settings.get(key).or_else(|| settings.get(legacy)).cloned())
}

fn int(global_dir: &Path, settings: &BTreeMap<String, Value>, key: &str, default: i64) -> i64 {
    setting(global_dir, settings, key).and_then(|v| v.as_i64()).unwrap_or(default)
}

/// One seat's reading under its global dir, with the epoch second it was read.
type OwedCache = Mutex<HashMap<(PathBuf, String), (f64, OwedBy)>>;

fn cache() -> &'static OwedCache {
    static CACHE: OnceLock<OwedCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn projection() -> &'static ProjectionCache {
    static CACHE: OnceLock<ProjectionCache> = OnceLock::new();
    CACHE.get_or_init(ProjectionCache::new)
}

/// The `[fleet state]` count: delegates to [`owed_by`] so neither a cold start nor an expired
/// reading blocks the `UserPromptSubmit` answer path when `refocus.owed_cache_s > 0`.
pub(crate) fn count_for_state(
    global_dir: &Path,
    chat_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    seat: &str,
    now: f64,
) -> usize {
    owed_by(global_dir, chat_dir, settings, environ, seat, now).count()
}

/// The seats whose reading a refresh thread is taking now, so a burst of prompts starts one.
fn refreshing() -> &'static Mutex<std::collections::HashSet<(PathBuf, String)>> {
    static BUSY: OnceLock<Mutex<std::collections::HashSet<(PathBuf, String)>>> = OnceLock::new();
    BUSY.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

#[cfg(test)]
fn refresh_done_signal() -> &'static (Mutex<u64>, std::sync::Condvar) {
    static SIG: OnceLock<(Mutex<u64>, std::sync::Condvar)> = OnceLock::new();
    SIG.get_or_init(|| (Mutex::new(0), std::sync::Condvar::new()))
}

fn spawn_refresh(
    global_dir: &Path,
    chat_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    seat: &str,
    now: f64,
) {
    let key = (global_dir.to_path_buf(), seat.to_string());
    let first = refreshing().lock().map(|mut g| g.insert(key.clone())).unwrap_or(false);
    if !first {
        return;
    }
    let (g, c, s, e, seat_owned) = (
        global_dir.to_path_buf(),
        chat_dir.to_path_buf(),
        settings.clone(),
        environ.clone(),
        seat.to_string(),
    );
    let spawned = std::thread::Builder::new().name("owed-by-refresh".into()).spawn(move || {
        let read = read_uncached(&g, &c, &s, &e, &seat_owned, now);
        if let Ok(mut held) = cache().lock() {
            if held.len() >= 64 {
                held.clear();
            }
            held.insert((g.clone(), seat_owned.clone()), (now, read));
        }
        if let Ok(mut busy) = refreshing().lock() {
            busy.remove(&(g, seat_owned));
        }
        #[cfg(test)]
        {
            let (mu, cv) = refresh_done_signal();
            if let Ok(mut n) = mu.lock() {
                *n = n.wrapping_add(1);
                cv.notify_all();
            }
        }
    });
    if spawned.is_err() {
        if let Ok(mut busy) = refreshing().lock() {
            busy.remove(&key);
        }
    }
}

/// What waits on `seat` at `now` (epoch seconds), reused for `refocus.owed_cache_s` per seat and global dir.
///
/// When `refocus.owed_cache_s > 0` (the live default), neither a cold cache (after a front restart) nor a
/// stale entry blocks the `UserPromptSubmit` answer path on synchronous chat/meld/`git cherry` work: it
/// returns the held reading (or empty on a cold miss) immediately and refreshes once on `"owed-by-refresh"`.
/// Setting `refocus.owed_cache_s = 0` keeps a synchronous uncached read for deterministic tests.
pub(crate) fn owed_by(
    global_dir: &Path,
    chat_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    seat: &str,
    now: f64,
) -> OwedBy {
    let seat = seat.trim();
    if seat.is_empty() {
        return OwedBy::default();
    }
    let ttl = int(global_dir, settings, "refocus.owed_cache_s", 60).max(0) as f64;
    if ttl == 0.0 {
        return read_uncached(global_dir, chat_dir, settings, environ, seat, now);
    }
    let key = (global_dir.to_path_buf(), seat.to_string());
    let held = cache().lock().ok().and_then(|g| g.get(&key).cloned());
    match held {
        Some((at, reading)) if at <= now && now - at < ttl => reading,
        Some((_, reading)) => {
            spawn_refresh(global_dir, chat_dir, settings, environ, seat, now);
            reading
        }
        None => {
            spawn_refresh(global_dir, chat_dir, settings, environ, seat, now);
            OwedBy::default()
        }
    }
}

pub(crate) fn read_uncached(
    global_dir: &Path,
    chat_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    seat: &str,
    now: f64,
) -> OwedBy {
    let store = ChatStore::new(chat_dir, global_dir);
    let chat_settings = fleetd_chat::settings::Settings::new(global_dir);
    let shown = Pending { store: &store, settings: &chat_settings }.pending_cached(projection(), seat, None, Some(now));
    let asks = shown
        .items
        .iter()
        .filter(|it| it.owed)
        .map(|it| {
            let id: String = it.id.chars().take(8).collect();
            let waited = chat_epoch(it.ts.as_ref()).map(|t| format!(" {}", ago_words(now as i64 - t))).unwrap_or_default();
            format!("{id} → {}{waited}", it.to)
        })
        .collect();
    let take_after = chat_settings.int("meld.converge_entry_window_s").max(0);
    let melds = fleetd_chat::meld::owed_melds(&store, &chat_settings, seat, take_after, now as i64)
        .into_iter()
        .map(|m| format!("{} ({}, {})", m.room, m.why, ago_words(m.waited_m * 60)))
        .collect();
    let (tips, queue_checked) = red_tips_with_status(global_dir, settings, environ, seat, now);
    OwedBy { asks, melds, tips, queue_checked }
}

/// Lanes whose newest row of `seat`'s in the land door's record is red, conflict or error, older than
/// `refocus.owed_tip_after_s`, and not superseded by a newer pending ticket in the live land queue or settled on main.
#[cfg(test)]
fn red_tips(global_dir: &Path, settings: &BTreeMap<String, Value>, environ: &BTreeMap<String, String>, seat: &str, now: f64) -> Vec<String> {
    red_tips_with_status(global_dir, settings, environ, seat, now).0
}

fn red_tips_with_status(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    seat: &str,
    now: f64,
) -> (Vec<String>, bool) {
    let after = int(global_dir, settings, "refocus.owed_tip_after_s", 1800);
    if after <= 0 {
        return (Vec::new(), true);
    }
    let raw = setting_alias(global_dir, settings, FOLLOW_LAND_RUNS_KEY, FOLLOW_LAND_RUNS_LEGACY)
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "~/.local/state/current-land/land_runs.jsonl".to_string());
    let Some(path) = expand_home(&raw, environ) else { return (Vec::new(), true) };
    let tail = int(global_dir, settings, "land.late.run_tail_bytes", 524_288).max(4096) as u64;
    let Some(seat_rows) = read_land_runs_for_seat(&path, tail, seat) else { return (Vec::new(), true) };
    let red: Vec<(String, String, String, i64)> = seat_rows
        .into_iter()
        .filter(|(_, _, outcome, ts)| matches!(outcome.as_str(), "red" | "conflict" | "error") && *ts > 0 && now as i64 - *ts >= after)
        .collect();
    if red.is_empty() {
        return (Vec::new(), true);
    }
    let queue_dir = environ
        .get("LAND_QUEUE_DIR")
        .filter(|v| !v.is_empty())
        .and_then(|v| expand_home(v, environ))
        .or_else(|| path.parent().map(Path::to_path_buf));
    let pending_opt = queue_dir.as_deref().and_then(read_pending_tickets_cached);
    let queue_checked = pending_opt.is_some();
    let pending = pending_opt.unwrap_or_default();
    // Cheap in-memory pending-queue filter BEFORE any git work:
    // (a) a newer pending ticket by `seat` on the same lane, or
    // (b) a newer pending ticket carrying the exact same tip SHA on any lane.
    let still_red: Vec<(String, String, String, i64)> = red
        .into_iter()
        .filter(|(lane, tip, _, ts)| {
            !pending.iter().any(|t| {
                t.enqueued_s >= *ts
                    && ((t.seat.as_deref() == Some(seat) && t.lane.as_deref() == Some(lane.as_str()))
                        || (!tip.is_empty() && t.tip.eq_ignore_ascii_case(tip)))
            })
        })
        .collect();
    if still_red.is_empty() {
        return (Vec::new(), queue_checked);
    }
    let settled = settled_tips(global_dir, settings, environ, &still_red, &pending, seat, now);
    let mut out: Vec<(i64, String)> = still_red
        .into_iter()
        .filter(|(lane, tip, _, _)| !settled.contains(&(lane.clone(), tip.clone())))
        .map(|(lane, _, outcome, ts)| (ts, format!("{lane} {outcome} {}", ago_words(now as i64 - ts))))
        .collect();
    out.sort();
    (out.into_iter().map(|(_, s)| s).collect(), queue_checked)
}

/// The trunk the land door pushes, as the land checkout's remote-tracking ref (powercompact/delegated.rs LANDED_REF).
const MAIN_REF: &str = "refs/remotes/origin/main";
const LAND_RUNS_CACHE_CAP: usize = 8;
const PENDING_TICKETS_CACHE_CAP: usize = 8;
const MAIN_REVLIST_CACHE_CAP: usize = 16;
const MAIN_REVLIST_MAX_COMMITS: usize = 20_000;
const PENDING_REVLIST_MAX_COMMITS: usize = 5000;
const CARRIED_CACHE_CAP: usize = 2048;
const ANCESTRY_CACHE_CAP: usize = 2048;
const BRANCH_STATE_CACHE_CAP: usize = 8;
const BRANCH_STATE_MAX_REFS: usize = 8192;
const BRANCH_STATE_MAX_WORKTREES: usize = 2048;
const WALK_MAX_DEPTH: usize = 16;
const WALK_MAX_ENTRIES: usize = 16_384;

/// A full object id, SHA-1 or SHA-256, lower-case hex: what `git cherry` resolves.
fn is_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct FileStat {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileStat {
    fn from_meta(md: &std::fs::Metadata) -> Self {
        Self {
            dev: md.dev(),
            ino: md.ino(),
            len: md.len(),
            mtime: md.mtime(),
            mtime_nsec: md.mtime_nsec(),
            ctime: md.ctime(),
            ctime_nsec: md.ctime_nsec(),
        }
    }

    fn feed(&self, h: &mut fleetd_infra::crypto::Sha256Run) {
        h.update(&self.dev.to_le_bytes());
        h.update(&self.ino.to_le_bytes());
        h.update(&self.len.to_le_bytes());
        h.update(&self.mtime.to_le_bytes());
        h.update(&self.mtime_nsec.to_le_bytes());
        h.update(&self.ctime.to_le_bytes());
        h.update(&self.ctime_nsec.to_le_bytes());
    }
}

struct LandRunsEntry {
    tick: u64,
    stamp: FileStat,
    by_seat: HashMap<String, Vec<(String, String, String, i64)>>,
}
fleetd_infra::heap_size!(LandRunsEntry; by_seat);

#[derive(Default)]
struct LandRunsCache {
    tick: u64,
    entries: HashMap<(PathBuf, u64), LandRunsEntry>,
}

struct MainRevlistEntry {
    tick: u64,
    since_ts: i64,
    commits: Vec<(String, Vec<String>)>,
}
fleetd_infra::heap_size!(MainRevlistEntry; commits);

#[derive(Default)]
struct MainRevlistCache {
    tick: u64,
    entries: HashMap<(PathBuf, String), MainRevlistEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirStat {
    Missing,
    Dir(FileStat),
}

#[derive(Clone, Debug)]
struct CachedPendingTicket {
    tip: String,
    seat: Option<String>,
    lane: Option<String>,
    enqueued_s: i64,
}
fleetd_infra::heap_size!(CachedPendingTicket; tip, seat, lane);

struct PendingTicketsEntry {
    tick: u64,
    stamp: (DirStat, DirStat),
    tickets: Vec<CachedPendingTicket>,
}
fleetd_infra::heap_size!(PendingTicketsEntry; tickets);

#[derive(Default)]
struct PendingTicketsCache {
    tick: u64,
    entries: HashMap<PathBuf, PendingTicketsEntry>,
}

#[derive(Default)]
struct CarriedCache {
    tick: u64,
    entries: HashMap<(PathBuf, String, String), (u64, bool)>,
}

#[derive(Default)]
struct AncestryCache {
    tick: u64,
    entries: HashMap<(PathBuf, String, String), (u64, bool)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BranchStateStamp {
    common_dir: PathBuf,
    gitdir: PathBuf,
    packed_refs: Option<FileStat>,
    config: Option<FileStat>,
    worktree_config: Option<FileStat>,
    tree_hash: String,
}
fleetd_infra::heap_size!(BranchStateStamp; common_dir, gitdir, tree_hash);

struct BranchStateEntry {
    tick: u64,
    stamp: BranchStateStamp,
    refs: HashMap<String, String>,
    checked_out: HashSet<String>,
}
fleetd_infra::heap_size!(BranchStateEntry; stamp, refs, checked_out);

#[derive(Default)]
struct BranchStateCache {
    tick: u64,
    entries: HashMap<(PathBuf, PathBuf), BranchStateEntry>,
}

fn land_runs_cache() -> &'static Mutex<LandRunsCache> {
    static CACHE: OnceLock<Mutex<LandRunsCache>> = OnceLock::new();
    ensure_heap_registered();
    CACHE.get_or_init(|| Mutex::new(LandRunsCache::default()))
}

fn pending_tickets_cache() -> &'static Mutex<PendingTicketsCache> {
    static CACHE: OnceLock<Mutex<PendingTicketsCache>> = OnceLock::new();
    ensure_heap_registered();
    CACHE.get_or_init(|| Mutex::new(PendingTicketsCache::default()))
}

fn main_revlist_cache() -> &'static Mutex<MainRevlistCache> {
    static CACHE: OnceLock<Mutex<MainRevlistCache>> = OnceLock::new();
    ensure_heap_registered();
    CACHE.get_or_init(|| Mutex::new(MainRevlistCache::default()))
}

fn carried_cache() -> &'static Mutex<CarriedCache> {
    static CACHE: OnceLock<Mutex<CarriedCache>> = OnceLock::new();
    ensure_heap_registered();
    CACHE.get_or_init(|| Mutex::new(CarriedCache::default()))
}

fn ancestry_cache() -> &'static Mutex<AncestryCache> {
    static CACHE: OnceLock<Mutex<AncestryCache>> = OnceLock::new();
    ensure_heap_registered();
    CACHE.get_or_init(|| Mutex::new(AncestryCache::default()))
}

fn branch_state_cache() -> &'static Mutex<BranchStateCache> {
    static CACHE: OnceLock<Mutex<BranchStateCache>> = OnceLock::new();
    ensure_heap_registered();
    CACHE.get_or_init(|| Mutex::new(BranchStateCache::default()))
}

fn ensure_heap_registered() {
    static ONCE: OnceLock<()> = OnceLock::new();
    ONCE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r_land = fleetd_infra::heap::Reading::new(
                "hooks.owed_by.land_runs",
                "facts/owed_by.rs:land_runs_cache",
                "stat-keyed land_runs.jsonl tail cache",
            )
            .bound(LAND_RUNS_CACHE_CAP)
            .read(land_runs_cache(), |r, st| r.of(st.entries.len(), &st.entries));
            let r_pending = fleetd_infra::heap::Reading::new(
                "hooks.owed_by.pending_tickets",
                "facts/owed_by.rs:pending_tickets_cache",
                "dir-stat-keyed land queue pending tickets cache",
            )
            .bound(PENDING_TICKETS_CACHE_CAP)
            .read(pending_tickets_cache(), |r, st| r.of(st.entries.len(), &st.entries));
            let r_rev = fleetd_infra::heap::Reading::new(
                "hooks.owed_by.main_revlist",
                "facts/owed_by.rs:main_revlist_cache",
                "origin/main rev-list cache",
            )
            .bound(MAIN_REVLIST_CACHE_CAP)
            .read(main_revlist_cache(), |r, st| r.of(st.entries.len(), &st.entries));
            let r_carried = fleetd_infra::heap::Reading::new(
                "hooks.owed_by.carried",
                "facts/owed_by.rs:carried_cache",
                "immutable (main_sha, tip) carried-on-main cache (git merge-tree, git cherry)",
            )
            .bound(CARRIED_CACHE_CAP)
            .read(carried_cache(), |r, st| r.of(st.entries.len(), &st.entries));
            let r_ancestry = fleetd_infra::heap::Reading::new(
                "hooks.owed_by.ancestry",
                "facts/owed_by.rs:ancestry_cache",
                "immutable (red_tip, pending_tip) commit ancestry cache",
            )
            .bound(ANCESTRY_CACHE_CAP)
            .read(ancestry_cache(), |r, st| r.of(st.entries.len(), &st.entries));
            let r_branch = fleetd_infra::heap::Reading::new(
                "hooks.owed_by.branch_state",
                "facts/owed_by.rs:branch_state_cache",
                "ref-stamped for-each-ref + worktree cache",
            )
            .bound(BRANCH_STATE_CACHE_CAP)
            .read(branch_state_cache(), |r, st| r.of(st.entries.len(), &st.entries));
            Some(vec![r_land, r_pending, r_rev, r_carried, r_ancestry, r_branch])
        });
    });
}

fn stat_dir_no_symlink(path: &Path) -> Option<DirStat> {
    match std::fs::symlink_metadata(path) {
        Ok(md) if !md.file_type().is_symlink() && md.is_dir() => Some(DirStat::Dir(FileStat::from_meta(&md))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(DirStat::Missing),
        _ => None,
    }
}

fn evict_pending_tickets_dir(queue_dir: &Path) {
    let mut cache = pending_tickets_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.entries.remove(queue_dir);
}

/// Pending tickets waiting in `queue_dir` (`tickets/` with no matching `results/` entry), read through the door's
/// own ticket reader (`fleetd_gates::land::door::shadow::pending_tickets`) and keyed on both directories' stats.
/// Returns `Some(vec)` when the queue was read cleanly (empty when `tickets/` does not exist yet), and `None` when
/// `tickets/` or `results/` is unreadable, a symlink, or corrupted.
fn read_pending_tickets_cached(queue_dir: &Path) -> Option<Vec<CachedPendingTicket>> {
    let tickets_dir = queue_dir.join("tickets");
    let results_dir = queue_dir.join("results");
    let Some(t_stat) = stat_dir_no_symlink(&tickets_dir) else {
        evict_pending_tickets_dir(queue_dir);
        return None;
    };
    let Some(r_stat) = stat_dir_no_symlink(&results_dir) else {
        evict_pending_tickets_dir(queue_dir);
        return None;
    };
    let stamp = (t_stat, r_stat);
    {
        let mut cache = pending_tickets_cache().lock().unwrap_or_else(|e| e.into_inner());
        let hit = cache.entries.get(queue_dir).is_some_and(|e| e.stamp == stamp);
        if hit {
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            if let Some(entry) = cache.entries.get_mut(queue_dir) {
                entry.tick = tick;
                return Some(entry.tickets.clone());
            }
        }
    }
    let tickets: Vec<CachedPendingTicket> = match t_stat {
        DirStat::Missing => Vec::new(),
        DirStat::Dir(_) => match fleetd_gates::land::door::shadow::pending_tickets(queue_dir) {
            Ok(raw) => raw
                .into_iter()
                .map(|t| CachedPendingTicket {
                    tip: t.tip.to_ascii_lowercase(),
                    seat: t.seat,
                    lane: t.lane,
                    enqueued_s: (t.enqueued_ns / 1_000_000_000) as i64,
                })
                .collect(),
            Err(_) => {
                evict_pending_tickets_dir(queue_dir);
                return None;
            }
        },
    };
    let stable = stat_dir_no_symlink(&tickets_dir) == Some(t_stat) && stat_dir_no_symlink(&results_dir) == Some(r_stat);
    if stable {
        let mut cache = pending_tickets_cache().lock().unwrap_or_else(|e| e.into_inner());
        if !cache.entries.contains_key(queue_dir) && cache.entries.len() >= PENDING_TICKETS_CACHE_CAP {
            if let Some(oldest) = cache.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                cache.entries.remove(&oldest);
            }
        }
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.insert(queue_dir.to_path_buf(), PendingTicketsEntry { tick, stamp, tickets: tickets.clone() });
    }
    Some(tickets)
}

fn evict_land_runs_path(path: &Path) {
    let mut cache = land_runs_cache().lock().unwrap_or_else(|e| e.into_inner());
    cache.entries.retain(|(p, _), _| p != path);
}

/// Newest row per lane for `seat` from `path`'s last `tail` bytes, stat-cached across seats so unchanged
/// `land_runs.jsonl` pays 0 file reads and 0 JSON parses. Fails closed on symlinks, non-files, or errors.
fn read_land_runs_for_seat(path: &Path, tail: u64, seat: &str) -> Option<Vec<(String, String, String, i64)>> {
    let md = match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_file() => md,
        _ => {
            evict_land_runs_path(path);
            return None;
        }
    };
    let stamp = FileStat::from_meta(&md);
    let key = (path.to_path_buf(), tail);
    {
        let mut cache = land_runs_cache().lock().unwrap_or_else(|e| e.into_inner());
        let hit = cache.entries.get(&key).is_some_and(|e| e.stamp == stamp);
        if hit {
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            if let Some(entry) = cache.entries.get_mut(&key) {
                entry.tick = tick;
                return Some(entry.by_seat.get(seat).cloned().unwrap_or_default());
            }
        }
    }
    let mut file = match fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(_) => {
            evict_land_runs_path(path);
            return None;
        }
    };
    let Ok(fmd) = file.metadata() else {
        evict_land_runs_path(path);
        return None;
    };
    if !fmd.file_type().is_file() {
        evict_land_runs_path(path);
        return None;
    }
    let actual_stamp = FileStat::from_meta(&fmd);
    let len = fmd.len();
    let cut = len > tail;
    if cut && file.seek(SeekFrom::Start(len - tail)).is_err() {
        evict_land_runs_path(path);
        return None;
    }
    let mut buf = Vec::with_capacity(len.min(tail) as usize);
    if (&mut file).take(tail).read_to_end(&mut buf).is_err() {
        evict_land_runs_path(path);
        return None;
    }
    let raw_text = String::from_utf8_lossy(&buf);
    let text = if cut { raw_text.split_once('\n').map(|(_, rest)| rest).unwrap_or("") } else { raw_text.as_ref() };
    let mut per_seat: HashMap<String, BTreeMap<String, (String, String, i64)>> = HashMap::new();
    for line in text.lines() {
        let Ok(Value::Object(row)) = fleetd_infra::json::decode::<Value>(line.trim().as_bytes()) else { continue };
        let Some(row_seat) = row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let Some(lane) = row.get("lane").and_then(Value::as_str).filter(|l| !l.is_empty()) else { continue };
        let outcome = row.get("outcome").and_then(Value::as_str).unwrap_or("").to_string();
        let tip = row.get("tip").and_then(Value::as_str).unwrap_or("").to_string();
        let ts = chat_epoch(row.get("ts")).unwrap_or(0);
        per_seat.entry(row_seat.to_string()).or_default().insert(lane.to_string(), (tip, outcome, ts));
    }
    let by_seat: HashMap<String, Vec<(String, String, String, i64)>> = per_seat
        .into_iter()
        .map(|(s, lanes)| (s, lanes.into_iter().map(|(lane, (tip, outcome, ts))| (lane, tip, outcome, ts)).collect()))
        .collect();
    let result = by_seat.get(seat).cloned().unwrap_or_default();
    let stable = std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .is_some_and(|m| FileStat::from_meta(&m) == actual_stamp);
    if stable {
        let mut cache = land_runs_cache().lock().unwrap_or_else(|e| e.into_inner());
        if !cache.entries.contains_key(&key) && cache.entries.len() >= LAND_RUNS_CACHE_CAP {
            if let Some(oldest) = cache.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                cache.entries.remove(&oldest);
            }
        }
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        cache.entries.insert(key, LandRunsEntry { tick, stamp: actual_stamp, by_seat });
    }
    Some(result)
}

fn ported_tips(value: &str) -> impl Iterator<Item = &str> {
    value.strip_suffix(')')
        .and_then(|s| s.split_once(" ("))
        .filter(|(author, _)| !author.trim().is_empty())
        .into_iter()
        .flat_map(|(_, ids)| ids.split(','))
        .map(str::trim)
        .filter(|id| is_oid(id) || (id.len() == 10 && id.bytes().all(|b| b.is_ascii_hexdigit())))
}

#[cfg(test)]
thread_local! {
    static OWED_BY_GIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OWED_BY_CHERRY_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn git_run(repo_s: &str, args: &[&str], timeout_s: f64) -> super::git::GitRun {
    #[cfg(test)]
    {
        OWED_BY_GIT_CALLS.with(|c| c.set(c.get() + 1));
        if args.first() == Some(&"cherry") {
            OWED_BY_CHERRY_CALLS.with(|c| c.set(c.get() + 1));
        }
    }
    super::git::run_git_bounded_ex(repo_s, args, timeout_s)
}

fn parse_revlist_commits(out: &str) -> Vec<(String, Vec<String>)> {
    let mut commits = Vec::new();
    for line in out.split_inclusive('\n') {
        let Some((sha, credits)) = line.strip_suffix('\n').and_then(|l| l.split_once('\0')) else { continue };
        if !is_oid(sha) {
            continue;
        }
        let ported: Vec<String> = credits.split('\0').flat_map(ported_tips).map(str::to_owned).collect();
        commits.push((sha.to_owned(), ported));
    }
    commits
}

fn revlist_main_cached(
    repo_s: &str,
    dirs: Option<&(PathBuf, PathBuf)>,
    main_sha: Option<&str>,
    since_ts: i64,
) -> Option<Vec<(String, Vec<String>)>> {
    use super::git::GitRun;
    if let (Some((_, common_dir)), Some(sha)) = (dirs, main_sha) {
        let key = (common_dir.clone(), sha.to_owned());
        {
            let mut cache = main_revlist_cache().lock().unwrap_or_else(|e| e.into_inner());
            let hit = cache.entries.get(&key).is_some_and(|e| e.since_ts <= since_ts);
            if hit {
                cache.tick = cache.tick.wrapping_add(1);
                let tick = cache.tick;
                if let Some(entry) = cache.entries.get_mut(&key) {
                    entry.tick = tick;
                    return Some(entry.commits.clone());
                }
            }
        }
        let since = format!("--since={since_ts}");
        let format = "--format=%H%x00%(trailers:key=Part-Author,valueonly,unfold,separator=%x00)";
        let GitRun::Exited(0, out) = git_run(repo_s, &["rev-list", "--no-commit-header", format, &since, sha], 2.0) else {
            return None;
        };
        let commits = parse_revlist_commits(&out);
        if commits.len() <= MAIN_REVLIST_MAX_COMMITS {
            let mut cache = main_revlist_cache().lock().unwrap_or_else(|e| e.into_inner());
            if !cache.entries.contains_key(&key) && cache.entries.len() >= MAIN_REVLIST_CACHE_CAP {
                if let Some(oldest) = cache.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                    cache.entries.remove(&oldest);
                }
            }
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            cache.entries.insert(key, MainRevlistEntry { tick, since_ts, commits: commits.clone() });
        }
        return Some(commits);
    }
    let since = format!("--since={since_ts}");
    let format = "--format=%H%x00%(trailers:key=Part-Author,valueonly,unfold,separator=%x00)";
    let GitRun::Exited(0, out) = git_run(repo_s, &["rev-list", "--no-commit-header", format, &since, MAIN_REF], 2.0) else {
        return None;
    };
    Some(parse_revlist_commits(&out))
}

fn parse_cherry_carried(out: &str) -> bool {
    let mut saw_minus = false;
    let mut saw_plus = false;
    for l in out.lines() {
        let l = l.trim_start();
        saw_minus |= l.starts_with('-');
        saw_plus |= l.starts_with('+');
    }
    saw_minus && !saw_plus
}

/// One `git merge-tree --stdin` answer per input pair, in order: (clean, tree). Each merge prints its status (`1`
/// clean, `0` conflicted), its tree and, under `--name-only`, its conflicted paths, then an empty field (ending
/// `\0\0`). None when the answer has another shape (a cut output, a missing object), so nothing is read from it.
fn parse_merge_tree_batch(out: &str, n: usize) -> Option<Vec<(bool, String)>> {
    if n == 0 {
        return out.is_empty().then(Vec::new);
    }
    let mut fields = out.strip_suffix('\0')?.split('\0');
    let mut merges = Vec::with_capacity(n);
    for _ in 0..n {
        let clean = match fields.next()? {
            "1" => true,
            "0" => false,
            _ => return None,
        };
        let tree = fields.next().filter(|t| is_oid(t))?;
        while !fields.next()?.is_empty() {}
        merges.push((clean, tree.to_owned()));
    }
    fields.next().is_none().then_some(merges)
}

fn merge_changes_nothing_batch(repo_s: &str, main: &str, tips: &[&str]) -> Option<Vec<bool>> {
    use super::git::GitRun;
    if tips.is_empty() {
        return Some(Vec::new());
    }
    let mut stdin = format!("{main} {main}\n");
    for tip in tips {
        stdin.push_str(&format!("{main} {tip}\n"));
    }
    let args = ["merge-tree", "--stdin", "--no-messages", "--name-only"];
    let timeout_s = 2.0 * (tips.len() + 1) as f64;
    #[cfg(test)]
    OWED_BY_GIT_CALLS.with(|c| c.set(c.get() + 1));
    let GitRun::Exited(0, out) = super::git::run_git_bounded_stdin(repo_s, &args, stdin.as_bytes(), timeout_s) else {
        return None;
    };
    let merges = parse_merge_tree_batch(&out, tips.len() + 1)?;
    let (main_clean, main_tree) = &merges[0];
    if !main_clean {
        return None;
    }
    Some(merges[1..].iter().map(|(clean, tree)| *clean && tree == main_tree).collect())
}

/// Filter `tips` to those that resolve to local commits (and verify `main` does too) in one `git cat-file` batch.
/// Returns `None` if `cat-file` fails or `main` is not a commit.
fn local_commit_indices(repo_s: &str, main: &str, tips: &[&str]) -> Option<Vec<usize>> {
    use super::git::GitRun;
    let mut stdin = format!("{main}^{{commit}}\n");
    for tip in tips {
        stdin.push_str(&format!("{tip}^{{commit}}\n"));
    }
    #[cfg(test)]
    OWED_BY_GIT_CALLS.with(|c| c.set(c.get() + 1));
    let GitRun::Exited(0, out) =
        super::git::run_git_bounded_stdin(repo_s, &["cat-file", "--batch-check=%(objecttype)"], stdin.as_bytes(), 2.0)
    else {
        return None;
    };
    let mut lines = out.lines();
    if lines.next()?.trim() != "commit" {
        return None;
    }
    let mut valid = Vec::new();
    for i in 0..tips.len() {
        if lines.next()?.trim() == "commit" {
            valid.push(i);
        }
    }
    lines.next().is_none().then_some(valid)
}

/// Isolate valid tips when a batch `merge-tree --stdin` fails (e.g. one tip has unrelated histories or blows the
/// output cap) by bisecting, capped at `budget` extra spawns so pathological batches stay bounded.
fn merge_changes_nothing_bisect(
    repo_s: &str,
    main: &str,
    tips: &[&str],
    indices: &[usize],
    out: &mut [Option<bool>],
    budget: &mut usize,
) {
    if indices.is_empty() || *budget == 0 {
        return;
    }
    *budget -= 1;
    let slice: Vec<&str> = indices.iter().map(|&i| tips[i]).collect();
    if let Some(res) = merge_changes_nothing_batch(repo_s, main, &slice) {
        for (&idx, ans) in indices.iter().zip(res) {
            out[idx] = Some(ans);
        }
        return;
    }
    if indices.len() == 1 {
        return;
    }
    let mid = indices.len() / 2;
    merge_changes_nothing_bisect(repo_s, main, tips, &indices[..mid], out, budget);
    merge_changes_nothing_bisect(repo_s, main, tips, &indices[mid..], out, budget);
}

/// For each tip, whether merging it into `main` changes nothing (clean, and the result is main's own tree): its change
/// is on main, however it got there (a re-cut, a cherry-pick, a merge-only tip). Happy path is one
/// `git merge-tree --stdin` process for every tip (its first pair merges main into itself for main's tree). If the
/// batch fails (a missing/pruned object, a non-commit OID, or an unrelated-history tip), a single `cat-file` strips
/// non-commits and bounded bisection isolates any remaining bad tip so one unreadable tip never poisons the rest.
fn merge_changes_nothing(repo_s: &str, main: &str, tips: &[&str]) -> Vec<Option<bool>> {
    if tips.is_empty() {
        return Vec::new();
    }
    if let Some(res) = merge_changes_nothing_batch(repo_s, main, tips) {
        return res.into_iter().map(Some).collect();
    }
    let mut out = vec![None; tips.len()];
    if tips.len() == 1 {
        return out;
    }
    let Some(valid) = local_commit_indices(repo_s, main, tips) else {
        return out;
    };
    if valid.is_empty() {
        return out;
    }
    let mut budget = 16usize;
    if valid.len() < tips.len() {
        merge_changes_nothing_bisect(repo_s, main, tips, &valid, &mut out, &mut budget);
    } else {
        let mid = valid.len() / 2;
        merge_changes_nothing_bisect(repo_s, main, tips, &valid[..mid], &mut out, &mut budget);
        merge_changes_nothing_bisect(repo_s, main, tips, &valid[mid..], &mut out, &mut budget);
    }
    out
}

/// The tips main already carries, each answer cached per (main sha, tip): merging the tip into main changes nothing
/// (`merge_changes_nothing`, one batch for every uncached tip), or else `git cherry` marks each of its commits `-`
/// (an equal patch-id upstream, though main has moved on past it). A conflicted or changing merge, a `+` line, an
/// empty cherry answer, a missing object or a failed read leaves the tip owed; only a definite answer is cached.
fn carried_on_main_cached<'a>(
    repo_s: &str,
    dirs: Option<&(PathBuf, PathBuf)>,
    main_sha: Option<&str>,
    tips: &[&'a str],
) -> HashSet<&'a str> {
    use super::git::GitRun;
    let key = |tip: &str| dirs.zip(main_sha).map(|((_, common), sha)| (common.clone(), sha.to_owned(), tip.to_ascii_lowercase()));
    let mut carried = HashSet::new();
    let mut misses: Vec<&'a str> = Vec::new();
    let mut miss_seen: HashSet<String> = HashSet::new();
    {
        let mut cache = carried_cache().lock().unwrap_or_else(|e| e.into_inner());
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        for &tip in tips.iter().filter(|t| is_oid(t)) {
            match key(tip).and_then(|k| cache.entries.get_mut(&k)) {
                Some(entry) => {
                    entry.0 = tick;
                    if entry.1 {
                        carried.insert(tip);
                    }
                }
                None => {
                    if miss_seen.insert(tip.to_ascii_lowercase()) {
                        misses.push(tip);
                    }
                }
            }
        }
    }
    if misses.is_empty() {
        return carried;
    }
    let main = main_sha.unwrap_or(MAIN_REF);
    let merged = merge_changes_nothing(repo_s, main, &misses);
    let mut carried_lc: HashSet<String> = HashSet::new();
    let mut answers = Vec::new();
    for (i, &tip) in misses.iter().enumerate() {
        let answer = match merged[i] {
            Some(true) => Some(true),
            merge => match git_run(repo_s, &["cherry", main, tip], 2.0) {
                GitRun::Exited(0, out) => match parse_cherry_carried(&out) {
                    true => Some(true),
                    false => merge.map(|_| false),
                },
                _ => None,
            },
        };
        if answer == Some(true) {
            carried_lc.insert(tip.to_ascii_lowercase());
        }
        if let (Some(answer), Some(k)) = (answer, key(tip)) {
            answers.push((k, answer));
        }
    }
    if !carried_lc.is_empty() {
        for &tip in tips.iter().filter(|t| is_oid(t)) {
            if carried_lc.contains(&tip.to_ascii_lowercase()) {
                carried.insert(tip);
            }
        }
    }
    if !answers.is_empty() {
        let mut cache = carried_cache().lock().unwrap_or_else(|e| e.into_inner());
        if cache.entries.len() + answers.len() > CARRIED_CACHE_CAP {
            let mut by_age: Vec<(u64, (PathBuf, String, String))> = cache.entries.iter().map(|(k, (t, _))| (*t, k.clone())).collect();
            by_age.sort_unstable_by_key(|(t, _)| *t);
            let drop_n = (by_age.len() / 2).max(answers.len());
            for (_, old_key) in by_age.into_iter().take(drop_n) {
                cache.entries.remove(&old_key);
            }
        }
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        for (k, answer) in answers.into_iter().take(CARRIED_CACHE_CAP) {
            cache.entries.insert(k, (tick, answer));
        }
    }
    carried
}

fn feed_bytes(h: &mut fleetd_infra::crypto::Sha256Run, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

fn stat_optional_regular(path: &Path) -> Option<Option<FileStat>> {
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_file() => Some(Some(FileStat::from_meta(&md))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(None),
        _ => None,
    }
}

fn walk_ref_path(path: &Path, rel: &[u8], depth: usize, seen: &mut usize, h: &mut fleetd_infra::crypto::Sha256Run) -> Option<()> {
    if depth > WALK_MAX_DEPTH || *seen >= WALK_MAX_ENTRIES {
        return None;
    }
    let md = match std::fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            h.update(b"M");
            feed_bytes(h, rel);
            return Some(());
        }
        Err(_) => return None,
    };
    let ft = md.file_type();
    if ft.is_symlink() {
        return None;
    }
    *seen += 1;
    if ft.is_file() {
        h.update(b"F");
        feed_bytes(h, rel);
        FileStat::from_meta(&md).feed(h);
        return Some(());
    }
    if !ft.is_dir() {
        return None;
    }
    h.update(b"D");
    feed_bytes(h, rel);
    FileStat::from_meta(&md).feed(h);
    let mut children = Vec::new();
    for entry in std::fs::read_dir(path).ok()? {
        let entry = entry.ok()?;
        children.push((entry.file_name(), entry.path()));
    }
    children.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (name, child_path) in children {
        let mut child_rel = Vec::with_capacity(rel.len() + 1 + name.as_bytes().len());
        child_rel.extend_from_slice(rel);
        child_rel.push(b'/');
        child_rel.extend_from_slice(name.as_bytes());
        walk_ref_path(&child_path, &child_rel, depth + 1, seen, h)?;
    }
    Some(())
}

fn walk_worktrees_heads(worktrees_dir: &Path, seen: &mut usize, h: &mut fleetd_infra::crypto::Sha256Run) -> Option<()> {
    let md = match std::fs::symlink_metadata(worktrees_dir) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            h.update(b"WM");
            return Some(());
        }
        Err(_) => return None,
    };
    if !md.file_type().is_dir() {
        return None;
    }
    h.update(b"WD");
    FileStat::from_meta(&md).feed(h);
    let mut children = Vec::new();
    for entry in std::fs::read_dir(worktrees_dir).ok()? {
        let entry = entry.ok()?;
        children.push((entry.file_name(), entry.path()));
    }
    children.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (name, wt_path) in children {
        if *seen >= WALK_MAX_ENTRIES {
            return None;
        }
        *seen += 1;
        h.update(b"WT");
        feed_bytes(h, name.as_bytes());
        for leaf in ["HEAD", "gitdir"] {
            let leaf_path = wt_path.join(leaf);
            match stat_optional_regular(&leaf_path)? {
                Some(st) => {
                    h.update(b"F");
                    feed_bytes(h, leaf.as_bytes());
                    st.feed(h);
                }
                None => {
                    h.update(b"M");
                    feed_bytes(h, leaf.as_bytes());
                }
            }
        }
    }
    Some(())
}

/// `walk_ref_path` for the answer-bearing ref trees (`refs/heads`, `refs/remotes/origin`): the cached
/// branch state needs only WHICH refs exist (and their `[gone]` tracking bit, which a commit never
/// changes), so the walk feeds entry names alone — never a `FileStat`. A `git commit`/`update-ref`
/// rewrites the loose ref through a temp file and rename, moving the leaf's AND its directory's
/// mtime+ctime on every seat commit across every worktree of the shared git dir; statting either
/// made the stamp miss on nearly every refresh and re-spawn `for-each-ref` + `worktree list` (the
/// front's steady `git -C` read rate). Ref create/delete still moves the hashed name set, packing
/// moves `packed-refs` (statted beside this walk), and a re-packed or force-updated ref keeps its
/// name, which no consumer reads a sha for.
fn walk_ref_names(path: &Path, rel: &[u8], depth: usize, seen: &mut usize, h: &mut fleetd_infra::crypto::Sha256Run) -> Option<()> {
    if depth > WALK_MAX_DEPTH || *seen >= WALK_MAX_ENTRIES {
        return None;
    }
    let md = match std::fs::symlink_metadata(path) {
        Ok(md) => md,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            h.update(b"M");
            feed_bytes(h, rel);
            return Some(());
        }
        Err(_) => return None,
    };
    let ft = md.file_type();
    if ft.is_symlink() {
        return None;
    }
    *seen += 1;
    if ft.is_file() {
        h.update(b"F");
        feed_bytes(h, rel);
        return Some(());
    }
    if !ft.is_dir() {
        return None;
    }
    h.update(b"D");
    feed_bytes(h, rel);
    let mut children = Vec::new();
    for entry in std::fs::read_dir(path).ok()? {
        let entry = entry.ok()?;
        children.push((entry.file_name(), entry.path()));
    }
    children.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (name, child_path) in children {
        let mut child_rel = Vec::with_capacity(rel.len() + 1 + name.as_bytes().len());
        child_rel.extend_from_slice(rel);
        child_rel.push(b'/');
        child_rel.extend_from_slice(name.as_bytes());
        walk_ref_names(&child_path, &child_rel, depth + 1, seen, h)?;
    }
    Some(())
}

fn branch_state_stamp(gitdir: &Path, common_dir: &Path) -> Option<BranchStateStamp> {
    if common_dir.join("reftable").is_dir() {
        return None;
    }
    let packed_refs = stat_optional_regular(&common_dir.join("packed-refs"))?;
    let config = stat_optional_regular(&common_dir.join("config"))?;
    let worktree_config = stat_optional_regular(&gitdir.join("config.worktree"))?;
    let mut h = fleetd_infra::crypto::Sha256Run::default();
    let mut seen = 0usize;
    walk_ref_path(&common_dir.join("HEAD"), b"common/HEAD", 0, &mut seen, &mut h)?;
    walk_ref_names(&common_dir.join("refs/heads"), b"common/refs/heads", 0, &mut seen, &mut h)?;
    walk_ref_names(&common_dir.join("refs/remotes/origin"), b"common/refs/remotes/origin", 0, &mut seen, &mut h)?;
    if gitdir != common_dir {
        walk_ref_path(&gitdir.join("HEAD"), b"gitdir/HEAD", 0, &mut seen, &mut h)?;
        walk_ref_names(&gitdir.join("refs/heads"), b"gitdir/refs/heads", 0, &mut seen, &mut h)?;
        walk_ref_names(&gitdir.join("refs/remotes/origin"), b"gitdir/refs/remotes/origin", 0, &mut seen, &mut h)?;
    }
    walk_worktrees_heads(&common_dir.join("worktrees"), &mut seen, &mut h)?;
    Some(BranchStateStamp {
        common_dir: common_dir.to_path_buf(),
        gitdir: gitdir.to_path_buf(),
        packed_refs,
        config,
        worktree_config,
        tree_hash: h.hex(),
    })
}

fn read_branch_state_cached(
    repo_s: &str,
    dirs: Option<&(PathBuf, PathBuf)>,
) -> Option<(HashMap<String, String>, HashSet<String>)> {
    use super::git::GitRun;
    let stamp_before = dirs.and_then(|(g, c)| branch_state_stamp(g, c));
    if let (Some((g, c)), Some(stamp)) = (dirs, stamp_before.as_ref()) {
        let key = (c.clone(), g.clone());
        let mut cache = branch_state_cache().lock().unwrap_or_else(|e| e.into_inner());
        let hit = cache.entries.get(&key).is_some_and(|e| &e.stamp == stamp);
        if hit {
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            if let Some(entry) = cache.entries.get_mut(&key) {
                entry.tick = tick;
                return Some((entry.refs.clone(), entry.checked_out.clone()));
            }
        }
    }
    let GitRun::Exited(0, out) = git_run(
        repo_s,
        &["for-each-ref", "--format=%(refname)\t%(upstream:track)", "refs/heads/", "refs/remotes/origin/"],
        4.0,
    ) else {
        return None;
    };
    let GitRun::Exited(0, wt) = git_run(repo_s, &["worktree", "list", "--porcelain"], 4.0) else {
        return None;
    };
    let mut refs: HashMap<String, String> = HashMap::new();
    for line in out.lines() {
        let (name, track) = match line.split_once('\t') {
            Some((r, t)) => (r.trim(), t.trim()),
            None => (line.trim(), ""),
        };
        if !name.is_empty() {
            refs.insert(name.to_owned(), track.to_owned());
        }
    }
    let checked_out: HashSet<String> = wt.lines().filter_map(|l| l.strip_prefix("branch refs/heads/").map(str::to_owned)).collect();
    if let (Some((g, c)), Some(stamp)) = (dirs, stamp_before) {
        if refs.len() <= BRANCH_STATE_MAX_REFS
            && checked_out.len() <= BRANCH_STATE_MAX_WORKTREES
            && branch_state_stamp(g, c).as_ref() == Some(&stamp)
        {
            let key = (c.clone(), g.clone());
            let mut cache = branch_state_cache().lock().unwrap_or_else(|e| e.into_inner());
            if !cache.entries.contains_key(&key) && cache.entries.len() >= BRANCH_STATE_CACHE_CAP {
                if let Some(oldest) = cache.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                    cache.entries.remove(&oldest);
                }
            }
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            cache.entries.insert(
                key,
                BranchStateEntry {
                    tick,
                    stamp,
                    refs: refs.clone(),
                    checked_out: checked_out.clone(),
                },
            );
        }
    }
    Some((refs, checked_out))
}

fn cache_ancestry(common_dir: &Path, red_tip: &str, pending_tip: &str, is_ancestor: bool) {
    let key = (common_dir.to_path_buf(), red_tip.to_owned(), pending_tip.to_owned());
    let mut cache = ancestry_cache().lock().unwrap_or_else(|e| e.into_inner());
    if !cache.entries.contains_key(&key) && cache.entries.len() >= ANCESTRY_CACHE_CAP {
        let mut by_age: Vec<(u64, (PathBuf, String, String))> = cache.entries.iter().map(|(k, (t, _))| (*t, k.clone())).collect();
        by_age.sort_unstable_by_key(|(t, _)| *t);
        let drop_n = by_age.len() / 2;
        for (_, old_key) in by_age.into_iter().take(drop_n) {
            cache.entries.remove(&old_key);
        }
    }
    cache.tick = cache.tick.wrapping_add(1);
    let tick = cache.tick;
    cache.entries.insert(key, (tick, is_ancestor));
}

fn lookup_ancestry(common_dir: &Path, red_tip: &str, pending_tip: &str) -> Option<bool> {
    let key = (common_dir.to_path_buf(), red_tip.to_owned(), pending_tip.to_owned());
    let mut cache = ancestry_cache().lock().unwrap_or_else(|e| e.into_inner());
    if cache.entries.contains_key(&key) {
        cache.tick = cache.tick.wrapping_add(1);
        let tick = cache.tick;
        if let Some(entry) = cache.entries.get_mut(&key) {
            entry.0 = tick;
            return Some(entry.1);
        }
    }
    None
}

/// Red rows whose `tip` is an ancestor of a newer pending ticket (`enqueued_s >= red_ts`) on any lane (e.g. a direct
/// child commit queued on a staging lane). Checks the immutable `ancestry_cache` first (0 git spawns on warm reads),
/// then runs at most ONE batched `git rev-list --ignore-missing` over uncached pending tips and only falls back to
/// `git merge-base --is-ancestor` when a red tip actually appears in the union and multiple pending tips exist.
fn pending_descendant_tips(
    repo_s: &str,
    dirs: Option<&(PathBuf, PathBuf)>,
    main_sha: Option<&str>,
    open: &[&(String, String, String, i64)],
    pending: &[CachedPendingTicket],
) -> HashSet<(String, String)> {
    use super::git::GitRun;
    let mut matched = HashSet::new();
    if open.is_empty() || pending.is_empty() {
        return matched;
    }
    struct UnresolvedRed<'a> {
        row: &'a (String, String, String, i64),
        tip_lc: String,
        candidates: Vec<&'a str>,
    }
    let common_dir = dirs.map(|(_, c)| c.as_path());
    let mut unresolved: Vec<UnresolvedRed<'_>> = Vec::new();
    let mut all_uncached_pending: Vec<&str> = Vec::new();
    let mut seen_pending: HashSet<&str> = HashSet::new();

    for &row in open {
        let tip_lc = row.1.to_ascii_lowercase();
        if !is_oid(&tip_lc) {
            continue;
        }
        let mut already_matched = false;
        let mut uncached_for_row: Vec<&str> = Vec::new();
        for t in pending {
            if t.enqueued_s < row.3 || !is_oid(&t.tip) {
                continue;
            }
            if t.tip == tip_lc {
                already_matched = true;
                break;
            }
            if let Some(cd) = common_dir {
                if let Some(is_anc) = lookup_ancestry(cd, &tip_lc, &t.tip) {
                    if is_anc {
                        already_matched = true;
                        break;
                    }
                    continue;
                }
            }
            if !uncached_for_row.contains(&t.tip.as_str()) {
                uncached_for_row.push(t.tip.as_str());
            }
        }
        if already_matched {
            matched.insert((row.0.clone(), row.1.clone()));
            continue;
        }
        if !uncached_for_row.is_empty() {
            for &p in &uncached_for_row {
                if seen_pending.insert(p) {
                    all_uncached_pending.push(p);
                }
            }
            unresolved.push(UnresolvedRed { row, tip_lc, candidates: uncached_for_row });
        }
    }

    if unresolved.is_empty() || all_uncached_pending.is_empty() {
        return matched;
    }

    let max_arg = format!("--max-count={PENDING_REVLIST_MAX_COMMITS}");
    let mut args: Vec<&str> = Vec::with_capacity(all_uncached_pending.len() + 5);
    args.push("rev-list");
    args.push("--ignore-missing");
    args.push(&max_arg);
    args.extend(all_uncached_pending.iter().copied());
    if let Some(sha) = main_sha {
        args.push("--not");
        args.push(sha);
    }
    let GitRun::Exited(0, out) = git_run(repo_s, &args, 2.0) else {
        return matched;
    };
    let mut reachable: HashSet<&str> = HashSet::new();
    let mut n_lines = 0usize;
    for line in out.lines() {
        let sha = line.trim();
        if is_oid(sha) {
            reachable.insert(sha);
            n_lines += 1;
        }
    }
    let complete = n_lines < PENDING_REVLIST_MAX_COMMITS;

    for UnresolvedRed { row, tip_lc, candidates } in unresolved {
        if !reachable.contains(tip_lc.as_str()) {
            if complete {
                if let Some(cd) = common_dir {
                    for p in candidates {
                        if reachable.contains(p) {
                            cache_ancestry(cd, &tip_lc, p, false);
                        }
                    }
                }
            }
            continue;
        }
        if candidates.len() == 1 && all_uncached_pending.len() == 1 {
            let p = candidates[0];
            if let Some(cd) = common_dir {
                cache_ancestry(cd, &tip_lc, p, true);
            }
            matched.insert((row.0.clone(), row.1.clone()));
            continue;
        }
        for p in candidates {
            if !reachable.contains(p) {
                continue;
            }
            match git_run(repo_s, &["merge-base", "--is-ancestor", &tip_lc, p], 2.0) {
                GitRun::Exited(0, _) => {
                    if let Some(cd) = common_dir {
                        cache_ancestry(cd, &tip_lc, p, true);
                    }
                    matched.insert((row.0.clone(), row.1.clone()));
                    break;
                }
                GitRun::Exited(1, _) => {
                    if let Some(cd) = common_dir {
                        cache_ancestry(cd, &tip_lc, p, false);
                    }
                }
                _ => {}
            }
        }
    }
    matched
}

/// The red rows no longer owed, as (lane, tip) pairs: main holds the tip or explicitly credits its port (one
/// bounded `git rev-list` in `release.follow.repo` since the oldest red row less a week), the lane's branch
/// is gone from a fresh checkout, a newer pending ticket in the land queue carries the tip as an ancestor on
/// another lane, or its change is on main through another commit (merging it into main changes nothing, or `git
/// cherry` finds its patches there). A failed read proves nothing:
/// a false "owed" is seen and closed, a false "landed" is never seen.
fn settled_tips(
    global_dir: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    red: &[(String, String, String, i64)],
    pending: &[CachedPendingTicket],
    seat: &str,
    now: f64,
) -> HashSet<(String, String)> {
    let mut held = HashSet::new();
    let Some(oldest) = red.iter().map(|(_, _, _, ts)| *ts).min() else { return held };
    let raw = setting_alias(global_dir, settings, FOLLOW_REPO_KEY, FOLLOW_REPO_LEGACY).and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    let Some(repo) = expand_home(&raw, environ) else { return held };
    let repo_s = repo.to_string_lossy().into_owned();
    let dirs = fleetd_infra::revlist_cache::gitdirs_no_spawn(&repo);
    let main_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(&repo, MAIN_REF);
    let mut open: Vec<&(String, String, String, i64)> = red.iter().collect();
    // Phase 1: the tip's own SHA or a port credited on main. Ask Git for trailers in the same walk, keeping
    // them separate from commit IDs. A ten-digit credit must identify just one distinct red tip.
    let tips: HashSet<&str> = red
        .iter()
        .map(|(_, tip, _, _)| tip.as_str())
        .filter(|t| t.len() >= 7 && t.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    if !tips.is_empty() {
        let since_ts = oldest - 7 * 86_400;
        if let Some(commits) = revlist_main_cached(&repo_s, dirs.as_ref(), main_sha.as_deref(), since_ts) {
            let mut on_main = HashSet::new();
            for (sha, credits) in &commits {
                on_main.extend(tips.iter().copied().filter(|t| sha.starts_with(t)));
                for id in credits {
                    let id = id.as_str();
                    let mut matches = tips.iter().copied().filter(|t| *t == id || (id.len() == 10 && is_oid(t) && t.starts_with(id)));
                    if let (Some(tip), None) = (matches.next(), matches.next()) {
                        on_main.insert(tip);
                    }
                }
            }
            open.retain(|row| {
                let on = on_main.contains(row.1.as_str());
                if on {
                    held.insert((row.0.clone(), row.1.clone()));
                }
                !on
            });
        }
    }
    // Phase 2: the lane's branch gone (cheap cached ref check BEFORE per-tip `git cherry`, so deleted/closed lanes
    // never pay a 330-530ms `git cherry` subprocess). Read `FETCH_HEAD` mtime first (fail-closed: missing/unreadable
    // skips branch-gone drops, and a row newer than `FETCH_HEAD` never drops because the mirror predates the red).
    // Then read BOTH `git for-each-ref` over `refs/heads/` and `refs/remotes/origin/` (with `%(upstream:track)`) AND
    // `git worktree list --porcelain` (both must exit 0; any error or timeout skips branch-gone drops). A lane stays
    // owed if `refs/remotes/origin/{lane}` exists, OR `refs/heads/{lane}` exists and is either checked out or not
    // `[gone]`. It drops only when `fetch_mtime_s >= row.3` AND `refs/remotes/origin/{lane}` is absent AND
    // (`refs/heads/{lane}` is absent OR (`upstream:track == "[gone]"` AND not checked out)).
    if !open.is_empty() {
        if let (Some(fetch_mtime_s), Some((refs, checked_out))) =
            (fetch_head_mtime_s(&repo, &repo_s, dirs.as_ref()), read_branch_state_cached(&repo_s, dirs.as_ref()))
        {
            // A fresh FETCH_HEAD alone (e.g. after fetching another remote) cannot prove origin's lanes are gone.
            if refs.contains_key(MAIN_REF) {
                open.retain(|row| {
                    if fetch_mtime_s < row.3 as f64 {
                        return true;
                    }
                    let lane = row.0.as_str();
                    let heads = format!("refs/heads/{lane}");
                    let remote = format!("refs/remotes/origin/{lane}");
                    if refs.contains_key(&remote) {
                        return true;
                    }
                    let local_live = match refs.get(&heads) {
                        Some(track) => checked_out.contains(lane) || track != "[gone]",
                        None => false,
                    };
                    if !local_live {
                        held.insert((row.0.clone(), row.1.clone()));
                        false
                    } else {
                        true
                    }
                });
            }
        }
    }
    // Phase 2.5: a newer pending ticket on another lane carries this red tip as an ancestor (e.g. a direct child
    // commit queued on a staging lane). Checked BEFORE Phase 3 `git cherry` so queued descendants pay no cherry.
    if !open.is_empty() && !pending.is_empty() {
        let queued_children = pending_descendant_tips(&repo_s, dirs.as_ref(), main_sha.as_deref(), &open, pending);
        if !queued_children.is_empty() {
            open.retain(|row| {
                let is_queued = queued_children.contains(&(row.0.clone(), row.1.clone()));
                if is_queued {
                    held.insert((row.0.clone(), row.1.clone()));
                }
                !is_queued
            });
        }
    }
    // `fab work release --superseded` keeps the branch. Only its completed receipt, strictly newer
    // than this seat's conflict, settles it. A red or an error still needs its own proof.
    if let Some((_, common)) = &dirs {
        let conflicts = open.iter().filter(|row| row.2 == "conflict" && is_oid(&row.1))
            .map(|row| ((row.0.as_str(), row.1.as_str()), row.3)).collect();
        held.extend(fleetd_tasks::retire::superseded_conflicts(global_dir, common, seat, &conflicts, now));
        open.retain(|row| !held.contains(&(row.0.clone(), row.1.clone())));
    }
    // Phase 3: the remaining live lanes whose change reached main under another commit. Merging the tip into main
    // changes nothing, or `git cherry` finds each of its patches on main. An empty cherry answer alone is still no
    // evidence: a merge can carry its own change.
    let tips: Vec<&str> = open.iter().map(|row| row.1.as_str()).collect();
    let carried = carried_on_main_cached(&repo_s, dirs.as_ref(), main_sha.as_deref(), &tips);
    for row in open {
        if carried.contains(row.1.as_str()) {
            held.insert((row.0.clone(), row.1.clone()));
        }
    }
    held
}

/// Modified time (epoch seconds) of `repo`'s `FETCH_HEAD`, resolved directly from per-worktree `gitdir/FETCH_HEAD`
/// when `gitdirs_no_spawn` resolves the repo, falling back to `git rev-parse --git-path FETCH_HEAD`.
/// Returns None if git fails, the path is empty, or `FETCH_HEAD` is missing, a symlink, or unreadable (fail-closed).
fn fetch_head_mtime_s(repo: &Path, repo_s: &str, dirs: Option<&(PathBuf, PathBuf)>) -> Option<f64> {
    use super::git::GitRun;
    let full = match dirs {
        Some((gitdir, _)) => gitdir.join("FETCH_HEAD"),
        None => {
            let GitRun::Exited(0, path) = git_run(repo_s, &["rev-parse", "--git-path", "FETCH_HEAD"], 4.0) else {
                return None;
            };
            let raw = path.trim();
            if raw.is_empty() {
                return None;
            }
            repo.join(raw)
        }
    };
    std::fs::symlink_metadata(&full)
        .ok()
        .filter(|m| m.file_type().is_file())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
}

/// `~/` under the caller's HOME; another path as written; None for an empty one or a `~/` with no HOME.
fn expand_home(raw: &str, environ: &BTreeMap<String, String>) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    match raw.strip_prefix("~/") {
        Some(rest) => environ.get("HOME").filter(|h| !h.is_empty()).map(|home| Path::new(home).join(rest)),
        None => Some(PathBuf::from(raw)),
    }
}

#[cfg(test)]
mod cache_tests {
    use super::*;
    use serde_json::json;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn git_at(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("spawn git");
        assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn thread_rchar() -> u64 {
        std::fs::read_to_string("/proc/thread-self/io")
            .ok()
            .and_then(|t| t.lines().find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok()))
            .unwrap_or(0)
    }

    #[test]
    fn unchanged_repo_and_land_runs_use_zero_git_spawns_and_invalidate_on_change() {
        let root = std::env::temp_dir().join(format!("g5-owed-cache-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let bare = root.join("origin.git");
        let repo = root.join("repo");
        let global = root.join("global");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        git_at(&bare, &["init", "--bare", "-q"]);
        git_at(&repo, &["init", "-q", "-b", "main"]);
        git_at(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git_at(&repo, &["add", "base.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "init"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "main"]);

        // Two unmerged red lane branches on origin.
        git_at(&repo, &["checkout", "-q", "-b", "lane/alpha"]);
        std::fs::write(repo.join("alpha.txt"), "alpha\n").unwrap();
        git_at(&repo, &["add", "alpha.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "alpha"]);
        let alpha_tip = git_at(&repo, &["rev-parse", "HEAD"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "lane/alpha"]);

        git_at(&repo, &["checkout", "-q", "main"]);
        git_at(&repo, &["checkout", "-q", "-b", "lane/beta"]);
        std::fs::write(repo.join("beta.txt"), "beta\n").unwrap();
        git_at(&repo, &["add", "beta.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "beta"]);
        let beta_tip = git_at(&repo, &["rev-parse", "HEAD"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "lane/beta"]);
        git_at(&repo, &["checkout", "-q", "main"]);
        git_at(&repo, &["fetch", "-q", "origin"]);

        let land_runs = root.join("land_runs.jsonl");
        let now = 1_797_300_000.0;
        let old_ts = "2026-12-14T20:00:00Z";
        let mut lines = String::new();
        for _ in 0..800 {
            lines.push_str(&format!("{}\n", json!({"ts": old_ts, "seat": "other-seat", "lane": "lane/pad", "tip": alpha_tip, "outcome": "landed"})));
        }
        lines.push_str(&format!("{}\n", json!({"ts": old_ts, "seat": "seat-a", "lane": "lane/alpha", "tip": alpha_tip, "outcome": "red"})));
        lines.push_str(&format!("{}\n", json!({"ts": old_ts, "seat": "seat-a", "lane": "lane/beta", "tip": beta_tip, "outcome": "red"})));
        lines.push_str(&format!("{}\n", json!({"ts": old_ts, "seat": "seat-b", "lane": "lane/alpha", "tip": alpha_tip, "outcome": "red"})));
        std::fs::write(&land_runs, &lines).unwrap();

        let mut settings = BTreeMap::new();
        settings.insert("release.follow.land_runs".into(), json!(land_runs.to_str().unwrap()));
        settings.insert("release.follow.repo".into(), json!(repo.to_str().unwrap()));
        settings.insert("refocus.owed_tip_after_s".into(), json!(60));
        let env = BTreeMap::new();

        // Cold read populates caches.
        let cold = red_tips(&global, &settings, &env, "seat-a", now);
        assert_eq!(cold.len(), 2, "cold must report both open red lanes: {cold:?}");

        // Warm reads across two seats on unchanged repo + land_runs must spawn 0 git processes and skip re-reading land_runs.
        OWED_BY_GIT_CALLS.with(|c| c.set(0));
        let r0 = thread_rchar();
        for seat in ["seat-a", "seat-b", "seat-a", "seat-b"] {
            let got = red_tips(&global, &settings, &env, seat, now);
            let want = if seat == "seat-a" { 2 } else { 1 };
            assert_eq!(got.len(), want, "warm read for {seat}: {got:?}");
        }
        let warm_git = OWED_BY_GIT_CALLS.with(|c| c.get());
        let warm_rchar = thread_rchar().saturating_sub(r0);
        assert_eq!(warm_git, 0, "unchanged repo must spawn 0 git processes across warm refreshes, got {warm_git}");
        assert!(warm_rchar < 64 * 1024, "unchanged land_runs must not be re-read on warm refreshes, got {warm_rchar} B");

        git_at(&repo, &["merge", "-q", "--no-ff", "-m", "merge alpha", "lane/alpha"]);
        git_at(&repo, &["push", "-q", "origin", "main"]);
        git_at(&repo, &["fetch", "-q", "origin"]);
        let after_merge = red_tips(&global, &settings, &env, "seat-a", now);
        assert_eq!(after_merge.len(), 1, "merged lane/alpha must drop immediately: {after_merge:?}");
        assert!(after_merge[0].contains("lane/beta"), "{after_merge:?}");

        git_at(&repo, &["push", "-q", "origin", "--delete", "lane/beta"]);
        git_at(&repo, &["branch", "-D", "lane/beta"]);
        git_at(&repo, &["fetch", "-q", "--prune", "origin"]);
        let after_delete = red_tips(&global, &settings, &env, "seat-a", now);
        assert!(after_delete.is_empty(), "deleted lane/beta must drop immediately: {after_delete:?}");

        // Verify all four caches are registered in fleetd_infra::heap with finite bounds.
        for owner in [
            "hooks.owed_by.land_runs",
            "hooks.owed_by.main_revlist",
            "hooks.owed_by.carried",
            "hooks.owed_by.branch_state",
        ] {
            let reading = crate::facts::heap_test::cache_reading(owner);
            assert!(reading.bound.is_some(), "{owner} must declare a finite bound");
            assert!(reading.entries >= 1, "{owner} must report live entries: {reading:?}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn branch_state_stamp_holds_across_commit_only_ref_updates() {
        let root = std::env::temp_dir().join(format!("g5-owed-stamp-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        git_at(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("base.txt"), "base\n").unwrap();
        git_at(&root, &["add", "base.txt"]);
        git_at(&root, &["commit", "-q", "-m", "init"]);
        git_at(&root, &["branch", "lane/keep"]);

        let gitdir = root.join(".git");
        let stamp0 = branch_state_stamp(&gitdir, &gitdir).expect("stamp on a plain repo");

        // A commit on the checked-out branch rewrites refs/heads/main's loose file (mtime+ctime) but
        // moves no name: the stamp must hold, or every seat commit re-spawns the ref read.
        std::fs::write(root.join("base.txt"), "base2\n").unwrap();
        git_at(&root, &["add", "base.txt"]);
        git_at(&root, &["commit", "-q", "-m", "second"]);
        let stamp_commit = branch_state_stamp(&gitdir, &gitdir).expect("stamp after commit");
        assert_eq!(stamp0, stamp_commit, "a commit-only ref update must not move the branch-state stamp");

        // A ref appearing or disappearing moves the hashed name set: the stamp must move.
        git_at(&root, &["branch", "lane/new"]);
        let stamp_added = branch_state_stamp(&gitdir, &gitdir).expect("stamp after branch add");
        assert_ne!(stamp0, stamp_added, "a new ref name must move the stamp");
        git_at(&root, &["branch", "-D", "lane/new"]);
        let stamp_deleted = branch_state_stamp(&gitdir, &gitdir).expect("stamp after branch delete");
        // `branch -D` may rewrite .git/config (its own stamp field, rightly invalidating); the ref
        // name set itself must be back to the first stamp's.
        assert_eq!(stamp0.tree_hash, stamp_deleted.tree_hash, "deleting the added ref must restore the ref name set");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cold_count_for_state_and_refocus_never_block_caller_thread_when_cache_enabled() {
        let root = std::env::temp_dir().join(format!("g5-owed-nonblock-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let bare = root.join("origin.git");
        let repo = root.join("repo");
        let global = root.join("global");
        let chat = global.join("chat");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&chat).unwrap();
        std::fs::create_dir_all(global.join(".state/counters")).unwrap();
        git_at(&bare, &["init", "--bare", "-q"]);
        git_at(&repo, &["init", "-q", "-b", "main"]);
        git_at(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git_at(&repo, &["add", "base.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "init"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "main"]);
        git_at(&repo, &["checkout", "-q", "-b", "lane/live-red"]);
        std::fs::write(repo.join("red.txt"), "red\n").unwrap();
        git_at(&repo, &["add", "red.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "red"]);
        let red_tip = git_at(&repo, &["rev-parse", "HEAD"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "lane/live-red"]);
        git_at(&repo, &["checkout", "-q", "main"]);
        git_at(&repo, &["fetch", "-q", "origin"]);

        let land_runs = root.join("land_runs.jsonl");
        let now = 1_797_300_000.0;
        let old_ts = "2026-12-14T20:00:00Z";
        std::fs::write(
            &land_runs,
            format!("{}\n", json!({"ts": old_ts, "seat": "cold-seat", "lane": "lane/live-red", "tip": red_tip, "outcome": "red"})),
        )
        .unwrap();
        std::fs::write(chat.join(".roster.json"), serde_json::to_vec(&json!({"cold-seat": {}})).unwrap()).unwrap();

        let mut settings = BTreeMap::new();
        settings.insert("release.follow.land_runs".into(), json!(land_runs.to_str().unwrap()));
        settings.insert("release.follow.repo".into(), json!(repo.to_str().unwrap()));
        settings.insert("refocus.owed_tip_after_s".into(), json!(60));
        settings.insert("refocus.owed_cache_s".into(), json!(60));
        settings.insert("refocus.every_turns".into(), json!(1));
        std::fs::write(global.join("settings.json"), serde_json::to_vec(&settings).unwrap()).unwrap();
        let env = BTreeMap::new();

        // 1. Cold `count_for_state` with `owed_cache_s = 60` must spawn 0 git processes on the caller thread.
        OWED_BY_GIT_CALLS.with(|c| c.set(0));
        let cold_count = count_for_state(&global, &chat, &settings, &env, "cold-seat", now);
        let caller_git = OWED_BY_GIT_CALLS.with(|c| c.get());
        assert_eq!(caller_git, 0, "cold count_for_state must not run synchronous git on UserPromptSubmit answer path (got {caller_git} git spawns, count={cold_count})");

        // Wait on the condvar signal for the background refresh thread to populate the cache, then verify warm hit returns 1.
        let (mu, cv) = refresh_done_signal();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut warmed = count_for_state(&global, &chat, &settings, &env, "cold-seat", now);
        let mut guard = mu.lock().unwrap();
        while warmed != 1 {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else { break };
            let (g, timeout) = cv.wait_timeout(guard, rem).unwrap();
            guard = g;
            warmed = count_for_state(&global, &chat, &settings, &env, "cold-seat", now);
            if timeout.timed_out() {
                break;
            }
        }
        drop(guard);
        assert_eq!(warmed, 1, "background refresh must populate the real owed count (1)");

        // 2. Stale `read_refocus_turn` past `owed_cache_s = 60` must also spawn 0 git processes on the caller thread.
        let payload_obj = serde_json::Map::from_iter([
            ("hook_event_name".into(), json!("UserPromptSubmit")),
            ("session_id".into(), json!("s-nonblock")),
            ("cwd".into(), json!(global.to_string_lossy())),
            ("prompt".into(), json!("turn")),
        ]);
        let mut ctx = crate::facts::LiveFactContext::new(
            global.clone(),
            global.clone(),
            crate::facts::Scalars::from_payload_with_seat(crate::Event::UserPromptSubmit, &payload_obj, None),
            payload_obj,
            BTreeMap::from([
                ("FLEET_CHAT_NAME".into(), "cold-seat".into()),
                ("FLEET_CHAT_DIR".into(), chat.to_string_lossy().into_owned()),
            ]),
            std::sync::Arc::new(settings.clone()),
            crate::facts::FactCaps::default(),
            None,
        );
        ctx.now_epoch = now + 120.0;
        OWED_BY_GIT_CALLS.with(|c| c.set(0));
        let mut host = crate::facts::CallFactHost::with_live_readers(std::sync::Arc::new(ctx));
        let turn = crate::host::FactHost::read(&mut host, "refocus.turn", &Value::Null).expect("refocus.turn reads");
        let refocus_git = OWED_BY_GIT_CALLS.with(|c| c.get());
        assert_eq!(refocus_git, 0, "stale refocus.turn must not run synchronous git on UserPromptSubmit answer path (got {refocus_git} git spawns)");
        let line = turn.get("line").and_then(Value::as_str).unwrap_or("");
        assert!(line.contains("[fleet owed] 1 waiting on you"), "stale refocus.turn keeps the held owed reading while refreshing in background: {line:?}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Deleted/gone lane branches drop in Phase 2 (branch-gone check) BEFORE `git cherry`, so closed
    /// lanes never pay a 330-530ms `git cherry` subprocess per tip.
    #[test]
    fn deleted_lane_drops_without_spawning_git_cherry() {
        let root = std::env::temp_dir().join(format!("g5-owed-gone-no-cherry-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let bare = root.join("origin.git");
        let repo = root.join("repo");
        let global = root.join("global");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        git_at(&bare, &["init", "--bare", "-q"]);
        git_at(&repo, &["init", "-q", "-b", "main"]);
        git_at(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git_at(&repo, &["add", "base.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "init"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "main"]);

        git_at(&repo, &["checkout", "-q", "-b", "lane/closed"]);
        std::fs::write(repo.join("closed.txt"), "closed\n").unwrap();
        git_at(&repo, &["add", "closed.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "closed"]);
        let closed_tip = git_at(&repo, &["rev-parse", "HEAD"]);
        git_at(&repo, &["checkout", "-q", "main"]);
        git_at(&repo, &["branch", "-D", "lane/closed"]);
        git_at(&repo, &["fetch", "-q", "--prune", "origin"]);

        let land_runs = root.join("land_runs.jsonl");
        let now = 1_797_300_000.0;
        let old_ts = "2026-12-14T20:00:00Z";
        std::fs::write(
            &land_runs,
            format!("{}\n", json!({"ts": old_ts, "seat": "seat-gone", "lane": "lane/closed", "tip": closed_tip, "outcome": "red"})),
        )
        .unwrap();

        let mut settings = BTreeMap::new();
        settings.insert("release.follow.land_runs".into(), json!(land_runs.to_str().unwrap()));
        settings.insert("release.follow.repo".into(), json!(repo.to_str().unwrap()));
        settings.insert("refocus.owed_tip_after_s".into(), json!(60));
        let env = BTreeMap::new();

        OWED_BY_CHERRY_CALLS.with(|c| c.set(0));
        let got = red_tips(&global, &settings, &env, "seat-gone", now);
        let cherry_calls = OWED_BY_CHERRY_CALLS.with(|c| c.get());
        assert!(got.is_empty(), "deleted lane must drop: {got:?}");
        assert_eq!(cherry_calls, 0, "deleted lane must drop in branch-gone phase without spawning git cherry (got {cherry_calls})");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pending_descendant_ticket_uses_zero_git_spawns_on_warm_reads() {
        let root = std::env::temp_dir().join(format!("g5-owed-pending-warm-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let bare = root.join("origin.git");
        let repo = root.join("repo");
        let global = root.join("global");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        git_at(&bare, &["init", "--bare", "-q"]);
        git_at(&repo, &["init", "-q", "-b", "main"]);
        git_at(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git_at(&repo, &["add", "base.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "init"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "main"]);

        git_at(&repo, &["checkout", "-q", "-b", "lane/plain"]);
        std::fs::write(repo.join("plain.txt"), "v1\n").unwrap();
        git_at(&repo, &["add", "plain.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "plain v1"]);
        let red_tip = git_at(&repo, &["rev-parse", "HEAD"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "lane/plain"]);

        git_at(&repo, &["checkout", "-q", "-b", "lane/staging"]);
        std::fs::write(repo.join("plain.txt"), "v2\n").unwrap();
        git_at(&repo, &["add", "plain.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "plain staging child"]);
        let child_tip = git_at(&repo, &["rev-parse", "HEAD"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "lane/staging"]);

        git_at(&repo, &["checkout", "-q", "main"]);
        git_at(&repo, &["checkout", "-q", "-b", "lane/owed"]);
        std::fs::write(repo.join("owed.txt"), "owed\n").unwrap();
        git_at(&repo, &["add", "owed.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "owed"]);
        let owed_tip = git_at(&repo, &["rev-parse", "HEAD"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "lane/owed"]);
        git_at(&repo, &["checkout", "-q", "main"]);
        git_at(&repo, &["fetch", "-q", "origin"]);

        let land_dir = root.join("land");
        let tickets = land_dir.join("tickets");
        let results = land_dir.join("results");
        std::fs::create_dir_all(&tickets).unwrap();
        std::fs::create_dir_all(&results).unwrap();
        let land_runs = land_dir.join("land_runs.jsonl");
        let now = 1_797_300_000.0;
        let old_ts = "2026-12-14T20:00:00Z";
        let red_epoch = 1_797_278_400_i64;
        std::fs::write(
            &land_runs,
            format!(
                "{}\n{}\n",
                json!({"ts": old_ts, "seat": "seat-child", "lane": "lane/plain", "tip": red_tip, "outcome": "red"}),
                json!({"ts": old_ts, "seat": "seat-child", "lane": "lane/owed", "tip": owed_tip, "outcome": "red"}),
            ),
        )
        .unwrap();
        std::fs::write(
            tickets.join("1797280000000000000-1-1"),
            format!(
                "tip {child_tip}\ndest origin\npriority normal\nenqueued_ns {}\nseat seat-child\nlane lane/staging\n",
                (red_epoch + 600) as u128 * 1_000_000_000
            ),
        )
        .unwrap();

        let mut settings = BTreeMap::new();
        settings.insert("release.follow.land_runs".into(), json!(land_runs.to_str().unwrap()));
        settings.insert("release.follow.repo".into(), json!(repo.to_str().unwrap()));
        settings.insert("refocus.owed_tip_after_s".into(), json!(60));
        let env = BTreeMap::new();

        let cold = red_tips(&global, &settings, &env, "seat-child", now);
        assert_eq!(cold.len(), 1, "only lane/owed should remain when lane/plain has pending child on lane/staging: {cold:?}");
        assert!(cold[0].contains("lane/owed"), "{cold:?}");

        OWED_BY_GIT_CALLS.with(|c| c.set(0));
        for _ in 0..3 {
            let warm = red_tips(&global, &settings, &env, "seat-child", now);
            assert_eq!(warm.len(), 1, "warm read must match cold: {warm:?}");
        }
        let warm_git = OWED_BY_GIT_CALLS.with(|c| c.get());
        assert_eq!(warm_git, 0, "warm reads with pending child ticket must spawn 0 git processes (got {warm_git})");

        for owner in ["hooks.owed_by.pending_tickets", "hooks.owed_by.ancestry"] {
            let reading = crate::facts::heap_test::cache_reading(owner);
            assert!(reading.bound.is_some(), "{owner} must declare a finite bound");
            assert!(reading.entries >= 1, "{owner} must report live entries: {reading:?}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_tip_does_not_defeat_carried_cache_for_sibling_live_tips() {
        let root = std::env::temp_dir().join(format!("fleet-owed-missing-cache-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        let bare = root.join("origin.git");
        let repo = root.join("repo");
        let global = root.join("global");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        git_at(&bare, &["init", "--bare", "-q"]);
        git_at(&repo, &["init", "-q", "-b", "main"]);
        git_at(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        std::fs::write(repo.join("base.txt"), "base\n").unwrap();
        git_at(&repo, &["add", "base.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "init"]);
        let base_tip = git_at(&repo, &["rev-parse", "HEAD"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "main"]);

        git_at(&repo, &["checkout", "-q", "-b", "lane/live"]);
        std::fs::write(repo.join("live.txt"), "live\n").unwrap();
        git_at(&repo, &["add", "live.txt"]);
        git_at(&repo, &["commit", "-q", "-m", "live"]);
        let live_tip = git_at(&repo, &["rev-parse", "HEAD"]);
        git_at(&repo, &["push", "-q", "-u", "origin", "lane/live"]);
        let missing_ref = format!("{base_tip}:refs/heads/lane/missing");
        git_at(&repo, &["push", "-q", "origin", &missing_ref]);
        git_at(&repo, &["checkout", "-q", "main"]);
        git_at(&repo, &["fetch", "-q", "origin"]);

        let land_runs = root.join("land_runs.jsonl");
        let now = 1_797_300_000.0;
        let old_ts = "2026-12-14T20:00:00Z";
        let missing_tip = "f".repeat(40);
        std::fs::write(
            &land_runs,
            format!(
                "{}\n{}\n{}\n",
                json!({"ts": old_ts, "seat": "seat-mix", "lane": "lane/missing", "tip": missing_tip, "outcome": "red"}),
                json!({"ts": old_ts, "seat": "seat-mix", "lane": "lane/live", "tip": live_tip, "outcome": "red"}),
                json!({"ts": old_ts, "seat": "seat-live", "lane": "lane/live", "tip": live_tip, "outcome": "red"}),
            ),
        )
        .unwrap();

        let mut settings = BTreeMap::new();
        settings.insert("release.follow.land_runs".into(), json!(land_runs.to_str().unwrap()));
        settings.insert("release.follow.repo".into(), json!(repo.to_str().unwrap()));
        settings.insert("refocus.owed_tip_after_s".into(), json!(60));
        let env = BTreeMap::new();

        let cold = red_tips(&global, &settings, &env, "seat-mix", now);
        assert_eq!(cold.len(), 2, "both missing and live stay owed: {cold:?}");

        OWED_BY_GIT_CALLS.with(|c| c.set(0));
        let warm = red_tips(&global, &settings, &env, "seat-live", now);
        assert_eq!(warm.len(), 1, "live stays owed: {warm:?}");
        let warm_git = OWED_BY_GIT_CALLS.with(|c| c.get());
        assert_eq!(warm_git, 0, "missing sibling must not prevent caching lane/live (got {warm_git} git spawns)");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_merge_tree_batch_rejects_truncated_records() {
        let oid = "a".repeat(40);
        assert_eq!(parse_merge_tree_batch(&format!("1\0{oid}\0\0"), 1), Some(vec![(true, oid.clone())]));
        assert_eq!(parse_merge_tree_batch(&format!("0\0{oid}\0a.txt\0\0"), 1), Some(vec![(false, oid.clone())]));
        assert_eq!(parse_merge_tree_batch(&format!("1\0{oid}\0"), 1), None, "truncated clean record must be rejected");
        assert_eq!(parse_merge_tree_batch(&format!("0\0{oid}\0a.txt\0"), 1), None, "truncated conflict record must be rejected");
        assert_eq!(parse_merge_tree_batch(&format!("1\0{oid}\0\0\0"), 1), None, "trailing extra NUL must be rejected");
    }
}
