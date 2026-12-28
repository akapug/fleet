//! The roster takes open reviews, contributor chains and owed work from the task duty's borrowed dispatch fold.
//! Only a successful read proving no matching review allows the meld or bare-tip fallback.

mod dispatch;
pub use dispatch::{Holds, ReadRows, Select};
mod view;
pub(crate) use view::view;

use crate::settings::Settings;
use crate::store::ChatStore;
use fleetd_seats::facts::{self, Inputs, Loadout, RecordInput};
use fleetd_seats::{state, Fact, SeatRecord};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// `REASONS`: the one table of reasons a seat can't take a particular review, in precedence order.
const REASONS: [(&str, &str); 4] = [
    ("unreachable", "unreachable: no verified wake path for this review"),
    ("busy", "busy: already taking a turn or holding work"),
    ("contributor", "helped write this review's change"),
    ("same-family", "same AI family as this review's author"),
];
const SETTING_BLOCKING: &str = "review.blocking_reasons";
/// Whether the review bench includes seats without a projected project list.
const BENCH_INCLUDES_UNPROJECTED: bool = true;
const DEFAULT_BLOCKING: [&str; 2] = ["unreachable", "contributor"];
const CAN_TAKE: &str = "can take it";
const NOT_NOW: &str = "can take it once free, not now";

/// `Availability`: reachable and busy, each true, false or unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Availability {
    pub reachable: Option<bool>,
    pub busy: Option<bool>,
}

/// The review a projection reads: who wrote it, who helped, which reasons block, each seat's availability.
pub struct Context {
    pub row_id: String,
    pub project_id: Option<String>,
    pub author: Option<String>,
    pub author_family: Option<String>,
    pub contributors: Option<BTreeSet<String>>,
    pub availability: BTreeMap<String, Availability>,
    pub blocking: Result<BTreeSet<String>, String>,
}

/// Whether a review ask is a READ FIRST, the read a land waits for (logins, release tools, deletes, money): its message opens
/// with the words, after at most a task or an address. The land's routine ask ends "This does not replace READ FIRST.", so
/// the words anywhere else say nothing.
pub fn read_first(message: &str) -> bool {
    let words: Vec<&str> = message.split_whitespace().take(4).map(|w| w.trim_matches(|c: char| !c.is_ascii_alphanumeric())).collect();
    words.windows(2).any(|w| w == ["READ", "FIRST"])
}

fn key(seat: &str) -> Option<String> {
    crate::names::canonical(seat)
}

fn family_word(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|v| !v.is_empty() && v.to_lowercase() != "unknown").map(str::to_lowercase)
}

/// `project(seat, family, context, requested_row)`: one seat's {row, state, code, reason}.
pub fn project(seat: &str, family: Option<&str>, context: &Context, asked: &str) -> Value {
    let row = &context.row_id;
    let result = |state: &str, code: &str, reason: String| json!({"row": row, "state": state, "code": code, "reason": reason});
    let unknown = |code: &str, reason: String| result("UNKNOWN", code, crate::render::launder(&reason).replace('\t', ""));
    let blocks = match &context.blocking {
        Ok(b) => b,
        Err(why) => return unknown("unknown-context", why.clone()),
    };
    if context.project_id.as_deref().is_none_or(|p| p.trim().is_empty()) {
        return unknown("unknown-context", format!("the review context for {asked} names no project"));
    }
    let Some(k) = key(seat) else { return unknown("unknown-context", "candidate identity is unknown".into()) };
    let family = family_word(family);
    let facts = context.availability.get(&k).copied().unwrap_or_default();
    let contributes = context.author.as_deref() == Some(k.as_str()) || context.contributors.as_ref().is_some_and(|c| c.contains(&k));
    let holds = |code: &str| match code {
        "unreachable" => facts.reachable == Some(false),
        "busy" => facts.busy == Some(true),
        "contributor" => contributes,
        _ => family.is_some() && family == context.author_family,
    };
    for (code, sentence) in REASONS {
        if holds(code) && blocks.contains(code) {
            return result("unavailable", code, sentence.into());
        }
    }
    let missing_ev = |what: &str| {
        format!("{what} is unknown: availability evidence is missing, stale or unreadable; `fleet seat state {seat}` shows which fact and why")
    };
    let unknowns = [
        ("contributor", context.author.is_none(), "unknown-author", "review author is unknown".into()),
        ("contributor", context.contributors.is_none(), "unknown-contributors", "review contributors are unknown".into()),
        ("same-family", family.is_none() || context.author_family.is_none(), "unknown-family", "candidate or review author family is unknown".into()),
        ("unreachable", facts.reachable != Some(true), "unknown-reachability", missing_ev("reachability")),
        ("busy", facts.busy != Some(false), "unknown-busy", missing_ev("busyness")),
    ];
    for (block, is_missing, code, reason) in unknowns {
        if blocks.contains(block) && is_missing {
            return unknown(code, reason);
        }
    }
    match REASONS.iter().find(|(code, _)| holds(code)) {
        Some(("busy", sentence)) => result("eligible", "busy", format!("{NOT_NOW}: {sentence}; an invite queues for it (shown, not blocking: {SETTING_BLOCKING})")),
        Some((code, sentence)) => result("eligible", code, format!("{CAN_TAKE}; {sentence} (shown, not blocking: {SETTING_BLOCKING})")),
        None => result("eligible", "eligible", format!("{CAN_TAKE} on the supplied evidence; review policy still applies")),
    }
}

