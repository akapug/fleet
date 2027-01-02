//! Whose red is it: one line beside a failed test, saying what the records already hold about that test on main.
//!
//! Seats rerun a red on main, or alone, to learn whether their change made it. The landing engine has often written the answer
//! down. This reads its log (fleetd-land log.rs: what single tests answered on commits of main), the commits of main the judged
//! tree lacks, and fab's own record of a job, for the commit it ran on (most reds are read from the log of a seat's own job). It
//! builds no record of its own.
//!
//! Each sentence is a fact with its commit or its age. A red is never called somebody else's: of a test main holds and no
//! record judged, the line says that it is not known. A project whose main nobody judges gets no line.
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use fleetd_infra::shell;
use fleetd_infra::time::{ago_words, instant_now};
use serde_json::{Map, Value};

use super::{heard, red};
use crate::facts::git::{is_full_oid, run_git_bounded_ex, GitRun};

/// The trunk the landing pushes, as a checkout last fetched it (facts/owed_by.rs MAIN_REF).
const MAIN: &str = "refs/remotes/origin/main";
// All git reads of one line together. The hook has 8 s (fleetd.hook_policy_seconds); what is not read by then is not said.
const BUDGET: Duration = Duration::from_millis(2500);
// A flake older than this says little about today's red.
const FLAKE_WINDOW_S: f64 = 7.0 * 86_400.0;
// Tests looked up in one line; the rest are only counted. Three are named.
const MAX_TESTS: usize = 12;
const NAMED: usize = 3;
// Of BUDGET, what `fab job get` may take. Later than that the tree stays unknown: a slow fab costs a sentence.
const JOB_BUDGET: Duration = Duration::from_secs(1);
const JOB_RECORD_CAP: usize = 4 << 20;
const ORDERED: &str = "12000";
const MAX_SHELL_DEPTH: usize = 4;
// Main's red job log may be a 15 MiB batched land run; read whole under 512 KiB, else stream only the matching test window.
const SMALL_MAIN_LOG_BYTES: u64 = 512 * 1024;
const MAIN_LOG_SCAN_CAP: u64 = 64 << 20;
const MAIN_LOG_EXCERPT_CAP: usize = 128 * 1024;
const MAIN_LOG_BUDGET: Duration = Duration::from_millis(250);
const MAIN_LOG_BEFORE_LINES: usize = 24;
const MAIN_LOG_AFTER_LINES: usize = 80;
// Bounded cache for `sources()` results on immutable full commit/tree OIDs.
const MAX_SOURCE_ENTRIES: usize = 1024;
const MAX_SOURCE_BYTES: usize = 512 * 1024;

#[derive(Clone, PartialEq, Eq, Hash)]
struct SourceKey {
    repo: PathBuf,
    tree: String,
    test: String,
}

struct SourceEntry {
    file: Option<String>,
    used: u64,
}

#[derive(Default)]
struct SourcesCache {
    entries: HashMap<SourceKey, SourceEntry>,
    clock: u64,
    bytes: usize,
}

fn source_entry_bytes(key: &SourceKey, file: &Option<String>) -> usize {
    key.repo.as_os_str().len()
        + key.tree.len()
        + key.test.len()
        + file.as_deref().map_or(0, str::len)
        + std::mem::size_of::<SourceKey>()
        + std::mem::size_of::<SourceEntry>()
}

impl SourcesCache {
    fn get(&mut self, key: &SourceKey) -> Option<Option<String>> {
        let entry = self.entries.get_mut(key)?;
        self.clock = self.clock.wrapping_add(1);
        entry.used = self.clock;
        Some(entry.file.clone())
    }

    fn insert(&mut self, key: SourceKey, file: Option<String>) {
        let added = source_entry_bytes(&key, &file);
        self.clock = self.clock.wrapping_add(1);
        let used = self.clock;
        if let Some(prev) = self.entries.insert(key.clone(), SourceEntry { file, used }) {
            self.bytes = self.bytes.saturating_sub(source_entry_bytes(&key, &prev.file));
        }
        self.bytes = self.bytes.saturating_add(added);
        while self.entries.len() > MAX_SOURCE_ENTRIES || self.bytes > MAX_SOURCE_BYTES {
            let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.used).map(|(k, _)| k.clone()) else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(source_entry_bytes(&oldest, &removed.file));
            }
        }
    }
}

static SOURCES_CACHE: LazyLock<Mutex<SourcesCache>> = LazyLock::new(|| Mutex::new(SourcesCache::default()));

/// What the records say, and whether they say that main holds the cure of the one test the note tells of.
pub(super) struct Whose {
    pub(super) line: String,
    pub(super) cured: bool,
}

/// The job of a log a command only read, told to be the caller's.
pub(super) struct Own {
    /// The caller's seat submitted it.
    pub(super) seat: bool,
    pub(super) tip: Option<String>,
}

/// Whose a job is that a command only read: fab's record of it serves the caller's seat, or ran a commit that the checkout the
/// command stands in holds. None for another's, and when it cannot be told.
pub(super) fn owner(config: &crate::chains::ChainConfig, caller: &BTreeMap<String, String>, payload: &Map<String, Value>, job: &str, until: Instant) -> Option<Own> {
    let command = payload.get("tool_input")?.get("command")?.as_str()?;
    let wrapped = crate::hubcost::trap_payload(&config.state_root, command);
    let cwd = payload.get("cwd").and_then(Value::as_str);
    let read = shell::read(wrapped.as_deref().unwrap_or(command), cwd, caller, MAX_SHELL_DEPTH);
    let at = read.commands.iter().rev().find_map(|c| c.cwd.as_deref()).or(cwd).unwrap_or("/");
    let record = job_record(config, Path::new(at), job, until)?;
    let tip = tip_of(&record);
    let seat = record["serves"]["seat"].as_str().is_some_and(|s| {
        caller.get("FLEET_CHAT_NAME").is_some_and(|c| fleetd_seats::record::same_seat_name(&config.global_dir, &config.state_root, c, s))
    });
    let here = || tip.as_ref().is_some_and(|t| Git { at: at.to_owned(), until }.commit(t).as_ref() == Some(t));
    (seat || here()).then_some(Own { seat, tip })
}

/// Starts the whole read of the landing engine's logs, each on its own thread, so that the first red after a start of the front finds them held.
pub(crate) fn warm(config: &crate::chains::ChainConfig) {
    for log in Records::place(config).into_iter().flat_map(|records| records.engine) {
        heard::start_read(&log);
    }
}

