//! The instruments come in as values and traits ([`Instruments`]): the census a caller walked, a [`Panes`] host reader,
//! the [`ChatReads`] a chat-owning crate supplies (fleetd-chat depends on this crate, so the roster arrives through
//! the trait), a [`StatSource`] and the [`Boot`]. A fake of each is a test; the real ones are [`LivePanes`],
//! [`crate::census::walk`] and [`crate::lifecycle::RealStat`].

use crate::pytext::{self, clip, one_line, py_repr};
use crate::census::{Census, ProcFs, Row};
use crate::facts::{self, Bounds, Inputs, Loadout, RecordInput, Source};
use crate::host::{Pane, Settings};
use crate::lifecycle::{self, Liveness, PaneView, ProcessRow, ProcessView, ProgramInputs, StatSource};
use crate::recipe;
use crate::state::{self, Facts};
use crate::{Fact, SeatRecord};
// state.py `_age` (344), the seat readings' age word.
use fleetd_infra::shell::{self, ShellReadConfig};
use fleetd_infra::time::state_age as age;
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

type Rows = Map<String, Value>;
type Pair = (Fact, Option<String>);
/// Each pane host's list, read once per walk (None: the host this box detects).
type PaneLists = BTreeMap<Option<String>, Result<Vec<Pane>, String>>;
/// Per-walk pane tail memo keyed by `(host, handle, lines)`, recording whether the cached read was fresh.
type PaneTails = BTreeMap<(Option<String>, String, usize), (bool, Result<String, String>)>;
/// Per-walk `.state/beacons` directory index grouped by lowercased seat name.
pub type BeaconIndex = Result<BTreeMap<String, Vec<PathBuf>>, String>;

/// state.py `LOST_TAIL_LINES`: how many of a pane's last non-empty lines hold its CLI's live status.
const LOST_TAIL_LINES: usize = 12;
/// The proxy watch's words (state.py `UPSTREAM_DARK` / `UPSTREAM_CLEAR`).
pub const UPSTREAM_DARK: [&str; 15] = [
    "UPSTREAM-OVERLOADED", "QUOTA-402", "QUOTA-WALL", "AUTH-401", "AUTH-UNAVAILABLE", "RATE-LIMITED", "PROXY-COOLDOWN",
    "PROXY-LOCAL-403", "TIMEOUT-500", "UPSTREAM-4XX", "UPSTREAM-5XX", "EMPTY200", "MALFORMED200", "TURN-STARVED",
    "MODEL-UNAVAILABLE",
];
pub const UPSTREAM_CLEAR: [&str; 3] = ["HEALTHY", "TURN-DEGRADED", "FAMILY-MIXED"];

pub mod keys {
    pub const TURN_STALL_S: &str = "seats.turn_stall_s";
    /// Fixed post-launch waiter grace in seconds (formerly `seats.beaconless_grace_s`).
    pub const BEACONLESS_GRACE_DEFAULT_S: f64 = 180.0;
    pub const VENDOR_LIMIT_REGEX: &str = "seats.vendor_cli_limit_regex";
}

/// Built-in pane wall regexes keyed by harness (prior default of `seats.wall_regex_by_harness`).
pub const WALL_REGEX_BY_HARNESS: &[(&str, &str)] = &[
    ("claude-native", r"(?i)you(?:'|’)?ve hit your [\w-]+ limit\b"),
    ("claude-proxy", r"(?i)you(?:'|’)?ve hit your [\w-]+ limit\b"),
    ("vendor-cli", r"\bpaused since \d{2}:\d{2}:\d{2}Z: https?://\S+(?: is not 200)?"),
];

/// Look up the built-in pane wall regex for `harness`.
pub fn wall_regex_for_harness(harness: &str) -> Option<&'static str> {
    WALL_REGEX_BY_HARNESS.iter().rev().find(|(h, _)| *h == harness).map(|(_, pat)| *pat)
}

/// How recent a seat's own hook record must be to answer whether a turn is open (300 s).
pub const HOOK_RECENT_DEFAULT_S: f64 = 300.0;

/// Seconds a recent wait expiry keeps a seat reading Listening across a re-arm gap.
pub const REARM_LISTENING_DEFAULT_S: f64 = 60.0;
/// Seconds a hookless pane may show no new bytes before its frame is not a turn.
pub const FRAME_STALE_DEFAULT_S: f64 = 600.0;
/// Seconds a provisional turn start may sit without a tool call before reading Unknown.
const IDLE_OWING_DEFAULT_S: f64 = 600.0;
/// How recent a pane host's last output must be to read a hookless seat as mid-turn (seconds).
pub const PANE_BUSY_DEFAULT_S: f64 = 10.0;
/// Trailing pane lines read when inspecting a seat's screen.
pub const PANE_TAIL_LINES_DEFAULT: usize = 40;
/// Maximum bytes of a seat-bound transcript tail parsed by lifecycle readers (256 KiB).
pub const TRANSCRIPT_TAIL_BYTES_DEFAULT: u64 = 262_144;

/// Lines after an empty completion checked for the no-visible-output nudge before assistant text.
const DROP_LOOKAHEAD_LINES: usize = 8;
/// Grace window (seconds) during which a moved seat's carried wait rings on while its new client takes over.
const MOVE_WAITER_CARRY_S: f64 = 10.0;
/// Maximum age (seconds) of proxywatch's upstream record before its verdict is ignored as stale.
const UPSTREAM_FRESH_S: f64 = 2400.0;

// ---------------------------------------------------------------------------------------------
// The instruments.
// ---------------------------------------------------------------------------------------------

/// The chat-owned reads (fleetd-chat depends on this crate, so they arrive as a trait).
pub trait ChatReads {
    /// roster.py `roster_checked`: the rows, or why the roster did not read.
    fn roster(&self) -> Result<Rows, String>;
    /// roster.py `last_seen(seat, row, strict=True)`: the newest presence beat, else the row's own stamp; Err when a beat
    /// will not stat.
    fn last_seen(&self, seat: &str, row: &Rows) -> Result<Option<f64>, String>;
    /// owedindex.py `live_waiter(seat)`: the pid of a wait of this seat parked on THIS fleetd.
    fn parked_waiter(&self, _seat: &str) -> Option<i64> {
        None
    }
}

pub trait Panes {
    /// The host's pane rows: `host` is the record's `pane_host` (None: the host this box detects).
    fn panes(&self, host: Option<&str>) -> Result<Vec<Pane>, String>;
    /// The pane's last `lines` lines. `fresh` asks for the current text, never a held read; a read that is not fresh may
    /// be answered from a held screen only when that screen is provably the pane's current one ([`LivePanes`]).
    fn tail(&self, host: Option<&str>, handle: &str, lines: usize, fresh: bool) -> Result<String, String>;
}

/// This boot: its id (`/proc/sys/kernel/random/boot_id`) and its start (`/proc/stat` btime).
#[derive(Debug, Clone, PartialEq)]
pub struct Boot {
    pub id: Option<String>,
    pub epoch: Result<f64, String>,
}

impl Boot {
    /// Read both under `proc_root` (normally `/proc`). A btime that will not read is an error the facts carry.
    pub fn read(proc_root: &Path) -> Boot {
        #[cfg(target_os = "macos")]
        if proc_root == Path::new("/proc") {
            let id = fleetd_infra::proc::host_boot_id();
            let epoch = fleetd_infra::proc::host_boot_epoch()
                .ok_or_else(|| "sysctl kern.boottime would not read".to_owned());
            return Boot { id, epoch };
        }
        let id = fleetd_infra::fs::read_regular(&proc_root.join("sys/kernel/random/boot_id"))
            .ok()
            .map(|raw| String::from_utf8_lossy(&raw).trim().to_owned())
            .filter(|id| !id.is_empty())
            .map(|id| crate::waketick::of_this_start(id, proc_root));
        let epoch = match fleetd_infra::fs::read_regular(&proc_root.join("stat")) {
            Err(err) => Err(format!("/proc/stat would not read ({err})")),
            Ok(raw) => Ok(String::from_utf8_lossy(&raw)
                .lines()
                .find_map(|line| line.strip_prefix("btime ").and_then(|v| v.trim().parse::<f64>().ok()))
                .map_or(0.0, |epoch| crate::waketick::epoch_of_this_start(epoch, proc_root))),
        };
        Boot { id, epoch }
    }
}

/// Everything one walk reads, passed in.
pub struct Instruments<'a> {
    pub global_dir: &'a Path,
    pub settings: &'a dyn Settings,
    pub chat: &'a dyn ChatReads,
    /// The process census, or why it did not read (then every live seat's program is Unknown).
    pub census: Result<&'a Census, String>,
    pub panes: &'a dyn Panes,
    pub stat: &'a dyn StatSource,
    pub boot: &'a Boot,
    pub now: f64,
}

pub struct Gatherer<'a> {
    inst: Instruments<'a>,
    roster: Result<Rows, String>,
    claimed: BTreeSet<String>,
    live: LiveSets,
    beacons: RefCell<Option<BeaconIndex>>,
    cache: LiveCache,
}

impl<'a> Gatherer<'a> {
    /// Open a walk: the roster and the live sets are read here, once.
    pub fn new(inst: Instruments<'a>) -> Self {
        let roster = inst.chat.roster();
        let claimed = roster
            .as_ref()
            .map(|rows| rows.values().filter_map(|row| row.get("session").and_then(Value::as_str)).map(str::to_owned).collect())
            .unwrap_or_default();
        let bound = crate::wake::live_set::CARRY_DEFAULT_S;
        let live = LiveSets::read(inst.global_dir, inst.boot.id.as_deref(), inst.now, bound);
        Self {
            inst,
            roster,
            claimed,
            live,
            beacons: RefCell::new(None),
            cache: LiveCache::default(),
        }
    }

    /// The seat's facts, for [`Facts::classify`].
    pub fn facts(&self, seat: &str, record: &Result<Option<Value>, String>) -> Facts {
        let now = self.inst.now;
        let (raw, typed, record_error) = match record {
            Ok(Some(Value::Object(map))) => (Some(map.clone()), SeatRecord::from_bytes(&serde_json::to_vec(map).unwrap_or_default()).ok(), None),
            Ok(Some(_)) => (None, None, Some("its seat record is not a JSON object".to_owned())),
            Ok(None) => (None, None, None),
            Err(why) => (None, None, Some(why.clone())),
        };
        let record_error = record_error.or_else(|| (raw.is_some() && typed.is_none()).then(|| "its seat record does not decode".to_owned()));
        let input = match (&typed, &record_error) {
            (_, Some(why)) => RecordInput::Unread(why),
            (Some(rec), None) => RecordInput::Read(rec),
            (None, None) => RecordInput::Absent,
        };
        let row = self.row(seat);
        let loadout = Loadout { global_dir: self.inst.global_dir, freeze_dir: facts::FREEZE_RECORD_DIR, bounds: Bounds::default() };
        let row_session = row.and_then(|r| r.get("session")).and_then(Value::as_str);
        let reading = facts::read(&loadout, &Inputs { seat, record: input, row_session }, now);
        let mut f = reading.facts;
        let mut det = std::mem::take(&mut f.details);
        let set = |name: &str, slot: &mut Fact, (value, why): Pair, det: &mut BTreeMap<String, String>| {
            *slot = value;
            match why.filter(|w| !w.is_empty()) {
                Some(why) => {
                    det.insert(name.to_owned(), why);
                }
                None => {
                    det.remove(name);
                }
            }
        };
        let rec = raw.as_ref();
        set("retired", &mut f.retired, self.retired(seat, row, rec), &mut det);
        if !matches!(f.retired, Fact::Bool(true)) && !matches!(f.archived, Fact::Bool(true)) {
            if let Some(why) = &record_error {
                for (name, slot) in [("program", &mut f.program), ("turn", &mut f.turn), ("answered", &mut f.answered), ("listener", &mut f.listener), ("line", &mut f.line)] {
                    *slot = Fact::Unknown;
                    det.insert(name.to_owned(), format!("its seat record would not read: {why}"));
                }
            } else {
                self.live_facts(seat, rec, typed.as_ref(), row, &mut f, &mut det);
                // Same folder_gone check as SeatsDuty::read_saved (duty/observations.rs): a stopped local seat whose
                // worktree is gone is refused by every start, so the console's walk never calls it wakeable either.
                if f.program == Fact::word(state::NOT_RUNNING) && remote_node(rec).is_none() {
                    if let Some(why) = rec
                        .and_then(|r| r.get("worktree"))
                        .and_then(Value::as_str)
                        .filter(|w| !w.is_empty())
                        .and_then(|w| crate::duty::folder_gone(seat, Path::new(w)))
                    {
                        det.insert("folder".to_owned(), why);
                    }
                }
            }
        }
        set("expected", &mut f.expected, self.expected(seat, row), &mut det);
        for name in ["harness", "hooks"] {
            det.insert(name.to_owned(), "not read by the gatherer: no rule reads it".to_owned());
        }
        det.retain(|_, why| !why.is_empty());
        f.details = det;
        crate::facts::between_turns(rec, self.inst.boot.epoch.as_ref().ok().copied(), &mut f);
        crate::duty::elsewhere(&mut f, self.inst.settings.get(crate::duty::GUEST_SESSIONS_KEY).ok(), &[seat], self.inst.global_dir, now, || {
            self.inst.chat.last_seen(seat, row.unwrap_or(&Rows::new()))
        });
        f
    }

    fn row(&self, seat: &str) -> Option<&Rows> {
        let rows = self.roster.as_ref().ok()?;
        let keyed = rows.get(&seat_key(seat)).filter(|v| pytext::py_truthy(Some(v)));
        keyed.or_else(|| rows.get(seat)).and_then(Value::as_object)
    }

    /// The hook and line readers over this walk's instruments and cache.
    fn reads(&self) -> LiveReads<'_> {
        LiveReads { global_dir: self.inst.global_dir, proc_root: Path::new("/proc"), settings: self.inst.settings, panes: self.inst.panes, now: self.inst.now, cache: &self.cache, chat: Some(self.inst.chat) }
    }


    fn retired(&self, seat: &str, row: Option<&Rows>, record: Option<&Rows>) -> Pair {
        let path = self.inst.global_dir.join(".state").join("adopted-sweep-retired").join(format!("{}.json", seat_key(seat)));
        let doc = match facts::read_json(&path) {
            Source::Absent => return (Fact::Bool(false), None),
            Source::Unread(why) => return (Fact::Unknown, Some(why)),
            Source::Read(doc) => doc,
        };
        let events = doc.as_object().and_then(|d| d.get("events"));
        if !pytext::py_truthy(events) {
            return (Fact::Bool(false), None);
        }
        let Some(last) = events.and_then(Value::as_array).and_then(|e| e.last()).and_then(Value::as_object) else {
            return (Fact::Unknown, Some(format!("{} names events that are not a list of records", path.display())));
        };
        let stamp = last.get("retired_at");
        let when = match stamp.and_then(facts::num_or_bool) {
            Some(at) => format!("retired {}", pytext::epoch_ts(at)),
            None => format!("retired {}", pytext::py_str(stamp)),
        };
        let Some(row) = row else {
            let (ran, how) = self.ran_since(seat, record, stamp);
            return match ran {
                Fact::Unknown => (Fact::Unknown, Some(format!("{when}; no roster row, and whether it ran since does not read ({how})"))),
                Fact::Bool(true) => (Fact::Bool(false), Some(format!("{when}, but {how}: the record is history (no roster row: the roster is not restored)"))),
                _ => (Fact::Bool(true), Some(when)),
            };
        };
        if py_eq(last.get("incarnation"), row.get("incarnation")) && py_eq(last.get("session"), row.get("session")) {
            return (Fact::Bool(true), Some(format!("{when}; roster and incarnation preserved")));
        }
        (Fact::Bool(false), Some(format!("{when}, but the seat has run since (incarnation or session moved on): the record is history")))
    }

    /// state.py `_ran_since` (1897-1917).
    fn ran_since(&self, seat: &str, record: Option<&Rows>, stamp: Option<&Value>) -> (Fact, String) {
        let Some(stamp) = stamp.filter(|v| !v.is_boolean()).and_then(facts::num) else {
            return (Fact::Bool(false), "its retirement is not dated".to_owned());
        };
        let seen = record.and_then(|r| r.get("session_seen")).and_then(Value::as_object).and_then(|s| s.get("at")).and_then(facts::num_or_bool);
        if let Some(seen) = seen.filter(|at| *at > stamp) {
            return (Fact::Bool(true), format!("its live process was read {}", pytext::epoch_ts(seen)));
        }
        if let Some(started) = started_epoch(record).filter(|at| *at > stamp) {
            let ts = record.and_then(|r| r.get("ts"));
            let at = if pytext::py_truthy(ts) { pytext::py_str(ts) } else { pytext::epoch_ts(started) };
            return (Fact::Bool(true), format!("it was started ({}) {at}", pytext::py_str(record.and_then(|r| r.get("started_by")))));
        }
        if let Some(at) = self.live.seen.get(seat).filter(|at| **at > stamp) {
            return (Fact::Bool(true), format!("a live set read it live {}", pytext::epoch_ts(*at)));
        }
        if self.live.seen_unread {
            return (Fact::Unknown, "a live set does not read".to_owned());
        }
        (Fact::Bool(false), "nothing records a run since".to_owned())
    }


    fn expected(&self, seat: &str, row: Option<&Rows>) -> Pair {
        let named = "this boot or the last pre-boot live set names it";
        if self.live.sets.iter().any(|set| set.contains(seat)) {
            return (Fact::Bool(true), Some(named.to_owned()));
        }
        let mut unread = self.live.sets_unread;
        let mut seen = None;
        if let Some(row) = row {
            match self.inst.chat.last_seen(seat, row) {
                Ok(at) => seen = at,
                Err(_) => unread = true,
            }
        }
        if let Some(at) = seen {
            match &self.inst.boot.epoch {
                Ok(boot) if at >= *boot => return (Fact::Bool(true), Some(named.to_owned())),
                Ok(_) => {}
                Err(why) => return (Fact::Unknown, Some(format!("this boot's start did not read: {why}"))),
            }
        }
        if unread {
            (Fact::Unknown, Some("no live-set or presence evidence could be read".to_owned()))
        } else if let Some(why) = self.live.stale.get(seat) {
            (Fact::Bool(false), Some(why.clone()))
        } else {
            (Fact::Bool(false), Some("no live set or presence beat names it".to_owned()))
        }
    }


    fn live_facts(&self, seat: &str, rec: Option<&Rows>, typed: Option<&SeatRecord>, row: Option<&Rows>, f: &mut Facts, det: &mut BTreeMap<String, String>) {
        let now = self.inst.now;
        let empty = SeatRecord::default();
        let record = typed.unwrap_or(&empty);
        let census = self.local_census(rec);
        let mine: Vec<&Row> = census.as_ref().map(|c| rows_of(c, seat)).unwrap_or_default();
        let (pane, pane_error) = self.pane(seat, rec, record, &census, &mine);
        let session = census.as_ref().ok().and_then(|_| session_of(seat, rec, row, self.roster.as_ref().ok(), &mine));
        let program = self.program(seat, rec, record, &census, &mine, pane.as_ref(), pane_error.as_deref(), session.as_deref());
        put(det, "program", &mut f.program, program);
        let (turn, why) = self.reads().turn(rec, pane.as_ref(), session.as_deref(), turn_alive(self.inst.stat, rec, &f.program));
        let stopped = (is_word(&f.program, state::RUNNING) && remote_node(rec).is_none())
            .then(|| rec.and_then(|r| crate::handstop::said(self.inst.global_dir, r, now)))
            .flatten();
        if let Some(text) = stopped.or_else(|| self.interrupted(rec, pane.as_ref(), &turn, why.as_deref().unwrap_or(""))) {
            det.insert("interrupted".to_owned(), text);
        }
        put(det, "turn", &mut f.turn, (turn, why));
        // silentdrop.py `scan` (201) over this seat's own transcript tail: `DROP_LOOKAHEAD_LINES` lines after an
        // empty completion may carry the no-visible-output nudge before assistant text answers for it.
        if let Some(found) = self.silent_drop(rec.and_then(|r| r.get("config_home")).and_then(Value::as_str), session.as_deref()) {
            det.insert("drop".to_owned(), found);
        }
        put(det, "answered", &mut f.answered, self.reads().answered(session.as_deref()));
        put(det, "listener", &mut f.listener, self.listener(seat, rec, typed, &census));
        if is_word(&f.listener, state::LISTENER_NONE) && is_word(&f.program, state::RUNNING) && is_word(&f.turn, state::TURN_BETWEEN) {
            if let Some(text) = self.beaconless(seat, rec, now) {
                det.insert("beaconless".to_owned(), text);
            }
        }
        put(det, "line", &mut f.line, self.reads().line(seat, rec, pane.as_ref(), session.as_deref()));
    }


    pub fn pane_of(&self, seat: &str, rec: Option<&Rows>) -> (Option<Pane>, Option<String>) {
        let typed = rec.and_then(|map| SeatRecord::from_bytes(&serde_json::to_vec(map).unwrap_or_default()).ok()).unwrap_or_default();
        let census = self.local_census(rec);
        let mine: Vec<&Row> = census.as_ref().map(|c| rows_of(c, seat)).unwrap_or_default();
        self.pane(seat, rec, &typed, &census, &mine)
    }

    /// The census this box can judge the seat by: a seat on another node is not read here (hub absence proves nothing
    /// about that node), and a census that did not read says why.
    fn local_census(&self, rec: Option<&Rows>) -> Result<&'a Census, String> {
        match (&self.inst.census, remote_node(rec)) {
            (_, Some(node)) => Err(format!("node {node}: the node census is not read here; hub absence proves nothing about this node")),
            (Ok(census), None) => Ok(*census),
            (Err(why), None) => Err(why.clone()),
        }
    }

    fn pane_list(&self, host: Option<&str>) -> Result<Vec<Pane>, String> {
        self.cache.pane_list(host, || self.inst.panes.panes(host))
    }

    fn pane(&self, seat: &str, rec: Option<&Rows>, record: &SeatRecord, census: &Result<&Census, String>, mine: &[&Row]) -> (Option<Pane>, Option<String>) {
        let name = rec.and_then(|r| r.get("pane_host")).and_then(Value::as_str);
        bind_pane(self.inst.global_dir, seat, rec, record, || self.pane_list(name), census.is_ok(), mine, self.inst.settings)
    }


    #[allow(clippy::too_many_arguments)]
    fn program(&self, seat: &str, rec: Option<&Rows>, record: &SeatRecord, census: &Result<&Census, String>, mine: &[&Row], pane: Option<&Pane>, pane_error: Option<&str>, session: Option<&str>) -> Pair {
        // A hookless seat's pane keeps its spinner after the process is gone. The recorded
        // process (pid and start time) decides before the pane is allowed to.
        if let Some(answer) = self.hookless_process(rec, mine) {
            return self.never_gone_unproven(seat, census, answer);
        }
        let census = match census {
            Ok(census) => *census,
            Err(why) => return (Fact::Unknown, Some(why.clone())),
        };
        let processes = process_view(census, seat, mine);
        let everyone: Vec<ProcessRow> = census.rows.iter().map(process_row).collect();
        let driver = rec
            .and_then(|r| r.get("driver_state"))
            .filter(|v| pytext::py_truthy(Some(v)))
            .map(|_| match driver_read(rec) {
                (Some(_), _) => Ok(()),
                (None, why) => Err(why.unwrap_or_default()),
            });
        let pane_view = PaneView {
            live: pane.is_some_and(|p| (p.alive || p.orphaned) && (!hookless_seat(rec) || p.agent.as_deref().is_some_and(|a| !a.trim().is_empty()))),
            handle: pane.map(|p| p.handle.clone()),
            error: pane_error.map(str::to_owned),
        };
        let verdict = lifecycle::program(&ProgramInputs {
            seat,
            record,
            processes: &processes,
            everyone: &everyone,
            session,
            pane: &pane_view,
            source: self.inst.stat,
            driver,
            claimed: self.roster.as_ref().ok().map(|_| &self.claimed),
            vendor_names: rec.map(crate::census::vendor_names).unwrap_or_default(),
        });
        let answer = match verdict {
            Liveness::Running { why } => (Fact::word(state::RUNNING), Some(why)),
            Liveness::NotRunning { why } => (Fact::word(state::NOT_RUNNING), Some(why)),
            Liveness::Unknown { why } => (Fact::Unknown, Some(why)),
        };
        self.never_gone_unproven(seat, &Ok(census), answer)
    }

    /// A seat whose process set the census could not prove ([`Census::names_unproven`]) is UNKNOWN where it would read gone.
    fn never_gone_unproven(&self, seat: &str, census: &Result<&Census, String>, answer: Pair) -> Pair {
        match census.as_ref().ok().and_then(|c| c.names_unproven.get(seat)) {
            Some(why) if is_word(&answer.0, state::NOT_RUNNING) => (Fact::Unknown, Some(why.clone())),
            _ => answer,
        }
    }

    /// silentdrop.py `scan` (192-215) and `finding` (121) over this seat's own transcript tail: the newest empty completion — an assistant `end_turn` row with no tool_use, text or thinking block that still spent `usage.output_tokens` (silentdrop.py `is_drop`, 19) — that a `no visible output` nudge follows within `DROP_LOOKAHEAD_LINES` lines and before any assistant text answers for it (silentdrop.py `followed_by_nudge`, 40).
    fn silent_drop(&self, config_home: Option<&str>, session: Option<&str>) -> Option<String> {
        let home = config_home.filter(|h| !h.is_empty())?;
        let session = session.filter(|s| !s.is_empty())?;
        let path = newest_transcript(home, session)?;
        let limit = TRANSCRIPT_TAIL_BYTES_DEFAULT;
        let lines = tail_lines(&path, limit)?;
        let lookahead = DROP_LOOKAHEAD_LINES;
        let ts = silent_drop_finding(&lines, lookahead)?;
        Some(format!(
            "an empty completion at {ts} was followed by the no-visible-output nudge within {lookahead} lines"
        ))
    }

    /// The recorded process of a hookless seat, before any pane frame is believed.
    ///
    /// `None` — the pid is alive and its start time is the one recorded, or no pid is recorded and the
    /// census holds no main process of the seat's own, so the ordinary rule judges. No recorded pid, or a stale one
    /// (gone, or another process now), with the seat's own main process in the census is Running on that row: the
    /// record did not follow a relaunch, as [`turn_alive`] reads it. Anything else is the answer: gone, a different
    /// process, or a stat that would not read.
    fn hookless_process(&self, rec: Option<&Rows>, mine: &[&Row]) -> Option<Pair> {
        // A node seat's pid lives on its node; this box's /proc proves nothing about it.
        if !hookless_seat(rec) || remote_node(rec).is_some() {
            return None;
        }
        let rec = rec?;
        let pid = rec.get("session_pid").filter(|v| !v.is_boolean()).and_then(Value::as_i64).filter(|p| *p > 0);
        let own = |record_says: String| mine.iter().find(|row| !row.child && !row.headless).map(|row| (
            Fact::word(state::RUNNING),
            Some(format!("{record_says}, and the census holds this seat's own main process (pid {})", row.pid)),
        ));
        let Some(pid) = pid else {
            if let Some(running) = own("no session_pid is recorded".to_owned()) {
                return Some(running);
            }
            // Else the ordinary rule judges (its own window in the census, a session holder, the vendor proof), and its
            // pane counts only when the host names an agent running in it (`program`), never its frame alone.
            return None;
        };
        let ident = rec.get("session_pid_identity").and_then(Value::as_str).unwrap_or("");
        match self.inst.stat.stat(pid) {
            lifecycle::StatRead::Gone => own(format!("its recorded process {pid} is gone")).or_else(|| Some((
                Fact::word(state::NOT_RUNNING),
                Some(format!("its recorded process {pid} is gone")),
            ))),
            lifecycle::StatRead::Unread => Some((
                Fact::Unknown,
                Some(format!("its recorded process {pid}'s stat would not read, which proves nothing about it")),
            )),
            lifecycle::StatRead::Read(_) if ident.is_empty() => Some((
                Fact::Unknown,
                Some(format!("its recorded process {pid} is alive but its record names no start time, so the pid alone proves nothing")),
            )),
            lifecycle::StatRead::Read(birth) => {
                let got = lifecycle::proc_identity(birth.starttime);
                if ident == got {
                    None
                } else {
                    let why = format!("its recorded process {pid} is {got}, not {ident}, so this pid is a different process");
                    own(why.clone()).or(Some((Fact::word(state::NOT_RUNNING), Some(why))))
                }
            }
        }
    }

    /// state.py `Seats.interrupted` (1186): the interrupt banner over the composer on a FRESH tail, else None.
    fn interrupted(&self, rec: Option<&Rows>, pane: Option<&Pane>, turn: &Fact, why: &str) -> Option<String> {
        let rec = rec?;
        let pane = pane?;
        if remote_node(Some(rec)).is_some() {
            return None;
        }
        let harness = rec.get("harness").and_then(Value::as_str).filter(|h| !h.is_empty())?;
        let patterns = match self.inst.settings.words(state::INTERRUPTED_KEY) {
            Ok(words) => words,
            Err(_) => state::INTERRUPTED_DEFAULT_PATTERNS.iter().map(|p| (*p).to_owned()).collect(),
        };
        let within = match self.inst.settings.count(state::INTERRUPTED_WITHIN_KEY) {
            Ok(n) => n as usize,
            Err(_) => state::INTERRUPTED_DEFAULT_WITHIN,
        };
        if !state::interrupted_needs_tail(harness, turn, &patterns, within) {
            return None;
        }
        let lines = PANE_TAIL_LINES_DEFAULT;
        let tail = self.reads().pane_tail(rec.get("pane_host").and_then(Value::as_str), &pane.handle, lines, true).ok()?;
        state::interrupted_detail(harness, turn, why, Some(&tail), &patterns, within)
    }


    fn listener(&self, seat: &str, rec: Option<&Rows>, typed: Option<&SeatRecord>, census: &Result<&Census, String>) -> Pair {
        if remote_node(rec).is_some() {
            return (Fact::Unknown, Some("the node's waiter liveness is not measured here".to_owned()));
        }
        let census = match census {
            Ok(c) => *c,
            Err(why) => return (Fact::Unknown, Some(why.clone())),
        };
        let waits = census.waiters.get(seat).filter(|w| !w.is_empty());
        if let Some(waits) = waits {
            if census.by_seat.get(seat).is_some_and(|b| !b.is_empty()) {
                return (Fact::word(state::LISTENER_ARMED), Some(format!("a waiter of this seat is running (pid {})", waits[0])));
            }
        }
        if let Some(parked) = self.inst.chat.parked_waiter(seat) {
            // Moved seat waits carry over in place for MOVE_WAITER_CARRY_S while the new client takes over.
            let grace = MOVE_WAITER_CARRY_S;
            return (
                Fact::word(state::LISTENER_ARMED),
                Some(format!(
                    "a wait of this seat is parked on this fleetd (pid {parked}), carried in place for {grace} s"
                )),
            );
        }
        let bound = REARM_LISTENING_DEFAULT_S;
        match self.rearm_gap_cached(seat, bound) {
            Err(why) => return (Fact::Unknown, Some(format!("the beacon registry could not be listed, so no absence is claimed: {why}"))),
            Ok(Some(gap)) => return (Fact::word(state::LISTENER_ARMED), Some(format!("re-arms within {} s (its last wait ended {} s ago)", bound as i64, gap as i64))),
            Ok(None) => {}
        }
        if rec.and_then(|r| r.get("driver_state")).is_some_and(|v| pytext::py_truthy(Some(v))) {
            let (exited, why) = facts::coordinator(typed);
            match exited {
                Fact::Unknown => return (Fact::Unknown, why),
                Fact::Bool(false) => return (Fact::word(state::LISTENER_ARMED), Some("its coordinator takes the next row from its queue".to_owned())),
                _ => {}
            }
        }
        if let Some((pid, why)) = census.waiters_unproven.get(seat).and_then(|w| w.first()) {
            return (Fact::Unknown, Some(format!("a waiter of this seat (pid {pid}) could not be proven to wake it: {why}")));
        }
        let none = if waits.is_some() { "a waiter carries this seat's name, and no program of this seat is there for it to wake" } else { "no live waiter of this seat" };
        (Fact::word(state::LISTENER_NONE), Some(none.to_owned()))
    }

    /// state.py `_beaconless` (1308).
    fn beaconless(&self, seat: &str, rec: Option<&Rows>, now: f64) -> Option<String> {
        let grace = keys::BEACONLESS_GRACE_DEFAULT_S;
        let started = started_epoch(rec)?;
        if now - started < grace {
            return None;
        }
        Some(format!(
            "BROKEN: no live waiter {} s after its launch (grace {} s), so a DM wakes nothing. Type its first turn into its pane: fleet seat type {seat} --text \"<spawn first turn>\"",
            (now - started) as i64,
            grace as i64
        ))
    }

    fn rearm_gap_cached(&self, seat: &str, bound: f64) -> Result<Option<f64>, String> {
        if bound <= 0.0 {
            return Ok(None);
        }
        if self.beacons.borrow().is_none() {
            let dir = self.inst.global_dir.join(".state").join("beacons");
            *self.beacons.borrow_mut() = Some(index_beacons(&dir));
        }
        rearm_gap(self.beacons.borrow().as_ref().expect("beacons initialized"), seat, self.inst.now, bound)
    }
}

