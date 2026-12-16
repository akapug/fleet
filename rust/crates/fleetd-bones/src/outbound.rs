//! The outbound trio (gen3 `fleetd/bones/outbound.py`, census duty 9): an `[ACT]` a seat sent that its target neither
//! answered nor acked past its due DMs the SENDER, with the target's live state as fleet already reads it.
//!
//!   projection `outbound` (`q:outbound`)   folds the kernel's own ring: `outbound.asked`/`outbound.answered` from
//!                                          duty 8's `chat-asks` source, `seat.health`/`seat.idle`/`seat.width` from
//!                                          the seat passes. Gen3 fed the projection synchronously inside `kernel.emit`;
//!                                          here the ring is the same log, drained on the emitter jobs' `Changed`, on
//!                                          `Bones::emit`'s `event:` inputs, and on a `bones.poll_s` re-arm (gen3's
//!                                          per-pass fold cadence). `fleet q outbound [--seat S]`.
//!   subscription `outbound-watch`          each (ask, target) at its latest due window opens obligation
//!                                          `outbound/<ask>/<target>/<n>` on the sender, due at once; it discharges when
//!                                          the target is no longer owed in the sender's own pending view
//!                                          (`owed_pairs`). A due that passed before this resident read it is counted,
//!                                          never DMed: a start is no storm.
//!   remedy `outbound-dm` (idempotent)      the one DM line (gen3 `dm_text`), keyed `bones/<obligation id>` so a retry
//!                                          writes nothing new; an undelivered DM answers `Retry` and the obligation
//!                                          stays open.
//!
//! Two readers gen3 bound stay parameters so the front owns the chat seams (this crate holds no fleetd-chat dep):
//! `owed(sender)` is the sender's `pending.owed_pairs`, `last_rows()` the chat-asks source's last-post map (unbound
//! until duty 8 lands `timer:kernel:source:chat-asks`; the live state then says "last row UNKNOWN", as gen3 does when
//! the source did not read). `send_reader`/`alive` are the handles `pending.bind_send_state` and the spawn guard's
//! `capacity.bind_live` take.

use crate::bnw::Tell;
use crate::clock::{hold, now_system_time, Body, Ctx, Input, Mount, Outcome, Shared};
use crate::kernel::{clock_hm, secs, Answer, Breach, Discharge, Obligation};
use crate::work_passes::{
    clock_day_hm, outbound_dm_text, outbound_due_now, outbound_remember_send,
    outbound_schedule, outbound_send_state, IdleReading, OutboundAsk, OutboundConfig, OutboundState, PaneReading,
    SendSample,
};
use crate::{Bones, Opener};
use fleetd_infra::time::age_m_hm;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

const KIND: &str = "outbound.asked";
const ANSWERED: &str = "outbound.answered";
const PREFIX: &str = "outbound/";
const REMEDY: &str = "outbound-dm";
/// The projection's job id (`fleet q outbound` reaches it through `q::projection`).
const PROJECTION: &str = "q:outbound";
const SUB: &str = "timer:kernel:sub:outbound-watch";
/// The ring's event emitters this fold subscribes to, as jobs (duty5.jsonl rows; unmounted ones simply never fire).
const SOURCE_CHAT_ASKS: &str = "timer:kernel:source:chat-asks";
const TICK_SEAT_HEALTH: &str = "timer:kernel:tick:seat-health";
const TICK_IDLE_SEAT: &str = "timer:kernel:tick:idle-seat";
/// The event types the projection folds (gen3 `kernel.project("outbound", ..., (KIND, ANSWERED, ...))`).
const TYPES: [&str; 5] = [KIND, ANSWERED, "seat.health", "seat.idle", "seat.width"];

