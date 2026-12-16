//! The BNW-override watch (gen3 fleetd/bones/bnw.py, 239 lines, mounted by fleetd/bones/live.py; gen 1's bnwwatch.py).
//! Owner 2026-10-23: an override relayed as a chat post does not reach the review and land machinery, so every row it
//! covers carries a `bnw-override` ref and is watched until it is live. A row marked and not live past
//! `bones.bnw.live_max_min` is RED and its holder is woken once.
//!
//!   tick `bnw-rows`     the task union (duty 8's `Tasks::task_rows`, gen3 `read_tasks`), re-read when its ledgers move
//!                       and at the instant the next owed row reaches its window; no timer of its own (`bones.bnw.look_s`
//!                       is retired: the event clock has no look cadence).
//!   projection `bnw`    each marked row: LIVE (closed, or a `live:<sha>` ref), WAITING (a `waits:<id>` ref naming a row
//!                       that is still open), INSIDE its window, or RED. `fleet q bnw [--all]`.
//!   sub `bnw-live`      each RED row from a readable union opens obligation `bnw-live/<row>` on its holder, due at once.
//!   remedy `bnw-wake`   one keyed DM to the holder (idempotent: the key is the row's); undelivered or unread ground
//!                       retries after `bones.bnw.wake_retry_s`. The outcome record keeps it to one wake per row.
//!
//! gen3's known defects, each proved on gen3 (job_4db0d3c6adae977ebf388aaf, gen3 7e2b61556482) and cured here
//! (tests/bnw.rs; ledger/divergences.jsonl `bnw-*`):
//!   D1 the window was read from the row's own stamps (`created`, a numeric `ts`), not the mark: a row marked after its
//!      first hour read RED at once and was never woken, and a row stamped only in ISO read unknown forever. Here the
//!      window opens at the first read that finds the row owed, and closes when it stops being owed.
//!   D2 `waits:<id>` parked a row for good, even after the row it waits on went live.
//!   D3 a row that lost its mark or left the fold stayed RED in the projection and the pulse forever.
//!   D4 the wake prescribed "plain git, no read gate", which the BNW lease fence refuses to every seat but its holder.
//!   D5 a window that closed while the union was unread paged nobody, and a row that read live once the union read again
//!      left the watch silently (local-ai's oracle, bnw_unread_task_union_at_the_deadline, job_b88ae853). Here a window
//!      no read saw close (the union unread, or the front down across a kept deadline) is judged at the next readable
//!      fold as of its deadline: a row whose close or last write is by then met it; a later one pages as late; a row with
//!      no time on record, or no longer marked, pages naming the unread span.

use crate::clock::{hold, now_system_time, Body, Ctx, Input, JsonlCursor, Mount, Outcome};
use crate::kernel::{clock_hm, secs, Answer, Breach, Obligation};
use crate::loops::Clause;
use crate::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const REF: &str = "bnw-override";
/// A row ended by its `status` (the union's spelling) or its `state` (the native record's).
const ENDED: [&str; 4] = ["closed", "done", "archived", "abandoned"];
pub const TICK: &str = "timer:kernel:tick:bnw-rows";
pub const SUB: &str = "timer:kernel:sub:bnw-live";
pub const REMEDY: &str = "bnw-wake";

pub type Row = Map<String, Value>;
/// The task union, id to row; Err is UNKNOWN, naming why.
pub type Rows = Arc<dyn Fn() -> Result<Arc<BTreeMap<String, Arc<Row>>>, String> + Send + Sync>;
/// One keyed DM to a seat: (seat, text, key).
pub type Tell = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;
/// How a [`Tell`]'s Err begins when its key already holds a row written with other words (fleetd-chat `KeyReused`'s
/// label): gen3 kernel.py `Reused` (:396-399), the row already written, which a caller may count as delivered.
pub const REUSED: &str = "operation key reused with different payload";

#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    Live,
    Waiting(String),
    /// Owed since the read that first found it so (epoch seconds).
    Owed(f64),
}

#[derive(Clone, Debug)]
pub struct Marked {
    pub owner: Option<String>,
    pub title: String,
    pub verdict: Verdict,
}