/// The line for `tests`, or None when no record speaks of any of them. `told` is the test whose failure the note shows. `job` is the fab job that failed them; None with
/// `no_job` unset when the call names several and none is known to be the one.
#[allow(clippy::too_many_arguments)]
pub(super) fn line(
    config: &crate::chains::ChainConfig,
    caller: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    tests: &[String],
    told: &str,
    local_failures: &HashMap<String, String>,
    no_job: bool,
    job: Option<&str>,
    tip: Option<&str>,
) -> Option<Whose> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
    let records = Records::place(config)?;
    let known: Vec<&str> = tests.iter().map(String::as_str).filter(|t| is_test_name(t)).take(MAX_TESTS).collect();
    if known.is_empty() {
        return None;
    }
    let git = Git { at: String::new(), until: instant_now() + BUDGET };
    let tree = Tree::of_call(config, caller, payload, &records, git, no_job, job, tip)?;
    let me = crate::facts::seat::chat_name(caller, &config.global_dir, &config.state_root);
    let facts = read(config, &records, &tree, &known, local_failures, me.as_deref(), now);
    let cured = facts.iter().any(|(fact, names)| matches!(fact, Fact::CuredOnMain(_)) && names.iter().any(|n| n == leaf(told)));
    let mut line = render(&facts, tests.len())?;
    // Which tree all of this was judged on, where it is not the one the caller stands in.
    if let (true, [ran]) = (tree.of_job, &tree.holds[..]) {
        line.push_str(&format!(" [job ran on {}]", short(ran)));
    }
    Some(Whose { line, cured })
}

fn is_test_name(name: &str) -> bool {
    let word = |s: &str, more: &[u8]| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || more.contains(&b));
    word(name, b":") || go_package(name).is_some_and(|package| word(package, b"/.-") && word(leaf(name), b""))
}

/// The package of a Go test, which its runner prints as `github.com/owner/project/dir::TestName/subtest` (red.rs).
fn go_package(test: &str) -> Option<&str> {
    test.split_once("::").filter(|(package, name)| package.contains('/') && name.starts_with("Test")).map(|(package, _)| package)
}

/// Whether a landing-engine `part` (a crate name, top-level folder like `go`/`checks`/`go/replay`, or `kept-client` for `go/client`) owns `file`.
fn part_matches_file(part: &str, file: &str, is_go: bool) -> bool {
    let has = |p: &str| file.starts_with(&format!("{p}/")) || file.contains(&format!("/{p}/"));
    has(part) || (is_go && part == "kept-client" && (has("go/client") || has("go/kept-client")))
}

/// Whether two parts of the project overlap: one is the other, or one is a folder of the other.
fn overlaps(part: &str, other: &str) -> bool {
    part == other || part.starts_with(&format!("{other}/")) || other.starts_with(&format!("{part}/"))
}

/// The function: a Rust test's last segment, a Go test's name without its subtest.
fn leaf(test: &str) -> &str {
    match go_package(test) {
        Some(package) => test[package.len() + 2..].split('/').next().unwrap_or(test),
        None => test.rsplit("::").next().unwrap_or(test),
    }
}

/// A name a commit message can only mean as this test has this many words or more. `works` or `parse_line` is prose.
const DISTINCT_WORDS: usize = 3;

fn is_distinct(leaf: &str) -> bool {
    let go = leaf.strip_prefix("Test").map_or(0, |name| name.bytes().filter(u8::is_ascii_uppercase).count());
    go >= DISTINCT_WORDS || leaf.split('_').filter(|w| !w.is_empty()).count() >= DISTINCT_WORDS
}

fn has_word(text: &str, word: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '_';
    text.match_indices(word)
        .any(|(i, _)| !text[..i].ends_with(part) && !text[i + word.len()..].starts_with(part))
}

// ---- the records -----------------------------------------------------------------------------------------------------

struct Records {
    /// The checkout whose main the landing engine pushes (`release.follow.repo`).
    repo: PathBuf,
    /// The engine's logs of this project.
    engine: Vec<PathBuf>,
    /// Where fabd keeps attempt logs on this host (`<fabd_node.root>/state/results`).
    results: PathBuf,
}

/// What the landing engine heard of one test on one commit of main, and when. None: red and green there.
struct Heard {
    sha: String,
    at: f64,
    green: Option<bool>,
    job: Option<String>,
}

impl Records {
    fn place(config: &crate::chains::ChainConfig) -> Option<Self> {
        let path = |key: &str| {
            let set = config.settings.get(key).or_else(|| crate::facts::catalog_default(key))?.as_str()?.to_owned();
            match set.strip_prefix("~/") {
                Some(rest) => Some(Path::new(&environ(config, "HOME").filter(|h| !h.is_empty())?).join(rest)),
                None => (!set.is_empty()).then(|| PathBuf::from(set)),
            }
        };
        let repo = path("release.follow.repo")?;
        let home = config.global_dir.parent()?;
        let projects = config.settings.get(fleetd_land::project::PROJECTS).or_else(|| crate::facts::catalog_default(fleetd_land::project::PROJECTS));
        let projects: Vec<String> = projects.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
        let engine = fleetd_land::desk::logs_at(home, &projects, &repo);
        let results = crate::settle::expand_dir(&config.global_dir, &config.settings, config.environ.get("HOME").map(String::as_str), "fabd_node.root", None).join("state/results");
        (!engine.is_empty()).then_some(Self { repo, engine, results })
    }

    /// `file` (the test's source, when found) tells two crates' tests of one name apart.
    fn heard(&self, test: &str, file: Option<&String>) -> Vec<Heard> {
        let mut heard: Vec<Heard> = Vec::new();
        let go_pkg = go_package(test);
        let bare = go_pkg.map(|package| &test[package.len() + 2..]);
        for log in &self.engine {
            heard::with(log, |index| {
                for key in std::iter::once(test).chain(bare) {
                    for (_, sha, at, green, job) in index
                        .of_with_job(key)
                        .filter(|(part, ..)| file.is_none_or(|f| part_matches_file(part, f, go_pkg.is_some())))
                    {
                        match heard.iter_mut().find(|h| h.sha == sha) {
                            Some(h) => {
                                (h.at, h.green) = (at, h.green.filter(|g| Some(*g) == green));
                                if let Some(j) = job {
                                    h.job = Some(j.to_owned());
                                }
                            }
                            None => heard.push(Heard { sha: sha.to_owned(), at, green, job: job.map(str::to_owned) }),
                        }
                    }
                }
            });
        }
        heard
    }

