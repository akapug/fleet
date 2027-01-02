
use crate::doorbell::{self, Aside, WakeEvent};
use crate::error::Result;
use crate::render::Row;
use crate::store::{seat_key, ChatStore};
use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Debug, Clone)]
pub struct Found {
    pub room: String,
    pub row: Row,
    /// `[dev, ino, end]` of the row in its room file: the doorbell's key.
    pub at: [u64; 3],
    pub start: u64,
    /// The row's delivery line (`wake::delivery_line`), the doorbell's headline source.
    pub line: String,
}

impl Found {
    /// The doorbell key this row is held under (`doorbell::record`'s `room|dev|ino|end`).
    pub fn key(&self) -> String {
        format!("{}|{}|{}|{}", self.room, self.at[0], self.at[1], self.at[2])
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Look {
    /// Why the doorbell rings now (`doorbell::due`), or `None`: the wait holds.
    pub why: Option<&'static str>,
    /// The doorbell's offer id when it rings (`doorbell::offer`); `chat.rung` confirms it (`doorbell::rung`).
    pub offer: Option<String>,
    /// Epoch seconds at which the look can next change with no new row: a wall's reset, `doorbell::next_check`, or a
    /// rest's end, whichever is first. `None`: only a write changes it.
    pub recheck: Option<f64>,
    /// Rows the seat's doorbell holds after this look, set-aside rows included (`plane.look_held`).
    pub held: usize,
    /// The reset of the wall episode this look held for (`wall_reset_at`).
    pub wall: Option<f64>,
    /// The keys a rest set aside: a ring offers none of them and steps over none of them.
    pub aside: BTreeSet<String>,
}

/// A watch that bundles (`fleet chat wait --bundle SECONDS`): the seconds its plain rows are held for one wake, and the epoch
/// second they are given out at whatever their age, because the watch is about to end.
#[derive(Debug, Clone, Copy)]
pub struct Bundle {
    pub every: f64,
    pub flush: Option<f64>,
    /// Fleet's own hook holds this wait: what it prints opens the agent's next turn.
    pub hook: bool,
    /// And it writes each ring into the session's own inbox, which shows it between two steps of a turn that runs.
    pub inbox: bool,
}

/// Whether a row says itself that it waits for nothing: it opens as an FYI or ends with `[NO REPLY]`, and asks for nothing
/// in its lead tags.
fn wants_nothing(text: &str, lead: &str) -> bool {
    (crate::address::declared_fyi(text) || text.trim_end().ends_with(crate::pending::NO_REPLY))
        && !["ACT", "ASK", "ANSWER"].iter().any(|t| crate::address::has_tag(lead, t))
        && !crate::pending::read_first_tag(lead)
}

/// Whether a bundling watch still brings `row` at once: the owner's, one in the seat's own DM lane that does not say it
/// [`wants_nothing`], an ask of it, an answer to it, a question put to it in a room elsewhere, or a row tagged `[P0]`.
/// Read from its sender, its room and its form, never from its prose.
pub(crate) fn never_bundled(settings: &crate::settings::Settings, seat: &str, room: &str, row: &Row, names: &[String]) -> bool {
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
    let lead = crate::address::lead_tokens(text);
    crate::needs_act::owner_message(row, settings)
        || crate::needs_act::bears_owner_name(row, &crate::needs_act::owner_names(settings))
        || (crate::store::is_lane_of(room, seat) && !wants_nothing(text, &lead) && !is_chore(row))
        || crate::address::has_tag(&lead, "P0")
        || (crate::post::brings_a_person(row) && crate::pending::names_seat(row, text, names))
        || (!crate::wait::is_service_sender(settings, row) && (crate::pending::waits_for_answer(row, names)
            || (crate::pending::read_first_tag(&lead) || answers(row, text, &lead, names)) && crate::pending::names_seat(row, text, names)))
}

/// Whether `row` is a chore of Fleet's own keeper: an order for today and not for this minute ("2 looks owed", "your rows are live"), unless it tells of a red.
pub(crate) fn is_chore(row: &Row) -> bool {
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
    row.get("from").and_then(Value::as_str) == Some("bones") && crate::address::has_tag(&crate::address::lead_tokens(text), "ACT")
        && !text.split(|c: char| !c.is_alphanumeric()).any(|word| word.eq_ignore_ascii_case("red"))
}

/// An `[ANSWER]`, or a reply to a row of this seat that does not say it [`wants_nothing`].
fn answers(row: &Row, text: &str, lead: &str, names: &[String]) -> bool {
    crate::address::has_tag(lead, "ANSWER")
        || (!wants_nothing(text, lead) && row.get("rfrom").and_then(Value::as_str).is_some_and(|to| names.iter().any(|n| crate::names::recipient_matches(to, n))))
}

/// Whether `row` only tells: an agent's, no turn of a meld, with no question and no plain order in it, or a chore ([`is_chore`]).
pub(crate) fn only_tells(settings: &crate::settings::Settings, row: &Row, names: &[String]) -> bool {
    if fleetd_infra::chat_lead::is_foreign(row) {
        return false;
    }
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
    is_chore(row) || !crate::wait::is_service_sender(settings, row)
        && !crate::address::has_tag(&crate::address::lead_tokens(text), "MELD")
        && !crate::needs_act::clear_ask(settings, text, names)
}

/// The reset of a standing `walldoor` wall for `seat`, else `None`.
/// Anything unread or already passed holds nothing.
pub fn wall_reset_at(store: &ChatStore, seat: &str, _session: Option<&str>, now: f64) -> Option<f64> {
    if !fleetd_seats::record::valid_name(seat) {
        return None;
    }
    fleetd_seats::walldoor::Door::new(store.settings_root())
        .wall_end_of(seat)
        .filter(|&reset_at| reset_at.is_finite() && now < reset_at)
}

/// `seat`'s rest record through the seat domain's one reader (fleetd-seats `wake::read::rest_record_in`: path, parse,
/// shape law), at `<fleet global>/.state/seat-rest/<seat>.json`. The fleet global dir is this store's settings root (the
/// front builds its chat store over `<global>/fleetd-front` with `<global>` as that root).
pub fn rest_record(store: &ChatStore, _settings: &crate::settings::Settings, seat: &str) -> fleetd_seats::wake::Reader<fleetd_seats::wake::rest::RestRecord> {
    fleetd_seats::wake::read::rest_record_in(&fleetd_seats::lifecycle::rest_dir(store.settings_root()), seat)
}

pub fn rest_of(store: &ChatStore, seat: &str, now: f64) -> (bool, Option<f64>) {
    use fleetd_seats::wake::{rest, Reader};
    match rest_record(store, &store.settings(), seat) {
        Reader::Absent => (false, None),
        Reader::Unknown(_) => (true, None),
        Reader::Read(rec) if rest::over(&rec, now) || rest::any_word(&rec) => (false, None),
        Reader::Read(rec) => (true, rec.until),
    }
}

/// Whether `seat` stands at a rest for pace, which leaves it open for asks ([`fleetd_seats::wake::rest::ANSWERS_ONLY`]), and
/// for them alone: one at rest because nothing is left to do is rung by any message, as if it did not rest.
pub fn answers_only(store: &ChatStore, settings: &crate::settings::Settings, seat: &str, now: f64) -> bool {
    use fleetd_seats::wake::{rest, Reader};
    matches!(rest_record(store, settings, seat), Reader::Read(rec) if !rest::over(&rec, now) && rest::answers_only(&rec) && !rest::any_word(&rec))
}

pub fn rest_refusal(store: &ChatStore, seat: &str, now: f64) -> Option<String> {
    let mut held = rest_holds_waits(store, seat, now)?;
    let register = fleetd_seats::record::Register::new(store.global_dir.join("seats"), store.settings_root().join("seats"));
    if let Ok(Some(record)) = register.get_map(seat) {
        if let Some(Ok(_)) = fleetd_seats::served::end_by_served_turn(store.settings_root(), seat, &record, now) {
            held = rest_holds_waits(store, seat, now)?;
        }
    }
    Some(format!("fleet chat wait for {seat}: {seat} is {held}, so its waiter does not re-arm and nothing was armed. Finish the step in hand, checkpoint, and end your turn; the rest's end (`fleet seat rest {seat} --end`) brings the seat back."))
}

/// The one rest test both of a resting seat's doors ask: `Some(the rest's phrase)` when `seat` rests past a wait's hold (25 s, as read here and nowhere else for this test: an open-ended rest, an `until` beyond the hold, or a record that will not read), else None.
pub fn rest_holds_waits(store: &ChatStore, seat: &str, now: f64) -> Option<String> {
    use fleetd_seats::wake::{rest, Reader};
    let settings = store.settings();
    let hold_s = 25.0;
    match rest_record(store, &settings, seat) {
        Reader::Absent => None,
        // A seat that rests for pace answers asks: its watch stays armed, and [`look`] rings it for those alone.
        Reader::Read(rec) if rest::over(&rec, now) || rest::answers_only(&rec) || rec.until.is_some_and(|until| until <= now + hold_s) => None,
        // The wall door's own rest is an account's, and the seat that reads this is running: no date of it is said here.
        Reader::Read(rec) if rec.by == fleetd_seats::walldoor::BY && rec.role.as_deref() == Some(fleetd_seats::walldoor::ROLE) => {
            Some("RESTING (its last turn was refused at a limit; fleet ends this rest itself at the first turn a model answers)".into())
        }
        Reader::Read(rec) => Some(rest::phrase_named(&rec, &rest::owner_names(store.settings_root()))),
        Reader::Unknown(why) => Some(format!("held by a rest record that will not read ({why})")),
    }
}

/// How soon a parked waiter rechecks rows set aside for a queued restart, so a call-off or taken-back promise rings them
/// promptly even if no new row arrives.
const RESTART_RECHECK_S: f64 = 15.0;

pub fn restarting(store: &ChatStore, seat: &str) -> bool {
    if moving(store, seat).is_some() {
        return true;
    }
    let primary = store.global_dir.join("seats");
    if fleetd_seats::helperdoor::pauses(&primary, seat) {
        return true;
    }
    let fallback = store.settings_root().join("fleetd-front").join("seats");
    fallback != primary && fleetd_seats::helperdoor::pauses(&fallback, seat)
}

/// The folder `seat`'s queued restart moves it into (`fleet seat relaunch SEAT --cwd DIR`, DIR not the one its record names), else None.
pub fn moving(store: &ChatStore, seat: &str) -> Option<String> {
    use fleetd_seats::relaunchqueue as rq;
    let doc = rq::read(&store.global_dir.join("seats"), seat)
        .or_else(|| rq::read(&store.settings_root().join("fleetd-front").join("seats"), seat))?;
    if doc.contains_key(rq::TAKEN_BACK) {
        return None;
    }
    let args = doc.get("args").and_then(Value::as_array)?;
    let to = args.windows(2).find(|pair| pair[0].as_str() == Some("--cwd"))?[1].as_str().filter(|to| !to.is_empty())?;
    let record = crate::restroute::record_of(store, seat);
    let from = record.get("worktree").and_then(Value::as_str);
    (from.map(std::path::Path::new) != Some(std::path::Path::new(to))).then(|| to.to_owned())
}

/// Whether `row` asks its reader to stop or take something back: such a row is never held for a move. HOLD or STOP as a
/// word, "take back" or "call off" in any case; the owner's own row also when it opens with "stop" or "hold".
fn asks_stop(settings: &crate::settings::Settings, row: &Row) -> bool {
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
    let words = || text.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|w| !w.is_empty());
    let low = text.to_lowercase();
    words().any(|w| matches!(w, "HOLD" | "STOP"))
        || ["take back", "take it back", "take that back", "call off", "call it off"].iter().any(|said| low.contains(said))
        || (crate::needs_act::owner_message(row, settings)
            && low.split_whitespace().find(|w| !w.starts_with('@') && !w.starts_with('[')).is_some_and(|w| {
                matches!(w.trim_end_matches(|c: char| !c.is_alphanumeric()), "stop" | "hold")
            }))
}

/// Whether `row` still arrives while `seat`'s restart keeps rows ([`restarting`]): the owner's rows and direct orders, but
/// in a move into another folder only one that asks to stop or take back, and fleet's own word to end a long turn.
pub fn passes_restart(store: &ChatStore, settings: &crate::settings::Settings, seat: &str, row: &Row, now: f64) -> bool {
    if moving(store, seat).is_some() {
        return asks_stop(settings, row) || restart_tell(row);
    }
    crate::needs_act::owner_message(row, settings) || direct_order(store, settings, seat, row, now)
}

/// The rows that are not for the turn that runs, as every way the seat itself reads chat asks.
pub(crate) struct ForLater<'a> {
    store: &'a ChatStore,
    settings: &'a crate::settings::Settings,
    seat: &'a str,
    until: Until,
    names: Vec<String>,
    /// The rows it was shown before: no news, so read as ever.
    had: BTreeSet<String>,
    /// A member asks in one of those it kept: he sits before the page, so the turn is to end for him.
    member: std::cell::Cell<bool>,
    /// Who asks in the turn that runs: a row of another from outside is not for it.
    first: Option<crate::delivery::AskedFirst>,
    now: f64,
}

