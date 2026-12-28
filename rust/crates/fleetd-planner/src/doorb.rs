//! ONE MORE LIMIT, NEVER A NEW ONE IN ITS PLACE: B's own number is the last in the order of today's limits (the word, the
//! credit gate, the ceiling, the pace cut, the measured ceiling: `capacity::Inputs::limit_today`) and binds only when it is
//! the lowest. A reading B cannot trust, or none, leaves today's answer as it is. `capacity.door_b.mode` says for each pool
//! whether B acts there (`Mode::of_seat`).

use crate::capacity::Limit;
use crate::settings::Settings;
use fleetd_infra::filecache::{hold_newest, touch, AppendProbe, FileStamp};
use fleetd_infra::fs::{create_private_dirs, open_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::spawnreserve::{self, Take};
use fleetd_infra::time::parse_ts_epoch;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Where B acts: `off`, `shadow` or `on` for every pool, and `POOL=MODE` for one (`shadow, codex=on`). Ships empty, which is off.
pub const MODE_KEY: &str = "capacity.door_b.mode";
/// Law 11: per-lead model roofs (`<model-substr>=<N>`).
pub const LEAD_MODEL_ROOF_KEY: &str = "capacity.door_b.lead_model_roof";
/// Law 7: owner timed roofs and floors (`<target><=N@<valid_until>` or `<target>>=N@<valid_until>`).
pub const TIMED_BOUNDS_KEY: &str = "capacity.door_b.timed_bounds";
/// Law 5: local card `/engine` token gates (`<family>=<budget_tokens>[:<min_helper_tokens>]@<url1>,<url2>,...`).
pub const CARD_GATES_KEY: &str = "capacity.door_b.card_gates";
/// Default helper token floor for a card gate (`TOKENS_OTHER`).
pub const DEFAULT_CARD_HELPER_TOKENS: u64 = 110_000;
pub const NO_LANE: &str = "no lane of its budget is free now";
/// Bounded shadow telemetry ring file under `<global>/.state/`.
pub const SHADOW_RING_FILE: &str = "door-b-shadow.jsonl";
/// Default line cap for `<global>/.state/door-b-shadow.jsonl`.
pub const SHADOW_RING_MAX_LINES: usize = 2_000;

const ENGINE_HTTP_TIMEOUT: Duration = Duration::from_millis(1_000);
const ENGINE_HTTP_MAX_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Shadow,
    On,
}

/// [`MODE_KEY`] as it reads: the mode of each pool named, of every other pool, and the words that did not read.
struct ModeWords {
    pools: BTreeMap<String, Mode>,
    rest: Mode,
    bad: Vec<String>,
}

/// A word nobody knows reads as shadow and is said, and so do two words that disagree: a slip never makes B act.
fn mode_words(s: &Settings) -> ModeWords {
    let (mut pools, mut rest, mut bad) = (BTreeMap::new(), None, Vec::new());
    for word in s.text(MODE_KEY).split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty()) {
        let (pool, said) = word.split_once('=').map_or((None, word), |(pool, said)| (Some(pool_word(pool, s)), said));
        let mode = Mode::of_word(said).filter(|_| pool.as_deref() != Some("")).unwrap_or_else(|| {
            bad.push(format!("{MODE_KEY}: {word:?} is not off, shadow, on or POOL=MODE; it reads as shadow"));
            Mode::Shadow
        });
        let slot = match pool {
            Some(pool) => pools.entry(pool).or_insert(mode),
            None => rest.get_or_insert(mode),
        };
        if *slot != mode {
            bad.push(format!("{MODE_KEY}: {word:?} disagrees with a word before it; both read as shadow"));
            *slot = Mode::Shadow;
        }
    }
    let rest = rest.unwrap_or(if pools.is_empty() { Mode::Off } else { Mode::Shadow });
    ModeWords { pools, rest, bad }
}

/// A pool's name as the modes know it: its family's word, `FAMILY@PROJECT` for one homed to a project (modes.rs).
fn pool_word(pool: &str, s: &Settings) -> String {
    let pool = pool.trim().to_ascii_lowercase();
    match pool.split_once('@') {
        Some((family, project)) => format!("{}@{project}", crate::modes::family_word(family, s)),
        None => crate::modes::family_word(&pool, s),
    }
}

/// The pool a seat of `family` in `project` spends: its project's own when `capacity.homed_pools` homes one, else the shared.
pub fn pool_of(family: &str, project: Option<&str>, s: &Settings) -> String {
    let homed = project.filter(|p| homed_pools(family, s).any(|(_, home)| home.eq_ignore_ascii_case(p)));
    pool_word(&homed.map_or_else(|| family.to_owned(), |project| format!("{family}@{project}")), s)
}

impl Mode {
    fn of_word(word: &str) -> Option<Self> {
        [Mode::Off, Mode::Shadow, Mode::On].into_iter().find(|m| word.eq_ignore_ascii_case(m.as_str()))
    }

    /// The mode of every pool no word names.
    pub fn from_settings(s: &Settings) -> Self {
        mode_words(s).rest
    }

    /// The mode of the pool a seat spends.
    pub fn of_seat(family: &str, project: Option<&str>, s: &Settings) -> Self {
        let words = mode_words(s);
        words.pools.get(&pool_of(family, project, s)).copied().unwrap_or(words.rest)
    }

    /// Whether any pool stands under `mode`.
    pub fn anywhere(self, s: &Settings) -> bool {
        let words = mode_words(s);
        words.rest == self || words.pools.values().any(|m| *m == self)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Shadow => "shadow",
            Mode::On => "on",
        }
    }
}

/// One gate's `GET /engine` JSON reading (`cc_gate.mjs:1236-1239`, cards list at `:1641`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineSample {
    /// Canonical identity; only older answers omit this and use `seat`.
    pub fleet_seat: String,
    pub seat: String,
    pub own_engine: String,
    pub now: String,
    pub open_requests: u64,
    pub open_tokens: u64,
    pub handover: bool,
    /// The gate answer's `cards` list (`?for=runners`): every card, up and shut and room included.
    /// Empty when the answer carries no list (older plain `/engine`).
    pub cards: Vec<CardSample>,
}

/// One card family's `/engine` gate specification parsed from `capacity.door_b.card_gates`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardGateSpec {
    pub family: String,
    pub budget_tokens: u64,
    pub min_helper_tokens: u64,
    pub urls: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CardSample {
    pub name: String,
    pub label: String,
    /// `up` as published; `None` when the gate answer carries no such field (older plain `/engine`).
    pub up: Option<bool>,
    /// The shut reason as published; `None` (or JSON null) when the card is not shut.
    pub shut: Option<String>,
    /// Tokens that still fit a runner there, as published; `None` when not published.
    pub runner_room: Option<u64>,
    /// New runners the gate can take now, including its waits. Missing is unknown.
    pub runners_new: Option<u64>,
}

impl CardSample {
    /// Which card a refusal names: the label, else the name, else the gate's own wording.
    fn named(&self) -> &str {
        if !self.label.is_empty() {
            &self.label
        } else if !self.name.is_empty() {
            &self.name
        } else {
            "no card"
        }
    }
}

/// Free room in tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardRoom {
    Open {
        engine: String,
        free_tokens: u64,
        min_helper_tokens: u64,
    },
    Full {
        engine: String,
        free_tokens: Option<u64>,
        min_helper_tokens: u64,
    },
    Paused {
        engine: String,
        seat: String,
    },
    Unread {
        url: String,
        why: String,
    },
}

impl CardRoom {
    pub fn is_open(&self) -> bool {
        matches!(self, CardRoom::Open { .. })
    }

    pub fn summary(&self) -> String {
        match self {
            CardRoom::Open { engine, free_tokens, min_helper_tokens } => {
                format!("card {engine}: {free_tokens} free tokens (floor {min_helper_tokens} tokens)")
            }
            CardRoom::Full { engine, free_tokens, min_helper_tokens } => match free_tokens {
                Some(tokens) if tokens >= min_helper_tokens => {
                    format!("card {engine} full: no room for a new runner despite {tokens} free tokens (floor {min_helper_tokens} tokens)")
                }
                Some(tokens) => {
                    format!("card {engine} full: {tokens} free tokens under floor {min_helper_tokens} tokens")
                }
                None => {
                    format!("card {engine} full: all its places for helpers are taken (floor {min_helper_tokens} tokens)")
                }
            },
            CardRoom::Paused { engine, seat } => {
                format!("card {engine} paused on gate {seat}")
            }
            CardRoom::Unread { url, why } => {
                format!("card /engine unread at {url}: {why}")
            }
        }
    }
}

/// Law 10 hard walls evaluated at the door and before waking.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WallCheck<'a> {
    pub seat_project: Option<&'a str>,
    pub row_project: Option<&'a str>,
    pub homed_project: Option<&'a str>,
    pub seat_role: Option<&'a str>,
    pub required_role: Option<&'a str>,
    pub row_private: bool,
    pub pool_trainable: bool,
}

/// Owned Law 10 wall inputs built from live seat & task row records (`build_live_walls`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedWallCheck {
    pub seat_project: Option<String>,
    pub row_project: Option<String>,
    pub homed_project: Option<String>,
    pub seat_role: Option<String>,
    pub required_role: Option<String>,
    pub row_private: bool,
    pub pool_trainable: bool,
}

impl OwnedWallCheck {
    pub fn as_ref(&self) -> WallCheck<'_> {
        WallCheck {
            seat_project: self.seat_project.as_deref(),
            row_project: self.row_project.as_deref(),
            homed_project: self.homed_project.as_deref(),
            seat_role: self.seat_role.as_deref(),
            required_role: self.required_role.as_deref(),
            row_private: self.row_private,
            pool_trainable: self.pool_trainable,
        }
    }
}

/// Inputs to B's door judgement for one seat start.
#[derive(Clone, Debug)]
pub struct DoorInput<'a> {
    /// B's mode in the pool this seat spends ([`Mode::of_seat`]).
    pub mode: Mode,
    pub seat: &'a str,
    pub family: &'a str,
    pub model: Option<&'a str>,
    pub hand_word: Option<u64>,
    pub measured_plan: Option<u64>,
    /// Last published `lanes_ceiling` from `seat-facts.json` even when stale, for the MEASURED decider alone: it only watches.
    pub last_published_plan: Option<u64>,
    /// Wordless account share (`planner_would_give` / `parked_would`): what the account alone gives without a hand word.
    pub measured_without_word: Option<u64>,
    pub measured_why: Option<&'a str>,
    /// True when `measured_plan == Some(0)` ONLY because the seat is parked/resting on an admitting pool.
    pub parked_on_admitting_pool: bool,
    pub family_word: Option<u64>,
    pub taken: i64,
    pub prior_size: Option<u64>,
    /// Rival decider input: wall hits since prior size (each wall steps down 1, floor 1).
    pub wall_hits: u64,
    /// Why the pool's reading is not to be trusted now ([`pool_reading_uncertain`]).
    pub unsure: Option<String>,
    pub card_room: Option<CardRoom>,
    pub walls: Option<WallCheck<'a>>,
    pub now: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveCap {
    pub lanes: u64,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DoorVerdict {
    Admit { effective: Option<u64>, reason: String },
    Refuse { effective: Option<u64>, reason: String, no_lane: bool },
    Unknown { reason: String },
}


#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoorOutcome {
    pub mode: Mode,
    pub enforced: DoorVerdict,
    pub door_b: DoorVerdict,
    pub measured: DoorVerdict,
    pub rival: DoorVerdict,
    pub shadow_line: Option<String>,
}

