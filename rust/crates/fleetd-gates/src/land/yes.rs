//! What a project without an engine says of the look for keys and of a change that cannot be taken back, and `fleet land yes`:
//! where no second model family is there to read such a change first, a person says yes to it.
//!
//! Two facts tell a person here, both older than this: the key of whoever set the fleet up, which proves no seat
//! ([fleetd_store::caller_is_owner]), and a shell that is no agent's (go/client ownerkey.go), which only the caller's client
//! can see. So the front answers the first call with the text and a code for this one question; the client shows the text in
//! the person's terminal, asks, and calls again with the code. Neither fact proves a person: a program of the same user can read
//! that key and speak to the front itself. So every answer names the key and says that much.

use super::duty::LandDuty;
use super::{alone, git, next};
use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_infra::shell::quote;
use fleetd_land::kinds::{Change, Check, Danger, Entered, Fault, Oid, Project, Readers, Refusal};
use fleetd_land::right::To;
use fleetd_land::{danger, desk, words};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

pub const USAGE: &str = "usage: fleet land yes SHA [--repo DIR]\nIn a project without an engine whose seats are all of one model family nobody else can read a change first that deletes data, migrates one way, or touches money, a login or a check. This shows a person its files, in their own terminal and with the key of whoever set the fleet up, and asks. The yes is for exactly this commit; the log of the project and the landing keep which key said it. Then enter the change again.";

const GIT: Duration = Duration::from_secs(60);
/// So long a question stands, and so many at once.
const ASKED: Duration = Duration::from_secs(900);
const ASKED_MAX: usize = 32;

/// One question that a client was sent off with.
struct Question {
    code: String,
    project: String,
    tip: Oid,
    by: String,
    at: Instant,
}

static QUESTIONS: Mutex<Vec<Question>> = Mutex::new(Vec::new());

/// The code for a question, or None where this machine has no chance to give.
fn ask(project: &str, tip: &Oid, by: &str) -> Option<String> {
    // fail-open-allow: without a code nobody is asked, and the change stays out
    let code = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<16>().ok()?);
    let mut all = QUESTIONS.lock().unwrap_or_else(PoisonError::into_inner);
    all.retain(|q| q.at.elapsed() < ASKED);
    if all.len() >= ASKED_MAX {
        all.remove(0);
    }
    all.push(Question { code: code.clone(), project: project.to_owned(), tip: tip.clone(), by: by.to_owned(), at: Instant::now() });
    Some(code)
}

/// Whether this code answers that question. It does once.
fn answers(code: &str, project: &str, tip: &Oid, by: &str) -> bool {
    let mut all = QUESTIONS.lock().unwrap_or_else(PoisonError::into_inner);
    let at = all.iter().position(|q| q.code == code && q.project == project && q.tip == *tip && q.by == by && q.at.elapsed() < ASKED);
    at.map(|at| all.remove(at)).is_some()
}

fn what(danger: Danger) -> &'static str {
    match danger {
        Danger::Deletes => "it deletes",
        Danger::OneWayMigration => "a migration goes one way",
        Danger::Money => "money",
        Danger::Login => "a login",
        Danger::Public => "it goes public",
        Danger::Guard => "it judges other changes",
        Danger::Door => "it changes the landing door, its veto list, or its buttons",
        Danger::Asked => "its author asked for a read first",
    }
}

/// The files between two commits that touch a danger, a line each.
fn risky(project: &Project, root: &Path, base: &Oid, tip: &Oid) -> Result<Vec<String>, Fault> {
    let ran = git::run(root, &["diff-tree", "-r", "-z", "--name-only", "--no-renames", base.as_str(), tip.as_str()], GIT, &[]);
    if !ran.ok() {
        return Err(Fault(format!("the files of {tip} do not read: {}. Next: git -C {} fetch", ran.said(200), root.display())));
    }
    let line = |path: &str| {
        let of = danger::of(&project.dangers, &BTreeSet::from([path.to_owned()]));
        let why: Vec<&str> = of.into_iter().map(what).collect();
        (!why.is_empty()).then(|| format!("  {}: {}", crate::commitguard::git::show(path.as_bytes()), why.join(", ")))
    };
    Ok(ran.out.split('\0').filter(|p| !p.is_empty()).filter_map(line).collect())
}

