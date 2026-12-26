//! What an author reads after `fleet land enter`: where the change is now, or what is wrong and the next step.

use crate::desk::Asked;
use crate::readers::Reader;
use crate::kinds::{Answer, Because, Change, ChangeId, Check, Entered, Fault, Landed, NoneOwed, Oid, Project, Proof, Readers, Refusal, TestId, TestsBehind, SECRETS, Through};
use crate::said::{faults, red, without_warnings};
use crate::seams::Lack;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const USAGE: &str = "usage: fleet land enter [SHA] [--repo DIR] [--dry] [--read-first] [--message FILE] [--request N]\nPuts HEAD of this folder (or of DIR) on its project's main at once and says the commit and the milliseconds, or why not and the next step. Name as SHA the commit you tested: where HEAD is another one by now, nothing is handed in and both are named. Its tests run behind it; a change that breaks one goes out alone and its author is told. --dry runs the project's own secret scan and type check on HEAD as it is and publishes nothing. --read-first asks the door to hold this change until another model family runs fleet land read SHA, then land it by itself (even under dangers_mode=flag). Exit 0: it is on main. 1: it is refused, or a fault. 3: neither yet; it goes on by itself, and the same words again wait for the same answer. Where a project takes one commit a change (commits: squash), its words are those in FILE (a title line, an empty line, a body), else those of the branch's one own commit. --request N lands pull request N of a project whose row says \"requests\", as it stands on its forge now: it is checked as every change, its title and text are the words, the forge's own squash merge makes it main, and it ends as merged. Its author or the project's lead asks.";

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

pub const UNDO: &str = "usage: fleet land undo CHANGE|SHA WHY... [--preview] [--repo DIR]\n       fleet land undo --withdraw CHANGE|SHA [--repo DIR]\nWith --withdraw, an undo that is still being asked because main refused it is dropped, and the change stays on main.\nTakes one landed change out of its project's main at once, as a new commit, and says that commit, or the later changes that stand on it. CHANGE is the name fleet land enter printed, SHA the commit on main. The name of a lane does where one of its landings is on main, and so does what follows its last / where one lane ends so; where more are, they are listed and nothing goes out. WHY goes to its author. --preview needs no WHY: it says what would go out, what landed after it on the same files and whether the revert applies cleanly, and changes nothing. Any other word that begins with -- is refused; a WHY that needs one is written after a lone --.";

pub const READ: &str = "usage: fleet land read SHA [--area FOLDER] [WORDS...] [--repo DIR]\n       fleet land read SHA --no WHY... [--repo DIR]\nWith --no, a seat of another family than the author's holds exactly this commit, and one that is the same change after a merge of main: the door refuses it until there is a newer commit, or a later yes, or, where it is not read first anyway, its author enters it with --because. On a flagged change already on main, --no records a finding so it stays on console Work until KEEP or TAKE OUT (a cure still goes as a child commit, or fleet land unread fix).\nWith --area it says that this seat has read that area of the project whole, as it stands at that commit of main. Without, it says, here and with your words in the project's room, that this seat has read exactly this commit, whose failure would be silent or permanent. It counts from a seat of another family than the author's, both by their seat records. Where no record and no \"families\" of the project's row names the author's, two such seats of two different families read it. It may be said before the commit is handed in: then name all 40 signs. A change that was refused only for that then goes in by itself. Say what you opened, as FILE:LINE or \"nothing found in FILE\": words that name no file count all the same, and are recorded as BARE.";

pub const READ_BARE: &str = "it counts, and is recorded as BARE: say what you opened, as fleet land read SHA \"FILE:LINE what you saw\" or \"nothing found in FILE\"";

pub const TRY: &str = "usage: fleet land try [SHA] [--repo DIR]\nSays whether HEAD of this folder (or of DIR), or the commit SHA of it, builds on its project's main as that is now: the landing engine merges it for itself and runs the project's type check in a warm room nobody waits for, one such check at a time. Nothing lands, no row is written, and it counts for nothing when the commit is entered later. No test is run. Exit 0: it builds. 1: it does not, or no answer, and the line says which.";