/// A ready queue row ordered under Law 2.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadyRow {
    pub id: String,
    pub owner: String,
    pub project: Option<String>,
    pub priority: u8,
    pub ready_at: f64,
    pub required_role: Option<String>,
    pub private: bool,
}

/// One atomic reservation request at the door (Law 3).
#[derive(Clone, Debug)]
pub struct ReserveRequest<'a> {
    pub seat: &'a str,
    pub row: &'a str,
    pub take_id: &'a str,
    pub ttl: f64,
    pub now: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReserveOutcome {
    Admitted { take_id: String },
    Lost { why: String },
    Refused { why: String },
}

/// A ready row considered by the waking half (Part 2).
#[derive(Clone, Debug, PartialEq)]
pub struct WakeRow {
    pub id: String,
    pub rev: String,
    pub owner: String,
    pub project: Option<String>,
    pub priority: u8,
    pub ready_at: f64,
    pub required_role: Option<String>,
    pub private: bool,
}

/// Available room and wall attributes of an owner evaluated by the waking half.
#[derive(Clone, Debug)]
pub struct OwnerRoom {
    pub seat: String,
    pub family: String,
    pub project: Option<String>,
    pub homed_project: Option<String>,
    pub role: Option<String>,
    pub pool_trainable: bool,
    pub resting_or_draining: bool,
    pub free_places: i64,
    pub card_room: Option<CardRoom>,
}

/// One batched waking emitted per owner (Law 8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeBatch {
    pub owner: String,
    pub rows: Vec<String>,
    pub line: String,
}

/// Per-(owner, row) waking receipt state. A row that lost at the door keeps its waking (Law 3).
#[derive(Clone, Debug, Default)]
pub struct WakeState {
    pub woken: BTreeMap<(String, String), String>,
    pub lost: BTreeSet<(String, String)>,
}

impl WakeState {
    /// Mark `(owner, row_id)` as having lost at the door (`NO_LANE` or refused): clears any prior woken receipt
    /// and retains it in `lost` so the row stays eligible for waking at the next free place (Law 3).
    pub fn mark_lost(&mut self, owner: &str, row_id: &str) {
        let key = (owner.to_owned(), row_id.to_owned());
        self.woken.remove(&key);
        self.lost.insert(key);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WakeReport {
    pub sent: Vec<WakeBatch>,
    pub shadowed: Vec<WakeBatch>,
    pub shadow_lines: Vec<String>,
}

/// One persisted telemetry row written per real start, by fleet or by an agent itself, into `<global>/.state/door-b-shadow.jsonl`.
#[derive(Clone, Debug)]
pub struct ShadowStartRow {
    pub ts: f64,
    pub seat: String,
    pub row: String,
    /// Locked `taken + own_held` at the reservation point; `None` when the census was unread.
    pub taken: Option<i64>,
    /// The seat's limit of today, without B; `None`: no number.
    pub limit: Option<u64>,
    /// The pool the seat spends: `{name, mode, unsure}`.
    pub pool: Value,
    pub ours: DoorVerdict,
    pub measured: DoorVerdict,
    pub rival: DoorVerdict,
    pub actual: String,
    /// `true` if admission succeeded (even if post-admission launch failed), `false` if refused at the door.
    pub admitted: bool,
    /// Post-admission launcher error when `admitted == true` and `start()` failed; `None` otherwise.
    pub launch_error: Option<String>,
    pub shadow_line: String,
}

/// What B reads for one start of `seat` beside its helpers.
pub struct DoorReading {
    /// The seat's limit without B.
    pub today: Limit,
    pub card_room: Option<CardRoom>,
    pub prior_size: Option<u64>,
    pub wall_hits: u64,
    pub live_walls: Option<Result<OwnedWallCheck, String>>,
    pub unsure: Option<String>,
    pool: Value,
}

/// Read them. `row` is the row a start by fleet works on (`Some(None)`: it did not read); a helper an agent starts itself has
/// none, and the native door asks neither a wall nor a card.
pub fn read_door(root: &Path, seat: &str, now: f64, held: &crate::resident::Held, row: Option<Option<&Value>>, s: &Settings) -> DoorReading {
    let family = held.inputs.family_of(seat).unwrap_or_default().to_ascii_lowercase();
    let entry = held.inputs.register.as_ref().ok().and_then(|r| r.get(seat));
    let rec = entry.and_then(|e| e.record.as_ref());
    let project = entry.and_then(|e| e.project.as_deref()).or_else(|| rec.and_then(|r| r["project"].as_str()));
    let gate = row.and_then(|_| parse_card_gates(s).into_iter().find(|spec| spec.family == family));
    let unsure = pool_reading_uncertain(&held.room, &family, project, held.publication_fresh_until, now, s);
    DoorReading {
        today: held.inputs.limit_today(seat).map_or(Limit::Unknown, |cap| cap.limit),
        card_room: gate.map(|spec| gate_room(&spec, &fetch_engine_http, Some(seat))),
        prior_size: yesterday_peak_in_room(&held.room, seat, now),
        wall_hits: seat_wall_hits_24h(root, seat, Some(&held.room), now),
        live_walls: row.map(|row| build_live_walls(seat, &family, rec, row, s)),
        pool: json!({"name": pool_of(&family, project, s), "mode": held.inputs.door_mode(seat).as_str(), "unsure": unsure}),
        unsure,
    }
}

/// One start and what the real door said of it, written to the ring after the answer has left ([`Self::record`]).
pub struct StartSample {
    pub root: PathBuf,
    pub seat: String,
    pub now: f64,
    pub held: Arc<crate::resident::Held>,
    /// The row fleet started a helper for, and its record; `None`: an agent started the helper itself.
    pub row: Option<(String, Option<Value>)>,
    /// The places taken before this start; `None`: the row was busy before they were counted.
    pub taken: Option<Result<i64, String>>,
    pub started: Result<(), String>,
    pub admitted: bool,
}

impl StartSample {
    /// Judge it as B would have and write its line. A line that fails to write is dropped: the start is already answered.
    pub fn record(self) {
        let (seat, now) = (self.seat.as_str(), self.now);
        let Ok(s) = self.held.inputs.settings.as_ref() else { return };
        let read = read_door(&self.root, seat, now, &self.held, self.row.as_ref().map(|(_, rec)| rec.as_ref()), s);
        let (actual, launch_error) = match (self.started, self.admitted) {
            (Ok(()), _) => ("admitted".to_owned(), None),
            (Err(why), true) => (format!("admitted_launch_failed: {why}"), Some(why)),
            (Err(why), false) => (format!("refused: {why}"), None),
        };
        let taken = self.taken.unwrap_or_else(|| Err("row busy before sample".into()));
        let judged = taken.as_ref().map(|taken| {
            let mut input = self.held.inputs.door_b_input_with_rival(seat, *taken, read.prior_size, read.wall_hits, read.card_room, now);
            input.unsure = read.unsure;
            // A wall that did not read refuses as it stands; the two deciders that only watch are asked without it.
            input.walls = read.live_walls.as_ref().and_then(|walls| walls.as_ref().ok()).map(OwnedWallCheck::as_ref);
            let mut out = judge_door(&input, &read.today, s);
            if let Some(Err(why)) = &read.live_walls {
                out.door_b = DoorVerdict::Refuse { effective: None, reason: why.clone(), no_lane: false };
                out.shadow_line = Some(format!("door_b {} {seat}: ours=refuse({why}) | measured={} | rival={}", input.mode.as_str(), verdict_tag(&out.measured), verdict_tag(&out.rival)));
            }
            (out.door_b, out.measured, out.rival, out.shadow_line.unwrap_or_default())
        });
        let (ours, measured, rival, shadow_line) = judged.unwrap_or_else(|why| {
            let unknown = DoorVerdict::Unknown { reason: format!("taken unread: {why}") };
            let tag = verdict_tag(&unknown);
            let line = format!("door_b {} {seat}: ours={tag} | measured={tag} | rival={tag}", read.pool["mode"].as_str().unwrap_or_default());
            (unknown.clone(), unknown.clone(), unknown, line)
        });
        let row = ShadowStartRow {
            ts: now, seat: seat.to_owned(), row: self.row.map(|(id, _)| id).unwrap_or_default(), taken: taken.ok(),
            limit: read.today.json().as_u64(), pool: read.pool, ours, measured, rival, actual, admitted: self.admitted, launch_error, shadow_line,
        };
        let _ = record_shadow_start(&self.root, &row, SHADOW_RING_MAX_LINES);
    }
}

pub fn fresh_take_id(seat: &str, row: &str) -> String {
    static NEXT_TAKE_ID: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_TAKE_ID.fetch_add(1, Ordering::Relaxed);
    format!("helper-{seat}-{row}-{}-{seq}", std::process::id())
}

const DAY_S: f64 = 86_400.0;
const LANE_CAP_TAIL_BYTES: u64 = 4 << 20;
const LANE_CAP_KEEP_S: f64 = 2.0 * DAY_S;
const LANE_CAP_PEAK_CACHE_CAP: usize = 8;
const LANE_CAP_PEAK_BOUND_BYTES: u64 = 16 << 20;

#[derive(Clone, Default)]
struct PeakLedger {
    by_seat: BTreeMap<String, Vec<(f64, u64)>>,
}

impl PeakLedger {
    fn est_bytes(&self) -> usize {
        self.by_seat
            .iter()
            .map(|(k, v)| k.len() + std::mem::size_of::<String>() + v.capacity() * std::mem::size_of::<(f64, u64)>())
            .sum()
    }

    fn fold_line(&mut self, line: &[u8]) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        let Ok(row) = fleetd_infra::json::decode::<Value>(line) else { return };
        let Some(ts) = row["at"].as_f64().filter(|t| t.is_finite()) else { return };
        for entry in row["seats"].as_array().into_iter().flatten() {
            let Some(seat) = entry.get(0).and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(helpers) = fleetd_bones::lanecap_sample::helpers_of(entry) else {
                continue;
            };
            let n = u64::try_from(helpers.max(0)).unwrap_or(0);
            self.by_seat.entry(seat.to_owned()).or_default().push((ts, n));
        }
    }

    fn prune(&mut self, keep_since: f64) {
        if !keep_since.is_finite() {
            return;
        }
        self.by_seat.retain(|_, pts| {
            pts.retain(|(t, _)| *t >= keep_since);
            !pts.is_empty()
        });
    }

    fn peaks_in_window(&self, now: f64) -> BTreeMap<String, u64> {
        let since = now - DAY_S;
        let mut out = BTreeMap::new();
        for (seat, pts) in &self.by_seat {
            let mut best: Option<u64> = None;
            for &(ts, n) in pts {
                if ts >= since && ts <= now {
                    best = Some(best.map_or(n, |p| p.max(n)));
                }
            }
            if let Some(p) = best {
                out.insert(seat.clone(), p);
            }
        }
        out
    }
}

#[derive(Clone)]
struct PeakCacheEntry {
    path: PathBuf,
    probe: AppendProbe,
    ledger: Arc<PeakLedger>,
}

static LANE_CAP_PEAK_CACHE: OnceLock<Mutex<Vec<PeakCacheEntry>>> = OnceLock::new();

fn lane_cap_peak_cache() -> &'static Mutex<Vec<PeakCacheEntry>> {
    LANE_CAP_PEAK_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "planner.doorb.lane_cap_peaks",
                "doorb.rs:LANE_CAP_PEAK_CACHE",
                "incremental AppendProbe cache for 24h lane-capacity.jsonl peaks",
            )
            .bound(LANE_CAP_PEAK_CACHE_CAP)
            .bound_bytes(LANE_CAP_PEAK_BOUND_BYTES);
            let Some(held) = LANE_CAP_PEAK_CACHE.get() else {
                return Some(vec![r.entries(0).bytes(0)]);
            };
            Some(vec![r.read(held, |r, v| {
                let bytes: u64 = v.iter().map(|e| e.ledger.est_bytes() as u64).sum();
                r.entries(v.len()).bytes(bytes)
            })])
        });
        Mutex::new(Vec::new())
    })
}