fn yes_words(tip: &Oid, root: &Path) -> String {
    format!("fleet land yes {tip} --repo {}", quote(&root.display().to_string()))
}

pub(super) const KEY_FOUND: &str = "it adds what looks like a key";

/// Where the look for keys found one, and what helps.
pub(super) fn key_words(found: String, trunk: &str) -> Vec<String> {
    vec![
        found,
        format!("next: take it out of the commit that added it, for main gets every commit of a lane: git reset --soft $(git merge-base HEAD origin/{trunk}), take the line out, git add, git commit, and enter again. If the key is real, make a new one: whoever has this commit has the old one"),
        format!("no key? say why: echo 'LINE-ID WHY' >> {0} && git add {0}, commit, and enter again; that file is read before it counts", crate::commitguard::secret::ADMIT_FILE),
    ]
}

const NOT_PROVED: &str = "fleet knows the key and the terminal, not who typed: a program that holds this key can do the same";

impl LandDuty {
    /// The answer of the door with the words that only such a project needs.
    pub(super) fn own_words(&self, project: &Project, root: &Path, change: &Change, entered: &Entered, mut lines: Vec<String>) -> Vec<String> {
        // fail-open-allow: words only; the door has decided
        let lone = self.facts(|facts| alone::lone(&project.name, facts)).unwrap_or(false);
        let store = desk::store_of(self.fleet_home(), &project.name);
        let own = |lines: &mut Vec<String>, why: String, more: Vec<String>| {
            lines.retain(|l| !l.starts_with("not landed: ") && !l.starts_with("next: "));
            lines.push(format!("not landed: {} ({}): {why}", change.id.0, change.tip));
            lines.extend(more);
        };
        match entered {
            Entered::Refused(Refusal::Red(red)) if red.check == Check::Secrets => {
                let found = std::fs::read_to_string(&red.job).unwrap_or_default(); // fail-open-allow: it is refused all the same
                lines.retain(|l| *l != found);
                own(&mut lines, KEY_FOUND.into(), key_words(found, &project.trunk));
            }
            Entered::Refused(Refusal::ReadFirst(dangers)) if lone => {
                let files = risky(project, root, &change.base, &change.tip).unwrap_or_default(); // fail-open-allow: it is refused all the same, and then by the kinds alone
                let files = if files.is_empty() { dangers.iter().map(|d| format!("  {}", what(*d))).collect() } else { files };
                lines.retain(|l| !l.starts_with(words::READ_SO_FAR));
                own(&mut lines, "nobody has looked at what it cannot take back:".into(), files);
                lines.push(format!("the seat records of {}'s team show no second model family that could read it first, so a person does", project.name));
                lines.push(format!("next: a person types, in their own terminal: {}. Then enter it again", yes_words(&change.tip, root)));
            }
            // What is in only through another change was not looked at under its own name.
            Entered::Landed(l) if l.change == change.id => {
                let looked = std::fs::read_to_string(alone::looked(&store, &l.place.tree)).unwrap_or_default(); // fail-open-allow: one that landed before there was this look
                lines.extend((!looked.is_empty()).then_some(looked));
                // fail-open-allow: the yes stands in the landing itself; here it is only said again
                if let Some(by) = self.desk.said_yes(project, &change.tip).ok().flatten() {
                    lines.push(format!("yes was said to it by {by}; {NOT_PROVED}"));
                } else if lone {
                    lines.push(format!("nobody was asked to read it: the seat records of {}'s team show no second model family", project.name));
                }
                let unnamed: Vec<&str> = [(Danger::Deletes, "deletes data"), (Danger::Money, "touches money"), (Danger::Login, "touches a login")]
                    .into_iter()
                    .filter(|(d, _)| project.dangers.get(d).is_none_or(Vec::is_empty))
                    .map(|(_, name)| name)
                    .collect();
                if !unnamed.is_empty() {
                    lines.push(format!("no list names the files of {} where a change {}, so none is held for a look", project.name, unnamed.join(" or ")));
                }
            }
            _ => {}
        }
        lines
    }

