//! The order files of a standing process: what an order holds, the front's signature over it, handing one over and waiting for its answer, and the untaken, landed and behind bookkeeping beside the orders.

use super::keeper;
use super::next;
use super::next::folder_head;
use super::shared;
use fleetd_infra::crypto;
use fleetd_infra::fabhome;
use fleetd_land::desk;
use fleetd_land::desk::seat_of;
use fleetd_land::desk::Asked;
use fleetd_land::unread::Said as WhatOpened;
use fleetd_land::enter_merge::Merge;
use fleetd_land::enter_merge::Merger;
use fleetd_land::enter_merge::Repo;
use fleetd_land::enter_merge::Take;
use fleetd_land::kinds::Answer;
use fleetd_land::kinds::ChangeId;
use fleetd_land::kinds::Check;
use fleetd_land::kinds::Fault;
use fleetd_land::kinds::Oid;
use fleetd_land::kinds::Project;
use fleetd_land::kinds::TestId;
use fleetd_land::log::Entry;
use fleetd_land::log::Event;
use fleetd_land::log::Rows;
use fleetd_land::right::To;
use fleetd_land::seams::Time;
use fleetd_land::seams::Wall;
use fleetd_land::take_out::BORN_RED;
use fleetd_land::hands::Offer;
use fleetd_land::heads;
use fleetd_land::right;
use fleetd_land::words;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;
use super::stand::*;

/// One order, as its file holds it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Asks {
    Enter { project: String, asked: Asked },
    /// The same of a pull request. Its own order, so that a process that does not know requests takes it for no push. `asker`: who
    /// asks may by land.request_askers alone; a process that does not know the word judges the right to land, and refuses.
    Request { project: String, asked: Asked, #[serde(default, skip_serializing_if = "std::ops::Not::not")] asker: bool },
    Undo(desk::Undo),
    /// A distinct order: an older engine ignores extra fields on `undo` and would take it out without the hold.
    UndoReadFirst(desk::Undo),
    /// Drops an undo by name that is not out. Its own order, so that a process that does not know it takes it for no undo.
    Withdraw { project: String, name: String, by: String },
    /// Says that a refused change on `lane` is given up so nobody is rung about it any more.
    GiveUp { project: String, lane: String, by: String, why: String, is_lead: bool },
    Judge { project: String, name: String, by: String, right: bool, why: String },
    /// `by` has read exactly this commit.
    Read { project: String, tip: String, by: String, #[serde(default)] said: Option<WhatOpened>, #[serde(default, skip_serializing_if = "Option::is_none")] why: Option<String> },
    /// `by` says no to exactly this commit. Its own order, so that a process that does not know it takes it for no yes.
    No {
        project: String,
        tip: String,
        by: String,
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hand: Option<String>,
    },
    NotMine { project: String, tip: String, by: String, why: String },
    /// `by` claims the cure hand for findings on this commit (or asks who already holds it).
    Hand { project: String, tip: String, by: String },
    Retract { project: String, tip: String, by: String, why: String },
    /// `by` has read one area of the project whole, as it stands at this commit of main.
    Reread { project: String, area: String, commit: String, by: String },
    /// The first of these that nobody has in hand.
    Next { project: String, offers: Vec<Offer>, by: String, family: String, hold_ms: u64, #[serde(default)] more: bool },
    ReadAfter { project: String, change: Oid, commits: Vec<Oid>, by: String, family: String, fix: Option<Oid>, why: String },
    /// Whether this commit of that folder builds on main as it is now. Nothing lands and no row is written.
    Try { project: String, tip: Oid, from: PathBuf, by: String },
    /// Ask the engine to begin the next full round behind main now without waiting out `apart_ms`.
    Round { project: String, by: String },
}

impl Asks {
    pub(super) fn enter(project: String, asked: Asked, asker: bool) -> Self {
        if asked.request.is_some() { Self::Request { project, asked, asker } } else { Self::Enter { project, asked } }
    }

    pub(super) fn undo(undo: desk::Undo, read_first: bool) -> Self {
        if read_first { Self::UndoReadFirst(undo) } else { Self::Undo(undo) }
    }

    /// The change that is handed in, if one is.
    pub(super) fn change(&self) -> Option<&Asked> {
        if let Self::Enter { asked, .. } | Self::Request { asked, .. } = self { Some(asked) } else { None }
    }
}

/// What an order's file holds: an order the front signed after it proved the key of the one who asks, or one written by hand.
#[derive(Debug, Serialize, Deserialize)]
#[serde(untagged)]
// One order file is read at a time, on the ask that wrote it, and never held in bulk: the size the larger variant asks
// for is paid once per order. Boxing `Asks` would make the two halves of one file differ in cost for no gain.
#[allow(clippy::large_enum_variant, reason = "one order file at a time, never held in bulk")]
pub(super) enum Paper {
    Signed { signed: String, sig: String },
    Hand(Asks),
}

/// Signs with the key the front holds; the signature in hex.
pub type Seal = dyn Fn(&[u8]) -> Result<String, String> + Send + Sync;

/// Stands before every signed order, so that nothing else this key signs is ever one.
pub(super) const SEALED: &[u8] = b"fleet-land-order/1\n";

/// The front's own keys, public halves only, under the fleet home (fleetd-chat machinekey.rs).
pub(super) const KEYS: &str = "_global/fleetd-front/machine-keys.json";

/// What the front signs. The signature proves that the order came through the front, which proved the caller's key and
/// asked the right before it signed: an accident, a copied variable and a file written by hand do not pass. It does not
/// stop a program of this machine's user that sets out to take the key, or that writes a key of its own into `KEYS`.
/// Only a front under a user of its own would.
///
/// A signed order is served once: the process keeps the ids it has seen, and one older than anybody
/// waits for is refused, so a copy of the file brings no change back and takes none out later.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Signed {
    pub(super) id: String,
    pub(super) at_ms: u64,
    pub(super) ask: Asks,
}

/// Whether a key the front holds now signed this text.
pub(super) fn holds_now(home: &Path, text: &[u8], sig: &str) -> Result<bool, Fault> {
    let path = home.join(KEYS);
    let held = std::fs::read(&path).map_err(io(&path))?; // fail-open-allow: the error goes out with its path
    let keys: serde_json::Value = serde_json::from_slice(&held).map_err(|e| Fault(format!("{}: {e}", path.display())))?;
    let sig: Option<[u8; 64]> = crypto::hex_decode_lower(sig).and_then(|s| s.try_into().ok());
    let holds = |key: &serde_json::Value| {
        let public: Option<[u8; 32]> = key["pk_hex"].as_str().and_then(crypto::hex_decode_lower).and_then(|k| k.try_into().ok());
        key["state"] == "current" && public.zip(sig).is_some_and(|(public, sig)| crypto::ed25519_verify(&public, text, &sig))
    };
    Ok(keys["keys"].as_array().is_some_and(|keys| keys.iter().any(holds)))
}

/// Why no order that this front signs now would be taken. The text it signs for that has not [SEALED] before it, so it is none.
pub(crate) fn cannot_sign(home: &Path, seal: &Seal) -> Option<String> {
    let look = b"fleet-land-look/1\n";
    match seal(look).map_err(Fault).and_then(|sig| holds_now(home, look, &sig)) {
        Ok(true) => None,
        Ok(false) => Some(format!("the key it signs with is not a current one in {}", home.join(KEYS).display())),
        Err(Fault(why)) => Some(why),
    }
}

/// A signature of no key the front holds now is refused, and never taken for an order by hand.
pub(super) fn proven(home: &Path, signed: &str, sig: &str) -> Result<Signed, Fault> {
    if !holds_now(home, &[SEALED, signed.as_bytes()].concat(), sig)? {
        return Err(Fault("no key the front holds now signed this order. Next: ask again by fleet land".into()));
    }
    serde_json::from_str(signed).map_err(|e| Fault(format!("a signed order does not read: {e}")))
}

/// What a signed order, whose key the front proved, comes to at this time. One that is older than anybody waits is not served;
/// the seat in it stays, so its author hears so. One served already is refused.
pub(super) fn came(order: Signed, now_ms: u64, seen: &Mutex<HashSet<String>>) -> Result<Came, Fault> {
    if now_ms.abs_diff(order.at_ms) > PATIENCE.as_millis() as u64 {
        return Ok(Came::Expired(order.ask, format!("the order is of {}, longer ago than anybody waits. Next: ask again by fleet land", utc(order.at_ms))));
    }
    if !seen.lock().unwrap_or_else(PoisonError::into_inner).insert(order.id) {
        return Err(Fault("this order has been served already. Next: ask again by fleet land".into()));
    }
    Ok(Came::Order(order.ask, true))
}

/// The most folders a wrong `--area` is answered with.
pub(super) const AREAS_NAMED: usize = 20;

/// An area by the folder the project gives it, and the landing whose commit begins like this. A row about any other would count
/// for nothing, and nobody would know.
pub(super) fn area_at(rows: &[Entry], area: &str, commit: &str) -> Result<(String, Oid), Fault> {
    let landings = || rows.iter().rev().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None });
    let area = area.trim_end_matches('/');
    if !landings().any(|l| l.touched.parts.contains(area)) {
        // The folders that do count, the newest landing's first: `land heads` prints only the most owed one.
        let mut seen = HashSet::new();
        let known: Vec<&str> = landings().flat_map(|l| l.touched.parts.iter().map(String::as_str)).filter(|p| seen.insert(*p)).take(AREAS_NAMED).collect();
        return Err(Fault(format!("no change ever landed in an area {area:?}. Next: name a folder a change landed in; the latest: {}", known.join(", "))));
    }
    let at = landings().map(|l| &l.place.commit).find(|c| commit.len() >= 7 && c.as_str().starts_with(commit));
    let at = at.ok_or_else(|| Fault(format!("{commit:?} is the commit of no landing. Next: name the commit of main you read, 7 signs or more")))?;
    Ok((area.to_owned(), at.clone()))
}

