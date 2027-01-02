//! Answers coming back from a room: read to him at once, or kept while he said "hold on".

use super::call_record::{now_epoch_ms, ItemState, OpenQuestion, TurnSource};
use super::call_sheet::RESUME_IDLE_MS;
use super::front::{gate_of, FrontRuntime, WorkerGuard, MAX_ACTIVE_WORKERS};
use super::heard::CallKey;
use super::her_words::clean_spoken_talk;
use super::names::spoken_seat_label;
use super::one_loop::tell_reply;
use super::room_watch::{clean_reply_text, recent_rows, watch_room_replies, WATCH_STEP};
use super::say::{append_front_say_id, call_mark};
use super::settings::FrontConfig;
use fleetd_chat::render::{truthy, Row};
use fleetd_chat::roster::roster_checked_shared;
use fleetd_chat::rows::read_checked_render;
use fleetd_chat::store::{dm_room, format_unix_ts, ChatStore, PostGate};
use serde_json::Value;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Maximum follow-up replies delivered for a single asked question so a noisy thread cannot loop.
const MAX_REPLIES_PER_QUESTION: usize = 5;
/// Those he asked together are told of in one sentence when none answers.
const SILENT_TOGETHER: Duration = Duration::from_millis(500);
/// The newest rows of her lane that are looked at.
const DIRECT_ROWS: usize = 60;
/// His words are written down this long after he ends, and their turn begins.
const HIS_WORDS_ARRIVE: Duration = Duration::from_secs(2);
/// His last words older than this: nothing is told, for her own rows would keep open a call that died without hanging up.
const HIS_WORDS_STAND: Duration = Duration::from_secs(10 * 60);
/// Messages that come this close together are told of in one telling.
const DIRECT_TOGETHER: Duration = Duration::from_secs(1);

pub(super) type HeldOwnerState = Arc<(Mutex<(bool, Vec<HeldAnswer>)>, Condvar)>;

/// (what to say, the gate of the call that asked, the turn of his that it answers, the browser call it was asked in)
type HeldAnswer = (String, Option<PostGate>, String, CallKey);

/// Release any returning answers that waited after the owner said `"hold on"` (Contract §0e).
pub(super) fn release_held_answers(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime) {
    let parked: Vec<HeldAnswer> = {
        let mut state = rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner());
        state.0 = false;
        std::mem::take(&mut state.1)
    };
    for (said, gate, turn, call) in parked {
        if gate.as_ref().is_some_and(|gate| !gate.open()) {
            continue;
        }
        say_returning_answer(&store.clone().with_gate(gate), cfg, rt, &turn, &said, &call);
    }
}

fn say_returning_answer(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, turn: &str, said: &str, call: &CallKey) {
    if let Ok(row_id) = append_front_say_id(store, &cfg.seat, said, &call_mark(rt, call)) {
        rt.call.lock().unwrap_or_else(|e| e.into_inner()).record_answer_back(&row_id, turn, said);
    }
}

/// Speak a returning answer (from look-ups or a forwarded seat), parking it if the owner said
/// `"hold on"` until he speaks again.
/// An answer that came back (a look-up, an agent's reply) is read whole, also when he has heard it before. `turn`: his turn that
/// a look-up answers. -> what is read to him.
pub(super) fn emit_returning_answer(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, turn: &str, text: &str, call: &CallKey) -> String {
    let said = text.trim().to_owned();
    if said.is_empty() {
        return said;
    }
    {
        let mut state = rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.0 {
            state.1.push((said.clone(), store.gate().cloned(), turn.to_owned(), call.clone()));
            return said;
        }
    }
    say_returning_answer(store, cfg, rt, turn, &said, call);
    said
}

