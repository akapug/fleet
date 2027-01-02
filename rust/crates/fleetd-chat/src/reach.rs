//! READ. `chat.pending` answers, for the asks its caller sent, each review ask's wait (`review-waiting` or
//! `review-overdue`, its age, its clock and its place in the reviewer's queue) and each addressed row past `chat.reach_s`
//! that never reached its seat.
//!
//! ACT. The resident's beacon pass runs [`sweep`]: an addressed row that has not reached its seat (no wake or delivery
//! cursor of the seat's stands past it: it never rang and was never read) within `chat.reach_s` is typed whole into the
//! seat's pane through the `fleet seat type` door (one row a seat a pass, the oldest first), and when the door refuses, its lead is told how the seat stays
//! reachable on its harness; a review ask past `chat.review_reroute_s` is rerouted once to a reviewer of another family
//! than its author's with a free lane, or its author is told none is free. Every family is the seats register's
//! (`Families`); an ask none of whose authors' families reads is held and its asker's lead told, never handed to a free seat. A rerouted ask that names its dispatch row ("(row
//! <id>)", `fab dispatch send`) carries that row on to the new reviewer through the front's dispatch door
//! (`Seams::supersede_review`, a superseding send), so the new reviewer holds the verdict door `fab dispatch verdict`
//! keeps for a row's recipient; an ask with no row, or a refused send, is rerouted as advisory and names whose door it
//! stays. The clock is not the review's state: an ask whose chain, or whose lane and tip, already holds a verdict, or
//! whose exact tip holds a read in chat from its reader or another family, or its reader's ack with the tip's sha (`chat_verdict`), is
//! latched and left (`chat.review_reroute_verdict_ends`), as is one whose row was cancelled, closed or carried on already; one whose row does not read is kept, its asker told why once; one whose reader holds an earlier delivered ask of the same tip
//! waits (`chat.review_reroute_busy_s`), and the new reader comes from the ask's own project
//! (project-scoped): a seat working in the repository its dispatch row names, or one that lends
//! lanes to every project (`custody.any_project_seats`), never a seat of another project, and none when that repository
//! does not read, and only one that reads Working or Listening; a routine ask passes over a seat whose family the capacity
//! board rations (SIP), by name, and a READ FIRST does not; a project's lead is never picked; with none free the asker's lead is told (`chat.review_reroute_none_to_lead`). Each act is latched by row and seat in
//! `<state root>/.state/reach.json` only once it went through, so a refused act is tried again on the next pass and an
//! act that went through is never repeated, across passes and restarts. The first pass a front ever runs (no latch file)
//! takes what is already overdue as its baseline and acts on none of it: a new front never floods the fleet with its
//! backlog. `0` turns either clock off.
//!
//! A REFUSED WAKE is told and kept: the lead's one note carries the door's reason, latched under `refused:<row>:<seat>`,
//! and the row stays due, so each pass asks the door again and it goes in once the reason is gone (the draft sent, the
//! probe over, the turn ended). The door refuses before it types, so nothing is ever typed twice or into a draft.

use crate::address;
use crate::deafwake::SENDER;
use crate::names::{canonical, recipient_matches, one_line};
use crate::owedindex::{self, Query};
use crate::pending::{epoch, recipients, seat_keys, Fault, Owe, ASK_CLOSE};
use crate::render::truthy;
use crate::roster;
use crate::settings::Settings;
use crate::store::{slug, ChatStore};
use fleetd_infra::fs::{create_private_dirs, replace_atomic, ReplaceOptions};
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
    /// Named asks their seat has seen, not answered in time, and is free to take now (the sweep alone fills it).
    unanswered: Vec<Value>,
    /// Every `id:seat` key still owed this pass, so the latch keeps only those.
    owed_keys: BTreeSet<String>,
    /// Each reviewer's open review asks (canonical name -> count), the queue a reroute target is picked by.
    active: BTreeMap<String, usize>,
}

/// The tag the sweep's wake line and lead note carry; a row of [`SENDER`] tagged with it is the sweep's own and never chased.
const REACH: &str = "[reach]";
/// How the head of a line about a row its seat has not seen ends, before the row's words.
const UNSEEN: &str = "not yet seen";

/// The id of the row a line of the sweep, marked with its sender, says is [`UNSEEN`]; None for any other line.
pub(crate) fn unseen_row_of(line: &str) -> Option<&str> {
    let (id, said) = line.strip_prefix("[from ")?.split_once("] ")?.1.strip_prefix(REACH)?.strip_prefix(" row ")?.split_once(" in #")?;
    said.split_once(": ")?.0.ends_with(UNSEEN).then_some(id)
}
const REACH_LINE_CAP: usize = 600;
const REACH_HEAD_CHARS: usize = 250;
/// A row of the owner stays whole up to 4,000 characters (the brief's keep); past that it is cut as any other row.
const OWNER_REACH_LINE_CAP: usize = 4000;
/// The latch row that dates the answer clock's first pass.
const ANSWER_SINCE: &str = "answer-clock";
/// The latch prefix a refused wake's reason is kept under.
const REFUSED: &str = "refused:";
/// The latch prefix that says a review ask's asker has heard its dispatch row does not read.
const UNREAD: &str = "unread:";
/// The latch prefix (by seat) of the page its lead was told keeps fleet's lines waiting, kept while that page stands.
const PAGE: &str = "page:";
/// The latch prefix (by seat) of what waits for a seat on another computer, written anew by each pass ([`unfetched`]).
const FAR: &str = "far:";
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

/// A service sender: a machine subsystem or a name in `chat.wait.service_senders`.
fn is_service_sender(from: &str) -> bool {
    const SERVICE_SENDERS: &[&str] = &["ask-close", "main-watch", "reaper", "voice-front"];
    crate::store::is_machine(from) || SERVICE_SENDERS.iter().any(|s| s.eq_ignore_ascii_case(from))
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
    if from.is_some_and(|f| f.eq_ignore_ascii_case("auto-land")) {
        return false;
    }
    if kind.is_some_and(|k| k.eq_ignore_ascii_case("build")) {
        return false;
    }
    if kind.is_some_and(|k| k.eq_ignore_ascii_case("review")) || tagged_review {
        return true;
    }
    let is_service = from.is_some_and(is_service_sender);
    if text.declared_fyi || !text.has_needle {
        return false;
    }
    if text.review_tag {
        return true;
    }
    if is_service {
        return text.ask_shaped;
    }
    text.ask_shaped || paged_ask || dm
}

fn is_review_ask(row: &Map<String, Value>) -> bool {
    if truthy(row.get("ack")) || truthy(row.get("react")) || truthy(row.get("ambient")) {
        return false;
    }
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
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
    let text = fleetd_infra::chat_lead::heard(row).unwrap_or_default();
    if from.eq_ignore_ascii_case(SENDER) && text.contains(REACH) {
        return false;
    }
    if closed_meld_outcome(text) {
        return false;
    }
    if crate::pending::says_no_reply(row) {
        return false;
    }
    !(address::declared_fyi(text) && !crate::needs_act::owner_message(row, settings))
}

/// Whether the row is the outcome a meld closed on: an outcome block, ended by the meld's own [DONE].
pub(crate) fn closed_meld_outcome(text: &str) -> bool {
    text.trim_end().ends_with("[DONE]") && crate::meld::block::reported_outcome(text).is_some()
}

fn reach_body(text: &str, id: &str, owner: bool) -> String {
    let joined = one_line(text);
    let cap = if owner { OWNER_REACH_LINE_CAP } else { REACH_LINE_CAP };
    if joined.chars().count() <= cap {
        return joined;
    }
    let suffix = format!("... the rest: {}", crate::render::whole_command(id));
    let room = cap.saturating_sub(suffix.chars().count());
    let head: String = joined.chars().take(REACH_HEAD_CHARS.min(room)).collect();
    format!("{head}{suffix}")
}