/// Incrementally reads the compact lifecycle entries (`Asked`, `Landed`, `Refused`, `TakenOut`, rewritten `Through`)
/// of a land log through `fleetd_land::heads`'s shared incremental cache, avoiding duplicate full scans across
/// `fleet land heads`, `enter`, `undo`, `unread`, and `fleet q stack`.
pub(super) fn with_lifecycle<T>(path: &Path, strict: bool, f: impl FnOnce(&[Entry]) -> T) -> Result<T, Fault> {
    heads::with_lifecycle(path, strict, f)
}

/// Whether the author heard before this row that this landing of the change brought a test that was never green.
pub(super) fn told_born(rows: &[Entry], before: u64, change: &ChangeId) -> bool {
    let since = rows.iter().rev().filter(|e| e.seq < before).take_while(|e| !matches!(&e.event, Event::Landed(l) if l.change == *change && l.undoes.is_none()));
    since.into_iter().any(|e| matches!(&e.event, Event::Hunted { guilty: Some(c), why: Some(w), .. } if c == change && w.starts_with(BORN_RED)))
}

/// The open red of `test` that `first_red` began, as the log's own fold reads it; None once it is over. A red
/// whose `last_green` is none was never green on main: the log begins at the first change Fleet landed.
pub(super) fn open_red(rows: &[Entry], test: &TestId, first_red: &Oid) -> Option<heads::OpenRed> {
    let mut reds = heads::Reds::default();
    reds.read(rows);
    reds.open().into_iter().find(|r| r.test == *test && r.first_red == *first_red)
}

/// What the log proves of a never-green red's start, for the words that tell it. `last_green` none proves
/// only that the log holds no green: it begins at the first change Fleet landed, and the hunt asks the test
/// once on the commit before that change when it drops it untried (take_out's settle). `Some(true)`: it
/// failed there — red before Fleet. `Some(false)`: it passed — green before it. `None`: no answer — nothing
/// before the first change was tried.
pub(super) fn before_first(rows: &[Entry], test: &TestId) -> Option<bool> {
    let parent = rows.iter().find_map(|e| if let Event::Landed(l) = &e.event { Some(&l.place.parent) } else { None })?;
    let check = Check::Test(test.clone());
    let (mut failed, mut passed) = (false, false);
    for e in rows {
        match &e.event {
            Event::Answered(p) if p.check == check && p.place.commit == *parent => {
                failed |= p.answer == Answer::Failed;
                passed |= p.answer == Answer::Passed;
            }
            Event::PassedBatch(b) if b.place.commit == *parent && b.tests.iter().any(|t| t.test == *test) => passed = true,
            _ => {}
        }
    }
    failed.then_some(true).or_else(|| passed.then_some(false))
}

/// The clause that says when a never-green red began, no more than [before_first] proves.
pub(super) fn began(before: Option<bool>) -> &'static str {
    match before {
        Some(true) => "it was red before the first change Fleet landed",
        Some(false) => "it was green on the commit before the first change Fleet landed",
        None => "it was already red at the first change Fleet landed, and nothing before it was tried",
    }
}

/// Whether a process of its own takes the orders of this project. Then nobody else opens its log.
pub(super) fn takes_orders(home: &Path, name: &str) -> bool {
    has_file(home, name) || stood(home, name) || keeper::keeps(home, name)
}

