//! Maslow needs and esteem layers between `routes` and `work`: `tokens`, `comms`, `memory`, and `esteem`.
//! Each is ONE sensor over measured live state, never prose: a reading the producer did not make is UNMEASURED,
//! never a fabricated `ok`. Each layer's bar and owner of record are settings ([`NeedsSettings`]).
//!
//! * TOKENS: per live seat, its pool is the one the account its process runs on spends: BROKEN when a seat with
//!   work sits on a walled or spent pool whose stated reset lies past `stack.tokens.wall_short_s` and its work is not
//!   rerouted within `stack.tokens.wall_route_grace_s`, when a seat's pool is walled with no reset stated, or when the
//!   account-switch pass is stale past three of its intervals (`autoswitch.every`); a pass with no log yet is
//!   UNMEASURED, and reads "not set up" (OK) only where `nothing_to_switch` reads and no seat lives. A walled seat
//!   with no work and a stated reset is resting (OK), and a dated wall that is already over or ends within
//!   `stack.tokens.wall_short_s` is left alone (OK).
//! * COMMS: per live seat: BROKEN when its wake path is DEAF (`fleetd-chat` `beacons::wake_path`) or a row
//!   addressed to it sits unanswered past `stack.comms.unanswered_max_s`. An unproven wake path is UNMEASURED.
//! * MEMORY: per session whose last compaction falls inside `stack.memory.window_s`: BROKEN when its carry
//!   manifest (`<global>/.state/powercompact/<session>.manifest.json`) has no witness, or its compaction has landed
//!   (a main-thread `compact_boundary` appended to the transcript past the manifest's `transcript_cursor`) and the
//!   carry was never consumed (its `.consumed.json` `seen` names no `<epoch>:<attempt>` key) past
//!   `stack.memory.carry_grace_s`. PreCompact captures the carry when Claude Code starts its summary, which it
//!   precomputes minutes or hours ahead of the fold: a carry whose boundary has not landed is pending (OK), window
//!   membership and grace are counted from the proved boundary timestamp, and an unreadable, missing, replaced,
//!   rewritten, undated, unbound, or over-bound (`compaction.powercompact_stale_scan_bytes`) transcript fails closed
//!   UNMEASURED. BROKEN too when a consumed carry placed the owner's words back to a later day than the seat heard them
//!   (`<session>.heard.json` against `<session>.carry.plugin.json`).
//! * ESTEEM: over `<global>/.state/sensor-trust.json` (written by `fleetd-bones::sensors`): BROKEN when more
//!   than `stack.esteem.disagree_max` sensors sit in `disagree` state; absent or malformed trust state is
//!   UNMEASURED, never fabricated `ok`.

use fleetd_infra::filecache::FileStamp;
use super::{fmt_g, layer_state, LayerRow, LayerState, StackItem};
use fleetd_infra::fs::read_no_follow_meta;
use fleetd_infra::json::{decode, truthy_opt};
use fleetd_infra::time::ago_words as span_words;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// One measured fact, or why it was not measured. An unread fact never breaks a layer: it makes it UNMEASURED.
#[derive(Clone, Debug, PartialEq)]
pub enum Read<T> {
    Known(T),
    Unread(String),
}

/// The needs and esteem layers' bars and owners of record. Every key is a setting (`shipped_fleet.json`).
#[derive(Clone, Debug, PartialEq)]
pub struct NeedsSettings {
    /// `stack.tokens.wall_route_grace_s`: how long a seat with work may sit on a walled pool before broken.
    pub wall_route_grace_s: f64,
    /// `stack.tokens.wall_short_s`: seconds left to a wall's stated reset inside which moving work is not worth it.
    pub wall_short_s: f64,
    /// `autoswitch.every`, in seconds: the account-switch pass's interval; stale past three of its intervals it reads
    /// broken ([`NeedsSettings::switch_stale_after_s`]).
    pub switch_every_s: f64,
    /// `stack.comms.unanswered_max_s`: the oldest a row addressed to a live seat may sit unanswered: an hour past the
    /// reminder its own seat gets (`chat.owed_ask_after_s`), which ends most of them.
    pub unanswered_max_s: f64,
    /// `stack.memory.window_s`: how far back a session's last compaction is judged.
    pub memory_window_s: f64,
    /// `stack.memory.carry_grace_s`: how long after its compaction lands a carry may sit unconsumed.
    pub carry_grace_s: f64,
    /// `compaction.powercompact_stale_scan_bytes`: the transcript bytes past a carry's cut read for its boundary (the
    /// bound powercompact's own SessionStart(compact) read takes).
    pub fold_scan_bytes: u64,
    /// `stack.esteem.disagree_max`: max disagreeing sensors before esteem reads broken.
    pub esteem_disagree_max: u64,
    /// The seat named for each layer (holder.rs); a layer that names none is the stack lead's.
    pub holders: crate::holder::Holders,
    /// The fold's child memory bound (`compaction.fold_child_memory_bytes`), the bytes one working-set byte a fold
    /// costs (`compaction.fold_working_set_ratio`), and the tail window an over-bound source folds from
    /// (`compaction.fold_source_tail_bytes`, 0 = off): the memory layer's fold-window leg judges each live seat's
    /// session size against them before the seat needs the fold.
    pub fold_child_memory_bytes: u64,
    pub fold_working_set_ratio: f64,
    pub fold_source_tail_bytes: u64,
}

impl Default for NeedsSettings {
    fn default() -> Self {
        Self::from_values(&serde_json::Map::new())
    }
}

impl NeedsSettings {
    /// When the account-switch pass reads broken: this many of its intervals (`autoswitch.every`) since its last run.
    pub fn switch_stale_after_s(&self) -> f64 {
        3.0 * self.switch_every_s
    }

    /// Read the needs/esteem keys from a flat `{key: value}` settings map; absent or wrong-typed keys take shipped defaults.
    pub fn from_values(values: &serde_json::Map<String, Value>) -> Self {
        let num = |k: &str| {
            values
                .get(k)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64(k))
        };
        let count = |k: &str| {
            values
                .get(k)
                .and_then(Value::as_u64)
                .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_u64(k))
        };
        let switch_default = span_secs(&fleetd_infra::settings_read::fleet_default_text("autoswitch.every"))
            .expect("shipped autoswitch.every is a valid span");
        Self {
            wall_route_grace_s: 600.0,
            wall_short_s: 3600.0,
            switch_every_s: values
                .get("autoswitch.every")
                .and_then(Value::as_str)
                .and_then(span_secs)
                .unwrap_or(switch_default),
            unanswered_max_s: num("stack.comms.unanswered_max_s"),
            memory_window_s: 86_400.0,
            carry_grace_s: 600.0,
            fold_scan_bytes: values
                .get("compaction.powercompact_stale_scan_bytes")
                .and_then(Value::as_u64)
                .filter(|b| (4096..=268_435_456).contains(b))
                .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_u64("compaction.powercompact_stale_scan_bytes")),
            esteem_disagree_max: 0,
            holders: crate::holder::Holders::read(values, crate::settings::now_secs()),
            fold_child_memory_bytes: count("compaction.fold_child_memory_bytes"),
            fold_working_set_ratio: num("compaction.fold_working_set_ratio"),
            fold_source_tail_bytes: count("compaction.fold_source_tail_bytes"),
        }
    }

    /// The seat named for a layer (empty if unset).
    pub fn owner_of(&self, layer: &str) -> &str {
        self.holders.named(&format!("layer:{layer}")).unwrap_or_default()
    }
}

pub use fleetd_infra::time::span_secs;

enum Judged {
    Ok,
    /// Over a soft bar while a cure holds: amber, never broken and never waking anyone.
    Amber(String),
    Broken(String),
    Unmeasured(String),
}

fn item(name: &str, bar: String, judged: Vec<Judged>, ok_text: String) -> StackItem {
    let mut amber = Vec::new();
    let mut broken = Vec::new();
    let mut unread = Vec::new();
    for j in judged {
        match j {
            Judged::Broken(s) => broken.push(s),
            Judged::Amber(s) => amber.push(s),
            Judged::Unmeasured(s) => unread.push(s),
            Judged::Ok => {}
        }
    }
    if !broken.is_empty() {
        return StackItem::new(name, LayerState::Broken, broken.join("; "), bar);
    }
    if !amber.is_empty() {
        return StackItem::new(name, LayerState::Amber, amber.join("; "), bar);
    }
    if !unread.is_empty() {
        return StackItem::new(name, LayerState::Unmeasured, format!("UNKNOWN: {}", unread.join("; ")), bar);
    }
    StackItem::new(name, LayerState::Ok, ok_text, bar)
}

fn row(layer: &str, owner: &str, items: Vec<StackItem>, read_at: Option<f64>) -> LayerRow {
    let title = super::LAYERS.iter().find(|(n, _)| *n == layer).map_or(layer, |(_, t)| *t);
    LayerRow {
        layer: layer.into(),
        title: title.into(),
        state: layer_state(&items),
        items,
        read_at: read_at.map(|t| t as i64),
        owner: owner.into(),
    }
}

