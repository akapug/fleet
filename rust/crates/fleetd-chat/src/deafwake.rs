//! An episode opens on the first sweep that reads the seat DEAF and closes on the first that reads it anything else but
//! UNPROVEN (a one-shot beacon the wake itself consumed leaves the next sample unable to prove it live, and an UNPROVEN
//! sample must not reopen the episode and wake it again). A RESTING seat is not DEAF; a held seat (frozen, resting, a
//! wall) answers Held at the door, so nothing is typed, no row is posted and nothing is latched while the hold stands.
//!
//! THE REST THAT ENDED. Whatever ends a rest, a hand, a pass or its own date, only writes or passes a record; this
//! sweep reads it and types the seat one line naming who ended it and its arm, at the first pass after the end,
//! with no row owed and no N minutes waited. Latched under `rested:<seat>` by the rest's `at`, with what was done;
//! a line that did not go in is tried again next pass.
//!
//! The latch is `<global>/.state/beacons-deaf-wake.json`, {seat: {since, woke, paged, wake}}: the wake is spent
//! only when it went in (one line per episode). The door refuses before it types, so a retry never lands in a
//! draft. The lead row is spent only on its receipt (a lost post is retried next sweep under the same key, so the
//! chat store's keyed door refuses a duplicate). An unreadable latch acts on nothing.

use std::path::{Path, PathBuf};

use fleetd_seats::duty::TypeAs;
use serde_json::{json, Map, Value};

use crate::beaconcensus::{age, remedy};

/// The latch file under the fleet's global dir.
pub const LATCH: [&str; 2] = [".state", "beacons-deaf-wake.json"];

pub const SENDER: &str = crate::beaconcensus::SENDER;

