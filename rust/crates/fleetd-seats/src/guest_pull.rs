//! `pull [BRANCH [COMMIT]]`: a branch of the project's own remote as a git bundle on stdout, for a guest that cannot reach that remote.
//! It names a branch and nothing else: no other ref, no other repository, and not what a guest pushed here.

use super::{work, Gate, Reply};
use crate::duty::settings::setting_or_shipped;
use std::path::Path;

/// The most one pull hands out, in megabytes.
pub const PULL_KEY: &str = "seats.guest_pull_mb";

impl Gate {
    /// The project's trunk by name: as it declares it, else as its remote does.
    fn trunk_name(&self, clone: &Path) -> Result<String, String> {
        let declared = self.git(self.cwd.as_ref(), &["config", "--get", "fab.trunkRef"], super::LIMIT)?.1;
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
        let cap = setting_or_shipped(&self.global, PULL_KEY)?.as_u64().ok_or(format!("{PULL_KEY} does not read"))?;
        let (clone, held) = self.clone_of()?;
        let name = if name == "HEAD" { self.trunk_name(&clone)? } else { work::branch(name)?.to_owned() };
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
        let too_big = |bytes: u64| if bytes > cap << 20 { Err(format!("{name} is {} MB; one pull brings at most {cap} MB ({PULL_KEY})", bytes >> 20)) } else { Ok(()) };
        let size = self.git(&clone, &[&["rev-list", "--objects", "--disk-usage"], &what[..]].concat(), work::FETCH)?.1;
        too_big(size.parse().map_err(|_| format!("git did not say how big {name} is"))?)?;
        let path = self.base.with_extension("pull");
        let _gone = super::push::Landed(&path);
        let file = path.to_str().ok_or("the gate's folder is not valid UTF-8")?;
        let (code, _, why) = self.git_said(&clone, &[&["bundle", "create", "-q", file], &what[..]].concat(), work::FETCH)?;
        if code != 0 {
            let why = why.replace(file, "the bundle").replace(clone.to_str().unwrap_or("?"), "the clone");
            return Err(format!("git made no bundle: {}", why.trim().chars().take(600).collect::<String>()));
        }
        let bundle = std::fs::File::open(&path).map_err(|e| format!("the bundle did not read ({e})"))?; // fail-open-allow: the error goes out with ?, and refuses
        too_big(bundle.metadata().map_err(|e| e.to_string())?.len())?;
        Ok(Reply { bundle: Some((bundle, held)), err: format!("origin/{name} at {tip}\n"), ..Reply::said(0, String::new()) })
    }
}