/// In the orders of a project: an engine has stood for it. The folder alone does not say so, for the way in writes there too.
pub(super) const STOOD: &str = "engine";

pub(crate) fn stood(home: &Path, name: &str) -> bool {
    orders_of(home, name).join(STOOD).exists()
}

/// Whether the project has, or may have, a file of its own.
pub(super) fn has_file(home: &Path, name: &str) -> bool {
    !matches!(home.join(desk::DIR).join(format!("{name}.json")).try_exists(), Ok(false))
}

/// Hands the standing process an order in the name of the one whose key the front proved, and waits so long for its answer.
/// One that comes later is told to its author ([untaken]).
pub(super) fn hand_over(home: &Path, name: &str, ask: Asks, seal: &Seal, wait: Duration) -> Result<(bool, Vec<String>), Fault> {
    hand_over_out(home, name, ask, seal, wait, None)
}

pub(super) fn hand_over_taken(home: &Path, name: &str, ask: Asks, seal: &Seal, wait: Duration, taken: String) -> Result<(bool, Vec<String>), Fault> {
    hand_over_out(home, name, ask, seal, wait, Some(taken))
}

fn hand_over_out(home: &Path, name: &str, mut ask: Asks, seal: &Seal, wait: Duration, taken: Option<String>) -> Result<(bool, Vec<String>), Fault> {
    if let Asks::Undo(undo) | Asks::UndoReadFirst(undo) = &mut ask {
        let change = &mut undo.name;
        // One landing goes out, not whatever has the lane's name when the order is read.
        let commit = with_lifecycle(&desk::log_of(home, name), true, |rows| {
            let name = desk::full_name(rows, change)?;
            // One that came in through another has no commit of its own: the engine says so.
            if desk::only_through(rows, &name).is_some() {
                return Ok(Some(name));
            }
            desk::to_undo(rows, &name, Wall.now_ms()).map(|found| found.map(|(_, l)| l.place.commit.to_string()))
        })??;
        let Some(commit) = commit else { return Err(unnamed(change, name)) };
        *change = commit;
    }
    let tip = ask.change().map(|asked| (asked.tip.clone(), asked.author.clone()));
    // A try is told to nobody who no longer waits.
    let next = if matches!(ask, Asks::Try { .. }) {
        "Next: ask again. That is a new try, on main as it is then; this one's answer is told to nobody"
    } else {
        "The work goes on, and the answer, landed or refused, comes by itself: do not ask again. A helper that has seen none 10 minutes after it was given runs the same `fleet land enter` once: it joins this one, nothing is done twice"
    };
    let signed = serde_json::to_string(&Signed { id: next_id(), at_ms: Wall.now_ms(), ask }).map_err(|e| Fault(e.to_string()))?;
    let sig = seal(&[SEALED, signed.as_bytes()].concat()).map_err(|e| Fault(format!("the order was not signed: {e}")))?;
    let paper = Paper::Signed { signed, sig };
    if let Some(said) = waited(home, name, &paper, wait)? {
        return Ok((said.done, said.lines));
    }
    if let Some(taken) = taken {
        return Ok((true, vec![taken]));
    }
    let other = tip.and_then(|(tip, by)| carried(home, name, &tip, &by)).unwrap_or_default();
    Err(Fault(format!("{}{other}{}{next}", words::NOT_YET, waits_on(home, name, &paper))))
}

/// Whether `tip`, a commit of the folder `from` that may be on no branch, builds on main as it is now: asked by an order this
/// front signs, in the name of a seat that may land there and needs no key for it, as nothing lands. A fault is no answer.
pub fn try_out(home: &Path, name: &str, by: &str, (from, tip): (&Path, &Oid), seal: &Seal, wait: Duration) -> Result<words::Tried, Fault> {
    let ask = Asks::Try { project: name.to_owned(), tip: tip.clone(), from: from.to_owned(), by: by.to_owned() };
    hand_over(home, name, ask, seal, wait).map(|(_, lines)| words::read_tried(lines.first().map_or("", String::as_str)))
}

/// Says that somebody else has handed in this very commit, and no answer to it is in the log.
pub(super) fn carried(home: &Path, name: &str, tip: &Oid, by: &str) -> Option<String> {
    let open = with_lifecycle(&desk::log_of(home, name), true, desk::open).ok()?; // fail-open-allow: it only adds a word to an answer that says to wait
    let c = open.iter().find(|c| c.tip == *tip && seat_of(&c.author) != by)?;
    Some(format!("another hand already carries this commit: {} by {}. ", c.id.0, c.author))
}

/// The answer beside it.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Said {
    pub(super) done: bool,
    pub(super) lines: Vec<String>,
}

impl Said {
    /// It waits for the push check to read, and goes on by itself: neither a no nor the end.
    pub(super) fn waits(&self) -> bool {
        !self.done && self.lines.first().is_some_and(|l| l.starts_with(words::BLIND))
    }
}

/// What an answer's file holds. `to` is a seat that is told in the project's room when nobody takes the file.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Heard {
    #[serde(flatten)]
    pub(super) said: Said,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) to: Option<Whose>,
}

/// The seat, and what it asked about: two answers to the same question are one word to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Whose {
    pub(super) seat: String,
    pub(super) about: String,
}

/// Whose key the front proved for this order. One by hand is waited for by its shell.
pub(super) fn whose(ask: &Result<Came, Fault>) -> Option<Whose> {
    let (seat, about) = match ask {
        // The front proved the key before the age was read, so the seat in it is the one that asked.
        Ok(Came::Expired(ask, _)) => return whose(&Ok(Came::Order(ask.clone(), true))),
        Ok(Came::Order(Asks::Enter { asked, .. } | Asks::Request { asked, .. }, true)) => (asked.by(), asked.tip.to_string()),
        Ok(Came::Again(asked)) if seat_of(asked.by()) == asked.by() => (asked.by(), asked.tip.to_string()),
        Ok(Came::Order(Asks::Undo(undo) | Asks::UndoReadFirst(undo), true)) => (undo.by.as_str(), format!("undo {}", undo.name)),
        Ok(Came::Order(Asks::Withdraw { name, by, .. }, true)) => (by.as_str(), format!("withdraw the undo of {name}")),
        Ok(Came::Order(Asks::GiveUp { lane, by, .. }, true)) => (by.as_str(), format!("give up {lane}")),
        Ok(Came::Order(Asks::Read { tip, by, .. }, true)) => (by.as_str(), format!("read {tip}")),
        Ok(Came::Order(Asks::No { tip, by, .. }, true)) => (by.as_str(), format!("read {tip} --no")),
        Ok(Came::Order(Asks::NotMine { tip, by, .. }, true)) => (by.as_str(), format!("read {tip} --not-mine")),
        Ok(Came::Order(Asks::Hand { tip, by, .. }, true)) => (by.as_str(), format!("read {tip} --hand")),
        Ok(Came::Order(Asks::Retract { tip, by, .. }, true)) => (by.as_str(), format!("read {tip} --retract")),
        Ok(Came::Order(Asks::Reread { area, commit, by, .. }, true)) => (by.as_str(), format!("read {area} whole at {commit}")),
        Ok(Came::Order(Asks::Round { by, .. }, true)) => (by.as_str(), "round".into()),
        _ => return None,
    };
    (!seat.is_empty()).then(|| Whose { seat: seat.to_owned(), about })
}

