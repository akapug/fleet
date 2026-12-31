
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
use std::time::Duration;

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
const TYPES: [&str; 5] = [KIND, ANSWERED, "seat.health", "seat.idle", "seat.width"];

pub type Owed = Arc<dyn Fn(&str, &str, &str) -> (Option<String>, Option<String>) + Send + Sync>;
/// `read()` -> {folded seat: (row time, room)} off the chat-asks source; Err is "the chat rooms did not read".
pub type LastRows = Arc<dyn Fn() -> Result<BTreeMap<String, (f64, Option<String>)>, String> + Send + Sync>;
/// `pending.bind_send_state`'s reader shape (fleetd_chat::pending::SendStateFn is the same type).
pub type SendReader = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

fn values(root: &Path) -> Map<String, Value> {
    std::fs::read(root.join("settings.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Optional timing overrides for tests (`due_min` defaults to 60 min, `min_window_min` to 15 min).
#[derive(Clone, Copy, Debug, Default)]
pub struct TimingOverrides {
    pub due_min: Option<f64>,
    pub min_window_min: Option<f64>,
}

const OUTBOUND_DUE_MIN: f64 = 60.0;
const OUTBOUND_MIN_WINDOW_MIN: f64 = 15.0;

struct Knobs {
    config: OutboundConfig,
    poll_s: f64,
}

fn knobs(root: &Path, timing: TimingOverrides) -> Knobs {
    let v = values(root);
    let num = |k: &str| {
        v.get(k)
            .and_then(Value::as_f64)
            .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_f64(k))
    };
    let flag = |k: &str| {
        v.get(k)
            .and_then(Value::as_bool)
            .unwrap_or_else(|| fleetd_infra::settings_read::fleet_default_bool(k))
    };
    Knobs {
        config: OutboundConfig {
            enabled: flag("bones.outbound.enabled"),
            due_min: timing.due_min.unwrap_or(OUTBOUND_DUE_MIN),
            min_window_min: timing.min_window_min.unwrap_or(OUTBOUND_MIN_WINDOW_MIN),
            reminders: num("bones.outbound.reminders").max(0.0) as u32,
            horizon_hours: {
                const OUTBOUND_HORIZON_HOURS: f64 = 24.0;
                OUTBOUND_HORIZON_HOURS
            },
            refused_min: {
                const OUTBOUND_REFUSED_MIN: u64 = 2;
                OUTBOUND_REFUSED_MIN
            },
        },
        poll_s: {
            let raw = num("bones.poll_s");
            if raw.is_finite() {
                raw.clamp(0.05, crate::clock::MAX_DURATION_S)
            } else {
                fleetd_infra::settings_read::fleet_default_f64("bones.poll_s")
            }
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

fn apply(
    state: &mut OutboundState,
    dialog: &mut BTreeMap<String, String>,
    etype: &str,
    at: f64,
    d: &Value,
    horizon_hours: f64,
) {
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
                        // A seat that rests for pace answers its asks: for one who waits on it, it is not held.
                        rested: opt_str(d, "rested").filter(|_| d.get("answers_only").and_then(Value::as_bool) != Some(true)),
                        reading: opt_str(d, "reading"),
                        route_watched: d.get("route_watched").and_then(Value::as_bool),
                        hook_call_at: d.get("hook_call_at").and_then(Value::as_f64),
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
                Some("dialog") => {
                    if d.get("firing").and_then(Value::as_bool).unwrap_or(false) {
                        let why = opt_str(d, "why")
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "limit dialog open".into());
                        dialog.insert(seat, why);
                    } else {
                        dialog.remove(&seat);
                    }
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
    let (st, why) = owed(sender, aid, target);
    if st.is_some() || why.is_none() {
        (st, None)
    } else {
        (None, why)
    }
}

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

#[derive(Default)]
struct Record {
    state: OutboundState,
    /// Seats with an active `seat.health` `sensor="dialog"` limit-dialog reading.
    dialog: BTreeMap<String, String>,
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
    timing: TimingOverrides,
}

impl Body for Fold {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let k = knobs(&self.root, self.timing);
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
            let Record { state, dialog, .. } = &mut *rec;
            apply(state, dialog, &e.etype, secs(e.at), &e.data, k.config.horizon_hours);
            rec.seq = e.seq;
        }
        if folded > 0 { Outcome::Changed } else { Outcome::Unchanged }
    }

    fn query(&self, args: &[String]) -> Option<Vec<String>> {
        let rec = hold(&self.record);
        let k = knobs(&self.root, self.timing);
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
    timing: TimingOverrides,
}

impl Watch {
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

impl Body for Watch {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = secs(ctx.now);
        let k = knobs(&self.root, self.timing);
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
        let until = wake.map_or(k.poll_s, |w| (w - now).min(k.poll_s).max(0.0));
        ctx.wake_in(crate::clock::safe_duration_secs(until + 0.001));
        let mut failed = Vec::new();
        for (aid, target, n, at, from, ask_at, late) in rows {
            let ob = Obligation {
                id: format!("{PREFIX}{aid}/{target}/{n}"),
                owner: from.clone(),
                deadline: crate::clock::safe_system_time(at),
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

fn is_limit_cause(cause: &str) -> bool {
    let low = cause.to_ascii_lowercase();
    low.contains("request over its cap")
        || low.contains("429")
        || low.contains("rate limit")
        || low.contains("rate_limit")
        || low.contains("usage limit")
        || low.contains("quota")
        || low.contains("too many requests")
        || low.contains("resource_exhausted")
}

/// Skip outbound DMs for seats already paused/held on purpose or at their rate/proxy/dialog limit
/// (the same send-state readings surfaced by `fleet chat pending`).
fn paused_or_at_limit(rec: &Record, target: &str, refused_min: u64) -> Option<String> {
    let low = target.to_lowercase();
    if let Some(mem) = rec.state.send.get(&low) {
        if let Some(rested) = mem.rested.as_deref().filter(|s| !s.is_empty()) {
            return Some(format!("not sent: @{target} is paused/held ({rested})"));
        }
    }
    if let Some(why) = rec.dialog.get(&low) {
        return Some(format!("not sent: @{target} is at its limit (dialog: {why})"));
    }
    if let Some(ref_run) = rec.state.send.get(&low).and_then(|m| m.refused.as_ref()) {
        if ref_run.held + ref_run.failed >= refused_min {
            if ref_run.held > 0 {
                let why = if ref_run.gates.is_empty() {
                    format!("{} refused by fleet's proxy gate", ref_run.held)
                } else {
                    format!("{} refused by fleet's proxy gate ({})", ref_run.held, ref_run.gates.join(", "))
                };
                return Some(format!("not sent: @{target} is at its limit ({why})"));
            }
            if let Some(cause) = ref_run.cause.as_deref().filter(|c| is_limit_cause(c)) {
                return Some(format!("not sent: @{target} is at its limit ({cause})"));
            }
        }
    }
    None
}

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
    let refused_min = knobs(root, TimingOverrides::default()).config.refused_min;
    let (text, word) = {
        let p = hold(record);
        let Some(rec) = p.state.asks.get(&ask) else {
            return Answer::Done("not sent: the ask left the record".into());
        };
        let (got, why) = still_owed(&p.state, owed, &seat, &ask, &target);
        if got.is_none() && why.is_none() {
            return Answer::Done(format!("not sent: @{target} answered or acked it"));
        }
        if let Some(skip) = paused_or_at_limit(&p, &target, refused_min) {
            return Answer::Done(skip);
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
        let live = live_state(&p.state, &target, now, last_rows, refused_min);
        let text = outbound_dm_text(rec, &target, &word, &age_m_hm(now - rec.at), &live, n);
        (text, word)
    };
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
    pub fn send_reader(&self) -> SendReader {
        let (record, root) = (Arc::clone(&self.record), self.root.clone());
        Arc::new(move |seat: &str| {
            let k = knobs(&root, TimingOverrides::default());
            let p = hold(&record);
            let (flag, words) =
                outbound_send_state(&p.state, seat, secs(now_system_time()), k.config.refused_min);
            flag.map(|_| words)
        })
    }
}

pub fn mount(
    bones: &Bones,
    owed: Option<Owed>,
    tell: Tell,
    last_rows: Option<LastRows>,
    pending_inputs: Vec<Input>,
) -> Result<Outbound, String> {
    mount_with_timing(bones, owed, tell, last_rows, pending_inputs, TimingOverrides::default())
}

/// Mount the outbound trio with explicit timing overrides (used by tests for short due windows).
pub fn mount_with_timing(
    bones: &Bones,
    owed: Option<Owed>,
    tell: Tell,
    last_rows: Option<LastRows>,
    pending_inputs: Vec<Input>,
    timing: TimingOverrides,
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
                timing,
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
                timing,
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
    fn fold_run_does_not_panic_on_huge_poll_s_setting() {
        let dir = std::env::temp_dir().join(format!("fleetd-bones-outbound-poll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _guard = ScratchDir(dir.clone());
        std::fs::write(dir.join("settings.json"), r#"{"bones.poll_s": 1e30}"#).unwrap();

        let waiter = fleetd_infra::wait::Waiter::new(4096).unwrap();
        let shared = Arc::new(Shared {
            settings: Settings::defaults(),
            live: crate::settings::Live::new(Path::new("/nonexistent"), &crate::settings::Settings::defaults()),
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
            release: String::new(),
            release_windows: Mutex::new(BTreeMap::new()),
            muted: false,
            warming: std::sync::atomic::AtomicBool::new(false),
            stopping: std::sync::atomic::AtomicBool::new(false),
        });
        let mut fold = Fold {
            shared,
            record: Arc::new(Mutex::new(Record::default())),
            root: dir,
            timing: TimingOverrides::default(),
        };
        let mut ctx = Ctx::for_test(std::time::UNIX_EPOCH);
        assert!(matches!(fold.run(&mut ctx), Outcome::Unchanged));
    }
}
