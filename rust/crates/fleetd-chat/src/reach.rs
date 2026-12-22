//! READ. `chat.pending` answers, for the asks its caller sent, each review ask's wait (`review-waiting` or
//! `review-overdue`, its age, its clock and its place in the reviewer's queue) and each addressed row past `chat.reach_s`
//! that never reached its seat.
//!
//! ACT. The resident's beacon pass runs [`sweep`]: an addressed row that has not reached its seat (no wake or delivery
//! cursor of the seat's stands past it: it never rang and was never read) within `chat.reach_s` is typed whole into the
//! seat's pane through the `fleet seat type` door (one row a seat a pass, the oldest first), and when the door refuses, its lead is told how the seat stays
//! reachable on its harness; a review ask past `chat.review_reroute_s` is rerouted once to a reviewer of another family
//! than its author's with a free lane, or its author is told none is free. A rerouted ask that names its dispatch row ("(row
//! <id>)", `fab dispatch send`) carries that row on to the new reviewer through the front's dispatch door
//! (`Seams::supersede_review`, a superseding send), so the new reviewer holds the verdict door `fab dispatch verdict`
//! keeps for a row's recipient; an ask with no row, or a refused send, is rerouted as advisory and names whose door it
//! stays. Each act is latched by row and seat in
//! `<state root>/.state/reach.json` only once it went through, so a refused act is tried again on the next pass and an
//! act that went through is never repeated, across passes and restarts. The first pass a front ever runs (no latch file)
//! takes what is already overdue as its baseline and acts on none of it: a new front never floods the fleet with its
//! backlog. `0` turns either clock off.

use crate::address;
use crate::deafwake::SENDER;
use crate::names::{canonical, recipient_matches};
use crate::owedindex::{self, Query};
use crate::pending::{epoch, recipients, roster_keys, Fault, Owe, ASK_CLOSE};
use crate::render::truthy;
use crate::roster;
use crate::settings::Settings;
use crate::store::{slug, ChatStore};
use fleetd_infra::fs::{create_private_dirs, read_regular, replace_atomic, ReplaceOptions};
use fleetd_seats::duty::TypeAs;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Swept {
    pub reached: usize,
    pub rerouted: usize,
    pub baseline: usize,
}

impl Swept {
    pub fn acted(&self) -> bool {
        self.reached > 0 || self.rerouted > 0
    }
}

/// The clocks' reading for `chat.pending` and the sweep.
#[derive(Debug, Default)]
pub(crate) struct Clocks {
    pub review_waits: Vec<Value>,
    pub reach_overdue: Vec<Value>,
    /// Every `id:seat` key still owed this pass, so the latch keeps only those.
    owed_keys: BTreeSet<String>,
    /// Each reviewer's open review asks (canonical name -> count), the queue a reroute target is picked by.
    active: BTreeMap<String, usize>,
}

/// The tag the sweep's wake line and lead note carry; a row of [`SENDER`] tagged with it is the sweep's own and never chased.
const REACH: &str = "[reach]";
const REVIEW_REROUTE: &str = "[REVIEW-REROUTE]";
const REVIEW_NEEDLES: [&str; 25] = [
    "review ask", "xrev", "re-read", "reread", "re-review", "cross-family read", "please review",
    "needs review", "needs a review", "needs your review", "review this", "review it", "review that",
    "review my", "review our", "review lane", "review tip", "review pr", "review patch", "review diff",
    "review the lane", "review the tip", "review the pr", "review the patch", "review the diff",
];

fn latch_path(root: &Path) -> PathBuf {
    root.join(".state").join("reach.json")
}

fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// Text-derived review-ask signals computed once per row without retaining the full text body.
#[derive(Default)]
pub(crate) struct ReviewAskText {
    pub declared_fyi: bool,
    pub review_tag: bool,
    pub ask_shaped: bool,
    pub has_needle: bool,
}

/// Extract review-ask text predicates in one zero-copy pass over `text`.
pub(crate) fn scan_review_ask_text(text: &str) -> ReviewAskText {
    // Every entry in REVIEW_NEEDLES contains "review", "xrev", or "read" (and `[REVIEW...]` contains "review").
    let maybe_review = contains_ascii_ci(text, "review")
        || contains_ascii_ci(text, "xrev")
        || contains_ascii_ci(text, "read");
    if !maybe_review {
        return ReviewAskText {
            declared_fyi: false,
            review_tag: false,
            ask_shaped: false,
            has_needle: false,
        };
    }
    let declared_fyi = address::declared_fyi(text);
    if declared_fyi {
        return ReviewAskText {
            declared_fyi: true,
            review_tag: false,
            ask_shaped: false,
            has_needle: false,
        };
    }
    let lead = address::lead_tokens(text);
    let review_tag = address::has_tag(&lead, "REVIEW");
    let has_needle = review_tag || REVIEW_NEEDLES.iter().any(|n| contains_ascii_ci(text, n));
    if !has_needle {
        return ReviewAskText {
            declared_fyi: false,
            review_tag: false,
            ask_shaped: false,
            has_needle: false,
        };
    }
    let ask_shaped = review_tag || address::has_tag(&lead, "ASK") || address::declared_act(text);
    ReviewAskText { declared_fyi: false, review_tag, ask_shaped, has_needle }
}

/// Shared review-ask classifier used by both [`is_review_ask`] and [`crate::owedindex`] during room fold.
#[allow(clippy::too_many_arguments)]
pub(crate) fn is_review_ask_parts(
    from: Option<&str>,
    kind: Option<&str>,
    dm: bool,
    tagged_review: bool,
    paged_ask: bool,
    text: &ReviewAskText,
) -> bool {
    if from.is_some_and(|f| f.eq_ignore_ascii_case(SENDER)) {
        return false;
    }
    if kind.is_some_and(|k| k.eq_ignore_ascii_case("build")) {
        return false;
    }
    if kind.is_some_and(|k| k.eq_ignore_ascii_case("review")) || tagged_review {
        return true;
    }
    if text.declared_fyi || !text.has_needle {
        return false;
    }
    if text.review_tag {
        return true;
    }
    text.ask_shaped || paged_ask || dm
}

fn is_review_ask(row: &Map<String, Value>) -> bool {
    if truthy(row.get("ack")) || truthy(row.get("react")) || truthy(row.get("ambient")) {
        return false;
    }
    let text = row.get("text").and_then(Value::as_str).unwrap_or("");
    let scanned = scan_review_ask_text(text);
    let tagged_review = crate::tags::form(row).is_some_and(|items| {
        items.iter().any(|it| {
            it.get("tag").and_then(Value::as_str) == Some("ask")
                && it.get("attrs").and_then(|a| a.get("kind")).and_then(Value::as_str) == Some("review")
        })
    });
    let paged_ask = scanned.has_needle && !scanned.declared_fyi && !scanned.ask_shaped && crate::tags::paged_ask(row);
    is_review_ask_parts(
        row.get("from").and_then(Value::as_str),
        row.get("kind").and_then(Value::as_str),
        truthy(row.get("dm")),
        tagged_review,
        paged_ask,
        &scanned,
    )
}

fn reach_eligible(settings: &Settings, row: &Map<String, Value>) -> bool {
    if truthy(row.get("ack")) || truthy(row.get("react")) || truthy(row.get("ambient")) {
        return false;
    }
    let from = row.get("from").and_then(Value::as_str).unwrap_or("").trim();
    if from.is_empty() || from.eq_ignore_ascii_case(ASK_CLOSE) {
        return false;
    }
    let text = row.get("text").and_then(Value::as_str).unwrap_or("");
    if from.eq_ignore_ascii_case(SENDER) && text.contains(REACH) {
        return false;
    }
    if closed_meld_outcome(text) {
        return false;
    }
    !(address::declared_fyi(text) && !crate::needs_act::owner_message(row, settings))
}

