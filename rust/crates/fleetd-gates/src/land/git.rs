
use std::cell::RefCell;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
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

    pub fn said(&self, limit: usize) -> String {
        said(self.code, &self.out, &self.err, limit)
    }
}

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
    cmd.env_remove(super::pushtests::HOLD_END_ENV).envs(env.iter().copied()).stdin(Stdio::null()).stdout(writer).stderr(second).process_group(0);
    let spawned = cmd.spawn();
    // The command holds this process's copies of the pipe's write end: drop them, so the stream ends when git's do.
    drop(cmd);
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => return failed(format!("git push did not run: {e}")),
    };
    let (tx, rx) = mpsc::channel::<String>();
    spawn_line_reader(reader, tx, "land-push-read");
    let mut deadline = Instant::now() + queue.max(wall);
    let mut placed = false;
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

pub(crate) fn spawn_line_reader(reader: std::io::PipeReader, tx: mpsc::Sender<String>, name: &'static str) {
    std::thread::spawn(move || {
        fleetd_infra::dutyio::fold(name, move || {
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
    });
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

/// Maximum immutable commit headers cached per `Repo` (`CommitCache`).
pub(crate) const COMMIT_CACHE_MAX: usize = 16_384;

#[derive(Default)]
struct CommitCache {
    map: HashMap<String, Commit>,
    order: VecDeque<String>,
    bytes: usize,
}

impl CommitCache {
    fn entry_bytes(oid: &str, c: &Commit) -> usize {
        oid.len() * 2
            + c.tree.capacity()
            + c.parents.capacity() * std::mem::size_of::<String>()
            + c.parents.iter().map(String::capacity).sum::<usize>()
            + std::mem::size_of::<Commit>()
            + std::mem::size_of::<String>() * 2
    }

    fn get(&self, oid: &str) -> Option<Commit> {
        self.map.get(oid).cloned()
    }

    fn insert(&mut self, oid: String, commit: Commit) {
        if self.map.contains_key(&oid) {
            return;
        }
        while self.map.len() >= COMMIT_CACHE_MAX {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.map.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(Self::entry_bytes(&oldest, &evicted));
            }
        }
        self.bytes = self.bytes.saturating_add(Self::entry_bytes(&oid, &commit));
        self.order.push_back(oid.clone());
        self.map.insert(oid, commit);
    }
}

/// One repository the land service reads, with its helpers and bounded immutable commit-header cache.
pub struct Repo {
    dir: PathBuf,
    env: Arc<[(String, String)]>,
    cat: Mutex<Option<Helper>>,
    merge: Mutex<Option<Helper>>,
    commits: Mutex<CommitCache>,
}

impl Repo {
    pub fn new(dir: &Path) -> Repo {
        Repo {
            dir: dir.to_owned(),
            env: current_env().unwrap_or_else(|| Arc::from([])),
            cat: Mutex::new(None),
            merge: Mutex::new(None),
            commits: Mutex::new(CommitCache::default()),
        }
    }

    pub(crate) fn commit_cache_stats(&self) -> Option<(usize, usize)> {
        self.commits.try_lock().ok().map(|g| (g.map.len(), g.bytes))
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

    /// A commit's tree, parents and committer time, served from the bounded immutable OID cache when held.
    pub fn commit(&self, oid: &str) -> Result<Commit, String> {
        if !is_oid(oid) {
            return Err(format!("{oid} is not an object id"));
        }
        if let Some(cached) = self.commits.lock().unwrap_or_else(|p| p.into_inner()).get(oid) {
            return Ok(cached);
        }
        self.commit_and_message(oid).map(|(c, _)| c)
    }

    /// A commit and its message, read through the helper (also populates the immutable commit-header cache).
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
        self.commits.lock().unwrap_or_else(|p| p.into_inner()).insert(oid.to_owned(), commit.clone());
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
    /// Walks `base` and `tip` concurrently in newest-first timestamp order (paint-down-to-common) instead of
    /// streaming the entire history of `base` down to root.
    pub fn ahead(&self, base: &str, tip: &str, max: usize) -> Result<usize, String> {
        if base == tip {
            let _ = self.commit(base)?;
            return Ok(0);
        }
        const FLAG_BASE: u8 = 1;
        const FLAG_TIP: u8 = 2;

        let base_c = self.commit(base)?;
        let tip_c = self.commit(tip)?;

        let mut flags: HashMap<String, u8> = HashMap::new();
        let mut heap: BinaryHeap<(i64, String)> = BinaryHeap::new();
        let mut in_heap_tip_only: HashSet<String> = HashSet::new();
        let mut tip_only: HashSet<String> = HashSet::new();
        let mut expanded_base: HashSet<String> = HashSet::new();
        let mut parents_of: HashMap<String, Vec<String>> = HashMap::new();
        let mut visited_base = 1usize;
        let mut visited_tip = 1usize;

        flags.insert(base.to_owned(), FLAG_BASE);
        flags.insert(tip.to_owned(), FLAG_TIP);
        in_heap_tip_only.insert(tip.to_owned());
        heap.push((base_c.time, base.to_owned()));
        heap.push((tip_c.time, tip.to_owned()));

        let paint_base_visited = |start: &str,
                                  flags: &mut HashMap<String, u8>,
                                  tip_only: &mut HashSet<String>,
                                  in_heap_tip_only: &mut HashSet<String>,
                                  parents_of: &HashMap<String, Vec<String>>| {
            let mut stack = vec![start.to_owned()];
            while let Some(cur) = stack.pop() {
                tip_only.remove(&cur);
                in_heap_tip_only.remove(&cur);
                if let Some(ps) = parents_of.get(&cur) {
                    for p in ps {
                        let entry = flags.entry(p.clone()).or_insert(0);
                        if *entry & FLAG_BASE == 0 {
                            *entry |= FLAG_BASE;
                            stack.push(p.clone());
                        }
                    }
                }
            }
        };

        // Dates order work; they never prove non-reachability. Once TIP is exhausted,
        // try one graph cut. If inconclusive, keep painting BASE under the same walk cap.
        let mut checked_cut = false;
        while let Some((_, oid)) = heap.pop() {
            if in_heap_tip_only.is_empty() {
                if tip_only.is_empty() {
                    return Ok(0);
                }
                if !checked_cut {
                    checked_cut = true;
                    // A meeting point may be queued twice (once per side).
                    let sole_frontier = heap.iter().all(|(_, other)| *other == oid).then_some(oid.as_str());
                    if Self::ahead_proven(base, sole_frontier, &tip_only, &parents_of) {
                        return Ok(tip_only.len());
                    }
                }
            }
            in_heap_tip_only.remove(&oid);
            let f = flags.get(&oid).copied().unwrap_or(0);
            if f & FLAG_BASE != 0 {
                if !expanded_base.insert(oid.clone()) {
                    continue;
                }
                let c = self.commit(&oid)?;
                for p in c.parents {
                    let cur = flags.get(&p).copied().unwrap_or(0);
                    if cur & FLAG_BASE != 0 {
                        continue;
                    }
                    if cur == 0 {
                        visited_base += 1;
                        if visited_base > max {
                            return Err(format!("the history of {} passed land.git_walk_max ({max} commits)", short(base)));
                        }
                    }
                    flags.insert(p.clone(), cur | FLAG_BASE);
                    if cur & FLAG_TIP != 0 {
                        paint_base_visited(&p, &mut flags, &mut tip_only, &mut in_heap_tip_only, &parents_of);
                    }
                    if !expanded_base.contains(&p) {
                        let pc = self.commit(&p)?;
                        heap.push((pc.time, p));
                    }
                }
            } else if f & FLAG_TIP != 0 {
                if tip_only.insert(oid.clone()) && tip_only.len() > max {
                    return Err(format!("the history of {} passed land.git_walk_max ({max} commits)", short(tip)));
                }
                let c = self.commit(&oid)?;
                parents_of.insert(oid.clone(), c.parents.clone());
                for p in c.parents {
                    let cur = flags.get(&p).copied().unwrap_or(0);
                    if cur != 0 {
                        continue;
                    }
                    visited_tip += 1;
                    if visited_tip > max {
                        return Err(format!("the history of {} passed land.git_walk_max ({max} commits)", short(tip)));
                    }
                    let pc = self.commit(&p)?;
                    flags.insert(p.clone(), FLAG_TIP);
                    in_heap_tip_only.insert(p.clone());
                    heap.push((pc.time, p));
                }
            }
        }

        Ok(tip_only.len())
    }

    /// A strict descendant of BASE cannot also be its ancestor. At a simple fork, every
    /// unvisited BASE path passes through the sole remaining frontier commit. Its strict
    /// descendants still marked TIP-only are therefore also safe to count. Never infer
    /// this from just one arm of a merge when other BASE paths remain.
    fn ahead_proven(
        base: &str,
        sole_frontier: Option<&str>,
        tip_only: &HashSet<String>,
        parents_of: &HashMap<String, Vec<String>>,
    ) -> bool {
        let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
        for child in tip_only {
            for parent in &parents_of[child] {
                children.entry(parent).or_default().push(child);
            }
        }
        let mut proven = HashSet::new();
        let mut stack = vec![base];
        stack.extend(sole_frontier);
        while let Some(parent) = stack.pop() {
            if let Some(kids) = children.get(parent) {
                for &child in kids {
                    if proven.insert(child) {
                        stack.push(child);
                    }
                }
            }
        }
        proven.len() == tip_only.len()
    }

    /// Every merge base of two commits (git merge-base --all): the common ancestors no other common ancestor descends
    /// from. Uses Git's paint-down-to-common priority walk so near-tip forks stop at the merge base instead of
    /// streaming the entire repository history three times.
    pub fn merge_bases(&self, a: &str, b: &str, max: usize) -> Result<Vec<String>, String> {
        if a == b {
            let _ = self.commit(a)?;
            return Ok(vec![a.to_owned()]);
        }
        const FLAG_A: u8 = 1;
        const FLAG_B: u8 = 2;
        const FLAG_STALE: u8 = 4;
        const FLAG_RESULT: u8 = 8;

        let ca = self.commit(a)?;
        let cb = self.commit(b)?;

        let mut flags: HashMap<String, u8> = HashMap::new();
        let mut heap: BinaryHeap<(i64, String)> = BinaryHeap::new();
        let mut in_heap: HashSet<String> = HashSet::new();
        let mut non_stale_in_heap: HashSet<String> = HashSet::new();
        let mut candidates: Vec<String> = Vec::new();
        let mut visited = 2usize;
        if visited > max {
            return Err(format!("the history of {} passed land.git_walk_max ({max} commits)", short(a)));
        }

        flags.insert(a.to_owned(), FLAG_A);
        flags.insert(b.to_owned(), FLAG_B);
        in_heap.insert(a.to_owned());
        in_heap.insert(b.to_owned());
        non_stale_in_heap.insert(a.to_owned());
        non_stale_in_heap.insert(b.to_owned());
        heap.push((ca.time, a.to_owned()));
        heap.push((cb.time, b.to_owned()));

        while !non_stale_in_heap.is_empty() {
            let Some((_, oid)) = heap.pop() else {
                break;
            };
            in_heap.remove(&oid);
            non_stale_in_heap.remove(&oid);
            let f = flags.get(&oid).copied().unwrap_or(0);
            let prop = if (f & (FLAG_A | FLAG_B)) == (FLAG_A | FLAG_B) && (f & FLAG_STALE) == 0 {
                if f & FLAG_RESULT == 0 {
                    flags.insert(oid.clone(), f | FLAG_RESULT);
                    candidates.push(oid.clone());
                }
                FLAG_A | FLAG_B | FLAG_STALE
            } else {
                f & (FLAG_A | FLAG_B | FLAG_STALE)
            };
            let c = self.commit(&oid)?;
            for p in c.parents {
                let cur = flags.get(&p).copied().unwrap_or(0);
                if (cur & prop) == prop {
                    continue;
                }
                if cur == 0 {
                    visited += 1;
                    if visited > max {
                        return Err(format!("the history of {} passed land.git_walk_max ({max} commits)", short(a)));
                    }
                }
                let next = cur | prop;
                flags.insert(p.clone(), next);
                let pc = self.commit(&p)?;
                if in_heap.insert(p.clone()) {
                    heap.push((pc.time, p.clone()));
                }
                if next & FLAG_STALE == 0 {
                    non_stale_in_heap.insert(p);
                } else {
                    non_stale_in_heap.remove(&p);
                }
            }
        }

        let mut bases: Vec<String> = candidates
            .into_iter()
            .filter(|c| flags.get(c).copied().unwrap_or(0) & FLAG_STALE == 0)
            .collect();
        bases.sort();
        bases.dedup();
        if bases.len() > 1 {
            // Criss-cross + skewed timestamp safety: remove any candidate reachable from another candidate.
            let mut redundant = vec![false; bases.len()];
            for i in 0..bases.len() {
                if redundant[i] {
                    continue;
                }
                for j in 0..bases.len() {
                    if i == j || redundant[j] {
                        continue;
                    }
                    if self.is_ancestor(&bases[i], &bases[j], max, i64::MAX / 2)? {
                        redundant[i] = true;
                        break;
                    }
                }
            }
            let mut keep = Vec::with_capacity(bases.len());
            for (idx, b_oid) in bases.into_iter().enumerate() {
                if !redundant[idx] {
                    keep.push(b_oid);
                }
            }
            bases = keep;
        }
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

pub fn short(oid: &str) -> &str {
    &oid[..oid.char_indices().nth(12).map_or(oid.len(), |(i, _)| i)]
}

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
