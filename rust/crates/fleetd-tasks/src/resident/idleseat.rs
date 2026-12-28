//!   tick `idle-seat`        every `bones.idleseat.look_s`: each registered seat's state verdict, project and role (duty 2),
//!   its held and oldest unclaimed rows of its project (the task rows, one index a pass), as
//!   `seat.idle`; then, when a seat is idle, its free lanes (duty 10's headroom) and the rows a
//!   wake would name, as the brief.
//!   projection `idle-seat`  `fleet q idle-seat`: each seat Listening with zero claimed rows, its role, since when.
//!   sub `idle-seat-wake`    each such worker seat past `bones.idleseat.after_min` with room and a row to name opens
//!   `idle-seat/<seat>@<since>` on itself, due at once, once per empty stretch.
//!   remedy `idle-seat-wake` the seat's one DM; each stale claim offered beside it tells its holder in one line.
//!
//! A row a live seat holds is never offered.

use super::{secs, values_arc, Lead, Rows, Tell};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::{Answer, Breach, Obligation};
use fleetd_bones::lane_passes::lanefill_stopped_line;
use fleetd_bones::say::{SayBook, SayOutcome, Still};
use fleetd_bones::seat_passes::format_span;
use fleetd_bones::seat_passes::lifecycle::{
    idleseat_undercap_wake_text, idleseat_wake_text, IdleIndex, IdleSeatState, IDLE_SEAT_CAP_PREFIX, IDLE_SEAT_PREFIX,
    UNDERCAP_ACK_SUFFIX,
};
use fleetd_bones::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub type Half = Arc<dyn Fn(&mut Ctx) -> Outcome + Send + Sync>;

pub const TICK: &str = "timer:kernel:tick:idle-seat";
pub const SUB: &str = "timer:kernel:sub:idle-seat-wake";
pub const REMEDY: &str = "idle-seat-wake";
const LISTENING: &str = "Listening";
const UNKNOWN: &str = "Unknown";

pub const ADVISORY_KEY: &str = "bones.idleseat.advisory_modes";
pub const ADVISORY_DEFAULT: [&str; 1] = ["codex=SIP"];
/// The mode word of a pool whose mode did not read; the order stays in force on it.
pub const MODE_UNREAD: &str = "UNKNOWN";

/// One registered seat as duty 2 reads it: its state word (`Listening`, `Unknown`, ...) or why it did not read, and its
/// record's project and role (None: did not read, never a guess).
pub struct SeatFacts {
    pub state: Result<String, String>,
    pub project: Option<String>,
    pub role: Option<String>,
}

/// How a Listening seat stands to its family's capacity order now, as the front binds it: the family word, the pool that
/// word maps to and the mode of the pool the seat draws. `mode` [`MODE_UNREAD`] when the read did not answer (the order
/// stays in force), None when no mode row reads the family (the order lifts).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SeatScope {
    pub family: Option<String>,
    pub pool: Option<String>,
    pub mode: Option<String>,
}

/// The scope of each named seat at an instant; a seat it does not name did not read and is offered every row.
pub type SeatScopes = Arc<dyn Fn(&[String], f64) -> BTreeMap<String, SeatScope> + Send + Sync>;

/// One seat's idle-seat wake headroom: free lanes (`None` when unread), measured running helpers and effective cap
/// (from `subagent_cap`, via the seat's fresh slots memo), and expiring API credit unlocked for drain.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SeatHeadroom {
    pub free_lanes: Option<i64>,
    /// Live running helpers/subagents from the seat's fresh slots memo (`None` when unread).
    pub running: Option<i64>,
    /// Effective lane cap resolved by `subagent_cap` (`None` when unread or uncapped).
    pub cap: Option<i64>,
    /// Expiring API credit above reserve unlocked for end-of-cycle drain (`Some(usd)` when `> 0.0`, else `None`).
    pub drain_usd: Option<f64>,
}

impl SeatHeadroom {
    pub fn lanes(free_lanes: Option<i64>) -> Self {
        Self { free_lanes, running: None, cap: None, drain_usd: None }
    }

    pub fn is_draining_credit(&self) -> bool {
        self.drain_usd.is_some_and(|d| d.is_finite() && d > 0.0)
    }

    /// `(running, cap)` when both are measured and `running < cap` (with `cap > 0` and positive free lanes when known).
    pub fn under_cap(&self) -> Option<(i64, i64)> {
        let (running, cap) = (self.running?, self.cap?);
        if cap <= 0 || running < 0 || running >= cap {
            return None;
        }
        if self.free_lanes.is_some_and(|f| f <= 0) {
            return None;
        }
        Some((running, cap))
    }
}

/// Every registered seat's facts; Err: the register did not read (no seat is read this pass).
pub type Seats = Arc<dyn Fn() -> Result<BTreeMap<String, SeatFacts>, String> + Send + Sync>;
pub type Headroom = Arc<dyn Fn() -> Result<BTreeMap<String, SeatHeadroom>, String> + Send + Sync>;
/// Clock source returning Unix epoch seconds (`None` uses the kernel/system clock).
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// Chat-store-backed answer-ack checker and DM ack-ledger path resolver for under-cap wakes.
#[derive(Clone)]
pub struct BlockerAcks {
    store: fleetd_chat::store::ChatStore,
}

const DM_UNDERCAP_CACHE_CAP: usize = 256;

#[derive(Clone, Default)]
struct DmUndercapSummary {
    row_ids: BTreeSet<String>,
    bones_undercap: Vec<(String, BTreeSet<String>)>,
}

impl DmUndercapSummary {
    fn fold_line(&mut self, raw: &[u8]) {
        let stripped = raw.strip_suffix(b"\n").unwrap_or(raw);
        let stripped = stripped.strip_suffix(b"\r").unwrap_or(stripped);
        if stripped.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Ok(text) = std::str::from_utf8(stripped) else {
            return;
        };
        let Ok(row) = serde_json::from_str::<fleetd_chat::types::ChatRow>(text) else {
            return;
        };
        let Some(rid) = row.id else {
            return;
        };
        self.row_ids.insert(rid.clone());
        if row.from == "bones" {
            if let Some(covered) = row.text.as_deref().and_then(parse_undercap_waiting_row_ids) {
                self.bones_undercap.push((rid, covered));
            }
        }
    }

    fn approx_bytes(&self) -> usize {
        let ids: usize = self.row_ids.iter().map(|s| s.capacity() + 24).sum();
        let wakes: usize = self
            .bones_undercap
            .iter()
            .map(|(id, cov)| id.capacity() + 24 + cov.iter().map(|c| c.capacity() + 24).sum::<usize>())
            .sum();
        ids.saturating_add(wakes)
    }
}

struct DmUndercapEntry {
    path: PathBuf,
    probe: fleetd_infra::filecache::AppendProbe,
    summary: DmUndercapSummary,
}

static DM_UNDERCAP_CACHE: OnceLock<Mutex<Vec<DmUndercapEntry>>> = OnceLock::new();

fn dm_undercap_cache() -> &'static Mutex<Vec<DmUndercapEntry>> {
    DM_UNDERCAP_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![dm_undercap_census()]));
        Mutex::new(Vec::new())
    })
}

fn dm_undercap_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "tasks.idleseat.dm_undercap",
        "idleseat.rs:DM_UNDERCAP_CACHE",
        "DM_UNDERCAP_CACHE_CAP (256) incremental DM undercap-wake summary cache",
    )
    .bound(DM_UNDERCAP_CACHE_CAP);
    let Some(held) = DM_UNDERCAP_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(held, |r, entries| {
        let bytes: usize = entries
            .capacity()
            .saturating_mul(std::mem::size_of::<DmUndercapEntry>())
            .saturating_add(entries.iter().map(|e| e.path.as_os_str().len() + e.summary.approx_bytes()).sum::<usize>());
        r.entries(entries.len()).bytes(bytes as u64)
    })
}

fn dm_undercap_evict(path: &Path) {
    if let Some(cache) = DM_UNDERCAP_CACHE.get() {
        if let Ok(mut held) = cache.lock() {
            held.retain(|e| e.path != path);
        }
    }
}

fn is_answered_ack_state(state: &str) -> bool {
    matches!(state.to_ascii_lowercase().as_str(), "blocked" | "done")
}

