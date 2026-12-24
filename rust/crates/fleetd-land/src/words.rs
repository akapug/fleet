//! What an author reads after `fleet land enter`: where the change is now, or what is wrong and the next step.

use crate::desk::Asked;
use crate::kinds::{Change, ChangeId, Check, Entered, Oid, Project, Proof, Refusal, SECRETS, Through};
use crate::said::{faults, without_warnings};
use crate::seams::Lack;
use std::collections::BTreeMap;

pub const USAGE: &str = "usage: fleet land enter [SHA] [--repo DIR] [--dry]\nPuts HEAD of this folder (or of DIR) on its project's main at once and says the commit and the milliseconds, or why not and the next step. Name as SHA the commit you tested: where HEAD is another one by now, nothing is handed in and both are named. Its tests run behind it; a change that breaks one goes out alone and its author is told. --dry runs the project's own secret scan and type check on HEAD as it is and publishes nothing. Exit 0: it is on main. 1: it is refused, or a fault. 3: neither yet; it goes on by itself, and the same words again wait for the same answer.";

/// So begins what is said to one whose order has no answer yet. It is no refusal, so it has an exit code of its own.
pub const NOT_YET: &str = "no answer yet: ";

pub fn exit_code(why: &str) -> i32 {
    if why.starts_with(NOT_YET) { 3 } else { 1 }
}

/// Reads what the check of a proof printed. None: nobody can say.
pub type Words<'a> = &'a dyn Fn(&Proof) -> Option<String>;

/// A commit that goes in no more by itself.
pub fn say_replaced(asked: &Asked) -> String {
    format!("not landed: {} ({}): a newer commit of this branch is handed in, and this one goes in no more", asked.branch, asked.tip)
}

pub const UNDO: &str = "usage: fleet land undo CHANGE|SHA WHY... [--repo DIR]\nTakes one landed change out of its project's main at once, as a new commit, and says that commit, or the later changes that stand on it. CHANGE is the name fleet land enter printed, SHA the commit on main. The name of a lane does where one of its landings is on main; where more are, they are listed and nothing goes out. WHY goes to its author.";

pub const READ: &str = "usage: fleet land read SHA [--area FOLDER] [WORDS...] [--repo DIR]\nWith --area it says that this seat has read that area of the project whole, as it stands at that commit of main. Without, it says, here and with your words in the project's room, that this seat has read exactly this commit, whose failure would be silent or permanent. It counts from a seat of another family than the author's, both by their seat records, and may be said before the commit is handed in: then name all 40 signs. A change that was refused only for that then goes in by itself. Say what you opened, as FILE:LINE or \"nothing found in FILE\": words that name no file count all the same, and are recorded as BARE.";

pub const READ_BARE: &str = "it counts, and is recorded as BARE: say what you opened, as fleet land read SHA \"FILE:LINE what you saw\" or \"nothing found in FILE\"";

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
    let (what, next) = refusal(&project.trunk, why, "another family reads the undo first", words);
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
            out.extend(l.waited.iter().map(|w| format!("waited {} ms on {:?}", w.ms, w.on)));
            if !l.chosen.is_empty() {
                out.push(format!("{} chosen tests run behind it", l.chosen.len()));
            } else if !l.touched.dangers.is_empty() {
                out.push("!!!! 0 tests chosen for this danger: no test points to what it touches, or none is listed yet".into());
            }
            return (true, out);
        }
        Entered::Refused(why) => why,
    };
    let (what, next) = refusal(&project.trunk, why, &format!("a seat of another family than {} ({}) reads it and says fleet land read {}: then it goes in by itself", change.author, change.author_family, change.tip), words);
    (false, vec![format!("not landed: {who}: {what}"), format!("next: {next}")])
}

fn places(paths: &[String], words: &BTreeMap<String, String>) -> String {
    let one = |p: &String| words.get(p).map_or_else(|| p.clone(), |said| format!("{p}: {said}"));
    paths.iter().map(one).collect::<Vec<_>>().join(", ")
}

/// Under the refusal of a type check or a test, the first lines that say why. Nothing else is quoted: what the look at what
/// a change adds prints can hold a private name or a secret, so its words are not even read.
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

/// So many errors, each cut to so many characters.
const SHOWN: usize = 3;
const WIDE: usize = 200;

fn cut(line: &str) -> String {
    line.chars().take(WIDE).collect()
}

/// What is wrong, and the next step.
fn refusal(trunk: &str, why: &Refusal, read_first: &str, words: Words) -> (String, String) {
    match why {
        Refusal::Conflict { with, paths, words } => {
            let with: Vec<&str> = with.iter().map(|c| c.0.as_str()).collect();
            let with = if with.is_empty() { String::new() } else { format!(" (changed there by {})", with.join(", ")) };
            (format!("it conflicts with {} in {}{with}", trunk, places(paths, words)), format!("merge {} into the branch, commit, and enter again", trunk))
        }
        Refusal::Red(proof) => {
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
            let dangers: Vec<String> = dangers.iter().map(|d| format!("{d:?}").to_lowercase()).collect();
            (format!("its failure would be silent or permanent ({})", dangers.join(", ")), read_first.to_owned())
        }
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

const READ_AS: &str = "read before: ";

/// A change that needs no new reader: this commit of it was read, and `c` holds the same.
pub fn say_read_as(c: &Change, by: &str, read: &Oid) -> String {
    format!("{READ_AS}{} ({}): read by {by} as {read}, the same change", c.id.0, c.tip)
}

/// The commit and the words of a row that [say_read_as] wrote.
pub fn read_as(did: &str) -> Option<(Oid, &str)> {
    let (tip, words) = did.strip_prefix(READ_AS)?.split_once(" (")?.1.split_once("): ")?;
    Some((Oid::try_from(tip.to_owned()).ok()?, words))
}

/// A refused change that nobody took up again.
pub fn say_left(trunk: &str, c: &Change, why: &Refusal, min: u64) -> String {
    let (what, next) = refusal(trunk, why, &format!("a seat of another family than {} says fleet land read {}, and it goes in by itself", c.author_family, c.tip), &|_| None);
    format!("{} ({}) of {} was refused {min} min ago and nobody came back to it: {what}. Next: {next}; or its author says that it is given up", c.id.0, c.tip, c.author)
}