/// The projection: each row of the last read carrying the mark, shared by the tick, the sub, each obligation's discharge
/// and the query. `unread` says why the last read failed (the rows are then its last good read's).
#[derive(Debug, Default)]
pub struct Watch {
    pub window: f64,
    pub rows: BTreeMap<String, Marked>,
    pub unread: Option<String>,
    /// Each owed row's first-observed instant as last kept (`bones.bnw.owed_file`), so a restart keeps its window.
    pub owed_at: BTreeMap<String, f64>,
    /// Where `owed_at` is kept, and why its last read or write failed (said by the query, never silent).
    pub kept: Option<PathBuf>,
    pub kept_fault: Option<String>,
    /// The instant of the last readable fold: a window that closed after it and before the next was seen by no read.
    pub read_at: f64,
    /// Rows whose window closed unseen (the union unread, or the front down), judged at the next readable fold as of
    /// their deadline: each pages once (gen3 let them leave silently), and stays kept in `owed_at` until it has.
    pub missed: BTreeMap<String, Missed>,
    /// All `waits:<id>` targets named by currently marked rows (even currently-live ones, so reopening one wakes).
    pub waits_on: BTreeSet<String>,
}

/// A window that closed between two readable folds, and the row as the fold after it read.
#[derive(Clone, Debug)]
pub struct Missed {
    pub owner: Option<String>,
    pub title: String,
    /// When the window closed, and the readable folds on either side of it (the first 0 after a start).
    pub due: f64,
    pub unread: (f64, f64),
    /// A live row's last write (`went_live`), past `due`: it went live late. None: no record says when, or not live.
    pub live_by: Option<f64>,
}

fn refs(row: &Row) -> impl Iterator<Item = &str> {
    row.get("refs").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
}

fn live(row: &Row) -> bool {
    ["status", "state"].iter().any(|k| row.get(*k).and_then(Value::as_str).is_some_and(|s| ENDED.contains(&s)))
        || refs(row).any(|r| r.starts_with("live:"))
}

/// The latest instant a live row can have gone live: its close, else its last write (numeric or ISO). An upper bound,
/// since a later comment moves the last write too.
fn went_live(row: &Row) -> Option<f64> {
    let at = |v: &Value| {
        v.as_f64().or_else(|| {
            v.as_str().and_then(fleetd_infra::time::UtcTimestamp::parse_iso_utc).map(|t| t.as_unix_f64())
        })
    };
    (row.get("closed").and_then(|c| c.get("at")).and_then(at))
        .or_else(|| ["last_updated", "ts"].iter().find_map(|k| row.get(*k).and_then(at)))
}

impl Watch {
    /// Fold one read of the union at `now`: a row without the mark, or gone, leaves (D3); an owed row keeps the instant it
    /// first read owed (D1); a wait holds only while the row it names is in the union and not live (D2).
    pub fn fold<R: std::borrow::Borrow<Row>>(&mut self, rows: &BTreeMap<String, R>, now: f64) {
        let mut next = BTreeMap::new();
        let mut waits_on = BTreeSet::new();
        for (id, row) in rows.iter().map(|(id, row)| (id, row.borrow())).filter(|(_, row)| refs(row).any(|r| r.starts_with(REF))) {
            for target in refs(row).filter_map(|r| r.strip_prefix("waits:")) {
                waits_on.insert(target.to_owned());
            }
            let waits =
                refs(row).filter_map(|r| r.strip_prefix("waits:")).find(|w| rows.get(*w).is_some_and(|o| !live(o.borrow())));
            let verdict = match (live(row), waits, self.rows.get(id).map(|m| &m.verdict)) {
                (true, _, _) => Verdict::Live,
                (false, Some(w), _) => Verdict::Waiting(w.into()),
                (false, None, Some(Verdict::Owed(since))) => Verdict::Owed(*since),
                (false, None, _) => Verdict::Owed(self.owed_at.get(id).copied().unwrap_or(now)),
            };
            let text = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            next.insert(id.clone(), Marked { owner: text("owner"), title: text("title").unwrap_or_default(), verdict });
        }
        // A window that closed since the last readable fold is judged as of its deadline: a row live by then met it; one
        // that went live after it is late; one with no time on record, or no longer marked, is paged as unseen.
        let read_at = std::mem::replace(&mut self.read_at, now);
        for (id, since) in &self.owed_at {
            let (due, seen) = (since + self.window, next.get(id).map(|m: &Marked| &m.verdict));
            let live_by = (seen == Some(&Verdict::Live)).then(|| rows.get(id).and_then(|r| went_live(r.borrow()))).flatten();
            let owed = matches!(seen, Some(Verdict::Owed(_))) || self.missed.contains_key(id);
            if owed || due <= read_at || due > now || live_by.is_some_and(|t| t <= due) {
                continue;
            }
            let m = next.get(id).or(self.rows.get(id));
            let (owner, title) = m.map_or((None, String::new()), |m| (m.owner.clone(), m.title.clone()));
            self.missed.insert(id.clone(), Missed { owner, title, due, unread: (read_at, now), live_by });
        }
        self.rows = next;
        self.waits_on = waits_on;
        let rows = &self.rows;
        self.missed.retain(|id, _| !matches!(rows.get(id).map(|m| &m.verdict), Some(Verdict::Owed(_))));
        let owed = (self.rows.iter().filter_map(|(id, m)| match m.verdict {
            Verdict::Owed(since) => Some((id.clone(), since)),
            _ => None,
        }))
        .chain(self.missed.iter().map(|(id, m)| (id.clone(), m.due - self.window)))
        .collect::<BTreeMap<_, _>>();
        // An unchanged readable fold still owes the last snapshot if it could not be kept.
        if owed != self.owed_at || self.kept_fault.is_some() {
            self.owed_at = owed;
            if let Some(path) = &self.kept {
                self.kept_fault = crate::health_passes::atomic_write_json(path, &self.owed_at, 0o600).err();
            }
        }
    }

