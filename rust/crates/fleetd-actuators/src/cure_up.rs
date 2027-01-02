//! A red of main that the local model has no patch for, given to a seat. The rows beside this one give nobody the
//! work: the landing engine's "first red of" is a notice, and its line at the end of a hunt says that it found
//! nothing.
//!
//! One row per cause (the commit the reds began on), to the author of the likely change, else to the seat that keeps main. Five minutes
//! without a word: that seat, once. The green run, a take-out or a change that is named closes it. Whoever says that he has it is seen by
//! his ack of the row.
//!
//! A red with a proven patch that takes nothing of the change back, or only writes a line of it in another way, has
//! a row of the same kind: it shows the patch and asks for one word. "take HASH" in the ack of that row, by the
//! seat it went to, lands that very patch as this seat's own landing (cure_land.rs taken). An ack without the word
//! is none, and silence takes nothing.

use crate::fire::FireHome;
use crate::cure_land::{cured_without, may_take, taken, Case};
use crate::fire_cure::{cap, guards, reds_alone, Fab, LandRed};
use crate::resident::{asked_once, engine_logs, hold, id_of, text_setting, Keeper, Setting, Tell, MAIN, OUT};
use fleetd_land::desk::branch_of;
use fleetd_land::heads::{told, OpenRed};
use fleetd_land::kinds::{Answer, Because, ChangeId, Check, Landed, Oid};
use fleetd_land::log::{Ending, Entry, Event};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Why a seat cannot answer now. None: it can.
pub type Away = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// The words of this seat's acks of the row with this mark, one for each ack; none: it has not acked it.
pub type Said = Arc<dyn Fn(&str, &str) -> Result<Vec<String>, String> + Send + Sync>;
/// Closes the row with this mark in this seat's DM, with why.
pub type Close = Arc<dyn Fn(&str, &str, &str) -> Result<(), String> + Send + Sync>;

/// What the front knows of seats and of their chat rows. Its default keeps nobody.
#[derive(Clone)]
pub struct Desk {
    /// The seat that keeps main.
    pub keeper: Keeper,
    pub away: Away,
    pub said: Said,
    pub close: Close,
}

impl Default for Desk {
    fn default() -> Self {
        Desk { keeper: Arc::new(|| None), away: Arc::new(|_| None), said: Arc::new(|_, _| Ok(Vec::new())), close: Arc::new(|_, _, _| Ok(())) }
    }
}

/// How a row of this begins, behind "[ACT] @SEAT ".
pub const OPENS: &str = "main is red, ";

/// So long one that was asked has to say that he takes it.
const ANSWER_S: u64 = 300;

/// So old, a row nobody closed is let go.
const OLD_S: u64 = 6 * 3600;

/// So many changes a row names.
const NAMED: usize = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Ask {
    /// The record of the cure that had no patch.
    id: String,
    /// The commit the reds began on, and the mark of the row.
    since: String,
    tests: Vec<String>,
    /// What landed since the last green, by change.
    suspects: Vec<String>,
    text: String,
    red_at: u64,
    to: String,
    at: u64,
    #[serde(default)]
    keeper: Option<String>,
    #[serde(default)]
    taken: Option<(String, u64)>,
    /// The proven patch the row shows; none where the model had none.
    #[serde(default)]
    offer: Option<Offered>,
}

/// A proven patch that waits for one word.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Offered {
    red: LandRed,
    /// Of the patch that was shown: no other is taken by the word.
    sha: String,
    /// The change it cures, where one is named or likely.
    change: String,
    /// He said something else.
    #[serde(default)]
    declined: bool,
}

impl Ask {
    fn mark(&self) -> &str {
        mark(self.offer.as_ref().map_or(&self.since, |o| &o.sha))
    }

    fn seats(&self) -> impl Iterator<Item = &String> {
        std::iter::once(&self.to).chain(self.keeper.as_ref().filter(|k| **k != self.to))
    }
}

fn mark(since: &str) -> &str {
    since.get(..12).unwrap_or(since)
}

/// The longest patch a row shows whole. A longer one is told as before: nobody takes what he was not shown.
const SHOWN: usize = 6000;

/// Its kinds in the record of a cure: the row that went out, who took it, how it ended.
const UP: &str = "up";
const TAKEN: &str = "up_taken";
const KEEPER: &str = "up_keeper";
const OVER: &str = "up_over";
/// Of an offer: what else was said to it, that it is in, and why it is not.
const DECLINED: &str = "up_declined";
const LANDED: &str = "up_landed";
const REFUSED: &str = "up_refused";

static OPEN: Mutex<()> = Mutex::new(());

fn book(home: &FireHome) -> PathBuf {
    home.root().join("handed-up.json")
}

