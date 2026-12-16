//! A Listening seat with room and unclaimed rows beside it is woken once, carrying those rows (gen3 fleetd/bones/idleseat.py
//! `mount` and idleseatread.py `reading`, task/11949).
//!
//!   tick `idle-seat`        every `bones.idleseat.look_s`: each registered seat's state verdict, project and role (duty 2),
//!                           its held and oldest unclaimed rows of its project (the task rows, one index a pass), as
//!                           `seat.idle`; then, when a seat is idle, its free lanes (duty 10's headroom) and the rows a
//!                           wake would name, as the brief.
//!   projection `idle-seat`  `fleet q idle-seat`: each seat Listening with zero claimed rows, its role, since when.
//!   sub `idle-seat-wake`    each such worker seat past `bones.idleseat.after_min` with room and a row to name opens
//!                           `idle-seat/<seat>@<since>` on itself, due at once, once per empty stretch.
//!   remedy `idle-seat-wake` the seat's one DM; each stale claim offered beside it tells its holder in one line.
//!
//! Gen3 reads the offered rows off `queue_pull.plan()`'s board-ordered items; here they are the same open rows read off the
//! task rows, so stale claims come in row-id order, not the board's.

use super::{secs, values, Rows, Tell};
use fleetd_bones::clock::{hold, Body, Ctx, Input, Mount, Outcome};
use fleetd_bones::kernel::{Answer, Breach, Obligation};
use fleetd_bones::seat_passes::format_span;
use fleetd_bones::seat_passes::lifecycle::{idleseat_wake_text, IdleIndex, IdleSeatState, IDLE_SEAT_PREFIX};
use fleetd_bones::{Bones, Opener};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// The width half of the same pass (gen3 idleseat.py:437-441), run by the front when duty 10's sensor is mounted.
pub type Half = Arc<dyn Fn(&mut Ctx) -> Outcome + Send + Sync>;

pub const TICK: &str = "timer:kernel:tick:idle-seat";
pub const SUB: &str = "timer:kernel:sub:idle-seat-wake";
pub const REMEDY: &str = "idle-seat-wake";
const LISTENING: &str = "Listening";
const UNKNOWN: &str = "Unknown";

/// One registered seat as duty 2 reads it: its state word (`Listening`, `Unknown`, ...) or why it did not read, and its
/// record's project and role (None: did not read, never a guess).
pub struct SeatFacts {
    pub state: Result<String, String>,
    pub project: Option<String>,
    pub role: Option<String>,
}

/// Every registered seat's facts; Err: the register did not read (no seat is read this pass).
pub type Seats = Arc<dyn Fn() -> Result<BTreeMap<String, SeatFacts>, String> + Send + Sync>;
/// Each seat's free lanes (duty 10's capacity headroom, gen3 `capacity.headroom`); Err: UNKNOWN, so no seat has room.
pub type Headroom = Arc<dyn Fn() -> Result<BTreeMap<String, Option<i64>>, String> + Send + Sync>;
/// Clock source returning Unix epoch seconds (`None` uses the kernel/system clock).
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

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
}

impl Knobs {
    fn of(v: &Map<String, Value>) -> Result<Knobs, String> {
        use crate::settings::{count, number, switch};
        let hours = number(v, "task.stale_claim_h", 2.0, 0.0, 168.0)?;
        Ok(Knobs {
            enabled: switch(v, "bones.idleseat.enabled", true)?,
            after_min: count(v, "bones.idleseat.after_min", 5, 1, 1440)?,
            look_s: count(v, "bones.idleseat.look_s", 60, 10, 3600)? as f64,
            row_limit: count(v, "bones.idleseat.row_limit", 5, 1, 50)? as usize,
            stale_s: (hours > 0.0).then_some(hours * 3600.0),
            retry_s: number(v, "bones.idleseat.retry_s", 60.0, 1.0, 86_400.0)?,
        })
    }

    fn fresh(&self, at: f64, now: f64) -> bool {
        now - at < self.look_s * 3.0
    }
}

/// gen3 `_not_a_build_slot`: a RECORDED role that is not `worker`. An unrecorded role is no known non-worker.
fn not_a_build_slot(role: Option<&str>) -> bool {
    role.map(str::trim).is_some_and(|r| !r.is_empty() && !r.eq_ignore_ascii_case("worker"))
}

