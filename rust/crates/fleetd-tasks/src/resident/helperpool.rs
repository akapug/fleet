//! The helper pool (gen3 fleetd/bones/helperpool.py, docs/bones.md): a helper seat with no open claim takes the next row a
//! lead marked for helpers (`--ref helper-pool`), on its own; its result file closes the row and reaches the lead.
//!
//!   tick `helper-pool`            the native record's pooled rows (each write folded as gen3's `follow.record` apply),
//!                                 the ready edges (a keyed helper's claimed row closing, an already parked waiter at the
//!                                 first pass, or a fresh one-shot chat.wait process, gen3 `Pool.waited`) and the settled
//!                                 result files. A record write, result file or qualified wait starts the pool, never the
//!                                 restart itself (docs/duty1-front.md, Restart without rebuild). Until then: UNKNOWN.
//!   projection `helper-pool`      `fleet q helper-pool [--all]`: the pool, the claims and the ready seats.
//!   sub `helper-pool-claim`       each ready helper with no open claim takes the first row that fits it (rank, then age)
//!                                 by one exclusive `claimed:<seat>` mark, then the row's brief is delivered; an
//!                                 undelivered claim is released at once.
//!   sub `helper-pool-results`     a settled result file of an open claimed row moves under `done/` and closes the row.
//!   sub `helper-pool-done`        the lead of each row a helper held hears it closed, once, with the result.
//!   sub `helper-pool-ttl`         each claim opens `helper-pool/<row>@<claimed at>`, due `helperpool.claim_ttl_s` on.
//!   remedy `helper-pool-release`  a breached claim goes back to the pool and the lead is told.
//!
//! A pane helper (`helperpool.panes`) is typed to only through a pane host and a seat-hold reader; a composition that binds
//! neither types to no pane (gen3 `typable`), so its rows stay free for keyed helpers.

use super::{secs, values, Tell};
use crate::Keep;
use fleetd_bones::clock::{hold, Body, Ctx, Input, JsonlCursor, Mount, Outcome};
use fleetd_bones::kernel::{Answer, Breach, Obligation};
use fleetd_bones::lane_passes::fnmatch_case;
use fleetd_bones::{Bones, Opener};
use fleetd_infra::tail::{stat_key, StatKey};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub const TICK: &str = "timer:kernel:tick:helper-pool";
pub const CLAIM: &str = "timer:kernel:sub:helper-pool-claim";
pub const RESULTS: &str = "timer:kernel:sub:helper-pool-results";
pub const DONE: &str = "timer:kernel:sub:helper-pool-done";
pub const TTL: &str = "timer:kernel:sub:helper-pool-ttl";
pub const REMEDY: &str = "helper-pool-release";
const SENDER: &str = "helper-pool";
const WAIT: &str = "pool.wait";
const CLAIMED: &str = "claimed:";
const CLOSED: [&str; 2] = ["done", "abandoned"];
const RANKS: [&str; 4] = ["P0", "P1", "P2", "P3"];

/// The native record's rows that `Keep` passes (the pool's own: `pooled`; `Tasks::rows_where`), in the record's order; Err:
/// unread, so nothing moves this pass. Only the pool's rows are copied: the whole record was cloned and re-encoded on every write (079e7cf6 #3).
pub type Record = Arc<dyn Fn(&Keep<'_>) -> Result<Vec<Value>, String> + Send + Sync>;
/// gen3 `Follow.mark`: (row, seat, take, note) puts (take) or lifts the row's `claimed:<seat>`, exclusive on `claimed:`.
pub type Mark = Arc<dyn Fn(&str, &str, bool, &str) -> Result<(), String> + Send + Sync>;
/// gen3 `Follow.close(rid, "done", why, SENDER)`.
pub type Close = Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;
/// Every registered seat's record (family, retired), duty 2's register.
pub type Members = Arc<dyn Fn() -> Result<BTreeMap<String, Map<String, Value>>, String> + Send + Sync>;
/// Whether a keyed seat has a live waiter now (duty 9).
pub type Waiting = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// The settings, read at each pass with gen3's defaults (fleetd/defaults.d/bones.json `helperpool.*`).
struct Knobs {
    enabled: bool,
    tag: String,
    families: Vec<String>,
    opt_in: Vec<String>,
    opt_out: Vec<String>,
    panes: BTreeMap<String, String>,
    keyed_caps: Vec<String>,
    pane_caps: Vec<String>,
    seat_caps: BTreeMap<String, String>,
    max_size: i64,
    seat_max_size: BTreeMap<String, String>,
    ready_ttl_s: f64,
    claim_ttl_s: f64,
    result_dir: String,
    settle_s: f64,
    result_chars: usize,
    act_chars: usize,
}

/// gen3 `_pairs`: `name=rest` words.
fn pairs(words: &[String]) -> BTreeMap<String, String> {
    words.iter().filter_map(|w| w.split_once('=')).filter(|(n, _)| !n.trim().is_empty())
        .map(|(n, r)| (n.trim().to_owned(), r.trim().to_owned())).collect()
}

impl Knobs {
    fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        use crate::settings::{count, list, switch, text};
        let fam = ["devin*", "gemini*", "kimi*", "grok*", "cursor*", "muse*"];
        Ok(Knobs {
            enabled: switch(v, "helperpool.enabled", true)?,
            tag: text(v, "helperpool.ref", "helper-pool")?,
            families: list(v, "helperpool.families", &fam)?,
            opt_in: list(v, "helperpool.opt_in", &[])?,
            opt_out: list(v, "helperpool.opt_out", &[])?,
            panes: pairs(&list(v, "helperpool.panes", &[])?).into_iter().filter(|(_, h)| !h.is_empty()).collect(),
            keyed_caps: list(v, "helperpool.keyed_caps", &["chat", "commit", "read-only"])?,
            pane_caps: list(v, "helperpool.pane_caps", &["read-only"])?,
            seat_caps: pairs(&list(v, "helperpool.seat_caps", &[])?),
            max_size: count(v, "helperpool.max_size", 10, 0, 100_000)? as i64,
            seat_max_size: pairs(&list(v, "helperpool.seat_max_size", &[])?),
            ready_ttl_s: count(v, "helperpool.ready_ttl_s", 7200, 60, 604_800)? as f64,
            claim_ttl_s: count(v, "helperpool.claim_ttl_s", 5400, 60, 604_800)? as f64,
            result_dir: text(v, "helperpool.result_dir", ".state/helper-pool")?,
            settle_s: count(v, "helperpool.result_settle_s", 15, 0, 3600)? as f64,
            result_chars: count(v, "helperpool.result_chars", 6000, 200, 200_000)? as usize,
            act_chars: count(v, "helperpool.act_chars", 1500, 80, 20_000)? as usize,
        })
    }

    /// gen3 `Roster.keyed`: the family patterns plus opt_in, minus opt_out, the panes and retired records.
    fn keyed(&self, records: &BTreeMap<String, Map<String, Value>>) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = self.opt_in.iter().cloned().collect();
        for (seat, rec) in records {
            let fam = super::text(&Value::Object(rec.clone()), "family").unwrap_or("").to_owned();
            if !fam.is_empty() && self.families.iter().any(|p| fnmatch_case(p, &fam)) {
                out.insert(seat.clone());
            }
        }
        let retired = |s: &str| records.get(s).and_then(|r| r.get("retired")).is_some_and(|v| !matches!(v, Value::Null | Value::Bool(false)));
        out.retain(|s| !self.opt_out.contains(s) && !self.panes.contains_key(s) && !retired(s));
        out
    }

    fn is_helper(&self, seat: &str, keyed: &BTreeSet<String>) -> bool {
        !self.opt_out.iter().any(|s| s == seat) && (self.panes.contains_key(seat) || keyed.contains(seat))
    }

    fn caps(&self, seat: &str) -> BTreeSet<String> {
        match self.seat_caps.get(seat) {
            Some(own) => own.split('+').map(str::trim).filter(|c| !c.is_empty()).map(str::to_owned).collect(),
            None if self.panes.contains_key(seat) => self.pane_caps.iter().cloned().collect(),
            None => self.keyed_caps.iter().cloned().collect(),
        }
    }

    fn max_size(&self, seat: &str) -> i64 {
        self.seat_max_size.get(seat).and_then(|n| n.parse().ok()).unwrap_or(self.max_size)
    }
}