fn is_row_id_token(token: &str) -> bool {
    let Some((prefix, suffix)) = token.split_once('/') else {
        return false;
    };
    !prefix.is_empty()
        && !suffix.is_empty()
        && prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

fn starts_with_next_waiting_item(s: &str) -> bool {
    let end = s.find([' ', ',']).unwrap_or(s.len());
    let tok = &s[..end];
    if !is_row_id_token(tok) {
        return false;
    }
    let rest = &s[end..];
    rest.is_empty() || rest.starts_with(" (") || rest.starts_with(", ")
}

/// Extract waiting row IDs from an `idleseat_undercap_wake_text` DM body.
/// Handles commas, nested parens, and truncated unbalanced open parens inside item titles.
pub(crate) fn parse_undercap_waiting_row_ids(text: &str) -> Option<BTreeSet<String>> {
    if !text.starts_with("[ACT] @") {
        return None;
    }
    let (_, after) = text.split_once(" lanes running, these rows wait: ")?;
    let mut list = after.trim();
    if let Some(stripped) = list.strip_suffix(UNDERCAP_ACK_SUFFIX.trim()) {
        list = stripped.trim_end();
    }
    if let Some(stripped) = list.strip_suffix('.') {
        list = stripped.trim_end();
    }
    let mut out = BTreeSet::new();
    while !list.is_empty() {
        list = list.trim_start();
        let rid_end = list.find([' ', ',']).unwrap_or(list.len());
        let rid = &list[..rid_end];
        if !is_row_id_token(rid) {
            break;
        }
        out.insert(rid.to_owned());
        let rest = &list[rid_end..];
        if rest.is_empty() {
            break;
        }
        if let Some(next) = rest.strip_prefix(", ") {
            list = next;
            continue;
        }
        if let Some(after_open) = rest.strip_prefix(" (") {
            let bytes = after_open.as_bytes();
            let mut next_slice: Option<&str> = None;
            for i in 0..bytes.len() {
                if bytes[i] != b')' {
                    continue;
                }
                let tail = &after_open[i + 1..];
                if tail.is_empty() {
                    next_slice = Some("");
                    break;
                }
                if let Some(next) = tail.strip_prefix(", ") {
                    if starts_with_next_waiting_item(next) {
                        next_slice = Some(next);
                        break;
                    }
                }
            }
            let Some(next) = next_slice else {
                break;
            };
            list = next;
            continue;
        }
        break;
    }
    Some(out)
}

impl BlockerAcks {
    pub fn from_store(store: fleetd_chat::store::ChatStore) -> Self {
        Self { store }
    }

    fn dm_room_for(&self, seat: &str) -> String {
        let dm = fleetd_chat::store::dm_room(seat);
        self.store.resolve_dm_target(&dm).unwrap_or(dm)
    }

    /// Resolve the seat's DM ack ledger path (`state/ack/<slug>.jsonl`).
    pub fn ack_path(&self, seat: &str) -> PathBuf {
        let room = self.dm_room_for(seat);
        self.store.ack_path(&room)
    }

    fn latest_ack_states(&self, seat: &str) -> Result<BTreeMap<String, String>, String> {
        let room = self.dm_room_for(seat);
        let (acts, fault) = fleetd_chat::pending::ack_acts(&self.store, &room);
        if let Some(why) = fault {
            return Err(why);
        }
        if acts.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut aliases = fleetd_chat::roster::aliases_for(&self.store, seat);
        aliases.insert(seat.to_owned());
        let mut latest: BTreeMap<String, String> = BTreeMap::new();
        for act in acts.iter() {
            let from = act.get("from").and_then(Value::as_str).unwrap_or("");
            if !aliases.iter().any(|name| fleetd_chat::names::recipient_matches(from, name)) {
                continue;
            }
            let state = act.get("ackstate").and_then(Value::as_str).unwrap_or("");
            for rid in fleetd_chat::render::ack_ids(act) {
                latest.insert(rid, state.to_ascii_lowercase());
            }
        }
        Ok(latest)
    }

    /// Whether `seat` has a latest answered ack state (`blocked` or `done`, never `withdrawn`/`seen`)
    /// on any wake DM row ID in `wake_row_ids`.
    pub fn stretch_blocked(&self, seat: &str, wake_row_ids: &BTreeSet<String>) -> Result<bool, String> {
        if wake_row_ids.is_empty() {
            return Ok(false);
        }
        let latest = self.latest_ack_states(seat)?;
        Ok(wake_row_ids
            .iter()
            .any(|rid| latest.get(rid).is_some_and(|state| is_answered_ack_state(state))))
    }

    /// Alias for [`Self::stretch_blocked`]: whether `seat` answered (`blocked` or `done`) any row ID in `wake_row_ids`.
    pub fn stretch_answered(&self, seat: &str, wake_row_ids: &BTreeSet<String>) -> Result<bool, String> {
        self.stretch_blocked(seat, wake_row_ids)
    }

    /// Whether `seat`'s DM room holds a non-cleared `bones` under-cap wake DM whose latest ack from `seat`
    /// (or aliases) is `blocked` or `done` and whose waiting row IDs cover every ID in `waiting_ids`.
    pub fn waiting_rows_answered(
        &self,
        seat: &str,
        waiting_ids: &[String],
        cleared_wake_rows: &BTreeSet<String>,
    ) -> Result<bool, String> {
        let empty = BTreeSet::new();
        self.undercap_suppressed(seat, waiting_ids, &empty, cleared_wake_rows)
    }

    fn dm_undercap_summary(&self, room: &str) -> Result<DmUndercapSummary, String> {
        use fleetd_infra::filecache::{hold_newest, touch, AppendProbe, FileStamp};
        let resolved = self.store.resolve_dm_target(room).map_err(|e| e.to_string())?;
        let path = self.store.room_path(&resolved);
        if let Some(stamp) = FileStamp::of_file(&path).filter(FileStamp::settled) {
            if let Ok(mut held) = dm_undercap_cache().lock() {
                if let Some(pos) = held.iter().position(|e| e.path == path && e.probe.stamp == stamp) {
                    let out = held[pos].summary.clone();
                    touch(&mut held, pos);
                    return Ok(out);
                }
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        let mut file = match fleetd_infra::fs::open_no_follow(&path, &mut opts, true) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                dm_undercap_evict(&path);
                return Ok(DmUndercapSummary::default());
            }
            Err(e) => {
                dm_undercap_evict(&path);
                return Err(e.to_string());
            }
        };
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.file_type().is_file() {
            dm_undercap_evict(&path);
            return Err(format!("DM room {} is not a regular file", path.display()));
        }
        let post_stamp = FileStamp::from_meta(&meta);
        let existing = dm_undercap_cache().lock().ok().and_then(|mut held| {
            let pos = held.iter().position(|e| e.path == path)?;
            touch(&mut held, pos);
            let e = held.last()?;
            Some((e.probe.clone(), e.summary.clone()))
        });
        let (mut summary, mut read_to) = match existing {
            Some((probe, sum)) if probe.prefix_matches(&mut file, post_stamp) => {
                if post_stamp.len == probe.read_to {
                    return Ok(sum);
                }
                (sum, probe.read_to)
            }
            _ => (DmUndercapSummary::default(), 0u64),
        };
        file.seek(SeekFrom::Start(read_to)).map_err(|e| e.to_string())?;
        let mut reader = BufReader::with_capacity(64 << 10, &file);
        let mut line = Vec::new();
        let mut trailing: Option<Vec<u8>> = None;
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            if line.ends_with(b"\n") {
                summary.fold_line(&line);
                read_to = read_to.saturating_add(n as u64);
            } else {
                trailing = Some(line.clone());
                break;
            }
        }
        drop(reader);
        if read_to > 0
            && file.metadata().ok().is_some_and(|m| FileStamp::from_meta(&m) == post_stamp)
        {
            if let Ok(probe) = AppendProbe::capture(&mut file, post_stamp, read_to) {
                if let Ok(mut held) = dm_undercap_cache().lock() {
                    hold_newest(
                        &mut held,
                        DM_UNDERCAP_CACHE_CAP,
                        DmUndercapEntry { path: path.clone(), probe, summary: summary.clone() },
                        |a, b| a.path == b.path,
                    );
                }
            }
        }
        if let Some(last) = trailing {
            summary.fold_line(&last);
        }
        Ok(summary)
    }

    fn undercap_suppressed(
        &self,
        seat: &str,
        waiting_ids: &[String],
        prior_row_ids: &BTreeSet<String>,
        cleared_wake_rows: &BTreeSet<String>,
    ) -> Result<bool, String> {
        if waiting_ids.is_empty() {
            return Ok(false);
        }
        let latest = self.latest_ack_states(seat)?;
        if !latest.values().any(|state| is_answered_ack_state(state)) {
            return Ok(false);
        }
        let room = self.dm_room_for(seat);
        let summary = self.dm_undercap_summary(&room)?;
        let saw_prior_in_dm = prior_row_ids.iter().any(|rid| summary.row_ids.contains(rid));
        for (rid, covered) in &summary.bones_undercap {
            if cleared_wake_rows.contains(rid) {
                continue;
            }
            if !latest.get(rid).is_some_and(|state| is_answered_ack_state(state)) {
                continue;
            }
            if waiting_ids.iter().all(|w| covered.contains(w)) {
                return Ok(true);
            }
        }
        if !prior_row_ids.is_empty() && !saw_prior_in_dm {
            return Ok(prior_row_ids
                .iter()
                .any(|rid| latest.get(rid).is_some_and(|state| is_answered_ack_state(state))));
        }
        Ok(false)
    }

    fn undercap_wake_row_ids_in_dm(&self, seat: &str) -> Result<BTreeSet<String>, String> {
        let room = self.dm_room_for(seat);
        let summary = self.dm_undercap_summary(&room)?;
        Ok(summary.bones_undercap.into_iter().map(|(id, _)| id).collect())
    }
}

fn undercap_ob_id(seat: &str, since_us: i64, wake_us: i64) -> String {
    format!("{IDLE_SEAT_CAP_PREFIX}{seat}@{since_us}@{wake_us}")
}