/// Whoever waits for an answer looks every [LOOK]. One that lies there so long has nobody.
pub(super) const UNTAKEN: Duration = Duration::from_secs(10);

/// Whether nobody has taken this answer for so long.
pub(super) fn lies(said: &Path) -> bool {
    said.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|a| a > UNTAKEN))
}

/// An answer that nobody waits for any more, for the project's room. Its file goes when the room has it.
pub(super) struct Untaken {
    pub(super) project: String,
    pub(super) row: String,
    pub(super) key: String,
    pub(super) receipt: bool,
    pub(super) to: Whose,
    pub(super) name: String,
    /// One question asked again and again has as many answers, and is told once, when all of them lie there.
    pub(super) files: Vec<PathBuf>,
    /// The seat and the helper of it that handed the change in: told in place of the room.
    pub(super) helper: Option<(String, String)>,
}

impl Untaken {
    /// Stable key for the helper's `.line`/`.heard` file: twin refusals of the same commit share `to.about`
    /// even when a newer `.said` file changes `self.key`.
    pub(super) fn helper_key(&self) -> String {
        if self.to.about.is_empty() { self.key.clone() } else { format!("land-told/{}/{}", self.project, self.to.about) }
    }
}

/// So long an answer waits for a call of the helper that handed in.
pub(super) const HELPER_HEARS: Duration = Duration::from_secs(300);

pub(super) fn helper_record(home: &Path, project: &str, tip: &str) -> PathBuf {
    home.join(desk::DIR).join(format!("{project}.helpers")).join(tip)
}

/// Which helper handed this commit in last; none: the seat itself, or one that nothing names.
pub(super) fn keep_helper(home: &Path, project: &str, tip: &str, helper: Option<&str>) {
    let file = helper_record(home, project, tip);
    let Some(helper) = helper else {
        let _ = std::fs::remove_file(file); // fail-open-allow: there is mostly none
        return;
    };
    // One a day old is past: every answer comes within [NEWS].
    let old = |p: &PathBuf| p.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|a| a > Duration::from_secs(86_400)));
    file.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten().map(|e| e.path()).filter(old).for_each(|p| drop(std::fs::remove_file(p))); // fail-open-allow: tried again at the next hand-in
    let kept = file.parent().map(std::fs::create_dir_all).and_then(Result::ok).and_then(|()| shared::publish_state(&file, helper.as_bytes()).ok());
    if kept.is_none() {
        eprintln!("{}: the answer goes to the seat", file.display());
    }
}

pub(super) fn helper_of(home: &Path, project: &str, tip: &str) -> Option<String> {
    let read = std::fs::read_to_string(helper_record(home, project, tip)).ok(); // fail-open-allow: none, or unread: the seat is told
    read.filter(|h| !h.is_empty())
}

/// A change that is on main, for the front to close the room's open [ACT] rows of its lane. Its file goes when they are.
pub(super) struct Landeds {
    pub(super) project: String,
    pub(super) lane: String,
    pub(super) sha: String,
    pub(super) by: String,
    pub(super) file: PathBuf,
}

/// A change of `lane` is on main at `sha`: a `landed-<id>` file in the project's orders dir, which the front's
/// land-told pass drains into the close of the room's open [ACT] rows of that lane. Written whole or not at all.
pub(super) fn note_landed(orders: &Path, lane: &str, sha: &str, by: &str, tip: &str) -> Result<(), String> {
    let _ = std::fs::create_dir_all(orders); // fail-open-allow: a project no standing process ever served has none yet
    let id = next_id();
    let there = orders.join(format!("landed-{id}"));
    serde_json::to_vec(&serde_json::json!({"lane": lane, "sha": sha, "by": seat_of(by), "tip": tip}))
        .map_err(|e| e.to_string())
        .and_then(|t| shared::publish_state(&there, &t).map_err(|e| e.to_string()))
}

/// A line of the front's own look for a change's author, else for whoever leads the land of the project, on the road of
/// every answer ([untaken]). `name` is its file's once: the room takes the same one a second time as none.
pub(crate) fn tell_from_here(home: &Path, project: &str, author: Option<&str>, name: String, line: &str) -> Result<(), String> {
    let seat = author.and_then(|a| active(home, a).map(str::to_owned)).or_else(|| lead_of(home, project)).unwrap_or_else(|| project.to_owned());
    let orders = orders_of(home, project);
    let _ = std::fs::create_dir_all(&orders); // fail-open-allow: the write below says it
    let there = orders.join(format!("{name}.said"));
    let heard = Heard { said: Said { done: false, lines: vec![line.replace('@', "(at)")] }, to: Some(Whose { seat, about: name }) };
    serde_json::to_vec(&heard).map_err(|e| e.to_string()).and_then(|t| shared::publish_state(&there, &t).map_err(|e| format!("{}: {e}", there.display())))
}

/// The seat of this author, where it is an active one of the fleet.
pub(super) fn active<'a>(home: &Path, author: &'a str) -> Option<&'a str> {
    let seat = seat_of(author);
    with_facts(home, |facts| super::alone::is_seat_active(facts.global, seat) && right::family_of(seat, facts).is_some()).then_some(seat)
}

/// Who leads the land of this project.
pub(super) fn lead_of(home: &Path, project: &str) -> Option<String> {
    let root = with_facts(home, |facts| right::checkout(project, facts)).ok()?;
    super::lead::land_told(home, &fabhome::beside(home), &root)
}

/// What the standing process said landed: one file a landing, named `landed-<id>` in the project's orders.
#[derive(Deserialize)]
pub(super) struct LandedFile {
    pub(super) lane: String,
    pub(super) sha: String,
    #[serde(default)]
    pub(super) by: String,
    #[serde(default)]
    pub(super) tip: String,
}

