use super::{now_ms, FabConfig, FabError, FabStore, JobEngine};
use crate::node_runner::DriveIo;
use crate::store::{BookingEndRecord, BookingState, JobRecord, JobState, StoreSnapshot};
use std::collections::{BTreeMap, BTreeSet};
use fleetd_infra::time::Zone;
use serde_json::{json, Value};
use std::path::Path;
use super::unplaced::provider;
use crate::placement_health::{BOOKED_BY_KEY, CI_BACKLOG_ASK_KEY, IDLE_WARNED_KEY, YIELDED_KEY};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex};
use std::time::Duration;

pub(crate) fn attempt_key(index: usize) -> String { format!("booking_notice:{index}") }

pub(super) fn planned(config: &FabConfig) -> bool {
    config.extra.get("node.book_end_notice_planned").and_then(Value::as_bool).unwrap_or_else(|| {
        ["node.book_end_notice_argv", "node.reboot_page_argv"].iter()
            .any(|k| config.extra.get(*k).and_then(Value::as_array).is_some_and(|a| !a.is_empty()))
    })
}

// Keep only current deadlines. A renewed window is a different key; neither a warning nor a
// maintenance expiry is a booking end. The latter keeps its existing durable retry record.
#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Expiry {
    node: String,
    holder: String,
    what: String,
    until: u64,
    expired: bool,
}

// Per daemon: None = delivered; Some = earliest retry. Drop entries on release or replacement.
pub(super) type Attempts = BTreeMap<Expiry, Option<u64>>;

struct Policy {
    warning: u64,
    dm: Vec<String>,
    page: Vec<String>,
    timeout: Duration,
    retry: u64,
    give_up: u64,
}

impl Policy {
    fn from_config(config: &FabConfig) -> Self {
        let argv = |key: &str| config.extra.get(key).and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
        let seconds = |key: &str, default| config.extra.get(key).and_then(Value::as_u64).unwrap_or(default);
        Self {
            warning: seconds("node.hold_expiry_warning_s", 300),
            dm: argv("node.book_end_notice_argv"), page: argv("node.reboot_page_argv"),
            timeout: Duration::from_secs(seconds("node.book_end_notice_timeout_s", 30).max(1)),
            retry: seconds("node.book_end_notice_retry_s", 300).max(1),
            give_up: seconds("node.book_end_notice_give_up_s", 3600),
        }
    }

    fn due(&self, snap: &StoreSnapshot, i: usize, now: u64) -> bool {
        snap.booking_ends[i].notice == "pending" && snap.extra.get(&attempt_key(i))
            .and_then(|a| a["notice_at"].as_u64()).is_none_or(|at| now.saturating_sub(at) >= self.retry)
    }

    fn expiries(&self, snap: &StoreSnapshot, now: u64) -> BTreeSet<Expiry> {
        let mut due = BTreeSet::new();
        if self.dm.is_empty() && self.page.is_empty() { return due; }
        let mut add = |node: &str, who: &str, what: String, until: u64| {
            if who.is_empty() || until >= crate::node_drain::NO_END_S || until > now.saturating_add(self.warning)
                || now.saturating_sub(until) > self.give_up { return; }
            let holder = crate::sqlite_store::holder_name(who, &snap.principals);
            due.insert(Expiry { node: node.to_owned(), holder, what, until, expired: until <= now });
        };
        for b in snap.bookings.values().chain(snap.displaced_bookings.values()) {
            // The actual ACTIVE deadline includes any delay waiting to drain. advance_bookings handles the end.
            let until = b.expires_ms / 1000;
            if b.state == BookingState::Active && !b.is_planned_at(now * 1000) && until > now && until - now <= self.warning {
                add(&b.host, &b.owner, format!("booking {}", b.prior_id()), until);
            }
        }
        for h in snap.node_holds.values().chain(snap.red_holds.values()).chain(snap.under_holds.values().flatten()) {
            // A shared hold lasts to the last holder's deadline, not necessarily this holder's.
            if let Some(meta) = h.extra.get("prior_reason").and_then(Value::as_str).and_then(crate::node_lifecycle::parse_maint_metadata) {
                for (id, member) in meta.holders {
                    let who = if member.name.is_empty() { &id } else { &member.name };
                    if let Ok(until) = u64::try_from(member.until) { add(&h.host, who, "maintenance hold".into(), until); }
                }
            } else if let Some(until) = h.expires_ms {
                add(&h.host, &h.holder, "maintenance hold".into(), until / 1000);
            }
        }
        due
    }