/// One pooled row as the projection holds it (gen3 `make_apply`).
#[derive(Clone, Debug, Default)]
pub struct Pooled {
    pub raw: Map<String, Value>,
    pub refs: Vec<String>,
    pub first_at: f64,
    pub claimed: Option<String>,
    pub claimed_at: Option<f64>,
    pub last_taker: Option<String>,
    /// A refusal the claim met, kept until the row's next write.
    pub blocked: Option<String>,
}

impl Pooled {
    fn str(&self, k: &str) -> Option<&str> {
        self.raw.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
    }
    fn open(&self) -> bool {
        !self.str("state").is_some_and(|s| CLOSED.contains(&s))
    }
    fn needs(&self) -> BTreeSet<String> {
        self.refs.iter().filter_map(|r| r.strip_prefix("needs:")).filter(|n| !n.is_empty()).map(str::to_owned).collect()
    }
    /// gen3 `row_size`: the first `size:` ref, 0 when none, None when it does not read.
    fn size(&self) -> Option<i64> {
        self.refs.iter().find_map(|r| r.strip_prefix("size:")).map_or(Some(0), |n| n.parse().ok())
    }
    fn rank(&self) -> (usize, f64, String) {
        let p = self.str("priority").unwrap_or("");
        (RANKS.iter().position(|r| *r == p).unwrap_or(RANKS.len()), self.first_at, self.str("id").unwrap_or("").to_owned())
    }
}

/// The projection (gen3 `init`): rows, ready marks, result files waiting to settle a row, and rows whose lead is owed.
/// A row's refs as `apply` reads them: each text ref, and each number as its text.
fn refs_of(d: &Map<String, Value>) -> Vec<String> {
    d.get("refs").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|r| r.as_str().map(str::to_owned).or_else(|| r.is_number().then(|| r.to_string()))).collect()
}

/// Whether `State::apply` would fold `d`: a row with an id that carries the pool's tag, or one the pool already holds.
/// Every other row is one `apply` returns from untouched, so the tick never asks the record for it.
pub fn pooled(d: &Map<String, Value>, tag: &str, held: &BTreeMap<String, Pooled>) -> bool {
    let Some(id) = d.get("id").and_then(Value::as_str) else { return false };
    held.contains_key(id) || refs_of(d).iter().any(|r| r == tag)
}

#[derive(Default)]
pub struct State {
    pub rows: BTreeMap<String, Pooled>,
    pub ready: BTreeMap<String, (f64, String)>,
    pub results: BTreeMap<String, PathBuf>,
    pub done: Vec<String>,
}

impl State {
    fn open_claims(&self) -> BTreeMap<String, &Pooled> {
        self.rows.values().filter(|r| r.open()).filter_map(|r| r.claimed.clone().map(|s| (s, r))).collect()
    }