pub const GIVEUP: &str = "usage: fleet land giveup LANE WHY... [--repo DIR]\nSays that a refused change on LANE is given up, so nobody is rung about it any more. Its author or the project's lead asks. A later fleet land enter on LANE starts a new ask. WHY goes into the log. Any other word that begins with -- is refused; a WHY that needs one is written after a lone --.";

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
    let (what, next) = refusal(&project.trunk, why, "another family reads the undo first", "", words);
    (false, vec![format!("not out: {}: {what}", change.0), format!("next: {next}")])
}

/// The lines, and whether the change is on main.
pub fn say(project: &Project, change: &Change, entered: &Entered, ms: u64, words: Words) -> (bool, Vec<String>) {
    let who = format!("{} ({})", change.id.0, change.tip);
    let why = match entered {
        Entered::Landed(l) if l.change != change.id => {
            let by = &l.change.0;
            return (true, vec![format!("in, through {by}: {who} is on {} of {} by {}, which has all of it", project.trunk, project.name, l.place.commit), format!("if {by} is taken out, {} goes with it and the log says so; it then enters again as it is", change.id.0)]);
        }
        Entered::Landed(l) => {
            let mut out = vec![format!("landed {} on {} of {} in {ms} ms: {who}", l.place.commit, project.trunk, project.name)];
            if l.unread && !l.touched.dangers.is_empty() {
                let dangers: Vec<String> = l.touched.dangers.iter().map(|d| format!("{d:?}").to_lowercase()).collect();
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
            } else if !l.touched.dangers.is_empty() {
                let why = if l.none_owed == Some(NoneOwed::TooCostly) { "each test that points to what it touches costs more than chosen_core_ms" } else { "no test points to what it touches, or none is listed yet" };
                out.push(format!("!!!! 0 tests chosen for this danger: {why}"));
            }
            return (true, out);
        }
        Entered::Refused(why) => why,
    };
    let read_first = read_first_next(change);
    let (what, next) = refusal(&project.trunk, why, &read_first, change.tip.as_str(), words);
    (false, vec![format!("not landed: {who}: {what}"), format!("next: {next}")])
}

fn read_first_next(change: &Change) -> String {
    if crate::readers::is_unknown(&change.author_family) {
        format!("no record names the model family of {0}, so two seats of two different families, neither of them {0}, read it; one is not enough. Each says fleet land read {1} WORDS, and after the second it goes in by itself", change.author, change.tip)
    } else {
        format!("a seat of another family than {} ({}) reads it and says fleet land read {}: then it goes in by itself", change.author, change.author_family, change.tip)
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
/// a change adds prints can hold a private name or a secret, so none of it is repeated ([kept_leg] takes a file's name).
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

/// The leg of the secrets look that reads the kept client, when by its own words it is the one that refused: named with
/// its file, and nothing else of what was said. None where that is in doubt.
fn kept_leg(said: &str) -> Option<String> {
    let marked = |leg: &str| said.lines().any(|l| l.starts_with(&format!("land-secrets-check: the {leg} leg refused")));
    let failed = || said.lines().filter(|l| l.starts_with("failed checks:"));
    // The patches are looked at only after the scan has passed, so a scan that failed something leaves this word unsaid.
    if marked("kept-client patches") && failed().next().is_none() {
        let named = |l: &str| {
            let name = l.strip_prefix("build-kept-fleet: go/kept-client/")?.split([' ', ':']).next()?;
            (name.ends_with(".patch") && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))).then(|| name.to_owned())
        };
        let file = said.lines().find_map(named)?;
        return Some(format!("the kept-client patches leg of the look refused, not the leak scan: go/kept-client/{file} does not go onto go/client"));
    }
    (marked("kept-client-source") && failed().next().is_some() && failed().all(|l| l == "failed checks: kept-client-source"))
        .then(|| "the kept-client-source leg of the look refused, not the leak scan: this change edits a file under go/client".to_owned())
}

/// So many errors, each cut to so many characters.
const SHOWN: usize = 3;
const WIDE: usize = 200;

fn cut(line: &str) -> String {
    line.chars().take(WIDE).collect()
}

