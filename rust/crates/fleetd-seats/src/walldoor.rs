//! A provider refusal reroutes the work, it never holds it.
//!
//! ONE DOOR, four steps, each through a door fleet already has ([`Seams`]):
//! 1. REST until T (the wall plus `bones.seathealth.dated_wait_grace_s`, the reading's `wait_until`): the record
//!    `fleet seat rest SEAT --until T` writes ([`crate::wake::rest::mark`]), so nothing wakes it and no work is offered.
//! 2. REROUTE each in-flight lane the lane ledger holds for it that has not landed: one [ACT] row (branch, tip, worktree)
//!    to its rescuer and lead. Post its undone tasks to their project rooms without changing ownership.
//! 3. STOP it, unless it holds a queued land ticket ([`tickets_of`]), which is named instead; an unread census stops
//!    nothing.
//! 4. RESUME it at T from the door's own tick: the rest it wrote is ended (never one another hand wrote since: that one
//!    RELEASES the entry, and a hand that ends this one early releases it at that moment: [`Door::release`]), and a stopped
//!    seat is resumed with a first line, a running one typed that line.
//!
//! THE RECORD (`<global>/.state/wall-door.json`) holds one entry per seat, so a restart resumes on time and never rests,
//! reroutes or stops twice for one wall. An entry's `until` is the wall's identity, the page's stated date, which every
//! look at that page reads the same; `resume_at` is when its rest ends. The meter is read once, at entry, so a later
//! reading seconds apart, or none, moves nothing.

use crate::health::ApiReading;
use crate::wake::{read, rest, Reader};
use fleetd_infra::fs::{create_private_dirs, LockGuard};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const RECORD: &str = "wall-door.json";
/// Who the rest record names, and the role a derived rest writes.
pub const BY: &str = "seat-health wall door";
pub const ROLE: &str = "derived";
pub const ENABLED_KEY: &str = "bones.seathealth.wall_door";
pub const MIN_KEY: &str = "bones.seathealth.wall_door_min_s";
pub const LOOK_KEY: &str = "bones.seathealth.look_s";

#[derive(Debug, Clone, PartialEq)]
pub struct Said {
    pub ok: bool,
    pub words: String,
}

pub type LanesFn<'a> = dyn Fn(&str) -> (Vec<Value>, Option<String>) + 'a;
pub type TicketsFn<'a> = dyn Fn(&str) -> (Option<Vec<String>>, Option<String>) + 'a;
pub type VerbFn<'a> = dyn Fn(&str, &str) -> Result<Said, String> + 'a;
pub type QuietFn<'a> = dyn Fn(&str, &str) -> String + 'a;
/// `(cli, window, now)` -> the reset the meter of the pool that CLI's login on this host draws names for its spent
/// `window` (`5h`, `daily`, `weekly`, `monthly`), or why that reading is not one to rest a seat by.
pub type MeterFn<'a> = dyn Fn(&str, &str, f64) -> Result<f64, String> + 'a;

/// One wall as its error page states it. `until` is the reading's `wait_until` and names the wall: every look at one page
/// reads the same instant. `meter` is asked once, when the wall is entered: its end by the seat's own pool's meter, grace
/// included, or why the stated wait stands.
#[derive(Clone, Copy)]
pub struct Wall<'a> {
    pub until: f64,
    pub reading: &'a str,
    pub since: f64,
    pub meter: &'a dyn Fn() -> Result<f64, String>,
}

/// The doors the wall door goes through. `lanes(seat)` -> (rows, why); `tickets(seat)` -> (ids, why); `stop(seat,
/// reason)` and `resume(seat, first line)` are the seat domain's verbs (unbound: the seat is not stopped); `quiet(seat,
/// because)` the shared rest door; `tell(seat, text, key)` pages the seat's rescuer and lead.
#[derive(Clone, Copy)]
pub struct Seams<'a> {
    pub lanes: &'a LanesFn<'a>,
    pub tickets: &'a TicketsFn<'a>,
    pub stop: Option<&'a VerbFn<'a>>,
    pub resume: Option<&'a VerbFn<'a>>,
    pub waker: Option<&'a dyn crate::wallturn::Waker>,
    pub quiet: Option<&'a QuietFn<'a>>,
    pub tell: &'a dyn Fn(&str, &str, &str),
}