    /// gen3 `plan`: each ready helper holding no open claim, oldest mark first, with the first free row that fits it.
    fn plan(&self, k: &Knobs, keyed: &BTreeSet<String>, now: f64, tried: &BTreeSet<String>) -> Vec<(String, String)> {
        let held = self.open_claims();
        let mut free: Vec<&Pooled> = self.rows.values().filter(|r| r.open() && r.claimed.is_none()).collect();
        free.sort_by(|a, b| { let (x, y) = (a.rank(), b.rank()); x.0.cmp(&y.0).then(x.1.total_cmp(&y.1)).then(x.2.cmp(&y.2)) });
        let mut ready: Vec<_> = self.ready.iter().collect();
        ready.sort_by(|a, b| a.1 .0.total_cmp(&b.1 .0).then(a.0.cmp(b.0)));
        let (mut out, mut taken) = (Vec::new(), BTreeSet::new());
        for (seat, (at, _)) in ready {
            if held.contains_key(seat) || now - at > k.ready_ttl_s || !k.is_helper(seat, keyed) || tried.contains(seat) {
                continue;
            }
            let (caps, biggest) = (k.caps(seat), k.max_size(seat));
            let fits = |r: &&&Pooled| r.needs().is_subset(&caps) && r.size().is_some_and(|s| s <= biggest);
            if let Some(row) = free.iter().filter(|r| r.blocked.is_none() && !taken.contains(r.str("id").unwrap_or(""))).find(fits) {
                let id = row.str("id").unwrap_or("").to_owned();
                taken.insert(id.clone());
                out.push((seat.clone(), id));
            }
        }
        out
    }

    /// gen3 `make_apply` for one record row at `at`; `pane` says whether a seat is a pane helper.
    fn apply(&mut self, d: &Map<String, Value>, tag: &str, at: f64, mounted_at: f64, pane: impl Fn(&str) -> bool) {
        let refs = refs_of(d);
        let Some(rid) = d.get("id").and_then(Value::as_str).map(str::to_owned) else { return };
        let before = self.rows.get(&rid).cloned();
        if !refs.iter().any(|r| r == tag) && before.is_none() {
            return;
        }
        let taker = refs.iter().find_map(|r| r.strip_prefix(CLAIMED)).map(str::to_owned);
        let b = before.clone().unwrap_or_default();
        let claimed_at = match &taker {
            Some(t) if before.as_ref().and_then(|b| b.claimed.as_ref()) == Some(t) => b.claimed_at,
            Some(_) => Some(at),
            None => None,
        };
        let row = Pooled { raw: d.clone(), refs, first_at: if before.is_some() { b.first_at } else { at }, claimed: taker.clone(),
            claimed_at, last_taker: taker.or(b.claimed.clone()).or(b.last_taker.clone()), blocked: None };
        let closing = !row.open() && before.as_ref().is_none_or(|b| b.open()) && at >= mounted_at;
        if closing {
            if let Some(seat) = row.last_taker.clone() {
                if !pane(&seat) {
                    self.ready.insert(seat, (at, "done".into()));
                }
                self.done.push(rid.clone());
            }
        }
        self.rows.insert(rid, row);
    }

    /// gen3 `query`.
    fn query(&self, args: &[String], now: f64, k: &Knobs, keyed: &BTreeSet<String>) -> Vec<String> {
        let mut open: Vec<&Pooled> = self.rows.values().filter(|r| r.open()).collect();
        open.sort_by(|a, b| { let (x, y) = (a.rank(), b.rank()); x.0.cmp(&y.0).then(x.1.total_cmp(&y.1)).then(x.2.cmp(&y.2)) });
        let (claims, free): (Vec<&Pooled>, Vec<&Pooled>) = open.iter().partition(|r| r.claimed.is_some());
        let helpers: Vec<(String, &str)> = k.panes.keys().map(|s| (s.clone(), "pane")).chain(keyed.iter().map(|s| (s.clone(), "dm"))).collect();
        let title = |r: &Pooled| r.str("title").unwrap_or("").chars().take(60).collect::<String>();
        let mut out = vec![format!("helper-pool: {} open ({} free, {} claimed), {} ready, {} helpers{}", open.len(), free.len(),
            claims.len(), self.ready.len(), helpers.len(), if k.enabled { "" } else { "; OFF (helperpool.enabled)" })];
        for r in claims {
            out.push(format!("  CLAIMED {:<12} {:<28} {:4.0}m  lead {:<16} {}", r.str("id").unwrap_or(""), r.claimed.as_deref().unwrap_or(""),
                (now - r.claimed_at.unwrap_or(now)) / 60.0, r.str("owner").unwrap_or("-"), title(r)));
        }
        for r in free {
            let needs = r.needs().into_iter().collect::<Vec<_>>().join(",");
            out.push(format!("  FREE    {:<12} size {:<4} needs {:<14} lead {:<16} {}", r.str("id").unwrap_or(""),
                r.size().map_or("None".into(), |s| s.to_string()), if needs.is_empty() { "-".into() } else { needs },
                r.str("owner").unwrap_or("-"), title(r)));
        }
        let mut ready: Vec<_> = self.ready.iter().collect();
        ready.sort_by(|a, b| a.1 .0.total_cmp(&b.1 .0));
        out.extend(ready.into_iter().map(|(s, (at, why))| format!("  READY   {s:<28} {:4.0}m  ({why})", (now - at) / 60.0)));
        if args.iter().any(|a| a == "--all") {
            out.extend(helpers.iter().map(|(s, how)| format!("  HELPER  {s:<28} {how} caps {} max {}",
                k.caps(s).into_iter().collect::<Vec<_>>().join("+"), k.max_size(s))));
        }
        out
    }
}

/// gen3 `result_name`.
pub fn result_name(rid: &str) -> String {
    format!("{}.md", rid.replace('/', "-"))
}