/// What a sweep acts through: the door, the lead read, the keyed post.
pub trait Seams {
    /// One line into the seat's pane through the `fleet seat type` door, marked `[from beacons]`.
    fn type_wake(&self, seat: &str, text: &str) -> TypeAs;
    /// The lead a row about `seat` names: its project lead, else the escalation lead; never the seat itself.
    fn lead(&self, seat: &str) -> Option<String>;
    /// The seat's own beacon arm in words (`beaconcensus::own_arm`): the one-shot where the front reads no record.
    fn arm(&self, seat: &str) -> String {
        remedy(seat)
    }
    /// One keyed machine row into #seats; `Ok(true)` on a receipt (or a row the key already holds).
    fn post(&self, text: &str, key: &str) -> Result<bool, String>;
    /// The `fleet seat state` verdict word of each named seat, read over duty 2's one census walk a pass, keyed by the
    /// seat name as given.
    fn seat_states(&self, _names: &[String]) -> std::collections::BTreeMap<String, String> {
        std::collections::BTreeMap::new()
    }
    /// The role `seat`'s record names, for what that role does (fleetd_infra::role_traits). The default binds no register
    /// and reads none.
    fn recorded_role(&self, _seat: &str) -> Option<String> {
        None
    }
    /// The review reroute's dispatch door (reach.rs `sweep`): carry the review dispatch row `row` (the id an [ACT] ask
    /// names as "(row <id>)"), addressed to `stalled`, on to `reviewer` by a superseding send (`fab dispatch send
    /// --supersedes`, fleetd-tasks `Tasks::reroute_review`), so the reroute's reviewer holds the verdict door. Ok: the
    /// new row's id; Err: why not. The default binds no dispatch book, and the reroute is then advisory.
    fn supersede_review(&self, _row: &str, _stalled: &str, _reviewer: &str, _why: &str) -> Result<String, String> {
        Err("no dispatch book is bound on this front".into())
    }
    /// The seats the dispatch door reads as the authors of review dispatch row `row`: its asking seat (the row's
    /// sender), its tip's `Fleet-Seat` author and the seats of its other unlanded commits (fleetd-tasks `Tasks::review_authors`). A reroute never hands a review
    /// to one of them. `Err(why)`: the door cannot verify the tip's author, so the reroute is held and the named reader
    /// keeps the ask. The default binds no dispatch book and reads none.
    fn review_authors(&self, _row: &str) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Where review dispatch row `row` stands (fleetd-tasks `Tasks::review_standing`): a verdict on any row of its
    /// chain or on any review row of its lane and tip, and an earlier delivered ask of the same tip to the same reader,
    /// younger than `busy_s`. The reroute never moves a review either names. The default binds no dispatch book and
    /// reads nothing in the way.
    fn review_standing(&self, _row: &str, _busy_s: f64, _now: f64) -> Result<ReviewStanding, String> {
        Ok(ReviewStanding::default())
    }
    /// Each seat's repository (canonical seat name -> the git common directory of its register `worktree`), the scope a review reroute picks inside the ask's project: a seat is of the review's project when it works in the repository under review.
    fn seat_repos(&self) -> Option<std::collections::BTreeMap<String, String>> {
        None
    }
    /// Each seat's register record (seat name -> its record), where the review reroute reads every author's and
    /// candidate's family (`fleetd_seats::seatwords::reading_family`, reach.rs `Families`): the chat roster carries
    /// none. None where the front binds no seats register (a test seam): the reroute then reads the roster row by the
    /// same rule.
    fn seat_records(&self) -> Option<std::collections::BTreeMap<String, Map<String, Value>>> {
        None
    }
    /// Each seat's free lanes (seat name -> lanes left under its limit), which the chat roster carries for no live seat.
    /// None where the front binds no lane reading (a test seam): the reroute then reads the roster row's `free_lanes`.
    /// A seat the reading does not name has no proven limit and stays eligible.
    fn seat_lanes(&self) -> Option<std::collections::BTreeMap<String, i64>> {
        None
    }
    /// The capacity mode that rations each of `names` ([`Rations`]), read once a pass over the pick's candidates. Empty
    /// where the front binds no capacity reading (a test seam): nobody is passed over for a mode.
    fn seat_rations(&self, _names: &[String]) -> Rations {
        Rations::new()
    }
    /// The turn clock the reach sweep reads for `seat`: its hook counters' `(call, opened, ended)`, a helper's call after
    /// the turn's end among them, or None when its
    /// session or counters do not read. `store` is the chat store the sweep runs on. The default takes the session from
    /// the chat roster, which is all a seam that binds no seats register has (a test); `fleetd-front` overrides it with
    /// the seats register, which is authoritative where a roster row goes stale.
    fn seat_turn(&self, seat: &str, store: &crate::store::ChatStore, now: f64) -> Option<(Option<f64>, Option<f64>, Option<f64>)> {
        let rows = crate::roster::roster_checked_shared(store).0;
        let session = crate::roster::seat_row(seat, &rows)?.get("session")?.as_str().filter(|s| !s.is_empty())?;
        fleetd_seats::gather::hook_times(&store.global_dir, session, now)
    }
    /// The pages fleet does not know that keep its lines waiting `after_s` or longer (`SeatsDuty::standing_pages`): each seat,
    /// since when, and what its lead is told. None where the front binds no typer.
    fn standing_pages(&self, _now: f64, _after_s: f64) -> Vec<(String, f64, String)> {
        Vec::new()
    }
}

/// What the capacity board reads of each named seat's model family (duty 10's own modes, never a list of names):
/// `Ok(Some(mode))` names the mode that rations it (`SIP`), so it takes no routine read; `Ok(None)` none does; `Err` says
/// why its mode does not read. A seat that is absent was not read at all.
pub type Rations = std::collections::BTreeMap<String, Result<Option<String>, String>>;

/// Who one routine review pick passed over for its family's mode, in the words its answer says.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Passed {
    /// Each seat passed over, and the mode that rations it.
    pub skipped: std::collections::BTreeMap<String, String>,
    /// Each seat considered whose mode did not read, and why: never passed over for it.
    pub unread: std::collections::BTreeMap<String, String>,
}

impl Passed {
    /// Whether a routine read passes over `seat`: only where its mode reads and rations it. The reading is kept to be said.
    pub fn over(&mut self, rations: &Rations, seat: &str) -> bool {
        match rations.get(seat) {
            Some(Ok(Some(mode))) => {
                self.skipped.insert(seat.to_owned(), mode.clone());
                true
            }
            Some(Err(why)) => {
                self.unread.insert(seat.to_owned(), why.clone());
                false
            }
            Some(Ok(None)) | None => false,
        }
    }

    /// `skipped demo-codex: SIP`, and each unread mode as UNKNOWN; None when there is nothing to say.
    pub fn said(&self) -> Option<String> {
        let skipped = self.skipped.iter().map(|(seat, mode)| format!("{seat}: {mode}")).collect::<Vec<_>>().join(", ");
        let skipped = (!skipped.is_empty()).then(|| format!("skipped {skipped}"));
        let unread = self.unread.iter().map(|(seat, why)| format!("capacity mode of {seat} UNKNOWN ({why}), so it was not skipped"));
        let all: Vec<String> = skipped.into_iter().chain(unread).collect();
        (!all.is_empty()).then(|| all.join("; "))
    }
}