/// Said of a change that main has all of, and no commit of it.
pub const NOTHING: &str = "it brings nothing that main lacks, so nothing was landed";

/// How the refusal of a change starts that merged its own take-out.
const TAKEN_BACK: &str = "main has none of it: ";

pub fn say_taken_back(out: &Oid) -> String {
    format!("{TAKEN_BACK}its landing was taken out by {out}, and your merge of main took it out of this branch again. Next: git revert --no-edit {out} on this branch, the cure on top, then fleet land enter")
}

/// What is wrong, and the next step.
fn refusal(trunk: &str, why: &Refusal, read_first: &str, tip: &str, words: Words) -> (String, String) {
    match why {
        Refusal::NotAllowed(said) if is_no(why) => (said.clone(), format!("cure it in a newer commit and enter that one; or a seat of another family than yours, the one who said no too, says fleet land read {tip} WORDS after it, and it goes in (where no record names your family: the one who said no, or two seats of two families); or, only where it is not read first anyway, enter it again with --because REASON, which is logged and told to who said no")),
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
            (format!("the project's test command is red on the merged tree {}{failed}{lines}", proof.place.tree), format!("cure it, commit, and enter again. All that the command said: {all}"))
        }
        Refusal::Red(proof) => {
            // Only the leg over the kept client has its refusal taken over: what the other legs print can hold a secret.
            if let Some(leg) = words(proof).filter(|_| proof.check == Check::Secrets).and_then(|said| kept_leg(&said)) {
                let all = if proof.job.starts_with('/') { proof.job.clone() } else { format!("{} job {}", proof.runner, proof.job) };
                return (format!("{leg}. go/client is a sealed copy: the change goes in as go/kept-client/NNN-name.patch, paths counted from the client's folder (a/cmd/...), last by name; check with scripts/build-kept-fleet --patches-only \"$PWD/go/client\""), format!("commit that, and enter again. All that was said: {all}"));
            }
            let check = match &proof.check {
                Check::Secrets => SECRETS.into(),
                Check::Types(_) => "the type check".into(),
                Check::Lints => "the check behind main".into(),
                Check::Test(test) => format!("the test {test}"),
            };
            // What the check said can hold a private name, so it is not repeated here.
            let own = if proof.job.starts_with('/') { proof.job.clone() } else { format!("{} job {}", proof.runner, proof.job) };
            (format!("{check} is red on the merged tree {}; its own words are in {own}{}", proof.place.tree, reason(proof, words)), format!("read {own}, cure it, commit, and enter again"))
        }
        Refusal::ReadFirst(dangers) => {
            if dangers.len() == 1 && dangers.contains(&crate::kinds::Danger::Asked) {
                ("its author asked another family to read it first".to_owned(), read_first.to_owned())
            } else {
                let dangers: Vec<String> = dangers.iter().map(|d| format!("{d:?}").to_lowercase()).collect();
                (format!("its failure would be silent or permanent ({})", dangers.join(", ")), read_first.to_owned())
            }
        }
        Refusal::NotAllowed(why) if why == NOTHING => (why.clone(), format!("look at the branch's own diff against {trunk}")),
        Refusal::NotAllowed(why) if why.starts_with(REQUEST) || why.starts_with(GUARD_GONE) || why.starts_with(TAKEN_BACK) => why.split_once(" Next: ").map_or_else(|| (why.clone(), "look at the request".into()), |(what, next)| (what.to_owned(), next.to_owned())),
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

const JUDGED: &str = "judged: ";

/// Why the project's judge wants a reader for `c`, or wanted one that it has had.
pub fn say_judged(c: &Change, said: &std::collections::BTreeMap<crate::kinds::Danger, String>) -> String {
    let why: Vec<String> = said.iter().map(|(d, why)| format!("{}: {why}", format!("{d:?}").to_lowercase())).collect();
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

/// Structured beat line written by the door at landing time when a flagged change lands unread.
pub fn say_flagged_ask(landed: &Landed) -> String {
    let dangers: Vec<String> = landed.touched.dangers.iter().map(|d| format!("{d:?}").to_lowercase()).collect();
    let urgency = if landed.touched.dangers.iter().any(|d| d.veto_rank() == 0) { "urgent first rank" } else { "first rank" };
    format!(
        "{READ_ASK}{} ({}) by {} [{urgency}; {}]: another family reads it after landing",
        landed.change.0,
        landed.place.commit,
        crate::desk::seat_of(&landed.author),
        dangers.join(", ")
    )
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

/// A reader of another family said no to a commit. It is written as the other words of the way in are, so that an engine
/// that does not know it reads the log all the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct No {
    pub tip: Oid,
    pub by: String,
    pub family: String,
    pub why: String,
}

impl No {
    /// The words of the refusal, and by them it is known that its author heard of this no.
    pub fn refusal(&self) -> String {
        format!("{} of family {}{SAID_NO}{}", self.by, self.family, self.why)
    }
}

/// So begins what is said of a pull request that does not land. Its next step stands behind "Next: ".
pub const REQUEST: &str = "request #";

/// So begins what is said of a change that removes a test which names a danger. Its next step stands behind "Next: ".
pub const GUARD_GONE: &str = "it removes a test that guards a danger on main: ";

const SAID_NO: &str = " said no to this commit: ";

/// Whether these are the words of [No::refusal].
pub fn is_no(refused: &Refusal) -> bool {
    matches!(refused, Refusal::NotAllowed(why) if why.contains(SAID_NO))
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

pub fn say_past(c: &Change, no: &No, how: &str) -> String {
    format!("{PAST_ROW}{} ({}): {PAST}{}: {how}", c.id.0, c.tip, no.refusal())
}

/// The commit and the words of a row that [say_past] wrote.
pub fn past(did: &str) -> Option<(Oid, &str)> {
    let (tip, words) = did.strip_prefix(PAST_ROW)?.split_once(" (")?.1.split_once("): ")?;
    Some((Oid::try_from(tip.to_owned()).ok()?, words))
}

const BACK: &str = "brings back: ";

/// What a change brings back: each landing that went out, the commit that took it out, and why.
pub fn say_back<'a>(c: &Change, all: impl Iterator<Item = (&'a ChangeId, &'a Landed, &'a Because)>) -> String {
    let one = |(gone, out, because): (&ChangeId, &Landed, &Because)| {
        let at = UtcTimestamp::from_unix_parts((out.asked_at_ms / 1000) as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default();
        let why = match because {
            Because::Test(test) => format!("for the test {test}"),
            word => word.to_string(),
        };
        format!("this brings back {}, taken out at {at} by {} {why}", gone.0, out.place.commit)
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
}

impl PastScan {
    /// The one line of it, for the engine's own output, the room and the page.
    pub fn line(&self) -> String {
        let files = self.files.join(", ") + &if self.more > 0 { format!(" and {} more", self.more) } else { String::new() };
        let at = if self.sure { format!("in {files}") } else { format!("which names no file of it; it changes {files}") };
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

pub const FAR_SLOWER: &str = "far slower: ";

/// A test that passed alone and took far longer than it did, with who landed what since its last quicker pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slower {
    pub test: TestId,
    pub was_ms: u64,
    pub now_ms: u64,
    pub job: String,
    pub since: Vec<(ChangeId, String)>,
    /// So many more landed before these, after that pass.
    #[serde(default)]
    pub earlier: usize,
}

/// The last ten of these, and how many stand before them.
pub fn last_ten<T>(mut all: Vec<T>) -> (Vec<T>, usize) {
    let before = all.len().saturating_sub(10);
    (all.split_off(before), before)
}

pub fn say_slower(slow: &Slower) -> String {
    format!("{FAR_SLOWER}{}", serde_json::to_string(slow).unwrap_or_default())
}

/// What a row that [say_slower] wrote says.
pub fn slower(did: &str) -> Option<Slower> {
    serde_json::from_str(did.strip_prefix(FAR_SLOWER)?).ok()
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
pub fn say_left(trunk: &str, c: &Change, why: &Refusal, min: u64) -> String {
    let read_first = read_first_next(c);
    let (what, next) = refusal(trunk, why, &read_first, c.tip.as_str(), &|_| None);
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