/// What a running turn does for a member whose question waits: said beside its tool calls and in the room alike.
pub(crate) const END_FOR_HIM: &str = "finish the step you are at and end your turn";

enum Until {
    /// The seat's move into this folder.
    Moved(String),
    /// The end of the turn that began then, and the rows the doorbell still holds from before it.
    OwnTurn { began: f64, held: BTreeSet<String>, direct: bool },
    /// The end of what another asks ([`crate::delivery::AskedFirst`]); no turn is told.
    Asker,
}

impl<'a> ForLater<'a> {
    pub(crate) fn of(store: &'a ChatStore, settings: &'a crate::settings::Settings, seat: &'a str) -> Option<Self> {
        let mut first = None;
        let (until, given) = match moving(store, seat) {
            Some(to) => (Until::Moved(to), BTreeSet::new()),
            None => {
                first = crate::delivery::AskedFirst::of(store, settings, seat);
                match crate::delivery::outside_turn(store, settings, seat).filter(|turn| turn.runs()) {
                    Some(turn) => {
                        let held = doorbell::load(store, seat).map(|st| st.unrung.iter().filter_map(|e| e.get("id")?.as_str().map(str::to_owned)).collect()).unwrap_or_default();
                        (Until::OwnTurn { began: turn.began, held, direct: turn.direct }, turn.given)
                    }
                    None if first.is_some() => (Until::Asker, BTreeSet::new()),
                    None => return None,
                }
            }
        };
        let mut had = crate::delivery::whole_ids(store, seat).unwrap_or_default();
        had.extend(crate::delivery::handed_ids(store, seat));
        had.extend(given);
        let mut names: Vec<String> = crate::roster::aliases_for(store, seat).into_iter().collect();
        names.push(seat.to_owned());
        Some(Self { store, settings, seat, until, names, had, member: Default::default(), first, now: crate::readop::now_epoch_f64() })
    }