/// Every landed change no front pass has closed its [ACT] rows for yet, project by project. A marker waits out UNTAKEN
/// first, so the refusal rows it closes — told only once their answers lie that long — are in the room before it is read.
pub(super) fn landed(home: &Path) -> Vec<Landeds> {
    let listed = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    let mut found = Vec::new();
    for (project, orders) in orders_dirs(home) {
        for file in listed(&orders).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("landed-") && !n.ends_with(".new"))) {
            if !lies(&file) { continue }
            let read = || serde_json::from_slice::<LandedFile>(&std::fs::read(&file).ok()?).ok(); // fail-open-allow: gone or half written, and looked at again
            let Some(LandedFile { lane, sha, by, .. }) = read() else { continue };
            found.push(Landeds { project: project.clone(), lane, sha, by, file });
        }
    }
    found
}

pub(super) const TOGETHER: Duration = Duration::from_secs(20);

/// So many landings a line names by name; the rest go as a count, for a session shows about 170 letters of a row.
pub(super) const NAMED_IN_A_LINE: usize = 6;

/// The line for each author of landings no line has told him of (`told-` markers), once the first of them lay [TOGETHER].
/// The room's long rows name their author and address nobody, so no session heard them: of 51 landings of one seat, 4.
pub(super) fn to_authors(home: &Path) -> Vec<Untaken> {
    let listed = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    let mut found = Vec::new();
    for (project, orders) in orders_dirs(home) {
        let mut by = std::collections::BTreeMap::<(String, Option<String>, Option<String>), Vec<(PathBuf, LandedFile)>>::new();
        for file in listed(&orders).filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("told-"))) {
            let read = std::fs::read(&file).ok().and_then(|t| serde_json::from_slice::<LandedFile>(&t).ok()); // fail-open-allow: gone, and looked at again
            if let Some(one) = read {
                let helper = helper_of(home, &project, &one.tip);
                let each = helper.is_some().then(|| one.sha.clone());
                by.entry((one.by.clone(), helper, each)).or_default().push((file, one));
            }
        }
        for ((seat, helper, _), mut all) in by {
            if !all.iter().any(|(f, _)| f.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|a| a > TOGETHER))) {
                continue;
            }
            all.sort_by(|a, b| a.0.cmp(&b.0));
            let mut seen = std::collections::BTreeSet::new();
            let named: Vec<String> = all.iter().filter(|(_, l)| seen.insert(l.sha.as_str())).map(|(_, l)| format!("{} as {}", l.lane.rsplit('/').next().unwrap_or(&l.lane), l.sha.get(..12).unwrap_or(&l.sha))).collect();
            let what = match named.len() {
                0 => String::new(),
                n if n <= NAMED_IN_A_LINE => named.join(", "),
                n => format!("{} and {} more (fleet q lands {project})", named[..NAMED_IN_A_LINE].join(", "), n - NAMED_IN_A_LINE),
            };
            let behind = if seen.len() == 1 { "its tests run behind it" } else { "their tests run behind them" };
            found.push(Untaken {
                project: project.clone(),
                row: format!("@{seat} {}{what}, {behind}", fleetd_chat::deliverable::LANDED_LEAD),
                key: format!("land-author/{project}/{seat}/{}", &crypto::sha256_hex(what.as_bytes())[..16]),
                receipt: true,
                helper: helper.map(|h| (seat.clone(), h)),
                to: Whose { seat, about: String::new() },
                name: String::new(),
                files: all.into_iter().map(|(f, _)| f).collect(),
            });
        }
    }
    found
}

/// A shared folder that has not reached main since a landing of its project: `<project>.follow` beside the orders,
/// there until the folder is on main.
#[derive(Default, Serialize, Deserialize)]
pub(super) struct Behind {
    /// Times it was asked since the last landing.
    pub(super) tries: u32,
    /// Not asked before this.
    pub(super) next_s: f64,
    /// Since when main could not be fetched, or a git lock stands there.
    pub(super) failing_since_s: Option<f64>,
    /// The key of the last row the room has of it.
    pub(super) told: String,
}

pub(super) fn behind_file(home: &Path, project: &str) -> PathBuf {
    home.join(desk::DIR).join(format!("{project}.follow"))
}

/// Every folder that is still to follow. One whose file does not read is asked as a new one.
pub(super) fn behind(home: &Path) -> Vec<(String, Behind)> {
    let files = std::fs::read_dir(home.join(desk::DIR)).into_iter().flatten().flatten().map(|e| e.path());
    files
        .filter(|p| p.extension().is_some_and(|x| x == "follow"))
        .filter_map(|p| {
            let read = std::fs::read(&p).ok().and_then(|t| serde_json::from_slice(&t).ok()); // fail-open-allow: asked again from the start
            Some((p.file_stem()?.to_str()?.to_owned(), read.unwrap_or_default()))
        })
        .collect()
}

pub(super) fn keep_behind(home: &Path, project: &str, behind: &Behind) -> Result<(), String> {
    let file = behind_file(home, project);
    serde_json::to_vec(behind).map_err(|e| e.to_string()).and_then(|t| shared::publish_state(&file, &t).map_err(|e| format!("{}: {e}", file.display())))
}

/// Something landed: the folder is asked now, and what its room heard and since when it fails stay.
pub(super) fn follow_now(home: &Path, project: &str) -> Result<(), String> {
    let kept = std::fs::read(behind_file(home, project)).ok().and_then(|t| serde_json::from_slice::<Behind>(&t).ok()); // fail-open-allow: none yet
    keep_behind(home, project, &Behind { tries: 0, next_s: 0.0, ..kept.unwrap_or_default() })
}

pub(super) fn caught_up(home: &Path, project: &str) {
    let _ = std::fs::remove_file(behind_file(home, project)); // fail-open-allow: one that stays is asked once more
}

pub(super) fn red_ask_file(home: &Path, project: &str) -> PathBuf {
    home.join(desk::DIR).join(format!("{project}.redask"))
}

pub(super) fn red_ask_seen(home: &Path, project: &str) -> Option<String> {
    // fail-open-allow: a marker that cannot be read says nothing, so the room is looked at again
    std::fs::read(red_ask_file(home, project)).ok().map(|t| String::from_utf8_lossy(&t).trim().to_owned()).filter(|s| !s.is_empty())
}

pub(super) fn keep_red_ask(home: &Path, project: &str, seen: &str) {
    // fail-open-allow: a marker that stays is looked at once more, and none at all is looked at too
    let _ = std::fs::write(red_ask_file(home, project), seen);
}

/// What lay longer than this is no news: the front was away, or its author has asked again long ago.
pub(super) const NEWS: Duration = Duration::from_secs(1800);

/// Every project's orders folder of the landing processes, with the project's name.
pub(super) fn orders_dirs(home: &Path) -> impl Iterator<Item = (String, PathBuf)> {
    let dirs = std::fs::read_dir(home.join(desk::DIR)).into_iter().flatten().flatten().map(|e| e.path());
    dirs.filter(|p| p.extension().is_some_and(|x| x == "orders")).filter_map(|p| Some((p.file_stem()?.to_str()?.to_owned(), p)))
}