pub fn opens(enabled: bool, min_s: f64, reading: &ApiReading, now: f64) -> Option<f64> {
    let until = reading.wait_until.filter(|u| u.is_finite())?;
    if !now.is_finite() || !min_s.is_finite() {
        return None;
    }
    (enabled && reading.remedy.as_deref() == Some("continue") && until - now >= min_s).then_some(until)
}

pub struct Door {
    global_dir: PathBuf,
    path: PathBuf,
    rows: Option<(crate::healthtick::RowsFn, crate::duty::RoomNotice)>,
}

/// How long a hand on the door's record waits for another: its tick may be typing a seat's first line under the lock.
const LOCK_WAIT: Duration = Duration::from_secs(5);

fn num(entry: &Map<String, Value>, key: &str) -> Option<f64> {
    entry.get(key).and_then(Value::as_f64)
}

fn open(entry: &Map<String, Value>) -> bool {
    entry.get("resumed").is_none_or(Value::is_null) && entry.get("released").is_none_or(Value::is_null)
}

/// When an entry's rest ends: the date it was rested by, which is its page's `until` unless its pool's meter dated it.
fn wall_end(entry: &Map<String, Value>) -> f64 {
    num(entry, "resume_at").or_else(|| num(entry, "until")).unwrap_or(0.0)
}

/// Why the door let a seat go without resuming it, on its entry.
fn let_go(entry: &mut Map<String, Value>, why: &str, now: f64) {
    entry.insert("released".into(), json!(now));
    entry.insert("release_why".into(), json!(why));
}

/// Only the current holder needs cover. As in IdleIndex, a claim can hold an ownerless row;
/// unlike a workload count, a handoff to another claimant must not ask for cover again.
fn needs_cover(row: &Map<String, Value>, seat: &str) -> bool {
    // The union also projects goals as in_progress. Legacy tasks need not carry a kind.
    let word = |key: &str| row.get(key).and_then(Value::as_str);
    if !matches!(word("kind"), None | Some("" | "task"))
        || matches!(word("state"), Some("done" | "abandoned"))
        || !matches!(word("status"), Some("open" | "in_progress"))
    { return false; }
    let mut mine = row.get("owner").and_then(Value::as_str).is_some_and(|s| s.trim().eq_ignore_ascii_case(seat));
    for mark in row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        if let Some((kind, who)) = mark.split_once(':') {
            if kind.eq_ignore_ascii_case("claimed") {
                if !who.eq_ignore_ascii_case(seat) { return false; }
                mine = true;
            }
        }
    }
    mine
}

impl Door {
    pub fn new(global_dir: &Path) -> Door {
        Door { global_dir: global_dir.to_owned(), path: global_dir.join(".state").join(RECORD), rows: None }
    }

    /// Bind the seat-health task fold and project-room writer only on the mounted door.
    pub fn with_rows(mut self, read: crate::healthtick::RowsFn, post: crate::duty::RoomNotice) -> Self {
        self.rows = Some((read, post));
        self
    }

