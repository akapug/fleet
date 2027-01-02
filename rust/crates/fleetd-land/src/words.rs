//! What an author reads after `fleet land enter`: where the change is now, or what is wrong and the next step.

use crate::desk::Asked;
use crate::readers::Reader;
use crate::kinds::{Answer, Because, Change, ChangeId, Check, Entered, Fault, Landed, NoneOwed, Oid, Project, Proof, Readers, Refusal, TestId, TestsBehind, SECRETS, Through};
use crate::said::{faults, red, without_warnings};
use crate::seams::Lack;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const USAGE: &str = "usage: fleet land enter [SHA] [--repo DIR] [--dry] [--read-first] [--reader SEAT] [--message FILE] [--request N]\nPuts HEAD of this folder (or of DIR) on its project's main at once and says the commit and the milliseconds, or why not and the next step. Name as SHA the commit you tested: where HEAD is another one by now, nothing is handed in and both are named. Its tests run behind it; a change that breaks one goes out alone and its author is told. --dry runs the project's own secret scan and type check on HEAD as it is and publishes nothing. --read-first asks the door to hold this change until another model family runs fleet land read SHA, then land it by itself (even under dangers_mode=flag). --reader SEAT names the ONE seat the door asks to read a change that waits --read-first; it needs --read-first, and without it the door asks by the pair rule as today. Exit 0: it is on main. 1: it is refused, or a fault. 3: neither yet; it goes on by itself, and the same words again wait for the same answer. 5: people keep this project's main (the setting land.main): the lane was checked and is up as a branch, and a person merges it. Where a project takes one commit a change (commits: squash), its words are those in FILE (a title line, an empty line, a body), else those of the branch's one own commit. --request N lands pull request N of a project whose row says \"requests\", as it stands on its forge now: it is checked as every change, its title and text are the words, the forge's own squash merge makes it main, and it ends as merged. Its author or the project's lead asks.";

/// So begins what is said to one whose order has no answer yet. It is no refusal, so it has an exit code of its own.
pub const NOT_YET: &str = "no answer yet: ";

pub fn exit_code(why: &str) -> i32 {
    if why.starts_with(NOT_YET) { 3 } else { 1 }
}

/// The engine's answer to a try: whether a commit builds, merged onto main as it was then. Nothing of it lands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tried {
    /// None: it says neither.
    pub builds: Option<bool>,
    /// What the check printed.
    pub file: String,
    pub line: String,
}

const TRIED: [(&str, bool); 2] = [("tried, and it builds: ", true), ("tried, and it does not build: ", false)];
const TRIED_IN: &str = "; what it printed: ";

/// `by_part`: the project's command is told the parts, and checks no other.
pub fn say_tried(tip: &Oid, proof: &Proof, by_part: bool) -> String {
    let builds = match &proof.answer {
        Answer::Passed => true,
        Answer::Failed => false,
        Answer::NotAnswered(why) => return format!("tried, and nothing is known of {tip}: {why}"),
    };
    let first = TRIED.iter().find(|(_, b)| *b == builds).map_or("", |(said, _)| said);
    let s = proof.ended_ms.saturating_sub(proof.started_ms) as f64 / 1000.0;
    let checked = match &proof.check {
        Check::Types(parts) if by_part => format!("of its parts {} checked", parts.iter().map(String::as_str).collect::<Vec<_>>().join(", ")),
        _ => "all of the project checked".into(),
    };
    format!("{first}{tip} merged onto main at {}, {checked} in {s:.0} s on {}, and nothing landed{TRIED_IN}{}", proof.place.parent, proof.runner, proof.job)
}

pub fn read_tried(line: &str) -> Tried {
    let found = TRIED.iter().find(|(said, _)| line.starts_with(said)).zip(line.split_once(TRIED_IN));
    Tried { builds: found.map(|((_, builds), _)| *builds), file: found.map_or_else(String::new, |(_, (_, file))| file.to_owned()), line: line.to_owned() }
}

/// The one check of a project without an engine: the runner of its proofs is this setting, its job the file of what the
/// command printed.
pub const OWN_COMMAND: &str = "land.gate_cmd";

/// Reads what the check of a proof printed. None: nobody can say.
pub type Words<'a> = &'a dyn Fn(&Proof) -> Option<String>;

/// A commit that goes in no more by itself.
pub fn say_replaced(asked: &Asked) -> String {
    format!("not landed: {} ({}): a newer commit of this branch is handed in, and this one goes in no more", asked.branch, asked.tip)
}

pub const UNDO: &str = "usage: fleet land undo CHANGE|SHA [--read-first] WHY... [--preview] [--repo DIR]\n       fleet land undo --withdraw CHANGE|SHA [--repo DIR]\nWith --withdraw, an undo that is still being asked because main refused it is dropped, and the change stays on main.\nWith --read-first, the lane is held read-first: its next entry is refused until another model family runs fleet land read SHA on the new tip (a take-out by hand while a --no of another family stands on its tip holds it so too).\nTakes one landed change out of its project's main at once, as a new commit, and says that commit, or the later changes that stand on it. CHANGE is the name fleet land enter printed, SHA the commit on main. The name of a lane does where one of its landings is on main, and so does what follows its last / where one lane ends so; where more are, they are listed and nothing goes out. WHY goes to its author. --preview needs no WHY: it says what would go out, what landed after it on the same files and whether the revert applies cleanly, and changes nothing. Any other word that begins with -- is refused; a WHY that needs one is written after a lone --.";

/// Printed under a successful undo when the take-out holds the lane read-first for its next entry.
pub const UNDO_READ_FIRST: &str = "held read-first: its lane's next entry waits until another family runs fleet land read SHA on the new tip";

pub fn say_undo_taken(name: &str) -> String {
    format!("taken: {name} goes out of main in its turn; the result comes to your inbox by itself, and if it cannot go you are told why")
}

pub const READ: &str = "usage: fleet land read SHA [--area FOLDER] [WORDS...] [--repo DIR]\n       fleet land read SHA --fix COMMIT WHY... [--repo DIR]   (the cure of SHA, by the same code as fleet land unread fix SHA COMMIT WHY)\n       fleet land read SHA --no [--not-live] [--hand SEAT] WHY... [--repo DIR]\n       fleet land read SHA --not-mine WHY... [--repo DIR]\n       fleet land read SHA --retract WHY... [--repo DIR]\n       fleet land read SHA --hand [--repo DIR]\nWith --retract WHY, on a change that is on main, the seat that posted a finding takes it back: its line stays in the log, and the finding leaves the open set. Only the seat that posted it may take it back; WHY says why it was wrong. Before the change is on main a plain yes does it. What --not-live held stays held to its end.\nWith --no, a seat of another family than the author's holds exactly this commit, and one that is the same change after a merge of main: the door refuses it until there is a newer commit, or a later yes, or, where it is not read first anyway and the project names no reader for its author, its author enters it with --because. On a flagged change already on main, --no records a finding so it stays on console Work until KEEP or TAKE OUT (a cure still goes as a child commit, or fleet land unread fix). Every finding names its hand: the reader cures what it finds by default (or SEAT when --hand SEAT is given), unless another seat — such as the author — already claimed the hand first; the seat that holds the hand may give it on to the seat --hand names, and a second seat starting on it is told in one line who has it.\nWith --no --not-live, no version that holds SHA goes live either, whether it is flagged or not, and one still on trial goes back: for a fault that would do harm once it runs. Every other version goes. It ends by itself: with the cure (fleet land unread fix SHA COMMIT WHY names it), with SHA taken out of main, or after 6 hours. A --no without it holds no version back.\nWith --not-mine WHY, a seat of another family than the author's says it gives no word on this commit — a login, or another reader has it. It ends the wait for its author's reader at once, and it is no read: not for the first-rank list, the unread book, a no, or any count of reads. Only such a seat's word ends the hold; the author's own and one of his family do not.\nWith --hand alone, this seat claims the hand to cure findings on SHA (before a finding is posted, or on a landed change); if another seat already has it, it refuses with one line naming who has it.\nWith --area it says that this seat has read that area of the project whole, as it stands at that commit of main. Without, it says, here and with your words in the project's room, that this seat has read exactly this commit, whose failure would be silent or permanent. It counts from a seat of another family than the author's, both by their seat records. Where no record and no \"families\" of the project's row names the author's, two such seats of two different families read it. It may be said before the commit is handed in: then name all 40 signs. A change that was refused only for that then goes in by itself. Say what you opened, as FILE:LINE or \"nothing found in FILE\": words that name no file count all the same, and are recorded as BARE.";

pub const READ_BARE: &str = "it counts, and is recorded as BARE: say what you opened, as fleet land read SHA \"FILE:LINE what you saw\" or \"nothing found in FILE\"";

pub const TRY: &str = "usage: fleet land try [SHA] [--repo DIR]\nSays whether HEAD of this folder (or of DIR), or the commit SHA of it, builds on its project's main as that is now: the landing engine merges it for itself and runs the project's type check in a warm room nobody waits for, one such check at a time. Nothing lands, no row is written, and it counts for nothing when the commit is entered later. No test is run. Exit 0: it builds. 1: it does not, or no answer, and the line says which.";