/// Where a review dispatch row stands for the review reroute (`Seams::review_standing`): `verdict`, `settled` and
/// `busy`, when set, say why the review needs no new reader.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ReviewStanding {
    /// A row of the ask's chain, or a review row of its lane and tip, holds a verdict: the review is read.
    pub verdict: Option<String>,
    /// The same reader holds an earlier delivered ask of the same tip, younger than the busy window: it is at work.
    pub busy: Option<String>,
    /// The row itself asks nobody any more, for another reason than a verdict: cancelled, closed, or carried on already.
    pub settled: Option<String>,
    /// The row's message opens with READ FIRST (`meld::review::read_first`), so a rationed reader may still take it.
    pub read_first: bool,
    /// The repository under review: the git common directory of the row's `repo_root`, None when it does not read.
    pub repo: Option<String>,
}

/// What the latch says of a wake line the door typed: a seat whose wake went in is not paged.
pub const WENT_IN: &str = "a wake line went into its pane (fleet seat type)";

/// One seat a sweep owes something this pass.
#[derive(Debug, Clone, PartialEq)]
pub struct Due {
    pub seat: String,
    pub since: f64,
    pub minutes: i64,
    pub unread: usize,
    pub wake: bool,
    pub page: bool,
}

fn num(v: Option<&Value>) -> Option<f64> { v.and_then(Value::as_f64).filter(|f| f.is_finite()) }
fn flag(m: &Map<String, Value>, k: &str) -> bool { m.get(k).and_then(Value::as_bool).unwrap_or(false) }
fn seat_of(row: &Value) -> Option<&str> { row.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) }
/// The seat's unread addressed rows: each (room, id) the census saw counted once, else one per owed stamp when it names no rows.
fn unread_of(row: &Value) -> usize {
    owed_rows(row).len()
}

/// One owed row: its stamp, its sender, whether the rest route carried it to the lead.
type OwedStamp = (f64, Option<String>, bool);

/// The owed rows the census read, one entry a row: (room, id) -> its stamp. `seen` and `owed_at` are written in step
/// (fleetd-seats backlog.rs: one pair and one stamp per owed hit), so a pair takes the stamp at its index; a row named
/// twice (a room listed under two names) keeps one entry. Evidence with no `seen`, or one out of step with its stamps,
/// keys each stamp by its index, so nothing is dropped.
fn owed_rows(row: &Value) -> std::collections::BTreeMap<String, OwedStamp> {
    let ev = row.get("undrained_evidence");
    let stamps: Vec<f64> = ev.and_then(|e| e.get("owed_at")).and_then(Value::as_array).into_iter().flatten()
        .map(|v| v.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0)).collect();
    // `owed_from` is written in step with `owed_at` (beaconcensus.rs evidence_json): the sender of each owed row.
    let from: Vec<Option<String>> = ev.and_then(|e| e.get("owed_from")).and_then(Value::as_array).filter(|f| f.len() == stamps.len())
        .map(|f| f.iter().map(|v| v.as_str().filter(|s| !s.trim().is_empty() && *s != "?").map(str::to_owned)).collect())
        .unwrap_or_else(|| vec![None; stamps.len()]);
    // `owed_routed` likewise: whether the rest route carried each row to the lead as it was written. A census that does
    // not say reads every row as not carried, so the lead still hears of it.
    let routed: Vec<bool> = ev.and_then(|e| e.get("owed_routed")).and_then(Value::as_array).filter(|r| r.len() == stamps.len())
        .map(|r| r.iter().map(|v| v.as_bool().unwrap_or(false)).collect())
        .unwrap_or_else(|| vec![false; stamps.len()]);
    let rows = stamps.into_iter().zip(from).zip(routed).map(|((at, from), routed)| (at, from, routed));
    let seen = ev.and_then(|e| e.get("seen")).and_then(Value::as_array).filter(|s| !s.is_empty() && s.len() == rows.len());
    let keyed: Vec<(String, OwedStamp)> = match seen {
        Some(seen) => seen.iter().map(Value::to_string).zip(rows).collect(),
        None => rows.enumerate().map(|(i, r)| (format!("#{i}"), r)).collect(),
    };
    // `owed_quiet`, in step too: the census marks what a sleeping expert's lead is owed no word of.
    let quiet = ev.and_then(|e| e.get("owed_quiet")).and_then(Value::as_array).filter(|q| q.len() == keyed.len());
    keyed.into_iter().enumerate().filter(|(i, _)| quiet.is_none_or(|q| q[*i] != true)).map(|(_, row)| row).collect()
}