/// Max running helpers from an in-memory `(ts, helpers)` series over the last full day (24h).
pub fn yesterday_peak_from_samples(samples: &[(f64, f64)], now: f64) -> Option<u64> {
    let since = now - DAY_S;
    let mut peak: Option<u64> = None;
    for &(ts, helpers) in samples {
        if !ts.is_finite() || !helpers.is_finite() || ts < since || ts > now {
            continue;
        }
        let n = helpers.max(0.0).floor() as u64;
        peak = Some(peak.map_or(n, |p| p.max(n)));
    }
    peak
}

/// Max running helpers from `room`'s already-loaded `lane-capacity.jsonl` series for `seat` over the last 24h.
pub fn yesterday_peak_in_room(room: &crate::reading::Room, seat: &str, now: f64) -> Option<u64> {
    room.seat_helpers.get(seat).and_then(|pts| yesterday_peak_from_samples(pts, now))
}

/// Max running helpers observed in `<root>/.state/lane-capacity.jsonl` over the last 24h per seat.
/// Absent or unreadable ledger returns an empty map so the rival reports `unknown` rather than guessing.
/// Cached incrementally per path with [`AppendProbe`]: settled warm calls read 0 B, appends read only new bytes,
/// and truncation/replacement/in-place rewrite re-reads from the 4 MiB tail.
pub fn yesterday_peak_by_seat(root: &Path, now: f64) -> BTreeMap<String, u64> {
    let path = root.join(".state").join(fleetd_bones::lanecap_sample::LEDGER);
    let cache = lane_cap_peak_cache();

    if let Some(stamp) = FileStamp::of_file(&path) {
        if stamp.settled() {
            if let Ok(mut held) = cache.lock() {
                if let Some(pos) = held
                    .iter()
                    .position(|e| e.path == path && e.probe.stamp == stamp && e.probe.read_to == stamp.len)
                {
                    let ledger = Arc::clone(&held[pos].ledger);
                    touch(&mut held, pos);
                    return ledger.peaks_in_window(now);
                }
            }
        }
    }

    let evict = || {
        if let Ok(mut held) = cache.lock() {
            held.retain(|e| e.path != path);
        }
    };

    // fail-open-allow: absent or unreadable lane-capacity.jsonl returns empty so rival reports Unknown (never fabricates a number)
    let Ok(mut f) = open_no_follow(&path, std::fs::OpenOptions::new().read(true), true) else {
        evict();
        return BTreeMap::new();
    };
    let Ok(meta) = f.metadata() else {
        evict();
        return BTreeMap::new();
    };
    if !meta.is_file() {
        evict();
        return BTreeMap::new();
    }
    let post_stamp = FileStamp::from_meta(&meta);
    let len = post_stamp.len;

    let existing = cache.lock().ok().and_then(|mut held| {
        let pos = held.iter().position(|e| e.path == path)?;
        touch(&mut held, pos);
        held.last().cloned()
    });

    let (mut ledger, start, skip_first) = match existing {
        Some(entry) if entry.probe.prefix_matches(&mut f, post_stamp) => {
            if len == entry.probe.read_to {
                return entry.ledger.peaks_in_window(now);
            }
            (entry.ledger, entry.probe.read_to, false)
        }
        _ => {
            let cold_start = len.saturating_sub(LANE_CAP_TAIL_BYTES);
            (Arc::new(PeakLedger::default()), cold_start, cold_start > 0)
        }
    };

    if f.seek(SeekFrom::Start(start)).is_err() {
        return BTreeMap::new();
    }
    let mut data = Vec::new();
    if (&f).take(len - start).read_to_end(&mut data).is_err() {
        return BTreeMap::new();
    }

    let last_nl = data.iter().rposition(|b| *b == b'\n');
    let complete_end = last_nl.map_or(0, |i| i + 1);
    let consumed_to = start + complete_end as u64;

    if complete_end > 0 {
        let target = Arc::make_mut(&mut ledger);
        let mut skip = skip_first;
        for line in data[..complete_end - 1].split(|b| *b == b'\n') {
            if skip {
                skip = false;
                continue;
            }
            target.fold_line(line);
        }
        target.prune(now - LANE_CAP_KEEP_S);
    }

    if consumed_to > 0 {
        if let Ok(end_meta) = f.metadata() {
            if FileStamp::from_meta(&end_meta) == post_stamp {
                if let Ok(probe) = AppendProbe::capture(&mut f, post_stamp, consumed_to) {
                    if let Ok(mut held) = cache.lock() {
                        hold_newest(
                            &mut held,
                            LANE_CAP_PEAK_CACHE_CAP,
                            PeakCacheEntry { path: path.clone(), probe, ledger: Arc::clone(&ledger) },
                            |a, b| a.path == b.path,
                        );
                    }
                }
            }
        }
    }

    let mut out = ledger.peaks_in_window(now);
    let trailing = &data[complete_end..];
    if !trailing.is_empty() && !(skip_first && last_nl.is_none()) {
        let mut tail_ledger = PeakLedger::default();
        tail_ledger.fold_line(trailing);
        for (seat, peak) in tail_ledger.peaks_in_window(now) {
            let e = out.entry(seat).or_insert(0);
            if peak > *e {
                *e = peak;
            }
        }
    }
    out
}

fn seat_wall_hits_24h_in(
    rows: &[crate::stated::Reading],
    seat: &str,
    room: Option<&crate::reading::Room>,
    now: f64,
) -> u64 {
    let since = now - DAY_S;
    let mut seen: BTreeSet<(&str, &str, i64)> = BTreeSet::new();
    for r in rows {
        if r.used_pct < 99.5 || !r.read_at.is_finite() || r.read_at < since || r.read_at > now {
            continue;
        }
        if r.seats.iter().any(|s| s.eq_ignore_ascii_case(seat)) {
            seen.insert((r.account.as_str(), r.window.as_str(), r.read_at.round() as i64));
        }
    }
    let mut hits = seen.len() as u64;
    if hits == 0 && room.is_some_and(|r| r.wall_door_refusals.contains_key(seat)) {
        hits = 1;
    }
    hits
}

/// Real wall hits recorded for `seat` over the last 24h from `<root>/.state/usage-stated.jsonl`
/// plus an open `wall-door.json` hold on `room` when no stated row was recorded yet.
pub fn seat_wall_hits_24h(root: &Path, seat: &str, room: Option<&crate::reading::Room>, now: f64) -> u64 {
    let (rows, _) = crate::stated::load_at(&crate::stated::path(root));
    seat_wall_hits_24h_in(&rows, seat, room, now)
}

fn verdict_json(v: &DoorVerdict) -> Value {
    match v {
        DoorVerdict::Admit { effective, reason } => json!({"decision": "admit", "effective": effective, "reason": reason}),
        DoorVerdict::Refuse { effective, reason, no_lane } => {
            json!({"decision": "refuse", "effective": effective, "reason": reason, "no_lane": no_lane})
        }
        DoorVerdict::Unknown { reason } => json!({"decision": "unknown", "effective": Value::Null, "reason": reason}),
    }
}

