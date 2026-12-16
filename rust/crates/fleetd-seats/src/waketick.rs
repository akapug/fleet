//! Duty 2's seat-wake Tick and `seat-wake` projection on duty 5's clock (gen3 `fleetd/bones/seatwake.py` `mount`).
//!
//! Each look (`bones.seat_wake.look_s`):
//!   RELAUNCH    finishes or names a relaunch its resident did not live to finish, and fires a queued turn-end relaunch.
//!   LIVE SET    every `seats.live_set_every_s`, the seats with a live main process this boot, written to
//!               `<global>/.state/resume-live-set/<boot id>.json` in gen 1's shape only when it moved (gen3 `live_set`): a
//!               member not read live is carried `seats.live_set_carry_s` (one day; gen3's seven let a set carry seats
//!               a week dead into the next boot pass, meta 1dbe3688 12-13), a live member is re-stamped each
//!               `seats.live_set_refresh_s`, and one a complete census finds dead this boot is dropped. The earlier boot's
//!               set seeds this boot's once, when this boot's is first written; from then on this boot's own set is the only
//!               carry source, so a member it dropped stays dropped. This is the writer the boot pass reads after the next
//!               reboot; without it the pass has no members and wakes nothing.
//!   BOOT PASS   ONCE PER BOOT ID (gen3 `boot_pass`), when `seats.seat_wake` is on: after the pane host first answers and
//!               `fleet_wake.boot_settle_s` more have passed, the members of the newest live set an EARLIER boot wrote are
//!               judged through duty 2's boot pass, and the pass is recorded in `.state/seat-wake.json` (`boot_id`,
//!               `done_at`, `boot`), so every later look this boot reads "ran this boot" and judges nothing again.
//!
//! WHAT THE TICK NEVER DOES (lane/gen5-d2-idle-assigned-seatwake-1210). The port it replaces judged EVERY registered seat
//! on EVERY look with no rest gate, so a CRASHED seat under an owner's rest read `resume`, spent a counted start, and was
//! emitted again each 30 s. Now: a resting seat is a quiet skip (the boot pass reads the rest record itself, as gen3's
//! resume door did), a desired-down record is a quiet skip, a fleet hold written this boot (`.state/fleet-hold`) holds
//! every start, and a seat is judged at most once a boot. The ONCE-A-BOOT pass starts each CRASHED member of the pre-boot
//! live set through `fleet seat resume` (meta 3d6e75a0, 12-13: a power outage comes back unattended; vendor-cli members
//! judged by SeatsDuty::boot_eval), capped by fleet_wake.resume_tries_per_boot; a wake on a running box starts nothing.
//! NOT PORTED, said here so silence is not read as health: gen3's headless supervisor (`supervise`, each look
//! over `seats.supervise_hosts`), the live set's session and pane notes and orphan re-adopt, and the width report's
//! telemetry rows (its reader — `fleet_wake.width_report_s` — is wired: `Tick::width_reading`, gen3 seatwake.py:780).

use crate::wake::boot::{Action, PassConfig, PassHooks, PassRow, SeatEval};
use crate::wake::live_set::{HOLD_MARKER, LIVE_DIR, RECORD};
use crate::SeatsDuty;
use fleetd_bones::clock::{hold, Body, Ctx, Mount, Outcome};
use fleetd_bones::Bones;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

pub const TICK: &str = "timer:kernel:tick:seat-wake";
pub const PROJECTION: &str = "seat-wake";
/// Who the waker's own acts are by (gen3 seatwake.py `SENDER`).
pub const SENDER: &str = "seat-wake";
/// Who the boot pass's starts are counted as (gen3 `_boot_acts(by="boot")`): never `hand`, so the restart cap holds.
pub const BOOT_BY: &str = "boot";
/// The event seat-health emits when a mass crash rises (crate::healthtick::CrashWatch), and who the waker's pass over it is
/// by: never `hand`, so the restart cap (fleet_wake.resume_tries_per_boot) bounds it with the boot pass.
pub const MASS_CRASH_EVENT: &str = "seat.mass_crash";
pub const MASS_CRASH_BY: &str = "mass-crash";
const DUTY: u8 = 2;
const DOC: &str = "the seat waker: live set, post-reboot resume and the headless supervisor";

/// The waker's settings, by gen3's names; every threshold is one (shipped_fleet.json carries each default and bound).
#[derive(Clone, Debug)]
pub struct Settings {
    pub enabled: bool,
    pub look_s: f64,
    pub resume_tries_per_boot: usize,
    pub reattach_orphans: bool,
    /// `seats.live_set_every_s`.
    pub live_set_every_s: f64,
    /// `seats.live_set_refresh_s`.
    pub live_set_refresh_s: f64,
    /// `seats.live_set_carry_s`.
    pub live_set_carry_s: f64,
    /// `fleet_wake.boot_settle_s`.
    pub boot_settle_s: f64,
    /// `fleet_wake.width_report_s`: the seconds after this boot's pass the waker reports one width line per
    /// seat it resumed (gen3 seatwake.py `width_report`, :780; task/12024: a seat back at zero lanes sat an
    /// hour under width without the report ever coming).
    pub width_report_s: f64,
    /// `proxy.rerender_follow` (gen3 `seatwake.py:257`): whether this look brings each proxied seat's
    /// proxy config to today's render at its turn boundary. Off by default, as gen3 reads it (`is True`).
    pub rerender_follow: bool,
    /// `seats.mass_crash_auto_resume`: whether a mass crash seat-health raised is resumed by this waker on its own.
    pub mass_crash_auto_resume: bool,
    /// `seats.mass_crash_window_s`: the waker's mass-crash pass runs at most once inside it; a crash heard inside it runs at its end.
    pub mass_crash_window_s: f64,
}

impl Settings {
    fn read(bones: &Bones) -> Self {
        let s = bones.settings();
        let num = |k: &str, d: f64| s.raw(k).and_then(Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(d);
        Self {
            enabled: s.raw("seats.seat_wake").and_then(Value::as_bool).unwrap_or(true),
            look_s: s.raw("bones.seat_wake.look_s").and_then(Value::as_f64).unwrap_or(30.0),
            resume_tries_per_boot: s.raw("fleet_wake.resume_tries_per_boot").and_then(Value::as_u64).unwrap_or(2) as usize,
            reattach_orphans: s.raw("seats.reattach_orphans").and_then(Value::as_bool).unwrap_or(true),
            live_set_every_s: num("seats.live_set_every_s", 300.0),
            live_set_refresh_s: num("seats.live_set_refresh_s", 3600.0),
            live_set_carry_s: num(crate::wake::live_set::CARRY_KEY, crate::wake::live_set::CARRY_DEFAULT_S),
            boot_settle_s: num("fleet_wake.boot_settle_s", 90.0),
            width_report_s: num("fleet_wake.width_report_s", 600.0),
            // gen3 reads the gate as `is True`: only an explicit boolean on follows, so an absent or
            // non-boolean setting leaves it off (the pre-port behaviour, which a person's flag can still do).
            rerender_follow: s.raw("proxy.rerender_follow").and_then(Value::as_bool).unwrap_or(false),
            mass_crash_auto_resume: s.raw("seats.mass_crash_auto_resume").and_then(Value::as_bool).unwrap_or(true),
            mass_crash_window_s: num("seats.mass_crash_window_s", 300.0),
        }
    }
}

#[derive(Default)]
struct State {
    last_rows: Vec<PassRow>,
    /// What the last look that found a lost relaunch said (gen3 `last["relaunch"]`).
    relaunch: Option<String>,
    /// The last live-set and boot-pass readings (gen3 `last["live_set"]`, `last["boot"]`).
    live: Option<String>,
    boot: Option<String>,
    /// The last look's width report reading (gen3 `last["width"]`).
    width: Option<String>,
    /// The last proxy-follow reading (`proxy.rerender_follow`), for the projection.
    follow: Option<String>,
    /// The last mass-crash reading: what the pass over a crash seat-health raised resumed, or why it did not.
    mass_crash: Option<String>,
    events: Vec<(String, String, String)>,
}

pub(crate) struct LiveHooks<'a> {
    duty: &'a SeatsDuty,
    /// One census walked before the pass: every member is judged against the same pre-start reading.
    census: crate::census::Census,
    records: BTreeMap<String, Option<Map<String, Value>>>,
    members: Vec<String>,
    /// `seats.reattach_orphans`: the pass rebinds each member before it judges any (gen3 boot pass: `fleet seat rebind
    /// --all --apply` first), so a seat whose pane host restored its process is bound, never started twice.
    reattach: bool,
    /// What that rebind moved, for the reading.
    pub(crate) rebound: Vec<String>,
}

/// The once-a-boot pass's hooks over `members` (the tick's own, and the power-cut tooth's).
pub(crate) fn tick_hooks<'a>(duty: &'a SeatsDuty, members: &[String]) -> LiveHooks<'a> {
    let reg = duty.register();
    let records = members.iter().map(|s| (s.clone(), reg.get_map(s).ok().flatten())).collect();
    LiveHooks { duty, census: duty.walk_census(), records, members: members.to_vec(), reattach: false, rebound: Vec::new() }
}

impl LiveHooks<'_> {
    pub(crate) fn reattaching(mut self, on: bool) -> Self {
        self.reattach = on;
        self
    }
}

impl<'a> PassHooks for LiveHooks<'a> {
    /// Each member's record pointed at the process and pane it runs in (crate::wake::rebind, the hand pass's own step),
    /// then the census and records read again so the judging sees what the rebind wrote.
    fn rebind(&mut self, _by: &str) {
        use crate::wake::rebind::RebindOutcome as R;
        if !self.reattach { return; }
        let Ok(panes) = self.duty.read_panes() else { return };
        let before = self.rebound.len();
        for seat in &self.members {
            if let R::Adopted(line) | R::Rebound(line) = self.duty.rebind_seat(seat, &self.census, &panes, self.duty.proc_root(), true, || {}) {
                self.rebound.push(line);
            }
        }
        if self.rebound.len() > before {
            let reg = self.duty.register();
            self.census = self.duty.walk_census();
            self.records = self.members.iter().map(|s| (s.clone(), reg.get_map(s).ok().flatten())).collect();
        }
    }
    fn eval_seat(&mut self, seat: &str) -> SeatEval {
        let record = self.records.get(seat).cloned().flatten();
        let has_record = record.is_some();
        // A desired-down record is the owner's word that the seat stays down (gen3 resume.plan's refusal): a quiet skip. The
        // rest record is read by the boot pass itself (wake::boot::run_pass_with_mode), for every caller.
        let down = record.as_ref().and_then(crate::wake::rest::down_of).map(|d| crate::wake::rest::describe_down(&d));
        match self.duty.boot_eval(seat, &self.census) {
            Ok((state, why)) => SeatEval { has_record, record_error: None, state, state_reason: why, resume_refusal: down, drain_rest: None },
            Err(e) => SeatEval { has_record, record_error: Some(e.clone()), state: "Unknown".into(), state_reason: e, resume_refusal: down, drain_rest: None },
        }
    }
    /// A Crashed member of the pre-boot live set comes back through `fleet seat resume`, as the waker's own act (gen3
    /// seatwake `_boot_acts`; meta 3d6e75a0 12-13: a power outage must come back unattended). Capped by
    /// fleet_wake.resume_tries_per_boot; `seats.seat_wake` off acts on nothing.
    fn start_seat(&mut self, seat: &str) -> Result<String, String> {
        self.duty.boot_resume_as_kernel(seat)
    }
    fn prove_live(&mut self, seat: &str) -> Result<(), String> {
        // Proof of a start is its program running (as `fleet seat supervise --boot`'s own proof): a resumed seat mid its
        // boot turn reads Working, Listening or Unknown by its turn, none of which says the start failed.
        match self.duty.verdict(seat) {
            Ok((_, f)) if f.program == crate::Fact::word(crate::state::RUNNING) => Ok(()),
            Ok((v, _)) => Err(format!("{seat} reads {}: no live process observed after start", v.state)),
            Err(e) => Err(e),
        }
    }
}

