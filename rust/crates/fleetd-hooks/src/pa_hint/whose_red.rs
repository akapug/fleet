//! Whose red is it: one line beside a failed test, saying what the records already hold about that test on main.
//!
//! Seats rerun a red on main, or alone, to learn whether their change made it. The landing engine has often written the answer
//! down. This reads its log (fleetd-land log.rs: what single tests answered on commits of main), the commits of main the judged
//! tree lacks, and fab's own record of a job, for the commit it ran on (most reds are read from the log of a seat's own job). It
//! builds no record of its own.
//!
//! Each sentence is a fact with its commit or its age. A red is never called somebody else's: of a test main holds and no
//! record judged, the line says that it is not known. A project whose main nobody judges gets no line.
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use fleetd_infra::shell;
use fleetd_infra::time::ago_words;
use serde_json::{Map, Value};

use super::heard;
use crate::facts::git::{run_git_bounded_ex, GitRun};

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

/// The line for `tests`, or None when no record speaks of any of them. `job` is the fab job that failed them; None with
/// `no_job` unset when the call names several and none is known to be the one.
pub(super) fn line(config: &crate::chains::ChainConfig, caller: &BTreeMap<String, String>, payload: &Map<String, Value>, tests: &[String], no_job: bool, job: Option<&str>) -> Option<String> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64();
    let records = Records::place(config)?;
    let known: Vec<&str> = tests.iter().map(String::as_str).filter(|t| is_test_name(t)).take(MAX_TESTS).collect();
    if known.is_empty() {
        return None;
    }
    let git = Git { at: String::new(), until: Instant::now() + BUDGET };
    let tree = Tree::of_call(config, caller, payload, &records, git, no_job, job)?;
    let facts = read(&records, &tree, &known, now);
    render(&facts, tests.len())
}

fn is_test_name(name: &str) -> bool {
    let word = |s: &str, more: &[u8]| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || more.contains(&b));
    word(name, b":") || go_package(name).is_some_and(|package| word(package, b"/.-") && word(leaf(name), b""))
}

/// The package of a Go test, which its runner prints as `github.com/owner/project/dir::TestName/subtest` (red.rs).
fn go_package(test: &str) -> Option<&str> {
    test.split_once("::").filter(|(package, name)| package.contains('/') && name.starts_with("Test")).map(|(package, _)| package)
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
}

/// What the landing engine heard of one test on one commit of main, and when. None: red and green there.
struct Heard {
    sha: String,
    at: f64,
    green: Option<bool>,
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
        (!engine.is_empty()).then_some(Self { repo, engine })
    }

    /// `file` (the test's source, when found) tells two crates' tests of one name apart.
    fn heard(&self, test: &str, file: Option<&String>) -> Vec<Heard> {
        let mut heard: Vec<Heard> = Vec::new();
        for log in &self.engine {
            heard::with(log, |index| {
                for (_, sha, at, green) in index.of(test).filter(|(part, ..)| file.is_none_or(|f| f.contains(&format!("/{part}/")))) {
                    match heard.iter_mut().find(|h| h.sha == sha) {
                        Some(h) => (h.at, h.green) = (at, h.green.filter(|g| Some(*g) == green)),
                        None => heard.push(Heard { sha: sha.to_owned(), at, green }),
                    }
                }
            });
        }
        heard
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
}

// ---- the tree the red was seen on ------------------------------------------------------------------------------------

struct Git {
    at: String,
    until: Instant,
}