/// The last plan answer: when, and per seat the unclaimed rows and stale claims a wake would name.
#[derive(Default)]
struct Brief {
    at: f64,
    rows: BTreeMap<String, Vec<String>>,
    stale: BTreeMap<String, Vec<(String, String, f64)>>,
}

#[derive(Default)]
struct Watch {
    proj: IdleSeatState,
    brief: Option<Brief>,
}

type Held = Arc<Mutex<Watch>>;

struct Tick {
    watch: Held,
    seats: Seats,
    rows: Rows,
    headroom: Headroom,
    root: PathBuf,
    half: Option<Half>,
    clock: Option<Clock>,
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = now_secs(self.clock.as_ref(), ctx.now);
        let k = match Knobs::of(&values(&self.root)) {
            Ok(k) => k,
            Err(why) => return Outcome::Failed(why),
        };
        ctx.wake_in(super::safe_duration(k.look_s));
        if !k.enabled {
            return Outcome::Unchanged;
        }
        let seats = (self.seats)().unwrap_or_default();
        let index = (self.rows)().ok().map(|rows| IdleIndex::build_maps(&rows, k.stale_s.is_some()));
        let mut idle = Vec::new();
        let mut w = hold(&self.watch);
        for (seat, facts) in &seats {
            let state = match &facts.state {
                Ok(s) if s != UNKNOWN => s,
                _ => continue, // unread: no evidence either way
            };
            let (held, rows, why) = match &index {
                Some(ix) => {
                    let (held, rows) = ix.unclaimed(seat, k.row_limit, facts.project.as_deref());
                    (Some(held), rows, None)
                }
                None => (None, Vec::new(), Some("the task fold answered nothing")),
            };
            let listening = state == LISTENING;
            if listening && held == Some(0) {
                idle.push(seat.clone());
            }
            let data = json!({"seat": seat, "listening": listening, "held": held, "rows": rows, "why": why,
                "project": facts.project, "role": facts.role, "after_s": k.after_min as f64 * 60.0, "fresh_s": k.look_s * 3.0});
            w.proj.apply(now, &data);
            ctx.emit("seat.idle", &format!("{seat}@{}", (now * 1e6).round() as i64), data);
        }
        w.brief = None;
        // Filter to build-slot candidates before reading headroom: when no worker seat is idle, skip
        // the planner headroom read entirely (avoiding eager tuple evaluation on every tick).
        let candidates: Vec<String> = idle
            .into_iter()
            .filter(|seat| !not_a_build_slot(seats[seat].role.as_deref()))
            .collect();
        if let Some(ix) = index.as_ref().filter(|_| !candidates.is_empty()) {
            if let Ok(room) = (self.headroom)() {
                let mut brief = Brief { at: now, ..Brief::default() };
                for seat in candidates {
                    let facts = &seats[&seat];
                    if !room.get(&seat).copied().flatten().is_some_and(|f| f > 0) {
                        continue;
                    }
                    let (_, mine) = ix.unclaimed(&seat, k.row_limit, facts.project.as_deref());
                    let theirs = ix.stale_claims(&seat, k.row_limit, facts.project.as_deref(), k.stale_s.map(|s| now - s));
                    if !mine.is_empty() {
                        brief.rows.insert(seat.clone(), mine);
                    }
                    if !theirs.is_empty() {
                        brief.stale.insert(seat, theirs);
                    }
                }
                w.brief = Some(brief);
            }
        }
        drop(w);
        match &self.half {
            Some(half) => match half(ctx) {
                Outcome::Failed(why) => Outcome::Failed(why),
                _ => Outcome::Changed,
            },
            None => Outcome::Changed,
        }
    }
}

/// gen3 `wake_why`: how long the seat has read empty, from its stretch's `since` (microseconds).
fn wake_why(seat: &str, since_us: i64, now: f64) -> String {
    format!("{seat} has read Listening with zero claimed rows and a free lane for {} min", ((now - since_us as f64 / 1e6) / 60.0).floor())
}

/// gen3 `holder_key`: the chat key of a stale row's holder line, per row and progress stamp.
fn holder_key(rid: &str, at: f64) -> String {
    format!("bones/stale-claim/{rid}@{}", at.round() as i64)
}

