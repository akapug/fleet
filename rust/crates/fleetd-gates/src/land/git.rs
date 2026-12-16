//! Duty 4's git, as the resident land service asks it (DECISIONS 12-03 12:35pm PT: one resident land service, no process
//! tree per land; Working rules: git through a library or one long-lived helper, never a fork per question).
//!
//! gen5 carries no git library, so each repository the service touches gets two long-lived helpers, started on its first
//! question and kept until the service lets the repository go: `git cat-file --batch-command` answers every revision and
//! object read (a revision's object id, a commit's tree, parents and committer time; ancestry is walked over those parents
//! in this process), and `git merge-tree --write-tree --stdin -z --no-messages` answers every prospective merge. What
//! crosses a boundary runs once, as one bounded call (`run`): the caller's worktree status, the merge written into the
//! caller's lane, the fetch of a moved trunk, and the push to the destination, which carries the repository's pre-push
//! hook (the gate). gen3's lander forked git for each question (rev-parse, merge-base, rev-list, merge-tree, config, ...),
//! about 40 processes for one dry run (DECISIONS 12-03 SPAWN COST IS A GATE: 314 processes in 6 s during push rungs).

use std::cell::RefCell;
use std::collections::{BinaryHeap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::os::unix::process::CommandExt;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

type EnvList = Arc<[(String, String)]>;

thread_local! {
    static EXTRA_ENV: RefCell<Vec<EnvList>> = const { RefCell::new(Vec::new()) };
}

fn current_env() -> Option<EnvList> {
    EXTRA_ENV.with(|stack| stack.borrow().last().cloned())
}

/// Run `f` with `env` applied to every git subprocess spawned on this thread (before per-call overrides).
pub(crate) fn with_env<T>(env: &Arc<[(String, String)]>, f: impl FnOnce() -> T) -> T {
    if env.is_empty() {
        return f();
    }
    struct Pop;
    impl Drop for Pop {
        fn drop(&mut self) {
            EXTRA_ENV.with(|stack| {
                stack.borrow_mut().pop();
            });
        }
    }
    EXTRA_ENV.with(|stack| stack.borrow_mut().push(Arc::clone(env)));
    let _pop = Pop;
    f()
}

/// The repository selection a call must not inherit from the resident's environment (gen3 land/reads.py SELECTION_ENV):
/// every call names its repository by its working directory.
pub(crate) const SELECTION_ENV: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

/// A full object id, SHA-1 or SHA-256, lower-case hex.
pub fn is_oid(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT)
        .arg("-C")
        .arg(dir)
        .args(args);
    for name in SELECTION_ENV {
        cmd.env_remove(name);
    }
    if let Some(extra) = current_env() {
        for (k, v) in extra.iter() {
            cmd.env(k, v);
        }
    }
    cmd
}

/// One bounded call's answer: exit code (-1 when git did not run or ran past its bound), stdout and stderr.
#[derive(Clone, Debug)]
pub struct Ran {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl Ran {
    pub fn ok(&self) -> bool {
        self.code == 0
    }