// -- Layer 6: tokens ---------------------------------------------------------------------------------------------------

/// The pool the account a seat's process runs on spends, as its producer read it.
#[derive(Clone, Debug, PartialEq)]
pub enum PoolState {
    Room,
    /// Walled or spent pool: `since` dates when the wall began (if known); `until` is the stated reset instant
    /// (epoch seconds), or `None` when no reset is stated (breaks the layer at once).
    Walled { since: Option<f64>, until: Option<f64> },
}

/// One live seat's tokens reading.
#[derive(Clone, Debug, PartialEq)]
pub struct TokenSeat {
    pub seat: String,
    pub account: Read<String>,
    pub pool: Read<PoolState>,
    pub has_work: Read<bool>,
    pub rerouted: Read<bool>,
    /// Whether the seat is at rest right now, as the beacon census's own rest word reads it
    /// (`fleetd_seats::wake::policy::census_rest_word`, the one word the beacon census and the capacity
    /// board both read): `Known(true)` rested, `Known(false)` awake, `Unread` why. A resting seat is out of the
    /// tokens layer's judgement, as `comms_row` has always left one out; a seat that is awake and matches no pool
    /// stays UNKNOWN.
    pub resting: Read<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TokensReading {
    pub seats: Vec<TokenSeat>,
    pub switch_last: Read<Option<f64>>,
    /// Set where the settings and the account records read and say there is nothing to switch between: no account
    /// pool and no held login, or `usage.meters` none. It rests the pass only while no seat lives.
    pub nothing_to_switch: bool,
}

/// The account-switch pass's last run: mtime of `<global>/.state/<log_file>`. Absent is `Known(None)`; symlink or IO error is `Unread`.
pub fn read_switch_pass(global_dir: &Path, log_file: &str) -> Read<Option<f64>> {
    let path = global_dir.join(".state").join(log_file);
    match std::fs::symlink_metadata(&path).and_then(|m| {
        if m.file_type().is_symlink() {
            Err(std::io::Error::other("is a symbolic link"))
        } else {
            m.modified()
        }
    }) {
        Ok(t) => Read::Known(t.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs_f64())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Read::Known(None),
        Err(e) => Read::Unread(format!("{} did not read ({e})", path.display())),
    }
}

fn judge_seat_tokens(s: &TokenSeat, set: &NeedsSettings, now: f64) -> Judged {
    // A seat resting with a stated end is out of this layer, as `comms_row` has always left one out: one resting seat
    // must not make the whole layer unmeasured. Unrested and walled is the fault the layer exists for.
    if matches!(&s.resting, Read::Known(true)) {
        return Judged::Ok;
    }
    let account = match &s.account {
        Read::Known(a) => a,
        Read::Unread(why) => return Judged::Unmeasured(format!("{} account {why}", s.seat)),
    };
    let (since, until) = match &s.pool {
        Read::Unread(why) => return Judged::Unmeasured(format!("{} pool of {account} {why}", s.seat)),
        Read::Known(PoolState::Room) => return Judged::Ok,
        Read::Known(PoolState::Walled { since, until }) => (*since, *until),
    };
    let Some(until) = until.filter(|u| u.is_finite()) else {
        return Judged::Broken(format!("{} on {account}: walled with no reset stated", s.seat));
    };
    if until <= now || until - now <= set.wall_short_s {
        return Judged::Ok;
    }
    match &s.has_work {
        Read::Unread(why) => return Judged::Unmeasured(format!("{} on walled {account}: work {why}", s.seat)),
        Read::Known(false) => return Judged::Ok,
        Read::Known(true) => {}
    }
    if s.rerouted == Read::Known(true) {
        return Judged::Ok;
    }
    let Some(since) = since else {
        return Judged::Unmeasured(format!("{} on walled {account} with work: the wall names no start", s.seat));
    };
    if now - since <= set.wall_route_grace_s {
        return Judged::Ok;
    }
    match &s.rerouted {
        Read::Unread(why) => {
            Judged::Unmeasured(format!("{} on walled {account} with work {}: reroute {why}", s.seat, span_words(now - since)))
        }
        _ => Judged::Broken(format!("{} on {account}: walled {} with work not rerouted", s.seat, span_words(now - since))),
    }
}

/// The `tokens` layer: one sensor over every live seat's pool and the account-switch pass.
pub fn tokens_row(r: &TokensReading, set: &NeedsSettings, now: f64) -> LayerRow {
    let mut judged: Vec<Judged> = r.seats.iter().map(|s| judge_seat_tokens(s, set, now)).collect();
    let stale_after = set.switch_stale_after_s();
    let rests = r.nothing_to_switch && r.seats.is_empty();
    judged.push(match &r.switch_last {
        Read::Unread(why) => Judged::Unmeasured(format!("account-switch pass {why}")),
        Read::Known(None) if rests => Judged::Ok,
        Read::Known(None) => Judged::Unmeasured("account-switch pass: no run recorded".into()),
        Read::Known(Some(at)) if now - at > stale_after => {
            Judged::Broken(format!("account-switch pass last ran {} ago", span_words(now - at)))
        }
        Read::Known(Some(_)) => Judged::Ok,
    });
    let bar = format!(
        "no seat walled with no reset stated, none with work on a wall past {}s, switch pass inside {}s",
        fmt_g(set.wall_route_grace_s),
        fmt_g(stale_after)
    );
    let ok = if rests && r.switch_last == Read::Known(None) {
        "not set up: no agent lives and there is no account to switch".to_owned()
    } else {
        format!("{} live seat(s) on pools with room or resting; switch pass fresh", r.seats.len())
    };
    row("tokens", set.owner_of("tokens"), vec![item("seat pools", bar, judged, ok)], Some(now))
}

// -- Layer 7: comms ----------------------------------------------------------------------------------------------------

/// One live seat's comms reading.
#[derive(Clone, Debug, PartialEq)]
pub struct CommsSeat {
    pub seat: String,
    pub wake: Read<String>,
    /// How many addressed rows the seat owes, and the oldest one's time and row id.
    pub owed: Read<Option<(i64, f64, String)>>,
    /// Whether the seat is taking a turn right now: the SAME word `fleet seat availability` prints, which is the one
    /// classifier's answer (`fleetd_seats::state::Facts::classify`, `WORKING` at `turn == TURN_MID`). A seat mid-turn
    /// is not deaf: its rows reach it at its next tool call, so a DEAF wake path says nothing is wrong while it works.
    /// A seat between turns keeps the DEAF verdict as it is.
    pub in_a_turn: Read<bool>,
    /// The reset its wall stated (the seat record's wall episode): until then it owes nothing, and a row's age counts
    /// from there. None is no stated wall, so a sick seat is still named.
    pub walled_until: Option<f64>,
}

/// The `comms` layer: one sensor over every live seat's wake path and its addressed rows.
pub fn comms_row(seats: &[CommsSeat], set: &NeedsSettings, now: f64) -> LayerRow {
    let mut judged = Vec::new();
    let mut owed = Vec::new();
    for s in seats {
        if matches!(&s.wake, Read::Known(w) if w == "RESTING") {
            judged.push(Judged::Ok);
            continue;
        }
        judged.push(match &s.wake {
            // A seat taking a turn is not deaf: its rows reach it at its next tool call. Between turns DEAF stays
            // DEAF, word for word, and an unread turn never turns DEAF into an all-clear.
            Read::Known(w) if w == "DEAF" => {
                if matches!(&s.in_a_turn, Read::Known(true)) {
                    Judged::Ok
                } else {
                    Judged::Broken(format!("{} DEAF (no live beacon)", s.seat))
                }
            }
            // The census's other unreachable words. UNPROVEN stays its own: neither an all-clear nor a break.
            Read::Known(w) if matches!(w.as_str(), "DEAF-IN-EFFECT" | "MISROUTED" | "VACANT") => {
                Judged::Broken(format!("{} {w} (a row will not reach it)", s.seat))
            }
            Read::Known(w) if w == "UNPROVEN" => Judged::Unmeasured(format!("{} wake path UNPROVEN", s.seat)),
            Read::Known(_) => Judged::Ok,
            Read::Unread(why) => Judged::Unmeasured(format!("{} wake path {why}", s.seat)),
        });
        judged.push(match &s.owed {
            Read::Known(Some((n, at, id))) if now - s.walled_until.map_or(*at, |until| at.max(until)) > set.unanswered_max_s => {
                owed.push((s.seat.clone(), *n, id.clone()));
                Judged::Broken(format!(
                    "{} owes {} addressed row{} unanswered, oldest {} (row {id}: answer it, or fleet chat ack {id} done)",
                    s.seat,
                    n,
                    if *n == 1 { "" } else { "s" },
                    span_words(now - at)
                ))
            }
            Read::Known(_) => Judged::Ok,
            Read::Unread(why) => Judged::Unmeasured(format!("{} addressed rows {why}", s.seat)),
        });
    }
    let bar = format!("no live seat DEAF, none owing an addressed row past {}s", fmt_g(set.unanswered_max_s));
    let ok = format!("{} live seat(s) wakeable and answering", seats.len());
    let owes = (owed.len() == 1 && judged.iter().filter(|j| matches!(j, Judged::Broken(_))).count() == 1)
        .then(|| owed.into_iter().next())
        .flatten();
    let mut item = item("seat wake and answers", bar, judged, ok);
    item.owes = owes;
    row("comms", set.owner_of("comms"), vec![item], Some(now))
}

// -- Layer 8: memory ---------------------------------------------------------------------------------------------------

/// One session's last compaction carry, as its manifest, its consumed record and its transcript past the cut say.
#[derive(Clone, Debug, PartialEq)]
pub struct CarryRecord {
    pub session: String,
    pub seat: String,
    pub captured_at: f64,
    pub witness: bool,
    pub consumed: bool,
    pub fold: CarryFold,
    /// The compaction placed the owner's words back to a later day than the seat heard them: said, or None.
    pub short: Option<String>,
}

/// Whether the compaction a carry was captured for has landed: Claude Code starts its summary (and PreCompact captures the
/// carry) minutes before the fold, and the carry is consumed only when the fold's SessionStart(compact) answers.
#[derive(Clone, Debug, PartialEq)]
pub enum CarryFold {
    /// Not read past the cut: the carry is consumed, still inside its grace, or a checkpoint's (written as its step lands),
    /// so its capture time stands for the fold's.
    AtCapture,
    /// No `compact_boundary` appended past the carry's cut yet: the fold has not happened, so nothing is owed.
    Pending,
    /// A `compact_boundary` appended past the cut, at its own time when the record states one that reads.
    Landed(Option<f64>),
    /// The transcript past the cut did not read here: why.
    Unread(String),
}

// Cache only the manifest fields needed to recheck the live transcript, not the carry payload.
#[derive(Clone)]
struct TranscriptCut {
    path: Option<String>,
    size: Option<u64>,
    cursor: Option<(u64, u64, u64, String)>,
}

const POWERCOMPACT_CACHE_CAP: usize = 512;
const BOUNDARY_PROOF_BYTES: usize = 64;
const BOUNDARY_CHUNK_BYTES: usize = 64 * 1024;
const BOUNDARY_ZERO_OFFSET_SLACK_S: f64 = 5.0;

#[derive(Clone)]
enum CachedManifest {
    Valid {
        captured_at: f64,
        precompact_at: f64,
        generation: String,
        attempt: String,
        checkpoint: bool,
        session: String,
        seat: String,
        witness: bool,
        cut: Box<TranscriptCut>,
    },
    MissingField { captured_at: Option<f64>, why: String },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum BoundaryOutcome {
    Pending,
    Landed(Option<f64>),
}

#[derive(Clone)]
struct BoundaryCacheEntry {
    stat: FileStamp,
    scanned_to: u64,
    proof: Vec<u8>,
    outcome: BoundaryOutcome,
}

// The anchor and zero-offset timestamp floor both affect the scan result.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BoundaryCacheKey {
    path: PathBuf,
    cut: u64,
    offset: u64,
    anchor: String,
    min_ts_bits: Option<u64>,
}

#[derive(Default)]
struct PowercompactCache {
    clock: u64,
    manifests: HashMap<(PathBuf, u64), (u64, FileStamp, CachedManifest)>,
    consumed: HashMap<(PathBuf, u64), (u64, FileStamp, Vec<String>)>,
    boundaries: HashMap<BoundaryCacheKey, (u64, BoundaryCacheEntry)>,
}

impl PowercompactCache {
    fn trim_manifests(&mut self) {
        if self.manifests.len() < POWERCOMPACT_CACHE_CAP {
            return;
        }
        let drop_n = (POWERCOMPACT_CACHE_CAP / 4).max(1);
        let mut by_age: Vec<(u64, (PathBuf, u64))> =
            self.manifests.iter().map(|(k, (t, _, _))| (*t, k.clone())).collect();
        by_age.sort_unstable_by_key(|(t, _)| *t);
        for (_, k) in by_age.into_iter().take(drop_n) {
            self.manifests.remove(&k);
        }
    }