/// `blocking(setting)`: the blocking codes the setting names, or why it can't be read.
fn blocking(settings: &Settings) -> Result<BTreeSet<String>, String> {
    let raw = settings.foreign(SETTING_BLOCKING);
    let default_words: Vec<String> = DEFAULT_BLOCKING.iter().map(|s| s.to_string()).collect();
    let words: Vec<String> = match raw {
        None => return Ok(default_words.into_iter().collect()),
        Some(v) => match fleetd_infra::settings_keyed::resolve_delta(&default_words, &v) {
            Some(merged) => merged,
            None => match v {
                Value::String(s) => s.replace(',', " ").split_whitespace().map(str::to_string).collect(),
                Value::Array(a) => a.iter().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string)).collect(),
                Value::Null => Vec::new(),
                other => vec![other.to_string()],
            },
        },
    };
    let codes: Vec<&str> = REASONS.iter().map(|(c, _)| *c).collect();
    let bad: Vec<String> = words.iter().filter(|w| !codes.contains(&w.as_str())).map(|w| crate::render::py_repr(&json!(w))).collect();
    if !bad.is_empty() {
        return Err(format!("{SETTING_BLOCKING} names {}; it takes only {}", bad.join(", "), codes.join(", ")));
    }
    Ok(words.into_iter().collect())
}

/// One seat's availability from the seat domain's facts (compose.py `_availability`).
fn availability(global_dir: &std::path::Path, seat: &str, record: Option<&SeatRecord>, now: f64) -> Availability {
    let input = Inputs { seat, record: record.map_or(RecordInput::Absent, RecordInput::Read), row_session: None };
    let reading = facts::read(&Loadout::new(global_dir), &input, now);
    from_facts(&reading.facts, &reading.facts.classify())
}

/// Whether the seat stands at a rest for pace: it answers a review it is asked for, and is offered none.
fn answers_only(facts: &state::Facts) -> bool { facts.details.get("paused").is_some_and(|why| fleetd_seats::wake::rest::says_answers(why)) }

fn from_facts(facts: &state::Facts, verdict: &state::Verdict) -> Availability {
    let word = |f: &Fact, w: &str| matches!(f, Fact::Word(x) if x == w);
    let reachable = if word(&facts.program, state::NOT_RUNNING)
        || [state::RETIRED, state::ARCHIVED, state::PAUSED, state::UNATTENDED, state::FROZEN, state::CUT_OFF, state::NOT_LISTENING].contains(&verdict.state)
    {
        Some(answers_only(facts) && verdict.state == state::PAUSED && !word(&facts.program, state::NOT_RUNNING))
    // Working returns before the classifier checks the listener: an armed waiter proves it can be reached, working alone proves nothing.
    } else if verdict.state == state::LISTENING || verdict.state == state::WORKING && word(&facts.listener, state::LISTENER_ARMED) {
        Some(true)
    } else {
        None
    };
    let turn = &facts.turn;
    let busy = if word(turn, state::TURN_MID) || word(turn, state::TURN_JAMMED) {
        Some(true)
    } else if state::ENDED_TURNS.iter().any(|t| word(turn, t)) {
        Some(false)
    } else {
        None
    };
    Availability { reachable, busy }
}

fn on_bench(team: Option<&str>, project: Option<&str>, loose: bool) -> bool {
    team.is_none() || project == team || (loose && project.is_none())
}