/// The pane lists, the pane tails, the proxy watch and the stated-usage ledger, each read once a walk: the cache under
/// [`LiveReads`], which the walk ([`Gatherer`]) and duty 2's facts pass each hold.
#[derive(Default)]
pub struct LiveCache {
    pane_lists: RefCell<PaneLists>,
    pane_tails: RefCell<PaneTails>,
    watched: RefCell<Option<Watched>>,
    stated: RefCell<Option<Vec<Stated>>>,
}

impl LiveCache {
    /// Host `host`'s pane list, read by `read` once a walk.
    pub fn pane_list(&self, host: Option<&str>, read: impl FnOnce() -> Result<Vec<Pane>, String>) -> Result<Vec<Pane>, String> {
        let key = host.map(str::to_owned);
        if let Some(got) = self.pane_lists.borrow().get(&key) {
            return got.clone();
        }
        let got = read();
        self.pane_lists.borrow_mut().insert(key, got.clone());
        got
    }
}

/// What [`LiveReads::jammed`] found: an arrest (a lost agent, a held subagent, one open tool call), or the spinner-stall
/// clock's stall, which the seat's other working signals overrule (crate::working::pane_in_flight).
enum Jam {
    Arrested(String),
    Stalled(String),
}

/// A quiet pane's busy spinner row and the spinner-stall clock over its screen ([`LiveReads::quiet_spinner`]).
struct QuietSpinner {
    row: String,
    /// Seconds the screen, timers included, has held, and the instant it last changed.
    still: f64,
    since: f64,
    /// The screen changed since the clock's last read of this pane.
    moved: bool,
}

pub struct LiveReads<'a> {
    pub global_dir: &'a Path,
    /// The process table a Devin turn's open tool call is read from (`/proc`; a test's fake tree).
    pub proc_root: &'a Path,
    pub settings: &'a dyn Settings,
    pub panes: &'a dyn Panes,
    pub now: f64,
    pub cache: &'a LiveCache,
    /// The seat's chat presence beat, asked when a pane-read seat's pane reads stalled (crate::working::pane_in_flight).
    pub chat: Option<&'a dyn ChatReads>,
}

impl LiveReads<'_> {

    /// state.py `_turn`: a driver seat's (a vendor CLI's), a node seat's or a record-less seat's turn is its coordinator's
    /// row or its pane's output, else, as every other seat's, its own hook record's word. `pane` is the record's pane as its
    /// host lists it; `alive` is [`harness_live`] (`None`: no process recorded, or its stat did not read). The walk
    /// ([`Gatherer`]) and duty 2's facts pass read this one port, so a vendor seat's turn is never left unread by one of them.
    pub fn turn(&self, rec: Option<&Rows>, pane: Option<&Pane>, session: Option<&str>, alive: Option<bool>) -> Pair {
        let harness = rec.and_then(|r| r.get("harness")).and_then(Value::as_str);
        if harness.is_some_and(|h| recipe::turn_source(h) == recipe::TURN_DRIVER) || rec.is_none() || remote_node(rec).is_some() {
            let driver = rec
                .and_then(|r| r.get("driver_state"))
                .filter(|v| pytext::py_truthy(Some(v)))
                .map(|_| driver_read(rec).0.unwrap_or_default());
            // A node seat's process lives on its node. This box's stat saying the pid is gone is not that fact.
            if let Some(node) = remote_node(rec) {
                if alive == Some(false) {
                    return (Fact::Unknown, Some(format!(
                        "node {node}: this box's stat of its recorded process proves nothing about that node"
                    )));
                }
            }
            if alive == Some(false) {
                return (Fact::word(state::TURN_BETWEEN), Some(format!(
                    "its recorded process {} is gone, so a dispatched row is not a turn in flight",
                    pytext::py_str(rec.and_then(|r| r.get("session_pid")))
                )));
            }
            let dispatched = driver.as_ref().is_some_and(|d| pytext::py_truthy(d.get("dispatch")));
            let quiet = pane.and_then(|p| p.last_output_s);
            let busy = PANE_BUSY_DEFAULT_S;
            if !dispatched {
                if let Some(why) = self.folder_gone_on_pane(rec, pane) {
                    return (Fact::word(state::TURN_ERRORED), Some(why));
                }
            }
            // A pane at its CLI's empty prompt (crate::cliprompt, seats.vendor_cli_idle_marker) is between turns, whatever
            // bytes it still writes. A held row is still a turn.
            let idle = (!dispatched).then(|| self.idle_prompt(rec, pane)).flatten();
            let moving = dispatched || (idle.is_none() && quiet.is_some_and(|q| q < busy));
            // A quiet pane still showing its CLI's busy spinner is a turn on screen whose host stamp says nothing: the
            // spinner-stall clock reads its screen instead (module doc).
            let spinner = (!moving && idle.is_none()).then(|| self.quiet_spinner(rec, pane)).flatten();
            // A quiet pane showing its CLI's own question (crate::cliprompt) is a turn that is not moving, named, never
            // Unknown.
            if let Some(blocked) = (!moving).then(|| self.blocked_at(rec, pane)).flatten() {
                return (Fact::word(state::TURN_JAMMED), Some(blocked));
            }
            match self.jammed(rec, pane, moving, spinner.as_ref()) {
                Some(Jam::Arrested(jam)) => return (Fact::word(state::TURN_JAMMED), Some(jam)),
                // A pane that only redraws is no stall while the seat's other signals say it works (crate::working).
                Some(Jam::Stalled(jam)) => match self.pane_working(rec, pane, true) {
                    Some(working) => return (Fact::word(state::TURN_MID), Some(format!("{jam}, but {working}"))),
                    None => return (Fact::word(state::TURN_JAMMED), Some(jam)),
                },
                None => {}
            }
            if let (false, None, Some(r), Some(p)) = (moving, &spinner, rec, pane) {
                if remote_node(rec).is_none() && (quiet.is_some() || driver.is_some()) {
                    clear_pane_progress(self.global_dir, r.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&p.handle));
                }
            }
            if dispatched {
                let row = driver.as_ref().and_then(|d| d.get("row"));
                let named = if pytext::py_truthy(row) { pytext::py_str(row) } else { "unnamed".to_owned() };
                return (Fact::word(state::TURN_MID), Some(format!("its coordinator holds a row in flight: {named}")));
            }
            if let Some(idle) = idle {
                return (Fact::word(state::TURN_BETWEEN), Some(idle));
            }
            // A spinner whose shown timer advanced since the last read is a live frame, whatever the host's stamp says.
            if let Some(s) = spinner.as_ref().filter(|s| s.moved) {
                return (Fact::word(state::TURN_MID), Some(format!(
                    "its busy spinner moved since its last read: {}",
                    py_repr(&s.row)
                )));
            }
            if let Some(q) = quiet {
                let mut quiet = format!("its pane has been quiet for {}", age(q));
                if hookless_seat(rec) && alive == Some(true) {
                    let stale = FRAME_STALE_DEFAULT_S;
                    // A full-screen CLI that waits for a person writes nothing either: an old frame is no proof of a turn
                    // where the screen itself says none is under way.
                    if q >= stale && !self.no_turn_on_screen(rec, pane) {
                        // A live tool call or a fresh model call is a turn whatever the frame's age: a long build draws nothing.
                        if let Some(working) = self.pane_working(rec, pane, false) {
                            return (Fact::word(state::TURN_MID), Some(format!("{quiet}, but {working}")));
                        }
                        return (Fact::Unknown, Some(format!(
                            "its pane has shown nothing new for {} (seats.frame_stale_s {})",
                            age(q),
                            stale as i64
                        )));
                    }
                    if q >= stale {
                        quiet.push_str(", and its screen shows its CLI's input box with no turn under way");
                    }
                }
                if moving {
                    return (Fact::word(state::TURN_MID), Some(format!("its pane wrote output {} ago", age(q))));
                }
                // A quiet pane over a live tool call or a fresh model call is a turn (crate::working).
                if let Some(working) = self.pane_working(rec, pane, false) {
                    return (Fact::word(state::TURN_MID), Some(format!("{quiet}, but {working}")));
                }
                if let Some(s) = &spinner {
                    return (Fact::word(state::TURN_MID), Some(format!("{quiet}, but its screen shows its busy spinner {}", py_repr(&s.row))));
                }
                return (Fact::word(state::TURN_BETWEEN), Some(quiet));
            }
            if driver.is_some() {
                return (Fact::word(state::TURN_BETWEEN), Some("its coordinator holds no row".to_owned()));
            }
        }
        self.hooks_turn(rec, session, alive)
    }

    fn hooks_turn(&self, rec: Option<&Rows>, session: Option<&str>, alive: Option<bool>) -> Pair {
        let (word, why) = match self.hook_turn(session, rec) {
            Ok(read) => read,
            Err(why) => return (Fact::Unknown, Some(why)),
        };
        match word {
            Some("BUSY") if alive == Some(false) => (Fact::word(state::TURN_BETWEEN), Some(format!(
                "hooks: {why}, but its recorded process {} is gone, so that turn never closed",
                pytext::py_str(rec.and_then(|r| r.get("session_pid")))
            ))),
            Some("BUSY") => (Fact::word(state::TURN_MID), Some(format!("hooks: {why}"))),
            Some("ERRORED") => (Fact::word(state::TURN_ERRORED), Some(why)),
            Some("IDLE") => (Fact::word(state::TURN_BETWEEN), Some(format!("hooks: {why}"))),
            // Its hooks dated the turn's end, but work of its session is still in flight (crate::working): a turn, for every closer.
            Some(w) if w == crate::working::WORKING => (Fact::word(state::TURN_MID), Some(why)),
            Some(w) if w == state::TURN_JAMMED => (Fact::word(state::TURN_JAMMED), Some(why)),
            _ => (Fact::Unknown, Some(format!("no turn instrument answered (hooks: {why})"))),
        }
    }

    /// state.py `_jammed` (1217): the lost-agent line, then a Devin turn held by one foreground subagent, then, while the pane is outputting (`moving`), nothing new on it for `seats.turn_stall_s` (the spinner-stall clock, module doc).
    fn jammed(&self, rec: Option<&Rows>, pane: Option<&Pane>, moving: bool, spinner: Option<&QuietSpinner>) -> Option<Jam> {
        let rec = rec?;
        let family = recipe::program_row(rec);
        let lost = (rec.get("harness").and_then(Value::as_str) == Some(recipe::VENDOR_CLI)).then(|| family.and_then(|f| f.lost_regex)).flatten();
        let devin = family.is_some_and(|f| f.name == "devin");
        let pane = pane?;
        if remote_node(Some(rec)).is_some() || !(lost.is_some() || moving || devin || spinner.is_some()) {
            return None;
        }
        let lines = PANE_TAIL_LINES_DEFAULT;
        let tail = self.pane_tail(rec.get("pane_host").and_then(Value::as_str), &pane.handle, lines, false).ok()?;
        if tail.trim().is_empty() {
            return None;
        }
        let seat = rec.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&pane.handle);
        if let Some(lost) = lost {
            let kept: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
            let live = kept[kept.len().saturating_sub(LOST_TAIL_LINES)..].join("\n");
            if let Some(hit) = fleetd_infra::regex::python(lost).ok().and_then(|rx| rx.find(&live).map(|m| m.as_str().to_owned())) {
                // Even a quiet lost pane needs one incident key per stall.
                pane_progress(self.global_dir, seat, &pane.handle, &tail, self.now);
                return Some(Jam::Arrested(format!(
                    "its pane shows {}: its CLI's agent is gone and no turn ends by itself; `{}` restarts it",
                    py_repr(&clip(&hit, 200)),
                    crate::relaunchstop::at_once(seat, crate::relaunchstop::exit_text(rec, self.settings).as_deref())
                )));
            }
        }
        let bar = self.settings.number(keys::TURN_STALL_S).ok()?;
        if bar > 0.0 && devin {
            if let Some((held, said)) = held_subagent(&tail) {
                if held as f64 >= bar {
                    // The incident key is this held turn, not the timer under it: progress_text drops the elapsed span.
                    let text = progress_text(&said);
                    pane_progress(self.global_dir, seat, &pane.handle, if text.is_empty() { "foreground-subagent" } else { &text }, self.now);
                    return Some(Jam::Arrested(format!(
                        "one foreground subagent has held its turn for {} (its pane reads {}). Background it so its work survives: fleet seat key {seat} ctrl+b",
                        age(held as f64),
                        py_repr(&clip(&said, 200))
                    )));
                }
            }
        }
        if !moving {
            let s = spinner?;
            return (bar > 0.0 && s.still >= bar).then(|| Jam::Stalled(format!(
                "its pane has shown the same busy spinner for {} (since {}), its timer frozen: {} (seats.turn_stall_s {})",
                age(s.still),
                epoch_iso(s.since),
                py_repr(&s.row),
                bar as i64
            )));
        }
        if bar > 0.0 && devin {
            if let Some((pid, held, head)) = open_tool(self.proc_root, pane.leader, self.now, bar) {
                // The incident key is this call, not the suite output streaming under it.
                pane_progress(self.global_dir, seat, &pane.handle, &format!("open-tool {pid} {head}"), self.now);
                return Some(Jam::Arrested(format!(
                    "one open tool call for {} (pid {pid}: {head}). Esc cancels the Devin agent and leaves this call running (Devin CLI: Esc interrupts the turn; a long-running terminal command keeps going). Kill that call: kill {pid}",
                    age(held)
                )));
            }
        }
        let (still, since) = pane_progress(self.global_dir, seat, &pane.handle, &tail, self.now);
        if bar > 0.0 && still >= bar {
            return Some(Jam::Stalled(format!(
                "its pane has shown nothing new for {} (since {}): only its spinner and timer redraw (seats.turn_stall_s {})",
                age(still),
                epoch_iso(since),
                bar as i64
            )));
        }
        None
    }

    /// A local quiet pane's busy spinner ([`busy_spinner`]) and the spinner-stall clock over its screen with the timers kept
    /// ([`screen_text`]): how long that screen has held and whether it changed since the last read. No spinner, no pane, a
    /// tail that did not read, or a node seat's pane: None, and no clock is written.
    fn quiet_spinner(&self, rec: Option<&Rows>, pane: Option<&Pane>) -> Option<QuietSpinner> {
        let (rec, pane) = (rec?, pane?);
        if remote_node(Some(rec)).is_some() {
            return None;
        }
        let lines = PANE_TAIL_LINES_DEFAULT;
        let tail = self.pane_tail(rec.get("pane_host").and_then(Value::as_str), &pane.handle, lines, false).ok()?;
        let row = busy_spinner(&tail)?;
        let seat = rec.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(&pane.handle);
        let (still, since, moved) = hold_progress(self.global_dir, seat, &pane.handle, &screen_text(&tail), self.now);
        Some(QuietSpinner { row, still, since, moved })
    }

    /// A pane-read seat's other working signals (crate::working::pane_in_flight): its chat beat only for a stall.
    fn pane_working(&self, rec: Option<&Rows>, pane: Option<&Pane>, stalled: bool) -> Option<String> {
        let rec = rec?;
        let window = crate::working::WORKING_WRITE_DEFAULT_S;
        let seat = rec.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty());
        let seen = if stalled { seat.zip(self.chat).and_then(|(s, chat)| chat.last_seen(s, &Rows::new()).ok().flatten()) } else { None };
        crate::working::pane_in_flight(self.global_dir, self.proc_root, rec, pane.and_then(|p| p.leader), seen, self.now, window)
    }

    fn folder_gone_on_pane(&self, rec: Option<&Rows>, pane: Option<&Pane>) -> Option<String> {
        let (rec, pane) = (rec?, pane?);
        if remote_node(Some(rec)).is_some() {
            return None;
        }
        let tail = self.pane_tail(rec.get("pane_host").and_then(Value::as_str), &pane.handle, PANE_TAIL_LINES_DEFAULT, false).ok()?;
        crate::health::pane_folder_gone(&tail)
    }

    /// The words for a local pane whose bottom screen window shows a `seats.blocking_prompts` question (crate::cliprompt).
    fn blocked_at(&self, rec: Option<&Rows>, pane: Option<&Pane>) -> Option<String> {
        let (rec, pane) = (rec?, pane?);
        if remote_node(Some(rec)).is_some() {
            return None;
        }
        let lines = PANE_TAIL_LINES_DEFAULT;
        let tail = self.pane_tail(rec.get("pane_host").and_then(Value::as_str), &pane.handle, lines, false).ok()?;
        let seat = rec.get("seat").and_then(Value::as_str).unwrap_or_default();
        if let Some(signed) = crate::cliprompt::signed_out(&tail, crate::cliprompt::cli_of(rec), rec.get("pane_host").and_then(Value::as_str), seat) {
            return Some(signed);
        }
        let rows = crate::cliprompt::table(self.settings);
        if rows.is_empty() {
            return None;
        }
        crate::cliprompt::asking(&tail, &rows).map(|page| crate::cliprompt::blocked(&tail, page, rec, seat))
    }

    /// The words for a local pane whose bottom rows show its CLI's empty prompt (crate::cliprompt `seats.vendor_cli_idle_marker`).
    /// Its CLI is the record's `cli`, else the CLI its host names in the pane, else its family's. No word for that CLI, no
    /// pane, or a node seat's pane: None, and no tail is read.
    fn idle_prompt(&self, rec: Option<&Rows>, pane: Option<&Pane>) -> Option<String> {
        let (rec, pane) = (rec?, pane?);
        if remote_node(Some(rec)).is_some() {
            return None;
        }
        let cli = rec.get("cli").and_then(Value::as_str).filter(|s| !s.is_empty())
            .or(pane.agent.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| recipe::program_row(rec).map(|f| f.cli.unwrap_or(f.name)));
        let markers = crate::cliprompt::idle_markers(self.settings, cli);
        if markers.is_empty() {
            return None;
        }
        let lines = PANE_TAIL_LINES_DEFAULT;
        let tail = self.pane_tail(rec.get("pane_host").and_then(Value::as_str), &pane.handle, lines, false).ok()?;
        crate::cliprompt::at_idle_prompt(&tail, &markers, &crate::cliprompt::chrome(self.settings)).map(|hit| crate::cliprompt::idle(&hit))
    }

    /// Whether a local pane's last rows show its CLI's input box with no turn under way (crate::recipe `Family::no_turn`).
    /// A family that names no such screen, or a pane that did not read: no.
    fn no_turn_on_screen(&self, rec: Option<&Rows>, pane: Option<&Pane>) -> bool {
        let (Some(rec), Some(pane)) = (rec, pane) else { return false };
        let Some(word) = recipe::program_row(rec).and_then(|f| f.no_turn).filter(|_| remote_node(Some(rec)).is_none()) else { return false };
        let lines = PANE_TAIL_LINES_DEFAULT;
        self.pane_tail(rec.get("pane_host").and_then(Value::as_str), &pane.handle, lines, false)
            .is_ok_and(|tail| crate::cliprompt::at_idle_prompt(&tail, &[word.to_owned()], &crate::cliprompt::chrome(self.settings)).is_some())
    }

    /// One pane tail a walk per (host, handle, lines); a fresh read is never served a stale one.
    pub fn pane_tail(&self, host: Option<&str>, handle: &str, lines: usize, fresh: bool) -> Result<String, String> {
        let key = (host.map(str::to_owned), handle.to_owned(), lines);
        if let Some((was_fresh, got)) = self.cache.pane_tails.borrow().get(&key) {
            if !fresh || *was_fresh {
                return got.clone();
            }
        }
        let got = self.panes.tail(host, handle, lines, fresh);
        self.cache.pane_tails.borrow_mut().insert(key, (fresh, got.clone()));
        got
    }

    fn setting_f64(&self, key: &str) -> Result<f64, String> {
        self.settings.number(key).map_err(|e| format!("setting {key} did not read ({e})"))
    }


    fn hook_record(&self, session: Option<&str>) -> (Option<Rows>, String) {
        hook_record(self.global_dir, session)
    }

    /// state.py `hook_turn` (551): (BUSY | IDLE | ERRORED | WORKING | None, why), through the one reader ([`hook_word`]).
    /// `rec` is the seat's record: its config home, and its process and proxy for the work-in-flight signals.
    pub fn hook_turn(&self, session: Option<&str>, rec: Option<&Rows>) -> Result<(Option<&'static str>, String), String> {
        let empty = Rows::new();
        let bar = |key: &str| self.setting_f64(key);
        hook_word(self.global_dir, self.proc_root, session, self.now, rec.unwrap_or(&empty), HOOK_RECENT_DEFAULT_S, crate::working::WORKING_WRITE_DEFAULT_S, &bar)
    }

    /// state.py `hook_answered` (512).
    pub fn answered(&self, session: Option<&str>) -> Pair {
        let now = self.now;
        let (counters, why) = self.hook_record(session);
        let Some(counters) = counters else { return (Fact::Unknown, Some(why)) };
        let call = [edges(&counters, now).0, edge(counters.get("helper-call-at"), now)].into_iter().flatten().reduce(f64::max);
        let bar = HOOK_RECENT_DEFAULT_S;
        match call {
            None => (Fact::Bool(false), Some("its own hooks record no call".to_owned())),
            Some(c) if now - c > bar => (Fact::Bool(false), Some(format!("its own hooks saw its last call {} ago, past the {}s bar", age(now - c), bar as i64))),
            Some(c) => (Fact::Bool(true), Some(format!("its own hooks saw a call {} ago", age(now - c)))),
        }
    }


    pub fn line(&self, seat: &str, rec: Option<&Rows>, pane: Option<&Pane>, session: Option<&str>) -> Pair {
        // The seat's own statement that its engine holds its turn ([`engine_held`]) is read first: it costs no pane read and
        // stands even when a recent hook call covers the pane.
        if let Some(held) = rec.and_then(|r| engine_held(r, self.now)) {
            return (Fact::word(state::LINE_REFUSING), Some(held));
        }
        match self.stated_wall(seat, rec, session) {
            Err(why) => return (Fact::Unknown, Some(why)),
            Ok(Some(said)) => return (Fact::word(state::LINE_REFUSING), Some(said)),
            Ok(None) => {}
        }
        let mut unwatched = String::new();
        if rec.and_then(|r| r.get("harness")).and_then(Value::as_str) == Some(recipe::CLAUDE_PROXY) {
            let (word, why) = self.proxy_line(seat, rec);
            if let Some(word) = word {
                return (word, Some(why));
            }
            unwatched = format!("{why}; ");
        }
        let pattern = self.wall_pattern(rec);
        // An OpenCode seat's own store says its newest turn was refused and until when, whatever its screen still shows.
        if let Some(wall) = rec.and_then(|r| crate::opencodestore::wall(self.global_dir, seat, r, pattern.as_ref().ok()?.as_deref(), self.now)) {
            let (word, why) = crate::health::own_wall_state(&wall);
            return (Fact::word(word), Some(clip(&why, 220)));
        }
        let Some(pane) = pane else {
            return (Fact::Unknown, Some(format!("{unwatched}no pane read: the only other line instrument")));
        };
        let pattern = match pattern {
            Err(why) => return (Fact::Unknown, Some(why)),
            Ok(None) => {
                return (Fact::word(state::LINE_CLEAR), Some(format!(
                    "{unwatched}no pane wall is measured for this seat: its record names no limit_regex and harness {} has no built-in wall pattern",
                    py_repr_opt(rec.and_then(|r| r.get("harness")).and_then(Value::as_str))
                )))
            }
            Ok(Some(p)) => p,
        };
        let lines = PANE_TAIL_LINES_DEFAULT;
        let tail = match self.pane_tail(rec.and_then(|r| r.get("pane_host")).and_then(Value::as_str), &pane.handle, lines, false) {
            Ok(t) => t,
            Err(why) => return (Fact::Unknown, Some(format!("{unwatched}the pane did not read ({why})"))),
        };
        if let Err(why) = fleetd_infra::regex::python(&pattern) {
            return (Fact::Unknown, Some(format!("{unwatched}the wall pattern does not compile here ({why})")));
        }
        let window = crate::health::WALL_TAIL_LINES_DEFAULT;
        let zone = rec.and_then(|r| recipe::zone_of(r, &self.settings.words(recipe::ZONE_KEY).unwrap_or_default()));
        let (word, why) = crate::health::tail_wall_state(&tail, &pattern, rec.and_then(recipe::turn_end), zone.as_deref(), self.now, window);
        let fact = if word == state::UNKNOWN { Fact::Unknown } else { Fact::word(word) };
        (fact, Some(format!("{unwatched}{}", clip(&why, 220))))
    }

    /// `Seats.wall_pattern(record)` (1447): the record's limit_regex or its CLI's catalog row, else the harness row,
    /// else `seats.wall_regex`; None is unmeasured.
    fn wall_pattern(&self, rec: Option<&Rows>) -> Result<Option<String>, String> {
        let settings = self.settings;
        let words = |key: &str| settings.words(key).map_err(|e| format!("setting {key} did not read ({e})"));
        let family = rec.and_then(recipe::program_row);
        let cli = rec
            .and_then(|r| r.get("cli"))
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
            .or_else(|| family.and_then(|f| f.cli).map(str::to_owned));
        let own = rec.and_then(|r| r.get("limit_regex")).and_then(Value::as_str).filter(|o| !o.is_empty()).map(str::to_owned);
        let catalog = match &cli {
            Some(cli) => keyed(&words(keys::VENDOR_LIMIT_REGEX)?, cli),
            None => None,
        };
        let found = match (own, catalog) {
            (Some(own), Some(catalog)) if own != catalog => {
                let both = format!("(?:{own})|(?:{catalog})");
                Some(if fleetd_infra::regex::python(&both).is_ok() { both } else { own })
            }
            (own, catalog) => own.or(catalog),
        };
        if found.is_some() {
            return Ok(found);
        }
        if let Some(h) = rec.and_then(|r| r.get("harness")).and_then(Value::as_str).filter(|h| !h.is_empty()) {
            if let Some(p) = wall_regex_for_harness(h) {
                return Ok(Some(p.to_owned()));
            }
        }
        Ok(None)
    }

    fn watched(&self) -> Watched {
        if let Some(w) = self.cache.watched.borrow().as_ref() {
            return w.clone();
        }
        let w = Watched::read(&self.global_dir.join(".state").join("proxywatch.json"));
        *self.cache.watched.borrow_mut() = Some(w.clone());
        w
    }

    /// state.py `_proxy_line` (1357): (word or None, why).
    fn proxy_line(&self, seat: &str, rec: Option<&Rows>) -> (Option<Fact>, String) {
        let now = self.now;
        let w = self.watched();
        let doc = match &w.doc {
            Err(why) => return (Some(Fact::Unknown), why.clone()),
            Ok(doc) => doc,
        };
        if !pytext::py_truthy(doc.get("upstream")) {
            return (Some(Fact::Unknown), "no AI account has been checked yet".to_owned());
        }
        let Some(written) = doc.get("ts").filter(|v| !v.is_boolean()).and_then(facts::num) else {
            return (Some(Fact::Unknown), "proxywatch state carries no readable timestamp".to_owned());
        };
        let bar = UPSTREAM_FRESH_S;
        let Some(routes) = w.seats.get(seat).filter(|r| !r.is_empty()) else {
            if now - written > bar {
                return (Some(Fact::Unknown), format!("proxywatch state is {} old, bar {}s", age(now - written), bar as i64));
            }
            return (None, "proxywatch watches no route of this seat".to_owned());
        };
        let family = rec.and_then(|r| r.get("family")).and_then(Value::as_str);
        let (route, entry) = routes.iter().find(|(r, _)| Some(r.as_str()) == family).unwrap_or(&routes[0]);
        let state_word = entry.get("state").and_then(Value::as_str);
        let started = started_epoch(rec);
        let measured = [entry.get("measured_at"), doc.get("proofs_at"), doc.get("ts")].into_iter().flatten().filter(|v| !v.is_boolean()).find_map(facts::num);
        let dark = entry.get("dark") == Some(&Value::Bool(true));
        if matches!(state_word, Some("UNKNOWN" | "DOWN")) && !dark {
            if let (Some(started), Some(m)) = (started, measured) {
                if m < started {
                    let fam_doc = doc.get("upstream").and_then(|u| u.get(route)).and_then(Value::as_object);
                    let mut fam_at = written;
                    if let Some(items) = fam_doc.and_then(|f| f.get("seats")).and_then(Value::as_object) {
                        for other in items.values() {
                            if let Some(at) = other.get("measured_at").filter(|v| !v.is_boolean()).and_then(facts::num) {
                                fam_at = fam_at.max(at);
                            }
                        }
                    }
                    if now - fam_at > bar {
                        return (Some(Fact::Unknown), format!("proxywatch state is {} old, bar {}s", age(now - fam_at), bar as i64));
                    }
                    let fam = fam_doc.and_then(|f| f.get("state"));
                    let why = format!(
                        "its own proxy is not read since its start {} (the pass before read {}); family {route} upstream {}",
                        pytext::py_str(rec.and_then(|r| r.get("ts"))),
                        pytext::py_str(entry.get("state")),
                        pytext::py_str(fam)
                    );
                    let fam_word = fam.and_then(Value::as_str);
                    if fam_word.is_some_and(|f| UPSTREAM_DARK.contains(&f)) {
                        let since = fam_doc.and_then(|f| f.get("since"));
                        let since = if pytext::py_truthy(since) { pytext::py_str(since) } else { "?".to_owned() };
                        return (Some(Fact::word(state::LINE_REFUSING)), format!("{why} since {since}"));
                    }
                    let word = if fam_word.is_some_and(|f| UPSTREAM_CLEAR.contains(&f)) { Fact::word(state::LINE_CLEAR) } else { Fact::Unknown };
                    return (Some(word), why);
                }
            }
        }
        if measured.is_none_or(|m| now - m > bar) {
            let a = now - measured.unwrap_or(written);
            return (Some(Fact::Unknown), format!("proxywatch state is {} old, bar {}s", age(a), bar as i64));
        }
        let in_dark = state_word.is_some_and(|s| UPSTREAM_DARK.contains(&s));
        if in_dark || state_word == Some("DOWN") || dark {
            let label = if dark && !in_dark { entry.get("last_dark_state") } else { entry.get("state") };
            let label = if pytext::py_truthy(label) { pytext::py_str(label) } else { pytext::py_str(entry.get("state")) };
            let since = entry.get("since");
            let since = if pytext::py_truthy(since) { pytext::py_str(since) } else { "?".to_owned() };
            return (Some(Fact::word(state::LINE_REFUSING)), format!("upstream {label} since {since}"));
        }
        let word = if state_word.is_some_and(|s| UPSTREAM_CLEAR.contains(&s)) { Fact::word(state::LINE_CLEAR) } else { Fact::Unknown };
        (Some(word), format!("proxywatch upstream {}", pytext::py_str(entry.get("state"))))
    }

    /// state.py `stated_wall` (1453) as the line's text (`usagestated.wall_text`), or None.
    fn stated_wall(&self, seat: &str, rec: Option<&Rows>, session: Option<&str>) -> Result<Option<String>, String> {
        let rows = {
            if self.cache.stated.borrow().is_none() {
                let read = stated_rows(&self.global_dir.join(".state").join("usage-stated.jsonl"));
                *self.cache.stated.borrow_mut() = Some(read);
            }
            self.cache.stated.borrow().clone().unwrap_or_default()
        };
        if rows.is_empty() {
            return Ok(None);
        }
        let now = self.now;
        let wall_pct = 100.0;
        let ttl = 12.0 * 3600.0;
        let Some(wall) = seat_wall(&rows, seat, now, wall_pct, ttl, None) else { return Ok(None) };
        let w = self.watched();
        let mut clear: Vec<f64> = Vec::new();
        if w.doc.is_ok() {
            for (_, entry) in w.seats.get(seat).map(Vec::as_slice).unwrap_or(&[]) {
                if entry.get("state").and_then(Value::as_str).is_some_and(|s| UPSTREAM_CLEAR.contains(&s)) {
                    if let Some(at) = entry.get("measured_at").filter(|v| !v.is_boolean()).and_then(facts::num) {
                        clear.push(at);
                    }
                }
            }
        }
        let session = session.or_else(|| rec.and_then(|r| r.get("session")).and_then(Value::as_str));
        if let (Some(c), _) = hook_record(self.global_dir, session) {
            clear.extend([edges(&c, now).0, edge(c.get("helper-call-at"), now)].into_iter().flatten());
        }
        let wall = match clear.into_iter().reduce(f64::max) {
            Some(at) => seat_wall(&rows, seat, now, wall_pct, ttl, Some(at)),
            None => Some(wall),
        };
        let Some(w) = wall else { return Ok(None) };
        let resets = w.resets_at.unwrap_or(now);
        // The proxy wall's row says why in its note (THE HOLD: the provider's words and its reset), so the line carries it.
        let why = w.note.as_deref().filter(|_| w.by == PROXYWALL_BY).map_or_else(String::new, |n| format!(": {n}"));
        Ok(Some(format!(
            "stated: {} {} {} {}% used until {} (in {}; {} by {}, read {} ago){why}",
            w.family_said,
            w.account,
            w.window,
            py_g(w.used_pct),
            pytext::epoch_ts(resets),
            fleetd_infra::time::age_dh(resets - now),
            w.source,
            w.by,
            fleetd_infra::time::age_dh(now - w.read_at)
        )))
    }
}