    pub(crate) fn keeps(&self, row: &Row) -> bool {
        let word = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or("");
        !self.had.contains(word("id"))
            && !self.names.iter().any(|name| crate::names::recipient_matches(word("from"), name))
            && match &self.until {
                Until::Moved(_) => crate::needs_act::addresses(self.settings, row, &self.names) && !passes_restart(self.store, self.settings, self.seat, row, self.now),
                // One from before this turn that no doorbell holds may be what the turn was started for: it is read as ever.
                until => crate::delivery::calls_from_outside(self.settings, row, &self.names)
                    && (matches!(until, Until::OwnTurn { began, held, direct } if *direct
                            && (held.contains(word("id")) || crate::readop::parse_ts_epoch(word("ts")).is_some_and(|at| at as f64 >= began.floor())))
                        || self.first.as_ref().is_some_and(|first| first.keeps(self.settings, row)))
                    && { if crate::delivery::member_asks(self.settings, row, &self.names).is_some() { self.member.set(true); } true },
            }
    }

    /// [`Self::keeps`] of the row `id` names. One that does not read is kept for a move: it comes after it, and nothing is lost.
    pub(crate) fn keeps_id(&self, id: &str) -> bool {
        crate::locate::row_by_id_for_seat(self.store, id, self.seat).map_or(self.moves(), |(_, row)| self.keeps(&row))
    }