    fn post_rows(&self, seat: &str, stated: f64, until: f64) -> String {
        let Some((read, post)) = &self.rows else { return "no task reader is bound here".into() };
        let rows = match read() {
            Ok(rows) => rows,
            Err(why) => return format!("the task record did not read ({why})"),
        };
        let mut posted = 0;
        let mut failed = Vec::new();
        for (id, row) in rows.iter().filter(|(_, row)| needs_cover(row, seat)) {
            let field = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
            let Some(room) = field("project") else { failed.push(format!("{id}: no project room")); continue };
            let priority = field("priority").unwrap_or("UNKNOWN");
            let revision = if let Some(tip) = field("tip") {
                format!("last tip {tip}")
            } else if let Some(sha) = row.get("landed").and_then(|v| v.get("sha")).and_then(Value::as_str).filter(|s| !s.is_empty()) {
                format!("last tip UNKNOWN, landed {sha}")
            } else {
                "last tip UNKNOWN".to_owned()
            };
            let text = format!("[ACT] {id} ({priority}, {revision}) needs cover: {seat} is walled until {}. The wall door has not reassigned it.", rest::epoch_ts(until));
            // The page's stated reset identifies this wall even if a restart changes `since` or the meter.
            match post(room, &text, &format!("bones/wall-door/{seat}@{stated}/row/{id}")) {
                Ok(()) => posted += 1,
                Err(why) => failed.push(format!("{id}: {why}")),
            }
        }
        let mut said = format!("{posted} open task(s) posted for cover");
        if !failed.is_empty() { said.push_str(&format!("; not posted: {}", failed.join(", "))); }
        said
    }

    /// The record's one writer, on a lock file beside it: the bones' tick and a person's `fleet seat rest SEAT --end`
    /// ([`Door::release`]) each hold a `Door` of their own, and neither may write the record over the other.
    fn locked(&self) -> Result<LockGuard, String> {
        if let Some(dir) = self.path.parent() { create_private_dirs(dir).map_err(|e| format!("its lock did not open: {e}"))?; }
        let lock = PathBuf::from(format!("{}.lock", self.path.display()));
        LockGuard::exclusive_until(&lock, Instant::now() + LOCK_WAIT, Duration::from_millis(20)).map_err(|e| format!("its lock was not taken: {e}"))
    }

    /// The door's record: `Some({})` when absent, `None` when it does not read.
    pub fn held(&self) -> Option<Map<String, Value>> {
        match read::read_regular(&self.path) {
            Ok(Some(bytes)) => serde_json::from_slice::<Value>(&bytes).ok()?.as_object().cloned(),
            Ok(None) => Some(Map::new()),
            Err(_) => None,
        }
    }

    /// Whether the door holds `seat` at `now`: its entry is open and its rest has not ended. Err when the record does not read.
    pub fn walled_until(&self, seat: &str, now: f64) -> Result<bool, String> {
        let held = self.held().ok_or("wall-door: its record does not read")?;
        Ok(held.get(seat).and_then(Value::as_object).is_some_and(|entry| open(entry) && wall_end(entry) > now))
    }

    fn save(&self, held: &Map<String, Value>) -> Result<(), String> {
        crate::wake::write_atomic_json(&self.path, &Value::Object(held.clone()))
    }

    pub(crate) fn rename_entry(&self, old: &str, new: &str) -> Result<Option<Value>, String> {
        let mut held = self.held().ok_or("wall-door: its record does not read")?;
        if held.contains_key(new) { return Err(format!("wall-door: {new} already has an entry")); }
        let entry = held.remove(old);
        if entry.as_ref().is_some_and(|v| !v.is_object()) {
            return Err(format!("wall-door: invalid entry for {old}"));
        }
        Ok(entry)
    }

    /// Keep tick, release and enter outside the entire publication and any compensation, even if
    /// there was no wall at preview. A changed entry belongs to a later pass, not this rename.
    pub(crate) fn lock_rename(&self, old: &str, new: &str, expected: &Option<Value>) -> Result<LockGuard, String> {
        let guard = self.locked()?;
        if self.rename_entry(old, new)? != *expected { return Err("wall-door changed since preview".into()); }
        Ok(guard)
    }