/// Append one shadow start attempt row (admitted or refused) into `<root>/.state/door-b-shadow.jsonl`,
/// trimming atomically when the ring exceeds `max_lines`.
pub fn record_shadow_start(root: &Path, entry: &ShadowStartRow, max_lines: usize) -> Result<(), String> {
    let cap = max_lines.max(1);
    let state_dir = root.join(".state");
    create_private_dirs(&state_dir).map_err(|e| format!("{}: {e}", state_dir.display()))?;
    let path = state_dir.join(SHADOW_RING_FILE);
    let lock_path = state_dir.join(format!("{SHADOW_RING_FILE}.lock"));
    let _guard = LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(2), Duration::from_millis(10))
        .map_err(|e| format!("shadow ring lock busy ({e})"))?;
    let mut line = serde_json::to_string(&json!({
        "ts": entry.ts,
        "seat": entry.seat,
        "row": entry.row,
        "by": if entry.row.is_empty() { "agent" } else { "fleet" },
        "taken": entry.taken,
        "limit": entry.limit,
        "pool": entry.pool,
        "ours": verdict_json(&entry.ours),
        "measured": verdict_json(&entry.measured),
        "rival": verdict_json(&entry.rival),
        "actual": entry.actual,
        "admitted": entry.admitted,
        "launch_error": entry.launch_error,
        "line": entry.shadow_line,
    }))
    .map_err(|e| format!("serialize shadow row: {e}"))?;
    line.push('\n');
    let mut f = open_no_follow(&path, std::fs::OpenOptions::new().create(true).append(true), false)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(line.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    drop(f);
    let data = read_regular(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let lines: Vec<&[u8]> = data.split(|b| *b == b'\n').filter(|l| !l.is_empty()).collect();
    if lines.len() > cap {
        let mut trimmed = Vec::with_capacity(data.len());
        for kept in &lines[lines.len() - cap..] {
            trimmed.extend_from_slice(kept);
            trimmed.push(b'\n');
        }
        replace_atomic(&path, &trimmed, ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

/// Per-seat or overall tally over `<global>/.state/door-b-shadow.jsonl`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeatShadowCounts {
    pub total: u64,
    pub ours_admit: u64,
    pub ours_refuse: u64,
    pub ours_unknown: u64,
    pub measured_admit: u64,
    pub measured_refuse: u64,
    pub measured_unknown: u64,
    pub rival_admit: u64,
    pub rival_refuse: u64,
    pub rival_unknown: u64,
    pub actual_admit: u64,
    pub actual_refuse: u64,
    pub actual_launch_failed: u64,
    pub ours_disagrees_actual: u64,
    pub ours_disagrees_rival: u64,
    pub measured_disagrees_ours: u64,
    pub measured_disagrees_actual: u64,
    pub measured_disagrees_rival: u64,
}

/// Read-only shadow soak scoreboard parsed from `<global>/.state/door-b-shadow.jsonl`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShadowSummary {
    pub total: u64,
    pub overall: SeatShadowCounts,
    pub by_seat: BTreeMap<String, SeatShadowCounts>,
}

impl ShadowSummary {
    pub fn one_line(&self) -> String {
        let o = &self.overall;
        format!(
            "shadow soak: {} attempts (actual {} admit [{} launch_failed] / {} refuse) | ours {} admit / {} refuse / {} unknown (disagree actual {}, disagree rival {}) | measured {} admit / {} refuse / {} unknown (disagree ours {}, disagree actual {}, disagree rival {}) | rival {} admit / {} refuse / {} unknown",
            self.total,
            o.actual_admit,
            o.actual_launch_failed,
            o.actual_refuse,
            o.ours_admit,
            o.ours_refuse,
            o.ours_unknown,
            o.ours_disagrees_actual,
            o.ours_disagrees_rival,
            o.measured_admit,
            o.measured_refuse,
            o.measured_unknown,
            o.measured_disagrees_ours,
            o.measured_disagrees_actual,
            o.measured_disagrees_rival,
            o.rival_admit,
            o.rival_refuse,
            o.rival_unknown,
        )
    }

    pub fn to_json(&self) -> Value {
        let counts_json = |c: &SeatShadowCounts| {
            json!({
                "total": c.total,
                "ours_admit": c.ours_admit,
                "ours_refuse": c.ours_refuse,
                "ours_unknown": c.ours_unknown,
                "measured_admit": c.measured_admit,
                "measured_refuse": c.measured_refuse,
                "measured_unknown": c.measured_unknown,
                "rival_admit": c.rival_admit,
                "rival_refuse": c.rival_refuse,
                "rival_unknown": c.rival_unknown,
                "actual_admit": c.actual_admit,
                "actual_refuse": c.actual_refuse,
                "actual_launch_failed": c.actual_launch_failed,
                "ours_disagrees_actual": c.ours_disagrees_actual,
                "ours_disagrees_rival": c.ours_disagrees_rival,
                "measured_disagrees_ours": c.measured_disagrees_ours,
                "measured_disagrees_actual": c.measured_disagrees_actual,
                "measured_disagrees_rival": c.measured_disagrees_rival,
            })
        };
        let by_seat: serde_json::Map<String, Value> = self
            .by_seat
            .iter()
            .map(|(seat, c)| (seat.clone(), counts_json(c)))
            .collect();
        json!({
            "total": self.total,
            "line": self.one_line(),
            "overall": counts_json(&self.overall),
            "by_seat": Value::Object(by_seat),
        })
    }
}

fn tally_shadow_row(counts: &mut SeatShadowCounts, row: &Value) {
    counts.total += 1;
    let ours = row["ours"]["decision"].as_str().unwrap_or("unknown");
    let measured = row["measured"]["decision"].as_str().unwrap_or("unknown");
    let rival = row["rival"]["decision"].as_str().unwrap_or("unknown");
    match ours {
        "admit" => counts.ours_admit += 1,
        "refuse" => counts.ours_refuse += 1,
        _ => counts.ours_unknown += 1,
    }
    match measured {
        "admit" => counts.measured_admit += 1,
        "refuse" => counts.measured_refuse += 1,
        _ => counts.measured_unknown += 1,
    }
    match rival {
        "admit" => counts.rival_admit += 1,
        "refuse" => counts.rival_refuse += 1,
        _ => counts.rival_unknown += 1,
    }
    let actual_str = row["actual"].as_str().unwrap_or("");
    let actual_admitted = row
        .get("admitted")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| actual_str == "admitted" || actual_str.starts_with("admitted_launch_failed"));
    let launch_failed = row.get("launch_error").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        || actual_str.starts_with("admitted_launch_failed");
    if actual_admitted {
        counts.actual_admit += 1;
        if launch_failed {
            counts.actual_launch_failed += 1;
        }
    } else {
        counts.actual_refuse += 1;
    }
    let ours_admitted = match ours {
        "admit" => Some(true),
        "refuse" => Some(false),
        _ => None,
    };
    if let Some(oa) = ours_admitted {
        if oa != actual_admitted {
            counts.ours_disagrees_actual += 1;
        }
        if (rival == "admit" && !oa) || (rival == "refuse" && oa) {
            counts.ours_disagrees_rival += 1;
        }
    }
    let measured_admitted = match measured {
        "admit" => Some(true),
        "refuse" => Some(false),
        _ => None,
    };
    if let Some(ma) = measured_admitted {
        if let Some(oa) = ours_admitted {
            if ma != oa {
                counts.measured_disagrees_ours += 1;
            }
        }
        if ma != actual_admitted {
            counts.measured_disagrees_actual += 1;
        }
        if (rival == "admit" && !ma) || (rival == "refuse" && ma) {
            counts.measured_disagrees_rival += 1;
        }
    }
}

/// Read-only summary of `<root>/.state/door-b-shadow.jsonl`. Returns `Ok(None)` when absent.
pub fn summarize_shadow_ring(root: &Path) -> Result<Option<ShadowSummary>, String> {
    let path = root.join(".state").join(SHADOW_RING_FILE);
    let data = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut summary = ShadowSummary::default();
    for line in data.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(row) = fleetd_infra::json::decode::<Value>(line) else { continue };
        summary.total += 1;
        tally_shadow_row(&mut summary.overall, &row);
        let seat = row["seat"].as_str().unwrap_or("unknown").to_owned();
        tally_shadow_row(summary.by_seat.entry(seat).or_default(), &row);
    }
    Ok(Some(summary))
}