    /// Main's recorded first failure words for `test` from `job`'s attempt log on this host, if kept and readable.
    fn main_failure_line(&self, job: &str, test: &str, until: Instant) -> Option<String> {
        let by = until.min(instant_now() + MAIN_LOG_BUDGET);
        if instant_now() >= by {
            return None;
        }
        let dir = self.results.join(job);
        // fail-open-allow: advice; an absent or unreadable main job log falls back to "its words are not known: look"
        let (_, path) = fleetd_infra::joblog::newest_attempt(&dir)?;
        let mut log = fleetd_infra::joblog::open(&path).ok()??; // fail-open-allow: advice; unreadable main log falls back to unknown words
        let len = log.len();
        fn strip_prefix(l: &str) -> &str {
            l.strip_prefix("| ").unwrap_or(l)
        }
        let excerpt = if len <= SMALL_MAIN_LOG_BYTES {
            let mut raw = Vec::new();
            log.read_to_end(&mut raw).ok()?; // fail-open-allow: advice; unreadable main log falls back to unknown words
            let clean = red::plain(&String::from_utf8_lossy(&raw));
            clean.lines().map(strip_prefix).collect::<Vec<_>>().join("\n")
        } else {
            let mut reader = BufReader::with_capacity(64 * 1024, log);
            let needle = leaf(test);
            let mut before: VecDeque<String> = VecDeque::with_capacity(MAIN_LOG_BEFORE_LINES);
            let mut out = String::new();
            let mut capture_left = 0usize;
            let mut scanned = 0u64;
            let mut lines_seen = 0usize;
            let mut buf = Vec::new();
            loop {
                lines_seen += 1;
                if lines_seen.is_multiple_of(4096) && instant_now() >= by {
                    break;
                }
                buf.clear();
                let n = reader.read_until(b'\n', &mut buf).ok()?;
                if n == 0 {
                    break;
                }
                scanned = scanned.saturating_add(n as u64);
                if scanned > MAIN_LOG_SCAN_CAP {
                    break;
                }
                let raw_line = String::from_utf8_lossy(&buf);
                let trimmed = raw_line.trim_end_matches(['\r', '\n']);
                if trimmed.starts_with("{\"test\":") {
                    continue;
                }
                let clean = red::plain(trimmed);
                let line = strip_prefix(&clean);
                if line.contains(needle) {
                    for prev in before.drain(..) {
                        out.push_str(&prev);
                        out.push('\n');
                    }
                    out.push_str(line);
                    out.push('\n');
                    capture_left = MAIN_LOG_AFTER_LINES;
                } else if capture_left > 0 {
                    out.push_str(line);
                    out.push('\n');
                    capture_left -= 1;
                } else {
                    if before.len() == MAIN_LOG_BEFORE_LINES {
                        before.pop_front();
                    }
                    before.push_back(line.to_owned());
                }
                if out.len() >= MAIN_LOG_EXCERPT_CAP {
                    break;
                }
            }
            out
        };
        red::read(&excerpt).failure_line(test)
    }

    /// The commits of main the engine asked in `job`.
    fn asked_in(&self, job: &str) -> Vec<String> {
        let mut at: Vec<String> = Vec::new();
        for log in &self.engine {
            heard::with(log, |index| at.extend(index.asked_in(job).map(str::to_owned)));
        }
        at.sort_unstable();
        at.dedup();
        at
    }

    /// Whom the engine named guilty of a red of `test`; `file` as in `heard`.
    fn named(&self, test: &str, file: Option<&String>) -> Vec<heard::Named> {
        let package = go_package(test);
        let bare = package.map(|p| &test[p.len() + 2..]);
        let ours = |part: &str| file.is_none_or(|f| part_matches_file(part, f, package.is_some()));
        let mut named = Vec::new();
        for log in &self.engine {
            heard::with(log, |index| {
                let of = std::iter::once(test).chain(bare).flat_map(|key| index.named(key));
                named.extend(of.filter(|(part, _)| ours(part)).map(|(_, n)| n.clone()));
            });
        }
        named
    }

    /// What landed: the commit, the author, the task, and the parts of the project its own files stand in.
    fn lands(&self) -> Vec<(String, String, u32, Vec<String>)> {
        let mut lands = Vec::new();
        for log in &self.engine {
            heard::with(log, |index| lands.extend(index.lands().map(|(sha, who, task, parts)| (sha.to_owned(), who.to_owned(), task, parts.iter().map(|p| p.to_string()).collect()))));
        }
        lands
    }
}

// ---- the tree the red was seen on ------------------------------------------------------------------------------------

struct Git {
    at: String,
    until: Instant,
}

impl Git {
    fn run(&self, args: &[&str]) -> Option<String> {
        let left = self.until.saturating_duration_since(instant_now());
        match (left > Duration::ZERO).then(|| run_git_bounded_ex(&self.at, args, left.as_secs_f64()))? {
            GitRun::Exited(0, out) => Some(out),
            _ => None,
        }
    }

    /// The commits `rev` holds, each with its place: a commit always stands before the ones it holds. Main's own tips are ordered
    /// by this whoever merged whom: a plain push can make the lane a merge's first parent, and `--first-parent` then walks the lane.
    fn order(&self, rev: &str) -> HashMap<String, usize> {
        let out = self.run(&["rev-list", "--topo-order", "-n", ORDERED, rev]).unwrap_or_default();
        out.lines().enumerate().map(|(i, l)| (l.to_owned(), i)).collect()
    }

    /// Which of `names` no Rust or Go source of `rev` holds as a word. Only git's own whole answer counts: None when it is cut short.
    fn lacks<'a>(&self, rev: &str, names: &[&'a str]) -> Option<Vec<&'a str>> {
        let left = self.until.saturating_duration_since(instant_now());
        if names.is_empty() || left == Duration::ZERO {
            return None;
        }
        let mut args = vec!["grep", "-h", "-o", "-w", "-F"];
        args.extend(names.iter().flat_map(|n| ["-e", n]));
        args.extend([rev, "--", "*.rs", "*_test.go", ":(exclude,glob)**/vendor/**"]);
        match run_git_bounded_ex(&self.at, &args, left.as_secs_f64()) {
            GitRun::Exited(1, _) => Some(names.to_vec()),
            GitRun::Exited(0, out) => Some(names.iter().filter(|n| !out.lines().any(|l| l == **n)).copied().collect()),
            _ => None,
        }
    }

    fn commit(&self, rev: &str) -> Option<String> {
        let rev = format!("{rev}^{{commit}}");
        Some(self.run(&["rev-parse", "--verify", "--quiet", "--end-of-options", &rev])?.trim().to_owned())
    }
}

struct Tree {
    git: Git,
    /// The commits the judged tree holds; empty when only its test names are known (a log of a job no record places).
    holds: Vec<String>,
    /// Where it left main.
    base: Option<String>,
    /// The commits are a job's own, not a checkout's.
    of_job: bool,
}

