//! `fleet capacity board` (gen3 fleetd/capboard.py `board` and `lines`): per project, per seat, the family, role and
//! liveness, the authorized cap and its source (the one resolver, `capacity::Inputs::resolve`), the live subagents its
//! fresh memo reads, its measured ceiling (crate::ceilings, gen3 capacity.seat_caps) with AVAILABLE and overcommitted, the
//! rows it holds in the task fold and the load verdict those make; above them each family's burn
//! mode (crate::modes), the pools with their accounts, failover and fold (crate::rooms), the key spend notes and the family
//! lanes.
//!
//! Other duties' readers come in bound (`Sources`, wired by the front): duty 2's seat verdicts and duty 8's task fold. One
//! that is not bound, or does not read, is UNKNOWN naming why, never an empty fleet. What gen5 does not read yet is said in
//! gen3's own unread forms: the beacons (duty 9): docs/divergences-pending.md `capacity:board-unread-readers`. The key budgets are
//! crate::keybudget's (gen3 fleetd/proxy429.py `budget` over the proxy-usage ledger and the board's minutes fold). Each seat's reached-429 reading reads `proxy-usage.jsonl`
//! once per board through `crate::proxy429`.

use crate::capacity::{Inputs, Limit};
use crate::modes::{self, family_word};
use crate::reading::{self, Room};
use crate::settings::Settings;
use crate::words::State;
use crate::{meters, rooms, Verb};
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A word per seat from duty 2 over one census walk: its verdict (`fleet seat state`'s), or its program fact (running or
/// gone); Err names why a seat's did not read.
pub type LiveReader = Arc<dyn Fn(&[String]) -> BTreeMap<String, Result<String, String>> + Send + Sync>;
/// Duty 8's task records that the caller's filter keeps, in the record's order, or why they did not read: only those are
/// copied out of the fold (most of a live record is closed; 079e7cf6 #3 cloned all ~24k rows for each board).
/// The caller selects from one snapshot of the fold (`fleetd_tasks::Select`): every pick it makes reads the same instant.
pub type TaskReader = Arc<dyn Fn(&fleetd_tasks::Select<'_>) -> Result<Vec<Value>, String> + Send + Sync>;

/// The other duties' readers the board reads; None is not bound (UNKNOWN on the board, said).
#[derive(Clone, Default)]
pub struct Sources {
    /// Each seat's verdict word (the board's live column).
    pub live: Option<LiveReader>,
    pub tasks: Option<TaskReader>,
    /// Each seat's program fact: the plan-pace family census counts a seat with no fresh memo as zero only when it reads
    /// gone (gen3 `seatwho.seat_program`).
    pub program: Option<LiveReader>,
    /// Each seat's live main processes (duty 2's census): the free-slots memo writer adopts a seat no hook reached from it.
    pub rows: Option<crate::seatlive::RowsReader>,
    /// The chat store, whose roster names the project a seat's memo carries.
    pub chat_dir: Option<std::path::PathBuf>,
    /// The process census's state dir, where the memo writer files each harness process's session.
    pub sessions_dir: Option<std::path::PathBuf>,
    /// gen3's custody record (`<state root>/custody.sqlite`), whose forced moves `fleet q overrides` counts.
    pub custody: Option<std::path::PathBuf>,
    /// The account switch's effects (pane host, seat register and lifecycle, panes, chat, proofs), bound by the front.
    pub autoswitch: Option<crate::autoswitch::Bound>,
    /// Duty 8's board-ordered open rows (gen3 `queue_pull.pull`) and its custody receipts (gen3 `digest_read`): what
    /// `fleet plan` and the lead's hourly row (crate::planlead) read.
    pub pull: Option<crate::planlead::Pull>,
    pub digest: Option<crate::planlead::Digest>,
}

const HEAD: &str = "fleet capacity board (basic) — per project, per seat: family, role, live subagents of authorized cap, held rows, \
load verdict; not read here: launch caps, lands, dispatch rows, lane leases, walls";
pub const UNPLACED: &str = "(unplaced)";
/// gen3 capboard LOAD_WORDS, in its count order.
const LOAD_WORDS: [&str; 7] = ["OVERLOADED", "NEEDS WORK", "IDLE LANES", "OK", "STALLED", "PARKED", "UNKNOWN"];
/// gen3 laneslots HIDDEN: the verdict words of a dead or asleep seat, left off the board unless --all.
const HIDDEN: [&str; 7] = ["gone", "crashed", "retired", "archived", "unattended", "asleep", "saved only"];
/// gen3 capboard SEAT_COL: the seat column's width.
const SEAT_COL: usize = 24;
/// gen3 capboard `_source_text`'s column width.
const SOURCE_COL: usize = 34;
/// The shared scope (gen3 pacecore SHARED): a pool every seat of its family spends, always shown.
const SHARED: &str = "shared";
/// The ceiling of a seat the ceilings were not read for: a gone seat `--all` lists shares no pool's lanes.
const CEILING_GONE: &str = "the seat is gone or retired: it shares no pool's lanes";
const BEACON_UNREAD: &str = "beacon unread (the beacon registry is not read by the capacity board in fleet 0.1 yet)";
const NOT_BOUND: &str = "not bound on this front";

pub fn serve(call: &Verb, rest: &[String]) -> CliAnswer {
    serve_in(call, rest, None, None)
}

pub(crate) fn serve_in(
    call: &Verb,
    rest: &[String],
    usage_slot: Option<&std::sync::Mutex<Option<(fleetd_infra::ledger_resume::LedgerCursor, crate::usagefold::MinutesFold)>>>,
    pace: Option<&Value>,
) -> CliAnswer {
    let flags = match crate::capverbs::guard("board", rest, &["--json", "--all"], &["--project"]) {
        Ok(f) => f,
        Err(refused) => return refused,
    };
    let (want, all) = (flags.get("--project").and_then(Value::as_str), flags.contains_key("--all"));
    let (inputs, shared) = Inputs::load_with_shared(call.state_root, call.now);
    let s = match &inputs.settings {
        // gen3 computes the board under its defaults when the overrides do not read; a reading under settings nobody set
        // is no reading (docs/divergences-pending.md capacity:unread-record-is-unknown).
        Ok(s) => s,
        Err(why) => {
            if want.is_none() && !all {
                crate::usagefold::publish_seat_facts_error(call.state_root, &format!("settings unread ({why})"), call.now);
            }
            return crate::capverbs::refuse(1, "settings_unread", format!("fleet capacity board: UNKNOWN: settings unread ({why}); nothing read"), flags.contains_key("--json"));
        }
    };
    // A roster that does not read refuses the board (gen3 `_compute`: "the seat roster did not read"), never an empty fleet.
    let got = match board(call, &inputs, shared, s, (want, all), usage_slot, pace) {
        Ok(got) => got,
        Err(why) => {
            if want.is_none() && !all {
                crate::usagefold::publish_seat_facts_error(call.state_root, &why, call.now);
            }
            return crate::capverbs::refuse(1, "roster_unread", format!("fleet capacity board: UNKNOWN: {why}"), flags.contains_key("--json"));
        }
    };
    if flags.contains_key("--json") {
        return CliAnswer::out(0, vec![String::from_utf8_lossy(&fleetd_infra::json::encode(&got).unwrap_or_default()).into()]);
    }
    CliAnswer::out(0, lines(&got, s))
}

/// The board's whole document for a verb that judges the same rows (gen3 `_compute`'s `got`, which `fleet capacity
/// longtail` reads): the caller passes `all` because the longtail shows the seats the board hides (gen3
/// `show_all = verb == "longtail" or "--all" in rest`). A filtered or all-seats board publishes no seat-facts.
pub(crate) fn doc(call: &Verb, inputs: &Inputs, s: &Settings, all: bool) -> Result<Value, String> {
    board(call, inputs, None, s, (None, all), None, None)
}

/// gen3 `board`: the whole board as one document; `lines` prints it.
fn board(
    call: &Verb,
    inputs: &Inputs,
    shared: Option<crate::capacity::SharedRoundReads>,
    s: &Settings,
    (want, all): (Option<&str>, bool),
    usage_slot: Option<&std::sync::Mutex<Option<(fleetd_infra::ledger_resume::LedgerCursor, crate::usagefold::MinutesFold)>>>,
    pace: Option<&Value>,
) -> Result<Value, String> {
    let now = call.now;
    // The seats the board lists are the chat roster's (gen3 capboard `roster_seats`, read in `_compute`).
    let chat_roster = reading::roster_rows(&reading::chat_dir(call.sources.chat_dir.as_deref(), call.state_root), reading::roster_max(s))
        .map_err(|why| format!("the seat roster did not read ({why})"))?;
    // The merged room can read from another layer when the publication is missing. Keep the latter's status
    // for the no-meter fallback, from the same snapshot the door and modes use.
    let publication_why = shared.as_ref().and_then(|r| r.published_pools.as_ref().err().or(r.publication_stale.as_ref())).cloned();
    let mut room = Room::load_with_shared(call.state_root, &inputs.settings, now, shared);
    // A negative count is unread, not spare capacity. Normalize once before modes, key headroom and project totals.
    if let Ok(memos) = &mut room.memos {
        for memo in memos {
            memo.running = memo.running.filter(|n| *n >= 0);
        }
    }
    // The process census's proof of which roster seats are gone, asked as the resident asks it (gen3 `modes` judged the
    // board's modes over `_spend_roster` with `_gone`). THE CLASS (12-09 17:02Z): the board judged with no roster, so every
    // several-pool family bound its most constrained pool: "mode antigravity EMPTY ... gemini models pool acct2 binds" while
    // the family's one working seat drew acct1 at 94% and no live seat drew acct2.
    if let Some(program) = call.sources.program.as_ref() {
        let asks: Vec<String> = reading::roster_asks(inputs, &room, s).into_iter().collect();
        if !asks.is_empty() {
            room.gone = reading::proven_gone(program(&asks));
        }
    }
    let mut unread: Vec<String> = [inputs.register.as_ref().err(), inputs.catalog.as_ref().err()].into_iter().flatten().cloned().collect();
    unread.extend(inputs.clock.zone_note.clone());
    unread.extend(room.unread.iter().cloned());
    let fresh = room.fresh(s, now);
    if let Err((_, why)) = &fresh {
        unread.push(format!("free-slots memos: {why}"));
    }
    let memos: Vec<&reading::Memo> = fresh.as_ref().map_or_else(|_| vec![], Clone::clone);
    // The held rows, the only ones the board reads: their statuses are read from this call's settings, so a change to
    // capacity.held_statuses moves the next board without a restart.
    let statuses = s.words("capacity.held_statuses");
    let open = call.sources.tasks.as_ref().map_or_else(|| Err(NOT_BOUND.to_owned()), |read| read(&|pick| pick(&|r| open_status(r, &statuses))));
    if let Err(why) = &open {
        unread.push(format!("task fold: {why}"));
    }
    // The modes and the pools, over the round's one read.
    let refused: Vec<Option<String>> = memos.iter().map(|m| reading::refused_of(inputs, &m.name)).collect();
    let spenders = reading::spenders(&memos, &refused);
    let pools: &[crate::pools::Pool] = room.pools.as_deref().unwrap_or_default();
    let roster = fresh.is_ok().then(|| reading::spend_roster(inputs, &room, s)).flatten();
    let modes = modes::modes_with_roster(pools, &spenders, roster.as_deref(), room.prev.as_ref().map_err(String::as_str), &inputs.budgets, s, now);
    let mut resolver = ProjectResolver::new(call.state_root);
    let want_key = want.map(|p| resolver.canonical(p));
    // gen3 capboard.roster_seats: the chat roster's seats, each with its register record; a rostered seat the register does
    // not hold reads no record, and a seat only the register holds is not on the board (staging planner, 2a7afa3ab).
    let register = inputs.register.as_ref().ok();
    let unrecorded: Vec<crate::capacity::Seat> = chat_roster.keys().filter(|n| register.is_none_or(|r| !r.contains_key(*n)))
        .map(|n| crate::capacity::Seat::unrecorded(n)).collect();
    let seats: Vec<&crate::capacity::Seat> = chat_roster.keys()
        .filter_map(|n| register.and_then(|r| r.get(n)).or_else(|| unrecorded.iter().find(|x| &x.name == n)))
        .filter(|x| all || x.gone.is_none())
        .filter(|x| want_key.as_deref().is_none_or(|p| resolver.place(x, &memos) == p)).collect();
    let names: Vec<String> = seats.iter().map(|x| x.name.clone()).collect();
    let live = call.sources.live.as_ref().map(|read| read(&names));
    // The seat-exemption review the seat doctor reads too (fleetd_seats::exemptions): each seat's off-words and its
    // lapsed or expiring timed words on its own lines, and a RED or lapsed one whose seat the board does not show.
    // A register that did not read is already an unread line above; the review over it is not said twice.
    let exemptions = match exemptions_of(call, inputs, s) {
        Some(read) => read,
        None => Ok(Default::default()),
    };
    if let Err(why) = &exemptions {
        unread.push(format!("seat exemptions: {why}"));
    }
    let exemptions_elsewhere: Vec<String> = match (&exemptions, want) {
        (Ok(r), None) => {
            let off_board = |seat: &str| !names.iter().any(|n| n.eq_ignore_ascii_case(seat));
            let red = r.exemptions.iter().filter(|e| e.is_red() && off_board(&e.seat)).map(|e| e.line());
            red.chain(r.timed.iter().filter(|t| t.lapsed && off_board(&t.seat)).map(|t| t.line())).collect()
        }
        _ => Vec::new(),
    };
    let th = thresholds(s);
    // Each seat's tool mix and mood clause (fleetd_seats::toolmix, mood::ask_reads): over the seat-tools window, read
    // once per board, the mood history in one read for every seat.
    let tool_knobs = fleetd_seats::toolmix::Knobs::new(Some(&s.text(fleetd_seats::toolmix::DIR_KEY)),
        s.number(fleetd_seats::toolmix::WINDOW_KEY), s.number(fleetd_seats::toolmix::BUCKET_KEY));
    let (mood_asks, mood_why) = fleetd_seats::mood::ask_reads(&call.state_root.join(".state"), &names, now - tool_knobs.window_s, now);
    if let Some(why) = mood_why {
        unread.push(format!("mood history: {why}"));
    }
    let (mut projects, mut hidden, mut visible) = (BTreeMap::<String, Vec<Value>>::new(), BTreeMap::<String, i64>::new(), Vec::new());
    for seat in seats {
        let (word, live_why) = match live.as_ref().map(|l| l.get(seat.name.as_str()).cloned()) {
            Some(Some(Ok(w))) => (Some(w), None),
            Some(Some(Err(why))) => (None, Some(why)),
            Some(None) | None => (None, Some(NOT_BOUND.to_owned())),
        };
        if !all && word.as_deref().is_some_and(|w| HIDDEN.contains(&w.trim().to_lowercase().as_str())) {
            *hidden.entry(word.unwrap_or_default()).or_default() += 1;
            continue;
        }
        visible.push((seat, word, live_why));
    }
    let window_min = s.number("proxy429.window_min").filter(|n| *n >= 1.0 && n.fract() == 0.0)
        .map_or(crate::proxy429::DEFAULT_WINDOW_MIN, |n| n as i64);
    let proxy_status: BTreeMap<&str, Result<Option<String>, String>> = visible.iter().map(|(x, _, _)| (x.name.as_str(), no_proxy(x))).collect();
    let proxy_names: Vec<String> = proxy_status.iter().filter(|(_, r)| matches!(r, Ok(None))).map(|(n, _)| (*n).to_owned()).collect();
    let reached_map = if proxy_names.is_empty() { BTreeMap::new() } else { crate::proxy429::read_many(call.state_root, &proxy_names, now, window_min) };
    // The key budgets read over the seats the board shows (gen3 capboard `_budget` over its seat rows).
    let budget_seats: Vec<(String, Option<Value>)> = visible.iter().map(|(x, _, _)| (x.name.clone(), x.record.clone())).collect();
    let usage_fold = match usage_slot {
        Some(m) => crate::usagefold::fold_minutes(call.state_root, s, now, &mut m.lock().unwrap_or_else(|p| p.into_inner())),
        None => crate::usagefold::fold_minutes(call.state_root, s, now, &mut None),
    };
    let budgets = crate::keybudget::read(call.state_root, s, &budget_seats, usage_fold.as_ref(), now);
    // Each seat's door, read once: the rows print it and the ceilings bound each seat's share of its pool by it.
    let mut doors: BTreeMap<String, Door> = BTreeMap::new();
    // The measured ceilings (crate::ceilings, gen3 capboard `capacity.seat_caps` over every seat row): read over every roster
    // seat that is not gone, whatever --project shows, so a pool's lanes are shared by every seat that draws it.
    let spenders: Vec<&crate::capacity::Seat> = chat_roster.keys()
        .filter_map(|n| register.and_then(|r| r.get(n)).or_else(|| unrecorded.iter().find(|x| &x.name == n)))
        .filter(|x| x.gone.is_none() && !room.gone.contains(&x.name)).collect();
    let mut owned = Vec::with_capacity(spenders.len());
    for x in &spenders {
        let memo = memos.iter().find(|m| m.name.eq_ignore_ascii_case(&x.name));
        let limit = doors.entry(x.name.clone()).or_insert_with(|| door_of(inputs, &x.name)).0.limit.clone();
        owned.push((x.name.clone(), memo.and_then(|m| m.family.clone()).or_else(|| x.family.clone().ok()),
                    memo.and_then(|m| m.project.clone()).or_else(|| x.project.clone()),
                    x.record.as_ref().and_then(|r| r["role"].as_str().map(str::to_owned)), limit, memo.and_then(|m| m.running)));
    }
    let ceiling_seats: Vec<crate::ceilings::Seat<'_>> = owned.iter().map(|(name, family, project, role, limit, running)| crate::ceilings::Seat {
        name: name.as_str(), family: family.as_deref(), project: project.as_deref(), role: role.as_deref(),
        cap: match limit { Limit::Lanes(n) => i64::try_from(*n).ok(), _ => None }, uncapped: matches!(limit, Limit::Uncapped), running: *running,
    }).collect();
    let publication = room.pools.as_ref().err().or(publication_why.as_ref()).map_or(Ok(()), |why| Err(why.as_str()));
    let ceilings = crate::ceilings::seat_caps(&ceiling_seats, publication, &modes, &budgets, s);
    // seat.facts' model fallback (gen3 seat_facts_publish `model_of`): the session transcript's newest assistant
    // model, else the record's. `seats.transcript_tail_bytes` unread/invalid answers no fallback at all (gen3
    // `SeatModels::open` -> None), the shipped default 262144 otherwise.
    let model_tail = s.number("seats.transcript_tail_bytes").filter(|n| *n > 0.0).map(|n| n as usize);
    let mut seat_models: BTreeMap<String, String> = BTreeMap::new();
    for (seat, word, live_why) in visible {
        let name = seat.name.as_str();
        let memo = memos.iter().find(|m| m.name.eq_ignore_ascii_case(name));
        if let Some(model) = model_tail.and_then(|tail| fleetd_seats::facts::seat_model(seat.record.as_ref(), tail)) {
            seat_models.insert(name.to_owned(), model);
        }
        let (cap, cap_share, qualification, width_evidence) = doors.remove(name).unwrap_or_else(|| door_of(inputs, name));
        let (lanes, cap_source, cap_why) = match cap.limit {
            Limit::Lanes(n) => (Some(n), Some(cap.source), None),
            Limit::Uncapped => (None, Some(cap.source), None),
            Limit::Unknown => (None, None, Some(cap.source)),
        };
        let family = memo.and_then(|m| m.family.clone()).or_else(|| seat.family.clone().ok());
        let running = memo.and_then(|m| m.running);
        let mine: Option<Vec<String>> = open.as_ref().ok().map(|open| {
            let mut ids: Vec<String> = open.iter().filter(|r| r["owner"].as_str() == Some(name)).map(|r| py(&r["id"])).collect();
            ids.sort();
            ids
        });
        let held = mine.as_ref().map(|m| m.len() as i64);
        let rested = match fleetd_seats::wake::read::rest_record(call.state_root, name) {
            fleetd_seats::wake::Reader::Read(rec) if !fleetd_seats::wake::rest::over(&rec, now) => {
                Some(fleetd_seats::wake::rest::phrase(&rec))
            }
            _ => None,
        };
        let ceiling = ceilings.get(name).cloned()
            .unwrap_or_else(|| crate::ceilings::Ceiling { why: Some(CEILING_GONE.to_owned()), ..Default::default() });
        let available = crate::ceilings::free_of(ceiling.cap, running);
        // gen3 passed `uncapped_memo` False (an UNKNOWN pool is no uncapped measurement); a seat no pool meters whose
        // authorization reads uncapped is judged at subagent_cap.declared_uncapped_width, and says so.
        let uncapped = ceiling.fallback && lanes.is_none() && cap_why.is_none();
        let (load, load_why, load_more) = match &rested {
            Some(r) => ("PARKED".to_owned(), r.clone(), None),
            None => load_verdict(running, available, held, &th, uncapped, ceiling.cap),
        };
        let reached_429 = match proxy_status.get(name) {
            Some(Ok(Some(why))) => crate::proxy429::no_proxy_value(name, why.as_str(), window_min),
            Some(Err(why)) => crate::proxy429::unknown_value(Some(name), why.as_str(), window_min),
            _ => reached_map.get(name).cloned().unwrap_or_else(|| crate::proxy429::unknown_value(Some(name), "no reached-429 reading", window_min)),
        };
        let seat_project = resolver.place(seat, &memos);
        let mut row = json!({
            "seat": name, "project": &seat_project, "family": family, "role": seat.record.as_ref().map(|r| r["role"].clone()),
            "upstream_model": seat.record.as_ref().map(|r| r["upstream_model"].clone()),
            "live": word, "live_why": live_why, "klass": klass(family.as_deref(), lanes, cap_why.is_some(), inputs, &modes, s),
            "running": running, "cap": lanes, "cap_source": cap_source, "cap_share": cap_share, "cap_why": cap_why,
            "qualification": qualification, "width_evidence": width_evidence,
            "authorized_uncapped": lanes.is_none() && cap_why.is_none(), "effective_cap": ceiling.cap, "effective_why": ceiling.why,
            "effective_cap_evidence": ceiling.to_json(running), "available": available,
            "overcommitted": crate::ceilings::over_of(ceiling.cap, running), "reached_429": reached_429,
            "held_rows": held, "held_ids": mine, "memo_age_s": memo.map(|m| ((now - m.at) * 10.0).round() / 10.0),
            "load": load, "load_why": load_why, "load_more": load_more,
        });
        row["cap_provenance"] = json!(cap_provenance(&row));
        // A cap that fell because a time-bounded word ended says which word and when (capexpiry.rs); the cap itself is
        // the one the door enforces now, so this is a note beside it, never an unread cap (cap_why).
        // Present only when a word ended, so a board with no ended word answers byte for byte as before.
        if let Some(ended) = crate::capexpiry::expired_word(inputs, name, family.as_deref()) {
            row["cap_expired"] = json!(ended);
        }
        if running.is_none() {
            row["running_why"] = json!("no fresh free-slots memo (the hook host writes one at the seat's next event)");
        }
        match rested {
            Some(r) => row["rested"] = json!(r),
            None => row["beacon_why"] = json!(BEACON_UNREAD),
        }
        // Present only when an off-word names the seat, so a board with none answers byte for byte as before.
        if let Ok(r) = &exemptions {
            let mine: Vec<String> = r.exemptions.iter().filter(|e| e.seat.eq_ignore_ascii_case(name)).map(|e| e.line()).collect();
            if !mine.is_empty() {
                row["exemptions"] = json!(mine);
            }
            let timed: Vec<String> = r.timed.iter().filter(|t| t.seat.eq_ignore_ascii_case(name)).map(|t| t.line()).collect();
            if !timed.is_empty() {
                row["timed_words"] = json!(timed);
            }
        }
        row["tools"] = fleetd_seats::toolmix::read(call.state_root, &tool_knobs, name, now);
        row["tools_words"] = json!(fleetd_seats::toolmix::words(&tool_knobs, &row["tools"]));
        row["mood_asks"] = mood_asks.get(name).cloned().unwrap_or(Value::Null);
        projects.entry(seat_project).or_default().push(row);
    }
    let mut by_project: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for r in open.as_ref().map_or(&[][..], Vec::as_slice) {
        let key = r["project"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map_or_else(|| UNPLACED.to_owned(), |p| resolver.canonical(p));
        by_project.entry(key).or_default().push(r);
    }
    let mut groups = Map::new();
    for (key, mut rows) in projects {
        rows.sort_by(|a, b| a["seat"].as_str().cmp(&b["seat"].as_str()));
        let totals = totals(&rows);
        let counts: Map<String, Value> =
            LOAD_WORDS.iter().map(|w| ((*w).to_owned(), json!(rows.iter().filter(|r| r["load"] == *w).count()))).collect();
        let needs: Vec<Value> = rows.iter().filter(|r| r["load"] == "NEEDS WORK" && !r["load_more"].is_null())
            .map(|r| json!({"seat": r["seat"], "more": r["load_more"]})).collect();
        let mine = by_project.get(&key).map_or(&[][..], Vec::as_slice);
        let (ledger, priorities) = match &open {
            Ok(_) => (json!(mine.len()), priorities(mine, &totals, s)),
            Err(_) => (Value::Null, Value::Null),
        };
        groups.insert(key, json!({"seats": rows, "totals": totals, "counts": counts, "needs_work": needs, "ledger": ledger,
                                  "priorities": priorities}));
    }
    let shown: Vec<&crate::pools::Pool> = pools.iter().filter(|p| shown(p)).collect();
    // The unread pools of retired accounts, folded into one line at render (--all lists each): the modes judged above keep
    // every family, so a hard reserve's held mode is unchanged, and the JSON keeps every pool and mode.
    let folded = if all { Vec::new() } else { fold_unread(&shown, register, &room.gone, s, now) };
    let lined: Vec<&crate::pools::Pool> = shown.iter().copied().filter(|p| !folded.iter().any(|(f, _)| f.name == p.name)).collect();
    let folded_modes: Vec<&modes::Mode> = modes.values().filter(|m| m.mode == "UNKNOWN" && !m.pools.is_empty()
        && m.pools.iter().all(|n| folded.iter().any(|(f, _)| f.name == *n))).collect();
    let extra_rooms = meters::keyspend_allowance_rooms(call.state_root, s, now);
    let pools_val = match &room.pools {
        Ok(_) => {
            let mut r: Vec<Value> = shown.iter().map(|p| Value::Object(p.room.clone())).collect();
            r.extend(extra_rooms);
            json!({"rooms": r, "unread": pools.len() - shown.len(), "why": null})
        }
        Err(why) if !extra_rooms.is_empty() => json!({"rooms": extra_rooms, "unread": 0, "why": why}),
        Err(why) => json!({"rooms": null, "unread": 0, "why": why}),
    };
    let mut doc = json!({
        "at": now, "basic": true, "projects": groups, "unread": unread, "hidden": hidden,
        "pools": pools_val,
        "modes": modes.values().map(modes::Mode::to_json).collect::<Vec<_>>(),
        "mode_lines": room.pools.as_ref().ok().map(|_| modes.values()
            .filter(|m| !folded_modes.iter().any(|f| f.family == m.family)).map(modes::Mode::line).collect::<Vec<_>>()),
        "pool_lines": match &room.pools {
            Ok(_) => {
                // Keep account-local events, but use the mode's judgement exactly once for the
                // joint week. Neither the pane's 24h burn nor the burst view gets another vote.
                let week = modes.get("antigravity").filter(|m| m.weekly_group.is_some());
                let mut lines = rooms::pool_lines(&lined, pools.len() - shown.len(), |p| {
                    let mut events = modes::sense(p, s, now);
                    if let Some(group) = week.and_then(|m| m.weekly_group.as_deref()) {
                        let same = |k| p.room.get(k).and_then(Value::as_str).is_some_and(|g| g.eq_ignore_ascii_case(group));
                        if (same("quota_group") && p.room.contains_key("account") && !p.homed) || (same("burst_of") && p.room.contains_key("weekly_view")) {
                            events.retain(|(kind, _)| kind != "overspend");
                        }
                    }
                    events
                });
                if let Some(m) = week {
                    lines.extend(m.events.iter().filter(|(kind, _)| kind == "overspend").map(|(_, why)| format!("    OVERSPEND: {why}")));
                }
                lines.extend(folded_line(&folded, folded_modes.len(), s));
                lines
            }
            Err(why) => vec![format!("  pools UNKNOWN: {why}")],
        },
        "budgets": budgets,
        "family_lanes": family_rows(call, inputs, s, &groups, room.pools.as_deref().ok(), pace),
        // The catalogue's advisory key-spend rows: notes about observed spend, never a pool or a lane clamp (gen3
        // capboard.board `spend_notes`, fleetd/meters.py keyspend_notes).
        "spend_notes": meters::keyspend_notes(call.state_root, s, now),
    });
    // The API-credit accounts the door gates by (crate::apicredit), read once with the inputs; a board with no budget word
    // carries no block, as it carried none before the setting.
    if !inputs.credit.accounts.is_empty() || !inputs.credit.unread_words.is_empty() {
        doc["api_credit"] = inputs.credit.json();
    }
    if !folded.is_empty() {
        doc["folded"] = json!(folded.iter().map(|(p, why)| json!({"pool": p.name, "family": p.family, "why": why})).collect::<Vec<_>>());
    }
    if let Some(uf) = usage_fold { doc["usage_fold"] = uf; }
    // Present only when a RED or lapsed seat word names a seat the board does not show: a board with none answers as before.
    if !exemptions_elsewhere.is_empty() {
        doc["exemptions_elsewhere"] = json!(exemptions_elsewhere);
    }
    // Only the unfiltered estate-wide board publishes seat-facts.json (gen3 SeatFactsPublisher always reads
    // `fleet capacity board --json` without `--project` or `--all`); filtered views would clobber or pollute the roster.
    if want.is_none() && !all {
        crate::usagefold::publish_seat_facts(call.state_root, &doc, now, &|name| seat_models.get(name).cloned());
    }
    Ok(doc)
}

/// A seat's door as the board prints it: the cap, the family share it binds to, its qualification and width evidence.
type Door = (crate::capacity::Cap, Option<Value>, Value, Value);

fn door_of(inputs: &Inputs, name: &str) -> Door {
    match inputs.door(name) {
        Ok(door) => {
            let share = inputs.cap_share(name, &door).map(|sh| json!({"source": sh.source, "override": sh.override_by, "binds": sh.binds}));
            (door.cap(), share, door.evidence["qualification"].clone(), door.evidence["width_evidence"].clone())
        }
        Err(raised) => (crate::capacity::Cap { limit: Limit::Unknown, source: raised.text }, None, Value::Null, Value::Null),
    }
}

/// Whether a seat's own record proves it runs no proxy (gen3 `proxy429.py` `PROXY_HARNESS` rule).
fn no_proxy(seat: &crate::capacity::Seat) -> Result<Option<String>, String> {
    let Some(rec) = seat.record.as_ref() else { return Ok(None) };
    let Some(harness) = rec["harness"].as_str().filter(|h| !h.is_empty()) else { return Ok(None) };
    if harness == "claude-proxy" || rec["proxy_dir"].as_str().is_some_and(|d| !d.is_empty()) { return Ok(None); }
    if let Some(dir) = rec["directory"].as_str().filter(|d| !d.is_empty()) {
        let cfg = std::path::Path::new(dir).join("config.yaml");
        match fleetd_infra::fs::open_no_follow(&cfg, std::fs::OpenOptions::new().read(true), true) {
            Ok(file) => match file.metadata() {
                Ok(meta) if meta.is_file() => return Ok(None),
                Ok(_) => return Err(format!("{} is not a regular file", cfg.display())),
                Err(e) => return Err(format!("{} does not read: {e}", cfg.display())),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} does not read: {e}", cfg.display())),
        }
    }
    Ok(Some(format!("seat {} runs harness {harness}: it has no proxy", seat.name)))
}

/// The family rows over the board's own seat rows (gen3 capboard: `familylanes.board_rows` over `out["projects"]`' seats): a
/// seat `--project` filtered out reads "?" there, never 0. The key's last answer is read for every split seat; the model
/// families come from the resident's plan-pace reading when the call holds one.
fn family_rows(call: &Verb, inputs: &Inputs, s: &Settings, groups: &Map<String, Value>, rooms: Option<&[crate::pools::Pool]>,
               pace: Option<&Value>) -> Vec<Value> {
    use crate::familyboard::{self, SeatFact};
    let fams = inputs.fams();
    let seats: Vec<String> = fams.values().filter(|f| f.state == State::Active).flat_map(|f| f.shares.keys().cloned())
        .collect::<std::collections::BTreeSet<_>>().into_iter().collect();
    let register = inputs.register.as_ref().ok();
    let records: Vec<(String, Option<&Value>)> = seats.iter()
        .map(|seat| (seat.clone(), register.and_then(|r| r.get(seat)).and_then(|x| x.record.as_ref()))).collect();
    let mut last = crate::proxy429::last_answers(call.state_root, s, &records, call.now);
    let mut facts: BTreeMap<String, SeatFact> = groups.values().flat_map(|g| g["seats"].as_array().into_iter().flatten())
        .filter_map(|r| Some((r["seat"].as_str()?.to_owned(), r)))
        .map(|(seat, r)| {
            let fact = SeatFact { project: r["project"].as_str().map(str::to_owned), running: r["running"].as_i64(),
                                  held: r["held_rows"].as_i64(), cap: Some((r["cap"].clone(), r["cap_source"].as_str().map(str::to_owned))),
                                  last: last.remove(&seat), ..SeatFact::default() };
            (seat, fact)
        }).collect();
    for seat in seats {
        facts.entry(seat.clone()).or_insert_with(|| SeatFact { last: last.remove(&seat), ..SeatFact::default() });
    }
    let models = pace.map_or_else(|| Err("the plan-pace reading is not held on this path".to_owned()), familyboard::model_families);
    familyboard::rows(&familyboard::Board { inputs, fams: &fams, facts: &facts, rooms, models: &models, settings: s })
}

/// gen3 capboard `_cap_provenance`: names the family share and its `override=` when the share IS the door's cap,
/// never "from default" or "grown to".
pub fn cap_provenance(row: &Value) -> String {
    let (q, width, basis) = (&row["qualification"], &row["width_evidence"], row["qualification"]["basis"].as_str());
    let shared = row["cap_share"].as_object().filter(|s| {
        s.get("binds") == Some(&Value::Bool(true)) || !matches!(basis, Some("plan" | "mode" | "measured reading"))
    });
    let floor = if let Some(s) = shared {
        let mut f = s.get("source").and_then(Value::as_str).unwrap_or_default().to_owned();
        if let Some(who) = s.get("override").and_then(Value::as_str).filter(|w| !w.is_empty()) { f.push_str(&format!(" (override={who})")); }
        if s.get("binds") == Some(&Value::Bool(true)) { f.push_str(", which caps the seat's own word"); }
        f
    } else {
        match basis {
            Some("plan") => format!("declared width {} in settings ({}), set {}", n(&q["count"]), py_or(&q["source"], "no source"), py_or(&q["at"], "UNKNOWN")),
            Some("mode") => format!("family mode {} (pool {})", py_or(&q["mode"], "UNKNOWN"), py_or(&q["pool_id"], "UNKNOWN")),
            Some("measured reading") => format!("measured reading ({}), measured {}", py_or(&q["source"], "no source"), py_or(&q["at"], "UNKNOWN")),
            _ => "default (no declaration, no measured reading)".to_owned(),
        }
    };
    let grew = if shared.is_some() {
        "not grown: the family share sets it, not the seat's own refusals".to_owned()
    } else if width["state"] == "measured" {
        format!("grown to {} from this seat's own refusals: {} 429s / {} requests over {}s, measured {}",
            n(&row["subagent_cap"]), n(&width["errors"]), n(&width["calls"]), n(&width["window_s"]), py_or(&width["measured_at"], "UNKNOWN"))
    } else {
        "not grown (no measured refusal reading)".to_owned()
    };
    format!("from {floor}; {grew}")
}

/// The shown pools the board folds into one line (each with why), `capacity.board.fold_unread_s` (0: none): a pool that
/// does not read (no level) and either its newest reading is older than the bound or every seat that draws it is retired,
/// archived or proven gone. THE CLASS (live 12-11 19:34Z): the pools of accounts the owner retired (Morph, Z.ai,
/// OpenCode Go, ocgo-*) printed a pool row and an UNKNOWN mode row each, their stated readings 112 to 504 hours old, eight
/// of the board's fourteen mode lines, drowning the live ones. A homed pool stays a room (its project's UNKNOWN), and a
/// pool that reads is never folded however old.
fn fold_unread<'a>(shown: &[&'a crate::pools::Pool], register: Option<&BTreeMap<String, crate::capacity::Seat>>,
                   gone: &std::collections::BTreeSet<String>, s: &Settings, now: f64) -> Vec<(&'a crate::pools::Pool, String)> {
    let Some(most) = s.number("capacity.board.fold_unread_s").filter(|n| *n > 0.0) else { return Vec::new() };
    shown.iter().copied().filter(|p| !p.homed && (p.remaining_pct.is_none() || !p.quota_known)).filter_map(|p| {
        let age = p.age_s.or_else(|| p.room.get("age_s").and_then(Value::as_f64))
            .or_else(|| p.room.get("read_at").and_then(Value::as_f64).map(|t| now - t));
        if let Some(age) = age.filter(|a| *a > most) {
            return Some((p, format!("unread, newest reading {} old", crate::pools::span(age))));
        }
        let family = family_word(p.provider.as_deref().unwrap_or(&p.family), s);
        let mut seats: Vec<(&str, bool)> = register.into_iter().flat_map(|r| r.values())
            .filter(|x| x.family.as_deref().is_ok_and(|f| family_word(f, s) == family) || x.name == p.family)
            .map(|x| (x.name.as_str(), x.gone.is_some() || gone.contains(&x.name))).collect();
        for d in p.room.get("drawn_by").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            if !seats.iter().any(|(n, _)| *n == d) {
                let retired = register.and_then(|r| r.get(d)).is_some_and(|x| x.gone.is_some()) || gone.contains(d);
                seats.push((d, retired));
            }
        }
        (!seats.is_empty() && seats.iter().all(|(_, r)| *r)).then(|| {
            let names: Vec<&str> = seats.iter().map(|(n, _)| *n).collect();
            (p, format!("unread, every seat that draws it retired or gone ({})", names.join(", ")))
        })
    }).collect()
}