fn squeeze(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// gen3 `brief`: the one DM a keyed taker reads.
fn brief(row: &Pooled, seat: &str, lead: &str, path: &Path, chars: usize) -> String {
    let mut act = squeeze(row.str("next").unwrap_or(""));
    if act.chars().count() > chars {
        act = act.chars().take(chars.saturating_sub(1)).collect::<String>() + "…";
    }
    let needs = row.needs().into_iter().collect::<Vec<_>>().join(",");
    let id = row.str("id").unwrap_or("");
    format!("[ACT] @{seat} helper pool: {id} is yours now (size {}, needs {}): {}. Do: {act}. When done, write your whole result \
        (verdict lines, evidence) to {} in ONE write; the pool closes {id} and hands it to {lead}, or close it yourself: fab task \
        close {id} <one line>. The next row comes by itself; no need to ask.", row.size().map_or("None".into(), |s| s.to_string()),
        if needs.is_empty() { "nothing special" } else { &needs }, squeeze(row.str("title").unwrap_or("")).chars().take(200).collect::<String>(),
        path.display())
}

#[derive(Default)]
struct Shared {
    state: State,
    /// Each row's last folded write, so an unchanged row is not folded again.
    seen: BTreeMap<String, String>,
    seeded: bool,
    /// Byte-offset cursor on `record_file` so `wants()` skips unrelated `follow.jsonl` appends in O(delta).
    cursor: JsonlCursor,
    knobs_loaded: bool,
    last_unread: bool,
    last_enabled: bool,
    last_tag: String,
    settings_key: Option<StatKey>,
}

type Held = Arc<Mutex<Shared>>;

/// Off-clock admission only. Chat never takes the projection lock (the seed reads back into chat),
/// walks the task record, or advertises every hold and its process identity on the kernel ring.
#[derive(Default)]
struct Waits {
    roster: Option<(Option<StatKey>, BTreeSet<String>)>,
    claimed: BTreeSet<String>,
    last: BTreeMap<String, (u64, u64)>,
}

impl Waits {
    fn refresh(&mut self, key: Option<StatKey>, keyed: BTreeSet<String>) {
        self.last.retain(|seat, _| keyed.contains(seat));
        self.roster = Some((key, keyed));
    }
}

struct Io {
    waits: Mutex<Waits>,
    root: PathBuf,
    global: PathBuf,
    record_file: PathBuf,
    record: Record,
    members: Members,
    waiting: Waiting,
    mark: Mark,
    close: Close,
    tell: Tell,
    mounted_at: f64,
}

impl Io {
    fn knobs(&self) -> Result<Knobs, String> {
        Knobs::of(&values(&self.root))
    }
    fn keyed(&self, k: &Knobs) -> BTreeSet<String> {
        k.keyed(&(self.members)().unwrap_or_default())
    }
    fn result_dir(&self, k: &Knobs) -> PathBuf {
        self.global.join(&k.result_dir)
    }

    fn admit_wait(&self, seat: &str, process: (u64, u64)) -> bool {
        let mut waits = hold(&self.waits);
        if waits.last.get(seat) == Some(&process) || waits.claimed.contains(seat) {
            return false;
        }
        // Each real tick refreshes the roster. Before the first tick or on a settings change,
        // qualify here once so neither an unrelated wait nor a disabled pool starts a record scan.
        let Ok(key) = stat_key(&self.root.join("settings.json")) else { return false };
        if waits.roster.as_ref().is_none_or(|(old, _)| *old != key) {
            let Ok(k) = self.knobs() else { return false };
            let keyed = if k.enabled {
                let Ok(records) = (self.members)() else { return false };
                k.keyed(&records)
            } else {
                BTreeSet::new()
            };
            waits.refresh(key, keyed);
        }
        if !waits.roster.as_ref().is_some_and(|(_, keyed)| keyed.contains(seat)) {
            return false;
        }
        waits.last.insert(seat.into(), process);
        true
    }

    fn query(&self, held: &Held, args: &[String]) -> Vec<String> {
        let Ok(k) = self.knobs() else { return unread() };
        let s = hold(held);
        if !s.seeded || s.last_unread {
            return unread();
        }
        let Ok(records) = (self.members)() else { return unread() };
        s.state.query(args, secs(SystemTime::now()), &k, &k.keyed(&records))
    }
}

pub type PoolReader = Arc<dyn Fn(&[String]) -> Vec<String> + Send + Sync>;

/// Both bindings borrow the mounted I/O weakly: its record and writers own Tasks, which keeps the reader.
pub struct Handle {
    held: Held,
    io: std::sync::Weak<Io>,
}

impl Handle {
    pub fn reader(&self) -> PoolReader {
        let (held, io) = (Arc::clone(&self.held), self.io.clone());
        Arc::new(move |args| io.upgrade().map_or_else(unread, |io| io.query(&held, args)))
    }

    /// Duty 9 calls this only for an admitted one-shot. One edge per waiter incarnation, not per hold.
    pub fn wait_listener(&self, bones: &Arc<Bones>) -> fleetd_chat::wait::OnWait {
        let (io, bones) = (self.io.clone(), Arc::downgrade(bones));
        Arc::new(move |seat, pid, start| {
            let (Some(io), Some(bones)) = (io.upgrade(), bones.upgrade()) else { return };
            if io.admit_wait(seat, (pid, start)) {
                let _ = bones.emit(WAIT, seat, Value::Null);
            }
        })
    }
}

enum Job {
    Tick,
    Claim,
    Results,
    Done,
    Ttl(Opener),
    Query,
}

struct Part {
    job: Job,
    held: Held,
    io: Arc<Io>,
}

fn mtime(m: &std::fs::Metadata) -> f64 {
    m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |d| d.as_secs_f64())
}