    pub(crate) fn move_entry_locked(&self, old: &str, new: &str, entry: &Value) -> Result<(), String> {
        let mut held = self.held().ok_or("wall-door: its record does not read")?;
        if held.contains_key(new) || held.get(old) != Some(entry) { return Err("wall-door changed during rename".into()); }
        held.remove(old);
        held.insert(new.to_owned(), entry.clone());
        self.save(&held)
    }

    /// Steps 1-3: rest, reroute and stop `seat` until `wall` ends, the rest and the resume sharing one instant. -> the
    /// sentence its page carries.
    pub fn enter(&self, seams: &Seams<'_>, seat: &str, wall: &Wall<'_>, now: f64) -> String {
        let Wall { until: stated, reading, since, meter } = *wall;
        if !stated.is_finite() || !since.is_finite() || !now.is_finite() {
            return "the wall door received a non-finite timestamp, so nothing was rested".into();
        }
        let key = format!("bones/wall-door/{seat}@{}", since as i64);
        let (until, source, moved, tasks, stopped, stop_said) = {
            let _held_lock = match self.locked() { Ok(guard) => guard, Err(why) => return format!("the wall door: {why}, so nothing was rested") };
            let Some(mut held) = self.held() else {
                return "the wall door's record does not read, so nothing was rested, rerouted or stopped".into();
            };
            // One wall is entered once: a rest another hand ended early ([`Door::release`]) is not written again at the next look.
            if let Some(entry) = held.get(seat).and_then(Value::as_object).filter(|p| num(p, "until") == Some(stated)) {
                return if open(entry) {
                    format!("the wall door already holds {seat} for this wall")
                } else {
                    format!("the wall door let {seat} go from this wall ({}), so it is not rested again", entry.get("release_why").and_then(Value::as_str).unwrap_or("it was resumed"))
                };
            }
            let metered = meter().and_then(|at| if at.is_finite() && at > now { Ok(at) } else { Err("the reset it names has passed".into()) });
            let (until, source, because) = match metered {
                Ok(at) => (at, "its pool's meter", format!("walled until {} by its pool's meter (its error's stated wait said {})", rest::epoch_ts(at), rest::epoch_ts(stated))),
                Err(why) => (stated, "its error", format!("walled until {} by its error's stated wait (its pool's meter: {why})", rest::epoch_ts(stated))),
            };
            let record = match rest::mark(&self.global_dir, seat, &because, BY, ROLE, Some(until), now) {
                Ok(record) => record,
                Err(why) => {
                    let said = format!("{seat}'s rest did not write ({why}), so nothing was rerouted or stopped");
                    (seams.tell)(seat, &format!("[ACT] @{seat} is walled until {}, and the wall door failed: {said}.", rest::epoch_ts(until)), &format!("{key}/failed"));
                    return said;
                }
            };
            let quiet = seams.quiet.map_or_else(|| "no rest door is bound here".to_owned(), |q| q(seat, &because));
            let (rows, lanes_why) = (seams.lanes)(seat);
            let mut moved = Vec::new();
            for row in &rows {
                let Some(branch) = row.get("branch").and_then(Value::as_str).filter(|b| !b.is_empty()) else { continue };
                let landed = |k: &str| row.get(k).is_some_and(|v| !v.is_null() && v != &json!(false) && v != &json!(""));
                if landed("landed_tip") || landed("on_main") { continue; }
                let tip: String = row.get("tip").and_then(Value::as_str).unwrap_or("UNKNOWN").chars().take(12).collect();
                let line = format!("{branch} (tip {tip}, worktree {})", row.get("worktree").and_then(Value::as_str).unwrap_or("UNKNOWN"));
                (seams.tell)(seat, &format!(
                    "[ACT] reroute @{seat}'s lane {line}: @{seat} rests until {} at a wall {source} dates. Hand it to a seat with room now; it carries the lane on from that tip. A provider refusal reroutes the work, it never holds it.",
                    rest::epoch_ts(until)
                ), &format!("{key}/lane/{branch}"));
                moved.push(line);
            }
            let tasks = self.post_rows(seat, stated, until);
            let (tickets, tickets_why) = (seams.tickets)(seat);
            let tickets = tickets.unwrap_or_default();
            let (stopped, stop_said) = if let Some(why) = &tickets_why {
                (false, format!("not stopped: its land tickets did not read ({why})"))
            } else if !tickets.is_empty() {
                (false, format!("not stopped: it holds queued land ticket(s) {}, which a stop would orphan", tickets.join(", ")))
            } else if let Some(stop) = seams.stop {
                match stop(seat, &because) {
                    Ok(said) => (said.ok, if said.words.is_empty() { (if said.ok { "stopped" } else { "?" }).to_owned() } else { said.words }),
                    Err(why) => (false, format!("the stop failed ({why})")),
                }
            } else {
                (false, "not stopped: no seat domain is bound here".to_owned())
            };
            held.insert(seat.to_owned(), json!({
                "until": stated, "since": since, "rest_at": record.at, "reading": reading.chars().take(300).collect::<String>(),
                "tasks": tasks, "rerouted": moved, "lanes_why": lanes_why, "stopped": stopped, "tickets": tickets, "stop": stop_said,
                "quiet": quiet, "resume_at": until, "resumed": null, "released": null,
            }));
            if let Err(why) = self.save(&held) {
                let said = format!("{seat} rests until {}, but the wall door's record did not write ({why}), so fleet will not resume it", rest::epoch_ts(until));
                (seams.tell)(seat, &format!("[ACT] @{seat}: {said}."), &format!("{key}/failed"));
                return said;
            }
            (until, source, moved, tasks, stopped, stop_said)
        };
        let lanes = if moved.is_empty() { "no in-flight lane to reroute".to_owned() } else { format!("{} in-flight lane(s) posted for reroute", moved.len()) };
        let stop = if stopped { "stopped, so its helpers cannot resume stale work".to_owned() } else { stop_said };
        let said = format!(
            "@{seat} is at a wall {source} dates: it is RESTING until {} (the wall plus its grace); {lanes}; {tasks}; {stop}; fleet resumes it at {} with a first line naming what moved.",
            rest::epoch_ts(until), rest::epoch_ts(until)
        );
        (seams.tell)(seat, &format!("[fleet wall door] {said}"), &key);
        said
    }

