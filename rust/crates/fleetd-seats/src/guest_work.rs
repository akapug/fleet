//! A guest's own work: its pushed branch tested on a build machine, its jobs followed, its branch handed in. The caller names a
//! branch of the project's own remote and nothing else: no folder, no other remote, no option.

use super::{caller_gone, clip, id_of, run_of, Gate, Reply, Run};
use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::text::web_links;
use serde_json::Value;
use std::collections::BTreeSet;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The first fetch of a project brings all of it.
pub(super) const FETCH: Duration = Duration::from_secs(240);
const PLACE: Duration = Duration::from_secs(150);
const WAIT_MAX_S: u64 = 1500;
/// `fab job wait --timeout` says with it that the job still runs.
const STILL_RUNS: i32 = 124;
/// The end of a log the first red is looked for in.
const LOG_LINES: &str = "20000";
const WISH_CHARS: usize = 200;
const WISHES_A_DAY: usize = 3;
const DAY_S: i64 = 86_400;

/// Whether every address the owner's page would link in `line` names `host` and nothing else (a port aside): none with a
/// sign-in, a backslash or anything else before its path. The addresses are the page's own ([web_links]), read in lower case
/// so that one written in capitals is judged too.
fn links_name_only(line: &str, host: Option<&str>) -> bool {
    let low = line.to_ascii_lowercase();
    web_links(&low).into_iter().all(|link| {
        let rest = low[link].split_once("//").map_or("", |(_, rest)| rest);
        let named = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let (name, port) = named.split_once(':').unwrap_or((named, ""));
        port.bytes().all(|b| b.is_ascii_digit()) && host.is_some_and(|host| name.eq_ignore_ascii_case(host))
    })
}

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

pub(super) fn says_ready(message: &str) -> bool {
    let mut last: Vec<&str> = Vec::new();
    for line in message.lines() {
        if line.trim().is_empty() {
            last.clear();
        } else {
            last.push(line);
        }
    }
    last.iter().any(|line| line.trim() == "Ready: yes")
}

pub(super) const IDENTITY_SETTING: &str = "identity_guard.allowed_identities";

/// The identity as the push check keys it (checks/pushed_words.go identKey): the name with its spaces collapsed, then
/// ` <address>`, lowercased, so two spellings that differ only in case or spacing read as one.
fn ident_key(name: &str, address: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase() + &format!(" <{address}>")
}