impl Tree {
    /// The tree the call tested. Where a job is named, it is that job's own: the commits the engine asked in it, else the one fab
    /// recorded, and never the caller's checkout. Else `fab test`'s own --repo and --ref, else the checkout the command ran in. `caller` is the seat's environment: a `~` it wrote is its own HOME. None for
    /// another project than the one at `release.follow.repo`.
    #[allow(clippy::too_many_arguments)]
    fn of_call(config: &crate::chains::ChainConfig, caller: &BTreeMap<String, String>, payload: &Map<String, Value>, records: &Records, mut git: Git, no_job: bool, job: Option<&str>, tip: Option<&str>) -> Option<Self> {
        let command = payload.get("tool_input")?.get("command")?.as_str()?;
        let wrapped = crate::hubcost::trap_payload(&config.state_root, command);
        let command = wrapped.as_deref().unwrap_or(command);
        let cwd = payload.get("cwd").and_then(Value::as_str);
        let read = shell::read(command, cwd, caller, MAX_SHELL_DEPTH);
        let tests = |c: &&shell::Command| c.program() == "fab" && c.args().first().is_some_and(|w| w.text == "test");
        let last_cwd = || read.commands.iter().rev().find_map(|c| c.cwd.as_deref()).or(cwd);
        let (at, rev) = match read.commands.iter().find(tests) {
            Some(call) => {
                let options = call.args().split(|w| w.text == "--").next()?;
                let repo = option(options, "--repo")?;
                let cwd = call.cwd.as_deref().or(cwd).unwrap_or("/");
                (Path::new(cwd).join(repo.unwrap_or(".")), option(options, "--ref")?.unwrap_or("HEAD"))
            }
            None if no_job => (PathBuf::from(last_cwd()?), "HEAD"),
            None => return Self::of_job(config, records, job, tip, last_cwd().map(Path::new), git),
        };
        git.at = at.to_str()?.to_owned();
        let top = PathBuf::from(git.run(&["rev-parse", "--show-toplevel"])?.trim());
        if !same_project(&top, &records.repo) {
            return None;
        }
        if !no_job {
            return Self::of_job(config, records, job, tip, Some(&top), git);
        }
        git.at = top.to_str()?.to_owned();
        let head = git.commit(rev)?;
        let base = git.run(&["merge-base", &head, MAIN]).map(|b| b.trim().to_owned());
        Some(Self { git, holds: vec![head], base, of_job: false })
    }

    #[allow(clippy::too_many_arguments)]
    fn of_job(config: &crate::chains::ChainConfig, records: &Records, job: Option<&str>, tip: Option<&str>, fallback: Option<&Path>, mut git: Git) -> Option<Self> {
        git.at = records.repo.to_str()?.to_owned();
        let Some(job) = job else { return Some(Self { git, holds: Vec::new(), base: None, of_job: true }) };
        let mut holds = records.asked_in(job);
        if holds.is_empty() {
            holds.extend(tip.map(str::to_owned).or_else(|| tip_of(&job_record(config, &records.repo, job, git.until)?)));
        }
        // A tip `records.repo` lacks may still live in the caller's own clone of the same project (e.g. an unpushed
        // lane commit or dirty fab snapshot); otherwise leave the tree unknown so nothing is said of what it lacks.
        if holds.iter().any(|h| git.commit(h).as_ref() != Some(h)) {
            let in_fallback = fallback.and_then(|dir| {
                git.at = dir.to_str()?.to_owned();
                let top = PathBuf::from(git.run(&["rev-parse", "--show-toplevel"])?.trim());
                if !same_project(&top, &records.repo) {
                    return None;
                }
                git.at = top.to_str()?.to_owned();
                holds.iter().all(|h| git.commit(h).as_ref() == Some(h)).then_some(())
            });
            if in_fallback.is_none() {
                git.at = records.repo.to_str()?.to_owned();
                holds.clear();
            }
        }
        let mut args = vec!["merge-base", MAIN];
        args.extend(holds.iter().map(String::as_str));
        let base = if holds.is_empty() { None } else { git.run(&args).map(|b| b.trim().to_owned()) };
        Some(Self { git, holds, base, of_job: true })
    }
}

/// The value of `--name VALUE` or `--name=VALUE`: Some(None) when it is not given, None when the shell would still expand it.
fn option<'a>(words: &'a [shell::Word], name: &str) -> Option<Option<&'a str>> {
    let Some(at) = words.iter().position(|w| w.text == name || w.text.strip_prefix(name).is_some_and(|r| r.starts_with('='))) else {
        return Some(None);
    };
    let (word, value) = match words[at].text.split_once('=') {
        Some((_, value)) => (&words[at], value),
        None => (words.get(at + 1)?, words.get(at + 1)?.text.as_str()),
    };
    (!word.dynamic && !value.is_empty()).then_some(Some(value))
}

/// The front composes the hooks without an environment, so what a test does not set is the process's own.
fn environ(config: &crate::chains::ChainConfig, key: &str) -> Option<String> {
    config.environ.get(key).cloned().or_else(|| fleetd_infra::fabhome::process_env(key))
}

/// The part of the project a file stands in, as `Touched::parts` names it: for a Rust source, the folder of its crate
/// (`rust/crates/tasks` for a file under `rust/crates/tasks/`), else the file's own folder. None: no parent, and the
/// reader keeps its present words.
fn part_of(file: &str) -> Option<String> {
    let parent = Path::new(file).parent()?;
    if file.ends_with(".rs") {
        let comps: Vec<_> = parent.components().collect();
        if let Some(at) = comps.iter().position(|c| c.as_os_str() == "crates") {
            if comps.get(at + 1).is_some() {
                let mut crate_path = PathBuf::new();
                for c in &comps[..at + 2] {
                    crate_path.push(c.as_os_str());
                }
                return Some(crate_path.display().to_string());
            }
        }
    }
    Some(parent.display().to_string())
}

/// fab's record of `job`, asked from `dir`. A fab that is slow, away or refuses is no answer. It answers for a job of any
/// project.
fn job_record(config: &crate::chains::ChainConfig, dir: &Path, job: &str, until: Instant) -> Option<Value> {
    let left = until.saturating_duration_since(instant_now()).min(JOB_BUDGET);
    let mut fab = Command::new("fab");
    // A directory the command names may not be on this host.
    fab.args(["job", "get", job]).current_dir(if dir.is_dir() { dir } else { Path::new("/") }).envs(["PATH", "HOME"].into_iter().filter_map(|k| Some((k, environ(config, k)?))));
    // fail-open-allow: advice; without fab's answer the job is unknown and nothing is said of it
    let got = fleetd_infra::child::capped(&mut fab, None, left, JOB_RECORD_CAP).ok().filter(|g| g.ok())?;
    serde_json::from_slice(&got.out).ok()
}

/// The commit the record names.
fn tip_of(record: &Value) -> Option<String> {
    let tip = record.get("tip")?.as_str()?;
    (tip.len() == 40 && tip.bytes().all(|b| b.is_ascii_hexdigit())).then(|| tip.to_owned())
}

/// Whether a checkout is of the project at `repo`: the same origin, or a clone of a checkout of it.
fn same_project(top: &Path, repo: &Path) -> bool {
    use fleetd_infra::routeread::project_identity;
    let (mine, want) = (project_identity(top), project_identity(repo));
    mine == want || (mine.starts_with('/') && project_identity(Path::new(&mine)) == want)
}