/// Whether an automatic route may ask `seat` for a review: the `reviews` trait of its row, its recorded role's, or the
/// default (fleetd_infra::role_traits; `rows` is [`Settings::role_traits`]). Off for one that plans only until its pool
/// refills, or whose work lies elsewhere; it still takes the asks that name it.
pub(crate) fn takes_reviews(rows: &[String], seat: &str, recorded: Option<&str>) -> bool {
    use fleetd_infra::role_traits::{Traits, REVIEWS};
    Traits::new(rows, seat, recorded).on(REVIEWS)
}

/// An authenticated preflight has a submitting author and an exact tip, not a
/// meld or a previous dispatch to infer them from. Use the same availability
/// and blocking policy as an invite, restricted to the author's own project.
pub struct LandBench {
    pub author_family: String,
    pub readers: Vec<(String, String, bool)>, // seat, family, busy
}

pub fn land_bench(settings: &Settings, readings: &[fleetd_seats::duty::SeatReading], author: &str, tip: &str,
                  held: &BTreeSet<String>) -> Result<LandBench, String> {
    let author = key(author).ok_or("unknown author")?;
    let mut records = BTreeMap::new();
    for reading in readings {
        let Some(name) = key(&reading.seat) else { continue };
        if records.insert(name, reading).is_some() { return Err("ambiguous seat records".into()); }
    }
    let (mine, _, _) = records.get(&author).and_then(|r| r.read.as_ref().ok()).ok_or("author record UNKNOWN")?;
    let team = mine.get("project").and_then(Value::as_str).filter(|p| !p.trim().is_empty()).ok_or("author project UNKNOWN")?;
    let author_family = fleetd_seats::seatwords::registered_family(&author, mine).ok_or("author family UNKNOWN")?.to_owned();
    let mut context = Context {
        row_id: tip.into(), project_id: Some(team.into()), author: Some(author.clone()),
        author_family: Some(author_family.clone()), contributors: Some(BTreeSet::from([author.clone()])),
        availability: BTreeMap::new(), blocking: Ok(blocking(settings)?),
    };
    let traits = settings.role_traits();
    let mut readers = Vec::new();
    for (name, reading) in records {
        let Ok((record, verdict, facts)) = &reading.read else { continue };
        if !takes_reviews(&traits, &name, record.get("role").and_then(Value::as_str)) { continue; }
        let Some(family) = fleetd_seats::seatwords::registered_family(&name, record) else { continue };
        if name == author || family == author_family || record.get("project").and_then(Value::as_str) != Some(team) { continue; }
        let mut available = from_facts(facts, verdict);
        if verdict.state == state::WORKING { available.busy = Some(true); }
        if available.reachable != Some(true) || answers_only(facts) { continue; }
        if held.contains(&name) { available.busy = Some(true); }
        context.availability.insert(name.clone(), available);
        if project(&name, Some(family), &context, tip)["state"] == "eligible" {
            readers.push((reading.seat.clone(), family.to_owned(), available.busy != Some(false)));
        }
    }
    Ok(LandBench { author_family, readers })
}

/// The review bench for one asker: each invited peer's eligibility for a tip (the closure `meld::answer` reads).
pub struct Bench<'a> {
    pub store: &'a ChatStore,
    pub settings: &'a Settings,
    pub asker: String,
    pub project_id: Option<String>,
}