/// gen3 `boot_id`: None when it does not read, which every step reads as "nothing proves a reboot" and acts on nothing.
pub(crate) fn host_boot_id() -> Option<String> {
    fleetd_infra::fs::read_regular(Path::new("/proc/sys/kernel/random/boot_id"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// gen3 `boot_epoch`: /proc/stat's btime.
pub(crate) fn host_btime() -> Option<f64> {
    let stat = fleetd_infra::fs::read_regular(Path::new("/proc/stat")).ok().and_then(|b| String::from_utf8(b).ok())?;
    stat.lines().find_map(|l| l.strip_prefix("btime "))?.trim().parse().ok()
}

fn stamp(at: f64) -> String {
    crate::wake::rest::epoch_ts(at)
}

fn state_dir(global: &Path) -> std::path::PathBuf {
    global.join(".state")
}

/// gen3 `held`: a fleet hold written this boot (gen 1's marker), which holds every automatic start until the next reboot.
pub fn held(global: &Path, btime: Option<f64>) -> bool {
    let Ok(at) = std::fs::metadata(state_dir(global).join(HOLD_MARKER)).and_then(|m| m.modified()) else { return false };
    let at = at.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    btime.is_some_and(|b| at >= b)
}

/// gen3 `pre_boot`: {seat: entry} of the newest live set an EARLIER boot wrote; empty when there is none or it won't read.
pub fn pre_boot(global: &Path, boot: &str) -> BTreeMap<String, Value> {
    let Ok(entries) = std::fs::read_dir(state_dir(global).join(LIVE_DIR)) else { return BTreeMap::new() };
    let newest = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".json")?.to_owned();
            (id != boot).then_some(())?;
            Some((e.metadata().ok()?.modified().ok()?, id))
        })
        .max_by(|a, b| a.0.cmp(&b.0));
    let Some((_, id)) = newest else { return BTreeMap::new() };
    match crate::wake::read::live_set(global, &id) {
        Ok(Some(set)) => set.seats,
        _ => BTreeMap::new(),
    }
}

/// Each seat with a live main process this boot, and the sessions its mains hold (None: a main that names none).
pub type Live = BTreeMap<String, Vec<Option<String>>>;

/// The census's live mains by seat (gen3 `census["by_seat"]`, children dropped).
pub fn live_of(census: &crate::census::Census) -> Live {
    census
        .by_seat
        .iter()
        .map(|(seat, pids)| (seat.clone(), census.rows.iter().filter(|r| pids.contains(&r.pid) && !r.child).map(|r| r.session.clone()).collect::<Vec<_>>()))
        .filter(|(_, mains)| !mains.is_empty())
        .collect()
}

/// gen3 `live_set`: rewrite this boot's live set when it moved; -> a one-line reading. `complete` is the census's own
/// "every source read" (a member live this boot that a complete census finds dead is dropped, never carried).
///
/// THE SEED IS READ ONCE (lane/liveset-stamp-live-1213, a departure from gen3, which merged the earlier boot's set on every
/// write): the earlier boot's members are carried into this boot's set only when this boot's set does not exist yet. gen3's
/// merge on every write undid the drop: the write after a member was dropped found it missing from this boot's set and
/// carried it again from the earlier boot's, with that boot's stale `last_live`. On boot 5b6849fd (12-13, the hub move)
/// fleet-seats-expert (Claude) and a codex seat were stamped live at 05:35Z and 06:05Z, stopped before the move, dropped,
/// and at 07:07Z read carried again with their 12-07 stamps; the next boot's set inherited those, so
/// `fleet seat supervise --boot` named both "carried forward, last live 2026-12-07".
#[allow(clippy::too_many_arguments)] // the fleet dir, the boot, its btime, the reading, its completeness, the clock and the settings
///
/// A seat a pending mass crash names (`held`, the seat waker's crash not yet passed over) is never dropped so: the census
/// finds it dead because it crashed, and its pass reads it Crashed only while the live set still expects it (neon HOLD
/// 13-12 #2: the look ran during the settle and the pass skipped the very seats the crash named). Its entry stands as it
/// was until the pass has acted; the carry bound still ends it.
pub fn write_live_set(global: &Path, boot: &str, btime: Option<f64>, live: &Live, complete: bool, held: &BTreeSet<String>, now: f64, s: &Settings) -> String {
    let path = state_dir(global).join(LIVE_DIR).join(format!("{boot}.json"));
    let (doc, first): (Map<String, Value>, bool) = match crate::wake::read::read_regular(&path) {
        Ok(None) => (Map::new(), true),
        Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => (m, false),
            _ => return format!("{} does not read as an object; not rewritten", path.display()),
        },
        Err(why) => return format!("{why}; not rewritten"),
    };
    let before: Map<String, Value> = doc.get("seats").and_then(Value::as_object).cloned().unwrap_or_default();
    let last_live = crate::wake::live_set::last_live;
    let mut seats = Map::new();
    for (seat, sessions) in live {
        let mut entry = json!({"session": sessions.first().cloned().flatten(), "via": "live", "last_live": stamp(now)});
        if let Some(held) = before.get(seat) {
            // Unchanged but for the clock: the stamp stands until the refresh bound, so the file is not rewritten each look.
            if held.get("session") == Some(&entry["session"]) && held.get("via").and_then(Value::as_str) == Some("live") && last_live(held).is_some_and(|a| now - a < s.live_set_refresh_s) {
                entry["last_live"] = held["last_live"].clone();
            }
        }
        seats.insert(seat.clone(), entry);
    }
    let (n_live, mut n_held) = (seats.len(), 0);
    // The earlier boot's set seeds this boot's once; after that a member missing from this boot's set was dropped by it.
    let candidates: Map<String, Value> = if first { pre_boot(global, boot).into_iter().collect() } else { before.clone() };
    for (seat, entry) in candidates {
        if seats.contains_key(&seat) || !entry.is_object() {
            continue;
        }
        if last_live(&entry).is_some_and(|a| now - a > s.live_set_carry_s) {
            continue; // not read live within the carry bound: gone
        }
        let was_live = before.get(&seat).and_then(|e| e.get("via")).and_then(Value::as_str).is_some_and(|v| v == "live" || v == "process");
        if complete && was_live {
            // Live this boot, and a complete census finds it dead: no reboot to blame, unless a pending mass crash names it.
            if held.contains(&seat) {
                seats.insert(seat, entry);
                n_held += 1;
            }
            continue;
        }
        let mut carried = entry;
        carried["via"] = json!("carried");
        seats.insert(seat, carried);
    }
    let n_carried = seats.len() - n_live - n_held;
    let n_carried = if n_held > 0 { format!("{n_carried} carried, {n_held} held for the mass-crash pass") } else { format!("{n_carried} carried") };
    if seats == before {
        return format!("{n_live} live, {n_carried}; unchanged");
    }
    let mut out = json!({"v": 1, "boot_id": boot, "btime": (btime.unwrap_or(0.0) as i64).to_string(), "written": stamp(now),
                         "seats": seats, "writer": "fleetd seat-wake"});
    if let Some(r) = doc.get("recipes") {
        out["recipes"] = r.clone(); // gen 1's exact recipes, carried for a rollback's sweep
    }
    match crate::wake::write_atomic_json(&path, &out) {
        Ok(()) => format!("{n_live} live, {n_carried}; written"),
        Err(why) => format!("{n_live} live, {n_carried}; NOT written ({why})"),
    }
}

fn read_record(global: &Path) -> Result<Map<String, Value>, String> {
    match crate::wake::read::read_regular(&state_dir(global).join(RECORD))? {
        None => Ok(Map::new()),
        Some(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => Ok(m),
            _ => Err(format!("the seat-wake record .state/{RECORD} does not read as an object")),
        },
    }
}

/// gen3 `boot_pass`'s gate: Ok(the pre-boot live set's members) when this boot's pass is due now, else Err(the reading).
/// The reboot pass's readiness to type its boot line (gen3 panewake's observer waited for the resumed pane): the seat's
/// program runs and it reads between turns through the one turn reader (crate::gather::LiveReads::turn, which folds
/// crate::working's signals), so a pane still restoring, mid-turn or unread types nothing yet.
pub fn boot_ready(duty: &SeatsDuty, seat: &str) -> bool {
    matches!(duty.verdict(seat), Ok((_, facts))
        if facts.program.as_word() == Some(crate::state::RUNNING) && facts.turn.as_word() == Some(crate::state::TURN_BETWEEN))
}

fn done_this_boot<'a>(record: &'a Map<String, Value>, boot: &str) -> Option<&'a str> {
    if record.get("boot_id").and_then(Value::as_str) != Some(boot) { return None; }
    record.get("done_at").and_then(Value::as_str)
}

/// `panes` answers whether the pane host is up; `ready_at` is when it first answered this boot.
pub fn boot_due(global: &Path, boot: &str, now: f64, panes: impl FnOnce() -> Result<(), String>, ready_at: &mut Option<f64>, settle_s: f64) -> Result<Vec<String>, String> {
    let record = read_record(global)?;
    if let Some(at) = done_this_boot(&record, boot) {
        return Err(format!("ran this boot at {at}"));
    }
    if let Err(why) = panes() {
        *ready_at = None;
        return Err(format!("the pane host is not up ({}); the next look tries again", why.chars().take(200).collect::<String>()));
    }
    let ready = *ready_at.get_or_insert(now);
    if now - ready < settle_s {
        return Err(format!("the pane host answered {}s ago; waiting {}s for it to restore its own panes", (now - ready) as i64, settle_s as i64));
    }
    let progress = BootProgress::read(&record, boot)?;
    let mut members = pre_boot(global, boot).into_keys().collect::<BTreeSet<_>>();
    members.extend(progress.pending);
    members.extend(progress.checking.into_keys());
    Ok(members.into_iter().collect())
}

pub const BOOT_MODE: &str = "seats.boot_resume_mode";
const BOOT_PROGRESS: &str = "boot_progress";
const RESERVED: &str = "this wave reserved a start; its outcome has not been recorded";

#[derive(serde::Serialize, serde::Deserialize)]
struct BootProofSlot {
    since: f64,
    /// Some for a reservation without an outcome, None once the outcome was recorded.
    attempts_before: Option<usize>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct BootProgress {
    boot: String,
    pending: BTreeSet<String>,
    checking: BTreeMap<String, BootProofSlot>,
    rows: BTreeMap<String, PassRow>,
}

impl BootProgress {
    fn read(record: &Map<String, Value>, boot: &str) -> Result<Self, String> {
        if let Some(raw) = record.get(BOOT_PROGRESS) {
            let previous = raw.get("boot").and_then(Value::as_str).ok_or("the boot return progress has no boot id")?;
            if previous == boot {
                return serde_json::from_value(raw.clone()).map_err(|e| format!("the boot return progress does not read: {e}"));
            }
        }
        Ok(Self { boot: boot.into(), ..Self::default() })
    }