/// Whether the author's own line names this landed commit anyway ([to_authors]): a `told-` marker stays until that line is
/// told, so the long answer beside it would be the same news twice. A `landed-` one is not decided yet. None: no marker.
fn named_to_author(orders: &Path, sha: &str) -> Option<bool> {
    let names = std::fs::read_dir(orders).into_iter().flatten().flatten().map(|e| e.path());
    let marks = names.filter_map(|p| match p.file_name()?.to_str()? {
        n if n.starts_with("told-") => Some((true, p)),
        n if n.starts_with("landed-") && !n.ends_with(".new") => Some((false, p)),
        _ => None,
    });
    let here = |p: &Path| std::fs::read(p).ok().and_then(|t| serde_json::from_slice::<LandedFile>(&t).ok()).is_some_and(|l| l.sha == sha); // fail-open-allow: unread names nothing, and the long answer goes
    marks.filter(|(_, p)| here(p)).map(|(told, _)| told).max()
}

/// A no wakes its author; that a change landed after all is a plain row, where no line of his own names it.
pub(super) fn untaken(home: &Path) -> Vec<Untaken> {
    let listed = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    let mut found = Vec::new();
    for (project, orders) in orders_dirs(home) {
        for file in listed(&orders).filter(|p| p.extension().is_some_and(|x| x == "said")) {
            if file.metadata().and_then(|m| m.modified()).is_ok_and(|at| at.elapsed().is_ok_and(|a| a > NEWS)) {
                let _ = std::fs::remove_file(&file); // fail-open-allow: looked at again
                continue;
            }
            let read = || serde_json::from_slice::<Heard>(&std::fs::read(&file).ok()?).ok(); // fail-open-allow: gone or half written, and looked at again
            let Some((Heard { said, to: Some(to) }, name)) = read().zip(file.file_stem()) else { continue };
            let landed = said.lines.iter().filter(|_| said.done).find_map(|l| l.strip_prefix("landed ")?.split(' ').next());
            match landed.and_then(|sha| named_to_author(&orders, sha)) {
                Some(true) => {
                    let _ = std::fs::remove_file(&file); // fail-open-allow: looked at again
                    continue;
                }
                Some(false) => continue,
                None => {}
            }
            let name = name.to_string_lossy().into_owned();
            let twin = found.iter().position(|u: &Untaken| u.project == project && u.to == to);
            let mut files = vec![file];
            if let Some(at) = twin {
                if found[at].name > name {
                    found[at].files.append(&mut files);
                    continue;
                }
                files.append(&mut found.swap_remove(at).files);
            }
            let (seat, text) = (&to.seat, said.lines.join("\n"));
            let receipt = said.done || said.waits();
            let row = if receipt { format!("fleet land, {project}, for {seat}: {text}") } else { format!("[ACT] @{seat} fleet land, {project}: {text}") };
            let helper = helper_of(home, &project, &to.about).map(|h| (to.seat.clone(), h));
            found.push(Untaken { project: project.clone(), row, key: format!("land-told/{project}/{name}"), receipt, to, name, files, helper });
        }
    }
    found.retain(|u| u.files.iter().all(|f| lies(f)));
    found
}

/// The words of a line without its options: before a lone `--`, a word that begins with two dashes is an option and never
/// text. The second says that the one the verb has was there. None: there is one that it has not.
pub(super) fn plain<'a>(words: &[&'a str], has: Option<&str>) -> Option<(Vec<&'a str>, bool)> {
    let at = words.iter().position(|w| *w == "--").unwrap_or(words.len());
    let (mut left, mut found) = (Vec::new(), false);
    for &word in &words[..at] {
        match word.starts_with("--") {
            false => left.push(word),
            true if Some(word) == has => found = true,
            true => return None,
        }
    }
    left.extend(words.iter().skip(at + 1));
    Some((left, found))
}

/// Strips `--preview` and `--read-first` options before a lone `--`; refuses any other `--` option.
pub(super) fn plain_undo<'a>(words: &[&'a str]) -> Option<(Vec<&'a str>, bool, bool)> {
    let at = words.iter().position(|w| *w == "--").unwrap_or(words.len());
    let (mut left, mut preview, mut read_first) = (Vec::new(), false, false);
    for &word in &words[..at] {
        match word {
            "--preview" => preview = true,
            "--read-first" => read_first = true,
            w if w.starts_with("--") => return None,
            w => left.push(w),
        }
    }
    left.extend(words.iter().skip(at + 1));
    Some((left, preview, read_first))
}

/// The free text at the end of a line. None: there is none, or a word of it is an option.
pub(super) fn reason(words: &[&str]) -> Option<String> {
    plain(words, None).map(|(words, _)| words.join(" ")).filter(|text| !text.is_empty())
}