/// The one line the folded pools print as (none when nothing folds).
fn folded_line(folded: &[(&crate::pools::Pool, String)], modes: usize, s: &Settings) -> Option<String> {
    if folded.is_empty() {
        return None;
    }
    let most = s.number("capacity.board.fold_unread_s").unwrap_or_default();
    let said: Vec<String> = folded.iter().map(|(p, why)| format!("{} ({why})", p.name)).collect();
    let modes = if modes == 0 { String::new() } else { format!(", with their {modes} UNKNOWN mode line{}", if modes == 1 { "" } else { "s" }) };
    Some(format!("  retired/stale pools: {} folded{modes} (unread past capacity.board.fold_unread_s {}s or every seat retired; \
--all shows each): {}", folded.len(), most as i64, said.join("; ")))
}

/// gen3 `_pools`: a shared, homed, read or quota-group pool is a room; a detail pool that did not read is counted, not shown.
pub(crate) fn shown(p: &crate::pools::Pool) -> bool {
    p.scope.as_deref() == Some(SHARED) || p.state != "UNKNOWN" || p.homed || p.room.get("quota_group").is_some_and(|g| !g.is_null())
}

/// Per-board project-id canonicalizer: maps aliases, retired successors, checkout paths/worktrees, and unique
/// checkout directory basenames to canonical registry project id via `registry.json`, falling back to the raw label
/// when no registry entry claims it.
struct ProjectResolver<'a> {
    root: &'a std::path::Path,
    cache: BTreeMap<String, Option<String>>,
}