    /// Whether the rows wait for a move. Such a row is still shown to a seat that asks for it by its id; one from outside is not.
    pub(crate) fn moves(&self) -> bool { matches!(self.until, Until::Moved(_)) }

    /// What a list of rooms says of a kept row that is a room's last.
    pub(crate) fn said_last(&self) -> &'static str {
        if self.moves() { "a message that waits for your move" } else { "a question from outside, which comes in a turn of its own" }
    }

    /// What stands in the place of `n` kept rows; None for none.
    pub(crate) fn said(&self, n: usize) -> Option<String> {
        let Until::Moved(to) = &self.until else {
            let (rows, come) = if n == 1 { ("a question from outside waits".to_owned(), "it comes in a turn of its own") } else { (format!("{n} questions from outside wait"), "they come in turns of their own") };
            let act = if self.member.get() { format!("A member of the project asks: {END_FOR_HIM}") } else { "Do nothing for it now".to_owned() };
            return (n > 0).then(|| format!("fleet chat: {rows}; {come}. {act}."));
        };
        let (rows, come) = if n == 1 { ("one message waits".to_owned(), "it comes") } else { (format!("{n} messages wait"), "they come") };
        (n > 0).then(|| format!("fleet chat: {rows} for your move to {}; {come} to you there. Do nothing for it here: end your turn, and the move is made.", crate::render::launder(to)))
    }

    /// Why a kept row takes no ack yet: closed here it would never come to the new folder.
    pub(crate) fn said_of_ack(&self) -> String {
        let Until::Moved(to) = &self.until else { return "came from outside and comes in a turn of its own, so ack it there".to_owned() };
        format!("waits for your move to {}; it comes to you there, so ack it there", crate::render::launder(to))
    }

    /// The first line of a kept row the seat asked for by its id or number.
    pub(crate) fn said_first(&self) -> String {
        let Until::Moved(to) = &self.until else { return self.said(1).unwrap_or_default() };
        format!("fleet chat: this is for after your move to {}: do it there, not here. It comes to you there.", crate::render::launder(to))
    }
}