/// What an undo of `name` would take out. It reads the log, the project's main and its store: nothing is ordered, no row
/// is written and main is not pushed to.
pub(super) fn preview(home: &Path, project: &Project, name: &str) -> Result<Vec<String>, Fault> {
    let rows = with_lifecycle(&desk::log_of(home, &project.name), true, <[Entry]>::to_vec)?;
    let name = &desk::full_name(&rows, name)?;
    match desk::only_through(&rows, name) {
        Some((by, None)) => return Err(Fault(words::say_through(name, &by))),
        Some((by, Some(out))) => return Ok(vec![words::say_gone(name, &by, &out)]),
        None => {}
    }
    let Some((at, one)) = desk::to_undo(&rows, name, Wall.now_ms())? else { return Err(unnamed(name, &project.name)) };
    let out = |from: usize, id: &ChangeId| rows[from..].iter().find_map(|e| match &e.event {
        Event::TakenOut { change, commit, .. } if change == id => Some(commit),
        _ => None,
    });
    if let Some(commit) = out(at, &one.change) {
        return Ok(vec![format!("out of main already: {} by {commit}", one.change.0)]);
    }
    let short = |commit: &Oid| commit.as_str()[..12].to_owned();
    let paths = |all: Vec<&String>| {
        let more = if all.len() > 10 { " ..." } else { "" };
        let shown: Vec<&str> = all.iter().take(10).map(|p| p.as_str()).collect();
        format!("{} file{}: {}{more}", all.len(), if all.len() == 1 { "" } else { "s" }, shown.join(" "))
    };
    let mut lines = vec![
        format!("preview, nothing changed: undo would take {} ({}) by {} out of {} of {}", one.change.0, short(&one.place.commit), one.author, project.trunk, project.name),
        paths(one.touched.paths.iter().collect()),
    ];
    let before = lines.len();
    for (from, e) in rows.iter().enumerate().skip(at + 1) {
        let Event::Landed(later) = &e.event else { continue };
        let shared: Vec<&String> = one.touched.paths.intersection(&later.touched.paths).collect();
        if later.undoes.is_none() && !shared.is_empty() && out(from, &later.change).is_none() {
            lines.push(format!("landed after it on the same files: {} by {} ({}), {}", later.change.0, later.author, short(&later.place.commit), paths(shared)));
        }
    }
    if lines.len() == before {
        lines.push("landed after it on the same files: nothing by this system".into());
    }
    // Main as it stands; where this store has not got that commit (a push beside the engine), as the log last has it.
    let store = desk::store_of(home, &project.name);
    let ask = |args: &[&str]| super::git::run(&store, args, PREVIEW_LOOK, &[]);
    let there = ask(&["ls-remote", &project.url, &format!("refs/heads/{}", project.trunk)]);
    let there = there.out.split_whitespace().next().filter(|head| there.ok() && ask(&["cat-file", "-e", &format!("{head}^{{commit}}")]).ok());
    let (head, seen) = match there.and_then(|head| Oid::try_from(head.to_owned()).ok()) {
        Some(head) => (head, ""),
        None => {
            let last = rows.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { Some(l.place.commit.clone()) } else { None });
            (last.unwrap_or_else(|| one.place.commit.clone()), " (main as the log last has it, which may be behind)")
        }
    };
    let git = Merger::new(Repo { store: store.join(".git"), remote: None, trunk: project.trunk.clone(), joins: project.joins.clone(), name: "landing".into(), email: "landing@localhost".into(), swaps: 1, guard: None });
    let take = Take { tip: one.place.parent.clone(), over: Some(one.place.commit.clone()), joins_history: false, message: format!("a look at taking out {}", one.change.0) };
    let on = format!("on {} at {}{seen}", project.trunk, short(&head));
    lines.push(match git.merge(&head, &take) {
        Merge::Clean(_) => format!("the revert applies cleanly {on}"),
        Merge::Conflict(clashes) => format!("the revert does NOT apply cleanly {on}: it clashes in {}", paths(clashes.keys().collect())),
        Merge::AlreadyIn => format!("nothing of it is left {on}"),
        Merge::Unknown(why) => format!("whether the revert applies cleanly {on} is not known: {why}"),
    });
    Ok(lines)
}

/// Asks the right first, then hands the change over.
pub(super) fn enter(home: &Path, name: &str, dir: &Path) -> Result<Said, Fault> {
    let kept = kept(home, name)?;
    let dir = std::fs::canonicalize(dir).map_err(io(dir))?;
    let (entry, family) = if rehearsal(home, &kept.project) {
        let own = right::Entry { project: Some(name.into()), root: dir.clone(), lane: dir, remote: "origin".into(), branch: kept.project.trunk.clone(), url: kept.project.url.clone(), handed_row: None };
        (own, None)
    } else {
        if let Some(said) = next::off(&settings(home), name)? {
            return Err(Fault(said));
        }
        let seat = seat(home);
        let entry = judged(To::Land, home, &kept.project, &seat, &dir)?;
        (entry, with_facts(home, |facts| right::family_of(&seat, facts)))
    };
    let (branch, place, loose) = folder_head(&entry)?;
    for note in super::handed_in::ask(&home.join("_global"), &entry, &kept.project, &branch, &place, None, None)? {
        eprintln!("{note}");
    }
    if let Some(loose) = loose {
        eprintln!("{loose}");
    }
    let asked = Asked { from: entry.lane, branch, tip: place.commit, base: place.parent, author: seat(home), author_family: family.unwrap_or_else(|| "unknown".into()), message: None, because: None, request: None, read_first: false, reader: None };
    order(home, name, &Paper::Hand(Asks::Enter { project: name.into(), asked }), PATIENCE)
}

/// How long an order is waited for. It stays, and is answered, when nobody waits any more.
pub(super) const PATIENCE: Duration = Duration::from_secs(3600);

pub(super) const LOOK: Duration = Duration::from_millis(300);

/// A swap of the program leaves no process for some seconds. One that wrote so lately is being started again.
pub(super) const STARTED_AGAIN: Duration = Duration::from_secs(120);

/// Whether the process of this log wrote a row, or what waits ([desk::NOW]), within [STARTED_AGAIN].
pub(super) fn wrote_lately(log: &Path, orders: &Path) -> bool {
    [log.to_owned(), orders.join(desk::NOW)].iter().any(|file| {
        let age = std::fs::metadata(file).and_then(|m| m.modified()).ok().and_then(|at| at.elapsed().ok()); // fail-open-allow: only the words of a wait
        age.is_some_and(|age| age < STARTED_AGAIN)
    })
}

/// How often the log is asked for changes whose author must hear of them, and how far back a new process begins.
pub(super) const OUTS: Duration = Duration::from_secs(2);

pub(super) const TOLD_MS: u64 = 600_000;

/// So long the log may be held when this process starts. Then another one stands.
pub(super) const LOG_HELD_MS: u64 = 15_000;

pub(super) fn unnamed(change: &str, project: &str) -> Fault {
    Fault(format!("{change} names no single change that landed by this system. Next: fleet land heads {project}"))
}

/// One front asks for many at once.
pub(super) fn next_id() -> String {
    static NTH: AtomicU64 = AtomicU64::new(0);
    format!("{}-{}-{}", Wall.now_ms(), std::process::id(), NTH.fetch_add(1, Ordering::Relaxed))
}

/// What the change of this order waits for now.
pub(super) fn waits_on(home: &Path, name: &str, paper: &Paper) -> String {
    waits(home, name, paper).map_or(String::new(), |what| what + ". ")
}

