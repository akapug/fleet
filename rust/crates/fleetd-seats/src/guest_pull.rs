//! `pull [BRANCH [COMMIT]]`: a branch of the project's own remote as a git bundle on stdout, for a guest that cannot reach that remote.
//! It names a branch and nothing else: no other ref, no other repository, and not what a guest pushed here.
//!
//! `pull PROJECT [COMMIT]` is one more thing a computer of this fleet's own gets, and nobody else's: the trunk of a project that
//! [CODE_KEY] names, to read. It is one commit and its files, without the history; to a caller that names the commit it has, only
//! what differs. For any other guest the word is a branch's name, as it always was.

use super::{work, Gate, Reply};
use crate::duty::settings::setting_or_shipped;
use fleetd_infra::fs::LockGuard;
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The most one pull hands out, in megabytes.
pub const GUEST_PULL_MB: u64 = 512;
/// The projects whose code a member on a computer of this fleet's own may read: `PROJECT`, or `PROJECT=FOLDER` where the copy is
/// laid out without that folder. A project goes by its name, else by its checkout's folder; `own` stands for the member's.
pub const CODE_KEY: &str = "seats.far_code_projects";

/// One project a member may read.
struct Code {
    name: String,
    /// The folder its copy is laid out without; empty for none.
    without: String,
    /// Its checkout on this computer.
    from: PathBuf,
}

impl Gate {
    /// What [CODE_KEY] opens to this seat, in its order. Nothing on a computer that is not this fleet's own (join --own).
    fn code(&self) -> Result<Vec<Code>, String> {
        let mut found: Vec<Code> = Vec::new();
        if !self.own {
            return Ok(found);
        }
        let words = setting_or_shipped(&self.global, CODE_KEY)?;
        let projects = crate::team::registered(&self.global)?;
        for word in words.as_array().into_iter().flatten().filter_map(Value::as_str) {
            let (name, without) = word.split_once('=').unwrap_or((word, ""));
            let name = if name.trim() == "own" { self.project.as_str() } else { name.trim() };
            let from = if name == self.project {
                Some(self.cwd.as_str())
            } else {
                crate::team::registered_as(&projects, name).and_then(|(_, project)| project["path"].as_str()).or_else(|| {
                    // Else the one checkout whose folder is called so, as work.claim_leave_out names it.
                    let mut called = projects.values().filter_map(|project| project["path"].as_str()).filter(|path| Path::new(path).file_name().is_some_and(|n| n == name));
                    called.next().filter(|_| called.next().is_none())
                })
            };
            // A folder goes into a line the other side reads, and there into a pattern: a branch's letters and no more.
            let without = work::branch(without.trim()).unwrap_or_default();
            // A name this estate has no project for is passed over.
            if let Some(from) = from.filter(|from| super::plain(name) && Path::new(from).is_absolute() && found.iter().all(|one| one.name != name)) {
                found.push(Code { name: name.to_owned(), without: without.to_owned(), from: from.into() });
            }
        }
        Ok(found)
    }

    /// `code`: the names `pull` takes beside a branch, one a line, each with the folder its copy goes without.
    pub(super) fn code_names(&self) -> Result<Reply, String> {
        Ok(Reply::said(0, self.code()?.iter().map(|one| format!("{} {}", one.name, one.without).trim_end().to_owned() + "\n").collect()))
    }

    /// The trunk of `code` without its history. One clone a project serves every member, and holds each state it handed out, so what
    /// differs from the caller's is found by the files of the two commits.
    fn pull_code(&self, code: &Code, have: &str) -> Result<Reply, String> {
        let base = super::gates_dir(&self.global).with_file_name("code").join(&code.name);
        base.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(|e| format!("no clone could be made ({e})"))?;
        let (clone, held) = self.clone_at(&base, &code.name, &code.from)?;
        let trunk = self.trunk_name(&code.from, &clone)?;
        let at = format!("refs/remotes/origin/{trunk}");
        let refs = format!("+refs/heads/{trunk}:{at}");
        let commit = |of: &str| self.git(&clone, &["rev-parse", "-q", "--verify", "--end-of-options", of], super::LIMIT).map(|(code, said)| (code == 0).then_some(said));
        let shallow = ["fetch", "-q", "--no-tags", "--no-recurse-submodules", "--depth=1"];
        if commit(&at)?.is_none() {
            // Nearly all of it lies in the checkout here; whether that worked, the fetch from the remote says.
            let from = code.from.to_str().ok_or("the project's folder is not valid UTF-8")?;
            self.git(&clone, &[&shallow[..], &["--", from, &format!("+{at}:{at}")]].concat(), work::FETCH)?;
        }
        if self.git(&clone, &[&shallow[..], &["origin", &refs]].concat(), work::FETCH)?.0 != 0 {
            return Err(format!("no trunk {trunk} of {} came from its remote", code.name));
        }
        let tip = commit(&format!("{at}^{{commit}}"))?.ok_or_else(|| format!("{trunk} of {} names no commit", code.name))?;
        if have == tip {
            return Ok(Reply { err: format!("{} at {tip}: you have it\n", code.name), ..Reply::said(0, String::new()) });
        }
        // A commit this clone does not know leaves nothing out.
        let less = if have.is_empty() { None } else { commit(&format!("{have}^{{tree}}"))? }.map(|tree| format!("^{tree}"));
        let what: Vec<&str> = std::iter::once(at.as_str()).chain(less.as_deref()).collect();
        let bundle = self.bundled(&clone, held, &base.with_extension("pull"), &code.name, &what)?;
        Ok(Reply { bundle: Some(bundle), err: format!("{} at {tip}\n", code.name), ..Reply::said(0, String::new()) })
    }