/// Whether the row's sender is the owner (its name among `chat.owner_names`). The reach line carries a row of the owner
/// whole up to [`OWNER_REACH_LINE_CAP`] characters; any other row is cut at [`REACH_LINE_CAP`].
fn from_is_owner(from: &str, owners: &[String]) -> bool {
    owners.iter().any(|o| o.eq_ignore_ascii_case(from))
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
fn reached_meta(
    store: &ChatStore,
    room: &str,
    dev: u64,
    ino: u64,
    end: u64,
    seat: &str,
    caches: &mut ReachedCaches<'_>,
) -> bool {
    let seen = *caches
        .seen
        .entry((room.to_owned(), seat.to_owned()))
        .or_insert_with(|| crate::wait::seen_through(store, room, seat));
    match seen {
        Some((sdev, sino, off)) => (sdev, sino) != (dev, ino) || off >= end,
        None => {
            use std::os::unix::fs::MetadataExt;
            let meta = *caches
                .rooms
                .entry(room.to_owned())
                .or_insert_with(|| std::fs::metadata(store.room_path(room)).ok().map(|st| (st.dev(), st.ino())));
            meta != Some((dev, ino))
        }
    }
}

fn reached_row(
    store: &ChatStore,
    loc: (&str, u64, u64, u64),
    row: &Map<String, Value>,
    seat: &str,
    caches: &mut ReachedCaches<'_>,
) -> bool {
    let at_or_past = reached_meta(store, loc.0, loc.1, loc.2, loc.3, seat, caches);
    // A cursor at EOF is where a tool-boundary hook of a BACKGROUND run leaves it: a seat between turns reads the row with
    // no turn to take it. Only an owed [ACT] is retyped then (never a plain note, a review ask, a [reach] note or a HOLD).
    at_or_past && !owed_act_no_turn(store, row, seat, caches)
}

fn reached_cached(store: &ChatStore, owe: &Owe, seat: &str, caches: &mut ReachedCaches<'_>) -> bool {
    reached_row(store, (&owe.room, owe.dev, owe.ino, owe.end), &owe.row, seat, caches)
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
fn owed_act_no_turn_at(store: &ChatStore, ts: i64, seat: &str, caches: &mut ReachedCaches<'_>) -> bool {
    let Some((_, opened, ended)) = turn_edges(store, seat, caches) else { return false };
    // A turn was running at the row's arrival (its start after the last end), so its hook would have handed it over.
    if opened.is_some_and(|o| ended.is_none_or(|e| o > e)) {
        return false;
    }
    ended.is_some_and(|e| e < ts as f64) && opened.is_none_or(|o| ended.is_some_and(|e| o <= e))
}

fn owed_act_no_turn(store: &ChatStore, row: &Map<String, Value>, seat: &str, caches: &mut ReachedCaches<'_>) -> bool {
    if !crate::address::declared_act(fleetd_infra::chat_lead::heard(row).unwrap_or_default()) {
        return false;
    }
    epoch(row.get("ts")).is_some_and(|ts| owed_act_no_turn_at(store, ts, seat, caches))
}

/// The seat's hook turn edges, read once a pass. None when its session or counters do not read, or date no edge at all:
/// that is UNKNOWN, never "no turn ever".
fn turn_edges(store: &ChatStore, seat: &str, caches: &mut ReachedCaches<'_>) -> Option<(Option<f64>, Option<f64>, Option<f64>)> {
    let (seams, now) = (caches.seams?, caches.now);
    *caches.turns.entry(fold(seat)).or_insert_with(|| {
        seams.seat_turn(seat, store, now).filter(|(call, opened, ended)| [call, opened, ended].iter().any(|e| e.is_some()))
    })
}

/// Whether the seat can take a line now: its last turn ended, no newer one opened, and no call came after that end within
/// [`crate::doorbell::BUSY_HOOK_S`] (a helper of it at work, `look::edges_running`). False when its record does not read.
fn free_now(store: &ChatStore, _settings: &Settings, seat: &str, caches: &mut ReachedCaches<'_>) -> bool {
    turn_edges(store, seat, caches).is_some_and(|edges| {
        edges.2.is_some_and(|ended| edges.1.is_none_or(|opened| opened <= ended))
            && !crate::look::edges_running(edges, caches.now, crate::doorbell::BUSY_HOOK_S)
    })
}

/// THE family read of the review reroute, for an author and for each candidate alike: the seat's register record through `fleetd_seats::seatwords::registered_family` (the word the dispatch door's bench, `fleet seat list` and the land read pairs read), from the seats register the front binds (`Seams::seat_records`).
struct Families<'a> {
    /// The register's records by canonical seat name; None where the seam binds no register.
    records: Option<&'a BTreeMap<String, Map<String, Value>>>,
    /// Free lanes by canonical seat name (`Seams::seat_lanes`); None where the seam binds no lane reading.
    lanes: Option<&'a BTreeMap<String, i64>>,
    rows: &'a Map<String, Value>,
}

impl Families<'_> {
    /// Whether `seat` leads its project: a front door hands reviews out and reads none carried to it.
    fn leads(&self, global: &Path, seat: &str) -> bool {
        self.records.and_then(|r| r.get(&fold(seat))).is_some_and(|r| fleetd_seats::duty::leads(global, seat, r))
    }

    fn of(&self, seat: &str) -> Option<String> {
        let row = match self.records {
            Some(records) => records.get(&fold(seat)),
            None => roster::seat_row(seat, self.rows),
        }?;
        fleetd_seats::seatwords::reading_family(seat, row).map(str::to_owned)
    }

    /// The seat's free lanes: the lane reading's where one is bound, else its roster row's; 1 where neither says.
    fn free_lanes(&self, seat: &str, row: &Map<String, Value>) -> i64 {
        match self.lanes {
            Some(lanes) => lanes.get(&fold(seat)).copied(),
            None => row.get("free_lanes").and_then(Value::as_i64),
        }.unwrap_or(1)
    }

    /// The families of a review's authors that read.
    fn of_authors(&self, authors: &[String]) -> Vec<String> {
        authors.iter().filter_map(|a| self.of(a)).collect()
    }
}

fn fold(name: &str) -> String {
    canonical(name).unwrap_or_else(|| name.to_ascii_lowercase())
}

/// How a seat on its harness stays reachable (the owner's one rule, each harness's own mechanism), from its roster row: a
/// hookless seat by the typed wake into its pane (it arms no wait), else its own beacon (`beaconcensus::own_arm`, its
/// shipped arm recipe): the one-shot a background task re-arms on every wake; nothing where fleet's own hook waits for
/// the seat, which then has nothing to start. It keyed on harness words no roster row carries ("claude", "claudecode")
/// and taught any seat it missed a Monitor.
fn mechanism_with(settings: &Settings, row: Option<&Map<String, Value>>, seat: &str) -> String {
    let record = row.cloned().unwrap_or_default();
    if hookless_row(Some(&record)) {
        return "the fleet-side typed wake into its pane (it arms no `fleet chat wait`)".to_owned();
    }
    let arm = crate::beaconcensus::own_arm(settings, &record, seat);
    if arm.by_hook {
        String::new()
    } else {
        format!("a background wait re-armed on every wake: `{}`", arm.command)
    }
}

/// The `fleet seat state` words of a seat an ask can reach.
const AWAKE: [&str; 2] = [fleetd_seats::state::WORKING, fleetd_seats::state::LISTENING];

/// Whether `states` (canonical seat name -> its `fleet seat state` word) reads `name` as anything but awake. A seat the
/// census does not name at all (a front that binds none, a test seam) stays eligible.
fn asleep_candidate(states: &BTreeMap<String, String>, name: &str) -> bool {
    states.get(&fold(name)).is_some_and(|st| !AWAKE.iter().any(|w| w.eq_ignore_ascii_case(st.trim())))
}

/// Seconds a pane-woken seat gets to open a turn after a wake line is typed before lead notice (prior default `beacons.pane_answer_s`).
pub const PANE_ANSWER_S: f64 = 1800.0;
/// Seconds an [ACT]/[ASK] may stand seen-unanswered before one redelivery line is typed into the seat's pane (prior default `beacons.a2a_redeliver_s`).
pub const A2A_REDELIVER_S: i64 = 300;

/// Whether `seat` is stopped on purpose: its `fleet seat state` word is one of the five rests, or a wall rest holds it
/// (open, or due with its confirmation). A rest whose date is past and was never ended holds nobody, so it hides no
/// seat. An unknown state counts as not resting: a seat that is Crashed, Gone or Not listening is tried and told as
/// before. `states` is the pass's cache (canonical seat name -> its state word): each seat's state is read once a
/// pass at most, and only for a seat the caller is still acting on.
fn seat_resting(store: &ChatStore, seat: &str, now: f64, seams: &dyn crate::deafwake::Seams, states: &mut BTreeMap<String, String>) -> bool {
    use fleetd_seats::{state, walldoor::{wall_state, Records, WallState}};
    let word = states.entry(fold(seat)).or_insert_with(|| seams.seat_states(&[seat.to_owned()]).into_iter().find(|(name, _)| fold(name) == fold(seat)).map(|(_, word)| word).unwrap_or_default());
    [state::PAUSED, state::PARKED, state::RETIRED, state::ARCHIVED, state::ASLEEP].contains(&word.as_str())
        || matches!(wall_state(&Records::global(&store.global_dir), seat, now), Ok(WallState::Open { .. } | WallState::Due { confirmed: true, .. }))
}

/// THE TYPED LINE THAT OPENED NO TURN. A Claude Code pane takes a line whatever stands in it as far as the host
/// says, and a ring moves its cursor, so a seat at a page nobody recorded read reached and covered, and only the
/// asker heard, an hour later. An [ACT] the sweep typed, still owed, with no turn opened [`PANE_ANSWER_S`] after
/// it, is told to the seat's lead once. A hookless seat is the beacon census's (`beaconcensus::pane_reach`, the
/// same bar). A seat held or resting on purpose is not told of, and its time starts again when the hold ends; a
/// turn clock that does not read proves nothing.
fn no_turn_notes(store: &ChatStore, _settings: &Settings, latch: &mut Map<String, Value>, now: f64, seams: &dyn crate::deafwake::Seams) -> usize {
    let bar = PANE_ANSWER_S;
    let (mut told, mut states) = (0, BTreeMap::new());
    for (key, held) in latch.iter_mut() {
        let Some(at) = held["at"].as_f64().filter(|at| now - at >= bar) else { continue };
        let watch = held["watch"].clone();
        let (Some(id), Some(room), Some(from), Some(seat)) = (watch["id"].as_str(), watch["room"].as_str(), watch["from"].as_str(), watch["seat"].as_str()) else { continue };
        let Some((_, opened, ended)) = seams.seat_turn(seat, store, now) else { continue };
        if opened.is_some_and(|o| o >= at - crate::beaconcensus::PANE_SKEW_S || ended.is_none_or(|e| o > e)) {
            continue;
        }
        if seat_resting(store, seat, now, seams, &mut states) {
            held["at"] = json!(now);
            continue;
        }
        let lead = seams.lead(seat).map(|l| format!("@{l} ")).unwrap_or_default();
        let note = format!("{lead}{REACH} row {id} in #{room} from {from} was typed into {seat}'s pane {} min ago and no turn has opened since (beacons.pane_answer_s): look at the pane itself (`fleet seat where {seat}`), a page may stand there. This is said once", ((now - at) / 60.0) as i64);
        if seams.post(&note, &format!("reach-no-turn:{key}")).unwrap_or(false) {
            told += 1;
            if let Some(row) = held.as_object_mut() { row.remove("watch"); }
        }
    }
    told
}

/// Whether only its pane wakes the seat of roster row `row`.
fn hookless_row(row: Option<&Map<String, Value>>) -> bool {
    row.is_some_and(|r| r.get("harness").and_then(Value::as_str).is_some_and(|h| fleetd_seats::recipe::fleet_wakes(h, Some(r))))
}

/// Whether `reviewer` is at work on a review ask in `room`: a row of its own there after the ask (at `asked`) and inside the last `window_s`.
#[allow(clippy::too_many_arguments)]
fn reviewer_at_work(store: &ChatStore, room: &str, tip: &str, reviewer: &str, asked: f64, now: f64, window_s: f64, authors: &[String], asker: &str) -> bool {
    crate::reachsaid::of(store, room, tip, |said| said.last.iter().any(|(from, ts)| {
        *ts as f64 > asked && *ts as f64 > now - window_s && recipient_matches(from, reviewer)
    }) || said.named.iter().any(|said| {
        said.at.is_some_and(|at| at as f64 > asked)
            && said.from != SENDER
            && !authors.iter().any(|a| recipient_matches(&said.from, a))
            && answers(asker, tip, &said.text)
    })).unwrap_or(false)
}