impl<'a> ProjectResolver<'a> {
    fn new(root: &'a std::path::Path) -> Self {
        Self { root, cache: BTreeMap::new() }
    }

    fn resolve(&mut self, label: &str) -> Option<String> {
        if let Some(found) = self.cache.get(label) {
            return found.clone();
        }
        let found = fleetd_tasks::custodyserve::project_key(self.root, Some(label));
        self.cache.insert(label.to_owned(), found.clone());
        found
    }

    fn canonical(&mut self, label: &str) -> String {
        self.resolve(label).unwrap_or_else(|| label.to_owned())
    }

    /// gen3 `_place` without the chat roster, keyed on canonical registry project id: the fresh memo's project, then
    /// the record's project, then the record's worktree path, else unplaced.
    fn place(&mut self, seat: &crate::capacity::Seat, memos: &[&reading::Memo]) -> String {
        let memo_proj = memos.iter().find(|m| m.name.eq_ignore_ascii_case(&seat.name)).and_then(|m| m.project.as_deref());
        let worktree = seat.record.as_ref().and_then(|r| r.get("worktree").and_then(Value::as_str)).filter(|w| !w.is_empty());
        if let Some(raw) = memo_proj {
            return self.resolve(raw).or_else(|| worktree.and_then(|w| self.resolve(w))).unwrap_or_else(|| raw.to_owned());
        }
        if let Some(raw) = seat.project.as_deref() {
            return self.resolve(raw).or_else(|| worktree.and_then(|w| self.resolve(w))).unwrap_or_else(|| raw.to_owned());
        }
        worktree.and_then(|w| self.resolve(w)).unwrap_or_else(|| UNPLACED.into())
    }
}