    /// Let `seat` go from the rest this door wrote at `rest_at`, because `why`: that rest was ended by another hand, so the
    /// tick has nothing to end or resume. No open entry for that rest is nothing to write.
    pub fn release(&self, seat: &str, rest_at: f64, why: &str, now: f64) -> Result<(), String> {
        let _held_lock = self.locked()?;
        let mut held = self.held().ok_or("its record does not read")?;
        match held.get_mut(seat).and_then(Value::as_object_mut) {
            Some(entry) if open(entry) && num(entry, "rest_at") == Some(rest_at) => let_go(entry, why, now),
            _ => return Ok(()),
        }
        self.save(&held).map_err(|e| format!("its record did not write: {e}"))
    }

    /// The line a resumed seat starts on.
    pub fn first_line(entry: &Map<String, Value>) -> String {
        let moved: Vec<&str> = entry.get("rerouted").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let what = if moved.is_empty() {
            "No in-flight lane of yours was rerouted.".to_owned()
        } else {
            format!("While you rested fleet posted these lanes for reroute: {}.", moved.join("; "))
        };
        let end = wall_end(entry);
        let source = if num(entry, "until") == Some(end) { "your error's stated wait" } else { "your pool's meter" };
        format!(
            "[fleet wall door] You were walled until {} by {source} and rested until then. {what} Read your room before you continue: work may have moved, and do not resume a lane another seat now carries.",
            rest::epoch_ts(end)
        )
    }