fn undercap_row_ids(seat: &str, since_us: i64, wake_us: i64) -> [String; 3] {
    let room = fleetd_chat::store::dm_room(seat);
    let key = format!("bones/{}", undercap_ob_id(seat, since_us, wake_us));
    let legacy_key = format!("bones/{IDLE_SEAT_CAP_PREFIX}{seat}@{wake_us}");
    [
        fleetd_chat::post::keyed_id_for_room(&room, "bones", &key),
        fleetd_chat::post::keyed_id("bones", &key),
        fleetd_chat::post::keyed_id("bones", &legacy_key),
    ]
}

fn stretch_row_ids(seat: &str, since_us: i64, wakes: &[i64]) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for &wake_us in wakes {
        for id in undercap_row_ids(seat, since_us, wake_us) {
            ids.insert(id);
        }
    }
    ids
}

fn now_secs(clock: Option<&Clock>, at: std::time::SystemTime) -> f64 {
    match clock {
        Some(f) => f(),
        None => secs(at),
    }
}

struct Knobs {
    enabled: bool,
    after_min: u64,
    look_s: f64,
    row_limit: usize,
    stale_s: Option<f64>,
    retry_s: f64,
    /// `bones.idleseat.advisory_modes` words as `(family, modes)`; empty is no advisory order.
    advisory: Vec<(String, Vec<String>)>,
    /// `idleassigned::STANDDOWN_LIFT_S`, as [`crate::actuator::standdown_hold`] takes it: the one bound
    /// the idle-assigned sweep and the lane-fill door read for the same hold (task/6062).
    lift_s: f64,
    /// `bones.lanefill.stop_after_unchanged`: max unchanged under-cap wakes before stopping and paging the lead once (0 = off).
    stop_after: u64,
}

impl Knobs {
    fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        use crate::settings::{count, list, number, switch};
        let hours = number(v, "task.stale_claim_h", 2.0, 0.0, 168.0)?;
        let advisory = list(v, ADVISORY_KEY, &ADVISORY_DEFAULT)?
            .iter()
            .filter_map(|w| {
                let (family, modes) = w.split_once('=')?;
                Some((
                    family.trim().to_owned(),
                    modes.split('+').map(|m| m.trim().to_owned()).filter(|m| !m.is_empty()).collect(),
                ))
            })
            .collect();
        Ok(Knobs {
            enabled: switch(v, "bones.idleseat.enabled", true)?,
            after_min: count(v, "bones.idleseat.after_min", 5, 1, 1440)?,
            look_s: count(v, "bones.idleseat.look_s", 60, 10, 3600)? as f64,
            row_limit: count(v, "bones.idleseat.row_limit", 5, 1, 50)? as usize,
            stale_s: (hours > 0.0).then_some(hours * 3600.0),
            retry_s: number(v, "bones.idleseat.retry_s", 60.0, 1.0, 86_400.0)?,
            advisory,
            lift_s: super::idleassigned::STANDDOWN_LIFT_S,
            stop_after: count(v, "bones.lanefill.stop_after_unchanged", 2, 0, 100)?,
        })
    }

    fn fresh(&self, at: f64, now: f64) -> bool {
        now - at < self.look_s * 3.0
    }
}

fn not_a_build_slot(role: Option<&str>) -> bool {
    role.map(str::trim).is_some_and(|r| !r.is_empty() && !r.eq_ignore_ascii_case("worker"))
}

/// Whether `seat` already holds `row`, by claim or as its owner: its own rows are never filtered by its scope.
fn holds(row: &Map<String, Value>, seat: &str) -> bool {
    row.get("owner").and_then(Value::as_str).is_some_and(|o| o.eq_ignore_ascii_case(seat))
        || row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
            .any(|r| r.split_once(':').is_some_and(|(k, who)| k.eq_ignore_ascii_case("claimed") && who.eq_ignore_ascii_case(seat)))
}

/// The last plan answer: when, and per seat the unclaimed rows and stale claims a wake would name.
#[derive(Default)]
struct Brief {
    at: f64,
    rows: BTreeMap<String, Vec<String>>,
    stale: BTreeMap<String, Vec<(String, String, f64)>>,
}

#[derive(Clone, Debug)]
struct UnderCapEntry {
    since: f64,
    at: f64,
    running: i64,
    cap: i64,
    waiting: Vec<(String, Option<String>)>,
    listening: bool,
}

const UNDERCAP_SAY_KIND: &str = "idleseat.undercap";

fn undercap_about(seat: &str, running: i64, waiting_ids: &[String]) -> String {
    let mut sorted: Vec<&str> = waiting_ids.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    sorted.dedup();
    format!("{seat}|r={running}|w={}", sorted.join(","))
}

fn undercap_seat_prefix(seat: &str) -> String {
    format!("{seat}|")
}

#[derive(Default)]
struct Watch {
    proj: IdleSeatState,
    brief: Option<Brief>,
    undercap: BTreeMap<String, UnderCapEntry>,
    /// The seat's last wake, whatever rows it named: a new episode (the waiting set changed) waits it out too.
    undercap_last_woken: BTreeMap<String, f64>,
    undercap_wakes: BTreeMap<String, (i64, Vec<i64>)>,
    undercap_cleared_rows: BTreeMap<String, BTreeSet<String>>,
}

type Held = Arc<Mutex<Watch>>;

type ViewMap = BTreeMap<String, Arc<fleetd_bones::bnw::Row>>;

/// Cached `IdleIndex` keyed by the exact `Arc<ViewMap>` allocation (held as `Weak` and upgraded for strong
/// `Arc::ptr_eq`, preventing both ABA pointer reuse and stale `ViewMap` heap pinning), seat rename-alias
/// snapshot (`Weak<BTreeMap<String, String>>`), and `include_stale`.
struct CachedIndex {
    rows: Weak<ViewMap>,
    aliases: Weak<BTreeMap<String, String>>,
    include_stale: bool,
    index: IdleIndex,
}

#[cfg(test)]
fn resolve_idle_index<'a, F>(
    rows_fn: &Rows,
    cache: &'a mut Option<CachedIndex>,
    include_stale: bool,
    build: F,
) -> Option<&'a IdleIndex>
where
    F: FnOnce(&ViewMap, bool) -> IdleIndex,
{
    static EMPTY: std::sync::OnceLock<Arc<BTreeMap<String, String>>> = std::sync::OnceLock::new();
    let aliases = EMPTY.get_or_init(|| Arc::new(BTreeMap::new()));
    resolve_idle_index_with_aliases(rows_fn, aliases, cache, include_stale, build)
}

fn resolve_idle_index_with_aliases<'a, F>(
    rows_fn: &Rows,
    aliases: &Arc<BTreeMap<String, String>>,
    cache: &'a mut Option<CachedIndex>,
    include_stale: bool,
    build: F,
) -> Option<&'a IdleIndex>
where
    F: FnOnce(&ViewMap, bool) -> IdleIndex,
{
    let rows = match rows_fn() {
        Ok(r) => r,
        Err(_) => {
            *cache = None;
            return None;
        }
    };
    let hit = cache.as_ref().is_some_and(|c| {
        c.include_stale == include_stale
            && c.rows.upgrade().is_some_and(|prev| Arc::ptr_eq(&prev, &rows))
            && c.aliases.upgrade().is_some_and(|prev| Arc::ptr_eq(&prev, aliases))
    });
    if !hit {
        let index = build(&rows, include_stale);
        *cache = Some(CachedIndex {
            rows: Arc::downgrade(&rows),
            aliases: Arc::downgrade(aliases),
            include_stale,
            index,
        });
    }
    cache.as_ref().map(|c| &c.index)
}

struct Tick {
    watch: Held,
    say: SayBook,
    seats: Seats,
    rows: Rows,
    headroom: Headroom,
    root: PathBuf,
    half: Option<Half>,
    clock: Option<Clock>,
    acks: Option<BlockerAcks>,
    scopes: Option<SeatScopes>,
    cached_index: Option<CachedIndex>,
}

