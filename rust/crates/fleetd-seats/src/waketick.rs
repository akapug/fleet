
use crate::bootproof::Booted;
use crate::wake::boot::{Action, PassConfig, PassHooks, PassRow, SeatEval};
use crate::wake::live_set::{HOLD_MARKER, LIVE_DIR, RECORD};
use crate::SeatsDuty;
use fleetd_bones::clock::{hold, Body, Ctx, Mount, Outcome};
use fleetd_bones::Bones;
use fleetd_infra::filecache::{FileStamp, StatCache};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

pub const TICK: &str = "timer:kernel:tick:seat-wake";
pub const PROJECTION: &str = "seat-wake";
pub const SENDER: &str = "seat-wake";
pub const BOOT_BY: &str = "boot";
/// The event seat-health emits when a mass crash rises (crate::healthtick::CrashWatch), and who the waker's pass over it is
/// by: never `hand`, so the restart cap (fleet_wake.resume_tries_per_boot) bounds it with the boot pass.
pub const MASS_CRASH_EVENT: &str = "seat.mass_crash";
pub const MASS_CRASH_BY: &str = "mass-crash";
/// Who the waker's pass over an agent that died alone is by: never `hand`, so the same cap holds.
pub const ALONE_BY: &str = "alone";
/// How long an agent is gone before that pass: `fleet seat stop` ends the process first and then writes that it was meant.
const ALONE_SETTLE_S: f64 = 5.0;
/// Bounded retries for uncounted failures (`Reserve::Unwritten`) and `Action::Unknown` in [`Tick::alone`].
const ALONE_UNCOUNTED_MAX_TRIES: usize = 3;
const ALONE_UNCOUNTED_MAX_BACKOFF_S: f64 = 300.0;
const DUTY: u8 = 2;
const DOC: &str = "the seat waker: live set, post-reboot resume and the headless supervisor";
/// The floor under `seats.panewake.watch_poll_s`: a watch that polls faster than this spins the pane read.
const PANEWAKE_WATCH_POLL_FLOOR_S: f64 = 0.1;

#[derive(Clone, Debug)]
pub struct Settings {
    pub enabled: bool,
    pub look_s: f64,
    pub resume_tries_per_boot: usize,
    pub reattach_orphans: bool,
    /// `seats.live_set_every_s`.
    pub live_set_every_s: f64,
    /// `fleet_wake.boot_settle_s`.
    pub boot_settle_s: f64,
    /// `seats.supervise_hosts`: where an agent that died alone comes back ([`Tick::alone`]).
    pub supervise_hosts: Vec<String>,
    pub proxy_wait_s: f64,
    pub width_report_s: f64,
    pub rerender_follow: bool,
    /// `seats.mass_crash_auto_resume`: whether a mass crash seat-health raised is resumed by this waker on its own.
    pub mass_crash_auto_resume: bool,
    /// Window (300 s) in which the waker's mass-crash pass runs at most once; a crash heard inside it runs at its end.
    pub mass_crash_window_s: f64,
    /// `seats.panewake.watch_timeout_s` (30): seconds a panewake boot/nag watch waits for its pane line.
    pub panewake_watch_timeout_s: f64,
    /// `seats.panewake.watch_poll_s` (1): seconds between a panewake watch's pane reads.
    pub panewake_watch_poll_s: f64,
}

/// Seconds the waker waits for a non-transient proxy port to answer before refusing to resume the seat.
const PROXY_WAIT_S: f64 = 20.0;
/// Seconds between mass-crash passes (a second wave inside the window is held for its end).
const MASS_CRASH_WINDOW_S: f64 = 300.0;
/// Seconds after this boot's pass before the waker reports one width line per resumed seat.
const WIDTH_REPORT_S: f64 = 600.0;
/// Seconds before a live-set member still read live is re-stamped.
const LIVE_SET_REFRESH_S: f64 = 3600.0;
/// Seconds a panewake boot/nag watch waits for its pane line before reading UNKNOWN.
const PANEWAKE_WATCH_TIMEOUT_S: f64 = 30.0;
/// Seconds between a panewake watch's pane reads.
const PANEWAKE_WATCH_POLL_S: f64 = 1.0;

impl Settings {
    fn read(bones: &Bones) -> Self {
        Self::of(bones.settings())
    }

    /// The waker's settings as the file stands at a look.
    fn of(s: &fleetd_bones::settings::Settings) -> Self {
        let num = |k: &str, d: f64| s.raw(k).and_then(Value::as_f64).filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(d);
        Self {
            enabled: s.raw("seats.seat_wake").and_then(Value::as_bool).unwrap_or(true),
            look_s: s.raw("bones.seat_wake.look_s").and_then(Value::as_f64).unwrap_or(30.0),
            resume_tries_per_boot: crate::wake::boot::RESUME_TRIES_PER_BOOT,
            reattach_orphans: s.raw("seats.reattach_orphans").and_then(Value::as_bool).unwrap_or(true),
            live_set_every_s: num("seats.live_set_every_s", 300.0),
            boot_settle_s: num("fleet_wake.boot_settle_s", 90.0),
            supervise_hosts: s.raw("seats.supervise_hosts").and_then(Value::as_array).into_iter().flatten().filter_map(|h| h.as_str().map(str::to_owned)).collect(),
            proxy_wait_s: PROXY_WAIT_S,
            width_report_s: WIDTH_REPORT_S,
            rerender_follow: s.raw("proxy.rerender_follow").and_then(Value::as_bool)
                .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool("proxy.rerender_follow")),
            mass_crash_auto_resume: true,
            mass_crash_window_s: MASS_CRASH_WINDOW_S,
            panewake_watch_timeout_s: PANEWAKE_WATCH_TIMEOUT_S,
            panewake_watch_poll_s: PANEWAKE_WATCH_POLL_S.max(PANEWAKE_WATCH_POLL_FLOOR_S),
        }
    }
}

#[derive(Default)]
struct State {
    last_rows: Vec<PassRow>,
    relaunch: Option<String>,
    live: Option<String>,
    boot: Option<String>,
    width: Option<String>,
    /// The last proxy-follow reading (`proxy.rerender_follow`), for the projection.
    follow: Option<String>,
    /// The last mass-crash reading: what the pass over a crash seat-health raised resumed, or why it did not.
    mass_crash: Option<String>,
    events: Vec<(String, String, String)>,
    /// Why the last look's waiting notes were not written.
    notes: Option<String>,
    /// Cheap per-part CPU/wall/read breakdown of the last tick (`Ctx::time_part`), largest CPU first.
    parts: Option<String>,
}

pub(crate) struct LiveHooks<'a> {
    duty: &'a SeatsDuty,
    /// One census walked before the pass: every member is judged against the same pre-start reading.
    census: crate::census::Census,
    records: BTreeMap<String, Option<Map<String, Value>>>,
    members: Vec<String>,
    reattach: bool,
    /// `PROXY_WAIT_S` for proxied seat resumes in this boot pass.
    proxy_wait_s: f64,
    /// The pane host does not answer: only a seat that has no pane ([`paneless`]) can start.
    no_panes: bool,
    /// What that rebind moved, for the reading.
    pub(crate) rebound: Vec<String>,
}

/// The once-a-boot pass's hooks over `members` (the tick's own, and the power-cut tooth's).
pub(crate) fn tick_hooks<'a>(duty: &'a SeatsDuty, members: &[String]) -> LiveHooks<'a> {
    let reg = duty.register();
    let records = members.iter().map(|s| (s.clone(), reg.get_map(s).ok().flatten())).collect();
    LiveHooks { duty, census: duty.walk_census(), records, members: members.to_vec(), reattach: false, proxy_wait_s: 20.0, no_panes: false, rebound: Vec::new() }
}

/// A seat that runs in no pane of the pane host (`pane_host` headless).
fn paneless(record: &Map<String, Value>) -> bool {
    record.get("pane_host").and_then(Value::as_str) == Some("headless")
}

impl LiveHooks<'_> {
    pub(crate) fn reattaching(mut self, on: bool) -> Self {
        self.reattach = on;
        self
    }

    fn without_panes(mut self, none: bool) -> Self {
        self.no_panes = none;
        self
    }

    pub(crate) fn with_proxy_wait(mut self, wait_s: f64) -> Self {
        self.proxy_wait_s = if wait_s.is_finite() && wait_s >= 0.0 { wait_s } else { 20.0 };
        self
    }
}

fn wait_for_proxy_port(port: u16, wait_s: f64) -> bool {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(wait_s.max(0.0));
    loop {
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(std::time::Instant::now())));
    }
}

impl<'a> PassHooks for LiveHooks<'a> {
    fn has_place(&self, seat: &str) -> bool {
        !self.no_panes || self.records.get(seat).and_then(Option::as_ref).is_some_and(paneless)
    }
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
        let down = record.as_ref().and_then(crate::wake::rest::down_of).map(|d| crate::wake::rest::describe_down(&d));
        match self.duty.boot_eval(seat, &self.census) {
            Ok((state, why)) => SeatEval { has_record, record_error: None, state, state_reason: why, resume_refusal: down, drain_rest: None },
            Err(e) => SeatEval { has_record, record_error: Some(e.clone()), state: "Unknown".into(), state_reason: e, resume_refusal: down, drain_rest: None },
        }
    }
    /// A Crashed member of the pre-boot live set comes back through `fleet seat resume`, as the waker's own act.
    fn start_seat(&mut self, seat: &str) -> Result<String, String> {
        if let Some(port) = self
            .records
            .get(seat)
            .and_then(|r| r.as_ref())
            .filter(|r| !crate::proxy::start_brings_it(r))
            .and_then(crate::proxy::proxy_port)
            .and_then(|p| u16::try_from(p).ok())
        {
            if !wait_for_proxy_port(port, self.proxy_wait_s) {
                return Err(format!(
                    "{seat}'s proxy port {port} did not answer within proxy wait ({}s)",
                    self.proxy_wait_s
                ));
            }
        }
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

pub(crate) fn host_boot_id() -> Option<String> {
    fleetd_infra::proc::host_boot_id().map(|id| of_this_start(id, Path::new("/proc")))
}

/// A process 1 that began this long after the machine is a container's, not the machine's own: the kernel makes its own
/// within the first seconds (tick 41 on the hub), and a re-exec, an initramfs or a sleep does not move that start.
const LATE_START_S: u64 = 120;

/// The boot `id` as the seats know it: a container keeps the machine's kernel id over its own restarts, so there the start
/// of its process 1 is added. On a machine, and where that stat does not read, `id` byte for byte.
pub(crate) fn of_this_start(id: String, proc_root: &Path) -> String {
    match container_start(proc_root) {
        Some((start, _)) => format!("{id}-{start}"),
        None => id,
    }
}

/// The clock time of the same start: the machine's boot `epoch`, in a container the start of its process 1. An agent that
/// began before it is gone, which the machine's own boot never says of one that died with its container.
pub(crate) fn epoch_of_this_start(epoch: f64, proc_root: &Path) -> f64 {
    container_start(proc_root).map_or(epoch, |(start, hz)| epoch + start as f64 / hz as f64)
}

/// A container's process 1: its start in ticks after the machine's boot, and the ticks of a second.
fn container_start(proc_root: &Path) -> Option<(u64, u64)> {
    use crate::census::ProcFs;
    // Linux only: another system's process table names a start as a clock time, not as ticks after its boot.
    if !cfg!(target_os = "linux") { return None; }
    let start = crate::census::RealProc { root: proc_root.to_path_buf() }.stat(1).ok().flatten()?.starttime;
    let hz = fleetd_infra::proc::clock_ticks()?;
    (start > LATE_START_S.saturating_mul(hz)).then_some((start, hz))
}

pub(crate) fn host_btime() -> Option<f64> {
    fleetd_infra::proc::host_boot_epoch().map(|epoch| epoch_of_this_start(epoch, Path::new("/proc")))
}

pub const ORCA_UNIT: &str = "fleet-seat-rebind-orca.service";
const ORCA_START: &str = "orca_start";
/// One `systemctl show` is a few tens of ms; past this the read is taken as not having answered.
const ORCA_SHOW_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// One property out of a `systemctl show` block (`Key=value`), the last line winning as systemd prints it.
fn prop(show: &str, key: &str) -> Option<String> {
    let want = format!("{key}=");
    show.lines().filter_map(|l| l.strip_prefix(&want)).next_back().map(|v| v.trim().to_owned())
}

/// This start of the Orca service, as systemd names it: the wall clock of its main process (`ExecMainStartTimestamp`).
pub fn orca_service_start(show: impl FnOnce() -> Result<String, String>) -> Option<String> {
    let out = show().ok()?;
    let start = prop(&out, "ExecMainStartTimestamp")?;
    (!start.is_empty()).then_some(start)
}

/// The live read of [`orca_service_start`]: one bounded `systemctl --user show` of [`ORCA_UNIT`].
pub(crate) fn orca_service_start_live() -> Option<String> {
    let mut cmd = std::process::Command::new("systemctl");
    cmd.args(["--user", "show", ORCA_UNIT, "-p", "ExecMainStartTimestamp"]).env("LC_ALL", "C");
    orca_service_start(|| {
        let done = fleetd_infra::child::bounded(&mut cmd, None, ORCA_SHOW_TIMEOUT).map_err(|e| e.to_string())?;
        if !done.ok() { return Err(format!("systemctl show exited: {}", done.status.and_then(|s| s.code()).unwrap_or(-1))); }
        Ok(done.out_text())
    })
}

fn stamp(at: f64) -> String {
    crate::wake::rest::epoch_ts(at)
}

fn state_dir(global: &Path) -> std::path::PathBuf {
    global.join(".state")
}

pub fn held(global: &Path, btime: Option<f64>) -> bool {
    let Ok(at) = std::fs::metadata(state_dir(global).join(HOLD_MARKER)).and_then(|m| m.modified()) else { return false };
    let at = at.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    btime.is_some_and(|b| at >= b)
}

pub fn pre_boot(global: &Path, boot: &str) -> BTreeMap<String, Value> { pre_boot_set(global, boot).seats }

fn pre_boot_set(global: &Path, boot: &str) -> crate::wake::live_set::LiveSet {
    let Ok(entries) = std::fs::read_dir(state_dir(global).join(LIVE_DIR)) else { return Default::default() };
    let newest = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_suffix(".json")?.to_owned();
            (id != boot).then_some(())?;
            Some((e.metadata().ok()?.modified().ok()?, id))
        })
        .max_by(|a, b| a.0.cmp(&b.0));
    let Some((_, id)) = newest else { return Default::default() };
    crate::wake::read::live_set(global, &id).ok().flatten().unwrap_or_default()
}