/// The call that may be told what agents write: exactly one is open, his last words in it are not long ago, and by phone its
/// window stands.
fn call_to_tell(cfg: &FrontConfig, rt: &FrontRuntime) -> Option<(CallKey, u64)> {
    let (on, since_ms, said_ms) = rt.call.lock().unwrap_or_else(|e| e.into_inner()).only_call().filter(|_| cfg.enabled())?;
    let lately = u128::from(now_epoch_ms().saturating_sub(said_ms)) < HIS_WORDS_STAND.as_millis() || speaks(rt, &on, HIS_WORDS_STAND);
    let stands = on.window.is_none() || gate_of(&rt.calls, on.window.as_ref()).is_some_and(|gate| gate.open());
    // No mark: it ended, or another one came after it in its window.
    (lately && stands && !call_mark(rt, &on).is_empty()).then_some((on, since_ms))
}

/// He speaks in this call, or ended less than `within` ago.
fn speaks(rt: &FrontRuntime, on: &CallKey, within: Duration) -> bool {
    rt.speaking.lock().unwrap_or_else(|e| e.into_inner()).get(on).is_some_and(|ended| ended.is_none_or(|at| at.elapsed() < within))
}

/// He speaks, or a turn of his has no answer yet.
fn he_goes_first(rt: &FrontRuntime, on: &CallKey) -> bool {
    rt.turns.load(Ordering::SeqCst) > 0 || speaks(rt, on, HIS_WORDS_ARRIVE)
}

/// The rows of her lane that the call that began at `since_ms` has not been told: (id, who writes, the words).
fn untold_direct(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, since_ms: u64) -> Vec<(String, String, String)> {
    let call = || rt.call.lock().unwrap_or_else(|e| e.into_inner());
    let since = format_unix_ts(since_ms / 1000);
    let (agents, _) = roster_checked_shared(store);
    let mut untold = Vec::new();
    for row in recent_rows(store, &dm_room(&cfg.seat), DIRECT_ROWS).iter().rev() {
        let word = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("").trim();
        let (id, from) = (word("id"), word("from"));
        // Our agents alone: no service, nobody from outside.
        let ours = !from.eq_ignore_ascii_case(&cfg.seat) && agents.keys().any(|k| k.eq_ignore_ascii_case(from)) && fleetd_infra::outside::wished(row).is_none();
        let told = || {
            let held = rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner()).1.iter().any(|(_, _, of, _)| of.split(' ').any(|of| of == id));
            held || call().has_told(id) || call().asked_as(word("reply_to"))
        };
        if !ours || id.is_empty() || word("ts") < since.as_str() || truthy(row.get("ack")) || truthy(row.get("react")) || told() {
            continue;
        }
        let words = clean_reply_text(word("text")).map(|text| clean_spoken_talk(&without_marks(&text))).unwrap_or_default();
        if !words.is_empty() {
            untold.push((id.to_owned(), spoken_seat_label(store, &cfg.lead, from), words));
        }
    }
    untold
}

/// What our agents write to her while he is on the line is told to him like an answer that came back, on a thread of its own
/// (`telling`, one at a time): the model may take a while. While he speaks, or a turn of his has no answer yet, it waits.
pub(super) fn tell_direct_messages(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, telling: &mut Option<JoinHandle<()>>) {
    if telling.as_ref().is_some_and(|one| !one.is_finished()) {
        return;
    }
    let Some((on, since_ms)) = call_to_tell(cfg, rt) else { return };
    if he_goes_first(rt, &on) || untold_direct(store, cfg, rt, since_ms).is_empty() {
        return;
    }
    let (store, cfg, rt) = (store.clone().with_gate(gate_of(&rt.calls, on.window.as_ref())), cfg.clone(), rt.clone());
    let tells = move || {
        std::thread::sleep(DIRECT_TOGETHER);
        let rows = untold_direct(&store, &cfg, &rt, since_ms);
        if rows.is_empty() {
            return;
        }
        let mut who: Vec<&str> = rows.iter().map(|(_, who, _)| who.as_str()).collect();
        who.sort_unstable();
        who.dedup();
        let plain = rows.iter().map(|(_, who, words)| format!("{who} says: {words}")).collect::<Vec<_>>().join(" ");
        let theirs = if let [(_, _, words)] = rows.as_slice() { words } else { &plain };
        let said = tell_reply(&store, &cfg, &rt, &who.join(" and "), None, theirs).unwrap_or_else(|| plain.clone());
        // What he says meanwhile goes first.
        while call_to_tell(&cfg, &rt).is_some_and(|(now, _)| now == on) && !rt.closing.load(Ordering::SeqCst) {
            if !he_goes_first(&rt, &on) {
                let ids = rows.iter().map(|(id, ..)| id.as_str()).collect::<Vec<_>>().join(" ");
                emit_returning_answer(&store, &cfg, &rt, &ids, &said, &on);
                return;
            }
            std::thread::sleep(WATCH_STEP);
        }
    };
    let spawned = std::thread::Builder::new().name("voice-front-direct".into()).spawn(move || fleetd_infra::dutyio::fold("voice-front", tells));
    *telling = spawned.map_err(|e| eprintln!("fleetd-console: voice-front does not tell what was written to it: {e}")).ok();
}