    /// gen3 land/reads.py said: every stderr line, else stdout's, each stripped and joined by " | ", else that it printed
    /// nothing; cut at `limit` characters.
    pub fn said(&self, limit: usize) -> String {
        said(self.code, &self.out, &self.err, limit)
    }
}

/// gen3 land/reads.py said over one call's code and output.
pub fn said(code: i32, out: &str, err: &str, limit: usize) -> String {
    let lines = |text: &str| -> Vec<String> {
        text.lines().map(py_strip).filter(|l| !l.is_empty()).map(str::to_owned).collect()
    };
    let mut got = lines(err);
    if got.is_empty() {
        got = lines(out);
    }
    if got.is_empty() {
        return format!("git exited {code} and printed nothing");
    }
    let text = got.join(" | ");
    if text.chars().count() <= limit {
        text
    } else {
        format!("{} ...", text.chars().take(limit).collect::<String>())
    }
}

/// Python's str.strip(): whitespace only, so a NUL is kept as gen3 keeps it.
pub fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// One git call in `dir`, ended at `bound`: the transport and worktree calls that cross a boundary, never a read the
/// helpers answer. `env` adds variables for this call alone.
pub fn run(dir: &Path, args: &[&str], bound: Duration, env: &[(&str, &str)]) -> Ran {
    run_input(dir, args, bound, env, None)
}

/// `run` with `input` written to git's stdin (a commit message to `commit-tree -F -`), else stdin closed.
pub fn run_input(dir: &Path, args: &[&str], bound: Duration, env: &[(&str, &str)], input: Option<&[u8]>) -> Ran {
    let (code, out, err) = run_bytes(dir, args, bound, env, input);
    Ran { code, out: String::from_utf8_lossy(&out).into_owned(), err }
}

/// `run_input` with stdout as git wrote it, byte for byte (a blob a merge joins): (exit code, stdout, stderr).
pub fn run_bytes(dir: &Path, args: &[&str], bound: Duration, env: &[(&str, &str)], input: Option<&[u8]>) -> (i32, Vec<u8>, String) {
    let mut cmd = command(dir, args);
    cmd.envs(env.iter().copied());
    bounded(cmd, "git", bound, input)
}

/// One child the land runs and reads whole (git, or the fab client of a land's own job), ended at `bound`: (exit code,
/// stdout, stderr); -1 when `what` did not run or ran past its bound, which stderr then says (gen3's subprocess.run with
/// timeout=).
pub fn bounded(mut cmd: Command, what: &str, bound: Duration, input: Option<&[u8]>) -> (i32, Vec<u8>, String) {
    match fleetd_infra::child::bounded(&mut cmd, input, bound) {
        Err(e) => (-1, Vec::new(), format!("{what} did not run: {e}")),
        Ok(got) if !got.finished() => {
            (-1, Vec::new(), format!("{what} ran past its bound of {} s and was stopped", bound.as_secs()))
        }
        Ok(got) => {
            let code = got.code().unwrap_or(-1);
            let err = got.err_text();
            (code, got.out, err)
        }
    }
}

/// Which of the push's two clocks ran out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expired {
    /// No line said the hook's gate job had a node before the queue allowance ran out: the tests never ran.
    Queue,
    /// The push's own wall, counted from that line.
    Wall,
}

/// The push's answer: exit code (-1 when git did not run or a clock ran out), its stdout and stderr as one stream of
/// lines, in the order git and its hook wrote them, and which clock ran out, if one did.
#[derive(Debug)]
pub struct Pushed {
    pub code: i32,
    pub lines: Vec<String>,
    pub expired: Option<Expired>,
}

/// The push, with gen3's two clocks (land/lander.py _push, fleet/687): until a line for which `running` holds (the hook's
/// gate job has a node), only the `queue` allowance runs, never tighter than `wall`; from that line, the push's own
/// `wall`. A rung job fabd re-places mid-run (a `PUSH-REPLACED` line, gen3 pushtests.REPLACED, once the wall started) gets
/// a fresh wall from its new RUNNING line (gen3 8bbbad8e4c6b). The push runs in its own process group, which an expired
/// clock kills whole, hook and gate client included.
/// `env` adds variables for the push alone: the land's mark its hook reads (gen3 FAB_PUSH_IS_LAND) and the seat it names.
pub fn push(
    dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    queue: Duration,
    wall: Duration,
    running: impl Fn(&str) -> bool,
) -> Pushed {
    let failed = |why: String| Pushed { code: -1, lines: vec![why], expired: None };
    let (reader, writer) = match std::io::pipe() {
        Ok(pair) => pair,
        Err(e) => return failed(format!("git push did not run: {e}")),
    };
    let second = match writer.try_clone() {
        Ok(w) => w,
        Err(e) => return failed(format!("git push did not run: {e}")),
    };
    let mut cmd = command(dir, args);
    // gen3 land/lander.py _push pops the train hold's stamp before it may set its own (8bbbad8e4c6b): an inherited
    // FAB_PUSH_HOLD_END_NS never reaches the hook; `env` re-adds it only when this push carries one.
    cmd.env_remove(super::pushtests::HOLD_END_ENV).envs(env.iter().copied()).stdin(Stdio::null()).stdout(writer).stderr(second).process_group(0);
    let spawned = cmd.spawn();
    // The command holds this process's copies of the pipe's write end: drop them, so the stream ends when git's do.
    drop(cmd);
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => return failed(format!("git push did not run: {e}")),
    };
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut stream = BufReader::new(reader);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match stream.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf);
                    if tx.send(line.strip_suffix('\n').unwrap_or(&line).to_owned()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let mut deadline = Instant::now() + queue.max(wall);
    let mut placed = false;
    // gen3 8bbbad8e4c6b: a rung job fabd re-places mid-run (a PUSH-REPLACED line once the wall started) restarts the
    // push's own wall at its new RUNNING line, so a job re-placed late is not cut at the first RUNNING's deadline.
    let mut replaced = false;
    let mut lines = Vec::new();
    let clock = |placed: bool| if placed { Expired::Wall } else { Expired::Queue };
    let mut expired = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Some(clock(placed));
        }
        match rx.recv_timeout(left) {
            Ok(line) => {
                if running(&line) {
                    if replaced {
                        deadline = Instant::now() + wall;
                    }
                    replaced = false;
                    if !placed {
                        placed = true;
                        deadline = Instant::now() + wall;
                    }
                } else if placed && line.starts_with("PUSH-REPLACED") {
                    replaced = true;
                }
                lines.push(line);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break None,
        }
    };
    let mut code = -1;
    if expired.is_none() {
        // The stream ended; git itself must exit within the clock that is running.
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    code = status.code().unwrap_or(-1);
                    break;
                }
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
                _ => {
                    expired = Some(clock(placed));
                    break;
                }
            }
        }
    }
    if expired.is_some() {
        let _ = fleetd_infra::isolation::kill_process_group(child.id());
        let _ = child.wait();
    }
    Pushed { code, lines, expired }
}