impl Bench<'_> {
    fn record(&self, seat: &str) -> Option<SeatRecord> {
        let map = fleetd_seats::record::record_read(&self.store.global_dir, seat).ok().flatten()?;
        SeatRecord::from_bytes(&serde_json::to_vec(&Value::Object(map)).ok()?).ok()
    }

    fn loose(&self) -> bool {
        BENCH_INCLUDES_UNPROJECTED
    }

    fn context(&self, tip: &str, family: Option<&str>, availability: BTreeMap<String, Availability>) -> Context {
        let author = key(&self.asker);
        Context {
            row_id: tip.to_string(), project_id: self.project_id.clone(), author: author.clone(),
            author_family: family_word(family), contributors: Some(author.into_iter().collect()),
            availability, blocking: blocking(self.settings),
        }
    }

    /// {peer: {row, state, code, reason}} for an invite of `peers` to review `tip`.
    pub fn answer(&self, tip: &str, peers: &[String]) -> BTreeMap<String, Value> {
        fn project_of(rec: Option<&SeatRecord>) -> Option<&str> {
            rec.and_then(|r| r.project.as_deref()).filter(|p| !p.is_empty())
        }
        let now = crate::readop::now_epoch() as f64;
        let author_record = self.record(&self.asker);
        let team = project_of(author_record.as_ref());
        let loose = self.loose();
        let (mut available, mut records) = (BTreeMap::new(), BTreeMap::new());
        for peer in peers {
            let Some(k) = key(peer) else { continue };
            let record = self.record(peer);
            let project = project_of(record.as_ref());
            if record.is_some() && on_bench(team, project, loose) {
                available.insert(k, availability(&self.store.global_dir, peer, record.as_ref(), now));
            }
            records.insert(peer.clone(), record);
        }
        let context = self.context(tip, author_record.as_ref().and_then(|r| r.family.as_deref()), available);
        peers
            .iter()
            .map(|p| {
                let family = records.get(p).and_then(Option::as_ref).and_then(|r| r.family.as_deref());
                (p.clone(), project(p, family, &context, tip))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(available: &[(&str, Availability)], blocking: &[&str]) -> Context {
        Context {
            row_id: "t".into(),
            project_id: Some("p".into()),
            author: Some("author".into()),
            author_family: Some("claude".into()),
            contributors: Some(["author".to_string()].into()),
            availability: available.iter().map(|(s, a)| (s.to_string(), *a)).collect(),
            blocking: Ok(blocking.iter().map(|s| s.to_string()).collect()),
        }
    }

    #[test]
    fn only_a_message_that_opens_with_read_first_is_one() {
        for yes in ["READ FIRST, since it loosens a guard", "task/23850 READ FIRST: silent wrong path", "[ACT] @demo-seat READ FIRST: it deletes data"] {
            assert!(read_first(yes), "{yes}");
        }
        for no in ["Read 031517802e60 alongside preflight. This does not replace READ FIRST.", "Prior art, read first: task/4089", "read it", ""] {
            assert!(!read_first(no), "{no}");
        }
    }

    #[test]
    fn land_bench_requires_project_family_and_reachability() {
        let seat = |name: &str, team: &str, family: &str, word: &'static str| {
            let record = json!({"project":team,"family":family}).as_object().unwrap().clone();
            let verdict = state::Verdict { state: word, reason: String::new(), unresolved: None, seen: vec![] };
            fleetd_seats::duty::SeatReading { seat: name.into(), read: Ok((record, verdict, state::Facts::default())) }
        };
        let settings = Settings::new(&std::env::temp_dir().join(format!("land-bench-{}", std::process::id())));
        let rows = [seat("author", "p", "one", state::WORKING), seat("peer", "p", "two", state::LISTENING),
            seat("other", "q", "two", state::LISTENING), seat("same", "p", "ONE", state::LISTENING),
            seat("unbound", "p", "unbound", state::LISTENING),
            seat("unsure", "p", "unknown", state::LISTENING), seat("silent", "p", "two", state::WORKING)];
        assert!(land_bench(&settings, &rows, "unbound", "tip", &BTreeSet::new()).is_err());
        let bench = land_bench(&settings, &rows, "author", "tip", &BTreeSet::from(["peer".into()])).unwrap();
        assert_eq!(bench.readers, vec![("peer".into(), "two".into(), true)]);
        assert!(land_bench(&settings, &rows, "unsure", "tip", &BTreeSet::new()).is_err());
    }

    #[test]
    fn the_first_blocking_reason_wins_and_unknown_never_refuses() {
        let down = Availability { reachable: Some(false), busy: None };
        let up = Availability { reachable: Some(true), busy: Some(true) };
        let c = context(&[("gone", down), ("free", up)], &DEFAULT_BLOCKING);
        assert_eq!(project("gone", None, &c, "t")["state"], "unavailable");
        assert_eq!(project("author", None, &c, "t")["code"], "contributor");
        assert_eq!(project("nobody", None, &c, "t")["code"], "unknown-reachability");
        let free = project("free", Some("Claude"), &c, "t");
        assert_eq!(free["code"], "busy", "{free}");
        assert!(free["reason"].as_str().unwrap().starts_with(NOT_NOW));
        let fam = context(&[("free", Availability { reachable: Some(true), busy: Some(false) })], &DEFAULT_BLOCKING);
        assert_eq!(project("free", Some("claude"), &fam, "t")["reason"], "can take it; same AI family as this review's author (shown, not blocking: review.blocking_reasons)");
    }

    #[test]
    fn blocking_reasons_accepts_delta_override() {
        let dir = std::env::temp_dir().join(format!("review-blocking-delta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({"review.blocking_reasons": {"add": ["busy"], "drop": ["contributor"]}}).to_string(),
        )
        .unwrap();
        let got = blocking(&Settings::new(&dir)).expect("delta review.blocking_reasons must resolve");
        assert_eq!(got, BTreeSet::from(["unreachable".to_owned(), "busy".to_owned()]));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