    /// The kept instants at `path`, read at mount (absent is none kept; unreadable is said and starts fresh windows).
    pub fn keep_at(&mut self, path: PathBuf) {
        match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => match fleetd_infra::json::decode::<BTreeMap<String, f64>>(&bytes) {
                Ok(kept) => self.owed_at = kept,
                Err(e) => self.kept_fault = Some(format!("{}: {e}", path.display())),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => self.kept_fault = Some(format!("{}: {e}", path.display())),
        }
        self.kept = Some(path);
    }

    /// The class `id` now reads, `gone` when no read carries it marked.
    fn now_reads(&self, id: &str, now: f64) -> &'static str {
        self.rows.get(id).map_or("gone from the watch", |m| self.class(m, now).0)
    }

    /// A row's class (live, waiting, inside, red) and, while owed, its seconds owed.
    pub fn class(&self, m: &Marked, now: f64) -> (&'static str, f64) {
        match m.verdict {
            Verdict::Live => ("live", 0.0),
            Verdict::Waiting(_) => ("waiting", 0.0),
            Verdict::Owed(since) => (if now - since > self.window { "red" } else { "inside" }, now - since),
        }
    }

    /// Each row past its window: (id, row, seconds owed), oldest first.
    pub fn red(&self, now: f64) -> Vec<(&str, &Marked, f64)> {
        let classed = self.rows.iter().map(|(id, m)| (id.as_str(), m, self.class(m, now)));
        let mut out: Vec<_> = classed.filter_map(|(id, m, (class, age))| (class == "red").then_some((id, m, age))).collect();
        out.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(b.0)));
        out
    }

    /// The pulse's clause while a row is due (gen3 `phrase`): `BNW RED: N (oldest 41m: <row>)` for the rows past their
    /// window, then each window no read saw close (D5) until its page is delivered: `1 missed unread (closed 14:05: <row>)`.
    /// None when nothing is due, and while the union is unread (its rows are then a stale read; `fleet q bnw` says so).
    pub fn phrase(&self, now: f64) -> Option<String> {
        if self.unread.is_some() {
            return None;
        }
        let red = self.red(now);
        let red = red.first().map(|(id, _, age)| format!("RED: {} (oldest {}m: {id})", red.len(), (*age / 60.0) as u64));
        let first = self.missed.iter().min_by(|a, b| a.1.due.total_cmp(&b.1.due).then(a.0.cmp(b.0)));
        let missed = first.map(|(id, m)| format!("{} missed unread (closed {}: {id})", self.missed.len(), clock_hm(Some(m.due))));
        let said: Vec<String> = red.into_iter().chain(missed).collect();
        (!said.is_empty()).then(|| format!("BNW {}", said.join(", ")))
    }

    /// `fleet q bnw [--all]`.
    pub fn query(&self, args: &[String], now: f64) -> Vec<String> {
        let line = |label: &str, id: &str, m: &Marked, age: String| {
            let title: String = m.title.chars().take(70).collect();
            format!("  {label:<7} {id:<14} {:<16} {age}  {title}", m.owner.as_deref().unwrap_or("-"))
        };
        let red = self.red(now);
        let waiting = self.rows.values().filter(|m| matches!(m.verdict, Verdict::Waiting(_))).count();
        let missed = if self.missed.is_empty() { String::new() } else { format!(", {} missed unread", self.missed.len()) };
        let (n, window) = (self.rows.len(), (self.window / 60.0) as u64);
        let mut lines = vec![match n {
            0 => format!("bnw: no row carries a {REF} ref{missed}"),
            n => format!("bnw: {n} marked, {} RED past {window} min, {waiting} waiting{missed}", red.len()),
        }];
        lines.extend(red.iter().map(|(id, m, age)| line("RED", id, m, format!("{:4.0}m", age / 60.0))));
        lines.extend(self.missed.iter().map(|(id, m)| {
            let title: String = m.title.chars().take(70).collect();
            let late = |t: f64| format!("live {:.0}m late", (t - m.due) / 60.0);
            let said = m.live_by.map_or_else(|| format!("now {}", self.now_reads(id, now)), late);
            format!("  MISSED  {id:<14} {:<16} {said}  {title}", m.owner.as_deref().unwrap_or("-"))
        }));
        for (id, m) in self.rows.iter().filter(|_| args.iter().any(|a| a == "--all")) {
            lines.push(match (&m.verdict, self.class(m, now)) {
                (_, ("red", _)) => continue,
                (Verdict::Waiting(w), _) => line("WAITING", id, m, format!("on {w}")),
                (_, ("inside", age)) => line("INSIDE", id, m, format!("{:4.0}m", age / 60.0)),
                _ => line("LIVE", id, m, "   -".into()),
            });
        }
        let unread = |why| format!("  UNKNOWN: the task union did not read, so these rows are its last good read: {why}");
        lines.extend(self.unread.as_ref().map(unread));
        lines.extend(self.kept_fault.as_ref().map(|why| format!("  UNKNOWN: the owed windows are not kept: {why}")));
        lines
    }
}