    fn trim_consumed(&mut self) {
        if self.consumed.len() < POWERCOMPACT_CACHE_CAP {
            return;
        }
        let drop_n = (POWERCOMPACT_CACHE_CAP / 4).max(1);
        let mut by_age: Vec<(u64, (PathBuf, u64))> =
            self.consumed.iter().map(|(k, (t, _, _))| (*t, k.clone())).collect();
        by_age.sort_unstable_by_key(|(t, _)| *t);
        for (_, k) in by_age.into_iter().take(drop_n) {
            self.consumed.remove(&k);
        }
    }

    fn trim_boundaries(&mut self) {
        if self.boundaries.len() < POWERCOMPACT_CACHE_CAP {
            return;
        }
        let drop_n = (POWERCOMPACT_CACHE_CAP / 4).max(1);
        let mut by_age: Vec<(u64, BoundaryCacheKey)> =
            self.boundaries.iter().map(|(k, (t, _))| (*t, k.clone())).collect();
        by_age.sort_unstable_by_key(|(t, _)| *t);
        for (_, k) in by_age.into_iter().take(drop_n) {
            self.boundaries.remove(&k);
        }
    }
}

static POWERCOMPACT_CACHE: OnceLock<Mutex<PowercompactCache>> = OnceLock::new();

fn powercompact_cache() -> &'static Mutex<PowercompactCache> {
    POWERCOMPACT_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "bones.stack_pass.memory",
                "stack_pass/needs.rs:POWERCOMPACT_CACHE",
                "stat-keyed powercompact manifest, consumed, and transcript boundary cache",
            )
            .bound(POWERCOMPACT_CACHE_CAP * 3);
            let Some(held) = POWERCOMPACT_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| {
                r.entries(c.manifests.len() + c.consumed.len() + c.boundaries.len())
            })])
        });
        Mutex::new(PowercompactCache::default())
    })
}