/// gen3 `stale_owner_text`: the one line a stale row's holder reads.
fn stale_owner_text(owner: &str, rid: &str, seat: &str, at: f64, now: f64) -> String {
    format!("[FYI] @{owner} {rid} shows no progress from you for {} (task.stale_claim_h), so fleet offered it to {seat}, which is \
        idle with a free lane. Keep it by acting on it (a comment or step on the row), or hand it: `fab task handoff {rid} {seat} \
        --because ...`.", format_span(now - at))
}

struct Wake {
    watch: Held,
    opener: Opener,
    root: PathBuf,
    clock: Option<Clock>,
}

impl Body for Wake {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = now_secs(self.clock.as_ref(), ctx.now);
        let k = match Knobs::of(&values(&self.root)) {
            Ok(k) if k.enabled => k,
            Ok(_) => return Outcome::Unchanged,
            Err(why) => return Outcome::Failed(why),
        };
        let wait = k.after_min as f64 * 60.0;
        let (mut due, mut next) = (Vec::new(), None::<f64>);
        {
            let w = hold(&self.watch);
            let Some(brief) = w.brief.as_ref().filter(|b| k.fresh(b.at, now)) else { return Outcome::Unchanged };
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
                        // The seat's own reply turn is not the stretch ending (task/11949): a carried stretch keeps it open.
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
        if failed.is_empty() { Outcome::Unchanged } else { Outcome::Failed(failed.join("; ")) }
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

/// gen3 `wake`: the seat's DM (an undelivered one retries), then one line to each offered stale row's holder.
fn wake(root: &std::path::Path, tell: &Tell, clock: Option<&Clock>, b: &Breach) -> Answer {
    let retry = super::safe_duration(Knobs::of(&values(root)).map_or(60.0, |k| k.retry_s));
    let words = |k: &str| -> Vec<String> {
        b.args.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
    };
    let rows = words("rows");
    let stale: Vec<(String, String, f64)> = b.args.get("stale").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|s| Some((s.get(0)?.as_str()?.to_owned(), s.get(1)?.as_str()?.to_owned(), s.get(2)?.as_f64()?))).collect();
    if rows.is_empty() && stale.is_empty() {
        return Answer::Done("nothing to hand it: no unclaimed or stale-claimed row was read beside it".into());
    }
    let seat = b.args.get("seat").and_then(Value::as_str).unwrap_or("");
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

/// Mount the projection, the tick, the subscription and the remedy (gen3 `idleseat.mount`).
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
    let watch: Held = Arc::default();
    let root = bones.state_root().to_path_buf();
    let mount = |inputs, at_start, doc: &str, body: Box<dyn Body>| Mount { inputs, due_in: None, at_start, doc: doc.into(), body };
    let home = root.clone();
    let remedy_clock = clock.clone();
    bones.remedy(REMEDY, true, Box::new(move |b: &Breach| wake(&home, &tell, remedy_clock.as_ref(), b)))?;
    let doc = "seats Listening with zero claimed rows, and the oldest rows each could take";
    let reader: crate::books::BookReader = {
        let (watch, clock) = (Arc::clone(&watch), clock.clone());
        Arc::new(move |_args: &[String]| hold(&watch).proj.query(now_secs(clock.as_ref(), std::time::SystemTime::now())))
    };
    crate::books::register(bones.state_root(), "idle-seat", &reader);
    bones.project("idle-seat", 8, mount(Vec::new(), false, doc, Box::new(Query(reader))))?;
    let sub = Wake { watch: Arc::clone(&watch), opener: bones.opener(), root: root.clone(), clock: clock.clone() };
    bones.mount(SUB, mount(vec![Input::Job(TICK.into())], false, "each idle worker seat with room and rows opens idle-seat/<seat>@<since>", Box::new(sub)))?;
    let tick = Tick { watch, seats, rows, headroom, root, half, clock };
    bones.mount(TICK, mount(Vec::new(), true, "each seat's state, held rows and the rows it could take, every bones.idleseat.look_s", Box::new(tick)))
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
            Ok(BTreeMap::from([("idle-seat".to_owned(), Some(2)), ("busy-seat".to_owned(), Some(2))]))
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
        let sub = Wake { watch: held, opener: bones.opener(), root: dir.clone(), clock: None };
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
}