/// Only ticks identify the manager within a boot. Keep its first epoch estimate for comparing dated live-set
/// entries and legacy records: a clock correction can move /proc/stat's btime without changing the manager.
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct ManagerStart {
    ticks: u64,
    epoch: f64,
}

/// None when this front's parent is not `systemd` (a front started by hand), or a stat does not read.
fn session_began(proc_root: &Path, global: &Path, boot: &str) -> Option<ManagerStart> {
    use crate::census::ProcFs;
    let proc = crate::census::RealProc { root: proc_root.to_path_buf() };
    let stat = |pid: i32| proc.stat(pid).ok().flatten();
    let manager = stat(stat(i32::try_from(std::process::id()).ok()?)?.ppid)?;
    if manager.comm != "systemd" { return None; }
    let ticks = manager.starttime;
    if let Ok(record) = read_record(global) {
        let saved = record.get(BOOT_PROGRESS).filter(|p| p["boot"] == boot).and_then(|p| p.get("manager"))
            .or_else(|| record.get("manager").filter(|_| ran_in(&record, boot)));
        if let Some(epoch) = saved.filter(|m| m["ticks"] == ticks).and_then(|m| m["epoch"].as_f64()) {
            return Some(ManagerStart { ticks, epoch });
        }
    }
    Some(ManagerStart { ticks, epoch: crate::census::started_at(proc_root, ticks)? })
}

/// THE SEATS A STOP OF THE WHOLE SESSION ENDED. A member of this boot's set last read live before `began`
/// ([`session_began`]) ended with the session, not by itself, so it is held as a mass crash's seats are: its entry
/// and its record's dead pid stand until a pass brings it back or `seats.live_set_carry_s` ends it. Rest, stop,
/// archive and the reboot plan are judged by the pass, as ever.
fn stopped_with_session(global: &Path, boot: &str, began: Option<f64>) -> BTreeSet<String> {
    let (Some(began), Ok(Some(set))) = (began, crate::wake::read::live_set(global, boot)) else { return BTreeSet::new() };
    set.seats
        .into_iter()
        .filter(|(_, e)| matches!(e.get("via").and_then(Value::as_str), Some("live" | "process")))
        .filter(|(_, e)| crate::wake::live_set::last_live(e).is_some_and(|at| at < began))
        .map(|(seat, _)| seat)
        .collect()
}

/// Each seat with a live main process this boot, and the sessions its mains hold (None: a main that names none).
pub type Live = BTreeMap<String, Vec<Option<String>>>;

pub fn live_of(census: &crate::census::Census) -> Live {
    census
        .by_seat
        .iter()
        .map(|(seat, pids)| (seat.clone(), census.rows.iter().filter(|r| pids.contains(&r.pid) && !r.child).map(|r| r.session.clone()).collect::<Vec<_>>()))
        .filter(|(_, mains)| !mains.is_empty())
        .collect()
}

/// A member dropped here goes to `ended`, over boots too, until it is live again. No pass reads that name, so none starts it;
/// a person's surfaces do (`observations::ended_fact`), or the agent would read At rest though nobody put it to rest.
#[allow(clippy::too_many_arguments)] // the fleet dir, the boot, its btime, the reading, its completeness, the held seats and the clock
///
/// A seat a pending mass crash names (`held`, the seat waker's crash not yet passed over) is never dropped so: the census
/// finds it dead because it crashed, and its pass reads it Crashed only while the live set still expects it (neon HOLD
/// 13-12 #2: the look ran during the settle and the pass skipped the very seats the crash named). Its entry stands as it
/// was until the pass has acted; the carry bound still ends it.
// writes: fleet's own
pub fn write_live_set(global: &Path, boot: &str, btime: Option<f64>, live: &Live, complete: bool, held: &BTreeSet<String>, now: f64) -> String {
    static ONE_WRITER: Mutex<()> = Mutex::new(());
    let _one = ONE_WRITER.lock().unwrap_or_else(|e| e.into_inner());
    let path = live_set_path(global, boot);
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
        // A held member read live is stamped now: its old stamp is what holds it, and it has come back.
        if let Some(prior) = before.get(seat).filter(|_| !held.contains(seat)) {
            // Unchanged but for the clock: the stamp stands until the refresh bound, so the file is not rewritten each look.
            if prior.get("session") == Some(&entry["session"]) && prior.get("via").and_then(Value::as_str) == Some("live") && last_live(prior).is_some_and(|a| now - a < LIVE_SET_REFRESH_S) {
                entry["last_live"] = prior["last_live"].clone();
            }
        }
        seats.insert(seat.clone(), entry);
    }
    let (n_live, mut n_held) = (seats.len(), 0);
    // The earlier boot's set seeds this boot's once; after that a member missing from this boot's set was dropped by it.
    let ended_before: Map<String, Value> = doc.get("ended").and_then(Value::as_object).cloned().unwrap_or_default();
    let (candidates, mut ended): (Map<String, Value>, Map<String, Value>) = if first {
        let earlier = pre_boot_set(global, boot);
        (earlier.seats.into_iter().collect(), earlier.ended.into_iter().collect())
    } else {
        (before.clone(), ended_before.clone())
    };
    for (seat, entry) in candidates {
        if seats.contains_key(&seat) || !entry.is_object() {
            continue;
        }
        let gone = json!({"last_live": entry.get("last_live"), "at": stamp(now)});
        if last_live(&entry).is_some_and(|a| now - a > crate::wake::live_set::CARRY_DEFAULT_S) {
            ended.insert(seat, gone);
            continue; // not read live within the carry bound: gone
        }
        let was_live = before.get(&seat).and_then(|e| e.get("via")).and_then(Value::as_str).is_some_and(|v| v == "live" || v == "process");
        // A partial look must not demote a held member: stopped_with_session derives the next hold from `via`.
        if was_live && held.contains(&seat) {
            seats.insert(seat, entry);
            n_held += 1;
            continue;
        }
        if complete && was_live {
            ended.insert(seat, gone);
            continue; // live this boot, now confirmed gone
        }
        let mut carried = entry;
        carried["via"] = json!("carried");
        seats.insert(seat, carried);
    }
    let n_carried = seats.len() - n_live - n_held;
    let n_carried = if n_held > 0 { format!("{n_carried} carried, {n_held} held for the mass-crash pass") } else { format!("{n_carried} carried") };
    ended.retain(|seat, _| !seats.contains_key(seat));
    if seats == before && ended == ended_before {
        return format!("{n_live} live, {n_carried}; unchanged");
    }
    let mut out = json!({"v": 1, "boot_id": boot, "btime": (btime.unwrap_or(0.0) as i64).to_string(), "written": stamp(now),
                         "seats": seats, "ended": ended, "writer": "fleetd seat-wake"});
    if let Some(r) = doc.get("recipes") {
        out["recipes"] = r.clone();
    }
    match crate::wake::write_atomic_json(&path, &out) {
        Ok(()) => format!("{n_live} live, {n_carried}; written"),
        Err(why) => format!("{n_live} live, {n_carried}; NOT written ({why})"),
    }
}

fn live_set_path(global: &Path, boot: &str) -> std::path::PathBuf {
    state_dir(global).join(LIVE_DIR).join(format!("{boot}.json"))
}

/// A start puts its seat into this boot's live set itself. A stop before the waker's next look (`bones.seat_wake.look_s`)
/// left it in no set, and the next boot brought back nothing. That look then confirms the seat or drops it; every
/// other member stands as it was.
pub(crate) fn note_started(global: &Path, seat: &str, session: Option<&str>, now: f64) -> Option<String> {
    let boot = host_boot_id()?;
    let others = crate::wake::read::live_set(global, &boot).ok().flatten().map(|set| set.seats.into_keys().filter(|s| s != seat).collect()).unwrap_or_default();
    let live = Live::from([(seat.to_owned(), vec![session.map(str::to_owned)])]);
    Some(write_live_set(global, &boot, host_btime(), &live, false, &others, now))
}

const WAKE_RECORD_CACHE_CAP: usize = 32;
const WAKE_RECORD_CACHE_MAX_BYTES: usize = 2 << 20;

type WakeRecordCache = StatCache<PathBuf, Arc<Map<String, Value>>>;

fn wake_record_cache() -> &'static Mutex<WakeRecordCache> {
    static CACHE: OnceLock<Mutex<WakeRecordCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(StatCache::new(WAKE_RECORD_CACHE_CAP).with_max_bytes(WAKE_RECORD_CACHE_MAX_BYTES))
    })
}

fn invalidate_record_cache(global: &Path) {
    let path = state_dir(global).join(RECORD);
    wake_record_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
}

fn read_record(global: &Path) -> Result<Arc<Map<String, Value>>, String> {
    let path = state_dir(global).join(RECORD);
    let pre = FileStamp::of_file(&path);
    if let Some(stamp) = pre.filter(FileStamp::settled) {
        if let Some(doc) = wake_record_cache().lock().unwrap_or_else(|e| e.into_inner()).get_matching(&path, &stamp).cloned() {
            return Ok(doc);
        }
    }
    match crate::wake::read::read_regular(&path)? {
        None => {
            wake_record_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
            Ok(Arc::new(Map::new()))
        }
        Some(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => {
                let doc = Arc::new(m);
                if let (Some(pre_stamp), Some(post_stamp)) = (pre, FileStamp::of_file(&path)) {
                    if pre_stamp == post_stamp && post_stamp.settled() {
                        let cost = std::mem::size_of::<PathBuf>()
                            .saturating_add(path.as_os_str().len())
                            .saturating_add(std::mem::size_of::<Map<String, Value>>())
                            .saturating_add(fleetd_infra::filecache::json_map_heap_bytes(&doc));
                        wake_record_cache()
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .put(path, post_stamp, Arc::clone(&doc), cost);
                    }
                }
                Ok(doc)
            }
            _ => {
                wake_record_cache().lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
                Err(format!("the seat-wake record .state/{RECORD} does not read as an object"))
            }
        },
    }
}

pub fn boot_ready(duty: &SeatsDuty, seat: &str) -> bool {
    matches!(duty.verdict(seat), Ok((_, facts)) if facts.program.as_word() == Some(crate::state::RUNNING))
}

/// Whether this boot's pass has already run for THIS Orca start.
fn done_this_boot<'a>(record: &'a Map<String, Value>, boot: &str, orca: Option<&str>) -> Option<&'a str> {
    if record.get("boot_id").and_then(Value::as_str) != Some(boot) { return None; }
    // An in-flight multi-wave boot pass (e.g. a new Orca start begun by `seat supervise --boot --apply`) must be
    // advanced by the resident (`orca = None`), never blocked by the earlier start's `done_at`.
    if record.get(BOOT_PROGRESS).and_then(|p| p.get("boot")).and_then(Value::as_str) == Some(boot) {
        return None;
    }
    if let Some(start) = orca {
        if record.get(ORCA_START).and_then(Value::as_str) != Some(start) { return None; }
    }
    record.get("done_at").and_then(Value::as_str)
}