impl Part {
    fn tick(&self, ctx: &mut Ctx, k: &Knobs, now: f64, settings_key: Option<StatKey>) -> Outcome {
        if !k.enabled {
            let mut s = hold(&self.held);
            s.knobs_loaded = true;
            s.last_enabled = false;
            s.last_tag = k.tag.clone();
            s.settings_key = settings_key;
            s.last_unread = false;
            hold(&self.io.waits).refresh(settings_key, BTreeSet::new());
            return Outcome::Unchanged;
        }
        let keyed = self.io.keyed(k);
        let dir = self.io.result_dir(k);
        let mut s = hold(&self.held);
        let mut edges = BTreeMap::new();
        // Sync cursor BEFORE reading the record so any concurrent append is inspected on the next wake.
        s.cursor.sync(&self.io.record_file);
        s.knobs_loaded = true;
        s.last_enabled = true;
        s.last_tag = k.tag.clone();
        s.settings_key = settings_key;
        let rows = (self.io.record)(&|row: &Map<String, Value>| pooled(row, &k.tag, &s.state.rows));
        // Keep a ready edge across an unread record, but never dispatch from stale claims.
        let mut moved = s.last_unread;
        s.last_unread = rows.is_err();
        if !s.seeded {
            s.seeded = true;
            let _ = std::fs::create_dir_all(&dir);
            edges.extend(keyed.iter().filter(|seat| (self.io.waiting)(seat)).map(|seat| (seat.clone(), "seed")));
        }
        for event in ctx.events() {
            if event.etype == WAIT && event.source == "kernel" && keyed.contains(&event.key) {
                edges.insert(event.key.clone(), "idle");
            }
        }
        let before = (s.state.rows.len(), s.state.ready.len(), s.state.done.len(), s.state.results.len());
        if let Ok(rows) = rows {
            for row in rows.iter().filter_map(Value::as_object) {
                let id = row.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                let line = Value::Object(row.clone()).to_string();
                if s.seen.get(&id) == Some(&line) {
                    continue;
                }
                let at = row.get("at").and_then(Value::as_f64).unwrap_or(now);
                s.state.apply(row, &k.tag, at, self.io.mounted_at, |seat| k.panes.contains_key(seat));
                if s.state.rows.contains_key(&id) {
                    moved = true;
                    s.seen.insert(id, line);
                }
            }
        }
        {
            let mut waits = hold(&self.io.waits);
            waits.refresh(settings_key, keyed);
            waits.claimed = s.state.open_claims().into_keys().collect();
            // Recheck after the fold: a claim may have arrived alongside the wait.
            edges.retain(|seat, _| !waits.claimed.contains(seat));
        }
        for (seat, why) in edges {
            s.state.ready.insert(seat.clone(), (now, why.into()));
            moved = true; // a fresh process also renews an existing (possibly expired) ready mark
            ctx.emit("pool.ready", &format!("{seat}@{now}"), json!({"seat": seat, "why": why}));
        }
        // gen3 `_results`: a result file is taken once it has stood `helperpool.result_settle_s`.
        let mut next = None::<f64>;
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let (name, path) = (entry.file_name().to_string_lossy().into_owned(), entry.path());
            let Some(stem) = name.strip_suffix(".md") else { continue };
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let age = now - mtime(&meta);
            if age < k.settle_s {
                next = Some(next.map_or(k.settle_s - age, |n: f64| n.min(k.settle_s - age)));
                continue;
            }
            let Some((prefix, number)) = stem.rsplit_once('-').filter(|(p, n)| !p.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) else { continue };
            let rid = format!("{prefix}/{number}");
            if s.state.results.insert(rid.clone(), path.clone()).is_none() {
                ctx.emit("pool.result", &rid, json!({"id": rid, "path": path.to_string_lossy(), "bytes": meta.len()}));
            }
        }
        if let Some(after) = next {
            ctx.wake_in(super::safe_duration(after.max(0.0) + 0.05));
        }
        let after = (s.state.rows.len(), s.state.ready.len(), s.state.done.len(), s.state.results.len());
        if !s.last_unread && (moved || before != after) { Outcome::Changed } else { Outcome::Unchanged }
    }

    /// gen3 `Pool.claim`: the mark first, then the brief; an undelivered claim is released at once.
    fn claim(&self, k: &Knobs, seat: &str, row: &Pooled) -> (Option<bool>, String) {
        let id = row.str("id").unwrap_or("");
        if k.panes.contains_key(seat) {
            return (None, format!("{id} not typed to {seat}: no pane host or seat state reader is bound here; the row stays free"));
        }
        if let Err(err) = (self.io.mark)(id, seat, true, &format!("claimed for {seat} (fleet q helper-pool)")) {
            return (Some(false), format!("{id} not claimed for {seat}: {err}"));
        }
        let lead = row.str("owner").unwrap_or("the lead");
        let path = self.io.result_dir(k).join(result_name(id));
        match (self.io.tell)(seat, &brief(row, seat, lead, &path, k.act_chars), &format!("helper-pool/claim/{id}@{seat}")) {
            Ok(()) => (Some(true), format!("{id} claimed for {seat} via dm")),
            Err(why) => {
                let _ = (self.io.mark)(id, seat, false, &format!("undelivered to {seat}: {why}"));
                (None, format!("{id} claimed for {seat} but undelivered ({why}); released"))
            }
        }
    }

    fn claims(&self, ctx: &mut Ctx, k: &Knobs, now: f64) {
        let keyed = self.io.keyed(k);
        let mut tried = BTreeSet::new();
        loop {
            let got = hold(&self.held).state.plan(k, &keyed, now, &tried);
            if got.is_empty() {
                return;
            }
            for (seat, id) in got {
                tried.insert(seat.clone());
                let Some(row) = hold(&self.held).state.rows.get(&id).cloned() else { continue };
                let (ok, said) = self.claim(k, &seat, &row);
                let mut s = hold(&self.held);
                match ok {
                    Some(true) => {
                        hold(&self.io.waits).claimed.insert(seat.clone());
                        s.state.ready.remove(&seat);
                        if let Some(cur) = s.state.rows.get_mut(&id) {
                            (cur.claimed, cur.claimed_at, cur.last_taker) = (Some(seat.clone()), Some(now), Some(seat.clone()));
                        }
                    }
                    None => {
                        s.state.ready.remove(&seat);
                    }
                    Some(false) => {
                        if let Some(cur) = s.state.rows.get_mut(&id) {
                            cur.blocked = Some(said.clone());
                        }
                    }
                }
                ctx.emit("pool.said", &format!("claim/{id}"), json!({"key": id, "seat": seat, "said": said}));
            }
        }
    }

    /// gen3 `Pool.settle`: a result for an open claimed row is kept under `done/` and closes the row.
    fn settle(&self, rid: &str, path: &Path, row: Option<&Pooled>) -> String {
        if !path.exists() {
            return format!("{rid}: result gone");
        }
        let Some(row) = row.filter(|r| r.open() && r.claimed.is_some()) else {
            let is = match row { None => "unknown", Some(r) if !r.open() => r.str("state").unwrap_or("closed"), Some(_) => "unclaimed" };
            return format!("{rid}: result left in place (the row is {is})");
        };
        let done = path.parent().unwrap_or(Path::new(".")).join("done");
        let kept = done.join(path.file_name().unwrap_or_default());
        if let Err(e) = std::fs::create_dir_all(&done).and_then(|()| std::fs::rename(path, &kept)) {
            return format!("{rid}: result not kept: {e}");
        }
        let seat = row.claimed.as_deref().unwrap_or("");
        match (self.io.close)(rid, &format!("{seat}'s result is in {}", kept.display())) {
            Ok(()) => format!("{rid} closed from {seat}'s result"),
            Err(err) => format!("{rid}: result kept in {}, not closed: {err}", kept.display()),
        }
    }

    /// gen3 `Pool.tell_lead`.
    fn tell_lead(&self, k: &Knobs, row: &Pooled) -> String {
        let rid = row.str("id").unwrap_or("");
        let (seat, Some(lead)) = (row.last_taker.as_deref().unwrap_or("a helper"), row.str("owner")) else {
            return format!("{rid}: no lead to tell");
        };
        let why = row.raw.get("closed").and_then(|c| c.get("why")).and_then(Value::as_str).filter(|s| !s.is_empty());
        let kept = self.io.result_dir(k).join("done").join(result_name(rid));
        let mut body: String = fleetd_infra::fs::read_regular(&kept).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        if body.chars().count() > k.result_chars {
            body = body.chars().take(k.result_chars).collect::<String>()
                + &format!("\n… (cut at helperpool.result_chars; whole: {})", kept.display());
        }
        let tail = if body.trim().is_empty() { String::new() } else { format!("\n{}", body.trim_end()) };
        let text = format!("[FYI] @{lead} helper pool: {rid} done by {seat}: {}{tail}", why.or(row.str("state")).unwrap_or("None"));
        match (self.io.tell)(lead, &text, &format!("helper-pool/done/{rid}")) {
            Ok(()) => format!("{rid}: lead {lead} told"),
            Err(err) => format!("{rid}: lead untold: {err}"),
        }
    }
}