    fn save(&self, global: &Path, done: Option<f64>) -> Result<(), String> {
        // reserve_try writes under this same record lock. The outer boot-pass lock protects the wave, not `tries`.
        let _record = crate::wake::lock_file(&state_dir(global).join(format!("{RECORD}.lock")))?;
        let mut record = read_record(global)?;
        record.insert("v".into(), json!(1));
        if let Some(at) = done {
            record.remove(BOOT_PROGRESS);
            record.insert("boot_id".into(), json!(&self.boot));
            record.insert("done_at".into(), json!(stamp(at)));
            record.insert("boot".into(), json!(self.rows.values().collect::<Vec<_>>()));
            record.insert("boot_by".into(), json!(BOOT_BY));
        } else {
            record.insert(BOOT_PROGRESS.into(), json!(self));
        }
        crate::wake::write_atomic_json(&state_dir(global).join(RECORD), &Value::Object(record))
    }
}

/// Rebind at most once before judging a wave and once after resumes. In manual mode, no rebind is made.
struct BoundBootHooks<'a, H>(&'a mut H);
impl<H: PassHooks> PassHooks for BoundBootHooks<'_, H> {
    fn rebind(&mut self, _: &str) {}
    fn eval_seat(&mut self, seat: &str) -> SeatEval { self.0.eval_seat(seat) }
    fn start_seat(&mut self, seat: &str) -> Result<String, String> { self.0.start_seat(seat) }
    fn prove_live(&mut self, seat: &str) -> Result<(), String> { self.0.prove_live(seat) }
}

pub struct BootStep {
    pub rows: Vec<PassRow>,
    pub reading: String,
}

/// Say in its project's room that the boot pass could not start a project's lead, once per boot (the key carries the
/// boot, so a lead that fails twice gives one row). It reads the seat's record here: `order_records` covers only the
/// seats this pass queued. A post that does not land is said on the row it keeps (task/13889).
fn note_failed_lead(duty: &SeatsDuty, register: &crate::record::Register, boot: &str, seat: &str, how: &str, why: &str, row_why: &mut String) {
    let Ok(Some(rec)) = register.get_map(seat) else { return };
    if rec.get("role").and_then(Value::as_str) != Some("lead") { return; }
    let Some(room) = rec.get("project").and_then(Value::as_str) else { return };
    let Some(post) = &duty.room_post else { return };
    let text = format!("[fleet boot] @{seat}: the boot pass could not start the lead of this project ({how}: {why}). A lead down is not retried once its tries are used up; start it by hand with `fleet seat resume {seat}`.");
    if let Err(err) = post(room, &text, &format!("boot/lead-failed/{boot}/{seat}")) {
        *row_why = format!("{row_why}; the lead notice did not post ({err})");
    }
}

/// The resident and the Orca unit advance the same boot, never two concurrent start loops. Each call runs at most one
/// bounded wave and returns; the next resident look proves it and takes the next wave without parking a front worker.
pub fn boot_acts(duty: &SeatsDuty, boot: &str, cfg: &PassConfig, members: &[String], hooks: &mut impl PassHooks) -> Result<BootStep, String> {
    let register = duty.register();
    let global = &register.global_dir();
    let state = state_dir(global);
    crate::home::create_private_dir(&state).map_err(|e| e.to_string())?;
    let _wave = match fleetd_infra::fs::LockGuard::try_exclusive(&state.join(format!("{RECORD}.boot.lock"))) {
        Ok(lock) => lock,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(BootStep { rows: Vec::new(), reading: "the other boot caller is advancing this wave".into() }),
        Err(e) => return Err(format!("the boot pass lock did not read: {e}")),
    };
    let record = read_record(global)?;
    if let Some(at) = done_this_boot(&record, boot) {
        return Ok(BootStep { rows: Vec::new(), reading: format!("ran this boot at {at}") });
    }
    let mut progress = BootProgress::read(&record, boot)?;
    progress.pending.extend(members.iter().filter(|s| !progress.rows.contains_key(*s)).cloned());
    let knobs = duty.boot_stagger_config();
    let active = duty.boot_auto() && !cfg.held;
    let mut rows = Vec::new();
    let mut again = Vec::new();
    for (seat, slot) in &progress.checking {
        let result = hooks.prove_live(seat);
        if result.is_err() && active && cfg.now - slot.since < knobs.check_s { continue; }
        let prior = progress.rows.get(seat).ok_or_else(|| format!("the boot proof slot for {seat} has no start row"))?;
        // A lost outcome isn't proof that no launch happened. Only an unchanged, readable try count can prove the
        // front stopped before reaching the launch hook. This seat can then go back in line and be judged afresh.
        let untouched = slot.attempts_before.is_some_and(|before| crate::wake::boot::attempt_count(&record, boot, seat) == Some(before));
        if result.is_err() && active && untouched { again.push(seat.clone()); continue; }
        let suffix = if slot.attempts_before.is_some() && !untouched { "; a launch may have been attempted, so it is not repeated automatically" } else { "" };
        rows.push(match result {
            Ok(()) => PassRow { seat: seat.clone(), action: Action::Resumed, why: format!("{}; its process now reads Running", prior.why) },
            Err(why) => {
                let mut said = format!("{}; boot proof ended without a running process ({why}){suffix}", prior.why);
                // The proof time ran out: that is the end of the wait, not a fresh "not yet" (task/13889).
                let why_now = said.clone();
                note_failed_lead(duty, &register, boot, seat, Action::Unproven.hand(), &why_now, &mut said);
                PassRow { seat: seat.clone(), action: Action::Unproven, why: said }
            }
        });
    }
    for seat in again {
        progress.checking.remove(&seat);
        progress.rows.remove(&seat);
        progress.pending.insert(seat);
    }
    for row in &rows {
        progress.checking.remove(&row.seat);
        progress.rows.insert(row.seat.clone(), row.clone());
    }
    let order_records = progress.pending.iter().chain(progress.checking.keys()).filter_map(|s| {
        register.get_map(s).ok().flatten().map(|record| (s.clone(), record))
    }).collect();
    let ordered = crate::nodedrain::return_order(&progress.pending.iter().cloned().collect::<Vec<_>>(), &order_records, &knobs.order);
    if active { hooks.rebind(BOOT_BY); }
    let mut hooks = BoundBootHooks(hooks);
    let plan = crate::wake::boot::run_pass_with_mode(global, boot, BOOT_BY, cfg, false, &ordered, &mut hooks);
    let mut ready = Vec::new();
    for row in plan {
        if active && row.action == Action::Planned { ready.push(row.seat); continue; }
        progress.pending.remove(&row.seat);
        progress.rows.insert(row.seat.clone(), row.clone());
        rows.push(row);
    }
    let checking = progress.checking.keys().cloned().collect::<Vec<_>>();
    let wave = crate::nodedrain::return_wave(&ready, &checking, &order_records, &knobs);
    if !wave.is_empty() {
        // Write the reserved proof slots before doing anything. A front that dies inside a launch cannot cause the
        // new front to repeat that launch or exceed the batch while the start's outcome is unknown.
        for seat in &wave {
            let before = crate::wake::boot::attempt_count(&record, boot, seat).ok_or_else(|| format!("the boot start count for {seat} does not read"))?;
            progress.pending.remove(seat);
            progress.checking.insert(seat.clone(), BootProofSlot { since: cfg.now, attempts_before: Some(before) });
            progress.rows.insert(seat.clone(), PassRow { seat: seat.clone(), action: Action::Unproven, why: RESERVED.into() });
        }
        progress.save(global, None)?;
        let launched = duty.run_boot_pass(boot, BOOT_BY, cfg, &wave, &mut hooks);
        let rebind = cfg.reattach_orphans && launched.iter().any(|r| matches!(r.action, Action::Resumed | Action::Unproven));
        let tried = read_record(global).ok();
        for mut row in launched {
            if row.action == Action::Unproven {
                if let Some(slot) = progress.checking.get_mut(&row.seat) { slot.attempts_before = None; }
                progress.rows.insert(row.seat.clone(), row);
                continue;
            }
            let before = progress.checking.remove(&row.seat).and_then(|slot| slot.attempts_before);
            // A start that failed for a reason that can pass (a process still ending, a lock, a slow keyring) is judged and
            // started again at the next look while its tries last. One whose try was not counted is never repeated.
            let tries = tried.as_ref().and_then(|record| crate::wake::boot::attempt_count(record, boot, &row.seat));
            let again = tries.zip(before).is_some_and(|(now, before)| now > before && now < cfg.resume_tries_per_boot);
            if active && row.action == Action::Failed && again && crate::wake::boot::start_failure_can_pass(&row.why) {
                row.why.push_str(&format!("; it goes back in line while its tries last ({})", crate::wake::boot::TRIES_KEY));
                progress.rows.remove(&row.seat);
                progress.pending.insert(row.seat.clone());
                rows.push(row);
                continue;
            }
            // task/13889: a lead that is finally not started is said in its room; a fresh Unproven is only "not proven yet".
            if matches!(row.action, Action::Failed | Action::Capped) {
                let why_now = row.why.clone();
                note_failed_lead(duty, &register, boot, &row.seat, row.action.hand(), &why_now, &mut row.why);
            }
            rows.push(row.clone());
            progress.rows.insert(row.seat.clone(), row);
        }
        if rebind { hooks.0.rebind(BOOT_BY); }
    }
    let done = progress.pending.is_empty() && progress.checking.is_empty();
    progress.save(global, done.then_some(cfg.now))?;
    let reading = if cfg.held {
        "automatic boot return held; no seats started".into()
    } else if !active {
        format!("manual boot return ({BOOT_MODE} or seats.seat_wake off): no seats started; run `fleet seat resume <seat>` for a Planned seat")
    } else if done {
        format!("ran the pre-boot live set ({} seat(s))", progress.rows.len())
    } else {
        format!("boot return continues on the next look: {} waiting to start; {} awaiting process proof", progress.pending.len(), progress.checking.len())
    };
    Ok(BootStep { rows, reading })
}

/// Whether the mass-crash pass may run now (neon 87aadd43 #1): never while the pane host errs, so a host still down a
/// settle after the crash neither spends a restart try on a start that cannot land nor stamps the window, and the crash
/// stays pending; `fleet_wake.boot_settle_s` counts from the look the host first answered at or after `heard` (boot_due's
/// own gate). Ok: run it. Err: the reading that says why not yet.
pub(crate) fn crash_due(heard: f64, now: f64, panes: Result<(), String>, ready: &mut Option<f64>, settle_s: f64) -> Result<(), String> {
    if let Err(why) = panes {
        *ready = None;
        return Err(format!("waiting for the pane host, which does not answer ({}); no start is tried until it does", why.chars().take(200).collect::<String>()));
    }
    let at = *ready.get_or_insert(now.max(heard));
    if now - at < settle_s {
        return Err(format!("the pass runs in {}s, once the pane host has restored its own panes (fleet_wake.boot_settle_s)", (settle_s - (now - at)).ceil() as i64));
    }
    Ok(())
}

/// The mass-crash pass itself: the boot pass by `MASS_CRASH_BY` over `members`, rebinding first when `reattach`.
/// -> its rows and what its rebind moved.
pub(crate) fn mass_crash_acts(duty: &SeatsDuty, boot: &str, cfg: &PassConfig, members: &[String], reattach: bool) -> (Vec<PassRow>, Vec<String>) {
    let mut hooks = tick_hooks(duty, members).reattaching(reattach);
    let rows = duty.run_boot_pass(boot, MASS_CRASH_BY, cfg, members, &mut hooks);
    (rows, hooks.rebound)
}