/// `owed(sender)` -> ({(ask id, folded target): state}, why): the sender's own pending view
/// (fleetd-chat `pending.owed_pairs`; gen3 chatread/pendingview.py).
pub type Owed = Arc<dyn Fn(&str) -> (BTreeMap<(String, String), String>, Option<String>) + Send + Sync>;
/// `read()` -> {folded seat: (row time, room)} off the chat-asks source; Err is "the chat rooms did not read".
pub type LastRows = Arc<dyn Fn() -> Result<BTreeMap<String, (f64, Option<String>)>, String> + Send + Sync>;
/// `pending.bind_send_state`'s reader shape (fleetd_chat::pending::SendStateFn is the same type).
pub type SendReader = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// gen3's `pk.setting_or` over `<root>/settings.json`, read live each call (the clock's `Settings` is read once at
/// start; outbound's knobs are live in gen3, and a file that does not read is every default).
fn values(root: &Path) -> Map<String, Value> {
    // fail-open-allow: gen3's pk.setting_or answers every default when the file does not read, so an absent or bad settings.json is all defaults, never an error that stops the watch.
    std::fs::read(root.join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

struct Knobs {
    config: OutboundConfig,
    poll_s: f64,
}

fn knobs(root: &Path) -> Knobs {
    let v = values(root);
    let num = |k: &str, d: f64| v.get(k).and_then(Value::as_f64).unwrap_or(d);
    let flag = |k: &str, d: bool| v.get(k).and_then(Value::as_bool).unwrap_or(d);
    Knobs {
        config: OutboundConfig {
            enabled: flag("bones.outbound.enabled", true),
            due_min: num("bones.outbound.due_min", 60.0),
            min_window_min: num("bones.outbound.min_window_min", 15.0),
            reminders: num("bones.outbound.reminders", 3.0).max(0.0) as u32,
            horizon_hours: num("bones.outbound.horizon_hours", 24.0),
            refused_min: num("bones.outbound.refused_min", 2.0).max(0.0) as u64,
        },
        // gen3's kernel pump interval (`setting("bones.poll_s")`, default 60): the fold's re-arm and the sub's
        // evaluation cadence, and twice it bounds a "late read" (a due that passed before this resident read it).
        poll_s: {
            let raw = num("bones.poll_s", 60.0);
            if raw.is_finite() { raw.clamp(0.05, crate::clock::MAX_DURATION_S) } else { 60.0 }
        },
    }
}

fn opt_str(d: &Value, k: &str) -> Option<String> {
    d.get(k).and_then(Value::as_str).map(str::to_string)
}

fn strs(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default()
}

/// gen3 `make_apply`: fold one ring event into the projection state. `at` is the event's own instant.
fn apply(state: &mut OutboundState, etype: &str, at: f64, d: &Value, horizon_hours: f64) {
    match etype {
        KIND => {
            let Some(id) = d.get("id").and_then(Value::as_str) else { return };
            if state.asks.contains_key(id) {
                return;
            }
            let rec = OutboundAsk {
                id: id.into(),
                from: opt_str(d, "from").unwrap_or_default(),
                to: strs(d.get("to")),
                room: opt_str(d, "room").unwrap_or_default(),
                dm: d.get("dm").and_then(Value::as_bool).unwrap_or(false),
                head: opt_str(d, "head").unwrap_or_default(),
                due: d.get("due").and_then(Value::as_f64),
                at,
                answered: BTreeMap::new(),
            };
            state.asks.insert(id.into(), rec);
            let cut = at - 2.0 * horizon_hours * 3600.0;
            state.asks.retain(|_, r| r.at >= cut);
        }
        ANSWERED => {
            let (Some(aid), Some(by)) = (
                d.get("ask").and_then(Value::as_str),
                d.get("by").and_then(Value::as_str),
            ) else {
                return;
            };
            if let Some(rec) = state.asks.get_mut(aid) {
                let row = d
                    .get("row")
                    .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
                    .unwrap_or_default();
                rec.answered.insert(by.into(), row);
            }
        }
        "seat.health" => {
            let Some(seat) = d.get("seat").and_then(Value::as_str) else { return };
            let seat = seat.to_lowercase();
            match d.get("sensor").and_then(Value::as_str) {
                Some("api") => outbound_remember_send(
                    state,
                    &seat,
                    SendSample {
                        at,
                        last_ok: d.get("last_ok").and_then(Value::as_f64),
                        count: d.get("count").and_then(Value::as_u64).unwrap_or(0),
                        held: d.get("held").and_then(Value::as_u64).unwrap_or(0),
                        trying_last: d.get("trying_last").and_then(Value::as_f64),
                        since: d.get("since").and_then(Value::as_f64),
                        gates: strs(d.get("gates")),
                        cause: opt_str(d, "cause"),
                        rested: opt_str(d, "rested"),
                        reading: opt_str(d, "reading"),
                    },
                ),
                Some("pane") => {
                    state.pane.insert(
                        seat,
                        PaneReading {
                            at,
                            firing: d.get("firing").and_then(Value::as_bool).unwrap_or(false),
                            reading: opt_str(d, "reading"),
                        },
                    );
                }
                _ => {}
            }
        }
        "seat.idle" => {
            let Some(seat) = d.get("seat").and_then(Value::as_str) else { return };
            state.idle.insert(
                seat.to_lowercase(),
                IdleReading {
                    at,
                    listening: d.get("listening").and_then(Value::as_bool),
                    held: d.get("held").and_then(Value::as_u64),
                },
            );
        }
        "seat.width" => {
            let Some(seat) = d.get("seat").and_then(Value::as_str) else { return };
            let width = match d.get("width") {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Null) | None => None,
                Some(v) => Some(v.to_string()),
            };
            state.width.insert(seat.to_lowercase(), (at, width));
        }
        _ => {}
    }
}

/// gen3 `still_owed`: (state, None) while (ask, target) is owed to the sender, (None, None) once answered or
/// acked, (None, why) when the pending view did not read.
fn still_owed(
    state: &OutboundState,
    owed: &Option<Owed>,
    sender: &str,
    aid: &str,
    target: &str,
) -> (Option<String>, Option<String>) {
    if let Some(rec) = state.asks.get(aid) {
        if rec.answered.contains_key(target) {
            return (None, None);
        }
    }
    let Some(owed) = owed else {
        return (None, Some("no pending reader is bound".into()));
    };
    let (pairs, why) = owed(sender);
    let st = pairs.get(&(aid.to_string(), target.to_string())).cloned();
    if st.is_some() || why.is_none() {
        (st, None)
    } else {
        (None, why)
    }
}

/// gen3 `live_state`: the target's live state as fleet already reads it, one clause a source; a source that did
/// not read says UNKNOWN.
fn live_state(
    state: &OutboundState,
    seat: &str,
    now: f64,
    read_rows: &Option<LastRows>,
    refused_min: u64,
) -> String {
    let seat = seat.to_lowercase();
    let mut out = vec![outbound_send_state(state, &seat, now, refused_min).1];
    match state.pane.get(&seat) {
        None => out.push("pane UNKNOWN (no seat-health pane reading)".into()),
        Some(p) => out.push(format!(
            "pane {} (read {})",
            p.reading
                .clone()
                .unwrap_or_else(|| if p.firing { "broken".into() } else { "ok".into() }),
            clock_hm(Some(p.at))
        )),
    }
    match state.idle.get(&seat) {
        Some(i) if i.listening.is_some() => out.push(format!(
            "{}, {} row(s) held (read {})",
            if i.listening == Some(true) { "Listening" } else { "not Listening" },
            i.held.map_or_else(|| "?".into(), |h| h.to_string()),
            clock_hm(Some(i.at))
        )),
        _ => out.push("seat state UNKNOWN (no idle-seat reading)".into()),
    }
    match state.width.get(&seat) {
        None => out.push("lanes UNKNOWN (no width reading)".into()),
        Some((_, w)) => out.push(format!("lanes {}", w.clone().unwrap_or_else(|| "UNKNOWN".into()))),
    }
    // gen3 `got = read_rows().get(seat)`, False on a raise: unread is UNKNOWN, absent is "no row ... since this
    // resident started", a row is its age and room.
    enum Got {
        Unread,
        Absent,
        Row(f64, Option<String>),
    }
    let got = match read_rows {
        None => Got::Unread,
        Some(read) => match read() {
            Err(_) => Got::Unread,
            Ok(rows) => match rows.get(&seat) {
                None => Got::Absent,
                Some((t, room)) => Got::Row(*t, room.clone()),
            },
        },
    };
    out.push(match got {
        Got::Unread => "last row UNKNOWN (the chat rooms did not read)".into(),
        Got::Absent => "no row of it read since this resident started".into(),
        Got::Row(t, room) => format!(
            "last row {} ago in {}",
            age_m_hm(now - t),
            room.map(|r| format!("#{r}")).unwrap_or_else(|| "?".into())
        ),
    });
    out.join("; ")
}

/// gen3 `query`: `fleet q outbound [--seat SENDER]`.
fn query(state: &OutboundState, args: &[String], now: f64, k: &Knobs) -> Vec<String> {
    let seat = args
        .iter()
        .position(|a| a == "--seat")
        .and_then(|i| args.get(i + 1))
        .map(|s| s.to_lowercase());
    let mut rows: Vec<&OutboundAsk> = state
        .asks
        .values()
        .filter(|r| seat.as_ref().is_none_or(|s| r.from.to_lowercase() == *s))
        .collect();
    rows.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut lines = vec![format!(
        "outbound [ACT] asks watched{}: {} (DMed to the sender {}m after the ask unless it names its due, while \
         `fleet chat pending` still lists the target)",
        seat.as_ref().map(|s| format!(" (sent by @{s})")).unwrap_or_default(),
        rows.len(),
        k.config.due_min.trunc() as i64
    )];
    for r in rows.iter().skip(rows.len().saturating_sub(60)) {
        let (first, _w) = outbound_schedule(r, &k.config);
        let head: String = r.head.chars().take(90).collect();
        lines.push(format!(
            "  {} {} @{} -> {}  due {}: {}",
            clock_day_hm(Some(r.at)),
            r.id,
            r.from,
            r.to.iter().map(|t| format!("@{t}")).collect::<Vec<_>>().join(","),
            clock_hm(Some(first)),
            head
        ));
    }
    for s in state.send.keys() {
        let (flag, words) = outbound_send_state(state, s, now, k.config.refused_min);
        if flag == Some("cannot") {
            lines.push(format!("  @{s} {words}"));
        }
    }
    lines
}

/// The projection's fold state plus the sub's first-pass instant (gen3 `first = {}` in `mount`).
#[derive(Default)]
struct Record {
    state: OutboundState,
    /// The ring seq already folded (events at or below it are seen).
    seq: u64,
    /// The sub's first run: a due before it was read at a start, never live (`late_read`).
    first: Option<f64>,
}

/// `q:outbound`: drains the kernel ring's subscribed events into `Record.state` and answers `fleet q outbound`.
struct Fold {
    shared: Arc<Shared>,
    record: Arc<Mutex<Record>>,
    root: PathBuf,
}

impl Body for Fold {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        // gen3's pump folded every pass; the ring drain re-arms on the same cadence so an emitter that does not
        // propagate `Changed` (seat.width's ad-hoc emits) is still folded.
        let k = knobs(&self.root);
        ctx.wake_in(crate::clock::safe_duration_secs(k.poll_s));
        let mut rec = hold(&self.record);
        let cursor = rec.seq;
        let events = {
            let book = hold(&self.shared.book);
            book.ring
                .iter()
                .filter(|e| e.seq > cursor)
                .cloned()
                .collect::<Vec<_>>()
        };
        let mut folded = 0usize;
        for e in &events {
            if TYPES.contains(&e.etype.as_str()) {
                folded += 1;
            }
            apply(&mut rec.state, &e.etype, secs(e.at), &e.data, k.config.horizon_hours);
            rec.seq = e.seq;
        }
        if folded > 0 { Outcome::Changed } else { Outcome::Unchanged }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let rec = hold(&self.record);
        let k = knobs(&self.root);
        Some(query(&rec.state, args, secs(now_system_time()), &k))
    }
}