impl Body for Part {
    fn wants(&mut self, trigger: &str) -> bool {
        if !matches!(self.job, Job::Tick) {
            return true;
        }
        let Some(path) = trigger.strip_prefix("file:") else {
            return true;
        };
        if Path::new(path) != self.io.record_file.as_path() {
            return true;
        }
        let mut s = hold(&self.held);
        if !s.knobs_loaded || s.last_unread {
            return true;
        }
        let cur_settings = stat_key(&self.io.root.join("settings.json")).ok().flatten();
        if cur_settings != s.settings_key {
            return true;
        }
        if !s.last_enabled {
            return false;
        }
        if !s.seeded {
            return true;
        }
        let Shared { cursor, state, last_tag, .. } = &mut *s;
        cursor.any_relevant(&self.io.record_file, |row| pooled(row, last_tag, &state.rows))
    }

    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let settings_key = matches!(self.job, Job::Tick)
            .then(|| stat_key(&self.io.root.join("settings.json")).ok().flatten())
            .flatten();
        let k = match self.io.knobs() {
            Ok(k) => k,
            Err(why) => {
                if matches!(self.job, Job::Tick) {
                    hold(&self.held).last_unread = true;
                }
                return Outcome::Failed(why);
            }
        };
        match &self.job {
            Job::Tick => return self.tick(ctx, &k, now, settings_key),
            Job::Query => {}
            Job::Claim if k.enabled => self.claims(ctx, &k, now),
            Job::Claim => {}
            Job::Results => {
                let pending = std::mem::take(&mut hold(&self.held).state.results);
                for (rid, path) in pending {
                    let row = hold(&self.held).state.rows.get(&rid).cloned();
                    let said = self.settle(&rid, &path, row.as_ref());
                    ctx.emit("pool.said", &format!("result/{rid}"), json!({"key": rid, "said": said}));
                }
            }
            Job::Done => {
                let rows: Vec<Pooled> = {
                    let mut s = hold(&self.held);
                    let ids = std::mem::take(&mut s.state.done);
                    ids.iter().filter_map(|id| s.state.rows.get(id).cloned()).collect()
                };
                for row in rows {
                    let said = self.tell_lead(&k, &row);
                    ctx.emit("pool.said", &format!("told/{}", row.str("id").unwrap_or("")), json!({"key": row.str("id"), "said": said}));
                }
            }
            Job::Ttl(opener) => {
                let claims: Vec<(String, String, f64, Option<String>)> = hold(&self.held).state.open_claims().into_iter()
                    .map(|(seat, r)| (seat, r.str("id").unwrap_or("").to_owned(), r.claimed_at.unwrap_or(now), r.str("owner").map(str::to_owned))).collect();
                for (seat, rid, at, lead) in claims {
                    let (held, row, taker) = (Arc::clone(&self.held), rid.clone(), seat.clone());
                    let ob = Obligation {
                        id: format!("helper-pool/{rid}@{at}"),
                        owner: seat.clone(),
                        deadline: super::safe_system_time(at + k.claim_ttl_s),
                        remedy: REMEDY.into(),
                        args: json!({"row": rid, "seat": seat, "lead": lead}),
                        why: format!("{seat} holds {rid}; helperpool.claim_ttl_s {}s", k.claim_ttl_s as i64),
                        keep_breached: false,
                        revisable: None,
                        inputs: vec![Input::Job(TICK.into())],
                        discharge: Box::new(move |_| Ok(match hold(&held).state.rows.get(&row) {
                            Some(r) if r.open() => (r.claimed.as_deref() != Some(taker.as_str())).then(|| "the claim left".to_owned()),
                            _ => Some("the row closed".to_owned()),
                        })),
                    };
                    if let Err(e) = opener.obligate(ob) {
                        return Outcome::Failed(e);
                    }
                }
            }
        }
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        matches!(self.job, Job::Query).then(|| self.io.query(&self.held, args))
    }
}