struct Tick {
    duty: Arc<SeatsDuty>,
    state: Arc<Mutex<State>>,
    settings: Settings,
    watches: Arc<crate::panewake_watches::WatchQueue>,
    /// When the live set is next read (gen3 `next_live`). None until the first look, which sets it one
    /// `seats.live_set_every_s` ahead: a start reads no census for it (the census walks every process on the box), as
    /// the seat-facts publisher's first pass waits one period (db3e03d47c). The earlier boot's file is what a reboot reads.
    next_live: Option<f64>,
    /// When the pane host first answered this boot (gen3 `ready_at`).
    ready_at: Option<f64>,
    /// A mass crash seat-health raised and this waker has not yet passed over: when it was heard, and its seats.
    crash: Option<(f64, BTreeSet<String>)>,
    /// When the pane host first answered after that crash was heard (as `ready_at` is for the boot pass): its settle
    /// counts from here, and an error read clears it.
    crash_ready: Option<f64>,
    /// When the last mass-crash pass ran (`seats.mass_crash_window_s` bounds it to once a window).
    crash_acted: Option<f64>,
}

impl Drop for Tick {
    fn drop(&mut self) {
        self.watches.stop();
    }
}

impl Tick {
    /// One follow look over every proxied seat (gen3 `_follow_proxies`, seatwake.py:397-407): the latch decides
    /// whether a row is emitted, so a skip says why once per episode and a render says it once. A seat's own refusal
    /// or a render error is that seat's line, never the whole look's: gen3 emits the reason once and waits
    /// `proxy.rerender_follow_retry_s` before it tries that seat again. Returns the one line the projection shows.
    fn follow_proxies(&self, now: f64) -> String {
        let reg = self.duty.register();
        let Ok(names) = reg.names() else { return "proxied seats did not read; no follow".to_owned() };
        let names: Vec<String> = names.into_iter().collect();
        let mut done = 0usize;
        let mut said: Vec<String> = Vec::new();
        let verdicts = self.duty.verdicts(&names);
        let Ok(mut latch) = self.duty.proxy_follow_latch() else { return "proxy follow latch poisoned".to_owned() };
        for seat in &names {
            let Ok(Some(mut rec)) = reg.get_map(seat) else { continue };
            // gen3 follows only a seat whose record names a harness of claude-proxy.
            if rec.get("harness").and_then(Value::as_str) != Some("claude-proxy") { continue; }
            rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
            // The verdict is the seat's state word: an unwritten record is no verdict, and its own error is the aside's
            // reason, so a seat that is not between turns is deferred rather than torn mid-request (gen3's `verdict`).
            const UNKNOWN_WORD: &str = "UNKNOWN";
            let v = match verdicts.get(seat) {
                Some(Ok(state)) => Some((state.as_str(), None)),
                Some(Err(why)) => Some((UNKNOWN_WORD, Some(why.as_str()))),
                None => None,
            };
            match latch.step(&rec, &reg.global_dir(), self.duty.proxy_ensure_ref(), v) {
                Ok((row, emitted)) => {
                    done += 1;
                    if emitted && said.len() < 8 { said.push(format!("{} {}", row.seat, row.action)); }
                }
                Err(err) => { if said.len() < 8 { said.push(format!("{seat} refused: {err}")); } }
            }
        }
        let tail = if said.is_empty() { String::new() } else { format!(": {}", said.join(", ")) };
        format!("followed {done} proxied seat(s) at {now:.0}{tail}")
    }

    fn observe_action(&self, row: &PassRow, boot: &str, now: f64) {
        use crate::duty::{seat_type_as, TypeAs};
        use crate::panewake_watches::{boot_watch, nag_watch, StartedWatch, WatchOutcome};
        let started: StartedWatch = match row.action {
            Action::Resumed => {
                let duty = Arc::clone(&self.duty);
                let seat = row.seat.clone();
                let gen_id = format!("{boot}:{}", now as u64);
                let (ready_duty, ready_seat) = (Arc::clone(&self.duty), row.seat.clone());
                boot_watch(
                    Arc::clone(&self.watches),
                    &row.seat,
                    &gen_id,
                    Duration::from_secs(30),
                    Duration::from_secs(1),
                    || true,
                    // The boot line waits for the resumed pane to read between turns (gen3's observer), never typed blind.
                    move || boot_ready(&ready_duty, &ready_seat),
                    move |line, _rid| match seat_type_as(&duty, &seat, "panewake", line) {
                        TypeAs::Sent(_) => Ok(()),
                        TypeAs::Held(w) | TypeAs::Refused(w) => Err(w),
                        TypeAs::Usage => Err("empty boot line".into()),
                    },
                )
            }
            Action::Unproven => {
                let duty = Arc::clone(&self.duty);
                let seat = row.seat.clone();
                let record = self.duty.register().get_map(&row.seat).ok().flatten();
                let arm = crate::wake::waiters::seat_arm_said(&self.duty.register().global_dir(), record.as_ref(), &row.seat);
                nag_watch(
                    Arc::clone(&self.watches),
                    &row.seat,
                    None,
                    false,
                    &arm,
                    Duration::from_secs(30),
                    Duration::from_secs(1),
                    || Ok(()),
                    || true,
                    move |line, _rid| match seat_type_as(&duty, &seat, "panewake", line) {
                        TypeAs::Sent(_) => Ok(()),
                        TypeAs::Held(w) | TypeAs::Refused(w) => Err(w),
                        TypeAs::Usage => Err("empty nag line".into()),
                    },
                )
            }
            _ => return,
        };
        if let Some(WatchOutcome::Refused(_) | WatchOutcome::Unknown(_) | WatchOutcome::Busy(_)) = started.immediate {
            let _ = started.worker;
        }
    }

    fn drain_mass_crashes(&mut self, now: f64) {
        for (_, seats) in self.duty.take_mass_crashes() {
            self.crash.get_or_insert_with(|| (now, BTreeSet::new())).1.extend(seats);
        }
    }

    /// THE MASS CRASH (12-13, meta 35d3e8f6): at 15:52:50Z Orca's terminal host died, 13 seats crashed together, and
    /// nothing resumed them until a person ran `fleet seat supervise --boot --apply` at 15:56Z, because the boot pass runs
    /// once a boot. Seat-health raises the crash (`MASS_CRASH_EVENT`, crate::healthtick::CrashWatch); this look hears it
    /// and, once `fleet_wake.boot_settle_s` has passed for the pane host to restore its own panes, runs the boot pass over
    /// the crashed seats (rebind first, then each that still reads Crashed and was live resumed through `fleet seat
    /// resume`, under the rest gate, desired-down, a fleet hold and the restart cap), at most once per
    /// `seats.mass_crash_window_s`; a crash heard inside it is held for its end, never dropped. `seats.mass_crash_auto_resume`
    /// off only says it.
    fn mass_crash(&mut self, ctx: &mut Ctx, now: f64, boot: Option<&str>, btime: Option<f64>, global: &Path) -> bool {
        self.drain_mass_crashes(now);
        let Some((heard, seats)) = self.crash.clone() else { return false };
        let n = seats.len();
        let (reading, rows) = if !self.settings.mass_crash_auto_resume {
            self.crash = None;
            self.crash_ready = None;
            (format!("{n} seat(s) crashed together; none resumed: seats.mass_crash_auto_resume is off"), Vec::new())
        } else if let Err(why) = crash_due(heard, now, self.duty.read_panes().map(|_| ()), &mut self.crash_ready, self.settings.boot_settle_s) {
            hold(&self.state).mass_crash = Some(format!("{n} seat(s) crashed together; {why}"));
            return false;
        } else if let Some(at) = self.crash_acted.filter(|at| now - at < self.settings.mass_crash_window_s) {
            // A SECOND WAVE heard after the pass ran, inside the window (neon HOLD 13-12 #4), is held for the window's end,
            // never dropped: it read "none resumed" and its seats stayed down. Its settle counts meanwhile (crash_due above).
            hold(&self.state).mass_crash = Some(format!("{n} seat(s) crashed together; held: the mass-crash pass ran at {}, so this one runs at {} (once per seats.mass_crash_window_s)",
                stamp(at), stamp(at + self.settings.mass_crash_window_s)));
            return false;
        } else if let Some(boot) = boot {
            self.crash = None;
            self.crash_ready = None;
            self.crash_acted = Some(now);
            let members: Vec<String> = seats.into_iter().collect();
            let cfg = PassConfig {
                btime,
                now,
                resume_tries_per_boot: self.settings.resume_tries_per_boot,
                reattach_orphans: self.settings.reattach_orphans,
                held: held(global, btime),
                has_drain_manifest: false,
            };
            let (rows, rebound) = mass_crash_acts(&self.duty, boot, &cfg, &members, self.settings.reattach_orphans);
            let resumed: Vec<&str> = rows.iter().filter(|r| r.action == Action::Resumed).map(|r| r.seat.as_str()).collect();
            let rebound = if rebound.is_empty() { String::new() } else { format!("; rebound {}", rebound.join(", ")) };
            let said = format!("{n} seat(s) crashed together; the pass resumed {}{}{rebound}", resumed.len(),
                if resumed.is_empty() { String::new() } else { format!(": {}", resumed.join(", ")) });
            (said, rows)
        } else {
            self.crash = None;
            self.crash_ready = None;
            (format!("{n} seat(s) crashed together; none resumed: this boot's id does not read, so no start can be counted"), Vec::new())
        };
        for row in &rows {
            if matches!(row.action, Action::Skip | Action::Unknown) { continue; }
            if let Some(b) = boot { self.observe_action(row, b, now); }
            let act = format!("{:?}", row.action).to_lowercase();
            let key = format!("{}@{}", row.seat, (now * 1e6).round() as i64);
            ctx.emit("seat.woken", &key, json!({"by": MASS_CRASH_BY, "seat": row.seat, "action": act, "why": row.why}));
            hold(&self.state).events.push((MASS_CRASH_BY.into(), row.seat.clone(), act));
        }
        let mut st = hold(&self.state);
        st.mass_crash = Some(reading);
        if st.events.len() > 50 { let drop = st.events.len() - 50; st.events.drain(0..drop); }
        true
    }