/// `timer:kernel:sub:outbound-watch`: evaluates `due_now` on the projection's changes, on its next due, and on the
/// pump cadence; opens one obligation per (ask, target, reminder window), idempotent per id.
struct Watch {
    record: Arc<Mutex<Record>>,
    opener: Opener,
    owed: Option<Owed>,
    pending_inputs: Vec<Input>,
    root: PathBuf,
}

impl Watch {
    /// gen3 `answered`: discharge when `still_owed` clears; an unread pending view is not a discharge.
    fn discharge(&self, aid: &str, target: &str, sender: &str) -> Discharge {
        let (record, owed) = (Arc::clone(&self.record), self.owed.clone());
        let (aid, target, sender) = (aid.to_string(), target.to_string(), sender.to_string());
        Box::new(move |_| {
            let p = hold(&record);
            let (got, why) = still_owed(&p.state, &owed, &sender, &aid, &target);
            if let Some(why) = why {
                return Err(why);
            }
            Ok(got.is_none().then(|| format!("@{target} answered or acked it")))
        })
    }
}

fn instant(at: f64) -> SystemTime {
    crate::clock::safe_system_time(at)
}

impl Body for Watch {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let k = knobs(&self.root);
        let (rows, wake) = {
            let mut rec = hold(&self.record);
            let first = *rec.first.get_or_insert(now);
            let (items, wake) = outbound_due_now(&rec.state, now, &k.config);
            let late_cut = first - 2.0 * k.poll_s;
            let rows: Vec<(String, String, u32, f64, String, f64, bool)> = items
                .into_iter()
                .filter_map(|(aid, target, n, at)| {
                    rec.state.asks.get(&aid).map(|r| {
                        (aid, target, n, at, r.from.clone(), r.at, at < late_cut)
                    })
                })
                .collect();
            (rows, wake)
        };
        // The next due, capped at the pump cadence (gen3 evaluated the subscription every pass).
        let until = wake.map_or(k.poll_s, |w| (w - now).min(k.poll_s).max(0.0));
        ctx.wake_in(crate::clock::safe_duration_secs(until + 0.001));
        let mut failed = Vec::new();
        for (aid, target, n, at, from, ask_at, late) in rows {
            let ob = Obligation {
                id: format!("{PREFIX}{aid}/{target}/{n}"),
                owner: from.clone(),
                deadline: instant(at),
                remedy: REMEDY.into(),
                args: json!({"seat": from, "ask": aid, "target": target, "n": n, "late_read": late}),
                why: format!(
                    "[ACT] {aid} to @{target} at {}, unanswered at its due",
                    clock_hm(Some(ask_at))
                ),
                keep_breached: false,
                revisable: None,
                inputs: self
                    .pending_inputs
                    .iter()
                    .cloned()
                    .chain(std::iter::once(Input::Job(PROJECTION.into())))
                    .collect(),
                discharge: self.discharge(&aid, &target, &from),
            };
            if let Err(e) = self.opener.obligate(ob) {
                failed.push(format!("{aid}/{target}/{n}: {e}"));
            }
        }
        if failed.is_empty() { Outcome::Unchanged } else { Outcome::Failed(failed.join("; ")) }
    }
}