    /// Each recipient hears it on its own route; delivered when any of them was, else every route's reason.
    fn deliver_each(&self, to: &[String], text: &str) -> Result<(), String> {
        let (mut any, mut why, mut seen) = (false, Vec::new(), BTreeSet::new());
        for who in to {
            if !seen.insert(crate::route_read::holder_seat(who).unwrap_or(who)) { continue; }
            match self.deliver(who, text) { Ok(()) => any = true, Err(e) => why.push(format!("{who}: {e}")) }
        }
        if any { Ok(()) } else { Err(why.join("; ")) }
    }

    /// To the seat itself, never the shared page. A helper holder (`SEAT/helper`) routes to its `SEAT`.
    fn deliver_own(&self, holder: &str, text: &str) -> Result<(), String> {
        let Some(seat) = (!self.dm.is_empty()).then(|| crate::route_read::holder_seat(holder)).flatten() else {
            return Err("the holder is no seat name or node.book_end_notice_argv is empty".to_owned());
        };
        let argv: Vec<_> = self.dm.iter().map(|word| word.replace("{holder}", seat)).collect();
        provider(&argv, text, self.timeout)
    }

    fn deliver(&self, holder: &str, text: &str) -> Result<(), String> {
        let Err(why) = self.deliver_own(holder, text) else { return Ok(()) };
        let mention = crate::route_read::holder_seat(holder).unwrap_or(holder);
        provider(&self.page, &format!("@{mention} {text} (its own notice: {why})"), self.timeout)
            .map_err(|err| format!("{why}; page: {err}"))
    }
}

/// A stamp's wall clock, `{Day} {HH}:{MM}Z`.
pub(crate) fn said(t: u64) -> String {
    let day = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"][(t / 86400 % 7) as usize];
    format!("{day} {:02}:{:02}Z", t / 3600 % 24, t / 60 % 60)
}

/// A time as a job's sender reads it: Fleet's own Pacific clock (fleetd_infra::time::Zone::day_clock).
fn pacific(t: u64) -> String {
    let at = t as i64;
    Zone::load(Path::new("/usr/share/zoneinfo"), "America/Los_Angeles")
        .map_or_else(|_| format!("{} UTC", Zone::utc().clock_12h(at)), |z| format!("{} PT", z.day_clock(at, z.date_at((now_ms() / 1000) as i64))))
}

/// What a notice rides: a booking, or a running job.
enum Rides { Booking { host: String, book_id: String }, Job(String), Drive { host: String, id: String } }