pub const GIVEUP: &str = "usage: fleet land giveup LANE WHY... [--repo DIR]\nSays that a refused or waiting change on LANE is given up, so nobody is rung about it any more. Its author or the project's lead asks. A later fleet land enter on LANE starts a new ask. WHY goes into the log. Any other word that begins with -- is refused; a WHY that needs one is written after a lone --.";

pub const ROUND: &str = "usage: fleet land round [--repo DIR]\nAsks the landing engine of this folder's project (or of DIR) to begin the next full round behind main now without waiting out apart_ms, and says which head the round will begin on.";

/// No to an undo of a change that has no commit of its own on main.
pub fn say_through(change: &str, by: &Through) -> String {
    format!("{change} is on main only through {0}, by {1}. Next: undo {0}; {change} goes out with it and can then enter by itself", by.change.0, by.commit)
}

pub fn say_gone(change: &str, by: &Through, out: &Oid) -> String {
    format!("out of main already: {change} went with {} by {out}", by.change.0)
}

/// No to a commit that landed and of which a part is out. None: that part comes in again by itself, as what no person took out does.
pub fn say_lack(lack: &Lack, tip: &Oid, branch: &str) -> Option<String> {
    match lack {
        Lack::Own { because, .. } if crate::engine::is_own_out(because) => None,
        Lack::Own { change, because } => Some(format!("{tip} is on main without {}, which was taken out {because}. {}", change.0, say_cure_next(branch))),
        Lack::Part { commit, with, out } => Some(format!("{tip} is on main without {commit}, which went out with {} by {out}. Next: commit it again on {branch} (or its cure), then enter", with.0)),
        Lack::Through { .. } => None,
    }
}

/// What the author of a change that went out does next. Read as "commit a cure somewhere", it was done in a new lane, and
/// main got the cure without the change.
pub fn say_cure_next(branch: &str) -> String {
    format!("Next: commit the cure on THE SAME branch {branch} and enter it: the door then brings the whole change back with it. A new lane from main would bring only the cure.")
}

/// The line for each change that went out with another one.
pub fn say_with(with: &[ChangeId]) -> impl Iterator<Item = String> + '_ {
    with.iter().map(|c| format!("with it went {}, which was in only through it; its author enters it again as it is, and it lands by itself", c.0))
}

/// The lines after an undo, and whether the change is out. `with` went out with it.
pub fn say_undo(project: &Project, change: &ChangeId, undone: &Entered, with: &[ChangeId], ms: u64, words: Words) -> (bool, Vec<String>) {
    let why = match undone {
        Entered::Landed(l) => {
            let out = format!("{} is out of {} of {} by {} in {ms} ms", change.0, project.trunk, project.name, l.place.commit);
            return (true, std::iter::once(out).chain(say_with(with)).collect());
        }
        Entered::Refused(Refusal::Conflict { with, paths, words }) => {
            let with: Vec<&str> = with.iter().map(|c| c.0.as_str()).collect();
            let all = if with.is_empty() { "a later change".into() } else { with.join(", ") };
            return (false, vec![format!("not out: {}: {all} stands on it in {}", change.0, places(paths, words)), "next: undo those first, the newest first, or enter a change that cures it".into()]);
        }
        Entered::Refused(why) => why,
    };
    let (what, next) = refusal(&project.trunk, why, "another family reads the undo first", "", false, words, &[]);
    (false, vec![format!("not out: {}: {what}", change.0), format!("next: {next}")])
}

/// The lines, and whether the change is on main. `also` are the other reds of the batch that [Entered::Refused] came from:
/// none of them is the one the refusal names.
pub fn say(project: &Project, change: &Change, entered: &Entered, ms: u64, words: Words, also: &[Proof]) -> (bool, Vec<String>) {
    let who = format!("{} ({})", change.id.0, change.tip);
    let why = match entered {
        Entered::Landed(l) if l.change != change.id => {
            let by = &l.change.0;
            return (true, vec![format!("in, through {by}: {who} is on {} of {} by {}, which has all of it", project.trunk, project.name, l.place.commit), format!("if {by} is taken out, {} goes with it and the log says so; it then enters again as it is", change.id.0)]);
        }
        Entered::Landed(l) => {
            let mut out = vec![format!("landed {} on {} of {} in {ms} ms: {who} (later: fleet land where {})", l.place.commit, project.trunk, project.name, &l.place.commit.as_str()[..12])];
            if l.unread && !l.touched.dangers.is_empty() {
                let dangers = l.touched.human_labels();
                out.push(format!("flagged unread ({}): stands in console Work \"Changes you can take out\"; another family is asked to read it first rank", dangers.join(", ")));
            }
            for w in &l.waited {
                if w.take_out_ms > 0 {
                    out.push(format!("waited {} ms behind a take-out, which goes in first", w.take_out_ms));
                }
                if w.ms > w.take_out_ms {
                    out.push(format!("waited {} ms on {:?}", w.ms - w.take_out_ms, w.on));
                }
            }
            if project.tests_behind == TestsBehind::Own {
                out.push(crate::behind::OWN.into());
            } else if !l.chosen.is_empty() {
                out.push(format!("{} chosen tests run behind it", l.chosen_count()));
                // The author ran it: the likeliest chosen test as one command he can type before main runs it.
                // Good Times packs its whole test program into the command: 9,500 letters a landing in every reader's room.
                if let Some(command) = chosen_command(project, &l.chosen).filter(|c| c.len() <= 400) {
                    out.push(format!("to see it before main does: {command}"));
                }
            } else if !l.touched.dangers.is_empty() {
                let why = if l.none_owed == Some(NoneOwed::TooCostly) { "each test that points to what it touches costs more than chosen_core_ms" } else { "no test points to what it touches, or none is listed yet" };
                out.push(format!("!!!! 0 tests chosen for this danger: {why}"));
            }
            if let Some(added) = l.line_words() {
                out.push(added);
            }
            return (true, out);
        }
        Entered::Refused(why) => why,
    };
    let read_first = read_first_next(change);
    let reader_named = project.reader_ms(&change.author).is_some();
    let (what, next) = refusal(&project.trunk, why, &read_first, change.tip.as_str(), reader_named, words, also);
    let mut said = vec![format!("not landed: {who}: {what}"), format!("next: {next}")];
    // One that waits for a read is on its way in. Only a lane has a folder that fab made.
    if let (false, Some(lane)) = (matches!(why, Refusal::ReadFirst(_)), crate::desk::branch_of(&change.id).strip_prefix("lane/")) {
        said.push(format!("not to land after all: fab work release {lane} --superseded=REASON takes its folder away; its commits stay on the branch"));
    }
    (false, said)
}