fn put(det: &mut BTreeMap<String, String>, name: &str, slot: &mut Fact, (value, why): Pair) {
    *slot = value;
    match why.filter(|w| !w.is_empty()) {
        Some(why) => {
            det.insert(name.to_owned(), why);
        }
        None => {
            det.remove(name);
        }
    }
}

fn is_word(fact: &Fact, word: &str) -> bool {
    matches!(fact, Fact::Word(w) if w == word)
}

// ---------------------------------------------------------------------------------------------
// Keys, records and small reads.
// ---------------------------------------------------------------------------------------------

/// chatread/names.py `_seat_key` (128): `<slug(seat)>-<blake2b(casefold(seat), 4 bytes)>`. The seat grammar is ASCII,
/// where casefold is ASCII lowercase.
pub fn seat_key(seat: &str) -> String {
    let hash = fleetd_infra::crypto::blake2b_hex(seat.to_lowercase().as_bytes(), 4);
    format!("{}-{hash}", slug(seat))
}

/// pk.py `slug`: every character outside `[A-Za-z0-9_-]` a dash, trimmed of dashes, lowercased, 60 at most, else
/// "default".
fn slug(raw: &str) -> String {
    let out: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect();
    let out: String = out.trim_matches('-').to_lowercase().chars().take(60).collect();
    if out.is_empty() { "default".to_owned() } else { out }
}

/// procs.py `remote_node`: the node a record's process lives on; hub/local are aliases, not remote.
fn remote_node(rec: Option<&Rows>) -> Option<String> {
    match rec?.get("node")? {
        Value::Null => None,
        Value::String(node) => (!matches!(node.as_str(), "" | "hub" | "local")).then(|| node.clone()),
        other => Some(other.to_string()),
    }
}

/// state.py `_started_epoch` (349): when a fleet verb started the record (`started_by`), keeping sub-second precision.
/// `pk.timestamp_scalar`'s other clock shapes are not read: an unparsed `ts` is no start.
pub fn started_epoch(rec: Option<&Rows>) -> Option<f64> {
    let rec = rec?;
    if !pytext::py_truthy(rec.get("started_by")) {
        return None;
    }
    let numeric = rec.get("started_at").filter(|v| !v.is_boolean()).and_then(facts::num);
    let ts = rec.get("ts").and_then(Value::as_str);
    let parsed = ts.and_then(fleetd_infra::time::parse_ts_epoch);
    if let Some(n) = numeric {
        if parsed.is_none_or(|p| n >= p) {
            return Some(n);
        }
    }
    if let (Some(p), Some(ts)) = (parsed, ts) {
        if !ts.contains('.') {
            if let Some(u) = rec.get("updated").filter(|v| !v.is_boolean()).and_then(facts::num) {
                if u.trunc() == p.trunc() {
                    return Some(u);
                }
            }
        }
    }
    // A `ts` older than the `started_at` it disagrees with is no start of its own: there is no instant older than the start
    // that wrote it to answer with.
    match (numeric, parsed) {
        (Some(n), Some(p)) if p < n => None,
        _ => parsed,
    }
}

/// Python `==` over two JSON values a dict `.get` returned (absent is None).
fn py_eq(a: Option<&Value>, b: Option<&Value>) -> bool {
    let a = a.unwrap_or(&Value::Null);
    let b = b.unwrap_or(&Value::Null);
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Bool(x), Value::Number(y)) | (Value::Number(y), Value::Bool(x)) => y.as_f64() == Some(f64::from(u8::from(*x))),
        _ => a == b,
    }
}

/// A hookless seat is woken only by a pane line (`recipe::hookless`).
fn hookless_seat(rec: Option<&Rows>) -> bool {
    let Some(rec) = rec else { return false };
    recipe::hookless(rec.get("harness").and_then(Value::as_str).unwrap_or(""), Some(rec))
}

/// state.py `harness_live` (428): is the recorded harness process still this process? `None`: no process recorded, no
/// start time recorded, or a stat that would not read.
pub fn harness_live(stat: &dyn StatSource, rec: Option<&Rows>) -> Option<bool> {
    let pid = rec.and_then(|r| r.get("session_pid")).filter(|v| !v.is_boolean()).and_then(Value::as_i64).filter(|p| *p > 0)?;
    lifecycle::alive(stat, pid, rec.and_then(|r| r.get("session_pid_identity")).and_then(Value::as_str))
}

/// The `alive` a seat's turn is judged by ([`LiveReads::turn`]): its recorded process ([`harness_live`]), except
/// that a recorded pid that is gone proves nothing while the census proves the seat's program RUNNING: the record
/// is stale (a relaunch or restart its record did not follow), not the seat.
pub fn turn_alive(stat: &dyn StatSource, rec: Option<&Rows>, program: &Fact) -> Option<bool> {
    match harness_live(stat, rec) {
        Some(false) if *program == Fact::word(state::RUNNING) => None,
        other => other,
    }
}

/// state.py `Seats.driver_read` (995): (state or None, why it did not read).
fn driver_read(rec: Option<&Rows>) -> (Option<Rows>, Option<String>) {
    let Some(dir) = rec.and_then(|r| r.get("driver_state")).and_then(Value::as_str).filter(|d| !d.is_empty()) else {
        return (None, Some("its record names no driver state".to_owned()));
    };
    let dir = Path::new(dir);
    if !dir.is_dir() {
        return (None, Some(format!("its coordinator's state folder {} is not there", dir.display())));
    }
    match facts::read_json(&dir.join("state.json")) {
        Source::Absent => (Some(Rows::new()), None),
        Source::Unread(why) => (None, Some(format!("its coordinator's {why}"))),
        Source::Read(Value::Object(state)) => (Some(state), None),
        Source::Read(_) => (None, Some("its coordinator's state.json is not an object".to_owned())),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn bind_pane(
    global: &Path,
    seat: &str,
    rec: Option<&Rows>,
    record: &SeatRecord,
    rows: impl FnOnce() -> Result<Vec<Pane>, String>,
    census_read: bool,
    mine: &[&Row],
    settings: &dyn Settings,
) -> (Option<Pane>, Option<String>) {
    let name = rec.and_then(|r| r.get("pane_host")).and_then(Value::as_str);
    if let Some(node) = remote_node(rec) {
        let on_node = name.and_then(|n| n.split_once('@')).map(|(_, n)| n.to_owned());
        if on_node.as_deref() == Some(node.as_str()) {
            return (None, Some(format!("the pane host on {node} is not read here")));
        }
        return (None, Some(format!(
            "the node's pane host is not bound here (its record names pane host {}, not one on {node}: `fleet seat set {seat} --pane-host tmux@{node}`)",
            py_repr_opt(name)
        )));
    }
    let rows = match rows() {
        Ok(rows) => rows,
        Err(why) => return (None, Some(why)),
    };
    let handle = rec.and_then(|r| r.get("handle")).and_then(Value::as_str).filter(|h| !h.is_empty());
    let by_handle = handle.and_then(|h| rows.iter().find(|p| p.handle == h));
    if let Some(p) = by_handle.filter(|p| p.alive) {
        if census_read {
            if let Some(held) = held_pane(record, mine, &rows, false).filter(|held| held.handle != p.handle) {
                return (Some(held), None);
            }
        }
        return (Some(p.clone()), None);
    }
    if rec.and_then(|r| r.get("driver_state")).is_some_and(|v| pytext::py_truthy(Some(v))) {
        if let (Some(state), None) = driver_read(rec) {
            if let Some(driven) = state.get("handle").and_then(Value::as_str).filter(|h| !h.is_empty()) {
                if let Some(p) = rows.iter().find(|p| p.handle == driven && p.alive) {
                    return (Some(p.clone()), None);
                }
            }
        }
    }
    if census_read {
        if let Some(p) = held_pane(record, mine, &rows, false) {
            return (Some(p), None);
        }
    }
    if let Some(p) = by_handle {
        return (Some(p.clone()), None);
    }
    let mut titles = vec![seat.to_owned()];
    if rec.and_then(|r| r.get("harness")).and_then(Value::as_str) == Some(recipe::VENDOR_CLI) {
        titles.push(format!("{seat}-coordinator"));
    }
    let titled = |t: &Option<String>| t.as_deref().is_some_and(|t| titles.iter().any(|w| w == t));
    if let Some(p) = rows.iter().find(|p| p.alive && (titled(&p.title) || titled(&p.tab_title))) {
        return (Some(p.clone()), None);
    }
    let mut doc = rec.cloned().unwrap_or_default();
    doc.entry("seat".to_owned()).or_insert_with(|| Value::String(seat.to_owned()));
    let named = crate::identity::pane_name(Some(global), &Value::Object(doc), Some(&IdentityLookup(settings)));
    let carrying: Vec<&Pane> = rows.iter().filter(|p| p.alive && p.tab_title.as_deref() == Some(named.as_str())).collect();
    if carrying.len() == 1 {
        return (Some(carrying[0].clone()), None);
    }
    if census_read {
        if let Some(p) = held_pane(record, mine, &rows, true) {
            return (Some(p), None);
        }
    }
    (None, None)
}

pub(crate) fn rows_of<'c>(census: &'c Census, seat: &str) -> Vec<&'c Row> {
    let Some(pids) = census.by_seat.get(seat) else { return Vec::new() };
    census.rows.iter().filter(|row| pids.contains(&row.pid)).collect()
}

/// `seat`'s own rows `mine` as a verb reads them. An empty set is whole only when the census proves the seat has none.
pub(crate) fn process_view(census: &Census, seat: &str, mine: &[&Row]) -> ProcessView {
    let absent = if mine.is_empty() { census.absence(seat) } else { Ok(()) };
    ProcessView {
        rows: mine.iter().map(|row| process_row(row)).collect(),
        complete: census.complete() && absent.is_ok(),
        unreadable: census.unreadable().first().map(|(source, why)| format!("{source:?}: {why}")).or(absent.err()),
    }
}

pub(crate) fn process_row(row: &Row) -> ProcessRow {
    ProcessRow {
        pid: i64::from(row.pid),
        session: row.session.clone(),
        pane: row.pane.clone(),
        child: row.child,
        headless: row.headless,
        cli: row.cli,
        seat: row.seat.clone(),
        home: row.home.clone(),
        comm: Some(row.comm.clone()),
    }
}

/// state.py `_session` (1847): the one session the seat's live process holds and no other roster row names, else the
/// record's own among several windows, else the roster row's, else a record-sourced record's own.
fn session_of(seat: &str, rec: Option<&Rows>, row: Option<&Rows>, rows: Option<&Rows>, mine: &[&Row]) -> Option<String> {
    let live: Vec<&&Row> = mine.iter().filter(|p| !p.child).collect();
    let mut held: Vec<&str> = Vec::new();
    for p in &live {
        if let Some(s) = p.session.as_deref().filter(|s| !s.is_empty()) {
            if !held.contains(&s) {
                held.push(s);
            }
        }
    }
    if held.len() == 1 {
        let session = held[0];
        let own = [seat_key(seat), seat.to_owned()];
        let other_holds = rows.is_some_and(|rows| {
            rows.iter().any(|(name, other)| !own.contains(name) && other.get("session").and_then(Value::as_str) == Some(session))
        });
        if !other_holds {
            return Some(session.to_owned());
        }
    }
    let recorded = rec.and_then(|r| r.get("session")).and_then(Value::as_str).filter(|s| !s.is_empty());
    if recorded.is_some() && held.len() > 1 {
        return recorded.map(str::to_owned);
    }
    if let Some(s) = row.and_then(|r| r.get("session")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
        return Some(s.to_owned());
    }
    if rec.and_then(|r| r.get("source")).and_then(Value::as_str) == Some("record") {
        if let Some(r) = recorded {
            return Some(r.to_owned());
        }
    }
    // `session_candidates` is not carried by this census (census.rs: the identity/sessions modules'), so the newest-transcript
    // agreement reads as none: a recorded session is not taken on it.
    None
}

/// The one pane the seat's own live window sits in (state.py `_pane_by_pid` / `_orphan_by_pid`, hosts `pane_of` /
/// `orphan_of`): its terminal's session leader, else the handle its environ carries; two handles bind none.
fn held_pane(record: &SeatRecord, mine: &[&Row], rows: &[Pane], orphans: bool) -> Option<Pane> {
    let view: Vec<ProcessRow> = mine.iter().map(|row| process_row(row)).collect();
    let own = lifecycle::own_window(record, &view).ok()?;
    let mut held: BTreeMap<String, Pane> = BTreeMap::new();
    for proc in mine.iter().filter(|p| own.contains(&i64::from(p.pid))) {
        let fits = |p: &&Pane| if orphans { p.orphaned } else { p.alive };
        let by_leader = proc.leader.and_then(|leader| rows.iter().filter(fits).find(|p| p.leader == Some(i64::from(leader))));
        let by_env = proc.pane.as_deref().and_then(|h| rows.iter().filter(fits).find(|p| p.handle == h));
        if let Some(p) = by_leader.or(by_env) {
            held.insert(p.handle.clone(), p.clone());
        }
    }
    (held.len() == 1).then(|| held.into_values().next()).flatten()
}


#[derive(Debug, Clone, Default)]
struct LiveSets {
    /// This boot's set and the last pre-boot one, each the seat names it holds that still count.
    sets: Vec<BTreeSet<String>>,
    /// Members carried past `seats.live_set_carry_s`, which no longer count, each with why (wake::live_set::carried_past).
    stale: BTreeMap<String, String>,
    sets_unread: bool,
    /// Each seat's newest epoch a live set read it live.
    seen: BTreeMap<String, f64>,
    seen_unread: bool,
}

impl LiveSets {
    fn read(global_dir: &Path, boot: Option<&str>, now: f64, bound: f64) -> LiveSets {
        let dir = global_dir.join(".state").join("resume-live-set");
        let mut out = LiveSets::default();
        let names: Vec<String> = match std::fs::read_dir(&dir) {
            Ok(entries) => {
                let mut names = Vec::new();
                for entry in entries {
                    match entry {
                        Ok(e) => names.push(e.file_name().to_string_lossy().into_owned()),
                        Err(_) => {
                            out.sets_unread = true;
                            out.seen_unread = true;
                        }
                    }
                }
                names
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(_) => {
                out.sets_unread = true;
                out.seen_unread = true;
                return out;
            }
        };
        let mut records: Vec<(f64, String)> = Vec::new();
        for name in names.into_iter().filter(|n| n.ends_with(".json")) {
            match std::fs::metadata(dir.join(&name)).and_then(|m| m.modified()) {
                Ok(t) => records.push((t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0), name)),
                Err(_) => {
                    out.sets_unread = true;
                    out.seen_unread = true;
                    return out;
                }
            }
        }
        records.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal).then_with(|| b.1.cmp(&a.1)));
        let stem = |n: &str| n[..n.len() - 5].to_owned();
        let before = records.iter().find(|(_, n)| Some(stem(n).as_str()) != boot).cloned();
        let mine = records.iter().find(|(_, n)| Some(stem(n).as_str()) == boot).cloned();
        // _live_sets reads "<boot>.json" by name, present or not; _live_seen reads the listed one.
        let mut wanted: Vec<String> = Vec::new();
        if let Some(b) = boot {
            wanted.push(format!("{b}.json"));
        }
        if let Some((_, n)) = &before {
            wanted.push(n.clone());
        }
        for name in wanted {
            match facts::read_json(&dir.join(&name)) {
                Source::Unread(_) => out.sets_unread = true,
                Source::Absent => {}
                Source::Read(doc) => {
                    if pytext::py_truthy(Some(&doc)) {
                        out.sets.push(set_names(&doc, now, bound, &mut out.stale));
                    }
                }
            }
        }
        for (written, name) in [mine, before].into_iter().flatten() {
            let doc = match facts::read_json(&dir.join(&name)) {
                Source::Read(doc) => doc,
                Source::Absent => continue,
                Source::Unread(_) => {
                    out.seen_unread = true;
                    continue;
                }
            };
            let seats = set_of(&doc);
            let entries: Vec<(String, Option<&Value>)> = match seats {
                Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(|s| (s.to_owned(), None)).collect(),
                Some(Value::Object(items)) => items.iter().map(|(k, v)| (k.clone(), Some(v))).collect(),
                _ => Vec::new(),
            };
            for (seat, entry) in entries {
                let at = entry
                    .and_then(|e| e.get("last_live"))
                    .and_then(Value::as_str)
                    .and_then(fleetd_infra::time::parse_ts_epoch)
                    .unwrap_or(written);
                let slot = out.seen.entry(seat).or_insert(at);
                *slot = slot.max(at);
            }
        }
        out
    }
}

/// state.py `_set_of` (1996): the seats a live set names (a list, or a dict's keys), else none.
fn set_of(doc: &Value) -> Option<&Value> {
    let seats = match doc {
        Value::Object(map) => map.get("seats")?,
        other => other,
    };
    matches!(seats, Value::Array(_) | Value::Object(_)).then_some(seats)
}

/// The seats a live set names that still count; a member carried past `bound` goes to `stale` with why instead.
fn set_names(doc: &Value, now: f64, bound: f64, stale: &mut BTreeMap<String, String>) -> BTreeSet<String> {
    match set_of(doc) {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
        Some(Value::Object(items)) => items
            .iter()
            .filter(|(seat, entry)| match crate::wake::live_set::carried_past(entry, now, bound) {
                Some(why) => { stale.entry((*seat).clone()).or_insert(why); false }
                None => true,
            })
            .map(|(seat, _)| seat.clone())
            .collect(),
        _ => BTreeSet::new(),
    }
}

// ---------------------------------------------------------------------------------------------
// The hook record and the transcript tail.
// ---------------------------------------------------------------------------------------------

/// state.py `_hook_record` (396): (counters or None, why), through the runtime-session link when one names another session.
pub(crate) fn hook_record(global: &Path, session: Option<&str>) -> (Option<Rows>, String) {
    let Some(session) = session.filter(|s| !s.is_empty()) else {
        return (None, "the record names no session".to_owned());
    };
    let path = counters_path(global, session);
    let own_result = counters_at(&path, session);

    if let Source::Read(Value::Object(runtime)) = facts::read_json(&path.with_file_name("runtime-session.json")) {
        if let Some(linked) = runtime.get("session_id").and_then(Value::as_str).filter(|l| !l.is_empty() && *l != session) {
            if let (Some(counters), why) = counters_at(&counters_path(global, linked), linked) {
                let now = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0);
                let own_newest = own_result.0.as_ref().map(|c| newest_main_event(c, now));
                let linked_newest = Some(newest_main_event(&counters, now));
                // Own wins when its newest edge is not older than the linked one, and when only it dates an edge.
                // Neither dates one: the session's own record stands, as before the link was read.
                let own_wins = match (own_newest, linked_newest) {
                    (Some(own_at), Some(linked_at)) => own_at >= linked_at,
                    (Some(_), None) => true,
                    _ => false,
                };
                if own_wins {
                    return (own_result.0, own_result.1);
                }
                return (Some(counters), why);
            }
        }
    }
    own_result
}

/// state.py `_hook_edges` (456): the seat's own hook record's (call, opened, ended), each a time or None; `None` when the record names no session or does not read.
pub fn hook_edges(global: &Path, session: &str, now: f64) -> Option<(Option<f64>, Option<f64>, Option<f64>)> {
    hook_record(global, Some(session)).0.map(|counters| edges(&counters, now))
}

/// When the seat's hooks dated its latest turn end, one that completed: None for an unread record, one that dates none,
/// or a turn that ended in an API error.
pub(crate) fn hook_turn_ended(global: &Path, session: &str, now: f64) -> Option<f64> {
    let counters = hook_record(global, Some(session)).0?;
    if pytext::py_truthy(counters.get("turn-ended-error")) { return None; }
    edges(&counters, now).2
}

/// The same record's times as they stand, with a call after the turn's end kept: [`edges`] reads that call as no edge of the
/// seat's own turn, and it is a helper of the seat at work (its `call-at` or `helper-call-at`). Read by a door that must
/// not speak while a helper calls (fleetd-chat reach.rs `free_now`).
pub fn hook_times(global: &Path, session: &str, now: f64) -> Option<(Option<f64>, Option<f64>, Option<f64>)> {
    let counters = hook_record(global, Some(session)).0?;
    let at = |key: &str| edge(counters.get(key), now);
    Some(([at("call-at"), at("helper-call-at")].into_iter().flatten().reduce(f64::max), at("turn-opened-at"), at("turn-ended-at")))
}

/// state.py `last_turn` (447): (the newest edge of the seat's own hook record, why). A call, a turn start or a turn end;
/// None when the record does not read or dates no edge at all, which is UNKNOWN, never "no turn ever".
pub(crate) fn last_edge(global: &Path, session: &str, now: f64) -> (Option<f64>, String) {
    let (counters, why) = hook_record(global, Some(session));
    let Some(counters) = counters else { return (None, why) };
    let (call, opened, ended) = edges(&counters, now);
    let newest = [call, opened, ended].into_iter().flatten().reduce(f64::max);
    match newest {
        None => (None, "its hook record dates no call, no turn start and no turn end".to_owned()),
        Some(newest) => (Some(newest), format!("its own hooks last saw it turn {} ago", age(now - newest))),
    }
}