/// `rows` without those that wait for something ([`ForLater`]): what a Stop may hold its turn for.
pub fn not_for_later(store: &ChatStore, seat: &str, mut rows: Vec<(String, Row)>) -> Vec<(String, Row)> {
    let settings = store.settings();
    if let Some(later) = ForLater::of(store, &settings, seat) { rows.retain(|(_, row)| !later.keeps(row)); }
    rows
}

/// Whether `row` is fleet's own notice telling a long-running turn to end for its queued restart (`tell_long_turn`).
fn restart_tell(row: &Row) -> bool {
    let from = row.get("from").and_then(Value::as_str).unwrap_or("");
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
    from == "bones" && crate::address::declared_act(text) && text.contains("waits for the end of this turn")
}

/// Whether `row` is a direct order (lead control / `[ACT]`, or fleet's own long-turn restart notice) that still arrives
/// while a seat's own restart is asked; owner messages pass by their own mark (`owner_message`).
pub fn direct_order(store: &ChatStore, settings: &crate::settings::Settings, seat: &str, row: &Row, now: f64) -> bool {
    crate::restroute::admits(store, settings, seat, row, now) || restart_tell(row)
}

fn rest_aside(store: &ChatStore, seat: &str, st: &mut doorbell::DoorbellState, now: f64) -> (Aside, Option<f64>) {
    match rest_of(store, seat, now) {
        (false, _) => (Aside::default(), None),
        (true, until) => (doorbell::rest_aside(st), until),
    }
}

pub fn turn_running(store: &ChatStore, session: Option<&str>, now: f64) -> bool {
    session
        .filter(|s| !s.is_empty())
        .and_then(|s| fleetd_seats::gather::hook_edges(store.fleet_global(), s, now))
        .is_some_and(|edges| edges_running(edges, now, doorbell::BUSY_HOOK_S))
}

/// How soon a parked waiter looks again whether the turn is over that keeps a row from outside waiting.
const OWN_TURN_RECHECK_S: f64 = 1.0;

/// How long a told turn is taken to run on without a word of its hooks: one call may last that long, and an end that nobody told
/// holds a row from outside no longer.
const SILENT_TURN_S: f64 = 900.0;

/// Whether a turn of `seat` runs that a row from outside would stop, as its program told it ([`crate::delivery::outside_turn`]).
/// The hooks' record is read by the session that turn began in: a roster names the chat's, and no hook writes by that one. A
/// helper's call counts, for the turn may wait for it longer than [`SILENT_TURN_S`].
pub(crate) fn told_turn_runs(store: &ChatStore, settings: &crate::settings::Settings, seat: &str, now: f64) -> bool {
    let Some(turn) = crate::delivery::outside_turn(store, settings, seat).filter(|turn| turn.runs()) else { return false };
    let (call, opened, ended) = turn.session.and_then(|s| fleetd_seats::gather::hook_times(store.fleet_global(), &s, now)).unwrap_or_default();
    edges_running((Some(call.map_or(turn.began, |at| at.max(turn.began))), opened, ended), now, SILENT_TURN_S)
}

