
use fleetd_infra::child::{self, Bounded};
use std::cell::RefCell;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// The environment of a read that must answer about the objects the repository holds: no replace refs, no lazy fetch.
pub(crate) const PINNED_GIT: [(&str, &str); 2] = [("GIT_NO_REPLACE_OBJECTS", "1"), ("GIT_NO_LAZY_FETCH", "1")];

type EnvList = Arc<[(String, String)]>;

thread_local! {
    static EXTRA_ENV: RefCell<Vec<EnvList>> = const { RefCell::new(Vec::new()) };
    #[cfg(test)]
    static THREAD_LAND_GIT_EXECS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn current_env() -> Option<EnvList> {
    EXTRA_ENV.with(|stack| stack.borrow().last().cloned())
}

/// Run `f` with `env` applied to ordinary land calls and helpers on this thread (before per-call overrides).
pub fn with_env<T>(env: &Arc<[(String, String)]>, f: impl FnOnce() -> T) -> T {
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
    fleetd_infra::crypto::is_full_sha(s)
}

/// Unlike ordinary land calls, a shared checkout keeps GIT_NAMESPACE.
pub const SHARED_SCRUB: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

/// Only ordinary land calls inherit the thread's repository pins.
pub(super) enum Git<'a> {
    Land,
    DeadParts,
    SharedCheckout,
    FrontCheckout { index: Option<&'a Path>, network: bool },
    RepoGate(&'a str),
}

impl Git<'_> {
    fn command(&self, dir: &Path, args: &[impl AsRef<OsStr>]) -> Command {
        let mut cmd = match self {
            Self::RepoGate(exe) => Command::new(exe),
            _ => {
                let mut cmd = Command::new("git");
                cmd.args(child::QUIET_GIT);
                cmd
            }
        };
        if matches!(self, Self::FrontCheckout { .. }) {
            cmd.args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "protocol.ext.allow=never"]);
        }
        cmd.arg("-C").arg(dir).args(args);
        let unset: &[&str] = match self {
            Self::SharedCheckout | Self::FrontCheckout { .. } => &SHARED_SCRUB,
            Self::Land | Self::DeadParts | Self::RepoGate(_) => &SELECTION_ENV,
        };
        for name in unset {
            cmd.env_remove(name);
        }
        match self {
            Self::Land => {
                if let Some(extra) = current_env() {
                    for (k, v) in extra.iter() {
                        cmd.env(k, v);
                    }
                }
            }
            Self::DeadParts => {
                cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_SYSTEM", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1");
            }
            Self::RepoGate(_) => {
                cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_TERMINAL_PROMPT", "0");
            }
            Self::FrontCheckout { index, network } => {
                cmd.env("GIT_TERMINAL_PROMPT", "0")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env_remove("GIT_CONFIG")
                    .env_remove("GIT_CONFIG_COUNT")
                    .env_remove("GIT_CONFIG_PARAMETERS");
                if let Some(index) = index {
                    cmd.env("GIT_INDEX_FILE", index);
                }
                if !network {
                    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
                }
            }
            Self::SharedCheckout => {
                cmd.env("GIT_TERMINAL_PROMPT", "0");
            }
        }
        cmd
    }

    #[track_caller]
    pub(super) fn capped(
        &self,
        dir: &Path,
        args: &[impl AsRef<OsStr>],
        bound: Duration,
        cap: usize,
        env: &[(&str, &str)],
        input: Option<&[u8]>,
    ) -> std::io::Result<Bounded> {
        let mut cmd = self.command(dir, args);
        cmd.envs(env.iter().copied());
        child::capped(&mut cmd, input, bound, cap)
    }
}

/// The front's shared checkout needs the user's configured transport helper only for network operations.
#[track_caller]
pub fn front_checkout(dir: &Path, args: &[&str], bound: Duration, cap: usize, index: Option<&Path>) -> std::io::Result<Bounded> {
    let network = matches!(args.first().copied(), Some("ls-remote" | "fetch"));
    Git::FrontCheckout { index, network }.capped(dir, args, bound, cap, &[], None)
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
    s.trim_matches(fleetd_infra::shell::is_py_space)
}

/// One git call in `dir`, ended at `bound`: the transport and worktree calls that cross a boundary, never a read the
/// helpers answer. `env` adds variables for this call alone.
pub fn run(dir: &Path, args: &[&str], bound: Duration, env: &[(&str, &str)]) -> Ran {
    run_input(dir, args, bound, env, None)
}

/// Only exit 1 proves non-ancestry. Preserve the caller's diagnostics on every other failure.
fn ancestor_status<E>(code: i32, error: E) -> Result<bool, E> {
    match code {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(error),
    }
}

/// A caller with a different Git view supplies its own runner, never the ordinary cache.
pub fn ancestor_with<E>(anc: &str, tip: &str, run: impl FnOnce(&[&str]) -> (i32, E)) -> Result<bool, E> {
    let (code, error) = run(&["merge-base", "--is-ancestor", anc, tip]);
    ancestor_status(code, error)
}

