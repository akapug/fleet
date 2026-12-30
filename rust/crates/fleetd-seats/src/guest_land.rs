//! `land BRANCH`: a guest's pushed branch goes in. What the gate file's word "land" says decides how: `ask` (the default) asks the
//! project's lead in the room; `enter` puts it on the trunk by `fleet land enter`, the one way in for everybody, under the
//! guest's own key; `off` takes none. There is no second way in here: the door judges the change, runs the project's hooks and
//! its look for keys over every commit, and its answer goes back as it is, but for the folders of this computer.
//!
//! `enter` is for a computer of this fleet's own alone (join --own), for a branch this seat itself pushed here, and for a change
//! that touches nothing the landing runs on this computer.
//!
//! `land read SHA` is one more thing such a computer gets, and nobody else's: `fleet land read` under the guest's own key.

use super::{caller_gone, clip, id_of, own, run_of, work, Gate, Reply, Run};
use crate::duty::settings::read_settings_cached;
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long one `land` asks the landing door again while it says "no answer yet", in seconds (prior default of seats.guest_land_wait_s).
const GUEST_LAND_WAIT_S: u64 = 1200;
/// `fleet land enter` ends with it when it has no answer yet (fleetd-land words.rs exit_code).
const NOT_YET: i32 = 3;
/// It is up as a branch for the people who keep main (fleetd-land words.rs, HANDED).
const HANDED: i32 = 5;
/// The front ends a call long before this.
const ONE_ASK: Duration = Duration::from_secs(600);
const ASK_AGAIN: Duration = Duration::from_secs(2);
/// `fab work claim` takes a lane of at most so many characters.
const LANE_MAX: usize = 64;
/// So many paths go to the danger list in one call.
const PATHS_AT_ONCE: usize = 200;

impl Gate {
    /// The reading as the door here takes it from every seat: it signs with the seat of the key and the family of that seat's
    /// record, and judges whether the reading counts. A word that begins with - could name another project or another key.
    pub(super) fn land_read(&self, sha: &str, words: &[&str]) -> Result<Reply, String> {
        let (no, words) = words.strip_prefix(&["--no"]).map_or((false, words), |why| (true, why));
        if words.iter().any(|w| w.starts_with('-')) {
            return Err("land read takes one commit, --no right after it when you hold it, and your words, none of which begins with -; it is signed with this seat's own name and family".into());
        }
        if !fleetd_infra::notary_receipt::is_sha(sha) {
            return Err("name the whole commit, all 40 signs".into());
        }
        // The door writes down a reading of a commit it does not know, for when it comes.
        if self.git(self.cwd.as_ref(), &["rev-parse", "-q", "--verify", &format!("{sha}^{{commit}}")], super::LIMIT)?.0 != 0 {
            return Err(format!("{sha} is no commit that {} has here", self.project));
        }
        let words = words.join(" ");
        let mut run = run_of(&["fleet", "land", "read", sha]);
        run.argv.extend(no.then(|| "--no".to_owned()).into_iter().chain((!words.is_empty()).then_some(words)));
        let (code, out, err) = self.run_for(&run, ONE_ASK)?;
        let said = |text| Some(self.no_folders(&own(text))).filter(|t| !t.is_empty()).map_or_else(String::new, |t| t + "\n");
        Ok(Reply { err: said(err), ..Reply::said(code, said(out)) })
    }

    pub(super) fn land(&self, name: &str) -> Result<Reply, String> {
        let enters = match self.land_by.as_str() {
            "ask" => false,
            "enter" if self.own => true,
            "enter" => return Err("a branch lands by itself (\"land\": \"enter\") only from a computer of this fleet's own, and the gate file does not call this seat's one (\"own\": true); its keeper sets \"land\" to ask".into()),
            "off" => return Err(format!("{} takes no branch in this way", self.project)),
            other => return Err(format!("the gate file's \"land\" is {:?}; ask, enter and off are what there is", clip(other))),
        };
        if matches!(work::branch(name)?, "main" | "master") {
            return Err("name your own branch".into());
        }
        let (clone, commit) = if enters {
            // Never one of the project's remote: that may be anybody's.
            let (clone, _held) = self.clone_of()?;
            let commit = self.pushed(&clone, name)?.ok_or_else(|| format!("this seat pushed no branch {name} here; push {name} first, or run fleet land enter in that lane's folder: it carries the branch itself"))?;
            (clone, commit)
        } else {
            self.fetched(name)?
        };
        self.authors_of(&clone, &commit)?;
        let (_, words) = self.git(&clone, &["log", "-1", "--format=%B", &commit], super::LIMIT)?;
        if !work::says_ready(&words) {
            return Err(format!("the last commit of {name} ({commit}) does not end with the line \"Ready: yes\"; add it when the branch is ready"));
        }
        let why = if enters { self.for_the_lead(&clone, &commit)? } else { Some(String::new()) };
        match why {
            None => self.enter(name, &clone, &commit),
            Some(why) => self.ask_lead(name, &clone, &commit, &why),
        }
    }