/// The turn a hook record's (call, opened, ended) edges describe is running: a call or a turn start after its last turn
/// end, inside `window` seconds. The one reading `turn_running` and the beacon reader's `busy_hook` share.
pub fn edges_running((call, opened, ended): (Option<f64>, Option<f64>, Option<f64>), now: f64, window: f64) -> bool {
    let Some(active) = [call, opened].into_iter().flatten().reduce(f64::max) else {
        return false;
    };
    ended.is_none_or(|e| e < active) && now - active < window
}

/// Whether a turn of `session` runs as far as its hooks told, for the wait that put a ring into the session's inbox: the
/// inbox waits for the turn's next step, or for its end.
pub(crate) fn inbox_waits(store: &ChatStore, session: &str, now: f64) -> bool {
    fleetd_seats::gather::hook_times(store.fleet_global(), session, now).is_some_and(|edges| edges_running(edges, now, SILENT_TURN_S))
}

/// Of the rows from outside that would ring now, those of the asker who comes first, and the rest. A member's question goes before a
/// guest's, and nobody's before one that the agent has not answered yet ([`crate::delivery::AskedFirst`]).
fn one_askers(store: &ChatStore, settings: &crate::settings::Settings, seat: &str, theirs: Aside) -> (Aside, Aside) {
    let first = crate::delivery::AskedFirst::of(store, settings, seat);
    let row = |e: &serde_json::Map<String, Value>| Some(crate::locate::row_by_id_for_seat(store, e.get("id")?.as_str()?, seat)?.1);
    let (free, mut later): (Vec<_>, Vec<_>) = theirs.unrung.into_iter().partition(|e| first.as_ref().is_none_or(|first| row(e).is_none_or(|row| !first.before(settings, &row))));
    let (asks, guests): (Vec<_>, Vec<_>) = free.into_iter().partition(|e| crate::render::truthy(e.get("asks")));
    // One that rang before is named beside a new one, and would mark that one's turn.
    let new = asks.into_iter().chain(guests).map(|e| (true, e)).chain(theirs.owed.into_iter().map(|e| (false, e))).collect();
    let (now, rest) = crate::delivery::first_asker(settings, new, |(_, e)| row(e));
    let split = |of: Vec<(bool, _)>| {
        let (unrung, owed): (Vec<_>, Vec<_>) = of.into_iter().partition(|(new, _)| *new);
        Aside { owed: owed.into_iter().map(|(_, e)| e).collect(), unrung: unrung.into_iter().map(|(_, e)| e).collect() }
    };
    let mut others = split(rest);
    others.unrung.append(&mut later);
    (split(now), others)
}