    /// `fleet land yes`: first the question, then, with its code, the yes.
    pub(super) fn next_yes(&self, rest: &[String], call: &Call<'_>, caller: &Value) -> Value {
        if asks_help(rest) {
            return CliAnswer::out(0, USAGE.split('\n').map(String::from).collect()).to_value();
        }
        let usage = || CliAnswer::refuse(2, USAGE.into()).to_value();
        let Ok((folder, rest)) = next::folder(&rest.iter().collect::<Vec<_>>(), call) else { return usage() };
        let (tip, code) = match rest.as_slice() {
            [tip] => (tip, None),
            [tip, flag, code] if *flag == "--code" => (tip, Some(code.as_str())),
            _ => return usage(),
        };
        if tip.starts_with('-') {
            return usage();
        }
        self.yes(&folder, tip, code, call, caller).unwrap_or_else(|Fault(why)| CliAnswer::refuse(1, format!("fleet land yes: {why}")).to_value())
    }

    fn yes(&self, folder: &Path, tip: &str, code: Option<&str>, call: &Call<'_>, caller: &Value) -> Result<Value, Fault> {
        if !(7..=40).contains(&tip.len()) || !tip.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Fault(format!("{tip} is no name of a commit. Next: the one that fleet land enter named")));
        }
        let (entry, project) = self.next_project(To::Read(Readers::Fleet), folder, call, caller)?;
        let name = &project.name;
        if !alone::is(&project) || !self.facts(|facts| alone::lone(name, facts))? {
            return Err(Fault(format!("{name} has a second model family, or an engine: a seat of another family than the author's reads it. Next, from there: fleet land read {tip} WORDS")));
        }
        let ask_git = |args: &[&str]| {
            let ran = git::run(&entry.root, args, GIT, &[]);
            let oid = ran.ok().then(|| Oid::try_from(ran.out.trim().to_owned()).ok()).flatten();
            oid.ok_or_else(|| Fault(format!("{tip} is no commit of {name}: {}. Next: name the commit that fleet land enter named", ran.said(200))))
        };
        let tip = ask_git(&["rev-parse", "--verify", "--quiet", &format!("{tip}^{{commit}}")])?;
        let words = yes_words(&tip, &entry.root);
        let by = call.caller_text("name").unwrap_or("");
        if by.is_empty() || !fleetd_store::caller_is_owner(call) {
            return Err(Fault(format!("the key {by} is a seat's, and an agent runs a seat: this yes is a person's. Next: a person types it in their own terminal, with the key that set this fleet up (FLEETD_KEY_FILE, docs/running.md): {words}")));
        }
        let base = ask_git(&["merge-base", tip.as_str(), &format!("refs/remotes/{}/{}", entry.remote, entry.branch)])?;
        let files = risky(&project, &entry.root, &base, &tip)?;
        if files.is_empty() {
            return Err(Fault(format!("{tip} touches nothing in {name} that waits for a yes. Next: fleet land enter")));
        }
        let Some(code) = code else {
            let shown = format!("{name}, commit {tip}, by the key {by}. It cannot be taken back, or its fault would not show:\n{}\nto see it: git -C {} diff {base} {tip}", files.join("\n"), quote(&entry.root.display().to_string()));
            let code = ask(name, &tip, by).ok_or_else(|| Fault("this machine gave no random code, so nobody can be asked. Next: the same words again".into()))?;
            // A client from before this question prints the note, and the change stays out.
            let old = "fleet land yes: this fleet client cannot ask a person. Next: the same words with the client of this release";
            return Ok(json!({"lines": [], "notes": [old], "rc": 1, "ask": {"code": code, "text": shown}}));
        };
        if !answers(code, name, &tip, by) {
            return Err(Fault(format!("this code answers no question that stands here. Next: {words}")));
        }
        let _leaves = alone::Leaves(&self.desk, &project);
        self.desk.yes(&project, &tip, &format!("the key {by}, at a terminal"), &next::Clock)?;
        Ok(CliAnswer::out(0, vec![format!("yes to {tip} of {name} is written down: said by the key {by}, at a terminal"), NOT_PROVED.into(), "next: its author enters it again: fleet land enter".into()]).to_value())
    }
}