fn asks(home: &FireHome) -> Vec<Ask> {
    // fail-open-allow: a book that does not read has no open row, and the next red writes a new one
    std::fs::read(book(home)).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default()
}

fn keep(home: &FireHome, asks: &[Ask]) -> Result<(), String> {
    let raw = serde_json::to_vec(asks).map_err(|e| e.to_string())?;
    crate::atomic_write(&book(home), &raw, true).map_err(|e| format!("{} did not write: {e}", book(home).display()))
}

/// The engine's logs of this checkout's projects.
fn paths(home: &FireHome, setting: &Setting) -> Vec<PathBuf> {
    let repo = PathBuf::from(text_setting(setting, "fire.repo"));
    home.root().parent().and_then(Path::parent).map_or_else(Vec::new, |fleet| engine_logs(fleet, setting, &repo))
}

/// Their reds, their rows, and the changes that are on their way out.
fn logs(home: &FireHome, setting: &Setting) -> (Vec<OpenRed>, Vec<Entry>, Vec<ChangeId>) {
    let (mut open, mut rows, mut going) = (Vec::new(), Vec::new(), Vec::new());
    for path in paths(home, setting) {
        // fail-open-allow: a log that does not read has no red to give away
        if let Some(log) = told(&path, None).ok().flatten() {
            open.extend(log.open);
            rows.extend(log.rows);
            going.extend(log.going);
        }
    }
    (open, rows, going)
}

/// The changes these tests' reds may be of, or the one that is named.
fn suspects_of(open: &[OpenRed], tests: &[String]) -> BTreeSet<ChangeId> {
    open.iter().filter(|r| tests.contains(&id_of(&r.test))).flat_map(|r| r.suspects.iter().chain(&r.guilty)).cloned().collect()
}

/// The engine took the very change that brought this red out of main, for one of its own tests, at or after that landing: the patch
/// has nothing left to cure, and its taker is told which take-out did it. None where the log does not read, where no change of it
/// matches the guilty commit (the first red tip if unnamed), or where no such take-out stands.
pub(crate) fn taken_out(rows: &[Entry], red: &LandRed) -> Option<String> {
    // fail-open-allow: a log that does not read has no row, and so no change and no take-out
    let commit = if red.guilty.is_empty() { &red.tip } else { &red.guilty };
    let brought = rows.iter().rev().find_map(|e| match &e.event {
        Event::Landed(l) if l.place.commit.as_str() == commit && l.undoes.is_none() => Some((e.at_ms, &l.change)),
        _ => None,
    })?;
    rows.iter().rev().find_map(|e| match &e.event {
        Event::TakenOut { change: out, commit, because, reds } if out == brought.1 => {
            let for_it = match because {
                Because::Test(test) => red.ids.iter().any(|id| id == &id_of(test)),
                Because::Word { .. } => reds.iter().any(|t| red.ids.iter().any(|id| id == &id_of(t))),
            };
            (for_it && e.at_ms >= brought.0).then(|| format!("the engine took {} out for it, {}", branch_of(out), commit.as_str()))
        }
        _ => None,
    })
}

/// What ends an offer whatever its answer: main is green, its change goes out, the engine took it out already, or a reader found that change wrong.
fn in_the_way(home: &FireHome, setting: &Setting, red: &LandRed, change: &str) -> Option<String> {
    let (open, rows, going) = logs(home, setting);
    if !open.iter().any(|r| red.ids.contains(&id_of(&r.test))) {
        return Some("main is green again".into());
    }
    if let Some(why) = taken_out(&rows, red) {
        return Some(why);
    }
    if let Some(out) = going.iter().find(|c| c.0 == change || suspects_of(&open, &red.ids).contains(*c)) {
        return Some(format!("{} is on its way out of main", out.0));
    }
    let own: Vec<_> = rows.iter().filter_map(|e| match &e.event {
        Event::Landed(l) if l.change.0 == change && l.undoes.is_none() => Some(&l.place.commit),
        Event::Asked(c) if c.id.0 == change => Some(&c.tip),
        _ => None,
    }).collect();
    fleetd_land::unread::finding_of(&rows, &own).map(|(by, why)| format!("{by} read {change} and said: {}", cap(why, 300)))
}

/// What becomes of a proven patch.
pub(crate) enum Offer {
    /// It is told as every patch was before.
    Told,
    /// So too, and no patch is taken with one word any more: why.
    Closed(String),
    /// Nobody hears of it, and why.
    Quiet(String),
    /// One word takes it.
    Row(Box<Row>),
}

pub(crate) struct Row {
    pub text: String,
    ask: Ask,
}