// ---- what they say ---------------------------------------------------------------------------------------------------

/// One commit that names a test, changes it, or changes its file.
struct Commit {
    sha: String,
    message: String,
    files: Vec<String>,
}

impl Commit {
    fn subject(&self) -> String {
        self.message.lines().next().unwrap_or("").chars().take(72).collect()
    }

    fn names(&self, test: &str) -> bool {
        is_distinct(leaf(test)) && has_word(&self.message, leaf(test))
    }
}

/// In the order they answer: the first that holds for a test is its sentence.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Fact {
    RedOnMain(String),
    /// Main was red on a commit this tree holds, and green on a later one it lacks. A commit that only names the test is no proof.
    CuredOnMain(String),
    NamedOnMain(String),
    Flaky(String),
    New(String),
    Changed(String),
    GreenOnMain(String),
    NotKnown(String),
}

fn read(config: &crate::chains::ChainConfig, records: &Records, tree: &Tree, tests: &[&str], local_failures: &HashMap<String, String>, me: Option<&str>, now: f64) -> BTreeMap<Fact, Vec<String>> {
    let git = &tree.git;
    let base = tree.base.as_deref();
    // A smaller place is a newer commit. What the tree has of main is what its base holds.
    let mainline = base.map(|_| git.order(MAIN)).unwrap_or_default();
    let held = base.map(|b| git.order(b)).unwrap_or_default();
    // Counted along the first parents: main's own steps, as long as nobody pushed a merge made on a lane.
    let steps = |sha: &str| git.run(&["rev-list", "--count", "--first-parent", &format!("{sha}..{}", base?)]).map(|n| n.trim().to_owned());
    let where_ = |sha: &str| if base == Some(sha) { Some(String::new()) } else { steps(sha).map(|n| format!("{n} before it")) };
    // One engine job answers for many tests of one commit: git counts its place once.
    let mut places: BTreeMap<String, Option<String>> = BTreeMap::new();
    let sources = sources(git, tests, tree.holds.first().map(String::as_str));
    // Of one commit's tree only: of several, which of them brought the test is not known.
    let found: Vec<&str> = sources.keys().filter(|_| tree.holds.len() == 1).map(|t| leaf(t)).collect();
    let lacks = base.and_then(|b| git.lacks(b, &found));
    let files: Vec<&str> = sources.values().map(String::as_str).collect();
    let lacked = tree.holds.first().map_or_else(Vec::new, |_| commits(git, MAIN, &tree.holds, tests, &files));

    let seats = fleetd_seats::record::SameSeats::new(&config.global_dir, &config.state_root);
    let mut facts: BTreeMap<Fact, Vec<String>> = BTreeMap::new();
    for test in tests {
        let file = sources.get(*test);
        let ago = |at: f64| format!("{} ago", ago_words((now - at).max(0.0) as i64));
        let heard = records.heard(test, file);
        let said = |green: bool| heard.iter().filter(move |h| h.green == Some(green)).map(|h| (h.sha.clone(), h.at));
        let red_on_main = || {
            // Only a red the tree holds, and only while no later run of main was green.
            let (red_at, sha, when, main_job) = heard
                .iter()
                .filter(|h| h.green == Some(false) && held.contains_key(&h.sha))
                .filter_map(|h| Some((*mainline.get(&h.sha)?, h.sha.clone(), h.at, h.job.clone())))
                .max_by(|a, b| a.2.total_cmp(&b.2))?;
            let local = local_failures
                .get(*test)
                .map(|l| fleetd_land::blank_failure_line(l))
                .filter(|l| !l.is_empty());
            let main = main_job
                .as_deref()
                .and_then(|j| records.main_failure_line(j, test, git.until))
                .map(|l| fleetd_land::blank_failure_line(&l))
                .filter(|l| !l.is_empty());
            let Some((green, _)) = said(true).find(|(sha, _)| mainline.get(sha).is_some_and(|p| *p <= red_at)) else {
                // Who landed since its last green: heads.rs Reds::open's suspects, from the last green up to the first red.
                let green = said(true).filter_map(|(s, _)| mainline.get(&s).copied()).filter(|p| *p > red_at).min();
                let since: Vec<(usize, String, String, u32)> = green.map_or_else(Vec::new, |green| {
                    let reds = heard.iter().filter(|h| h.green == Some(false)).filter_map(|h| mainline.get(&h.sha).copied());
                    let first_red = reds.filter(|p| *p < green).max().unwrap_or(red_at);
                    let lands = records.lands().into_iter();
                    lands.filter_map(|(s, who, task, _)| Some((*mainline.get(&s)?, s, who, task))).filter(|l| l.0 >= first_red && l.0 < green).collect()
                });
                let mine = since.iter().filter(|(_, _, who, _)| {
                    me.is_some_and(|me| {
                        fleetd_land::desk::seat_of(who)
                            .split('@')
                            .next()
                            .is_some_and(|w| seats.same(w, me))
                    })
                }).min_by_key(|l| l.0);
                if let Some((_, landed, _, task)) = mine {
                    let task = if *task == 0 { String::new() } else { format!(" (task/{task})") };
                    // A name counts for this red alone: found on a commit the tree holds, or taken out by one it lacks.
                    let this = |n: &heard::Named| match (n.out, held.contains_key(n.at.as_str())) {
                        (false, true) => green.zip(mainline.get(n.at.as_str())).is_some_and(|(green, at)| *at < green),
                        (out, holds) => out && !holds,
                    };
                    let named = records.named(test, file).into_iter().find(this).map_or_else(String::new, |n| format!(", engine names {}", n.change.0));
                    // One suspect of several is no verdict: 5 of 6 such lines named the reader for another's red.
                    let whose = match since.len() {
                        1 => format!(" since YOUR landing {}{task}", short(landed)),
                        n => format!(", {n} landings suspect, one YOURS: {}{task}", short(landed)),
                    };
                    return Some(Fact::RedOnMain(format!("red on main{whose}{named}: fleet q main TEST")));
                }
                let line = match (local, main) {
                    (Some(local), Some(main)) if local == main => {
                        // "not yours" only where it is known who landed, and the caller is not among them.
                        let whose = if me.is_some() && !since.is_empty() { ": not yours" } else { "" };
                        format!("red on main too{whose} (at {}, {})", short(&sha), ago(when))
                    }
                    (Some(_), Some(_)) => "red on main too, but it says something else there: look".to_owned(),
                    _ => "red on main too, its words are not known: look".to_owned(),
                };
                return Some(Fact::RedOnMain(line));
            };
            (!held.contains_key(&green)).then(|| {
                let cured = |words: &str| format!("red on main too where you left it{words}: at {} ({}), and green since at {}, which you lack", short(&sha), ago(when), short(&green));
                // A later green is told as cured only where what landed between red and green touches the test's own part.
                // One of them does not: its red was chance (a load, a timing), and a merge will not help. git cannot answer
                // (no part named, or no landing of the range): the present words stay.
                let chance = match file.map(String::as_str).and_then(part_of) {
                    Some(part) => {
                        let green_at = mainline.get(&green).copied().unwrap_or(usize::MAX);
                        // The green commit is counted too: it is usually the landing that cured, so leaving it out reads a
                        // real cure as chance.
                        let between: Vec<Vec<String>> = records
                            .lands()
                            .into_iter()
                            .filter_map(|(s, _, _, parts)| Some((*mainline.get(&s)?, parts)))
                            .filter(|(p, _)| *p >= green_at && *p < red_at)
                            .map(|(_, parts)| parts)
                            .collect();
                        // Only where something landed between, every landing named its parts, and none of them touched the
                        // test's own part is the red chance. A landing that touches it is a real cure, so the present words
                        // stay; a landing whose parts git could not name (empty `touched.parts`, which behind.rs reads as
                        // "belongs to everything") may have touched it, so the present words stay too; nothing landed, git
                        // cannot say, and the present words stay.
                        !between.is_empty() && !between.iter().any(|parts| parts.is_empty() || parts.iter().any(|landed_part| overlaps(landed_part, &part)))
                    }
                    None => false,
                };
                if chance {
                    return Fact::Flaky(format!("comes and goes on main: red at {} ({}), green at {}, and nothing of it changed between: look at chance or load, a merge will not help", short(&sha), ago(when), short(&green)));
                }
                // Main's cured red with other words is another fault: the lane's own print stays beside it.
                match (&local, &main) {
                    (Some(local), Some(main)) if local != main => Fact::RedOnMain(cured(", but it said something else there: look")),
                    _ => Fact::CuredOnMain(cured("")),
                }
            })
        };
        let on_main = |one: &str, many: &str, found: Vec<&Commit>| {
            let newest = found.first()?;
            let which = if found.len() == 1 { format!("a commit you lack that {one}") } else { format!("{} commits you lack that {many}", found.len()) };
            Some(format!("main has {which}: {} \"{}\"", short(&newest.sha), newest.subject()))
        };
        let named = || on_main("names it", "name it", lacked.iter().filter(|c| c.names(test)).collect());
        let flaky = || {
            let mut at: Vec<f64> = heard.iter().filter(|h| h.green.is_none() && now - h.at <= FLAKE_WINDOW_S).map(|h| h.at).collect();
            at.sort_by(|a, b| b.total_cmp(a));
            let newest = *at.first()?;
            // A cure in the judged tree, later than the last sighting, closes the flake.
            let since = format!("--since=@{}", newest as i64);
            let name = format!("--grep={}", leaf(test));
            let judged = tree.holds.first().map_or(MAIN, String::as_str);
            let cure = git.run(&["log", "-1", "--format=%H", &since, "--all-match", "-F", "--grep=Fix-Class:", &name, judged]);
            cure.is_none_or(|c| c.trim().is_empty()).then(|| {
                let times = if at.len() == 1 { "once".to_owned() } else { format!("{} times", at.len()) };
                // "known flaky" was read as the verdict on this red, which was the lane's own.
                Fact::Flaky(format!("may be chance: main gave red and green on one commit {times} in 7 days, last {}; run it alone: red again is yours", ago(newest)))
            })
        };
        let in_file = || {
            on_main("changes its file", "change its file", lacked.iter().filter(|c| file.is_some_and(|f| c.files.contains(f))).collect())
        };
        // Main's nearest green of this very test.
        let green = said(true).filter_map(|(sha, at)| Some((*held.get(&sha)?, sha, at))).min_by_key(|g| g.0);
        let green_there = green.as_ref().and_then(|(_, sha, when)| {
            let place = places.entry(sha.clone()).or_insert_with(|| where_(sha)).as_ref()?;
            if base == Some(sha) {
                if lacks.as_ref().is_some_and(|l| l.contains(&leaf(test))) {
                    return Some(format!("this test is new in your lane: main has no answer about it at {} (your base)", short(sha)));
                }
                return Some(format!("not red on main: green at {} (your base), judged {}", short(sha), ago(*when)));
            }
            Some(format!("not known at your base: main was last seen green at {} ({place}), judged {}", short(sha), ago(*when)))
        });
        let at_base = green_there.is_some() && green.as_ref().map(|g| g.1.as_str()) == base;
        // A test the lane adds is not in base, so a green at base is no word on it: never say it stood beside the lane's red.
        let new_in_lane = lacks.as_ref().is_some_and(|l| l.contains(&leaf(test)));
        // A commit can name this test for another tree's red: that main was green where this tree left it stands beside it.
        let beside = |s: String| if at_base && !new_in_lane { format!("{s}; main was green at your base") } else { s };
        let new_here = || {
            lacks.as_ref()?.contains(&leaf(test)).then(|| {
                // Main gave a green of this test only on a commit the lane's tip has, not one main holds at your base:
                // main has no answer about it, so the test is new in the lane. A green at base, or none at all, is a word
                // on the tree you left it from: say main has no such test.
                let has_green = said(true).next().is_some();
                if has_green && green_there.is_none() {
                    Fact::New(format!("this test is new in your lane: main has no answer about it at {} (your base)", short(base.unwrap_or(""))))
                } else {
                    Fact::New(format!("new in this lane: main has no such test at {} (your base)", short(base.unwrap_or(""))))
                }
            })
        };
        // A commit that only changed the test or its file (a list every lane extends) may be no cure: main's green comes first.
        let changed = || match (green_there.clone(), in_file()) {
            (Some(green), Some(changed)) => Some(Fact::GreenOnMain(format!("{green}; {changed}"))),
            (green, changed) => changed.map(Fact::Changed).or(green.map(Fact::GreenOnMain)),
        };
        // Main holds it where this tree left it, and no answer of it is in the log.
        let not_known = || {
            let held = found.contains(&leaf(test)) && lacks.as_ref().is_some_and(|l| !l.contains(&leaf(test)));
            held.then(|| Fact::NotKnown(format!("not known: main has this test at {} (your base), and no record says it is red or green there", short(base.unwrap_or("")))))
        };
        let fact = red_on_main()
            .or_else(|| named().map(|s| Fact::NamedOnMain(beside(s))))
            .or_else(flaky)
            .or_else(new_here)
            .or_else(changed)
            .or_else(not_known);
        if let Some(fact) = fact {
            facts.entry(fact).or_default().push(leaf(test).to_owned());
        }
    }
    facts
}