fn parse_manifest_doc(doc: &Value, name: &str, stem: &str) -> CachedManifest {
    let Some(captured_at) = doc.get("captured_at").and_then(Value::as_f64) else {
        return CachedManifest::MissingField { captured_at: None, why: format!("{name} names no captured_at") };
    };
    let s = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let field = |k: &str| match doc.get(k) {
        Some(Value::String(t)) if !t.trim().is_empty() => Some(t.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let (Some(epoch), Some(attempt)) = (field("compact_epoch"), field("carry_attempt")) else {
        return CachedManifest::MissingField {
            captured_at: Some(captured_at),
            why: format!("{name} names no compact_epoch and carry_attempt generation"),
        };
    };
    let family = s("family");
    // The checkpoint writer records its step key alone (powercompact/attach.rs), not a fold budget key.
    let checkpoint = family == "agy"
        && doc.get("checkpoint_step").and_then(Value::as_u64).is_some_and(|step| {
            epoch == format!("agy-step-{step}") && attempt == format!("agy:{step}")
        });
    let precompact_at = epoch.parse::<f64>().ok().filter(|v| v.is_finite()).unwrap_or(captured_at);
    let generation = format!("{epoch}:{attempt}");
    let session = Some(s("session_id")).filter(|x| !x.is_empty()).unwrap_or_else(|| stem.to_owned());
    let cursor = doc.get("transcript_cursor").and_then(Value::as_object).and_then(|c| {
        let u = |k: &str| c.get(k).and_then(Value::as_u64);
        Some((u("offset")?, u("dev")?, u("ino")?, c.get("anchor")?.as_str()?.to_owned()))
    });
    CachedManifest::Valid {
        cut: Box::new(TranscriptCut {
            path: Some(s("transcript_path")).filter(|p| !p.trim().is_empty()),
            size: doc.get("transcript_size").and_then(Value::as_u64),
            cursor,
        }),
        captured_at,
        precompact_at,
        generation,
        attempt,
        checkpoint,
        session,
        seat: s("seat"),
        witness: !s("witness_sha").is_empty(),
    }
}

fn read_manifest_cached(path: &Path, name: &str, stem: &str, max_bytes: u64) -> Result<CachedManifest, String> {
    let key = (path.to_path_buf(), max_bytes);
    if let Ok(md) = std::fs::symlink_metadata(path) {
        if md.file_type().is_file() {
            let stamp = FileStamp::from_meta(&md);
            if let Ok(mut guard) = powercompact_cache().lock() {
                let tick = guard.clock.wrapping_add(1);
                guard.clock = tick;
                if let Some((used, st, cached)) = guard.manifests.get_mut(&key) {
                    if *st == stamp {
                        *used = tick;
                        return Ok(cached.clone());
                    }
                }
            }
        }
    }
    let parsed = (|| -> Result<(CachedManifest, FileStamp, bool), String> {
        let (bytes, _, meta) = read_no_follow_meta(path, max_bytes, false).map_err(|e| e.to_string())?;
        let doc = decode::<Value>(&bytes).map_err(|e| e.to_string())?;
        Ok((parse_manifest_doc(&doc, name, stem), FileStamp::from_meta(&meta), meta.file_type().is_file()))
    })();
    match parsed {
        Ok((entry, stamp, is_file)) => {
            if is_file
                && std::fs::symlink_metadata(path).is_ok_and(|md| {
                    md.file_type().is_file() && FileStamp::from_meta(&md) == stamp
                })
            {
                if let Ok(mut guard) = powercompact_cache().lock() {
                    if !guard.manifests.contains_key(&key) {
                        guard.trim_manifests();
                    }
                    let tick = guard.clock.wrapping_add(1);
                    guard.clock = tick;
                    guard.manifests.insert(key, (tick, stamp, entry.clone()));
                }
            }
            Ok(entry)
        }
        Err(e) => {
            if let Ok(mut guard) = powercompact_cache().lock() {
                guard.manifests.remove(&key);
            }
            Err(e)
        }
    }
}

fn read_consumed_cached(path: &Path, stem: &str, max_bytes: u64) -> Result<Option<Vec<String>>, String> {
    let key = (path.to_path_buf(), max_bytes);
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_file() => {
            let stamp = FileStamp::from_meta(&md);
            if let Ok(mut guard) = powercompact_cache().lock() {
                let tick = guard.clock.wrapping_add(1);
                guard.clock = tick;
                if let Some((used, st, seen)) = guard.consumed.get_mut(&key) {
                    if *st == stamp {
                        *used = tick;
                        return Ok(Some(seen.clone()));
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut guard) = powercompact_cache().lock() {
                guard.consumed.remove(&key);
            }
            return Ok(None);
        }
        _ => {}
    }
    let parsed = (|| -> Result<(Vec<String>, FileStamp, bool), String> {
        let (bytes, _, meta) = read_no_follow_meta(path, max_bytes, false).map_err(|e| e.to_string())?;
        let doc = decode::<Value>(&bytes).map_err(|e| e.to_string())?;
        let Some(arr) = doc.get("seen").and_then(Value::as_array) else {
            return Err(format!("{stem}.consumed.json holds no seen list"));
        };
        let seen = arr.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        Ok((seen, FileStamp::from_meta(&meta), meta.file_type().is_file()))
    })();
    match parsed {
        Ok((seen, stamp, is_file)) => {
            if is_file
                && std::fs::symlink_metadata(path).is_ok_and(|md| {
                    md.file_type().is_file() && FileStamp::from_meta(&md) == stamp
                })
            {
                if let Ok(mut guard) = powercompact_cache().lock() {
                    if !guard.consumed.contains_key(&key) {
                        guard.trim_consumed();
                    }
                    let tick = guard.clock.wrapping_add(1);
                    guard.clock = tick;
                    guard.consumed.insert(key, (tick, stamp, seen.clone()));
                }
            }
            Ok(Some(seen))
        }
        Err(e) => {
            if let Ok(mut guard) = powercompact_cache().lock() {
                guard.consumed.remove(&key);
            }
            if matches!(std::fs::symlink_metadata(path), Err(ioe) if ioe.kind() == std::io::ErrorKind::NotFound) {
                return Ok(None);
            }
            if e.contains("holds no seen list") {
                Err(e)
            } else {
                Err(format!("{stem}.consumed.json did not read ({e})"))
            }
        }
    }
}

fn read_boundary_proof(file: &mut std::fs::File, offset: u64, len: usize) -> Option<Vec<u8>> {
    if len == 0 || offset < len as u64 {
        return Some(Vec::new());
    }
    file.seek(SeekFrom::Start(offset - len as u64)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn parse_compact_boundary_line(line: &[u8], min_ts: Option<f64>) -> Option<Option<f64>> {
    let needle = fleetd_infra::transcript::BOUNDARY_NEEDLE.as_bytes();
    if !line.windows(needle.len()).any(|w| w == needle) {
        return None;
    }
    let Value::Object(rec) = decode::<Value>(line.trim_ascii()).ok()? else {
        return None;
    };
    if truthy_opt(rec.get("isSidechain")) {
        return None;
    }
    let ts = fleetd_infra::transcript::compact_boundary(&rec)?;
    if let (Some(floor), Some(at)) = (min_ts, ts) {
        if at < floor {
            return None;
        }
    }
    Some(ts)
}

fn is_racy_mtime(stamp: &FileStamp) -> bool {
    let Ok(now) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return true;
    };
    let now_s = now.as_secs() as i64;
    (now_s - stamp.mtime).abs() <= 2 || (now_s - stamp.ctime).abs() <= 2
}

fn store_boundary_entry(target: &Path, key: BoundaryCacheKey, stamp: FileStamp, entry: BoundaryCacheEntry) {
    if std::fs::symlink_metadata(target).is_ok_and(|md| {
        md.file_type().is_file() && FileStamp::from_meta(&md) == stamp
    }) {
        if let Ok(mut guard) = powercompact_cache().lock() {
            if !guard.boundaries.contains_key(&key) {
                guard.trim_boundaries();
            }
            let tick = guard.clock.wrapping_add(1);
            guard.clock = tick;
            guard.boundaries.insert(key, (tick, entry));
        }
    }
}

fn cached_outcome_within_bound(entry: &BoundaryCacheEntry, file_len: u64, scan_limit: u64, scan_bytes: u64) -> CarryFold {
    match entry.outcome {
        BoundaryOutcome::Landed(at) => {
            if entry.scanned_to <= scan_limit {
                CarryFold::Landed(at)
            } else {
                CarryFold::Unread(format!("transcript including the cut exceeds the {scan_bytes}-byte scan bound"))
            }
        }
        BoundaryOutcome::Pending => {
            if file_len <= scan_limit {
                CarryFold::Pending
            } else {
                CarryFold::Unread(format!("transcript including the cut exceeds the {scan_bytes}-byte scan bound"))
            }
        }
    }
}

/// The first main-thread `compact_boundary` appended to a carry manifest's transcript past its `transcript_cursor`
/// offset, reading at most `scan_bytes` (an unterminated last line is still being written and is not read).
///
/// The transcript must be the one the cursor bound (device, inode, line start and anchor) and no shorter than the cut.
/// Uses a stat-keyed incremental cache so unchanged transcripts incur zero tail re-reads in steady state and appended
/// turns scan only newly written bytes.
fn fold_past_cut_cached(binding: &TranscriptCut, precompact_at: f64, scan_bytes: u64) -> CarryFold {
    use fleetd_infra::transcript::{manifest_cut_matches, manifest_cut_start};
    let Some(path) = binding.path.as_deref() else {
        return CarryFold::Unread("its manifest names no transcript".into());
    };
    let target = match fleetd_infra::fs::shared_target(Path::new(path)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return CarryFold::Unread(format!("transcript not on this host ({path})"));
        }
        Err(e) => return CarryFold::Unread(format!("transcript did not open ({e})")),
    };
    let pre_meta = match std::fs::symlink_metadata(&target) {
        Ok(m) if m.file_type().is_file() => m,
        Ok(_) => return CarryFold::Unread("transcript is not a regular file".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return CarryFold::Unread(format!("transcript not on this host ({path})"));
        }
        Err(e) => return CarryFold::Unread(format!("transcript did not stat ({e})")),
    };
    let Some((offset, dev, ino, ref expected)) = binding.cursor else {
        return CarryFold::Unread("its manifest binds no transcript cursor".into());
    };
    let Some(cut) = binding.size.filter(|&n| n >= offset) else {
        return CarryFold::Unread("missing or inconsistent transcript cut".into());
    };
    let start = manifest_cut_start(cut, offset);
    if cut - start > fleetd_infra::transcript::MAX_ANCHOR_BYTES {
        return CarryFold::Unread("transcript anchor exceeds the capture limit".into());
    }
    let Some(remaining) = scan_bytes.checked_sub(cut - start) else {
        return CarryFold::Unread("transcript anchor exceeds the scan bound".into());
    };
    let scan_limit = cut.saturating_add(remaining);
    let min_ts = (offset == 0).then_some(precompact_at - BOUNDARY_ZERO_OFFSET_SLACK_S);
    let key = BoundaryCacheKey {
        path: PathBuf::from(path),
        cut,
        offset,
        anchor: expected.clone(),
        min_ts_bits: min_ts.map(f64::to_bits),
    };
    let evict = || {
        if let Ok(mut guard) = powercompact_cache().lock() {
            guard.boundaries.remove(&key);
        }
    };

    let pre_stamp = FileStamp::from_meta(&pre_meta);
    if (pre_stamp.dev, pre_stamp.ino) != (dev, ino) || pre_stamp.len < cut {
        evict();
        return CarryFold::Unread("transcript replaced or cut short since the carry's capture".into());
    }
    let prior = if let Ok(mut guard) = powercompact_cache().lock() {
        let tick = guard.clock.wrapping_add(1);
        guard.clock = tick;
        if let Some((used, entry)) = guard.boundaries.get_mut(&key) {
            if entry.stat == pre_stamp && !is_racy_mtime(&pre_stamp) {
                *used = tick;
                return cached_outcome_within_bound(entry, pre_stamp.len, scan_limit, scan_bytes);
            }
            Some(entry.clone())
        } else {
            None
        }
    } else {
        None
    };

    let mut fh = match fleetd_infra::transcript::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict();
            return CarryFold::Unread(format!("transcript not on this host ({path})"));
        }
        Err(e) => {
            evict();
            return CarryFold::Unread(format!("transcript did not open ({e})"));
        }
    };
    let meta = match fh.metadata() {
        Ok(m) if m.is_file() => m,
        Ok(_) => {
            evict();
            return CarryFold::Unread("transcript is not a regular file".into());
        }
        Err(e) => {
            evict();
            return CarryFold::Unread(format!("transcript did not stat ({e})"));
        }
    };
    let stamp = FileStamp::from_meta(&meta);
    if (stamp.dev, stamp.ino) != (dev, ino) || stamp.len < cut {
        evict();
        return CarryFold::Unread("transcript replaced or cut short since the carry's capture".into());
    }
    let mut anchor = vec![0u8; (cut - start) as usize];
    if let Err(e) = fh.seek(SeekFrom::Start(start)).and_then(|_| fh.read_exact(&mut anchor)) {
        evict();
        return CarryFold::Unread(format!("transcript cut did not read ({e})"));
    }
    if !manifest_cut_matches(start, offset, &anchor, Some(expected)) {
        evict();
        return CarryFold::Unread("transcript cut rewritten since the carry's capture".into());
    }

    if let Some(ref entry) = prior {
        if entry.stat == stamp {
            return cached_outcome_within_bound(entry, stamp.len, scan_limit, scan_bytes);
        }
    }
    if stamp.len == cut && offset == cut {
        store_boundary_entry(
            &target,
            key,
            stamp,
            BoundaryCacheEntry {
                stat: stamp,
                scanned_to: cut,
                proof: Vec::new(),
                outcome: BoundaryOutcome::Pending,
            },
        );
        return CarryFold::Pending;
    }

    let mut scan_from = offset;
    if let Some(entry) = prior {
        let same_file = entry.stat.dev == stamp.dev
            && entry.stat.ino == stamp.ino
            && stamp.len >= entry.scanned_to
            && entry.scanned_to >= offset;
        let proof_ok = same_file
            && (entry.scanned_to == offset
                || (!entry.proof.is_empty()
                    && read_boundary_proof(&mut fh, entry.scanned_to, entry.proof.len()).as_deref()
                        == Some(entry.proof.as_slice())));
        if proof_ok {
            if let BoundaryOutcome::Landed(at) = entry.outcome {
                store_boundary_entry(
                    &target,
                    key,
                    stamp,
                    BoundaryCacheEntry { stat: stamp, ..entry },
                );
                return if entry.scanned_to <= scan_limit {
                    CarryFold::Landed(at)
                } else {
                    CarryFold::Unread(format!(
                        "transcript including the cut exceeds the {scan_bytes}-byte scan bound"
                    ))
                };
            }
            scan_from = entry.scanned_to;
        }
    }

    let mut line_buf: Vec<u8> = Vec::new();
    let mut committed = scan_from;
    let mut pos = if scan_from < cut {
        line_buf.extend_from_slice(&anchor[(scan_from - start) as usize..]);
        cut
    } else {
        scan_from
    };
    let read_end = stamp.len.min(scan_limit);
    if fh.seek(SeekFrom::Start(pos)).is_err() {
        evict();
        return CarryFold::Unread("transcript seek failed".into());
    }
    let mut chunk = vec![0u8; BOUNDARY_CHUNK_BYTES];
    let mut shortened = false;
    while pos < read_end {
        let want = (read_end - pos).min(BOUNDARY_CHUNK_BYTES as u64) as usize;
        let n = match fh.read(&mut chunk[..want]) {
            Ok(0) => {
                shortened = true;
                break;
            }
            Ok(n) => n,
            Err(e) => {
                evict();
                return CarryFold::Unread(format!("transcript did not read ({e})"));
            }
        };
        pos += n as u64;
        let mut cursor = 0usize;
        while cursor < n {
            if let Some(rel) = chunk[cursor..n].iter().position(|&b| b == b'\n') {
                let seg = &chunk[cursor..cursor + rel];
                let found = if line_buf.is_empty() {
                    committed += seg.len() as u64 + 1;
                    parse_compact_boundary_line(seg, min_ts)
                } else {
                    line_buf.extend_from_slice(seg);
                    committed += line_buf.len() as u64 + 1;
                    let res = parse_compact_boundary_line(&line_buf, min_ts);
                    line_buf.clear();
                    res
                };
                if let Some(at) = found {
                    let plen = BOUNDARY_PROOF_BYTES.min(committed as usize);
                    if let Some(proof) = read_boundary_proof(&mut fh, committed, plen) {
                        store_boundary_entry(
                            &target,
                            key,
                            stamp,
                            BoundaryCacheEntry {
                                stat: stamp,
                                scanned_to: committed,
                                proof,
                                outcome: BoundaryOutcome::Landed(at),
                            },
                        );
                    }
                    return CarryFold::Landed(at);
                }
                cursor += rel + 1;
            } else {
                line_buf.extend_from_slice(&chunk[cursor..n]);
                break;
            }
        }
    }

    if stamp.len > scan_limit {
        evict();
        return CarryFold::Unread(format!(
            "transcript including the cut exceeds the {scan_bytes}-byte scan bound"
        ));
    }
    if shortened {
        evict();
        return CarryFold::Unread("transcript shortened during the scan".into());
    }

    let plen = BOUNDARY_PROOF_BYTES.min(committed as usize);
    if let Some(proof) = read_boundary_proof(&mut fh, committed, plen) {
        store_boundary_entry(
            &target,
            key,
            stamp,
            BoundaryCacheEntry {
                stat: stamp,
                scanned_to: committed,
                proof,
                outcome: BoundaryOutcome::Pending,
            },
        );
    }
    CarryFold::Pending
}

/// Whether the session's last carried compaction left out words the owner said to the seat in an earlier session:
/// the oldest owner word the fleet-carry plugin placed (`<session>.carry.plugin.json`) held against the oldest one
/// the carry had to reach (`<session>.heard.json`, fleetd-hooks `powercompact::lineage`). A repeat soon after a
/// carried compaction runs at half size on purpose and is not judged.
fn owner_words_short(dir: &Path, stem: &str, max_bytes: u64, since: f64) -> Option<String> {
    let doc = |suffix: &str| {
        decode::<Value>(&fleetd_infra::filecache::read_bounded(&dir.join(format!("{stem}{suffix}")), max_bytes).ok()?).ok()
    };
    let (placed, heard) = (doc(".carry.plugin.json")?, doc(".heard.json")?);
    let text = |d: &Value, k: &str| d.get(k).and_then(Value::as_str).unwrap_or("").to_owned();
    let at = placed.get("at").and_then(Value::as_f64)? / 1000.0;
    if at < since || placed.get("soon") == Some(&Value::Bool(true)) || placed.get("owner_words_inline").is_none() {
        return None;
    }
    let why = text(&heard, "short");
    if !why.is_empty() {
        return Some(why);
    }
    let (oldest, inline) = (text(&heard, "oldest"), text(&placed, "owner_inline_oldest"));
    let epoch = |s: &str| fleetd_infra::time::UtcTimestamp::parse_iso_utc(s).map(fleetd_infra::time::UtcTimestamp::as_unix_f64);
    let reach = epoch(&oldest)?;
    epoch(&inline).is_none_or(|placed| reach < placed - 1.0).then(|| {
        let back = if inline.is_empty() { "none of the owner's words".to_owned() } else { format!("the owner's words back to {inline} only") };
        format!("its last compaction carried {back}, and they spoke to this seat from {oldest}")
    })
}

/// Every session's last carry manifest under `<global>/.state/powercompact/` inside `stack.memory.window_s`,
/// read via bounded no-follow reads (`max_bytes`) with stat-keyed steady-state caching.
/// For unconsumed carries past grace (or captured earlier whose compaction landed inside the window), check the
/// live transcript past the cached cut ([`CarryFold`]).
pub fn read_memory(global_dir: &Path, set: &NeedsSettings, max_bytes: u64, now: f64) -> Read<Vec<Read<CarryRecord>>> {
    let window_s = set.memory_window_s;
    let dir = global_dir.join(".state").join("powercompact");
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Read::Known(Vec::new()),
        Err(e) => return Read::Unread(format!("{} did not list ({e})", dir.display())),
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".manifest.json"))
        .collect();
    names.sort();
    // Prune cached entries under `dir` for manifests that disappeared from the directory.
    if let Ok(mut guard) = powercompact_cache().lock() {
        let present: HashSet<&str> = names.iter().map(String::as_str).collect();
        guard.manifests.retain(|(p, _), _| {
            if p.parent() != Some(dir.as_path()) {
                return true;
            }
            p.file_name().and_then(|n| n.to_str()).is_some_and(|n| present.contains(n))
        });
    }
    let mut out = Vec::new();
    for name in names {
        let stem = name.trim_end_matches(".manifest.json");
        let manifest = match read_manifest_cached(&dir.join(&name), &name, stem, max_bytes) {
            Ok(m) => m,
            Err(e) => {
                out.push(Read::Unread(format!("{name} did not read ({e})")));
                continue;
            }
        };
        let (captured_at, precompact_at, generation, attempt, checkpoint, session, seat, witness, cut) = match manifest {
            CachedManifest::MissingField { captured_at, why } => {
                if captured_at.is_some_and(|at| now - at > window_s) {
                    continue;
                }
                out.push(Read::Unread(why));
                continue;
            }
            CachedManifest::Valid {
                captured_at,
                precompact_at,
                generation,
                attempt,
                checkpoint,
                session,
                seat,
                witness,
                cut,
            } => (captured_at, precompact_at, generation, attempt, checkpoint, session, seat, witness, cut),
        };
        // A Claude PreCompact can predate the window even when its applied fold does not.
        let past_capture_window = now - captured_at > window_s;
        if past_capture_window && (!witness || checkpoint || cut.path.is_none()) {
            continue;
        }
        let cpath = dir.join(format!("{stem}.consumed.json"));
        let consumed = match read_consumed_cached(&cpath, stem, max_bytes) {
            Ok(Some(seen)) => seen.iter().any(|k| {
                (checkpoint && k == &attempt)
                    || k == &generation
                    || k.strip_prefix(&generation).is_some_and(|tail| tail.starts_with(':'))
            }),
            Ok(None) => false,
            Err(why) => {
                if past_capture_window {
                    continue;
                }
                out.push(Read::Unread(why));
                continue;
            }
        };
        if past_capture_window && consumed {
            continue;
        }
        // The transcript may advance even when both cached files are unchanged.
        // Inside grace the scan is skipped, but the carry is Pending, not AtCapture: AtCapture reads as a fold at
        // `captured_at`, and a cached read judged after grace would then alarm on a seat that never compacted.
        let fold = if consumed || checkpoint || !witness {
            CarryFold::AtCapture
        } else if !past_capture_window && now - captured_at <= set.carry_grace_s {
            CarryFold::Pending
        } else {
            fold_past_cut_cached(&cut, precompact_at, set.fold_scan_bytes)
        };
        match &fold {
            CarryFold::Landed(Some(at)) if now - at > window_s => continue,
            CarryFold::Pending | CarryFold::Landed(None) | CarryFold::Unread(_) if past_capture_window => continue,
            _ => {}
        }
        out.push(Read::Known(CarryRecord {
            session,
            seat,
            captured_at,
            witness,
            consumed,
            fold,
            short: owner_words_short(&dir, stem, max_bytes, now - window_s),
        }));
    }
    Read::Known(out)
}

