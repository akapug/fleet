//! A guest's own work: its pushed branch tested on a build machine, its jobs followed, its branch handed in. The caller names a
//! branch of the project's own remote and nothing else: no folder, no other remote, no option.

use super::{caller_gone, clip, id_of, run_of, Gate, Reply, Run};
use fleetd_infra::fs::{read_regular, LockGuard};
use serde_json::Value;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// The first fetch of a project brings all of it.
pub(super) const FETCH: Duration = Duration::from_secs(240);
const PLACE: Duration = Duration::from_secs(150);
const WAIT_MAX_S: u64 = 1500;
/// `fab job wait --timeout` says with it that the job still runs.
const STILL_RUNS: i32 = 124;

/// A branch name that can be no option, no path out of refs/heads and no refspec.
pub(super) fn branch(word: &str) -> Result<&str, String> {
    let parts = word.split('/').all(|p| !p.is_empty() && !p.starts_with('.') && !p.ends_with('.') && !p.ends_with(".lock"));
    let fits = (1..=100).contains(&word.len()) && word.as_bytes()[0].is_ascii_alphanumeric() && !word.contains("..") && parts
        && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b));
    if fits { Ok(word) } else { Err(format!("branch {:?}", clip(word))) }
}

fn job_id(word: &str) -> bool {
    word.strip_prefix("job_").is_some_and(|hex| hex.len() == 24 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

impl Gate {
    pub(super) fn git_said(&self, clone: &std::path::Path, words: &[&str], limit: Duration) -> Result<(i32, String, String), String> {
        // No hook of a repository runs here, git starts nothing that outlives it, and it asks nobody for a password.
        let mut argv = vec!["git", "-c", "core.hooksPath=/dev/null", "-c", "maintenance.auto=false", "-c", "gc.auto=0", "-C", clone.to_str().ok_or("the gate's folder is not valid UTF-8")?];
        argv.extend(words);
        self.run_for(&run_of(&argv), limit)
    }

    pub(super) fn git(&self, clone: &std::path::Path, words: &[&str], limit: Duration) -> Result<(i32, String), String> {
        self.git_said(clone, words, limit).map(|(code, out, _)| (code, out.trim().to_owned()))
    }

    /// The clone that is the gate's alone, its origin the project's own remote; one call at a time works in it.
    pub(super) fn clone_of(&self) -> Result<(PathBuf, LockGuard), String> {
        let clone = self.base.with_extension("clone");
        let held = LockGuard::exclusive_until(&self.base.with_extension("clone.lock"), Instant::now() + FETCH, Duration::from_millis(200))
            .map_err(|_| "another fetch of this seat runs; ask again")?;
        let (_, url) = self.git(self.cwd.as_ref(), &["config", "--get", "remote.origin.url"], super::LIMIT)?;
        if url.is_empty() || url.starts_with('-') {
            return Err(format!("{} has no remote here to fetch a branch from", self.project));
        }
        if !clone.join(".git").is_dir() {
            std::fs::create_dir_all(&clone).map_err(|e| format!("no clone could be made ({e})"))?;
            // Its own branch has a name no push has, so a pushed branch is never the one git calls checked out.
            self.git(&clone, &["init", "-q", "-b", "none"], super::LIMIT)?;
        }
        self.git(&clone, &["config", "remote.origin.url", &url], super::LIMIT)?;
        Ok((clone, held))
    }

    /// The branch as this seat pushed it here (push), else as the project's own remote has it now: (clone, commit).
    fn fetched(&self, name: &str) -> Result<(PathBuf, String), String> {
        let name = branch(name)?;
        let (clone, _held) = self.clone_of()?;
        let (code, commit) = self.git(&clone, &["rev-parse", "-q", "--verify", &format!("refs/heads/{}^{{commit}}", self.own_name(name))], super::LIMIT)?;
        if code == 0 {
            return Ok((clone, commit));
        }
        let refs = format!("+refs/heads/{name}:refs/remotes/origin/{name}");
        if self.git(&clone, &["fetch", "-q", "--no-tags", "--no-recurse-submodules", "origin", &refs], FETCH)?.0 != 0 {
            return Err(format!("no branch {name} came from the project's remote; push it first"));
        }
        let (code, commit) = self.git(&clone, &["rev-parse", "--verify", "--end-of-options", &format!("refs/remotes/origin/{name}^{{commit}}")], super::LIMIT)?;
        if code != 0 || commit.len() < 40 {
            return Err(format!("{name} names no commit"));
        }
        Ok((clone, commit))
    }

    /// `test BRANCH -- COMMAND`: the command runs in the branch's tree on a build machine, never on this one: the node `local` is this one.
    /// The build machine knows the project by the clone's remote, which is the project's own.
    pub(super) fn test(&self, name: &str, command: &[&str]) -> Result<Reply, String> {
        if command.is_empty() || command[0].is_empty() {
            return Err("test BRANCH -- COMMAND".into());
        }
        let (clone, commit) = self.fetched(name)?;
        let mut argv = vec!["fab", "test", "--repo", clone.to_str().ok_or("the gate's folder is not valid UTF-8")?, "--ref", &commit,
            "--exclude-host", "local"];
        // The gate file alone says it (join --tests-network): with any, a guest's program can send what it reads to anywhere.
        if !self.tests_reach_out {
            argv.extend(["--isolated-network", "none"]);
        }
        argv.extend(["--cores", "1:4", "--memory-gb", "8", "--wall-min", "30", "--detach", "--"]);
        argv.extend(command);
        let (code, out, err) = self.run_for(&run_of(&argv), PLACE)?;
        // fab prints the job's line beside its output, on stderr.
        let said = format!("{out}\n{err}");
        let job = said.split(|c: char| !c.is_ascii_alphanumeric() && c != '_').find(|w| job_id(w));
        let Some(job) = job.filter(|_| code == 0) else { return Ok(Reply { err: said.clone(), ..Reply::said(if code == 0 { 1 } else { code }, String::new()) }) };
        let mut file = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(self.base.with_extension("jobs")) // fail-open-allow: an append, never a read
            .map_err(|e| format!("{job} runs, and was not noted as yours ({e})"))?;
        file.write_all(format!("{job} {name} {commit}\n").as_bytes()).map_err(|e| format!("{job} runs, and was not noted as yours ({e})"))?;
        Ok(Reply::said(0, format!("{job}  {name} at {commit}\njob wait {job}: stays to its end. job log {job}: what it printed.\n")))
    }

    fn own_job<'a>(&self, job: &'a str) -> Result<&'a str, String> {
        let text = read_regular(&self.base.with_extension("jobs")).unwrap_or_default(); // fail-open-allow: with no note no job is this seat's
        let mine = job_id(job) && String::from_utf8_lossy(&text).lines().any(|l| l.split(' ').next() == Some(job));
        if mine { Ok(job) } else { Err(format!("{} is no job this seat started", clip(job))) }
    }

    pub(super) fn job(&self, words: &[&str]) -> Result<Reply, String> {
        let run = |argv: &[&str]| self.run(&run_of(argv)).map(|(code, out, err)| Reply { err, ..Reply::said(code, out) });
        match words {
            ["status", job] => run(&["fab", "job", "state", self.own_job(job)?]),
            ["log", job] => run(&["fab", "log", self.own_job(job)?, "-n", "200"]),
            ["log", job, n] if n.parse::<u16>().is_ok_and(|n| (1..=2000).contains(&n)) => run(&["fab", "log", self.own_job(job)?, "-n", n]),
            ["wait", job] => self.job_wait(self.own_job(job)?, WAIT_MAX_S),
            ["wait", job, secs] => {
                let secs = secs.parse::<u64>().ok().filter(|s| (1..=WAIT_MAX_S).contains(s)).ok_or(format!("SECS is 1 to {WAIT_MAX_S}"))?;
                self.job_wait(self.own_job(job)?, secs)
            }
            _ => Err("job status JOB | job wait JOB [SECS] | job log JOB [LINES, at most 2000]".into()),
        }
    }

    /// Asked in short waits, so it ends soon after its caller does or when the guest is let out.
    fn job_wait(&self, job: &str, secs: u64) -> Result<Reply, String> {
        let start = Instant::now();
        let gate = self.base.with_extension("json");
        loop {
            if !gate.is_file() {
                return Err("this seat is not let in here".into());
            }
            let left = secs.saturating_sub(start.elapsed().as_secs());
            let (code, out, err) = self.run(&run_of(&["fab", "job", "wait", job, "--timeout", &left.clamp(1, 20).to_string()]))?;
            if !gate.is_file() {
                return Err("this seat is not let in here".into());
            }
            if code != STILL_RUNS || left <= 20 || caller_gone() {
                return Ok(Reply { err, ..Reply::said(code, out) });
            }
        }
    }

    /// `land BRANCH`: asks the project's lead to take the branch in, in one row of the project's room. Nothing is merged or pushed here.
    pub(super) fn land(&self, name: &str) -> Result<Reply, String> {
        match self.land_by.as_str() {
            "ask" => {}
            "off" => return Err(format!("{} takes no branch in this way", self.project)),
            other => return Err(format!("the gate file's \"land\" is {:?}; ask and off are what there is", clip(other))),
        }
        if matches!(branch(name)?, "main" | "master") {
            return Err("name your own branch".into());
        }
        let lead = match &self.lead {
            Some(lead) => lead.clone(),
            None => crate::duty::project_lead(&self.global, &self.project)?.ok_or_else(|| format!("{} has no lead to ask; who runs this fleet names one", self.project))?,
        };
        let (clone, commit) = self.fetched(name)?;
        let (_, words) = self.git(&clone, &["log", "-1", "--format=%B", &commit], super::LIMIT)?;
        if words.lines().rfind(|l| !l.trim().is_empty()).map(str::trim) != Some("Ready: yes") {
            return Err(format!("the last commit of {name} ({commit}) does not end with the line \"Ready: yes\"; add it when the branch is ready"));
        }
        if let Some(asked) = self.asked(&commit) {
            return Ok(Reply::said(0, format!("asked already: row {asked}; its answer comes with news, wait or inbox\n")));
        }
        let own = self.own_name(name);
        let place = if self.git(&clone, &["rev-parse", "-q", "--verify", &format!("refs/heads/{own}")], super::LIMIT)?.0 == 0 {
            format!(" It is on no remote: git fetch {} {own}.", clone.display())
        } else {
            String::new()
        };
        let text = format!("@{lead} [ACT] {name} at {commit} is ready to go in (its last commit says Ready: yes).{place} Please read it and take it in, or answer here what is missing.");
        let run = Run { stdin: Some(text), ..run_of(&["fleet", "chat", "post", "--room", &self.room, "--stdin"]) };
        let (code, out, err) = self.run(&run)?;
        let more = if code == 0 { "\nNothing is merged yet: the lead's answer comes with news, wait or inbox.\n" } else { "" };
        Ok(Reply { err, ..Reply::said(code, format!("{out}{more}")) })
    }

    /// This seat's own row that asked for `commit`, if it did.
    fn asked(&self, commit: &str) -> Option<String> {
        let rows = read_regular(&self.chat.join(format!("{}.jsonl", self.room))).ok()?;
        String::from_utf8_lossy(&rows).lines().filter(|l| l.contains(commit)).filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|row| row["from"].as_str() == Some(&self.seat) && row["text"].as_str().is_some_and(|t| t.contains(" is ready to go in ")))
            .map(|row| id_of(&row).to_owned())
    }
}