/// Both shared checkout runners preserve GIT_NAMESPACE, which the ordinary cache does not key on.
pub fn shared_ancestor_with<E>(root: &Path, anc: &str, tip: &str, run: impl FnOnce(&[&str]) -> (i32, E)) -> Result<bool, E> {
    let probe = || ancestor_with(anc, tip, run);
    if std::env::var_os("GIT_NAMESPACE").is_some() {
        return probe();
    }
    fleetd_infra::revlist_cache::is_ancestor(root, anc, tip, probe)
}

pub(super) fn ancestor(dir: &Path, anc: &str, tip: &str, bound: Duration, env: &[(&str, &str)]) -> Result<bool, Ran> {
    ancestor_with(anc, tip, |args| {
        let ran = run(dir, args, bound, env);
        (ran.code, ran)
    })
}

/// `run` with `input` written to git's stdin (a commit message to `commit-tree -F -`), else stdin closed.
pub fn run_input(dir: &Path, args: &[&str], bound: Duration, env: &[(&str, &str)], input: Option<&[u8]>) -> Ran {
    let (code, out, err) = run_bytes(dir, args, bound, env, input);
    Ran { code, out: String::from_utf8_lossy(&out).into_owned(), err }
}

/// `run_input` with stdout as git wrote it, byte for byte (a blob a merge joins): (exit code, stdout, stderr).
pub fn run_bytes(dir: &Path, args: &[&str], bound: Duration, env: &[(&str, &str)], input: Option<&[u8]>) -> (i32, Vec<u8>, String) {
    let execute = || {
        #[cfg(test)]
        THREAD_LAND_GIT_EXECS.with(|c| c.set(c.get() + 1));
        let result = Git::Land.capped(dir, args, bound, usize::MAX, env, input);
        bounded_result(result, "git", bound)
    };
    if input.is_none() && env.is_empty() && current_env().is_none() {
        let how = fleetd_tasks::git::How {
            raw: true,
            read: true,
            unset: &SELECTION_ENV,
            ..Default::default()
        };
        if let Some(ran) = fleetd_tasks::gitfiles::answer(dir, args, how, 64 << 20)
            .or_else(|| fleetd_tasks::gitfiles::answer_config_get(dir, args, how, 64 << 20))
        {
            return (ran.code, ran.out.into_bytes(), ran.err);
        }
        if let ["merge-base", "--is-ancestor", anc, tip] = args {
            if is_oid(anc) && is_oid(tip) {
                return match fleetd_infra::revlist_cache::is_ancestor(dir, anc, tip, || {
                    let res = execute();
                    ancestor_status(res.0, res)
                }) {
                    Ok(true) => (0, Vec::new(), String::new()),
                    Ok(false) => (1, Vec::new(), String::new()),
                    Err(res) => res,
                };
            }
        }
    }
    execute()
}

pub fn bounded(mut cmd: Command, what: &str, bound: Duration, input: Option<&[u8]>) -> (i32, Vec<u8>, String) {
    bounded_result(child::bounded(&mut cmd, input, bound), what, bound)
}