pub fn row_is_private(row: &Value, private_projects: &[String]) -> bool {
    if row.get("private").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let labelled = row
        .get("labels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|l| l.trim().eq_ignore_ascii_case("private"));
    if labelled {
        return true;
    }
    // A row names its project under `project` or `about` (fleetd-tasks handoff/actuator read
    // both, `project` first): neither present means the project is not known.
    let project = row
        .get("project")
        .or_else(|| row.get("about"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty());
    match project {
        None => true,
        Some(project) => private_projects.iter().any(|p| p.trim().eq_ignore_ascii_case(project)),
    }
}

/// The pools of `family` homed to one project (`capacity.homed_pools`): each one's accounts, and its project.
fn homed_pools(family: &str, s: &Settings) -> impl Iterator<Item = (String, String)> {
    let word = |family: &str| match family.trim().to_ascii_lowercase() {
        family if family == "anthropic" => "claude".to_owned(),
        family => family,
    };
    let want = word(family);
    s.words("capacity.homed_pools").into_iter().filter_map(move |entry| {
        let parts: Vec<&str> = entry.split_once('=')?.1.split(':').map(str::trim).collect();
        let project = parts.iter().skip(2).find_map(|p| p.strip_prefix("project=")).filter(|p| !p.is_empty())?;
        (word(parts[0]) == want).then(|| (parts[1].to_owned(), project.to_owned()))
    })
}

pub(crate) fn homed_project_for_seat(family: &str, seat_rec: &Value, s: &Settings) -> Result<Option<String>, String> {
    let fam_lc = family.trim().to_ascii_lowercase();
    if fam_lc.is_empty() { return Err("law 10: family unread".into()); }
    let seat_acct = seat_rec
        .get("account")
        .or_else(|| seat_rec.get("login"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    for (accounts, project) in homed_pools(&fam_lc, s) {
        if seat_acct.is_empty() {
            return Err(format!("law 10: account unread for family {family} with project-only pools"));
        }
        if accounts.split('+').any(|a| a.trim().eq_ignore_ascii_case(seat_acct)) {
            return Ok(Some(project));
        }
    }
    Ok(None)
}

/// Explicit non-training evidence is required. A conflicting or unread policy is never permission.
pub fn may_train(rec: &Value) -> bool {
    let mut known = false;
    for key in [fleetd_seats::record::CHATS_TO_TRAINING_FIELD, "trainable", "pool_trainable"] {
        if let Some(value) = rec.get(key) {
            if value.as_bool() != Some(false) && !(key == fleetd_seats::record::CHATS_TO_TRAINING_FIELD
                && value.get("enabled").and_then(Value::as_bool) == Some(false)) {
                return true;
            }
            known = true;
        }
    }
    !known
}

/// Build Law 10 wall inputs from live seat + task row records; fails closed (`Err`) when a required record is unreadable.
pub fn build_live_walls(
    seat: &str,
    family: &str,
    seat_rec: Option<&Value>,
    row_rec: Option<&Value>,
    s: &Settings,
) -> Result<OwnedWallCheck, String> {
    let seat_rec = seat_rec.ok_or_else(|| format!("law 10 fail-closed: seat record unread for {seat}"))?;
    let row_rec = row_rec.ok_or_else(|| format!("law 10 fail-closed: task row unread for {seat}"))?;
    let seat_project = seat_rec.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned);
    let row_project = row_rec.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned);
    let homed_project = homed_project_for_seat(family, seat_rec, s)?;
    let seat_role = seat_rec.get("role").and_then(Value::as_str).map(str::trim).filter(|r| !r.is_empty()).map(str::to_owned);
    let required_role = row_rec
        .get("required_role")
        .or_else(|| row_rec.get("role"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_owned);
    let row_private = row_is_private(row_rec, &s.words("capacity.private_projects"));
    let pool_trainable = may_train(seat_rec);
    Ok(OwnedWallCheck {
        seat_project,
        row_project,
        homed_project,
        seat_role,
        required_role,
        row_private,
        pool_trainable,
    })
}

/// Law 3: returns `Some(reason)` when the seat's pool reading is unreadable, stale, aged (>30m), or within 1h of a refill/switch.
pub fn pool_reading_uncertain(
    room: &crate::reading::Room,
    family: &str,
    seat_project: Option<&str>,
    pub_fresh_until: Option<f64>,
    now: f64,
    s: &Settings,
) -> Option<String> {
    if let Some(until) = pub_fresh_until {
        if until < now {
            return Some("pool publication stale".into());
        }
    }
    let pools = match &room.pools {
        Ok(p) => p,
        Err(why) => return Some(format!("pools unread ({why})")),
    };
    let fam_lc = family.trim().to_ascii_lowercase();
    let want = crate::modes::family_word(&fam_lc, s).to_ascii_lowercase();
    // Follow `modes::judge_with_lanes`: skip burst `weekly_view` pools and non-homed `scope: "detail"`
    // rooms (e.g. an unshown single-account `codex free ...` detail room must never poison `codex pool`).
    let candidates: Vec<&crate::pools::Pool> = pools
        .iter()
        .filter(|p| {
            if p.room.contains_key("weekly_view") {
                return false;
            }
            let home = p.homed.then_some(p.project.as_deref()).flatten();
            if !matches!(p.scope.as_deref(), None | Some("shared")) && home.is_none() {
                return false;
            }
            let raw = p.provider.as_deref().unwrap_or(&p.family).trim().to_ascii_lowercase();
            crate::modes::family_word(&raw, s).to_ascii_lowercase() == want
        })
        .collect();
    if candidates.is_empty() {
        return Some(format!("no pool reading for family {family}"));
    }
    // Scope homed pools to their own project (matching `modes::judge_with_lanes`'s `family@project` split):
    // a homed pool governs its project's seats and never poisons seats on the shared pool.
    let homed_for_seat: Vec<&crate::pools::Pool> = seat_project
        .map(|proj| {
            candidates
                .iter()
                .copied()
                .filter(|p| p.homed && p.project.as_deref().is_some_and(|hp| hp.eq_ignore_ascii_case(proj)))
                .collect()
        })
        .unwrap_or_default();
    let chosen: Vec<&crate::pools::Pool> = if !homed_for_seat.is_empty() {
        homed_for_seat
    } else {
        let shared: Vec<&crate::pools::Pool> = candidates.iter().copied().filter(|p| !p.homed).collect();
        if !shared.is_empty() { shared } else { candidates }
    };
    for p in chosen {
        if !p.quota_known || p.why.is_some() {
            return Some(format!("pool {} quota unknown", p.name));
        }
        let age = p.age_s.or_else(|| {
            p.room
                .get("account_rows")
                .and_then(Value::as_array)
                .and_then(|rows| rows.iter().filter_map(|r| r.get("age_s").and_then(Value::as_f64)).reduce(f64::min))
        }).or_else(|| {
            p.room
                .get("fold")
                .and_then(|f| f.get("readings_at"))
                .and_then(Value::as_f64)
                .map(|t| (now - t).max(0.0))
        });
        if age.is_some_and(|a| a > 1_800.0) {
            return Some(format!("pool {} reading aged (>30m)", p.name));
        }
        if p.room
            .get("refill_at")
            .or_else(|| p.room.get("switched_at"))
            .and_then(Value::as_f64)
            .is_some_and(|t| t <= now && now - t <= 3_600.0)
        {
            return Some(format!("pool {} within 1h of refill/switch", p.name));
        }
    }
    None
}

/// Item (5): list every malformed standing word across `capacity.door_b.{mode,lead_model_roof,timed_bounds,card_gates}`.
pub fn bad_setting_words(s: &Settings) -> Vec<String> {
    let mut bad = mode_words(s).bad;
    for (key, grammar) in [
        (LEAD_MODEL_ROOF_KEY, "door_b_lead_model_roof"),
        (TIMED_BOUNDS_KEY, "door_b_timed_bounds"),
        (CARD_GATES_KEY, "door_b_card_gates"),
    ] {
        for word in s.words(key) {
            if let Some(why) = fleetd_store::settings::wordgrammar::refused_word(grammar, &word) {
                bad.push(format!("{key}: {why}"));
            }
        }
    }
    bad
}

/// Parse one gate's `GET /engine` JSON (`cc_gate.mjs:1236-1239`, cards list at `:1641`).
pub fn parse_engine_json(raw: &str) -> Result<EngineSample, String> {
    let doc: Value = serde_json::from_str(raw).map_err(|e| format!("invalid /engine json: {e}"))?;
    let seat = doc.get("seat").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    let own_engine = doc
        .get("own_engine")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing own_engine".to_owned())?
        .to_owned();
    let now = doc
        .get("now")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing now".to_owned())?
        .to_owned();
    let open = doc.get("open").and_then(Value::as_object).ok_or_else(|| "missing open object".to_owned())?;
    let open_requests = open
        .get("requests")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing open.requests".to_owned())?;
    let open_tokens = open
        .get("tokens")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing open.tokens".to_owned())?;
    let handover = doc.get("handover").and_then(Value::as_bool).unwrap_or(false);
    let cards = doc
        .get("cards")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_object)
                .map(|card| CardSample {
                    name: card.get("name").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                    label: card.get("label").and_then(Value::as_str).unwrap_or("").trim().to_owned(),
                    up: card.get("up").and_then(Value::as_bool),
                    // Any non-null `shut` is a shut card, whatever it carries: the reason is for the word only.
                    shut: card
                        .get("shut")
                        .filter(|v| !v.is_null())
                        .map(|v| match v {
                            Value::String(s) if !s.trim().is_empty() => s.trim().to_owned(),
                            other => other.to_string(),
                        }),
                    runners_new: card.get("runners_new").and_then(Value::as_u64),
                    runner_room: card.get("runner_room").and_then(Value::as_u64),
                })
                .collect()
        })
        .unwrap_or_default();
    let fleet_seat = match doc.get("fleet_seat") {
        None => seat.clone(),
        Some(value) => value.as_str().unwrap_or_default().trim().to_owned(),
    };
    Ok(EngineSample { fleet_seat, seat, own_engine, now, open_requests, open_tokens, handover, cards })
}

/// Parse `capacity.door_b.card_gates`: `<family>=<budget_tokens>[:<min_helper_tokens>]@<url1>,<url2>,...`.
pub fn parse_card_gates(s: &Settings) -> Vec<CardGateSpec> {
    let mut out = Vec::new();
    for word in s.words(CARD_GATES_KEY) {
        let Some((family, rest)) = word.split_once('=') else { continue };
        let Some((budget_part, urls_part)) = rest.split_once('@') else { continue };
        let family = family.trim().to_ascii_lowercase();
        if family.is_empty() {
            continue;
        }
        let (budget_s, floor_s) = match budget_part.split_once(':') {
            Some((b, f)) => (b.trim(), Some(f.trim())),
            None => (budget_part.trim(), None),
        };
        let Ok(budget_tokens) = budget_s.parse::<u64>() else { continue };
        let min_helper_tokens = match floor_s {
            Some(f) if !f.is_empty() => match f.parse::<u64>() {
                Ok(n) => n,
                Err(_) => continue,
            },
            _ => DEFAULT_CARD_HELPER_TOKENS,
        };
        let urls: Vec<String> = urls_part
            .split(',')
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_owned)
            .collect();
        if urls.is_empty() {
            continue;
        }
        out.push(CardGateSpec { family, budget_tokens, min_helper_tokens, urls });
    }
    out
}