/// Whether `owner` is a registered seat that can still act on a row it holds; a verdict that did not read counts as live.
fn live_holder(seats: &BTreeMap<String, SeatFacts>, aliases: &BTreeMap<String, String>, owner: &str) -> bool {
    let name = aliases.get(&owner.to_lowercase()).map_or(owner, String::as_str);
    seats.iter().find(|(seat, _)| seat.eq_ignore_ascii_case(name))
        .is_some_and(|(_, f)| !matches!(&f.state, Ok(s) if crate::handoff::DEAD_SEAT_STATES.contains(&s.as_str())))
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = now_secs(self.clock.as_ref(), ctx.now);
        let k = match Knobs::of(&values_arc(&self.root)) {
            Ok(k) => k,
            Err(why) => return Outcome::Failed(why),
        };
        ctx.wake_in(super::safe_duration(k.look_s));
        if !k.enabled {
            return Outcome::Unchanged;
        }
        let seats = (self.seats)().unwrap_or_default();
        let seat_aliases = fleetd_seats::record::current_names(&self.root);
        let root = &self.root;
        let prefetched = (self.rows)();
        let rows_for_index: Rows = {
            let prefetched = prefetched.clone();
            Arc::new(move || prefetched.clone())
        };
        let (index, index_spent) = fleetd_bones::clock::Spent::of(|| {
            resolve_idle_index_with_aliases(
                &rows_for_index,
                &seat_aliases,
                &mut self.cached_index,
                k.stale_s.is_some(),
                |rows, stale| {
                let mut proj_cache: std::collections::HashMap<String, String> = std::collections::HashMap::new();
                let mut canon = |raw: &str| -> String {
                    if let Some(hit) = proj_cache.get(raw) {
                        return hit.clone();
                    }
                    let resolved = crate::custodyserve::project_key(root, Some(raw)).unwrap_or_else(|| raw.to_owned());
                    proj_cache.insert(raw.to_owned(), resolved.clone());
                    resolved
                };
                IdleIndex::build_maps_resolved(
                    rows,
                    stale,
                    &seat_aliases,
                    |a, b| a == b || canon(a) == canon(b),
                    |proj, by| crate::actuator::is_lead_unblocker(root, proj, by),
                    |proj, by| crate::actuator::is_project_lead_with_aliases(root, proj, by, &seat_aliases),
                )
            },
            )
        });
        if let Some(bytes) = index_spent.read {
            ctx.note_read("idle_index", bytes);
        }
        let listeners: Vec<String> = seats
            .iter()
            .filter(|(_, f)| matches!(&f.state, Ok(s) if s == LISTENING) && !not_a_build_slot(f.role.as_deref()))
            .map(|(seat, _)| seat.clone())
            .collect();
        let (scopes, scopes_spent) = fleetd_bones::clock::Spent::of(|| {
            self.scopes
                .as_ref()
                .filter(|_| !listeners.is_empty() && !k.advisory.is_empty())
                .map(|s| s(&listeners, now))
                .unwrap_or_default()
        });
        if let Some(bytes) = scopes_spent.read {
            ctx.note_read("seat_scopes", bytes);
        }
        let advisory = |seat: &str| -> bool {
            if k.advisory.is_empty() {
                return false;
            }
            let Some(scope) = scopes.get(seat) else {
                return false;
            };
            let mode = scope.mode.as_deref().unwrap_or("");
            k.advisory.iter().any(|(family, modes)| {
                [&scope.pool, &scope.family]
                    .iter()
                    .any(|f| f.as_deref().is_some_and(|f| f.eq_ignore_ascii_case(family)))
                    && (mode == MODE_UNREAD || modes.iter().any(|m| m.eq_ignore_ascii_case(mode)))
            })
        };
        let view = prefetched.as_ref().ok();
        let row_of = |rid: &str| view.and_then(|rows| rows.get(rid));
        let takes = |seat: &str, rid: &str| {
            !advisory(seat)
                || row_of(rid).is_some_and(|row| fleetd_bones::seat_passes::lifecycle::read_only_row(row))
        };
        let offer_rules = super::offer::Rules::of_root(root).with_lift_s(k.lift_s);
        let stood_down = |rid: &str| {
            row_of(rid).is_some_and(|row| offer_rules.held_why(row, now).is_some())
        };
        let mut candidates = BTreeSet::new();
        let mut w = hold(&self.watch);
        for (seat, facts) in &seats {
            let state = match &facts.state {
                Ok(s) if s != UNKNOWN => s,
                _ => continue, // unread: no evidence either way
            };
            let (held, rows, why) = match index {
                Some(ix) => {
                    // An advisory seat reads every candidate so the filter can keep the read-only ones within row_limit.
                    let lim = if advisory(seat) { usize::MAX } else { k.row_limit };
                    let (held, all) = ix.unclaimed(seat, lim, facts.project.as_deref());
                    let rows = all.into_iter().filter(|rid| takes(seat, rid)).take(k.row_limit).collect();
                    (Some(held), rows, None)
                }
                None => (None, Vec::new(), Some("the task fold answered nothing")),
            };
            let listening = state == LISTENING;
            if listening && !not_a_build_slot(facts.role.as_deref()) {
                let empty = held == Some(0);
                let has_waiting = index
                    .is_some_and(|ix| ix.has_waiting_rows(seat, facts.project.as_deref()));
                if empty || has_waiting {
                    candidates.insert(seat.clone());
                }
            }
            let data = json!({"seat": seat, "listening": listening, "held": held, "rows": rows, "why": why,
                "project": facts.project, "role": facts.role, "after_s": k.after_min as f64 * 60.0, "fresh_s": k.look_s * 3.0});
            w.proj.apply(now, &data);
            ctx.emit("seat.idle", &format!("{seat}@{}", (now * 1e6).round() as i64), data);
        }
        w.brief = None;
        let mut evicted_undercap = Vec::new();
        let mut clear_unchanged = Vec::new();
        let mut check_running_moved = Vec::new();
        // Filter to build-slot candidates before reading headroom: when no Listening worker is empty or has waiting
        // rows and no seat is being carried in `w.undercap`, skip the planner headroom read entirely.
        if let Some(ix) = index {
            if candidates.is_empty() && w.undercap.is_empty() {
                w.undercap_wakes.clear();
                w.undercap_last_woken.clear();
            } else if let Ok(room) = (self.headroom)() {
                let mut brief = Brief { at: now, ..Brief::default() };
                let mut seen_undercap = BTreeSet::new();
                let mut eval_seats = candidates;
                eval_seats.extend(w.undercap.keys().cloned());
                for seat in eval_seats {
                    let Some(facts) = seats.get(&seat) else {
                        continue;
                    };
                    if not_a_build_slot(facts.role.as_deref()) {
                        continue;
                    }
                    if offer_rules.seat_held_why(&seat, now).is_some() {
                        continue;
                    }
                    let listening = matches!(&facts.state, Ok(s) if s == LISTENING);
                    let Some(slot) = room.get(&seat).copied() else {
                        continue;
                    };
                    let is_empty = w.proj.seats.contains_key(&seat);
                    let undercap_pair = slot.under_cap();
                    if listening && is_empty && undercap_pair.is_none_or(|(running, _)| running == 0) {
                        clear_unchanged.push(seat.clone());
                        if !slot.free_lanes.is_some_and(|f| f > 0) {
                            continue;
                        }
                        let draining = slot.is_draining_credit();
                        let held_free = ix.free_held_by(facts.project.as_deref(), |m| live_holder(&seats, &seat_aliases, m));
                        let (_, all) = ix.unclaimed_with_drain(&seat, usize::MAX, facts.project.as_deref(), draining);
                        let mine: Vec<String> = all.into_iter().filter(|rid| takes(&seat, rid) && !held_free.contains(rid) && !stood_down(rid)).take(k.row_limit).collect();
                        if draining {
                            if let Some(entry) = w.proj.seats.get_mut(&seat) {
                                entry.rows = mine.clone();
                            }
                        }
                        // A live holder's row is its own, however long it stands: only a row nobody can act on is offered.
                        let theirs: Vec<(String, String, f64)> = ix.stale_claims(&seat, usize::MAX, facts.project.as_deref(), k.stale_s.map(|s| now - s))
                            .into_iter()
                            .filter(|(rid, owner, _)| takes(&seat, rid) && !live_holder(&seats, &seat_aliases, owner) && !stood_down(rid))
                            .take(k.row_limit)
                            .collect();
                        if !mine.is_empty() {
                            brief.rows.insert(seat.clone(), mine);
                        }
                        if !theirs.is_empty() {
                            brief.stale.insert(seat, theirs);
                        }
                    } else if let Some((running, cap)) = undercap_pair {
                        let draining = slot.is_draining_credit();
                        let held_free = ix.free_held_by(facts.project.as_deref(), |m| live_holder(&seats, &seat_aliases, m));
                        let waiting_all = ix.waiting_rows(&seat, usize::MAX, facts.project.as_deref(), draining);
                        // A seat's own held rows are never filtered by its scope; the rest must be rows it may take, a live
                        // holder's row is its own, and a stand-down holds the row until its `until` passes (task/6062).
                        let waiting: Vec<(String, Option<String>)> = waiting_all
                            .into_iter()
                            .filter(|(rid, _)| {
                                !held_free.contains(rid)
                                    && !stood_down(rid)
                                    && (row_of(rid).is_some_and(|row| holds(row, &seat)) || takes(&seat, rid))
                            })
                            .take(k.row_limit)
                            .collect();
                        if !waiting.is_empty() {
                            let since = w.undercap.get(&seat).map_or(now, |prev| prev.since);
                            w.undercap.insert(
                                seat.clone(),
                                UnderCapEntry { since, at: now, running, cap, waiting, listening },
                            );
                            seen_undercap.insert(seat);
                        } else {
                            clear_unchanged.push(seat);
                        }
                    } else if let Some(running) = slot.running {
                        // Only re-arm when running actually moved (reached a positive cap or changed from the recorded
                        // state): a transient pool headroom drop (free_lanes <= 0) or parked cap (cap <= 0) while
                        // running stayed unchanged must not reset the stop-after-unchanged counter.
                        if slot.cap.is_some_and(|cap| cap > 0 && running >= cap) {
                            clear_unchanged.push(seat);
                        } else {
                            check_running_moved.push((seat, running));
                        }
                    }
                }
                evicted_undercap = w
                    .undercap
                    .keys()
                    .filter(|seat| !seen_undercap.contains(*seat))
                    .cloned()
                    .collect();
                for seat in &evicted_undercap {
                    if let Some((since_us, wakes)) = w.undercap_wakes.get(seat).cloned() {
                        w.undercap_cleared_rows
                            .entry(seat.clone())
                            .or_default()
                            .extend(stretch_row_ids(seat, since_us, &wakes));
                    }
                }
                w.undercap.retain(|seat, _| seen_undercap.contains(seat));
                w.undercap_wakes.retain(|seat, _| seen_undercap.contains(seat));
                w.undercap_last_woken.retain(|seat, _| seen_undercap.contains(seat));
                w.brief = Some(brief);
            }
        }
        drop(w);
        for seat in clear_unchanged {
            let _ = self.say.clear_prefix(UNDERCAP_SAY_KIND, &undercap_seat_prefix(&seat), None, now);
        }
        for (seat, running) in check_running_moved {
            let prefix = undercap_seat_prefix(&seat);
            let want_running = format!("{seat}|r={running}|");
            let moved = self
                .say
                .active_abouts(UNDERCAP_SAY_KIND)
                .into_iter()
                .filter(|a| a.starts_with(&prefix))
                .any(|a| !a.starts_with(&want_running));
            if moved {
                let _ = self.say.clear_prefix(UNDERCAP_SAY_KIND, &prefix, None, now);
            }
        }
        if !evicted_undercap.is_empty() {
            if let Some(acks) = self.acks.as_ref() {
                for seat in evicted_undercap {
                    if let Ok(dm_ids) = acks.undercap_wake_row_ids_in_dm(&seat) {
                        if !dm_ids.is_empty() {
                            hold(&self.watch)
                                .undercap_cleared_rows
                                .entry(seat)
                                .or_default()
                                .extend(dm_ids);
                        }
                    }
                }
            }
        }
        match &self.half {
            Some(half) => match half(ctx) {
                Outcome::Failed(why) => Outcome::Failed(why),
                _ => Outcome::Changed,
            },
            None => Outcome::Changed,
        }
    }
}