fn render(facts: &BTreeMap<Fact, Vec<String>>, tests: usize) -> Option<String> {
    let said: Vec<String> = facts
        .iter()
        .map(|(fact, names)| {
            let (Fact::RedOnMain(s) | Fact::CuredOnMain(s) | Fact::NamedOnMain(s) | Fact::Flaky(s) | Fact::New(s) | Fact::Changed(s) | Fact::GreenOnMain(s) | Fact::NotKnown(s)) = fact;
            if tests == 1 {
                return s.clone();
            }
            let more = names.len().saturating_sub(NAMED);
            let more = if more > 0 { format!(" +{more}") } else { String::new() };
            format!("{} of {tests} ({}{more}) {s}", names.len(), names[..names.len().min(NAMED)].join(", "))
        })
        .take(NAMED)
        .collect();
    (!said.is_empty()).then(|| said.join(" | "))
}

fn short(sha: &str) -> &str {
    sha.get(..10).unwrap_or(sha)
}

/// The commits of `tip` that `without` does not hold and that name one of `tests` in their message, then those that change one of
/// `files`, each newest first. Two narrow reads: git's output is bounded (facts/git.rs), and a tree far behind main lacks megabytes
/// of log.
fn commits(git: &Git, tip: &str, without: &[String], tests: &[&str], files: &[&str]) -> Vec<Commit> {
    let format = "--format=%x01%H%x02%B%x02";
    let read = |only: &[String], paths: &[&str]| {
        let mut args = vec!["log", "--no-merges", "--name-only", "-F", format];
        args.extend(only.iter().map(String::as_str));
        args.extend([tip, "--not"]);
        args.extend(without.iter().map(String::as_str));
        args.push("--");
        args.extend(paths);
        git.run(&args).unwrap_or_default()
    };
    let names: Vec<String> = tests.iter().map(|t| leaf(t)).filter(|l| is_distinct(l)).map(|l| format!("--grep={l}")).collect();
    let mut found: Vec<Commit> = Vec::new();
    for out in [(!names.is_empty()).then(|| read(&names, &[])), (!files.is_empty()).then(|| read(&[], files))].into_iter().flatten() {
        for c in out.split('\u{1}') {
            let parts: Vec<&str> = c.split('\u{2}').collect();
            let [sha, message, changed] = parts[..] else { continue };
            if !found.iter().any(|f| f.sha == sha) {
                let files = changed.lines().filter(|l| !l.is_empty()).map(str::to_owned).collect();
                found.push(Commit { sha: sha.to_owned(), message: message.to_owned(), files });
            }
        }
    }
    found
}

