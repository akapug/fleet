//! A change that is a pull request of the project's forge ([Request]). It goes the way of every change, and only its last step
//! is another one: the forge's own squash merge makes it main, so that the request ends as merged.
//!
//! The forge is told which head it may merge and with which words, but not onto which main. So main is read right before the
//! call, nobody of ours moves it meanwhile, and the commit that comes of it is ours only with the parent and the tree that were
//! checked. Before the call that stands in a note at the change's own tip, which the commit names: whoever finds it on main, this
//! process or the next one, knows it again, and a call whose answer is lost is looked up and not made twice. Any other commit
//! came past the door, and its checks run behind it as for a merge by hand.

use super::history::{self, Commit};
use super::{held, squash, Door, Record, Way, RECORD};
use crate::desk::branch_of;
use crate::enter_merge::{only_blind, Call, Called, Merge, Merged, Said, Take};
use crate::kinds::{Change, Commits, Fault, Oid, Place, Refusal, Request};
use crate::seams::{Forge, Pull, Stands};
use crate::words::REQUEST;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// Where the store keeps, at a request's head, what was checked of it.
const NOTES: &str = "refs/notes/land-request";
/// So often, and so far apart, a forge is asked what became of a merge that it does not show yet.
const LOOKS: u32 = 5;
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// So a forge signs its own commits.
const HOST: &str = "github.com";

#[derive(Serialize, Deserialize)]
struct Checked {
    place: Place,
    record: Record,
}

/// What the last look at a request showed, after its merge was asked for.
enum Seen {
    Merged(String),
    Open,
    Nothing(String),
}

fn pause(look: u32) {
    if look > 0 {
        std::thread::sleep(LOOK_AGAIN);
    }
}

fn merged_before(number: u64, by: &Oid, trunk: &str) -> String {
    format!("{REQUEST}{number} is merged already, as {by}, and {trunk} does not have all of it now. A request merges once. Next: open a new one from its branch")
}

fn moved(c: &Change, now: &Pull) -> Option<String> {
    let (number, next) = (now.number, format!("Next: fleet land enter --request {}", now.number));
    if now.head != c.tip {
        return Some(format!("{REQUEST}{number} stands at {} now, and what was asked for is {}. {next}", now.head, c.tip));
    }
    (now.branch != branch_of(&c.id)).then(|| format!("{REQUEST}{number} is of the branch {} now, and what was asked for is {}. {next}", now.branch, branch_of(&c.id)))
}

impl<'a> Door<'a> {
    /// The forge that this project's requests are on.
    pub fn with_forge(self, forge: Option<Arc<dyn Forge + 'a>>) -> Result<Self, Fault> {
        if self.project.requests.is_some() && self.project.commits != Commits::Squash {
            return Err(Fault(format!("the row of {} has \"requests\", which counts only with \"commits\": \"squash\": a forge merges a request as one commit", self.project.name)));
        }
        Ok(Self { forge, ..self })
    }
}

/// What the forge says of a request before it is merged: its words, or the commit on main by which it is already merged.
pub(super) enum RequestWords {
    Words(String),
    Merged(Oid),
}