fn wake_why(seat: &str, since_us: i64, now: f64) -> String {
    format!("{seat} has read Listening with zero claimed rows and a free lane for {} min", ((now - since_us as f64 / 1e6) / 60.0).floor())
}

fn holder_key(rid: &str, at: f64) -> String {
    format!("bones/stale-claim/{rid}@{}", at.round() as i64)
}

fn stale_owner_text(owner: &str, rid: &str, seat: &str, at: f64, now: f64) -> String {
    format!("[FYI] @{owner} {rid} shows no progress from you for {} (task.stale_claim_h), so fleet offered it to {seat}, which is \
        idle with a free lane. Keep it by acting on it (a comment or step on the row), or hand it: `fab task handoff {rid} {seat} \
        --because ...`.", format_span(now - at))
}

struct Wake {
    watch: Held,
    opener: Opener,
    tell: Tell,
    lead: Option<Lead>,
    root: PathBuf,
    clock: Option<Clock>,
    acks: Option<BlockerAcks>,
}

impl Body for Wake {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = now_secs(self.clock.as_ref(), ctx.now);
        let k = match Knobs::of(&values_arc(&self.root)) {
            Ok(k) if k.enabled => k,
            Ok(_) => return Outcome::Unchanged,
            Err(why) => return Outcome::Failed(why),
        };
        let wait = k.after_min as f64 * 60.0;
        let (mut due, mut undercap_due, mut next) = (Vec::new(), Vec::new(), None::<f64>);
        {
            let w = hold(&self.watch);
            if let Some(brief) = w.brief.as_ref().filter(|b| k.fresh(b.at, now)) {
                for (seat, row) in &w.proj.seats {
                    if !k.fresh(row.at, now) || !(brief.rows.contains_key(seat) || brief.stale.contains_key(seat)) {
                        continue;
                    }
                    let at = row.since + wait;
                    if now >= at {
                        let rows = brief.rows.get(seat).cloned().unwrap_or_default();
                        let stale = brief.stale.get(seat).cloned().unwrap_or_default();
                        due.push((seat.clone(), (row.since * 1e6).round() as i64, rows, stale));
                    } else if next.is_none_or(|n| at < n) {
                        next = Some(at);
                    }
                }
            }
            let say_book = self.opener.say_book();
            for (seat, entry) in &w.undercap {
                if !entry.listening || !k.fresh(entry.at, now) || entry.waiting.is_empty() {
                    continue;
                }
                let since_us = (entry.since * 1e6).round() as i64;
                let waiting_ids: Vec<String> = entry.waiting.iter().map(|(rid, _)| rid.clone()).collect();
                let about = undercap_about(seat, entry.running, &waiting_ids);
                let since_due = entry.since + wait;
                let last_sent = say_book
                    .episode(UNDERCAP_SAY_KIND, &about)
                    .and_then(|ep| ep.last_sent)
                    .filter(|last| now >= *last);
                let last_woken = w.undercap_last_woken.get(seat).copied().filter(|last| now >= *last);
                let cooldown_due = last_sent.into_iter().chain(last_woken).reduce(f64::max).map(|last| last + wait);
                let at = cooldown_due.map_or(since_due, |cd| since_due.max(cd));
                if now >= at {
                    let prior_wakes = w
                        .undercap_wakes
                        .get(seat)
                        .filter(|(s, _)| *s == since_us)
                        .map(|(_, ws)| ws.clone())
                        .unwrap_or_default();
                    let cleared_rows = w.undercap_cleared_rows.get(seat).cloned().unwrap_or_default();
                    undercap_due.push((
                        seat.clone(),
                        since_us,
                        entry.running,
                        entry.cap,
                        entry.waiting.clone(),
                        prior_wakes,
                        cleared_rows,
                    ));
                } else if next.is_none_or(|n| at < n) {
                    next = Some(at);
                }
            }
        }
        if let Some(at) = next {
            ctx.wake_in(super::safe_duration((at - now).max(0.0) + 0.001));
        }
        let mut failed = Vec::new();
        for (seat, since, rows, stale) in due {
            let (watch, held_seat, window, clock) = (Arc::clone(&self.watch), seat.clone(), k.look_s * 3.0, self.clock.clone());
            let stale: Vec<Value> = stale.into_iter().map(|(r, o, a)| json!([r, o, a])).collect();
            let ob = Obligation {
                id: format!("{IDLE_SEAT_PREFIX}{seat}@{since}"),
                owner: seat.clone(),
                deadline: ctx.now,
                remedy: REMEDY.into(),
                args: json!({"seat": seat, "rows": rows, "after_min": k.after_min, "stale": stale}),
                why: wake_why(&seat, since, now),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Job(TICK.into())],
                discharge: Box::new(move |at| {
                    let now = now_secs(clock.as_ref(), at);
                    let w = hold(&watch);
                    let gone = format!("{held_seat} took work or stopped reading Listening-and-empty");
                    Ok(match w.proj.seats.get(&held_seat) {
                        None => match w.proj.carried.get(&held_seat) {
                            Some((c_since, until)) if (c_since * 1e6).round() as i64 == since && now - until <= wait => None,
                            _ => Some(gone),
                        },
                        Some(h) if (h.since * 1e6).round() as i64 != since => Some(gone),
                        Some(h) if now - h.at >= window => Some(format!("{held_seat}'s reading went stale")),
                        Some(_) => None,
                    })
                }),
            };
            if let Err(e) = self.opener.obligate(ob) {
                failed.push(format!("{seat}: {e}"));
            }
        }
        let wake_us = (now * 1e6).round() as i64;
        let mut opened_undercap = false;
        let say_book = self.opener.say_book();
        for (seat, since, running, cap, waiting, prior_wakes, cleared_rows) in undercap_due {
            let waiting_ids: Vec<String> = waiting.iter().map(|(rid, _)| rid.clone()).collect();
            let seat_prefix = undercap_seat_prefix(&seat);
            if let Some(acks) = self.acks.as_ref() {
                let prior_row_ids = stretch_row_ids(&seat, since, &prior_wakes);
                if matches!(
                    acks.undercap_suppressed(&seat, &waiting_ids, &prior_row_ids, &cleared_rows),
                    Ok(true)
                ) {
                    let _ = say_book.clear_prefix(UNDERCAP_SAY_KIND, &seat_prefix, None, now);
                    continue;
                }
            }
            let about = undercap_about(&seat, running, &waiting_ids);
            let _ = say_book.clear_prefix(UNDERCAP_SAY_KIND, &seat_prefix, Some(&about), now);
            let existing = say_book.episode(UNDERCAP_SAY_KIND, &about);
            let current_sent = existing.as_ref().map_or(0, |ep| ep.sent);
            let escalate_after = (k.stop_after > 0).then(|| (k.stop_after as usize).saturating_add(1));
            let mut up = Vec::new();
            if let Some(esc) = escalate_after {
                if (current_sent as usize) + 1 >= esc {
                    if let Some(ep) = existing.as_ref().filter(|ep| !ep.told_up.is_empty()) {
                        up = ep.told_up.clone();
                    } else if let Some(lead_fn) = &self.lead {
                        match lead_fn(&seat) {
                            Err(e) => {
                                failed.push(format!(
                                    "{seat} (stopped after {current_sent} unchanged wake(s); its lead did not read: {e})"
                                ));
                                continue;
                            }
                            Ok(None) => {
                                failed.push(format!(
                                    "{seat} (stopped after {current_sent} unchanged wake(s); no lead is bound for it)"
                                ));
                                continue;
                            }
                            Ok(Some(lead_seat)) => up.push(lead_seat),
                        }
                    }
                }
            }
            let wake_text = idleseat_undercap_wake_text(&seat, running, cap, &waiting);
            let lead_text = lanefill_stopped_line(&seat, Some(running), Some(cap), &waiting_ids, current_sent);
            let still = Still::once(now)
                .repeat_after(wait)
                .escalate_after(escalate_after)
                .up(up)
                .stop_after_up(true)
                .escalated_text(lead_text);
            let outcome = self.opener.say(UNDERCAP_SAY_KIND, &about, &seat, &wake_text, &still, |d| {
                if d.escalated {
                    let key = format!("idle-seat-cap-stopped/{seat}/{}", (d.onset * 1e6).round() as i64);
                    let body = super::page(d.to, &format!("lanefill:{seat}"), d.text, &key);
                    return match (self.tell)(d.to, &body, &key) {
                        Ok(()) => Ok(()),
                        Err(e) if e.contains("reused") || e.contains("already used") => Ok(()),
                        Err(e) => Err(format!(
                            "{seat} (stopped after {} unchanged wake(s); its lead was not told: {e})",
                            d.notice.saturating_sub(1)
                        )),
                    };
                }
                let (watch, held_seat, window, clock, discharge_say) = (
                    Arc::clone(&self.watch),
                    seat.clone(),
                    k.look_s * 3.0,
                    self.clock.clone(),
                    say_book.clone(),
                );
                let acks = self.acks.clone();
                let own_row_ids = undercap_row_ids(&seat, since, wake_us);
                let ob_waiting_ids = waiting_ids.clone();
                let mut inputs = vec![Input::Job(TICK.into()), Input::Job(SUB.into())];
                if let Some(acks_ref) = self.acks.as_ref() {
                    inputs.push(Input::File(acks_ref.ack_path(&seat)));
                }
                let waiting_json: Vec<Value> = waiting.iter().map(|(rid, title)| json!([rid, title])).collect();
                let ob = Obligation {
                    id: undercap_ob_id(&seat, since, wake_us),
                    owner: seat.clone(),
                    deadline: ctx.now,
                    remedy: REMEDY.into(),
                    args: json!({"kind": "under_cap", "seat": seat, "running": running, "cap": cap, "waiting": waiting_json}),
                    why: format!("{seat} has {running} of {cap} lanes running with {} waiting row(s)", waiting.len()),
                    keep_breached: true,
                    revisable: None,
                    inputs,
                    discharge: Box::new(move |at| {
                        let now = now_secs(clock.as_ref(), at);
                        let (ground, cleared_rows) = {
                            let w = hold(&watch);
                            let ground = match w.undercap.get(&held_seat) {
                                None => Some(format!("{held_seat} is no longer under cap with waiting rows")),
                                Some(h) if (h.since * 1e6).round() as i64 != since => {
                                    Some(format!("{held_seat}'s under-cap stretch ended"))
                                }
                                Some(h) if now - h.at >= window => Some(format!("{held_seat}'s reading went stale")),
                                Some(_) => match w.undercap_wakes.get(&held_seat) {
                                    Some((s, ws)) if *s == since && ws.last().is_some_and(|&latest| latest > wake_us) => {
                                        Some(format!("{held_seat}'s under-cap wake was superseded by a newer wake"))
                                    }
                                    _ => None,
                                },
                            };
                            let cleared = w
                                .undercap_cleared_rows
                                .get(&held_seat)
                                .cloned()
                                .unwrap_or_default();
                            (ground, cleared)
                        };
                        if ground.is_some() {
                            return Ok(ground);
                        }
                        if let Some(acks) = acks.as_ref() {
                            let own_ids: BTreeSet<String> = own_row_ids.iter().cloned().collect();
                            if acks.stretch_answered(&held_seat, &own_ids)? {
                                let _ = discharge_say.clear_prefix(
                                    UNDERCAP_SAY_KIND,
                                    &undercap_seat_prefix(&held_seat),
                                    None,
                                    now,
                                );
                                return Ok(Some(format!("{held_seat} acknowledged this under-cap wake")));
                            }
                            if acks.waiting_rows_answered(&held_seat, &ob_waiting_ids, &cleared_rows)? {
                                let _ = discharge_say.clear_prefix(
                                    UNDERCAP_SAY_KIND,
                                    &undercap_seat_prefix(&held_seat),
                                    None,
                                    now,
                                );
                                return Ok(Some(format!(
                                    "{held_seat} already answered all waiting rows for this under-cap wake"
                                )));
                            }
                        }
                        Ok(None)
                    }),
                };
                match self.opener.obligate(ob) {
                    Ok(true) => {
                        let mut w = hold(&self.watch);
                        w.undercap_last_woken.insert(seat.clone(), now);
                        let entry = w.undercap_wakes.entry(seat.clone()).or_insert_with(|| (since, Vec::new()));
                        if entry.0 != since {
                            *entry = (since, vec![wake_us]);
                        } else if !entry.1.contains(&wake_us) {
                            entry.1.push(wake_us);
                        }
                        Ok(())
                    }
                    Ok(false) => Ok(()),
                    Err(e) => Err(format!("{seat}: {e}")),
                }
            });
            match outcome {
                Ok(SayOutcome::Sent { .. }) => opened_undercap = true,
                Ok(_) => {}
                Err(e) => failed.push(e),
            }
        }
        if !failed.is_empty() {
            Outcome::Failed(failed.join("; "))
        } else if opened_undercap {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

struct Query(crate::books::BookReader);

impl Body for Query {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome {
        Outcome::Unchanged
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        Some((self.0)(args))
    }
}

fn wake(root: &std::path::Path, tell: &Tell, clock: Option<&Clock>, b: &Breach) -> Answer {
    let retry = super::safe_duration(Knobs::of(&values_arc(root)).map_or(60.0, |k| k.retry_s));
    let seat = b.args.get("seat").and_then(Value::as_str).unwrap_or("");
    if b.args.get("kind").and_then(Value::as_str) == Some("under_cap") {
        let waiting: Vec<(String, Option<String>)> = b
            .args
            .get("waiting")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let rid = item.get(0)?.as_str()?.to_owned();
                let title = item.get(1).and_then(Value::as_str).map(str::to_owned);
                Some((rid, title))
            })
            .collect();
        if waiting.is_empty() {
            return Answer::Done("nothing to hand it: no waiting row was read beside it".into());
        }
        let running = b.args.get("running").and_then(Value::as_i64).unwrap_or(0);
        let cap = b.args.get("cap").and_then(Value::as_i64).unwrap_or(0);
        let text = idleseat_undercap_wake_text(seat, running, cap, &waiting);
        if let Err(why) = tell(seat, &text, &format!("bones/{}", b.id)) {
            return Answer::Retry { why: format!("wake undelivered: {why}"), after: retry };
        }
        return Answer::Done(format!("woke {seat} ({running}/{cap} lanes)"));
    }
    let words = |k: &str| -> Vec<String> {
        b.args.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
    };
    let rows = words("rows");
    let stale: Vec<(String, String, f64)> = b.args.get("stale").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|s| Some((s.get(0)?.as_str()?.to_owned(), s.get(1)?.as_str()?.to_owned(), s.get(2)?.as_f64()?))).collect();
    if rows.is_empty() && stale.is_empty() {
        return Answer::Done("nothing to hand it: no unclaimed or stale-claimed row was read beside it".into());
    }
    let now = now_secs(clock, std::time::SystemTime::now());
    let after_min = b.args.get("after_min").and_then(Value::as_u64).unwrap_or(0);
    if let Err(why) = tell(seat, &idleseat_wake_text(seat, &rows, after_min, &stale, now), &format!("bones/{}", b.id)) {
        return Answer::Retry { why: format!("wake undelivered: {why}"), after: retry };
    }
    // A holder line is a courtesy beside the offer: one no channel took is named, never retried (a reused key is no miss).
    let missed: Vec<&str> = stale.iter().filter(|(rid, owner, at)| {
        tell(owner, &stale_owner_text(owner, rid, seat, *at, now), &holder_key(rid, *at)).is_err_and(|e| !e.contains("reused"))
    }).map(|(_, owner, _)| owner.as_str()).collect();
    let offered = if stale.is_empty() { String::new() } else { format!("; offered {} stale claim(s)", stale.len()) };
    let untold = if missed.is_empty() { String::new() } else { format!("; holder line undelivered to {}", missed.join(", ")) };
    Answer::Done(format!("woke {seat}{offered}{untold}"))
}