/// `panes` answers whether the pane host is up; `ready_at` is when it first answered this boot.
pub fn boot_due(global: &Path, boot: &str, orca: Option<&str>, now: f64, panes: impl FnOnce() -> Result<(), String>, ready_at: &mut Option<f64>, settle_s: f64) -> Result<Vec<String>, String> {
    let record = read_record(global)?;
    if let Some(at) = done_this_boot(&record, boot, orca) {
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
    let mut members = if of_session(&record, boot, &progress) { BTreeSet::new() } else { pre_boot(global, boot).into_keys().collect::<BTreeSet<_>>() };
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
    /// What this boot brings the seats back with; None until the first save.
    #[serde(default)]
    booted: Option<Booted>,
    /// The Orca service start that initiated this in-flight boot pass, preserved when the resident finishes later waves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    orca_start: Option<String>,
    /// The manager this wave belongs to, not the time the last wave happens to finish.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manager: Option<ManagerStart>,
    #[serde(default)]
    session_only: bool,
    /// A pane list answered but placement found no runtime. Let the next look try, not another caller at once.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pane_wait: BTreeMap<String, f64>,
}

impl BootProgress {
    fn read(record: &Map<String, Value>, boot: &str) -> Result<Self, String> {
        if let Some(raw) = record.get(BOOT_PROGRESS) {
            let previous = raw.get("boot").and_then(Value::as_str).ok_or("the boot return progress has no boot id")?;
            if previous == boot {
                let mut kept: Self = serde_json::from_value(raw.clone()).map_err(|e| format!("the boot return progress does not read: {e}"))?;
                // Progress an earlier release left without it: what this boot began with is not known.
                kept.booted.get_or_insert_default();
                return Ok(kept);
            }
        }
        Ok(Self { boot: boot.into(), ..Self::default() })
    }

    // writes: fleet's own
    fn save(&mut self, global: &Path, done: Option<f64>, orca: Option<&str>, unplaced: &[(String, usize)]) -> Result<(), String> {
        let release = fleetd_infra::proc::own_release();
        let booted = self.booted.get_or_insert_with(|| began(global, &self.boot));
        if done.is_some() {
            booted.end(release.as_deref());
        }
        // reserve_try writes under this same record lock. The outer boot-pass lock protects the wave, not `tries`.
        let _record = crate::wake::lock_file(&state_dir(global).join(format!("{RECORD}.lock")))?;
        let mut record = (*read_record(global)?).clone();
        record.insert("v".into(), json!(1));
        if let Some(start) = self.manager { crate::wake::boot::begin_manager(&mut record, &self.boot, start.ticks, start.epoch); }
        // Return only our own reservation, atomically with requeue. A hand may have appended a later try.
        for (seat, index) in unplaced {
            let entries = record.get_mut("tries").filter(|t| t["boot"] == self.boot).and_then(|t| t["seats"].get_mut(seat)).and_then(Value::as_array_mut);
            let expected = json!({"by": BOOT_BY, "at": stamp(self.pane_wait[seat])});
            let Some(list) = entries.filter(|a| a.get(*index) == Some(&expected)) else { return Err(format!("the start reservation for {seat} changed")) };
            list.remove(*index);
        }
        if let Some(at) = done {
            record.remove(BOOT_PROGRESS);
            if let Some(start) = self.manager { record.insert("manager".into(), json!(start)); } else { record.remove("manager"); }
            record.insert("boot_id".into(), json!(&self.boot));
            record.insert("done_at".into(), json!(stamp(at)));
            match orca.or(self.orca_start.as_deref()) {
                Some(start) => { record.insert(ORCA_START.into(), json!(start)); }
                None => { record.remove(ORCA_START); }
            }
            record.insert("boot".into(), json!(self.rows.values().collect::<Vec<_>>()));
            record.insert("boot_by".into(), json!(BOOT_BY));
            record.insert("booted".into(), json!(self.booted));
        } else {
            if let Some(start) = orca {
                self.orca_start = Some(start.to_owned());
            }
            record.insert(BOOT_PROGRESS.into(), json!(self));
        }
        let res = crate::wake::write_atomic_json(&state_dir(global).join(RECORD), &Value::Object(record));
        invalidate_record_cache(global);
        res
    }
}

fn began(global: &Path, boot: &str) -> Booted {
    Booted { boot_id: boot.to_owned(), ..Booted::here(global, Path::new("/proc"), fleetd_infra::proc::own_release()) }
}

/// Whether a pass of this boot ever finished, whatever began anew since.
fn ran_in(record: &Map<String, Value>, boot: &str) -> bool {
    record.get("boot_id").and_then(Value::as_str) == Some(boot) && record.contains_key("done_at")
}

/// Whether the pass in progress was begun by a stop of the session ([`mark_boot`]): it is over the seats it was begun for
/// alone. One an Orca start began, or joined, is over the live set as ever.
fn of_session(record: &Map<String, Value>, boot: &str, progress: &BootProgress) -> bool {
    (progress.session_only || ran_in(record, boot)) && record.contains_key(BOOT_PROGRESS) && progress.orca_start.is_none()
}

/// Keep what this boot began with at the waker's first look, before the pane host answers: a release that takes over while
/// the pass waits for it is not the one the machine booted.
///
/// A STOP OF THE WHOLE SESSION BEGINS THE PASS AGAIN. A running pass belongs to the manager it began under, not to
/// a later one that happens to see its pending work. Only the final save publishes a completion. Older completions
/// have just done_at.
fn mark_boot(global: &Path, boot: &str, orca: Option<&str>, session: Option<ManagerStart>) -> Result<(), String> {
    let marked = |record: &Map<String, Value>| {
        if let Some(p) = record.get(BOOT_PROGRESS).filter(|p| p["boot"] == boot) {
            return session.is_none_or(|now| p["manager"]["ticks"].as_u64().is_some_and(|start| start >= now.ticks));
        }
        done_this_boot(record, boot, orca).is_some_and(|at| match (session, record.get("manager").and_then(|m| m["ticks"].as_u64())) {
            (Some(now), Some(start)) => start >= now.ticks,
            _ => !session.zip(fleetd_infra::time::parse_ts_epoch(at)).is_some_and(|(began, done)| done < began.epoch),
        })
    };
    if marked(read_record(global)?.as_ref()) { return Ok(()); }
    let Some(_wave) = boot_lock(global)? else { return Ok(()) };
    let record = read_record(global)?;
    if marked(&record) { return Ok(()); }
    let mut progress = BootProgress::read(&record, boot)?;
    let interrupted = record.get(BOOT_PROGRESS).is_some_and(|p| p["boot"] == boot);
    if interrupted || ran_in(&record, boot) {
        // Keep unfinished work, not the previous pass's verdicts on the seats the stop just took down.
        let lost = stopped_with_session(global, boot, session.map(|m| m.epoch));
        for seat in &lost {
            progress.rows.remove(seat);
            progress.checking.remove(seat);
        }
        progress.pending.extend(lost);
        progress.pane_wait.clear();
        progress.session_only = true;
        progress.orca_start = None;
    } else {
        progress.pending = pre_boot(global, boot).into_keys().collect();
    }
    progress.manager = session;
    progress.save(global, None, orca, &[])
}

/// The seats a pass in progress still waits for that need no pane host, for a look at which it does not answer.
fn paneless_waiting(duty: &SeatsDuty, global: &Path, boot: &str) -> Vec<String> {
    let Ok(progress) = read_record(global).and_then(|record| BootProgress::read(&record, boot)) else { return Vec::new() };
    let register = duty.register();
    progress.pending.into_iter().chain(progress.checking.into_keys())
        .filter(|seat| matches!(duty.cached_seat_record(&register, seat), Ok(Some(record)) if paneless(&record)))
        .collect()
}

/// The one lock of whoever advances the boot return; None while another caller holds it.
fn boot_lock(global: &Path) -> Result<Option<fleetd_infra::fs::LockGuard>, String> {
    let state = state_dir(global);
    crate::home::create_private_dir(&state).map_err(|e| e.to_string())?;
    match fleetd_infra::fs::LockGuard::try_exclusive(&state.join(format!("{RECORD}.boot.lock"))) {
        Ok(lock) => Ok(Some(lock)),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(format!("the boot pass lock did not read: {e}")),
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

/// Say in its project's room that the boot pass could not start a project's lead, once per boot (the key carries the boot, so a lead that fails twice gives one row).
fn note_failed_lead(duty: &SeatsDuty, register: &crate::record::Register, boot: &str, seat: &str, how: &str, why: &str, row_why: &mut String) {
    let Ok(Some(rec)) = register.get_map(seat) else { return };
    if !crate::duty::leads(&register.global_dir(), seat, &rec) { return; }
    let Some(room) = rec.get("project").and_then(Value::as_str) else { return };
    let Some(post) = &duty.room_post else { return };
    let text = format!("[fleet boot] @{seat}: the boot pass could not start the lead of this project ({how}: {why}). A lead down is not retried once its tries are used up; start it by hand with `fleet seat resume {seat}`.");
    if let Err(err) = post(room, &text, &format!("boot/lead-failed/{boot}/{seat}")) {
        *row_why = format!("{row_why}; the lead notice did not post ({err})");
    }
}

/// The resident and the Orca unit advance the same boot, never two concurrent start loops. Each call runs at most one
/// bounded wave and returns; the next resident look proves it and takes the next wave without parking a front worker.
pub fn boot_acts(duty: &SeatsDuty, boot: &str, orca: Option<&str>, cfg: &PassConfig, members: &[String], hooks: &mut impl PassHooks) -> Result<BootStep, String> {
    let register = duty.register();
    let global = &register.global_dir();
    // The Orca unit can get here before the resident has made its first look.
    if let Some(session) = session_began(duty.proc_root(), global, boot) { mark_boot(global, boot, orca, Some(session))?; }
    let Some(_wave) = boot_lock(global)? else {
        return Ok(BootStep { rows: Vec::new(), reading: "the other boot caller is advancing this wave".into() });
    };
    let settings = crate::bootproof::Watch::open();
    let record = read_record(global)?;
    if let Some(at) = done_this_boot(&record, boot, orca) {
        return Ok(BootStep { rows: Vec::new(), reading: format!("ran this boot at {at}") });
    }
    let mut progress = BootProgress::read(&record, boot)?;
    if let Some(start) = orca {
        progress.orca_start = Some(start.to_owned());
    }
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
    let mut ordered = crate::nodedrain::return_order(global, &progress.pending.iter().cloned().collect::<Vec<_>>(), &order_records, &knobs.order);
    // The resident sleeps at least a second between looks. A second caller may arrive sooner. A waiting
    // placement yields its slot to untried members instead of monopolising a batch of one.
    ordered.retain(|seat| hooks.has_place(seat) && progress.pane_wait.get(seat).is_none_or(|at| cfg.now - at >= 1.0));
    if !progress.pane_wait.is_empty() {
        ordered.sort_by_key(|seat| progress.pane_wait.get(seat).map(|at| *at as u64));
    }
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
    let mut unplaced = Vec::new();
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
        progress.save(global, None, orca, &[])?;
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
            // Only placed()'s refusal BEFORE host.start_saying proves there was no launch. The same runtime
            // code after a write (e.g. a lost reply) must still cost a try.
            let no_pane = before.filter(|_| row.why.starts_with("fleet seat resume: REFUSED - the pane host cannot place the pane (refused [runtime_unavailable]:")
                && row.why.ends_with("); no session was started"));
            if active && row.action == Action::Failed && (no_pane.is_some() || (again && crate::wake::boot::start_failure_can_pass(&row.why))) {
                if let Some(index) = no_pane {
                    progress.pane_wait.insert(row.seat.clone(), cfg.now);
                    unplaced.push((row.seat.clone(), index));
                    row.why.push_str("; waiting for the pane host, no try spent");
                } else {
                    row.why.push_str("; it goes back in line while its tries last");
                }
                progress.rows.remove(&row.seat);
                progress.pending.insert(row.seat.clone());
                rows.push(row);
                continue;
            }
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
    progress.booted.get_or_insert_with(|| began(global, boot)).add(settings.read());
    // The finished return of this boot spends the plan saved before it, also when it started nothing (every seat down, a
    // hold, manual mode): an unspent plan would order a later reboot. A plan that does not read is said, and the boot
    // still finishes.
    let unspent = (done && !cfg.has_drain_manifest).then(|| crate::wake::boot::resolve_undrained_plan(global, boot, cfg.btime, cfg.now).err()).flatten();
    progress.save(global, done.then_some(cfg.now), orca, &unplaced)?;
    let mut reading: String = if cfg.held {
        "automatic boot return held; no seats started".into()
    } else if !active {
        format!("manual boot return ({BOOT_MODE} or seats.seat_wake off): no seats started; run `fleet seat resume <seat>` for a Planned seat")
    } else if done {
        format!("ran the pre-boot live set ({} seat(s))", progress.rows.len())
    } else {
        format!("boot return continues on the next look: {} waiting to start; {} awaiting process proof", progress.pending.len(), progress.checking.len())
    };
    if let Some(why) = unspent { reading.push_str(&format!("; {why}")); }
    Ok(BootStep { rows, reading })
}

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

#[derive(Clone, Copy, Debug, PartialEq)]
enum AloneState {
    /// Waiting to judge/retry `seat` at or after `next_at`, having seen `uncounted` uncounted failures or unknowns.
    Waiting { next_at: f64, uncounted: usize },
    /// Judged for good (stopped, resting, capped, or exhausted uncounted retries); cleared if the seat comes back live.
    Done,
}

impl AloneState {
    fn is_waiting(self) -> bool { matches!(self, Self::Waiting { .. }) }
    fn is_due(self, now: f64) -> bool { matches!(self, Self::Waiting { next_at, .. } if now >= next_at) }
    fn backoff(self, now: f64) -> Self {
        let Self::Waiting { uncounted, .. } = self else { return Self::Done };
        let next = uncounted + 1;
        if next >= ALONE_UNCOUNTED_MAX_TRIES { return Self::Done; }
        let delay = (ALONE_SETTLE_S * (1u32 << next.min(16)) as f64).min(ALONE_UNCOUNTED_MAX_BACKOFF_S);
        Self::Waiting { next_at: now + delay, uncounted: next }
    }
}

struct Tick {
    duty: Arc<SeatsDuty>,
    state: Arc<Mutex<State>>,
    settings: Settings,
    watches: Arc<crate::panewake_watches::WatchQueue>,
    next_live: Option<f64>,
    ready_at: Option<f64>,
    /// A mass crash seat-health raised and this waker has not yet passed over: when it was heard, and its seats.
    crash: Option<(f64, BTreeSet<String>)>,
    /// When the pane host first answered after that crash was heard (as `ready_at` is for the boot pass): its settle
    /// counts from here, and an error read clears it.
    crash_ready: Option<f64>,
    /// When the last mass-crash pass ran (`MASS_CRASH_WINDOW_S` bounds it to once a window).
    crash_acted: Option<f64>,
    mass_crash_window_override: Option<f64>,
    /// The agents on `seats.supervise_hosts` read dead now: next check time and uncounted failure count, or Done once judged for good.
    alone: BTreeMap<String, AloneState>,
}

impl Drop for Tick {
    fn drop(&mut self) {
        self.watches.stop();
    }
}

impl Tick {
    fn follow_proxies(&self, now: f64) -> String {
        let reg = self.duty.register();
        let Ok(names) = reg.names() else { return "proxied seats did not read; no follow".to_owned() };
        let global = reg.global_dir();
        let mut proxied: Vec<(String, Map<String, Value>)> = Vec::new();
        let mut need_verdict: Vec<String> = Vec::new();
        for seat in names {
            let Ok(Some(rec)) = self.duty.cached_seat_record(&reg, &seat) else { continue };
            if rec.get("harness").and_then(Value::as_str) != Some("claude-proxy") { continue; }
            let mut rec = (*rec).clone();
            rec.entry("seat".to_owned()).or_insert_with(|| json!(seat));
            // External proxies skip before set_aside_of, and archived/unreadable-archive seats are always
            // set aside by set_aside_of regardless of verdict: skip verdicts for them to avoid wasted /proc walks.
            if !crate::proxy::external(&rec) && matches!(crate::record::archive_live(&global, &seat), Ok((None, None))) {
                need_verdict.push(seat.clone());
            }
            proxied.push((seat, rec));
        }
        let mut done = 0usize;
        let mut said: Vec<String> = Vec::new();
        let verdicts = self.duty.verdicts(&need_verdict);
        let Ok(mut latch) = self.duty.proxy_follow_latch() else { return "proxy follow latch poisoned".to_owned() };
        for (seat, rec) in &proxied {
            const UNKNOWN_WORD: &str = "UNKNOWN";
            let v = match verdicts.get(seat) {
                Some(Ok(state)) => Some((state.as_str(), None)),
                Some(Err(why)) => Some((UNKNOWN_WORD, Some(why.as_str()))),
                None => None,
            };
            match latch.step(rec, &global, self.duty.proxy_ensure_ref(), self.duty.proxy_plan_ref(), v) {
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
        use crate::duty::{seat_type_as, seat_type_first, TypeAs};
        use crate::panewake_watches::boot_watch;
        match row.action {
            Action::Resumed => {
                let duty = Arc::clone(&self.duty);
                let seat = row.seat.clone();
                let gen_id = format!("{boot}:{}", now as u64);
                let (ready_duty, ready_seat) = (Arc::clone(&self.duty), row.seat.clone());
                boot_watch(
                    Arc::clone(&self.watches),
                    &row.seat,
                    &gen_id,
                    fleetd_infra::time::safe_duration_secs(self.settings.panewake_watch_timeout_s),
                    fleetd_infra::time::safe_duration_secs(self.settings.panewake_watch_poll_s),
                    || true,
                    move || boot_ready(&ready_duty, &ready_seat),
                    move |line, _rid| match seat_type_first(&duty, &seat, "panewake", line) {
                        TypeAs::Sent(_) => Ok(()),
                        TypeAs::Held(w) | TypeAs::Refused(w) => Err(w),
                        TypeAs::Usage => Err("empty boot line".into()),
                    },
                );
            }
            Action::Unproven => {
                let record = self.duty.register().get_map(&row.seat).ok().flatten();
                let arm = crate::wake::waiters::seat_arm_said(&self.duty.register().global_dir(), record.as_ref(), &row.seat);
                seat_type_as(&self.duty, &row.seat, "panewake", &crate::wake::panewake::nag_line(&row.seat, false, false, &arm));
            }
            _ => {}
        }
    }

    fn drain_mass_crashes(&mut self, now: f64) {
        for (_, seats) in self.duty.take_mass_crashes() {
            self.crash.get_or_insert_with(|| (now, BTreeSet::new())).1.extend(seats);
        }
    }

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
            hold(&self.state).mass_crash = Some(format!("{n} seat(s) crashed together; held: the mass-crash pass ran at {}, so this one runs at {} (once per {}s window)",
                stamp(at), stamp(at + self.settings.mass_crash_window_s), self.settings.mass_crash_window_s as i64));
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
        self.say_rows(ctx, MASS_CRASH_BY, &rows, boot, now);
        hold(&self.state).mass_crash = Some(reading);
        true
    }

    /// What a pass between two starts did, seat by seat: watched on, and told in the journal.
    fn say_rows(&self, ctx: &mut Ctx, by: &str, rows: &[PassRow], boot: Option<&str>, now: f64) {
        for row in rows {
            if matches!(row.action, Action::Skip | Action::Unknown) { continue; }
            if let Some(b) = boot { self.observe_action(row, b, now); }
            let act = format!("{:?}", row.action).to_lowercase();
            let key = format!("{}@{}", row.seat, (now * 1e6).round() as i64);
            ctx.emit("seat.woken", &key, json!({"by": by, "seat": row.seat, "action": act, "why": row.why}));
            hold(&self.state).events.push((by.into(), row.seat.clone(), act));
        }
        let mut st = hold(&self.state);
        if st.events.len() > 50 { let drop = st.events.len() - 50; st.events.drain(0..drop); }
    }

    /// The members of this boot's live set that run on `seats.supervise_hosts` and are dead in the census of this look, each
    /// with when that was first seen. Elsewhere a person may have closed the window: those count only together
    /// ([`Self::mass_crash`]). True: one is new, and its settle begins.
    fn see_alone(&mut self, global: &Path, boot: &str, now: f64) -> bool {
        if self.settings.supervise_hosts.is_empty() { self.alone.clear(); return false; }
        let Ok(Some(set)) = crate::wake::read::live_set(global, boot) else { return false };
        let census = self.duty.walk_census_cached();
        if !census.complete() { return false; }
        let (live, reg) = (live_of(&census), self.duty.register());
        let gone: BTreeSet<String> = set.seats.into_iter()
            .filter(|(seat, e)| !live.contains_key(seat) && matches!(e.get("via").and_then(Value::as_str), Some("live" | "process")))
            .filter(|(seat, _)| self.duty.cached_seat_record(&reg, seat).ok().flatten()
                .is_some_and(|r| r.get("pane_host").and_then(Value::as_str).is_some_and(|h| self.settings.supervise_hosts.iter().any(|s| s == h))))
            .map(|(seat, _)| seat)
            .collect();
        self.alone.retain(|seat, _| gone.contains(seat));
        let known = self.alone.len();
        for seat in gone { self.alone.entry(seat).or_insert(AloneState::Waiting { next_at: now + ALONE_SETTLE_S, uncounted: 0 }); }
        self.alone.len() > known
    }

    /// AN AGENT THAT DIED ALONE. The boot pass over it, under the rest gate, a stop, desired-down, a fleet hold and the
    /// restart cap. It is judged again only while its start did not hold; at the cap its lead is told, once a boot, and
    /// it stays down for a hand.
    fn alone(&mut self, ctx: &mut Ctx, now: f64, boot: &str, btime: Option<f64>, global: &Path) -> bool {
        let mut due: Vec<String> = self.alone.iter()
            .filter(|(seat, state)| {
                state.is_due(now)
                    && !self.duty.start_held(seat)
                    && self.crash.as_ref().is_none_or(|(_, seats)| !seats.contains(*seat))
            })
            .map(|(seat, _)| seat.clone())
            .collect();
        if due.is_empty() { return false; }
        let reg = self.duty.register();
        let is_paneless = |seat: &str| matches!(self.duty.cached_seat_record(&reg, seat), Ok(Some(r)) if paneless(&r));
        if due.iter().any(|s| !is_paneless(s)) && self.duty.read_panes().is_err() {
            due.retain(|s| is_paneless(s));
            if due.is_empty() { return false; }
        }
        let _wave = match boot_lock(global) {
            Ok(Some(lock)) => lock,
            Ok(None) => return false,
            Err(_) => {
                for seat in &due {
                    if let Some(state) = self.alone.get_mut(seat) { *state = state.backoff(now); }
                }
                return false;
            }
        };
        let before_record = read_record(global).ok();
        if let Some(record) = &before_record {
            if record.get(BOOT_PROGRESS).and_then(|p| p.get("boot")).and_then(Value::as_str) == Some(boot) {
                if let Ok(progress) = BootProgress::read(record, boot) {
                    due.retain(|s| !progress.pending.contains(s) && !progress.checking.contains_key(s));
                }
            }
        }
        if due.is_empty() { return false; }
        let before_tries: BTreeMap<String, Option<usize>> = due.iter()
            .map(|s| (s.clone(), before_record.as_deref().and_then(|r| crate::wake::boot::attempt_count(r, boot, s))))
            .collect();
        let cfg = PassConfig { btime, now, resume_tries_per_boot: self.settings.resume_tries_per_boot, reattach_orphans: false, held: held(global, btime), has_drain_manifest: false };
        let rows = self.duty.run_boot_pass(boot, ALONE_BY, &cfg, &due, &mut tick_hooks(&self.duty, &due).with_proxy_wait(self.settings.proxy_wait_s));
        invalidate_record_cache(global);
        let after_record = read_record(global).ok();
        for row in &rows {
            let prev = self.alone.get(&row.seat).copied().unwrap_or(AloneState::Done);
            let next = match row.action {
                Action::Resumed | Action::Unproven => AloneState::Waiting { next_at: now + ALONE_SETTLE_S, uncounted: 0 },
                Action::Failed => {
                    let before = before_tries.get(&row.seat).copied().flatten();
                    let after = after_record.as_deref().and_then(|r| crate::wake::boot::attempt_count(r, boot, &row.seat));
                    if before.zip(after).is_some_and(|(b, a)| a > b) {
                        AloneState::Waiting { next_at: now + ALONE_SETTLE_S, uncounted: 0 }
                    } else {
                        prev.backoff(now)
                    }
                }
                Action::Unknown => prev.backoff(now),
                Action::Skip if row.why.starts_with(crate::state::RESTARTING) => match prev {
                    AloneState::Waiting { uncounted, .. } => AloneState::Waiting { next_at: now + ALONE_SETTLE_S, uncounted },
                    AloneState::Done => AloneState::Done,
                },
                _ => AloneState::Done,
            };
            self.alone.insert(row.seat.clone(), next);
            if row.action == Action::Capped { self.duty.tell_stays_down(&row.seat, boot, &row.why); }
        }
        self.say_rows(ctx, ALONE_BY, &rows, Some(boot), now);
        rows.iter().any(|r| !matches!(r.action, Action::Skip | Action::Unknown))
    }

    // writes: fleet's own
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
        let resumed = record.get("boot").and_then(Value::as_array)
            .map(|rows| rows.iter().filter(|r| r.get("action").and_then(Value::as_str) == Some("resumed")).count())
            .unwrap_or(0);
        let said = (|| -> Result<(), String> {
            crate::home::create_private_dir(&state_dir(global)).map_err(|e| e.to_string())?;
            let _fence = crate::wake::lock_file(&state_dir(global).join(format!("{RECORD}.lock")))?;
            let mut fresh = (*read_record(global)?).clone();
            fresh.insert("width_boot".into(), json!(boot));
            fresh.insert("width_at".into(), json!(stamp(now)));
            let res = crate::wake::write_atomic_json(&state_dir(global).join(RECORD), &Value::Object(fresh));
            invalidate_record_cache(global);
            res
        })();
        match said {
            Ok(()) => format!("{resumed} resumed seat(s) reported, 0 with idle resources and ready work, {resumed} unmeasured"),
            Err(why) => format!("the report did not record ({why}); the next look tries again"),
        }
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let came = self.look(ctx);
        // Last, with every wake out: what waits for the owner, said in the pane host's window.
        if self.settings.enabled {
            let duty = Arc::clone(&self.duty);
            let why = ctx.time_part("waiting_notes", || duty.waiting_notes().err());
            hold(&self.state).notes = why;
            let mut ranked = ctx.parts().to_vec();
            ranked.sort_by(|a, b| b.cpu_ms.total_cmp(&a.cpu_ms).then_with(|| a.name.cmp(&b.name)));
            let line = ranked
                .iter()
                .map(|p| {
                    let read = match p.read_bytes {
                        Some(b) if b >= 1024 * 1024 => format!(" {:.1}MB", b as f64 / (1024.0 * 1024.0)),
                        Some(b) if b >= 1024 => format!(" {:.0}KB", b as f64 / 1024.0),
                        _ => String::new(),
                    };
                    format!("{} {:.1}ms({:.1}ms wall{read})", p.name, p.cpu_ms, p.wall_ms)
                })
                .collect::<Vec<_>>()
                .join(", ");
            if !line.is_empty() {
                hold(&self.state).parts = Some(line);
            }
        }
        came
    }
}

impl Tick {
    /// The waker's look itself: the relaunches, the live set, the crash and boot passes.
    fn look(&mut self, ctx: &mut Ctx) -> Outcome {
        self.settings = Settings::of(&ctx.settings());
        if let Some(w) = self.mass_crash_window_override {
            self.settings.mass_crash_window_s = w;
        }
        let look_s = if self.settings.look_s.is_finite() {
            self.settings.look_s.clamp(1.0, 86_400.0 * 365.0)
        } else {
            30.0
        };
        ctx.wake_on(fleetd_infra::time::safe_duration_secs(look_s));
        // Off (`seats.seat_wake` false, as on a node), the waker reads and writes nothing, the live set included.
        if !self.settings.enabled {
            return Outcome::Unchanged;
        }
        let now = ctx.now.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        if crate::fleetdrain::stop_unfinished(self.duty.global(), crate::record::now_epoch()).is_some() {
            let duty = Arc::clone(&self.duty);
            if let Err(why) = std::thread::Builder::new().name("fleet-stop-finish".into()).spawn(move || {
                fleetd_infra::dutyio::fold("fleet-stop-finish", || { let _ = crate::fleet::stop_unfinished_look(&duty); });
            }) {
                hold(&self.state).relaunch = Some(format!("a stop was not finished: {why}"));
            }
        }
        // A SOFT DRAIN WHOSE TIME HAS COME (`fleet fleet drain --soft-until`): the drain waits on turns and exits, so it
        // runs beside this look; its own transition lock and manifest make it run once.
        let duty = Arc::clone(&self.duty);
        if ctx.time_part("soft_drain", || crate::fleet::soft_drain_due(&duty).is_some()) {
            let (duty, state) = (Arc::clone(&self.duty), Arc::clone(&self.state));
            let spawned = std::thread::Builder::new().name("fleet-soft-drain".into()).spawn(move || {
                fleetd_infra::dutyio::fold("fleet-soft-drain", || {
                    if let Some(line) = crate::fleet::soft_drain_look(&duty) { hold(&state).relaunch = Some(line.chars().take(400).collect()); }
                });
            });
            if let Err(why) = spawned { hold(&self.state).relaunch = Some(format!("the soft drain did not start: {why}")); }
        }
        let mut lost = ctx.time_part("lost_relaunches", || duty.lost_relaunches_as_kernel());
        lost.extend(ctx.time_part("queued_relaunches", || duty.queued_relaunches_as_kernel()));
        // A NODE UNDER MAINTENANCE (crate::nodedrain): a node whose hold marker names a drain gen drained, and one whose
        // marker cleared returned (follow_hold); its drained seats' stops queued, and on a return its seats started tier by
        // tier and proven back. At rest it is one listdir of the marker directory and one of the drain records.
        lost.extend(ctx.time_part("node_drains", || duty.node_drains_as_kernel()));
        // A HOME THE LAST FLIP'S PASS MET IN THE MIDDLE OF A TURN (crate::duty::desk): judged once its seat is between turns.
        lost.extend(ctx.time_part("desks_again", || duty.desks_again()));
        lost.extend(ctx.time_part("desk_waits", || duty.desk_waits()));
        if !lost.is_empty() { hold(&self.state).relaunch = Some(lost.join("; ").chars().take(400).collect()); }
        let boot = host_boot_id();
        let btime = host_btime();
        let global = self.duty.register().global_dir();
        if self.settings.rerender_follow {
            let said = ctx.time_part("follow_proxies", || self.follow_proxies(now));
            hold(&self.state).follow = Some(said);
        }
        // Drain any mass crash raised since the last look BEFORE the live-set look so seats raised right before a
        // live-set cadence tick are held immediately rather than dropped and pid-cleared on the same tick.
        self.drain_mass_crashes(now);
        let session = boot.as_deref().and_then(|b| session_began(self.duty.proc_root(), &global, b));
        // Before the live set, which drops a member it finds dead and with it the proof that it was meant to be up.
        if boot.as_deref().is_some_and(|b| self.see_alone(&global, b, now)) {
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(ALONE_SETTLE_S.min(look_s)));
        }
        let every = self.settings.live_set_every_s.max(1.0);
        let started = self.duty.live_set_due.swap(false, std::sync::atomic::Ordering::AcqRel);
        if now >= *self.next_live.get_or_insert(now + every) || started {
            self.next_live = Some(now + every);
            let live_mark = fleetd_bones::clock::Spent::start();
            let said = match &boot {
                None => "this boot's id does not read; no live set written".to_owned(),
                Some(b) => {
                    let census = self.duty.walk_census_cached();
                    // The seats a mass crash named and its pass has not yet passed over keep their live-set entry and their
                    // record's dead pid until it does: both are what its pass reads them Crashed by (neon HOLD 13-12 #2).
                    let mut held = self.crash.as_ref().map(|(_, seats)| seats.clone()).unwrap_or_default();
                    held.extend(stopped_with_session(&global, b, session.map(|m| m.epoch)));
                    held.extend(self.alone.iter().filter(|(_, state)| state.is_waiting()).map(|(seat, _)| seat.clone()));
                    if let Ok(record) = read_record(&global) {
                        if done_this_boot(&record, b, None).is_none() {
                            if let Ok(progress) = BootProgress::read(&record, b) {
                                // A pass begun by a stop of the session waits for the seats held above alone: one that
                                // came back since and ended by itself is let go.
                                if !of_session(&record, b, &progress) {
                                    held.extend(pre_boot(&global, b).into_keys());
                                    held.extend(progress.pending);
                                }
                                held.extend(progress.checking.into_keys());
                            }
                        }
                    }
                    // Don't clear the process evidence a pending boot wave will use to judge or prove its seats.
                    let refreshed = self.duty.refresh_processes(&census, &held);
                    format!("{}; {refreshed}", write_live_set(&global, b, btime, &live_of(&census), census.complete(), &held, now))
                }
            };
            ctx.note_part("live_set", &fleetd_bones::clock::Spent::finish(live_mark));
            hold(&self.state).live = Some(said);
        }
        // A mass crash and a boot wave spend the same tries. Scope the ledger before either can reserve.
        let marked = boot.as_deref().map_or(Ok(()), |id| mark_boot(&global, id, None, session));
        // THE MASS CRASH seat-health raised, on this look (it runs whatever the once-a-boot gate says).
        let crash_mark = fleetd_bones::clock::Spent::start();
        let crashed = self.mass_crash(ctx, now, boot.as_deref(), btime, &global);
        let alone = marked.is_ok() && boot.as_deref().is_some_and(|b| self.alone(ctx, now, b, btime, &global));
        ctx.note_part("mass_crash", &fleetd_bones::clock::Spent::finish(crash_mark));
        let quiet = lost.is_empty() && !crashed && !alone;
        // THE BOOT PASS, once per boot id: the gate reads the record first, so a pass that ran this boot costs one read.
        let Some(boot) = boot else {
            hold(&self.state).boot = Some("this boot's id does not read; nothing proves a reboot".into());
            hold(&self.state).width = Some("this boot's id does not read; no width report".into());
            return if quiet { Outcome::Unchanged } else { Outcome::Changed };
        };
        let boot_mark = fleetd_bones::clock::Spent::start();
        let duty = Arc::clone(&self.duty);
        let due = marked.and_then(|()| boot_due(&global, &boot, None, now, || duty.read_panes().map(|_| ()), &mut self.ready_at, self.settings.boot_settle_s));
        let (members, no_panes) = match due.map_err(|reading| (reading, paneless_waiting(&self.duty, &global, &boot))) {
            Ok(m) => (m, false),
            Err((_, waiting)) if !waiting.is_empty() => (waiting, true),
            Err((reading, _)) => {
                hold(&self.state).boot = Some(reading);
                hold(&self.state).width = Some(self.width_reading(&global, &boot, now));
                ctx.note_part("boot_pass", &fleetd_bones::clock::Spent::finish(boot_mark));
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
        let mut hooks = tick_hooks(&self.duty, &members)
            .reattaching(self.settings.reattach_orphans)
            .without_panes(no_panes)
            .with_proxy_wait(self.settings.proxy_wait_s);
        let BootStep { rows, reading } = match boot_acts(&self.duty, &boot, None, &cfg, &members, &mut hooks) {
            Ok(step) => step,
            Err(why) => BootStep { rows: Vec::new(), reading: format!("the boot return could not advance ({why}); the next look tries again") },
        };
        let mut emitted = 0usize;
        let mut st = hold(&self.state);
        st.boot = Some(reading);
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
        drop(st);
        ctx.note_part("boot_pass", &fleetd_bones::clock::Spent::finish(boot_mark));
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
        if let Some(said) = &st.notes { lines.push(format!("  waiting notes {said}")); }
        if let Some(said) = &st.mass_crash { lines.push(format!("  mass crash {said}")); }
        if let Some(said) = &st.parts { lines.push(format!("  parts {said}")); }
        let start = st.events.len().saturating_sub(10);
        for (by, seat, act) in &st.events[start..] {
            lines.push(format!("  event {by} {seat} {act}"));
        }
        Some(lines)
    }
}

pub fn mount(bones: &Bones, duty: Arc<SeatsDuty>) -> Result<(), String> {
    mount_inner(bones, duty, None)
}

fn mount_inner(bones: &Bones, duty: Arc<SeatsDuty>, mass_crash_window_override: Option<f64>) -> Result<(), String> {
    let mut settings = Settings::read(bones);
    if let Some(w) = mass_crash_window_override {
        settings.mass_crash_window_s = w;
    }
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
        body: Box::new(Tick { watches: duty.watches(), duty, state, settings, next_live: None, ready_at: None, crash: None, crash_ready: None, crash_acted: None, mass_crash_window_override, alone: BTreeMap::new() }),
    })
}

/// THE CARRY BOUND: the writer stops carrying a member once its last_live is past `seats.live_set_carry_s`, whose shipped default is one day.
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
                assert!(unproven <= 4, "{unproven} seats awaiting proof: {:?}", self.starts);
                Ok("start accepted".into())
            }
            fn prove_live(&mut self, seat: &str) -> Result<(), String> {
                if self.proven.contains(seat) { Ok(()) } else { Err("process not present yet".into()) }
            }
        }
        let root = std::env::temp_dir().join(format!("g5-boot-stagger-{}", std::process::id()));
        let records = root.join("fleetd-front/seats");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(root.join("settings.json"), json!({"seats.node_return_order":["fast-*"],"seats.node_return_check_s":30}).to_string()).unwrap();
        let members = ["a", "b", "c", "d", "fast-b", "fast-c", "fast-d", "fast-e", "fast-f", "fast-z-lead"].map(str::to_owned);
        for s in &members {
            let role = if s == "fast-z-lead" { "lead" } else { "worker" };
            std::fs::write(records.join(format!("{s}.json")), json!({"seat":s,"role":role}).to_string()).unwrap();
        }
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None);
        let mut harness = Harness::default();
        let mut cfg = PassConfig { btime: Some(50.0), now: 100.0, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let boot = "power-cut";
        boot_acts(&duty, boot, None, &cfg, &members, &mut harness).unwrap();
        assert_eq!(harness.starts, ["fast-z-lead", "fast-b", "fast-c", "fast-d"]);
        // A second caller with no candidate list still sees the first caller's persisted work and proof slots.
        cfg.now += 1.0;
        boot_acts(&duty, boot, None, &cfg, &[], &mut harness).unwrap();
        assert_eq!(harness.starts.len(), 4);
        harness.proven.insert("fast-z-lead".into());
        boot_acts(&duty, boot, None, &cfg, &[], &mut harness).unwrap();
        assert_eq!(harness.starts, ["fast-z-lead", "fast-b", "fast-c", "fast-d", "fast-e"]);
        harness.proven.insert("fast-b".into());
        boot_acts(&duty, boot, None, &cfg, &[], &mut harness).unwrap();
        harness.proven.insert("fast-c".into());
        harness.proven.insert("fast-d".into());
        boot_acts(&duty, boot, None, &cfg, &[], &mut harness).unwrap();
        assert_eq!(harness.starts, ["fast-z-lead", "fast-b", "fast-c", "fast-d", "fast-e", "fast-f"], "the longtail waits for the earlier tier even with a free slot");
        for _ in 0..3 {
            harness.proven.extend(harness.starts.iter().cloned());
            boot_acts(&duty, boot, None, &cfg, &[], &mut harness).unwrap();
        }
        assert_eq!(harness.starts, ["fast-z-lead", "fast-b", "fast-c", "fast-d", "fast-e", "fast-f", "a", "b", "c", "d"]);
        let done = read_record(&root).unwrap();
        assert_eq!(done["boot_id"], boot);
        assert_eq!(done["boot"].as_array().unwrap().len(), members.len());
        assert!(done["boot"].as_array().unwrap().iter().all(|row| row["action"] == "resumed"));
        assert_eq!(done["booted"]["boot_id"], boot);
        let read = done["booted"]["settings"].as_object().unwrap();
        for key in ["seats.seat_wake", BOOT_MODE] {
            assert!(read.get(key).and_then(Value::as_str).is_some_and(|d| d.len() == 16), "the pass read {key}: {read:?}");
        }
        boot_acts(&duty, boot, None, &cfg, &members, &mut harness).unwrap();
        assert_eq!(harness.starts.len(), 10, "no second sweep of the same boot");
        std::fs::remove_dir_all(&root).unwrap();
    }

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
        std::fs::write(root.join("settings.json"), json!({"seats.seat_wake":true,"seats.boot_resume_mode":"auto","seats.node_return_check_s":30}).to_string()).unwrap();
        for (s, role) in [("proj-lead", "lead"), ("proj-worker", "worker")] {
            std::fs::write(records.join(format!("{s}.json")), json!({"seat":s,"role":role,"project":"fleet-main"}).to_string()).unwrap();
        }
        let told = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let sink = Arc::clone(&told);
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None)
            .with_room_post(Arc::new(move |room: &str, text: &str, key: &str| { sink.lock().unwrap().push((room.into(), text.into(), key.into())); Ok(()) }));
        let members = ["proj-lead", "proj-worker"].map(str::to_owned);
        let mut cfg = PassConfig { btime: Some(50.0), now: 100.0, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let mut slow = Slow { proven: BTreeSet::new(), starts: 0 };
        // A second look inside the proof window: still coming up, so nothing is said.
        boot_acts(&duty, "boot-one", None, &cfg, &members, &mut slow).unwrap();
        cfg.now += 1.0;
        boot_acts(&duty, "boot-one", None, &cfg, &[], &mut slow).unwrap();
        assert!(told.lock().unwrap().is_empty(), "a fresh Unproven is not a failure: {:?}", told.lock().unwrap());
        // Past the proof window with no live process: the wait has ended, so the lead is said once.
        cfg.now += 200.0;
        boot_acts(&duty, "boot-one", None, &cfg, &[], &mut slow).unwrap();
        let rows = told.lock().unwrap().clone();
        assert_eq!(rows.len(), 1, "one row for the lead whose proof ran out: {rows:?}");
        assert_eq!(rows[0].0, "fleet-main", "the row goes to the project's room, not a seat's inbox");
        assert!(rows[0].1.contains("the lead of this project") && rows[0].2 == "boot/lead-failed/boot-one/proj-lead", "{rows:?}");
        // The next boot says it again only if it happens again: a lead that proves there is not announced.
        slow.proven.insert("proj-lead".into());
        boot_acts(&duty, "boot-two", None, &cfg, &members, &mut slow).unwrap();
        assert_eq!(told.lock().unwrap().len(), 1, "a lead that comes up on the next boot is not announced: {:?}", told.lock().unwrap());
        assert!(told.lock().unwrap().iter().all(|(to, _, _)| to == "fleet-main"), "a worker is never escalated");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_failed_start_is_retried_within_its_tries_before_anything_is_said() {
        struct Flaky { fails_left: usize, starts: usize, up: bool, failure: &'static str }
        impl PassHooks for Flaky {
            fn rebind(&mut self, _: &str) {}
            fn eval_seat(&mut self, _: &str) -> SeatEval {
                SeatEval { has_record: true, record_error: None, state: crate::state::CRASHED.into(), state_reason: "fixture power cut".into(), resume_refusal: None, drain_rest: None }
            }
            fn start_seat(&mut self, _: &str) -> Result<String, String> {
                self.starts += 1;
                if self.fails_left > 0 { self.fails_left -= 1; Err(self.failure.into()) } else { self.up = true; Ok("start accepted".into()) }
            }
            fn prove_live(&mut self, _: &str) -> Result<(), String> { if self.up { Ok(()) } else { Err("no live process".into()) } }
        }
        let root = std::env::temp_dir().join(format!("g5-boot-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let records = root.join("fleetd-front/seats");
        std::fs::create_dir_all(&records).unwrap();
        std::fs::write(root.join("settings.json"), json!({"seats.seat_wake":true,"seats.boot_resume_mode":"auto","seats.node_return_check_s":30}).to_string()).unwrap();
        std::fs::write(records.join("proj-lead.json"), json!({"seat":"proj-lead","role":"lead","project":"fleet-main"}).to_string()).unwrap();
        let told = Arc::new(Mutex::new(0usize));
        let sink = Arc::clone(&told);
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None)
            .with_room_post(Arc::new(move |_: &str, _: &str, _: &str| { *sink.lock().unwrap() += 1; Ok(()) }));
        let mut cfg = PassConfig { btime: Some(50.0), now: 100.0, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let mut flaky = Flaky { fails_left: 1, starts: 0, up: false, failure: "its pane is still ending" };
        boot_acts(&duty, "boot-one", None, &cfg, &["proj-lead".to_owned()], &mut flaky).unwrap();
        assert_eq!((flaky.starts, *told.lock().unwrap()), (1, 0), "a passable failure is not announced");
        cfg.now += 1.0;
        let step = boot_acts(&duty, "boot-one", None, &cfg, &[], &mut flaky).unwrap();
        assert_eq!((flaky.starts, flaky.up), (2, true), "the next look starts it again: {:?}", step.rows);
        assert_eq!(*told.lock().unwrap(), 0, "it started on the second look");
        let placement = "fleet seat resume: REFUSED - the pane host cannot place the pane (refused [runtime_unavailable]: orca worktree show: no runtime); no session was started";
        let mut waiting = Flaky { fails_left: 3, starts: 0, up: false, failure: placement };
        for n in 1..=4 {
            cfg.now += 30.0;
            for _ in 0..2 {
                boot_acts(&duty, "no-pane", None, &cfg, &["proj-lead".to_owned()], &mut waiting).unwrap();
            }
            assert_eq!(waiting.starts, n, "only once per look");
            assert_eq!(crate::wake::boot::attempt_count(&read_record(&root).unwrap(), "no-pane", "proj-lead"), Some(usize::from(n == 4)));
        }
        assert!(waiting.up);
        assert_eq!(*told.lock().unwrap(), 0);
        // A lost reply after placement is NOT proof nothing started. Two tries, one row, no further starts.
        let mut flaky = Flaky { fails_left: 9, starts: 0, up: false, failure: "fleet seat resume: host start failed: refused [runtime_unavailable]: runtime closed before replying" };
        for _ in 0..4 {
            cfg.now += 1.0;
            boot_acts(&duty, "boot-two", None, &cfg, &["proj-lead".to_owned()], &mut flaky).unwrap();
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
        std::fs::write(root.join("settings.json"), json!({"seats.seat_wake":true,"seats.boot_resume_mode":"auto"}).to_string()).unwrap();
        std::fs::write(records.join("proj-lead.json"), json!({"seat":"proj-lead","role":"lead","project":"fleet-main"}).to_string()).unwrap();
        let told = Arc::new(Mutex::new(0usize));
        let sink = Arc::clone(&told);
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None)
            .with_room_post(Arc::new(move |_: &str, _: &str, _: &str| { *sink.lock().unwrap() += 1; Ok(()) }));
        let mut cfg = PassConfig { btime: Some(50.0), now: 100.0, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        let mut up = ComesUp { proven: false };
        boot_acts(&duty, "boot-one", None, &cfg, &["proj-lead".to_owned()], &mut up).unwrap();
        up.proven = true;
        cfg.now += 1.0;
        boot_acts(&duty, "boot-one", None, &cfg, &[], &mut up).unwrap();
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
        std::fs::write(root.join("settings.json"), json!({"seats.node_return_check_s":30}).to_string()).unwrap();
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
            ..BootProgress::default()
        }.save(&root, None, None, &[]).unwrap();
        let mut record = (*read_record(&root).unwrap()).clone();
        record.insert("tries".into(), json!({"boot": boot, "seats": {
            "lost": [{"at": stamp(80.0), "by": BOOT_BY}],
            "made": [{"at": stamp(100.0), "by": BOOT_BY}],
            "ambiguous": [{"at": stamp(100.0), "by": BOOT_BY}]
        }}));
        crate::wake::write_atomic_json(&state_dir(&root).join(RECORD), &Value::Object(record)).unwrap();
        let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None);
        let mut harness = Harness::default();
        let mut cfg = PassConfig { btime: Some(50.0), now: 110.0, resume_tries_per_boot: 2, reattach_orphans: false, held: false, has_drain_manifest: false };
        boot_acts(&duty, boot, None, &cfg, &[], &mut harness).unwrap();
        assert!(harness.0.is_empty(), "started inside its proof window: {:?}", harness.0);
        cfg.now = 281.0;
        boot_acts(&duty, boot, None, &cfg, &[], &mut harness).unwrap();
        assert_eq!(harness.0, ["lost"], "only the start nobody recorded is made again");
        for _ in 0..4 {
            cfg.now += 181.0;
            boot_acts(&duty, boot, None, &cfg, &[], &mut harness).unwrap();
        }
        assert_eq!(harness.0, ["lost"], "neither a recorded outcome nor a counted attempt is repeated");
        let saved = read_record(&root).unwrap();
        assert!(saved["done_at"].is_string(), "the boot still finishes");
        assert!(saved["boot"].as_array().unwrap().iter().any(|row| row["seat"] == "ambiguous"
            && row["action"] == "unproven" && row["why"].as_str().unwrap_or_default().contains("not repeated automatically")));
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A plan saved for one reboot is spent by that boot's finished return, also when a hold or the manual mode started
    /// nothing: left unused, it would order a later reboot nobody meant it for.
    #[test]
    fn a_boot_that_starts_nothing_still_spends_the_plan_saved_before_it() {
        struct Down;
        impl PassHooks for Down {
            fn rebind(&mut self, _: &str) {}
            fn eval_seat(&mut self, _: &str) -> SeatEval {
                SeatEval { has_record: true, record_error: None, state: crate::state::CRASHED.into(), state_reason: "fixture power cut".into(), resume_refusal: None, drain_rest: None }
            }
            fn start_seat(&mut self, seat: &str) -> Result<String, String> { panic!("{seat} was started") }
            fn prove_live(&mut self, _: &str) -> Result<(), String> { Err("no process".into()) }
        }
        for (case, held, settings, others) in [
            ("held", true, json!({}), "resume"),
            ("manual", false, json!({"seats.seat_wake": false}), "resume"),
            ("all-down", false, json!({}), "down"),
        ] {
            let root = std::env::temp_dir().join(format!("g5-plan-spent-{case}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("fleetd-front/seats")).unwrap();
            std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
            std::fs::write(root.join("fleetd-front/seats/a.json"), json!({"seat":"a","role":"worker"}).to_string()).unwrap();
            let plan = root.join(crate::wake::rebootplan::PLAN_NAME);
            std::fs::write(&plan, json!({"v":1,"preset":"as-is","others":others,"seats":{},"saved_at":10.0,"used_at":null,"used_epoch":null,"used_boot":null}).to_string()).unwrap();
            let duty = SeatsDuty::new(&root, &root.join("fleetd-front"), None);
            let cfg = PassConfig { btime: Some(50.0), now: 100.0, resume_tries_per_boot: 2, reattach_orphans: false, held, has_drain_manifest: false };
            boot_acts(&duty, "boot-one", None, &cfg, &["a".to_owned()], &mut Down).unwrap();
            let read: Value = serde_json::from_str(&std::fs::read_to_string(&plan).unwrap()).unwrap();
            assert_eq!(read["used_boot"], "boot-one", "{case}: the finished boot return left the plan armed for a later reboot");
            let next = crate::wake::boot::resolve_undrained_plan(&root, "boot-two", Some(500.0), 600.0).unwrap();
            assert!(next.is_none(), "{case}: the next reboot obeyed the old plan");
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn the_writer_drops_a_member_carried_past_one_day_and_keeps_a_fresh_one() {
        let root = std::env::temp_dir().join(format!("g5-carry-bound-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state").join(LIVE_DIR)).unwrap();
        let now = 2_000_000_000.0;
        std::fs::write(root.join(".state").join(LIVE_DIR).join("boot-a.json"), json!({"seats": {
            "stale": {"session": null, "via": "carried", "last_live": stamp(now - 2.0 * 86_400.0)},
            "fresh": {"session": null, "via": "live", "last_live": stamp(now - 3_600.0)},
        }}).to_string()).unwrap();
        let said = write_live_set(&root, "boot-b", None, &Live::new(), false, &BTreeSet::new(), now);
        let doc: Value = serde_json::from_slice(&std::fs::read(root.join(".state").join(LIVE_DIR).join("boot-b.json")).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let kept: Vec<&String> = doc["seats"].as_object().unwrap().keys().collect();
        assert_eq!(kept, vec!["fresh"], "{said}: {doc}");
        assert_eq!(doc["seats"]["fresh"]["via"], "carried", "{doc}");
    }

    #[test]
    fn a_member_this_boot_dropped_is_not_carried_again_from_the_earlier_boots_set() {
        let root = std::env::temp_dir().join(format!("g5-carry-seed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state").join(LIVE_DIR)).unwrap();
        let now = 2_000_000_000.0;
        let earlier = stamp(now - 6.0 * 3_600.0);
        std::fs::write(root.join(".state").join(LIVE_DIR).join("boot-a.json"), json!({"seats": {
            "stopped": {"session": "s-1", "via": "live", "last_live": earlier},
            "away": {"session": null, "via": "live", "last_live": earlier},
        }}).to_string()).unwrap();
        let read = |root: &Path| -> Value { serde_json::from_slice(&std::fs::read(root.join(".state").join(LIVE_DIR).join("boot-b.json")).unwrap()).unwrap() };
        let live: Live = [("stopped".to_owned(), vec![Some("s-2".to_owned())])].into_iter().collect();
        let first = write_live_set(&root, "boot-b", None, &live, true, &BTreeSet::new(), now);
        let seeded = read(&root);
        assert_eq!(seeded["seats"]["stopped"]["via"], "live", "{first}: {seeded}");
        assert_eq!(seeded["seats"]["away"]["via"], "carried", "the seed carries the earlier boot's member: {seeded}");
        // Stopped this boot: a complete census finds it dead, so it is dropped.
        let dropped = write_live_set(&root, "boot-b", None, &Live::new(), true, &BTreeSet::new(), now + 300.0);
        let after_drop = read(&root);
        assert!(after_drop["seats"].get("stopped").is_none(), "{dropped}: {after_drop}");
        // The next write must not carry it again from boot-a's set with boot-a's stamp.
        let again = write_live_set(&root, "boot-b", None, &Live::new(), true, &BTreeSet::new(), now + 600.0);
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
        assert!(why.starts_with(&format!("carried forward, last live {week}, more than 86400 s ago")), "{why}");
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
        struct FenceBody(std::sync::mpsc::Sender<()>);
        impl fleetd_bones::clock::Body for FenceBody {
            fn run(&mut self, _ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
                let _ = self.0.send(());
                fleetd_bones::clock::Outcome::Unchanged
            }
        }
        let (ftx, frx) = std::sync::mpsc::channel();
        bones.project("waketick-mass-crash-fence", DUTY, fleetd_bones::clock::Mount {
            inputs: Vec::new(), due_in: None, at_start: false,
            doc: "test synchronization fence".into(), body: Box::new(FenceBody(ftx)),
        }).unwrap();
        let wait_runs = |n: u64| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while bones.job(TICK).is_none_or(|j| j.runs < n) {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                if left.is_zero() { break; }
                let _ = bones.ask(TICK);
                let _ = bones.ask("q:waketick-mass-crash-fence");
                let _ = frx.recv_timeout(left);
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
    fn a_raised_crash_runs_the_pass_once_a_window_and_settles_first() {
        let on = json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 0});
        let said = said_after(on.clone(), 1);
        assert!(said.contains("mass crash 2 seat(s) crashed together; the pass resumed 0"), "{said}");
        let said = said_after(on, 2);
        assert!(said.contains("held: the mass-crash pass ran at"), "a second crash inside the window is held for its end: {said}");
        let said = said_after(json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 600}), 1);
        assert!(said.contains("the pass runs in 600s"), "settles first: {said}");
    }
}

/// NEON HOLD 13-12 #4: a second crash wave heard after the pass ran, inside `MASS_CRASH_WINDOW_S`, is held and run
/// once the window ends, never discarded (it read "none resumed: the mass-crash pass ran at ..." and nothing came back).
#[cfg(test)]
mod mass_crash_second_wave_tests {
    use super::*;

    #[test]
    fn the_waker_switched_on_after_the_start_looks() {
        let root = std::env::temp_dir().join(format!("waketick-live-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        let write = |on: bool| {
            std::fs::write(root.join("settings.json.new"), json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": on}).to_string()).unwrap();
            std::fs::rename(root.join("settings.json.new"), root.join("settings.json")).unwrap();
        };
        write(false);
        let duty = Arc::new(SeatsDuty::new(&root, &root, None).with_runtime(root.join("proc"), Arc::new(|_| crate::census::Census::default()), Arc::new(|| Ok(Vec::new()))));
        let bones = Bones::start(&root).unwrap();
        mount(&bones, duty).unwrap();
        write(true);
        let words: Vec<String> = ["q", PROJECTION].iter().map(|w| (*w).to_string()).collect();
        let mut said = String::new();
        for _ in 0..600 {
            said = bones.cli(&words).lines.join("\n");
            if said.contains("  boot ") { break; }
            std::thread::park_timeout(std::time::Duration::from_millis(25));
        }
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(said.contains("  boot "), "the waker never looked: {said}");
    }

    #[test]
    fn a_second_wave_inside_the_window_is_run_after_it_never_discarded() {
        let root = std::env::temp_dir().join(format!("g5-mass-crash-wave-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".state")).unwrap();
        std::fs::write(root.join("settings.json"), json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 0}).to_string()).unwrap();
        let duty = Arc::new(SeatsDuty::new(&root, &root, None).with_runtime(root.join("proc"), Arc::new(|_| crate::census::Census::default()), Arc::new(|| Ok(Vec::new()))));
        let bones = Bones::start(&root).unwrap();
        mount_inner(&bones, Arc::clone(&duty), Some(3.0)).unwrap();
        struct FenceBody(std::sync::mpsc::Sender<()>);
        impl fleetd_bones::clock::Body for FenceBody {
            fn run(&mut self, _ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
                let _ = self.0.send(());
                fleetd_bones::clock::Outcome::Unchanged
            }
        }
        let (ftx, frx) = std::sync::mpsc::channel();
        bones.project("waketick-wave-fence", DUTY, fleetd_bones::clock::Mount {
            inputs: Vec::new(), due_in: None, at_start: false,
            doc: "test synchronization fence".into(), body: Box::new(FenceBody(ftx)),
        }).unwrap();
        let words: Vec<String> = ["q", PROJECTION].iter().map(|w| (*w).to_string()).collect();
        let wait_for = |want: &str, nudge: bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                let said = bones.cli(&words).lines.join("\n");
                if said.contains(want) || std::time::Instant::now() > deadline { return said; }
                if nudge {
                    let _ = bones.ask(TICK);
                    let _ = bones.ask("q:waketick-wave-fence");
                    let _ = frx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
                } else {
                    std::thread::park_timeout(std::time::Duration::from_millis(25));
                }
            }
        };
        duty.raise_mass_crash(1.0, vec!["ghost-a".into(), "ghost-b".into()]);
        let first = wait_for("2 seat(s) crashed together; the pass resumed", true);
        duty.raise_mass_crash(2.0, vec!["ghost-c".into()]);
        let held = wait_for("1 seat(s) crashed together", true);
        let second = wait_for("1 seat(s) crashed together; the pass resumed", false);
        bones.stop();
        let _ = std::fs::remove_dir_all(&root);
        assert!(first.contains("2 seat(s) crashed together; the pass resumed 0"), "the first wave runs: {first}");
        assert!(!held.contains("none resumed"), "the second wave inside the window is not discarded: {held}");
        assert!(second.contains("1 seat(s) crashed together; the pass resumed 0"), "the second wave runs once the window ends: {second}");
    }

    #[test]
    fn a_crash_raised_just_before_a_live_set_look_is_held_on_that_same_look() {
        let boot = crate::waketick::host_boot_id().unwrap();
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
                std::thread::park_timeout(std::time::Duration::from_millis(10));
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
        struct FenceBody(std::sync::mpsc::Sender<()>);
        impl fleetd_bones::clock::Body for FenceBody {
            fn run(&mut self, _ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
                let _ = self.0.send(());
                fleetd_bones::clock::Outcome::Unchanged
            }
        }
        let (ftx, frx) = std::sync::mpsc::channel();
        bones.project("waketick-host-gate-fence", DUTY, fleetd_bones::clock::Mount {
            inputs: Vec::new(), due_in: None, at_start: false,
            doc: "test synchronization fence".into(), body: Box::new(FenceBody(ftx)),
        }).unwrap();
        let words: Vec<String> = ["q", PROJECTION].iter().map(|w| (*w).to_string()).collect();
        let wait_for = |want: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                let said = bones.cli(&words).lines.join("\n");
                if said.contains(want) || std::time::Instant::now() > deadline { return said; }
                let _ = bones.ask(TICK);
                let _ = bones.ask("q:waketick-host-gate-fence");
                let _ = frx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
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
        struct FenceBody(std::sync::mpsc::Sender<()>);
        impl fleetd_bones::clock::Body for FenceBody {
            fn run(&mut self, _ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
                let _ = self.0.send(());
                fleetd_bones::clock::Outcome::Unchanged
            }
        }
        let (ftx, frx) = std::sync::mpsc::channel();
        bones.project("waketick-w2-fence", DUTY, fleetd_bones::clock::Mount {
            inputs: Vec::new(), due_in: None, at_start: false,
            doc: "test synchronization fence".into(), body: Box::new(FenceBody(ftx)),
        }).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while bones.job(TICK).is_none_or(|j| j.runs < 1) {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "seat-wake tick never ran");
            bones.ask("q:waketick-w2-fence").unwrap();
            frx.recv_timeout(left).expect("seat-wake fence timed out");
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

#[cfg(all(test, target_os = "linux"))]
mod boot_id_tests {
    use crate::bootproof::Booted;
    use crate::gather::Boot;

    /// What the reboot receipt and the seats' walk read under a planted proc folder whose process 1 began `start_s` after
    /// the machine did.
    fn ids(name: &str, start_s: u64) -> (String, Option<String>, u64) {
        let root = std::env::temp_dir().join(format!("g5-boot-id-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let proc = root.join("proc");
        std::fs::create_dir_all(proc.join("sys/kernel/random")).unwrap();
        std::fs::create_dir_all(proc.join("1")).unwrap();
        std::fs::write(proc.join("sys/kernel/random/boot_id"), "boot-1\n").unwrap();
        let ticks = start_s * fleetd_infra::proc::clock_ticks().unwrap();
        std::fs::write(proc.join("1/stat"), format!("1 (init) S 0 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {ticks} 0 0\n")).unwrap();
        std::fs::write(proc.join("stat"), "cpu 0 0 0\nbtime 1000\n").unwrap();
        let boot = Boot::read(&proc);
        assert_eq!(boot.epoch, Ok(1000.0 + start_s as f64), "its clock time is the same start's");
        let ids = (Booted::here(&root, &proc, None).boot_id, boot.id, ticks);
        let _ = std::fs::remove_dir_all(&root);
        ids
    }

    #[test]
    fn a_container_started_again_reads_as_a_new_boot() {
        let (receipt, walk, ticks) = ids("container", 90_000);
        assert_eq!(receipt, format!("boot-1-{ticks}"));
        assert_eq!(walk, Some(receipt.clone()));
        assert_ne!(ids("container-again", 90_600).0, receipt);
    }

    #[test]
    fn a_machine_keeps_the_kernels_boot_id_byte_for_byte() {
        let (receipt, walk, _) = ids("machine", 0);
        assert_eq!((receipt.as_str(), walk.as_deref()), ("boot-1", Some("boot-1")));
    }
}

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
               watches: crate::panewake_watches::WatchQueue::new(), next_live: None, ready_at: None, crash: None, crash_ready: None, crash_acted: None, mass_crash_window_override: None, alone: BTreeMap::new() }
    }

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

    #[test]
    fn proxy_wait_s_bounds_dead_port() {
        let root = estate("s-proxy-wait", r#"{}"#);
        let s = Settings::read(&Bones::start(&root).unwrap());
        let _ = std::fs::remove_dir_all(&root);
        assert!((s.proxy_wait_s - PROXY_WAIT_S).abs() < 1e-9);
        // Port 1 is privileged: nothing listens there and no test can take it, as one could a freed port.
        assert!(!wait_for_proxy_port(1, 0.05));
        // Live listener answers immediately.
        let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open_port = live.local_addr().unwrap().port();
        assert!(wait_for_proxy_port(open_port, 0.05));
    }

    /// THE PASS: with the gate on, one look walks a proxied seat and says how many it followed.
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
            struct FenceBody(std::sync::mpsc::Sender<()>);
            impl fleetd_bones::clock::Body for FenceBody {
                fn run(&mut self, _ctx: &mut fleetd_bones::clock::Ctx) -> fleetd_bones::clock::Outcome {
                    let _ = self.0.send(());
                    fleetd_bones::clock::Outcome::Unchanged
                }
            }
            let (ftx, frx) = std::sync::mpsc::channel();
            bones.project("waketick-proxy-follow-fence", DUTY, fleetd_bones::clock::Mount {
                inputs: Vec::new(), due_in: None, at_start: false,
                doc: "test synchronization fence".into(), body: Box::new(FenceBody(ftx)),
            }).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while bones.job(TICK).is_none_or(|j| j.runs < 1) {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                assert!(!left.is_zero(), "seat-wake tick never ran");
                bones.ask("q:waketick-proxy-follow-fence").unwrap();
                frx.recv_timeout(left).expect("seat-wake fence timed out");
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

    /// danger: stuck: follow_proxies calls duty.verdicts on all 190 seats (native, archived, external) before filtering to claude-proxy, burning ~820ms/call and ~20 MB/call on every 30s seat-wake tick
    #[test]
    fn follow_proxies_skips_verdicts_for_native_archived_and_external_proxy_seats() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let root = estate("s-arch-proxy", &json!({"proxy.rerender_follow": true}).to_string());
        crate::record::archive_mark(&root, "s-arch-proxy", "retired", "test", "owner", 1_700_000_000.0).unwrap();
        write_record(&root, "s-native", "claude-native");
        let reg = crate::record::Register::new(root.join("seats"), root.join("seats")).with_global_dir(root.clone());
        let mut ext = serde_json::Map::new();
        ext.insert("v".into(), json!(2));
        ext.insert("seat".into(), json!("s-ext-proxy"));
        ext.insert("harness".into(), json!("claude-proxy"));
        ext.insert("proxy_external".into(), json!(true));
        ext.insert("directory".into(), json!(root.join("seats/s-ext-proxy").to_string_lossy()));
        crate::record::put_map(&reg, "s-ext-proxy", &mut ext).unwrap();

        let walks = Arc::new(AtomicUsize::new(0));
        let wc = Arc::clone(&walks);
        let duty = Arc::new(SeatsDuty::new(&root, &root, None).with_runtime(
            root.join("proc"),
            Arc::new(move |_| {
                wc.fetch_add(1, Ordering::SeqCst);
                crate::census::Census::default()
            }),
            Arc::new(|| Ok(Vec::new())),
        ));
        let t = Tick {
            duty: Arc::clone(&duty),
            state: Arc::new(Mutex::new(State::default())),
            settings: Settings::read(&Bones::start(&root).unwrap()),
            watches: crate::panewake_watches::WatchQueue::new(),
            next_live: None, ready_at: None, crash: None, crash_ready: None, crash_acted: None,
            mass_crash_window_override: None, alone: BTreeMap::new(),
        };
        let said = t.follow_proxies(1_700_000_100.0);
        assert!(said.starts_with("followed 2 proxied seat(s)"), "archived + external proxy seats still followed: {said:?}");
        assert_eq!(walks.load(Ordering::SeqCst), 0, "native/archived/external seats must not trigger verdicts census walk");

        // Adding one active non-archived non-external proxy seat runs verdicts once and sees GONE -> skip.
        write_record(&root, "s-live-proxy", "claude-proxy");
        let said2 = t.follow_proxies(1_700_000_130.0);
        assert!(said2.starts_with("followed 3 proxied seat(s)"), "all 3 proxy seats followed: {said2:?}");
        assert_eq!(walks.load(Ordering::SeqCst), 1, "active proxy seat must consult verdicts once");
        let _ = std::fs::remove_dir_all(&root);
    }
}

// FLEET_TEST_QUIET = this estate's looks run on the seat waker's own clock: a look's gate is due only a `seats.live_set_every_s` after the start, so a second look is waited for on that clock, never slept for.
#[cfg(test)]
mod start_reads_no_live_set_tests {
    use super::*;

    /// A pid above any kernel's `pid_max` (Linux default 4194304, so no pid can reach it on a stock box), and
    /// parseable as an `i32` by the product's own intent reader (`wake.rs:2833` filters `pid <= i32::MAX`), so
    /// `/proc` never holds it and `check_writer` reads the intent's writer proven gone.
    const GONE_PID: i64 = 2_147_480_000;
    /// The estate's state root, apart from its global dir: the duty reads seat records and relaunch intents from
    /// `<state_root>/seats` (`duty/relaunch.rs`), while the live set is written under the global dir's `.state`.
    const STATE: &str = "state";
    /// The look is the tick's own arm; the live-set gate is what the teeth hold.
    const LOOK_S: f64 = 0.05;
    /// The shortest live-set period the catalog allows (`seats.live_set_every_s`, min 30): a later look is due on the
    /// waker's clock within that, so waiting for it costs one period, not a sleep.
    const EVERY: i64 = 30;
    /// The boot pass waits this long for the pane host to restore its own panes (`fleet_wake.boot_settle_s`, shipped
    /// default 90). A look before it has answered runs the live-set pass; after it, the once-a-boot pass holds the
    /// estate. The teeth hold the gate, so they look inside the settle, where the live-set pass runs.
    const SETTLE_S: f64 = 3600.0;

    /// What the waker's own projection says of its last look: the projection is the tick's own reading of what it did.
    fn projection(e: &Estate) -> String {
        let words: Vec<String> = ["q".to_owned(), PROJECTION.to_owned()].to_vec();
        e.bones.cli(&words).lines.join("; ")
    }

    /// The estate: a fleet root with a seat, the settings the teeth hold, and the seat waker's look mounted on it.
    fn estate(settings: Value) -> (std::path::PathBuf, Bones) {
        let root = std::env::temp_dir().join(format!("g5-live-gate-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(STATE).join("seats")).unwrap();
        std::fs::create_dir_all(root.join("proc")).unwrap();
        std::fs::write(root.join("settings.json"), settings.to_string()).unwrap();
        let bones = Bones::start(&root).unwrap();
        (root, bones)
    }

    struct Estate {
        root: std::path::PathBuf,
        /// Every census a start walks, in order. A walk that reads no file writes here, so a test counts the walks it
        /// never asked for.
        walks: Arc<Mutex<Vec<crate::census::Census>>>,
        /// The seat waker's own clock, held so a test runs the looks itself.
        bones: Bones,
    }

    impl Estate {
        fn new(settings: Value, census: crate::census::Census) -> Estate {
            let walks: Arc<Mutex<Vec<crate::census::Census>>> = Arc::new(Mutex::new(Vec::new()));
            let (root, bones) = estate(settings);
            // The duty's state root is the estate's state root: it reads seat records and relaunch intents from
            // `<state_root>/seats`, while the live set is written under the global dir's `.state`.
            let duty = Arc::new(SeatsDuty::new(&root, &root.join(STATE), None).with_runtime(
                root.join("proc"),
                Arc::new({
                    let walks = Arc::clone(&walks);
                    move |_| {
                        let found = census.clone();
                        walks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(found.clone());
                        found
                    }
                }),
                Arc::new(|| Ok(Vec::new())),
            ));
            mount(&bones, Arc::clone(&duty)).unwrap();
            crate::testwait::until("the seat waker's look", || bones.job(TICK).is_some_and(|j| j.runs >= 1));
            Estate { root, walks, bones }
        }
        /// Look on the waker's own clock until the live-set gate is DUE and the walk has happened: the walk is the
        /// event, never a time guessed. A look whose gate is not yet due walks nothing, so waiting for one look alone
        /// is waiting for the wrong event. The walk is still the MIDDLE of its look, which files the live set after
        /// it, so one more look must END before what that look wrote is read.
        fn settle_walked(&mut self) -> Vec<crate::census::Census> {
            crate::testwait::until("the seat waker's live-set walk", || {
                let _ = self.bones.ask(TICK);
                (!self.walked().is_empty()).then_some(())
            });
            let walks = self.walked();
            self.settle_look();
            walks
        }
        /// Look once more on the waker's own clock: the LOOK is the event, for the tooth whose whole point is a look
        /// that walks nothing (the promised skip). Its gate is not yet due, so it walks nothing and must still run.
        fn settle_look(&mut self) {
            let runs = self.bones.job(TICK).map(|j| j.runs).unwrap_or(0);
            crate::testwait::until("the seat waker's next look", || {
                let _ = self.bones.ask(TICK);
                (self.bones.job(TICK).is_some_and(|j| j.runs > runs)).then_some(())
            });
        }
        /// What the live-set pass walked: every census a look took, in order.
        fn walked(&self) -> Vec<crate::census::Census> {
            self.walks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
        }
        /// The seats this boot's live set names: `live_of` files what the walk found, and `write_live_set` writes it.
        fn live_names(&self) -> BTreeSet<String> {
            let boot = host_boot_id().unwrap_or_default();
            let path = state_dir(&self.root).join(LIVE_DIR).join(format!("{boot}.json"));
            std::fs::read_to_string(path).map(|t| serde_json::from_str::<Value>(&t).unwrap_or(Value::Null)).ok()
                .and_then(|doc| doc.get("seats").and_then(Value::as_object).cloned())
                .map(|seats| seats.keys().cloned().collect())
                .unwrap_or_default()
        }
        /// A relaunch intent left by a resident that stopped before it finished: `lost_relaunches` reads it and starts
        /// the seat once the census proves its process gone. Written through the ONE intent writer
        /// (`wake::relaunch::write_intent`), never `fs::write` on a path under the seats tree: the record_teeth
        /// tripwire scans every crate's `src/` for a hand-written seat-path write and it cannot tell a fixture from
        /// production, nor should it have to. Its random hex suffix is what `replay_lost` lists (it filters names
        /// ending in `PENDING`), so the fixture gains no shape it did not have.
        ///
        /// The resident is proven GONE through `check_writer`, the product's own reader of `/proc`: a pid above any
        /// kernel's `pid_max` (`GONE_PID`) has no stat, so the mark reads gone exactly as the hand-written
        /// `"born": 1` did. A fixture that cannot prove its writer gone is skipped by `replay_lost` (wake.rs:2837),
        /// so the assertion fails loudly rather than silently passing on a seat the replay never looked at.
        fn pending_intent(&self, seat: &str, args: &[&str]) {
            let resident = crate::wake::relaunch::ResidentMark { pid: GONE_PID as i32, born: Some(1) };
            assert!(
                crate::wake::relaunch::check_writer(self.root.join("proc").as_path(), &resident)
                    == crate::wake::relaunch::WriterState::Gone,
                "the fixture's resident must read gone, or replay_lost skips the intent and the tooth proves nothing"
            );
            crate::wake::relaunch::write_intent(
                &self.root.join(STATE).join("seats"),
                seat,
                &args.iter().map(|&a| a.to_owned()).collect::<Vec<String>>(),
                "lead",
                false,
                &resident,
            )
            .unwrap_or_else(|why| panic!("the one intent writer refused the fixture: {why}"));
        }
        /// A seat record through the REGISTER, the sole writer of `<state>/seats/<seat>.json`: the lost seat's record is
        /// what `replay_lost` reads to judge whether its process is gone before it starts it again.
        fn put_seat(&self, seat: &str) {
            let reg = crate::record::Register::new(self.root.join(STATE).join("seats"), self.root.join("launch")).with_global_dir(self.root.to_path_buf());
            let mut rec = serde_json::Map::new();
            rec.insert("v".into(), json!(2));
            rec.insert("seat".into(), json!(seat));
            rec.insert("harness".into(), json!("claude-native"));
            crate::record::put_map(&reg, seat, &mut rec).unwrap();
        }
        fn relaunch_log(&self, seat: &str) -> String {
            std::fs::read_to_string(self.root.join(STATE).join("seats").join(format!("{seat}.relaunch.log"))).unwrap_or_default()
        }
        fn pending_names(&self) -> Vec<String> {
            std::fs::read_dir(self.root.join(STATE).join("seats")).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(crate::wake::relaunch::PENDING)).collect()).unwrap_or_default()
        }
    }

    impl Drop for Estate {
        fn drop(&mut self) {
            self.bones.stop();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// One main of `seat`, as the census files a process the walk found: `live_of` keeps a non-child row whose pid is in
    /// `by_seat`, and `process_gone` calls a seat with a non-empty `by_seat` Live.
    fn census_with(seat: &str, pid: i32) -> crate::census::Census {
        let mut census = crate::census::Census::default();
        census.rows.push(crate::census::Row {
            pid, ppid: 1, starttime: 777, comm: "claude".into(), kind: crate::census::Kind::Anthropic, cli: "claude",
            seat: Some(seat.to_owned()), home: None, session: None, session_via: None, attribution: "env",
            family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: None, leader: None,
            parent_pid: None, headless: false, child: false,
        });
        census.by_seat.insert(seat.to_owned(), vec![pid]);
        census
    }

    #[test]
    fn a_start_walks_nothing_for_the_live_set_and_a_later_look_walks_it() {
        let census = census_with("s1", 4242);
        let mut estate = Estate::new(json!({"seats.seat_wake": true, "bones.seat_wake.look_s": LOOK_S, "seats.live_set_every_s": EVERY, "fleet_wake.boot_settle_s": SETTLE_S, "seats.pane_host": "none"}), census);
        let first = estate.walked();
        assert!(first.is_empty(), "a start walks the processes for the live set although it promised to read nothing for it: walked {} census; projection {:?}", first.len(), projection(&estate));
        // THE LATER LOOK, ON THE WAKER'S OWN CLOCK: the gate is then due, the walk happens, and the live set names the
        // seat the walk found. Without this half a gate that never skips would pass the assertion above and cure nothing.
        let walks = estate.settle_walked();
        assert_eq!(walks.len(), 1, "a later look must walk the processes once: walked {}", walks.len());
        assert_eq!(estate.live_names().into_iter().collect::<Vec<_>>(), vec!["s1".to_owned()], "the live set must name the seat the walk found: projection {:?}", projection(&estate));
    }

    /// THE PROC READ the lost seat must survive is stated here, because the estate stubs none of it: `replay_lost`
    /// first asks `check_writer` of the INTENT's writer (`wake.rs:2837`, skipped unless the mark reads gone — proved
    /// in [`Estate::pending_intent`]) and then `process_gone` of the SEAT, which reaches /proc through
    /// `session_holders`. The census names s1 at a pid this test does NOT hold, so the census proves nothing about
    /// s2 and the verdict rests on /proc alone: that is the tooth.
    #[test]
    fn a_look_right_after_a_start_still_finds_a_seat_lost_while_fleetd_was_down() {
        // A census that names s1 at pid 4242, a pid on this box that holds something which is not s1: s2 is not in
        // the census at all, so the replay must still read s2 gone and start it.
        let mut estate = Estate::new(json!({"seats.seat_wake": true, "bones.seat_wake.look_s": LOOK_S, "seats.live_set_every_s": EVERY, "fleet_wake.boot_settle_s": SETTLE_S, "seats.pane_host": "none"}), census_with("s1", 4242));
        // The intent is written AFTER the look, so the look that finds it is the look whose gate is still due, and so
        // walks nothing: that is the promise, and the lost seat must be found all the same.
        estate.put_seat("s2");
        estate.pending_intent("s2", &["s2"]);
        let runs = estate.bones.job(TICK).map(|j| j.runs).unwrap_or(0);
        estate.settle_look();
        let said = estate.relaunch_log("s2");
        let projection = projection(&estate);
        assert!(said.contains("s2"), "a look right after a start must still find a seat lost while fleetd was down: projection {projection:?}");
        assert!(said.contains("relaunched now"), "the seat is gone, so the look starts it once: the seat's log said {said:?}");
        assert_eq!(estate.pending_names().len(), 0, "the intent is finished, so it is removed: {}", estate.pending_names().join("; "));
        assert!(estate.bones.job(TICK).map_or(0, |j| j.runs) > runs, "the look that found it ran: runs {} against {runs}", estate.bones.job(TICK).map_or(0, |j| j.runs));
    }

    // danger: stuck: seat-wake calls read_record three times every 30 s; uncached reads of a 40 KiB seat-wake.json inflate steady-state front read rates.
    #[cfg(target_os = "linux")]
    #[test]
    fn seat_wake_record_reads_zero_warm_bytes_and_invalidates_on_save() {
        let root = std::env::temp_dir().join(format!(
            "g5-seat-wake-rec-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(state_dir(&root)).unwrap();
        let boot = "boot-steady-72";
        let pad_rows: Vec<Value> = (0..180)
            .map(|i| json!({"seat": format!("seat-{i:03}"), "action": "skip", "why": "x".repeat(160)}))
            .collect();
        let rec_path = state_dir(&root).join(RECORD);
        std::fs::write(
            &rec_path,
            json!({
                "v": 1,
                "boot_id": boot,
                "done_at": "2026-12-16T00:43:56Z",
                "width_boot": boot,
                "width_at": "2026-12-16T00:54:02Z",
                "boot": pad_rows,
            })
            .to_string(),
        )
        .unwrap();
        let rec_len = std::fs::metadata(&rec_path).unwrap().len();
        assert!(rec_len > 35_000, "fixture too small: {rec_len}");

        let _clk = fleetd_infra::time::advance_test_clock(Duration::from_secs(3));
        let mut ready = None;
        mark_boot(&root, boot, None, None).unwrap();
        assert!(boot_due(&root, boot, None, 1_000.0, || Ok(()), &mut ready, 90.0).is_err());

        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..10 {
            mark_boot(&root, boot, None, None).unwrap();
            let err = boot_due(&root, boot, None, 1_000.0, || Ok(()), &mut ready, 90.0).unwrap_err();
            assert!(err.contains("ran this boot"), "{err}");
            let r = read_record(&root).unwrap();
            assert_eq!(r.get("width_boot").and_then(Value::as_str), Some(boot));
        }
        let warm_rchar = fleetd_infra::proc::thread_read_delta(mark).unwrap_or(0);
        assert!(
            warm_rchar < 4 * 1024,
            "10 steady-state ticks (30 read_record calls) over {rec_len}-byte seat-wake.json read {warm_rchar} B (must be < 4 KiB)"
        );

        // Saving new boot progress invalidates the cache immediately.
        let mut prog = BootProgress { boot: "boot-next-72".into(), ..BootProgress::default() };
        prog.save(&root, Some(2_000.0), None, &[]).unwrap();
        let after = read_record(&root).unwrap();
        assert_eq!(after.get("boot_id").and_then(Value::as_str), Some("boot-next-72"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