/// One shell word, quoted only when it needs it.
fn shell_word(word: &str) -> String {
    if !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&b)) {
        return word.to_owned();
    }
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// The one command that shows the author the likeliest of a landing's chosen tests before main does (the author ran
/// it): for a Cargo test its name alone, for `fab test` to find in the tree; a Go or script test in front: its own
/// `go test` command; None when nothing was chosen, or when it cannot be said truly. Words only: no git, no job, and never
/// a condition.
pub fn chosen_command(project: &Project, chosen: &[TestId]) -> Option<String> {
    let first = chosen.first()?;
    // Go and script tests: the part is the module's folder (`go`) and the program a package path (`./suites`, `./cmd/fleet`).
    if first.part() == "go" && first.program().get(1).is_some_and(|p| p.starts_with("./")) && first.name() != "go vet" {
        let program = &first.program()[1];
        let name = first.name();
        let pattern = if name.starts_with("TestSuites/") { name.to_owned() } else { format!("^{name}$") };
        let inner = format!("cd go && go test {program} -run \"{pattern}\"");
        return Some(format!("fab test -- sh -c {}", shell_word(&inner)));
    }
    // A project whose tests are not Cargo, and in a Cargo one a test of no crate (program "./pkg", "(root)" or "(all)"):
    // the runner of the project's own `test` row, when it names one test.
    let cargo = project.tests.iter().any(|w| w.contains("land-tests-cargo"));
    let program = first.program().get(1).map(String::as_str).unwrap_or("");
    if !cargo || program.starts_with("./") || program.starts_with('(') {
        if project.test.is_empty() {
            return None;
        }
        let [part, program, name] = <[String; 3]>::from(first.clone());
        let words: Vec<String> = project.test.iter()
            .map(|w| w.replace("{part}", &part).replace("{program}", &program).replace("{name}", &name))
            .collect();
        let run = words.iter().map(|w| shell_word(w)).collect::<Vec<_>>().join(" ");
        return Some(if cargo { format!("fab test -- {run}") } else { run });
    }
    // Cargo: `fab test NAME` reads package and target from the Cargo.toml that declares the test (go/client/internal/byname).
    // It takes no name with a blank in it (a doc test has some).
    (!first.name().contains(' ')).then(|| format!("fab test {}", shell_word(first.name())))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestsAsked {
    pub tip: Oid,
    pub count: usize,
    pub line: String,
}

const TESTS_ASKED: &str = "tests asked: ";

pub fn say_tests_asked(tip: &Oid, tests: &[TestId], project: &Project) -> String {
    let asked = TestsAsked { tip: tip.clone(), count: tests.len(), line: tests_behind(project, tests) };
    format!("{TESTS_ASKED}{}", serde_json::to_string(&asked).unwrap_or_default())
}

/// What a row that [say_tests_asked] wrote says.
pub fn tests_asked(did: &str) -> Option<TestsAsked> {
    serde_json::from_str(did.strip_prefix(TESTS_ASKED)?).ok()
}

pub fn tests_behind(project: &Project, picked: &[TestId]) -> String {
    // The same reading of "one bare word" chosen_command makes of the likeliest test.
    let cargo = project.tests.iter().any(|w| w.contains("land-tests-cargo"));
    let bare = |t: &TestId| {
        let program = t.program().get(1).map(String::as_str).unwrap_or("");
        (cargo && !program.starts_with("./") && !program.starts_with('(') && !t.name().contains(' ')).then(|| shell_word(t.name()))
    };
    let sayable: Vec<&TestId> = picked.iter().filter(|t| bare(t).is_some()).collect();
    if sayable.is_empty() {
        return String::new();
    }
    let names = sayable.iter().filter_map(|t| bare(t)).collect::<Vec<_>>().join(" ");
    let (mut words, modules) = if sayable.len() <= 12 && format!("fab test {names}").len() <= 400 {
        (names, false)
    } else {
        let mut seen: Vec<String> = Vec::new();
        for t in &sayable {
            let word = match t.name().rsplit_once("::") {
                Some((module, _)) if !module.is_empty() => format!("{module}::"),
                _ => shell_word(t.name()),
            };
            if !seen.contains(&word) {
                seen.push(word);
            }
        }
        (seen.join(" "), true)
    };
    if words.len() > 800 {
        let mut parts = std::collections::BTreeMap::<&str, usize>::new();
        for t in picked {
            *parts.entry(t.part()).or_default() += 1;
        }
        let mut parts: Vec<_> = parts.into_iter().collect();
        parts.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        let more = parts.len().saturating_sub(8);
        let said = parts.iter().take(8).map(|(part, n)| format!("{part} {n}")).collect::<Vec<_>>().join(", ");
        return if more == 0 { said } else { format!("{said} and {more} more parts") };
    }
    let mut notes = Vec::new();
    if modules {
        notes.push("by module".to_owned());
    }
    if sayable.len() < picked.len() {
        notes.push(format!("{} it cannot name", picked.len() - sayable.len()));
    }
    if !notes.is_empty() {
        words.push_str(&format!(" — {}", notes.join(", ")));
    }
    format!("fab test {words}")
}

fn read_first_next(change: &Change) -> String {
    if crate::readers::is_unknown(&change.author_family) {
        format!("no record names the model family of {0}, so two seats of two different families, neither of them {0}, read it; one is not enough. Each says fleet land read {1} WORDS (or fleet land read {1} --no WHY), and after the second it goes in by itself", change.author, change.tip)
    } else {
        format!("a seat of another family than {0} ({1}) reads it and says fleet land read {2} (or fleet land read {2} --no WHY): then it goes in by itself", change.author, change.author_family, change.tip)
    }
}

/// How that line under a refusal starts.
pub const READ_SO_FAR: &str = "read so far by ";
/// So many seats are named that may read a change.
const SEATS: usize = 8;

fn named(seats: &[Reader]) -> String {
    let mut once: Vec<String> = Vec::new();
    for (seat, family) in seats {
        let one = format!("{seat} ({})", family.trim());
        if !once.contains(&one) {
            once.push(one);
        }
    }
    once.join(", ")
}

/// Under the refusal of a change whose author's family nobody knows: who has read it, by name who may, and how long it waits.
/// `may` are the project's seats of a known family that may read it. Whoever is of no other family than those who have read it
/// would be no second one, and is not named.
pub fn say_guest_waits(project: &Project, change: &Change, read: &[Reader], may: Result<Vec<Reader>, Fault>, waited_ms: u64) -> String {
    let so_far = if read.is_empty() { "nobody".into() } else { named(read) };
    let min = waited_ms / 60_000;
    let next = match may {
        Err(Fault(why)) => format!("which seats of {} may read it is not known now: {why}", project.name),
        Ok(all) => {
            let all: Vec<Reader> = all.into_iter().filter(|(seat, family)| {
                let with = [read, &[(seat.clone(), family.clone())]].concat();
                let is_more = if read.is_empty() { crate::readers::counts(seat, family, &change.author, &change.author_family) } else { crate::readers::enough(&change.author, &change.author_family, &with) };
                is_more && !read.iter().any(|(by, _)| crate::desk::seat_of(by).eq_ignore_ascii_case(seat))
            }).collect();
            let others = if project.readers == Readers::Fleet { "; so may any other seat of a known family" } else { "" };
            match (all.len(), read.is_empty()) {
                (0, true) => format!("the records of {} name no seat with a known family that may read it{others}", project.name),
                (0, false) => format!("the records of {} name no seat of another known family that may be the second{others}", project.name),
                (n, first) => format!("of the seats of {} these may {}, by their records: {}{}{others}", project.name, if first { "read it" } else { "be the second" }, named(&all[..n.min(SEATS)]), if n > SEATS { format!(" and {} more", n - SEATS) } else { String::new() }),
            }
        }
    };
    format!("{READ_SO_FAR}{so_far}; it has waited {min} min since it was first handed in; {next}")
}

/// By whose reading the change of such an author is in.
pub fn say_guest_in(change: &Change, read: &[Reader]) -> String {
    format!("read first by {}: seats of two families, because no record names that of {}", named(read), change.author)
}

fn places(paths: &[String], words: &BTreeMap<String, String>) -> String {
    let one = |p: &String| words.get(p).map_or_else(|| p.clone(), |said| format!("{p}: {said}"));
    paths.iter().map(one).collect::<Vec<_>>().join(", ")
}

/// Under the refusal of a type check or a test, the first lines that say why. Nothing else is quoted: what the look at what
/// a change adds prints can hold a private name or a secret, so none of it is repeated ([source_checks_leg] takes the names of tests).
fn reason(proof: &Proof, words: Words) -> String {
    let lines: Vec<String> = match &proof.check {
        Check::Types(_) => words(proof).map_or_else(Vec::new, |said| {
            // What was built can have "error" in its name, and the last line of a compiler only counts the others.
            let is_one = |l: &&str| {
                let l = l.to_lowercase();
                (l.contains("error:") || l.contains("error[")) && !l.starts_with("error: could not compile") && !l.starts_with("error: aborting")
            };
            let marked = faults(&without_warnings(&said));
            let all: Vec<&str> = marked.lines().filter(is_one).collect();
            let more = all.len().saturating_sub(SHOWN);
            all.into_iter().take(SHOWN).map(cut).chain((more > 0).then(|| format!("and {more} more"))).collect()
        }),
        Check::Test(_) => words(proof).map_or_else(Vec::new, |said| said.lines().skip_while(|l| !l.contains("panicked at")).take(2).map(cut).collect()),
        Check::Secrets | Check::Lints => Vec::new(),
    };
    lines.iter().map(|l| format!("\n  {l}")).collect()
}

/// The reds of the same batch beside the one already said. What a check printed is quoted of none of them — a look may
/// hold a secret, a compiler's error a private name — so each is its check's own name and its job, each once.
fn also_red(also: &[Proof]) -> String {
    let mut said: Vec<String> = Vec::new();
    for proof in also {
        let own = if proof.job.starts_with('/') { proof.job.clone() } else { format!("{} job {}", proof.runner, proof.job) };
        let line = match &proof.check {
            Check::Secrets => SECRETS.into(),
            Check::Types(_) => "the type check".into(),
            Check::Lints => "the check behind main".into(),
            Check::Test(test) => format!("the test {test}"),
        };
        let line = format!("{line} is red too ({own})");
        if !said.contains(&line) {
            said.push(line);
        }
    }
    match said.as_slice() {
        [] => String::new(),
        [one] => format!(" Also red: {one}."),
        many => format!(" Also red: {}.", many.join("; ")),
    }
}

/// The legs of the secrets look whose findings hold no secret: they judge what the change adds by its own shape, so what
/// they print names a test or a file and never a value read out of one. `leak` is not here and never can be: it reads
/// the content itself. A leg joins this list by carrying no secret in its findings, and every other leg stays out.
pub const SECRET_FREE_LEGS: [&str; 7] = ["test-size", "gofmt", "store-placement", "stub-census", "danger-tests", "export-decides", "settings-readers"];

/// A file-reading test leg of the secrets look (`fleetd-source-checks` or `checks-go-tests`), when by its own words
/// it is the one that refused: names only validated test names from `"  FAILED: "` lines plus the reproduce command,
/// and never any panic text or arbitrary output. None where that is in doubt or when `failed checks:` names a check
/// ([secret_free_leg] takes those).
fn source_checks_leg(said: &str) -> Option<String> {
    if said.lines().any(|l| l.starts_with("failed checks:")) {
        return None;
    }
    let leg = if said.lines().any(|l| l.starts_with("land-secrets-check: the fleetd-source-checks leg refused")) {
        "fleetd-source-checks"
    } else if said.lines().any(|l| l.starts_with("land-secrets-check: the checks-go-tests leg refused")) {
        "checks-go-tests"
    } else {
        return None;
    };
    // Each refused test prints `  FAILED: name`, its finding lines, then its own `  reproduce: cmd`; pair them so the
    // answer carries the command the leg itself names — a checks test, the fabclient flag table, or a script test —
    // rather than one guessed from the name's shape (a flag-table test is no checks-module test).
    let mut tests: Vec<(&str, Option<&str>)> = Vec::new();
    let mut wants_repro = false;
    for line in said.lines() {
        if let Some(name) = line.strip_prefix("  FAILED: ") {
            wants_repro = false;
            if !name.is_empty()
                && name.bytes().all(|b| {
                    b.is_ascii_alphanumeric()
                        || b == b'_'
                        || (leg == "fleetd-source-checks" && b == b':')
                        // the checks-go-tests leg also names a script test by its repo path (scripts/public-release-walk-test)
                        || (leg == "checks-go-tests" && (b == b'/' || b == b'-' || b == b'.'))
                })
            {
                tests.push((name, None));
                wants_repro = true;
            }
            continue;
        }
        if wants_repro {
            if let Some(cmd) = line.strip_prefix("  reproduce: ") {
                // The leg's own command, bounded to what its printed shapes can hold; anything else is not carried.
                if !cmd.is_empty() && cmd.bytes().all(|b| b.is_ascii_alphanumeric() || b" _&()/^.$'=-:".contains(&b)) {
                    if let Some(last) = tests.last_mut() {
                        last.1 = Some(cmd);
                    }
                }
                wants_repro = false;
            } else if !line.starts_with("    ") {
                wants_repro = false;
            }
        }
    }
    let (first, first_repro) = *tests.first()?;
    let more = tests.len().saturating_sub(SHOWN);
    let more = if more > 0 { format!(" and {more} more") } else { String::new() };
    let listed = tests.iter().take(SHOWN).map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
    let repro = match first_repro {
        Some(cmd) => cmd.to_owned(),
        // No reproduce line of the leg's own: the command its leg's shape implies, as before.
        None if first.contains('/') => format!("python3 {first}"),
        None if leg == "fleetd-source-checks" => {
            format!("cargo test --manifest-path rust/Cargo.toml --offline --package fleetd-source-checks --test suite -- --exact {first}")
        }
        None => format!("(cd checks && go test -count=1 -run '^{first}$' .)"),
    };
    Some(format!(
        "the {leg} leg of the look refused, not the leak scan: {listed}{more}. Reproduce: {repro}"
    ))
}

/// The lines of the look's output that are not a finding: the remedy a leg prints under its own findings, the notes it
/// says without refusing, what it could not judge, the names it answers with ([secret_free_leg]) and its own words.
const NOT_A_FINDING: [&str; 5] = ["remedy ", "note: ", "not checked: ", "land-secrets-check: ", "failed checks:"];

/// What the look said, where EVERY check it names behind `failed checks:` is one of [SECRET_FREE_LEGS]: each of those
/// names, and its own finding lines, at most [SHOWN] of [WIDE] characters each. Those findings are the look's own
/// printed lines that are not one of [NOT_A_FINDING], which is exactly what the checks named there printed: a check
/// whose findings are only notes never enters that line. None where any named check is not on the list (`leak` above
/// all), or where the output holds no finding: then nothing of it is shown, as before.
fn secret_free_leg(said: &str) -> Option<String> {
    let mut names: Vec<&str> = Vec::new();
    for line in said.lines().filter_map(|l| l.strip_prefix("failed checks:")) {
        let named: Vec<&str> = line.split_whitespace().collect();
        if named.is_empty() || !named.iter().all(|n| SECRET_FREE_LEGS.contains(n)) {
            return None;
        }
        for name in named {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    // No `failed checks:` line at all names nothing, and so is no answer here: [source_checks_leg] has it, and its own
    // validated test names are the only thing that may be shown of such an output.
    if names.is_empty() {
        return None;
    }
    let findings: Vec<&str> = said.lines().filter(|l| !NOT_A_FINDING.iter().any(|p| l.starts_with(p))).collect();
    findings.first()?;
    let more = findings.len().saturating_sub(SHOWN);
    let more = if more > 0 { format!(" and {more} more") } else { String::new() };
    let shown = findings.iter().take(SHOWN).map(|l| format!("\n  {}", cut_to(l, WIDE_FINDING))).collect::<String>();
    Some(format!("the {} leg{} of the look refused, not the leak scan:{shown}{more}", names.join(", "), if names.len() > 1 { "s" } else { "" }))
}

/// So many errors, each cut to so many characters.
const SHOWN: usize = 3;
const WIDE: usize = 200;

/// A finding of a leg whose findings hold no secret ([SECRET_FREE_LEGS]) is cut wider than a compiler's error: test-size
/// names the tests that may go at the END of its one line, about 400 characters in, and a cut of [WIDE] would give the
/// author the refusal and not the way out.
const WIDE_FINDING: usize = 1200;

fn cut_to(line: &str, wide: usize) -> String {
    line.chars().take(wide).collect()
}

/// The names behind `failed checks:` that are on [SECRET_FREE_LEGS], in the order they were first said, each once.
/// None where any named check is not on the list (`leak` above all), or where no `failed checks:` line names any.
/// Never a word of the output: only the names that stand on the list.
pub fn legs(said: &str) -> Option<Vec<String>> {
    let mut names: Vec<&str> = Vec::new();
    for line in said.lines().filter_map(|l| l.strip_prefix("failed checks:")) {
        let named: Vec<&str> = line.split_whitespace().collect();
        if named.is_empty() || !named.iter().all(|n| SECRET_FREE_LEGS.contains(n)) {
            return None;
        }
        for name in named {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    if names.is_empty() {
        return None;
    }
    Some(names.into_iter().map(String::from).collect())
}

fn cut(line: &str) -> String {
    cut_to(line, WIDE)
}

/// So begins what is said where people keep a project's main: Fleet moves it for nobody.
pub const KEPT: &str = "main is kept by people here";
/// How `fleet land enter` ends where the lane is handed to those people as a branch. No 0, for it is not on main; no 1, for nothing
/// is to be cured; no 3, for nothing goes on by itself.
pub const HANDED: i32 = 5;

pub fn say_kept(project: &str) -> String {
    format!("{KEPT} (the setting land.main of {project} is keep), so nothing was put on it and nothing taken out. Next: fleet land enter, from the folder of a change, hands it over as a branch, and a person merges that; what has to leave main a person takes out too")
}

/// So begins what is said of what waits until the push check can read who can see the remote. It is no refusal.
pub const BLIND: &str = "waits for GitHub's sign-in: ";

/// By the hook's words: what it could not read. The rest of its line is for a push by hand.
pub fn say_blind(hook: &str) -> String {
    let line = hook.lines().find_map(|l| l.split_once(crate::enter_merge::BLIND)).map_or("", |(before, _)| before);
    let cause = line.split_once("REFUSED").map_or(line, |(_, cause)| cause).trim_matches([':', ' ']);
    format!("{BLIND}the push check could not read who can see the remote, so it judged nothing: {}. Next: cure nothing; it can go in when `gh auth status` is well again", cut_to(cause, 300))
}

/// What the author hears of it, once, where an engine goes on with it.
pub fn say_waits(asked: &Asked, why: &str) -> String {
    let cause = why.strip_prefix(BLIND).unwrap_or(why).split(" Next: ").next().unwrap_or_default();
    format!("{BLIND}{} ({}) is accepted and not on main yet: {cause} Nothing is wrong with the change, so cure nothing and do not enter it again: it goes in by itself when the check reads again, and its answer comes then", asked.branch, asked.tip)
}

/// A text without the lines that credit a tool or name our own records.
pub fn uncredited(text: &str) -> String {
    crate::enter::squash::uncredited(text)
}

/// What is red, and the next step, where no change stands in the log.
pub fn say_red(trunk: &str, red: &Proof, words: Words) -> (String, String) {
    refusal(trunk, &Refusal::Red(Box::new(red.clone())), "", "", false, words, &[])
}

/// Said of a change that main has all of, and no commit of it.
pub const NOTHING: &str = "it brings nothing that main lacks, so nothing was landed";

/// How the refusal of a change starts that merged its own take-out.
const TAKEN_BACK: &str = "main has none of it: ";

/// The half of cargo's own line that says the lock file cannot be updated under `--locked`: "cannot update the lock file
/// <path> because --locked was passed to prevent this". Read from what a type check printed, never quoted of it.
const LOCK_FILE: &str = "cannot update the lock file";

pub fn say_taken_back(out: &Oid) -> String {
    format!("{TAKEN_BACK}its landing was taken out by {out}, and your merge of main took it out of this branch again. Next: git revert --no-edit {out} on this branch, the cure on top, then fleet land enter")
}

/// What is wrong, and the next step.
fn refusal(trunk: &str, why: &Refusal, read_first: &str, tip: &str, reader_named: bool, words: Words, also: &[Proof]) -> (String, String) {
    match why {
        Refusal::NotAllowed(said) if is_no(why) && reader_named => {
            let by = crate::desk::seat_of(said.split(" of family ").next().unwrap_or_default());
            (said.clone(), format!("cure it in a newer commit and enter that one (this same commit gets this same answer each time, and goes in by itself once the no is lifted: do not enter it in a loop); or, where you hold the no to be wrong, ask {by}, who said it, or another reader to read it again: {by}'s fleet land read {tip} lifts it, another family's with words (fleet land read {tip} WORDS)"))
        }
        Refusal::NotAllowed(said) if is_no(why) => (said.clone(), format!("cure it in a newer commit and enter that one (this same commit gets this same answer each time, and goes in by itself once the no is lifted: do not enter it in a loop); or a seat of a family that wrote no part of it says fleet land read {tip} WORDS after it, and it goes in (where no record names your family: two seats of two families); or, only where it is not read first anyway, enter it again with --because REASON, which is logged and told to who said no")),
        Refusal::Conflict { with, paths, words } => {
            let with: Vec<&str> = with.iter().map(|c| c.0.as_str()).collect();
            let with = if with.is_empty() { String::new() } else { format!(" (changed there by {})", with.join(", ")) };
            (format!("it conflicts with {} in {}{with}", trunk, places(paths, words)), format!("merge {} into the branch, commit, and enter again", trunk))
        }
        Refusal::Red(proof) if proof.runner == OWN_COMMAND => {
            let red = red(&words(proof).unwrap_or_default());
            let more = red.tests.len().saturating_sub(SHOWN);
            let more = if more > 0 { format!(" and {more} more") } else { String::new() };
            let failed = if red.tests.is_empty() { String::new() } else { format!(". Failed: {}{more}", red.tests.iter().take(SHOWN).map(|t| cut(t)).collect::<Vec<_>>().join(", ")) };
            let lines: String = red.last.iter().map(|l| format!("\n  {}", cut(l))).collect();
            let all = red.job.map_or_else(|| format!("cat {}", fleetd_infra::shell::quote(&proof.job)), |job| format!("fab job log {job}"));
            (format!("the project's test command is red when merged onto {trunk} at {}{failed}{lines}", proof.place.parent), format!("cure it, commit, and enter again. All that the command said: {all}"))
        }
        Refusal::Red(proof) => {
            // Only a leg whose findings hold no secret has its refusal named here ([SECRET_FREE_LEGS]); what the
            // other legs print can hold a secret, so of them nothing of the output is repeated.
            if let Some(said) = words(proof).filter(|_| proof.check == Check::Secrets) {
                let all = if proof.job.starts_with('/') { proof.job.clone() } else { format!("{} job {}", proof.runner, proof.job) };
                if let Some(leg) = source_checks_leg(&said).or_else(|| secret_free_leg(&said)) {
                    return (leg, format!("cure it, commit, and enter again. All that was said: {all}"));
                }
            }
            let check = match &proof.check {
                Check::Secrets => SECRETS.into(),
                Check::Types(_) => "the type check".into(),
                Check::Lints => "the check behind main".into(),
                Check::Test(test) => format!("the test {test}"),
            };
            // What the check said can hold a private name, so it is not repeated here.
            let own = if proof.job.starts_with('/') { proof.job.clone() } else { format!("{} job {}", proof.runner, proof.job) };
            // A check that ran --locked and could not update the lock file says so in its own words, and those words
            // name what is missing but not the command to type. The command, and only that, is added here.
            let lock = matches!(&proof.check, Check::Types(_)) && words(proof).is_some_and(|said| said.contains(LOCK_FILE));
            let lock = if lock { " your lane changes a dependency: commit rust/Cargo.lock with it" } else { "" };
            let also = also_red(also);
            (format!("{check} is red when merged onto {trunk} at {}; its own words are in {own}{}{also}", proof.place.parent, reason(proof, words)), match proof.check {
                // The look goes on past its first finding, and the author who reads one line of it comes back for the next.
                Check::Secrets => {
                    let all = if proof.job.starts_with('/') { format!("cat {}", fleetd_infra::shell::quote(&proof.job)) } else { format!("fab job log {}", proof.job) };
                    format!("read {own} whole, for it can hold more than one finding: {all}. Cure them all, commit, and enter again")
                }
                _ => format!("read {own}, cure it, commit, and enter again{lock}"),
            })
        }
        Refusal::ReadFirst(dangers) => {
            if dangers.len() == 1 && dangers.contains(&crate::kinds::Danger::Asked) {
                ("another family was asked to read it first".to_owned(), read_first.to_owned())
            } else {
                let dangers: Vec<&str> = dangers.iter().map(|d| d.name()).collect();
                (format!("its failure would be silent or permanent ({})", dangers.join(", ")), read_first.to_owned())
            }
        }
        Refusal::NotAllowed(why) if why == NOTHING => (why.clone(), format!("look at the branch's own diff against {trunk}")),
        Refusal::NotAllowed(why) if why.starts_with(REQUEST) || why.starts_with(KEPT) || why.starts_with(GUARD_GONE) || why.starts_with(TAKEN_BACK) => why.split_once(" Next: ").map_or_else(|| (why.clone(), "look at the request".into()), |(what, next)| (what.to_owned(), next.to_owned())),
        Refusal::NotAllowed(why) => (why.clone(), "a seat of that project enters it".into()),
        Refusal::Hook(words) => (format!("the project's pre-push hook refuses it, in its own words:\n{words}"), "cure what it names, commit, and enter again".into()),
    }
}

const PASS_LOST: &str = "pass lost: ";
const PASS_AGAIN: &str = " is checked again: ";

/// A pass that does not count any more. The way in counts these rows, so [whose_pass] reads what this writes.
pub fn say_pass_lost(change: &ChangeId, head: &Oid, why: &str) -> String {
    format!("{PASS_LOST}{}{PASS_AGAIN}main moved to {head}, and {why}", change.0)
}

pub fn whose_pass(did: &str) -> Option<ChangeId> {
    Some(ChangeId(did.strip_prefix(PASS_LOST)?.split_once(PASS_AGAIN)?.0.into()))
}

/// One push to main, by the clock of the log.
pub fn say_pushed(began_ms: u64, ended_ms: u64, changes: usize, landed: impl Into<Option<bool>>) -> String {
    let outcome = match landed.into() {
        Some(true) => "",
        Some(false) => ", main did not take it",
        None => ", whether main took it is UNKNOWN",
    };
    format!("push: began {began_ms}, ended {ended_ms}, changes {changes}{outcome}")
}

/// How long a change that could go in stood behind the turn of another.
pub fn say_waited(change: &ChangeId, who: &str, ms: u64) -> String {
    format!("turn: {} waited {ms} ms behind {who}", change.0)
}

const JUDGED: &str = "judged: ";

/// Why the project's judge wants a reader for `c`, or wanted one that it has had.
pub fn say_judged(c: &Change, said: &std::collections::BTreeMap<crate::kinds::Danger, String>) -> String {
    let why: Vec<String> = said.iter().map(|(d, why)| format!("{}: {why}", d.name())).collect();
    format!("{JUDGED}{} ({}): {}", c.id.0, c.tip, why.join("; "))
}

/// The commit and the words of a row that [say_judged] wrote.
pub fn judged(did: &str) -> Option<(Oid, &str)> {
    let (tip, words) = did.strip_prefix(JUDGED)?.split_once(" (")?.1.split_once("): ")?;
    Some((Oid::try_from(tip.to_owned()).ok()?, words))
}

const AGAINST: &str = "goes against: ";

/// The landings that a red type check of `c` speaks of.
pub fn say_against(c: &Change, with: &[ChangeId]) -> String {
    let with: Vec<&str> = with.iter().map(|w| w.0.as_str()).collect();
    format!("{AGAINST}{} ({}): what it says is about what {} changed on main since this one began", c.id.0, c.tip, with.join(", "))
}

/// The commit and the words of a row that [say_against] wrote.
pub fn against(did: &str) -> Option<(Oid, &str)> {
    let (tip, words) = did.strip_prefix(AGAINST)?.split_once(" (")?.1.split_once("): ")?;
    Some((Oid::try_from(tip.to_owned()).ok()?, words))
}

const READ_AS: &str = "read before: ";

/// Engine-emitted first-rank reader ask when a flagged change lands unread under `dangers_mode = "flag"`.
pub const READ_ASK: &str = "read asked: ";

pub const READ_HOW: &str = "\n1. Attack each guard, filter, stored state and number in the diff with a concrete input that breaks it: two actors at once or one after the other (the second overwrites the first), absent against empty against unreadable (.ok(), a default, an empty list), a fallback wider than what it stands in for, a position (first word, first match) taken for a meaning, a clamp or an order of steps that throws something away.\n2. Follow every changed field, argument and started program past the diff to its end: callers, callees, the environment it runs in. Where is the value dropped?\n3. Prove the suspicion in the code of that commit before you call it a fault: path:line and the input that reaches it. Style, wording and missing tests are no faults. No guess.\nFound one: fleet land unread found SHA WHY; cured: fleet land read SHA --fix COMMIT WORDS.";

/// Structured beat line written by the door at landing time when a flagged change lands unread.
pub fn say_flagged_ask(landed: &Landed) -> String {
    let dangers = landed.touched.danger_labels();
    let urgency = if landed.touched.dangers.iter().any(|d| d.veto_rank() == 0) { "urgent first rank" } else { "first rank" };
    format!(
        "{READ_ASK}{} ({}) by {} [{urgency}; {}]: another family reads it after landing",
        landed.change.0,
        landed.place.commit,
        crate::desk::seat_of(&landed.author),
        dangers.join(", ")
    ) + READ_HOW
}

/// A change that needs no new reader: this commit of it was read, and `c` holds the same.
pub fn say_read_as(c: &Change, by: &str, read: &Oid) -> String {
    format!("{READ_AS}{} ({}): read by {by} as {read}, the same change", c.id.0, c.tip)
}

/// The commit and the words of a row that [say_read_as] wrote.
pub fn read_as(did: &str) -> Option<(Oid, &str)> {
    let (tip, words) = did.strip_prefix(READ_AS)?.split_once(" (")?.1.split_once("): ")?;
    Some((Oid::try_from(tip.to_owned()).ok()?, words))
}

const NO: &str = "no: ";
const HAND: &str = "hand: ";
const READ_FIRST_ASKED: &str = "read first asked: ";

/// Recorded when `Door::enter` receives a `read_first: true` change directly without a prior `Event::Asked` row,
/// or when a manual take-out holds a lane read-first (`undo: Some(take_out_commit)`).
/// Written as a beat so older engines read the log cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadFirstAsked {
    pub branch: String,
    pub tip: Oid,
    pub author: String,
    pub family: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo: Option<Oid>,
}

pub fn say_read_first_asked(rf: &ReadFirstAsked) -> String {
    format!("{READ_FIRST_ASKED}{}", serde_json::to_string(rf).unwrap_or_default())
}

pub fn read_first_asked(did: &str) -> Option<ReadFirstAsked> {
    serde_json::from_str(did.strip_prefix(READ_FIRST_ASKED)?).ok()
}

/// A reader of another family said no to a commit. It is written as the other words of the way in are, so that an engine
/// that does not know it reads the log all the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct No {
    pub tip: Oid,
    pub by: String,
    pub family: String,
    pub why: String,
    /// Who cures this finding: the reader by default, whoever claimed the hand first (for example, the author), or the
    /// seat the holder gives it on to. Absent in older log rows: defaults to `seat_of(&by)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hand: Option<String>,
}

impl No {
    /// The words of the refusal, and by them it is known that its author heard of this no.
    pub fn refusal(&self) -> String {
        format!("{} of family {}{SAID_NO}{}", self.by, self.family, self.why)
    }

    /// The words of the refusal of `tip`: of the commit this no was said of when that is `tip` itself, and naming that
    /// older commit, which `tip` builds on, when it is not.
    pub fn refusal_of(&self, tip: &Oid) -> String {
        if self.tip == *tip {
            return self.refusal();
        }
        self.refusal_before()
    }

    /// The words of the refusal where the no was said of an older commit than the one refused: it names that commit.
    pub fn refusal_before(&self) -> String {
        format!("{} of family {} said no to {}, which this tip builds on: {}; a yes on this tip by a seat of a family that wrote no part of it lifts it", self.by, self.family, &self.tip.as_str()[..12], self.why)
    }

    /// The words of the refusal of a commit that makes the refused change again: a newer one with nothing cured.
    pub fn refusal_again(&self) -> String {
        format!("{} of family {} said no to {}{SAID_NO_SAME}{}; cure what it names, or a yes on this tip by a seat of a family that wrote no part of it lifts it", self.by, self.family, &self.tip.as_str()[..12], self.why)
    }

    /// Who holds the hand to cure this finding: `hand` when named, else the reader who said no.
    pub fn holder(&self) -> &str {
        self.hand.as_deref().filter(|s| !s.is_empty()).unwrap_or_else(|| crate::desk::seat_of(&self.by))
    }
}

/// How the words of a yes begin whose reader has seen the no that it takes back.
pub const NO_IS_WRONG: &str = "the no is wrong: ";

/// Said to a yes with words of its own while a no of another reader stands on the same commit: it would take that no back unseen.
pub fn say_yes_over_no(no: &No) -> String {
    format!("not booked: {} said no to this same commit, and your yes would let it in: {} Next: look at that first; if it is wrong, fleet land read {} '{NO_IS_WRONG}WHY'; if it is right, leave the no", no.by, no.why, no.tip)
}

/// One seat holds the hand to cure findings on `tip` (or its change/landing). Written as a beat so an older reader ignores
/// it cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hand {
    pub tip: Oid,
    pub by: String,
}

pub fn say_hand(hand: &Hand) -> String {
    format!("{HAND}{}", serde_json::to_string(hand).unwrap_or_default())
}

/// The hand of a row that [say_hand] wrote.
pub fn hand(did: &str) -> Option<Hand> {
    serde_json::from_str(did.strip_prefix(HAND)?).ok()
}

const NOT_MINE: &str = "not mine: ";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotMine {
    pub tip: Oid,
    pub by: String,
    pub family: String,
    pub why: String,
}

pub fn say_not_mine(nm: &NotMine) -> String {
    format!("{NOT_MINE}{}", serde_json::to_string(nm).unwrap_or_default())
}

/// The word of a row that [say_not_mine] wrote.
pub fn not_mine(did: &str) -> Option<NotMine> {
    serde_json::from_str(did.strip_prefix(NOT_MINE)?).ok()
}

const RETRACT: &str = "retract: ";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retract {
    /// The commit the finding was posted on.
    pub tip: Oid,
    /// The rest of the change's commits, so the mark finds the landing however the finding named it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commits: Vec<Oid>,
    pub by: String,
    pub family: String,
    pub why: String,
}

pub fn say_retract(r: &Retract) -> String {
    format!("{RETRACT}{}", serde_json::to_string(r).unwrap_or_default())
}

/// The retract of a row that [say_retract] wrote.
pub fn retract(did: &str) -> Option<Retract> {
    serde_json::from_str(did.strip_prefix(RETRACT)?).ok()
}

/// One line naming who cures a finding: either the new/same holder (`already == false`), or an existing holder when a second
/// seat touches the same finding (`already == true`).
pub fn say_finding_hand(holder: &str, already: bool) -> String {
    if already {
        format!("hand: {holder} already has this finding")
    } else {
        format!("hand: {holder} cures this finding")
    }
}

/// Weekly count of findings and double-cure collisions in a landing log (`now_ms - 7d ..= now_ms`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FindingDoubles {
    /// Total findings (`words::No` + `Event::ReadAfter` with `fix` or non-empty `why`) in the window.
    pub findings: usize,
    /// Distinct changes/commits where >= 2 seats posted a finding in the window.
    pub double_findings: usize,
    /// Pairs of landings within 60 min by distinct authors touching the exact same 1..=3 files.
    pub double_cures: usize,
}

/// Counts findings, multi-seat finding collisions, and 60-minute same-file multi-author landing pairs in the last 7 days.
pub fn finding_doubles_in_week(rows: &[crate::log::Entry], now_ms: u64) -> FindingDoubles {
    use crate::log::Event;
    use std::collections::{BTreeSet, HashMap};

    const WEEK_MS: u64 = 7 * 86_400_000;
    const WINDOW_MS: u64 = 3_600_000;
    let since = now_ms.saturating_sub(WEEK_MS);

    // Map each landed commit and lane tip to a canonical change key so lane-tip and merge-commit findings group together.
    let mut tip_of_change: HashMap<ChangeId, Oid> = HashMap::new();
    let mut canon: HashMap<Oid, Oid> = HashMap::new();
    let mut recent_landings: Vec<(u64, String, crate::kinds::Names)> = Vec::new();
    for e in rows {
        match &e.event {
            Event::Asked(c) if c.through.is_none() => {
                tip_of_change.insert(c.id.clone(), c.tip.clone());
                canon.entry(c.tip.clone()).or_insert_with(|| c.tip.clone());
            }
            Event::Landed(l) if l.undoes.is_none() => {
                let key = tip_of_change.get(&l.change).cloned().unwrap_or_else(|| l.place.commit.clone());
                canon.insert(l.place.commit.clone(), key.clone());
                canon.entry(key.clone()).or_insert(key);
                if e.at_ms >= since && e.at_ms <= now_ms && !l.touched.paths.is_empty() && l.touched.paths.len() <= 3 {
                    recent_landings.push((e.at_ms, crate::desk::seat_of(&l.author).to_owned(), l.touched.paths.clone()));
                }
            }
            _ => {}
        }
    }

    let mut out = FindingDoubles::default();
    let mut seats_by_change: HashMap<Oid, BTreeSet<String>> = HashMap::new();
    for e in rows {
        if e.at_ms < since || e.at_ms > now_ms {
            continue;
        }
        match &e.event {
            Event::Beat { did, .. } => {
                if let Some(n) = no(did) {
                    out.findings += 1;
                    let key = canon.get(&n.tip).cloned().unwrap_or(n.tip);
                    seats_by_change.entry(key).or_default().insert(crate::desk::seat_of(&n.by).to_ascii_lowercase());
                }
            }
            Event::ReadAfter { change, by, family, fix, why, .. }
                if (fix.is_some() || !why.trim().is_empty()) && !(fix.is_some() && family == crate::readers::UNKNOWN) =>
            {
                out.findings += 1;
                let key = canon.get(change).cloned().unwrap_or_else(|| change.clone());
                seats_by_change.entry(key).or_default().insert(crate::desk::seat_of(by).to_ascii_lowercase());
            }
            _ => {}
        }
    }
    out.double_findings = seats_by_change.values().filter(|seats| seats.len() > 1).count();
    for (i, (at1, a1, p1)) in recent_landings.iter().enumerate() {
        for (at2, a2, p2) in &recent_landings[i + 1..] {
            if at2.saturating_sub(*at1) > WINDOW_MS {
                break;
            }
            if !a1.eq_ignore_ascii_case(a2) && p1 == p2 {
                out.double_cures += 1;
            }
        }
    }
    out
}

/// So begins what is said of a pull request that does not land. Its next step stands behind "Next: ".
pub const REQUEST: &str = "request #";

/// So begins what is said of a change that removes a test which names a danger. Its next step stands behind "Next: ".
pub const GUARD_GONE: &str = "it removes a test that guards a danger on main: ";

const SAID_NO: &str = " said no to this commit: ";
/// So marked is a no that was said of an older commit the refused tip builds on: it names that commit.
const SAID_NO_BEFORE: &str = ", which this tip builds on: ";

const SAID_NO_SAME: &str = ", and this tip is the same change: ";

/// Whether these are the words of [No::refusal], [No::refusal_of] or [No::refusal_again].
pub fn is_no(refused: &Refusal) -> bool {
    matches!(refused, Refusal::NotAllowed(why) if [SAID_NO, SAID_NO_BEFORE, SAID_NO_SAME].iter().any(|said| why.contains(said)))
}

pub fn say_no(no: &No) -> String {
    format!("{NO}{}", serde_json::to_string(no).unwrap_or_default())
}

/// The no of a row that [say_no] wrote.
pub fn no(did: &str) -> Option<No> {
    serde_json::from_str(did.strip_prefix(NO)?).ok()
}

/// So begins the line of a change that goes past a no. The door posts such a line to the project's room.
pub const PAST: &str = "goes past a no: ";

const PAST_ROW: &str = "past a no: ";

pub fn say_past(c: &Change, said: &str, how: &str) -> String {
    format!("{PAST_ROW}{} ({}): {PAST}{said}: {how}", c.id.0, c.tip)
}

/// The commit and the words of a row that [say_past] wrote.
pub fn past(did: &str) -> Option<(Oid, &str)> {
    let (tip, words) = did.strip_prefix(PAST_ROW)?.split_once(" (")?.1.split_once("): ")?;
    Some((Oid::try_from(tip.to_owned()).ok()?, words))
}

const BACK: &str = "brings back: ";

/// What a change brings back: each landing that went out, the commit that took it out, why, whether its take-out holds it read-first, the
/// first file whose lines say so, and the files of it that stay out.
pub fn say_back<'a>(c: &Change, all: impl Iterator<Item = (&'a ChangeId, &'a Landed, &'a Because, bool, &'a str, &'a [String])>) -> String {
    let one = |(gone, out, because, read_first, file, missing): (&ChangeId, &Landed, &Because, bool, &str, &[String])| {
        let at = UtcTimestamp::from_unix_parts((out.asked_at_ms / 1000) as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default();
        let why = match because {
            Because::Test(test) => format!("for the test {test}"),
            word => word.to_string(),
        };
        let hold = if read_first { "; held read-first until another family reads the new tip" } else { "" };
        let out = &out.place.commit;
        let stays_out = match missing {
            [] => String::new(),
            [first, ..] => {
                let more = if missing.len() > 5 { format!(" and {} more", missing.len() - 5) } else { String::new() };
                format!("; STILL OUT, for your merge of main took it: {}{more}. If you want it back: git diff {out} {out}^1 -- {first} | git apply -3, commit, fleet land enter", missing[..missing.len().min(5)].join(", "))
            }
        };
        format!("this brings back {}, taken out at {at} by {out} {why} (seen in {file}){hold}{stays_out}", gone.0)
    };
    format!("{BACK}{} ({}): {}", c.id.0, c.tip, all.map(one).collect::<Vec<_>>().join("; "))
}

/// The commit and the words of a row that [say_back] wrote.
pub fn back(did: &str) -> Option<(Oid, &str)> {
    let (tip, words) = did.strip_prefix(BACK)?.split_once(" (")?.1.split_once("): ")?;
    Some((Oid::try_from(tip.to_owned()).ok()?, words))
}

const NEW_WORDS: &str = "new words: ";

/// An open red says something else: on `until` it was red for the old cause alone. Read by every clock, so the old red ends there.
pub fn say_new_words(test: &TestId, until: &Oid, line: &str) -> String {
    format!("{NEW_WORDS}{}", serde_json::json!([test, until, line]))
}

/// The test and the last commit of the old words, of a row that [say_new_words] wrote.
pub fn new_words(did: &str) -> Option<(TestId, Oid)> {
    let (test, until, _): (TestId, Oid, String) = serde_json::from_str(did.strip_prefix(NEW_WORDS)?).ok()?;
    Some((test, until))
}

pub const PAST_SCAN: &str = "scan past the door: ";

/// What came onto main past the door and is red by the project's look for secrets. It holds names that Git gave and nothing
/// that the look printed: that can be the key itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PastScan {
    pub commit: Oid,
    pub author: String,
    pub files: Vec<String>,
    /// So many files beside those.
    #[serde(default)]
    pub more: usize,
    /// The look named these files. Else they are what the commit changed.
    pub sure: bool,
    pub job: String,
    /// The legs of the look that refused, where none of them is the leak scan ([legs]). Empty: it may be a key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub legs: Vec<String>,
}