impl Door<'_> {
    pub(super) fn forge(&self) -> Result<&dyn Forge, Fault> {
        self.forge.as_deref().filter(|_| self.project.requests.is_some()).ok_or_else(|| Fault(format!("{} takes no pull requests: its row has no \"requests\". Next: fleet land enter from the folder of the change", self.project.name)))
    }

    /// The words that a request lands with: its own title and text, or the forge's merge commit where main already has all of it.
    pub(super) fn words_of(&self, c: &Change, asked: &Request, head: &Oid) -> Result<RequestWords, Fault> {
        let now = self.forge()?.pull(asked.number)?;
        if let Stands::Merged(by) = &now.stands {
            let super::Over::Ready { base: over, .. } = self.over(c).map_err(Fault)? else {
                return Err(Fault(merged_before(asked.number, by, &self.project.trunk)));
            };
            let take = Take { tip: c.tip.clone(), over, joins_history: true, message: "nothing".into() };
            return match self.git.merge(head, &take) {
                Merge::AlreadyIn => Ok(RequestWords::Merged(by.clone())),
                _ => Err(Fault(merged_before(asked.number, by, &self.project.trunk))),
            };
        }
        if let Some(why) = now.unfit(&self.project.trunk).or_else(|| moved(c, &now)) {
            return Err(Fault(why));
        }
        let (title, number) = (now.title.trim(), format!("(#{})", asked.number));
        let title = if title.ends_with(&number) { title.to_owned() } else { format!("{title} {number}") };
        let text = squash::words(&format!("{title}\n\n{}", now.body.trim_start())).map_err(|_| Fault(format!("{REQUEST}{} has no title and text that say what the change is, and they become the words of its commit. Next: write both into the request, then ask again", asked.number)))?;
        self.look(c, &now, &text, head).map_err(Fault)?;
        Ok(RequestWords::Words(text))
    }

    /// The project's own look at what the landing would publish. A forge can name the author of every commit of the branch beside
    /// our words, so here all of them stand in a commit that never leaves the store: what passes so passes with fewer names.
    fn look(&self, c: &Change, now: &Pull, text: &str, head: &Oid) -> Said<()> {
        let Some([program, args @ ..]) = self.project.requests.as_ref().map(|r| r.look.as_slice()) else { return Ok(()) };
        let who = self.git.git(&["log", "--format=%an <%ae>%n%(trailers:key=Co-authored-by,valueonly)", c.tip.as_str(), &format!("^{head}")])?;
        let who: BTreeSet<&str> = who.lines().map(str::trim).filter(|w| !w.is_empty()).collect();
        let words = format!("{text}\n\n{RECORD}0 {}\n", c.tip);
        let all = who.iter().fold(words.clone(), |all, w| format!("{all}Co-authored-by: {w}\n"));
        let mut make = self.git.command(&["commit-tree", &format!("{head}^{{tree}}"), "-p", head.as_str(), "-m", &all]);
        make.env("GIT_AUTHOR_NAME", &now.author).env("GIT_AUTHOR_EMAIL", format!("{}@users.noreply.{HOST}", now.author));
        make.env("GIT_COMMITTER_NAME", "GitHub").env("GIT_COMMITTER_EMAIL", format!("noreply@{HOST}"));
        let commit = String::from_utf8_lossy(&self.git.run(make, None)?).trim().to_owned();
        let file = self.git.store().join(format!("land-words-{}", c.tip));
        std::fs::write(&file, words).map_err(|e| format!("{}: {e}", file.display()))?;
        let fill = |w: &String| w.replace("{message}", &file.to_string_lossy()).replace("{commit}", &commit).replace("{parent}", head.as_str());
        let said = self.git.project(program, args.iter().map(fill));
        let _ = std::fs::remove_file(&file); // fail-open-allow: the next look writes it anew
        said.map(drop).map_err(|why| format!("{REQUEST}{} would publish words or names that {} does not take: {why}. Next: cure its title, its text or the authors of its commits, then ask again", now.number, self.project.name))
    }

    /// The record of a commit that a forge made of what was checked here, kept at that commit from now on. None: it is no such one.
    pub(super) fn own(&self, c: &Commit) -> Said<Option<Record>> {
        let read = |note: &str| serde_json::from_str(note.trim()).ok();
        if self.project.requests.is_none() || !c.note.trim().is_empty() {
            return Ok(read(&c.note));
        }
        let Some((_, Some(tip))) = squash::line(&c.message) else { return Ok(None) };
        if !self.git.holds_commit(&tip)? {
            return Ok(None);
        }
        let note = self.git.git(&["log", "--no-walk", "--format=%N", &format!("--notes={NOTES}"), tip.as_str()])?;
        let Ok(Checked { place, record }) = serde_json::from_str(&note) else { return Ok(None) };
        let parents = self.git.git(&["--no-replace-objects", "rev-list", "--parents", "--max-count=1", c.place.commit.as_str()])?;
        if (&place.parent, &place.tree) != (&c.place.parent, &c.place.tree) || parents.split(' ').count() != 2 {
            return Ok(None);
        }
        self.git.note(squash::NOTES, &c.place.commit, &serde_json::to_string(&record).map_err(|e| e.to_string())?)?;
        let mut made = held(&self.made);
        if let Some(known) = made.remove(&place.commit) {
            made.insert(c.place.commit.clone(), known);
        }
        Ok(Some(record))
    }
}