/// gen3 laneslots `class_of` over what gen5 reads: one lane or none is 1-lane; a family a lane budget names is variable,
/// as is one whose window pool has a burn mode; otherwise fixed. None when the cap did not read.
fn klass(family: Option<&str>, lanes: Option<u64>, unread: bool, inputs: &Inputs, modes: &BTreeMap<String, modes::Mode>,
         s: &Settings) -> Value {
    if unread {
        return Value::Null;
    }
    let family = family.map(|f| family_word(f, s));
    let budgeted = family.as_ref().is_some_and(|f| inputs.budgets.values().any(|b| family_word(&b.family, s) == *f));
    let pool = if budgeted || family.as_ref().is_some_and(|f| modes.contains_key(f)) { "variable" } else { "fixed 24/7" };
    match lanes {
        Some(n) if n <= 1 => json!("1-lane"),
        None if !budgeted => Value::Null,
        _ => json!(pool),
    }
}

/// gen3 capboard `open_status`: the row's status word (`fleetd_tasks::record::status_word`) is one `statuses` names; a row
/// with neither a ledger status nor a native state is not counted.
fn open_status(row: &Map<String, Value>, statuses: &[String]) -> bool {
    fleetd_tasks::record::status_word(row).is_some_and(|st| statuses.iter().any(|w| w == st))
}