/// gen3 `dm`: the one DM line; `late_read` and already-answered asks are counted, never sent; an undelivered DM
/// is a `Retry` (gen3's default 60 s re-arm).
fn dm(
    record: &Arc<Mutex<Record>>,
    owed: &Option<Owed>,
    tell: &Tell,
    last_rows: &Option<LastRows>,
    root: &Path,
    b: &Breach,
) -> Answer {
    let a = b.args;
    if a.get("late_read").and_then(Value::as_bool).unwrap_or(false) {
        return Answer::Done(
            "not sent: its due passed before this resident read it (a start or a backfill)".into(),
        );
    }
    let (seat, ask, target) = (
        a["seat"].as_str().unwrap_or("").to_string(),
        a["ask"].as_str().unwrap_or("").to_string(),
        a["target"].as_str().unwrap_or("").to_string(),
    );
    let n = a["n"].as_u64().unwrap_or(0) as u32;
    let now = secs(now_system_time());
    let (text, word) = {
        let p = hold(record);
        let Some(rec) = p.state.asks.get(&ask) else {
            return Answer::Done("not sent: the ask left the record".into());
        };
        let (got, why) = still_owed(&p.state, owed, &seat, &ask, &target);
        if got.is_none() && why.is_none() {
            return Answer::Done(format!("not sent: @{target} answered or acked it"));
        }
        let word = match got.as_deref() {
            Some("sent") => "SENT-not-SEEN".to_string(),
            Some("seen") => "SEEN-not-ACTED".to_string(),
            Some("baselined") => "BASELINED, posted before it joined".to_string(),
            _ => format!(
                "answer state UNKNOWN: {}",
                why.clone().or(got.clone()).unwrap_or_default()
            ),
        };
        let live = live_state(&p.state, &target, now, last_rows, knobs(root).config.refused_min);
        let text = outbound_dm_text(rec, &target, &word, &age_m_hm(now - rec.at), &live, n);
        (text, word)
    };
    // gen3's `Reused` arm collapses here: the keyed machine row already on disk answers Ok, and the obligation
    // is idempotent, so a re-run writes nothing new either way.
    match tell(&seat, &text, &format!("bones/{}", b.id)) {
        Ok(()) => Answer::Done(format!("DMed @{seat}: @{target} {word}")),
        Err(why) => Answer::Retry {
            why: format!("DM undelivered: {why}"),
            after: Duration::from_secs(60),
        },
    }
}