/// A long-lived git process answering one request per line on its stdin.
struct Helper {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Helper {
    fn start(dir: &Path, args: &[&str], env: &[(String, String)]) -> Result<Helper, String> {
        let mut cmd = command(dir, args);
        for (k, v) in env {
            cmd.env(k, v);
        }
        cmd.env("GIT_OPTIONAL_LOCKS", "0").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| format!("git {} did not start: {e}", args.join(" ")))?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("git helper has no pipes".into());
        };
        Ok(Helper { child, input, output: BufReader::new(output) })
    }

    fn ask(&mut self, line: &str) -> Result<(), String> {
        self.input
            .write_all(line.as_bytes())
            .and_then(|_| self.input.write_all(b"\n"))
            .and_then(|_| self.input.flush())
            .map_err(|e| format!("git helper did not take the request: {e}"))
    }

    fn line(&mut self, end: u8) -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        match self.output.read_until(end, &mut buf) {
            Ok(0) => Err("git helper ended".into()),
            Ok(_) if buf.last() == Some(&end) => {
                buf.pop();
                Ok(buf)
            }
            Ok(_) => Err("git helper ended mid-answer".into()),
            Err(e) => Err(format!("git helper did not answer: {e}")),
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A commit as the land reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub tree: String,
    pub parents: Vec<String>,
    /// The committer timestamp, seconds since the epoch.
    pub time: i64,
}

/// One prospective merge: clean or not, the tree it wrote, and each conflicted path once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Merged {
    pub clean: bool,
    pub tree: String,
    pub conflicted: Vec<String>,
}

/// One repository the land service reads, with its helpers.
pub struct Repo {
    dir: PathBuf,
    env: Arc<[(String, String)]>,
    cat: Mutex<Option<Helper>>,
    merge: Mutex<Option<Helper>>,
}