/// A notice not yet delivered (a hold_without_work warning, a ci_backlog_yield yield, a silent job): what
/// it rides, the record (`key`) there that carries its delivery state, and the names it goes to.
struct Warning { on: Rides, key: &'static str, to: Vec<String>, text: String }

/// Settings of the far-past-grant notice: a job is told once when, over the window, it used at least FACTOR times its grant
/// and at least CORES more than it, on a node that refuses others for its load. Factor 0 turns it off; the window is at
/// most job.busy_window_s, what fab keeps of a job's readings.
pub(crate) const FAR_PAST_FACTOR: &str = "job.far_past_grant_factor";
pub(crate) const FAR_PAST_CORES: &str = "job.far_past_grant_cores";
pub(crate) const FAR_PAST_WINDOW_S: &str = "job.far_past_grant_window_s";
const FAR_PAST_KEY: &str = "far_past_told";
/// A job whose log stood still this long is told of once a silence, one using under a tenth of a core (it waits, it does
/// not work) after a third of it; 0 turns it off.
pub(crate) const SILENT_BUSY_TELL_S: &str = "job.silent_busy_tell_s";
const SILENT_BUSY_KEY: &str = "silent_busy_told";

/// A running job is told once when it and its containers have written this much to one drive.
const HEAVY_WRITE_BYTES: u64 = 50_000_000_000;
const HEAVY_WRITE_KEY: &str = "heavy_write_told";

/// What the watchdog's look saw one running attempt and its containers write to its busiest drive.
pub(super) struct Heavy { pub job_id: String, pub att_id: String, pub drive: DriveIo, pub since_ms: u64 }

/// What the silence watch saw of one running attempt: how long its log has stood still, the CPU it used meanwhile, and
/// whether work of it runs that the CPU reading misses (`unread`: it is never taken to be quiet).
pub(super) struct Mute { pub job_id: String, pub att_id: String, pub log_bytes: u64, pub mute_ms: u64, pub cpu_usec: u64, pub unread: bool }

/// The record the notice worker delivers to a job's sender.
fn told(global: Option<&Path>, job: &JobRecord, text: String, now_ms: u64) -> Value {
    let to: Vec<String> = job.extra.get("serves").and_then(|s| s.get("seat")).and_then(Value::as_str)
        .and_then(crate::route_read::holder_seat)
        .map(|s| crate::seat_lineage::current_name(global, s))
        .into_iter().collect();
    let notice = if to.is_empty() { "no seat named" } else { "pending" };
    json!({ "at": now_ms / 1000, "to": to, "text": text, "notice": notice })
}

impl JobEngine {
    /// Each silence is told once: a new one begins when the log grew.
    pub(super) fn mark_silent(&self, seen: Vec<Mute>, now: u64) {
        let Ok(mut store) = self.lock_store() else { return };
        let snap = store.snapshot();
        let tell_ms = self.live_setting(snap, SILENT_BUSY_TELL_S).and_then(Value::as_f64).map_or(1_800_000, |s| (s * 1000.0) as u64);
        if tell_ms == 0 { return; }
        let marks: Vec<(String, Value)> = seen.iter().filter_map(|m| {
            let cores = m.cpu_usec as f64 / 1000.0 / m.mute_ms as f64;
            if m.mute_ms < if !m.unread && cores < 0.1 { tell_ms / 3 } else { tell_ms } { return None; }
            let job = snap.jobs.get(&m.job_id).filter(|j| j.current_attempt_id.as_ref() == Some(&m.att_id))?;
            if job.extra.get(SILENT_BUSY_KEY).is_some_and(|t| t["att"] == json!(m.att_id) && t["log_bytes"] == json!(m.log_bytes)) { return None; }
            let (id, host, min) = (&job.job_id, job.assigned_host.as_deref()?, m.mute_ms / 60_000);
            // No line of its log goes in: it can hold a secret, and this text is kept on the job and printed when a DM fails.
            let since = pacific(now.saturating_sub(m.mute_ms) / 1000);
            let text = format!("fab job {id} on {host} has printed nothing for {min} min and uses {cores:.2} cores: it may hang (no new output since {since}). Its log: fab job log {id}. If that is meant, it says so in $FAB_JOB_SCRATCH/expect: the minutes. Nothing is ended; to end it: fab job cancel {id}");
            let mut mark = told(self.config.fleet_global_dir(), job, text, now);
            (mark["att"], mark["log_bytes"]) = (json!(m.att_id), json!(m.log_bytes));
            Some((job.job_id.clone(), mark))
        }).collect();
        record_marks(store.as_mut(), SILENT_BUSY_KEY, marks);
    }