/// What `mount` hands back: the fold's readers the front binds into duty 9's pending view and the spawn guard.
pub struct Outbound {
    record: Arc<Mutex<Record>>,
    root: PathBuf,
}

impl Outbound {
    /// `send_reader` (gen3 outbound.py:371): the CANNOT SEND or HELD clause for `seat`, None when it reads neither.
    /// Bind with `fleetd_chat::pending::bind_send_state`.
    pub fn send_reader(&self) -> SendReader {
        let (record, root) = (Arc::clone(&self.record), self.root.clone());
        Arc::new(move |seat: &str| {
            let k = knobs(&root);
            let p = hold(&record);
            let (flag, words) =
                outbound_send_state(&p.state, seat, secs(now_system_time()), k.config.refused_min);
            flag.map(|_| words)
        })
    }
}

/// Mount the trio on `bones` (gen3 `mount(kernel, owed)`): the remedy first — gen3's `obligate` refuses an
/// obligation naming an unmounted remedy — then the projection, then the subscription. `tell` is duty 9's keyed
/// machine DM (`landtell::bones`); `pending_inputs` are the chat-store directories the discharge re-reads.
pub fn mount(
    bones: &Bones,
    owed: Option<Owed>,
    tell: Tell,
    last_rows: Option<LastRows>,
    pending_inputs: Vec<Input>,
) -> Result<Outbound, String> {
    let record = Arc::new(Mutex::new(Record::default()));
    let root = bones.state_root().to_path_buf();
    let (r, o, t, l, roots) = (
        Arc::clone(&record),
        owed.clone(),
        Arc::clone(&tell),
        last_rows.clone(),
        root.clone(),
    );
    bones.remedy(
        REMEDY,
        true,
        Box::new(move |b: &Breach| dm(&r, &o, &t, &l, &roots, b)),
    )?;
    let inputs: Vec<Input> = TYPES
        .iter()
        .map(|t| Input::Event((*t).to_string()))
        .chain([
            Input::Job(SOURCE_CHAT_ASKS.into()),
            Input::Job(TICK_SEAT_HEALTH.into()),
            Input::Job(TICK_IDLE_SEAT.into()),
        ])
        .collect();
    bones.project(
        "outbound",
        9,
        Mount {
            inputs,
            due_in: None,
            at_start: true,
            doc: "[ACT] asks a seat sent, watched for silence past their due, and seats that cannot send [--seat S]"
                .into(),
            body: Box::new(Fold {
                shared: Arc::clone(&bones.shared),
                record: Arc::clone(&record),
                root: root.clone(),
            }),
        },
    )?;
    bones.mount(
        SUB,
        Mount {
            inputs: vec![Input::Job(PROJECTION.into())],
            due_in: None,
            at_start: true,
            doc: "each (ask, target) past its due opens outbound/<ask>/<target>/<n> on its sender, again once per \
                  due window up to bones.outbound.reminders"
                .into(),
            body: Box::new(Watch {
                record: Arc::clone(&record),
                opener: bones.opener(),
                owed,
                pending_inputs,
                root: root.clone(),
            }),
        },
    )?;
    Ok(Outbound { record, root })
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use crate::clock::Book;
    use crate::settings::Settings;
    use std::collections::{BTreeSet, HashMap, VecDeque};
    use std::sync::Condvar;
    use std::time::Instant;

    struct ScratchDir(PathBuf);
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn instant_does_not_panic_on_huge_or_infinite_epochs() {
        for bad in [1e30_f64, 1e19_f64, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -5.0] {
            let _ = instant(bad);
        }
        assert_eq!(instant(f64::NAN), std::time::UNIX_EPOCH);
        assert!(instant(1_700_000_000.0) > std::time::UNIX_EPOCH);
    }

    #[test]
    fn fold_run_does_not_panic_on_huge_poll_s_setting() {
        let dir = std::env::temp_dir().join(format!("fleetd-bones-outbound-poll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = ScratchDir(dir.clone());
        std::fs::write(dir.join("settings.json"), r#"{"bones.poll_s": 1e30}"#).unwrap();

        let waiter = fleetd_infra::wait::Waiter::new(4096).unwrap();
        let shared = Arc::new(Shared {
            settings: Settings::defaults(),
            book: Mutex::new(Book {
                jobs: BTreeMap::new(),
                inputs: BTreeMap::new(),
                ring: VecDeque::new(),
                seq: 0,
                wakeups: 0,
                runs: 0,
                clock_tid: None,
                started: Instant::now(),
                rested_at: Instant::now(),
                rest_cpu_from: None,
                error: None,
                running: BTreeSet::new(),
            }),
            idle: Condvar::new(),
            bodies: Mutex::new(HashMap::new()),
            commands: Mutex::new(Vec::new()),
            waker: waiter.waker(),
            pass_records: Mutex::new(VecDeque::new()),
            muted: false,
            warming: std::sync::atomic::AtomicBool::new(false),
        });
        let mut fold = Fold {
            shared,
            record: Arc::new(Mutex::new(Record::default())),
            root: dir,
        };
        let mut ctx = Ctx::for_test(std::time::UNIX_EPOCH);
        assert!(matches!(fold.run(&mut ctx), Outcome::Unchanged));
    }
}