impl Git {
    fn run(&self, args: &[&str]) -> Option<String> {
        let left = self.until.saturating_duration_since(Instant::now());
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
        let left = self.until.saturating_duration_since(Instant::now());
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
}

impl Tree {
    /// The tree the call tested: `fab test`'s own --repo and --ref, else the checkout it ran in; for a job's log, the commits the
    /// engine asked in that job, else the one fab recorded. `caller` is the seat's environment: a `~` it wrote is its own HOME. None for
    /// another project than the one at `release.follow.repo`.
    fn of_call(config: &crate::chains::ChainConfig, caller: &BTreeMap<String, String>, payload: &Map<String, Value>, records: &Records, mut git: Git, no_job: bool, job: Option<&str>) -> Option<Self> {
        let command = payload.get("tool_input")?.get("command")?.as_str()?;
        let wrapped = crate::hubcost::trap_payload(&config.state_root, command);
        let command = wrapped.as_deref().unwrap_or(command);
        let cwd = payload.get("cwd").and_then(Value::as_str);
        let read = shell::read(command, cwd, caller, MAX_SHELL_DEPTH);
        let tests = |c: &&shell::Command| c.program() == "fab" && c.args().first().is_some_and(|w| w.text == "test");
        let (at, rev) = match read.commands.iter().find(tests) {
            Some(call) => {
                let options = call.args().split(|w| w.text == "--").next()?;
                let repo = option(options, "--repo")?;
                let cwd = call.cwd.as_deref().or(cwd).unwrap_or("/");
                (Path::new(cwd).join(repo.unwrap_or(".")), option(options, "--ref")?.unwrap_or("HEAD"))
            }
            None => match no_job {
                false => return Self::of_job(config, records, job, git),
                true => (PathBuf::from(read.commands.iter().rev().find_map(|c| c.cwd.as_deref()).or(cwd)?), "HEAD"),
            },
        };
        git.at = at.to_str()?.to_owned();
        let top = PathBuf::from(git.run(&["rev-parse", "--show-toplevel"])?.trim());
        if !same_project(&top, &records.repo) {
            return None;
        }
        git.at = top.to_str()?.to_owned();
        let head = git.commit(rev)?;
        let base = git.run(&["merge-base", &head, MAIN]).map(|b| b.trim().to_owned());
        Some(Self { git, holds: vec![head], base })
    }