/// A room's row without what only agents read: the names it is addressed to, and marks like `[DONE]`.
fn without_marks(text: &str) -> String {
    let mark = |w: &str| w.strip_prefix('[').and_then(|w| w.strip_suffix(']')).is_some_and(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_uppercase()));
    let lines = text.lines().map(|line| line.split_whitespace().filter(|w| !mark(w)).collect::<Vec<_>>().join(" "));
    let text = lines.collect::<Vec<_>>().join("\n");
    let mut rest = text.trim_start();
    while let Some((_, after)) = rest.strip_prefix('@').and_then(|r| r.split_once(char::is_whitespace)) {
        rest = after.trim_start();
    }
    rest.replace('@', "")
}

pub(super) struct LineNotice {
    pub sent: Instant,
    pub epoch: u64,
    pub turn: String,
    pub via: TurnSource,
}

const LINE_WAIT: Duration = Duration::from_secs(8);

/// Wait beside everything else for the answers to a question that is out, and read them to him. Of one that nobody answered in
/// time he hears that, and its first answer is still read when it lands within the resume window.
pub(super) fn watch(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, owner_name: &str, room: &str, q: OpenQuestion, notice: Option<LineNotice>) {
    let guard = WorkerGuard(Arc::clone(&rt.active));
    if rt.active.fetch_add(1, Ordering::SeqCst) >= MAX_ACTIVE_WORKERS {
        return;
    }
    let (store, cfg, rt, owner_name, room) = (store.clone(), cfg.clone(), rt.clone(), owner_name.to_owned(), room.to_owned());
    let watches = move || {
        let call = || rt.call.lock().unwrap_or_else(|e| e.into_inner());
        let told = read_replies(&store, &cfg, &rt, &owner_name, &room, &q, notice, MAX_REPLIES_PER_QUESTION);
        if told > 0 || rt.closing.load(Ordering::SeqCst) || !call().is_item_out(q.item) {
            return;
        }
        // Closed without a word: it was acted on, not failed.
        let acted_on = || call().finish_item(q.item, ItemState::Told, Some("closed by the one asked"), "");
        if closed_by_them(&store, &room, &q.row_id) {
            acted_on();
        } else {
            let asked = call().waits_on(q.item);
            call().finish_item(q.item, ItemState::Failed, Some("no answer received"), "");
            if let Some(seat) = asked {
                rt.silent.lock().unwrap_or_else(|e| e.into_inner()).push(spoken_seat_label(&store, &cfg.lead, &seat));
                std::thread::sleep(SILENT_TOGETHER);
                let silent = std::mem::take(&mut *rt.silent.lock().unwrap_or_else(|e| e.into_inner()));
                say_unanswered(&store, &cfg, &rt, silent, &q.asked_in());
            }
        }
        // This long wait holds no place that an order of his may need.
        drop(guard);
        let late = FrontConfig { wait_s: (RESUME_IDLE_MS as f64 / 1000.0 - cfg.wait_s).max(0.0), ..cfg };
        if read_replies(&store, &late, &rt, &owner_name, &room, &q, None, 1) == 0 && closed_by_them(&store, &room, &q.row_id) {
            acted_on();
        }
    };
    if let Err(e) = std::thread::Builder::new().name("voice-front-watch".into()).spawn(move || fleetd_infra::dutyio::fold("voice-front", watches)) {
        eprintln!("fleetd-console: voice-front does not wait for an answer: {e}");
    }
}