/// One live seat's session transcript size, as its record names the session: the memory layer's fold-window leg
/// judges it against the fold's child memory bound before the seat needs a fold.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionSize {
    pub seat: String,
    pub session: String,
    pub bytes: Read<u64>,
}

/// One live seat's process memory (VmRSS + VmSwap of its own window) beside its family's `seats.memory_ceiling_mb` word:
/// the hub layer's `seat process memory` leg. `kb` None: a process of it did not read.
#[derive(Clone, Debug, PartialEq)]
pub struct SeatMemory {
    pub seat: String,
    pub family: String,
    pub kb: Option<i64>,
    pub ceiling_kb: Option<i64>,
}

/// The hub layer's `seat process memory` leg: every live seat's size with its ceiling, in the order given (largest first).
/// AMBER while one is over its ceiling, since the memory bound is acting on it; a family with no ceiling is a reading.
pub fn seat_memory_item(seats: &[SeatMemory]) -> StackItem {
    let words = |s: &SeatMemory| match (s.kb, s.ceiling_kb) {
        (None, _) => format!("{} UNKNOWN", s.seat),
        (Some(kb), Some(ceiling)) => format!("{} {} of {} MB{}", s.seat, kb / 1024, ceiling / 1024, if kb >= ceiling { " OVER" } else { "" }),
        (Some(kb), None) => format!("{} {} MB ({}, no ceiling)", s.seat, kb / 1024, s.family),
    };
    let over = seats.iter().filter(|s| matches!((s.kb, s.ceiling_kb), (Some(kb), Some(ceiling)) if kb >= ceiling)).count();
    let unread = seats.iter().filter(|s| s.kb.is_none()).count();
    let state = match (over, unread) {
        (0, 0) => LayerState::Ok,
        (0, _) => LayerState::Unmeasured,
        _ => LayerState::Amber,
    };
    let total: i64 = seats.iter().filter_map(|s| s.kb).sum();
    let each = seats.iter().map(words).collect::<Vec<_>>().join(", ");
    StackItem::new("seat process memory", state,
        format!("{} MB resident and swap over {} live seat(s), {over} over its ceiling: {each}", total / 1024, seats.len()),
        "each seat under its family's seats.memory_ceiling_mb")
}