/// Bounded HTTP/1.0 GET reader for a local gate `/engine` endpoint (`http://127.0.0.1:<port>/engine`).
pub fn fetch_engine_http(url: &str) -> Result<String, String> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported /engine scheme: {url}"))?;
    let (host_port, path) = match rest.split_once('/') {
        Some((hp, p)) => (hp, format!("/{p}")),
        None => (rest, "/engine".to_owned()),
    };
    let addr: SocketAddr = host_port
        .to_socket_addrs()
        .map_err(|e| format!("resolve {host_port}: {e}"))?
        .next()
        .ok_or_else(|| format!("no address for {host_port}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, ENGINE_HTTP_TIMEOUT)
        .map_err(|e| format!("connect {host_port}: {e}"))?;
    let _ = stream.set_read_timeout(Some(ENGINE_HTTP_TIMEOUT));
    let _ = stream.set_write_timeout(Some(ENGINE_HTTP_TIMEOUT));
    let req = format!("GET {path} HTTP/1.0\r\nHost: {host_port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| format!("write {host_port}: {e}"))?;
    let mut buf = Vec::new();
    stream
        .take(ENGINE_HTTP_MAX_BYTES as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {host_port}: {e}"))?;
    let text = String::from_utf8(buf).map_err(|e| format!("non-utf8 /engine body: {e}"))?;
    let (head, body) = text
        .split_once("\r\n\r\n")
        .or_else(|| text.split_once("\n\n"))
        .ok_or_else(|| "malformed HTTP response".to_owned())?;
    let status_line = head.lines().next().unwrap_or("");
    let ok_status = status_line.split_whitespace().nth(1).is_some_and(|code| code == "200");
    if !ok_status {
        return Err(format!("HTTP status {status_line}"));
    }
    Ok(body.to_owned())
}

/// Evaluate card token room across every gate in `spec`.
pub fn check_card_room(spec: &CardGateSpec, fetch: &dyn Fn(&str) -> Result<String, String>) -> CardRoom {
    gate_room(spec, fetch, None)
}

// Fleet launches a fresh runner for a row. Returns within that chat go straight to the gate.
fn gate_room(spec: &CardGateSpec, fetch: &dyn Fn(&str) -> Result<String, String>, row_seat: Option<&str>) -> CardRoom {
    if spec.urls.is_empty() {
        return CardRoom::Unread { url: String::new(), why: "no gate urls configured".into() };
    }
    let mut by_engine: BTreeMap<String, u64> = BTreeMap::new();
    let mut cards = Vec::new();
    let mut matching = Vec::new();
    for url in &spec.urls {
        let raw = match fetch(url) {
            Ok(body) => body,
            Err(why) => return CardRoom::Unread { url: url.clone(), why },
        };
        let sample = match parse_engine_json(&raw) {
            Ok(s) => s,
            Err(why) => return CardRoom::Unread { url: url.clone(), why },
        };
        if sample.now.eq_ignore_ascii_case("paused") {
            return CardRoom::Paused {
                engine: sample.own_engine,
                seat: if sample.seat.is_empty() { url.clone() } else { sample.seat },
            };
        }
        if row_seat == Some(sample.fleet_seat.as_str()) && !sample.fleet_seat.is_empty() {
            matching.extend(sample.cards);
        } else {
            cards.extend(sample.cards);
        }
        let entry = by_engine.entry(sample.own_engine).or_insert(0);
        *entry = entry.saturating_add(sample.open_tokens);
    }
    // Never borrow another seat's places. Without matching evidence keep the family token test.
    let for_row = matching.iter().any(|c| c.up.is_some() && c.runners_new.is_some());
    if for_row {
        cards = matching;
    } else {
        cards.extend(matching);
    }
    if let Some(room) = cards_verdict(&cards, spec.min_helper_tokens, for_row) {
        return room;
    }
    let mut worst: Option<CardRoom> = None;
    for (engine, open_tokens) in by_engine {
        let free_tokens = spec.budget_tokens.saturating_sub(open_tokens);
        let candidate = if free_tokens >= spec.min_helper_tokens {
            CardRoom::Open {
                engine,
                free_tokens,
                min_helper_tokens: spec.min_helper_tokens,
            }
        } else {
            CardRoom::Full {
                engine,
                free_tokens: Some(free_tokens),
                min_helper_tokens: spec.min_helper_tokens,
            }
        };
        let replace = match (&worst, &candidate) {
            (None, _) => true,
            (Some(CardRoom::Open { free_tokens: a, .. }), CardRoom::Full { .. }) => {
                let _ = a;
                true
            }
            (Some(CardRoom::Open { free_tokens: a, .. }), CardRoom::Open { free_tokens: b, .. }) => b < a,
            (Some(CardRoom::Full { free_tokens: a, .. }), CardRoom::Full { free_tokens: b, .. }) => b < a,
            _ => false,
        };
        if replace {
            worst = Some(candidate);
        }
    }
    worst.unwrap_or_else(|| CardRoom::Unread { url: String::new(), why: "no engine samples read".into() })
}

/// The verdict over the gate answer's `cards` list: `Open` naming the card with the most runner room
/// among up, unshut cards meeting the floor and, for a row, not reporting zero new runners.
/// `Full` names the card with most tokens when none qualifies; `None` when the list
/// carries no card that publishes `up` (older plain `/engine` cards), so the caller keeps the limit
/// of today. A card with no published `runner_room` never admits. `Full.free_tokens` is `None` when
/// the closest card publishes no number: the gate leaves `runner_room` out when every place for
/// helpers on the card is taken (cc_gate.mjs:1647), and the word says so instead of a fabricated 0.
fn cards_verdict(cards: &[CardSample], floor: u64, for_row: bool) -> Option<CardRoom> {
    if !cards.iter().any(|c| c.up.is_some()) {
        return None;
    }
    let eligible: Vec<&CardSample> = cards.iter().filter(|c| c.up == Some(true) && c.shut.is_none()).collect();
    let best = eligible.iter().max_by_key(|c| c.runner_room);
    match eligible.iter().filter(|c| !for_row || c.runners_new != Some(0))
        .filter(|c| c.runner_room.is_some_and(|room| room >= floor)).max_by_key(|c| c.runner_room) {
        Some(card) => Some(CardRoom::Open {
            engine: card.named().to_owned(),
            free_tokens: card.runner_room.unwrap_or(0),
            min_helper_tokens: floor,
        }),
        None => Some(CardRoom::Full {
            engine: best.map_or_else(|| "no card up and not shut".to_owned(), |c| c.named().to_owned()),
            free_tokens: best.and_then(|c| c.runner_room),
            min_helper_tokens: floor,
        }),
    }
}

/// Law 10: hard walls that B never crosses (project isolation, role/work-kind, privacy).
pub fn check_walls(w: &WallCheck<'_>) -> Result<(), String> {
    if let Some(homed) = w.homed_project.map(str::trim).filter(|s| !s.is_empty()) {
        let row_proj = w.row_project.map(str::trim).unwrap_or("");
        if !row_proj.eq_ignore_ascii_case(homed) {
            return Err(format!("project isolation wall: account homed to {homed}, row is for {}", if row_proj.is_empty() { "unnamed project" } else { row_proj }));
        }
    }
    if let Some(req) = w.required_role.map(str::trim).filter(|s| !s.is_empty()) {
        let has = w.seat_role.map(str::trim).unwrap_or("");
        if !has.eq_ignore_ascii_case(req) {
            return Err(format!("work-kind wall: row requires role {req}, seat has {}", if has.is_empty() { "none" } else { has }));
        }
    }
    if w.row_private && w.pool_trainable {
        return Err("privacy wall: private work cannot run on a trainable pool".into());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BoundOp {
    Floor,
    Roof,
}

#[derive(Clone, Debug)]
struct TimedBound {
    target: String,
    op: BoundOp,
    lanes: u64,
    valid_until: f64,
}

fn parse_valid_until(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<f64>() {
        return secs.is_finite().then_some(secs);
    }
    parse_ts_epoch(trimmed)
}

fn parse_timed_bounds(s: &Settings) -> Vec<TimedBound> {
    let mut out = Vec::new();
    for word in s.words(TIMED_BOUNDS_KEY) {
        let Some((expr, until_s)) = word.split_once('@') else { continue };
        let Some(valid_until) = parse_valid_until(until_s) else { continue };
        let (target, op, num_s) = if let Some((t, n)) = expr.split_once(">=") {
            (t, BoundOp::Floor, n)
        } else if let Some((t, n)) = expr.split_once("<=") {
            (t, BoundOp::Roof, n)
        } else {
            continue;
        };
        let target = target.trim();
        let Ok(lanes) = num_s.trim().parse::<u64>() else { continue };
        if target.is_empty() {
            continue;
        }
        out.push(TimedBound { target: target.to_owned(), op, lanes, valid_until });
    }
    out
}

fn matching_model_roof(input: &DoorInput<'_>, s: &Settings) -> Option<(u64, String)> {
    let model_lc = input.model.map(|m| m.to_ascii_lowercase());
    let family_lc = input.family.to_ascii_lowercase();
    let mut best: Option<(u64, String)> = None;
    for word in s.words(LEAD_MODEL_ROOF_KEY) {
        let Some((pat, num_s)) = word.split_once('=') else { continue };
        let pat_lc = pat.trim().to_ascii_lowercase();
        let Ok(lanes) = num_s.trim().parse::<u64>() else { continue };
        if pat_lc.is_empty() {
            continue;
        }
        let matched = pat_lc == "*"
            || model_lc.as_deref().is_some_and(|m| m.contains(&pat_lc))
            || family_lc == pat_lc;
        if matched && best.as_ref().is_none_or(|(b, _)| lanes < *b) {
            best = Some((lanes, format!("lead model roof {}={lanes}", pat.trim())));
        }
    }
    best
}

pub fn resolve_effective_cap(input: &DoorInput<'_>, s: &Settings) -> Result<EffectiveCap, String> {
    let mut own = if let Some(why) = &input.unsure {
        Err(format!("the pool reading is unsure: {why}"))
    } else if let Some(hand) = input.hand_word {
        Ok((hand, format!("seat word {}={hand}", input.seat)))
    } else if let Some(plan) = input.measured_plan {
        Ok(match input.family_word {
            _ if plan == 0 && input.parked_on_admitting_pool => (0, "seat parked/resting (0)".to_owned()),
            Some(fw) if fw < plan => (fw, format!("family roof {}={fw} caps measured plan {plan}", input.family)),
            _ => (plan, format!("measured plan {plan}")),
        })
    } else {
        Err(format!("unread: {}", input.measured_why.map(str::trim).filter(|w| !w.is_empty()).unwrap_or("no fresh plan is published")))
    };
    let under = |own: Result<(u64, String), String>, roof: Option<(u64, String)>| match (own, roof) {
        (Ok((lanes, source)), Some((roof, said))) if roof < lanes => Ok((roof, format!("{said} caps {source}"))),
        (Err(why), Some((roof, said))) => Ok((roof, format!("{said} ({why})"))),
        (own, _) => own,
    };

    // 2. Law 11: per-lead model roof (caps base so a burst of rows cannot bury one lead).
    own = under(own, matching_model_roof(input, s));

    // 3. Law 7: owner timed floors and roofs stand above B's own number (expired words ignored).
    let mut active_floor: Option<(u64, String)> = None;
    let mut active_roof: Option<(u64, String)> = None;
    for b in parse_timed_bounds(s) {
        if input.now > b.valid_until {
            continue;
        }
        let applies = b.target == "*"
            || b.target.eq_ignore_ascii_case(input.seat)
            || b.target.eq_ignore_ascii_case(input.family);
        if !applies {
            continue;
        }
        match b.op {
            BoundOp::Floor => {
                if active_floor.as_ref().is_none_or(|(f, _)| b.lanes > *f) {
                    active_floor = Some((b.lanes, format!("timed floor {}>={}", b.target, b.lanes)));
                }
            }
            BoundOp::Roof => {
                if active_roof.as_ref().is_none_or(|(r, _)| b.lanes < *r) {
                    active_roof = Some((b.lanes, format!("timed roof {}<={}", b.target, b.lanes)));
                }
            }
        }
    }
    if let (Ok((lanes, source)), Some((floor, said))) = (&mut own, active_floor) {
        if floor > *lanes {
            (*lanes, *source) = (floor, format!("{said} raises {source}"));
        }
    }
    under(own, active_roof).map(|(lanes, source)| EffectiveCap { lanes, source })
}

/// B's own number where it binds: the lowest of all limits, today's answer among them.
pub(crate) fn binds<'e>(own: &'e Result<EffectiveCap, String>, today: &Limit) -> Option<&'e EffectiveCap> {
    own.as_ref().ok().filter(|own| today.lanes_over(own.lanes))
}

pub fn resolve_rival_cap(input: &DoorInput<'_>, _s: &Settings) -> Option<EffectiveCap> {
    let base = input.prior_size?;
    if input.wall_hits > 0 {
        let lanes = base.saturating_sub(input.wall_hits).max(1);
        Some(EffectiveCap {
            lanes,
            source: format!("rival yesterday peak {base} down {} at wall -> {lanes}", input.wall_hits),
        })
    } else {
        Some(EffectiveCap {
            lanes: base,
            source: format!("rival keeps yesterday peak {base}"),
        })
    }
}

fn evaluate_rival(input: &DoorInput<'_>, s: &Settings) -> DoorVerdict {
    if let Some(walls) = &input.walls {
        if let Err(why) = check_walls(walls) {
            return DoorVerdict::Refuse { effective: None, reason: why, no_lane: false };
        }
    }
    if let Some(room) = &input.card_room {
        return match room {
            CardRoom::Open { .. } => DoorVerdict::Admit { effective: None, reason: room.summary() },
            CardRoom::Full { .. } | CardRoom::Paused { .. } | CardRoom::Unread { .. } => {
                DoorVerdict::Refuse { effective: None, reason: room.summary(), no_lane: true }
            }
        };
    }
    let Some(eff) = resolve_rival_cap(input, s) else {
        return DoorVerdict::Unknown { reason: "no lane-capacity.jsonl history in last 24h".into() };
    };
    if input.taken >= eff.lanes as i64 {
        DoorVerdict::Refuse {
            effective: Some(eff.lanes),
            reason: format!("{} (taken {} >= {})", eff.source, input.taken, eff.lanes),
            no_lane: true,
        }
    } else {
        DoorVerdict::Admit {
            effective: Some(eff.lanes),
            reason: format!("{} (taken {} < {})", eff.source, input.taken, eff.lanes),
        }
    }
}

fn verdict_tag(v: &DoorVerdict) -> String {
    match v {
        DoorVerdict::Admit { effective: Some(n), reason } => format!("admit({n}, {reason})"),
        DoorVerdict::Admit { effective: None, reason } => format!("admit({reason})"),
        DoorVerdict::Refuse { effective: Some(n), reason, .. } => format!("refuse({n}, {reason})"),
        DoorVerdict::Refuse { effective: None, reason, .. } => format!("refuse({reason})"),
        DoorVerdict::Unknown { reason } => format!("unknown({reason})"),
    }
}

pub fn evaluate_measured(input: &DoorInput<'_>, _s: &Settings) -> DoorVerdict {
    if let Some(walls) = &input.walls {
        if let Err(why) = check_walls(walls) {
            return DoorVerdict::Refuse { effective: None, reason: why, no_lane: false };
        }
    }
    if let Some(room) = &input.card_room {
        return match room {
            CardRoom::Open { .. } => DoorVerdict::Admit { effective: None, reason: room.summary() },
            CardRoom::Full { .. } | CardRoom::Paused { .. } | CardRoom::Unread { .. } => {
                DoorVerdict::Refuse { effective: None, reason: room.summary(), no_lane: true }
            }
        };
    }
    if let Some(why) = &input.unsure {
        return DoorVerdict::Unknown { reason: format!("unsure: {why}") };
    }
    let plan = input
        .measured_without_word
        .map(|n| (n, "account plan without word"))
        .or_else(|| {
            (!input.parked_on_admitting_pool)
                .then_some(input.measured_plan)
                .flatten()
                .map(|n| (n, "account measured plan"))
        })
        .or_else(|| input.last_published_plan.map(|n| (n, "last published plan")));
    let Some((lanes, label)) = plan else {
        let reason = match input.measured_why.map(str::trim).filter(|w| !w.is_empty()) {
            Some(why) => format!("unread: {why}"),
            None => "unread: no measured account plan".into(),
        };
        return DoorVerdict::Unknown { reason };
    };
    if input.taken >= lanes as i64 {
        DoorVerdict::Refuse {
            effective: Some(lanes),
            reason: format!("{label} {lanes} (taken {} >= {lanes})", input.taken),
            no_lane: true,
        }
    } else {
        DoorVerdict::Admit {
            effective: Some(lanes),
            reason: format!("{label} {lanes} (taken {} < {lanes})", input.taken),
        }
    }
}

/// What B says of one more helper beside `input.taken`: the hard walls and a full card refuse, and B's own number is one more
/// limit under `today`'s, the seat's limit without B. A card that did not read says nothing.
fn evaluate_door_b(input: &DoorInput<'_>, today: &Limit, s: &Settings) -> DoorVerdict {
    if let Some(walls) = &input.walls {
        if let Err(why) = check_walls(walls) {
            return DoorVerdict::Refuse { effective: None, reason: why, no_lane: false };
        }
    }
    let card = input.card_room.as_ref().map(CardRoom::summary);
    if let (Some(CardRoom::Full { .. } | CardRoom::Paused { .. }), Some(said)) = (&input.card_room, &card) {
        return DoorVerdict::Refuse { effective: None, reason: said.clone(), no_lane: true };
    }
    let own = resolve_effective_cap(input, s);
    let (lanes, source) = match (binds(&own, today), today) {
        (Some(own), _) => (Some(own.lanes), own.source.clone()),
        (None, Limit::Unknown) => return DoorVerdict::Unknown { reason: "today's limit did not read".into() },
        (None, today) => {
            let lanes = today.json().as_u64();
            let beside = own.map_or_else(|why| why, |own| format!("B's own is {}: {}", own.lanes, own.source));
            (lanes, format!("today's limit {} ({beside})", lanes.map_or("none".to_owned(), |n| n.to_string())))
        }
    };
    let taken = input.taken;
    match (lanes, card) {
        (Some(lanes), _) if taken >= lanes as i64 => DoorVerdict::Refuse {
            effective: Some(lanes),
            reason: format!("door B refused at {source} (taken {taken} >= {lanes})"),
            no_lane: true,
        },
        // Law 5: a card's room is said in its tokens, never as a number of places.
        (_, Some(card)) if input.card_room.as_ref().is_some_and(CardRoom::is_open) => DoorVerdict::Admit { effective: None, reason: card },
        (lanes, card) => DoorVerdict::Admit {
            effective: lanes,
            reason: format!("door B admitted under {source} (taken {taken}){}", card.map_or(String::new(), |card| format!("; {card}"))),
        },
    }
}

/// Judge a single door admission under B's mode in the seat's pool. `today` is the seat's limit without B.
/// - `Off`: enforces `today` with zero shadow output.
/// - `Shadow`: enforces `today` (ZERO live refusal changes) and returns a comparison line with `ours` (what On would
///   answer), `measured` (account-alone without hand words), and `rival`.
/// - `On`: enforces B's verdict, `today` among its limits.
pub fn judge_door(input: &DoorInput<'_>, today: &Limit, s: &Settings) -> DoorOutcome {
    let mode = input.mode;
    let legacy = match today {
        Limit::Unknown => DoorVerdict::Unknown { reason: "today's limit did not read".into() },
        Limit::Uncapped => DoorVerdict::Admit { effective: None, reason: "today's limit is none".into() },
        Limit::Lanes(n) if input.taken >= *n as i64 => {
            DoorVerdict::Refuse { effective: Some(*n), reason: format!("legacy cap {n} full (taken {})", input.taken), no_lane: true }
        }
        Limit::Lanes(n) => DoorVerdict::Admit { effective: Some(*n), reason: format!("legacy cap {n} open (taken {})", input.taken) },
    };
    if mode == Mode::Off {
        return DoorOutcome {
            mode,
            enforced: legacy.clone(),
            door_b: legacy.clone(),
            measured: legacy.clone(),
            rival: legacy,
            shadow_line: None,
        };
    }
    let door_b = evaluate_door_b(input, today, s);
    let measured = evaluate_measured(input, s);
    let rival = evaluate_rival(input, s);
    let shadow_line = Some(format!(
        "door_b {} {}: ours={} | measured={} | rival={}",
        mode.as_str(),
        input.seat,
        verdict_tag(&door_b),
        verdict_tag(&measured),
        verdict_tag(&rival),
    ));
    let enforced = if mode == Mode::On { door_b.clone() } else { legacy };
    DoorOutcome { mode, enforced, door_b, measured, rival, shadow_line }
}

/// Law 2: order ready rows by priority (`P0 < P1 < P2 < P3`), oldest `ready_at` first, tie-break to fewest running.
pub fn order_ready_rows<'a>(rows: &'a [ReadyRow], running_by_owner: &BTreeMap<String, i64>) -> Vec<&'a ReadyRow> {
    let mut ordered: Vec<&'a ReadyRow> = rows.iter().collect();
    ordered.sort_by(|a, b| {
        let ra = running_by_owner.get(&a.owner).copied().unwrap_or(0);
        let rb = running_by_owner.get(&b.owner).copied().unwrap_or(0);
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.ready_at.total_cmp(&b.ready_at))
            .then_with(|| ra.cmp(&rb))
            .then_with(|| a.id.cmp(&b.id))
    });
    ordered
}