/// The newest hook event of the seat's MAIN conversation (`call-at`, `turn-opened-at`, `turn-ended-at`, `session-started-at`),
/// never a subagent's `helper-call-at`. `None` when the seat has no hook record or dates no main event.
/// Unlike [`edges`], a v2 (`call-edges: 2`) `call-at` after `turn-ended-at` still counts: `fleetd-hooks` writes `call-at`
/// only for main-conversation calls (`!sidechain`) and records subagent calls in `helper-call-at`.
pub(crate) fn main_hook_at(global: &Path, session: Option<&str>, now: f64) -> Option<f64> {
    let counters = hook_record(global, session).0?;
    let mut call = edge(counters.get("call-at"), now);
    let opened = edge(counters.get("turn-opened-at"), now);
    let ended = edge(counters.get("turn-ended-at"), now);
    let started = edge(counters.get("session-started-at"), now);
    if counters.get("call-edges").and_then(Value::as_i64) != Some(2) {
        if let (Some(cl), Some(e)) = (call, ended) {
            if cl > e && opened.is_none_or(|o| o <= e) {
                call = None;
            }
        }
    }
    [call, opened, ended, started].into_iter().flatten().reduce(f64::max)
}

/// The newest event of one hook record for the record-vs-record comparison in [`hook_record`].
fn newest_main_event(counters: &Rows, now: f64) -> Option<f64> {
    let (call, opened, ended) = edges(counters, now);
    let started = edge(counters.get("session-started-at"), now);
    [call, opened, ended, started].into_iter().flatten().reduce(f64::max)
}

/// Whether the seat's own turn is over by its hooks, normally or with an error, whatever its helpers and background shells
/// still do. Only for a caller that looks at those itself (a seat's home, crate::desk); a closer asks [`hook_word`].
pub(crate) fn own_turn_over(global: &Path, session: &str, now: f64, record: &Rows, bars: crate::working::Bars) -> bool {
    let Some(counters) = hook_record(global, Some(session)).0 else { return false };
    let (call, opened, ended) = edges(&counters, now);
    ended.is_some_and(|e| [call, opened].into_iter().flatten().all(|a| a <= e) && !crate::working::own_work_after(record, session, &counters, e, now, bars))
}

/// The one reader of a session's hook turn (state.py `hook_turn`, 551): (BUSY | IDLE | ERRORED | WORKING | None, why).
/// Its hook record's edges, else its transcript's API-error ending; a turn end the record dates after its last call is
/// IDLE only when no work of its session is still in flight ([`crate::working::in_flight_with_counters`]), else WORKING naming the
/// signal. `bar` reads each bound by its setting key when the read needs it; `Err` is a bound that did not read.
#[allow(clippy::too_many_arguments)]
pub(crate) fn hook_word(
    global: &Path,
    proc_root: &Path,
    session: Option<&str>,
    now: f64,
    record: &Rows,
    hook_recent_s: f64,
    working_write_s: f64,
    bar: &dyn Fn(&str) -> Result<f64, String>,
) -> Result<(Option<&'static str>, String), String> {
    let config_home = record.get("config_home").and_then(Value::as_str);
    let transcript_end = |active: Option<f64>| -> Result<Option<(Option<&'static str>, String)>, String> {
        transcript_ending(config_home, session, active, TRANSCRIPT_TAIL_BYTES_DEFAULT, now)
    };
    let (counters, why) = hook_record(global, session);
    let Some(counters) = counters else {
        return Ok(transcript_end(None)?.unwrap_or((None, why)));
    };
    let (call, opened, ended) = edges(&counters, now);
    let active = [call, opened].into_iter().flatten().reduce(f64::max);
    if active.is_none() && ended.is_none() {
        return Ok(transcript_end(None)?.unwrap_or((None, "the hook record dates no call, no turn start and no turn end".to_owned())));
    }
    if let Some(e) = ended {
        if active.is_none_or(|a| e >= a) {
            if let Some((at, text)) = recorded_failure(&counters, now) {
                let mut streak = recorded_error_streak(&counters);
                if streak < 2 {
                    streak = streak.max(transcript_error_streak(config_home, session, TRANSCRIPT_TAIL_BYTES_DEFAULT));
                }
                return Ok(if streak >= 2 {
                    errored_repeating(at, &text, streak, now)
                } else {
                    errored(at, &text, now)
                });
            }
            if let Some(session) = session.filter(|s| !s.is_empty()) {
                let bars = crate::working::Bars { write_s: working_write_s, tail_bytes: TRANSCRIPT_TAIL_BYTES_DEFAULT };
                if let Some(signal) = crate::working::in_flight_with_counters(global, proc_root, record, session, e, now, bars, Some(&counters)) {
                    return Ok((Some(crate::working::WORKING), format!("{} {} ago, but {signal}", crate::working::LEAD, age((now - e).max(0.0)))));
                }
            }
            return Ok((Some("IDLE"), format!("its turn ended {} ago and its own conversation has run nothing since", age(now - e))));
        }
    }
    if let Some(found) = transcript_end(active)? {
        return Ok(found);
    }
    let quiet = now - active.unwrap_or(now);
    let provisional = opened.is_some() && call.is_none_or(|c| Some(c) < opened);
    if provisional && quiet > IDLE_OWING_DEFAULT_S {
        return Ok((None, format!("turn start was {} ago without a call in this turn", age(quiet))));
    }
    if !provisional && quiet > hook_recent_s {
        if let Some(hung) = hung_request(config_home, session, TRANSCRIPT_TAIL_BYTES_DEFAULT, bar(keys::TURN_STALL_S)?, quiet, now, active) {
            return Ok((Some(state::TURN_JAMMED), hung));
        }
        if ended.is_none() {
            return Ok((None, format!("no turn end is recorded and its last call was {} ago", age(quiet))));
        }
        return Ok((None, format!("its turn opened after its last turn end and nothing has run in it for {} (recent bar {}s)", age(quiet), hook_recent_s as i64)));
    }
    Ok((Some("BUSY"), format!("its last call or turn start was {} ago, after its last turn end", age(quiet))))
}

/// A turn left hanging: its own hooks have been quiet for `quiet`, no tool call holds it, and its transcript ends on a record the model has not answered (a prompt, a tool result, a reply that stopped on no reason) that ITSELF has had no byte for `seats.turn_stall_s` — the case's own words.
///
/// THE WORD a reader tells this read from any other Stuck: [`crate::seatevents`] presses its one Escape only on a
/// reason that carries it, so a turn held by an open tool call or a long thinking turn that still writes is left alone.
pub const HUNG_REQUEST: &str = "its request to the model hung";

fn hung_request(config_home: Option<&str>, session: Option<&str>, tail_bytes: u64, stall: f64, quiet: f64, now: f64, active: Option<f64>) -> Option<String> {
    if stall <= 0.0 || quiet < stall {
        return None;
    }
    let (Some(home), Some(session)) = (config_home.filter(|h| !h.is_empty()), session.filter(|s| !s.is_empty())) else {
        return None;
    };
    let path = newest_transcript(home, session)?;
    match crate::working::ending(&path, tail_bytes)? {
        crate::working::Ending::ToolCall(_, _) | crate::working::Ending::Ended => None,
        // Only a byte dated after the turn it sits in: a fold or a resume writes a prompt or a tool result the seat
        // never answers, and such a record is older than the turn (as `crate::working::goes_on` reads it).
        crate::working::Ending::Mid(what, at) => at
            .filter(|at| active.is_none_or(|a| *at >= a) && (now - at).max(0.0) >= stall)
            .map(|_| format!(
                "its turn opened {} ago and its transcript ends on {what}, with no tool call holding it and no byte since (seats.turn_stall_s {}): {HUNG_REQUEST}",
                age(quiet),
                stall as i64
            )),
    }
}

/// state.py `_transcript_ending` (533): the newest main-chain record is an API error at or after `active`.
fn transcript_ending(config_home: Option<&str>, session: Option<&str>, active: Option<f64>, limit: u64, now: f64) -> Result<Option<(Option<&'static str>, String)>, String> {
    let (Some(home), Some(session)) = (config_home.filter(|h| !h.is_empty()), session.filter(|s| !s.is_empty())) else {
        return Ok(None);
    };
    if hooked_failures(home) {
        return Ok(None);
    }
    let Some(path) = newest_transcript(home, session) else { return Ok(None) };
    let Some(lines) = tail_lines(&path, limit) else { return Ok(None) };
    let Some((at, text, streak)) = turn_ending_with_streak(&lines) else { return Ok(None) };
    if active.is_some_and(|a| at < a) {
        return Ok(None);
    }
    Ok(Some(if streak >= 2 {
        errored_repeating(at, &text, streak, now)
    } else {
        errored(at, &text, now)
    }))
}

fn transcript_error_streak(config_home: Option<&str>, session: Option<&str>, limit: u64) -> usize {
    let (Some(home), Some(session)) = (config_home.filter(|h| !h.is_empty()), session.filter(|s| !s.is_empty())) else {
        return 0;
    };
    let Some(path) = newest_transcript(home, session) else { return 0 };
    let Some(lines) = tail_lines(&path, limit) else { return 0 };
    turn_ending_with_streak(&lines).map_or(0, |(_, _, streak)| streak)
}

/// state.py `hook_turn` (551) for one live session outside a full `Gather` walk (the rest door, goal-rearm, the owner
/// pause's freeze, relaunch's resume, the model switch): [`hook_word`] over `/proc`, its bounds given.
#[allow(clippy::too_many_arguments)]
pub fn session_hook_turn(
    global: &Path,
    session: &str,
    now: f64,
    record: &Map<String, Value>,
    hook_recent_s: f64,
    turn_stall_s: f64,
    working_write_s: f64,
) -> (Option<&'static str>, String) {
    let bar = |key: &str| -> Result<f64, String> {
        Ok(match key {
            keys::TURN_STALL_S => turn_stall_s,
            other => return Err(format!("no bound {other} is given to this read")),
        })
    };
    hook_word(global, Path::new("/proc"), Some(session), now, record, hook_recent_s, working_write_s, &bar).unwrap_or_else(|why| (None, why))
}

/// state.py `counters_path` (371).
pub fn counters_path(global: &Path, session: &str) -> PathBuf {
    let key: String = session.chars().map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).take(80).collect();
    global.join(".state").join("reflex-state").join(key).join("counters.json")
}

/// state.py `_counters_at` (383).
fn counters_at(path: &Path, session: &str) -> (Option<Rows>, String) {
    match facts::read_json(path) {
        Source::Unread(why) => (None, why),
        Source::Read(Value::Object(c)) => (Some(c), String::new()),
        _ => (None, format!("no hook record for session {}", clip(session, 8))),
    }
}

/// state.py `_epoch` (376): a hook edge as a time, or None when it is not one or is implausibly ahead of the clock.
fn edge(v: Option<&Value>, now: f64) -> Option<f64> {
    v.filter(|v| !v.is_boolean()).and_then(facts::num).filter(|at| *at <= now + 60.0)
}

/// state.py `_edges` (411): (call, opened, ended).
fn edges(c: &Rows, now: f64) -> (Option<f64>, Option<f64>, Option<f64>) {
    let (mut call, opened, ended) = (edge(c.get("call-at"), now), edge(c.get("turn-opened-at"), now), edge(c.get("turn-ended-at"), now));
    if let (Some(cl), Some(e)) = (call, ended) {
        if cl > e && opened.is_some_and(|o| o <= e) {
            call = None;
        }
    }
    (call, opened, ended)
}

/// state.py `_recorded_failure` (458): (at, text) of the API-error turn end the record carries.
fn recorded_failure(c: &Rows, now: f64) -> Option<(f64, String)> {
    if !pytext::py_truthy(c.get("turn-ended-error")) {
        return None;
    }
    let (call, opened, ended) = edges(c, now);
    let ended = ended?;
    if [call, opened].iter().flatten().any(|e| *e > ended) {
        return None;
    }
    let text = if pytext::py_truthy(c.get("turn-ended-text")) { c.get("turn-ended-text") } else { c.get("turn-ended-error") };
    Some((ended, clip(&pytext::py_str(text), 160)))
}

fn recorded_error_streak(c: &Rows) -> usize {
    c.get("turn-ended-error-streak")
        .filter(|v| !v.is_boolean())
        .and_then(facts::num)
        .map(|n| n.max(0.0) as usize)
        .unwrap_or(1)
}

fn errored(at: f64, text: &str, now: f64) -> (Option<&'static str>, String) {
    (Some("ERRORED"), format!("\"{text}\" {} ago, and nothing has run in its session since", age((now - at).max(0.0))))
}

fn errored_repeating(at: f64, text: &str, streak: usize, now: f64) -> (Option<&'static str>, String) {
    (
        Some("ERRORED"),
        format!(
            "{}{streak}x): \"{text}\" {} ago, and nothing has run in its session since",
            state::REPEATING_API_ERROR_PREFIX,
            age((now - at).max(0.0)),
        ),
    )
}

const SIDECAR_RACY_NS: i64 = 2_000_000_000;
const DIR_RACY_SUBSEC_NS: i64 = 50_000_000;
const BEACON_CACHE_CAP: usize = 4096;
const BEACON_INDEX_CACHE_CAP: usize = 32;
const WATCHED_CACHE_CAP: usize = 128;
const STATED_CACHE_CAP: usize = 128;
const HOOKED_FAILURES_CACHE_CAP: usize = 256;

#[derive(Clone, PartialEq, Eq)]
struct DirStamp {
    dev: u64,
    ino: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

/// own-stamp: a directory's identity: gather holds dirs, not files
fn dir_stamp_at(path: &Path, now_ns: i64) -> Option<(DirStamp, bool)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
    let ctime_ns = meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec());
    let margin = if meta.mtime_nsec() == 0 && meta.ctime_nsec() == 0 {
        SIDECAR_RACY_NS
    } else {
        DIR_RACY_SUBSEC_NS
    };
    let settled = now_ns.saturating_sub(mtime_ns) >= margin
        && now_ns.saturating_sub(ctime_ns) >= margin;
    Some((DirStamp { dev: meta.dev(), ino: meta.ino(), mtime_ns, ctime_ns }, settled))
}

type FileStamp = fleetd_infra::filecache::FileStamp;

fn file_stamp(path: &Path) -> Option<(FileStamp, bool)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let stamp = fleetd_infra::filecache::FileStamp::from_meta(&meta);
    let settled = stamp.settled();
    Some((stamp, settled))
}

type SidecarCache<V> = std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, (FileStamp, V)>>>;

pub type BeaconIndexMap = BTreeMap<String, Vec<PathBuf>>;
type BeaconIndexCache = std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<PathBuf, (DirStamp, BeaconIndexMap)>>>;

static BEACON_CACHE: SidecarCache<Option<(f64, bool)>> = std::sync::OnceLock::new();
static BEACON_INDEX_CACHE: BeaconIndexCache = std::sync::OnceLock::new();
static WATCHED_CACHE: SidecarCache<Watched> = std::sync::OnceLock::new();
static STATED_CACHE: SidecarCache<Vec<Stated>> = std::sync::OnceLock::new();
static HOOKED_FAILURES_CACHE: SidecarCache<bool> = std::sync::OnceLock::new();

#[cfg(test)]
static BEACON_INDEX_READDIRS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// seathooks.py `runs(config_home, "StopFailure")`: the seat's settings run a fleet command on StopFailure.
fn hooked_failures(home: &str) -> bool {
    let path = Path::new(home).join("settings.json");
    let stamp = file_stamp(&path);
    if let Some((ref key, true)) = stamp {
        if let Ok(guard) = HOOKED_FAILURES_CACHE.get_or_init(Default::default).lock() {
            if let Some((held, ans)) = guard.get(&path) {
                if held == key {
                    return *ans;
                }
            }
        }
    }
    let ans = match facts::read_json(&path) {
        Source::Read(doc) => doc
            .get("hooks")
            .and_then(|h| h.get("StopFailure"))
            .and_then(Value::as_array)
            .is_some_and(|groups| {
                groups.iter().any(|g| {
                    g.get("hooks")
                        .and_then(Value::as_array)
                        .is_some_and(|hooks| hooks.iter().any(|h| h.get("command").and_then(Value::as_str).is_some_and(is_fleet_command)))
                })
            }),
        _ => false,
    };
    if let Some((key, true)) = stamp {
        if let Ok(mut guard) = HOOKED_FAILURES_CACHE.get_or_init(Default::default).lock() {
            if guard.len() >= HOOKED_FAILURES_CACHE_CAP && !guard.contains_key(&path) {
                guard.clear();
            }
            guard.insert(path, (key, ans));
        }
    }
    ans
}

/// seathooks.py `is_fleet`'s command test.
fn is_fleet_command(text: &str) -> bool {
    if text.starts_with(": fleet move_seat front-seats;") {
        return true;
    }
    let wrapper = r"^(?:[A-Za-z_][A-Za-z0-9_]*=\S+ )*(?:'[^']*/bin/fleet-seat-hook'|[^\s']*/bin/fleet-seat-hook)(?:\s|$)";
    let command = r"^(?:[A-Za-z_][A-Za-z0-9_]*=\S+ )*(?:exec )?(?:\S+/bin/fleetc-hook )?\S+/bin/(?:fleet-hook|fleetc) ";
    if [wrapper, command].iter().any(|p| fleetd_infra::regex::python(p).is_ok_and(|rx| rx.is_match(text))) {
        return true;
    }
    let needle = "/bin/fleet-hook";
    text.match_indices(needle)
        .any(|(at, _)| text[at + needle.len()..].chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '-')))
}

/// transcripts.py `newest_transcript`: the newest regular `projects/*/<session>.jsonl`.
use crate::facts::newest_transcript;

fn lines_from_tail(raw: &[u8], cut: bool) -> Vec<String> {
    let text = String::from_utf8_lossy(raw);
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    if cut && !lines.is_empty() {
        lines.remove(0);
    }
    if !raw.ends_with(b"\n") {
        lines.pop();
    }
    lines
}

#[cfg(test)]
fn tail_window(path: &Path, limit: u64) -> Option<(Vec<u8>, bool)> {
    let (arc, start, cut) = tail_window_arc(path, limit)?;
    Some((arc[start..].to_vec(), cut))
}

/// The last lines, asked first where they mostly settle the question: a wider [`tail_lines`] after it reads the rest alone.
pub(crate) const TAIL_NEAR: u64 = 32 << 10;

/// transcripts.py `tail_lines`: the whole lines in the last `limit` bytes.
pub(crate) fn tail_lines(path: &Path, limit: u64) -> Option<Vec<String>> {
    let (raw, start, cut) = tail_window_arc(path, limit)?; // fail-open-allow: transcripts.py's tail answers no lines for a file that will not read
    Some(lines_from_tail(&raw[start..], cut))
}

/// The tail window one transcript path holds between [`tail_lines`] calls, and the offset it ends at. A transcript
/// only appends, so the next call verifies a small seam at the held offset (reservepark.rs's `MODES_VERIFY_BYTES`
/// convention) and reads only the appended bytes — plus the missing prefix when a larger `limit` reaches back
/// before the held window — never the whole `limit` window again. Payload reads per call stay within `limit`,
/// exactly what the uncached read took. The held window itself is sized by the largest `limit` any call has asked
/// on the path ([`TailEntry::limit_cap`]), capped at `TAIL_WINDOW_CAP`, never by how much the file has grown.
const TAIL_WINDOW_CAP: u64 = 4 << 20;
const TAIL_VERIFY_BYTES: u64 = 4096;
const TAIL_CACHE_MAX_PATHS: usize = 512;
const TAIL_CACHE_MAX_BYTES: u64 = 16 << 20;

#[derive(Clone)]
struct TailEntry {
    dev: u64,
    ino: u64,
    /// File offset one past the last byte `window` holds.
    end: u64,
    mtime_ns: i64,
    ctime_ns: i64,
    /// The largest `limit` any call has asked for on this path: the window keeps at most this much tail (never past
    /// `TAIL_WINDOW_CAP`), so a seat polling at `TRANSCRIPT_TAIL_BYTES_DEFAULT` does not let every busy transcript
    /// climb to the cap. A later larger `limit` grows the window then, re-reading the needed prefix once.
    limit_cap: u64,
    /// The bytes `[end - window.len(), end)` of the transcript, shared so a cache hit clones a pointer, not the bytes.
    window: Arc<[u8]>,
    /// Store order, for coldest-first eviction.
    seq: u64,
}

#[derive(Default)]
struct TailCache {
    seq: u64,
    bytes: u64,
    entries: BTreeMap<PathBuf, TailEntry>,
}

static TAIL_CACHE: OnceLock<Mutex<TailCache>> = OnceLock::new();

fn tail_cache() -> &'static Mutex<TailCache> {
    TAIL_CACHE.get_or_init(Default::default)
}

/// Exactly `len` bytes from `start`, or None when the file gave fewer (it shrank mid-read) or would not read.
fn tail_read_span(file: &mut std::fs::File, start: u64, len: u64) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    if len == 0 {
        return Some(Vec::new());
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::with_capacity(len.min(1 << 20) as usize);
    file.by_ref().take(len).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 == len).then_some(buf)
}

/// The seam proof: the last `TAIL_VERIFY_BYTES` (or the whole window, when smaller) held ending at `end` must
/// still be what the file holds there. A same-inode rewrite — copytruncate's regrow past the old end — fails it.
fn tail_seam_holds(file: &mut std::fs::File, entry: &TailEntry) -> bool {
    let wlen = entry.window.len() as u64;
    if wlen == 0 {
        return entry.end == 0;
    }
    let plen = TAIL_VERIFY_BYTES.min(wlen);
    let Some(seam) = tail_read_span(file, entry.end - plen, plen) else { return false };
    seam.as_slice() == &entry.window[(wlen - plen) as usize..]
}

/// Store `entry` under `path`, evicting the coldest entries once the byte bound over all seats or the path bound
/// would be crossed (gather.rs's `census` names both).
fn store_tail_entry(path: &Path, mut entry: TailEntry) {
    let mut cache = tail_cache().lock().unwrap_or_else(|p| p.into_inner());
    cache.seq = cache.seq.wrapping_add(1);
    entry.seq = cache.seq;
    let new_bytes = entry.window.len() as u64;
    if let Some(old) = cache.entries.remove(path) {
        cache.bytes = cache.bytes.saturating_sub(old.window.len() as u64);
    }
    while cache.bytes + new_bytes > TAIL_CACHE_MAX_BYTES || cache.entries.len() >= TAIL_CACHE_MAX_PATHS {
        let Some(oldest) = cache.entries.iter().min_by_key(|(_, e)| e.seq).map(|(p, _)| p.clone()) else { break };
        if let Some(gone) = cache.entries.remove(&oldest) {
            cache.bytes = cache.bytes.saturating_sub(gone.window.len() as u64);
        }
    }
    cache.bytes += new_bytes;
    cache.entries.insert(path.to_path_buf(), entry);
}

/// [`tail_window`] of a packed transcript: delegates directly to [`fleetd_infra::transcript::tail_and_length`],
/// which maintains the shared bounded cost-aware `PACKED_TAIL_CACHE` across all crates without duplicating
/// packed windows into `TAIL_CACHE` or evicting active plain transcripts.
fn packed_window(path: &Path, limit: u64) -> Option<(Arc<[u8]>, usize, bool)> {
    // fail-open-allow: tail_lines answers None for a transcript that does not read, and each caller says it did not
    let (window, end) = fleetd_infra::transcript::tail_and_length(path, limit).ok()?;
    Some((Arc::from(window), 0, end > limit))
}

/// own-stamp: fold: the tail window holds the identity of the file it read
/// The file's last `limit` bytes (the whole file when smaller) and whether it was cut, as
/// [`fleetd_infra::fs::read_no_follow`]'s tail read answers them — served from [`TAIL_CACHE`] when the transcript
/// only grew since the held read, returning an `Arc<[u8]>` + slice offset to avoid redundant 256 KiB copies.
fn tail_window_arc(path: &Path, limit: u64) -> Option<(Arc<[u8]>, usize, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    use std::os::unix::fs::MetadataExt as _;
    if fleetd_infra::transcript::is_packed(path) {
        return packed_window(path, limit);
    }
    // fail-open-allow: transcripts.py's tail answers no lines for a file that will not read, as the read_no_follow call this replaces did
    let mut file = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().read(true), true).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let file_len = meta.len();
    let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
    let ctime_ns = meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec());
    let cut = file_len > limit;
    if fleetd_infra::transcript::tail_is_packed(path, cut) {
        return packed_window(path, limit);
    }
    let needed_start = file_len.saturating_sub(limit);
    let want = file_len - needed_start;

    let prior = {
        let mut cache = tail_cache().lock().unwrap_or_else(|p| p.into_inner());
        cache.seq = cache.seq.wrapping_add(1);
        let seq = cache.seq;
        match cache.entries.get_mut(path) {
            Some(e) if e.dev == meta.dev() && e.ino == meta.ino() && file_len >= e.end => {
                e.seq = seq;
                Some(e.clone())
            }
            // A different file at the path, or one cut short of what is held: the entry is dead.
            _ => {
                if let Some(gone) = cache.entries.remove(path) {
                    cache.bytes = cache.bytes.saturating_sub(gone.window.len() as u64);
                }
                None
            }
        }
    };

    if let Some(entry) = prior {
        let delta = file_len - entry.end;
        // Untouched since the held read (same size, same stamps: no byte is re-read), or grown within `limit`
        // with its seam intact — a bigger jump takes the bounded cold read below, never a read past `limit`.
        // A same-size rewrite fails the stamp check; a regrown rewrite fails the seam.
        let trusted = delta <= limit
            && if delta == 0 {
                mtime_ns == entry.mtime_ns && ctime_ns == entry.ctime_ns
            } else {
                tail_seam_holds(&mut file, &entry)
            };
        if trusted {
            let wlen = entry.window.len() as u64;
            let win_start = entry.end - wlen;
            if delta == 0 && needed_start >= win_start {
                let skip = (wlen - want) as usize;
                return Some((Arc::clone(&entry.window), skip, cut));
            }
            let mut held = Vec::with_capacity(want.saturating_add(wlen).min(8 << 20) as usize);
            // The missing prefix, only when this call's `limit` reaches back before the held window; then the
            // appended suffix. Together they never exceed `limit` payload bytes.
            let mut whole = true;
            if needed_start < win_start {
                match tail_read_span(&mut file, needed_start, win_start - needed_start) {
                    Some(prefix) => held.extend_from_slice(&prefix),
                    None => whole = false,
                }
            }
            held.extend_from_slice(&entry.window);
            if delta > 0 {
                match tail_read_span(&mut file, entry.end, delta) {
                    Some(tail) => held.extend_from_slice(&tail),
                    None => whole = false,
                }
            }
            if whole && held.len() as u64 >= want {
                // Keep enough window for the largest `limit` anybody has asked on this path (this call's included),
                // never more: a 256 KiB poller does not let the window creep toward TAIL_WINDOW_CAP as the file grows.
                let limit_cap = entry.limit_cap.max(limit).min(TAIL_WINDOW_CAP);
                let keep = held.len().min(limit_cap as usize);
                let window: Arc<[u8]> = Arc::from(&held[held.len() - keep..]);
                let skip = keep - want as usize;
                store_tail_entry(path, TailEntry { dev: meta.dev(), ino: meta.ino(), end: file_len, mtime_ns, ctime_ns, limit_cap, window: Arc::clone(&window), seq: 0 });
                return Some((window, skip, cut));
            }
        }
    }

    // Cold read: no entry, a dead one, an unproven seam or a file that shrank mid-read — the bounded tail read
    // every call took before the cache, on the same open file, re-stated so a shrink since the first stat reads
    // as `read_no_follow`'s own stat would have: `limit` bytes from `limit` before the end (the whole file when
    // it fits), one byte past the bound refused as `read_no_follow` refuses it.
    let meta = file.metadata().ok()?;
    let file_len = meta.len();
    let mtime_ns = meta.mtime().saturating_mul(1_000_000_000).saturating_add(meta.mtime_nsec());
    let ctime_ns = meta.ctime().saturating_mul(1_000_000_000).saturating_add(meta.ctime_nsec());
    let cut = file_len > limit;
    let read_start = if cut { file_len - limit } else { 0 };
    file.seek(SeekFrom::Start(read_start)).ok()?;
    let mut raw = Vec::with_capacity((limit.min(1 << 20) + 1) as usize);
    file.by_ref().take(limit.saturating_add(1)).read_to_end(&mut raw).ok()?;
    if raw.len() as u64 > limit {
        return None;
    }
    let end = read_start.saturating_add(raw.len() as u64);
    let limit_cap = limit.min(TAIL_WINDOW_CAP);
    let keep = (raw.len() as u64).min(limit_cap) as usize;
    let window: Arc<[u8]> = Arc::from(&raw[raw.len() - keep..]);
    let ret: Arc<[u8]> = if keep == raw.len() { Arc::clone(&window) } else { Arc::from(raw) };
    store_tail_entry(path, TailEntry { dev: meta.dev(), ino: meta.ino(), end, mtime_ns, ctime_ns, limit_cap, window, seq: 0 });
    Some((ret, 0, cut))
}