    /// The project's trunk by name: as its checkout `from` declares it, else as its remote does.
    fn trunk_name(&self, from: &Path, clone: &Path) -> Result<String, String> {
        let declared = self.git(from, &["config", "--get", "fab.trunkRef"], super::LIMIT)?.1;
        if let Some(name) = declared.strip_prefix("refs/heads/") {
            return work::branch(name).map(str::to_owned);
        }
        let said = self.git(clone, &["ls-remote", "--symref", "origin", "HEAD"], super::LIMIT)?.1;
        let name = said.lines().find_map(|l| l.strip_prefix("ref: refs/heads/")?.strip_suffix("\tHEAD"));
        work::branch(name.ok_or("the project's remote names no trunk; name a branch")?).map(str::to_owned)
    }

    /// `have` is a commit the caller holds: what it shares with the branch is left out. One this clone does not know changes nothing.
    pub(super) fn pull(&self, name: &str, have: &str) -> Result<Reply, String> {
        if !have.is_empty() && !(have.len() == 40 && have.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))) {
            return Err("pull [BRANCH [COMMIT]]: the commit is the 40 letters of one you have".into());
        }
        if let Some(code) = self.code()?.iter().find(|one| one.name == name) {
            return self.pull_code(code, have);
        }
        let (clone, held) = self.clone_of()?;
        let name = if name == "HEAD" { self.trunk_name(self.cwd.as_ref(), &clone)? } else { work::branch(name)?.to_owned() };
        let at = format!("refs/remotes/origin/{name}");
        if self.git(&clone, &["fetch", "-q", "--no-tags", "--no-recurse-submodules", "origin", &format!("+refs/heads/{name}:{at}")], work::FETCH)?.0 != 0 {
            return Err(format!("no branch {name} came from the project's remote"));
        }
        let (code, tip) = self.git(&clone, &["rev-parse", "--verify", &format!("{at}^{{commit}}")], super::LIMIT)?;
        if code != 0 {
            return Err(format!("{name} names no commit"));
        }
        let shared = if have.is_empty() { String::new() } else { self.git(&clone, &["merge-base", have, &tip], super::LIMIT)?.1 };
        // A bundle of nothing does not exist, so the last commit goes along when the caller has it too.
        let less = if shared == tip { format!("{tip}^@") } else { shared };
        let what: Vec<&str> = if less.is_empty() { vec![&at] } else { vec![&at, "--not", &less] };
        let bundle = self.bundled(&clone, held, &self.base.with_extension("pull"), &name, &what)?;
        Ok(Reply { bundle: Some(bundle), err: format!("origin/{name} at {tip}\n"), ..Reply::said(0, String::new()) })
    }

    /// `what` of `clone` as a bundle at `path`, open and already off the disk's list. One over [GUEST_PULL_MB] is refused before it is packed.
    fn bundled(&self, clone: &Path, held: LockGuard, path: &Path, name: &str, what: &[&str]) -> Result<(std::fs::File, LockGuard), String> {
        #[cfg(test)]
        let cap = self.pull_cap_mb.unwrap_or(GUEST_PULL_MB);
        #[cfg(not(test))]
        let cap = GUEST_PULL_MB;
        let too_big = |bytes: u64| if bytes > cap << 20 { Err(format!("{name} is {} MB; one pull brings at most {cap} MB", bytes >> 20)) } else { Ok(()) };
        let size = self.git(clone, &[&["rev-list", "--objects", "--disk-usage"], what].concat(), work::FETCH)?.1;
        too_big(size.parse().map_err(|_| format!("git did not say how big {name} is"))?)?;
        let _gone = super::push::Landed(path);
        let file = path.to_str().ok_or("the gate's folder is not valid UTF-8")?;
        let (code, _, why) = self.git_said(clone, &[&["bundle", "create", "-q", file], what].concat(), work::FETCH)?;
        if code != 0 {
            let why = why.replace(file, "the bundle").replace(clone.to_str().unwrap_or("?"), "the clone");
            return Err(format!("git made no bundle: {}", why.trim().chars().take(600).collect::<String>()));
        }
        let bundle = std::fs::File::open(path).map_err(|e| format!("the bundle did not read ({e})"))?; // fail-open-allow: the error goes out with ?, and refuses
        too_big(bundle.metadata().map_err(|e| e.to_string())?.len())?;
        Ok((bundle, held))
    }
}