    /// Step 4, the door's own tick: each held seat whose wall passed is resumed once. -> one line per act.
    pub fn tick(&self, seams: &Seams<'_>, now: f64) -> Vec<String> {
        if !now.is_finite() {
            return vec!["wall door: clock is not finite".into()];
        }
        let due_of = |held: &Map<String, Value>| -> Vec<String> {
            held.iter()
                .filter(|(_, e)| e.as_object().is_some_and(|e| open(e) && num(e, "resume_at").is_some_and(|at| now >= at)))
                .map(|(seat, _)| seat.clone())
                .collect()
        };
        // A look with nothing due takes no lock; one with something due reads the record again under it.
        match self.held() {
            None => return vec!["wall door: its record does not read".into()],
            Some(held) if due_of(&held).is_empty() => return Vec::new(),
            Some(_) => {}
        }
        let _held_lock = match self.locked() { Ok(guard) => guard, Err(why) => return vec![format!("wall door: {why}")] };
        let Some(mut held) = self.held() else { return vec!["wall door: its record does not read".into()] };
        let due = due_of(&held);
        let mut lines = Vec::new();
        for seat in &due {
            let Some(entry) = held.get_mut(seat).and_then(Value::as_object_mut) else { continue };
            let ours = match read::rest_record(&self.global_dir, seat) {
                Reader::Read(r) if r.by == BY && Some(r.at) == num(entry, "rest_at") && r.ended.is_none() => Ok(()),
                Reader::Unknown(why) => Err(why.to_string()),
                _ => Err("its rest is no longer the wall door's (ended or replaced by another hand)".to_owned()),
            };
            let ended = ours.and_then(|()| rest::end(&self.global_dir, seat, BY, ROLE, Some("its wall passed"), now).map(|_| ()));
            if let Err(why) = ended {
                let_go(entry, &why, now);
                lines.push(format!("{seat}: wall door released: {why}"));
                continue;
            }
            let line = Door::first_line(entry);
            let since = num(entry, "since").unwrap_or(0.0) as i64;
            let did = if entry.get("stopped").and_then(Value::as_bool) == Some(true) {
                match seams.resume.map(|resume| resume(seat, &line)) {
                    Some(Ok(said)) if said.ok => "resumed".to_owned(),
                    Some(Ok(said)) => format!("resume refused: {}", said.words),
                    Some(Err(why)) => format!("resume failed ({why})"),
                    None => "resume refused: no seat domain is bound here".to_owned(),
                }
            } else {
                let typed = seams.waker.map(|w| w.resume(seat, &line, &format!("wall-door/{seat}@{since}")));
                match typed {
                    Some(Ok(Some((_, detail)))) => format!("typed its first line ({detail})"),
                    Some(Err(why)) => format!("resume failed ({why})"),
                    _ => "typed its first line (no pane waker is bound here)".to_owned(),
                }
            };
            entry.insert("resumed".into(), json!(now));
            entry.insert("resume_said".into(), json!(did));
            let until = rest::epoch_ts(wall_end(entry));
            (seams.tell)(seat, &format!("[fleet wall door] @{seat}'s wall passed at {until}: {did}."), &format!("bones/wall-door/{seat}@{since}/resume"));
            lines.push(format!("{seat}: wall door {did}"));
        }
        if !due.is_empty() {
            if let Err(why) = self.save(&held) {
                lines.push(format!("wall door: its record did not write ({why})"));
            }
        }
        lines
    }
}