/// silentdrop.py `is_drop` (19): an assistant `end_turn` row with no tool_use, text or thinking block — and output
/// tokens spent, so the completion is empty rather than merely quiet. A `usage.output_tokens` that does not read as
/// a number is not a drop (`int()`'s `TypeError`/`ValueError` is caught as `False`).
pub(crate) fn is_drop(record: &Map<String, Value>) -> bool {
    if record.get("type").and_then(Value::as_str) != Some("assistant") || pytext::py_truthy(record.get("isSidechain")) {
        return false;
    }
    let Some(msg) = record.get("message").filter(|m| m.is_object()) else { return false };
    if msg.get("stop_reason").and_then(Value::as_str) != Some("end_turn") {
        return false;
    }
    for block in msg.get("content").and_then(Value::as_array).into_iter().flatten() {
        match block.get("type").and_then(Value::as_str) {
            Some("tool_use") => return false,
            Some("text") if !block.get("text").and_then(Value::as_str).unwrap_or("").trim().is_empty() => return false,
            Some("thinking") if !block.get("thinking").and_then(Value::as_str).unwrap_or("").trim().is_empty() => return false,
            _ => {}
        }
    }
    match msg.get("usage").and_then(|u| u.get("output_tokens")).unwrap_or(&Value::Null) {
        Value::Bool(true) => true,
        Value::Number(n) => n.as_f64().is_some_and(|t| t.trunc() > 0.0),
        _ => false,
    }
}

/// silentdrop.py `followed_by_nudge` (40): within the `lookahead` lines after `index`, the no-visible-output nudge,
/// before any assistant text answers for the drop. A line that does not read as JSON is skipped, as a `json.loads`
/// failure is; a tail shorter than the window simply ends it.
pub(crate) fn followed_by_nudge(lines: &[String], index: usize, lookahead: usize) -> bool {
    let start = index.saturating_add(1);
    let end = start.saturating_add(lookahead).min(lines.len());
    for line in lines.get(start..end).unwrap_or(&[]) {
        if line.contains("no visible output") {
            return true;
        }
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
        let answered = row.get("type").and_then(Value::as_str) == Some("assistant")
            && row.get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
                .is_some_and(|blocks| {
                    blocks.iter().any(|b| {
                        b.get("type").and_then(Value::as_str) == Some("text")
                            && !b.get("text").and_then(Value::as_str).unwrap_or("").trim().is_empty()
                    })
                });
        if answered {
            return false;
        }
    }
    false
}

/// silentdrop.py `finding` (121) over the whole tail (`scan` passes an unbounded `recent`): the stamp of the newest
/// empty completion a nudge follows, or `None` when the tail holds none.
fn silent_drop_finding(lines: &[String], lookahead: usize) -> Option<String> {
    let mut newest: Option<String> = None;
    for (index, line) in lines.iter().enumerate() {
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
        if is_drop(&row) && followed_by_nudge(lines, index, lookahead) {
            newest = Some(pytext::py_str(row.get("timestamp")));
        }
    }
    newest
}

fn error_record_text(record: &Map<String, Value>) -> String {
    let content = record.get("message").and_then(|m| m.get("content"));
    let text = match content {
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.is_object())
            .map(|b| if pytext::py_truthy(b.get("text")) { pytext::py_str(b.get("text")) } else { String::new() })
            .collect::<Vec<_>>()
            .join(" "),
        other if pytext::py_truthy(other) => pytext::py_str(other),
        _ => String::new(),
    };
    clip(&one_line(&text), 160)
}

fn turn_ending_with_streak(lines: &[String]) -> Option<(f64, String, usize)> {
    let mut newest: Option<(f64, String, String)> = None;
    let mut streak: usize = 0;
    for line in lines.iter().rev() {
        let Ok(Value::Object(record)) = serde_json::from_str::<Value>(line) else { continue };
        let kind = record.get("type").and_then(Value::as_str);
        if !matches!(kind, Some("assistant" | "user")) || pytext::py_truthy(record.get("isSidechain")) {
            continue;
        }
        if newest.is_none() {
            if kind != Some("assistant") || !pytext::py_truthy(record.get("isApiErrorMessage")) {
                return None;
            }
            let at = record
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339)
                .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)?;
            let text = error_record_text(&record);
            let sig = state::api_error_signature(&text);
            newest = Some((at, text, sig));
            streak = 1;
            continue;
        }
        if kind == Some("user") {
            continue;
        }
        if !pytext::py_truthy(record.get("isApiErrorMessage")) {
            break;
        }
        let sig = state::api_error_signature(&error_record_text(&record));
        let target_sig = &newest.as_ref().unwrap().2;
        if !target_sig.is_empty() && sig == *target_sig {
            streak += 1;
        } else {
            break;
        }
    }
    newest.map(|(at, text, _)| (at, text, streak))
}

// ---------------------------------------------------------------------------------------------
// The pane's own text.
// ---------------------------------------------------------------------------------------------

/// harnesses.py `keyed(home, key, word)` (221-228): the value of `word`'s non-empty `word=value` entry, the last winning.
fn keyed(words: &[String], word: &str) -> Option<String> {
    words.iter().rev().find_map(|w| w.split_once('=').filter(|(n, v)| n.trim() == word && !v.trim().is_empty()).map(|(_, v)| v.trim().to_owned()))
}

const TREE_HOPS: usize = 64;

/// One process's (ppid, starttime ticks) from `<proc>/<pid>/stat`, or None once it is gone.
fn proc_stat(proc_root: &Path, pid: i64) -> Option<(i64, u64)> {
    let raw = std::fs::read(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    let fields: Vec<&str> = raw.get(raw.rfind(')')? + 2..)?.split_whitespace().collect();
    Some((fields.get(1)?.parse().ok()?, fields.get(19)?.parse().ok()?))
}

fn proc_cmdline(proc: &dyn ProcFs, pid: i64) -> String {
    i32::try_from(pid).map_err(std::io::Error::other).and_then(|pid| proc.file(pid, "cmdline"))
        .map(|raw| String::from_utf8_lossy(&raw).replace('\0', " ").split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
}

fn call_sh_end(command: &str) -> Option<usize> {
    crate::wake::waiters::wrapper_end(command)
}

fn gate_join(command: &str) -> bool {
    const WORDS: &str = "fab gate --join";
    command.match_indices(WORDS).any(|(at, _)| {
        let before = command[..at].chars().next_back().is_none_or(char::is_whitespace);
        let after = command[at + WORDS.len()..].chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        before && after
    })
}

/// ({ppid: [pid]}, {pid: ppid}): one pass over a process table.
type ProcTable = (BTreeMap<i64, Vec<i64>>, BTreeMap<i64, i64>);

/// Whether a /proc read failed because the process, or its open file, is gone.
pub(crate) fn gone(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(3) // ESRCH: it ended between the open and the read
}

fn children_map(proc: &dyn ProcFs) -> Option<(ProcTable, Vec<i64>)> {
    let (mut children, mut ppids): ProcTable = (BTreeMap::new(), BTreeMap::new());
    let mut unread = Vec::new();
    for name in proc.list().ok()? {
        let Ok(pid) = name.parse::<i32>() else { continue };
        match proc.stat(pid) {
            Ok(Some(stat)) => {
                children.entry(i64::from(stat.ppid)).or_default().push(i64::from(pid));
                ppids.insert(i64::from(pid), i64::from(stat.ppid));
            }
            Ok(None) => {}
            Err(e) if gone(&e) => {}
            Err(_) => unread.push(i64::from(pid)),
        }
    }
    Some(((children, ppids), unread))
}

fn pane_tree(children: &BTreeMap<i64, Vec<i64>>, leader: i64) -> BTreeSet<i64> {
    let (mut tree, mut todo) = (BTreeSet::from([leader]), vec![(leader, 0)]);
    while let Some((pid, depth)) = todo.pop() {
        if depth < TREE_HOPS {
            for child in children.get(&pid).into_iter().flatten() {
                if tree.insert(*child) {
                    todo.push((*child, depth + 1));
                }
            }
        }
    }
    tree
}

const CALL_HEAD: usize = 120;

fn proven_waiter(proc: &dyn ProcFs, pid: i64) -> bool {
    use crate::wake::waiters;
    let Ok(pid) = i32::try_from(pid) else { return false };
    let life = || proc.stat(pid).ok().flatten().map(|s| s.starttime);
    let owned = proc.owned(pid).map_err(|e| e.to_string());
    let before = life();
    let argv = proc.file(pid, "cmdline").map(|raw| waiters::argv_of(&raw)).map_err(|e| e.to_string());
    let env = || proc.file(pid, "environ").map(|raw| waiters::env_of(&raw)).map_err(|e| e.to_string());
    matches!(waiters::prove(owned, before, life(), argv, env), waiters::Proven::Waiter { .. })
}

/// Result of walking a single root PID's descendant tree through `/proc/<pid>/task/<tid>/children`.
enum TaskTree {
    /// Kernel `task/<tid>/children` lists answered the whole subtree without scanning unrelated PIDs.
    Ready(ProcTable),
    /// `task/` or `task/<tid>/children` is unavailable on this `proc_root` (synthetic test tree or kernel
    /// without `CONFIG_PROC_CHILDREN`); caller falls back to full `children_map(proc_root)`.
    Unsupported,
    /// A live descendant's `task/` or `children` failed to read with a non-gone error; fail closed.
    Unreadable,
}

/// Walk only `root`'s descendants via `/proc/<pid>/task/<tid>/children`, bounded by `TREE_HOPS` depth
/// and `TASK_TREE_MAX_PIDS` nodes. Avoids reading all `/proc/*/stat` files (~450 KiB on the hub) on
/// every `open_tool` / `open_calls` check.
fn descendant_tree_from_tasks(proc_root: &Path, root: i64) -> TaskTree {
    const TASK_TREE_MAX_PIDS: usize = 4096;
    let root_task_dir = proc_root.join(root.to_string()).join("task");
    if let Err(e) = std::fs::read_dir(&root_task_dir) {
        return if gone(&e) { TaskTree::Unsupported } else { TaskTree::Unreadable };
    }
    let (mut children, mut ppids): ProcTable = (BTreeMap::new(), BTreeMap::new());
    let mut seen = BTreeSet::from([root]);
    let mut todo = std::collections::VecDeque::from([(root, 0usize)]);
    let mut saw_children_file = false;

    while let Some((pid, depth)) = todo.pop_front() {
        let task_dir = proc_root.join(pid.to_string()).join("task");
        let entries = match std::fs::read_dir(&task_dir) {
            Ok(rd) => rd,
            Err(e) if gone(&e) => continue,
            Err(_) => return TaskTree::Unreadable,
        };
        let mut kids = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else { continue };
            let ch_path = entry.path().join("children");
            // fail-open-allow: non-gone errors fail closed via TaskTree::Unreadable; NotFound/ESRCH skips an exited thread or falls back to children_map when saw_children_file stays false
            match std::fs::read_to_string(&ch_path) {
                Ok(text) => {
                    saw_children_file = true;
                    kids.extend(text.split_whitespace().filter_map(|w| w.parse::<i64>().ok()));
                }
                Err(e) if gone(&e) => {}
                Err(_) => return TaskTree::Unreadable,
            }
        }
        kids.sort_unstable();
        kids.dedup();
        if !kids.is_empty() {
            for &kid in &kids {
                ppids.entry(kid).or_insert(pid);
                if depth < TREE_HOPS && seen.len() < TASK_TREE_MAX_PIDS && seen.insert(kid) {
                    todo.push_back((kid, depth + 1));
                }
            }
            children.insert(pid, kids);
        }
    }

    if !saw_children_file {
        return TaskTree::Unsupported;
    }
    TaskTree::Ready((children, ppids))
}

/// The tree of process `pid`: who each process started, and the command line of each below it. None when the process table
/// does not list, or a process in the tree still runs and its stat or its command does not read (an unread answer, never
/// none).
fn tree_lines(proc: &dyn ProcFs, pid: i64) -> Option<(ProcTable, BTreeMap<i64, String>)> {
    let (children, parent) = match proc.root_hint().map(|root| descendant_tree_from_tasks(root, pid)) {
        Some(TaskTree::Ready(table)) => table,
        Some(TaskTree::Unreadable) => return None,
        Some(TaskTree::Unsupported) | None => {
            // A process left out of the table for a stat that does not read may be a call of this tree: whose it is nobody can say.
            let (table, unread) = children_map(proc)?;
            if !unread.is_empty() { return None; }
            table
        }
    };
    let tree: Vec<i64> = pane_tree(&children, pid).into_iter().filter(|m| *m != pid).collect();
    // fail-open-allow: it fails closed: any error but a process gone makes the whole answer None, which its callers hold on
    if tree.iter().any(|m| i32::try_from(*m).is_ok_and(|m| proc.file(m, "cmdline").is_err_and(|e| !gone(&e)))) { return None; }
    let lines: BTreeMap<i64, String> = tree.into_iter().map(|m| (m, proc_cmdline(proc, m))).collect();
    Some(((children, parent), lines))
}

pub fn open_calls(proc: &dyn ProcFs, pid: i64) -> Option<Vec<(i64, String)>> {
    let ((children, parent), lines) = tree_lines(proc, pid)?;
    let wrapped: BTreeSet<i64> = lines.iter().filter(|(_, line)| call_sh_end(line).is_some()).map(|(m, _)| *m).collect();
    let mut out = Vec::new();
    for &call in &wrapped {
        let (mut above, mut hops) = (parent.get(&call).copied(), 0);
        while let Some(a) = above.filter(|a| *a != pid && !wrapped.contains(a) && hops <= TREE_HOPS) {
            (above, hops) = (parent.get(&a).copied(), hops + 1);
        }
        if above.is_some_and(|a| wrapped.contains(&a)) {
            continue; // a wrapper under a wrapper is the same call
        }
        if pane_tree(&children, call).into_iter().any(|m| proven_waiter(proc, m)) {
            continue;
        }
        let first = children.get(&call).into_iter().flatten().copied()
            .filter(|m| lines.get(m).is_some_and(|l| !l.is_empty())).min();
        let line = first.and_then(|m| lines.get(&m)).or_else(|| lines.get(&call)).cloned().unwrap_or_default();
        out.push((call, line.chars().take(CALL_HEAD).collect()));
    }
    Some(out)
}

/// Whether the shell command `command` only waits on a fab job, so it may be ended: the job runs on, and the restart's first
/// turn has it waited for again. It waits (`fab test`, `fab job wait`) and all else of it only moves, waits or shows; a text
/// the reader does not follow to its end, a loop, and a job that is cancelled with its client are not. UNKNOWN IS NEVER A WAIT.
pub(crate) fn job_wait(command: &str) -> bool {
    if command.contains("--cancel-on-exit") || command.contains("FAB_CANCEL_ON_EXIT") { return false; }
    let Ok(read) = shell::read_with_config(command, None, &BTreeMap::new(), ShellReadConfig::default()) else { return false };
    if read.unread.is_some() || read.loops > 0 { return false; }
    let mut waits = false;
    for command in &read.commands {
        if command.redirects.iter().any(|(op, target)| op.contains('>') && (target.dynamic || target.text != "/dev/null")) {
            return false;
        }
        let Some(first) = command.words.first() else { continue };
        if first.dynamic { return false; }
        let arg = |i: usize| command.args().get(i).filter(|a| !a.dynamic).map(|a| a.text.as_str());
        match shell::basename(&first.text) {
            "fab" | "fabc-client" => match (arg(0), arg(1)) {
                (Some("test"), _) | (Some("job"), Some("wait")) => waits = true,
                (Some("job"), Some("log" | "get")) => {}
                _ => return false,
            },
            "cd" | "echo" | "printf" | "tail" | "head" | "cat" | "grep" | "set" | "sleep" | "true" => {}
            _ => return false,
        }
    }
    waits
}

/// [`job_wait`] of the command a hub-cost script runs, given as one shell word after the script's path, as agy describes a
/// background task.
pub fn job_task(wrapped: &str) -> bool {
    let Some(end) = call_sh_end(wrapped) else { return false };
    let Ok(read) = shell::read_with_config(&format!("w {}", &wrapped[end..]), None, &BTreeMap::new(), ShellReadConfig::default()) else { return false };
    matches!(&read.commands[..], [w] if read.unread.is_none() && w.words.len() == 2 && !w.words[1].dynamic && job_wait(&w.words[1].text))
}

/// How many tool shells process `pid` runs, when each only waits on a fab job ([`job_wait`]), by the whole command its hub-cost
/// script was given: the script stands as the shell's own process (agy) or under the shell Claude Code starts over it. A
/// proven waiter's tree is the seat's waiter and no call. None when one does more, stands under no such script, or is of a
/// job cancelled with its client (`FAB_CANCEL_ON_EXIT`); and when the table, a command or an environment does not read.
pub fn job_calls(proc: &dyn ProcFs, pid: i64) -> Option<usize> {
    let ((children, _), lines) = tree_lines(proc, pid)?;
    // Some(whether it only waits) for a process that runs a hub-cost script over one command.
    let script = |at: i64| -> Option<bool> {
        let at = i32::try_from(at).ok()?;
        let argv = proc.file(at, "cmdline").ok()?;
        let words: Vec<String> = argv.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect();
        let [_, path, command] = &words[..] else { return None };
        if crate::working::script_end(path) != Some(path.len()) { return None; }
        let env = proc.file(at, "environ").ok();
        Some(env.is_some_and(|env| !env.split(|b| *b == 0).any(|word| word.starts_with(b"FAB_CANCEL_ON_EXIT="))) && job_wait(command))
    };
    let (mut todo, mut seen, mut calls) = (vec![pid], BTreeSet::from([pid]), 0);
    while let Some(at) = todo.pop() {
        for &child in children.get(&at).into_iter().flatten() {
            if !seen.insert(child) { continue; }
            if !lines.get(&child).is_some_and(|line| crate::working::tool_shell(line)) {
                todo.push(child);
                continue;
            }
            let tree = pane_tree(&children, child);
            if tree.iter().any(|&m| proven_waiter(proc, m)) { continue; }
            let scripts: Vec<bool> = tree.iter().filter_map(|&m| script(m)).collect();
            if scripts.is_empty() || !scripts.iter().all(|&waits| waits) { return None; }
            calls += 1;
        }
    }
    Some(calls)
}

pub fn open_tool(proc_root: &Path, leader: Option<i64>, now: f64, bar: f64) -> Option<(i64, f64, String)> {
    let leader = leader.filter(|l| *l > 0)?;
    if bar.is_nan() || bar <= 0.0 {
        return None;
    }
    let proc = crate::census::RealProc { root: proc_root.to_path_buf() };
    let (children, ppids) = match descendant_tree_from_tasks(proc_root, leader) {
        TaskTree::Ready(table) => table,
        TaskTree::Unreadable => return None,
        TaskTree::Unsupported => children_map(&proc)?.0,
    };
    let matched: BTreeSet<i64> = pane_tree(&children, leader).into_iter().filter(|pid| {
        let command = proc_cmdline(&proc, *pid);
        call_sh_end(&command).is_some() || gate_join(&command)
    }).collect();
    let outer: Vec<i64> = matched.iter().copied().filter(|pid| !ppids.get(pid).is_some_and(|p| matched.contains(p)))
        .filter(|pid| !pane_tree(&children, *pid).into_iter().any(|m| proven_waiter(&proc, m))).collect();
    let [pid] = outer[..] else { return None };
    let (_, ticks) = proc_stat(proc_root, pid)?;
    let held = now - crate::census::started_at(proc_root, ticks)?;
    if held < bar {
        return None;
    }
    let command = proc_cmdline(&proc, pid);
    let head = call_sh_end(&command).map_or(command.as_str(), |end| command[end..].trim());
    let head = if head.is_empty() { "shell" } else { head };
    Some((pid, held, head.chars().take(160).collect()))
}

/// state.py `progress_text` (293): a pane tail with its spinner glyphs (`_SPINNER`) dropped, each counted span (`_COUNTED`: `12s`, `3.5k`, `40%`, `250 ms`, not followed by a letter) read as `#` and each run of `#`s (`_RUN`) as one, blank lines left out: two reads of a pane that only redrew are equal.
pub fn progress_text(tail: &str) -> String {
    let spinner = state::is_spinner_glyph;
    // Nd only (Python `str.isdecimal`): `char::is_numeric` also takes fractions and Roman numerals, which `\d` does not.
    let digit = |c: char| c.is_ascii_digit() || (c.is_numeric() && !c.is_ascii() && unicode_decimal(c));
    let mut out: Vec<String> = Vec::new();
    for line in tail.lines() {
        let chars: Vec<char> = line.chars().filter(|c| !spinner(*c)).collect();
        // _COUNTED
        let mut counted: Vec<char> = Vec::with_capacity(chars.len());
        let mut i = 0;
        while i < chars.len() {
            // Python's `\d` is any Unicode decimal digit: a CLI that draws its timer in full-width digits redraws too.
            if digit(chars[i]) {
                let mut j = i;
                while j < chars.len() && digit(chars[j]) {
                    j += 1;
                }
                if j + 1 < chars.len() && matches!(chars[j], '.' | ',') && digit(chars[j + 1]) {
                    j += 1;
                    while j < chars.len() && digit(chars[j]) {
                        j += 1;
                    }
                }
                let mut k = j;
                while k < chars.len() && chars[k].is_whitespace() {
                    k += 1;
                }
                let unit_end = if chars.get(k) == Some(&'m') && chars.get(k + 1) == Some(&'s') {
                    Some(k + 2)
                } else if chars.get(k).is_some_and(|c| "hmsk%".contains(*c)) {
                    Some(k + 1)
                } else {
                    None
                };
                if let Some(end) = unit_end.filter(|end| !chars.get(*end).is_some_and(char::is_ascii_alphabetic)) {
                    counted.push('#');
                    i = end;
                    continue;
                }
            }
            counted.push(chars[i]);
            i += 1;
        }
        // _RUN
        let mut ran = String::with_capacity(counted.len());
        let mut i = 0;
        while i < counted.len() {
            if counted[i] == '#' {
                let mut last = i;
                let mut k = i + 1;
                loop {
                    while k < counted.len() && counted[k].is_whitespace() {
                        k += 1;
                    }
                    if counted.get(k) == Some(&'#') {
                        last = k;
                        k += 1;
                    } else {
                        break;
                    }
                }
                ran.push('#');
                i = last + 1;
                continue;
            }
            ran.push(counted[i]);
            i += 1;
        }
        let kept = ran.trim_end();
        if !kept.trim().is_empty() {
            out.push(kept.to_owned());
        }
    }
    out.join("\n")
}

/// A non-ASCII Unicode decimal digit (general category Nd) in the scripts a terminal draws timers in: full-width, Arabic-Indic,
/// Extended Arabic-Indic, Devanagari, Bengali, Thai and mathematical digits. Each block is ten code points from its zero.
fn unicode_decimal(c: char) -> bool {
    const ZEROS: [u32; 9] = [0xFF10, 0x0660, 0x06F0, 0x0966, 0x09E6, 0x0E50, 0x1D7CE, 0x1D7D8, 0x1D7E2];
    let code = c as u32;
    ZEROS.iter().any(|zero| (*zero..zero + 10).contains(&code)) || (0x1D7EC..0x1D800).contains(&code)
}

/// state.py `progress_path`: the spinner-stall clock's one file.
pub fn progress_path(global: &Path) -> PathBuf {
    global.join(".state").join("pane-progress.json")
}

fn epoch_iso(at: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map_or_else(|| "?".into(), |t| t.format_utc_seconds())
}

/// Run `f` over the clock's document under its file lock, writing it back when `f` says it changed. A lock or a write
/// that fails is no write: the clock under-reads a stall, never over-reads it.
// writes: fleet's own
fn with_progress(global: &Path, f: impl FnOnce(&mut Map<String, Value>) -> bool) -> Map<String, Value> {
    let path = progress_path(global);
    let mut lock = path.as_os_str().to_os_string();
    lock.push(".lock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let guard = path.parent().and_then(|dir| std::fs::create_dir_all(dir).ok())
        .and_then(|()| fleetd_infra::fs::LockGuard::exclusive_until(Path::new(&lock), deadline, std::time::Duration::from_millis(10)).ok());
    let mut doc = fleetd_infra::fs::read_regular(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned()).unwrap_or_default();
    if f(&mut doc) && guard.is_some() {
        if let Ok(bytes) = serde_json::to_vec(&Value::Object(doc.clone())) {
            let _ = fleetd_infra::fs::replace_atomic(&path, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
        }
    }
    doc
}

/// state.py `pane_progress` (309): (seconds, since) this seat's pane has shown nothing new (`progress_text` unchanged)
/// and the instant it last did. The first read of a seat or of a new pane starts the clock at that read, so a stall is
/// read across reads, never guessed from one.
pub fn pane_progress(global: &Path, seat: &str, handle: &str, tail: &str, now: f64) -> (f64, f64) {
    let (still, since, _) = hold_progress(global, seat, handle, &progress_text(tail), now);
    (still, since)
}

/// [`pane_progress`] over `text` as given: (seconds held, since, whether this pane's clock held a different text).
fn hold_progress(global: &Path, seat: &str, handle: &str, text: &str, now: f64) -> (f64, f64, bool) {
    let digest = fleetd_infra::crypto::sha256_hex(text.as_bytes())[..24].to_owned();
    let (mut held_since, mut moved) = (None, false);
    with_progress(global, |doc| {
        let held = doc.get(seat).and_then(Value::as_object);
        let since = held.and_then(|h| h.get("since")).filter(|v| !v.is_boolean()).and_then(Value::as_f64);
        let pane = held.is_some_and(|h| h.get("handle").and_then(Value::as_str) == Some(handle));
        let same = pane && held.is_some_and(|h| h.get("digest").and_then(Value::as_str) == Some(digest.as_str()));
        if let (true, Some(at)) = (same, since.filter(|at| *at <= now)) {
            held_since = Some(at);
            return false;
        }
        moved = pane && !same;
        doc.insert(seat.to_owned(), serde_json::json!({"handle": handle, "digest": digest, "since": now}));
        true
    });
    held_since.map_or((0.0, now, moved), |at| (now - at, at, false))
}

/// The row of a busy spinner in a pane tail's live window (its last [`LOST_TAIL_LINES`] non-blank rows): the last row
/// that starts with a spinner glyph (crate::state::is_spinner_glyph) and shows a counted span (an elapsed timer, a token
/// count: [`progress_text`]'s `#`), its glyphs dropped and its spaces collapsed.
pub fn busy_spinner(tail: &str) -> Option<String> {
    let kept: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
    kept[kept.len().saturating_sub(LOST_TAIL_LINES)..]
        .iter()
        .rev()
        .find(|row| row.trim_start().chars().next().is_some_and(state::is_spinner_glyph) && progress_text(row).contains('#'))
        .map(|row| clip(&row.chars().filter(|c| !state::is_spinner_glyph(*c)).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" "), 200))
}

/// A pane tail as the quiet-spinner clock compares it: spinner glyphs dropped, each row's spaces collapsed, blank rows
/// left out, every timer and counter KEPT, so a redrawn glyph is no change and an advanced timer is one.
fn screen_text(tail: &str) -> String {
    let rows = tail.lines().map(|l| l.chars().filter(|c| !state::is_spinner_glyph(*c)).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" "));
    let kept: Vec<String> = rows.filter(|r| !r.is_empty()).collect();
    format!("quiet-spinner\n{}", kept.join("\n"))
}

/// state.py `clear_pane_progress` (329): an observed between-turn boundary ends the prior turn's progress clock.
pub fn clear_pane_progress(global: &Path, seat: &str) {
    with_progress(global, |doc| doc.remove(seat).is_some());
}

/// state.py `held_subagent` (262): (age s, the line) when a Devin pane says one foreground subagent holds its turn.
pub fn held_subagent(tail: &str) -> Option<(i64, String)> {
    let kept: Vec<&str> = tail.lines().filter(|l| !l.trim().is_empty()).collect();
    let live = kept[kept.len().saturating_sub(LOST_TAIL_LINES)..].join("\n");
    let head = "Subagent running";
    let mut from = 0;
    while let Some(at) = live[from..].find(head) {
        let start = from + at;
        let mut rest = &live[start + head.len()..];
        let mut ok = true;
        for part in ["\u{b7}", "Ctrl+B to run in background", "\u{b7}"] {
            rest = rest.trim_start();
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            rest = rest.trim_start();
            let (mut span, mut seen) = (0i64, false);
            for (unit, factor) in [('d', 86_400), ('h', 3_600), ('m', 60), ('s', 1)] {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                if !digits.is_empty() && rest[digits.len()..].starts_with(unit) {
                    span += digits.parse::<i64>().unwrap_or(0) * factor;
                    seen = true;
                    rest = &rest[digits.len() + 1..];
                    if unit != 's' {
                        rest = rest.trim_start();
                    }
                }
            }
            if !seen {
                return None;
            }
            let end = live[start..].find('\n').map_or(live.len(), |e| start + e);
            return Some((span, live[start..end].split_whitespace().collect::<Vec<_>>().join(" ")));
        }
        from = start + 1;
    }
    None
}

pub fn index_beacons(dir: &Path) -> BeaconIndex {
    let now_ns = fleetd_infra::time::unix_now_ns()
        .map_or(0, |ns| ns.clamp(0, i128::from(i64::MAX)) as i64);
    index_beacons_at(dir, now_ns)
}

fn index_beacons_at(dir: &Path, now_ns: i64) -> BeaconIndex {
    let stamp = dir_stamp_at(dir, now_ns);
    if let Some((ref key, true)) = stamp {
        if let Ok(guard) = BEACON_INDEX_CACHE.get_or_init(Default::default).lock() {
            if let Some((held, index)) = guard.get(dir) {
                if held == key {
                    return Ok(index.clone());
                }
            }
        }
    }
    #[cfg(test)]
    BEACON_INDEX_READDIRS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut guard) = BEACON_INDEX_CACHE.get_or_init(Default::default).lock() {
                guard.remove(dir);
            }
            return Ok(BTreeMap::new());
        }
        Err(e) => return Err(format!("{} would not list ({e})", dir.display())),
    };
    let mut index: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some((seat_prefix, pid)) = name.strip_suffix(".json").and_then(|s| s.rsplit_once('.')) {
            if !seat_prefix.is_empty() && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) {
                index.entry(seat_prefix.to_owned()).or_default().push(entry.path());
            }
        }
    }
    if let Some((key, true)) = stamp {
        if let Ok(mut guard) = BEACON_INDEX_CACHE.get_or_init(Default::default).lock() {
            if guard.len() >= BEACON_INDEX_CACHE_CAP && !guard.contains_key(dir) {
                guard.clear();
            }
            guard.insert(dir.to_path_buf(), (key, index.clone()));
        }
    }
    Ok(index)
}