/// Whether a row's text answers a review ask of `tip`: a sentence of it (split at `.` `;` and newline, so a row of other
/// talk does not answer by carrying the words) that names the tip ([`names_tip`]) and the seat that asked (`asker`, empty
/// for none). A sentence with no asker named answers nothing.
fn answers(asker: &str, tip: &str, text: &str) -> bool {
    text.split(['.', ';', '\n']).any(|sentence| {
        names_tip(sentence, tip) && !asker.is_empty() && sentence.split_whitespace().any(|w| recipient_matches(w, asker))
    })
}

/// The tip a review ask is read against: the one it names after `at`, else its first loose one.
fn wait_tip(text: &str) -> Option<String> {
    ask_tip(text).or_else(|| loose_tip(text))
}

/// The tip a review ask names ("... at <sha> ..."): the first hex word of at least 7 after an `at`, as a dispatch ask
/// ("[ACT] @READER ASKER asks a review of LANE at TIP (row ID)") names it.
fn ask_tip(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    words.windows(2).find_map(|w| {
        let tip = w[1].trim_matches(|c: char| !c.is_ascii_hexdigit());
        (w[0] == "at" && tip.len() >= 7 && tip.bytes().all(|b| b.is_ascii_hexdigit())).then(|| tip.to_ascii_lowercase())
    })
}

fn loose_tip(text: &str) -> Option<String> {
    let row = dispatch_row(text);
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .find(|w| w.len() >= 8 && Some(*w) != row && w.bytes().all(|b| b.is_ascii_hexdigit())
            && w.bytes().any(|b| b.is_ascii_digit()) && w.bytes().any(|b| b.is_ascii_alphabetic()))
        .map(str::to_ascii_lowercase)
}

/// Whether `text` names `tip`: a hex word of at least 7 that is a prefix of it, or it of that word.
pub(crate) fn names_tip(text: &str, tip: &str) -> bool {
    text.split(|c: char| !c.is_ascii_hexdigit()).any(|w| {
        let w = w.to_ascii_lowercase();
        w.len() >= 7 && (tip.starts_with(&w) || w.starts_with(tip))
    })
}

/// The verdict words a chat row gives a tip in (`MELD AGREE`, `AGREED on SHA`, `CONCUR`, `REFUTE`), upper case only.
const CHAT_VERDICTS: [&str; 5] = ["AGREED", "AGREE", "CONCUR", "REFUTE", "REFUTED"];

/// The words a reader answers its own ask in besides those, read from nobody else.
const READER_VERDICTS: [&str; 3] = ["READ-OK", "APPROVED", "FIX"];

/// Whether `stalled` answered its ask after `asked`: a sentence of its own with a verdict word and the tip, not one that is still pending, or its `done` ack with the tip's sha, in the ask's room or its asker's (`rooms`).
fn reader_answered(store: &ChatStore, rooms: &[String], stalled: &str, tip: &str, asked: f64) -> bool {
    let answers = |text: &str| text.split(['.', ';', '\n']).any(|s| {
        names_tip(s, tip) && !contains_ascii_ci(s, "pending")
            && s.split(|c: char| !c.is_ascii_alphabetic() && c != '-').any(|w| CHAT_VERDICTS.contains(&w) || READER_VERDICTS.contains(&w))
    });
    rooms.iter().any(|room| {
        crate::reachsaid::of(store, room, tip, |said| said.named.iter().any(|r| {
            r.at.is_some_and(|at| at as f64 >= asked.floor()) && recipient_matches(&r.from, stalled) && answers(&r.text)
        })).unwrap_or(false) || crate::pending::has_done_sha_since(store, room, stalled, asked, tip)
    })
}