/// The row for a proven patch of a red of main that takes nothing of the change back. change: the one that is named or likely, else
/// empty. to_you: why this seat. first: what a reader looks at first; rewrites: that is a line of the change it writes in another way.
pub(crate) fn offer(red: &LandRed, id: &str, home: &FireHome, setting: &Setting, (patch, job): (&str, &str), (change, to_you): (&str, &str), (first, rewrites): (Option<&str>, bool)) -> Offer {
    if !red.lane.starts_with(MAIN) || red.lane.starts_with(OUT) || red.seat.is_empty() || setting(crate::cure_land::TAKE).as_u64().unwrap_or(0) == 0 { // fail-open-allow: a setting that does not read is off
        return Offer::Told;
    }
    let note = |why: &str| drop(home.record_event(id, UP, json!({"to": null, "why": why}), crate::now_secs()));
    if let Some(why) = in_the_way(home, setting, red, change) {
        note(&why);
        return if why.ends_with("on its way out of main") { Offer::Quiet(why) } else { Offer::Told };
    }
    let door = patch.lines().filter_map(|l| l.strip_prefix("--- a/").or_else(|| l.strip_prefix("+++ b/"))).find(|p| crate::cure_rules::door(p));
    if let Err(why) = may_take(home, setting, &paths(home, setting)) {
        note(&why);
        return Offer::Closed(why);
    }
    let not = if patch.len() > SHOWN {
        Some("it is longer than a row shows".into())
    } else if reds_alone(red).is_none() {
        Some("no command runs that red alone".into())
    } else {
        door.map(|p| format!("it touches {p}, a file of the landing door"))
    };
    let sha = fleetd_infra::crypto::sha256_hex(patch.as_bytes());
    if let Some(why) = not {
        note(&why);
        return Offer::Told;
    }
    let read = |file: &str| std::fs::read_to_string(home.traj_dir(id).join("files").join(file)).unwrap_or_default(); // fail-open-allow: a row says less where a file of its cure is gone
    let repo = PathBuf::from(text_setting(setting, "fire.repo"));
    let hash = mark(&sha);
    let more = if red.ids.len() > 1 { format!(" and {} more", red.ids.len() - 1) } else { String::new() };
    let Some(test) = red.ids.first() else { return Offer::Told };
    let guard = Some(guards(&repo, &red.tip, test)).filter(|g| !g.is_empty()).unwrap_or_else(|| "it says nothing of itself".into());
    let of = if change.is_empty() { "the changes behind the red" } else { change };
    let does = if rewrites { format!("It writes a line of {of} in another way") } else { format!("It takes back nothing of {of} that a program can see") };
    let text = format!(
        "{OPENS}{hash}: {test}{more}. A patch for it is proven ({}). Look at it, then say take, and it lands as yours.\nThe red says: {}\nThe test guards: {guard}\nWhy this patch: {}\n{does}. Green is not right: does it cure the cause, or only make the red quiet?{}\n\u{60}\u{60}\u{60}diff\n{patch}\u{60}\u{60}\u{60}\nTake it: fleet chat ack ROWID --note \"take {hash}\" (ROWID is this row's id). It is proven once more on main as it is then, goes in by the door under your name, and is read after. Not this one: the same with --note \"no: WHY\". An ack without these words takes nothing.{to_you}",
        crate::fire_cure::run_name(job), first_line(&read("context.txt")), cap(read("reason.txt").trim(), 700),
        first.map(|why| format!(" Look first where {why}.")).unwrap_or_default(),
    );
    let now = crate::now_secs();
    let since = if red.guilty.is_empty() { &red.since } else { &red.guilty };
    let ask = Ask {
        id: id.to_owned(), since: since.clone(), tests: red.ids.clone(), suspects: suspects_of(&logs(home, setting).0, &red.ids).into_iter().map(|c| c.0).collect(), text: text.clone(),
        red_at: u64::try_from(red.at).unwrap_or(now), to: red.seat.clone(), at: now, keeper: None, taken: None,
        offer: Some(Offered { red: red.clone(), sha, change: change.to_owned(), declined: false }),
    };
    Offer::Row(Box::new(Row { text: format!("[ACT] @{} {text}", red.seat), ask }))
}

/// The row went out: from now on its word counts.
pub(crate) fn offered(row: Row, home: &FireHome) -> Result<(), String> {
    let _one_at_a_time = hold(&OPEN);
    let mut book = asks(home);
    let offer = row.ask.offer.as_ref();
    let _ = home.record_event(&row.ask.id, UP, json!({"to": row.ask.to, "ok": true, "take": offer.map(|o| &o.sha), "likely": offer.map(|o| &o.change), "since": row.ask.since}), crate::now_secs());
    book.retain(|a| a.id != row.ask.id);
    book.push(row.ask);
    keep(home, &book)
}