/// A byte count as a person reads it: GB from 1 GiB, else MB (whole numbers).
fn fold_size_words(bytes: u64) -> String {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    if bytes >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    } else {
        format!("{:.0} MB", bytes as f64 / MIB as f64)
    }
}

/// One live seat's fold-window reading: OK while its whole session would fold inside `compaction.fold_child_memory_bytes`
/// (`bytes * compaction.fold_working_set_ratio`); AMBER when it is over that bound and the tail fold
/// (`compaction.fold_source_tail_bytes`) the fold actually runs will carry it ("folds from its last N MB"); BROKEN when
/// the tail fold is off (0) or its own window does not fit the bound either, since the fold then refuses the source.
fn judge_session_fold(sz: &SessionSize, set: &NeedsSettings) -> Judged {
    let (mem, ratio, tail) = (set.fold_child_memory_bytes, set.fold_working_set_ratio, set.fold_source_tail_bytes);
    if mem == 0 || !ratio.is_finite() || ratio <= 0.0 {
        return Judged::Unmeasured(format!(
            "{}: fold bounds unread (compaction.fold_child_memory_bytes {mem}, compaction.fold_working_set_ratio {ratio})",
            sz.seat
        ));
    }
    let bytes = match &sz.bytes {
        Read::Known(b) => *b,
        Read::Unread(why) => return Judged::Unmeasured(format!("{} session size {why}", sz.seat)),
    };
    let whole_need = bytes as f64 * ratio;
    if whole_need.is_finite() && whole_need <= mem as f64 {
        return Judged::Ok;
    }
    let foldable = (mem as f64 / ratio).floor() as u64;
    let whose = format!("{} session {} is {} (whole fold needs about {})", sz.seat, sz.session, fold_size_words(bytes), fold_size_words(whole_need.round() as u64));
    let tail_need = tail as f64 * ratio;
    if tail > 0 && tail < bytes && tail_need.is_finite() && tail_need <= mem as f64 {
        return Judged::Amber(format!(
            "{whose}, over the {} foldable bound (compaction.fold_working_set_ratio {} x compaction.fold_child_memory_bytes {}): folds from its last {} of the source",
            fold_size_words(foldable),
            ratio,
            fold_size_words(mem),
            fold_size_words(tail)
        ));
    }
    if tail == 0 {
        return Judged::Broken(format!(
            "{whose}, over the {} foldable bound, and the tail fold is off (compaction.fold_source_tail_bytes 0): the fold refuses it",
            fold_size_words(foldable)
        ));
    }
    Judged::Broken(format!(
        "{whose}, over the {} foldable bound, and its tail window {} (needing about {}) does not fit either: the fold refuses it",
        fold_size_words(foldable),
        fold_size_words(tail),
        fold_size_words(tail_need.round() as u64)
    ))
}

/// The memory layer's fold-window leg: every live seat's session size judged against the fold's memory bound and its
/// tail window, so a seat over the whole-fold bound reads AMBER with the tail fold that carries it (or BROKEN when the
/// tail fold is off or does not fit) before the seat needs the fold.
pub fn fold_window_items(sizes: &[SessionSize], set: &NeedsSettings, _now: f64) -> Vec<StackItem> {
    let foldable = if set.fold_child_memory_bytes > 0 && set.fold_working_set_ratio.is_finite() && set.fold_working_set_ratio > 0.0 {
        fold_size_words((set.fold_child_memory_bytes as f64 / set.fold_working_set_ratio).floor() as u64)
    } else {
        "?".into()
    };
    let tail = if set.fold_source_tail_bytes > 0 { format!(", else from its last {}", fold_size_words(set.fold_source_tail_bytes)) } else { ", the tail fold off".into() };
    let bar = format!("every live seat's session folds whole inside the {foldable} foldable bound{tail}");
    let judged: Vec<Judged> = sizes.iter().map(|sz| judge_session_fold(sz, set)).collect();
    let ok = format!("{} live seat(s) fit a whole fold inside the {foldable} foldable bound", sizes.len());
    vec![item("session fold window", bar, judged, ok)]
}

/// The `memory` layer's bar, as its row and its unread item state it.
pub fn memory_bar(set: &NeedsSettings) -> String {
    format!(
        "every compaction inside {}s carries a witness and is consumed within {}s of landing",
        fmt_g(set.memory_window_s),
        fmt_g(set.carry_grace_s)
    )
}