impl PastScan {
    /// The one line of it, for the engine's own output, the room and the page.
    pub fn line(&self) -> String {
        let files = self.files.join(", ") + &if self.more > 0 { format!(" and {} more", self.more) } else { String::new() };
        let at = if self.sure { format!("in {files}") } else { format!("which names no file of it; it changes {files}") };
        if !self.legs.is_empty() {
            return format!("the look behind a landing is red, no key: {} by {}, {at}: refused by {}, not by the leak scan. Nothing was taken out. Next: read job {}, its last lines name the way out", self.commit, self.author, self.legs.join(", "), self.job);
        }
        format!("A KEY MAY BE ON MAIN: {} by {} came past fleet land enter, and {SECRETS} is red on it, {at}. What it saw is in {} and is not repeated here. Nothing was taken out: a key that was public must be changed, not hidden. Next: read that job; if it is a key, change it where it is used, then take it out of the file", self.commit, self.author, self.job)
    }
}

pub fn say_past_scan(scan: &PastScan) -> String {
    format!("{PAST_SCAN}{}", serde_json::to_string(scan).unwrap_or_default())
}

/// How the row of a take-out that brings back what a check names begins.
fn brought_back_by(commit: &Oid) -> String {
    format!("the take-out {commit} brings back ")
}

pub fn say_brought_back(commit: &Oid, lines: u64, found: &PastScan, gone: &Oid) -> String {
    let files = found.files.join(", ") + &if found.more > 0 { format!(" and {} more", found.more) } else { String::new() };
    let named = if found.sure { format!("in {files} that the check {SECRETS} names") } else { format!("in {files}; the check {SECRETS} is red on it and names no file") };
    format!("{}{lines} line(s) {named}, they were on main before {gone}", brought_back_by(commit))
}