impl Repo {
    pub fn new(dir: &Path) -> Repo {
        Repo {
            dir: dir.to_owned(),
            env: current_env().unwrap_or_else(|| Arc::from([])),
            cat: Mutex::new(None),
            merge: Mutex::new(None),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// One exchange with a helper, started on first use; a helper that fails is dropped, so the next question starts a
    /// fresh one rather than reading a stream out of step.
    fn with<T>(
        &self,
        slot: &Mutex<Option<Helper>>,
        args: &[&str],
        exchange: impl FnOnce(&mut Helper) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut held = slot.lock().map_err(|_| "git helper lock poisoned".to_string())?;
        if held.is_none() {
            *held = Some(Helper::start(&self.dir, args, &self.env)?);
        }
        let helper = held.as_mut().ok_or("git helper missing")?;
        let got = exchange(helper);
        if got.is_err() {
            *held = None;
        }
        got
    }

    fn cat<T>(&self, exchange: impl FnOnce(&mut Helper) -> Result<T, String>) -> Result<T, String> {
        self.with(&self.cat, &["cat-file", "--batch-command"], exchange)
    }

    /// The object id and type `rev` names, None when it names nothing.
    pub fn info(&self, rev: &str) -> Result<Option<(String, String)>, String> {
        if rev.is_empty() || rev.contains(['\n', '\r']) {
            return Ok(None);
        }
        self.cat(|h| {
            h.ask(&format!("info {rev}"))?;
            let line = String::from_utf8_lossy(&h.line(b'\n')?).into_owned();
            let fields: Vec<&str> = line.split(' ').collect();
            Ok(match fields.as_slice() {
                [oid, kind, _size] if is_oid(oid) => Some(((*oid).to_owned(), (*kind).to_owned())),
                _ => None,
            })
        })
    }

    /// The commit `rev` names (peeled through tags), None when it names none.
    pub fn resolve_commit(&self, rev: &str) -> Result<Option<String>, String> {
        Ok(match self.info(&format!("{rev}^{{commit}}"))? {
            Some((oid, kind)) if kind == "commit" => Some(oid),
            _ => None,
        })
    }

    /// A commit's tree, parents and committer time.
    pub fn commit(&self, oid: &str) -> Result<Commit, String> {
        self.commit_and_message(oid).map(|(c, _)| c)
    }

    /// A commit and its message, read through the helper.
    pub fn commit_and_message(&self, oid: &str) -> Result<(Commit, String), String> {
        if !is_oid(oid) {
            return Err(format!("{oid} is not an object id"));
        }
        let body = self.cat(|h| {
            h.ask(&format!("contents {oid}"))?;
            let head = String::from_utf8_lossy(&h.line(b'\n')?).into_owned();
            let fields: Vec<&str> = head.split(' ').collect();
            let size: usize = match fields.as_slice() {
                [_, "commit", size] => size.parse().map_err(|_| format!("git helper said {head}"))?,
                _ => return Err(format!("{oid} is not a commit ({head})")),
            };
            let mut body = vec![0; size + 1];
            h.output.read_exact(&mut body).map_err(|e| format!("git helper did not answer: {e}"))?;
            body.pop();
            Ok(body)
        })?;
        let text = String::from_utf8_lossy(&body);
        let (head, message) = text.split_once("\n\n").unwrap_or((&text, ""));
        let mut commit = Commit { tree: String::new(), parents: Vec::new(), time: 0 };
        for line in head.lines() {
            if let Some(tree) = line.strip_prefix("tree ") {
                commit.tree = tree.to_owned();
            } else if let Some(parent) = line.strip_prefix("parent ") {
                commit.parents.push(parent.to_owned());
            } else if let Some(who) = line.strip_prefix("committer ") {
                let mut words = who.rsplit(' ');
                let _zone = words.next();
                commit.time = words.next().and_then(|t| t.parse().ok()).unwrap_or(0);
            }
        }
        if !is_oid(&commit.tree) {
            return Err(format!("commit {oid} names no tree"));
        }
        Ok((commit, message.to_owned()))
    }

    /// Whether `ancestor` is `commit` or reachable from it (git merge-base --is-ancestor), walked newest first over
    /// the parents the helper reads. A commit older than `ancestor` by more than `skew` seconds ends that line: git's own
    /// date cut, for a history with no commit-graph. Past `max` commits the walk is unfinished and says so.
    pub fn is_ancestor(&self, ancestor: &str, commit: &str, max: usize, skew: i64) -> Result<bool, String> {
        if ancestor == commit {
            return Ok(true);
        }
        let floor = self.commit(ancestor)?.time - skew;
        let mut seen = HashSet::new();
        let mut queue = BinaryHeap::new();
        let first = self.commit(commit)?;
        queue.push((first.time, commit.to_owned(), first.parents));
        while let Some((_, _, parents)) = queue.pop() {
            if seen.len() >= max {
                return Err(format!("the ancestry walk from {} passed land.git_walk_max ({max} commits)", short(commit)));
            }
            for parent in parents {
                if parent == ancestor {
                    return Ok(true);
                }
                if seen.insert(parent.clone()) {
                    let p = self.commit(&parent)?;
                    if p.time >= floor {
                        queue.push((p.time, parent, p.parents));
                    }
                }
            }
        }
        Ok(false)
    }

    /// The commits `tip` holds that `base` does not, counted up to `max` (git rev-list --count base..tip).
    pub fn ahead(&self, base: &str, tip: &str, max: usize) -> Result<usize, String> {
        let mut behind = HashSet::new();
        let mut stack = vec![base.to_owned()];
        while let Some(oid) = stack.pop() {
            if behind.len() >= max {
                return Err(format!("the history of {} passed land.git_walk_max ({max} commits)", short(base)));
            }
            if behind.insert(oid.clone()) {
                stack.extend(self.commit(&oid)?.parents);
            }
        }
        let mut ahead = HashSet::new();
        let mut stack = vec![tip.to_owned()];
        while let Some(oid) = stack.pop() {
            if behind.contains(&oid) || !ahead.insert(oid.clone()) {
                continue;
            }
            if ahead.len() > max {
                return Err(format!("the history of {} passed land.git_walk_max ({max} commits)", short(tip)));
            }
            stack.extend(self.commit(&oid)?.parents);
        }
        Ok(ahead.len())
    }

    /// Every merge base of two commits (git merge-base --all): the common ancestors no other common ancestor descends from.
    pub fn merge_bases(&self, a: &str, b: &str, max: usize) -> Result<Vec<String>, String> {
        let reach = |from: &str| -> Result<HashSet<String>, String> {
            let mut got = HashSet::new();
            let mut stack = vec![from.to_owned()];
            while let Some(oid) = stack.pop() {
                if got.len() > max {
                    return Err(format!("the history of {} passed land.git_walk_max ({max} commits)", short(from)));
                }
                if got.insert(oid.clone()) {
                    stack.extend(self.commit(&oid)?.parents);
                }
            }
            Ok(got)
        };
        let (ra, rb) = (reach(a)?, reach(b)?);
        let common: HashSet<&String> = ra.intersection(&rb).collect();
        let mut below = HashSet::new();
        for oid in &common {
            for parent in self.commit(oid)?.parents {
                let mut stack = vec![parent];
                while let Some(p) = stack.pop() {
                    if below.insert(p.clone()) {
                        stack.extend(self.commit(&p)?.parents);
                    }
                }
            }
        }
        let mut bases: Vec<String> = common.into_iter().filter(|c| !below.contains(*c)).cloned().collect();
        bases.sort();
        Ok(bases)
    }

    /// The prospective merge of two commits (git merge-tree --write-tree), through the repository's long-lived helper.
    pub fn merge_tree(&self, ours: &str, theirs: &str) -> Result<Merged, String> {
        if !is_oid(ours) || !is_oid(theirs) {
            return Err("a prospective merge takes two object ids".into());
        }
        self.with(&self.merge, &["merge-tree", "--write-tree", "--stdin", "-z", "--no-messages"], |h| {
            h.ask(&format!("{ours} {theirs}"))?;
            let status = String::from_utf8_lossy(&h.line(0)?).into_owned();
            let tree = String::from_utf8_lossy(&h.line(0)?).into_owned();
            if !is_oid(&tree) {
                return Err(format!("git merge-tree wrote no tree ({status} {tree})"));
            }
            let mut conflicted = Vec::new();
            loop {
                let entry = h.line(0)?;
                if entry.is_empty() {
                    break;
                }
                let entry = String::from_utf8_lossy(&entry).into_owned();
                if let Some((_, path)) = entry.split_once('\t') {
                    if !conflicted.iter().any(|p| p == path) {
                        conflicted.push(path.to_owned());
                    }
                }
            }
            match status.as_str() {
                "1" => Ok(Merged { clean: true, tree, conflicted }),
                "0" => Ok(Merged { clean: false, tree, conflicted }),
                other => Err(format!("git merge-tree said {other}")),
            }
        })
    }
}

/// A commit id cut to the twelve characters gen3 prints.
pub fn short(oid: &str) -> &str {
    &oid[..oid.char_indices().nth(12).map_or(oid.len(), |(i, _)| i)]
}

/// gen3 `land/pushhook/git.py::shallow_cut`: None for a full checkout, else count & first commit in `.git/shallow`.
pub fn shallow_cut(dir: &Path, bound: Duration) -> Option<String> {
    let check = run(dir, &["rev-parse", "--is-shallow-repository"], bound, &[]);
    if !check.ok() || py_strip(&check.out) != "true" {
        return None;
    }
    let loc = run(dir, &["rev-parse", "--path-format=absolute", "--git-path", "shallow"], bound, &[]);
    let path = py_strip(&loc.out);
    let cut: Vec<String> = match fleetd_infra::fs::read_regular(Path::new(path)) {
        Ok(raw) => String::from_utf8_lossy(&raw).lines().map(py_strip).filter(|l| !l.is_empty()).map(str::to_owned).collect(),
        Err(_) => Vec::new(),
    };
    let first = cut.first().map(|s| short(s)).unwrap_or("unread");
    Some(format!("{} commit(s) in {path}, the first {first}", cut.len()))
}

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn short_non_ascii_crossing_byte_12_does_not_panic() {
        assert_eq!(short("aaaaaaaaaaaé"), "aaaaaaaaaaaé");
    }
}