    /// gen3 `width_report` (seatwake.py:762-798)'s reading for this look: the waker reports one width line
    /// per seat the boot pass resumed, and the report's bound is `fleet_wake.width_report_s` seconds after
    /// the pass's stamp — a seat that came back and stayed at zero lanes is visible without anyone asking
    /// (task/12024). gen5's waker carries no width telemetry of its own (the `seat.width` pass is
    /// fleetd-planner's), so a due report reads every resumed seat UNKNOWN — gen3's own waker without a
    /// bound reading does the same — and stamps the record once per boot (`width_boot`, `width_at`).
    fn width_reading(&self, global: &Path, boot: &str, now: f64) -> String {
        let record = match read_record(global) {
            Ok(record) => record,
            Err(why) => return format!("the width reading did not read ({why})"),
        };
        if record.get("boot_id").and_then(Value::as_str) != Some(boot) || record.get("done_at").and_then(Value::as_str).is_none() {
            return "the boot pass has not run this boot".to_owned();
        }
        if record.get("width_boot").and_then(Value::as_str) == Some(boot) {
            return format!("reported this boot at {}", record.get("width_at").and_then(Value::as_str).unwrap_or("UNKNOWN"));
        }
        let done_at = record.get("done_at").and_then(Value::as_str).expect("checked above");
        let Some(due) = crate::lifecycle::parse_ts_epoch(done_at) else {
            return "the boot pass's stamp does not read".to_owned();
        };
        let wait = self.settings.width_report_s;
        if now - due < wait {
            return format!("the boot pass ran {done_at}; the report is due {}s after it", wait as i64);
        }
        // Due: gen3 reports once per boot inside the record's ONE write fence (`_update`), stamping
        // width_boot/width_at, and says how many resumed seats it reported.
        let resumed = record.get("boot").and_then(Value::as_array)
            .map(|rows| rows.iter().filter(|r| r.get("action").and_then(Value::as_str) == Some("resumed")).count())
            .unwrap_or(0);
        let said = (|| -> Result<(), String> {
            crate::home::create_private_dir(&state_dir(global)).map_err(|e| e.to_string())?;
            let _fence = crate::wake::lock_file(&state_dir(global).join(format!("{RECORD}.lock")))?;
            let mut fresh = read_record(global)?;
            fresh.insert("width_boot".into(), json!(boot));
            fresh.insert("width_at".into(), json!(stamp(now)));
            crate::wake::write_atomic_json(&state_dir(global).join(RECORD), &Value::Object(fresh))
        })();
        match said {
            Ok(()) => format!("{resumed} resumed seat(s) reported, 0 with idle resources and ready work, {resumed} unmeasured"),
            Err(why) => format!("the report did not record ({why}); the next look tries again"),
        }
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let look_s = if self.settings.look_s.is_finite() {
            self.settings.look_s.clamp(1.0, 86_400.0 * 365.0)
        } else {
            30.0
        };
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(look_s));
        // Off (`seats.seat_wake` false, as on a node), the waker reads and writes nothing, the live set included.
        if !self.settings.enabled {
            return Outcome::Unchanged;
        }
        let now = ctx.now.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        // A RELAUNCH ITS RESIDENT DID NOT LIVE TO FINISH (gen3 task/13481): `fleet seat relaunch` writes each ask down
        // before its work and removes it when it ends; this look finishes or names the ones a stopped resident left. At
        // rest it is one listdir of the records directory.
        // A RELAUNCH QUEUED TO ITS TURN END (crate::relaunchqueue): its exit dialog confirmed, or the seat started again
        // once its queued process is gone. At rest it is one listdir too.
        let mut lost = self.duty.lost_relaunches_as_kernel();
        lost.extend(self.duty.queued_relaunches_as_kernel());
        // A NODE UNDER MAINTENANCE (crate::nodedrain): a node whose hold marker names a drain gen drained, and one whose
        // marker cleared returned (follow_hold); its drained seats' stops queued, and on a return its seats started tier by
        // tier and proven back. At rest it is one listdir of the marker directory and one of the drain records.
        lost.extend(self.duty.node_drains_as_kernel());
        if !lost.is_empty() { hold(&self.state).relaunch = Some(lost.join("; ").chars().take(400).collect()); }
        let boot = host_boot_id();
        let btime = host_btime();
        let global = self.duty.register().global_dir();
        // THE PROXY FOLLOW (gen3 seatwake.py:256-261, `_follow_proxies`): with `proxy.rerender_follow` on, each
        // proxied seat's proxy config is brought to today's render at its turn boundary, so a proxy setting changed
        // between starts reaches the running seat. gen5 kept the machinery (`home.rs ProxyFollowLatch`/`rerender_proxy`)
        // but nothing ever passed `--follow-proxies`, so before this a person had to type the flag.
        if self.settings.rerender_follow {
            let said = self.follow_proxies(now);
            hold(&self.state).follow = Some(said);
        }
        // Drain any mass crash raised since the last look BEFORE the live-set look so seats raised right before a
        // live-set cadence tick are held immediately rather than dropped and pid-cleared on the same tick.
        self.drain_mass_crashes(now);
        // THE LIVE SET, on its own cadence, whether or not the waker acts (gen3: the next boot's pass reads it).
        let every = self.settings.live_set_every_s.max(1.0);
        if now >= *self.next_live.get_or_insert(now + every) {
            self.next_live = Some(now + every);
            let said = match &boot {
                None => "this boot's id does not read; no live set written".to_owned(),
                Some(b) => {
                    let census = self.duty.walk_census_cached();
                    // The seats a mass crash named and its pass has not yet passed over keep their live-set entry and their
                    // record's dead pid until it does: both are what its pass reads them Crashed by (neon HOLD 13-12 #2).
                    let mut held = self.crash.as_ref().map(|(_, seats)| seats.clone()).unwrap_or_default();
                    if let Ok(record) = read_record(&global) {
                        if done_this_boot(&record, b).is_none() {
                            held.extend(pre_boot(&global, b).into_keys());
                            if let Ok(progress) = BootProgress::read(&record, b) {
                                held.extend(progress.pending);
                                held.extend(progress.checking.into_keys());
                            }
                        }
                    }
                    // Don't clear the process evidence a pending boot wave will use to judge or prove its seats.
                    let refreshed = self.duty.refresh_processes(&census, &held);
                    format!("{}; {refreshed}", write_live_set(&global, b, btime, &live_of(&census), census.complete(), &held, now, &self.settings))
                }
            };
            hold(&self.state).live = Some(said);
        }
        // THE MASS CRASH seat-health raised, on this look (it runs whatever the once-a-boot gate says).
        let crashed = self.mass_crash(ctx, now, boot.as_deref(), btime, &global);
        let quiet = lost.is_empty() && !crashed;
        // THE BOOT PASS, once per boot id: the gate reads the record first, so a pass that ran this boot costs one read.
        let Some(boot) = boot else {
            hold(&self.state).boot = Some("this boot's id does not read; nothing proves a reboot".into());
            hold(&self.state).width = Some("this boot's id does not read; no width report".into());
            return if quiet { Outcome::Unchanged } else { Outcome::Changed };
        };
        let duty = Arc::clone(&self.duty);
        let members = match boot_due(&global, &boot, now, || duty.read_panes().map(|_| ()), &mut self.ready_at, self.settings.boot_settle_s) {
            Ok(m) => m,
            Err(reading) => {
                hold(&self.state).boot = Some(reading);
                hold(&self.state).width = Some(self.width_reading(&global, &boot, now));
                return if quiet { Outcome::Unchanged } else { Outcome::Changed };
            }
        };
        let cfg = PassConfig {
            btime,
            now,
            resume_tries_per_boot: self.settings.resume_tries_per_boot,
            reattach_orphans: self.settings.reattach_orphans,
            held: held(&global, btime),
            has_drain_manifest: false,
        };
        let mut hooks = tick_hooks(&self.duty, &members).reattaching(self.settings.reattach_orphans);
        let BootStep { rows, reading } = match boot_acts(&self.duty, &boot, &cfg, &members, &mut hooks) {
            Ok(step) => step,
            Err(why) => BootStep { rows: Vec::new(), reading: format!("the boot return could not advance ({why}); the next look tries again") },
        };
        let mut emitted = 0usize;
        let mut st = hold(&self.state);
        st.boot = Some(reading);
        // gen3's look order: the boot pass's reading, then the width report's (seatwake.py:270-272), the
        // report reading the record the pass this look wrote.
        st.width = Some(self.width_reading(&global, &boot, now));
        for row in &rows {
            if matches!(row.action, Action::Skip | Action::Unknown | Action::Planned) { continue; }
            self.observe_action(row, &boot, now);
            let act = format!("{:?}", row.action).to_lowercase();
            let key = format!("{}@{}", row.seat, (now * 1e6).round() as i64);
            ctx.emit("seat.woken", &key, json!({"by": BOOT_BY, "seat": row.seat, "action": act, "why": row.why}));
            st.events.push((BOOT_BY.into(), row.seat.clone(), act));
            emitted += 1;
        }
        if st.events.len() > 50 { let drop = st.events.len() - 50; st.events.drain(0..drop); }
        st.last_rows = rows;
        if emitted == 0 && quiet { Outcome::Unchanged } else { Outcome::Changed }
    }
}

struct Projection {
    state: Arc<Mutex<State>>,
}

impl Body for Projection {
    fn run(&mut self, _ctx: &mut Ctx) -> Outcome { Outcome::Unchanged }
    fn query(&self, _args: &[String]) -> Option<Vec<String>> {
        let st = hold(&self.state);
        let mut lines: Vec<String> = st.last_rows.iter().map(|r| format!("  seat {} {:?} {}", r.seat, r.action, r.why)).collect();
        if lines.is_empty() { lines.push("seat-wake: idle (no seats judged yet)".into()); }
        if let Some(said) = &st.live { lines.push(format!("  live set {said}")); }
        if let Some(said) = &st.boot { lines.push(format!("  boot {said}")); }
        if let Some(said) = &st.width { lines.push(format!("  width {said}")); }
        if let Some(said) = &st.relaunch { lines.push(format!("  relaunch {said}")); }
        if let Some(said) = &st.follow { lines.push(format!("  proxy follow {said}")); }
        if let Some(said) = &st.mass_crash { lines.push(format!("  mass crash {said}")); }
        let start = st.events.len().saturating_sub(10);
        for (by, seat, act) in &st.events[start..] {
            lines.push(format!("  event {by} {seat} {act}"));
        }
        Some(lines)
    }
}

pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>) -> Result<(), String> {
    let settings = Settings::read(bones);
    let state = Arc::new(Mutex::new(State::default()));
    bones.project(PROJECTION, DUTY, Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: false,
        doc: DOC.to_owned(),
        body: Box::new(Projection { state: Arc::clone(&state) }),
    })?;
    bones.mount(TICK, Mount {
        inputs: Vec::new(),
        due_in: None,
        at_start: true,
        doc: "the seat waker's look, each `bones.seat_wake.look_s`: lost relaunches, the live set, the once-a-boot pass".to_owned(),
        body: Box::new(Tick { watches: duty.watches(), duty, state, settings, next_live: None, ready_at: None, crash: None, crash_ready: None, crash_acted: None }),
    })
}

/// THE CARRY BOUND (meta 1dbe3688, 12-13): the writer stops carrying a member once its last_live is past
/// `seats.live_set_carry_s`, whose shipped default is one day. Under gen3's seven a member last live two days before rode
/// into every later set (11 of 33 members carried from 12-07 on 12-13).
#[cfg(test)]
mod carry_bound_tests {
    use super::*;