/// The changes that went out, or a landing on one of these files, since this commit came: then somebody has it already.
fn already(rows: &[Entry], since: &str, suspects: &[String], files: &[String], reds: &[String], open: bool) -> Option<String> {
    let from = rows.iter().position(|e| matches!(&e.event, Event::Landed(l) if l.place.commit.as_str() == since))?;
    // The landing of it after the reading: a reading that names a fix that came before it cured nothing.
    let landed = |commit: &Oid, at: u64| rows[from + 1..].iter().filter(|e| e.at_ms >= at).find_map(|e| match &e.event {
        Event::Landed(l) if l.place.commit == *commit => Some(e.at_ms),
        _ => None,
    });
    // A green of one of these reds on that commit. The rows hold the answer each test gave on each commit it judged, so
    // this reads what main said of its own tests there, not of a guess of a file.
    let green_after = |commit: &Oid, _at: u64| {
        rows.iter().any(|e| match &e.event {
            Event::Answered(p) if p.place.commit == *commit => match &p.check {
                Check::Test(test) => reds.contains(&id_of(test)) && matches!(p.answer, Answer::Passed),
                _ => false,
            },
            _ => false,
        })
    };
    rows[from + 1..].iter().find_map(|e| match &e.event {
        Event::TakenOut { change, .. } if suspects.contains(&change.0) => Some(format!("{} went out of main", change.0)),
        Event::ReadAfter { fix, .. } if !open => fix.as_ref().and_then(|fix| landed(fix, e.at_ms).map(|_| fix)).map(|fix| format!("a reading of it went in as {}", fix.as_str())),
        Event::ReadAfter { fix, .. } => fix.as_ref().and_then(|fix| landed(fix, e.at_ms).filter(|&at| green_after(fix, at))).map(|_| "a reading of it cured it and went in".to_owned()),
        Event::Landed(l) if l.undoes.is_none() && !suspects.contains(&l.change.0) => {
            let file = files.iter().find(|f| l.touched.paths.iter().any(|p| p == *f))?;
            Some(format!("{} landed on {file}", l.change.0))
        }
        _ => None,
    })
}

/// The paths a cure's words name, those of its unproven patch first.
fn named_files(why: &str, patch: &str) -> Vec<String> {
    let mut all: Vec<String> = patch.lines().filter_map(|l| l.strip_prefix("+++ b/")).map(str::to_owned).collect();
    if all.is_empty() {
        let word = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
        all = why.split(|c| !word(c)).map(|w| w.trim_matches('.')).filter(|w| w.contains('/') && w.rsplit('/').next().is_some_and(|f| f.contains('.'))).map(str::to_owned).collect();
    }
    all
}

/// The command that runs one test.
fn one(id: &str) -> Option<String> {
    let (program, rest) = id.split_once(':')?;
    let (file, name) = rest.split_once("::")?;
    let rust = program.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    let part = if file == "src/lib.rs" { program.replace('_', "-") } else { file.strip_prefix("rust/crates/")?.split_once("/tests/")?.0.to_owned() };
    let run = if rust {
        let of = if file == "src/lib.rs" { "--lib".to_owned() } else { format!("--test {program}") };
        format!("cd rust && cargo test --locked -p {part} {of} -- --exact {name}")
    } else {
        format!("python3 scripts/land-tests --one {part} {program} {name}")
    };
    Some(format!("fab test --cores 1:2 -- bash -c '{run}'"))
}

/// What the first run said first, from the request that was made of it.
fn first_line(request: &str) -> String {
    let said = request.split_once("'s failure lines:\n").map_or("", |(_, l)| l);
    let lines: Vec<&str> = said.lines().take_while(|l| !l.trim().is_empty()).filter(|l| !(l.starts_with("---- ") || l.starts_with("--- "))).take(2).collect();
    cap(&lines.join(" "), 400)
}