/// The pathspecs of the files that can hold a test: `a::b::tests::name` lies in a.rs, b.rs, or below a/ or b/, and a name with no
/// module in a test target's own file. `a::tests` can also be a_tests.rs (`#[path]`). A Go test is in its package's folder.
fn homes(test: &str) -> Vec<String> {
    if let Some(package) = go_package(test) {
        return vec![format!(":(glob)**/{}/*_test.go", package.rsplit('/').next().unwrap_or(package))];
    }
    let mut modules: Vec<&str> = test.split("::").collect();
    modules.pop();
    if modules.is_empty() {
        return vec![":(glob)**/tests/*.rs".to_owned()];
    }
    modules.retain(|m| *m != "tests");
    modules.iter().flat_map(|m| [format!(":(glob)**/{m}.rs"), format!(":(glob)**/{m}_tests.rs"), format!(":(glob)**/{m}/**/*.rs")]).collect()
}

/// Whether `file` is one of `homes(test)`.
fn is_home(file: &str, test: &str) -> bool {
    let (dir, name) = file.trim_end_matches(".rs").rsplit_once('/').unwrap_or(("", file));
    if let Some(package) = go_package(test) {
        return dir.rsplit('/').next() == package.rsplit('/').next();
    }
    match test.rsplit_once("::") {
        None => dir.rsplit('/').next() == Some("tests"),
        Some((modules, _)) => modules.split("::").filter(|m| *m != "tests").any(|m| m == name || name.strip_suffix("_tests") == Some(m) || dir.split('/').any(|d| d == m)),
    }
}