    /// Asks the project's lead to take the branch in, in one row of the project's room. Nothing is merged or pushed here.
    fn ask_lead(&self, name: &str, clone: &Path, commit: &str, why: &str) -> Result<Reply, String> {
        let lead = match &self.lead {
            Some(lead) => lead.clone(),
            None => crate::duty::project_lead(&self.global, &self.project)?.ok_or_else(|| format!("{} has no lead to ask; who runs this fleet names one", self.project))?,
        };
        if let Some(asked) = self.asked(commit) {
            return Ok(Reply::said(0, format!("asked already: row {asked}; its answer comes with news, wait or inbox\n")));
        }
        let own = self.own_name(name);
        let place = if self.git(clone, &["rev-parse", "-q", "--verify", &format!("refs/heads/{own}")], super::LIMIT)?.0 == 0 {
            format!(" It is on no remote: git fetch {} {own}.", clone.display())
        } else {
            String::new()
        };
        let text = format!("@{lead} [ACT] {name} at {commit} is ready to go in (its last commit says Ready: yes).{place}{why} Please read it and take it in, or answer here what is missing.");
        let run = Run { stdin: Some(text), ..run_of(&["fleet", "chat", "post", "--room", &self.room, "--stdin"]) };
        let (code, out, err) = self.run(&run)?;
        let more = if code == 0 { format!("\nNothing is merged yet: the lead's answer comes with news, wait or inbox.{why}\n") } else { String::new() };
        Ok(Reply { err, ..Reply::said(code, format!("{out}{more}")) })
    }