pub fn mount(bones: &Bones, seats: Seats, rows: Rows, headroom: Headroom, tell: Tell) -> Result<(), String> {
    mount_with(bones, seats, rows, headroom, tell, None)
}

/// As `mount`, and `half` runs at the end of the same tick (duty 10's width producer, one kernel id).
pub fn mount_with(bones: &Bones, seats: Seats, rows: Rows, headroom: Headroom, tell: Tell, half: Option<Half>) -> Result<(), String> {
    let clock: Option<Clock> = None;
    mount_with_clock(bones, seats, rows, headroom, tell, half, clock)
}

/// As `mount_with`, with an optional clock override for deterministic tick/wake timing.
pub fn mount_with_clock(
    bones: &Bones,
    seats: Seats,
    rows: Rows,
    headroom: Headroom,
    tell: Tell,
    half: Option<Half>,
    clock: Option<Clock>,
) -> Result<(), String> {
    mount_with_acks(bones, seats, rows, headroom, tell, half, clock, None)
}

/// As `mount_with_clock`, with an optional `ChatStore`-backed blocker-ack checker for under-cap wakes.
#[allow(clippy::too_many_arguments)]
pub fn mount_with_acks(
    bones: &Bones,
    seats: Seats,
    rows: Rows,
    headroom: Headroom,
    tell: Tell,
    half: Option<Half>,
    clock: Option<Clock>,
    acks: Option<BlockerAcks>,
) -> Result<(), String> {
    mount_with_scopes(bones, seats, rows, headroom, tell, half, clock, acks, None)
}