/// The one row of a red of main without a patch. None: another has it, a change is named, or the red is over.
pub fn hand_up(red: &LandRed, id: &str, home: &FireHome, setting: &Setting, desk: &Desk, tell: &Tell) -> Option<Result<(), String>> {
    if !red.lane.starts_with(MAIN) || red.lane.starts_with(OUT) || !red.guilty.is_empty() || red.since.is_empty() {
        return None;
    }
    let events = home.log_ledger(id).verify_and_read().ok()?;
    let why = events.iter().rev().find(|e| e.kind == "cure_no")?.payload["why"].as_str()?.to_owned();
    if events.iter().any(|e| e.kind == UP) {
        return None;
    }
    let note = |what: serde_json::Value| drop(home.record_event(id, UP, what, crate::now_secs()));
    let (open, rows, _) = logs(home, setting);
    let mine: Vec<&OpenRed> = open.iter().filter(|r| red.ids.contains(&id_of(&r.test))).collect();
    if mine.is_empty() || mine.iter().any(|r| r.guilty.is_some()) {
        return None;
    }
    let mut suspects: Vec<String> = Vec::new();
    for change in mine.iter().flat_map(|r| &r.suspects) {
        if !suspects.contains(&change.0) {
            suspects.push(change.0.clone());
        }
    }
    let read = |file: &str| std::fs::read_to_string(home.traj_dir(id).join("files").join(file)).unwrap_or_default(); // fail-open-allow: a row says less where a file of its cure is gone
    let files = named_files(&why, &read("patch.diff"));
    let mut own = files.clone();
    own.extend(red.ids.iter().filter_map(|i| i.split_once(':')?.1.split_once("::").map(|(f, _)| f.to_owned())));
    if let Some(had) = already(&rows, &red.since, &suspects, &own, &red.ids, true) {
        note(json!({"to": null, "why": had}));
        return None;
    }
    let repo = PathBuf::from(text_setting(setting, "fire.repo"));
    let mut seat_of = asked_once(&repo);
    let landed: Vec<&Landed> = rows.iter().rev().filter_map(|e| if let Event::Landed(l) = &e.event { Some(l) } else { None }).filter(|l| l.undoes.is_none() && suspects.contains(&l.change.0)).collect();
    // Of 46 reds with one change between green and red that one was it 44 times; of 11 where a file named the newest,
    // 9 times.
    let likely = if let [only] = landed[..] { Some(only) } else { landed.iter().copied().find(|l| l.touched.paths.iter().any(|p| files.iter().any(|f| p == f))) };
    let author = likely.map(|l| (l.change.0.clone(), seat_of(l.place.commit.as_str(), &l.author))).filter(|(_, seat)| !seat.is_empty());
    let keeper = (desk.keeper)().filter(|k| !k.is_empty());
    let to = author.as_ref().map(|(_, seat)| seat.clone()).filter(|seat| (desk.away)(seat).is_none()).or_else(|| keeper.clone())?;

    let _one_at_a_time = hold(&OPEN);
    let mut book = asks(home);
    if let Some(had) = book.iter_mut().find(|a| a.since == red.since && a.offer.is_none()) {
        had.tests.extend(red.ids.iter().filter(|t| !had.tests.contains(t)).cloned().collect::<Vec<_>>());
        note(json!({"to": null, "why": format!("its cause has a row, {}", had.id)}));
        return keep(home, &book).err().map(Err);
    }
    let more = if red.ids.len() > 1 { format!(" and {} more", red.ids.len() - 1) } else { String::new() };
    let by = |l: &&Landed| format!("{} (@{})", l.change.0, l.author.split(" (").next().unwrap_or_default());
    let brought = match &author {
        Some((change, seat)) => format!("likely brought by {change} of @{seat}"),
        None => format!("brought by one of {} changes", suspects.len()),
    };
    let among = if landed.len() > 1 { format!("\nLanded since the last green, the newest first: {}{}.", landed.iter().take(NAMED).map(by).collect::<Vec<_>>().join(", "), if landed.len() > NAMED { " and older ones" } else { "" }) } else { String::new() };
    let undo = author.as_ref().map_or_else(|| "CHANGE".to_owned(), |(change, _)| change.clone());
    let test = red.ids.first()?;
    let text = format!(
        "{OPENS}{}: {test}{more}. Guess, not proven: {brought}.\nIt says: {}\nJob: {}{among}\nThe local model has no patch. Its word: {}\n{}Take it: fleet chat ack with this row's id. Or take the change out: fleet land undo {undo} WHY; that is a full answer. This row closes itself when main is green again.",
        mark(&red.since), first_line(&read("context.txt")), red.job, cap(&why, 700),
        one(test).map(|run| format!("Run that one test: {run}\n")).unwrap_or_default(),
    );
    let (now, key) = (crate::now_secs(), format!("{id}-up"));
    let sent = tell(&to, &format!("[ACT] @{to} {text}"), &key);
    note(json!({"to": to, "ok": sent.is_ok(), "error": sent.as_ref().err(), "likely": author.as_ref().map(|(c, _)| c), "suspects": suspects, "since": red.since}));
    if sent.is_ok() {
        book.push(Ask { id: id.to_owned(), since: red.since.clone(), tests: red.ids.clone(), suspects, text, red_at: u64::try_from(red.at).unwrap_or(now), to: to.clone(), at: now, keeper: None, taken: None, offer: None });
        if let Err(why) = keep(home, &book) {
            return Some(Err(why));
        }
    }
    Some(sent)
}