/// The most senders a held seat's page names before it says how many more.
pub const HELD_SENDERS_SHOWN: usize = 4;

/// The latch key prefix a held seat's paged count is kept under.
pub const HELD: &str = "held:";

/// The latch key prefix of the last ended rest a seat was woken for.
pub const RESTED: &str = "rested:";
/// A rest that ended longer ago than this owes no line: the keeper and the DEAF episode have had the seat since.
const REST_WAKE_WITHIN_S: f64 = 3600.0;

/// The wake each seat of this census is owed by a rest that ended and is not latched yet: (seat, the rest's `at`, the line
/// less its arm), or no line where the seat already listens. A pane-woken seat arms nothing, and one that is mid-turn, was
/// typed by the keeper this pass (`typed` on its row), has no live agent or an UNPROVEN beacon waits for a later pass: only a
/// live beacon says that a line did its work.
fn rests_ended(global: &Path, rows: &[Value], latch: &Map<String, Value>, now: f64) -> Vec<(String, f64, Option<String>)> {
    use fleetd_seats::wake::{read::rest_record, rest, Reader};
    let mut out = Vec::new();
    for row in rows {
        let Some(seat) = seat_of(row) else { continue };
        let verdict = row.get("verdict").and_then(Value::as_str).unwrap_or("");
        let is = |key: &str| row.get(key).and_then(Value::as_bool) == Some(true);
        let deaf = matches!(verdict, "DEAF" | "WAKING");
        if is("pane_woken") || !is("agent") || is("typed") || !(deaf || verdict == "covered") { continue }
        let Reader::Read(held) = rest_record(global, seat) else { continue };
        if !rest::over(&held, now) { continue }
        let (at, how) = match (&held.ended, held.until) {
            (Some(e), _) => (e.at, format!("{} ended it at {}{}", e.by, rest::epoch_ts(e.at), e.because.as_deref().map_or_else(String::new, |b| format!(" ({b})")))),
            (None, Some(until)) => (until, format!("it ran to its end at {}", rest::epoch_ts(until))),
            (None, None) => continue,
        };
        let told = latch.get(&format!("{RESTED}{seat}")).and_then(|e| num(e.get("rest")));
        if now - at > REST_WAKE_WITHIN_S || told == Some(held.at) { continue }
        out.push((seat.to_owned(), held.at, deaf.then(|| format!("your rest is over: {how}. No live beacon reaches you"))));
    }
    out
}

/// One held seat whose lead is owed a row this pass.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldDue {
    pub seat: String,
    pub since: f64,
    /// The rest episode this page is about: the rest record's `at` (else `since`), latched so a new rest pages afresh.
    pub rest: f64,
    pub unread: usize,
    /// How many of the `unread` inflow rows the rest route could not carry to the lead: only a newer one pages again.
    pub unrouted: usize,
    /// The newest unroutable inflow row's stamp, latched apart from `newest` so a newer routed row never masks an
    /// unroutable row behind it (bounded-room rotation) or in the same UTC second.
    pub unrouted_newest: Option<f64>,
    /// Stable row fingerprints at the unrouted watermark, including rooms rotated out since the last page.
    unrouted_ids: std::collections::BTreeSet<String>,
    pub why: String,
    /// The newest owed row's stamp this page names, latched so only a newer row pages again.
    pub newest: Option<f64>,
    /// Rows owed from before the rest began: the backlog, said apart and never paged on.
    pub backlog: usize,
    /// Who addressed the inflow rows: each sender and its rows, most first; empty when the census named no sender.
    pub senders: Vec<(String, usize)>,
}