/// gen3 `capacity.load_thresholds`: the verdict's four thresholds (`LOAD_KEYS`, each an int or unread) and `uncapped_width`
/// (`subagent_cap.declared_uncapped_width`), the width an uncapped seat is judged at.
pub struct Thresholds {
    pub own: Option<i64>,
    pub margin: Option<i64>,
    pub idle: Option<i64>,
    pub need: Option<i64>,
    pub uncapped_width: Option<i64>,
}

pub fn thresholds(s: &Settings) -> Thresholds {
    let int = |k: &str| s.number(k).filter(|n| n.fract() == 0.0).map(|n| n as i64);
    Thresholds {
        own: int("capacity.seat_own_rows"),
        margin: int("capacity.overload_margin"),
        idle: int("capacity.idle_lanes_min"),
        need: int("capacity.needs_work_min"),
        uncapped_width: int("subagent_cap.declared_uncapped_width"),
    }
}

/// gen3 `capacity.load_verdict`: (word, why, more). An `uncapped` seat with no AVAILABLE count is judged at `uncapped_width`
/// and says so (11-13: an uncapped seat with 0 running and 8 rows held read "UNKNOWN: AVAILABLE unread").
pub fn load_verdict(running: Option<i64>, available: Option<i64>, held: Option<i64>, th: &Thresholds, uncapped: bool,
                    effective: Option<i64>) -> (String, String, Option<i64>) {
    let (mut available, mut basis) = (available, String::new());
    if let (true, None, Some(r), Some(w)) = (uncapped, available, running, th.uncapped_width.filter(|w| *w > 0)) {
        available = Some((w - r).max(0));
        basis = format!(" (uncapped, judged at subagent_cap.declared_uncapped_width {w})");
    }
    let missing: Vec<&str> = [("running", running.is_none()), ("AVAILABLE", available.is_none()), ("held rows", held.is_none())]
        .iter().filter(|(_, m)| *m).map(|(n, _)| *n).collect();
    let (Some(running), Some(available), Some(held), Some(own), Some(margin), Some(idle), Some(need)) =
        (running, available, held, th.own, th.margin, th.idle, th.need)
    else {
        let names = if missing.is_empty() { "load thresholds".to_owned() } else { missing.join(", ") };
        return ("UNKNOWN".into(), format!("{names} unread"), None);
    };
    let can_run = running + available + own;
    let (room, waiting) = (can_run - held, held - own - running);
    let more = (room >= need).then_some(room);
    let over = held > can_run + margin;
    let s = |n: i64| if n == 1 { "" } else { "s" };
    if available > 0 && waiting >= idle {
        let tail = if over { format!("; hand off {}", held - can_run) } else if more.is_some() { format!("; room for {room} more rows") } else { String::new() };
        let rows = if waiting != 1 { "rows wait" } else { "row waits" };
        return ("IDLE LANES".into(), format!("{waiting} held {rows} with {available} subagent{} free; start {}{tail}{basis}", s(available),
                                             available.min(waiting)), more);
    }
    if over {
        return ("OVERLOADED".into(), format!("holds {held} rows, runs at most {can_run}; hand off {}{basis}", held - can_run), None);
    }
    // Own rows cover work already held, not fresh demand at a zero ceiling. AVAILABLE
    // alone cannot distinguish a full seat from one still draining a now-zero allocation.
    if effective == Some(0) {
        return ("OK".into(), format!("holds {held}; measured ceiling 0, no more work"), None);
    }
    if (available > 0 || held < own) && more.is_some() {
        return ("NEEDS WORK".into(), format!("holds {held} of {} it could run; give it {room} more{basis}", held + room), Some(room));
    }
    ("OK".into(), format!("holds {held}, runs at most {can_run}{basis}"), None)
}