    fn of_job(config: &crate::chains::ChainConfig, records: &Records, job: Option<&str>, mut git: Git) -> Option<Self> {
        git.at = records.repo.to_str()?.to_owned();
        let Some(job) = job else { return Some(Self { git, holds: Vec::new(), base: None }) };
        let mut holds = records.asked_in(job);
        if holds.is_empty() {
            holds.extend(job_tip(config, &records.repo, job, git.until));
        }
        // A tip this checkout never fetched leaves the tree unknown, and then nothing is said of what it lacks.
        if holds.iter().any(|h| git.commit(h).as_ref() != Some(h)) {
            holds.clear();
        }
        let mut args = vec!["merge-base", MAIN];
        args.extend(holds.iter().map(String::as_str));
        let base = if holds.is_empty() { None } else { git.run(&args).map(|b| b.trim().to_owned()) };
        Some(Self { git, holds, base })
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

/// The commit fab's record of `job` names. Asked from `repo`, so it is a job of that project or no answer; a fab that is slow,
/// away or refuses is no answer either.
fn job_tip(config: &crate::chains::ChainConfig, repo: &Path, job: &str, until: Instant) -> Option<String> {
    let left = until.saturating_duration_since(Instant::now()).min(JOB_BUDGET);
    let mut fab = Command::new("fab");
    fab.args(["job", "get", job]).current_dir(repo).envs(["PATH", "HOME"].into_iter().filter_map(|k| Some((k, environ(config, k)?))));
    // fail-open-allow: advice; without fab's answer the tree is unknown and nothing is said of it
    let got = fleetd_infra::child::capped(&mut fab, None, left, JOB_RECORD_CAP).ok().filter(|g| g.ok())?;
    let record: Value = serde_json::from_slice(&got.out).ok()?;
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
    NamedOnMain(String),
    Flaky(String),
    New(String),
    Changed(String),
    GreenOnMain(String),
    NotKnown(String),
}

fn read(records: &Records, tree: &Tree, tests: &[&str], now: f64) -> BTreeMap<Fact, Vec<String>> {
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

    let mut facts: BTreeMap<Fact, Vec<String>> = BTreeMap::new();
    for test in tests {
        let file = sources.get(*test);
        let ago = |at: f64| format!("{} ago", ago_words((now - at).max(0.0) as i64));
        let heard = records.heard(test, file);
        let said = |green: bool| heard.iter().filter(move |h| h.green == Some(green)).map(|h| (h.sha.clone(), h.at));
        let red_on_main = || {
            // Only a red the tree holds, and only while no later run of main was green.
            let (at, sha, when) = said(false)
                .filter(|(sha, _)| held.contains_key(sha))
                .filter_map(|(sha, when)| Some((*mainline.get(&sha)?, sha, when)))
                .max_by(|a, b| a.2.total_cmp(&b.2))?;
            let Some((green, _)) = said(true).find(|(sha, _)| mainline.get(sha).is_some_and(|p| *p <= at)) else {
                return Some(Fact::RedOnMain(format!("red on main too: at {} ({})", short(&sha), ago(when))));
            };
            (!held.contains_key(&green)).then(|| Fact::RedOnMain(format!("red on main too where you left it: at {} ({}), and green since at {}, which you lack", short(&sha), ago(when), short(&green))))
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
                Fact::Flaky(format!("known flaky: red and green on one commit of main {times} in 7 days, last {}; run it alone first", ago(newest)))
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
                return Some(format!("not red on main: green at {} (your base), judged {}", short(sha), ago(*when)));
            }
            Some(format!("not known at your base: main was last seen green at {} ({place}), judged {}", short(sha), ago(*when)))
        });
        let at_base = green_there.is_some() && green.as_ref().map(|g| g.1.as_str()) == base;
        // A commit can name this test for another tree's red: that main was green where this tree left it stands beside it.
        let beside = |s: String| if at_base { format!("{s}; main was green at your base") } else { s };
        let new_here = || {
            lacks.as_ref()?.contains(&leaf(test)).then(|| Fact::New(format!("new in this lane: main has no such test at {} (your base)", short(base.unwrap_or("")))))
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
            let (Fact::RedOnMain(s) | Fact::NamedOnMain(s) | Fact::Flaky(s) | Fact::New(s) | Fact::Changed(s) | Fact::GreenOnMain(s) | Fact::NotKnown(s)) = fact;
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
fn sources<'a>(git: &Git, tests: &[&'a str], tree: Option<&str>) -> BTreeMap<&'a str, String> {
    let mut found = BTreeMap::new();
    let Some(tree) = tree else { return found };
    let mut paths: Vec<String> = tests.iter().flat_map(|t| homes(t)).collect();
    paths.sort_unstable();
    paths.dedup();
    if paths.is_empty() {
        return found;
    }
    let names = tests.iter().map(|t| leaf(t)).collect::<Vec<_>>().join("|");
    let pattern = format!("^[ \t]*(pub(\\([a-z]+\\))? +)?(async +)?(fn|func) +({names}) *\\(");
    let mut args = vec!["grep", "--full-name", "-E", &pattern, tree, "--"];
    args.extend(paths.iter().map(String::as_str));
    let out = git.run(&args).unwrap_or_default();
    let hits: Vec<(&str, &str)> = out.lines().filter_map(|l| {
        let (file, line) = l.split_once(':')?.1.split_once(':')?;
        let name = line.split_once("fn ").or_else(|| line.split_once("func "))?.1.trim_start().split(|c: char| !c.is_alphanumeric() && c != '_').next()?;
        Some((file, name))
    }).collect();
    for test in tests {
        if let [(file, _)] = hits.iter().filter(|(file, name)| *name == leaf(test) && is_home(file, test)).collect::<Vec<_>>()[..] {
            found.insert(*test, (*file).to_owned());
        }
    }
    found
}