/// The decision, pure: the next latch over this census's rows and what is owed now. `after_s` <= 0 is off.
pub fn plan(rows: &[Value], latch: &Map<String, Value>, now: f64, after_s: f64) -> (Map<String, Value>, Vec<Due>) {
    let (mut next, mut due) = (Map::new(), Vec::new());
    if after_s <= 0.0 {
        return (latch.iter().filter(|(k, _)| !k.starts_with(HELD)).map(|(k, v)| (k.clone(), v.clone())).collect(), due);
    }
    for row in rows {
        let Some(seat) = seat_of(row) else { continue };
        let verdict = row.get("verdict").and_then(Value::as_str).unwrap_or("");
        if verdict == "UNPROVEN" {
            if let Some(held) = latch.get(seat) { next.insert(seat.to_owned(), held.clone()); }
            continue;
        }
        if verdict != "DEAF" || row.get("pane_woken").and_then(Value::as_bool).unwrap_or(false) || row.get("agent").and_then(Value::as_bool) != Some(true) {
            continue; // the episode, if any, is over
        }
        let entry = latch.get(seat).and_then(Value::as_object).cloned()
            .unwrap_or_else(|| json!({"since": now, "woke": false, "paged": false}).as_object().cloned().unwrap_or_default());
        // An older front latched `woke` on a refused wake too: only a wake that went in is spent.
        let went_in = entry.get("wake").and_then(Value::as_str).is_none_or(|w| w == WENT_IN);
        let (since, woke, paged) = (num(entry.get("since")).unwrap_or(now), flag(&entry, "woke") && went_in, flag(&entry, "paged"));
        next.insert(seat.to_owned(), Value::Object(entry));
        let unread = unread_of(row);
        if now - since >= after_s && unread > 0 && !(woke && paged) {
            due.push(Due { seat: seat.to_owned(), since, minutes: ((now - since) / 60.0) as i64, unread, wake: !woke, page: !paged });
        }
    }
    (next, due)
}

/// The held-seat decision, pure: the `held:<seat>` latch entries over this census's RESTING rows and the leads owed
/// a row now. A seat's rows split at its rest's start (`rest_since` on the row, the rest record's `at`; else the
/// time this sweep first saw it resting): the rows since are its INFLOW, the rows before its BACKLOG. The lead is
/// paged ONCE per rest episode, when its first inflow arrives, and again only for an inflow row the rest route
/// could not carry (`owed_routed` false) newer than the last page. A row the route carried was handed to the lead
/// as it was written, so a page that only recounts such rows carries no new fact. A count that grows with no inflow
/// is the census reading further back into the backlog, and a row the census lists under two room names counts
/// once. A new rest record `at` opens a new episode; a seat no longer RESTING drops its entry, so a later hold
/// pages afresh.
pub fn plan_held(rows: &[Value], latch: &Map<String, Value>, now: f64) -> (Map<String, Value>, Vec<HeldDue>) {
    let (mut next, mut due) = (Map::new(), Vec::new());
    for row in rows {
        let Some(seat) = seat_of(row).filter(|_| row.get("verdict").and_then(Value::as_str) == Some("RESTING")) else { continue };
        let key = format!("{HELD}{seat}");
        let owed = owed_rows(row);
        // A sleeping expert with nothing that asks it: no page and no latch.
        if owed.is_empty() && row["undrained_evidence"].get("owed_quiet").is_some() { continue }
        let rest = num(row.get("rest_since"));
        let mut entry = latch.get(&key).and_then(Value::as_object).cloned().unwrap_or_default();
        // The episode is the rest record's `at`: a new one starts a fresh entry. An entry from before episodes were
        // latched (no `rest`) is adopted into this one with what it already paged.
        if matches!((num(entry.get("rest")), rest), (Some(was), Some(is)) if was != is) {
            entry = Map::new();
        }
        if entry.is_empty() {
            entry = json!({"since": now, "paged": 0}).as_object().cloned().unwrap_or_default();
        }
        if let Some(is) = rest {
            entry.insert("rest".into(), json!(is));
        }
        let since = num(entry.get("since")).unwrap_or(now);
        let told = num(entry.get("newest"));
        let told_unrouted_newest = num(entry.get("unrouted_newest"));
        let told_unrouted = entry.get("unrouted").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
        let legacy_told = told.is_some() && told_unrouted.is_none();
        let rest_since = rest.unwrap_or(since);
        let inflow: Vec<OwedStamp> = owed.values().filter(|(at, _, _)| *at >= rest_since).cloned().collect();
        let newest = inflow.iter().map(|(at, _, _)| *at).reduce(f64::max);
        let unrouted = inflow.iter().filter(|(_, _, routed)| !routed).count();
        let unrouted_newest = inflow.iter().filter(|(_, _, routed)| !routed).map(|(at, _, _)| *at).reduce(f64::max);
        // A bounded census can swap A for B at the same stamp without increasing the count. Keep the union at
        // that stamp only, never positional fallback ids. At saturation retain the old count/time test, not churn.
        const MAX_IDS: usize = 256;
        let mut unrouted_ids = std::collections::BTreeSet::new();
        if told_unrouted_newest == unrouted_newest {
            unrouted_ids.extend(entry.get("unrouted_ids").and_then(Value::as_array).into_iter().flatten()
                .filter_map(Value::as_str).take(MAX_IDS).map(str::to_owned));
        }
        let prior_ids = unrouted_ids.len();
        for (id, (at, _, routed)) in &owed {
            if unrouted_ids.len() == MAX_IDS { break; }
            if !routed && Some(*at) == unrouted_newest && !id.starts_with('#') {
                unrouted_ids.insert(crate::post::keyed_id("held-row", id));
            }
        }
        let replacement = prior_ids > 0 && unrouted_ids.len() > prior_ids;
        // A and B can reappear together after separate pages. Count growth is evidence only when
        // the watermark identities cannot account for all visible rows (older, unnamed or capped).
        let all_known = prior_ids > 0 && !replacement && prior_ids < MAX_IDS && owed.iter().all(|(id, (at, _, routed))| {
            *routed || *at < rest_since || (Some(*at) == unrouted_newest && !id.starts_with('#'))
        });
        next.insert(key, Value::Object(entry));
        let fresh = match (told, newest) {
            (_, None) => false, // no inflow: nothing to page, whatever the backlog reads
            (None, Some(_)) => true, // the episode's first inflow
            // Only a row the route could not carry is news to the lead: a newer unrouted stamp or a higher unrouted
            // count catches both a same-second unroutable row and one revealed by bounded-room rotation behind a newer
            // routed row. A legacy latch entry (no `unrouted` count) falls back to `newest` so upgrade never re-pages.
            (Some(t), Some(_)) if legacy_told => inflow.iter().any(|(at, _, routed)| !routed && *at > t),
            (Some(_), Some(_)) => {
                replacement || (!all_known && unrouted > told_unrouted.unwrap_or(0))
                    || unrouted_newest.is_some_and(|u| told_unrouted_newest.is_none_or(|prev| u > prev))
            }
        };
        if fresh {
            let why = row.get("why").and_then(Value::as_str).unwrap_or("resting").to_owned();
            let mut by: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
            for name in inflow.iter().filter_map(|(_, from, _)| from.clone()) {
                *by.entry(name).or_default() += 1;
            }
            let mut senders: Vec<(String, usize)> = by.into_iter().collect();
            senders.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            due.push(HeldDue { seat: seat.to_owned(), since, rest: rest_since, unread: inflow.len(), unrouted, unrouted_newest, unrouted_ids, why, newest, backlog: owed.len() - inflow.len(), senders });
        }
    }
    (next, due)
}