/// Law 2: pick the single next ready row to admit; empty queue moves nothing (`None`).
pub fn pick_next<'a>(rows: &'a [ReadyRow], running_by_owner: &BTreeMap<String, i64>) -> Option<&'a ReadyRow> {
    order_ready_rows(rows, running_by_owner).into_iter().next()
}

/// Law 3 atomic reservation at B's door over `fleetd_infra::spawnreserve::under_lock`.
pub fn reserve_at_door<'a>(
    state_root: &Path,
    req: &ReserveRequest<'_>,
    input_fn: impl FnOnce(i64) -> DoorInput<'a>,
    today: &Limit,
    s: &Settings,
) -> Result<ReserveOutcome, String> {
    let path = spawnreserve::path(state_root);
    spawnreserve::under_lock(&path, |takes| {
        // A slower caller can bring an older sample than a take already in the book. A future
        // stamp here is not evidence that the other launch died or its reservation expired.
        takes.retain(|_, t| t.at > req.now || t.holds(req.now, req.ttl));
        if !req.row.is_empty() {
            if let Some(existing) = takes.values().find(|t| t.id != req.take_id && t.holds_row(req.row)) {
                return ReserveOutcome::Refused {
                    why: format!("{} is already worked by {}", req.row, existing.owner_words()),
                };
            }
        }
        if takes.contains_key(req.take_id) {
            return ReserveOutcome::Lost { why: NO_LANE.to_owned() };
        }
        let own_held = takes
            .values()
            .filter(|t| t.belongs_to(None, Some(req.seat)))
            .count() as i64;
        let input = input_fn(own_held);
        let outcome = judge_door(&input, today, s);
        match &outcome.enforced {
            DoorVerdict::Admit { .. } => {
                let take = Take {
                    id: req.take_id.to_owned(),
                    at: req.now,
                    session: None,
                    seat: Some(req.seat.to_owned()),
                    root: None,
                    rows: if req.row.is_empty() { Vec::new() } else { vec![req.row.to_owned()] },
                    kind: Some("lane-fill".to_owned()),
                };
                takes.insert(take.id.clone(), take);
                ReserveOutcome::Admitted { take_id: req.take_id.to_owned() }
            }
            DoorVerdict::Refuse { no_lane: true, .. } => ReserveOutcome::Lost { why: NO_LANE.to_owned() },
            DoorVerdict::Refuse { reason, .. } | DoorVerdict::Unknown { reason } => {
                ReserveOutcome::Refused { why: reason.clone() }
            }
        }
    })
}

/// Immediately release a reservation when a start fails or finishes (Law 3; crash falls back to TTL).
pub fn release_reservation(state_root: &Path, take_id: &str) -> Result<bool, String> {
    let path = spawnreserve::path(state_root);
    spawnreserve::under_lock(&path, |takes| takes.remove(take_id).is_some())
}