/// The wake a RED row's holder gets (D4: the train, never a plain push the lease fence refuses).
fn wake(watch: &Held, row: &str, tell: &Tell, retry: Duration) -> Answer {
    // A failed discharge read does not veto a due remedy. Recheck the publication here,
    // including on retries, and release the watch before delivery.
    let (owner, text) = {
        let mut w = hold(watch);
        if let Some(why) = &w.unread {
            return Answer::Retry { why: format!("task union unread: {why}"), after: retry };
        }
        let (now, window_min) = (secs(now_system_time()), (w.window / 60.0) as u64);
        let land = "through the train, fleet land --apply (no read gates a land; a plain push to main needs the one BNW \
                    lease, land.bnw_lease), or say on the row why it cannot go live. fleet q bnw";
        let about = |t: &str| if t.is_empty() { String::new() } else { format!(": {}", t.chars().take(120).collect::<String>()) };
        if let Some(m) = w.missed.get(row).cloned() {
            let Some(owner) = m.owner else {
                w.missed.remove(row);
                return Answer::Done("not woken: the row names no holder".into());
            };
            let (due, from, to) = (clock_hm(Some(m.due)), m.unread.0, clock_hm(Some(m.unread.1)));
            let gap = if from > 0.0 { format!("between {} and {to}", clock_hm(Some(from))) } else { format!("before {to} (a start)") };
            let text = match m.live_by {
                Some(t) => format!(
                    "[ACT] @{owner} row {row} carries a {REF} ref and went live by {}, {:.0} min after its {window_min} min window \
                     closed at {due}; no read of the task list {gap} saw the deadline, so this is its late page{}. Say on the row \
                     why it went live late. fleet q bnw", clock_hm(Some(t)), (t - m.due) / 60.0, about(&m.title)),
                None => format!(
                    "[ACT] @{owner} row {row} carries a {REF} ref and its {window_min} min window closed at {due} while no read of \
                     the task list was made {gap}; it now reads {}, and no record says when{}. If it was live by {due}, say so on \
                     the row; if not, land it {land}", w.now_reads(row, now), about(&m.title)),
            };
            (owner, text)
        } else {
            let Some(m) = w.rows.get(row) else {
                return Answer::Done("not woken: the row left the watch".into());
            };
            let age = match w.class(m, now) {
                ("inside", _) => return Answer::Retry { why: "the row is inside its window".into(), after: retry },
                ("red", age) => age,
                (class, _) => return Answer::Done(format!("not woken: the row is {class}")),
            };
            let Some(owner) = m.owner.clone() else {
                return Answer::Done("not woken: the row names no holder".into());
            };
            let text = format!(
                "[ACT] @{owner} row {row} carries a {REF} ref and is not live {} min after its mark, past its {window_min} min \
                 window{}. Land it {land}", (age / 60.0) as u64, about(&m.title));
            (owner, text)
        }
    };
    match tell(&owner, &text, &format!("bones/bnw/{row}")) {
        Ok(()) => {
            hold(watch).missed.remove(row);
            Answer::Done(format!("woke @{owner}"))
        }
        Err(why) => Answer::Retry { why: format!("wake undelivered: {why}"), after: retry },
    }
}