#[allow(clippy::too_many_arguments)]
fn read_replies(
    store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, owner_name: &str, room: &str, q: &OpenQuestion, notice: Option<LineNotice>, most: usize,
) -> usize {
    let call = || rt.call.lock().unwrap_or_else(|e| e.into_inner());
    let mut told = 0;
    let notice = notice.map(|LineNotice { sent, epoch, turn, via }| (sent + LINE_WAIT, move || {
        // Never park a status for later. A held answer already settled its item.
        if rt.closing.load(Ordering::SeqCst) || rt.held_for_owner.0.lock().unwrap_or_else(|e| e.into_inner()).0 {
            return;
        }
        // The mark is read before the sheet's lock: call_mark takes that lock itself.
        let mark = call_mark(rt, &q.asked_in());
        let mut call = rt.call.lock().unwrap_or_else(|e| e.into_inner());
        if call.line_epoch != epoch || !call.is_item_out(q.item) {
            return;
        }
        let Some(line) = call.line(&turn, via).filter(|l| Some(&l.seat) == q.line_seat.as_ref()) else { return };
        let text = format!("{} is still at work. I will read you the answer.", line.label);
        if let Ok(id) = append_front_say_id(store, &cfg.seat, &text, &mark) {
            call.record_front_row(&id, &turn, &text);
        }
    }));
    watch_room_replies(store, room, &q.row_id, owner_name, cfg, &rt.closing, notice, |who, reply| {
        // On a straight line only the agent on it speaks to him, and in its own words.
        if q.line_seat.as_ref().is_some_and(|seat| !seat.eq_ignore_ascii_case(&who)) {
            return true;
        }
        call().settle_order(&q.row_id);
        // He dropped the question while it was out.
        if call().is_item_changed(q.item) {
            return false;
        }
        let words = clean_spoken_talk(&without_marks(&reply));
        if words.is_empty() {
            return true;
        }
        let label = spoken_seat_label(store, &cfg.lead, &who);
        call().finish_item(q.item, ItemState::Back, Some(&reply), &format!("{label} in #{room}"));
        let hers = if q.line_seat.is_some() { None } else { tell_reply(store, cfg, rt, &label, Some(&q.about), &words) };
        emit_returning_answer(store, cfg, rt, "", &hers.unwrap_or_else(|| format!("{label} says: {words}")), &q.asked_in());
        call().finish_item(q.item, ItemState::Told, Some(&reply), &format!("{label} in #{room}"));
        told += 1;
        told < most
    });
    told
}

/// Whether the one asked, or their keeper of asks, closed it: it was acted on, so it did not fail.
fn closed_by_them(store: &ChatStore, room: &str, asked_id: &str) -> bool {
    let closes = |r: &&Row| r.get("from").and_then(Value::as_str) == Some(fleetd_chat::pending::ASK_CLOSE) && r.get("reply_to").and_then(Value::as_str) == Some(asked_id);
    read_checked_render(store, room).refs().iter().any(closes)
}

/// One sentence for all whom he asked and who stay silent: whom, never his words.
fn say_unanswered(store: &ChatStore, cfg: &FrontConfig, rt: &FrontRuntime, mut who: Vec<String>, call: &CallKey) {
    if !rt.call.lock().unwrap_or_else(|e| e.into_inner()).is_open() {
        return;
    }
    who.sort();
    who.dedup();
    let notice = match who.as_slice() {
        [] => return,
        [one] => format!("{one} has not answered yet."),
        [first @ .., last] => format!("{} and {last} have not answered yet.", first.join(", ")),
    };
    // "The harbor lead and the fleet lead", not "and The".
    let notice = notice.replace(", The ", ", the ").replace(" and The ", " and the ");
    emit_returning_answer(store, cfg, rt, "", &notice, call);
}