/// Whether a review ask's exact tip already holds a read in chat: a row with a verdict word ([`CHAT_VERDICTS`]) and the tip (any hex word of at least 7 that is a prefix of it, or it of that word), from its named reader or from a seat of a family none of its authors is of, in the ask's room or the roster `home_room` of an author or its reader.
fn chat_verdict(store: &ChatStore, rows: &Map<String, Value>, families: &Families<'_>, wait: &Value, authors: &[String], stalled: &str, asked: f64) -> bool {
    let text = wait["text"].as_str().unwrap_or("");
    let exact = ask_tip(text);
    let Some(tip) = wait_tip(text) else { return false };
    let author_families = families.of_authors(authors);
    let mut rooms: Vec<String> = wait["room"].as_str().into_iter().map(str::to_owned).collect();
    for seat in authors.iter().map(String::as_str).chain([stalled]) {
        let Some(row) = roster::seat_row(seat, rows) else { continue };
        if let Some(room) = row.get("home_room").and_then(Value::as_str).filter(|r| !r.is_empty() && !rooms.iter().any(|x| x == r)) {
            rooms.push(room.to_owned());
        }
    }
    if reader_answered(store, &rooms, stalled, &tip, asked) {
        return true;
    }
    let verdict = |text: &str| text.split(|c: char| !c.is_ascii_alphabetic()).any(|w| CHAT_VERDICTS.contains(&w));
    let reader = |from: &str| {
        // The named reader answers its own ask even when its cure is a commit of the lane, which makes it an author too.
        from != SENDER && (recipient_matches(from, stalled) || !authors.iter().any(|a| recipient_matches(from, a))
            && families.of(from).is_some_and(|f| !author_families.is_empty() && !author_families.contains(&f)))
    };
    exact.is_some() && rooms.iter().any(|room| {
        crate::reachsaid::of(store, room, &tip, |said| said.named.iter().any(|r| verdict(&r.text) && reader(&r.from))).unwrap_or(false)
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
/// author or the stalled reader, and only a seat whose family reads and is none of the authors' families. With no
/// author's family read there is no other family to tell apart, so no seat is eligible (the sweep holds such an ask).
fn roster_candidate_eligible(
    families: &Families<'_>,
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
    let free = families.free_lanes(name, obj);
    let same_family = author_families.is_empty() || families.of(name).is_none_or(|cf| author_families.contains(&cf));
    if down || free <= 0 || same_family {
        return None;
    }
    Some(free)
}

/// A reviewer who is none of `authors`, of another family than theirs, not `stalled`, awake and with a free lane, never
/// a seat its `fleet seat state` reads other than awake ([`AWAKE`]) nor one `held` (the one wall reader's rest, wall door or
/// hold, a project's lead, a seat of another project, a rationed family on a routine read): the fewest open reviews first, then the most free lanes, then the name. None when no such reader is free: the ask then stays where it is, never with its author.
fn reviewer(rows: &Map<String, Value>, families: &Families<'_>, authors: &[String], stalled: &str, active: &BTreeMap<String, usize>, states: &BTreeMap<String, String>, held: &dyn Fn(&str) -> bool) -> Option<String> {
    let author_families = families.of_authors(authors);
    let mut best: Option<(usize, i64, String)> = None;
    for (name, val) in rows {
        let Some(free) = roster_candidate_eligible(families, name, val, authors, stalled, &author_families) else {
            continue;
        };
        if asleep_candidate(states, name) || held(name) {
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

/// The rows addressed to `seat`, on another computer, past `chat.reach_s` that it has not fetched, as the last [`sweep`]
/// under `root` counted them: how many, and the oldest one's time. The line that says it is silent names them. A read of
/// the latch, never of the rooms: a board asks on every paint.
pub fn unfetched(root: &Path, seat: &str) -> Option<(u64, i64)> {
    let row = load_latch(&latch_path(root)).ok().flatten()?.remove(&format!("{FAR}{}", fold(seat)))?;
    Some((row["rows"].as_u64()?, row["since"].as_f64()? as i64))
}

/// Unlike room mentions, a DM can still display the old address. Keep the original
/// recipient for owed-index membership, but chase and latch the current seat.
fn reach_recipients(row: &Map<String, Value>, keys: &BTreeMap<String, String>) -> Vec<(String, String)> {
    let mut seats = recipients(row, keys, false);
    if row.contains_key("dm") {
        for (cf, shown) in &mut seats {
            if let Some(current) = keys.get(cf).filter(|seat| fold(seat) != *cf) {
                shown.clone_from(current);
            }
        }
    }
    seats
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
    let max_age_s = store.reach_max_age_s.max(0);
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
        for (cf, shown) in reach_recipients(&owe.row, keys) {
            if recipient_matches(&cf, from) || !owe.to.contains(&cf) {
                continue;
            }
            // Always record owed_keys before latch short-circuiting so `latch.retain` prunes resolved asks accurately.
            if track_owed_keys {
                out.owed_keys.insert(format!("{}:{}", owe.rid, fold(&shown)));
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
            let names: Vec<String> = roster::aliases_for(store, &cf).into_iter().collect();
            if mine && !ancient && reach_s > 0 && age_s >= reach_limit(settings, &owe.room, &owe.row, &shown, &names, reach_s, review) {
                let reach_latched = latched.is_some_and(|l| l.contains_key(&format!("{}:{}", owe.rid, fold(&shown))));
                if !reach_latched {
                    let eligible = *reach.get_or_insert_with(|| reach_eligible(settings, &owe.row));
                    if eligible && !reached_cached(store, owe, &shown, &mut caches) {
                        let hold = latched.is_some() && {
                            crate::deliverable::hold_row(settings, &owe.row, &owe.room, &names)
                                || (crate::look::restarting(store, &shown)
                                    && !crate::look::passes_restart(store, settings, &shown, &owe.row, now))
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

/// The seconds a bundling watch (`fleet chat wait --bundle SECONDS`) holds a row that asks nothing before giving it out
/// (look.rs `Bundle::every`, armed `--bundle 600` on every seat's lead and expert wait, fleetd-seats wake.rs:361).
const BUNDLE_HOLD_S: f64 = 600.0;

fn reach_limit(settings: &Settings, room: &str, row: &Map<String, Value>, seat: &str, names: &[String], reach_s: i64, review: bool) -> f64 {
    if review {
        return reach_s as f64;
    }
    let heard = fleetd_infra::chat_lead::heard(row);
    let Some(text) = heard else { return reach_s as f64 };
    let lead = crate::address::lead_tokens(&text);
    if !crate::look::is_chore(row) && (crate::address::has_tag(&lead, "ACT") || crate::address::has_tag(&lead, "ASK") || crate::look::never_bundled(settings, seat, room, row, names)) {
        return reach_s as f64;
    }
    let hold = if crate::look::only_tells(settings, row, names) { crate::doorbell::TELLS_S } else { BUNDLE_HOLD_S };
    (reach_s as f64 + hold).max(reach_s as f64)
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
    let max_age_s = store.reach_max_age_s.max(0);
    let answer_s = A2A_REDELIVER_S;
    let owners = crate::needs_act::owner_names(settings);
    let known_answer_since = latch.get(ANSWER_SINCE).and_then(|v| v["at"].as_f64());
    let mut out = Clocks {
        review_waits: Vec::new(),
        reach_overdue: Vec::new(),
        unanswered: Vec::new(),
        owed_keys: swept.owed_keys,
        active: swept.active,
    };
    let mut caches = ReachedCaches::new(Some(seams), now);
    let mut files = owedindex::OpenFiles::default();
    for owe in &swept.owes {
        let Some(ts) = owe.ts_epoch else { continue };
        let age_s = (now - ts as f64).max(0.0);
        if max_age_s > 0 && age_s > max_age_s as f64 {
            continue;
        }
        // Pre-filter in RAM before touching disk: skip already-reached, FYI-only, ASK_CLOSE, and
        // closed-meld rows that cannot emit a review_wait, reach_overdue, or unanswered reminder.
        if !owe.has_custom_dm_display {
            let can_review = owe.is_review_ask
                && reroute_s > 0
                && age_s >= reroute_s as f64
                && owe.to.iter().any(|cf| {
                    let Some(shown) = keys.get(cf) else { return false };
                    !recipient_matches(cf, &owe.frm)
                        && !latch.contains_key(&format!("review:{}:{}", owe.rid, fold(shown)))
                });
            let maybe_reach_eligible = !owe.frm.trim().is_empty()
                && !owe.frm.eq_ignore_ascii_case(ASK_CLOSE)
                && !owe.closed_meld_outcome
                && !owe.room_meld_closed
                && !(owe.declared_fyi_only && !owners.iter().any(|o| o.eq_ignore_ascii_case(&owe.frm)));
            let can_reach_or_unanswered = reach_s > 0
                && age_s >= reach_s as f64
                && maybe_reach_eligible
                && owe.to.iter().any(|cf| {
                    let Some(shown) = keys.get(cf) else { return false };
                    if recipient_matches(cf, &owe.frm) || latch.contains_key(&format!("{}:{}", owe.rid, fold(shown))) {
                        return false;
                    }
                    if !reached_meta(store, &owe.room, owe.dev, owe.ino, owe.end, shown, &mut caches) {
                        return true;
                    }
                    if owe.explicit_ask && owed_act_no_turn_at(store, ts, shown, &mut caches) {
                        return true;
                    }
                    answer_s > 0
                        && age_s >= answer_s as f64
                        && !owe.is_review_ask
                        && known_answer_since.is_none_or(|a| (ts as f64) >= a.floor())
                        && free_now(store, settings, shown, &mut caches)
                });
            if !can_review && !can_reach_or_unanswered {
                continue;
            }
        }
        let Ok(row) = owedindex::load_meta_row(store, &mut files, owe) else { continue };
        let from = row.get("from").and_then(Value::as_str).unwrap_or("");
        let Some(ts) = epoch(row.get("ts")) else { continue };
        let age_s = (now - ts as f64).max(0.0);
        if max_age_s > 0 && age_s > max_age_s as f64 {
            continue;
        }
        let review = is_review_ask(&row);
        let mut reach: Option<bool> = None;
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        let mut room: Option<String> = None;
        for (cf, shown) in reach_recipients(&row, keys) {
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
            let names: Vec<String> = roster::aliases_for(store, &cf).into_iter().collect();
            if reach_s > 0 && age_s >= reach_limit(settings, &owe.room, &row, &shown, &names, reach_s, review) && !owe.room_meld_closed && !latch.contains_key(&format!("{}:{}", owe.rid, fold(&shown))) {
                let eligible = *reach.get_or_insert_with(|| reach_eligible(settings, &row));
                if !eligible {
                    continue;
                }
                if crate::look::restarting(store, &shown) && !crate::look::passes_restart(store, settings, &shown, &row, now) {
                    continue;
                }
                if reached_row(store, (&owe.room, owe.dev, owe.ino, owe.end), &row, &shown, &mut caches) {
                    if answer_s > 0 && age_s >= answer_s as f64 && !review
                        && !crate::pending::says_no_reply(&row)
                        && crate::pending::is_named_ask(&row, &names)
                        && free_now(store, settings, &shown, &mut caches)
                    {
                        out.unanswered.push(json!({
                            "id": owe.rid, "room": slug(&owe.room), "from": from, "seat": shown, "ts": ts, "age_s": age_s, "text": text,
                        }));
                    }
                } else {
                    if !crate::deliverable::hold_row(settings, &row, &owe.room, &names) {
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

fn compute_clocks_for_sender(
    store: &ChatStore,
    settings: &Settings,
    rows: &Map<String, Value>,
    keys: &BTreeMap<String, String>,
    mut data: owedindex::ReachSenderData,
    sender: &str,
    now: f64,
) -> Clocks {
    data.owes.sort_by(|a, b| a.ts_epoch.unwrap_or(0).cmp(&b.ts_epoch.unwrap_or(0)).then_with(|| a.rid.cmp(&b.rid)));
    let (reroute_s, reach_s) = (settings.int("chat.review_reroute_s").max(0), settings.int("chat.reach_s").max(0));
    let owners = crate::needs_act::owner_names(settings);
    let sender_is_owner = owners.iter().any(|o| o.eq_ignore_ascii_case(sender));
    let mut out = Clocks {
        review_waits: Vec::new(),
        reach_overdue: Vec::new(),
        unanswered: Vec::new(),
        owed_keys: BTreeSet::new(),
        active: data.active,
    };
    let mut caches = ReachedCaches::new(None, now);
    let mut files = owedindex::OpenFiles::default();
    for owe in &data.owes {
        let Some(ts) = owe.ts_epoch else { continue };
        let age_s = (now - ts as f64).max(0.0);
        let past_reach = reach_s > 0 && age_s >= reach_s as f64;
        // Skip non-review rows that can produce neither review_waits nor reach_overdue before reading disk.
        if !owe.is_review_ask {
            if !past_reach
                || owe.closed_meld_outcome
                || owe.room_meld_closed
                || owe.frm.eq_ignore_ascii_case(ASK_CLOSE)
                || (owe.declared_fyi_only && !sender_is_owner)
            {
                continue;
            }
            let any_unreached = owe.to.iter().any(|cf| {
                let Some(shown) = keys.get(cf) else { return false };
                !recipient_matches(cf, &owe.frm)
                    && !reached_meta(store, &owe.room, owe.dev, owe.ino, owe.end, shown, &mut caches)
            });
            if !any_unreached {
                continue;
            }
        }
        let Ok(row) = owedindex::load_meta_row(store, &mut files, owe) else { continue };
        let from = row.get("from").and_then(Value::as_str).unwrap_or("");
        if !recipient_matches(from, sender) {
            continue;
        }
        let review = is_review_ask(&row);
        let mut reach: Option<bool> = None;
        let text = row.get("text").and_then(Value::as_str).unwrap_or("");
        let mut room: Option<String> = None;
        for (cf, shown) in recipients(&row, keys, false) {
            if recipient_matches(&cf, from) || !owe.to.contains(&cf) {
                continue;
            }
            if review {
                let place = data.review_positions.get(&(owe.rid.clone(), cf.clone())).copied().unwrap_or(1);
                let overdue = reroute_s > 0 && age_s >= reroute_s as f64;
                let room_slug = room.get_or_insert_with(|| slug(&owe.room));
                out.review_waits.push(json!({
                    "id": owe.rid, "room": room_slug.as_str(), "from": from, "reviewer": shown,
                    "state": if overdue { "review-overdue" } else { "review-waiting" }, "overdue": overdue,
                    "age_s": age_s, "reroute_after_s": reroute_s,
                    "remaining_s": if reroute_s > 0 { (reroute_s as f64 - age_s).max(0.0) } else { 0.0 },
                    "queue_position": place, "text": text,
                }));
            }
            if past_reach && !owe.room_meld_closed {
                let eligible = *reach.get_or_insert_with(|| reach_eligible(settings, &row));
                if eligible && !reached_meta(store, &owe.room, owe.dev, owe.ino, owe.end, &shown, &mut caches) {
                    let room_slug = room.get_or_insert_with(|| slug(&owe.room));
                    out.reach_overdue.push(json!({
                        "id": owe.rid, "room": room_slug.as_str(), "from": from, "seat": shown, "age_s": age_s, "threshold_s": reach_s,
                        "mechanism": mechanism_with(settings, roster::seat_row(&shown, rows), &shown), "text": text,
                    }));
                }
            }
        }
    }
    out
}

/// The sweep alone writes the latch.
fn carry_reach_proof(latch: &mut Map<String, Value>, keys: &BTreeMap<String, String>) {
    let moves: Vec<_> = latch.iter().filter_map(|(key, held)| {
        if key.starts_with(PAGE) || key.starts_with(FAR) || held["act"] == "baseline" {
            return None;
        }
        // Keep the entire prefix: reach, review, supersede, refused and unread are independent.
        let (row, old) = key.rsplit_once(':')?;
        let seat = keys.get(old)?;
        let current = fold(seat);
        (current != old).then(|| (key.clone(), format!("{row}:{current}"), seat))
    }).collect();
    for (old, current, seat) in moves {
        let Some(mut held) = latch.remove(&old) else { continue };
        if let Some(watch) = held.get_mut("watch").and_then(Value::as_object_mut) {
            watch.insert("seat".into(), json!(seat));
        }
        latch.entry(current).or_insert(held);
    }
}

fn read_with_roster(
    store: &ChatStore,
    settings: &Settings,
    sender: Option<&str>,
    latched: Option<&mut Map<String, Value>>,
    now: f64,
    seams: Option<&dyn crate::deafwake::Seams>,
) -> (Clocks, std::sync::Arc<Map<String, Value>>) {
    let (rows, _) = roster::roster_checked_shared(store);
    let keys = seat_keys(store, &rows);
    let latched = latched.map(|latch| {
        carry_reach_proof(latch, &keys);
        &*latch
    });
    let mut faults: Vec<Fault> = Vec::new();
    if sender.is_none() {
        if let Some(latch) = latched {
            let reroute_s = settings.int("chat.review_reroute_s").max(0);
            let reach_s = settings.int("chat.reach_s").max(0);
            let max_age_s = store.reach_max_age_s.max(0);
            let swept = owedindex::query_reach_sweep(
                store, &keys, latch, now, reach_s, reroute_s, max_age_s, &mut faults,
            );
            let out = compute_clocks_swept(store, settings, &rows, &keys, swept, latch, now, seams.unwrap_or(&NoSeams));
            return (out, rows);
        }
    }
    let names: BTreeSet<String> = keys.keys().cloned().collect();
    if let (Some(s), None) = (sender, latched) {
        let Some(sender_canon) = canonical(s) else { return (Clocks::default(), rows) };
        let data = owedindex::query_reach_for_sender(store, &sender_canon, &names, &mut faults);
        let out = compute_clocks_for_sender(store, settings, &rows, &keys, data, s, now);
        return (out, rows);
    }
    let owes = owedindex::query_batch(store, &[Query::To { names, only_from_fold: None }], &mut faults)
        .pop()
        .unwrap_or_default();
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

/// Whether a review ask's own words open with READ FIRST: a dispatch ask's after its "(row ID): ", any other's from its start.
fn ask_reads_first(text: &str) -> bool {
    let body = text.split_once(" asks a ").and_then(|(_, rest)| rest.split_once("): ")).map_or(text, |(_, body)| body);
    crate::meld::review::read_first(body)
}

fn load_latch(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    match fleetd_infra::filecache::read_bounded(path, 4 << 20) {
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

/// Keep a review ask whose dispatch row does not read: unknown is never closed, and never a reason to ask another seat.
/// Its asker hears why once; the ask stays with its reader and each pass reads the row again.
fn keep_unread(latch: &mut Map<String, Value>, path: &Path, seams: &dyn crate::deafwake::Seams, wait: &Value, asker: &str, now: f64, why: &str) -> Result<(), String> {
    let (id, room, stalled) = (wait["id"].as_str().unwrap_or(""), wait["room"].as_str().unwrap_or(""), wait["reviewer"].as_str().unwrap_or(""));
    let key = format!("{UNREAD}{id}:{}", fold(stalled));
    if latch.contains_key(&key) {
        return Ok(());
    }
    let body = format!("@{asker} [REVIEW-HELD] review ask {id} in #{room} is past its clock on {stalled}, but its dispatch row does not read ({why}): nobody else was asked, it stays with {stalled}, and the row is read again each pass");
    if seams.post(&body, &format!("review-unread:{id}:{}", fold(stalled))).is_ok() {
        latch.insert(key, json!({"at": now, "act": "told"}));
        save_latch(path, latch)?;
    }
    Ok(())
}

/// One resident pass: reach each overdue row's seat and reroute each stalled review ask, once each (module doc).
pub fn sweep(store: &ChatStore, settings: &Settings, root: &Path, now: f64, seams: &dyn crate::deafwake::Seams,
             parked: &dyn Fn(&str) -> bool) -> Result<Swept, String> {
    let path = latch_path(root);
    let first = load_latch(&path)?;
    let baseline = first.is_none();
    let mut latch = first.unwrap_or_default();
    let (clocks, rows) = read_with_roster(store, settings, None, Some(&mut latch), now, Some(seams));
    let mut done = Swept::default();
    // A latch row of a row no longer owed (acked, withdrawn, rotated away) is dropped: the latch stays as big as the owed set.
    // A supersede latch (`supersede:<row>:<seat>`) lives as long as its ask, as the review latch does.
    latch.retain(|k, _| k == ANSWER_SINCE || k.starts_with(PAGE) || clocks.owed_keys.contains(["review:", "supersede:", REFUSED, UNREAD].iter().find_map(|p| k.strip_prefix(p)).unwrap_or(k)));
    // The answer clock's start: dated on its first pass, dropped while it is off.
    let answer_since = if A2A_REDELIVER_S > 0 {
        let known = latch.get(ANSWER_SINCE).and_then(|v| v["at"].as_f64());
        if known.is_none() {
            latch.insert(ANSWER_SINCE.into(), json!({"at": now, "act": "began"}));
            save_latch(&path, &latch)?;
        }
        known.unwrap_or(now)
    } else {
        if latch.remove(ANSWER_SINCE).is_some() {
            save_latch(&path, &latch)?;
        }
        f64::INFINITY
    };
    // A seat on another computer has no pane here and fetches its rows itself: it is never typed to or paged, its
    // silence is told (seatdots.rs), and what waits for it is counted anew each pass for that line ([`unfetched`]).
    let mut far: BTreeMap<String, bool> = BTreeMap::new();
    let mut is_far = |seat: &str| *far.entry(fold(seat)).or_insert_with(|| fleetd_seats::told::machine(fleetd_infra::fs::effective_settings_root(store.settings_root()), seat).is_some());
    for item in &clocks.reach_overdue {
        let (seat, at) = (item["seat"].as_str().unwrap_or(""), now - item["age_s"].as_f64().unwrap_or(0.0));
        if !is_far(seat) {
            continue;
        }
        let row = latch.entry(format!("{FAR}{}", fold(seat))).or_insert_with(|| json!({"rows": 0, "since": at}));
        *row = json!({"rows": row["rows"].as_u64().unwrap_or(0) + 1, "since": row["since"].as_f64().map_or(at, |since| since.min(at))});
    }
    let mark = |latch: &mut Map<String, Value>, key: String, what: &str| -> Result<(), String> {
        latch.insert(key, json!({"at": now, "act": what}));
        save_latch(&path, latch)
    };
    // One reach wake per seat a pass, its oldest unseen row first: a seat behind on many rows is typed once a pass, not
    // once a row, and the next pass carries the next.
    let mut woke: BTreeSet<String> = BTreeSet::new();
    let owners = crate::needs_act::owner_names(settings);
    // Each seat's state is read once a pass at most, and only for a seat with an overdue row not yet latched.
    let mut resting_states: BTreeMap<String, String> = BTreeMap::new();
    for item in &clocks.reach_overdue {
        let (id, room, from, seat, text) = (
            item["id"].as_str().unwrap_or(""), item["room"].as_str().unwrap_or(""), item["from"].as_str().unwrap_or(""),
            item["seat"].as_str().unwrap_or(""), item["text"].as_str().unwrap_or(""),
        );
        let key = format!("{id}:{}", fold(seat));
        if latch.contains_key(&key) || is_far(seat) {
            continue;
        }
        if seat_resting(store, seat, now, seams, &mut resting_states) {
            if from_is_owner(from, &owners) {
                // The owner's row to a stopped seat is told to the lead once, in the words that stand today without
                // "It is tried again each pass until it goes in": the keyed post writes nothing when its row stands.
                let age = item["age_s"].as_f64().unwrap_or(0.0) as i64;
                let how = item["mechanism"].as_str().unwrap_or("");
                let at = seams.lead(seat).map(|l| format!("@{l} ")).unwrap_or_default();
                let note = format!("{at}{REACH} row {id} in #{room} from {from} has not reached {seat} in {age}s (chat.reach_s): {seat} is stopped on purpose and no wake is typed at it{}", if how.is_empty() { String::new() } else { format!("; {seat} stays reachable with {how}") });
                let told = seams.post(&note, &format!("reach:{id}:{}", fold(seat))).unwrap_or(false);
                done.reached += usize::from(told);
            }
            continue;
        }
        if baseline {
            latch.insert(key, json!({"at": now, "act": "baseline"}));
            done.baseline += 1;
            continue;
        }
        let held_s = crate::doorbell::PAIR_FYI_WAKE_WINDOW_S;
        if item["age_s"].as_f64().is_some_and(|age| age < held_s) && parked(seat) && !owners.iter().any(|o| o.eq_ignore_ascii_case(from))
            && crate::doorbell::load(store, seat).is_ok_and(|st| st.unrung.iter().any(|e| truthy(e.get("fyi")) && e.get("id").and_then(Value::as_str) == Some(id)))
        {
            continue;
        }
        if !woke.insert(fold(seat)) {
            continue;
        }
        let age = item["age_s"].as_f64().unwrap_or(0.0) as i64;
        let how = item["mechanism"].as_str().unwrap_or("");
        let line = format!("{REACH} row {id} in #{room} from {from}, {age}s past chat.reach_s and {UNSEEN}: {}{}", reach_body(text, id, from_is_owner(from, &owners)),
            if how.is_empty() { String::new() } else { format!(" -- stay reachable with {how}") });
        let why = match crate::delivery::typing_row(store, seat, id, || seams.type_wake(seat, &line)) {
            TypeAs::Sent(_) => {
                latch.remove(&format!("{REFUSED}{key}"));
                // An [ACT] typed in is watched for the turn it should open ([`no_turn_notes`]): its latch row names the row.
                let watch = address::declared_act(text) && !hookless_row(roster::seat_row(seat, &rows));
                latch.insert(key, if watch { json!({"at": now, "act": "reached", "watch": {"id": id, "room": room, "from": from, "seat": seat}}) } else { json!({"at": now, "act": "reached"}) });
                save_latch(&path, &latch)?;
                done.reached += 1;
                continue;
            }
            // Held is waited for, and ends a no-box spell: the next one is timed from its own start.
            TypeAs::Held(_) => {
                if let Some(row) = latch.get_mut(&format!("{REFUSED}{key}")).and_then(Value::as_object_mut) {
                    if row.remove("no_box_since").is_some_and(|since| !since.is_null()) {
                        save_latch(&path, &latch)?;
                    }
                }
                continue;
            }
            TypeAs::Usage => "the line was empty".to_owned(),
            TypeAs::Refused(why) => why,
        };
        // The lead hears of it once, with the reason; the row stays due, so the next pass asks the door again. A box
        // nothing proves may be a pane between two draws: it is told only once it has stood chat.reach_no_box_s.
        let rkey = format!("{REFUSED}{key}");
        let mut told = latch.get(&rkey).is_some_and(|v| v["told"].as_bool() == Some(true));
        let since = why.contains(fleetd_seats::host::BOX_UNKNOWN).then(|| latch.get(&rkey).and_then(|v| v["no_box_since"].as_f64()).unwrap_or(now));
        const REACH_NO_BOX_S: f64 = 600.0;
        if !told && since.is_none_or(|since| now - since >= REACH_NO_BOX_S) {
            let at = seams.lead(seat).map(|l| format!("@{l} ")).unwrap_or_default();
            let note = format!("{at}{REACH} row {id} in #{room} from {from} has not reached {seat} in {age}s (chat.reach_s) and its wake was refused: {why}. It is tried again each pass until it goes in; {seat} stays reachable with {how}");
            told = seams.post(&note, &format!("reach:{id}:{}", fold(seat))).unwrap_or(false);
            done.reached += usize::from(told);
        }
        latch.insert(rkey, json!({"at": now, "act": "refused", "why": why, "told": told, "no_box_since": since}));
        save_latch(&path, &latch)?;
    }
    done.reached += no_turn_notes(store, settings, &mut latch, now, seams);
    save_latch(&path, &latch)?;
    // Seen, named, unanswered, and its seat is free: said once more. A refusal pages nobody and is tried again.
    for item in &clocks.unanswered {
        let (id, room, from, seat, text) = (
            item["id"].as_str().unwrap_or(""), item["room"].as_str().unwrap_or(""), item["from"].as_str().unwrap_or(""),
            item["seat"].as_str().unwrap_or(""), item["text"].as_str().unwrap_or(""),
        );
        // The second say is a reminder of a row the seat already has, so its `inject.seat_keeps` word can drop it; the
        // first typed line above is the row's delivery and is never dropped.
        // `foreign`: the key is the hooks' (fleet's catalog), not duty 9's.
        if fleetd_infra::seatkeeps::of_value(settings.foreign(fleetd_infra::seatkeeps::KEY).as_ref(), Some(seat)).is_some_and(|kept| !kept.contains("reach")) {
            continue;
        }
        if baseline || item["ts"].as_f64().is_none_or(|ts| ts < answer_since.floor())
            || is_far(seat) || seat_resting(store, seat, now, seams, &mut resting_states)
            || !woke.insert(fold(seat)) {
            continue;
        }
        let key = format!("{id}:{}", fold(seat));
        let age = item["age_s"].as_f64().unwrap_or(0.0) as i64;
        let line = format!("{REACH} row {id} in #{room} from {from}, {age}s old, seen and not answered: {} -- answer it (a reply, or `fleet chat ack {id} done --reply ROWID|--sha SHA|--task ID`, `blocked --note WHY` if not done); this is said once", reach_body(text, id, from_is_owner(from, &owners)));
        match crate::delivery::typing_row(store, seat, id, || seams.type_wake(seat, &line)) {
            TypeAs::Sent(_) => {
                latch.remove(&format!("{REFUSED}{key}"));
                mark(&mut latch, key, "reminded")?;
                done.reached += 1;
            }
            TypeAs::Held(_) | TypeAs::Usage => {}
            TypeAs::Refused(why) => {
                latch.insert(format!("{REFUSED}{key}"), json!({"at": now, "act": "refused", "why": why, "told": false}));
                save_latch(&path, &latch)?;
            }
        }
    }
    // A page fleet does not know keeps its lines waiting, never lost: the lead hears of each once, with the screen, after chat.reach_s.
    let pages = seams.standing_pages(now, settings.number("chat.reach_s"));
    latch.retain(|k, v| k.strip_prefix(PAGE).is_none_or(|held| pages.iter().any(|(seat, since, _)| fold(seat) == held && v["since"].as_f64() == Some(*since))));
    for (seat, since, said) in &pages {
        let key = format!("{PAGE}{}", fold(seat));
        if latch.contains_key(&key) { continue; }
        let lead = seams.lead(seat).map(|l| format!("@{l} ")).unwrap_or_default();
        let note = format!("{lead}{REACH} {seat}: for {} min {said}", ((now - since) / 60.0) as i64);
        if seams.post(&note, &format!("reach-page:{}:{}", fold(seat), *since as i64)).unwrap_or(false) {
            latch.insert(key, json!({"at": now, "act": "told", "since": since}));
            done.reached += 1;
        }
    }
    save_latch(&path, &latch)?;
    let reroute_s = settings.int("chat.review_reroute_s").max(0);
    const REVIEW_REROUTE_VERDICT_ENDS: bool = true;
    const REVIEW_REROUTE_BUSY_S: f64 = 3_600.0;
    let verdict_ends = REVIEW_REROUTE_VERDICT_ENDS;
    let busy_s = REVIEW_REROUTE_BUSY_S;
    const REVIEW_REROUTE_NONE_TO_LEAD: bool = true;
    const REVIEW_REROUTE_CROSS_PROJECT: bool = false;
    let cross_project = REVIEW_REROUTE_CROSS_PROJECT;
    let none_to_lead = REVIEW_REROUTE_NONE_TO_LEAD;
    // The seats that lend lanes to every project: the pull's own fleet-wide list (fleetd-tasks custody.any_project_seats),
    // read here as the custody door reads it, so one list says which seats serve any project.
    let lenders: BTreeSet<String> = settings.lookup("custody.any_project_seats").and_then(|v| v.as_array().cloned()).unwrap_or_default()
        .iter().filter_map(Value::as_str).map(|s| fold(s.trim())).filter(|s| !s.is_empty()).collect();
    // Each seat's repository (canonical seat -> git common directory), read once a pass and only when a reroute picks.
    let mut repos: Option<Option<BTreeMap<String, String>>> = None;
    let mut active = clocks.active.clone();
    // Each candidate's state word, and the capacity mode that rations its family, read together once a pass.
    let mut states: Option<(BTreeMap<String, String>, crate::deafwake::Rations)> = None;
    // The one wall reader (fleetd_seats::wallstate) is asked of each candidate too: a rested, walled or door-owed seat
    // is never picked, nor one whose rest does not read. A lapsed rest the wall door did not date stays eligible, as
    // it does for lanefill. A seat whose role takes no reviews (`seats.role_traits` `reviews:off`) is still a seat and
    // still asked, just never picked as the reroute's reviewer.
    let traits: std::cell::OnceCell<Vec<String>> = std::cell::OnceCell::new();
    let held = |name: &str| {
        let rows = traits.get_or_init(|| settings.role_traits());
        if !crate::meld::review::takes_reviews(rows, name, seams.recorded_role(name).as_deref()) {
            return true;
        }
        use fleetd_seats::walldoor::{wall_state, Records, WallState};
        !matches!(wall_state(&Records::global(&store.global_dir), name, now), Ok(WallState::Closed | WallState::Due { confirmed: false, .. }))
    };
    // The held asks of this pass, told after it: (who is paged, mentions, ask id, reader, room, latch key, its own line, latch word).
    type Hold = (String, String, String, String, String, String, String, &'static str);
    let mut holds: Vec<Hold> = Vec::new();
    let due_reviews: Vec<&Value> = clocks.review_waits.iter().filter(|w| w["overdue"].as_bool() == Some(true)).collect();
    // The register's records, read once a pass and only when an unlatched ask is due: every family the reroute reads.
    let mut records: Option<Option<BTreeMap<String, Map<String, Value>>>> = None;
    // Each seat's free lanes, read with them.
    let mut lanes: Option<Option<BTreeMap<String, i64>>> = None;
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
        // The asking seat hears what became of its ask: the poster when it is a seat, else the seat the ask names (a
        // dispatch's poster is the machine sender, which nobody reads).
        let asker = authors.iter().find(|a| roster::seat_row(a, &rows).is_some()).map_or(from, String::as_str);
        // A reviewer posting on the ask in its room is at work: no reroute this pass, nothing latched, so the clock runs
        // again from its last post.
        let tip = wait_tip(wait["text"].as_str().unwrap_or("")).unwrap_or_default();
        if reviewer_at_work(store, room, &tip, stalled, now - wait["age_s"].as_f64().unwrap_or(0.0), now, reroute_s as f64, authors, asker) {
            continue;
        }
        // A review already read needs no new reader: a verdict on any row of the ask's chain, or on any review row of its
        // lane and tip, ends its clock for good (latched, nothing posted). A reader of the ask (its own, or one its chain
        // carried it from) that holds an earlier delivered ask of the same tip, younger than chat.review_reroute_busy_s, is at work on it: no reroute this pass, nothing latched.
        // The same read names the repository under review, which scopes the pick below.
        let row = dispatch_row(wait["text"].as_str().unwrap_or(""));
        // A carry of this ask's own whose post failed is finished below, whatever its old row reads now.
        let carrying = latch.contains_key(&format!("supersede:{id}:{}", fold(stalled)));
        let standing = match row.map(|row| seams.review_standing(row, busy_s, now)).transpose() {
            Ok(standing) => standing,
            Err(_) if carrying => None,
            Err(why) => {
                keep_unread(&mut latch, &path, seams, wait, asker, now, &why)?;
                continue;
            }
        };
        if let Some(standing) = &standing {
            if standing.settled.is_some() && !carrying {
                mark(&mut latch, key, "settled")?;
                continue;
            }
            if verdict_ends && standing.verdict.is_some() {
                mark(&mut latch, key, "verdicted")?;
                continue;
            }
            if busy_s > 0.0 && standing.busy.is_some() {
                continue;
            }
        }
        let records = records.get_or_insert_with(|| seams.seat_records().map(|m| m.into_iter().map(|(k, v)| (fold(&k), v)).collect()));
        let lanes = lanes.get_or_insert_with(|| seams.seat_lanes().map(|m| m.into_iter().map(|(k, v)| (fold(&k), v)).collect()));
        let families = Families { records: records.as_ref(), lanes: lanes.as_ref(), rows: &rows };
        // A read posted in chat rather than recorded on the dispatch book ends the clock as a recorded verdict does.
        if verdict_ends && chat_verdict(store, &rows, &families, wait, authors, stalled, now - age as f64) {
            mark(&mut latch, key, "verdicted-in-chat")?;
            continue;
        }
        // A superseding send this reroute already made (its post then failed) is reused, never made twice.
        let skey = format!("supersede:{id}:{}", fold(stalled));
        let carried = latch.get(&skey).and_then(|v| Some((v["to"].as_str()?.to_owned(), v["row"].as_str()?.to_owned())));
        if let (None, Some(why)) = (&carried, unknown) {
            let body = format!("@{asker} [REVIEW-HELD] review ask {id} in #{room} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s); {why}, so the reroute was held and it stays with {stalled}");
            holds.push((asker.into(), format!("@{asker}"), id.into(), stalled.into(), room.into(), key, body, "held-author-unknown"));
            continue;
        }
        if carried.is_none() && families.of_authors(authors).is_empty() {
            let lead = seams.lead(asker).filter(|l| !recipient_matches(l, asker));
            let (to, then) = match &lead {
                Some(l) => (format!("@{l} @{asker}"), format!("; {l}, {asker}'s lead, finds it a reader of another family, and it stays with {stalled}")),
                None => (format!("@{asker}"), format!(", and it stays with {stalled}")),
            };
            let body = format!("{to} [REVIEW-HELD] review ask {id} in #{room} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s); the family of none of its authors ({}) reads in the seats register, so no reader of another family can be told apart and the reroute was held{then}", authors.join(", "));
            holds.push((lead.unwrap_or_else(|| asker.into()), to, id.into(), stalled.into(), room.into(), key, body, "held-family-unknown"));
            continue;
        }
        let (states, rations) = &*states.get_or_insert_with(|| {
            let due_pairs: Vec<(&[String], &str, Vec<String>)> = due_reviews
                .iter()
                .zip(&authored)
                .filter_map(|(w, (wa, unknown))| {
                    let (wid, ws) = (w["id"].as_str()?, w["reviewer"].as_str()?);
                    if unknown.is_some() || latch.contains_key(&format!("review:{wid}:{}", fold(ws))) {
                        return None;
                    }
                    Some((wa.as_slice(), ws, families.of_authors(wa))).filter(|(_, _, af)| !af.is_empty())
                })
                .collect();
            let names: Vec<String> = rows
                .iter()
                .filter(|(name, val)| {
                    due_pairs.iter().any(|(wa, ws, af)| {
                        roster_candidate_eligible(&families, name, val, wa, ws, af).is_some()
                    })
                })
                .map(|(name, _)| name.clone())
                .collect();
            if names.is_empty() {
                return Default::default();
            }
            (seams.seat_states(&names).into_iter().map(|(k, v)| (fold(&k), v)).collect(), seams.seat_rations(&names))
        });
        let scope: Option<Option<String>> = (!cross_project).then(|| standing.as_ref().and_then(|s| s.repo.clone()));
        if matches!(scope, Some(Some(_))) && repos.is_none() {
            repos = Some(seams.seat_repos().map(|m| m.into_iter().map(|(k, v)| (fold(&k), v)).collect()));
        }
        let in_scope = |name: &str| match &scope {
            None => true,
            Some(_) if lenders.contains(&fold(name)) => true,
            Some(None) => false,
            Some(Some(repo)) => repos.as_ref().and_then(Option::as_ref).and_then(|p| p.get(&fold(name))) == Some(repo),
        };
        let routine = !standing.as_ref().is_some_and(|s| s.read_first) && !ask_reads_first(wait["text"].as_str().unwrap_or(""));
        let passed = std::cell::RefCell::new(crate::deafwake::Passed::default());
        let target = match &carried {
            Some((to, _)) => Some(to.clone()),
            None => reviewer(&rows, &families, authors, stalled, &active, states, &|name: &str| {
                held(name) || !in_scope(name) || families.leads(store.fleet_global(), name) || (routine && passed.borrow_mut().over(rations, name))
            }),
        };
        let mut passed = passed.into_inner();
        passed.unread.retain(|name, _| target.as_ref() == Some(name));
        let passed = passed.said().map(|s| format!("; {s}")).unwrap_or_default();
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
                    Err(e) => match seams.review_standing(old, busy_s, now) {
                        Ok(s) if s.settled.is_some() => {
                            mark(&mut latch, key, "settled")?;
                            continue;
                        }
                        Err(why) => {
                            keep_unread(&mut latch, &path, seams, wait, asker, now, &why)?;
                            continue;
                        }
                        Ok(_) => Err(format!(" (row {old} was not carried on: {e})")),
                    },
                }
            }
            _ => Err(String::new()),
        };
        let body = match (target.as_deref(), door) {
            (Some(t), Ok((old, new))) => format!("@{t} [ASK] {REVIEW_REROUTE} review ask {id} in #{room} from {from} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s, its queue #{place}); it is yours now{live}{passed}: dispatch row {new} supersedes row {old}, so record your read with `fab dispatch verdict {new} <tip> --concur|--fix`, commit the cure off the exact tip to review/<lane> and answer with its sha, or post AGREED"),
            (Some(t), Err(why)) => format!("@{t} [ASK] {REVIEW_REROUTE} review ask {id} in #{room} from {from} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s, its queue #{place}){live}{passed}; advisory: record your read in chat; the verdict door stays with {stalled}{why}"),
            (None, _) => {
                let within = match &scope {
                    None => String::new(),
                    Some(Some(repo)) => format!(" working in its repository {repo}, nor a lender (custody.any_project_seats),"),
                    Some(None) => " of its project (its repository does not read, so only a lender (custody.any_project_seats) could be)".to_owned(),
                };
                // With no reader of its project free, the asker's lead finds one (chat.review_reroute_none_to_lead), never a
                // seat of another project.
                let lead = none_to_lead.then(|| seams.lead(asker)).flatten().filter(|l| !recipient_matches(l, asker));
                let (to, then) = match &lead {
                    Some(l) => (format!("@{l} @{asker}"), format!("; {l}, {asker}'s lead, finds it a reader of its project (chat.review_reroute_none_to_lead), and the row stays with {stalled}")),
                    None => (format!("@{asker}"), format!(", so it stays with {stalled}")),
                };
                format!("{to} [REVIEW-OVERDUE] review ask {id} in #{room} waited {age}s on {stalled} (past chat.review_reroute_s={reroute_s}s); no live reviewer of another family{within} has a free lane, and none of its authors ({}) reads it{passed}{then}", authors.join(", "))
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
    // Past three held asks for one seat, one line with the count and the ids.
    let mut by_seat: BTreeMap<String, Vec<_>> = BTreeMap::new();
    for held in holds {
        by_seat.entry(fold(&held.0)).or_default().push(held);
    }
    for (seat, held) in by_seat {
        let lines = if held.len() > 3 {
            let to: BTreeSet<&str> = held.iter().flat_map(|h| h.1.split_whitespace().skip(1)).collect();
            let to = std::iter::once(format!("@{}", held[0].0)).chain(to.into_iter().filter(|t| t[1..] != held[0].0).map(str::to_owned)).collect::<Vec<_>>().join(" ");
            let ids = held.iter().map(|h| format!("{} in #{} on {}", h.2, h.4, h.3)).collect::<Vec<_>>().join(", ");
            let body = format!("{to} [REVIEW-HELD] {} review asks are past their clock (chat.review_reroute_s={reroute_s}s) and the reroute was held, because their authors or those authors' families do not read; each stays with its reader until a reader of another family is found: {ids}", held.len());
            vec![(body, format!("review-held:{seat}:{}:{}", held[0].2, held.len()), held)]
        } else {
            held.into_iter().map(|h| (h.6.clone(), format!("review-reroute:{}:{}", h.2, fold(&h.3)), vec![h])).collect()
        };
        for (body, post_key, told) in lines {
            if seams.post(&body, &post_key).is_err() {
                continue;
            }
            for h in told {
                mark(&mut latch, h.5, h.7)?;
                done.rerouted += 1;
            }
        }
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
                fleetd_infra::time::unix_now_ns().unwrap()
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
        let keys = seat_keys(store, &rows);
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

    /// After the first read a pass reads what was added, and still hears the reviewer's post, a read of the tip and the
    /// reviewer's own answer; a room file that was replaced is read anew.
    #[test]
    fn a_later_pass_reads_only_what_the_room_gained() {
        let read_so_far = || fleetd_infra::proc::thread_read_bytes().expect("thread rchar");
        let (_scratch, store, _settings) = setup_store("said");
        let path = store.room_path("ops");
        let row = |id: usize, from: &str, min: u32, text: &str| format!("{}\n", json!({"id": format!("s-{id}"), "from": from, "ts": format!("2026-12-10T00:{min:02}:00Z"), "text": text}));
        let filler: String = (0..4_000).map(|i| row(i, "dave", 1, &"talk ".repeat(100))).collect();
        std::fs::write(&path, &filler).unwrap();
        let (rows, _) = roster::roster_checked_shared(&store);
        let families = Families { records: None, lanes: None, rows: &rows };
        let at = |min: u32| crate::readop::parse_ts_epoch(&format!("2026-12-10T00:{min:02}:00Z")).unwrap() as f64;
        let wait = json!({"room": "ops", "text": "@bob please review lane/x at 1a2b3c4d5e"});
        let pass = || {
            let before = read_so_far();
            let busy = reviewer_at_work(&store, "ops", "1a2b3c4d5e", "bob", at(2), at(20), 3600.0, &[], "alice");
            let read = chat_verdict(&store, &rows, &families, &wait, &["alice".to_owned()], "bob", at(2));
            (busy, read, read_so_far() - before)
        };
        let add = |text: String| std::io::Write::write_all(&mut std::fs::OpenOptions::new().append(true).open(&path).unwrap(), text.as_bytes()).unwrap();
        let (busy, read, bytes) = pass();
        assert_eq!((busy, read), (false, false));
        assert!((filler.len() as u64..filler.len() as u64 * 3 / 2).contains(&bytes), "the first pass reads the room once: {bytes} of {}", filler.len());
        let (_, _, bytes) = pass();
        assert!(bytes < 100_000, "a pass over an unchanged room read {bytes} bytes");
        add(row(9_000, "bob", 5, "looking now"));
        let (busy, read, bytes) = pass();
        assert!(busy && !read && bytes < 100_000, "{busy} {read} {bytes}");
        // A half-written line waits for its end; then it counts once whole.
        let agreed = row(9_001, "eve", 6, "AGREED on 1a2b3c4d5e6f");
        add(agreed[..40].to_owned());
        assert!(!pass().1);
        add(agreed[40..].to_owned());
        assert!(pass().1, "a read of another family stands");
        let fresh = path.with_extension("new");
        std::fs::write(&fresh, row(1, "bob", 7, "FIX 1a2b3c4d5e: one line")).unwrap();
        std::fs::rename(&fresh, &path).unwrap();
        let (busy, read, _) = pass();
        assert!(busy && read, "the replaced file is read anew: {busy} {read}");
        std::fs::write(&fresh, row(1, "dave", 7, "nothing")).unwrap();
        std::fs::rename(&fresh, &path).unwrap();
        assert_eq!((pass().0, pass().1), (false, false), "and holds nothing of the old one");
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
        // Only alice's 2 rows should be read; peer review asks targeting bob are counted from OweSlot in RAM (2 total vs 24 fleet-wide).
        assert_eq!(scoped_reads, 2, "scoped read must skip all peer rows and read only alice's own 2 rows");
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
    fn a_service_notice_quoting_a_review_needle_is_no_review_ask_and_no_row_of_auto_land_is_one() {
        let (_scratch, store, settings) = setup_store("service-notice");
        let now = crate::readop::parse_ts_epoch("2026-12-10T00:30:00Z").unwrap() as f64;
        let rows = [
            json!({"id":"r-ask-close","from":"ask-close","dm":"bob","ts":"2026-12-10T00:01:00Z",
                   "text":"fleet-demofc-devin closed your ask e9faf03d3f61: task/23906 \"Gate 2, front read rate: short-lived request threads re-read whole files per com…\" (open); fleet-demofc-devin chose this proof"}),
            // The same text from an agent is a review ask today: the DM leg counts for a non-service.
            json!({"id":"r-agent-dm","from":"dave","dm":"bob","ts":"2026-12-10T00:01:30Z",
                   "text":"fleet-demofc-devin closed your ask e9faf03d3f61: task/23906 \"Gate 2, front read rate: short-lived request threads re-read whole files per com…\" (open); fleet-demofc-devin chose this proof"}),
            // The auto-land first-rank read ask (stand.rs:3178, next.rs:458), copied as it is posted: it opens "[ACT]".
            json!({"id":"r-auto-land","from":"auto-land","dm":"bob","ts":"2026-12-10T00:02:00Z",
                   "text":"[ACT] @bob first-rank read (pair), shop: lane/x (abc123def456) (lane tip abc123def456, landed abc123def456) by ann landed flagged unread (guard) — run: fleet land read abc123def456 WORDS — readers elsewhere: none found in 0 projects"}),
            // Whatever an auto-land row says: a needle, the [REVIEW] tag or the review kind.
            json!({"id":"r-auto-land-says-review","from":"auto-land","dm":"bob","ts":"2026-12-10T00:02:10Z","kind":"review",
                   "text":"[ACT] [REVIEW] @bob please review lane/x at 1a2b3c4d5e"}),
            // A bones "[ACT]" delivery: "ready" holds "read" and passes the first screen, but has no needle. The
            // needle gate holds for services, so this is a delivery, not a review ask.
            json!({"id":"r-bones-act","from":"bones","dm":"bob","ts":"2026-12-10T00:02:30Z",
                   "text":"[ACT] task/1: your row is ready"}),
        ];
        let body = rows.iter().map(|r| format!("{r}\n")).collect::<String>();
        std::fs::write(store.room_path(&crate::store::dm_room("bob")), body).unwrap();

        let ids = |v: &[Value]| v.iter().filter_map(|w| w["id"].as_str().map(str::to_owned)).collect::<Vec<_>>();
        let all = read(&store, &settings, None, now);
        // The agent's DM clocks; the ask-close notice, the auto-land rows and the bones [ACT] do not.
        assert_eq!(ids(&all.review_waits), vec!["r-agent-dm".to_owned()], "only the agent's DM clocks: {:?}", all.review_waits);
        for caller in [SENDER, "dave", "ask-close", "auto-land", "bones"] {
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
        let keys = seat_keys(store, &rows);
        let names: BTreeSet<String> = keys.keys().cloned().collect();
        let mut faults = Vec::new();
        let owes = owedindex::query_batch(store, &[Query::To { names, only_from_fold: None }], &mut faults)
            .pop()
            .unwrap_or_default();
        compute_clocks(store, settings, &rows, &keys, owes, None, Some(latch), now)
    }

    #[test]
    fn sweep_skips_ancient_and_latched_row_span_reads_with_full_parity() {
        let (_scratch, mut store, _) = setup_store("sweep-bound");
        let now = crate::readop::parse_ts_epoch("2026-12-10T12:00:00Z").unwrap() as f64;
        // Set reach_max_age_s explicitly to 3600s for clarity.
        store.reach_max_age_s = 3600;
        std::fs::write(
            _scratch.0.join("settings.json"),
            json!({"chat.reach_s": 300, "chat.review_reroute_s": 600}).to_string(),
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
        let (got, _) = read_with_roster(&store, &settings, None, Some(&mut latch), now, None);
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

    /// danger: reached-people: query_reach_sweep reads row spans from disk for every unlatched FYI, closed-meld, and already-reached row in the 72h window on every fleetd-beacon-pass
    #[test]
    fn sweep_skips_already_reached_and_ineligible_row_span_reads_with_full_parity() {
        struct TurnSeam {
            now: f64,
        }
        impl crate::deafwake::Seams for TurnSeam {
            fn type_wake(&self, _: &str, _: &str) -> TypeAs { TypeAs::Refused("no".into()) }
            fn lead(&self, _: &str) -> Option<String> { None }
            fn post(&self, _: &str, _: &str) -> Result<bool, String> { Ok(false) }
            fn seat_turn(&self, seat: &str, _: &ChatStore, _: f64) -> Option<(Option<f64>, Option<f64>, Option<f64>)> {
                match seat {
                    // dave is mid-turn (opened > ended): neither owed_act_no_turn nor free_now.
                    "dave" => Some((Some(self.now - 5.0), Some(self.now - 10.0), Some(self.now - 20.0))),
                    // bob is idle between turns (ended > opened, past busy_hook_s): free_now == true!
                    "bob" => Some((Some(self.now - 300.0), Some(self.now - 400.0), Some(self.now - 200.0))),
                    _ => None,
                }
            }
        }
        let (_scratch, store, _) = setup_store("sweep-reached");
        let now = crate::readop::parse_ts_epoch("2026-12-10T12:00:00Z").unwrap() as f64;
        std::fs::write(
            _scratch.0.join("settings.json"),
            json!({"chat.reach_s": 300, "chat.review_reroute_s": 600, "beacons.a2a_redeliver_s": 300}).to_string(),
        )
        .unwrap();
        let settings = Settings::new(&_scratch.0);
        let pad = "z".repeat(512);
        let mut ops = String::new();
        // 80 recent unlatched FYI rows (ineligible without reading disk)
        for i in 0..80 {
            let ts = format!("2026-12-10T11:{:02}:{:02}Z", 30 + i / 60, i % 60);
            ops.push_str(&json!({"id": format!("fyi-{i:04}"), "from": "alice", "ts": ts, "text": format!("@bob [FYI] status {i} {pad}")}).to_string());
            ops.push('\n');
        }
        // 40 recent unlatched ASK_CLOSE rows (ineligible without reading disk)
        for i in 0..40 {
            let ts = format!("2026-12-10T11:35:{:02}Z", i);
            ops.push_str(&json!({"id": format!("cls-{i:04}"), "from": ASK_CLOSE, "ts": ts, "text": format!("@carol ask closed {i} {pad}")}).to_string());
            ops.push('\n');
        }
        // 80 recent unlatched rows already reached by mid-turn dave (cursor past EOF)
        for i in 0..80 {
            let ts = format!("2026-12-10T11:{:02}:{:02}Z", 40 + i / 60, i % 60);
            ops.push_str(&json!({"id": format!("seen-{i:04}"), "from": "alice", "ts": ts, "text": format!("@dave [ACT] already seen {i} {pad}")}).to_string());
            ops.push('\n');
        }
        // 1 actionable already-reached unanswered row for idle bob (must appear in unanswered)
        ops.push_str(&json!({"id": "unans-bob-1", "from": "alice", "ts": "2026-12-10T11:45:00Z", "text": "@bob [ASK] please confirm deploy?"}).to_string());
        ops.push('\n');
        let seen_eof = ops.len() as u64;
        // 1 actionable unreached row for eve (must appear in reach_overdue)
        ops.push_str(&json!({"id": "due-eve-1", "from": "carol", "ts": "2026-12-10T11:46:00Z", "text": "@eve [ACT] unreached ask"}).to_string());
        ops.push('\n');
        let ops_path = store.room_path("ops");
        std::fs::write(&ops_path, &ops).unwrap();
        let meta = std::fs::metadata(&ops_path).unwrap();
        use std::os::unix::fs::MetadataExt;
        for seat in ["dave", "bob"] {
            let cp = crate::cursor::cursor_path(&store, "ops", seat, None, false);
            std::fs::create_dir_all(cp.parent().unwrap()).unwrap();
            std::fs::write(&cp, json!({"dev": meta.dev(), "ino": meta.ino(), "off": seen_eof, "rid": "unans-bob-1"}).to_string()).unwrap();
        }
        let mut latch = Map::new();
        latch.insert(ANSWER_SINCE.into(), json!({"at": now - 3600.0, "act": "began"}));
        owedindex::warm_index(&store);
        let mut f = std::fs::OpenOptions::new().append(true).open(&ops_path).unwrap();
        writeln!(f, "{}", json!({"id": "tail-2", "from": "dave", "ts": "2026-12-10T11:59:55Z", "text": "chatter"})).unwrap();
        drop(f);

        let seam = TurnSeam { now };
        // Warm debug-only tree_text! OnceLock (shipped_fleet.json ~1.98 MB) so rchar measures sweep I/O only.
        let _ = fleetd_seats::wake::waiters::shipped_arm_recipes();
        let before_spans = span_reads();
        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let (got, _) = read_with_roster(&store, &settings, None, Some(&mut latch), now, Some(&seam));
        let used_rchar = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        let used_spans = span_reads() - before_spans;

        assert_eq!(got.reach_overdue.len(), 1, "only due-eve-1 overdue: {:?}", got.reach_overdue);
        assert_eq!(got.reach_overdue[0]["id"], "due-eve-1");
        assert_eq!(got.unanswered.len(), 1, "only unans-bob-1 unanswered: {:?}", got.unanswered);
        assert_eq!(got.unanswered[0]["id"], "unans-bob-1");
        assert!(used_spans <= 4, "reach sweep read {used_spans} row spans (expected <= 4, not 202 FYI/closed/reached rows)");
        assert!(used_rchar < 48 * 1024, "reach sweep read {used_rchar} B (expected < 48 KiB)");
    }
}