    /// This seat's own row that asked for `commit`, if it did.
    fn asked(&self, commit: &str) -> Option<String> {
        let rows = read_regular(&self.chat.join(format!("{}.jsonl", self.room))).ok()?;
        String::from_utf8_lossy(&rows).lines().filter(|l| l.contains(commit)).filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|row| row["from"].as_str() == Some(&self.seat) && row["text"].as_str().is_some_and(|t| t.contains(" is ready to go in ")))
            .map(|row| id_of(&row).to_owned())
    }

    /// Why this change goes to the lead although the gate lands. The door runs a project's `parts` command on this computer, as the
    /// change has it and before anybody has read it, and for a project without a row its tests too: neither may be a guest's
    /// words. What of a project is such a command stands in its own list, `dangers.guard`, and the door's own reader judges.
    fn for_the_lead(&self, clone: &Path, commit: &str) -> Result<Option<String>, String> {
        let settings = read_settings_cached(&self.global).map_err(|_| "the settings here did not read; ask again")?;
        let row = settings.get("land.next.projects").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str)
            .find_map(|word| word.split_once('=').filter(|(name, _)| name.trim() == self.project))
            .and_then(|(_, row)| serde_json::from_str::<Value>(row).ok());
        let some = |list: &Value| list.as_array().is_some_and(|l| !l.is_empty());
        let Some(row) = row.filter(|row| some(&row["dangers"]["guard"]) || !some(&row["parts"])) else {
            return Ok(Some(format!(" The settings of {} do not say which files its landing runs on the fleet's computer, so this one waits for you.", self.project)));
        };
        let trunk = self.trunk_of(clone)?;
        let (code, said) = self.git(clone, &["diff", "--name-only", "-z", "--no-renames", &format!("{trunk}...{commit}")], super::LIMIT)?;
        if code != 0 {
            return Err("git did not say what the branch changes; ask again".into());
        }
        let paths: Vec<&str> = said.split('\0').filter(|p| !p.is_empty()).collect();
        if let Some(odd) = paths.iter().find(|p| p.starts_with('-') || p.chars().any(|c| c.is_control() || c == '\u{fffd}')) {
            return Ok(Some(format!(" The name of its file {:?} is an odd one, so it waits for you.", clip(odd))));
        }
        if !some(&row["dangers"]["guard"]) {
            return Ok(None);
        }
        let list = self.base.with_extension("dangers");
        replace_atomic(&list, json!({"dangers": {"guard": row["dangers"]["guard"]}}).to_string().as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("the list of guarded files was not kept ({e})"))?;
        for some in paths.chunks(PATHS_AT_ONCE) {
            let words: Vec<&str> = ["fleet", "land", "danger", list.to_str().ok_or("the gate's folder is not valid UTF-8")?].into_iter().chain(some.iter().copied()).collect();
            let (code, out, _) = self.run(&run_of(&words))?;
            let judged: Vec<Option<&str>> = out.lines().zip(some).map(|(line, path)| line.strip_prefix(path)?.strip_prefix(": ")).collect();
            if code != 0 || judged.len() != some.len() || judged.contains(&None) {
                return Err("the landing door did not say which of its files are guarded; ask again".into());
            }
            if let Some(at) = judged.iter().position(|said| said.is_some_and(|said| said != "{}")) {
                return Ok(Some(format!(" It changes {}, which guards what lands or runs on the fleet's computer, so it waits for you.", some[at])));
            }
        }
        Ok(None)
    }

    /// The branch in a room of its own in the project, claimed under this seat's name, and from there through the one door.
    fn enter(&self, name: &str, clone: &Path, commit: &str) -> Result<Reply, String> {
        let wait = GUEST_LAND_WAIT_S;
        let lane = self.lane_of(name)?;
        let from = clone.to_str().ok_or("the gate's folder is not valid UTF-8")?;
        // By its number, and into no ref: the room makes its own branch.
        let (code, _, why) = self.git_said(self.cwd.as_ref(), &["fetch", "-q", "--no-tags", "--no-recurse-submodules", "--no-write-fetch-head", "--", from, commit], work::FETCH)?;
        if code != 0 {
            return Err(format!("the project did not take {commit}: {}", self.no_folders(&why)));
        }
        // Keep the claim, the door's retries and release together. A push can still update the clone.
        let record = clone.join(".git").join(format!("land-{lane}"));
        let _held = fleetd_infra::fs::LockGuard::try_exclusive(&clone.join(".git").join(format!("landing-lock-{lane}")))
            .map_err(|_| "could not lock this landing room; ask again")?;
        let room = self.room_at(&lane, &self.own_name(name), commit, &record)?;
        let at = room.to_str().ok_or("the room is not valid UTF-8")?;
        let until = Instant::now() + Duration::from_secs(wait);
        let (code, out, err) = loop {
            // The door names both where HEAD of the room is another commit by now, and takes nothing.
            let said = self.run_for(&run_of(&["fleet", "land", "enter", commit, "--repo", at]), ONE_ASK).unwrap_or_else(|why| (NOT_YET, String::new(), why));
            if said.0 != NOT_YET || Instant::now() + ASK_AGAIN >= until || caller_gone() {
                break said;
            }
            std::thread::sleep(ASK_AGAIN);
            if !self.base.with_extension("json").is_file() {
                return Err("this seat is not let in here".into());
            }
        };
        let more = match code {
            0 => {
                drop(self.run_for(&run_of(&["fab", "work", "release", &lane]), work::PLACE)); // fail-open-allow: it has landed; a room left is fab work gc's
                "\nIt is on the trunk. To take it out again, ask in the room.\n".to_owned()
            }
            NOT_YET => format!("\nIt goes on by itself, and its answer comes with news, wait or inbox. land {name} waits for the same answer.\n"),
            HANDED => "\nPeople keep main of this project: it is up as a branch, and one of them merges it. There is nothing to cure.\n".to_owned(),
            _ => format!("\nIt did not land. Cure it on your computer and commit, then push {name} and land {name}. A step you have no call for, ask for in the room.\n"),
        };
        let (mut out, mut err) = (self.no_folders(&own(out)), self.no_folders(&own(err)));
        // After the door's own words, which come on the one or on the other.
        if code == 0 { out += &more } else { err += &more }
        Ok(Reply { err, ..Reply::said(code, out) })
    }

    /// SEAT.BRANCH: no seat's name holds a dot, so no branch of one seat reads as a lane of another.
    fn lane_of(&self, name: &str) -> Result<String, String> {
        let own = self.own_name(name);
        let bare = own[self.seat.len() + 1..].trim_start_matches("lane/").replace('/', ".");
        let lane = format!("{}.{bare}", self.seat);
        if lane.len() > LANE_MAX {
            return Err(format!("a branch that lands has a name of at most {} characters after lane/; ask in the room if none fits", LANE_MAX.saturating_sub(self.seat.len() + 1)));
        }
        Ok(lane)
    }

    /// A lease is not proof of an empty room. Remember the unshortened branch and tip in the gate's private clone:
    /// different names can shorten to the same lane, and a corrected push need not descend from a refused one.
    fn room_at(&self, lane: &str, pushed: &str, commit: &str, record: &Path) -> Result<PathBuf, String> {
        let branch = format!("lane/{lane}");
        let full = format!("refs/heads/{branch}");
        let (code, prior) = self.git(self.cwd.as_ref(), &["rev-parse", "-q", "--verify", &full], super::LIMIT)?;
        let stands = match code {
            0 if !prior.is_empty() => true,
            1 => false,
            _ => return Err("the landing branch did not read; ask in the room".into()),
        };
        let note = |tip: &str| format!("{pushed}\n{tip}\n");
        if stands && !read_regular(record).is_ok_and(|old| old == note(&prior).as_bytes()) {
            return Err("the room does not hold this branch's earlier push; use another branch name or ask in the room".into());
        }
        let mut argv = vec!["fab", "work", "claim", lane, "--because", "its seat lands it through its gate"];
        if !stands {
            argv.extend(["--at", commit]);
        }
        let (code, out, err) = self.run_for(&run_of(&argv), work::PLACE)?;
        let room = out.lines().find_map(|line| line.split_once('\t').filter(|(_, rest)| rest.split('\t').next() == Some(&branch)).map(|(at, _)| PathBuf::from(at)));
        let Some(room) = room.filter(|at| code == 0 && at.is_absolute()) else {
            return Err(format!("it got no room to land from: {}", self.no_folders(&err)));
        };
        let expected = if stands { prior.as_str() } else { commit };
        if self.git(&room, &["symbolic-ref", "-q", "HEAD"], super::LIMIT)? != (0, full)
            || self.git(&room, &["rev-parse", "--verify", "HEAD"], super::LIMIT)? != (0, expected.to_owned())
            || self.git(&room, &["status", "--porcelain", "--untracked-files=all", "--ignore-submodules=none"], super::LIMIT)? != (0, String::new()) {
            return Err("the landing room is not known to be clean and on the expected branch and commit; ask in the room".into());
        }
        // Like shared-ff, let Git protect even ignored files in the way of the new checkout.
        if expected != commit && self.git(&room, &["switch", "-q", "--no-guess", "--no-recurse-submodules", "--no-overwrite-ignore", "-C", &branch, commit], work::FETCH)?.0 != 0 {
            return Err("the room of the earlier try did not move to this commit; ask in the room".into());
        }
        replace_atomic(record, note(commit).as_bytes(), ReplaceOptions { mode: 0o600 })
            .map_err(|_| "the gate could not keep the landing room's commit; ask in the room")?;
        Ok(room)
    }

    /// Another computer has no use for the folders of this one.
    fn no_folders(&self, said: &str) -> String {
        let home = self.env.iter().find(|(key, _)| *key == "HOME").map_or("", |(_, home)| home.as_str());
        let said = said.replace(&format!("{}-wt/", self.cwd), "").replace(&self.cwd, &self.project);
        let said = if home.len() > 1 { said.replace(home, "~") } else { said };
        said.trim_end().chars().take(super::MAX_TEXT).collect()
    }
}
