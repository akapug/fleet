//! What this release lands is class t: a change the door refused because it does not compile. The refused tip and the cure go in as
//! one commit more on a lane of the loop's own, under the name of the change's author. His lane and his folder stay as he left them,
//! for they may hold work nobody pushed. The door's own type check on the merged tree is the last proof. Every other class is judged
//! and written down, and told as before.
//!
//! A class closes by itself when one of its landings is found wrong. The landing engine's log says so; nothing here keeps a list of
//! right and wrong. The word with the next number ("t2") opens it again, once somebody has looked.

use crate::cure_rules::{may, Class, Look};
use crate::fire::FireHome;
use crate::fire_cure::{cap, cured_at, git, made_as, patched, run_name, text_at, EnterAsk, Fab, LandRed};
use crate::resident::{text_setting, Setting, MAIN};
use fleetd_land::desk::branch_of;
use fleetd_land::heads::told;
use fleetd_land::kinds::{Because, ChangeId, Landed, Oid, Project};
use fleetd_land::log::{Entry, Event};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The setting that names the open classes. Empty: every patch is told, as before.
pub const CLASSES: &str = "fire.land_classes";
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

/// Judges the patch, writes down what its class would let through, and hands it in where that is open. None: no class is open, and
/// nothing is said that was not said before.
pub(crate) fn by_itself(case: &Case<'_>, patch: &str, job: &str) -> Option<Went> {
    let Case { red, id, home, setting, .. } = *case;
    let events = home.log_ledger(id).verify_and_read().unwrap_or_default(); // fail-open-allow: with no record of an entry the door is asked, which answers one commit once
    if let Some(e) = events.iter().rev().find(|e| e.kind == "entered" && e.payload["landed"] == true) {
        let word = |key: &str| e.payload[key].as_str().unwrap_or_default().to_owned();
        return Some(Went { in_main: Some((word("lane"), word("main"))), ..Went::default() });
    }
    let repo = PathBuf::from(text_setting(setting, "fire.repo"));
    let (class, judged) = judge(case, &repo, patch);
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
    if class != Class::Types {
        return told_only(format!("this release only tells class {}", class.word()));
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
    // Before the door is asked: one that lands behind an answer that never came must close its class too.
    let row = json!({"class": class.word(), "lane": lane, "commit": commit, "id": id, "at": crate::now_secs()});
    if let Err(e) = append(&entered(home), &format!("{row}\n")) {
        return told_only(format!("its landing cannot be written down: {e}"));
    }
    note("entering", json!({"class": class.word(), "lane": lane, "commit": commit, "tip": tip}));
    let ask = EnterAsk { project: &project, from: &repo, commit: &commit, branch: &lane, by: &red.seat, wait: DOOR };
    let went = match case.fab.enter(&ask) {
        Ok(went) => went,
        Err(why) => {
            note("entered", json!({"class": class.word(), "lane": lane, "commit": commit, "landed": false, "said": why}));
            return told_only(format!("it was handed in as {lane} and has no answer yet, so look at main before you hand it in: {}", cap(&why, 400)));
        }
    };
    let said = went.lines.join("; ");
    let main = went.lines.iter().find_map(|l| l.split_whitespace().find(|w| is_commit(w))).unwrap_or(&commit).to_owned();
    note("entered", json!({"class": class.word(), "lane": lane, "commit": commit, "landed": went.landed, "main": main, "said": cap(&said, 2000)}));
    if !went.landed {
        return told_only(format!("the door refused it as {lane}: {}", cap(&said, 400)));
    }
    // A lane its author can go on with, should the change go out for a test of its own; one that stands is somebody's work by now.
    if let Err(why) = git(&repo, &["update-ref", &format!("refs/heads/{lane}"), &commit, &"0".repeat(40)], &[]) {
        note("no_branch", json!({"why": why}));
    }
    let reader = went.reader.map(|seat| {
        let text = format!(
            "[ACT] @{seat} read this now: {main} landed by itself as {lane}, class {} (a change that did not compile, by {}, with a cure of the local model on it; {}). The cure is its commit {commit}. Right: fleet land unread clean {commit}. Wrong: fleet land unread fix {commit} COMMIT WHY, or fleet land undo {lane} WHY; either closes the class. {}\n\u{60}\u{60}\u{60}diff\n{}\u{60}\u{60}\u{60}",
            class.word(), red.seat, run_name(job), board.says(), cap(patch, 4000)
        );
        (seat, text)
    });
    let line = as_he_left_it(case, &repo).err().map_or_else(String::new, |why| format!("\nYou had gone on meanwhile ({why}): what is on main is the tip that was refused, with the cure, and not your newer work."));
    Some(Went { in_main: Some((lane, main)), line, reader })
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

/// The class a red belongs to, and whether the patch may go in as one of it.
fn judge(case: &Case<'_>, repo: &Path, patch: &str) -> (Class, Result<(), String>) {
    let red = case.red;
    let place = cured_at(repo, red);
    let dangers = |paths: &[String]| match project(case) {
        Ok(p) => fleetd_land::danger::why(&p.dangers, &paths.iter().cloned().collect()).into_iter().next().map(|(_, path)| path),
        Err(why) => Some(format!("a list of dangers that does not read ({why})")),
    };
    let refused = !red.lane.starts_with(MAIN);
    let change = if refused {
        match git(repo, &["diff", "--name-only", "--no-renames", &red.base, &red.tip], &[]) {
            Ok(names) => names.lines().map(str::to_owned).collect(),
            Err(why) => return (Class::Types, Err(format!("the change does not read: {why}"))),
        }
    } else {
        Vec::new()
    };
    let log = case.fab.log(&red.job).unwrap_or_default(); // fail-open-allow: an empty run names nothing, and then no class lets the patch in
    let (before, at) = (|path: &str| text_at(repo, &red.base, path), |path: &str| text_at(repo, place, path));
    let look = Look { patch, ids: &red.ids, log: &log, change: &change, danger: &dangers, before: &before, at: &at };
    let known = |class: Class, said: Result<(), String>| (class, if git(repo, &["cat-file", "-e", &format!("{}^{{commit}}", red.base)], &[]).is_ok() { said } else { Err("what stood there before the change does not read".into()) });
    if refused {
        return known(Class::Types, may(Class::Types, &look));
    }
    match may(Class::Row, &look) {
        Ok(()) => known(Class::Row, Ok(())),
        Err(_) => known(Class::Program, may(Class::Program, &look)),
    }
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
        let classes = Class::ALL.into_iter().filter_map(|class| {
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