/// gen3 `release`: the claim lifted, the lead told.
fn release(io: &Io, b: &Breach) -> Answer {
    let arg = |k: &str| b.args.get(k).and_then(Value::as_str).unwrap_or("");
    if let Err(err) = (io.mark)(arg("row"), arg("seat"), false, "no result within helperpool.claim_ttl_s; back to the pool") {
        return Answer::Done(format!("not released: {err}"));
    }
    if !arg("lead").is_empty() {
        let text = format!("[FYI] @{} helper pool: {} held {} past helperpool.claim_ttl_s with no result; it is back in the pool for \
            the next helper", arg("lead"), arg("seat"), arg("row"));
        let _ = (io.tell)(arg("lead"), &text, &format!("helper-pool/release/{}", b.id));
    }
    Answer::Done(format!("released {} from {}", arg("row"), arg("seat")))
}

/// The task record's writers the pool acts through (gen3 `Follow.mark` and `Follow.close`), each one append under the
/// record's lock: an exclusive `claimed:<seat>` mark put or lifted, and a close to `done` by the pool.
pub fn writers(tasks: Arc<crate::Tasks>) -> (Mark, Close) {
    use crate::record::{closed, Expect};
    use crate::verbs::stamp;
    let t = Arc::clone(&tasks);
    let mark: Mark = Arc::new(move |id: &str, seat: &str, take: bool, note: &str| {
        t.with_record(|record| record.locked(|r| {
            let rec = r.get(id).cloned().ok_or_else(|| format!("no follow-through record {id}"))?;
            let mine = format!("{CLAIMED}{seat}");
            let mut refs: Vec<Value> = rec.get("refs").and_then(Value::as_array).cloned().unwrap_or_default();
            let held = refs.iter().filter_map(Value::as_str).find(|r| r.starts_with(CLAIMED)).map(str::to_owned);
            match (take, held) {
                (true, _) if closed(&rec) => return Err(format!("{id} is closed")),
                (true, Some(h)) if h == mine => return Ok(()),
                (true, Some(h)) => return Err(format!("{id} is claimed by {} ({h})", &h[CLAIMED.len()..])),
                (true, None) => refs.push(Value::from(mine)),
                (false, _) if !refs.iter().any(|r| r.as_str() == Some(mine.as_str())) => return Ok(()),
                (false, _) => refs.retain(|r| r.as_str() != Some(mine.as_str())),
            }
            let mut row = rec.clone();
            row.insert("refs".into(), Value::Array(refs));
            row.insert("rev".into(), Value::from(rec.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1));
            stamp(&mut row, if take { "claim" } else { "unclaim" }, SENDER, Value::from(note), crate::clock::now());
            r.publish(row, Expect::Row(&rec)).map(|_| ())
        }))
    });
    let close: Close = Arc::new(move |id: &str, why: &str| {
        tasks.with_record(|record| record.locked(|r| {
            let rec = r.get(id).cloned().ok_or_else(|| format!("no follow-through record {id}"))?;
            if closed(&rec) {
                return Err(format!("{id} is already {}", rec.get("state").and_then(Value::as_str).unwrap_or("closed")));
            }
            let (mut row, now) = (rec.clone(), crate::clock::now());
            row.insert("state".into(), Value::from("done"));
            row.insert("closed".into(), json!({"why": why, "by": SENDER, "at": now}));
            row.insert("rev".into(), Value::from(rec.get("rev").and_then(Value::as_u64).unwrap_or(1) + 1));
            stamp(&mut row, "close", SENDER, Value::from(why), now);
            r.publish(row, Expect::Row(&rec)).map(|_| ())
        }))
    });
    (mark, close)
}

/// The pool's readers and writers, as the composition binds them.
pub struct Binds {
    pub record: Record,
    pub record_file: PathBuf,
    pub members: Members,
    pub waiting: Waiting,
    pub mark: Mark,
    pub close: Close,
    pub tell: Tell,
}