/// The `memory` layer: one sensor over every recent session's last compaction carry.
pub fn memory_row(carries: &Read<Vec<Read<CarryRecord>>>, set: &NeedsSettings, now: f64) -> LayerRow {
    let bar = memory_bar(set);
    let judged: Vec<Judged> = match carries {
        Read::Unread(why) => vec![Judged::Unmeasured(format!("carry manifests {why}"))],
        Read::Known(rows) => rows
            .iter()
            .map(|c| match c {
                Read::Unread(why) => Judged::Unmeasured(why.clone()),
                Read::Known(c) if !c.witness => {
                    Judged::Broken(format!("{} ({}) compacted {} ago with no witness", c.session, c.seat, span_words(now - c.captured_at)))
                }
                Read::Known(c) if !c.consumed => {
                    let landed = match &c.fold {
                        CarryFold::Pending => return Judged::Ok,
                        CarryFold::Unread(why) => {
                            return Judged::Unmeasured(format!(
                                "{} ({}) carry captured {} ago and unconsumed; whether it compacted is unread: {why}",
                                c.session,
                                c.seat,
                                span_words(now - c.captured_at)
                            ));
                        }
                        CarryFold::AtCapture => c.captured_at,
                        CarryFold::Landed(Some(at)) => *at,
                        CarryFold::Landed(None) => {
                            return Judged::Unmeasured(format!(
                                "{} ({}) compact_boundary has no valid timestamp",
                                c.session,
                                c.seat,
                            ));
                        }
                    };
                    if now - landed > set.carry_grace_s {
                        Judged::Broken(format!(
                            "{} ({}) compacted {} ago, carry never consumed",
                            c.session,
                            c.seat,
                            span_words(now - landed)
                        ))
                    } else {
                        Judged::Ok
                    }
                }
                Read::Known(c) => match &c.short {
                    Some(why) => Judged::Broken(format!("{} ({}) CARRY SHORT: {why}", c.session, c.seat)),
                    None => Judged::Ok,
                },
            })
            .collect(),
    };
    let n = match carries {
        Read::Known(rows) => rows.len(),
        Read::Unread(_) => 0,
    };
    let ok = format!("{n} compaction(s) inside the window, each witnessed and carried");
    row("memory", set.owner_of("memory"), vec![item("compaction carry", bar, judged, ok)], Some(now))
}

// -- Layer 9: esteem (sensor-trust.json) -------------------------------------------------------------------------------

/// Summary of `<global>/.state/sensor-trust.json` (`fleetd-bones::sensors`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EsteemReading {
    pub trusted: u64,
    pub staged: u64,
    pub disagreeing: Vec<String>,
}

/// Read `<global>/.state/sensor-trust.json` via bounded no-follow read; absent or malformed is `Unread` (never `ok`).
pub fn read_esteem(global_dir: &Path, max_bytes: u64) -> Read<EsteemReading> {
    let path = global_dir.join(".state").join(crate::sensors::FILE);
    let bytes = match fleetd_infra::filecache::read_bounded(&path, max_bytes) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Read::Unread("sensor trust record absent (no sensor look persisted yet)".into());
        }
        Err(e) => return Read::Unread(format!("sensor trust record did not read ({e})")),
    };
    let doc = match decode::<Value>(&bytes) {
        Ok(v) => v,
        Err(e) => return Read::Unread(format!("sensor trust record malformed ({e})")),
    };
    if doc.get("v").and_then(Value::as_i64) != Some(1) {
        return Read::Unread("sensor trust record version unread".into());
    }
    let Some(sensors) = doc.get("sensors").and_then(Value::as_object) else {
        return Read::Unread("sensor trust record holds no sensors map".into());
    };
    let (mut trusted, mut staged, mut disagreeing) = (0u64, 0u64, Vec::new());
    for (sid, entry) in sensors {
        match entry.get("state").and_then(Value::as_str) {
            Some(crate::sensors::TRUSTED) => trusted += 1,
            Some(crate::sensors::STAGED) => staged += 1,
            Some(crate::sensors::DISAGREE) => disagreeing.push(sid.clone()),
            Some(crate::sensors::UNCHECKED) => {}
            _ => return Read::Unread(format!("sensor {sid} has no recognized trust state")),
        }
    }
    disagreeing.sort();
    Read::Known(EsteemReading { trusted, staged, disagreeing })
}

/// The `esteem` layer: one sensor over `<global>/.state/sensor-trust.json` disagreeing sensors.
pub fn esteem_row(reading: &Read<EsteemReading>, set: &NeedsSettings, now: f64) -> LayerRow {
    let bar = format!("<= {} disagreeing sensors", set.esteem_disagree_max);
    let it = match reading {
        Read::Unread(why) => StackItem::new("trusted sensors", LayerState::Unmeasured, format!("UNKNOWN: {why}"), bar),
        Read::Known(r) => {
            let n = r.disagreeing.len() as u64;
            if n > set.esteem_disagree_max {
                StackItem::new(
                    "trusted sensors",
                    LayerState::Broken,
                    format!("{n} disagreeing sensor(s): {} ({} trusted, {} staged)", r.disagreeing.join(", "), r.trusted, r.staged),
                    bar,
                )
            } else {
                StackItem::new(
                    "trusted sensors",
                    LayerState::Ok,
                    format!("{n} disagreeing ({} trusted, {} staged)", r.trusted, r.staged),
                    bar,
                )
            }
        }
    };
    row("esteem", set.owner_of("esteem"), vec![it], Some(now))
}