/// What the log says a take-out brought back.
pub fn brought_back(rows: &[crate::log::Entry], commit: &Oid) -> Vec<String> {
    let by = brought_back_by(commit);
    rows.iter().filter_map(|e| if let crate::log::Event::Beat { did, .. } = &e.event { did.starts_with(&by).then(|| did.clone()) } else { None }).collect()
}

/// What a row that [say_past_scan] wrote says.
pub fn past_scan(did: &str) -> Option<PastScan> {
    serde_json::from_str(did.strip_prefix(PAST_SCAN)?).ok()
}

/// How many tests without an answer a line names.
pub const NAMED_TESTS: usize = 5;

/// The first names of `of` tests, and how many more there are.
pub fn first_tests(first: &[TestId], of: usize) -> String {
    let names = first.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
    match of.saturating_sub(first.len()) {
        0 => names,
        more => format!("{names} and {more} more"),
    }
}

pub const NO_ANSWER_TWICE: &str = "no answer twice: ";

/// Tests that two rounds in a row got no answer of, with the last words of the job that ran them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoAnswer {
    pub tests: Vec<TestId>,
    pub of: usize,
    pub job: String,
    pub words: String,
}

pub fn no_answer_of<'a>(tests: impl Iterator<Item = &'a TestId>, of: usize, last: &Proof) -> NoAnswer {
    let said = if let Answer::NotAnswered(why) = &last.answer { why.as_str() } else { "" };
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    // The end of what it said, and no name in it that would wake a seat.
    let words = said.chars().skip(said.chars().count().saturating_sub(300)).collect::<String>().replace('@', "(at)");
    NoAnswer { tests: tests.take(NAMED_TESTS).cloned().collect(), of, job: last.job.clone(), words }
}