fn at_lead(lead: Option<&str>) -> String { lead.map_or_else(String::new, |l| format!("@{l} ")) }
fn rows_word(n: usize) -> &'static str { if n == 1 { "row" } else { "rows" } }

/// The senders clause of a held seat's page: at most [`HELD_SENDERS_SHOWN`] senders with their counts, then how many more.
fn senders_clause(senders: &[(String, usize)]) -> String {
    if senders.is_empty() {
        return String::new();
    }
    let shown: Vec<String> = senders.iter().take(HELD_SENDERS_SHOWN)
        .map(|(name, n)| format!("{} ({n})", crate::names::clip(crate::render::launder(name).trim(), 64))).collect();
    let more = senders.len().saturating_sub(HELD_SENDERS_SHOWN);
    let tail = if more > 0 { format!(" and {more} more {}", if more == 1 { "sender" } else { "senders" }) } else { String::new() };
    format!(", from {}{tail}", shown.join(", "))
}

/// The held seat's lead row: the seat, its rest, the rows waiting on it and who sent them. Every row written to it while
/// it rests is routed to its lead as it is written (restroute.rs: a room row gains the lead, a DM is copied to the lead's
/// lane), and it still owes them on its return; these are the rows it owes.
pub fn held_text(due: &HeldDue, lead: Option<&str>) -> String {
    format!("{}beacons: HELD SEAT {} has {} unread addressed {} since its rest began{}, and {} older in its backlog, while it rests ({}): nothing wakes it while it rests, and `fleet seat resume {}` ends the rest now.{} A row written to it now is routed to its lead as it is written; any of these from before the route, or that found no lead, waits for it, so take any that cannot wait.",
            at_lead(lead), due.seat, due.unread, rows_word(due.unread), senders_clause(&due.senders), due.backlog, due.why, due.seat,
            if due.unrouted > 0 { format!(" {} of them found no route to a lead.", due.unrouted) } else { String::new() })
}