#[cfg(all(test, target_os = "linux"))]
mod cache_tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    // Cache fixtures vary the window independently of the transcript grace and scan limits.
    fn read_memory(root: &Path, memory_window_s: f64, max_bytes: u64, now: f64) -> Read<Vec<Read<CarryRecord>>> {
        super::read_memory(root, &NeedsSettings { memory_window_s, ..Default::default() }, max_bytes, now)
    }

    // A PreCompact manifest whose transcript has not moved past the cut; `boundary` appends a real compact_boundary.
    fn grace_fixture(tag: &str, captured_at: f64, boundary: Option<&str>, checkpoint: bool) -> PathBuf {
        use std::io::Write as _;
        let root = std::env::temp_dir().join(format!(
            "fleetd-bones-carry-grace-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let pc = root.join(".state").join("powercompact");
        std::fs::create_dir_all(&pc).unwrap();
        let tr = root.join("sess-grace.jsonl");
        let head = format!("{}\n", serde_json::json!({"type": "assistant", "pad": "h".repeat(80)}));
        let cap_size = head.len() as u64;
        std::fs::write(&tr, head.as_bytes()).unwrap();
        let stamp = FileStamp::from_meta(&std::fs::metadata(&tr).unwrap());
        let anchor = fleetd_infra::crypto::sha256_hex(head.as_bytes());
        // An agy checkpoint carries its step key alone as its generation.
        let (family, epoch, attempt) = if checkpoint {
            ("agy", "agy-step-3".to_owned(), "agy:3")
        } else {
            ("claude", format!("{captured_at}"), "a1")
        };
        let manifest = serde_json::json!({
            "v": 1,
            "family": family,
            "session_id": "sess-grace",
            "seat": "seat-grace",
            "captured_at": captured_at,
            "checkpoint_step": 3,
            "compact_epoch": epoch,
            "carry_attempt": attempt,
            "witness_sha": "deadbeef",
            "transcript_path": tr.to_string_lossy(),
            "transcript_size": cap_size,
            "transcript_cursor": {"offset": cap_size, "dev": stamp.dev, "ino": stamp.ino, "anchor": anchor},
        });
        std::fs::write(pc.join("sess-grace.manifest.json"), manifest.to_string()).unwrap();
        if let Some(ts) = boundary {
            let mut f = fleetd_infra::fs::open_no_follow(&tr, std::fs::OpenOptions::new().append(true), false).unwrap();
            let cb = serde_json::json!({"type": "system", "subtype": "compact_boundary", "isSidechain": false, "uuid": "cb-grace", "timestamp": ts});
            writeln!(f, "{cb}").unwrap();
        }
        root
    }

    #[test]
    fn carry_read_just_inside_grace_does_not_alarm_once_grace_passes_in_cache_lifetime() {
        let set = NeedsSettings::default();
        let captured_at = 1_797_862_800.0 - 5.0;
        let root = grace_fixture("pending", captured_at, None, false);
        // read_memory ran 25 s before grace ended; memory_row judges the cached read 26 s later.
        let snap = read_memory(&root, 86_400.0, 1 << 20, captured_at + set.carry_grace_s - 25.0);
        let judged = memory_row(&snap, &set, captured_at + set.carry_grace_s + 1.0);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            judged.state,
            LayerState::Ok,
            "a PreCompact with no compact_boundary never compacted; no alarm: {:?}",
            judged.items
        );
    }

    #[test]
    fn carry_past_grace_with_compact_boundary_still_alarms() {
        let set = NeedsSettings::default();
        let captured_at = 1_797_862_800.0 - 5.0;
        let landed = 1_797_862_800.0;
        let root = grace_fixture("landed", captured_at, Some("2026-12-21T14:20:00Z"), false);
        let now = landed + set.carry_grace_s + 1.0;
        let snap = read_memory(&root, 86_400.0, 1 << 20, now);
        let judged = memory_row(&snap, &set, now);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(judged.state, LayerState::Broken, "{:?}", judged.items);
    }

    #[test]
    fn checkpoint_carry_inside_grace_keeps_at_capture() {
        let set = NeedsSettings::default();
        let captured_at = 1_797_862_800.0;
        let root = grace_fixture("checkpoint", captured_at, None, true);
        let snap = read_memory(&root, 86_400.0, 1 << 20, captured_at + set.carry_grace_s - 25.0);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(
            matches!(snap, Read::Known(ref rows) if matches!(rows.as_slice(), [Read::Known(c)] if c.fold == CarryFold::AtCapture)),
            "{snap:?}"
        );
    }

    #[test]
    fn read_memory_expires_cached_generation_errors_after_window() {
        let root = std::env::temp_dir().join(format!(
            "fleetd-bones-memory-expiry-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let pc = root.join(".state").join("powercompact");
        std::fs::create_dir_all(&pc).unwrap();
        std::fs::write(pc.join("old.manifest.json"), r#"{"captured_at":100,"compact_epoch":"e1"}"#).unwrap();
        let at_boundary = read_memory(&root, 10.0, 1024, 110.0);
        let expired = read_memory(&root, 10.0, 1024, 111.0);
        // Without a capture time the same window cannot prove expiry, even on a cache hit.
        std::fs::write(pc.join("undated.manifest.json"), "{}").unwrap();
        let undated = read_memory(&root, 10.0, 1024, 111.0);
        let later = read_memory(&root, 10.0, 1024, 222.0);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(matches!(at_boundary, Read::Known(rows) if matches!(rows.as_slice(), [Read::Unread(why)] if why.contains("carry_attempt"))));
        assert_eq!(expired, Read::Known(Vec::new()));
        assert_eq!(undated, later);
        assert!(matches!(later, Read::Known(rows) if matches!(rows.as_slice(), [Read::Unread(why)] if why.contains("captured_at"))));
    }

    #[test]
    fn read_memory_caches_unchanged_powercompact_manifests_and_invalidates_on_change() {
        let root = std::env::temp_dir().join(format!(
            "fleetd-bones-memory-cache-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let pc = root.join(".state").join("powercompact");
        std::fs::create_dir_all(&pc).unwrap();

        let now = 1_797_800_000.0;
        let pad = "p".repeat(64 * 1024);
        // 32 old manifests (>24h old) + 16 recent manifests (<24h old) = 48 * ~64 KiB = ~3 MiB
        for i in 0..48usize {
            let captured = if i < 32 { now - 200_000.0 } else { now - 1_000.0 };
            let mpath = pc.join(format!("sess-{i:03}.manifest.json"));
            let body = serde_json::json!({
                "session_id": format!("sess-{i:03}"),
                "seat": format!("seat-{i}"),
                "captured_at": captured,
                "compact_epoch": "e1",
                "carry_attempt": "a1",
                "witness_sha": "deadbeef",
                "pad": pad,
            })
            .to_string();
            std::fs::write(&mpath, &body).unwrap();
            if i >= 32 {
                let cpath = pc.join(format!("sess-{i:03}.consumed.json"));
                std::fs::write(&cpath, r#"{"seen":["e1:a1"]}"#).unwrap();
            }
        }

        // Cold read parses all 48 manifests (~3 MiB)
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let cold = read_memory(&root, 86_400.0, 1 << 20, now);
        let cold_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        let Read::Known(rows) = &cold else { panic!("expected Known, got {cold:?}") };
        assert_eq!(rows.len(), 16, "only the 16 recent manifests fall inside 24h window");
        assert!(cold_bytes >= 2 * 1024 * 1024, "cold read must read full manifests (~3 MiB), got {cold_bytes}");

        // 5 steady-state reads on unchanged manifests must hit stat cache (< 64 KiB total vs ~15 MiB uncached)
        let w0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for _ in 0..5 {
            assert_eq!(read_memory(&root, 86_400.0, 1 << 20, now), cold);
        }
        let warm_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(w0);
        assert!(
            warm_bytes < 64 * 1024,
            "5 steady-state read_memory calls over 48 unchanged manifests (~3 MiB) must hit cache (< 64 KiB, got {warm_bytes} B)"
        );

        // Mutating a consumed file invalidates immediately.
        let cpath = pc.join("sess-032.consumed.json");
        std::fs::write(&cpath, r#"{"seen":[]}"#).unwrap();
        let Read::Known(after_mut) = read_memory(&root, 86_400.0, 1 << 20, now) else { panic!("expected Known") };
        assert!(
            after_mut.iter().any(|r| matches!(r, Read::Known(c) if c.session == "sess-032" && !c.consumed)),
            "mutated .consumed.json must invalidate immediately"
        );

        // Corrupting a manifest fails closed (never serves stale cached Valid).
        std::fs::write(pc.join("sess-033.manifest.json"), "{").unwrap();
        let Read::Known(after_corrupt) = read_memory(&root, 86_400.0, 1 << 20, now) else { panic!("expected Known") };
        assert!(
            after_corrupt.iter().any(|r| matches!(r, Read::Unread(why) if why.contains("sess-033.manifest.json"))),
            "corrupted manifest must fail closed immediately"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_memory_caches_transcript_boundary_scans_and_resumes_incrementally() {
        use std::io::Write as _;
        let root = std::env::temp_dir().join(format!(
            "fleetd-bones-memory-boundary-cache-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        let pc = root.join(".state").join("powercompact");
        std::fs::create_dir_all(&pc).unwrap();

        let now = 1_797_864_000.0;
        let tr = root.join("sess-big.jsonl");
        let pad = serde_json::json!({"type": "progress", "pad": "x".repeat(4000)}).to_string();
        let head = format!("{}\n", serde_json::json!({"type": "assistant", "pad": "h".repeat(80)}));
        let cap_size = head.len() as u64;
        {
            let mut f = std::fs::File::create(&tr).unwrap();
            f.write_all(head.as_bytes()).unwrap();
            // Append ~2 MiB of post-PreCompact non-boundary transcript bytes.
            for _ in 0..512 {
                writeln!(f, "{pad}").unwrap();
            }
        }
        let stamp = FileStamp::from_meta(&std::fs::metadata(&tr).unwrap());
        let anchor = fleetd_infra::crypto::sha256_hex(head.as_bytes());
        let manifest_body = serde_json::json!({
            "v": 1,
            "family": "claude",
            "session_id": "sess-big",
            "seat": "seat-big",
            "captured_at": now - 1800.0,
            "compact_epoch": format!("{}", now - 1800.0),
            "carry_attempt": "a1",
            "witness_sha": "deadbeef",
            "transcript_path": tr.to_string_lossy(),
            "transcript_size": cap_size,
            "transcript_cursor": {"offset": cap_size, "dev": stamp.dev, "ino": stamp.ino, "anchor": anchor},
        })
        .to_string();
        std::fs::write(pc.join("sess-big.manifest.json"), &manifest_body).unwrap();

        // Cold read scans the ~2 MiB post-PreCompact tail and finds no boundary -> Pending.
        let c0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let cold = read_memory(&root, 86_400.0, 1 << 20, now);
        let cold_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(c0);
        assert!(
            matches!(cold, Read::Known(ref rows) if matches!(rows.as_slice(), [Read::Known(c)] if c.session == "sess-big" && !c.consumed && c.fold == CarryFold::Pending)),
            "cold scan before compact_boundary must be Pending: {cold:?}"
        );
        assert!(cold_bytes >= 1_500_000, "cold scan should read ~2 MiB delta, got {cold_bytes}");

        // 5 warm reads on unchanged transcript hit the boundary stat cache (< 32 KiB total).
        let w0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        for _ in 0..5 {
            assert_eq!(read_memory(&root, 86_400.0, 1 << 20, now), cold);
        }
        let warm_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(w0);
        assert!(warm_bytes < 32 * 1024, "warm reads must hit stat cache (< 32 KiB, got {warm_bytes} B)");

        // Appending a real compact_boundary resumes incrementally from scanned_to (< 64 KiB read).
        {
            let mut f = fleetd_infra::fs::open_no_follow(&tr, std::fs::OpenOptions::new().append(true), false).unwrap();
            let cb = serde_json::json!({
                "type": "system",
                "subtype": "compact_boundary",
                "isSidechain": false,
                "uuid": "cb-inc",
                "timestamp": "2026-12-21T14:20:00Z",
            });
            writeln!(f, "{cb}").unwrap();
        }
        let i0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let after = read_memory(&root, 86_400.0, 1 << 20, now);
        let inc_bytes = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(i0);
        assert!(
            inc_bytes < 64 * 1024,
            "incremental append resume must read only appended tail (< 64 KiB, got {inc_bytes} B)"
        );
        assert!(
            matches!(after, Read::Known(ref rows) if matches!(rows.as_slice(), [Read::Known(c)] if c.session == "sess-big" && !c.consumed && matches!(c.fold, CarryFold::Landed(Some(_))))),
            "appended compact_boundary must surface Landed CarryRecord: {after:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