/// Whether any row is open: a pass with none reads no log.
pub(crate) fn any(home: &FireHome) -> bool {
    !asks(home).is_empty()
}

/// Each open row as main stands now: closed, seen as taken, or given to the seat that keeps main.
pub fn look(home: &FireHome, setting: &Setting, desk: &Desk, tell: &Tell) -> Result<(), String> {
    let _one_at_a_time = hold(&OPEN);
    let (open, rows, going) = logs(home, setting);
    if rows.is_empty() {
        return Ok(());
    }
    let (now, mut failed, mut left) = (crate::now_secs(), Vec::new(), Vec::new());
    for mut ask in asks(home) {
        if ask.offer.is_some() {
            // His word comes first: what has come up meanwhile he hears with the answer to it.
            if ask.taken.is_none() {
                hear(&mut ask, home, desk, tell, &mut failed);
            }
            if ask.taken.is_some() {
                left.push(ask);
                continue;
            }
        }
        let id = ask.id.clone();
        let note = |kind: &str, what: serde_json::Value| drop(home.record_event(&id, kind, what, now));
        let mine: Vec<&OpenRed> = open.iter().filter(|r| ask.tests.contains(&id_of(&r.test))).collect();
        let over = if mine.is_empty() {
            Some("main is green again".to_owned())
        } else if let Some(out) = going.iter().find(|c| ask.offer.is_some() && ask.suspects.contains(&c.0)) {
            Some(format!("{} is on its way out of main", out.0))
        } else if let Some(named) = mine.iter().find_map(|r| r.guilty.as_ref()).filter(|_| ask.offer.is_none()) {
            Some(format!("the landing engine names {} for it; its own row to that author stands", named.0))
        } else if mine.iter().all(|r| r.ended.is_some_and(|(end, _)| end == Ending::NoChange)) {
            Some("the hunt has ended: no change turns it green, so it is not yours; look at what changed on the boxes or in time".to_owned())
        } else if now > ask.at + OLD_S {
            Some("nobody closed it in six hours".to_owned())
        } else {
            already(&rows, &ask.since, &ask.suspects, &[], &ask.tests, !mine.is_empty())
        };
        if let Some(why) = over {
            failed.extend(ask.seats().filter_map(|seat| (desk.close)(seat, ask.mark(), &why).err()));
            note(OVER, json!({"why": why, "red_to_over_s": now.saturating_sub(ask.red_at), "taken_to_over_s": ask.taken.as_ref().map(|(_, at)| now.saturating_sub(*at))}));
            continue;
        }
        if ask.taken.is_none() {
            let has = |seat: &&String| (desk.said)(seat, ask.mark()).map(|said| !said.is_empty()).unwrap_or_else(|why| { failed.push(why); false });
            let by = ask.seats().find(has).filter(|_| ask.offer.is_none()).cloned();
            if let Some(by) = by {
                note(TAKEN, json!({"by": by, "red_to_taken_s": now.saturating_sub(ask.red_at)}));
                ask.taken = Some((by, now));
            } else if ask.keeper.is_none() && now >= ask.at + ANSWER_S && !ask.offer.as_ref().is_some_and(|o| o.declined) {
                // Once, and never a third time. Where he is the one who was asked, it stays with him.
                let keeper = (desk.keeper)().filter(|k| !k.is_empty() && *k != ask.to);
                if let Some(keeper) = &keeper {
                    let sent = tell(keeper, &format!("[ACT] @{keeper} {}\nTo you because @{} has not said in five minutes {}.", ask.text, ask.to, if ask.offer.is_some() { "whether it lands" } else { "that he has it" }), &format!("{}-up-keeper", ask.id));
                    note(KEEPER, json!({"to": keeper, "ok": sent.is_ok(), "error": sent.err()}));
                }
                ask.keeper = Some(keeper.unwrap_or_else(|| ask.to.clone()));
            }
        }
        left.push(ask);
    }
    keep(home, &left)?;
    if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
}