/// gen3 `_totals`: each column summed over the seats that measured it, with its coverage.
fn totals(rows: &[Value]) -> Value {
    let uncapped = rows.iter().filter(|r| r["authorized_uncapped"] == true).count();
    let mut out = Map::new();
    let mut coverage = Map::new();
    for (key, field) in [("running", "running"), ("authorized_cap", "cap"), ("effective_cap", "effective_cap"),
                         ("available", "available"), ("overcommitted", "overcommitted")] {
        let values: Vec<i64> = rows.iter().filter_map(|r| r[field].as_i64()).collect();
        let less = if key == "authorized_cap" { uncapped } else { 0 };
        coverage.insert(key.into(), json!({"measured": values.len(), "unknown": rows.len() - values.len() - less}));
        out.insert(key.into(), if values.is_empty() { Value::Null } else { json!(values.iter().sum::<i64>()) });
    }
    out.insert("coverage".into(), Value::Object(coverage));
    out.insert("unknown".into(), json!(rows.iter().filter(|r| r["available"].is_null()).count()));
    out.insert("authorized_uncapped".into(), json!(uncapped));
    Value::Object(out)
}

/// gen3 `_priorities`: owner-asked rows, then `capacity.priority_ranks`: every row of the first rank, the rest up to the
/// project's effective lanes.
fn priorities(rows: &[&Value], totals: &Value, s: &Settings) -> Value {
    let ranks = s.words("capacity.priority_ranks");
    let Some(first) = ranks.first() else { return Value::Null };
    let asked = |r: &Value| r["origin"] == "owner";
    let prio = |r: &Value| py_or(&r["priority"], "");
    let mut picked: Vec<&Value> = rows.iter().copied().filter(|r| asked(r) || ranks.contains(&prio(r))).collect();
    picked.sort_by_key(|r| (!asked(r), ranks.iter().position(|p| *p == prio(r)).unwrap_or(ranks.len()), py(&r["id"])));
    let budget = totals["effective_cap"].as_i64();
    let (mut shown, mut more) = (Vec::new(), BTreeMap::<String, i64>::new());
    for r in picked {
        let p = Some(prio(r)).filter(|p| !p.is_empty()).unwrap_or_else(|| "unprioritized".into());
        if asked(r) || p == *first || budget.is_some_and(|b| (shown.len() as i64) < b) {
            shown.push(json!({"id": py(&r["id"]), "priority": p, "title": py_or(&r["title"], "?"), "owner": r["owner"],
                              "asked": asked(r)}));
        } else {
            *more.entry(p).or_default() += 1;
        }
    }
    json!({"budget": budget, "rows": shown, "more": more, "ranks": ranks})
}