/// Mount the projection, the tick, the four subscriptions and the remedy (gen3 `helperpool.mount`).
pub fn mount(bones: &Bones, global: &Path, b: Binds) -> Result<Handle, String> {
    let root = bones.state_root().to_path_buf();
    // The watched result directory is the one the settings name at the mount; a bad value watches the default's.
    let dir = global.join(Knobs::of(&values(&root)).or_else(|_| Knobs::of(&Map::new()))?.result_dir);
    let io = Arc::new(Io { waits: Mutex::default(), root, global: global.to_path_buf(), record_file: b.record_file.clone(), record: b.record,
        members: b.members, waiting: b.waiting, mark: b.mark, close: b.close, tell: b.tell, mounted_at: secs(SystemTime::now()) });
    let held: Held = Arc::default();
    let part = |job| Box::new(Part { job, held: Arc::clone(&held), io: Arc::clone(&io) });
    let mount = |inputs, at_start, doc: &str, body: Box<dyn Body>| Mount { inputs, due_in: None, at_start, doc: doc.into(), body };
    let ground = Arc::clone(&io);
    bones.remedy(REMEDY, true, Box::new(move |br: &Breach| release(&ground, br)))?;
    let doc = "rows marked for helpers, who holds each, and which helpers are ready [--all]";
    bones.project("helper-pool", 8, mount(Vec::new(), false, doc, part(Job::Query)))?;
    let after = || vec![Input::Job(TICK.into())];
    bones.mount(CLAIM, mount(after(), false, "each ready helper takes the first pooled row that fits it", part(Job::Claim)))?;
    bones.mount(RESULTS, mount(after(), false, "a settled result file closes its claimed row", part(Job::Results)))?;
    bones.mount(DONE, mount(after(), false, "the lead of each closed pooled row hears it once", part(Job::Done)))?;
    bones.mount(TTL, mount(after(), false, "each claim opens helper-pool/<row>@<claimed at>", part(Job::Ttl(bones.opener()))))?;
    let inputs = vec![Input::File(b.record_file), Input::Dir(dir), Input::Event(WAIT.into())];
    bones.mount(TICK, mount(inputs, false, "pooled rows, ready edges and result files", part(Job::Tick)))?;
    Ok(Handle { held, io: Arc::downgrade(&io) })
}

/// `fleet q helper-pool` before the tick's first pass or while an input is unavailable.
pub const UNREAD: &str = "helper-pool: UNKNOWN, awaiting a readable pool (task write, result file or keyed wait)";

fn unread() -> Vec<String> {
    vec![UNREAD.to_owned()]
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn ttl_handles_overflow_claimed_at_without_panicking() {
        let dir = std::env::temp_dir().join(format!("g5-helperpool-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("global");
        std::fs::create_dir_all(&global).unwrap();
        let rec_file = dir.join("follow.jsonl");
        std::fs::write(&rec_file, b"").unwrap();

        let bones = Bones::start(&dir).unwrap();
        let binds = Binds {
            record: Arc::new(|keep| {
                let Value::Object(m) = json!({
                    "id": "task/1",
                    "state": "open",
                    "owner": "lead-a",
                    "refs": ["helper-pool", "claimed:helper-a"],
                    "at": 1e30,
                }) else {
                    unreachable!()
                };
                Ok(if keep(&m) { vec![Value::Object(m)] } else { Vec::new() })
            }),
            record_file: rec_file,
            members: Arc::new(|| Ok(BTreeMap::new())),
            waiting: Arc::new(|_| false),
            mark: Arc::new(|_, _, _, _| Ok(())),
            close: Arc::new(|_, _| Ok(())),
            tell: Arc::new(|_, _, _| Ok(())),
        };
        mount(&bones, &global, binds).unwrap();
        bones.ask(TICK).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while bones.job(TTL).is_none_or(|j| j.runs < 1) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let job = bones.job(TTL).unwrap();
        let outcome = job.last.as_ref().map(|r| r.outcome.text());
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            job.runs >= 1 && !matches!(job.last.as_ref().map(|r| &r.outcome), Some(Outcome::Failed(_))),
            "helper-pool TTL must not panic on extreme claimed_at: {outcome:?}"
        );
    }
}

#[cfg(test)]
mod resident_panic_tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    /// task/13842 (4): a result file whose name is not UTF-8 must not panic the pool tick: `json!(PathBuf)`
    /// refuses a non-UTF-8 path (`path.to_string_lossy()` is what the event carries).
    #[test]
    fn resident_panic_helperpool_non_utf8_result_path() {
        let dir = std::env::temp_dir().join(format!("helperpool-panic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rdir = dir.join("helper-results");
        std::fs::create_dir_all(&rdir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"helperpool.result_settle_s": 0, "helperpool.result_dir": "helper-results"}"#).unwrap();
        let bad_name = OsStr::from_bytes(b"\xfftask-1.md");
        std::fs::write(rdir.join(bad_name), b"done\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let bones = Bones::start(&dir).unwrap();
        mount(&bones, &dir, Binds {
            record: Arc::new(|_| Ok(Vec::new())),
            record_file: dir.join("tasks.jsonl"),
            members: Arc::new(|| Ok(BTreeMap::new())),
            waiting: Arc::new(|_| false),
            mark: Arc::new(|_, _, _, _| Ok(())),
            close: Arc::new(|_, _| Ok(())),
            tell: Arc::new(|_, _, _| Ok(())),
        }).unwrap();
        bones.ask(TICK).expect("helperpool tick must not panic on non-UTF-8 result path");
        for _ in 0..100 {
            if bones.job(TICK).and_then(|j| j.last).is_some() { break; }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let last = bones.job(TICK).and_then(|j| j.last).map(|r| r.outcome);
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(last, Some(Outcome::Changed));
    }
}