/// Part 2 — Plan batched wakings across ready rows (Laws 2, 3, 5, 8, 10).
/// Emits AT MOST ONE [`WakeBatch`] per owner, ordering rows by priority + age + fewest running,
/// keeping any row marked lost in [`WakeState::lost`] eligible.
pub fn plan_wakes(
    rows: &[WakeRow],
    rooms: &BTreeMap<String, OwnerRoom>,
    running_by_owner: &BTreeMap<String, i64>,
    state: &WakeState,
) -> Vec<WakeBatch> {
    let mut ordered: Vec<&WakeRow> = rows.iter().collect();
    ordered.sort_by(|a, b| {
        let ra = running_by_owner.get(&a.owner).copied().unwrap_or(0);
        let rb = running_by_owner.get(&b.owner).copied().unwrap_or(0);
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.ready_at.total_cmp(&b.ready_at))
            .then_with(|| ra.cmp(&rb))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut by_owner: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut owner_order: Vec<String> = Vec::new();

    for row in ordered {
        let Some(room) = rooms.get(&row.owner) else { continue };
        if room.resting_or_draining {
            continue;
        }
        let has_room = match &room.card_room {
            Some(cr) => cr.is_open(),
            None => room.free_places > 0,
        };
        if !has_room {
            continue;
        }
        let wall = WallCheck {
            seat_project: room.project.as_deref(),
            row_project: row.project.as_deref(),
            homed_project: room.homed_project.as_deref(),
            seat_role: room.role.as_deref(),
            required_role: row.required_role.as_deref(),
            row_private: row.private,
            pool_trainable: room.pool_trainable,
        };
        if check_walls(&wall).is_err() {
            continue;
        }
        let key = (row.owner.clone(), row.id.clone());
        let is_lost = state.lost.contains(&key);
        if !is_lost && state.woken.get(&key).is_some_and(|r| r == &row.rev) {
            continue;
        }
        if !by_owner.contains_key(&row.owner) {
            owner_order.push(row.owner.clone());
        }
        by_owner.entry(row.owner.clone()).or_default().push(row.id.clone());
    }

    owner_order
        .into_iter()
        .filter_map(|owner| {
            let row_ids = by_owner.remove(&owner)?;
            if row_ids.is_empty() {
                return None;
            }
            let line = format!("@{owner} ready work ({} row(s)): {}", row_ids.len(), row_ids.join(", "));
            Some(WakeBatch { owner, rows: row_ids, line })
        })
        .collect()
}

/// Part 2 — Dispatch batched wakings under `mode`.
/// - `Mode::Off`: does nothing, calls `send` 0 times.
/// - `Mode::Shadow`: computes batched wakes + shadow lines, calls `send` **0 times**, mutates **0** waking receipts.
/// - `Mode::On`: calls `send` ONCE per owner with all eligible rows batched; records woken receipts only on `Ok(())`.
pub fn dispatch_wakes(
    mode: Mode,
    rows: &[WakeRow],
    rooms: &BTreeMap<String, OwnerRoom>,
    running_by_owner: &BTreeMap<String, i64>,
    state: &mut WakeState,
    mut send: impl FnMut(&WakeBatch) -> Result<(), String>,
) -> Result<WakeReport, String> {
    if mode == Mode::Off {
        return Ok(WakeReport::default());
    }
    let batches = plan_wakes(rows, rooms, running_by_owner, state);
    if mode == Mode::Shadow {
        let shadow_lines = batches
            .iter()
            .map(|b| format!("door_b shadow wake @{}: {}", b.owner, b.rows.join(", ")))
            .collect();
        return Ok(WakeReport { sent: Vec::new(), shadowed: batches, shadow_lines });
    }
    let revs: BTreeMap<(&str, &str), &str> = rows
        .iter()
        .map(|r| ((r.owner.as_str(), r.id.as_str()), r.rev.as_str()))
        .collect();
    let mut sent = Vec::new();
    for batch in batches {
        send(&batch)?;
        for row_id in &batch.rows {
            let key = (batch.owner.clone(), row_id.clone());
            state.lost.remove(&key);
            if let Some(rev) = revs.get(&(batch.owner.as_str(), row_id.as_str())) {
                state.woken.insert(key, (*rev).to_owned());
            }
        }
        sent.push(batch);
    }
    Ok(WakeReport { sent, shadowed: Vec::new(), shadow_lines: Vec::new() })
}

/// Composed board shadow summary (`board.rs`): evaluates B at the door + card `/engine` gates + shadow wake preview
/// without ever sending a real nudge or mutating any live state. Returns `None` when `capacity.door_b.mode` is `"off"`.
/// When `ceilings` is passed, overlays this pass's freshly-computed `effective_cap`, wordless `planner_would_give`,
/// parked-on-admitting status, and `effective_why` without waiting for the next `seat-facts.json` publication round.
#[allow(clippy::too_many_arguments)]
pub fn board_shadow_summary(
    root: &Path,
    inputs: &crate::capacity::Inputs,
    room: Option<&crate::reading::Room>,
    ceilings: Option<&BTreeMap<String, crate::ceilings::Ceiling>>,
    seat_taken: &BTreeMap<String, i64>,
    living_seats: Option<&BTreeSet<String>>,
    open_rows: Option<&[Value]>,
    now: f64,
    s: &Settings,
) -> Option<Value> {
    if !Mode::Shadow.anywhere(s) && !Mode::On.anywhere(s) {
        return None;
    }
    let specs = parse_card_gates(s);
    let mut card_rooms: BTreeMap<String, CardRoom> = BTreeMap::new();
    let mut card_lines: Vec<String> = Vec::new();
    for spec in &specs {
        let room = check_card_room(spec, &fetch_engine_http);
        card_lines.push(room.summary());
        card_rooms.insert(spec.family.clone(), room);
    }

    let disk_peaks = room.is_none().then(|| yesterday_peak_by_seat(root, now));
    let (stated_rows, _) = crate::stated::load_at(&crate::stated::path(root));
    let mut door_lines: Vec<String> = Vec::new();
    let mut owner_rooms: BTreeMap<String, OwnerRoom> = BTreeMap::new();
    let mut uncertain: Vec<String> = Vec::new();
    let mut register_error: Option<&str> = None;
    match &inputs.register {
        Ok(register) => {
            for (seat_name, seat) in register {
                if seat.gone.is_some() || room.is_some_and(|r| r.gone.contains(seat_name)) {
                    continue;
                }
                if let Some(living) = living_seats {
                    if !living.contains(seat_name) {
                        continue;
                    }
                }
                let mode = inputs.door_mode(seat_name);
                if mode == Mode::Off {
                    continue;
                }
                let Some(taken) = seat_taken.get(seat_name).copied() else {
                    door_lines.push(format!(
                        "door_b {} {seat_name}: ours=unknown(taken unread) | measured=unknown(taken unread) | rival=unknown(taken unread)",
                        mode.as_str(),
                    ));
                    continue;
                };
                let family = seat.family.as_deref().unwrap_or("");
                let today = inputs.limit_today(seat_name).map_or(Limit::Unknown, |cap| cap.limit);
                let prior_size = room
                    .and_then(|r| r.seat_helpers.get(seat_name))
                    .and_then(|pts| yesterday_peak_from_samples(pts, now))
                    .or_else(|| disk_peaks.as_ref().and_then(|m| m.get(seat_name).copied()));
                let wall_hits = seat_wall_hits_24h_in(&stated_rows, seat_name, room, now);
                let card_room = card_rooms.get(&family.to_ascii_lowercase()).cloned();
                let mut input = inputs.door_b_input_with_rival(seat_name, taken, prior_size, wall_hits, card_room.clone(), now);
                if let Some(c) = ceilings.and_then(|m| m.get(seat_name)) {
                    if !c.fallback && c.source.is_some() {
                        input.measured_plan = c.cap.and_then(|n| u64::try_from(n).ok());
                    } else if c.cap.is_none() {
                        input.measured_plan = None;
                    }
                    if let Some(w) = c.would.or(c.parked_would).and_then(|n| u64::try_from(n).ok()) {
                        input.measured_without_word = Some(w);
                    }
                    input.parked_on_admitting_pool = c.parked_on_admitting;
                    if let Some(why) = c.why.as_deref().filter(|w| !w.is_empty()) {
                        input.measured_why = Some(why);
                    }
                }
                if let Some(r) = room {
                    input.unsure = pool_reading_uncertain(r, family, seat.project.as_deref(), None, now, s);
                    if input.unsure.is_some() {
                        uncertain.push(seat_name.clone());
                    }
                }
                let outcome = judge_door(&input, &today, s);
                if let Some(line) = outcome.shadow_line {
                    door_lines.push(line);
                }
                let eff = match outcome.door_b {
                    DoorVerdict::Admit { effective, .. } | DoorVerdict::Refuse { effective, .. } => effective,
                    DoorVerdict::Unknown { .. } => None,
                };
                let Some(rec) = seat.record.as_ref() else { continue };
                let Ok(homed_project) = homed_project_for_seat(family, rec, s) else { continue };
                let pool_trainable = may_train(rec);
                owner_rooms.insert(
                    seat_name.clone(),
                    OwnerRoom {
                        seat: seat_name.clone(),
                        family: family.to_owned(),
                        project: seat.project.clone(),
                        homed_project,
                        role: seat.record.as_ref().and_then(|r| r["role"].as_str().map(str::to_owned)),
                        pool_trainable,
                        resting_or_draining: false,
                        free_places: eff.map(|cap| (cap as i64 - taken).max(0)).unwrap_or(0),
                        card_room,
                    },
                );
            }
        }
        Err(why) => {
            register_error = Some(why.as_str());
            door_lines.push(format!("door_b: register unread ({why})"));
        }
    }

    let private_projects = s.words("capacity.private_projects");
    let mut ready: Vec<ReadyRow> = Vec::new();
    let mut wake_rows: Vec<WakeRow> = Vec::new();
    if let Some(rows) = open_rows {
        for r in rows {
            let Some(id) = r.get("id").and_then(Value::as_str) else { continue };
            let Some(owner) = r.get("owner").and_then(Value::as_str).filter(|o| !o.is_empty()) else { continue };
            let prio = match r.get("priority").and_then(Value::as_str).unwrap_or("P2") {
                "P0" => 0,
                "P1" => 1,
                "P2" => 2,
                _ => 3,
            };
            let ts = r.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
            let project = r.get("project").and_then(Value::as_str).map(str::to_owned);
            let rev = r.get("rev").and_then(Value::as_str).unwrap_or("0").to_owned();
            let private = row_is_private(r, &private_projects);
            ready.push(ReadyRow {
                id: id.to_owned(),
                owner: owner.to_owned(),
                project: project.clone(),
                priority: prio,
                ready_at: ts,
                required_role: None,
                private,
            });
            wake_rows.push(WakeRow {
                id: id.to_owned(),
                rev,
                owner: owner.to_owned(),
                project,
                priority: prio,
                ready_at: ts,
                required_role: None,
                private,
            });
        }
    }
    let running = BTreeMap::new();
    let next_row = pick_next(&ready, &running).map(|r| r.id.clone());
    // Board preview ALWAYS runs dispatch_wakes in Mode::Shadow so it can NEVER send a real nudge.
    let mut preview_state = WakeState::default();
    if let Some(first_lost) = next_row.as_deref() {
        if let Some(row) = ready.iter().find(|r| r.id == first_lost) {
            preview_state.mark_lost(&row.owner, &row.id);
        }
    }
    let wake_preview = dispatch_wakes(Mode::Shadow, &wake_rows, &owner_rooms, &running, &mut preview_state, |_| Ok(()))
        .unwrap_or_default();

    let mut unread_words = bad_setting_words(s);
    if let Ok(register) = &inputs.register {
        let pools: BTreeSet<String> = register.values().map(|seat| pool_of(seat.family.as_deref().unwrap_or(""), seat.project.as_deref(), s)).collect();
        let named = mode_words(s).pools.into_keys().filter(|pool| !pools.contains(pool));
        unread_words.extend(named.map(|pool| format!("{MODE_KEY}: no seat spends a pool named {pool:?}")));
    }
    let soak_summary = summarize_shadow_ring(root)
        .ok()
        .flatten()
        .map(|sum| sum.to_json());
    Some(json!({
        "mode": s.text(MODE_KEY),
        "deciders": ["ours", "measured", "rival"],
        "next_row": next_row,
        "cards": card_lines,
        "door_lines": door_lines,
        "shadow_wakes": wake_preview.shadow_lines,
        "unread_words": unread_words,
        "register_error": register_error,
        "pool_unread": uncertain,
        "soak_summary": soak_summary,
    }))
}