pub fn say_no_answer(none: &NoAnswer) -> String {
    format!("{NO_ANSWER_TWICE}{}", serde_json::to_string(none).unwrap_or_default())
}

/// What a row that [say_no_answer] wrote says.
pub fn no_answer(did: &str) -> Option<NoAnswer> {
    serde_json::from_str(did.strip_prefix(NO_ANSWER_TWICE)?).ok()
}

const COULD_NOT_TELL: &str = "could not tell: ";

/// What a change landed without waiting on: chosen tests that said themselves they could not tell (exit 125 or skipped)
/// and stay due behind main. Written as an `Event::Beat` so older engines read the log all the same.
pub fn say_could_not_tell(change: &ChangeId, tip: &Oid, tests: &[TestId]) -> String {
    let n = tests.len();
    let noun = if n == 1 { "test" } else { "tests" };
    let names = first_tests(&tests[..n.min(NAMED_TESTS)], n);
    format!("{COULD_NOT_TELL}{} ({tip}): landed, {n} {noun} could not tell: {names}", change.0)
}

/// The commit and the words of a row that [say_could_not_tell] wrote.
pub fn could_not_tell(did: &str) -> Option<(Oid, &str)> {
    let (tip, words) = did.strip_prefix(COULD_NOT_TELL)?.split_once(" (")?.1.split_once("): ")?;
    Some((Oid::try_from(tip.to_owned()).ok()?, words))
}