/// The wake line (the door adds `[from beacons]`). An empty `arm`: this line starts fleet's own wait again.
pub fn wake_text(due: &Due, arm: &str) -> String {
    let arm = if arm.is_empty() { String::new() } else { format!("re-arm {arm}, then ") };
    format!("you are DEAF ({} with no live beacon) and {} {} addressed to you wait unread: {arm}`fleet chat read` to read the waiting rows.",
            age(due.minutes as f64 * 60.0), due.unread, rows_word(due.unread))
}

/// The lead row: the seat, the minutes DEAF, the unread count and whether the wake line went in.
pub fn lead_text(due: &Due, lead: Option<&str>, wake: &str, arm: &str) -> String {
    let need = if arm.is_empty() { "Its next prompt starts Fleet's wait for it again.".to_owned() } else { format!("It must re-arm {arm} to be reachable.") };
    format!("{}beacons: DEAF SEAT {} for {} min with {} unread addressed {}; {}. {need}",
            at_lead(lead), due.seat, due.minutes, due.unread, rows_word(due.unread), wake)
}

/// The latch path under `global`.
pub fn latch_path(global: &Path) -> PathBuf { LATCH.iter().fold(global.to_path_buf(), |p, part| p.join(part)) }

fn read_latch(path: &Path) -> Result<Map<String, Value>, String> {
    match fleetd_infra::filecache::read_bounded(path, 4 << 20) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => Ok(m),
            _ => Err(format!("the DEAF-wake latch {} does not read as an object", path.display())),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(format!("the DEAF-wake latch {} did not read ({e})", path.display())),
    }
}

fn write_latch(path: &Path, latch: &Map<String, Value>) -> Result<(), String> {
    use fleetd_infra::fs::{create_private_dirs, replace_atomic, ReplaceOptions};
    if let Some(dir) = path.parent() { create_private_dirs(dir).map_err(|e| format!("{}: {e}", dir.display()))?; }
    let body = serde_json::to_vec_pretty(&Value::Object(latch.clone())).map_err(|e| e.to_string())?;
    replace_atomic(path, &body, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("the DEAF-wake latch {}: {e:?}", path.display()))
}

fn save_latch(path: &Path, next: &mut Map<String, Value>, key: String, val: Value) -> Result<(), String> {
    next.insert(key, val);
    write_latch(path, next)
}

/// What one sweep did: the seats a wake line went in for and the seats whose lead row posted.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Swept {
    pub woke: Vec<String>,
    pub paged: Vec<String>,
    pub held: Vec<String>,
    /// The held seats whose lead was posted their waiting rows this sweep.
    pub held_paged: Vec<String>,
}