fn rearm_gap_paths(paths: &[PathBuf], now: f64, bound: f64) -> Option<f64> {
    let mut newest: Option<(f64, bool)> = None;
    for path in paths {
        let stamp = file_stamp(path);
        let parsed = if let Some((ref key, true)) = stamp {
            let cached = BEACON_CACHE.get_or_init(Default::default).lock().ok().and_then(|g| {
                g.get(path).filter(|(held, _)| held == key).map(|(_, v)| *v)
            });
            match cached {
                Some(hit) => hit,
                None => {
                    let v = match facts::read_json(path) {
                        Source::Read(row) => {
                            let once = matches!(row.get("ended_how").and_then(Value::as_str), Some("once" | "warm-expiry"));
                            row.get("ended").filter(|v| !v.is_boolean()).and_then(facts::num).map(|ended| (ended, once))
                        }
                        _ => None,
                    };
                    if let Ok(mut guard) = BEACON_CACHE.get_or_init(Default::default).lock() {
                        if guard.len() >= BEACON_CACHE_CAP && !guard.contains_key(path) {
                            guard.clear();
                        }
                        guard.insert(path.clone(), (*key, v));
                    }
                    v
                }
            }
        } else {
            match facts::read_json(path) {
                Source::Read(row) => {
                    let once = matches!(row.get("ended_how").and_then(Value::as_str), Some("once" | "warm-expiry"));
                    row.get("ended").filter(|v| !v.is_boolean()).and_then(facts::num).map(|ended| (ended, once))
                }
                _ => None,
            }
        };
        if let Some((ended, once)) = parsed {
            let end = (now - ended, once);
            if newest.is_none_or(|n| end.0 < n.0 || (end.0 == n.0 && !end.1 && n.1)) {
                newest = Some(end);
            }
        }
    }
    newest.filter(|(a, once)| *once && *a <= bound).map(|(a, _)| a.max(0.0))
}

/// state.py `_rearm_gap` (1324) over the beacon registry's rows `<seat>.<pid>.json`: the age of the seat's NEWEST wait end
/// when it is a `once`/`warm-expiry` no older than `bound` (a newer or equal-age other end vetoes it). Err when the registry will
/// not list (an absent one is empty). A walk lists the registry once ([`index_beacons`]) and asks this per seat.
pub fn rearm_gap(beacons: &BeaconIndex, seat: &str, now: f64, bound: f64) -> Result<Option<f64>, String> {
    if bound <= 0.0 {
        return Ok(None);
    }
    let index = beacons.as_ref().map_err(String::clone)?;
    Ok(index.get(&seat.to_lowercase()).and_then(|paths| rearm_gap_paths(paths, now, bound)))
}

// ---------------------------------------------------------------------------------------------
// The proxy watch and the stated-usage ledger.
// ---------------------------------------------------------------------------------------------

/// state.py `_watched` (1341): the watch's doc and each seat it watches by route.
#[derive(Debug, Clone)]
pub struct Watched {
    pub doc: Result<Rows, String>,
    pub seats: BTreeMap<String, Vec<(String, Rows)>>,
}

impl Watched {
    pub fn read(path: &Path) -> Watched {
        let stamp = file_stamp(path);
        if let Some((ref key, true)) = stamp {
            if let Ok(guard) = WATCHED_CACHE.get_or_init(Default::default).lock() {
                if let Some((held, cached)) = guard.get(path) {
                    if held == key {
                        return cached.clone();
                    }
                }
            }
        }
        let doc = match facts::read_json(path) {
            Source::Unread(why) => return Watched { doc: Err(why), seats: BTreeMap::new() },
            Source::Read(Value::Object(doc)) => doc,
            _ => Rows::new(),
        };
        let mut seats: BTreeMap<String, Vec<(String, Rows)>> = BTreeMap::new();
        if let Some(upstream) = doc.get("upstream").and_then(Value::as_object) {
            for (route, family) in upstream {
                if let Some(members) = family.get("seats").and_then(Value::as_object) {
                    for (name, entry) in members {
                        if let Some(entry) = entry.as_object() {
                            seats.entry(name.clone()).or_default().push((route.clone(), entry.clone()));
                        }
                    }
                }
            }
        }
        let watched = Watched { doc: Ok(doc), seats };
        if let Some((key, true)) = stamp {
            if let Ok(mut guard) = WATCHED_CACHE.get_or_init(Default::default).lock() {
                if guard.len() >= WATCHED_CACHE_CAP && !guard.contains_key(path) {
                    if let Some(victim) = guard.keys().next().cloned() {
                        guard.remove(&victim);
                    }
                }
                guard.insert(path.to_path_buf(), (key, watched.clone()));
            }
        }
        watched
    }
}

#[derive(Debug, Clone)]
struct Stated {
    family: String,
    family_said: String,
    account: String,
    window: String,
    used_pct: f64,
    resets_at: Option<f64>,
    read_at: f64,
    source: String,
    by: String,
    seats: Vec<String>,
    /// The row's own note: the proxy wall's words (the provider's answer and its reset) ride here.
    note: Option<String>,
}

/// usagestated.py `load`: the ledger's clean rows.
pub const ENGINE_HELD: &str = "engine_held";

pub fn engine_held(record: &Rows, now: f64) -> Option<String> {
    let held = record.get(ENGINE_HELD)?.as_object()?;
    let because = held.get("because").and_then(Value::as_str).map(str::trim).filter(|b| !b.is_empty())?;
    let until = held.get("until").filter(|v| !v.is_boolean()).and_then(facts::num);
    if until.is_some_and(|u| u <= now) {
        return None;
    }
    let since = held.get("at").filter(|v| !v.is_boolean()).and_then(facts::num).map(|at| format!(" since {}", epoch_iso(at))).unwrap_or_default();
    let until = until.map(|u| format!(", until {}", epoch_iso(u))).unwrap_or_default();
    let by = held.get("by").and_then(Value::as_str).filter(|b| !b.is_empty()).map(|b| format!("; stated by {b}")).unwrap_or_default();
    Some(format!("its engine holds its turn{since}{until}: {}{by}", clip(because, 200)))
}

fn stated_rows(path: &Path) -> Vec<Stated> {
    let stamp = file_stamp(path);
    if let Some((ref key, true)) = stamp {
        if let Ok(guard) = STATED_CACHE.get_or_init(Default::default).lock() {
            if let Some((held, cached)) = guard.get(path) {
                if held == key {
                    return cached.clone();
                }
            }
        }
    }
    let Ok(raw) = fleetd_infra::fs::read_regular(path) else { return Vec::new() }; // fail-open-allow: usagestated.load answers no rows for a ledger that will not read
    let rows: Vec<Stated> = String::from_utf8_lossy(&raw)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        .filter_map(|v| stated_clean(&v))
        .collect();
    if let Some((key, true)) = stamp {
        if let Ok(mut guard) = STATED_CACHE.get_or_init(Default::default).lock() {
            if guard.len() >= STATED_CACHE_CAP && !guard.contains_key(path) {
                if let Some(victim) = guard.keys().next().cloned() {
                    guard.remove(&victim);
                }
            }
            guard.insert(path.to_path_buf(), (key, rows.clone()));
        }
    }
    rows
}

fn stated_epoch(v: Option<&Value>) -> Option<f64> {
    if let Some(n) = v.filter(|v| !v.is_boolean()).and_then(facts::num) {
        return Some(n);
    }
    v.and_then(Value::as_str).filter(|t| !t.trim().is_empty()).and_then(|t| fleetd_infra::time::parse_ts_epoch(t.trim()))
}

/// usagestated.py `_clean`.
fn stated_clean(row: &Value) -> Option<Stated> {
    let row = row.as_object()?;
    let window = row.get("window").and_then(Value::as_str)?.trim().to_lowercase().replace(' ', "");
    let window = match window.as_str() {
        "5h" | "5-hour" | "5hour" | "rolling" | "session" => "5h",
        "daily" | "day" | "1d" | "24h" => "daily",
        "weekly" | "week" | "7d" => "weekly",
        "monthly" | "month" | "30d" => "monthly",
        _ => return None,
    };
    let used = row.get("used_pct").filter(|v| !v.is_boolean()).and_then(facts::num)?;
    let read_at = stated_epoch(row.get("read_at"))?;
    let said = pytext::py_str(row.get("family"));
    let word = if pytext::py_truthy(row.get("family")) { said.trim().to_lowercase() } else { String::new() };
    let family = if word == "claude" { "anthropic".to_owned() } else { word };
    let account = if pytext::py_truthy(row.get("account")) { pytext::py_str(row.get("account")).trim().to_owned() } else { String::new() };
    if family.is_empty() || account.is_empty() {
        return None;
    }
    let seats = row.get("seats").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
    Some(Stated {
        family,
        family_said: said,
        account,
        window: window.to_owned(),
        used_pct: used,
        resets_at: stated_epoch(row.get("resets_at")),
        read_at,
        source: if pytext::py_truthy(row.get("source")) { pytext::py_str(row.get("source")) } else { "owner".to_owned() },
        by: if pytext::py_truthy(row.get("by")) { pytext::py_str(row.get("by")) } else { "?".to_owned() },
        seats,
        note: row.get("note").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty()).map(str::to_owned),
    })
}

/// The proxy wall's writer tag (fleetd-planner proxywall `BY`), whose note a stated line carries.
const PROXYWALL_BY: &str = "proxywall";

/// usagestated.py `seat_wall`.
fn seat_wall(rows: &[Stated], seat: &str, now: f64, wall_pct: f64, ttl: f64, clear_at: Option<f64>) -> Option<Stated> {
    let mut newest: BTreeMap<(String, String, String), Stated> = BTreeMap::new();
    let mut members: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for r in rows {
        let key = (r.family.clone(), r.account.clone(), r.window.clone());
        if newest.get(&key).is_none_or(|n| r.read_at >= n.read_at) {
            newest.insert(key, r.clone());
        }
        members.entry((r.family.clone(), r.account.clone())).or_default().extend(r.seats.iter().cloned());
    }
    newest
        .into_iter()
        .filter(|((fam, acct, _), r)| {
            r.used_pct >= wall_pct
                && r.resets_at.is_some_and(|at| at > now)
                && now - r.read_at <= ttl
                && members.get(&(fam.clone(), acct.clone())).is_some_and(|m| m.iter().any(|x| x == seat))
                && clear_at.is_none_or(|c| r.read_at >= c)
        })
        .map(|(_, r)| r)
        .max_by(|a, b| (a.resets_at.unwrap_or(0.0), a.read_at).partial_cmp(&(b.resets_at.unwrap_or(0.0), b.read_at)).unwrap_or(std::cmp::Ordering::Equal))
}

/// Python `"%g" % value` for a percent.
fn py_g(v: f64) -> String {
    if !v.is_finite() {
        return format!("{v}");
    }
    if v == v.trunc() && v.abs() < 1e6 {
        return format!("{}", v as i64);
    }
    let int_digits = if v.abs() >= 1.0 { (v.abs().log10().floor() as usize).saturating_add(1) } else { 1 };
    let decimals = 6usize.saturating_sub(int_digits);
    let shown = format!("{v:.decimals$}");
    if shown.contains('.') { shown.trim_end_matches('0').trim_end_matches('.').to_owned() } else { shown }
}

// ---------------------------------------------------------------------------------------------
// Text helpers.
// ---------------------------------------------------------------------------------------------

fn py_repr_opt(text: Option<&str>) -> String {
    text.map_or_else(|| "None".to_owned(), py_repr)
}

/// [`crate::identity`]'s settings lookup over this walk's [`Settings`]: a key that does not read is absent there, as its
/// contract asks.
struct IdentityLookup<'a>(&'a dyn Settings);

impl crate::identity::Settings for IdentityLookup<'_> {
    fn read(&self, key: &str) -> crate::identity::SettingRead {
        match self.0.get(key) {
            Ok(value) => crate::identity::SettingRead::Value(value),
            Err(_) => crate::identity::SettingRead::Absent,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The live pane host reader.
// ---------------------------------------------------------------------------------------------

struct FlightState<T> {
    result: Option<Option<T>>,
    #[cfg(test)]
    waiters: usize,
}

impl<T> FlightState<T> {
    fn new() -> Self {
        Self {
            result: None,
            #[cfg(test)]
            waiters: 0,
        }
    }
}

type FlightSlot<T> = Arc<(Mutex<FlightState<T>>, Condvar)>;
type FlightMap<K, T> = Mutex<BTreeMap<K, (bool, FlightSlot<T>)>>;

/// A leader that unwinds before it answers: its slot leaves the map (so a waiter that wakes leads a fresh read rather
/// than re-finding the dead slot forever) and the slot says "no answer" to every waiter.
struct AbortSlot<'m, K: Ord, T>(&'m FlightMap<K, T>, K, Option<FlightSlot<T>>);
impl<K: Ord, T> Drop for AbortSlot<'_, K, T> {
    fn drop(&mut self) {
        if let Some(slot) = self.2.take() {
            let mut m = self.0.lock().unwrap_or_else(|p| p.into_inner());
            if m.get(&self.1).is_some_and(|(_, s)| Arc::ptr_eq(s, &slot)) { m.remove(&self.1); }
            drop(m);
            let mut st = slot.0.lock().unwrap_or_else(|p| p.into_inner());
            if st.result.is_none() { st.result = Some(None); slot.1.notify_all(); }
        }
    }
}

fn pane_flight<K: Ord + Clone, T: Clone>(map: &FlightMap<K, T>, key: K, fresh: bool, work: impl FnOnce() -> T) -> T {
    loop {
        let (slot, leader) = {
            let mut m = map.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((was_fresh, existing)) = m.get(&key) {
                if !fresh || *was_fresh {
                    (Arc::clone(existing), false)
                } else {
                    let s = Arc::new((Mutex::new(FlightState::new()), Condvar::new()));
                    m.insert(key.clone(), (true, Arc::clone(&s)));
                    (s, true)
                }
            } else {
                let s = Arc::new((Mutex::new(FlightState::new()), Condvar::new()));
                m.insert(key.clone(), (fresh, Arc::clone(&s)));
                (s, true)
            }
        };
        if !leader {
            let mut st = slot.0.lock().unwrap_or_else(|p| p.into_inner());
            #[cfg(test)]
            {
                st.waiters += 1;
            }
            while st.result.is_none() { st = slot.1.wait(st).unwrap_or_else(|p| p.into_inner()); }
            #[cfg(test)]
            {
                st.waiters = st.waiters.saturating_sub(1);
            }
            if let Some(Some(v)) = st.result.as_ref() { return v.clone(); }
            continue;
        }
        let mut guard = AbortSlot(map, key.clone(), Some(Arc::clone(&slot)));
        let res = work();
        slot.0.lock().unwrap_or_else(|p| p.into_inner()).result = Some(Some(res.clone()));
        slot.1.notify_all();
        guard.2 = None;
        return res;
    }
}

/// [`Panes`] over this box's real hosts (`crate::host::host_of`; `None` is the host `detect` finds).
/// Thread-safe per-walk cache: canonicalizes `None` to the detected host name so `None` and `Some("orca")`
/// share one `list()` call, deduplicates in-flight reads, and lets distinct `tail()` calls run in parallel.
pub struct LivePanes<'a> {
    settings: &'a (dyn Settings + Sync),
    default_host: OnceLock<Result<String, String>>,
    lists: FlightMap<String, Result<Vec<Pane>, String>>,
    tails: FlightMap<(String, String, usize), Result<String, String>>,
}

impl<'a> LivePanes<'a> {
    pub fn new(settings: &'a (dyn Settings + Sync)) -> Self {
        Self { settings, default_host: OnceLock::new(), lists: Mutex::new(BTreeMap::new()), tails: Mutex::new(BTreeMap::new()) }
    }

    fn resolve_host(&self, name: Option<&str>) -> Result<String, String> {
        if let Some(name) = name.filter(|n| !n.is_empty()) { return Ok(name.to_owned()); }
        self.default_host
            .get_or_init(|| match crate::host::detect(self.settings) {
                Ok(Some((name, _))) => Ok(name),
                Ok(None) => Err("no pane host is present on this box".to_owned()),
                Err(e) => Err(e.to_string()),
            })
            .clone()
    }
}

impl Panes for LivePanes<'_> {
    fn panes(&self, host: Option<&str>) -> Result<Vec<Pane>, String> {
        let canon = self.resolve_host(host)?;
        pane_flight(&self.lists, canon.clone(), false, || {
            crate::host::host_of(self.settings, &canon).and_then(|h| h.list(None)).map_err(|e| e.to_string())
        })
    }

    fn tail(&self, host: Option<&str>, handle: &str, lines: usize, fresh: bool) -> Result<String, String> {
        let canon = self.resolve_host(host)?;
        let held = !fresh && self.quiet_past_ttl(host, handle);
        pane_flight(&self.tails, (canon.clone(), handle.to_owned(), lines), !held, || {
            crate::host::host_of(self.settings, &canon)
                .and_then(|h| if held { h.tail_held(handle, lines) } else { h.tail(handle, lines) })
                .map_err(|e| e.to_string())
        })
    }
}

impl LivePanes<'_> {
    /// A look may take a held screen (PaneHost::tail_held: Orca's process screen cache, younger than
    /// [`crate::host::PANE_TAIL_TTL_DEFAULT_S`], 60 s) only when this walk's list shows the pane quiet for at least
    /// that long: every screen the cache can hold was then read after the pane's last output, so it is the pane now. A
    /// pane that wrote inside the TTL, one whose host names no last output, or a list that did not read is read now: an
    /// unknown output is never "did not write".
    fn quiet_past_ttl(&self, host: Option<&str>, handle: &str) -> bool {
        let ttl = self.settings.pane_tail_ttl_s();
        let Ok(panes) = self.panes(host) else { return false };
        panes.iter().find(|p| p.handle == handle).and_then(|p| p.last_output_s).is_some_and(|quiet| quiet >= ttl)
    }
}