/// Whether the row is the outcome a meld closed on: an outcome block, ended by the meld's own [DONE].
pub(crate) fn closed_meld_outcome(text: &str) -> bool {
    text.trim_end().ends_with("[DONE]") && crate::meld::block::reported_outcome(text).is_some()
}

type SeenCache = HashMap<(String, String), Option<(u64, u64, u64)>>;
type RoomMetaCache = HashMap<String, Option<(u64, u64)>>;

/// The seams a sender's own view (chat.pending) has none of: it acts on nothing, so it reads no turn.
struct NoSeams;
impl crate::deafwake::Seams for NoSeams {
    fn type_wake(&self, _seat: &str, _text: &str) -> TypeAs { TypeAs::Refused("a read types nothing".into()) }
    fn lead(&self, _seat: &str) -> Option<String> { None }
    fn post(&self, _text: &str, _key: &str) -> Result<bool, String> { Ok(false) }
}

/// Whether the row has reached its seat's TURN: a wake or delivery cursor of the seat stands at or past the row's end on
/// the same file, unless the row is an owed [ACT] that arrived while the seat sat between turns and no turn has opened
/// since (a background run's tool-boundary hook moves the cursor while the main thread takes no turn).
/// A row in a generation of the room's file the live one replaced is old and counts as reached (nothing to escalate).
/// Memoizes `seen_through` per `(room, seat)` and room metadata per `room` for the duration of one read pass.
fn reached_cached(store: &ChatStore, owe: &Owe, seat: &str, caches: &mut ReachedCaches<'_>) -> bool {
    let seen = *caches.seen
        .entry((owe.room.clone(), seat.to_owned()))
        .or_insert_with(|| crate::wait::seen_through(store, &owe.room, seat));
    let at_or_past = match seen {
        Some((dev, ino, off)) => (dev, ino) != (owe.dev, owe.ino) || off >= owe.end,
        None => {
            use std::os::unix::fs::MetadataExt;
            let meta = *caches.rooms
                .entry(owe.room.clone())
                .or_insert_with(|| std::fs::metadata(store.room_path(&owe.room)).ok().map(|st| (st.dev(), st.ino())));
            meta != Some((owe.dev, owe.ino))
        }
    };
    // A cursor at EOF is where a tool-boundary hook of a BACKGROUND run leaves it: a seat between turns reads the row with
    // no turn to take it. Only an owed [ACT] is retyped then (never a plain note, a review ask, a [reach] note or a HOLD).
    at_or_past && !owed_act_no_turn(store, owe, seat, caches)
}

/// The memo a reach pass keeps: the seat's furthest cursor per room, the room file's metadata, and the seat's hook turn
/// edges (the [ACT] check reads the last one).
struct ReachedCaches<'a> {
    seen: SeenCache,
    rooms: RoomMetaCache,
    turns: TurnCache,
    seams: Option<&'a dyn crate::deafwake::Seams>,
    now: f64,
}

impl ReachedCaches<'_> {
    fn new(seams: Option<&dyn crate::deafwake::Seams>, now: f64) -> ReachedCaches<'_> {
        ReachedCaches { seen: HashMap::new(), rooms: HashMap::new(), turns: HashMap::new(), seams, now }
    }
}

/// A seat's hook turn edges `(call, opened, ended)`, memoized per seat for one read pass.
type TurnCache = HashMap<String, Option<(Option<f64>, Option<f64>, Option<f64>)>>;

/// Whether `owe` is an owed [ACT] to `seat` that arrived while the seat sat between turns and no turn has opened since: its counters show its last turn ended before the row was posted and its newest turn start is not after that end.
fn owed_act_no_turn(store: &ChatStore, owe: &Owe, seat: &str, caches: &mut ReachedCaches<'_>) -> bool {
    let Some(seams) = caches.seams else { return false };
    if !crate::address::declared_act(owe.row.get("text").and_then(Value::as_str).unwrap_or("")) {
        return false;
    }
    let Some(ts) = epoch(owe.row.get("ts")) else { return false };
    let now = caches.now;
    let Some((_, opened, ended)) = caches.turns.entry(fold(seat)).or_insert_with(|| {
        // A record that dates no edge at all is UNKNOWN, never "no turn ever".
        match seams.seat_turn(seat, store, now) {
            Some((call, opened, ended)) if [call, opened, ended].iter().any(Option::is_some) => Some((call, opened, ended)),
            _ => None,
        }
    }).as_ref() else {
        return false;
    };
    // A turn was running at the row's arrival (its start after the last end), so its hook would have handed it over.
    if opened.is_some_and(|o| ended.is_none_or(|e| o > e)) {
        return false;
    }
    ended.is_some_and(|e| e < ts as f64) && opened.is_none_or(|o| ended.is_some_and(|e| o <= e))
}

fn seat_field<'a>(rows: &'a Map<String, Value>, seat: &str, keys: &[&str]) -> Option<&'a Value> {
    let row = roster::seat_row(seat, rows)?;
    keys.iter().find_map(|k| row.get(*k)).filter(|v| !v.is_null())
}