const PUT_BACK: &str = "put-back: ";

/// The files of a change that main held before landings of others, as the look at what it adds names them: names and shas,
/// and the command that takes main's (put_back_check in scripts/land-secrets-check). Nothing else that it printed is taken
/// over. None: it names none, as for nearly every change.
pub fn say_put_back(change: &ChangeId, tip: &Oid, printed: &str) -> Option<String> {
    let said = printed.lines().find_map(|l| l.strip_prefix(PUT_BACK))?;
    Some(format!("{PUT_BACK}{} ({tip}): {}", change.0, cut_to(said, 2 * WIDE_FINDING)))
}

/// The commit of a row that [say_put_back] wrote, and the line for its author and its reader.
pub fn put_back(did: &str) -> Option<(Oid, String)> {
    let (tip, words) = did.strip_prefix(PUT_BACK)?.split_once(" (")?.1.split_once("): ")?;
    Some((Oid::try_from(tip.to_owned()).ok()?, format!("{PUT_BACK}{words}")))
}

const DROPS: &str = "drops: ";

/// What a merge of the lane set back on its way in, said once it has gone in: each file main had changed since the fork
/// that the merge did not keep, with the lane and commit that last landed it on main. `named` are those first few of
/// them, already worded; `more` counts the rest. Written as an `Event::Beat` so older
/// engines read the log all the same; the desk reads it back into the author's answer ([crate::desk::Desk::beside]).
pub fn say_drops(change: &ChangeId, tip: &Oid, named: &[String], more: usize) -> String {
    let mut said = format!("this merge drops lines that {}", named.join("; "));
    if more > 0 {
        said.push_str(&format!("; and {more} more"));
    }
    said.push_str("; meant? then nothing to do");
    format!("{DROPS}{} ({tip}): {said}", change.0)
}

