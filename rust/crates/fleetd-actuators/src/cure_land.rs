//! What this release lands is class t: a change the door refused because it does not compile. The refused tip and the cure go in as
//! one commit more on a lane of the loop's own, under the name of the change's author. His lane and his folder stay as he left them,
//! for they may hold work nobody pushed. The door's own type check on the merged tree is the last proof. A patch for a red
//! of main is told, and never lands by itself.
//!
//! A patch for a red of main goes in on one word of a seat that was shown it (cure_up.rs asks, taken() lands).
//!
//! A class closes by itself when one of its landings is found wrong. The landing engine's log says so; nothing here keeps a list of
//! right and wrong. The word with the next number ("t2") opens it again, once somebody has looked.

use crate::cure_rules::{against, may, times, Against, Class, Look};
use crate::fire::FireHome;
use crate::fire_cure::{brought, cap, cured_at, git, made, made_as, on_main, patched, reds_alone, run_name, text_at, EnterAsk, Fab, LandRed, ProofAsk};
use crate::cure_up::taken_out;
use crate::resident::{fast_speed, id_of, main_now, text_setting, Setting, MAIN, OUT};
use fleetd_land::desk::branch_of;
use fleetd_land::heads::told;
use fleetd_land::kinds::{Because, ChangeId, Landed, Oid, Project};
use fleetd_land::log::{Entry, Event};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The setting that names the open classes. Empty: every patch is told, as before.
pub const CLASSES: &str = "fire.land_classes";
/// Whether a seat may take a patch for a red of main with one word: 0 no, 1 yes, and one more after each that was found wrong.
pub const TAKE: &str = "fire.take_word";
/// Every lane of the loop's own begins so.
pub(crate) const LANES: &str = "cure-a-red/";
/// The door's check of a small change took 93 s or less nine times of ten; one that waits for its turn has the rest.
const DOOR: Duration = Duration::from_secs(600);

pub(crate) struct Case<'a> {
    pub red: &'a LandRed,
    pub id: &'a str,
    pub home: &'a FireHome,
    pub setting: &'a Setting,
    pub fab: &'a dyn Fab,
    /// The landing engine's logs of this repo's projects, each beside its store.
    pub logs: &'a [PathBuf],
}

/// What came of it. in_main: the lane and the commit of main; else line says why the patch is only told.
#[derive(Debug, Default)]
pub(crate) struct Went {
    pub in_main: Option<(String, String)>,
    pub line: String,
    pub reader: Option<(String, String)>,
}