/// Python's `str()` of a JSON value.
fn py(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// Python's `str(v or default)`.
fn py_or(v: &Value, default: &str) -> String {
    match v {
        Value::Null | Value::Bool(false) => default.into(),
        Value::String(s) if s.is_empty() => default.into(),
        other => py(other),
    }
}

fn n(v: &Value) -> String {
    if v.is_null() { "UNKNOWN".into() } else { py(v) }
}

/// gen3 `_title`: cut at `chars` with an ellipsis.
fn title(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars { text.into() } else { text.chars().take(chars.saturating_sub(1)).collect::<String>() + "…" }
}

/// gen3 `_seat_name`: the seat in its column, elided in the middle so the distinguishing suffix survives.
pub(crate) fn seat_name(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= SEAT_COL {
        return name.into();
    }
    let tail = (SEAT_COL - 1) / 2 + 1;
    chars[..SEAT_COL - 1 - tail].iter().chain(['…'].iter()).chain(chars[chars.len() - tail..].iter()).collect()
}

/// gen3 `_sum_text`: a total as the seats measured it; a count no seat read never renders as 0.
fn sum_text(totals: &Value, key: &str) -> String {
    let unknown = totals["coverage"][key]["unknown"].as_i64().unwrap_or(0) > 0;
    match totals[key].as_i64() {
        None if unknown => "UNKNOWN".into(),
        None => "none".into(),
        Some(v) if unknown => format!("{v} measured"),
        Some(v) => v.to_string(),
    }
}

/// gen3 `_total_text`.
fn total_text(totals: &Value, key: &str) -> String {
    let c = &totals["coverage"][key];
    if c["unknown"].as_i64().unwrap_or(0) > 0 {
        format!("{} ({} measured, {} unknown)", n(&totals[key]), c["measured"], c["unknown"])
    } else {
        n(&totals[key])
    }
}

/// gen3 `lines`.
fn lines(got: &Value, s: &Settings) -> Vec<String> {
    let strs = |v: &Value| v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>();
    let mut out = vec![HEAD.to_owned()];
    match got["mode_lines"].as_array() {
        Some(_) => out.extend(strs(&got["mode_lines"])),
        None => out.push("  modes UNKNOWN: the pool publication did not read".into()),
    }
    out.extend(strs(&got["pool_lines"]));
    out.extend(strs(&got["spend_notes"]).into_iter().map(|n| format!("  key spend {n}")));
    out.extend(crate::keybudget::lines(&got["budgets"]));
    // The usage fold's own counts, in words: how many request rows it read and how many it excluded, by class, so no
    // reader takes a bare total for a measured one. An all-invalid window says it measured nothing rather than 0.
    let uf = &got["usage_fold"];
    if !uf.is_null() {
        let said = |k: &str| uf[k].as_i64().unwrap_or(0);
        if uf["measured"].as_bool() == Some(false) {
            out.push(format!("  usage fold: UNKNOWN, {} — {} read, {} excluded", uf["why"].as_str().unwrap_or("no row carried a usable measurement"), said("request_rows_read"), said("request_rows_excluded")));
        } else {
            let classes: Vec<String> = uf["excluded"].as_object().into_iter().flatten().map(|(k, n)| format!("{n} {k}")).collect();
            out.push(format!("  usage fold: {} request row{} counted, {} excluded{}", said("request_rows_counted"),
                             if said("request_rows_counted") == 1 { "" } else { "s" }, said("request_rows_excluded"),
                             if classes.is_empty() { String::new() } else { format!(" ({})", classes.join(", ")) }));
        }
    }
    out.extend(strs(&got["api_credit"]["lines"]));
    out.extend(crate::familyboard::lines(got["family_lanes"].as_array().map(Vec::as_slice).unwrap_or_default()));
    let projects = got["projects"].as_object().cloned().unwrap_or_default();
    if projects.is_empty() {
        out.push("  no seats to show".into());
    }
    let mut keys: Vec<&String> = projects.keys().collect();
    keys.sort_by_key(|k| (k.as_str() == UNPLACED, k.as_str()));
    let title_chars = s.number("burst.title_chars").unwrap_or_default() as usize;
    for key in keys {
        let group = &projects[key.as_str()];
        let (seats, totals) = (group["seats"].as_array().map(Vec::as_slice).unwrap_or_default(), &group["totals"]);
        let seat = |r: &Value| py(&r["seat"]);
        let unknowns: Vec<String> = seats.iter().filter(|r| r["running"].is_null()).map(|r| format!("{} running unread", seat(r)))
            .chain(seats.iter().filter(|r| !r["cap_why"].is_null()).map(|r| format!("{} cap unread", seat(r))))
            .chain(seats.iter().filter(|r| r["authorized_uncapped"] == true).map(|r| format!("{} uncapped", seat(r)))).collect();
        let cap = sum_text(totals, "authorized_cap");
        out.push(format!("{key}  ({} seat{}, {} running {}{})", seats.len(), if seats.len() == 1 { "" } else { "s" },
                         sum_text(totals, "running"),
                         if cap != "none" { format!("of {cap} authorized") } else { "and no authorized cap".into() },
                         if unknowns.is_empty() { String::new() } else { format!("; {}", unknowns.join(", ")) }));
        out.push(format!("  measured totals: effective {}, AVAILABLE {}, overcommitted {}; {} unknown", total_text(totals, "effective_cap"),
                         total_text(totals, "available"), total_text(totals, "overcommitted"), totals["unknown"]));
        let counts: Vec<String> = LOAD_WORDS.iter().filter_map(|w| {
            let c = group["counts"][*w].as_i64().unwrap_or(0);
            (c > 0 || *w != "UNKNOWN").then(|| format!("{c} {w}"))
        }).collect();
        out.push(format!("  load: {}", counts.join(", ")));
        let needs: Vec<String> = group["needs_work"].as_array().into_iter().flatten().map(|x| format!("{} +{}", py(&x["seat"]), x["more"])).collect();
        out.push(format!("  NEEDS WORK: {}", if needs.is_empty() { "no seat".into() } else { needs.join(", ") }));
        if let Some(l) = group["ledger"].as_i64() {
            out.push(format!("  ledger: {l} open"));
        }
        let pri = &group["priorities"];
        if pri.is_null() {
            out.push("  priorities: UNKNOWN (task fold not read)".into());
        } else {
            let ranks = strs(&pri["ranks"]);
            let rows = pri["rows"].as_array().map(Vec::as_slice).unwrap_or_default();
            out.push(format!("  priorities (owner-asked, then {}; every {}, the rest up to {} lanes):{}", ranks.join(", then "),
                             ranks.first().map_or("", String::as_str), sum_text(totals, "effective_cap"),
                             if rows.is_empty() { " none open" } else { "" }));
            for it in rows {
                let owner = it["owner"].as_str().filter(|o| !o.is_empty()).map_or_else(|| "no owner".into(), |o| format!("held by {o}"));
                out.push(format!("    {}{} {}: {} — {owner}", if it["asked"] == true { "[owner-asked] " } else { "" }, py(&it["id"]),
                                 py(&it["priority"]), title(&py(&it["title"]), title_chars)));
            }
            for (p, c) in pri["more"].as_object().into_iter().flatten() {
                out.push(format!("    +{c} more {p}"));
            }
        }
        out.push(format!("  {:<24} {:<10} {:<13} {:>8} {:<34} {:>10} {:>9} {:>9}  {:<12} {}", "seat", "class", "live", "cap", "cap source",
                         "running", "effective", "AVAILABLE", "held", "load"));
        for r in seats {
            let name = seat(r);
            let cap = if !r["cap_why"].is_null() { "UNKNOWN".into() } else if r["cap"].is_null() { "uncapped".into() } else { py(&r["cap"]) };
            let source = title(&py_or(if r["cap_why"].is_null() { &r["cap_source"] } else { &r["cap_why"] }, "UNKNOWN"), SOURCE_COL);
            let run = r["running"].as_i64().map_or_else(|| "UNKNOWN".into(), |c| format!("{c} observed"));
            let held = match r["held_rows"].as_i64() {
                None => "UNKNOWN rows".into(),
                Some(0) => "-".into(),
                Some(h) => format!("{h} row{}", if h == 1 { "" } else { "s" }),
            };
            let klass = r["klass"].as_str().unwrap_or("UNKNOWN");
            let live: String = py_or(&r["live"], "UNKNOWN").chars().take(13).collect();
            out.push(format!("  {:<24} {:<10} {:<13} {:>8} {:<34} {:>10} {:>9} {:>9}  {:<12} {}: {}", seat_name(&name), klass, live, cap,
                             source, run, n(&r["effective_cap"]), n(&r["available"]), held, py(&r["load"]), py(&r["load_why"])));
            out.push(format!("    {name} family {}, role {}", py_or(&r["family"], "UNKNOWN"), py_or(&r["role"], "-")));
            // gen3 `lines`: the ceiling with its source and pool, or why it did not read (a seat no pool meters says why too).
            let ev = &r["effective_cap_evidence"];
            let from = match ev["source"].as_str() {
                Some(src) if ev["fallback"] != true => format!(" from {src}, pool {}", n(&ev["pool_id"])),
                _ => format!(" ({})", py_or(&r["effective_why"], "UNKNOWN")),
            };
            out.push(format!("    {name} qualified {}; measured ceiling {}{from}", n(&r["qualification"]["count"]), n(&r["effective_cap"])));
            let reached = &r["reached_429"];
            let saw = match reached["state"].as_str() {
                Some("measured") => format!("{} / {} requests over the last {} min", n(&reached["reached"]), n(&reached["requests"]), n(&reached["window_min"])),
                Some("no_traffic") => format!("no traffic (0 requests over the last {} min)", n(&reached["window_min"])),
                Some("no_proxy") => format!("no proxy ({})", py_or(&reached["why"], "the seat runs no proxy")),
                _ => format!("UNKNOWN ({})", py_or(&reached["why"], "no reading")),
            };
            out.push(format!("    {name} authorized subagent_cap {cap}; reached-seat 429s {saw} — this seat's own line, the one \
                              it reads for its own width"));
            if let Some(tools) = r["tools_words"].as_str() {
                let mood = if r["mood_asks"].is_null() { "mood: UNKNOWN (no seat token)".to_owned() } else { fleetd_seats::mood::ask_words(&r["mood_asks"]) };
                out.push(format!("    {name} {tools}; {mood}"));
            }
            if let Some(src) = r["cap_source"].as_str().filter(|x| !x.is_empty()) {
                out.push(format!("    {name} cap: {src}"));
            }
            if let Some(ended) = r["cap_expired"].as_str() {
                out.push(format!("    {name} cap expired: {ended}"));
            }
            for line in strs(&r["exemptions"]) {
                out.push(format!("    {name} exemption: {line}"));
            }
            for line in strs(&r["timed_words"]) {
                out.push(format!("    {name} timed word: {line}"));
            }
            for field in ["cap", "running", "beacon", "live"] {
                if let Some(why) = r[format!("{field}_why")].as_str().filter(|x| !x.is_empty()) {
                    out.push(format!("    {name} {field}: {why}"));
                }
            }
        }
    }
    let hidden = got["hidden"].as_object().cloned().unwrap_or_default();
    let total: i64 = hidden.values().filter_map(Value::as_i64).fold(0i64, i64::saturating_add);
    if total > 0 {
        let said: Vec<String> = hidden.iter().map(|(w, c)| format!("{w} {c}")).collect();
        out.push(format!("  hidden: {total} dead or asleep seat record{} ({}); --all lists them", if total == 1 { "" } else { "s" },
                         said.join(", ")));
    }
    out.extend(strs(&got["exemptions_elsewhere"]).into_iter().map(|w| format!("  seat word on no board seat: {w}")));
    out.extend(strs(&got["unread"]).into_iter().map(|w| format!("  unread: {w}")));
    out
}

/// The seat-exemption review over the register this board read (fleetd_seats::exemptions::read_estate), under the
/// board's settings; the user manager's units are read only when a reason names a unit or a mechanism.
/// None when the register did not read (the board already says so).
fn exemptions_of(call: &Verb, inputs: &Inputs, s: &Settings) -> Option<Result<fleetd_seats::exemptions::Reading, String>> {
    let recorded: Vec<String> = inputs.register.as_ref().ok()?.keys().cloned().collect();
    let rules = fleetd_seats::exemptions::Review::read(&|key| s.get(key));
    Some(fleetd_seats::exemptions::read_estate(call.state_root, recorded, &rules, &fleetd_infra::unit_census::user_units, call.now))
}

#[cfg(test)]
mod wave3_hardening_tests {
    use super::*;

    #[test]
    fn wave3_no_proxy_rejects_non_regular_config_yaml_and_hidden_sum_saturates() {
        let dir = std::env::temp_dir().join(format!("g5-board-w3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("config.yaml")).unwrap();

        let seat = crate::capacity::Seat {
            name: "seat-a".to_owned(),
            family: Ok("claude".to_owned()),
            project: Some("proj".to_owned()),
            gone: None,
            record: Some(json!({
                "harness": "claude-native",
                "directory": dir.to_str().unwrap(),
            })),
        };
        let res = no_proxy(&seat);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            res.is_err(),
            "directory named config.yaml must be rejected, not treated as a proxy config: {res:?}"
        );

        let doc = json!({
            "hidden": {"retired": i64::MAX, "archived": 5},
        });
        let rendered = lines(&doc, &Settings::empty());
        assert!(
            rendered.iter().any(|l| l.contains("hidden:")),
            "hidden summary must saturate without i64 overflow: {rendered:?}"
        );
    }
}