/// The commit and the words of a row that [say_drops] wrote.
pub fn drops(did: &str) -> Option<(Oid, &str)> {
    let (tip, words) = did.strip_prefix(DROPS)?.split_once(" (")?.1.split_once("): ")?;
    Some((Oid::try_from(tip.to_owned()).ok()?, words))
}

const GIVEN_UP: &str = "given up: ";

/// A refused change that its author or the project's lead said is given up.
/// Written as an `Event::Beat` so older engines read the log all the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GivenUp {
    pub lane: String,
    pub by: String,
    pub why: String,
}

pub fn say_giveup(g: &GivenUp) -> String {
    format!("{GIVEN_UP}{}", serde_json::to_string(g).unwrap_or_default())
}

/// What a row that [say_giveup] wrote says.
pub fn giveup(did: &str) -> Option<GivenUp> {
    serde_json::from_str(did.strip_prefix(GIVEN_UP)?).ok()
}

const PROOF_AGAIN: &str = "proof asked again: ";

/// What the test said that had taken out what a change brings back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProofAgain {
    Passed,
    Red,
    Silent,
}

impl ProofAgain {
    const ALL: [Self; 3] = [Self::Passed, Self::Red, Self::Silent];
    fn words(self) -> &'static str {
        match self {
            Self::Passed => "it was asked once more and keeps this out no longer",
            Self::Red => "it was asked once more and is still red",
            Self::Silent => "not answered in time: it goes in, and these tests are asked first behind it",
        }
    }
}

const WAS_SILENT: &str = "it was asked once more and gave no answer in time";

/// `tests` are those that are red still, or silent.
pub fn say_proof_again(c: &Change, end: ProofAgain, tests: &[TestId]) -> String {
    let names: Vec<String> = tests.iter().map(TestId::to_string).collect();
    let names = if names.is_empty() { String::new() } else { format!(": {}", names.join(", ")) };
    format!("{PROOF_AGAIN}{} ({}): {}{names}", c.id.0, c.tip, end.words())
}

/// The commit and the end of a row that [say_proof_again] wrote.
pub fn proof_again(did: &str) -> Option<(Oid, ProofAgain, &str)> {
    let (tip, words) = did.strip_prefix(PROOF_AGAIN)?.split_once(" (")?.1.split_once("): ")?;
    let end = if words.starts_with(WAS_SILENT) { ProofAgain::Silent } else { ProofAgain::ALL.into_iter().find(|e| words.starts_with(e.words()))? };
    Some((Oid::try_from(tip.to_owned()).ok()?, end, words))
}

/// A refused change that nobody took up again.
pub fn say_left(trunk: &str, reader_named: bool, c: &Change, why: &Refusal, min: u64) -> String {
    let read_first = read_first_next(c);
    let (what, next) = refusal(trunk, why, &read_first, c.tip.as_str(), reader_named, &|_| None, &[]);
    let lane = crate::desk::branch_of(&c.id);
    format!("{} ({}) of {} was refused {min} min ago and nobody came back to it: {what}. Next: {next}; or fleet land giveup {lane} WHY", c.id.0, c.tip, c.author)
}

/// Whom a change stands behind, as its author reads it: a take-out and a faster change are two waits.
pub fn behind(who: &str, take_out: bool) -> String {
    match take_out {
        true => format!("{who}, a take-out, which goes in first"),
        false => who.into(),
    }
}

pub const REENTERED: &str = "reentered: ";
pub const LANE_ALONE: &str = "lane_alone: ";

/// Written as an `Event::Beat` when the engine stops taking a guilty change's later same-lane landings out with it
/// after one of them already went out, so that take-out will be put back instead of staying out.
pub fn say_lane_alone(guilty: &ChangeId) -> String {
    format!("{LANE_ALONE}{}", guilty.0)
}

/// The guilty change named by a [say_lane_alone] beat.
pub fn lane_alone(did: &str) -> Option<&str> {
    did.strip_prefix(LANE_ALONE)
}

/// Outcome of the engine's one try to put an innocent change back after the guilty one it stood on went out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReenterEnd {
    /// Back on main as this commit.
    Landed { commit: Oid },
    /// Already back on main by another landing.
    AlreadyIn,
    /// Clashed at the door without the guilty change.
    Conflict { paths: Vec<String> },
    /// Refused at the door for another reason (e.g. types or secrets without the guilty change).
    Refused { why: String },
    /// The one try hit a fault.
    Fault { why: String },
}

/// Written as an `Event::Beat` after the engine's one try to put an innocent change back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reentered {
    pub change: ChangeId,
    /// The take-out commit that took `change` out because it stood on `guilty`.
    pub out: Oid,
    /// The guilty change it stood on.
    pub guilty: ChangeId,
    pub end: ReenterEnd,
}

pub fn say_reenter(r: &Reentered) -> String {
    format!("{REENTERED}{}", serde_json::to_string(r).unwrap_or_default())
}

/// What a row that [say_reenter] wrote says.
pub fn reentered(did: &str) -> Option<Reentered> {
    serde_json::from_str(did.strip_prefix(REENTERED)?).ok()
}

/// What the author of an innocent change hears ONLY when the engine's one try to put it back was refused or hit a fault.
/// None: it is back on main and the author needs no notice.
pub fn say_innocent_out(trunk: &str, r: &Reentered) -> Option<String> {
    let why = match &r.end {
        ReenterEnd::Landed { .. } | ReenterEnd::AlreadyIn => return None,
        ReenterEnd::Conflict { paths } => {
            let files = if paths.is_empty() { "unknown file".to_owned() } else { paths.join(", ") };
            format!("it clashes in {files}")
        }
        ReenterEnd::Refused { why } => why.clone(),
        ReenterEnd::Fault { why } => format!("putting it back hit a fault: {why}"),
    };
    Some(format!(
        "{} went out of {trunk} by {}: nothing of yours was red; {}, which it stands on, is out; {why}. Next: put your own commits on a fresh lane from {trunk} and enter it (do not merge {} back)",
        r.change.0, r.out, r.guilty.0, r.guilty.0
    ))
}

/// Fallback notice if the engine did not finish putting an innocent change back within its wait window.
pub fn say_innocent_unfinished(trunk: &str, change: &ChangeId, out: &Oid, guilty: &str) -> String {
    format!(
        "{} went out of {trunk} by {out}: nothing of yours was red; {guilty}, which it stands on, is out; the engine did not finish putting it back. Next: put your own commits on a fresh lane from {trunk} and enter it (do not merge {guilty} back)",
        change.0
    )
}