/// The answer to an offer: the word that takes this very patch, by a seat that was shown it, or anything else that was said.
fn hear(ask: &mut Ask, home: &FireHome, desk: &Desk, tell: &Tell, failed: &mut Vec<String>) {
    let id = ask.id.clone();
    let word = format!("take {}", ask.mark());
    let is_word = |said: &str| said.trim().trim_end_matches('.').eq_ignore_ascii_case(&word);
    let (mut by, mut other) = (None, None);
    for seat in ask.seats() {
        match (desk.said)(seat, ask.mark()) {
            Ok(said) if said.iter().any(|w| is_word(w)) => by = Some(seat.clone()),
            Ok(said) => other = other.or_else(|| said.into_iter().rev().find(|w| !w.trim().is_empty()).map(|w| (seat.clone(), w))),
            Err(why) => failed.push(why),
        }
    }
    let now = crate::now_secs();
    let note = |kind: &str, what: serde_json::Value| drop(home.record_event(&id, kind, what, now));
    if let Some(by) = by {
        note(TAKEN, json!({"by": by, "red_to_taken_s": now.saturating_sub(ask.red_at), "asked_to_taken_s": now.saturating_sub(ask.at)}));
        ask.taken = Some((by, now));
    } else if let (Some((seat, said)), Some(offer)) = (other, ask.offer.as_mut().filter(|o| !o.declined)) {
        offer.declined = true;
        note(DECLINED, json!({"by": seat, "why": cap(&said, 600)}));
        // Meant as the word, and not the word: he must not think that it lands.
        if said.trim().to_lowercase().starts_with("take") {
            let _ = tell(&seat, &format!("[FYI] @{seat} nothing was taken: the word for that patch is \"{word}\", and you wrote \"{}\".", cap(&said, 200)), &format!("{}-not-the-word", ask.id));
        }
    }
}