fn bounded_result(result: std::io::Result<Bounded>, what: &str, bound: Duration) -> (i32, Vec<u8>, String) {
    match result {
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
        let mut cmd = Git::Land.command(dir, args);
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

/// One repository the land service reads, with its helper and bounded immutable commit-header cache.
pub struct Repo {
    dir: PathBuf,
    env: Arc<[(String, String)]>,
    cat: Mutex<Option<Helper>>,
    commits: Mutex<CommitCache>,
}

impl Repo {
    pub fn new(dir: &Path) -> Repo {
        Repo {
            dir: dir.to_owned(),
            env: current_env().unwrap_or_else(|| Arc::from([])),
            cat: Mutex::new(None),
            commits: Mutex::new(CommitCache::default()),
        }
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
    fn commit_and_message(&self, oid: &str) -> Result<(Commit, String), String> {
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

    /// Bind the limits once for a series of queries over this repository's warm commit headers.
    pub fn walk(&self, max: usize, skew: i64) -> Walk<'_> {
        Walk { repo: self, max, skew }
    }
}

/// The limits apply to each question, not cumulatively across a push.
pub struct Walk<'a> {
    pub(super) repo: &'a Repo,
    max: usize,
    skew: i64,
}

impl Walk<'_> {
    /// Whether `ancestor` is `commit` or reachable from it (git merge-base --is-ancestor), walked newest first over
    /// the parents the helper reads. A commit older than `ancestor` by more than `skew` seconds ends that line: git's own
    /// date cut, for a history with no commit-graph. Past `max` commits the walk is unfinished and says so.
    pub fn ancestor(&self, ancestor: &str, commit: &str) -> Result<bool, String> {
        let (max, skew) = (self.max, self.skew);
        if ancestor == commit {
            return Ok(true);
        }
        let floor = self.repo.commit(ancestor)?.time - skew;
        let mut seen = HashSet::new();
        let mut queue = BinaryHeap::new();
        let first = self.repo.commit(commit)?;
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
                    let p = self.repo.commit(&parent)?;
                    if p.time >= floor {
                        queue.push((p.time, parent, p.parents));
                    }
                }
            }
        }
        Ok(false)
    }

    /// Every merge base of two commits (git merge-base --all): the common ancestors no other common ancestor descends
    /// from. Uses Git's paint-down-to-common priority walk so near-tip forks stop at the merge base instead of
    /// streaming the entire repository history three times.
    pub fn merge_bases(&self, a: &str, b: &str) -> Result<Vec<String>, String> {
        let max = self.max;
        if a == b {
            let _ = self.repo.commit(a)?;
            return Ok(vec![a.to_owned()]);
        }
        const FLAG_A: u8 = 1;
        const FLAG_B: u8 = 2;
        const FLAG_STALE: u8 = 4;
        const FLAG_RESULT: u8 = 8;

        let ca = self.repo.commit(a)?;
        let cb = self.repo.commit(b)?;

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
            let c = self.repo.commit(&oid)?;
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
                let pc = self.repo.commit(&p)?;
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
            let full = self.repo.walk(max, i64::MAX / 2);
            let mut redundant = vec![false; bases.len()];
            for i in 0..bases.len() {
                if redundant[i] {
                    continue;
                }
                for j in 0..bases.len() {
                    if i == j || redundant[j] {
                        continue;
                    }
                    if full.ancestor(&bases[i], &bases[j])? {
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

    /// danger: stuck: live fleetd-front spawns 28-55 git/min in fleetd-gates/src/land/git.rs:152; read-only
    /// rev-parse, symbolic-ref, remote, check-ref-format, config, and repeat merge-base must not spawn git.
    #[test]
    fn land_git_run_answers_metadata_and_repeat_ancestry_without_spawning_git() {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let top = std::env::temp_dir().join(format!("g5-landgit-nospawn-{}-{nanos}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(&top).unwrap();
        let top = std::fs::canonicalize(&top).unwrap();
        let repo = top.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let sh = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        sh(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "1\n").unwrap();
        sh(&["add", "a.txt"]);
        sh(&["commit", "-q", "-m", "c1"]);
        let sha1 = sh(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("a.txt"), "2\n").unwrap();
        sh(&["commit", "-q", "-am", "c2"]);
        let sha2 = sh(&["rev-parse", "HEAD"]);
        sh(&["remote", "add", "origin", "https://example.invalid/r.git"]);
        sh(&["config", "--local", "fab.trunkRef", "refs/heads/main"]);

        let bound = Duration::from_secs(10);
        let before = THREAD_LAND_GIT_EXECS.with(std::cell::Cell::get);
        assert_eq!(run(&repo, &["rev-parse", "--verify", "-q", "refs/heads/main"], bound, &[]).out.trim(), sha2);
        assert_eq!(run(&repo, &["rev-parse", "--verify", "refs/heads/main"], bound, &[]).out.trim(), sha2);
        assert_eq!(run(&repo, &["rev-parse", "--absolute-git-dir"], bound, &[]).out.trim(), repo.join(".git").to_str().unwrap());
        assert_eq!(
            run(&repo, &["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-common-dir"], bound, &[]).out.trim(),
            format!("{}\n{}", repo.display(), repo.join(".git").display())
        );
        assert_eq!(run(&repo, &["rev-parse", "--is-shallow-repository"], bound, &[]).out.trim(), "false");
        assert_eq!(run(&repo, &["symbolic-ref", "--quiet", "--short", "HEAD"], bound, &[]).out.trim(), "main");
        assert!(run(&repo, &["check-ref-format", "refs/remotes/origin/main"], bound, &[]).ok());
        assert_eq!(run(&repo, &["remote"], bound, &[]).out.trim(), "origin");
        assert_eq!(run(&repo, &["config", "--local", "--get-all", "fab.trunkRef"], bound, &[]).out.trim(), "refs/heads/main");
        assert_eq!(THREAD_LAND_GIT_EXECS.with(std::cell::Cell::get) - before, 0, "metadata queries must spawn 0 git processes");

        assert!(run(&repo, &["merge-base", "--is-ancestor", &sha1, &sha2], bound, &[]).ok());
        let after_first_anc = THREAD_LAND_GIT_EXECS.with(std::cell::Cell::get);
        assert!(run(&repo, &["merge-base", "--is-ancestor", &sha1, &sha2], bound, &[]).ok());
        assert_eq!(THREAD_LAND_GIT_EXECS.with(std::cell::Cell::get), after_first_anc, "repeat merge-base --is-ancestor on OIDs must hit cache");

        let _ = std::fs::remove_dir_all(&top);
    }
}