#[cfg(test)]
mod flight_teeth {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    /// A leader whose host read unwinds must not strand its followers: they wake and lead a fresh read. Before the
    /// cure the dead slot stayed in the map and every follower re-found it and spun forever (a walk worker at 100 % CPU
    /// and a thread::scope that never joins, so /team and /seats hang behind the coalesced walk).
    #[test]
    fn a_panicking_leader_never_strands_its_followers() {
        let map: Arc<FlightMap<u8, u32>> = Arc::new(Mutex::new(BTreeMap::new()));
        let (entered, entered_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel::<()>();
        let m = Arc::clone(&map);
        let leader = std::thread::spawn(move || {
            pane_flight(&m, 1, false, move || -> u32 {
                let _ = entered.send(());
                let _ = release_rx.recv();
                panic!("the host read unwound")
            })
        });
        entered_rx.recv().expect("the leader starts its read");
        let (done, done_rx) = mpsc::channel();
        let m = Arc::clone(&map);
        std::thread::spawn(move || {
            let _ = done.send(pane_flight(&m, 1, false, || 7));
        });
        crate::testwait::until("the follower parks on the leader's slot", || {
            map
                .lock()
                .unwrap()
                .get(&1)
                .is_some_and(|(_, slot)| slot.0.lock().unwrap().waiters > 0)
        });
        let _ = release.send(());
        assert!(leader.join().is_err(), "the leader unwound");
        assert_eq!(done_rx.recv_timeout(Duration::from_secs(5)), Ok(7), "the follower leads a fresh read once the leader unwinds");
    }

    #[test]
    fn progress_text_drops_the_spinner_and_counters_but_keeps_new_words() {
        let a = "\u{280b} Thinking\u{2026} (12s \u{b7} 3.4k tokens \u{b7} esc to interrupt)\n\n> prompt";
        let b = "\u{2819} Thinking\u{2026} (13s \u{b7} 3.5k tokens \u{b7} esc to interrupt)\n> prompt";
        assert_eq!(progress_text(a), progress_text(b));
        assert_eq!(super::progress_text("took 5 min, 40 %"), "took 5 min, #", "a counted span followed by a letter is a word");
        assert_eq!(super::progress_text("1m 30s  2h"), "#");
        assert_eq!(progress_text("Working (\u{ff11}\u{ff12}s)"), progress_text("Working (\u{ff11}\u{ff13}s)"), "a full-width timer is a redraw");
        assert_ne!(progress_text(a), progress_text("\u{280b} Writing file x.rs (14s)\n> prompt"));
    }

    #[test]
    fn the_spinner_stall_clock_holds_across_redraws_and_restarts_on_progress() {
        let global = std::env::temp_dir().join(format!("pane-progress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        assert_eq!(pane_progress(&global, "s", "h1", "\u{280b} Working (1s)", 1000.0), (0.0, 1000.0));
        assert_eq!(pane_progress(&global, "s", "h1", "\u{2819} Working (9m 59s)", 1600.0), (600.0, 1000.0));
        assert_eq!(pane_progress(&global, "s", "h1", "Working: wrote a.rs", 1700.0), (0.0, 1700.0));
        assert_eq!(pane_progress(&global, "s", "h2", "Working: wrote a.rs", 1800.0), (0.0, 1800.0), "a new pane restarts it");
        let doc: Value = serde_json::from_slice(&std::fs::read(progress_path(&global)).unwrap()).unwrap();
        assert_eq!(doc["s"]["since"].as_f64(), Some(1800.0), "the front's seat-events seam reads this instant");
        clear_pane_progress(&global, "s");
        assert_eq!(pane_progress(&global, "s", "h2", "Working: wrote a.rs", 1900.0), (0.0, 1900.0), "cleared at a turn end");
        let _ = std::fs::remove_dir_all(&global);
    }

    /// A fake process table: `btime`, then (pid, ppid, comm, argv, start ticks) rows.
    fn fake_proc(tag: &str, rows: &[(i64, i64, &str, &[&str], u64)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("open-tool-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("stat"), "cpu 0 0 0\nbtime 1000\n").unwrap();
        for (pid, ppid, comm, argv, start) in rows {
            let dir = root.join(pid.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("stat"), format!("{pid} ({comm}) S {ppid} {pid} {pid} 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0 0\n")).unwrap();
            std::fs::write(dir.join("cmdline"), argv.iter().map(|w| format!("{w}\0")).collect::<String>()).unwrap();
            std::fs::write(dir.join("environ"), "").unwrap();
        }
        root
    }

    const CALL: &[&str] = &["/bin/bash", "/g/.state/hooks/.state/hub-cost/scripts/call_9f3a01.sh", "fab", "gate", "--join", "job_1"];
    const JOIN: &[&str] = &["fab", "gate", "--join", "job_1"];

    #[test]
    fn open_tool_names_the_one_old_tool_shell_under_the_pane_leader() {
        let proc = fake_proc("one", &[(100, 1, "devin", &["devin"], 0), (200, 100, "bash", CALL, 0), (300, 200, "fab", JOIN, 10), (400, 300, "cargo", &["cargo", "test"], 20)]);
        assert_eq!(open_tool(&proc, Some(100), 4600.0, 1200.0), Some((200, 3600.0, "fab gate --join job_1".to_owned())));
        assert_eq!(open_tool(&proc, Some(100), 1500.0, 1200.0), None, "younger than the bar");
        assert_eq!(open_tool(&proc, None, 4600.0, 1200.0), None, "a pane with no leader is no reading");
        let two = fake_proc("two", &[(100, 1, "devin", &["devin"], 0), (200, 100, "bash", CALL, 0), (210, 100, "bash", CALL, 0)]);
        assert_eq!(open_tool(&two, Some(100), 4600.0, 1200.0), None, "two shells are not one arrest");
        let _ = std::fs::remove_dir_all(&proc);
        let _ = std::fs::remove_dir_all(&two);
    }

    #[test]
    fn open_tool_walks_wide_shallow_trees_and_bounds_depth_at_tree_hops() {
        let mut rows: Vec<(i64, i64, &str, &[&str], u64)> = vec![
            (100, 1, "devin", &["devin"], 0),
            (200, 100, "worker", &["worker"], 0),
            (300, 100, "worker", &["worker"], 0),
        ];
        for pid in 201..=266 {
            rows.push((pid, 200, "sleep", &["sleep"], 0));
        }
        for pid in 301..=366 {
            rows.push((pid, 300, "sleep", &["sleep"], 0));
        }
        let proc = fake_proc("wide", &rows);
        let set_cmd = |pid: i64, argv: &[&str]| {
            std::fs::write(
                proc.join(pid.to_string()).join("cmdline"),
                argv.iter().map(|w| format!("{w}\0")).collect::<String>(),
            )
            .unwrap();
        };
        set_cmd(201, CALL);
        assert_eq!(
            open_tool(&proc, Some(100), 4600.0, 1200.0),
            Some((201, 3600.0, "fab gate --join job_1".to_owned())),
            "tool shell under branch 200 must be found past >64 shallow descendants"
        );
        set_cmd(201, &["sleep"]);
        set_cmd(301, CALL);
        assert_eq!(
            open_tool(&proc, Some(100), 4600.0, 1200.0),
            Some((301, 3600.0, "fab gate --join job_1".to_owned())),
            "tool shell under branch 300 must be found past >64 shallow descendants"
        );
        set_cmd(201, CALL);
        assert_eq!(
            open_tool(&proc, Some(100), 4600.0, 1200.0),
            None,
            "two tool shells across wide branches must not arrest as one"
        );
        let _ = std::fs::remove_dir_all(&proc);

        let depth = i64::try_from(TREE_HOPS).unwrap();
        let mut chain: Vec<(i64, i64, &str, &[&str], u64)> = vec![(100, 1, "devin", &["devin"], 0)];
        for hop in 1..=depth {
            let argv: &[&str] = if hop == depth { CALL } else { &["sh"] };
            chain.push((100 + hop, 99 + hop, "sh", argv, 0));
        }
        let at_limit = fake_proc("depth-limit", &chain);
        assert_eq!(
            open_tool(&at_limit, Some(100), 4600.0, 1200.0),
            Some((100 + depth, 3600.0, "fab gate --join job_1".to_owned())),
            "a tool shell at exactly TREE_HOPS depth is reached"
        );
        let _ = std::fs::remove_dir_all(&at_limit);

        let mut deeper: Vec<(i64, i64, &str, &[&str], u64)> = vec![(100, 1, "devin", &["devin"], 0)];
        for hop in 1..=depth + 1 {
            let argv: &[&str] = if hop == depth + 1 { CALL } else { &["sh"] };
            deeper.push((100 + hop, 99 + hop, "sh", argv, 0));
        }
        let past_limit = fake_proc("depth-past", &deeper);
        assert_eq!(
            open_tool(&past_limit, Some(100), 4600.0, 1200.0),
            None,
            "a tool shell past TREE_HOPS depth is not reached"
        );
        let _ = std::fs::remove_dir_all(&past_limit);
    }

    struct StreamKeys;
    impl crate::host::Settings for StreamKeys {
        fn get(&self, key: &str) -> Result<Value, String> {
            match key {
                "seats.frame_stale_s" => Ok(serde_json::json!(600)),
                "seats.turn_stall_s" => Ok(serde_json::json!(1200)),
                _ => Err(format!("{key} is not set")),
            }
        }
    }

    /// A pane whose suite output is new on every read: the spinner-stall clock never fires.
    struct Streaming(std::cell::Cell<u32>);
    impl Panes for Streaming {
        fn panes(&self, _host: Option<&str>) -> Result<Vec<Pane>, String> {
            Ok(Vec::new())
        }
        fn tail(&self, _host: Option<&str>, _handle: &str, _lines: usize, _fresh: bool) -> Result<String, String> {
            self.0.set(self.0.get() + 1);
            Ok(format!("Running fab gate --join job_1\ntest suite::case_{} ... ok\n", self.0.get()))
        }
    }

    #[test]
    fn a_devin_turn_held_by_one_streaming_tool_call_reads_jammed() {
        let proc = fake_proc("stream", &[(100, 1, "devin", &["devin"], 0), (200, 100, "bash", CALL, 0), (300, 200, "fab", JOIN, 10)]);
        let global = std::env::temp_dir().join(format!("open-tool-global-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let cache = LiveCache::default();
        let panes = Streaming(std::cell::Cell::new(0));
        let reads = LiveReads { global_dir: &global, proc_root: &proc, settings: &StreamKeys, panes: &panes, now: 4600.0, cache: &cache, chat: None };
        let rec = serde_json::json!({"seat": "dv", "harness": "vendor-cli", "family": "devin", "pane_host": "orca", "handle": "h1"});
        let pane = Pane { handle: "h1".into(), alive: true, last_output_s: Some(1.0), leader: Some(100), ..Pane::default() };
        let (turn, why) = reads.turn(rec.as_object(), Some(&pane), None, None);
        assert_eq!(turn, Fact::word(state::TURN_JAMMED), "{why:?}");
        let why = why.unwrap_or_default();
        assert!(why.starts_with("one open tool call for ") && why.contains(" (pid 200: fab gate --join job_1). "), "{why}");
        assert_eq!(crate::seatevents::open_tool(&why), Some(why.as_str()), "seat-events reads it as an arrest");
        let _ = std::fs::remove_dir_all(&proc);
        let _ = std::fs::remove_dir_all(&global);
    }

    // danger: reached-people: a person is told to kill the seat's own waiter.
    /// The seat's own background waiter is no tool call ([`open_calls`]'s rule): alone it is no arrest, whose words would
    /// tell a person to kill the seat's beacon, and beside one held call it does not hide that call.
    #[test]
    fn the_seats_waiter_is_no_open_tool_call() {
        const WAIT_CALL: &[&str] = &["/bin/bash", "/g/.state/hooks/.state/hub-cost/scripts/call_9f3a02.sh", "fleet", "chat", "wait", "--seat", "dv"];
        const WAIT: &[&str] = &["fleet", "chat", "wait", "--seat", "dv"];
        let alone = fake_proc("waiter-alone", &[(100, 1, "devin", &["devin"], 0), (200, 100, "bash", WAIT_CALL, 0), (300, 200, "fleet", WAIT, 10)]);
        assert_eq!(open_tool(&alone, Some(100), 4600.0, 1200.0), None, "a waiter is no held call");
        let beside = fake_proc("waiter-beside", &[(100, 1, "devin", &["devin"], 0), (200, 100, "bash", WAIT_CALL, 0), (300, 200, "fleet", WAIT, 10),
            (400, 100, "bash", CALL, 0), (500, 400, "fab", JOIN, 10)]);
        assert_eq!(open_tool(&beside, Some(100), 4600.0, 1200.0).map(|(pid, ..)| pid), Some(400), "the one held call is still named");
        let _ = std::fs::remove_dir_all(&alone);
        let _ = std::fs::remove_dir_all(&beside);
    }

    // danger: lost-data: an agent in a long build reads UNKNOWN and is typed into.
    /// A build of 15 minutes draws nothing on its pane, and seats.frame_stale_s is 10: the live tool process is the turn,
    /// whatever the frame's age. With no tool process the old frame stays Unknown.
    #[test]
    fn a_stale_frame_over_a_live_tool_process_reads_mid_turn() {
        for (tag, child, want, said) in [("live", Some(CALL), Fact::word(state::TURN_MID), "a live tool process"), ("none", None, Fact::Unknown, "has shown nothing new")] {
            let mut rows: Vec<(i64, i64, &str, &[&str], u64)> = vec![(100, 1, "grok", &["grok"], 0)];
            rows.extend(child.map(|argv| (200, 100, "bash", argv, 0)));
            let proc = fake_proc(&format!("stale-{tag}"), &rows);
            for (pid, kids) in [(100, if child.is_some() { "200 " } else { "" }), (200, "")] {
                let task = proc.join(format!("{pid}/task/{pid}"));
                std::fs::create_dir_all(&task).unwrap();
                std::fs::write(task.join("children"), kids).unwrap();
            }
            let global = proc.join("global");
            std::fs::create_dir_all(&global).unwrap();
            let rec = serde_json::json!({"seat": "gk", "harness": "vendor-cli", "cli": "grok", "pane_host": "orca", "handle": "h1"});
            let pane = Pane { handle: "h1".into(), alive: true, last_output_s: Some(900.0), leader: Some(100), ..Pane::default() };
            let (panes, cache) = (Still("cargo build\n"), LiveCache::default());
            let reads = LiveReads { global_dir: &global, proc_root: &proc, settings: &StreamKeys, panes: &panes, now: 4600.0, cache: &cache, chat: None };
            let (turn, why) = reads.turn(rec.as_object(), Some(&pane), None, Some(true));
            let why = why.unwrap_or_default();
            assert_eq!(turn, want, "{tag}: {why}");
            assert!(why.contains(said), "{tag}: {why}");
            let _ = std::fs::remove_dir_all(&proc);
        }
    }

    struct PromptKeys(Value);
    impl crate::host::Settings for PromptKeys {
        fn get(&self, key: &str) -> Result<Value, String> {
            match key {
                "seats.blocking_prompts" => Ok(self.0.clone()),
                other => StreamKeys.get(other),
            }
        }
    }

    /// A pane that redraws the same screen on every read.
    struct Still(&'static str);
    impl Panes for Still {
        fn panes(&self, _host: Option<&str>) -> Result<Vec<Pane>, String> {
            Ok(Vec::new())
        }
        fn tail(&self, _host: Option<&str>, _handle: &str, _lines: usize, _fresh: bool) -> Result<String, String> {
            Ok(self.0.to_owned())
        }
    }

    const DEVIN_RESUME: &str = " Resume this session from which directory?\n \u{276d} 1 Session's original directory\n     ~/work/demo/seats/devin-a\n   2 Use current directory once\n   3 Remember current directory\n \u{2191}\u{2193} select \u{b7} \u{21b5} confirm \u{b7} esc cancel\n";

    /// TOOTH: a quiet hookless pane showing a `seats.blocking_prompts` question reads its turn jammed, naming the question; with no table the same pane reads as before (the stale frame's Unknown).
    #[test]
    fn a_quiet_pane_at_a_cli_prompt_reads_blocked_naming_it() {
        let global = std::env::temp_dir().join(format!("cli-prompt-global-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let proc = global.join("proc");
        std::fs::create_dir_all(&proc).unwrap();
        let rec = serde_json::json!({"seat": "dv", "harness": "vendor-cli", "family": "devin", "pane_host": "orca", "handle": "h1"});
        let pane = Pane { handle: "h1".into(), alive: true, last_output_s: Some(18_600.0), ..Pane::default() };
        let panes = Still(DEVIN_RESUME);
        for (table, blocked) in [(serde_json::json!(["Resume this session from which directory? => 3 enter"]), true), (serde_json::json!([]), false)] {
            let cache = LiveCache::default();
            let keys = PromptKeys(table);
            let reads = LiveReads { global_dir: &global, proc_root: &proc, settings: &keys, panes: &panes, now: 20_000.0, cache: &cache, chat: None };
            let (turn, why) = reads.turn(rec.as_object(), Some(&pane), None, Some(true));
            let why = why.unwrap_or_default();
            if blocked {
                assert_eq!(turn, Fact::word(state::TURN_JAMMED), "{why}");
                assert!(why.starts_with("blocked at a CLI prompt: \"Resume this session from which directory?\"") && why.contains("`3 enter`"), "{why}");
            } else {
                assert_eq!(turn, Fact::Unknown, "with no table the stale frame reads as before: {why}");
                assert!(why.contains("has shown nothing new"), "{why}");
            }
        }
        let _ = std::fs::remove_dir_all(&global);
    }

    /// TOOTH: a quiet pane at a vendor CLI's own sign-in page reads its turn jammed with the one sentence that says the seat is not signed in and what to do in its window, and the word a person reads for that reason is `Not signed in`, in place of the Idle a hookless seat at a login menu used to read.
    #[test]
    fn a_signed_out_vendor_seat_reads_not_signed_in_with_what_to_do() {
        let global = std::env::temp_dir().join(format!("cli-signin-global-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&global);
        std::fs::create_dir_all(&global).unwrap();
        let proc = global.join("proc");
        std::fs::create_dir_all(&proc).unwrap();
        // A stand-in that draws each CLI's login menu, as it does the first time it runs with no login.
        let menus = [
            ("codex", "Choose how you want to use Codex.\n\u{276f} 1. Sign in with ChatGPT\n  2. Provide your own API key\n  3. Device Code\n"),
            ("agy", "Select login method:\n\u{276f} 1. Login with Google\n  2. Use an API key\n"),
            ("devin", "How would you like to log in?\n  1. Browser\n\u{276f} 2. Paste a token manually\n"),
        ];
        let ways = [
            ("codex", "In its window choose 2, Device Code."),
            ("agy", "Choose 1, open the link on your other computer, paste the code back."),
            ("devin", "In its window choose 2, Paste a token manually."),
        ];
        for (cli, screen) in &menus {
            let rec = serde_json::json!({"seat": format!("{cli}-seat"), "harness": "vendor-cli", "cli": cli, "pane_host": "tmux", "handle": "h1"});
            let pane = Pane { handle: "h1".into(), alive: true, last_output_s: Some(18_600.0), ..Pane::default() };
            let panes = Still(screen);
            let cache = LiveCache::default();
            let keys = PromptKeys(serde_json::json!(crate::cliprompt::SIGNIN_PAGES.iter().map(|(_, heading, _)| *heading).collect::<Vec<_>>()));
            let reads = LiveReads { global_dir: &global, proc_root: &proc, settings: &keys, panes: &panes, now: 20_000.0, cache: &cache, chat: None };
            let (turn, why) = reads.turn(rec.as_object(), Some(&pane), None, Some(true));
            let why = why.unwrap_or_default();
            let way = ways.iter().find(|(name, _)| name == cli).unwrap().1;
            assert_eq!(turn, Fact::word(state::TURN_JAMMED), "{cli}: {why}");
            assert!(why.starts_with(&format!("not signed in: {cli} stands at its own sign-in page")), "{cli}: {why}");
            assert!(why.contains(way) && why.contains(&format!("tmux attach -t seat-{cli}-seat")), "{cli}: {why}");
            assert_eq!(state::shown_with_reason(state::NOT_LISTENING, &why), state::SIGNED_OUT, "{cli}: the list must not read Idle");
        }
        let _ = std::fs::remove_dir_all(&global);
    }

    struct IdleKeys(Value);
    impl crate::host::Settings for IdleKeys {
        fn get(&self, key: &str) -> Result<Value, String> {
            match key {
                "seats.vendor_cli_idle_marker" => Ok(self.0.clone()),
                crate::cliprompt::KEY => Ok(crate::duty::shipped_defaults()[crate::cliprompt::KEY].clone()),
                other => StreamKeys.get(other),
            }
        }
    }

    const DEVIN_IDLE: &str = " \u{2502} task/23661 keybind             \u{2502} closed \u{2014} already cured on main         \u{2502}\n\
         \u{251c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{253c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2524}\n\
         \u{2502} task/23665 fold-parity         \u{2502} tip  5edcbf59  in LAND_PREFLIGHT       \u{2502}\n\
         \u{251c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{253c}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2524}\n\
         \u{2502} task/23667 legacy task rows    \u{2502} tip  42b446ac  queued, preflight green \u{2502}\n\
         \u{2514}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2534}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2518}\n\
         Tasks 13665/13667 stay open until their shas reach trunk (close requires commit-on-main proof) \u{2014}\n\
         I'll close them when the land RESULTs arrive. Report posted in-room ( d3e1308c345c ), beacon\n\
         alive. Standing by for land results.\n\
         \u{25cf} ~/work/demo/seats/devin-b\n\
        \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500} Read brief and DMs, then start task 130\u{2026} \u{2500}\n\
        \u{276d} Ask Devin to build features, fix bugs, or work on your code\n\
        \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n\
        SWE-2.1 Medium \u{b7} bypass \u{b7} 411 subagents \u{2193}                        Context: 68k / 262k tokens (26%)\n";

    /// TOOTH: a pane at its CLI's empty prompt that still writes bytes read Stuck ("only its spinner and timer redraw") after seats.turn_stall_s, and a quiet one read Unknown after seats.frame_stale_s.
    #[test]
    fn a_pane_at_its_clis_empty_prompt_reads_between_turns_not_stuck() {
        let mid = DEVIN_IDLE.replace("\u{276d} Ask Devin to build features, fix bugs, or work on your code", "\u{2827} Thinking\u{2026} (3m 12s)\n\u{276d} Guide Devin while it works");
        let devin = serde_json::json!(["devin=\u{276d} Ask Devin"]);
        let rec = serde_json::json!({"seat": "dv", "harness": "vendor-cli", "family": "devin", "pane_host": "orca", "handle": "h1"});
        let cases = [
            ("idle-moving", DEVIN_IDLE.to_owned(), devin.clone(), 1.0, Fact::word(state::TURN_BETWEEN), "between turns: its screen shows its CLI's empty prompt \"\u{276d} Ask Devin\""),
            ("idle-quiet", DEVIN_IDLE.to_owned(), devin.clone(), 18_600.0, Fact::word(state::TURN_BETWEEN), "between turns: its screen shows its CLI's empty prompt"),
            ("mid-moving", mid, devin.clone(), 1.0, Fact::word(state::TURN_JAMMED), "only its spinner and timer redraw"),
            ("off-moving", DEVIN_IDLE.to_owned(), serde_json::json!([]), 1.0, Fact::word(state::TURN_JAMMED), "only its spinner and timer redraw"),
            ("off-quiet", DEVIN_IDLE.to_owned(), serde_json::json!([]), 18_600.0, Fact::Unknown, "has shown nothing new"),
            ("helper-page", crate::cliprompt::tests::HelperPane::finished(), devin.clone(), 4_800.0, Fact::word(state::TURN_JAMMED), "stands in a helper's page"),
            ("other-cli", DEVIN_IDLE.to_owned(), serde_json::json!(["grok=\u{276d} Ask Devin"]), 1.0, Fact::word(state::TURN_JAMMED), "only its spinner and timer redraw"),
        ];
        for (tag, screen, table, quiet, want, said) in cases {
            let global = std::env::temp_dir().join(format!("idle-prompt-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&global);
            std::fs::create_dir_all(global.join("proc")).unwrap();
            let screen: &'static str = Box::leak(screen.into_boxed_str());
            let (panes, keys) = (Still(screen), IdleKeys(table));
            let pane = Pane { handle: "h1".into(), alive: true, last_output_s: Some(quiet), ..Pane::default() };
            let mut last = (Fact::Unknown, None);
            // The stall clock starts on the first read and fires once the same screen has held seats.turn_stall_s.
            for now in [10_000.0, 11_300.0] {
                let cache = LiveCache::default();
                let reads = LiveReads { global_dir: &global, proc_root: &global.join("proc"), settings: &keys, panes: &panes, now, cache: &cache, chat: None };
                last = reads.turn(rec.as_object(), Some(&pane), None, Some(true));
            }
            let why = last.1.unwrap_or_default();
            assert_eq!(last.0, want, "{tag}: {why}");
            assert!(why.contains(said), "{tag}: {why}");
            let _ = std::fs::remove_dir_all(&global);
        }
    }

    /// TOOTH: a Devin TUI drew one frozen `Thinking · 0s` for about a day while its host's last-output stamp stood
    /// still, so its pane read quiet, the spinner-stall clock never ran and the seat read between turns; prompts
    /// failing on a rate limit underneath showed nothing. Two reads seats.turn_stall_s apart over an unchanged
    /// last-output stamp: a spinner whose timer stays put reads jammed, one whose timer advances reads mid-turn, and a
    /// quiet screen at its CLI's empty prompt reads between turns.
    #[test]
    fn a_quiet_pane_whose_spinner_timer_is_frozen_reads_jammed() {
        let rule = "\u{2500}".repeat(60);
        let busy = |timer: &str| format!(
            " \u{25cf} Reading shell 3b3c33\n\u{280b}\u{2800} Thinking \u{b7} {timer} (esc twice to interrupt)\n{rule}\n\u{276d} Guide Devin while it works\n{rule}\nSWE-2 Medium \u{b7} bypass\n"
        );
        let rec = serde_json::json!({"seat": "dv", "harness": "vendor-cli", "family": "devin", "pane_host": "orca", "handle": "h1"});
        let cases = [
            ("frozen", [busy("0s"), busy("0s")], Fact::word(state::TURN_JAMMED), "the same busy spinner"),
            ("advancing", [busy("0s"), busy("21m 40s")], Fact::word(state::TURN_MID), "its busy spinner moved"),
            ("idle", [DEVIN_IDLE.to_owned(), DEVIN_IDLE.to_owned()], Fact::word(state::TURN_BETWEEN), "empty prompt"),
        ];
        let table = crate::duty::shipped_defaults()["seats.vendor_cli_idle_marker"].clone();
        for (tag, screens, want, said) in cases {
            let global = std::env::temp_dir().join(format!("frozen-spinner-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&global);
            std::fs::create_dir_all(global.join("proc")).unwrap();
            let keys = IdleKeys(table.clone());
            let mut last = (Fact::Unknown, None);
            // The host's last-output stamp never moves, so it reads 1300 s older on the second read.
            for (screen, (now, quiet)) in screens.into_iter().zip([(10_000.0, 30.0), (11_300.0, 1_330.0)]) {
                let screen: &'static str = Box::leak(screen.into_boxed_str());
                let (panes, cache) = (Still(screen), LiveCache::default());
                let pane = Pane { handle: "h1".into(), alive: true, last_output_s: Some(quiet), ..Pane::default() };
                let reads = LiveReads { global_dir: &global, proc_root: &global.join("proc"), settings: &keys, panes: &panes, now, cache: &cache, chat: None };
                last = reads.turn(rec.as_object(), Some(&pane), None, Some(true));
            }
            let why = last.1.unwrap_or_default();
            assert_eq!(last.0, want, "{tag}: {why}");
            assert!(why.contains(said), "{tag}: {why}");
            let _ = std::fs::remove_dir_all(&global);
        }
    }

    /// Grok's composer and footer. They read the same idle and mid-turn: only the row above them tells the two apart.
    const GROK_BOX: &str = "\
         \x20╭───────────────────────────────────────────────────────────────────────────────────╮\n\
         \x20│ ❯                                                                                 │\n\
         \x20╰──────────────────────────────────────────────── Grok 4.7 (high) · always-approve ─╯\n\
         \x20Ctrl+x:shortcuts                                                            [unified]\n";

    /// TOOTH: a Grok seat whose turn had ended sat at its empty prompt while four rows waited, because the idle table
    /// named no word for its CLI, so a quiet pane read Unknown after seats.frame_stale_s and no wake was typed. The
    /// screens are captured ones. A finished turn over an empty composer is between turns however old the frame is; a
    /// frozen turn, a retrying one, a half-typed line and a start page stay what they were.
    #[test]
    fn a_grok_pane_at_its_finished_turn_reads_between_turns_however_old_the_frame() {
        let rec = serde_json::json!({"seat": "gk", "harness": "vendor-cli", "cli": "grok", "pane_host": "orca", "handle": "h1"});
        let work = "    already carries the prewarm tip. The other new rows are not\n    for this seat.\n";
        let done = format!("{work}    Worked for 1m30s\n");
        let tasks = "  ▾ Tasks 1\n  : Run Re-arm the chat waiter                                    12h14m\n";
        let footer = "Ctrl+x:shortcuts     ";
        let cases = [
            ("finished", format!("{done}{GROK_BOX}"), true),
            ("finished-with-a-task", format!("{done}{tasks}{}", GROK_BOX.replace(footer, "Shift+Tab:mode  │  Ctrl+x:shortcuts     ")), true),
            ("frozen-turn", format!("{work}  ⠸ Waiting for response… 1.2s                                        18s ⇣125k [stop]\n{GROK_BOX}"), false),
            ("frozen-after-an-old-turn", format!("{done}    Read the two rows below.\n  ⠙ Thinking… 18s                                53s ⇣136k [stop]\n{GROK_BOX}"), false),
            ("retrying", format!("{done}  ⠧ Connection failed | Retrying (attempt 1)… 7.2s\n  ▾ Watchers 1\n  ⁙ Poll Inbox waiter wake\n{GROK_BOX}"), false),
            ("half-typed", format!("{done}{}", GROK_BOX.replace("❯         ", "❯ look at ")), false),
            ("start-page", format!("    Hooks loaded with 10 errors. See /hooks or grok inspect.\n{GROK_BOX}"), false),
            ("quoted-higher", format!("{done}{GROK_BOX}{}", "work line\n".repeat(2)), false),
        ];
        for (tag, screen, idle) in cases {
            let global = std::env::temp_dir().join(format!("grok-idle-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&global);
            std::fs::create_dir_all(global.join("proc")).unwrap();
            let screen: &'static str = Box::leak(screen.into_boxed_str());
            let (panes, keys, cache) = (Still(screen), IdleKeys(crate::duty::shipped_defaults()["seats.vendor_cli_idle_marker"].clone()), LiveCache::default());
            let pane = Pane { handle: "h1".into(), alive: true, last_output_s: Some(1_020.0), ..Pane::default() };
            let reads = LiveReads { global_dir: &global, proc_root: &global.join("proc"), settings: &keys, panes: &panes, now: 10_000.0, cache: &cache, chat: None };
            let (fact, why) = reads.turn(rec.as_object(), Some(&pane), None, Some(true));
            let why = why.unwrap_or_default();
            let want = if idle { (Fact::word(state::TURN_BETWEEN), "empty prompt \"Worked for 1m30s\"") } else { (Fact::Unknown, "has shown nothing new") };
            assert_eq!(fact, want.0, "{tag}: {why}");
            assert!(why.contains(want.1), "{tag}: {why}");
            let _ = std::fs::remove_dir_all(&global);
        }
    }

    /// TOOTH: an OpenCode seat at its provider's limit, a line fleet typed still in its box, read "its turn has not
    /// ended" for 36 minutes and held its queued relaunch. A still screen that draws OpenCode's input box over a status
    /// row with no turn mark is between turns, whatever the box holds; a frozen turn, a screen without that box, and
    /// the same screen of a CLI that does not say are Unknown as before. Text in the box is never the empty prompt.
    #[test]
    fn a_still_opencode_pane_with_text_in_its_box_reads_between_turns_and_a_frozen_turn_does_not() {
        use crate::cliprompt::tests as shown;
        let limit = "     You've used today's free messages. They\n     reset at 4:41 PM.\n     Build \u{b7} Example Model Free \u{b7} 324ms\n";
        let retrying = shown::OPENCODE_TYPED_WIDE.replace("   /home/op ", "   Free usage exceeded [retrying in 2h attempt #3]  esc interrupt ");
        let children = shown::OPENCODE_TYPED_WIDE.replace("130.5K (3%)", "\u{2193} 2 subagents \u{b7} 130.5K (3%)");
        let dialog = "   Free limit reached                   esc\n   You've used today's free messages.\n     dismiss\n     subscribe                  52.8K (26%)  ctrl+p commands\n";
        let cases = [
            ("typed", "opencode", shown::OPENCODE_TYPED.to_owned(), true),
            ("typed-wide", "opencode", shown::OPENCODE_TYPED_WIDE.to_owned(), true),
            ("typed-two-rows", "opencode", shown::OPENCODE_TYPED_TWO_ROWS.to_owned(), true),
            ("at-its-limit", "opencode", format!("{limit}{}", shown::OPENCODE_TYPED_TWO_ROWS), true),
            ("narrow", "opencode", shown::OPENCODE_FRESH_SEAT_48.to_owned(), true),
            ("frozen-turn", "opencode", shown::OPENCODE_TURN.to_owned(), false),
            ("frozen-turn-wide", "opencode", shown::OPENCODE_TURN_WIDE.to_owned(), false),
            ("frozen-turn-narrow", "opencode", shown::OPENCODE_TURN_SEAT.to_owned(), false),
            ("retrying", "opencode", retrying, false),
            ("its-subagents-run", "opencode", children, false),
            ("a-dialog", "opencode", format!("{limit}{dialog}"), false),
            ("no-box", "opencode", format!("{limit}   /home/op      130.5K (3%)  ctrl+p commands\n"), false),
            ("quoted-higher", "opencode", format!("{}\nwork line\n", shown::OPENCODE_TYPED_WIDE), false),
            ("another-cli", "cursor", shown::OPENCODE_TYPED_WIDE.to_owned(), false),
            ("devin-typed", "devin", "\u{2500}\u{2500}\u{2500}\n\u{276d} look at\n\u{2500}\u{2500}\u{2500}\nSWE-2.1 Medium\n".to_owned(), false),
        ];
        let mut wrong = Vec::new();
        for (tag, cli, screen, ended) in cases {
            let rec = serde_json::json!({"seat": "oc", "harness": "vendor-cli", "cli": cli, "family": cli, "pane_host": "orca", "handle": "h1"});
            let global = std::env::temp_dir().join(format!("oc-still-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&global);
            std::fs::create_dir_all(global.join("proc")).unwrap();
            let screen: &'static str = Box::leak(screen.into_boxed_str());
            let (panes, keys, cache) = (Still(screen), IdleKeys(crate::duty::shipped_defaults()["seats.vendor_cli_idle_marker"].clone()), LiveCache::default());
            let pane = Pane { handle: "h1".into(), alive: true, last_output_s: Some(2_160.0), ..Pane::default() };
            let reads = LiveReads { global_dir: &global, proc_root: &global.join("proc"), settings: &keys, panes: &panes, now: 10_000.0, cache: &cache, chat: None };
            let (fact, why) = reads.turn(rec.as_object(), Some(&pane), None, Some(true));
            let why = why.unwrap_or_default();
            let want = if ended { Fact::word(state::TURN_BETWEEN) } else { Fact::Unknown };
            if fact != want || why.contains("empty prompt") && tag.starts_with("typed") { wrong.push(format!("{tag}: {fact:?} {why}")); }
            let _ = std::fs::remove_dir_all(&global);
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// TOOTH: OpenCode 2.5.1 sitting at its empty local-provider prompt 4s after resume (inside `PANE_BUSY_DEFAULT_S`)
    /// reads between turns via `seats.vendor_cli_idle_marker` rather than `"its pane wrote output 4s ago"`, while an
    /// actively streaming turn or a typed draft still reads mid-turn inside the busy window.
    #[test]
    fn opencode_251_idle_prompt_reads_between_turns_even_inside_pane_busy_window() {
        use crate::cliprompt::tests::{opencode_251_killed, without_empty_rows, OPENCODE_251_IDLE};
        let streaming = OPENCODE_251_IDLE.replacen("  /private/tmp/fl/demo:main ", "  \u{2b1d}\u{2b1d}\u{25a0}\u{25a0}\u{25a0}\u{25a0}\u{25a0}\u{25a0}  esc interrupt ", 1);
        let drafted = OPENCODE_251_IDLE.replacen("  \u{2503}\n  \u{2503}\n  \u{2503}\n  \u{2503}  Build auto", "  \u{2503}\n  \u{2503}  hello draft\n  \u{2503}\n  \u{2503}  Build auto", 1);
        let rec = serde_json::json!({"seat": "demo-qwen", "harness": "vendor-cli", "cli": "opencode", "family": "opencode", "pane_host": "tmux", "handle": "seat-demo-qwen"});
        for (tag, screen, want_fact, want_why) in [
            ("idle-4s", OPENCODE_251_IDLE.to_owned(), Fact::word(state::TURN_BETWEEN), "empty prompt"),
            ("killed-4s", opencode_251_killed(), Fact::word(state::TURN_BETWEEN), "empty prompt"),
            ("killed-4s-orca", without_empty_rows(&opencode_251_killed()), Fact::word(state::TURN_BETWEEN), "empty prompt"),
            ("streaming-4s", streaming, Fact::word(state::TURN_MID), "wrote output 4s ago"),
            ("drafted-4s", drafted, Fact::word(state::TURN_MID), "wrote output 4s ago"),
        ] {
            let global = std::env::temp_dir().join(format!("oc251-busy-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&global);
            std::fs::create_dir_all(global.join("proc")).unwrap();
            let screen: &'static str = Box::leak(screen.into_boxed_str());
            let (panes, keys, cache) = (Still(screen), IdleKeys(crate::duty::shipped_defaults()["seats.vendor_cli_idle_marker"].clone()), LiveCache::default());
            let pane = Pane { handle: "seat-demo-qwen".into(), alive: true, last_output_s: Some(4.0), ..Pane::default() };
            let reads = LiveReads { global_dir: &global, proc_root: &global.join("proc"), settings: &keys, panes: &panes, now: 10_000.0, cache: &cache, chat: None };
            let (fact, why) = reads.turn(rec.as_object(), Some(&pane), None, Some(true));
            let why = why.unwrap_or_default();
            assert_eq!(fact, want_fact, "{tag}: {why}");
            assert!(why.contains(want_why), "{tag}: {why}");
            let _ = std::fs::remove_dir_all(&global);
        }
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn py_g_handles_non_finite_floats_without_overflow_panic() {
        assert!(!py_g(f64::INFINITY).is_empty());
        assert!(!py_g(f64::NEG_INFINITY).is_empty());
        assert!(!py_g(f64::NAN).is_empty());
    }
}

#[cfg(test)]
mod tail_growth {
    use super::*;
    use std::io::Write;

    /// The uncached answer: the file's last `limit` bytes sliced as `tail_lines` slices them.
    fn oracle(path: &Path, limit: u64) -> Option<Vec<String>> {
        let raw = std::fs::read(path).ok()?;
        let cut = raw.len() as u64 > limit;
        let start = if cut { raw.len().saturating_sub(limit as usize) } else { 0 };
        let raw = &raw[start..];
        let text = String::from_utf8_lossy(raw);
        let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
        if cut && !lines.is_empty() {
            lines.remove(0);
        }
        if !raw.ends_with(b"\n") {
            lines.pop();
        }
        Some(lines)
    }

    fn scratch(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tail-growth-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (dir.clone(), dir.join("session.jsonl"))
    }

    fn append(path: &Path, bytes: &[u8]) {
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(bytes).unwrap();
    }

    #[test]
    fn tail_lines_growth_serves_the_same_lines_as_the_full_read() {
        let (dir, path) = scratch("same");
        let mut body = String::new();
        for i in 0..40 {
            body.push_str(&format!("row-{i:04} pad={}\n", "x".repeat(60)));
        }
        std::fs::write(&path, &body).unwrap();
        let limit = 1024u64;
        assert_eq!(tail_lines(&path, limit), oracle(&path, limit), "first read");

        // A growing file: appends between calls.
        for round in 0..3 {
            append(&path, format!("appended-{round}\n").as_bytes());
            assert_eq!(tail_lines(&path, limit), oracle(&path, limit), "after append {round}");
        }

        // A half-written last row: the partial line is dropped until its newline lands.
        append(&path, b"partial-no-newline");
        assert_eq!(tail_lines(&path, limit), oracle(&path, limit), "half-written row");
        append(&path, b"-rest\nwhole-row\n");
        assert_eq!(tail_lines(&path, limit), oracle(&path, limit), "completed row");

        // Unchanged: the stamps prove it, the same answer comes back.
        assert_eq!(tail_lines(&path, limit), oracle(&path, limit), "unchanged");

        // A file cut short: truncate keeps the inode, the size falls under the held end.
        std::fs::write(&path, "short\n").unwrap();
        assert_eq!(tail_lines(&path, limit), oracle(&path, limit), "truncated");

        // Regrown past the held end: the seam still matches, only the delta is read.
        for i in 0..30 {
            append(&path, format!("regrow-{i}\n").as_bytes());
        }
        assert_eq!(tail_lines(&path, limit), oracle(&path, limit), "regrown");

        // A same-size rewrite: same length, different bytes, new stamps — never the held window.
        let prev_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let size = std::fs::metadata(&path).unwrap().len() as usize;
        std::fs::write(&path, "z".repeat(size)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(prev_mtime + std::time::Duration::from_secs(1))
            .unwrap();
        assert_eq!(tail_lines(&path, limit), oracle(&path, limit), "same-size rewrite");

        // A same-inode regrow past the old end with different bytes (copytruncate's shape): the seam fails.
        let grown = std::fs::metadata(&path).unwrap().len() as usize;
        std::fs::write(&path, "w".repeat(grown + 500)).unwrap();
        assert_eq!(tail_lines(&path, limit), oracle(&path, limit), "seam-broken regrow");

        // A rotate: a new file renamed over the path is a new inode.
        let rotated = dir.join("rotated.jsonl");
        std::fs::write(&rotated, format!("rotated-row pad={}\n", "r".repeat(3000))).unwrap();
        std::fs::rename(&rotated, &path).unwrap();
        assert_eq!(tail_lines(&path, limit), oracle(&path, limit), "rotated");

        // A new session is simply another path with its own entry.
        let other = dir.join("other.jsonl");
        std::fs::write(&other, "other-row\n").unwrap();
        assert_eq!(tail_lines(&other, limit), oracle(&other, limit), "new session");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_lines_second_call_reads_only_the_growth() {
        let (dir, path) = scratch("rchar");
        let line = format!("assistant-row pad={}\n", "y".repeat(200));
        let mut f = std::fs::File::create(&path).unwrap();
        let mut written = 0usize;
        while written < 2 << 20 {
            f.write_all(line.as_bytes()).unwrap();
            written += line.len();
        }
        drop(f);
        let limit = 256 * 1024u64;

        // The first call takes the bounded tail read every call took before the cache.
        let _ = tail_lines(&path, limit);

        // 1 KiB appended: the second call reads the seam proof and the delta, under 8 KiB.
        append(&path, format!("appended-pad={}\n", "z".repeat(1000)).as_bytes());
        let before = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
        let got = tail_lines(&path, limit).unwrap();
        let read = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(before);
        assert!(read < 8 * 1024, "second tail_lines call read {read} bytes, bound 8 KiB");
        assert_eq!(got, oracle(&path, limit).unwrap(), "the growth read answers the full read's lines");

        // Nothing appended: the stamps answer it, under the same bound.
        let before = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
        let _ = tail_lines(&path, limit);
        let read = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(before);
        assert!(read < 8 * 1024, "unchanged tail_lines call read {read} bytes, bound 8 KiB");

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tail_creep {
    use super::*;
    use std::io::Write;

    /// The window a path holds, read straight from the cache (this path's own entry; sibling tests' paths are theirs).
    fn held_window(path: &Path) -> usize {
        let cache = tail_cache().lock().unwrap_or_else(|p| p.into_inner());
        cache.entries.get(path).map(|e| e.window.len()).unwrap_or(0)
    }

    #[test]
    fn held_window_stays_at_the_largest_limit_asked() {
        let dir = std::env::temp_dir().join(format!("tail-creep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        std::fs::write(&path, b"seed\n").unwrap();
        let limit = 256 * 1024u64;

        let chunk = vec![b'x'; 1024];
        let mut held = 0usize;
        for step in 0..2048 {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(&chunk).unwrap();
            drop(f);
            let _ = tail_window(&path, limit);
            held = held_window(&path);
            // Once the file is past the limit the held window must equal it — never more, however far it grows.
            if (step as u64) * 1024 > limit {
                assert!(held <= limit as usize, "step {step}: held {held} bytes at limit {limit}");
            }
        }
        assert_eq!(held, limit as usize, "window settled at the largest limit asked");

        // A later larger ask grows the window then (bounded by TAIL_WINDOW_CAP), and smaller asks after it do not
        // shrink it back: the cap is the largest limit anybody has asked for on the path.
        let bigger = 512 * 1024u64;
        let _ = tail_window(&path, bigger);
        assert_eq!(held_window(&path), bigger as usize, "a bigger limit grows the window once");
        append_growth(&path, &chunk);
        let _ = tail_window(&path, limit);
        assert_eq!(held_window(&path), bigger as usize, "a smaller limit does not shrink below the max seen");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn append_growth(path: &Path, bytes: &[u8]) {
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        f.write_all(bytes).unwrap();
    }

    #[test]
    fn index_beacons_caches_settled_dir_and_invalidates_on_add_or_remove() {
        let dir = std::env::temp_dir().join(format!("beacon-index-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..40 {
            std::fs::write(dir.join(format!("seat-{i:02}.{}.json", 1000 + i)), b"{}").unwrap();
        }
        let future_now = fleetd_infra::time::unix_now_ns()
            .map_or(0, |ns| ns.clamp(0, i128::from(i64::MAX)) as i64)
            .saturating_add(10_000_000_000);

        let before = BEACON_INDEX_READDIRS.load(std::sync::atomic::Ordering::SeqCst);
        let first = index_beacons_at(&dir, future_now).expect("first index");
        assert_eq!(first.len(), 40);
        for _ in 0..10 {
            let hit = index_beacons_at(&dir, future_now).expect("cached index");
            assert_eq!(hit.len(), 40);
        }
        let after_hits = BEACON_INDEX_READDIRS.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            after_hits - before,
            1,
            "10 repeated settled index_beacons_at calls must execute read_dir only once"
        );

        // Adding a beacon file bumps dir mtime/ctime (or falls inside the racy settle window) -> immediately visible.
        let added = dir.join("fresh-seat.9999.json");
        std::fs::write(&added, b"{}").unwrap();
        let after_add = index_beacons(&dir).expect("after add");
        assert_eq!(after_add.len(), 41);
        assert!(after_add.contains_key("fresh-seat"));

        // Removing the beacon file bumps dir mtime/ctime (or falls inside the racy settle window) -> immediately gone.
        std::fs::remove_file(&added).unwrap();
        let after_rm = index_beacons(&dir).expect("after remove");
        assert_eq!(after_rm.len(), 40);
        assert!(!after_rm.contains_key("fresh-seat"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn packed_window_invalidates_when_plain_file_appears_beside_packed() {
        let dir = std::env::temp_dir().join(format!("fleet-gather-packed-join-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let plain = dir.join("sess-1.jsonl");
        let packed = dir.join("sess-1.jsonl.zst");
        let old = b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"first\"}}\n";
        let head = (u32::try_from(old.len()).unwrap() << 3 | 1).to_le_bytes();
        let frame = [&[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x38], &head[..3], old.as_slice()].concat();
        std::fs::write(&packed, &frame).unwrap();

        let (first, _) = tail_window(&packed, 4096).unwrap();
        assert_eq!(first, old);

        let newer = b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"second\"}}\n";
        std::fs::write(&plain, newer).unwrap();
        let (joined, _) = tail_window(&packed, 4096).unwrap();
        assert_eq!(joined, [old.as_slice(), newer.as_slice()].concat(), "packed cache must not hide a newly created plain twin");

        // An unfinished plain copy longer than the window is not the transcript's end.
        let row = String::from("{\"type\":\"user\",\"pad\":\"") + &"x".repeat(200) + "\"}\n";
        let whole = row.repeat(100) + "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"the last words\"}}\n";
        let head = (u32::try_from(whole.len()).unwrap() << 3 | 1).to_le_bytes();
        std::fs::write(&packed, [&[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x38], &head[..3], whole.as_bytes()].concat()).unwrap();
        std::fs::write(&plain, row.repeat(50)).unwrap();
        for name in [&plain, &packed] {
            assert_eq!(tail_window(name, 4096).unwrap(), (whole.as_bytes()[whole.len() - 4096..].to_vec(), true));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod hooks_answered_tests {
    use super::*;

    struct NoPanes;
    impl Panes for NoPanes {
        fn panes(&self, _host: Option<&str>) -> Result<Vec<Pane>, String> {
            Ok(Vec::new())
        }
        fn tail(&self, _host: Option<&str>, _handle: &str, _lines: usize, _fresh: bool) -> Result<String, String> {
            Err("no pane is read here".into())
        }
    }

    struct RecentBar;
    impl crate::host::Settings for RecentBar {
        fn get(&self, key: &str) -> Result<Value, String> {
            Err(format!("{key} is not set"))
        }
    }

    /// One session's hook record, as agy writes it: a call after the turn's end, and no turn opening to prove whose.
    fn answered(counters: Value) -> (Fact, Option<String>) {
        let global = std::env::temp_dir().join(format!("answered-{:?}", counters));
        let _ = std::fs::remove_dir_all(&global);
        let dir = counters_path(&global, "s-agy").parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("counters.json"), counters.to_string()).unwrap();
        let cache = LiveCache::default();
        let panes = NoPanes;
        let reads = LiveReads { global_dir: &global, proc_root: Path::new("/proc"), settings: &RecentBar, panes: &panes, now: 4100.0, cache: &cache, chat: None };
        let out = reads.answered(Some("s-agy"));
        let _ = std::fs::remove_dir_all(&global);
        out
    }

    /// The record that proves the turn opened before its end still reads a later call as a helper's, not the seat's own.
    #[test]
    fn a_call_after_a_proved_turn_end_is_still_a_helpers() {
        let (fact, why) = answered(serde_json::json!({"turn-opened-at": 3900.0, "turn-ended-at": 4000.0, "call-at": 4060.0}));
        assert_eq!(fact, Fact::Bool(false), "{why:?}");
    }

    /// A record that never dates a turn opening cannot prove one: its call stands, never reads as no call at all.
    #[test]
    fn a_call_with_no_turn_opening_dates_is_the_seats_own() {
        let (fact, why) = answered(serde_json::json!({"turn-ended-at": 4000.0, "call-at": 4060.0}));
        assert_eq!(fact, Fact::Bool(true), "{why:?}");
    }
}

#[cfg(test)]
mod hung_turn_tests {
    use super::*;
    use serde_json::{json, Map};
    use std::io::Write;

    const SESSION: &str = "15916-15916-15916-15916-1591615916159";
    const NOW: f64 = 1_800_000_000.0;

    struct Bounds;
    impl crate::host::Settings for Bounds {
        fn get(&self, key: &str) -> Result<Value, String> {
            match key {
                keys::TURN_STALL_S => Ok(serde_json::json!(1200)),
                _ => Err(format!("{key} is not set")),
            }
        }
    }

    struct NoPanes;
    impl Panes for NoPanes {
        fn panes(&self, _host: Option<&str>) -> Result<Vec<Pane>, String> {
            Ok(Vec::new())
        }
        fn tail(&self, _host: Option<&str>, _handle: &str, _lines: usize, _fresh: bool) -> Result<String, String> {
            Err("no pane is read here".into())
        }
    }

    /// A Claude seat of `quiet` seconds ago: its hook record, and a transcript whose last record is `ending`
    /// (`"call"` one open tool call, `"parallel"` one of two answered and one still running, `"ended"` a turn Claude
    /// Code dated as done, else mid-turn and unanswered). `byte_age` is how old that last record itself is, so a seat
    /// still writing says so; it defaults to `quiet`.
    fn seat(case: &str, quiet: f64, counters: Value, ending: &str, byte_age: f64) -> (std::path::PathBuf, Map<String, Value>) {
        let root = std::env::temp_dir().join(format!("hung-turn-{case}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (global, home, proc_root) = (root.join("global"), root.join("home"), root.join("proc"));
        for dir in [&global.join(".state/reflex-state").join(SESSION), &home.join("projects/proj"), &proc_root] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let stamp = |ago: f64| fleetd_infra::time::UtcTimestamp::from_unix_parts((NOW - ago) as i64, 0).unwrap().format_utc_seconds();
        let result = |id: &str, ago: f64| json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "timestamp": stamp(ago)});
        // One record per tool_use, as Claude Code writes it: the two records of ONE reply carry the same `message.id`.
        let ask = |id: &str, name: &str| json!({"type": "assistant", "message": {"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-opus-5-6", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": id, "name": name, "input": {}}]}, "timestamp": stamp(quiet)});
        let last = match ending {
            "call" => json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {}}]}, "timestamp": stamp(byte_age)}),
            "thinking" => json!({"type": "assistant", "message": {"stop_reason": null, "content": [{"type": "text", "text": "thinking"}]}, "timestamp": stamp(byte_age)}),
            "ended" => json!({"type": "system", "subtype": "turn_duration", "timestamp": stamp(byte_age)}),
            _ => result("toolu_1", byte_age),
        };
        let first = json!({"type": "user", "message": {"role": "user", "content": "carry on"}, "timestamp": stamp(quiet.max(byte_age))});
        let mut file = std::fs::File::create(home.join("projects/proj").join(format!("{SESSION}.jsonl"))).unwrap();
        // Claude Code writes one record per tool_use, oldest first, and both records of a reply carry one `message.id`.
        // A reply that called two tools in parallel and had one answered leaves its tail on that result while the other
        // still runs: "parallel" the FIRST answered ([use A][use B][result B]), "parallel-first" the SECOND
        // ([use A][use B][result A]), so a read that holds only the first call it finds reads the second as answered.
        match ending {
            "parallel" => writeln!(file, "{}\n{}\n{}", ask("toolu_A", "Bash"), ask("toolu_B", "Read"), result("toolu_B", byte_age)).unwrap(),
            "parallel-first" => writeln!(file, "{}\n{}\n{}", ask("toolu_A", "Bash"), ask("toolu_B", "Read"), result("toolu_A", byte_age)).unwrap(),
            _ => writeln!(file, "{first}\n{last}").unwrap(),
        };
        let dir = counters_path(&global, SESSION).parent().unwrap().to_path_buf();
        std::fs::write(dir.join("counters.json"), counters.to_string()).unwrap();
        let record = json!({"seat": case, "harness": "claude", "session": SESSION, "config_home": home});
        (root, record.as_object().cloned().unwrap())
    }

    /// The turn of a seat of `quiet` seconds ago, and the verdict its facts answer.
    fn turn_of(case: &str, quiet: f64, counters: Value, ending: &str) -> (Pair, crate::state::Verdict) {
        turn_of_byte_age(case, quiet, counters, ending, quiet)
    }

    fn turn_of_byte_age(case: &str, quiet: f64, counters: Value, ending: &str, byte_age: f64) -> (Pair, crate::state::Verdict) {
        let (root, record) = seat(case, quiet, counters, ending, byte_age);
        let cache = LiveCache::default();
        let panes = NoPanes;
        let reads = LiveReads { global_dir: &root.join("global"), proc_root: &root.join("proc"), settings: &Bounds, panes: &panes, now: NOW, cache: &cache, chat: None };
        let turn = reads.turn(Some(&record), None, Some(SESSION), Some(true));
        let mut facts = crate::state::Facts::default();
        for slot in [&mut facts.retired, &mut facts.archived, &mut facts.park, &mut facts.paused, &mut facts.frozen, &mut facts.stopped, &mut facts.hookless,
            &mut facts.coordinator, &mut facts.answered] {
            *slot = Fact::Bool(false);
        }
        for slot in [&mut facts.expected, &mut facts.saved, &mut facts.settings] {
            *slot = Fact::Bool(true);
        }
        facts.program = Fact::word("running");
        facts.listener = Fact::word(crate::state::LISTENER_ARMED);
        facts.line = Fact::word(crate::state::LINE_CLEAR);
        let (word, why) = turn;
        facts.turn = word.clone();
        let verdict = facts.classify();
        let _ = std::fs::remove_dir_all(&root);
        ((word, why), verdict)
    }

    /// A turn that opened 21 minutes ago, nothing answered and no tool call holding it: Stuck, told to its lead.
    #[test]
    fn a_turn_with_no_byte_for_the_stall_time_and_no_call_open_reads_stuck() {
        let (turn, verdict) = turn_of(
            "hung",
            1260.0,
            serde_json::json!({"turn-opened-at": NOW - 1260.0, "call-at": NOW - 1260.0}),
            "result",
        );
        assert_eq!(turn.0, Fact::word(state::TURN_JAMMED), "{turn:?}");
        assert_eq!(verdict.state, crate::state::STUCK, "{verdict:?}");
        assert!(turn.1.as_deref().is_some_and(|why| why.contains("seats.turn_stall_s")), "{turn:?}");
    }

    /// The control arm: the same 21 quiet minutes with ONE OPEN TOOL CALL is a long build, never Stuck. What the seat
    /// reads is what it read before this change (its hooks silent past HOOK_RECENT_DEFAULT_S), not a stall.
    #[test]
    fn a_turn_held_by_one_open_tool_call_is_never_stuck() {
        let (turn, verdict) = turn_of(
            "open-call",
            1260.0,
            serde_json::json!({"turn-opened-at": NOW - 1260.0, "call-at": NOW - 1260.0}),
            "call",
        );
        assert_ne!(verdict.state, crate::state::STUCK, "{verdict:?}");
        assert_eq!(verdict.state, "Unknown", "{verdict:?}");
        assert!(turn.1.as_deref().is_some_and(|why| why.contains("no turn end is recorded")), "{turn:?}");
    }

    /// A turn 10 quiet minutes old is under the stall time and is left alone, exactly as today.
    #[test]
    fn a_quiet_turn_under_the_stall_time_is_left_alone() {
        let (_, verdict) = turn_of(
            "recent",
            600.0,
            serde_json::json!({"turn-opened-at": NOW - 600.0, "call-at": NOW - 600.0}),
            "result",
        );
        assert_eq!(verdict.state, "Unknown", "{verdict:?}");
    }

    /// A turn its hooks ended: IDLE, whatever its transcript ends on.
    #[test]
    fn an_ended_turn_is_not_stuck() {
        let (_, verdict) = turn_of(
            "ended",
            1260.0,
            serde_json::json!({"turn-opened-at": NOW - 1260.0, "call-at": NOW - 1260.0, "turn-ended-at": NOW - 60.0}),
            "thinking",
        );
        assert_eq!(verdict.state, crate::state::LISTENING, "{verdict:?}");
    }

    /// A hung turn AFTER a turn that ended: `turn-ended-at` is never cleared, so a seat that has finished one turn
    /// before hung on its next is the common case, not a first turn. It reads Stuck too.
    #[test]
    fn a_hung_turn_after_a_turn_that_ended_reads_stuck() {
        let (turn, verdict) = turn_of(
            "later-hung",
            1260.0,
            serde_json::json!({"turn-opened-at": NOW - 1260.0, "call-at": NOW - 1260.0, "turn-ended-at": NOW - 1400.0}),
            "result",
        );
        assert_eq!(turn.0, Fact::word(state::TURN_JAMMED), "{turn:?}");
        assert_eq!(verdict.state, crate::state::STUCK, "{verdict:?}");
    }

    /// The control arm the criterion names: a turn that is still WRITING. A parallel sibling's tool result landed 30 s
    /// ago, so its transcript has a byte inside seats.turn_stall_s whatever its hooks' quiet age: left alone.
    #[test]
    fn a_turn_whose_transcript_still_writes_is_left_alone() {
        let (turn, verdict) = turn_of_byte_age(
            "still-writing",
            1260.0,
            serde_json::json!({"turn-opened-at": NOW - 1260.0, "call-at": NOW - 1260.0}),
            "result",
            30.0,
        );
        assert_ne!(verdict.state, crate::state::STUCK, "{turn:?}");
        assert_eq!(verdict.state, "Unknown", "{turn:?}");
        assert!(turn.1.as_deref().is_some_and(|why| why.contains("no turn end is recorded")), "{turn:?}");
    }

    #[test]
    fn a_parallel_call_still_open_is_never_stuck() {
        for (case, ending) in [("parallel-open", "parallel"), ("parallel-first", "parallel-first")] {
            let (turn, verdict) = turn_of(case, 1260.0, serde_json::json!({"turn-opened-at": NOW - 1260.0, "call-at": NOW - 1260.0}), ending);
            assert_ne!(verdict.state, crate::state::STUCK, "{case}: {turn:?}");
            assert_eq!(verdict.state, "Unknown", "{case}: {turn:?}");
            assert!(turn.1.as_deref().is_some_and(|why| why.contains("no turn end is recorded")), "{case}: {turn:?}");
        }
    }
}

#[cfg(test)]
mod hook_record_link_tests {
    use super::*;
    use serde_json::json;

    /// Write one session's hook record and, beside it, a runtime-session.json naming another session.
    fn estate(tag: &str, session: &str, counters: Value, linked: Option<&str>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("g5-hook-link-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let global = dir.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        let path = counters_path(&global, session);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, counters.to_string()).unwrap();
        if let Some(linked) = linked {
            std::fs::write(
                path.with_file_name("runtime-session.json"),
                json!({"session_id": linked}).to_string(),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn a_link_to_an_older_session_does_not_hide_the_seats_own_newer_record() {
        let now = 1_700_000_000.0;
        let dir = estate(
            "older",
            "own-session",
            json!({"call-at": now - 10.0, "turn-opened-at": now - 40.0, "turn-ended-at": now - 5.0}),
            Some("old-session"),
        );
        let global = dir.join("_global");
        let linked_path = counters_path(&global, "old-session");
        std::fs::create_dir_all(linked_path.parent().unwrap()).unwrap();
        // The linked record ended days ago: the file is older than the record it points at.
        std::fs::write(
            linked_path,
            json!({"call-at": now - 600_000.0, "turn-opened-at": now - 600_030.0, "turn-ended-at": now - 600_005.0}).to_string(),
        )
        .unwrap();

        let (counters, _) = hook_record(&global, Some("own-session"));
        let counters = counters.unwrap_or_else(|| panic!("the seat's own hook record must read"));
        assert_eq!(
            counters.get("turn-ended-at").and_then(Value::as_f64),
            Some(now - 5.0),
            "the seat's own newer record must win over the link to one that ended earlier"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A link to a NEWER session still wins, as before: this is the case the link exists for.
    #[test]
    fn a_link_to_a_newer_session_still_wins() {
        let now = 1_700_000_000.0;
        let dir = estate(
            "newer",
            "own-session",
            json!({"call-at": now - 600_000.0, "turn-opened-at": now - 600_030.0, "turn-ended-at": now - 600_005.0}),
            Some("new-session"),
        );
        let global = dir.join("_global");
        let linked_path = counters_path(&global, "new-session");
        std::fs::create_dir_all(linked_path.parent().unwrap()).unwrap();
        std::fs::write(
            linked_path,
            json!({"call-at": now - 10.0, "turn-opened-at": now - 40.0, "turn-ended-at": now - 5.0}).to_string(),
        )
        .unwrap();

        let (counters, _) = hook_record(&global, Some("own-session"));
        let counters = counters.unwrap_or_else(|| panic!("the linked hook record must read"));
        assert_eq!(
            counters.get("turn-ended-at").and_then(Value::as_f64),
            Some(now - 5.0),
            "a link to a newer session still wins"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One record alone is read as today: no link, the seat's own counters. A record that dates only a session
    /// start still wins over a link whose record dates none of the main events, so the link cannot hide it.
    #[test]
    fn one_record_alone_is_read_as_today_and_a_session_start_alone_still_wins() {
        let now = 1_700_000_000.0;
        // No link at all: the seat's own record, read as before.
        let dir = estate("alone", "own-session", json!({"call-at": now - 10.0, "turn-ended-at": now - 5.0}), None);
        let global = dir.join("_global");
        let (counters, _) = hook_record(&global, Some("own-session"));
        let counters = counters.unwrap_or_else(|| panic!("the seat's own hook record must read"));
        assert_eq!(counters.get("turn-ended-at").and_then(Value::as_f64), Some(now - 5.0), "one record alone is read as today");
        let _ = std::fs::remove_dir_all(&dir);

        // A link whose record dates no main event, against an own record that dates only a session start:
        // the seat's own record must not be hidden by the empty link.
        let dir = estate("start-only", "own-session", json!({"session-started-at": now - 2.0}), Some("empty-session"));
        let global = dir.join("_global");
        let linked_path = counters_path(&global, "empty-session");
        std::fs::create_dir_all(linked_path.parent().unwrap()).unwrap();
        std::fs::write(linked_path, json!({"helper-call-at": now - 1.0}).to_string()).unwrap();

        let (counters, _) = hook_record(&global, Some("own-session"));
        let counters = counters.unwrap_or_else(|| panic!("the seat's own hook record must read"));
        assert_eq!(
            counters.get("session-started-at").and_then(Value::as_f64),
            Some(now - 2.0),
            "a session start alone still wins over a link that dates no main event"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The assertion is on the VALUE [`newest_main_event`] picks, not on which record wins: both records win under
    /// either rule, so only the value tells them apart.
    #[test]
    fn a_linked_agy_call_after_the_turn_end_with_no_turn_opening_still_wins() {
        let now = 1_700_000_000.0;
        let dir = estate(
            "agy",
            "own-session",
            json!({"call-at": now - 900_000.0, "turn-ended-at": now - 900_030.0}),
            Some("agy-session"),
        );
        let global = dir.join("_global");
        let linked_path = counters_path(&global, "agy-session");
        std::fs::create_dir_all(linked_path.parent().unwrap()).unwrap();
        // The linked record's turn ended earlier still, but its call is the newest event of either record.
        std::fs::write(
            linked_path,
            json!({"call-at": now - 5.0, "turn-ended-at": now - 600_000.0}).to_string(),
        )
        .unwrap();

        let linked = json!({"call-at": now - 5.0, "turn-ended-at": now - 600_000.0});
        let linked_rows = linked.as_object().unwrap();
        assert_eq!(
            newest_main_event(linked_rows, now),
            Some(now - 5.0),
            "a linked agy call with no turn opening is the newest edge; dropping it read the older turn end"
        );
        // And the record the comparison picks is the linked one, as before.
        let (counters, _) = hook_record(&global, Some("own-session"));
        let counters = counters.unwrap_or_else(|| panic!("the linked hook record must read"));
        assert_eq!(
            counters.get("call-at").and_then(Value::as_f64),
            Some(now - 5.0),
            "the linked record still wins the comparison"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn job_wait_rejects_output_redirects_other_than_dev_null() {
        assert!(!job_wait("fab job wait JOB && fab job log JOB > /tmp/out.log"));
        assert!(!job_wait("fab job wait JOB && fab job log JOB >> /tmp/out.log"));
        assert!(!job_wait("fab job wait JOB && > /tmp/out.log"));
        assert!(!job_wait("fab job wait JOB > $OUT"));
        assert!(job_wait("fab job wait JOB 2>&1"));
        assert!(job_wait("fab job wait JOB > /dev/null"));
    }
}