pub fn tickets_of(state_dir: PathBuf) -> impl Fn(&str) -> (Option<Vec<String>>, Option<String>) {
    move |seat: &str| {
        let root = state_dir.join("train");
        let listed = |dir: &Path| -> Result<Option<Vec<String>>, std::io::Error> {
            match std::fs::read_dir(dir) {
                Ok(entries) => {
                    let mut names = Vec::new();
                    for entry in entries { names.push(entry?.file_name().to_string_lossy().into_owned()); }
                    names.sort();
                    Ok(Some(names))
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err),
            }
        };
        let stations = match listed(&root) {
            Ok(names) => names.unwrap_or_default(),
            Err(err) => return (None, Some(format!("the land stations did not list ({err})"))),
        };
        let mut out = Vec::new();
        for name in stations {
            let tickets = root.join(&name).join("tickets");
            let ids: Vec<String> = match listed(&tickets) {
                Ok(names) => names.unwrap_or_default().into_iter().filter_map(|f| f.strip_suffix(".json").map(str::to_owned)).collect(),
                Err(err) => return (None, Some(format!("station {name}'s tickets did not list ({err})"))),
            };
            for id in ids {
                if root.join(&name).join("verdicts").join(format!("{id}.json")).exists() { continue; }
                let doc = match read::read_regular(&tickets.join(format!("{id}.json"))) {
                    Ok(Some(bytes)) => match serde_json::from_slice::<Value>(&bytes) {
                        Ok(doc) => doc,
                        Err(err) => return (None, Some(format!("ticket {id} did not read ({err})"))),
                    },
                    Ok(None) => continue,
                    Err(err) => return (None, Some(format!("ticket {id} did not read ({err})"))),
                };
                if doc.get("seat").and_then(Value::as_str) == Some(seat) { out.push(id); }
            }
        }
        (Some(out), None)
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use crate::health::Reading;

    #[test]
    fn opens_and_tick_fail_closed_on_non_finite_clock() {
        let reading = ApiReading {
            reading: Reading::Unwell("429".into()),
            text: "429".into(),
            remedy: Some("continue".into()),
            remedies: vec!["continue".into()],
            wait_until: Some(1000.0),
            retry_after_s: None,
            provider: None,
            cause: None,
            refusal: None,
            since: Some(900.0),
            count: 1,
            bar: 1,
            held: 0,
            gates: Vec::new(),
            trying_last: None,
            last_ok: None,
            last_ok_size: None,
            source_session: None,
            checkpoint: None,
        };
        assert!(opens(true, 60.0, &reading, f64::NEG_INFINITY).is_none());
        assert!(opens(true, f64::NEG_INFINITY, &reading, 2000.0).is_none());
        let dir = std::env::temp_dir().join(format!("fleetd-seats-w3-walldoor-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let held = json!({
            "s1": {
                "until": 9_999_999_999.0,
                "resume_at": 9_999_999_999.0,
                "resumed": null,
                "released": null,
                "rest_at": 100.0
            }
        });
        std::fs::write(dir.join(".state").join(RECORD), held.to_string()).unwrap();
        let door = Door::new(&dir);
        let lanes = |_: &str| (Vec::new(), None);
        let tickets = |_: &str| (Some(Vec::new()), None);
        let tell = |_: &str, _: &str, _: &str| {};
        let seams = Seams { lanes: &lanes, tickets: &tickets, stop: None, resume: None, waker: None, quiet: None, tell: &tell };
        let _ = door.tick(&seams, f64::INFINITY);
        let after = door.held().unwrap();
        assert!(after["s1"]["released"].is_null(), "Inf clock must not release or resume held seat");
        assert!(after["s1"]["resumed"].is_null(), "Inf clock must not resume held seat");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod row_tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn cover_is_for_unfinished_tasks_not_goals_and_never_pings_the_resting_seat() {
        let dir = std::env::temp_dir().join(format!("wall-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rows: crate::healthtick::RowsFn = Arc::new(|| {
            let planted = [
                ("goal/1", json!({"kind":"goal", "status":"in_progress", "state":"met"})),
                ("task/2", json!({"kind":"task", "status":"open", "state":"done"})),
                ("task/3", json!({"kind":"task", "status":"open", "state":"abandoned"})),
                ("task/4", json!({"status":"open", "landed":{"sha":"123abc456def"}})),
                ("task/5", json!({"kind":"task", "status":"in_progress", "tip":"fedcba987654", "landed":{"sha":"123abc456def"}})),
            ];
            Ok(Arc::new(planted.into_iter().map(|(id, mut row)| {
                row["owner"] = json!("builder");
                row["project"] = json!("alpha");
                (id.into(), Arc::new(row.as_object().unwrap().clone()))
            }).collect()))
        });
        let posts = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&posts);
        let room: crate::duty::RoomNotice = Arc::new(move |_, text, _| {
            sink.lock().unwrap().push(text.to_owned());
            Ok(())
        });
        let seams = Seams {
            lanes: &|_| (vec![], None), tickets: &|_| (Some(vec![]), None),
            stop: None, resume: None, waker: None, quiet: None, tell: &|_, _, _| {},
        };
        let wall = Wall { until: 5000.0, since: 100.0, reading: "429", meter: &|| Err("no meter".into()) };
        Door::new(&dir).with_rows(rows, room).enter(&seams, "builder", &wall, 101.0);
        let sent = posts.lock().unwrap();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent[0].contains("task/4") && sent[0].contains("landed 123abc456def") && !sent[0].contains("tip 123abc456def"));
        assert!(sent[1].contains("task/5") && sent[1].contains("last tip fedcba987654"));
        assert!(sent.iter().all(|text| !text.contains("@builder")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_undone_row_is_posted_once_per_wall_even_after_restart() {
        let dir = std::env::temp_dir().join(format!("wall-rows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let rows: crate::healthtick::RowsFn = Arc::new(|| {
            let planted = [
                ("task/1", json!({"status":"open", "owner":"builder", "project":"alpha", "priority":"P1", "tip":"abcdef123456"})),
                ("task/2", json!({"status":"closed", "state":"done", "owner":"builder", "project":"alpha"})),
                ("task/3", json!({"status":"open", "owner":"builder", "refs":["claimed:next"], "project":"alpha"})),
            ];
            Ok(Arc::new(planted.into_iter().map(|(id, row)| (id.into(), Arc::new(row.as_object().unwrap().clone()))).collect()))
        });
        let posts = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&posts);
        let room: crate::duty::RoomNotice = Arc::new(move |room, text, key| {
            sink.lock().unwrap().push((room.to_owned(), text.to_owned(), key.to_owned()));
            Ok(())
        });
        let seams = Seams {
            lanes: &|_| (vec![], None), tickets: &|_| (Some(vec![]), None),
            stop: None, resume: None, waker: None, quiet: None, tell: &|_, _, _| {},
        };
        let wall = Wall { until: 5000.0, since: 100.0, reading: "429", meter: &|| Err("no meter".into()) };
        let door = Door::new(&dir).with_rows(rows.clone(), room.clone());
        let said = door.enter(&seams, "builder", &wall, 101.0);
        {
            let sent = posts.lock().unwrap();
            assert_eq!(sent.len(), 1, "{said}: {sent:?}");
            assert_eq!(sent[0].0, "alpha");
            assert!(["task/1", "P1", "abcdef123456"].iter().all(|s| sent[0].1.contains(s)), "{sent:?}");
        }
        door.enter(&seams, "builder", &wall, 102.0);
        let restarted = Door::new(&dir).with_rows(rows, room.clone());
        restarted.enter(&seams, "builder", &Wall { since: 103.0, ..wall }, 104.0);
        assert_eq!(posts.lock().unwrap().len(), 1);
        restarted.enter(&seams, "builder", &Wall { until: 6000.0, ..wall }, 105.0);
        let sent = posts.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_ne!(sent[0].2, sent[1].2);
        drop(sent);
        let unread: crate::healthtick::RowsFn = Arc::new(|| Err("bad ledger".into()));
        let broken = Door::new(&dir).with_rows(unread, room);
        let said = broken.enter(&seams, "builder", &Wall { until: 7000.0, ..wall }, 106.0);
        assert!(said.contains("bad ledger"), "{said}");
        assert_eq!(posts.lock().unwrap().len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