    /// Mark each job past HEAVY_WRITE_BYTES on a drive, once a job: the notice worker sends it. It stops and moves nothing.
    /// The mark keeps the drive's figures, which a cancelled job has in no other record.
    pub(super) fn mark_heavy_writers(&self, seen: Vec<Heavy>, now: u64) {
        let seen: Vec<Heavy> = seen.into_iter().filter(|h| h.drive.written_bytes.is_some_and(|b| b >= HEAVY_WRITE_BYTES)).collect();
        if seen.is_empty() { return; }
        let Ok(mut store) = self.lock_store() else { return };
        let snap = store.snapshot();
        let marks: Vec<(String, Value)> = seen.iter().filter_map(|h| {
            let job = snap.jobs.get(&h.job_id).filter(|j| j.current_attempt_id.as_ref() == Some(&h.att_id) && !j.extra.contains_key(HEAVY_WRITE_KEY))?;
            let (id, host) = (&job.job_id, job.assigned_host.as_deref()?);
            let (gb, min) = (h.drive.written_bytes? / 1_000_000_000, now.saturating_sub(h.since_ms) / 60_000);
            let drive = h.drive.name.as_deref().unwrap_or(&h.drive.dev);
            let text = format!("fab job {id} on {host} has written {gb} GB to drive {drive} in {min} min. Ways to wear it less: a temporary folder in memory (up to 16 GB: ask --scratch-gb 16 or less), or a database without forced saves. Nothing is stopped.");
            let mut mark = told(self.config.fleet_global_dir(), job, text, now);
            (mark["att"], mark["drive"]) = (json!(h.att_id), json!(h.drive));
            Some((id.clone(), mark))
        }).collect();
        record_marks(store.as_mut(), HEAVY_WRITE_KEY, marks);
    }