/// As `mount_with_scopes`, with the seat's lead resolver (`lead_for`) so an unchanged under-cap wake
/// stops after `bones.lanefill.stop_after_unchanged` sends and pages the seat's lead once.
#[allow(clippy::too_many_arguments)]
pub fn mount_with_lead(
    bones: &Bones,
    seats: Seats,
    rows: Rows,
    headroom: Headroom,
    tell: Tell,
    half: Option<Half>,
    clock: Option<Clock>,
    acks: Option<BlockerAcks>,
    scopes: Option<SeatScopes>,
    lead: Option<Lead>,
) -> Result<(), String> {
    let watch: Held = Arc::default();
    let root = bones.state_root().to_path_buf();
    let mount = |inputs, at_start, doc: &str, body: Box<dyn Body>| Mount { inputs, due_in: None, at_start, doc: doc.into(), body };
    let home = root.clone();
    let remedy_clock = clock.clone();
    let remedy_tell = Arc::clone(&tell);
    bones.remedy(REMEDY, true, Box::new(move |b: &Breach| wake(&home, &remedy_tell, remedy_clock.as_ref(), b)))?;
    let doc = "seats Listening with zero claimed rows, and the oldest rows each could take";
    let reader: crate::books::BookReader = {
        let (watch, clock) = (Arc::clone(&watch), clock.clone());
        Arc::new(move |_args: &[String]| hold(&watch).proj.query(now_secs(clock.as_ref(), std::time::SystemTime::now())))
    };
    crate::books::register(bones.state_root(), "idle-seat", &reader);
    bones.project("idle-seat", 8, mount(Vec::new(), false, doc, Box::new(Query(reader))))?;
    let sub = Wake {
        watch: Arc::clone(&watch),
        opener: bones.opener(),
        tell,
        lead,
        root: root.clone(),
        clock: clock.clone(),
        acks: acks.clone(),
    };
    bones.mount(SUB, mount(vec![Input::Job(TICK.into())], false, "each idle worker seat with room and rows opens idle-seat/<seat>@<since>", Box::new(sub)))?;
    let tick = Tick { watch, say: bones.say_book(), seats, rows, headroom, root, half, clock, acks, scopes, cached_index: None };
    bones.mount(TICK, mount(Vec::new(), true, "each seat's state, held rows and the rows it could take, every bones.idleseat.look_s", Box::new(tick)))
}

#[allow(clippy::too_many_arguments)]
pub fn mount_with_scopes(
    bones: &Bones,
    seats: Seats,
    rows: Rows,
    headroom: Headroom,
    tell: Tell,
    half: Option<Half>,
    clock: Option<Clock>,
    acks: Option<BlockerAcks>,
    scopes: Option<SeatScopes>,
) -> Result<(), String> {
    mount_with_lead(bones, seats, rows, headroom, tell, half, clock, acks, scopes, None)
}