type Held = Arc<Mutex<Watch>>;

/// The tick (`rows` and its last classes), the sub (`opener`) and the projection (neither) over one watch.
struct Job {
    watch: Held,
    tick: Option<(Rows, Vec<(String, &'static str)>)>,
    opener: Option<Opener>,
    /// Per-input byte-offset cursors for `wants()` to skip unrelated JSONL appends in O(delta).
    cursors: BTreeMap<PathBuf, JsonlCursor>,
}

impl Body for Job {
    fn wants(&mut self, trigger: &str) -> bool {
        if self.tick.is_none() {
            return true;
        }
        let Some(path) = trigger.strip_prefix("file:") else {
            return true;
        };
        let Some(cursor) = self.cursors.get_mut(Path::new(path)) else {
            return true;
        };
        if hold(&self.watch).unread.is_some() {
            return true;
        }
        let watch = &self.watch;
        cursor.any_relevant(Path::new(path), |row| {
            if refs(row).any(|r| r.starts_with(REF)) || row.contains_key("continued_as") {
                return true;
            }
            let Some(id) = row.get("id").and_then(Value::as_str) else {
                return true;
            };
            let w = hold(watch);
            w.rows.contains_key(id)
                || w.owed_at.contains_key(id)
                || w.missed.contains_key(id)
                || w.waits_on.contains(id)
        })
    }

    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        if let Some((rows, last)) = &mut self.tick {
            // Sync cursors BEFORE reading the union so concurrent appends are inspected on the next wake.
            for (path, cursor) in &mut self.cursors {
                cursor.sync(path);
            }
            let read = rows();
            let mut w = hold(&self.watch);
            let rows = match read {
                Ok(rows) => rows,
                Err(why) => return if w.unread.replace(why).is_none() { Outcome::Changed } else { Outcome::Unchanged },
            };
            let recovered = w.unread.take().is_some();
            w.fold(&rows, now);
            let classes: Vec<_> = w.rows.iter().map(|(id, m)| (id.clone(), w.class(m, now))).collect();
            let inside = classes.iter().filter(|c| c.1 .0 == "inside").map(|c| w.window - c.1 .1);
            if let Some(left) = inside.min_by(f64::total_cmp) {
                ctx.wake_in(crate::clock::safe_duration_secs(left.max(0.0) + 0.001));
            }
            let classes: Vec<_> = classes.into_iter().map(|(id, (class, _))| (id, class)).collect();
            for (id, class) in classes.iter().filter(|c| !last.contains(c)) {
                ctx.emit("bnw.row", id, json!({"id": id, "class": class}));
            }
            let changed = std::mem::replace(last, classes) != *last;
            return if recovered || changed { Outcome::Changed } else { Outcome::Unchanged };
        }
        let Some(opener) = &self.opener else { return Outcome::Unchanged };
        let w = hold(&self.watch);
        if w.unread.is_some() {
            return Outcome::Unchanged;
        }
        let window_min = (w.window / 60.0) as u64;
        let mut failed = Vec::new();
        let red = w.red(now).into_iter().map(|(id, m, age)| {
            let owed_min = (age / 60.0) as u64;
            (id, &m.owner, format!("row {id} carries a {REF} ref and is not live {owed_min} min after its mark"))
        });
        let missed = w.missed.iter().map(|(id, m)| {
            let due = clock_hm(Some(m.due));
            (id.as_str(), &m.owner, format!("row {id}'s {REF} window closed at {due} while no read of the task list was made"))
        });
        for (id, owner, why) in red.chain(missed) {
            let (watch, rid) = (Arc::clone(&self.watch), id.to_string());
            let ob = Obligation {
                id: format!("bnw-live/{id}"),
                owner: owner.clone().unwrap_or_else(|| "unowned".into()),
                deadline: ctx.now,
                remedy: REMEDY.into(),
                args: json!({"row": id}),
                why: format!("{why} (bones.bnw.live_max_min {window_min})"),
                keep_breached: false,
                revisable: None,
                inputs: vec![Input::Job(TICK.into())],
                discharge: Box::new(move |_| {
                    let w = hold(&watch);
                    if let Some(why) = &w.unread {
                        return Err(why.clone());
                    }
                    Ok(match w.rows.get(&rid).map(|m| &m.verdict) {
                        _ if w.missed.contains_key(&rid) => None,
                        None => Some("the row left the watch".into()),
                        Some(Verdict::Live) => Some("live".into()),
                        Some(Verdict::Waiting(w)) => Some(format!("waits on {w}")),
                        Some(Verdict::Owed(_)) => None,
                    })
                }),
            };
            if let Err(e) = opener.obligate(ob) {
                failed.push(format!("{id}: {e}"));
            }
        }
        if failed.is_empty() { Outcome::Unchanged } else { Outcome::Failed(failed.join("; ")) }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        (self.tick.is_none() && self.opener.is_none()).then(|| hold(&self.watch).query(args, secs(now_system_time())))
    }
}

/// Mount the watch on `bones` under its settings (`bones.bnw.live_max_min`, `bones.bnw.wake_retry_s`); the pulse's clause
/// over it (`Watch::phrase`, read by `fleet q pulse`).
pub fn mount(bones: &Bones, rows: Rows, inputs: Vec<PathBuf>, tell: Tell) -> Result<Clause, String> {
    mount_with(bones, rows, inputs, tell, bones.settings().bnw_window, bones.settings().bnw_wake_retry)
}

/// The watch under the bounds given: the tick re-reads `rows` at its start, when one of `inputs` (the union's ledgers and
/// route index, the native record) moves, and when an owed row reaches its window; `tell` carries the wake.
pub fn mount_with(bones: &Bones, rows: Rows, inputs: Vec<PathBuf>, tell: Tell, window: Duration, retry: Duration) -> Result<Clause, String> {
    let mut held = Watch { window: window.as_secs_f64(), ..Watch::default() };
    held.keep_at(bones.state_root().join(&bones.settings().bnw_owed_file));
    let watch: Held = Arc::new(Mutex::new(held));
    let job = |tick, opener, cursors| Box::new(Job { watch: Arc::clone(&watch), tick, opener, cursors });
    let mount = |inputs, at_start, doc: &str, body| Mount { inputs, due_in: None, at_start, doc: doc.into(), body };
    let ground = Arc::clone(&watch);
    bones.remedy(REMEDY, true, Box::new(move |b: &Breach| match b.args["row"].as_str() {
        Some(row) => wake(&ground, row, &tell, retry),
        None => Answer::Done("not woken: no row id".into()),
    }))?;
    let doc = "rows marked with a bnw-override ref and whether each is live [--all]";
    bones.project("bnw", 4, mount(Vec::new(), false, doc, job(None, None, BTreeMap::new())))?;
    let (sub, subs) = (job(None, Some(bones.opener()), BTreeMap::new()), vec![Input::Job(TICK.into())]);
    bones.mount(SUB, mount(subs, false, "each RED bnw row opens bnw-live/<row> on its holder", sub))?;
    let cursors: BTreeMap<PathBuf, JsonlCursor> = inputs.iter().map(|p| (p.clone(), JsonlCursor::default())).collect();
    let (tick, files) = (job(Some((rows, Vec::new())), None, cursors), inputs.into_iter().map(Input::File).collect());
    bones.mount(TICK, mount(files, true, "the task union's bnw-override rows", tick))?;
    Ok(Arc::new(move |now| hold(&watch).phrase(now)))
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn tick_does_not_panic_on_huge_future_kept_timestamp() {
        let mut watch = Watch {
            window: 3600.0,
            ..Watch::default()
        };
        watch.owed_at.insert("task/1".to_owned(), 1e30);
        let mut row = Row::new();
        row.insert("status".to_owned(), json!("open"));
        row.insert("refs".to_owned(), json!([REF]));
        let mut map = BTreeMap::new();
        map.insert("task/1".to_owned(), Arc::new(row));
        let rows: Rows = Arc::new(move || Ok(Arc::new(map.clone())));
        let mut job = Job {
            watch: Arc::new(Mutex::new(watch)),
            tick: Some((rows, Vec::new())),
            opener: None,
            cursors: BTreeMap::new(),
        };
        let mut ctx = Ctx::for_test(UNIX_EPOCH + Duration::from_secs(1000));
        assert!(matches!(job.run(&mut ctx), Outcome::Changed | Outcome::Unchanged));
    }
}