/// One sweep over a census's seat rows: plan, then act through `seams`, the latch written after each seat. `held_to_lead`
/// is `seats.rest_rows_to` reading `lead`: a held seat's waiting rows are posted to its lead.
pub fn sweep(global: &Path, rows: &[Value], now: f64, after_s: f64, held_to_lead: bool, seams: &dyn Seams) -> Result<Swept, String> {
    let path = latch_path(global);
    let latch = read_latch(&path)?;
    // A seat on another computer has no pane here and fetches its rows itself; its silence is told (seatdots.rs).
    let rows: Vec<Value> = rows.iter().filter(|r| seat_of(r).is_none_or(|s| fleetd_seats::told::machine(global, s).is_none())).cloned().collect();
    let rows = rows.as_slice();
    let (mut next, due) = plan(rows, &latch, now, after_s);
    let held_due = if held_to_lead {
        // Each RESTING row learns when its active rest began (the rest record's `at`), so the plan splits inflow from
        // backlog. An ended or expired rest record is over — a seat resting by `desired_down` alone must not inherit a
        // prior ended rest's start time.
        let rows: Vec<Value> = rows.iter().cloned().map(|mut r| {
            if r.get("verdict").and_then(Value::as_str) == Some("RESTING") && r.get("rest_since").is_none() {
                if let (Some(seat), Some(obj)) = (seat_of(&r).map(str::to_owned), r.as_object_mut()) {
                    if let fleetd_seats::wake::Reader::Read(rec) = fleetd_seats::wake::read::rest_record(global, &seat) {
                        if !fleetd_seats::wake::rest::over(&rec, now) {
                            obj.insert("rest_since".into(), json!(rec.at));
                            // It answers its asks itself, so its lead is owed no page of its rows.
                            if fleetd_seats::wake::rest::answers_only(&rec) { obj.insert("verdict".into(), json!("ANSWERS-ONLY")); }
                        }
                    }
                }
            }
            r
        }).collect();
        let (held_next, held_due) = plan_held(&rows, &latch, now);
        next.extend(held_next);
        held_due
    } else { Vec::new() };
    next.extend(latch.iter().filter(|(k, _)| k.starts_with(RESTED)).map(|(k, v)| (k.clone(), v.clone())));
    if next != latch { write_latch(&path, &next)?; }
    let mut out = Swept::default();
    for (seat, rest, line) in if after_s > 0.0 { rests_ended(global, rows, &latch, now) } else { Vec::new() } {
        let wake = match line {
            None => "none was needed: it was listening",
            Some(line) => match seams.type_wake(&seat, &format!("{line}: arm {}, then `fleet chat read` to read what waited.", seams.arm(&seat))) {
                TypeAs::Sent(_) => { out.woke.push(seat.clone()); WENT_IN }
                TypeAs::Held(_) | TypeAs::Refused(_) | TypeAs::Usage => continue,
            },
        };
        save_latch(&path, &mut next, format!("{RESTED}{seat}"), json!({"rest": rest, "at": now, "wake": wake}))?;
    }
    for d in due {
        if out.woke.contains(&d.seat) { continue } // its rest-end line went in this sweep
        let mut entry = next.get(&d.seat).and_then(Value::as_object).cloned().unwrap_or_default();
        if d.wake {
            match seams.type_wake(&d.seat, &wake_text(&d, &seams.arm(&d.seat))) {
                TypeAs::Held(_) => { out.held.push(d.seat.clone()); continue; } // held seat: nothing spent while the hold stands
                TypeAs::Sent(_) => {
                    entry.insert("wake".into(), json!(WENT_IN));
                    entry.insert("woke".into(), json!(true));
                    entry.insert("paged".into(), json!(true));
                    out.woke.push(d.seat.clone());
                }
                TypeAs::Refused(why) => { entry.insert("wake".into(), json!(format!("no wake line went in: {why}; it is tried again each pass until it goes in"))); }
                TypeAs::Usage => { entry.insert("wake".into(), json!("no wake line went in: the line was empty")); }
            }
            save_latch(&path, &mut next, d.seat.clone(), Value::Object(entry.clone()))?;
        }
        if d.page && entry.get("wake").and_then(Value::as_str) != Some(WENT_IN) {
            let wake = entry.get("wake").and_then(Value::as_str).unwrap_or("no wake line went in this episode").to_owned();
            let text = lead_text(&d, seams.lead(&d.seat).as_deref(), &wake, &seams.arm(&d.seat));
            let key = format!("deaf-wake:{}:{}", d.seat, d.since as i64);
            if let Ok(true) = seams.post(&text, &key) {
                entry.insert("paged".into(), json!(true));
                save_latch(&path, &mut next, d.seat.clone(), Value::Object(entry))?;
                out.paged.push(d.seat.clone());
            }
        }
    }
    for d in held_due {
        let key = match d.unrouted_newest {
            Some(u) if d.unrouted > 0 => {
                let ids = d.unrouted_ids.iter().cloned().collect::<Vec<_>>().join(",");
                format!("held-rows:{}:{}:u{}:{}:{}", d.seat, d.rest as i64, u as i64, d.unrouted, crate::post::keyed_id("held-page", &ids))
            }
            _ => format!("held-rows:{}:{}:{}", d.seat, d.rest as i64, d.newest.map_or(d.unread as i64, |n| n as i64)),
        };
        if let Ok(true) = seams.post(&held_text(&d, seams.lead(&d.seat).as_deref()), &key) {
            save_latch(
                &path,
                &mut next,
                format!("{HELD}{}", d.seat),
                json!({
                    "since": d.since,
                    "rest": d.rest,
                    "paged": d.unread,
                    "newest": d.newest,
                    "unrouted": d.unrouted,
                    "unrouted_newest": d.unrouted_newest,
                    "unrouted_ids": d.unrouted_ids,
                }),
            )?;
            out.held_paged.push(d.seat);
        }
    }
    Ok(out)
}