#[cfg(test)]
mod idleseat_zero_clone_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn idleseat_tick_indexes_5000_borrowed_rows_without_cloning() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("g5-idleseat-5k-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut raw: BTreeMap<String, Arc<Map<String, Value>>> = BTreeMap::new();
        for i in 0..4_950usize {
            let Value::Object(m) = json!({
                "id": format!("task/closed-{i:04}"),
                "status": "closed",
                "project": "alpha",
            }) else { unreachable!() };
            raw.insert(format!("task/closed-{i:04}"), Arc::new(m));
        }
        for i in 0..50usize {
            let val = if i < 2 {
                json!({
                    "id": format!("task/free-{i:02}"),
                    "status": "open",
                    "project": "alpha",
                    "ts": 1_700_000_000.0 + i as f64,
                })
            } else {
                json!({
                    "id": format!("task/owned-{i:02}"),
                    "status": "in_progress",
                    "project": "alpha",
                    "owner": "busy-seat",
                    "touched": {"ts": 1_700_000_000.0 + i as f64},
                })
            };
            let Value::Object(m) = val else { unreachable!() };
            let id = m["id"].as_str().unwrap().to_owned();
            raw.insert(id, Arc::new(m));
        }
        let shared = Arc::new(raw);
        let rows_arg = Arc::clone(&shared);
        let rows_fn: Rows = Arc::new(move || Ok(Arc::clone(&rows_arg)));
        let seats_fn: Seats = Arc::new(|| {
            Ok(BTreeMap::from([
                ("idle-seat".to_owned(), SeatFacts { state: Ok(LISTENING.to_owned()), project: Some("alpha".to_owned()), role: Some("worker".to_owned()) }),
                ("busy-seat".to_owned(), SeatFacts { state: Ok(LISTENING.to_owned()), project: Some("alpha".to_owned()), role: Some("worker".to_owned()) }),
            ]))
        });
        let headroom_fn: Headroom = Arc::new(|| {
            Ok(BTreeMap::from([
                ("idle-seat".to_owned(), SeatHeadroom::lanes(Some(2))),
                ("busy-seat".to_owned(), SeatHeadroom::lanes(Some(2))),
            ]))
        });
        let tell_fn: Tell = Arc::new(|_, _, _| Ok(()));

        let bones = Bones::start(&root).unwrap();
        mount(&bones, seats_fn, rows_fn, headroom_fn, tell_fn).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while bones.job(TICK).is_none_or(|j| j.runs < 1) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(bones.job(TICK).is_some_and(|j| j.runs >= 1), "idle-seat tick did not run");
        let lines = bones.cli(&["q".to_owned(), "idle-seat".to_owned()]).lines.join("\n");
        assert!(lines.contains("idle-seat"), "expected idle-seat in projection: {lines}");
        assert!(!lines.contains("busy-seat"), "busy-seat holds rows and must not be idle: {lines}");
        assert_eq!(Arc::strong_count(&shared), 2, "tick must drop its transient Arc clone immediately");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn idleseat_index_cache_hits_unchanged_arc_and_invalidates_on_change_stale_flip_and_drop() {
        let make_row = |v: Value| -> Arc<Map<String, Value>> {
            let Value::Object(m) = v else { unreachable!() };
            Arc::new(m)
        };
        let mut raw1: ViewMap = BTreeMap::new();
        raw1.insert(
            "task/1".to_owned(),
            make_row(json!({"id": "task/1", "status": "open", "project": "alpha", "ts": 1_700_000_000.0})),
        );
        raw1.insert(
            "task/2".to_owned(),
            make_row(json!({
                "id": "task/2",
                "status": "in_progress",
                "project": "alpha",
                "owner": "other-seat",
                "touched": {"ts": 1_700_000_000.0},
            })),
        );
        let shared1 = Arc::new(raw1);
        let current: Arc<Mutex<Result<Arc<ViewMap>, String>>> = Arc::new(Mutex::new(Ok(Arc::clone(&shared1))));
        let current_ref = Arc::clone(&current);
        let rows_fn: Rows = Arc::new(move || current_ref.lock().unwrap().clone());

        let mut cache: Option<CachedIndex> = None;
        let mut builds = 0usize;

        {
            let ix = resolve_idle_index(&rows_fn, &mut cache, true, |rows, stale| {
                builds += 1;
                IdleIndex::build_maps(rows, stale, |_| false)
            })
            .expect("first build must succeed");
            assert_eq!(builds, 1);
            assert_eq!(ix.unclaimed("idle-a", 5, Some("alpha")), (0, vec!["task/1".to_owned()]));
            assert_eq!(
                ix.stale_claims("idle-a", 5, Some("alpha"), Some(1_700_000_500.0)).len(),
                1
            );
        }
        assert_eq!(Arc::strong_count(&shared1), 2, "cache must hold Weak, never pinning ViewMap");

        // Second pass with identical Arc + include_stale hits the cache with 0 rebuilds.
        {
            let ix = resolve_idle_index(&rows_fn, &mut cache, true, |rows, stale| {
                builds += 1;
                IdleIndex::build_maps(rows, stale, |_| false)
            })
            .expect("cached hit must succeed");
            assert_eq!(builds, 1, "unchanged Arc<ViewMap> must not rebuild IdleIndex");
            assert_eq!(ix.unclaimed("idle-a", 5, Some("alpha")), (0, vec!["task/1".to_owned()]));
        }

        // Flipping include_stale invalidates the cached index even on the same Arc.
        {
            let ix = resolve_idle_index(&rows_fn, &mut cache, false, |rows, stale| {
                builds += 1;
                IdleIndex::build_maps(rows, stale, |_| false)
            })
            .expect("stale-flag flip must rebuild");
            assert_eq!(builds, 2);
            assert!(ix.stale_claims("idle-a", 5, Some("alpha"), Some(1_700_000_500.0)).is_empty());
        }

        // Drop shared1 completely before allocating shared2 (ABA safety via Weak).
        *current.lock().unwrap() = Err("swapping".to_owned());
        drop(shared1);
        let mut raw2: ViewMap = BTreeMap::new();
        raw2.insert(
            "task/3".to_owned(),
            make_row(json!({"id": "task/3", "status": "open", "project": "alpha", "ts": 1_700_000_010.0})),
        );
        let shared2 = Arc::new(raw2);
        *current.lock().unwrap() = Ok(Arc::clone(&shared2));

        {
            let ix = resolve_idle_index(&rows_fn, &mut cache, false, |rows, stale| {
                builds += 1;
                IdleIndex::build_maps(rows, stale, |_| false)
            })
            .expect("new Arc after drop must rebuild");
            assert_eq!(builds, 3, "new Arc<ViewMap> must invalidate cache even after prior Arc dropped");
            assert_eq!(ix.unclaimed("idle-a", 5, Some("alpha")), (0, vec!["task/3".to_owned()]));
        }

        // Unreadable task fold clears cache and returns None; recovery rebuilds cleanly.
        *current.lock().unwrap() = Err("fold unavailable".to_owned());
        assert!(resolve_idle_index(&rows_fn, &mut cache, false, |rows, stale| {
            builds += 1;
            IdleIndex::build_maps(rows, stale, |_| false)
        })
        .is_none());
        assert_eq!(builds, 3);

        *current.lock().unwrap() = Ok(Arc::clone(&shared2));
        assert!(resolve_idle_index(&rows_fn, &mut cache, false, |rows, stale| {
            builds += 1;
            IdleIndex::build_maps(rows, stale, |_| false)
        })
        .is_some());
        assert_eq!(builds, 4);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn wake_handles_overflow_seat_since_without_panicking() {
        let dir = std::env::temp_dir().join(format!("g5-idleseat-harden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let now = crate::clock::now();
        let mut watch = Watch::default();
        watch.proj.seats.insert(
            "idle-a".to_owned(),
            fleetd_bones::seat_passes::lifecycle::IdleEntry {
                since: 1e30,
                at: now,
                rows: vec!["task/1".to_owned()],
                role: Some("worker".to_owned()),
                fresh_s: Some(180.0),
            },
        );
        watch.brief = Some(Brief {
            at: now,
            rows: BTreeMap::from([("idle-a".to_owned(), vec!["task/1".to_owned()])]),
            stale: BTreeMap::new(),
        });
        let held = Arc::new(Mutex::new(watch));

        let bones = Bones::start(&dir).unwrap();
        let sub = Wake {
            watch: held,
            opener: bones.opener(),
            tell: Arc::new(|_, _, _| Ok(())),
            lead: None,
            root: dir.clone(),
            clock: None,
            acks: None,
        };
        bones
            .mount(
                SUB,
                Mount {
                    inputs: Vec::new(),
                    due_in: None,
                    at_start: true,
                    doc: "test".into(),
                    body: Box::new(sub),
                },
            )
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while bones.job(SUB).is_none_or(|j| j.runs < 1) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let job = bones.job(SUB).unwrap();
        let outcome = job.last.as_ref().map(|r| r.outcome.text());
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            job.runs >= 1 && !matches!(job.last.as_ref().map(|r| &r.outcome), Some(Outcome::Failed(_))),
            "idle-seat wake must not panic on extreme since: {outcome:?}"
        );
    }

    #[test]
    fn parse_undercap_waiting_row_ids_handles_nested_and_truncated_parens() {
        let nested_text = "[ACT] @acme-worker-a 0 of 48 lanes running, these rows wait: \
            acme/59 (acme: carry the guide 'staging is never owner-gated' paragraph as a determi), \
            acme/63 (ledger D2 demurrage: settle SPEC §11 (decayed credits destroyed) vs the unwire), \
            mesh/37 (LAUNCH BOARD: community credit launch on the mesh (rung tracker;), \
            mesh/41 (RUNG R7-R10 federate / governance / stewardship / volunteer economy), \
            mesh/42 (TRACK staging member trial: fresh net + shadow -> mirror -> mesh_o).";
        let got = parse_undercap_waiting_row_ids(nested_text).expect("must parse nested and truncated parens DM");
        let want: BTreeSet<String> = ["acme/59", "acme/63", "mesh/37", "mesh/41", "mesh/42"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(got, want);

        let comma_text = "[ACT] @acme-worker-b 0 of 4 lanes running, these rows wait: \
            mesh/74 (ops@example.com inbox cleanup: when the fleet runs on the ops@example.com cred,).";
        let got_comma = parse_undercap_waiting_row_ids(comma_text).expect("must parse trailing-comma title DM");
        assert_eq!(got_comma, BTreeSet::from(["mesh/74".to_owned()]));

        let mixed = "[ACT] @worker 1 of 4 lanes running, these rows wait: task/1, task/2 (note (see bar/9), more), task/3.";
        let got_mixed = parse_undercap_waiting_row_ids(mixed).expect("must parse mixed untitled + titled rows");
        assert_eq!(
            got_mixed,
            BTreeSet::from(["task/1".to_owned(), "task/2".to_owned(), "task/3".to_owned()])
        );
        let with_ack = format!("{mixed}{UNDERCAP_ACK_SUFFIX}");
        assert_eq!(
            parse_undercap_waiting_row_ids(&with_ack).expect("must parse wake ending with ack suffix"),
            got_mixed
        );

        let non_undercap = "[ACT] @worker you have read Listening with no claimed rows for 5 min.";
        assert!(parse_undercap_waiting_row_ids(non_undercap).is_none());
    }

    /// danger: stuck: BlockerAcks::undercap_suppressed and undercap_wake_row_ids_in_dm call read_room_all on every seat DM every 90s idle-seat pass (~5.8 MB/pass live)
    #[cfg(target_os = "linux")]
    #[test]
    fn blocker_acks_caches_dm_undercap_rows_across_warm_passes() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!(
            "idleseat-dm-cache-{}-{}",
            std::process::id(),
            fleetd_infra::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let chat = dir.join("chat");
        let global = dir.join("global");
        let store = fleetd_chat::store::ChatStore::new(&chat, &global);
        store.ensure_dirs().unwrap();
        let seat = "worker-a";
        let dm = fleetd_chat::store::dm_room(seat);
        let dm_path = store.room_path(&dm);
        let pad = "p".repeat(520);
        {
            let mut f = std::fs::File::create(&dm_path).unwrap();
            for i in 0..900u64 {
                let row = serde_json::json!({
                    "id": format!("dm{i:010}"), "ts": "2026-12-24T01:00:00Z", "from": "other",
                    "room": &dm, "text": format!("chatter {i} {pad}")
                });
                writeln!(f, "{row}").unwrap();
            }
            let wake = serde_json::json!({
                "id": "wake00000001", "ts": "2026-12-24T01:10:00Z", "from": "bones", "room": &dm,
                "text": format!("[ACT] @{seat} 0 of 4 lanes running, these rows wait: task/101, task/102.{UNDERCAP_ACK_SUFFIX}")
            });
            writeln!(f, "{wake}").unwrap();
        }
        let keys = ["wake00000001".to_owned()];
        let act = fleetd_chat::pending::Act { seat, keys: &keys, state: "blocked", session: Some("s1"), note: None, evidence: None };
        fleetd_chat::pending::record(&store, &dm, &act).unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        let acks = BlockerAcks::from_store(store);
        let waiting = vec!["task/101".to_owned(), "task/102".to_owned()];
        let cleared = BTreeSet::new();
        // Warm cache once.
        assert!(acks.waiting_rows_answered(seat, &waiting, &cleared).unwrap());
        assert_eq!(acks.undercap_wake_row_ids_in_dm(seat).unwrap(), BTreeSet::from(["wake00000001".to_owned()]));

        // Warm repeat over settled ~550 KiB DM must read < 16 KiB (0 B from DM file).
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert!(acks.waiting_rows_answered(seat, &waiting, &cleared).unwrap());
        assert_eq!(acks.undercap_wake_row_ids_in_dm(seat).unwrap(), BTreeSet::from(["wake00000001".to_owned()]));
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(delta < 16 * 1024, "warm BlockerAcks DM checks read {delta} B (expected < 16 KiB via incremental cache)");

        // Append a second wake DM and verify incremental pickup.
        let mut f = std::fs::OpenOptions::new().append(true).open(&dm_path).unwrap();
        writeln!(f, "{}", serde_json::json!({
            "id": "wake00000002", "ts": "2026-12-24T01:15:00Z", "from": "bones", "room": &dm,
            "text": format!("[ACT] @{seat} 0 of 4 lanes running, these rows wait: task/200.{UNDERCAP_ACK_SUFFIX}")
        })).unwrap();
        assert_eq!(
            acks.undercap_wake_row_ids_in_dm(seat).unwrap(),
            BTreeSet::from(["wake00000001".to_owned(), "wake00000002".to_owned()])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