/// The words in the setting that opens the classes, as a person last pressed them.
pub(crate) fn opened(setting: &Setting) -> Vec<String> {
    setting(CLASSES).as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

/// Judges the cure of a change that did not compile, writes down the answer, and hands it in where class t is open. None: it is for a
/// red of main, or no class is open, and nothing is said that was not said before.
pub(crate) fn by_itself(case: &Case<'_>, patch: &str, job: &str) -> Option<Went> {
    let Case { red, id, home, setting, .. } = *case;
    let events = home.log_ledger(id).verify_and_read().unwrap_or_default(); // fail-open-allow: with no record of an entry the door is asked, which answers one commit once
    if let Some(e) = events.iter().rev().find(|e| e.kind == "entered" && e.payload["landed"] == true) {
        let word = |key: &str| e.payload[key].as_str().unwrap_or_default().to_owned();
        return Some(Went { in_main: Some((word("lane"), word("main"))), ..Went::default() });
    }
    if red.lane.starts_with(MAIN) {
        return None;
    }
    let (repo, class) = (PathBuf::from(text_setting(setting, "fire.repo")), Class::Types);
    let judged = judge(case, &repo, patch);
    let note = |kind: &str, what: Value| drop(home.record_event(id, kind, what, crate::now_secs()));
    note("class", json!({"class": class.word(), "may": judged.is_ok(), "why": judged.as_ref().err()}));
    let words = opened(setting);
    if words.is_empty() {
        return None;
    }
    let board = Board::of(&words, home, case.logs);
    let told_only = |why: String| Some(Went { line: format!("\nIt is not landed by itself: {why}. {}", board.says()), ..Went::default() });
    if let Err(why) = judged {
        return told_only(why);
    }
    if !board.open(class) {
        return told_only(format!("class {} is not open", class.word()));
    }
    let (project, tip) = match as_he_left_it(case, &repo) {
        Ok(there) => there,
        Err(why) => return told_only(why),
    };
    let files = home.traj_dir(id).join("files");
    let lane = format!("{LANES}{}-{}", class.word(), id.trim_start_matches("land-"));
    let commit = patched(&repo, &tip, &files.join("patch.diff"), &files).and_then(|tree| made_as(&repo, &tree, &tip, red.at, &words_of(case, job)));
    let commit = match commit {
        Ok(commit) => commit,
        Err(why) => return told_only(format!("the patch does not go onto the refused tip: {why}")),
    };
    // He may have gone on while the commit was made.
    if let Err(why) = as_he_left_it(case, &repo) {
        return told_only(why);
    }
    let ask = EnterAsk { project: &project, from: &repo, commit: &commit, branch: &lane, by: &red.seat, wait: DOOR };
    let (main, reader) = match hand_in(home, id, case.fab, &entered_row(class, &lane, &commit, id), &ask) {
        Ok(went) => went,
        Err(why) => return told_only(why),
    };
    let reader = reader.map(|seat| {
        let text = format!(
            "[ACT] @{seat} read this now: {main} landed by itself as {lane}, class {} (a change that did not compile, by {}, with a cure of the local model on it; {}). The cure is its commit {commit}. Right: fleet land unread clean {commit}. Wrong: fleet land unread fix {commit} COMMIT WHY, or fleet land undo {lane} WHY; either closes the class. {}\n\u{60}\u{60}\u{60}diff\n{}\u{60}\u{60}\u{60}",
            class.word(), red.seat, run_name(job), board.says(), cap(patch, 4000)
        );
        (seat, text)
    });
    let line = as_he_left_it(case, &repo).err().map_or_else(String::new, |why| format!("\nYou had gone on meanwhile ({why}): what is on main is the tip that was refused, with the cure, and not your newer work."));
    Some(Went { in_main: Some((lane, main)), line, reader })
}

/// The row of the loop's own list of what it handed in, a lane and commit each: the brake reads it.
pub(crate) fn entered_row(class: Class, lane: &str, commit: &str, id: &str) -> Value {
    json!({"class": class.word(), "lane": lane, "commit": commit, "id": id, "at": crate::now_secs()})
}

/// Writes it down, hands the commit in at the door and leaves its lane to go on with. The commit of main and who reads it; Err is why
/// it is not in, in words for its author.
pub(crate) fn hand_in(home: &FireHome, id: &str, fab: &dyn Fab, row: &Value, ask: &EnterAsk<'_>) -> Result<(String, Option<String>), String> {
    let (class, lane, commit) = (&row["class"], ask.branch, ask.commit);
    let note = |kind: &str, what: Value| drop(home.record_event(id, kind, what, crate::now_secs()));
    // Before the door is asked: one that lands behind an answer that never came must close its class too.
    append(&entered(home), &format!("{row}\n")).map_err(|e| format!("its landing cannot be written down: {e}"))?;
    note("entering", json!({"class": class, "lane": lane, "commit": commit}));
    let went = fab.enter(ask).map_err(|why| {
        note("entered", json!({"class": class, "lane": lane, "commit": commit, "landed": false, "said": why}));
        format!("it was handed in as {lane} and has no answer yet, so look at main before you hand it in: {}", cap(&why, 400))
    })?;
    let said = went.lines.join("; ");
    let main = went.lines.iter().find_map(|l| l.split_whitespace().find(|w| is_commit(w))).unwrap_or(commit).to_owned();
    note("entered", json!({"class": class, "lane": lane, "commit": commit, "landed": went.landed, "main": main, "said": cap(&said, 2000)}));
    if !went.landed {
        return Err(format!("the door refused it as {lane}: {}", cap(&said, 400)));
    }
    // A lane its author can go on with, should the change go out for a test of its own; one that stands is somebody's work by now.
    if let Err(why) = git(ask.from, &["update-ref", &format!("refs/heads/{lane}"), commit, &"0".repeat(40)], &[]) {
        note("no_branch", json!({"why": why}));
    }
    Ok((main, went.reader))
}

/// Whether a patch may be taken with one word now; Err is why not.
pub(crate) fn may_take(home: &FireHome, setting: &Setting, logs: &[PathBuf]) -> Result<(), String> {
    let times = setting(TAKE).as_u64().unwrap_or(0) as usize; // fail-open-allow: a setting that does not read is off
    if times == 0 {
        return Err(format!("{TAKE} is off"));
    }
    let board = Board::of(&[if times == 1 { "w".to_owned() } else { format!("w{times}") }], home, logs);
    match board.classes.iter().find(|(class, ..)| *class == Class::Taken) {
        Some((.., wrong)) if wrong.len() >= times => Err(format!("{}; {TAKE} {} opens it again", wrong.last().map_or("", String::as_str), wrong.len() + 1)),
        Some(_) => Ok(()),
        None => Err(format!("{TAKE} is off")),
    }
}

/// How a patch that was taken came in: its lane, its commit of main, and the row for who reads it.
pub(crate) type Came = (String, String, Option<(String, String)>);

/// The patch that this seat took: proven again on main as it stands, and handed in as that seat's own landing. in_the_way: what
/// has come up since it was offered, asked before the proof and again before the door. Err is why it is not in.
pub(crate) fn taken(case: &Case<'_>, by: &str, sha: &str, in_the_way: &dyn Fn() -> Option<String>) -> Result<Came, String> {
    let Case { red, id, home, setting, fab, logs } = *case;
    let repo = PathBuf::from(text_setting(setting, "fire.repo"));
    let lane = format!("{LANES}{}-{}", Class::Taken.word(), id.trim_start_matches("land-"));
    let events = home.log_ledger(id).verify_and_read().map_err(|why| format!("its record does not read: {why}"))?;
    if events.iter().any(|e| e.kind == "entering") {
        // A restart cut it between the door and its answer: the engine's log says whether it is in, and nothing is handed in twice.
        let there = logs.iter().filter_map(|path| told(path, None).ok().flatten()).find_map(|log| landing(&lane, &log.rows).map(|l| l.place.commit.as_str().to_owned())); // fail-open-allow: one that does not read shows no landing, and he is told to look
        return there.map(|main| (lane.clone(), main, None)).ok_or_else(|| format!("it was handed in as {lane} and its answer was lost: look at main before you hand it in"));
    }
    let clear = || may_take(home, setting, logs).and_then(|()| in_the_way().map_or(Ok(()), Err));
    clear()?;
    let files = home.traj_dir(id).join("files");
    let file = files.join("patch.diff");
    let patch = fleetd_infra::fs::read_regular(&file).map_err(|e| format!("the patch does not read: {e}"))?;
    if fleetd_infra::crypto::sha256_hex(&patch) != sha {
        return Err("the patch there now is not the one you were shown".into());
    }
    let patch = String::from_utf8_lossy(&patch).into_owned();
    let main = main_now(logs).ok_or("main as it stands does not read")?;
    let head = main.1.clone();
    let on_tip = patched(&repo, &red.tip, &file, &files).and_then(|tree| made(&repo, &tree, &red.tip))?;
    let (there, on) = on_main(red, false, (&repo, &on_tip), Some(main), std::ffi::OsStr::new("git"))?.ok_or("main as it stands does not read here")?;
    let test = red.ids.first().and_then(|t| t.rsplit("::").next()).unwrap_or("a red of main");
    let words = format!("fix: {test} is green on main again\n\n{} has the red. The local model wrote this patch, and @{by} looked at it and took it with one word.\n\nFleet-Seat: {by}", run_name(&red.job));
    let commit = made_as(&repo, &format!("{there}^{{tree}}"), &head, red.at, &words)?;
    // The tests of the change itself ran beside it in the first proof.
    let argv = reds_alone(red).ok_or("no command runs that red alone")?;
    let ran = fab.prove(&ProofAsk { repo: &repo, tip: &commit, patch: None, key: format!("fire-{id}-take-{}", &commit[..12]), argv: &argv, since: red.at, small: true, fast: &fast_speed(setting), wait: DOOR });
    let _ = home.record_event(id, "take_proof", json!({"by": by, "on": on, "job": ran.job, "exit": ran.exit, "said": ran.said}), crate::now_secs());
    match ran.exit {
        Some(0) => {}
        Some(_) => return Err(format!("with it on {on} the red is still red: {}", run_name(&ran.job))),
        None => return Err(format!("its proof on {on} has no answer ({}: {})", run_name(&ran.job), ran.said)),
    }
    clear()?;
    let project = project(case)?.name;
    let ask = EnterAsk { project: &project, from: &repo, commit: &commit, branch: &lane, by, wait: DOOR };
    let (main, reader) = hand_in(home, id, fab, &entered_row(Class::Taken, &lane, &commit, id), &ask)?;
    let reader = reader.map(|seat| {
        let text = format!(
            "[ACT] @{seat} read this now: {main} landed as {lane}: a patch of the local model for a red of main, taken by @{by} with one word and proven on {on} ({}). The red: {}. The patch is its commit {commit}. Right: fleet land unread clean {commit}. Wrong: fleet land unread fix {commit} COMMIT WHY, or fleet land undo {lane} WHY; either stops this way in.\n\u{60}\u{60}\u{60}diff\n{}\u{60}\u{60}\u{60}",
            run_name(&ran.job), red.ids.join(", "), cap(&patch, 4000)
        );
        (seat, text)
    });
    Ok((lane, main, reader))
}

pub(crate) fn cured_without(case: &Case<'_>) -> Option<String> {
    let Case { red, id, home, setting, fab, logs } = *case;
    let repo = PathBuf::from(text_setting(setting, "fire.repo"));
    let (store, head) = main_now(logs)?;
    brought(&repo, &head, &[store]).then_some(())?;
    // A take-out changes the files of the CHANGE, not those of the patch, so it stands before the patch's own files are asked of.
    if let Some(out) = logs.iter().filter_map(|path| told(path, None).ok().flatten()).find_map(|log| taken_out(&log.rows, red)) {
        return Some(out);
    }
    let patch = std::fs::read_to_string(home.traj_dir(id).join("files/patch.diff")).ok()?; // fail-open-allow: without the patch nothing says that main is cured, and he is told of the refusal
    let files: Vec<&str> = patch.lines().filter_map(|l| l.strip_prefix("+++ b/").or_else(|| l.strip_prefix("--- a/"))).collect();
    let range = format!("{}..{head}", red.tip);
    let its = git(&repo, &[&["log", "--first-parent", "-n", "1", "--format=%H (%s)", &range, "--"][..], &files].concat(), &[]).ok()?.trim().to_owned();
    let open = logs.iter().filter_map(|path| told(path, None).ok().flatten()).any(|log| log.open.iter().any(|r| red.ids.contains(&id_of(&r.test)))); // fail-open-allow: main_now read this log just now
    if open {
        (!its.is_empty()).then_some(())?;
        let ran = fab.prove(&ProofAsk { repo: &repo, tip: &head, patch: None, key: format!("fire-{id}-main-{}", &head[..12]), argv: &reds_alone(red)?, since: red.at, small: true, fast: &fast_speed(setting), wait: DOOR });
        let _ = home.record_event(id, "main_proof", json!({"main": head, "job": ran.job, "exit": ran.exit, "said": ran.said}), crate::now_secs());
        (ran.exit == Some(0)).then_some(())?;
    }
    Some(if its.is_empty() { format!("main is green without it, at {head}") } else { format!("main has its own cure, {its}") })
}

fn is_commit(word: &str) -> bool {
    word.len() == 40 && word.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The row the author has in the place of the patch.
pub(crate) fn landed_text(red: &LandRed, (lane, main): &(String, String), patch: &str) -> String {
    format!(
        "[ACT] @{} cure-a-red: {} is on main now, as {lane} at {main}. It did not compile there, and went in with this cure. Do not enter it again. Your lane and your folder are as you left them; to go on there, merge main first, or take the branch {lane}. To take both out again: fleet land undo {lane} WHY\n\u{60}\u{60}\u{60}diff\n{}\u{60}\u{60}\u{60}",
        red.seat, red.lane, cap(patch, 6000)
    )
}

/// The message of the commit: what the compiler said, whose change it is, and what proved it.
fn words_of(case: &Case<'_>, job: &str) -> String {
    let log = case.fab.log(&case.red.job).unwrap_or_default(); // fail-open-allow: it only names the fault
    let said = log.lines().find_map(|l| l.split_once(": error")?.1.split_once(": ").map(|(_, said)| cap(said, 90))).unwrap_or_else(|| "it does not compile".into());
    format!("fix: {said}\n\n{} did not compile when merged onto main. This is its refused tip {} with the cure\nthat {} proved.", case.red.lane, case.red.tip, run_name(job))
}

/// What stood before the change behind the red: main without it where it is known, else the last green one.
fn before_it(red: &LandRed) -> String {
    if red.guilty.is_empty() { red.base.clone() } else { format!("{}^1", red.guilty) }
}

fn is_there(repo: &Path, commit: &str) -> bool {
    git(repo, &["cat-file", "-e", &format!("{commit}^{{commit}}")], &[]).is_ok()
}

/// What a proven patch does to the change behind its red, for the row that tells it.
pub(crate) struct Finding {
    /// Why it is read first.
    pub why: String,
    /// The change a part of which it takes back; empty where it takes none, or none is found.
    pub change: String,
    /// The author of that change, where the red has no author of its own.
    pub author: String,
    /// How the row begins.
    pub head: String,
    /// It keeps every line of the change and writes one in another way.
    pub rewrites: bool,
}

/// None: it takes nothing of the change, and does not only make a list longer.
pub(crate) fn finding(repo: &Path, red: &LandRed, patch: &str) -> Option<Finding> {
    let (from, to) = (before_it(red), cured_at(repo, red));
    if !is_there(repo, &from) {
        let why = "what stood there before the change does not read, so nobody has looked whether the patch takes a part of it back".to_owned();
        return Some(Finding { why, change: String::new(), author: String::new(), head: String::new(), rewrites: false });
    }
    let compiler = !red.ids.is_empty() && red.ids.iter().all(|id| id.starts_with("types:"));
    let what = against(patch, compiler, &|path| text_at(repo, &from, path), &|path| text_at(repo, to, path))?;
    let Some((path, line)) = what.takes() else {
        let why = format!("{}. A green run does not prove that it belongs there: read it against what it names", what.says());
        return Some(Finding { why, change: String::new(), author: String::new(), head: "ONLY MAKES A LIST LONGER. ".into(), rewrites: false });
    };
    let known = red.lane.strip_prefix(OUT).or_else(|| red.lane.strip_prefix(MAIN)?.strip_prefix("broken by ")).or((!red.lane.starts_with(MAIN)).then_some(&red.lane));
    let (change, author) = match known {
        Some(change) => (change.to_owned(), String::new()),
        // fail-open-allow: the row says "the change" where nobody finds whose line it is
        None => whose(repo, (&from, to), (path, line), matches!(what, Against::Back(..))).unwrap_or_default(),
    };
    let part = if change.is_empty() { "the change" } else { &change };
    let why = format!("{}. The change was made on purpose: look first for what it forgot", what.says());
    let rewrites = matches!(what, Against::Alters(..));
    let head = if rewrites { format!("WRITES A LINE OF {part} IN ANOTHER WAY: green, and its author says whether it still says what it is for. ") } else { format!("TAKES PART OF {part} BACK: green, and its author says first whether that part may go. ") };
    Some(Finding { why, head, change, author, rewrites })
}

/// The newest landing between two commits of main that brought this line, or took it out, and who handed it in.
fn whose(repo: &Path, (from, to): (&str, &str), (path, line): (&str, &str), took_out: bool) -> Option<(String, String)> {
    let list = git(repo, &["log", "--first-parent", "-n", "30", "--format=%H", &format!("{from}..{to}"), "--", path], &[]).ok()?;
    let often = |commit: &str| text_at(repo, commit, path).map_or(0, |text| times(&text, line));
    let one = list.lines().find(|c| {
        let (was, is) = (often(&format!("{c}^1")), often(c));
        if took_out { was > is } else { is > was }
    })?;
    let said = git(repo, &["log", "-1", "--format=%B", one], &[]).ok()?;
    let record: Value = said.lines().find_map(|l| serde_json::from_str(l.strip_prefix("Land-Record: ")?).ok())?;
    let word = |key: &str| record[key].as_str().unwrap_or_default().to_owned();
    Some((word("change"), crate::fire_cure::seat_of(repo, one, &word("author"))))
}

/// Whether the patch may go in for a change that did not compile.
fn judge(case: &Case<'_>, repo: &Path, patch: &str) -> Result<(), String> {
    let red = case.red;
    let dangers = |paths: &[String]| match project(case) {
        Ok(p) => fleetd_land::danger::why(&p.dangers, &paths.iter().cloned().collect()).into_iter().next().map(|(_, path)| path),
        Err(why) => Some(format!("a list of dangers that does not read ({why})")),
    };
    let names = git(repo, &["diff", "--name-only", "--no-renames", &red.base, &red.tip], &[]).map_err(|why| format!("the change does not read: {why}"))?;
    let change: Vec<String> = names.lines().map(str::to_owned).collect();
    let log = case.fab.log(&red.job).unwrap_or_default(); // fail-open-allow: an empty run names no line, and then the patch is told
    let (from, place) = (before_it(red), cured_at(repo, red));
    let (before, at) = (|path: &str| text_at(repo, &from, path), |path: &str| text_at(repo, place, path));
    may(&Look { patch, ids: &red.ids, log: &log, change: &change, danger: &dangers, before: &before, at: &at })?;
    if is_there(repo, &from) { Ok(()) } else { Err("what stood there before the change does not read".into()) }
}

/// The project whose door the red is of: the one engine log of this repo, or the one whose store has the tip.
fn project(case: &Case<'_>) -> Result<Project, String> {
    let has = |log: &&PathBuf| git(&log.with_extension(""), &["cat-file", "-e", &format!("{}^{{commit}}", case.red.tip)], &[]).is_ok();
    let log = if let [one] = case.logs { one } else { case.logs.iter().find(has).ok_or("no landing engine has this change")? };
    let name = log.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
    let rows: Vec<String> = (case.setting)(fleetd_land::project::PROJECTS).as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    fleetd_land::project::named(name, &rows).map_err(|why| why.0)
}

/// The refused tip, where it is still what its author has: nobody handed in another commit since, his branch stands at it, and no
/// file of his folder is changed. Then nothing of his is passed over. Err: he is at work on it.
fn as_he_left_it(case: &Case<'_>, repo: &Path) -> Result<(String, String), String> {
    let (red, project) = (case.red, project(case)?);
    let branch = branch_of(&ChangeId(red.lane.clone())).to_owned();
    if branch.starts_with(LANES) {
        return Err("it is a cure of this loop itself".into());
    }
    let path = case.logs.iter().find(|p| p.file_stem().is_some_and(|s| s.to_str() == Some(&project.name))).ok_or("no landing engine has this change")?;
    let log = told(path, None).map_err(|why| why.0)?.ok_or("the landing engine's log does not read")?;
    let last = log.rows.iter().rev().find_map(|e| if let Event::Asked(c) = &e.event { (branch_of(&c.id) == branch).then_some(c) } else { None }).ok_or("the landing engine knows no such change")?;
    if last.tip.as_str() != red.tip {
        return Err(format!("a newer commit of {branch} was handed in"));
    }
    if last.read_first || last.request.is_some() {
        return Err("its author asked for a reader first, or it came as a request".into());
    }
    // The door lifts a reader's no for a newer commit, and the cure would be one, with nothing of what he said in it.
    if let Some(no) = fleetd_land::heads::no_of(path, &last.tip).map_err(|why| why.0)? {
        return Err(format!("{} read this commit and said no: {}", no.by, cap(&no.why, 300)));
    }
    let head = git(repo, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")], &[]).map_err(|_| format!("{branch} is no branch here"))?;
    if head.trim() != red.tip {
        return Err(format!("{branch} has moved on"));
    }
    let list = git(repo, &["worktree", "list", "--porcelain"], &[])?;
    let on = format!("branch refs/heads/{branch}");
    let folder = list.split("\n\n").find(|w| w.lines().any(|l| l == on)).and_then(|w| w.lines().next()?.strip_prefix("worktree "));
    if let Some(folder) = folder {
        let loose = git(Path::new(folder), &["status", "--porcelain"], &[]).map_err(|why| format!("its folder does not read: {why}"))?;
        if !loose.trim().is_empty() {
            return Err(format!("{folder} holds changes that are not committed"));
        }
    }
    Ok((project.name, red.tip.clone()))
}

/// What this loop handed in, a line each: its class, lane and commit. Whether it landed the engine's log says.
fn entered(home: &FireHome) -> PathBuf {
    home.root().join("entered.jsonl")
}

/// Its text; before the first there is none.
fn landings(home: &FireHome) -> std::io::Result<String> {
    match fleetd_infra::fs::read_regular(&entered(home)) {
        Ok(text) => Ok(String::from_utf8_lossy(&text).into_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()), // fail-open-allow: nothing was handed in yet; any other fault closes every class
        Err(e) => Err(e),
    }
}

fn append(path: &Path, line: &str) -> std::io::Result<()> {
    use std::io::Write;
    let opened = std::fs::OpenOptions::new().create(true).append(true).open(path); // fail-open-allow: it writes and reads nothing, and its error goes out
    opened.and_then(|mut to| to.write_all(line.as_bytes()))
}

/// Which classes are open, and what closed one.
struct Board {
    /// Each class the setting names, how often it was opened, how many of it landed, and what was found wrong of them.
    classes: Vec<(Class, usize, usize, Vec<String>)>,
}

impl Board {
    fn of(words: &[String], home: &FireHome, logs: &[PathBuf]) -> Self {
        let list = landings(home);
        let rows: Vec<_> = logs.iter().filter_map(|path| told(path, None).ok().flatten()).collect(); // fail-open-allow: counted below, and with one unread nothing is open
        let unread = list.is_err() || rows.len() != logs.len();
        let list = list.unwrap_or_default(); // fail-open-allow: unread says it
        let all: Vec<Value> = list.lines().filter_map(|l| serde_json::from_str(l).ok()).collect(); // fail-open-allow: a line that a crash cut is of no landing
        for word in words.iter().filter(|w| Class::ALL.iter().chain([&Class::Taken]).all(|class| class.opened(w).is_none())) {
            eprintln!("{CLASSES}: {word} names no class and is passed over");
        }
        let classes = Class::ALL.into_iter().chain([Class::Taken]).filter_map(|class| {
            let opened = words.iter().filter_map(|w| class.opened(w)).max()?;
            let mine: Vec<(&str, &str)> = all.iter().filter(|r| r["class"] == class.word()).filter_map(|r| Some((r["lane"].as_str()?, r["commit"].as_str()?))).collect();
            let mut wrong: Vec<String> = mine.iter().filter_map(|made| rows.iter().find_map(|log| found_wrong(class, *made, &log.rows))).collect();
            if unread {
                wrong = vec!["the landings do not read".into(); opened];
            }
            let landed = mine.iter().filter(|(lane, _)| rows.iter().any(|log| landing(lane, &log.rows).is_some())).count();
            Some((class, opened, landed, wrong))
        });
        Self { classes: classes.collect() }
    }

    fn open(&self, class: Class) -> bool {
        self.classes.iter().any(|(c, opened, _, wrong)| *c == class && wrong.len() < *opened)
    }

    fn says(&self) -> String {
        let all: Vec<String> = Class::ALL.iter().map(|class| {
            let word = class.word();
            match self.classes.iter().find(|(c, ..)| c == class) {
                None => format!("{word} is not open"),
                Some((_, opened, landed, wrong)) if wrong.len() < *opened => format!("{word} is open, {landed} landed"),
                Some((.., wrong)) => format!("{word} is closed, {} (the word {word}{} opens it again)", wrong.last().map_or("", String::as_str), wrong.len() + 1),
            }
        }).collect();
        format!("Classes: {}.", all.join("; "))
    }
}

fn landing<'a>(lane: &str, rows: &'a [Entry]) -> Option<&'a Landed> {
    rows.iter().rev().find_map(|e| if let Event::Landed(l) = &e.event { (branch_of(&l.change) == lane && l.undoes.is_none()).then_some(l) } else { None })
}

/// Who found this landing wrong, and why. Of a change that did not compile the cure is not to blame for its tests: there a person's
/// word counts, not a take-out for a red.
fn found_wrong(class: Class, (lane, cure): (&str, &str), rows: &[Entry]) -> Option<String> {
    let landed = landing(lane, rows)?;
    let cure = Oid::try_from(cure.to_owned()).ok(); // fail-open-allow: the loop wrote it; the landing's own commit still names it
    let own: Vec<&Oid> = std::iter::once(&landed.place.commit).chain(&cure).collect();
    if let Some((by, why)) = fleetd_land::unread::finding_of(rows, &own) {
        return Some(format!("{by} found {lane} wrong: {why}"));
    }
    rows.iter().rev().find_map(|e| match &e.event {
        Event::TakenOut { change, because: because @ Because::Word { .. }, .. } if branch_of(change) == lane => Some(format!("{lane} was taken out {because}")),
        Event::TakenOut { change, because, .. } if branch_of(change) == lane && class != Class::Types => Some(format!("{lane} was taken out {because}")),
        _ => None,
    })
}