    /// Mark each running job far past its grant, once: the notice worker sends it. It stops and moves nothing.
    fn mark_far_past_grant(&self) {
        let Ok(mut store) = self.lock_store() else { return };
        let snap = store.snapshot();
        let set = |key: &str, default: f64| self.live_setting(snap, key).and_then(Value::as_f64).unwrap_or(default);
        let (factor, extra) = (set(FAR_PAST_FACTOR, 3.0), set(FAR_PAST_CORES, 4.0));
        if factor <= 0.0 { return; }
        let window = set(FAR_PAST_WINDOW_S, 300.0).min(self.grant_policy(snap).busy_window_s as f64);
        let live = self.live_job_ids(snap);
        // "Full" is placement's own word: the refusals it wrote on the jobs that wait.
        let refused: Vec<&str> = live.iter(snap).filter(|j| j.state == JobState::Accepted && j.assigned_host.is_none())
            .filter_map(|j| j.extra.get("last_reason")?.as_str()).filter(|r| r.contains("node_loaded: ")).collect();
        if refused.is_empty() { return; }
        let now = now_ms();
        let marks: Vec<(String, Value)> = {
            let Ok(samples) = self.cpu_samples.lock() else { return };
            live.iter(snap).filter(|j| j.state == JobState::Running && j.allocated_cores > 0 && !j.extra.contains_key(FAR_PAST_KEY)).filter_map(|j| {
                let host = j.assigned_host.as_deref()?;
                let full = format!("node_loaded: {host} reads");
                if !refused.iter().any(|r| r.contains(&full)) { return None; }
                let read = crate::grant_release::node_readings(samples.get(&j.job_id).filter(|s| self.read_lately(s, now))?);
                let end = read.last()?.when_s;
                let from = read.iter().rposition(|s| end - s.when_s >= window)?;
                let used = crate::grant_release::window_rate(&read[from..])?;
                let grant = f64::from(j.allocated_cores);
                if used < factor * grant || used - grant < extra { return None; }
                let wall = j.extra.get(crate::engine::WALL_KEY).and_then(Value::as_u64).map_or_else(|| "none".to_owned(), |ms| format!("{:.1} h", ms as f64 / 3_600_000.0));
                let (id, since, cores) = (&j.job_id, pacific(read[from].when_s as u64), used.ceil());
                let text = format!("fab job {id} on {host} has used {used:.1} cores on a grant of {} since {since} while {host} is full (it refuses others: node_loaded); wall limit {wall}. Nothing is stopped: give it its real cores with --cores {cores} on its next submit, or end it: fab job cancel {id}", j.allocated_cores);
                Some((id.clone(), told(self.config.fleet_global_dir(), j, text, now)))
            }).collect()
        };
        record_marks(store.as_mut(), FAR_PAST_KEY, marks);
    }
}

fn record_marks(store: &mut dyn FabStore, key: &str, marks: Vec<(String, Value)>) {
    if marks.is_empty() { return; }
    let snap = store.snapshot_mut();
    for (id, mark) in marks {
        if let Some(job) = snap.jobs.get_mut(&id) { job.extra.insert(key.to_owned(), mark); }
    }
    if let Err(e) = store.commit() { eprintln!("fabd: notice ({key}) not recorded: {}", e.message); }
}

/// The running jobs whose submitter has not yet been told what fab saw of them: silent, far past their grant, or writing much.
fn slow_notices(snap: &StoreSnapshot, policy: &Policy, now: u64) -> Vec<Warning> {
    if policy.dm.is_empty() { return Vec::new(); }
    snap.jobs.values().filter(|j| j.state == JobState::Running).flat_map(|j| [FAR_PAST_KEY, SILENT_BUSY_KEY, HEAVY_WRITE_KEY].map(|key| (j, key))).filter_map(|(j, key)| {
        let told = j.extra.get(key)?;
        let tried = told.get("notice_at").and_then(Value::as_u64);
        if told.get("notice").and_then(Value::as_str) != Some("pending") || tried.is_some_and(|at| now.saturating_sub(at) < policy.retry) { return None; }
        let to = told.get("to")?.as_array()?.iter().filter_map(Value::as_str).map(str::to_owned).collect();
        Some(Warning { on: Rides::Job(j.job_id.clone()), key, to, text: told.get("text")?.as_str()?.to_owned() })
    }).collect()
}

fn idle_warnings(snap: &StoreSnapshot, policy: &Policy, now: u64) -> Vec<Warning> {
    if policy.dm.is_empty() && policy.page.is_empty() { return Vec::new(); }
    let mut out = yield_notices(snap, policy, now);
    out.extend(snap.bookings.values().filter_map(|b| {
        let w = b.extra.get(IDLE_WARNED_KEY)?;
        let tried = w.get("notice_at").and_then(Value::as_u64);
        if w.get("notice").and_then(Value::as_str) != Some("pending") || tried.is_some_and(|at| now.saturating_sub(at) < policy.retry) { return None; }
        let names = |v: Option<&Value>| v.and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str)
            .map(|n| crate::sqlite_store::holder_name(n, &snap.principals)).collect::<Vec<_>>()).unwrap_or_default();
        let to = names(w.get("to"));
        let holder = crate::sqlite_store::holder_name(&b.owner, &snap.principals);
        let by = b.extra.get(BOOKED_BY_KEY).and_then(Value::as_str).map(|n| crate::sqlite_store::holder_name(n, &snap.principals))
            .filter(|n| *n != holder).map(|n| format!(", booked by {n}")).unwrap_or_default();
        let release = w.get("release_at").and_then(Value::as_u64).unwrap_or(now);
        let book_id = b.key();
        let text = format!("fab booking {book_id} of {} (holder {holder}{by}) shows no work on {}: fab releases it at its first placement-health sweep from {}. A quiet run? Say what runs: {}. Work outside fab keeps it while it loads {}, and a card booking keeps it when its purpose names its cards (cards=CARD)",
            b.host, b.host, said(release), crate::placement_health::touch_words(&b.host, &book_id), b.host);
        (!to.is_empty()).then(|| Warning { on: Rides::Booking { host: b.host.clone(), book_id }, key: IDLE_WARNED_KEY, to, text })
    }));
    out
}