    #[test]
    fn boot_return_staggers_eight_seats_behind_lead_and_proof() {
        #[derive(Default)]
        struct Harness { starts: Vec<String>, proven: BTreeSet<String> }
        impl PassHooks for Harness {
            fn rebind(&mut self, _: &str) {}
            fn eval_seat(&mut self, _: &str) -> SeatEval {
                SeatEval { has_record: true, record_error: None, state: crate::state::CRASHED.into(), state_reason: "fixture power cut".into(), resume_refusal: None, drain_rest: None }
            }
            fn start_seat(&mut self, seat: &str) -> Result<String, String> {
                self.starts.push(seat.into());
                let unproven = self.starts.iter().filter(|s| !self.proven.contains(*s)).count();
                assert!(unproven <= 2, "{unproven} seats awaiting proof: {:?}", self.starts);
                Ok("start accepted".into())
            }
            fn prove_live(&mut self, seat: &str) -> Result<(), String> {
                if self.proven.contains(seat) { Ok(()) } else { Err("process not present yet".into()) }
            }
        }
        let root = std::env::temp_dir().join(format!("g5-boot-stagger-{}", std::process::id()));
        let records = root.join("fleetd-front/seats");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(root.join("settings.json"), json!({"seats.node_return_order":["fast-*"],"seats.node_return_batch":2,"seats.node_return_check_s":30}).to_string()).unwrap();
        let members = ["a", "b", "c", "d", "fast-b", "fast-c", "fast-d", "fast-z-lead"].map(str::to_owned);
        for s in &members {
            let role = if s == "fast-z-lead" { "lead" } else { "worker" };
            std::fs::write(records.join(format!("{s}.json")), json!({"seat":s,"role":role}).to_string()).unwrap();
        }
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None);
        let mut harness = Harness::default();
        let mut cfg = PassConfig { btime: Some(50.0), now: 100.0, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let boot = "power-cut";
        boot_acts(&duty, boot, &cfg, &members, &mut harness).unwrap();
        assert_eq!(harness.starts, ["fast-z-lead", "fast-b"]);
        // A second caller with no candidate list still sees the first caller's persisted work and proof slots.
        cfg.now += 1.0;
        boot_acts(&duty, boot, &cfg, &[], &mut harness).unwrap();
        assert_eq!(harness.starts.len(), 2);
        harness.proven.insert("fast-z-lead".into());
        boot_acts(&duty, boot, &cfg, &[], &mut harness).unwrap();
        assert_eq!(harness.starts, ["fast-z-lead", "fast-b", "fast-c"]);
        harness.proven.insert("fast-b".into());
        boot_acts(&duty, boot, &cfg, &[], &mut harness).unwrap();
        harness.proven.insert("fast-c".into());
        boot_acts(&duty, boot, &cfg, &[], &mut harness).unwrap();
        assert_eq!(harness.starts, ["fast-z-lead", "fast-b", "fast-c", "fast-d"], "the longtail waits for the earlier tier even with a free slot");
        for _ in 0..3 {
            harness.proven.extend(harness.starts.iter().cloned());
            boot_acts(&duty, boot, &cfg, &[], &mut harness).unwrap();
        }
        assert_eq!(harness.starts, ["fast-z-lead", "fast-b", "fast-c", "fast-d", "a", "b", "c", "d"]);
        let done = read_record(&root).unwrap();
        assert_eq!(done["boot_id"], boot);
        assert_eq!(done["boot"].as_array().unwrap().len(), members.len());
        assert!(done["boot"].as_array().unwrap().iter().all(|row| row["action"] == "resumed"));
        boot_acts(&duty, boot, &cfg, &members, &mut harness).unwrap();
        assert_eq!(harness.starts.len(), 8, "no second sweep of the same boot");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// task/13889: a lead whose proof time RUNS OUT is said in its project's room once per boot, through the front's
    /// room door; a lead that proves on a later look is not said at all (a fresh Unproven is only "not proven yet").
    #[test]
    fn a_lead_whose_boot_proof_runs_out_is_told_once_per_boot() {
        struct Slow { proven: BTreeSet<String>, starts: usize }
        impl PassHooks for Slow {
            fn rebind(&mut self, _: &str) {}
            fn eval_seat(&mut self, _: &str) -> SeatEval {
                SeatEval { has_record: true, record_error: None, state: crate::state::CRASHED.into(), state_reason: "fixture power cut".into(), resume_refusal: None, drain_rest: None }
            }
            fn start_seat(&mut self, _: &str) -> Result<String, String> { self.starts += 1; Ok("start accepted".into()) }
            fn prove_live(&mut self, seat: &str) -> Result<(), String> {
                if self.proven.contains(seat) { Ok(()) } else { Err("process not present yet".into()) }
            }
        }
        let root = std::env::temp_dir().join(format!("g5-boot-lead-tell-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let records = root.join("fleetd-front/seats");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(root.join("settings.json"), json!({"seats.node_return_batch":4,"seats.seat_wake":true,"seats.boot_resume_mode":"auto","seats.node_return_check_s":30}).to_string()).unwrap();
        for (s, role) in [("proj-lead", "lead"), ("proj-worker", "worker")] {
            std::fs::write(records.join(format!("{s}.json")), json!({"seat":s,"role":role,"project":"fleet-rebuild"}).to_string()).unwrap();
        }
        let told = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let sink = Arc::clone(&told);
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None)
            .with_room_post(Arc::new(move |room: &str, text: &str, key: &str| { sink.lock().unwrap().push((room.into(), text.into(), key.into())); Ok(()) }));
        let members = ["proj-lead", "proj-worker"].map(str::to_owned);
        let mut cfg = PassConfig { btime: Some(50.0), now: 100.0, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let mut slow = Slow { proven: BTreeSet::new(), starts: 0 };
        // A second look inside the proof window: still coming up, so nothing is said.
        boot_acts(&duty, "boot-one", &cfg, &members, &mut slow).unwrap();
        cfg.now += 1.0;
        boot_acts(&duty, "boot-one", &cfg, &[], &mut slow).unwrap();
        assert!(told.lock().unwrap().is_empty(), "a fresh Unproven is not a failure: {:?}", told.lock().unwrap());
        // Past the proof window with no live process: the wait has ended, so the lead is said once.
        cfg.now += 60.0;
        boot_acts(&duty, "boot-one", &cfg, &[], &mut slow).unwrap();
        let rows = told.lock().unwrap().clone();
        assert_eq!(rows.len(), 1, "one row for the lead whose proof ran out: {rows:?}");
        assert_eq!(rows[0].0, "fleet-rebuild", "the row goes to the project's room, not a seat's inbox");
        assert!(rows[0].1.contains("the lead of this project") && rows[0].2 == "boot/lead-failed/boot-one/proj-lead", "{rows:?}");
        // The next boot says it again only if it happens again: a lead that proves there is not announced.
        slow.proven.insert("proj-lead".into());
        boot_acts(&duty, "boot-two", &cfg, &members, &mut slow).unwrap();
        assert_eq!(told.lock().unwrap().len(), 1, "a lead that comes up on the next boot is not announced: {:?}", told.lock().unwrap());
        assert!(told.lock().unwrap().iter().all(|(to, _, _)| to == "fleet-rebuild"), "a worker is never escalated");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// task/13889, the lead's policy: a start that failed once for a reason that can pass goes back in line and starts
    /// on the next look, and nothing is said; one whose tries are used up is final and said once.
    #[test]
    fn a_failed_start_is_retried_within_its_tries_before_anything_is_said() {
        struct Flaky { fails_left: usize, starts: usize, up: bool }
        impl PassHooks for Flaky {
            fn rebind(&mut self, _: &str) {}
            fn eval_seat(&mut self, _: &str) -> SeatEval {
                SeatEval { has_record: true, record_error: None, state: crate::state::CRASHED.into(), state_reason: "fixture power cut".into(), resume_refusal: None, drain_rest: None }
            }
            fn start_seat(&mut self, _: &str) -> Result<String, String> {
                self.starts += 1;
                if self.fails_left > 0 { self.fails_left -= 1; Err("its pane is still ending".into()) } else { self.up = true; Ok("start accepted".into()) }
            }
            fn prove_live(&mut self, _: &str) -> Result<(), String> { if self.up { Ok(()) } else { Err("no live process".into()) } }
        }
        let root = std::env::temp_dir().join(format!("g5-boot-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let records = root.join("fleetd-front/seats");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(root.join("settings.json"), json!({"seats.node_return_batch":4,"seats.seat_wake":true,"seats.boot_resume_mode":"auto","seats.node_return_check_s":30}).to_string()).unwrap();
        std::fs::write(records.join("proj-lead.json"), json!({"seat":"proj-lead","role":"lead","project":"fleet-rebuild"}).to_string()).unwrap();
        let told = Arc::new(Mutex::new(0usize));
        let sink = Arc::clone(&told);
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None)
            .with_room_post(Arc::new(move |_: &str, _: &str, _: &str| { *sink.lock().unwrap() += 1; Ok(()) }));
        let mut cfg = PassConfig { btime: Some(50.0), now: 100.0, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let mut flaky = Flaky { fails_left: 1, starts: 0, up: false };
        boot_acts(&duty, "boot-one", &cfg, &["proj-lead".to_owned()], &mut flaky).unwrap();
        assert_eq!((flaky.starts, *told.lock().unwrap()), (1, 0), "a passable failure is not announced");
        cfg.now += 1.0;
        let step = boot_acts(&duty, "boot-one", &cfg, &[], &mut flaky).unwrap();
        assert_eq!((flaky.starts, flaky.up), (2, true), "the next look starts it again: {:?}", step.rows);
        assert_eq!(*told.lock().unwrap(), 0, "it started on the second look");
        // Every try fails: two starts, one row, and no look after that starts it again.
        let mut flaky = Flaky { fails_left: 9, starts: 0, up: false };
        for _ in 0..4 {
            cfg.now += 1.0;
            boot_acts(&duty, "boot-two", &cfg, &["proj-lead".to_owned()], &mut flaky).unwrap();
        }
        assert_eq!((flaky.starts, *told.lock().unwrap()), (2, 1), "its tries are used up, and it is said once");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A lead whose proof comes on a later look inside its window is never announced.
    #[test]
    fn a_lead_that_proves_on_the_second_look_is_not_told() {
        struct ComesUp { proven: bool }
        impl PassHooks for ComesUp {
            fn rebind(&mut self, _: &str) {}
            fn eval_seat(&mut self, _: &str) -> SeatEval {
                SeatEval { has_record: true, record_error: None, state: crate::state::CRASHED.into(), state_reason: "fixture power cut".into(), resume_refusal: None, drain_rest: None }
            }
            fn start_seat(&mut self, _: &str) -> Result<String, String> { Ok("start accepted".into()) }
            fn prove_live(&mut self, _: &str) -> Result<(), String> { if self.proven { Ok(()) } else { Err("process not present yet".into()) } }
        }
        let root = std::env::temp_dir().join(format!("g5-boot-lead-quiet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let records = root.join("fleetd-front/seats");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(root.join("settings.json"), json!({"seats.node_return_batch":4,"seats.seat_wake":true,"seats.boot_resume_mode":"auto"}).to_string()).unwrap();
        std::fs::write(records.join("proj-lead.json"), json!({"seat":"proj-lead","role":"lead","project":"fleet-rebuild"}).to_string()).unwrap();
        let told = Arc::new(Mutex::new(0usize));
        let sink = Arc::clone(&told);
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None)
            .with_room_post(Arc::new(move |_: &str, _: &str, _: &str| { *sink.lock().unwrap() += 1; Ok(()) }));
        let mut cfg = PassConfig { btime: Some(50.0), now: 100.0, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let mut up = ComesUp { proven: false };
        boot_acts(&duty, "boot-one", &cfg, &["proj-lead".to_owned()], &mut up).unwrap();
        up.proven = true;
        cfg.now += 1.0;
        boot_acts(&duty, "boot-one", &cfg, &[], &mut up).unwrap();
        assert_eq!(*told.lock().unwrap(), 0, "a lead that comes up is never announced");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A front that ended between reserving a start and making it left the seat down for the whole boot.
    #[test]
    fn a_start_reserved_by_a_front_that_ended_is_made_again_and_a_recorded_one_is_not() {
        #[derive(Default)]
        struct Harness(Vec<String>);
        impl PassHooks for Harness {
            fn rebind(&mut self, _: &str) {}
            fn eval_seat(&mut self, _: &str) -> SeatEval {
                SeatEval { has_record: true, record_error: None, state: crate::state::CRASHED.into(), state_reason: "fixture power cut".into(), resume_refusal: None, drain_rest: None }
            }
            fn start_seat(&mut self, seat: &str) -> Result<String, String> { self.0.push(seat.into()); Ok("start accepted".into()) }
            fn prove_live(&mut self, _: &str) -> Result<(), String> { Err("process not present yet".into()) }
        }
        let root = std::env::temp_dir().join(format!("g5-boot-reserved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("fleetd-front/seats")).unwrap();
        std::fs::create_dir_all(state_dir(&root)).unwrap();
        std::fs::write(root.join("settings.json"), json!({"seats.node_return_batch":3,"seats.node_return_check_s":30}).to_string()).unwrap();
        for s in ["lost", "made", "ambiguous"] {
            std::fs::write(root.join(format!("fleetd-front/seats/{s}.json")), json!({"seat":s,"role":"worker"}).to_string()).unwrap();
        }
        let boot = "power-cut";
        let slot = |seat: &str, why: &str| (seat.to_owned(), PassRow { seat: seat.into(), action: Action::Unproven, why: why.into() });
        BootProgress {
            boot: boot.into(), pending: BTreeSet::new(),
            checking: [("lost", Some(1)), ("made", None), ("ambiguous", Some(0))].map(|(s, attempts_before)| {
                (s.to_owned(), BootProofSlot { since: 100.0, attempts_before })
            }).into(),
            rows: [slot("lost", RESERVED), slot("made", "start accepted; process not present yet"), slot("ambiguous", RESERVED)].into(),
        }.save(&root, None).unwrap();
        let mut record = read_record(&root).unwrap();
        record.insert("tries".into(), json!({"boot": boot, "seats": {
            "lost": [{"at": stamp(80.0), "by": BOOT_BY}],
            "made": [{"at": stamp(100.0), "by": BOOT_BY}],
            "ambiguous": [{"at": stamp(100.0), "by": BOOT_BY}]
        }}));
        crate::wake::write_atomic_json(&state_dir(&root).join(RECORD), &Value::Object(record)).unwrap();
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None);
        let mut harness = Harness::default();
        let mut cfg = PassConfig { btime: Some(50.0), now: 110.0, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        boot_acts(&duty, boot, &cfg, &[], &mut harness).unwrap();
        assert!(harness.0.is_empty(), "started inside its proof window: {:?}", harness.0);
        cfg.now = 131.0;
        boot_acts(&duty, boot, &cfg, &[], &mut harness).unwrap();
        assert_eq!(harness.0, ["lost"], "only the start nobody recorded is made again");
        for _ in 0..4 {
            cfg.now += 31.0;
            boot_acts(&duty, boot, &cfg, &[], &mut harness).unwrap();
        }
        assert_eq!(harness.0, ["lost"], "neither a recorded outcome nor a counted attempt is repeated");
        let saved = read_record(&root).unwrap();
        assert!(saved["done_at"].is_string(), "the boot still finishes");
        assert!(saved["boot"].as_array().unwrap().iter().any(|row| row["seat"] == "ambiguous"
            && row["action"] == "unproven" && row["why"].as_str().unwrap_or_default().contains("not repeated automatically")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_writer_drops_a_member_carried_past_one_day_and_keeps_a_fresh_one() {
        let root = std::env::temp_dir().join(format!("g5-carry-bound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state").join(LIVE_DIR)).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let s = Settings::read(&Bones::start(&root).unwrap());
        assert_eq!(s.live_set_carry_s, crate::wake::live_set::CARRY_DEFAULT_S, "the shipped default is one day");
        let now = 2_000_000_000.0;
        std::fs::write(root.join(".state").join(LIVE_DIR).join("boot-a.json"), json!({"seats": {
            "stale": {"session": null, "via": "carried", "last_live": stamp(now - 2.0 * 86_400.0)},
            "fresh": {"session": null, "via": "live", "last_live": stamp(now - 3_600.0)},
        }}).to_string()).unwrap();
        let said = write_live_set(&root, "boot-b", None, &Live::new(), false, &BTreeSet::new(), now, &s);
        let doc: Value = serde_json::from_slice(&std::fs::read(root.join(".state").join(LIVE_DIR).join("boot-b.json")).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let kept: Vec<&String> = doc["seats"].as_object().unwrap().keys().collect();
        assert_eq!(kept, vec!["fresh"], "{said}: {doc}");
        assert_eq!(doc["seats"]["fresh"]["via"], "carried", "{doc}");
    }

    #[test]
    fn a_member_this_boot_dropped_is_not_carried_again_from_the_earlier_boots_set() {
        // Boot 5b6849fd, 12-13: stamped live, stopped before the hub move and dropped, then carried again from the earlier
        // boot's set with that boot's stale last_live on the next write. The earlier boot's set seeds this boot's once.
        let root = std::env::temp_dir().join(format!("g5-carry-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state").join(LIVE_DIR)).unwrap();
        std::fs::write(root.join("settings.json"), "{}").unwrap();
        let s = Settings::read(&Bones::start(&root).unwrap());
        let now = 2_000_000_000.0;
        let earlier = stamp(now - 6.0 * 3_600.0);
        std::fs::write(root.join(".state").join(LIVE_DIR).join("boot-a.json"), json!({"seats": {
            "stopped": {"session": "s-1", "via": "live", "last_live": earlier},
            "away": {"session": null, "via": "live", "last_live": earlier},
        }}).to_string()).unwrap();
        let read = |root: &Path| -> Value { serde_json::from_slice(&std::fs::read(root.join(".state").join(LIVE_DIR).join("boot-b.json")).unwrap()).unwrap() };
        let live: Live = [("stopped".to_owned(), vec![Some("s-2".to_owned())])].into_iter().collect();
        let first = write_live_set(&root, "boot-b", None, &live, true, &BTreeSet::new(), now, &s);
        let seeded = read(&root);
        assert_eq!(seeded["seats"]["stopped"]["via"], "live", "{first}: {seeded}");
        assert_eq!(seeded["seats"]["away"]["via"], "carried", "the seed carries the earlier boot's member: {seeded}");
        // Stopped this boot: a complete census finds it dead, so it is dropped.
        let dropped = write_live_set(&root, "boot-b", None, &Live::new(), true, &BTreeSet::new(), now + 300.0, &s);
        let after_drop = read(&root);
        assert!(after_drop["seats"].get("stopped").is_none(), "{dropped}: {after_drop}");
        // The next write must not carry it again from boot-a's set with boot-a's stamp.
        let again = write_live_set(&root, "boot-b", None, &Live::new(), true, &BTreeSet::new(), now + 600.0, &s);
        let doc = read(&root);
        let _ = std::fs::remove_dir_all(&root);
        let kept: Vec<&String> = doc["seats"].as_object().unwrap().keys().collect();
        assert_eq!(kept, vec!["away"], "{again}: a member this boot dropped came back: {doc}");
        assert_eq!(doc["seats"]["away"]["last_live"], json!(earlier), "{doc}");
    }

    #[test]
    fn a_reader_counts_a_live_member_whatever_its_age_and_a_carried_one_only_inside_the_bound() {
        use crate::wake::live_set::{carried_past, CARRY_DEFAULT_S};
        let now = 2_000_000_000.0;
        let week = stamp(now - 7.0 * 86_400.0);
        assert_eq!(carried_past(&json!({"via": "live", "last_live": week}), now, CARRY_DEFAULT_S), None, "a power cut's member");
        assert_eq!(carried_past(&json!({"via": "carried"}), now, CARRY_DEFAULT_S), None, "no stamp, no claim");
        assert_eq!(carried_past(&json!({"via": "carried", "last_live": stamp(now - 3_600.0)}), now, CARRY_DEFAULT_S), None);
        let why = carried_past(&json!({"via": "carried", "last_live": week}), now, CARRY_DEFAULT_S).expect("past the bound");
        assert!(why.starts_with(&format!("carried forward, last live {week}, past seats.live_set_carry_s (86400 s)")), "{why}");
    }
}

/// THE MASS-CRASH PASS'S WIRING: a crash seat-health raises (SeatsDuty::raise_mass_crash) is taken by the seat waker's next look, which runs its pass over the
/// named seats once settled, at most once a window, and only with `seats.mass_crash_auto_resume` on; `fleet q seat-wake`
/// says which. (The pass itself is the boot pass's, held by the power-cut teeth in duty/mod.rs.)
#[cfg(test)]
mod mass_crash_tests {
    use super::*;

    fn said_after(settings: Value, emits: usize) -> String {
        let root = std::env::temp_dir().join(format!("g5-mass-crash-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
        let bones = Bones::start(&root).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, None).with_runtime(root.join("proc"), Arc::new(|_| crate::census::Census::default()), Arc::new(|| Ok(Vec::new()))));
        mount(&bones, Arc::clone(&duty)).unwrap();
        let wait_runs = |n: u64| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while bones.job(TICK).is_none_or(|j| j.runs < n) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            bones.job(TICK).map_or(0, |j| j.runs)
        };
        let mut runs = wait_runs(1);
        for i in 0..emits {
            duty.raise_mass_crash(i as f64, vec!["ghost-a".into(), "ghost-b".into()]);
            runs = wait_runs(runs + 1);
        }
        let words: Vec<String> = ["q", PROJECTION].iter().map(|w| (*w).to_string()).collect();
        let said = bones.cli(&words).lines.join("\n");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        said
    }

    #[test]
    fn a_raised_crash_runs_the_pass_once_a_window_and_never_when_off() {
        let on = json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 0, "seats.mass_crash_auto_resume": true});
        let said = said_after(on.clone(), 1);
        assert!(said.contains("mass crash 2 seat(s) crashed together; the pass resumed 0"), "{said}");
        let said = said_after(on, 2);
        assert!(said.contains("held: the mass-crash pass ran at"), "a second crash inside the window is held for its end: {said}");
        let said = said_after(json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 0, "seats.mass_crash_auto_resume": false}), 1);
        assert!(said.contains("none resumed: seats.mass_crash_auto_resume is off"), "{said}");
        let said = said_after(json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 600}), 1);
        assert!(said.contains("the pass runs in 600s"), "settles first: {said}");
    }
}

/// NEON HOLD 13-12 #4: a second crash wave heard after the pass ran, inside `seats.mass_crash_window_s`, is held and run
/// once the window ends, never discarded (it read "none resumed: the mass-crash pass ran at ..." and nothing came back).
#[cfg(test)]
mod mass_crash_second_wave_tests {
    use super::*;

    #[test]
    fn a_second_wave_inside_the_window_is_run_after_it_never_discarded() {
        let root = std::env::temp_dir().join(format!("g5-mass-crash-wave-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join("settings.json"), json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 0,
            "seats.mass_crash_window_s": 3}).to_string()).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, None).with_runtime(root.join("proc"), Arc::new(|_| crate::census::Census::default()), Arc::new(|| Ok(Vec::new()))));
        let bones = Bones::start(&root).unwrap();
        mount(&bones, Arc::clone(&duty)).unwrap();
        let words: Vec<String> = ["q", PROJECTION].iter().map(|w| (*w).to_string()).collect();
        let wait_for = |want: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                let said = bones.cli(&words).lines.join("\n");
                if said.contains(want) || std::time::Instant::now() > deadline { return said; }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        duty.raise_mass_crash(1.0, vec!["ghost-a".into(), "ghost-b".into()]);
        let first = wait_for("2 seat(s) crashed together; the pass resumed");
        duty.raise_mass_crash(2.0, vec!["ghost-c".into()]);
        let held = wait_for("1 seat(s) crashed together");
        let second = wait_for("1 seat(s) crashed together; the pass resumed");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(first.contains("2 seat(s) crashed together; the pass resumed 0"), "the first wave runs: {first}");
        assert!(!held.contains("none resumed"), "the second wave inside the window is not discarded: {held}");
        assert!(second.contains("1 seat(s) crashed together; the pass resumed 0"), "the second wave runs once the window ends: {second}");
    }

    #[test]
    fn a_crash_raised_just_before_a_live_set_look_is_held_on_that_same_look() {
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap().trim().to_owned();
        let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let root = std::env::temp_dir().join(format!("g5-mass-crash-same-tick-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_dir_all(&root);
        let live_dir = root.join(".state").join(LIVE_DIR);
        std::fs::create_dir_all(&live_dir).unwrap();
        std::fs::create_dir_all(root.join("seats")).unwrap();
        std::fs::write(root.join("settings.json"), json!({
            "bones.seat_wake.look_s": 2,
            "seats.seat_wake": true,
            "seats.live_set_every_s": 1,
            "fleet_wake.boot_settle_s": 600,
        }).to_string()).unwrap();
        let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.clone());
        let mut rec = serde_json::Map::new();
        rec.insert("v".into(), json!(2));
        rec.insert("seat".into(), json!("cl"));
        rec.insert("harness".into(), json!("claude-native"));
        rec.insert("session".into(), json!("sess-1"));
        rec.insert("session_pid".into(), json!(4242));
        rec.insert("session_pid_identity".into(), json!("proc:50"));
        crate::record::put_map(&reg, "cl", &mut rec).unwrap();
        std::fs::write(live_dir.join(format!("{boot}.json")), json!({"v": 1, "boot_id": boot, "seats": {
            "cl": {"session": "sess-1", "via": "live", "last_live": stamp(now - 60.0)},
        }}).to_string()).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, None).with_runtime(
            root.join("proc"),
            Arc::new(|_| crate::census::Census::default()),
            Arc::new(|| Ok(Vec::new())),
        ));
        let bones = Bones::start(&root).unwrap();
        mount(&bones, Arc::clone(&duty)).unwrap();
        let wait_runs = |n: u64| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while bones.job(TICK).is_none_or(|j| j.runs < n) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            bones.job(TICK).map_or(0, |j| j.runs)
        };
        // Run 1 arms `next_live` to `t0 + 1s`; Run 2 at `t0 + 2s` runs the live-set look.
        assert!(wait_runs(1) >= 1, "initial tick ran");
        duty.raise_mass_crash(now, vec!["cl".into()]);
        assert!(wait_runs(2) >= 2, "live-set tick ran after mass crash was raised");
        let words: Vec<String> = ["q", PROJECTION].iter().map(|w| (*w).to_string()).collect();
        let said = bones.cli(&words).lines.join("\n");
        let live_doc: Value = serde_json::from_slice(&std::fs::read(live_dir.join(format!("{boot}.json"))).unwrap()).unwrap();
        let rec_after = reg.get_map("cl").unwrap().unwrap();
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(live_doc["seats"].get("cl").is_some(), "live-set look on the raise tick must hold cl: {live_doc}; {said}");
        assert_eq!(rec_after.get("session_pid"), Some(&json!(4242)), "process refresh on the raise tick must keep cl's dead pid: {rec_after:?}; {said}");
        assert!(said.contains("1 held for the mass-crash pass"), "{said}");
        assert!(said.contains("1 kept for the mass-crash pass"), "{said}");
    }
}

/// NEON 87AADD43 #1: a pane host still down when the settle after the crash runs out holds the pass, spends no restart try
/// and stamps no window; the settle counts from the look the host first answers.
#[cfg(test)]
mod mass_crash_host_gate_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn a_host_down_at_heard_plus_90_and_ready_at_150_gives_one_pass_after_150_plus_settle() {
        let (heard, settle) = (1_000.0, 90.0);
        let mut ready = None;
        let mut first_due = None;
        for step in 0..=12 {
            let now = heard + 30.0 * f64::from(step);
            let panes = if now < heard + 150.0 { Err("orca: no answer".to_owned()) } else { Ok(()) };
            let due = crash_due(heard, now, panes, &mut ready, settle);
            if now < heard + 150.0 { assert!(due.as_ref().is_err_and(|w| w.contains("waiting for the pane host")), "+{}: {due:?}", now - heard); }
            if due.is_ok() && first_due.is_none() { first_due = Some(now - heard); }
        }
        assert_eq!(first_due, Some(240.0), "the pass runs at +150 (first answer) + 90 (settle), never before");
    }

    #[test]
    fn the_waker_holds_a_crash_while_the_host_errs_and_runs_it_once_it_answers() {
        let root = std::env::temp_dir().join(format!("g5-mass-crash-gate-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join("settings.json"), json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 0}).to_string()).unwrap();
        let up = Arc::new(AtomicBool::new(false));
        let up_read = Arc::clone(&up);
        let duty = Arc::new(SeatsDuty::new(&root, &root, None).with_runtime(root.join("proc"), Arc::new(|_| crate::census::Census::default()),
            Arc::new(move || if up_read.load(Ordering::SeqCst) { Ok(Vec::new()) } else { Err("orca: no answer".to_owned()) })));
        let bones = Bones::start(&root).unwrap();
        mount(&bones, Arc::clone(&duty)).unwrap();
        let words: Vec<String> = ["q", PROJECTION].iter().map(|w| (*w).to_string()).collect();
        let wait_for = |want: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                let said = bones.cli(&words).lines.join("\n");
                if said.contains(want) || std::time::Instant::now() > deadline { return said; }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        duty.raise_mass_crash(1.0, vec!["ghost-a".into(), "ghost-b".into()]);
        let held = wait_for("waiting for the pane host");
        let tries = std::fs::read_to_string(root.join(".state").join(crate::wake::live_set::RECORD)).unwrap_or_default();
        up.store(true, Ordering::SeqCst);
        let ran = wait_for("the pass resumed");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(held.contains("2 seat(s) crashed together; waiting for the pane host"), "held while the host errs: {held}");
        assert!(!tries.contains("mass-crash"), "no restart try spent while the host errs: {tries}");
        assert!(ran.contains("2 seat(s) crashed together; the pass resumed 0"), "the held crash runs once the host answers: {ran}");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn tick_handles_huge_look_s_without_duration_overflow_panic() {
        let root = std::env::temp_dir().join(format!("g5-w2-waketick-dur-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("settings.json"),
            r#"{"seats.seat_wake": false, "bones.seat_wake.look_s": 1e30}"#,
        )
        .unwrap();
        let bones = Bones::start(&root).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, None));
        mount(&bones, duty).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while bones.job(TICK).is_none_or(|j| j.runs < 1) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let last = bones.job(TICK).and_then(|j| j.last).expect("tick ran");
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            matches!(last.outcome, Outcome::Unchanged),
            "tick must not panic on huge look_s; got {:?}",
            last.outcome
        );
    }
}

/// The proxy follow (gen3 `seatwake.py:256-261`, `_follow_proxies`): with `proxy.rerender_follow` ON, a proxied seat
/// whose proxy config is stale re-renders on the tick's own look, with no flag typed. Before this port gen5 kept the
/// latch and renderer but passed `--follow-proxies` from nowhere, so a proxy setting changed between starts never
/// reached a running seat; these teeth hold the gate both ways.
#[cfg(test)]
mod proxy_follow_tests {
    use super::*;

    fn estate(seat: &str, settings: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("g5-follow-{seat}-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join("settings.json"), settings).unwrap();
        write_record(&root, seat, "claude-proxy");
        root
    }

    /// Write a seat record through the REGISTER (the sole writer), never `fs::write` on a `seats/` path: the
    /// record_teeth tripwire scans crate sources for a second writer of `<...>/seats/<seat>.json`, and it cannot tell
    /// a fixture from production — nor should it have to. Using the real writer also keeps the fixture honest about
    /// the shape the product reads.
    fn write_record(root: &Path, seat: &str, harness: &str) {
        let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.to_path_buf());
        let mut rec = serde_json::Map::new();
        rec.insert("v".into(), json!(2));
        rec.insert("seat".into(), json!(seat));
        rec.insert("harness".into(), json!(harness));
        rec.insert("directory".into(), json!(root.join("seats").join(seat).to_string_lossy()));
        crate::record::put_map(&reg, seat, &mut rec).expect("the register writes the record");
    }

    fn tick(root: &Path) -> Tick {
        let duty = Arc::new(SeatsDuty::new(root, root, None));
        Tick { duty, state: Arc::new(Mutex::new(State::default())),
               settings: Settings::read(&Bones::start(root).unwrap()),
               watches: crate::panewake_watches::WatchQueue::new(), next_live: None, ready_at: None, crash: None, crash_ready: None, crash_acted: None }
    }

    /// THE GATE, read through the product's own settings reader (gen3 seatwake.py:257 `is True`): an explicit true is
    /// on, an explicit false is off, and an absent key is off, which is the behaviour before this port.
    #[test]
    fn the_gate_reads_through_the_settings_reader() {
        for (json_text, want) in [(r#"{"proxy.rerender_follow": true}"#, true),
                                  (r#"{"proxy.rerender_follow": false}"#, false),
                                  (r#"{}"#, false)] {
            let root = estate("s-gate", json_text);
            let s = Settings::read(&Bones::start(&root).unwrap());
            let _ = std::fs::remove_dir_all(&root);
            assert_eq!(s.rerender_follow, want, "settings {json_text} must read rerender_follow={want}");
        }
    }

    /// THE PASS: with the gate on, one look walks a proxied seat and says how many it followed. A native seat is
    /// never followed (gen3's own `proxied` filter), and a proxied seat the census reads GONE is named, not rendered.
    #[test]
    fn the_pass_follows_only_a_proxy_seat_and_names_a_set_aside_one() {
        let root = estate("s-proxy", r#"{"proxy.rerender_follow": true}"#);
        let t = tick(&root);
        let said = t.follow_proxies(1_700_000_000.0);
        assert!(said.starts_with("followed 1 proxied seat(s)"), "the proxy seat is followed; said {said:?}");
        assert!(said.contains("skip"), "a seat the census reads GONE is set aside and named; said {said:?}");
        let _ = std::fs::remove_dir_all(&root);

        let root = estate("s-native", "{}");
        write_record(&root, "s-native", "claude-native");
        let said = tick(&root).follow_proxies(1_700_000_000.0);
        let _ = std::fs::remove_dir_all(&root);
        assert!(said.starts_with("followed 0 proxied seat(s)"), "native seat is not a proxy seat; said {said:?}");
    }

    /// And the LOOK carries the reading, read back the way the product reads it (`fleet q seat-wake`, the
    /// projection's own `query`). This is the tooth for the wiring: drop the call in `Body::run` and the line goes.
    #[test]
    fn the_looks_own_reading_shows_the_follow_only_with_the_gate() {
        for (on, want) in [(true, true), (false, false)] {
            let text = json!({"proxy.rerender_follow": on, "seats.seat_wake": true}).to_string();
            let root = estate("s-line", &text);
            let bones = Bones::start(&root).unwrap();
            mount(&bones, Arc::new(SeatsDuty::new(&root, &root, None))).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while bones.job(TICK).is_none_or(|j| j.runs < 1) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let words: Vec<String> = ["q", PROJECTION].iter().map(|w| (*w).to_string()).collect();
            let said = bones.cli(&words);
            bones.stop();
            let text = said.lines.join("\n");
            let _ = std::fs::remove_dir_all(&root);
            assert_eq!(text.contains("proxy follow"), want,
                "gate {on}: the look must show its follow reading={want}; projection said {text:?}");
        }
    }
}