/// The source file of each test, by `homes`. A test found in two places is left out: no sentence may rest on the wrong one.
/// Results on an immutable 40/64-hex commit or tree OID are cached per `(canonical_repo, oid, test)` in `SOURCES_CACHE`;
/// floating refs (such as `HEAD` or `origin/main`) and transient git failures bypass the cache.
fn sources<'a>(git: &Git, tests: &[&'a str], tree: Option<&str>) -> BTreeMap<&'a str, String> {
    let mut found = BTreeMap::new();
    let Some(tree) = tree else { return found };
    let cache_scope = is_full_oid(tree).then(|| {
        let repo = std::fs::canonicalize(&git.at).unwrap_or_else(|_| PathBuf::from(&git.at));
        (repo, tree.to_ascii_lowercase())
    });
    let mut missing: Vec<&'a str> = Vec::new();
    if let Some((repo, sha)) = &cache_scope {
        let mut cache = SOURCES_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        for test in tests {
            let key = SourceKey { repo: repo.clone(), tree: sha.clone(), test: (*test).to_owned() };
            match cache.get(&key) {
                Some(Some(file)) => {
                    found.insert(*test, file);
                }
                Some(None) => {}
                None => {
                    if !missing.contains(test) {
                        missing.push(*test);
                    }
                }
            }
        }
    } else {
        for test in tests {
            if !missing.contains(test) {
                missing.push(*test);
            }
        }
    }
    if missing.is_empty() {
        return found;
    }
    let mut paths: Vec<String> = missing.iter().flat_map(|t| homes(t)).collect();
    paths.sort_unstable();
    paths.dedup();
    if paths.is_empty() {
        return found;
    }
    let left = git.until.saturating_duration_since(instant_now());
    if left == Duration::ZERO {
        return found;
    }
    let names = missing.iter().map(|t| leaf(t)).collect::<Vec<_>>().join("|");
    let pattern = format!("^[ \t]*(pub(\\([a-z]+\\))? +)?(async +)?(fn|func) +({names}) *\\(");
    let mut args = vec!["grep", "--full-name", "-E", &pattern, tree, "--"];
    args.extend(paths.iter().map(String::as_str));
    let (definitive, out) = match run_git_bounded_ex(&git.at, &args, left.as_secs_f64()) {
        GitRun::Exited(0, out) => (true, out),
        GitRun::Exited(1, _) => (true, String::new()),
        _ => (false, String::new()),
    };
    let hits: Vec<(&str, &str)> = out.lines().filter_map(|l| {
        let (file, line) = l.split_once(':')?.1.split_once(':')?;
        let name = line.split_once("fn ").or_else(|| line.split_once("func "))?.1.trim_start().split(|c: char| !c.is_alphanumeric() && c != '_').next()?;
        Some((file, name))
    }).collect();
    let mut resolved: Vec<(&'a str, Option<String>)> = Vec::with_capacity(missing.len());
    for test in &missing {
        let matched = match hits.iter().filter(|(file, name)| *name == leaf(test) && is_home(file, test)).collect::<Vec<_>>()[..] {
            [(file, _)] => {
                found.insert(*test, (*file).to_owned());
                Some((*file).to_owned())
            }
            _ => None,
        };
        resolved.push((*test, matched));
    }
    if definitive {
        if let Some((repo, sha)) = cache_scope {
            let mut cache = SOURCES_CACHE.lock().unwrap_or_else(|e| e.into_inner());
            for (test, matched) in resolved {
                cache.insert(SourceKey { repo: repo.clone(), tree: sha.clone(), test: test.to_owned() }, matched);
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::git::count_bounded_git_spawns;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn make_two_commit_repo(tag: &str) -> (PathBuf, String, String) {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("fleet-whose-red-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.invalid")
                .env("GIT_COMMITTER_NAME", "tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.invalid")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("src/alpha.rs"), "fn test_alpha() {}\n").unwrap();
        std::fs::write(dir.join("src/beta.rs"), "fn test_beta() {}\n").unwrap();
        run(&["add", "src/alpha.rs", "src/beta.rs"]);
        run(&["commit", "-q", "-m", "c1"]);
        let sha1 = run(&["rev-parse", "HEAD"]);

        std::fs::write(dir.join("src/gamma.rs"), "fn test_gamma() {}\n").unwrap();
        run(&["add", "src/gamma.rs"]);
        run(&["commit", "-q", "-m", "c2"]);
        let sha2 = run(&["rev-parse", "HEAD"]);
        (dir, sha1, sha2)
    }

    // danger: release: prevents repeated git grep spawns in whose_red::sources on immutable commit SHAs
    #[test]
    fn sources_caches_immutable_sha_and_bypasses_floating_refs_and_transient_errors() {
        let (dir, sha1, sha2) = make_two_commit_repo("sources-cache");
        let at = dir.to_str().unwrap().to_owned();
        let fresh_git = || Git { at: at.clone(), until: Instant::now() + Duration::from_secs(5) };

        // 1. Transient failure (expired budget) must NOT poison the cache.
        let expired = Git { at: at.clone(), until: Instant::now() };
        let (empty, expired_spawns) = count_bounded_git_spawns(|| sources(&expired, &["alpha::test_alpha"], Some(&sha1)));
        assert!(empty.is_empty());
        assert_eq!(expired_spawns, 0);

        // 2. Cold call on immutable sha1 spawns git once and finds both tests (and records miss for test_absent).
        let (cold, cold_spawns) = count_bounded_git_spawns(|| {
            sources(&fresh_git(), &["alpha::test_alpha", "beta::test_beta", "alpha::test_absent"], Some(&sha1))
        });
        assert_eq!(cold_spawns, 1, "cold immutable sha1 must spawn git grep once");
        assert_eq!(cold.get("alpha::test_alpha").map(String::as_str), Some("src/alpha.rs"));
        assert_eq!(cold.get("beta::test_beta").map(String::as_str), Some("src/beta.rs"));
        assert!(!cold.contains_key("alpha::test_absent"));

        // 3. Warm repeat calls (same set, subset, reversed order, cached miss) spawn 0 git processes.
        let (warm, warm_spawns) = count_bounded_git_spawns(|| {
            sources(&fresh_git(), &["beta::test_beta", "alpha::test_alpha", "alpha::test_absent"], Some(&sha1))
        });
        assert_eq!(warm_spawns, 0, "warm immutable sha1 must spawn 0 git processes");
        assert_eq!(warm, cold);

        let (sub, sub_spawns) = count_bounded_git_spawns(|| sources(&fresh_git(), &["alpha::test_alpha"], Some(&sha1)));
        assert_eq!(sub_spawns, 0, "subset on warm immutable sha1 must spawn 0 git processes");
        assert_eq!(sub.get("alpha::test_alpha").map(String::as_str), Some("src/alpha.rs"));

        // 4. Different immutable commit SHA (sha2) still queries git and sees gamma.rs.
        let (c2_found, c2_spawns) = count_bounded_git_spawns(|| {
            sources(&fresh_git(), &["alpha::test_alpha", "gamma::test_gamma"], Some(&sha2))
        });
        assert_eq!(c2_spawns, 1, "different immutable commit sha2 must query git once");
        assert_eq!(c2_found.get("alpha::test_alpha").map(String::as_str), Some("src/alpha.rs"));
        assert_eq!(c2_found.get("gamma::test_gamma").map(String::as_str), Some("src/gamma.rs"));

        // 5. Floating ref ("HEAD") must NEVER be cached — every call queries git.
        let (head1, head1_spawns) = count_bounded_git_spawns(|| sources(&fresh_git(), &["alpha::test_alpha"], Some("HEAD")));
        let (head2, head2_spawns) = count_bounded_git_spawns(|| sources(&fresh_git(), &["alpha::test_alpha"], Some("HEAD")));
        assert_eq!(head1_spawns, 1, "first HEAD call must query git");
        assert_eq!(head2_spawns, 1, "second HEAD call must NOT be cached");
        assert_eq!(head1, head2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    // danger: release: prevents unbounded hooks.pa_hint.whose_red_sources growth past heap caps
    #[test]
    fn sources_cache_enforces_entry_and_byte_bounds_with_lru_eviction() {
        let mut cache = SourcesCache::default();
        let repo = PathBuf::from("/tmp/repo-a");
        let sha = "a".repeat(40);
        let pinned = SourceKey { repo: repo.clone(), tree: sha.clone(), test: "mod_a::test_0".into() };
        for i in 0..(MAX_SOURCE_ENTRIES + 64) {
            let key = SourceKey { repo: repo.clone(), tree: sha.clone(), test: format!("mod_a::test_{i}") };
            cache.insert(key, Some(format!("src/mod_{i}.rs")));
            if i == MAX_SOURCE_ENTRIES / 2 {
                // Touch test_0 so LRU keeps it while evicting test_1..
                assert!(cache.get(&pinned).is_some());
            }
        }
        assert!(cache.entries.len() <= MAX_SOURCE_ENTRIES, "entry cap exceeded: {}", cache.entries.len());
        assert!(cache.bytes <= MAX_SOURCE_BYTES, "byte cap exceeded: {}", cache.bytes);
        assert!(cache.entries.contains_key(&pinned), "recently used entry should survive LRU eviction");
        let evicted = SourceKey { repo, tree: sha, test: "mod_a::test_1".into() };
        assert!(!cache.entries.contains_key(&evicted), "oldest unused entry should be evicted");
        let exact_bytes: usize = cache.entries.iter().map(|(k, v)| source_entry_bytes(k, &v.file)).sum();
        assert_eq!(cache.bytes, exact_bytes, "tracked bytes must stay exact across evictions");
    }
}