/// A booking's CI-backlog records, each told to its holder seat with the queue it names: a yield (by the sweep, or at
/// the booking's start) and an ask (`booking.ci_backlog_new=ask`).
fn yield_notices(snap: &StoreSnapshot, policy: &Policy, now: u64) -> Vec<Warning> {
    snap.bookings.values().flat_map(|b| [YIELDED_KEY, CI_BACKLOG_ASK_KEY].map(|key| (b, key))).filter_map(|(b, key)| {
        let y = b.extra.get(key)?;
        let tried = y.get("notice_at").and_then(Value::as_u64);
        if y.get("notice").and_then(Value::as_str) != Some("pending") || tried.is_some_and(|at| now.saturating_sub(at) < policy.retry) { return None; }
        let holder = crate::sqlite_store::holder_name(&b.owner, &snap.principals);
        let to = vec![holder.clone()];
        let book_id = b.key();
        // A yield records what it gave back; an ask's booking still holds it.
        let held = |k: &str| (if key == YIELDED_KEY { y.get(k) } else { b.extra.get(k) }).and_then(Value::as_u64);
        let gave: Vec<String> = [("cores", "cores"), ("mem_gb", "GB of memory")].iter()
            .filter_map(|(k, unit)| held(k).map(|n| format!("{n} {unit}"))).collect();
        let gave = if gave.is_empty() { "the whole node".to_owned() } else { gave.join(" and ") };
        let at = y.get("at").and_then(Value::as_u64).unwrap_or(now);
        let why = y.get("why").and_then(Value::as_str).unwrap_or("");
        let text = if key == CI_BACKLOG_ASK_KEY {
            let yield_at = y.get("yield_at").and_then(Value::as_u64).unwrap_or(now);
            format!("fab booking {book_id} of {} (holder {holder}) was made while fab work waits for it: {why}. It yields {gave} by itself at {} while that work still waits, unless you yield it first (fab book {} yield --id {book_id} --why WHY) or end it.",
                b.host, said(yield_at), b.host)
        } else {
            format!("fab booking {book_id} of {} (holder {holder}) YIELDED {gave} to queued fab work at {}: {why}. The booking stays on record without them; work it still needs takes them back through fab book {} --prio N.",
                b.host, said(at), b.host)
        };
        (!to.is_empty()).then(|| Warning { on: Rides::Booking { host: b.host.clone(), book_id }, key, to, text })
    }).collect()
}

/// Each drive newly found wearing out (engine::drive_wear), until its one notice reached a person's page.
fn drive_notices(snap: &StoreSnapshot, policy: &Policy, seat: &str, now: u64) -> Vec<Warning> {
    snap.drive_wear.iter().flat_map(|(host, kept)| kept["drives"].as_array().into_iter().flatten().filter_map(move |d| {
        let warn = &d["warn"];
        let tried = warn["notice_at"].as_u64();
        if warn["notice"] != "pending" || tried.is_some_and(|at| now.saturating_sub(at) < policy.retry) { return None; }
        Some(Warning { on: Rides::Drive { host: host.clone(), id: d["id"].as_str()?.to_owned() }, key: "warn", to: Vec::new(), text: format!("[ACT] {seat}fab: {}", warn["text"].as_str()?) })
    })).collect()
}

fn deliver_warning(store: &Mutex<Box<dyn FabStore>>, policy: &Policy, w: &Warning) -> Result<(), FabError> {
    let now = now_ms() / 1000;
    let sent = match w.on {
        Rides::Booking { .. } => policy.deliver_each(&w.to, &w.text),
        Rides::Job(_) => w.to.iter().try_for_each(|who| policy.deliver_own(who, &w.text)),
        Rides::Drive { .. } => provider(&policy.page, &w.text, policy.timeout),
    };
    let mut guard = store.lock().map_err(|_| FabError::internal("booking notice store lock poisoned"))?;
    let snap = guard.snapshot_mut();
    let mark = match &w.on {
        Rides::Booking { host, book_id } => snap.bookings.find_mut(host, book_id).and_then(|b| b.extra.get_mut(w.key)),
        Rides::Job(id) => snap.jobs.get_mut(id).and_then(|j| j.extra.get_mut(w.key)),
        Rides::Drive { host, id } => snap.drive_wear.get_mut(host)
            .and_then(|k| k["drives"].as_array_mut()?.iter_mut().find(|d| d["id"] == id.as_str())?.get_mut(w.key)),
    };
    let Some(mark) = mark.and_then(Value::as_object_mut) else { return Ok(()) };
    let at = mark.get("at").and_then(Value::as_u64).unwrap_or(now);
    let (state, note) = match sent {
        Ok(()) => ("sent", None),
        Err(err) if now.saturating_sub(at) >= policy.give_up => {
            eprintln!("fabd: notice ({}) UNDELIVERED ({err}): {}", w.key, w.text);
            ("undelivered", Some(err.chars().take(200).collect::<String>()))
        }
        Err(err) => ("pending", Some(format!("tried: {}", err.chars().take(190).collect::<String>()))),
    };
    mark.insert("notice".to_owned(), json!(state));
    mark.insert("notice_at".to_owned(), json!(now));
    mark.insert("notice_note".to_owned(), json!(note));
    guard.commit()
}