/// Only a failed signed order can carry this diagnostic from proven. The expected variants
/// identify Asks, not an enum inside the order. Other answers can quote the same words.
pub(super) fn unknown_word(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("not done: a signed order does not read: unknown variant ")?;
    let (quoted, _) = rest.split_once(", expected one of `enter`, ")?;
    let quote = quoted.chars().next()?;
    let word = quoted.strip_prefix(quote)?.strip_suffix(quote)?;
    (matches!(quote, '`' | '\'' | '"') && !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then_some(word)
}

/// A new order cannot be sent to an older engine. A plain read is a vote, not a claim.
pub(super) fn older_engine(mut said: Said) -> Said {
    let (false, [line]) = (said.done, said.lines.as_mut_slice()) else { return said };
    if let Some(word) = unknown_word(line) {
        let advice = match word {
            "hand" => ". No claim was made. Coordinate with the author and wait for the engine upgrade to claim the cure.",
            _ => "",
        };
        *line = format!("the running engine is older than the word {word}; it comes with the engine's next program{advice}");
    }
    said
}

pub(super) fn waits(home: &Path, name: &str, paper: &Paper) -> Option<String> {
    let ask = match paper {
        Paper::Signed { signed, .. } => serde_json::from_str::<Signed>(signed).ok()?.ask, // fail-open-allow: only the words of a wait
        Paper::Hand(ask) => ask.clone(),
    };
    let asked = ask.change()?;
    let id = with_lifecycle(&desk::log_of(home, name), false, |rows| {
        rows.iter().rev().find_map(|e| if let Event::Asked(c) = &e.event { (c.tip == asked.tip).then(|| c.id.clone()) } else { None })
    }).ok()?; // fail-open-allow: only the words of a wait
    let now = desk::waits_on(&desk::log_of(home, name));
    Some(match id.as_ref().and_then(|id| desk::waits_word(&now, &id.0, Wall.now_ms())) {
        Some(what) => what,
        None if id.is_some() => "it is being merged with main".into(),
        None => "the process has not begun with it".into(),
    })
}

pub(super) fn order(home: &Path, name: &str, paper: &Paper, wait: Duration) -> Result<Said, Fault> {
    waited(home, name, paper, wait)?.ok_or_else(|| Fault(format!("{}{}The order stands. Next: ask the same again, it gets that answer", words::NOT_YET, waits_on(home, name, paper))))
}

/// None: the answer is not there yet, and the order stands.
pub(super) fn waited(home: &Path, name: &str, paper: &Paper, wait: Duration) -> Result<Option<Said>, Fault> {
    waited_while(home, name, paper, wait, STARTED_AGAIN)
}

/// How often a wait looks whether a process still stands.
pub(super) const STANDS_EVERY: Duration = Duration::from_secs(5);

/// [waited] that ends once no process has stood for "gone" at a stretch: an engine that died is not waited for.
pub(super) fn waited_while(home: &Path, name: &str, paper: &Paper, wait: Duration, gone: Duration) -> Result<Option<Said>, Fault> {
    let dir = orders_of(home, name);
    std::fs::create_dir_all(&dir).map_err(io(&dir))?;
    let id = next_id();
    let (asked, said) = (dir.join(format!("{id}.order")), dir.join(format!("{id}.said")));
    let text = serde_json::to_vec(paper).map_err(|e| Fault(e.to_string()))?;
    shared::publish_state(&asked, &text).map_err(io(&asked))?;
    let log = desk::log_of(home, name);
    // Read before the lock is probed, for the probe makes a log that is not there.
    let started_again = wrote_lately(&log, &dir);
    let idle = match Rows::lock_free(&log) {
        false => String::new(),
        // What ended twice the same way is not "being started again".
        true if started_again && keeper::broken(home, name).is_none() => format!("the landing process of {name} is being started again: the order waits in {}, and nothing is to be done. ", asked.display()),
        true => match keeper::comes_back(home, name) {
            Some(said) => format!("the order waits in {}; {said}. ", asked.display()),
            None => format!("no process stands for {name}: the order waits in {}. ", asked.display()),
        },
    };
    let tell = || keeper::comes_back(home, name).unwrap_or_else(|| "Next: tell the seat that keeps the landing process".into());
    eprint!("{idle}");
    let from = Instant::now();
    let (mut free_since, mut looked) = ((!idle.is_empty()).then_some(from), from);
    while from.elapsed() < wait {
        if looked.elapsed() >= gone.min(STANDS_EVERY) {
            looked = Instant::now();
            free_since = Rows::lock_free(&log).then(|| free_since.unwrap_or(looked));
            if free_since.is_some_and(|since| since.elapsed() >= gone) {
                let (s, at) = (gone.as_secs(), asked.display());
                return Err(Fault(format!("{}no process has stood for {name} for {s} s: the order waits in {at}. {}", words::NOT_YET, tell())));
            }
        }
        if let Ok(text) = std::fs::read(&said) { // fail-open-allow: not there yet; the wait has an end that says so
            let answer: Heard = serde_json::from_slice(&text).map_err(|e| Fault(format!("{}: {e}", said.display())))?;
            let _ = std::fs::remove_file(&said); // fail-open-allow: an answer that stays is told in the room as well
            // The same question of before, which nobody waited out, has the same answer. A younger one may have its own waiter.
            for twin in std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| answer.to.is_some() && p.extension().is_some_and(|x| x == "said") && lies(p)) {
                let same = std::fs::read(&twin).ok().and_then(|t| serde_json::from_slice::<Heard>(&t).ok()).is_some_and(|h| h.to == answer.to); // fail-open-allow: one that does not read is none of these
                if same {
                    let _ = std::fs::remove_file(&twin); // fail-open-allow: told in the room as well
                }
            }
            if answer.said.waits() {
                return Err(Fault(format!("{}{}", words::NOT_YET, answer.said.lines.join("\n"))));
            }
            return Ok(Some(older_engine(answer.said)));
        }
        std::thread::sleep(LOOK);
    }
    let next = if started_again || keeper::keeps(home, name) { String::new() } else { tell() };
    if idle.is_empty() { Ok(None) } else { Err(Fault(format!("{}{idle}{next}", words::NOT_YET))) }
}

pub(super) fn stop(home: &Path, name: &str) -> Result<Said, Fault> {
    let mut lines = vec![format!("asked: {}", ask_stop(home, name)?.display())];
    if keeper::keeps(home, name) {
        lines.push(format!("fleetd keeps the engine of {name} and starts it again in a moment. For tests before main again: fleet projects add CHECKOUT --name {name} --tests before --apply"));
    }
    Ok(Said { done: true, lines })
}

/// The process that stood last as the engine of this project.
pub(super) fn stood_by(home: &Path, name: &str) -> Option<u32> {
    std::fs::read_to_string(orders_of(home, name).join(STOOD)).ok()?.trim().parse().ok() // fail-open-allow: not known, and then it is asked nothing
}

/// Asks the engine that stands to end.
pub(super) fn ask_stop(home: &Path, name: &str) -> Result<PathBuf, Fault> {
    let file = orders_of(home, name).join(STOP);
    std::fs::write(&file, seat(home)).map_err(io(&file))?;
    Ok(file)
}

pub(super) const STOP: &str = "stop";

/// What the process serves. Its own is no file's word, so nobody can write one.
#[derive(Debug, Clone)]
pub(super) enum Came {
    /// With the name in it proved by the front, or not.
    Order(Asks, bool),
    /// A signed order, proved by the front, that is too old to serve, and why. Its author is told.
    Expired(Asks, String),
    /// A change that was handed in and judged before, and has no answer.
    Again(Asked),
}