impl Way<'_> {
    pub(super) fn request(&self) -> Option<&Request> {
        self.change?.request.as_ref()
    }

    fn no(&self, why: Refusal) -> Said<Called> {
        held(&self.at).refused = Some(why);
        Ok(Called::Red)
    }

    /// Whether main, read now, has this commit. That the store has it says nothing.
    fn is_on(&self, main: &Oid, by: &Oid) -> Said<bool> {
        let git = &self.door.git;
        Ok(git.holds_commit(by)? && history::holds(git, main, by)?)
    }

    /// The forge says that this commit is the request, merged, and main has it. Only what was checked is this landing.
    fn came(&self, merged: &Merged, number: u64, by: &Oid) -> Said<Called> {
        let git = &self.door.git;
        let at = history::commit(git, by)?;
        if self.door.own(&at)?.is_some() {
            return Ok(Called::In(Merged { place: at.place, ..merged.clone() }));
        }
        let (is, was) = (&at.place, &merged.place);
        self.no(Refusal::NotAllowed(format!("{REQUEST}{number} is on main, but not as it was checked: somebody was faster. {by} has the tree {} on {}, and what was checked is the tree {} on {}. It counts as a merge by hand, so its checks run behind it. Next: look there whether they are green; nothing is to be entered", is.tree, is.parent, was.tree, was.parent)))
    }
}

impl Call for Way<'_> {
    fn call(&self, merged: &Merged) -> Said<Called> {
        let (door, place) = (self.door, &merged.place);
        let (Some(c), Some(asked)) = (self.change, self.request()) else { return Err("this change is no request".into()) };
        let (git, number, trunk) = (&door.git, asked.number, &door.project.trunk);
        let forge = door.forge().map_err(|e| e.0)?;
        if let Some(words) = git.kept()? {
            return self.no(Refusal::NotAllowed(words));
        }
        // No push goes out, so the hooks that see every push are asked by one that is sent nowhere.
        if let Some(words) = git.hooks_say(&place.parent, &place.commit)? {
            return if only_blind(&words) { Err(words) } else { self.no(Refusal::Hook(words)) };
        }
        let message = history::commit(git, &place.commit)?.message;
        let (title, text) = message.split_once("\n\n").ok_or("a landing without words")?;
        let record = serde_json::to_string(&Checked { place: place.clone(), record: self.record.clone() }).map_err(|e| e.to_string())?;
        git.note(NOTES, &c.tip, &record)?;
        let now = forge.pull(number).map_err(|e| e.0)?;
        let late = |by: &Oid| format!("{REQUEST}{number} is merged as {by}, and main does not show it yet. Next: look at main, then ask again; it is not merged twice");
        if let Stands::Merged(by) = &now.stands {
            for look in 0..LOOKS {
                pause(look);
                let main = git.head()?;
                if main != place.parent {
                    return Ok(Called::Again);
                }
                if self.is_on(&main, by)? {
                    return self.no(Refusal::NotAllowed(merged_before(number, by, trunk)));
                }
            }
            return Err(late(by));
        }
        if let Some(why) = now.unfit(trunk).or_else(|| moved(c, &now)) {
            return self.no(Refusal::NotAllowed(why));
        }
        if git.head()? != place.parent {
            return Ok(Called::Again);
        }
        // The hook and forge reads can outlast a change of policy.
        if let Some(words) = git.kept()? {
            return self.no(Refusal::NotAllowed(words));
        }
        let said = forge.merge(asked, &c.tip, title, text);
        let mut seen = Seen::Nothing(String::new());
        for look in 0..LOOKS {
            pause(look);
            seen = match forge.pull(number) {
                Ok(Pull { stands: Stands::Merged(by), .. }) => {
                    // Main can lag behind the forge's own answer.
                    match git.head().and_then(|main| self.is_on(&main, &by)) {
                        Ok(true) => return self.came(merged, number, &by),
                        Ok(false) => seen = Seen::Merged(late(&by)),
                        Err(why) => seen = Seen::Merged(format!("{}: {why}", late(&by))),
                    }
                    continue;
                }
                Ok(now) => {
                    if let Some(why) = now.unfit(trunk).or_else(|| moved(c, &now)) {
                        return self.no(Refusal::NotAllowed(why));
                    }
                    Seen::Open
                }
                Err(Fault(why)) => Seen::Nothing(why),
            };
            // It is open and main is another one: it is merged and checked on that one, and finds itself there if it is in.
            if said.is_err() && git.head().is_ok_and(|now| now != place.parent) {
                return Ok(Called::Again);
            }
        }
        let said = said.unwrap_or_else(|e| e.0);
        let said = Some(said.trim().trim_end_matches('.')).filter(|s| !s.is_empty()).unwrap_or("its forge took the call and said no more");
        match seen {
            Seen::Merged(why) => Err(why),
            Seen::Open => self.no(Refusal::NotAllowed(format!("{REQUEST}{number} is not merged, it is still open: {said}. Next: cure what it names there, or wait where a queue has it, then fleet land enter --request {number}"))),
            Seen::Nothing(why) => Err(format!("nobody knows whether {REQUEST}{number} is merged: {said}; {why}. Next: look at the request, then ask again; it is not merged twice")),
        }
    }
}