fn notice_text(row: &BookingEndRecord) -> String {
    // Planned ends can go to the site's shared page. Do not quote free-form purpose text there or
    // reconstruct an inaccurate deadline from rounded hours and the time a draining booking was requested.
    if row.rule == "planned" {
        return format!("fab booking {} of {} (holder {}) ENDED at {}: its booked hours ran out. Book again if needed.",
            row.book_id, row.node, row.holder, said(row.ended_at));
    }
    let start = row.book.get("at").and_then(Value::as_u64).filter(|&n| n != 0).unwrap_or(row.ended_at);
    let hours = row.book.get("hours").and_then(Value::as_u64).unwrap_or_default();
    let purpose = row.book.get("purpose").and_then(Value::as_str).filter(|s| !s.is_empty())
        .map(|s| format!(", purpose: {}", s.chars().take(120).collect::<String>())).unwrap_or_default();
    let rule = match row.rule.as_str() {
        "operator" => "fab book end --why (an operator ended it for that reason)",
        "drain_cap" => "node.book_drain_max_hours (still running fab work at its drain cap)",
        "displaced_expired" => "its booked hours ran out while another record held the node",
        "displaced_dropped" => "a third record took the node while it was already displaced",
        "maint_clear" => "fab maint clear (an operator cleared the node's record)",
        other => other,
    };
    format!("fab booking {} of {} (holder {}{purpose}) ENDED at {}, planned end {}: {} (by {}; rule: {rule}). Its booked cores and the cards its purpose declared are no longer held: book again if the run still needs them. `fab book list --ended` keeps this record.",
        row.book_id, row.node, row.holder, said(row.ended_at), said(start.saturating_add(hours.saturating_mul(3600))), row.why, row.by)
}

// One worker across overlapping dispatch rounds. Neither provider runs under a store lock.
struct Busy(Arc<AtomicBool>);
impl Drop for Busy {
    fn drop(&mut self) { self.0.store(false, Ordering::Release); }
}