fn family(rows: &Map<String, Value>, seat: &str) -> Option<String> {
    seat_field(rows, seat, &["family", "model_family"])
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

fn fold(name: &str) -> String {
    canonical(name).unwrap_or_else(|| name.to_ascii_lowercase())
}

/// How a seat on its harness stays reachable (the owner's one rule, each harness's own mechanism), from its roster row: a
/// hookless seat by the typed wake into its pane (it arms no wait), else its own beacon (`beaconcensus::own_arm`, its
/// `beacons.arm_recipes` recipe): the Monitor call where that recipe follows, else the one-shot re-armed each wake. It
/// keyed on harness words no roster row carries ("claude", "claudecode") and taught any seat it missed a Monitor.
fn mechanism_with(settings: &Settings, row: Option<&Map<String, Value>>, seat: &str) -> String {
    let record = row.cloned().unwrap_or_default();
    if record.get("harness").and_then(Value::as_str).is_some_and(|h| fleetd_seats::recipe::hookless(h, Some(&record))) {
        return "the fleet-side typed wake into its pane (it arms no `fleet chat wait`)".to_owned();
    }
    let arm = crate::beaconcensus::own_arm(settings, &record, seat);
    if arm.warm {
        arm.call
    } else {
        format!("a background wait re-armed on every wake: `{}`", arm.command)
    }
}

/// The `fleet seat state` verdict words a review never reroutes onto, lowercased: the seat is dead, in custody (archived, retired, parked), resting or walled (a rest, the wall door's own included, reads Paused), or cut off, so the ask would sit exactly as unanswered as on the seat it left.
const DEAD_VERDICTS: [&str; 9] = ["gone", "archived", "retired", "paused", "cut off", "asleep", "saved only", "crashed", "parked"];

/// Whether `states` (canonical seat name -> its `fleet seat state` word) proves `name` a dead candidate. A seat no
/// verdict read for stays eligible: an unreadable census must not silence the reroute, only a proven dead seat is passed over.
fn dead_candidate(states: &BTreeMap<String, String>, name: &str) -> bool {
    states.get(&fold(name)).is_some_and(|st| DEAD_VERDICTS.contains(&st.trim().to_ascii_lowercase().as_str()))
}

/// Whether `reviewer` is at work on a review ask in `room`: a row of its own there after the ask (at `asked`) and inside the last `window_s`.
fn reviewer_at_work(store: &ChatStore, room: &str, reviewer: &str, asked: f64, now: f64, window_s: f64) -> bool {
    let Ok(rows) = crate::read::read_room_all(store, room) else { return false };
    rows.iter().any(|r| {
        recipient_matches(&r.from, reviewer)
            && epoch(Some(&Value::String(r.ts.clone()))).is_some_and(|ts| ts as f64 > asked && ts as f64 > now - window_s)
    })
}

/// The seats that authored a review ask, none of whom may read it: its poster, the seat an [ACT] dispatch ask names as asking ("[ACT] @READER ASKER asks a review of...", posted by the `dispatches` machine sender, which is no seat), and what the dispatch door reads of the row it names (its sender, its tip's `Fleet-Seat` author).
fn authors_of(wait: &Value, seams: &dyn crate::deafwake::Seams) -> (Vec<String>, Option<String>) {
    let text = wait["text"].as_str().unwrap_or("");
    let mut out: Vec<String> = Vec::new();
    let asker = text.split_once(" asks a ").and_then(|(head, _)| head.split_whitespace().last())
        .filter(|s| !s.starts_with('@') && crate::names::is_seat_token(s));
    let (door, unknown) = match dispatch_row(text).map(|row| seams.review_authors(row)) {
        Some(Ok(seats)) => (seats, None),
        Some(Err(why)) => (Vec::new(), Some(why)),
        None => (Vec::new(), None),
    };
    for name in wait["from"].as_str().into_iter().chain(asker).map(str::to_owned).chain(door) {
        if !name.is_empty() && !out.iter().any(|a| recipient_matches(a, &name)) {
            out.push(name);
        }
    }
    (out, unknown)
}

/// Roster-only eligibility check for a reroute candidate (before checking live `fleet seat state` verdicts): never an
/// author or the stalled reader, and, where an author's family reads, never a seat of an author's family.
fn roster_candidate_eligible(
    rows: &Map<String, Value>,
    name: &str,
    val: &Value,
    authors: &[String],
    stalled: &str,
    author_families: &[String],
) -> Option<i64> {
    let obj = val.as_object()?;
    if authors.iter().any(|a| recipient_matches(name, a)) || recipient_matches(name, stalled)
        || obj.get("resting").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let down = obj.get("state").and_then(Value::as_str).is_some_and(|st| {
        matches!(st.to_ascii_lowercase().as_str(), "resting" | "down" | "crashed" | "gone" | "vacant")
    });
    let free = obj.get("free_lanes").and_then(Value::as_i64).unwrap_or(1);
    let same_family = !author_families.is_empty() && family(rows, name).is_none_or(|cf| author_families.contains(&cf));
    if down || free <= 0 || same_family {
        return None;
    }
    Some(free)
}

/// The families of a review's authors that the roster reads.
fn author_families(rows: &Map<String, Value>, authors: &[String]) -> Vec<String> {
    authors.iter().filter_map(|a| family(rows, a)).collect()
}

/// A reviewer who is none of `authors`, of another family than theirs, not `stalled`, awake and with a free lane, never
/// a seat its `fleet seat state` reads dead ([`DEAD_VERDICTS`]) nor one `held` (the one wall reader's rest, wall door or
/// hold): the fewest open reviews first, then the most free lanes, then the name. None when no such reader is free: the ask then stays where it is, never with its author.
fn reviewer(rows: &Map<String, Value>, authors: &[String], stalled: &str, active: &BTreeMap<String, usize>, states: &BTreeMap<String, String>, held: &dyn Fn(&str) -> bool) -> Option<String> {
    let families = author_families(rows, authors);
    let mut best: Option<(usize, i64, String)> = None;
    for (name, val) in rows {
        let Some(free) = roster_candidate_eligible(rows, name, val, authors, stalled, &families) else {
            continue;
        };
        if dead_candidate(states, name) || held(name) {
            continue;
        }
        let key = (active.get(&fold(name)).copied().unwrap_or(0), -free, name.clone());
        if best.as_ref().is_none_or(|b| key < *b) {
            best = Some(key);
        }
    }
    best.map(|(_, _, name)| name)
}

/// The clocks over every owed addressed row; `sender` keeps only the asks one seat sent (`chat.pending`'s view).
pub(crate) fn read(store: &ChatStore, settings: &Settings, sender: Option<&str>, now: f64) -> Clocks {
    read_with_roster(store, settings, sender, None, now, Some(&NoSeams)).0
}

#[allow(clippy::too_many_arguments)]
fn compute_clocks(
    store: &ChatStore,
    settings: &Settings,
    rows: &Map<String, Value>,
    keys: &BTreeMap<String, String>,
    owes: Vec<Owe>,
    sender: Option<&str>,
    latched: Option<&Map<String, Value>>,
    now: f64,
) -> Clocks {
    let track_owed_keys = latched.is_some();
    let mut indexed: Vec<(Option<i64>, Owe)> = owes.into_iter().map(|o| (epoch(o.row.get("ts")), o)).collect();
    indexed.sort_by(|(ta, a), (tb, b)| ta.unwrap_or(0).cmp(&tb.unwrap_or(0)).then_with(|| a.rid.cmp(&b.rid)));
    let (reroute_s, reach_s) = (settings.int("chat.review_reroute_s").max(0), settings.int("chat.reach_s").max(0));
    let max_age_s = settings.int("chat.reach_max_age_s").max(0);
    let mut out = Clocks::default();
    let mut caches = ReachedCaches::new(None, now);
    for (ts_opt, owe) in &indexed {
        let from = owe.row.get("from").and_then(Value::as_str).unwrap_or("");
        let Some(ts) = *ts_opt else { continue };
        let age_s = (now - ts as f64).max(0.0);
        // Only the sweep acts, so only it passes an ancient row over; `chat.pending` (no latch) still shows it.
        let ancient = latched.is_some() && max_age_s > 0 && age_s > max_age_s as f64;
        let mine = sender.is_none_or(|s| recipient_matches(from, s));
        let review = is_review_ask(&owe.row);
        if !mine && !track_owed_keys && !review {
            continue;
        }
        let mut reach: Option<bool> = None;
        let text = owe.row.get("text").and_then(Value::as_str).unwrap_or("");
        let mut room: Option<String> = None;
        // Roster seats only (unresolved = false): a mentioned name no seat holds has nobody to reach.
        for (cf, shown) in recipients(&owe.row, keys, false) {
            if recipient_matches(&cf, from) || !owe.to.contains(&cf) {
                continue;
            }
            // Always record owed_keys before latch short-circuiting so `latch.retain` prunes resolved asks accurately.
            if track_owed_keys {
                out.owed_keys.insert(format!("{}:{cf}", owe.rid));
            }
            if review {
                let place = {
                    let n = out.active.entry(cf.clone()).or_default();
                    *n += 1;
                    *n
                };
                if mine {
                    let overdue = reroute_s > 0 && age_s >= reroute_s as f64;
                    let skip_review = ancient || latched.is_some_and(|l| {
                        !overdue || l.contains_key(&format!("review:{}:{}", owe.rid, fold(&shown)))
                    });
                    if !skip_review {
                        let room_slug = room.get_or_insert_with(|| slug(&owe.room));
                        out.review_waits.push(json!({
                            "id": owe.rid, "room": room_slug.as_str(), "from": from, "reviewer": shown,
                            "state": if overdue { "review-overdue" } else { "review-waiting" }, "overdue": overdue,
                            "age_s": age_s, "reroute_after_s": reroute_s,
                            "remaining_s": if reroute_s > 0 { (reroute_s as f64 - age_s).max(0.0) } else { 0.0 },
                            "queue_position": place, "text": text,
                        }));
                    }
                }
            }
            if mine && !ancient && reach_s > 0 && age_s >= reach_s as f64 {
                let reach_latched = latched.is_some_and(|l| l.contains_key(&format!("{}:{}", owe.rid, fold(&shown))));
                if !reach_latched {
                    let eligible = *reach.get_or_insert_with(|| reach_eligible(settings, &owe.row));
                    if eligible && !reached_cached(store, owe, &shown, &mut caches) {
                        let hold = latched.is_some() && {
                            let names: Vec<String> = roster::aliases_for(store, &cf).into_iter().collect();
                            crate::deliverable::hold_row(settings, &owe.row, &names)
                        };
                        if !hold {
                            let room_slug = room.get_or_insert_with(|| slug(&owe.room));
                            out.reach_overdue.push(json!({
                                "id": owe.rid, "room": room_slug.as_str(), "from": from, "seat": shown, "age_s": age_s, "threshold_s": reach_s,
                                "mechanism": mechanism_with(settings, roster::seat_row(&shown, rows), &shown), "text": text,
                            }));
                        }
                    }
                }
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn compute_clocks_swept(
    store: &ChatStore,
    settings: &Settings,
    rows: &Map<String, Value>,
    keys: &BTreeMap<String, String>,
    swept: owedindex::ReachSweepData,
    latch: &Map<String, Value>,
    now: f64,
    seams: &dyn crate::deafwake::Seams,
) -> Clocks {
    let (reroute_s, reach_s) = (settings.int("chat.review_reroute_s").max(0), settings.int("chat.reach_s").max(0));
    let max_age_s = settings.int("chat.reach_max_age_s").max(0);
    let mut out = Clocks {
        review_waits: Vec::new(),
        reach_overdue: Vec::new(),
        owed_keys: swept.owed_keys,
        active: swept.active,
    };
    let mut caches = ReachedCaches::new(Some(seams), now);
    for owe in &swept.owes {
        let from = owe.row.get("from").and_then(Value::as_str).unwrap_or("");
        let Some(ts) = epoch(owe.row.get("ts")) else { continue };
        let age_s = (now - ts as f64).max(0.0);
        if max_age_s > 0 && age_s > max_age_s as f64 {
            continue;
        }
        let review = is_review_ask(&owe.row);
        let mut reach: Option<bool> = None;
        let text = owe.row.get("text").and_then(Value::as_str).unwrap_or("");
        let mut room: Option<String> = None;
        for (cf, shown) in recipients(&owe.row, keys, false) {
            if recipient_matches(&cf, from) || !owe.to.contains(&cf) {
                continue;
            }
            if review {
                let overdue = reroute_s > 0 && age_s >= reroute_s as f64;
                if overdue && !latch.contains_key(&format!("review:{}:{}", owe.rid, fold(&shown))) {
                    let place = swept
                        .review_positions
                        .get(&(owe.rid.clone(), cf.clone()))
                        .copied()
                        .unwrap_or(1);
                    let room_slug = room.get_or_insert_with(|| slug(&owe.room));
                    out.review_waits.push(json!({
                        "id": owe.rid, "room": room_slug.as_str(), "from": from, "reviewer": shown,
                        "state": "review-overdue", "overdue": true,
                        "age_s": age_s, "reroute_after_s": reroute_s,
                        "remaining_s": 0.0,
                        "queue_position": place, "text": text,
                    }));
                }
            }
            if reach_s > 0 && age_s >= reach_s as f64 && !latch.contains_key(&format!("{}:{}", owe.rid, fold(&shown))) {
                let eligible = *reach.get_or_insert_with(|| reach_eligible(settings, &owe.row));
                if eligible && !reached_cached(store, owe, &shown, &mut caches) {
                    let names: Vec<String> = roster::aliases_for(store, &cf).into_iter().collect();
                    if !crate::deliverable::hold_row(settings, &owe.row, &names) {
                        let room_slug = room.get_or_insert_with(|| slug(&owe.room));
                        out.reach_overdue.push(json!({
                            "id": owe.rid, "room": room_slug.as_str(), "from": from, "seat": shown, "age_s": age_s, "threshold_s": reach_s,
                            "mechanism": mechanism_with(settings, roster::seat_row(&shown, rows), &shown), "text": text,
                        }));
                    }
                }
            }
        }
    }
    out
}

fn read_with_roster(
    store: &ChatStore,
    settings: &Settings,
    sender: Option<&str>,
    latched: Option<&Map<String, Value>>,
    now: f64,
    seams: Option<&dyn crate::deafwake::Seams>,
) -> (Clocks, std::sync::Arc<Map<String, Value>>) {
    let (rows, _) = roster::roster_checked_shared(store);
    let keys = roster_keys(&rows);
    let mut faults: Vec<Fault> = Vec::new();
    if sender.is_none() {
        if let Some(latch) = latched {
            let reroute_s = settings.int("chat.review_reroute_s").max(0);
            let reach_s = settings.int("chat.reach_s").max(0);
            let max_age_s = settings.int("chat.reach_max_age_s").max(0);
            let swept = owedindex::query_reach_sweep(
                store, &keys, latch, now, reach_s, reroute_s, max_age_s, &mut faults,
            );
            let out = compute_clocks_swept(store, settings, &rows, &keys, swept, latch, now, seams.unwrap_or(&NoSeams));
            return (out, rows);
        }
    }
    let names: BTreeSet<String> = keys.keys().cloned().collect();
    let owes = match (sender, latched) {
        (Some(s), None) => match canonical(s) {
            Some(sender_canon) => owedindex::query_reach_for_sender(store, &sender_canon, &names, &mut faults),
            None => return (Clocks::default(), rows),
        },
        _ => owedindex::query_batch(store, &[Query::To { names, only_from_fold: None }], &mut faults)
            .pop()
            .unwrap_or_default(),
    };
    let out = compute_clocks(store, settings, &rows, &keys, owes, sender, latched, now);
    (out, rows)
}

/// The dispatch row an [ACT] review ask names (`fab dispatch send` writes "(row <id>)", its id cut to 12 hex digits).
fn dispatch_row(text: &str) -> Option<&str> {
    text.match_indices("(row ").find_map(|(at, open)| {
        let rest = &text[at + open.len()..];
        let id = &rest[..rest.find(')')?];
        (id.len() >= 8 && id.len() <= 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
    })
}

fn load_latch(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    match read_regular(path) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => Ok(Some(m)),
            _ => Err(format!("{} is not a JSON object", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

fn save_latch(path: &Path, latch: &Map<String, Value>) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        create_private_dirs(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let body = serde_json::to_vec(latch).map_err(|e| e.to_string())?;
    replace_atomic(path, &body, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("writing {}: {e:?}", path.display()))
}

/// One resident pass: reach each overdue row's seat and reroute each stalled review ask, once each (module doc).
pub fn sweep(store: &ChatStore, settings: &Settings, root: &Path, now: f64, seams: &dyn crate::deafwake::Seams) -> Result<Swept, String> {
    let path = latch_path(root);
    let first = load_latch(&path)?;
    let baseline = first.is_none();
    let mut latch = first.unwrap_or_default();
    let (clocks, rows) = read_with_roster(store, settings, None, Some(&latch), now, Some(seams));
    let mut done = Swept::default();
    // A latch row of a row no longer owed (acked, withdrawn, rotated away) is dropped: the latch stays as big as the owed set.
    // A supersede latch (`supersede:<row>:<seat>`) lives as long as its ask, as the review latch does.
    latch.retain(|k, _| clocks.owed_keys.contains(k.strip_prefix("review:").or_else(|| k.strip_prefix("supersede:")).unwrap_or(k)));
    let mark = |latch: &mut Map<String, Value>, key: String, what: &str| -> Result<(), String> {
        latch.insert(key, json!({"at": now, "act": what}));
        save_latch(&path, latch)
    };
    // One reach wake per seat a pass, its oldest unseen row first: a seat behind on many rows is typed once a pass, not
    // once a row, and the next pass carries the next.
    let mut woke: BTreeSet<String> = BTreeSet::new();
    for item in &clocks.reach_overdue {
        let (id, room, from, seat, text) = (
            item["id"].as_str().unwrap_or(""), item["room"].as_str().unwrap_or(""), item["from"].as_str().unwrap_or(""),
            item["seat"].as_str().unwrap_or(""), item["text"].as_str().unwrap_or(""),
        );
        let key = format!("{id}:{}", fold(seat));
        if latch.contains_key(&key) {
            continue;
        }
        if baseline {
            latch.insert(key, json!({"at": now, "act": "baseline"}));
            done.baseline += 1;
            continue;
        }
        if !woke.insert(fold(seat)) {
            continue;
        }
        let age = item["age_s"].as_f64().unwrap_or(0.0) as i64;
        let how = item["mechanism"].as_str().unwrap_or("");
        let line = format!("{REACH} row {id} in #{room} from {from}, {age}s past chat.reach_s and not yet seen: {text} -- stay reachable with {how}");
        let went = match seams.type_wake(seat, &line) {
            TypeAs::Sent(_) => true,
            TypeAs::Held(_) => continue,
            TypeAs::Usage | TypeAs::Refused(_) => {
                let at = seams.lead(seat).map(|l| format!("@{l} ")).unwrap_or_default();
                let note = format!("{at}{REACH} row {id} in #{room} from {from} has not reached {seat} in {age}s (chat.reach_s) and its pane refused the wake; {seat} stays reachable with {how}");
                seams.post(&note, &format!("reach:{id}:{}", fold(seat))).unwrap_or(false)
            }
        };
        if went {
            mark(&mut latch, key, "reached")?;
            done.reached += 1;
        }
    }
    let reroute_s = settings.int("chat.review_reroute_s").max(0);
    let mut active = clocks.active.clone();
    let mut states: Option<BTreeMap<String, String>> = None;
    // The one wall reader (fleetd_seats::wallstate) is asked of each candidate too: a rested, walled or door-owed seat
    // is never picked, nor one whose rest does not read. A lapsed rest the wall door did not date stays eligible, as
    // it does for lanefill. Seats the operator keeps off review reroute (`chat.review_reroute_skip`, a words list of
    // seat names, folded like the roster's): still a seat and still asked, just never picked as the reroute's
    // reviewer.
    let skip_reroute: BTreeSet<String> = settings.words("chat.review_reroute_skip").into_iter().map(|s| fold(s.trim())).filter(|s| !s.is_empty()).collect();
    let held = |name: &str| {
        if skip_reroute.contains(&fold(name)) {
            return true;
        }
        use fleetd_seats::wallstate::{wall_state, Records, WallState};
        !matches!(wall_state(&Records::global(&store.global_dir), name, now), Ok(WallState::Closed | WallState::Due { confirmed: false, .. }))
    };
    let due_reviews: Vec<&Value> = clocks.review_waits.iter().filter(|w| w["overdue"].as_bool() == Some(true)).collect();
    // Each unlatched due ask's authors, read once a pass (the baseline pass reroutes nothing and reads none).
    let authored: Vec<(Vec<String>, Option<String>)> = due_reviews.iter().map(|w| {
        let unlatched = w["id"].as_str().zip(w["reviewer"].as_str())
            .is_some_and(|(wid, ws)| !latch.contains_key(&format!("review:{wid}:{}", fold(ws))));
        if baseline || !unlatched { (Vec::new(), None) } else { authors_of(w, seams) }
    }).collect();
    for (at, wait) in due_reviews.iter().enumerate() {
        let (authors, unknown) = (&authored[at].0, authored[at].1.as_deref());
        let (id, room, from, stalled) = (
            wait["id"].as_str().unwrap_or(""), wait["room"].as_str().unwrap_or(""), wait["from"].as_str().unwrap_or(""),
            wait["reviewer"].as_str().unwrap_or(""),
        );
        let key = format!("review:{id}:{}", fold(stalled));
        if latch.contains_key(&key) {
            continue;
        }
        if baseline {
            latch.insert(key, json!({"at": now, "act": "baseline"}));
            done.baseline += 1;
            continue;
        }
        let (age, place) = (wait["age_s"].as_f64().unwrap_or(0.0) as i64, wait["queue_position"].as_u64().unwrap_or(1));
        // A reviewer posting on the ask in its room is at work: no reroute this pass, nothing latched, so the clock runs
        // again from its last post.
        if reviewer_at_work(store, room, stalled, now - wait["age_s"].as_f64().unwrap_or(0.0), now, reroute_s as f64) {
            continue;
        }
        // The asking seat hears what became of its ask: the poster when it is a seat, else the seat the ask names (a
        // dispatch's poster is the machine sender, which nobody reads).
        let asker = authors.iter().find(|a| roster::seat_row(a, &rows).is_some()).map_or(from, String::as_str);
        // A superseding send this reroute already made (its post then failed) is reused, never made twice.
        let skey = format!("supersede:{id}:{}", fold(stalled));
        let carried = latch.get(&skey).and_then(|v| Some((v["to"].as_str()?.to_owned(), v["row"].as_str()?.to_owned())));
        if let (None, Some(why)) = (&carried, unknown) {
            let body = format!("@{asker} [REVIEW-HELD] review ask {id} in #{room} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s); {why}, so the reroute was held and it stays with {stalled}");
            if seams.post(&body, &format!("review-reroute:{id}:{}", fold(stalled))).is_err() {
                continue;
            }
            mark(&mut latch, key, "held-author-unknown")?;
            done.rerouted += 1;
            continue;
        }
        let states = states.get_or_insert_with(|| {
            let due_pairs: Vec<(&[String], &str, Vec<String>)> = due_reviews
                .iter()
                .zip(&authored)
                .filter_map(|(w, (wa, unknown))| {
                    let (wid, ws) = (w["id"].as_str()?, w["reviewer"].as_str()?);
                    if unknown.is_some() || latch.contains_key(&format!("review:{wid}:{}", fold(ws))) {
                        return None;
                    }
                    Some((wa.as_slice(), ws, author_families(&rows, wa)))
                })
                .collect();
            let names: Vec<String> = rows
                .iter()
                .filter(|(name, val)| {
                    due_pairs.iter().any(|(wa, ws, af)| {
                        roster_candidate_eligible(&rows, name, val, wa, ws, af).is_some()
                    })
                })
                .map(|(name, _)| name.clone())
                .collect();
            if names.is_empty() {
                return BTreeMap::new();
            }
            seams.seat_states(&names).into_iter().map(|(k, v)| (fold(&k), v)).collect()
        });
        let target = match &carried {
            Some((to, _)) => Some(to.clone()),
            None => reviewer(&rows, authors, stalled, &active, states, &held),
        };
        let live = target.as_deref().and_then(|t| {
            states.get(&fold(t)).map(|st| format!("; {t} reads {st}, the live reviewer this pick verified"))
        }).unwrap_or_default();
        // The verdict door follows the reroute only through a superseding dispatch row (fab dispatch send --supersedes):
        // `fab dispatch verdict` takes a read from its row's recipient alone, so an ask with no dispatch row, or one whose
        // superseding send was refused, is advisory and says whose door it stays.
        let door: Result<(String, String), String> = match (&carried, target.as_deref(), dispatch_row(wait["text"].as_str().unwrap_or(""))) {
            (Some((_, new)), _, old) => Ok((old.unwrap_or("?").to_owned(), new.clone())),
            (None, Some(t), Some(old)) => {
                let why = format!("rerouted by {SENDER}: {stalled} did not answer review ask {id} in #{room} within chat.review_reroute_s={reroute_s}s; this row carries row {old} on to {t}");
                match seams.supersede_review(old, stalled, t, &why) {
                    Ok(new) => {
                        latch.insert(skey, json!({"at": now, "to": t, "row": new}));
                        save_latch(&path, &latch)?;
                        Ok((old.to_owned(), new))
                    }
                    Err(e) => Err(format!(" (row {old} was not carried on: {e})")),
                }
            }
            _ => Err(String::new()),
        };
        let body = match (target.as_deref(), door) {
            (Some(t), Ok((old, new))) => format!("@{t} [ASK] {REVIEW_REROUTE} review ask {id} in #{room} from {from} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s, its queue #{place}); it is yours now{live}: dispatch row {new} supersedes row {old}, so record your read with `fab dispatch verdict {new} <tip> --concur|--fix`, commit the cure off the exact tip to review/<lane> and answer with its sha, or post AGREED"),
            (Some(t), Err(why)) => format!("@{t} [ASK] {REVIEW_REROUTE} review ask {id} in #{room} from {from} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s, its queue #{place}){live}; advisory: record your read in chat; the verdict door stays with {stalled}{why}"),
            (None, _) => {
                format!("@{asker} [REVIEW-OVERDUE] review ask {id} in #{room} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s); no live reviewer of another family has a free lane, and none of its authors ({}) reads it, so it stays with {stalled}", authors.join(", "))
            }
        };
        if seams.post(&body, &format!("review-reroute:{id}:{}", fold(stalled))).is_err() {
            continue;
        }
        if let Some(t) = &target {
            *active.entry(fold(t)).or_default() += 1;
        }
        mark(&mut latch, key, target.as_deref().unwrap_or("none-free"))?;
        done.rerouted += 1;
    }
    if baseline || done.baseline > 0 {
        save_latch(&path, &latch)?;
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    struct ScratchDir(PathBuf);
    impl ScratchDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "fleetd-chat-reach-scoped-{tag}-{}-{}",
                std::process::id(),
                crate::cursor::now_ns()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("chat/dm")).unwrap();
            Self(dir)
        }
        fn chat_dir(&self) -> PathBuf {
            self.0.join("chat")
        }
    }
    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn setup_store(tag: &str) -> (ScratchDir, ChatStore, Settings) {
        let scratch = ScratchDir::new(tag);
        let chat_dir = scratch.chat_dir();
        std::fs::write(
            chat_dir.join(".roster.json"),
            json!({
                "alice": {"home_room": "ops", "family": "claude", "free_lanes": 2},
                "bob":   {"home_room": "ops", "family": "codex",  "free_lanes": 1},
                "carol": {"home_room": "ops", "family": "gemini", "free_lanes": 2},
                "dave":  {"home_room": "ops", "family": "claude", "free_lanes": 3},
                "eve":   {"home_room": "ops", "family": "gemini", "free_lanes": 1}
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            scratch.0.join("settings.json"),
            json!({"chat.reach_s": 300, "chat.review_reroute_s": 600}).to_string(),
        )
        .unwrap();
        let store = ChatStore::new(&chat_dir, &scratch.0);
        let settings = Settings::new(&scratch.0);
        (scratch, store, settings)
    }

    fn reference_read_full(store: &ChatStore, settings: &Settings, sender: &str, now: f64) -> Clocks {
        let (rows, _) = roster::roster_checked_shared(store);
        let keys = roster_keys(&rows);
        let names: BTreeSet<String> = keys.keys().cloned().collect();
        let mut faults = Vec::new();
        let owes = owedindex::query_batch(store, &[Query::To { names, only_from_fold: None }], &mut faults)
            .pop()
            .unwrap_or_default();
        compute_clocks(store, settings, &rows, &keys, owes, Some(sender), None, now)
    }

    fn span_reads() -> usize {
        owedindex::ROW_SPAN_READS.with(std::cell::Cell::get)
    }

    #[test]
    fn scoped_reach_read_matches_full_fleet_scan_and_skips_unrelated_peer_rows() {
        let (_scratch, store, settings) = setup_store("parity");
        let now = crate::readop::parse_ts_epoch("2026-12-10T00:20:00Z").unwrap() as f64;

        // 1. DM review ask from dave -> bob without '@' in text (queue #1 on bob)
        std::fs::write(
            store.room_path(&crate::store::dm_room("bob")),
            concat!(
                "{\"id\":\"r-dm-rev\",\"from\":\"dave\",\"dm\":\"bob\",\"ts\":\"2026-12-10T00:01:00Z\",\"text\":\"please review this dm patch\"}\n",
                "{\"id\":\"r-dm-act\",\"from\":\"dave\",\"dm\":\"bob\",\"ts\":\"2026-12-10T00:01:10Z\",\"text\":\"status ping only\"}\n",
            ),
        )
        .unwrap();

        // 2. Main ops room: mixed review asks, non-review asks, reroutes, FYI, kind=review, tagged, redacted, and alice's rows
        let ops_rows = [
            json!({"id":"r-carol-rev","from":"carol","ts":"2026-12-10T00:02:00Z","text":"@bob [REVIEW] check lane/alpha"}),
            json!({"id":"r-eve-kind","from":"eve","ts":"2026-12-10T00:02:30Z","kind":"review","text":"@bob check lane/beta"}),
            json!({"id":"r-dave-tag","from":"dave","ts":"2026-12-10T00:02:45Z","text":"@bob check lane/gamma","tagged":[{"tag":"ask","attrs":{"kind":"review","of":"bob"}}]}),
            json!({"id":"r-dave-redacted","from":"dave","ts":"2026-12-10T00:02:46Z","redacted":true,"text":"@bob check lane/red","tagged":[{"tag":"ask","attrs":{"kind":"review","of":"bob"}}]}),
            json!({"id":"r-reroute","from":SENDER,"ts":"2026-12-10T00:02:50Z","text":"@bob [ASK] [REVIEW-REROUTE] review ask r-carol-rev"}),
            json!({"id":"r-fyi","from":"carol","ts":"2026-12-10T00:02:51Z","text":"@bob [FYI] please review later"}),
            json!({"id":"r-handoff","from":"carol","ts":"2026-12-10T00:02:52Z","text":"@bob [ACT] READY send draft for review before publication"}),
            json!({"id":"r-alice-act","from":"alice","ts":"2026-12-10T00:01:30Z","text":"@carol [ACT] pick up lane/work"}),
            json!({"id":"r-alice-rev","from":"alice","ts":"2026-12-10T00:03:00Z","text":"@bob [ASK] please review lane/mine"}),
        ];
        let mut ops_body = String::new();
        for row in &ops_rows {
            ops_body.push_str(&row.to_string());
            ops_body.push('\n');
        }
        std::fs::write(store.room_path("ops"), ops_body).unwrap();

        // 3. Unrelated peer rooms (12 non-review rows + 1 review ask for eve, whom alice never asked)
        let mut peer_a = String::new();
        for i in 0..8 {
            peer_a.push_str(
                &json!({"id":format!("pa-{i}"),"from":"carol","ts":"2026-12-10T00:00:30Z","text":format!("@dave [ACT] task {i}")}).to_string(),
            );
            peer_a.push('\n');
        }
        std::fs::write(store.room_path("peer-a"), peer_a).unwrap();

        let mut peer_b = String::new();
        for i in 0..4 {
            peer_b.push_str(
                &json!({"id":format!("pb-{i}"),"from":"dave","ts":"2026-12-10T00:00:40Z","text":format!("@carol [ACT] ping {i}")}).to_string(),
            );
            peer_b.push('\n');
        }
        peer_b.push_str(
            &json!({"id":"pb-eve-rev","from":"dave","ts":"2026-12-10T00:00:50Z","text":"@eve [REVIEW] please review lane/other"}).to_string(),
        );
        peer_b.push('\n');
        std::fs::write(store.room_path("peer-b"), peer_b).unwrap();

        let full = reference_read_full(&store, &settings, "alice", now);
        let before = span_reads();
        let scoped = read(&store, &settings, Some("alice"), now);
        let scoped_reads = span_reads() - before;

        assert_eq!(scoped.review_waits, full.review_waits, "scoped review_waits must match full-fleet scan identically");
        assert_eq!(scoped.reach_overdue, full.reach_overdue, "scoped reach_overdue must match full-fleet scan identically");
        assert_eq!(scoped.review_waits.len(), 1);
        assert_eq!(scoped.review_waits[0]["id"], "r-alice-rev");
        assert_eq!(scoped.review_waits[0]["queue_position"], 5, "4 earlier peer review asks for bob precede alice");
        assert_eq!(scoped.reach_overdue.len(), 2);
        // Only alice's 2 rows + the 4 peer review asks targeting bob should be read (6 total vs 24 fleet-wide).
        assert_eq!(scoped_reads, 6, "scoped read must skip all non-review and unrelated-reviewer peer rows");
    }

    #[test]
    fn a_beacons_relay_or_overdue_notice_is_delivered_but_never_clocked_as_a_review_ask() {
        let (_scratch, store, settings) = setup_store("beacons-relay");
        let now = crate::readop::parse_ts_epoch("2026-12-10T00:30:00Z").unwrap() as f64;
        let dm = [
            json!({"id":"r-relay","from":SENDER,"dm":"bob","ts":"2026-12-10T00:01:00Z",
                   "text":"relayed for a resting seat: carol CONCUR on lane/q at abc123, verdict recorded; re-reading it is not needed"}),
            json!({"id":"r-peer","from":"dave","dm":"bob","ts":"2026-12-10T00:01:30Z","text":"please review this dm patch"}),
        ];
        let ops = [json!({"id":"r-overdue","from":SENDER,"ts":"2026-12-10T00:02:00Z",
            "text":"@bob [REVIEW-OVERDUE] review ask r-x in #ops waited 700s on carol (past chat.review_reroute_s=600s); no live reviewer of another family has a free lane"})];
        let body = |rows: &[Value]| rows.iter().map(|r| format!("{r}\n")).collect::<String>();
        std::fs::write(store.room_path(&crate::store::dm_room("bob")), body(&dm)).unwrap();
        std::fs::write(store.room_path("ops"), body(&ops)).unwrap();

        let ids = |v: &[Value]| v.iter().filter_map(|w| w["id"].as_str().map(str::to_owned)).collect::<Vec<_>>();
        let all = read(&store, &settings, None, now);
        assert_eq!(ids(&all.review_waits), vec!["r-peer".to_owned()], "only the peer's ask clocks: {:?}", all.review_waits);
        let overdue = ids(&all.reach_overdue);
        for id in ["r-relay", "r-overdue"] {
            assert!(overdue.iter().any(|o| o == id), "{id} must stay delivered as a reach row: {:?}", all.reach_overdue);
        }
        for caller in [SENDER, "dave"] {
            let full = reference_read_full(&store, &settings, caller, now);
            let scoped = read(&store, &settings, Some(caller), now);
            assert_eq!(scoped.review_waits, full.review_waits, "{caller}: scoped and full reads agree");
        }
        assert!(read(&store, &settings, Some(SENDER), now).review_waits.is_empty(), "a service notice never clocks");
        assert_eq!(ids(&read(&store, &settings, Some("dave"), now).review_waits), vec!["r-peer".to_owned()]);
    }

    /// A dispatch row carries its kind.
    #[test]
    fn a_build_dispatch_row_is_never_clocked_or_rerouted_as_a_review_ask() {
        let (_scratch, store, settings) = setup_store("build-dispatch");
        let now = crate::readop::parse_ts_epoch("2026-12-10T00:30:00Z").unwrap() as f64;
        let rows = [
            json!({"id":"r-build","from":"dispatches","ts":"2026-12-10T00:01:00Z","kind":"build",
                   "text":"[ACT] @bob alice asks a build of lane/x at abc (row r1): make the red test green; I read after and review it"}),
            json!({"id":"r-review","from":"dispatches","ts":"2026-12-10T00:01:30Z","kind":"review",
                   "text":"[ACT] @bob alice asks a review of lane/y at def (row r2): read the tree"}),
        ];
        let body = rows.iter().map(|r| format!("{r}\n")).collect::<String>();
        std::fs::write(store.room_path("meld-0-standing-alice-bob"), body).unwrap();

        let ids = |v: &[Value]| v.iter().filter_map(|w| w["id"].as_str().map(str::to_owned)).collect::<Vec<_>>();
        let all = read(&store, &settings, None, now);
        assert_eq!(ids(&all.review_waits), vec!["r-review".to_owned()], "only the review dispatch clocks: {:?}", all.review_waits);
        assert_eq!(all.review_waits[0]["overdue"], true, "the review dispatch is past chat.review_reroute_s");
        assert!(ids(&all.reach_overdue).iter().any(|o| o == "r-build"), "the build dispatch stays a reach row: {:?}", all.reach_overdue);
        assert_eq!(all.active.get("bob").copied(), Some(1), "a build dispatch takes no place in the reviewer's queue");
        for caller in ["dispatches", "bob"] {
            let full = reference_read_full(&store, &settings, caller, now);
            let scoped = read(&store, &settings, Some(caller), now);
            assert_eq!(scoped.review_waits, full.review_waits, "{caller}: scoped and full reads agree");
        }
    }

    #[test]
    fn scoped_reach_read_without_caller_review_asks_reads_only_caller_rows() {
        let (_scratch, store, settings) = setup_store("no-review");
        let now = crate::readop::parse_ts_epoch("2026-12-10T00:20:00Z").unwrap() as f64;
        std::fs::write(
            store.room_path("ops"),
            json!({"id":"a1","from":"alice","ts":"2026-12-10T00:01:00Z","text":"@carol [ACT] ship slice"}).to_string() + "\n",
        )
        .unwrap();
        for r in 0..5 {
            let mut body = String::new();
            for i in 0..4 {
                body.push_str(
                    &json!({"id":format!("p-{r}-{i}"),"from":"dave","ts":"2026-12-10T00:00:10Z","text":format!("@bob [REVIEW] review lane/{r}-{i}")}).to_string(),
                );
                body.push('\n');
            }
            std::fs::write(store.room_path(&format!("peer-{r}")), body).unwrap();
        }
        let full = reference_read_full(&store, &settings, "alice", now);
        let before = span_reads();
        let scoped = read(&store, &settings, Some("alice"), now);
        let scoped_reads = span_reads() - before;

        assert_eq!(scoped.review_waits, full.review_waits);
        assert_eq!(scoped.reach_overdue, full.reach_overdue);
        assert!(scoped.review_waits.is_empty());
        assert_eq!(scoped.reach_overdue.len(), 1);
        assert_eq!(scoped_reads, 1, "caller with zero review asks must read zero peer rows");
    }

    #[test]
    fn scoped_reach_read_invalidates_on_append_ack_withdraw_truncation_and_symlink() {
        let (scratch, store, settings) = setup_store("invalidate");
        let now = crate::readop::parse_ts_epoch("2026-12-10T00:20:00Z").unwrap() as f64;
        let ops_path = store.room_path("ops");
        let peer_path = store.room_path("peer-rev");
        std::fs::write(
            &ops_path,
            concat!(
                "{\"id\":\"c1\",\"from\":\"carol\",\"ts\":\"2026-12-10T00:02:00Z\",\"text\":\"@bob [REVIEW] carol ask\"}\n",
                "{\"id\":\"a1\",\"from\":\"alice\",\"ts\":\"2026-12-10T00:03:00Z\",\"text\":\"@bob [REVIEW] alice ask\"}\n",
            ),
        )
        .unwrap();
        std::fs::write(&peer_path, "").unwrap();

        let r1 = read(&store, &settings, Some("alice"), now);
        assert_eq!(r1.review_waits.len(), 1);
        assert_eq!(r1.review_waits[0]["queue_position"], 2);

        // 1. Append earlier peer review ask in peer-rev -> queue_position moves 2 -> 3
        let mut f = std::fs::OpenOptions::new().append(true).open(&peer_path).unwrap();
        writeln!(
            f,
            "{}",
            json!({"id":"d1","from":"dave","ts":"2026-12-10T00:01:00Z","text":"@bob [REVIEW] dave earlier ask"})
        )
        .unwrap();
        drop(f);
        let r2 = read(&store, &settings, Some("alice"), now);
        assert_eq!(r2.review_waits[0]["queue_position"], 3);
        assert_eq!(r2.review_waits, reference_read_full(&store, &settings, "alice", now).review_waits);

        // 2. External ack for carol's ask -> queue_position moves 3 -> 2
        let ack_path = store.ack_path("ops");
        std::fs::create_dir_all(ack_path.parent().unwrap()).unwrap();
        std::fs::write(
            &ack_path,
            json!({"row":"c1","seat":"bob","state":"DONE","ts":"2026-12-10T00:04:00Z"}).to_string() + "\n",
        )
        .unwrap();
        let r3 = read(&store, &settings, Some("alice"), now);
        assert_eq!(r3.review_waits[0]["queue_position"], 2);
        assert_eq!(r3.review_waits, reference_read_full(&store, &settings, "alice", now).review_waits);

        // 3. Truncate peer-rev -> queue_position moves 2 -> 1
        std::fs::write(&peer_path, "").unwrap();
        let r4 = read(&store, &settings, Some("alice"), now);
        assert_eq!(r4.review_waits[0]["queue_position"], 1);
        assert_eq!(r4.review_waits, reference_read_full(&store, &settings, "alice", now).review_waits);

        // 4. Withdraw alice's own ask -> empty review_waits and 0 span reads on follow-up
        let mut af = std::fs::OpenOptions::new().append(true).open(&ack_path).unwrap();
        writeln!(
            af,
            "{}",
            json!({"row":"a1","seat":"alice","state":"withdrawn","ts":"2026-12-10T00:05:00Z"})
        )
        .unwrap();
        drop(af);
        let before = span_reads();
        let r5 = read(&store, &settings, Some("alice"), now);
        assert!(r5.review_waits.is_empty());
        assert_eq!(span_reads() - before, 0, "withdrawn caller ask must read zero spans");

        // 5. Symlink replacement -> fail-closed (both active room evicted and newly symlinked room never followed)
        let active_path = store.room_path("active-sym");
        let active_row = json!({"id":"sym-live","from":"alice","ts":"2026-12-10T00:01:00Z","text":"@bob [REVIEW] live ask"}).to_string() + "\n";
        std::fs::write(&active_path, &active_row).unwrap();
        let r_before_sym = read(&store, &settings, Some("alice"), now);
        assert_eq!(r_before_sym.review_waits.len(), 1);
        let outside = scratch.0.join("outside.jsonl");
        std::fs::write(&outside, &active_row).unwrap();
        std::fs::remove_file(&active_path).unwrap();
        std::os::unix::fs::symlink(&outside, &active_path).unwrap();
        std::fs::remove_file(&peer_path).unwrap();
        std::os::unix::fs::symlink(&outside, &peer_path).unwrap();
        let r6 = read(&store, &settings, Some("alice"), now);
        assert!(r6.review_waits.is_empty(), "symlinked rooms must fail closed and never yield asks");
    }

    fn reference_sweep_full(store: &ChatStore, settings: &Settings, latch: &Map<String, Value>, now: f64) -> Clocks {
        let (rows, _) = roster::roster_checked_shared(store);
        let keys = roster_keys(&rows);
        let names: BTreeSet<String> = keys.keys().cloned().collect();
        let mut faults = Vec::new();
        let owes = owedindex::query_batch(store, &[Query::To { names, only_from_fold: None }], &mut faults)
            .pop()
            .unwrap_or_default();
        compute_clocks(store, settings, &rows, &keys, owes, None, Some(latch), now)
    }

    #[test]
    fn sweep_skips_ancient_and_latched_row_span_reads_with_full_parity() {
        let (_scratch, store, _) = setup_store("sweep-bound");
        let now = crate::readop::parse_ts_epoch("2026-12-10T12:00:00Z").unwrap() as f64;
        // chat.reach_max_age_s defaults to 14400 (4h); set explicitly to 3600s for clarity.
        std::fs::write(
            _scratch.0.join("settings.json"),
            json!({"chat.reach_s": 300, "chat.review_reroute_s": 600, "chat.reach_max_age_s": 3600}).to_string(),
        )
        .unwrap();
        let settings = Settings::new(&_scratch.0);

        let mut ops = String::new();
        let mut latch = Map::new();
        let pad = "x".repeat(512);
        // 1. 200 ancient rows (> 3600s old), mix of plain asks and review asks (must contribute to owed_keys & active, 0 span reads)
        for i in 0..200 {
            let ts = format!("2026-12-10T08:{:02}:{:02}Z", i / 60, i % 60);
            let body = if i % 4 == 0 {
                format!("@bob [REVIEW] ancient review {i} {pad}")
            } else {
                format!("@carol [ACT] ancient ask {i} {pad}")
            };
            ops.push_str(&json!({"id": format!("anc-{i:04}"), "from": "alice", "ts": ts, "text": body}).to_string());
            ops.push('\n');
        }
        // 2. 50 recent already-latched rows (15 min old, overdue for both reach and review, all latched)
        for i in 0..50 {
            let id = format!("lat-{i:04}");
            let ts = format!("2026-12-10T11:45:{:02}Z", i % 60);
            let is_rev = i % 2 == 0;
            let body = if is_rev {
                format!("@bob [REVIEW] latched review {i} {pad}")
            } else {
                format!("@dave [ACT] latched reach {i} {pad}")
            };
            ops.push_str(&json!({"id": &id, "from": "alice", "ts": ts, "text": body}).to_string());
            ops.push('\n');
            if is_rev {
                latch.insert(format!("{id}:bob"), json!({"at": now - 60.0, "act": "reached"}));
                latch.insert(format!("review:{id}:bob"), json!({"at": now - 60.0, "act": "rerouted"}));
            } else {
                latch.insert(format!("{id}:dave"), json!({"at": now - 60.0, "act": "reached"}));
            }
        }
        // 3. 10 fresh rows (60s old, below both reach_s=300 and reroute_s=600)
        for i in 0..10 {
            let ts = format!("2026-12-10T11:59:{:02}Z", i % 60);
            ops.push_str(&json!({"id": format!("new-{i:04}"), "from": "carol", "ts": ts, "text": format!("@eve [ACT] fresh {i} {pad}")}).to_string());
            ops.push('\n');
        }
        // 4. 2 actionable unlatched overdue rows (15 min old): 1 reach ask + 1 review ask
        ops.push_str(&json!({"id": "due-reach-1", "from": "carol", "ts": "2026-12-10T11:46:00Z", "text": "@eve [ACT] actionable reach"}).to_string());
        ops.push('\n');
        ops.push_str(&json!({"id": "due-rev-1", "from": "alice", "ts": "2026-12-10T11:46:10Z", "text": "@bob [REVIEW] actionable review"}).to_string());
        ops.push('\n');
        std::fs::write(store.room_path("ops"), &ops).unwrap();

        // Warm the index once, then append 1 benign row (simulating live traffic that invalidates CacheKey::Line(stamp, ..)).
        owedindex::warm_index(&store);
        let mut f = std::fs::OpenOptions::new().append(true).open(store.room_path("ops")).unwrap();
        writeln!(f, "{}", json!({"id": "tail-1", "from": "dave", "ts": "2026-12-10T11:59:55Z", "text": "benign chatter"})).unwrap();
        drop(f);

        let before_spans = span_reads();
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let (got, _) = read_with_roster(&store, &settings, None, Some(&latch), now, None);
        let r1 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let used_spans = span_reads() - before_spans;
        let used_rchar = r1.saturating_sub(r0);

        let want = reference_sweep_full(&store, &settings, &latch, now);
        assert_eq!(got.owed_keys, want.owed_keys, "owed_keys parity");
        assert_eq!(got.active, want.active, "active reviewer counts parity");
        assert_eq!(got.review_waits, want.review_waits, "review_waits parity");
        assert_eq!(got.reach_overdue, want.reach_overdue, "reach_overdue parity");
        assert_eq!(got.review_waits.len(), 1);
        assert_eq!(got.review_waits[0]["id"], "due-rev-1");
        // 50 ancient reviews + 25 latched reviews precede due-rev-1 for bob -> queue_position == 76.
        assert_eq!(got.review_waits[0]["queue_position"], 76);
        assert_eq!(got.reach_overdue.len(), 2);

        eprintln!("MEASURE reach_sweep: spans={used_spans} rchar={used_rchar} B");
        assert!(
            used_spans <= 4,
            "reach sweep read {used_spans} row spans (expected <= 4 actionable rows, not 262 historical/latched rows)"
        );
        assert!(
            used_rchar < 32 * 1024,
            "reach sweep read {used_rchar} B rchar (expected < 32 KiB after warm index + 1 append)"
        );
    }
}