/// The declared identities of a project: the project's own settings list, then the host's (`_global`), read the way the push check reads it (checks/pushed_words.go declaredIdentities: `identity_guard.allowed_identities`).
pub(super) fn declared_identities(global: &Path, project: &str) -> (BTreeSet<String>, Vec<String>) {
    let layers: Vec<PathBuf> = vec![
        global.join(".fab").join(project).join("settings.json"),
        global.join(".fab").join("_global").join("settings.json"),
    ];
    for path in layers {
        let Ok(bytes) = read_regular(&path) else { continue }; // fail-open-allow: no list here, the next layer reads
        let Ok(doc) = fleetd_infra::json::decode_strict(&bytes) else { continue };
        let Some(list) = doc.get(IDENTITY_SETTING).and_then(Value::as_array) else { continue };
        let originals: Vec<String> = list.iter().filter_map(Value::as_str).filter(|w| !w.trim().is_empty()).map(|s| s.trim().to_owned()).collect();
        let set: BTreeSet<String> = originals.iter()
            .map(|who| {
                let (name, rest) = who.split_once('<').unwrap_or((who, ""));
                let address = rest.split('>').next().unwrap_or("");
                ident_key(name.trim(), address.trim())
            })
            .collect();
        if !set.is_empty() {
            return (set, originals);
        }
    }
    (BTreeSet::new(), Vec::new())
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
        Ok(Reply::said(0, format!("{job}  {name} at {commit}\njob wait {job}: stays to its end. job log {job}: what it printed. job stop {job}: ends it.\n")))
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
            ["stop", job] => self.job_stop(job),
            ["log", job] => run(&["fab", "log", self.own_job(job)?, "-n", "200"]),
            ["log", job, n] if n.parse::<u16>().is_ok_and(|n| (1..=2000).contains(&n)) => run(&["fab", "log", self.own_job(job)?, "-n", n]),
            ["wait", job, more @ ..] if more.len() <= 1 || matches!(more, [_, "--full"]) => {
                let full = more.last() == Some(&"--full");
                let secs = match &more[..more.len() - usize::from(full)] {
                    [] => WAIT_MAX_S,
                    [secs, ..] => secs.parse::<u64>().ok().filter(|s| (1..=WAIT_MAX_S).contains(s)).ok_or(format!("SECS is 1 to {WAIT_MAX_S}"))?,
                };
                self.job_wait(self.own_job(job)?, secs, full)
            }
            _ => Err("job status JOB | job wait JOB [SECS] [--full] | job log JOB [LINES, at most 2000] | job stop JOB".into()),
        }
    }

    /// `job stop JOB`: only a job this door noted for this seat as it submitted it, and whose record in fab names this seat too.
    /// Both were written here (the gate's own note, and the seat name fab got from the gate), so no word of the caller counts. The
    /// note alone is not enough: fab may answer a `test` with an earlier green job of another seat, and that id is noted too.
    fn job_stop(&self, job: &str) -> Result<Reply, String> {
        let nobody_elses = |why: String| format!("{why}; a seat stops only what it started itself, and any other job is stopped by who started it or by who runs this fleet");
        let job = self.own_job(job).map_err(nobody_elses)?;
        let (code, out, err) = self.run(&run_of(&["fab", "job", "get", job]))?;
        let record: Value = serde_json::from_str(&out).unwrap_or_default();
        if code != 0 || record["job_id"] != job {
            return Ok(Reply { err: format!("{err}\n{job} was not stopped: its record did not read\n"), ..Reply::said(code.max(1), String::new()) });
        }
        if record["serves"]["seat"] != self.seat.as_str() {
            return Err(nobody_elses(format!("{job} is no job this seat started")));
        }
        if record["terminal"] == true {
            return Ok(Reply::said(0, format!("nothing to stop, it has ended: {}", self.job_line(job, &record))));
        }
        let (code, out, err) = self.run(&run_of(&["fab", "job", "cancel", job, "--reason", &format!("{} stopped its own job", self.seat)]))?;
        Ok(match out.trim() {
            _ if code != 0 => Reply { err, ..Reply::said(code, String::new()) },
            "CANCELLED" => Reply::said(0, format!("{job} is stopped\n")),
            "CANCEL_REQUESTED" => Reply::said(0, format!("{job} is being stopped; job wait {job} says when it has ended\n")),
            state => Reply::said(0, format!("nothing to stop, {job} had just ended: {state}\n")),
        })
    }

    /// The end of a job in one line: its result, its seconds, the first test it names as failed, and where the rest is.
    fn job_line(&self, job: &str, record: &Value) -> String {
        let state = record["state"].as_str().unwrap_or("UNKNOWN");
        let mut line = format!("{job} {state}");
        if let Some(exit) = record["exit_code"].as_i64().filter(|exit| *exit > 0) {
            line += &format!(" (exit {exit})");
        }
        let began = record["attempts"].as_array().and_then(|all| all.last()).and_then(|last| last["started_ms"].as_u64()).or(record["created_ms"].as_u64());
        if let (Some(began), Some(ended)) = (began, record["finished_ms"].as_u64()) {
            line += &format!(" in {} s", ended.saturating_sub(began).div_ceil(1000));
        }
        let red = if state == "SUCCEEDED" { None } else { self.first_red(job) };
        let why = red.map(|name| format!("first red: {name}")).or_else(|| record["reason"].as_str().filter(|why| !why.is_empty()).map(str::to_owned));
        for more in [record["test_summary"].as_str().map(str::to_owned), why].into_iter().flatten() {
            line += &format!("; {}", more.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect::<String>());
        }
        format!("{line}; its log: job log {job}; its record: job wait {job} --full\n")
    }

    fn first_red(&self, job: &str) -> Option<String> {
        let (_, log, _) = self.run(&run_of(&["fab", "log", job, "-n", LOG_LINES])).ok()?;
        log.lines().find_map(|line| fleetd_infra::text::failed_test(line.trim())).map(str::to_owned)
    }

    /// Asked in short waits, so it ends soon after its caller does or when the guest is let out.
    fn job_wait(&self, job: &str, secs: u64, full: bool) -> Result<Reply, String> {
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
            if code == STILL_RUNS {
                if left <= 20 || caller_gone() {
                    return Ok(Reply { err: format!("{job} still runs; job wait {job} goes on, job stop {job} ends it\n"), ..Reply::said(code, String::new()) });
                }
                continue;
            }
            // An answer that is no record says why, and goes out as it is.
            let record = serde_json::from_str::<Value>(&out).ok().filter(|record| !full && record["job_id"] == job);
            return Ok(match record {
                Some(record) => Reply::said(code, self.job_line(job, &record)),
                None => Reply { err, ..Reply::said(code, out) },
            });
        }
    }

    /// `wish`: one line of the member's words becomes an ordinary ask on the owner's page, filed as this seat. What to do, where,
    /// and what follows if nothing is done are the door's words, never the member's. An ask wakes no agent and sends no phone push.
    /// Three a day a seat, counted beside the gate file.
    pub(super) fn wish(&self, stdin: &mut dyn std::io::Read) -> Result<Reply, String> {
        let body = super::text(stdin)?;
        let line = super::undashed(&body)?;
        if line.chars().any(|c| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')) {
            return Err("a wish is one line of plain text, with no control character".into());
        }
        if line.chars().count() > WISH_CHARS {
            return Err(format!("a wish is at most {WISH_CHARS} characters ({} given)", line.chars().count()));
        }
        // The computer the fleet keeps for this seat, by the gate file: the only host a link may name, and the card's place.
        let node = crate::duty::gate_node(&self.global, &[&self.seat]).ok().flatten(); // fail-open-allow: unread names no computer, so no link passes
        if !links_name_only(line, node.as_deref()) {
            return Err(match &node {
                Some(node) => format!("the only link a wish may hold is one to your own computer, http://{node}/... or https://{node}/..."),
                None => "a wish holds no link: the fleet keeps no name for your computer".into(),
            });
        }
        let path = self.base.with_extension("wishes");
        let _held = LockGuard::exclusive_until(&self.base.with_extension("wishes.lock"), Instant::now() + super::LIMIT, Duration::from_millis(50))
            .map_err(|e| self.count_unread(format!("the count of wishes did not lock ({e})")))?;
        let had = match read_regular(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(self.count_unread(format!("{} did not read ({e})", path.display()))),
        };
        let now = fleetd_infra::time::now_epoch() as i64;
        let mut today: Vec<i64> = had.split_whitespace().filter_map(|at| at.parse().ok()).filter(|at| now - at < DAY_S).collect();
        if today.len() >= WISHES_A_DAY {
            let again = today.iter().min().map_or(now, |first| first + DAY_S);
            return Err(format!("{WISHES_A_DAY} wishes a day, and yours are used; you may ask again at {}", fleetd_infra::time::epoch_ts(again)));
        }
        today.push(now);
        let count = |times: &str| {
            replace_atomic(&path, times.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| self.count_unread(format!("{} was not kept ({e})", path.display())))
        };
        // Counted before it is filed: a count that cannot be kept files nothing.
        count(&today.iter().map(|at| format!("{at}\n")).collect::<String>())?;
        let place = node.as_deref().unwrap_or("another computer");
        let (code, out, err) = self.run(&run_of(&["fleet", "asks", "add", line, "--needs", "your own look", "--do", "look at it",
            "--where", place, "--takes", "a minute", "--if-not", "nothing happens", "--source", &self.seat]))?;
        // Fleet's other words here quote what the owner said before: none of them leaves this computer but a refusal's.
        let Some(id) = out.lines().find_map(|l| l.strip_prefix("ask ")?.split_once(" open: ").map(|(id, _)| id)).filter(|_| code == 0) else {
            count(&had)?;
            // Fleet's own refusal names rows and ways of this computer; the one a wish can meet is a command to be typed.
            let why = if err.contains("fleet asks: REFUSED") { "a wish asks him to look, never to run a command: say it in plain words" } else { "ask who runs this fleet" };
            return Err(format!("the wish was not filed; {why}"));
        };
        Ok(Reply::said(0, format!("on the owner's page as ask {id}; {} more today\n", WISHES_A_DAY - today.len())))
    }

    /// The far computer is told only that its count failed; why, with this computer's paths, goes into the call log here.
    fn count_unread(&self, why: String) -> String {
        let line = serde_json::json!({"at": fleetd_infra::time::now_epoch() as i64, "call": ["wish"], "exit": super::REFUSED, "why": why});
        let noted = std::fs::OpenOptions::new().append(true).create(true).mode(0o600).open(self.base.with_extension("log")) // fail-open-allow: an append, never a read
            .and_then(|mut log| log.write_all(format!("{line}\n").as_bytes()));
        if noted.is_err() {
            return "your count of today's wishes is not readable, and why was not noted; ask who runs this fleet".into();
        }
        "your count of today's wishes is not readable; ask who runs this fleet".into()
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
        self.authors_of(&clone, &commit)?;
        let (_, words) = self.git(&clone, &["log", "-1", "--format=%B", &commit], super::LIMIT)?;
        if !says_ready(&words) {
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

    fn authors_of(&self, clone: &std::path::Path, commit: &str) -> Result<(), String> {
        let (keys, originals) = declared_identities(&self.global, &self.project);
        if keys.is_empty() {
            return Ok(()); // fail-open-allow: a project that declares no identity is not judged on one
        }
        let trunk = match self.trunk_of(clone) {
            Ok(trunk) => trunk,
            Err(_) => return Ok(()), // fail-open-allow: no trunk to read against, the check leaves the branch out
        };
        let (_, said) = self.git(clone, &["log", "--format=%an%x00%ae", &format!("{trunk}..{commit}")], super::LIMIT)?;
        for line in said.lines() {
            let (name, address) = line.split_once('\0').unwrap_or((line, ""));
            if !keys.contains(&ident_key(name, address)) {
                // The two lines carry the project's own declared identity in its original spelling, never the offender's.
                let (declared_name, declared_address) = originals.first().map(|who| who.split_once('<').unwrap_or((who, "")))
                    .map(|(name, rest)| (name.trim().to_owned(), rest.trim_end_matches('>').trim().to_owned()))
                    .unwrap_or_default();
                return Err(format!("the commit {commit} was made by {} <{address}>, which {} does not declare; make the commit again under the identity the project declares (the last one with git commit --amend --reset-author):\ngit config user.name {declared_name}\ngit config user.email {declared_address}", name.trim(), self.project));
            }
        }
        Ok(())
    }

    /// The project's trunk in the clone: fetched from its own remote, as [pull](super::pull::Gate::pull) reads it.
    fn trunk_of(&self, clone: &std::path::Path) -> Result<String, String> {
        let name = match self.git(self.cwd.as_ref(), &["config", "--get", "fab.trunkRef"], super::LIMIT)?.1.strip_prefix("refs/heads/") {
            Some(name) => Some(name.to_owned()),
            None => {
                let said = self.git(clone, &["ls-remote", "--symref", "origin", "HEAD"], super::LIMIT)?.1;
                said.lines().find_map(|l| l.strip_prefix("ref: refs/heads/")?.strip_suffix("\tHEAD")).map(str::to_owned)
            },
        };
        let name = branch(name.as_deref().ok_or("the project's remote names no trunk; name a branch")?)?.to_owned();
        if self.git(clone, &["fetch", "-q", "--no-tags", "--no-recurse-submodules", "origin", &format!("+refs/heads/{name}:refs/remotes/origin/{name}")], FETCH)?.0 != 0 {
            return Err(format!("no trunk {name} came from the project's remote"));
        }
        Ok(format!("refs/remotes/origin/{name}"))
    }
}