/// The offers whose landing runs now.
static LANDING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Lands what was taken, one after the other: minutes each, beside the look that heard the word.
pub fn land_taken(home: &FireHome, setting: &Setting, desk: &Desk, fab: &dyn Fab, tell: &Tell) -> Result<(), String> {
    let mine: Vec<Ask> = {
        let _one_at_a_time = hold(&OPEN);
        asks(home).into_iter().filter(|a| a.offer.is_some() && a.taken.is_some()).collect()
    };
    let logs = paths(home, setting);
    let mut failed = Vec::new();
    for ask in mine {
        let (Some(offer), Some((by, _))) = (&ask.offer, &ask.taken) else { continue };
        if !hold(&LANDING).insert(ask.id.clone()) {
            continue;
        }
        let case = Case { red: &offer.red, id: &ask.id, home, setting, fab, logs: &logs };
        let went = taken(&case, by, &offer.sha, &|| in_the_way(home, setting, &offer.red, &offer.change));
        let now = crate::now_secs();
        let note = |kind: &str, what: serde_json::Value| drop(home.record_event(&ask.id, kind, what, now));
        let (end, text) = match went {
            Ok((lane, main)) => {
                note(LANDED, json!({"by": by, "lane": lane, "main": main, "red_to_landed_s": now.saturating_sub(ask.red_at)}));
                (format!("@{by} took the patch, and it is on main as {lane}"), format!("[FYI] @{by} the patch {} you took is on main as {lane} at {main}, under your name. To take it out: fleet land undo {lane} WHY", ask.mark()))
            }
            Err(why) => if let Some(cured) = cured_without(&case) {
                note(REFUSED, json!({"by": by, "why": why, "main": cured}));
                (format!("@{by} took the patch, and {cured}"), format!("[FYI] @{by} the patch {} you took is not needed: {cured}; nothing to do", ask.mark()))
            } else {
                note(REFUSED, json!({"by": by, "why": why}));
                let path = home.traj_dir(&ask.id).join("files/patch.diff");
                (format!("@{by} took the patch, and it did not land: {why}"), format!("[ACT] @{by} the patch {} you took did not land: {why}. The patch: {}", ask.mark(), path.display()))
            }
        };
        let _ = tell(by, &text, &format!("{}-taken", ask.id));
        failed.extend(ask.seats().filter_map(|seat| (desk.close)(seat, ask.mark(), &end).err()));
        {
            let _one_at_a_time = hold(&OPEN);
            let left: Vec<Ask> = asks(home).into_iter().filter(|a| a.id != ask.id).collect();
            failed.extend(keep(home, &left).err());
        }
        hold(&LANDING).remove(&ask.id);
    }
    if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fleetd_land::kinds::{Answer, Check, Oid, Place, Proof, TestId};

    fn oid(c: char) -> Oid {
        Oid::try_from(c.to_string().repeat(40)).unwrap()
    }

    fn test() -> TestId {
        TestId::try_from(["fleetd-toy", "suite", "calc::t"].map(String::from)).unwrap()
    }

    fn other_test() -> TestId {
        TestId::try_from(["fleetd-toy", "suite", "calc::other"].map(String::from)).unwrap()
    }

    fn landed(change: &str, commit: char, at_ms: u64) -> Entry {
        Entry::new(at_ms, at_ms, Event::Landed(Landed::plain(
            ChangeId(change.to_owned()),
            "ann".to_owned(),
            Place { commit: oid(commit), tree: oid('d'), parent: oid('e') },
            0,
        )))
    }

    fn taken(change: &str, at_ms: u64, test: &TestId) -> Entry {
        Entry::new(at_ms, at_ms, Event::TakenOut {
            change: ChangeId(change.to_owned()),
            commit: oid('f'),
            because: Because::Word { by: "ann".to_owned(), why: "w".to_owned() },
            reds: vec![test.clone()],
        })
    }

    fn read_after(at_ms: u64, fix: Option<char>, why: &str) -> Entry {
        Entry::new(at_ms, at_ms, Event::ReadAfter {
            change: oid('a'),
            commits: vec![oid('a')],
            by: "gem".to_owned(),
            family: "gemini".to_owned(),
            fix: fix.map(oid),
            why: why.to_owned(),
        })
    }

    fn green(commit: char, at_ms: u64, test: &TestId) -> Entry {
        Entry::new(at_ms, at_ms, Event::Answered(Proof {
            check: Check::Test(test.clone()),
            place: Place { commit: oid(commit), tree: oid(commit), parent: oid('e') },
            answer: Answer::Passed,
            inputs: None,
            runner: "box".to_owned(),
            job: "job".to_owned(),
            started_ms: 1,
            ended_ms: at_ms,
            core_ms: 1,
            tests_ms: 0,
        }))
    }

    #[test]
    fn a_reading_counts_as_the_cure_only_by_what_it_did() {
        let t = test();
        let reds = [id_of(&t)];
        let since = oid('c').as_str().to_owned();
        let read = |rows: &[Entry]| already(rows, &since, &["lane/x".to_owned()], &[], &reds, true);

        // Its words alone ("it hides the fault") are no cure: the red stands, and nothing says it is cured.
        let words = [landed("lane/before", 'c', 1000), read_after(2000, None, "it hides the fault")];
        assert_eq!(read(&words), None);
        assert_eq!(already(&words, &since, &["lane/x".to_owned()], &[], &reds, false), None, "its words alone are no reading of that");

        // Its fix is no landing of main: nothing says it is cured, open or not.
        let no_fix = [landed("lane/before", 'c', 1000), read_after(2000, Some('8'), "it hides the fault")];
        assert_eq!(read(&no_fix), None);
        assert_eq!(already(&no_fix, &since, &["lane/x".to_owned()], &[], &reds, false), None);

        // Its fix landed, but no test of this red ran green on it: no cure by it, open or not.
        let no_green = [landed("lane/before", 'c', 1000), landed("lane/fix", '8', 1500), read_after(2000, Some('8'), "it hides the fault"), green('9', 1600, &t)];
        assert_eq!(read(&no_green), None);
        assert_eq!(already(&no_green, &since, &["lane/x".to_owned()], &[], &reds, false), None);

        // A green of another red says nothing of this one.
        let other = [landed("lane/before", 'c', 1000), landed("lane/fix", '8', 1500), read_after(2000, Some('8'), "it hides the fault"), green('8', 1600, &other_test())];
        assert_eq!(read(&other), None);

        // Its fix landed after the reading, and its test ran green on it: that is a cure, open or not.
        let cure = [landed("lane/before", 'c', 1000), read_after(2000, Some('8'), "it hides the fault"), landed("lane/fix", '8', 2500), green('8', 2600, &t)];
        assert_eq!(read(&cure).as_deref(), Some("a reading of it cured it and went in"));
        assert_eq!(already(&cure, &since, &["lane/x".to_owned()], &[], &reds, false).as_deref(), Some("a reading of it went in as 8888888888888888888888888888888888888888"));
    }

    #[test]
    fn only_the_fold_that_brought_the_red_counts_as_taken_out() {
        let t = test();
        let red = LandRed { guilty: "c".repeat(40), ids: vec![id_of(&t)], ..LandRed::default() };

        // lane/x went out after lane/x~2 landed: lane/x~2 is still on main, so nothing is suppressed.
        let rows = vec![landed("lane/x~2", 'c', 1000), taken("lane/x", 2000, &t)];
        assert_eq!(taken_out(&rows, &red), None, "lane/x~2 is still on main");

        // The very fold that brought the red went out: the cure is suppressed.
        let rows = vec![landed("lane/x~2", 'c', 1000), taken("lane/x~2", 2000, &t)];
        assert!(taken_out(&rows, &red).is_some(), "the fold that brought the red went out");

        // A take-out before the landing does not count either.
        let rows = vec![taken("lane/x~2", 500, &t), landed("lane/x~2", 'c', 1000)];
        assert_eq!(taken_out(&rows, &red), None);
    }
}