impl JobEngine {
    pub(super) fn start_booking_notices(&self) {
        if self.booking_notice_busy.swap(true, Ordering::Acquire) { return; }
        let busy = Busy(Arc::clone(&self.booking_notice_busy));
        self.mark_far_past_grant();
        let policy = Policy::from_config(&self.config);
        let now = now_ms() / 1000;
        let seat = self.config.extra.get("dispatch.unplaced_escalation_seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| format!("@{s} ")).unwrap_or_default();
        let (due, mut windows, warnings) = {
            let Ok(store) = self.lock_store() else { return };
            let snap = store.snapshot();
            let ends: Vec<_> = (0..snap.booking_ends.len()).filter(|&i| policy.due(snap, i, now)).collect();
            (ends, policy.expiries(snap, now), idle_warnings(snap, &policy, now).into_iter().chain(slow_notices(snap, &policy, now)).chain(drive_notices(snap, &policy, &seat, now)).collect::<Vec<_>>())
        };
        let attempts = Arc::clone(&self.expiry_notices);
        {
            let mut sent = attempts.lock().unwrap_or_else(|e| e.into_inner());
            sent.retain(|key, _| windows.contains(key));
            windows.retain(|key| sent.get(key).is_none_or(|retry| retry.is_some_and(|at| at <= now)));
        }
        if due.is_empty() && windows.is_empty() && warnings.is_empty() { return; }
        let store = Arc::clone(&self.store);
        let draining = Arc::clone(&self.draining);
        let started = std::thread::Builder::new().name("fabd-book-end".into()).spawn(move || {
            let _busy = busy;
            for w in &warnings {
                if draining.load(Ordering::Acquire) { return; }
                if let Err(err) = deliver_warning(&store, &policy, w) { eprintln!("fabd: cannot record a notice's delivery ({}): {err}", w.key); }
            }
            for key in windows {
                if draining.load(Ordering::Acquire) { return; }
                // A previous provider may have blocked across a renewal, release or deadline.
                let now = now_ms() / 1000;
                {
                    let Ok(guard) = store.lock() else { return };
                    if !policy.expiries(guard.snapshot(), now).contains(&key) { continue; }
                }
                let status = if key.expired { "EXPIRED" } else { "EXPIRING" };
                let text = format!("fab {} on {} (holder {}) {status} at {}. Check your reservation before continuing work.",
                    key.what, key.node, key.holder, said(key.until));
                let retry = policy.deliver(&key.holder, &text).err().map(|err| {
                    eprintln!("fabd: expiry notice UNDELIVERED ({err}): {text}");
                    now.saturating_add(policy.retry)
                });
                attempts.lock().unwrap_or_else(|e| e.into_inner()).insert(key, retry);
            }
            for i in due {
                if draining.load(Ordering::Acquire) { break; }
                if let Err(err) = deliver_one(&store, &policy, i) {
                    eprintln!("fabd: cannot record booking end notice: {err}");
                    break;
                }
            }
        });
        if let Err(err) = started { eprintln!("fabd: cannot start booking end notices: {err}"); }
    }
}

/// A booking end goes to its holder; one placement_health released also goes to the caller who made it, when another.
fn end_recipients(row: &BookingEndRecord, principals: &BTreeMap<String, crate::store::Principal>) -> Vec<String> {
    let mut to = vec![row.holder.clone()];
    if row.rule == "hold_without_work" {
        if let Some(by) = row.book.get(BOOKED_BY_KEY).and_then(Value::as_str).map(|n| crate::sqlite_store::holder_name(n, principals)).filter(|n| *n != row.holder) {
            to.push(by);
        }
    }
    to
}

fn deliver_one(store: &Mutex<Box<dyn FabStore>>, policy: &Policy, i: usize) -> Result<(), FabError> {
    let lock = || store.lock().map_err(|_| FabError::internal("booking notice store lock poisoned"));
    let now = now_ms() / 1000;
    let (row, tried, principals) = {
        let guard = lock()?;
        let snap = guard.snapshot();
        if !policy.due(snap, i, now) { return Ok(()); }
        let mut row = snap.booking_ends[i].clone();
        row.holder = crate::sqlite_store::holder_name(&row.holder, &snap.principals);
        row.by = crate::sqlite_store::holder_name(&row.by, &snap.principals);
        (row, snap.extra.contains_key(&attempt_key(i)), snap.principals.clone())
    };
    let text = notice_text(&row);
    let sent = if !tried && policy.give_up > 0 && now.saturating_sub(row.ended_at) >= policy.give_up {
        Err("never tried within node.book_end_notice_give_up_s".to_owned())
    } else { policy.deliver_each(&end_recipients(&row, &principals), &text) };
    let (state, note) = match sent {
        Ok(()) => ("sent", None),
        Err(err) if now.saturating_sub(row.ended_at) >= policy.give_up => {
            eprintln!("fabd: booking end notice UNDELIVERED to {} ({err}): {text}", row.holder);
            ("undelivered", Some(err.chars().take(200).collect::<String>()))
        }
        Err(err) => ("pending", Some(format!("tried: {}", err.chars().take(190).collect::<String>()))),
    };
    let mut guard = lock()?;
    let snap = guard.snapshot_mut();
    if snap.booking_ends[i].notice != "pending" { return Ok(()); }
    snap.booking_ends[i].notice = state.to_owned();
    snap.extra.insert(attempt_key(i), json!({"notice_at": now, "notice_note": note}));
    guard.commit()
}