fn open_doorbell(store: &ChatStore, seat: &str) -> Result<(crate::store::RoomLockGuard, doorbell::DoorbellState, Option<crate::statkey::Stamp>)> {
    let lock = store.named_lock(&format!("seat.{}.lock", seat_key(seat)))?;
    match doorbell::load_for_update(store, seat) {
        Ok((st, stamp)) => Ok((lock, st, Some(stamp))),
        Err(e) => {
            eprintln!("fleetd: chat.wait: degraded: cannot read the doorbell of {seat} ({e}); leaving it untouched");
            Ok((lock, doorbell::DoorbellState::default(), None))
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn look(
    store: &ChatStore,
    seat: &str,
    session: Option<&str>,
    names: &[String],
    found: &[Found],
    catch_up: bool,
    whole_scan: bool,
    now: f64,
) -> Result<Look> {
    look_bundled(store, seat, session, names, found, catch_up, whole_scan, now, None)
}

/// [`look`] for a watch that may bundle: its [`Bundle`], the keys of `found` that never wait for it ([`never_bundled`]), and
/// those that wait for another ([`only_tells`]).
/// A scan that left rows unread holds nothing back: an ask may stand among them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn look_bundled(
    store: &ChatStore,
    seat: &str,
    session: Option<&str>,
    names: &[String],
    found: &[Found],
    catch_up: bool,
    whole_scan: bool,
    now: f64,
    bundle: Option<(Bundle, &BTreeSet<String>, &BTreeSet<String>)>,
) -> Result<Look> {
    let settings = store.settings();
    let (_lock, mut st, base) = open_doorbell(store, seat)?;
    let keep = |st: &doorbell::DoorbellState| {
        if let Some(stamp) = base {
            if let Err(e) = doorbell::save_look(store, seat, st, stamp) {
                eprintln!("fleetd: chat.wait: degraded: the doorbell of {seat} was not saved ({e}); the wait goes on from memory");
            }
        }
    };
    let mut stale = false;
    let pace_rest = answers_only(store, &settings, seat, now);
    let turn = crate::delivery::outside_turn(store, &settings, seat);
    let last_turn = turn.as_ref().map(|turn| turn.began.abs());
    let told = turn.is_some();
    for f in found {
        let ev = WakeEvent { room: f.room.clone(), rows: vec![f.row.clone()], at: f.at, start: f.start, line: f.line.clone() };
        let own_turn = (turn.as_ref().is_some_and(|t| t.direct) && crate::delivery::calls_from_outside(&settings, &f.row, names))
            .then(|| crate::delivery::member_asks(&settings, &f.row, names).is_some());
        if doorbell::record_row(&settings, &mut st, &ev, seat, names, now, own_turn) {
            // An answer this seat waits on is not held by the gap between wakes, else two seats each wait it out.
            if crate::delivery::answers_ask_of(store, &f.room, &f.row, seat) {
                if let Some(entry) = st.unrung.last_mut() {
                    entry.insert("nowait".into(), Value::Bool(true));
                }
            }
            let order = direct_order(store, &settings, seat, &f.row, now);
            let pace_ask = pace_rest && crate::pending::Pending { store, settings: &settings }.asks_seat(&f.row, names);
            if asks_stop(&settings, &f.row) || restart_tell(&f.row) {
                if let Some(entry) = st.unrung.last_mut() {
                    entry.insert("stop_pass".into(), Value::Bool(true));
                }
            }
            if order || pace_ask {
                if let Some(entry) = st.unrung.last_mut() {
                    // Stamped once at record, so a look under a rest or queued restart needs no row.
                    if order {
                        entry.insert("order_pass".into(), Value::Bool(true));
                    }
                    entry.insert("rest_pass".into(), Value::Bool(true));
                }
            }
            if !st.unrung.is_empty() && st.since.is_none() {
                st.since = Some(now);
            }
            stale = true;
        }
    }
    if let Some(reset) = wall_reset_at(store, seat, session, now) {
        if stale {
            keep(&st);
        }
        let held = st.owed.len() + st.unrung.len();
        return Ok(Look { recheck: Some(reset), held, wall: Some(reset), ..Look::default() });
    }
    if st.since.is_none() && !st.unrung.is_empty() {
        st.since = Some(now);
        stale = true;
    }
    let since = st.since;
    let (mut aside, mut rest_until) = rest_aside(store, seat, &mut st, now);
    if restarting(store, seat) {
        let held_for_restart = doorbell::restart_aside(&mut st, !pace_rest, moving(store, seat).is_some());
        if !held_for_restart.is_empty() {
            let recheck_at = now + RESTART_RECHECK_S;
            rest_until = Some(rest_until.map_or(recheck_at, |r| r.min(recheck_at)));
            aside.extend(held_for_restart);
        }
    }
    let held = st.owed.len() + st.unrung.len();
    if told {
        let rooms: BTreeSet<String> = st.unrung.iter().filter_map(|e| e.get("room")?.as_str().map(str::to_owned)).collect();
        let shown: BTreeSet<String> = rooms.iter().flat_map(|room| crate::delivery::shown_past(store, &settings, room, seat, session)).collect();
        let token = |e: &serde_json::Map<String, Value>| Some(crate::cursor::occurrence(e.get("at")?.get(0)?.as_u64()?, e.get("at")?.get(1)?.as_u64()?, e.get("start")?.as_u64()?));
        st.unrung.retain(|e| token(e).is_none_or(|token| !shown.contains(&token)));
    }
    let moved = doorbell::forget_read(store, &settings, &mut st, seat, session, now);
    stale |= moved || st.owed.len() + st.unrung.len() != held;
    let busy = turn_running(store, session, now);
    let decide = |st: &doorbell::DoorbellState| match bundle {
        Some((b, at_once, tells)) => doorbell::bundle_due(&settings, st, now, busy && !b.inbox, at_once, tells, if whole_scan { b.every } else { 0.0 }, b.flush, b.hook && !busy),
        None => (doorbell::due(&settings, st, now, catch_up, busy), doorbell::next_check(&settings, st, now, busy)),
    };
    // A row from outside opens a turn of its own: it rings in none that runs, and not with one of ours or right behind it.
    if told {
        let theirs = doorbell::outside_aside(&mut st, false);
        if !theirs.is_empty() {
            // Its hooks may still say that the turn runs, a moment after its end was told. A ring stands until a turn began after it.
            let runs = busy || told_turn_runs(store, &settings, seat, now)
                || st.last.is_some_and(|last| now - last < RESTART_RECHECK_S && last_turn.is_none_or(|began| began <= last));
            // One asker at a time: the others' rows ring in the turns after it.
            let (theirs, others) = if runs { (theirs, Aside::default()) } else { one_askers(store, &settings, seat, theirs) };
            let asks = !runs && theirs.unrung.iter().any(|e| crate::render::truthy(e.get("asks")));
            let mut waits = Aside::default();
            if asks {
                // The agent ended its turn for him ([`crate::boundary`]): his question comes first, and ours after it.
                (waits.owed, waits.unrung) = (std::mem::take(&mut st.owed), std::mem::take(&mut st.unrung));
                st = doorbell::with_aside(st, theirs);
                let first = doorbell::outside_aside(&mut st, true);
                (waits.owed, waits.unrung) = ([waits.owed, std::mem::take(&mut st.owed)].concat(), [waits.unrung, std::mem::take(&mut st.unrung)].concat());
                st = doorbell::with_aside(st, first);
            } else if runs || decide(&st).0.is_some() {
                waits = theirs;
            } else {
                st = doorbell::with_aside(st, theirs);
            }
            if !waits.is_empty() || !others.unrung.is_empty() {
                let recheck_at = now + OWN_TURN_RECHECK_S;
                rest_until = Some(rest_until.map_or(recheck_at, |r| r.min(recheck_at)));
            }
            aside.extend(waits);
            aside.extend(others);
        }
    }
    let aside_keys = aside.keys();
    let carried: BTreeSet<String> = found.iter().map(Found::key).filter(|k| !aside_keys.contains(k)).collect();
    stale |= doorbell::settle_uncarried(store, &settings, &mut st, &carried, whole_scan);
    if !st.owed.is_empty() && st.last.is_none() {
        st.last = Some(now);
        stale = true;
    }
    let why = decide(&st).0;
    let offer = why.map(|w| doorbell::offer(store, &settings, &mut st, seat, w, session).0);
    if let Some(rid) = offer.as_deref() {
        doorbell::narrow_offer(&mut st, rid, &carried);
    }
    stale |= offer.is_some();
    let mut recheck = decide(&st).1;
    if busy && bundle.is_some_and(|(b, ..)| b.hook) {
        recheck = recheck.map(|at| at.min(now + 20.0)); // the turn may end meanwhile, and an idle agent hears sooner
    }
    if let Some(until) = rest_until {
        recheck = Some(recheck.map_or(until, |r| r.min(until)));
    }
    let mut whole = doorbell::with_aside(st, aside);
    // What stood without the rows set aside reads as nothing held: the time those wait since stays theirs.
    if whole.since.is_none() && !whole.unrung.is_empty() {
        whole.since = since;
    }
    if stale {
        keep(&whole);
    }
    Ok(Look { why, offer, recheck, held: whole.owed.len() + whole.unrung.len(), wall: None, aside: aside_keys })
}

pub fn rung(store: &ChatStore, seat: &str, offer: &str, now: f64) -> Result<bool> {
    confirm(store, seat, offer, now, Confirmation::Last)
}

pub(crate) enum Confirmation<'a> {
    Delegate,
    Rooms(BTreeSet<&'a str>),
    Last,
}

pub(crate) fn confirm(store: &ChatStore, seat: &str, offer: &str, now: f64, how: Confirmation<'_>) -> Result<bool> {
    let (_lock, mut st, _) = open_doorbell(store, seat)?;
    let moved = match how {
        // Keep the offer unrung as before: a helper's touch is not evidence the seat saw it.
        Confirmation::Delegate => st.offers.iter().any(|(id, _)| id == offer),
        Confirmation::Rooms(rooms) => doorbell::rung_rooms(&mut st, offer, &rooms, now),
        Confirmation::Last => doorbell::rung(&store.settings(), &mut st, offer, now),
    };
    if moved {
        if let Err(e) = doorbell::save(store, seat, &st) {
            eprintln!("fleetd: chat.rung: could not keep the owed rows of {seat} ({e}); leaving the wake cursor behind");
            return Ok(false);
        }
    }
    Ok(moved)
}

pub use fleetd_infra::time::now_epoch as epoch_now;
