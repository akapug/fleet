//! `fleet projects add PATH` from the first look to the next `fleet land enter`, and `fleet projects forget NAME` back again. The
//! front answers both with an exec of `fleetd project-setup`, which runs here, in the caller's terminal: trying a project's
//! own checks takes minutes, and only this process knows whether a person sits there.
//!
//! What is found is only a proposal: each command first runs on the project's main, in a clean copy and with the PATH of the
//! door that will run it. One that is red there is never taken without a word. Everything is written by the commands that
//! write it by hand (`fab settings set`, `fleet projects add --list-only`), so the caller's own rights count; NAME.added in the
//! folder of the landings holds what was written, for forget.

use crate::projects::{opt, trunk_git};
use fleetd_gates::land::keeper;
use fleetd_infra::shell::quote;
use fleetd_infra::time::now_epoch as now;
use regex_lite::Regex;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const GATE: &str = "land.gate_cmd";
const QUICK: &str = "land.quick_cmd";
const RISKY: &str = "land.risky_paths";
/// So many words one call of `settings set` takes with all that stands beside them: the store refuses more than 64 tokens.
const WORDS_A_CALL: usize = 25;
const RISKY_PROMPT: &str = "Which files should land flagged for your veto and a second reader?";
const OUTWARD: &str = "judge.outward_allowed";
const ON: &str = fleetd_land::project::ON;
/// Where the tests of a project run that lands here for the first time: "behind" main or "before" it.
const NEW: &str = "land.new_projects";
const REF: &str = "fab.trunkRef";
const REMOTE: &str = "fab.trunkRemote";
/// How long one command may run on main, and how long a job of it may also wait for a node.
const WALL: Duration = Duration::from_secs(600);
const QUEUE: Duration = Duration::from_secs(600);
/// How long the answer of a command on the same commit is kept, so that taking what was shown runs nothing again.
const KEPT_S: f64 = 3600.0;

pub(crate) const ADD_FLAGS: [&str; 3] = ["--apply", "--list-only", "--even-red"];
pub(crate) const ADD_VALUED: [&str; 10] = ["--name", "--reason", "--trunk", "--remote", "--main", "--test", "--tests", "--quick", "--risky", "--public"];
/// Who puts changes on main: Fleet, or people it hands a branch to.
const MAIN: &str = "land.main";
/// So long a first job may take, and so long an engine may take to stand: fleetd looks every five seconds.
const FIRST_JOB: Duration = Duration::from_secs(180);
const STANDS: Duration = Duration::from_secs(45);
/// How long an add waits for another one of the same project.
const OTHER: Duration = Duration::from_secs(900);
#[cfg(not(test))]
const INIT_RETRY: Duration = Duration::from_secs(1);
#[cfg(test)]
const INIT_RETRY: Duration = Duration::from_millis(5);
#[cfg(not(test))]
const ENGINE_POLL: Duration = Duration::from_millis(100);
#[cfg(test)]
const ENGINE_POLL: Duration = Duration::from_millis(5);

/// The front's answer: this process, in the caller's terminal, with the PATH the door runs the same commands with.
pub(crate) fn exec(global: &Path, words: &[String]) -> Value {
    let answer = || -> Result<Value, String> {
        let exe = fleetd_infra::proc::own_program()?;
        let dir = global.to_str().ok_or("the fleet home's path is not valid UTF-8")?;
        let mut argv = vec![exe, "project-setup".into(), dir.into(), std::env::var("PATH").unwrap_or_default()];
        argv.extend(words.iter().cloned());
        Ok(json!({"lines": [], "notes": [], "rc": 0, "exec": {"argv": argv, "env": {}, "cwd": "", "unset": []}}))
    };
    answer().unwrap_or_else(|why| json!({"lines": [], "notes": [format!("fleet projects: {why}; nothing was written")], "rc": 1}))
}

/// `fleetd project-setup GLOBAL DOOR_PATH add PATH NAME [FLAGS] | forget PATH NAME [FLAGS]`.
pub fn cli(args: &[String]) -> i32 {
    let [global, door_path, word, path, name, flags @ ..] = args else {
        eprintln!("fleetd project-setup: run it as `fleet projects add PATH` or `fleet projects forget NAME`");
        return 2;
    };
    let (fleet_home, fab_home) = fleetd_gates::land::duty::homes(Path::new(global));
    let setup = Setup { programs: None, fleet_home, fab_home, door_path: door_path.clone(), root: path.into(), name: name.clone(), flags: flags.to_vec() };
    let done = if word == "add" { setup.add() } else { setup.forget() };
    match done {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("fleet projects {word}: {why}");
            1
        }
    }
}

struct Setup {
    /// Where `fleet` and `fab` are; None: this release's, else those on PATH.
    programs: Option<PathBuf>,
    fleet_home: PathBuf,
    fab_home: PathBuf,
    door_path: String,
    root: PathBuf,
    name: String,
    flags: Vec<String>,
}

/// Where finished changes go.
struct Main {
    remote: String,
    branch: String,
    sha: String,
    age: String,
}

/// One tool's folder and what it asks of a change.
struct Tool {
    dir: String,
    quick: Option<String>,
    test: Option<String>,
}

struct Tree<'a> {
    root: &'a Path,
    sha: &'a str,
    files: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum End {
    Passed,
    Red,
    Empty,
    /// Longer than [WALL].
    Late,
    NotRun,
}

/// Where the project's tests run from now on.
#[derive(Clone, Copy, PartialEq)]
enum Tests {
    /// They go behind main with this add.
    Behind,
    /// They come back before it.
    Before,
    /// As they do now: true for behind main, by an engine that fleetd keeps.
    Stay(bool),
}

/// One command and what it did on main.
#[derive(Clone)]
struct Tried {
    command: String,
    end: End,
    seconds: f64,
    count: Option<String>,
    said: String,
    /// The job, where fab ran it.
    job: Option<String>,
}

fn has(flags: &[String], flag: &str) -> bool {
    flags.iter().any(|f| f == flag)
}

/// One line to standard output.
fn say(line: &str) {
    let mut out = std::io::stdout().lock();
    drop(writeln!(out, "{line}")); // fail-open-allow: a closed pipe says nothing of the act; the exit code does
    drop(out.flush()); // fail-open-allow: a closed terminal is no reason to stop half way
}

/// What a person types; Err at the end of the input, and then nothing is written.
fn asked(question: &str, take: &str) -> Result<String, String> {
    let mut out = std::io::stdout().lock();
    drop(write!(out, "\n{question} [{take}] ")); // fail-open-allow: the question is asked all the same
    drop(out.flush()); // fail-open-allow: the question is asked all the same
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(n) if n > 0 => Ok(line.trim().to_owned()),
        _ => Err("no answer; nothing was written".into()),
    }
}

fn is_no(said: &str) -> bool {
    matches!(said.to_ascii_lowercase().as_str(), "n" | "no" | "none" | "skip")
}

fn is_yes(said: &str) -> bool {
    matches!(said.to_ascii_lowercase().as_str(), "y" | "yes" | "ok" | "use it")
}

/// The text of /proc/version, and empty when it does not read: this file is Linux only, and no answer turns on it.
fn proc_version() -> String {
    std::fs::read_to_string("/proc/version").unwrap_or_default() // fail-open-allow: nothing reads this but the notice below; when it does not read, the notice is simply not said
}

/// A Windows drive under WSL: /mnt/<one letter>/... (WSL mounts each Windows drive as /mnt with its letter). /mnt/data is
/// a Linux disk of its own, and so is every folder off /mnt.
fn windows_drive(root: &Path) -> bool {
    let mut parts = root.components().peekable();
    if parts.next() != Some(std::path::Component::RootDir) || parts.next().and_then(|c| c.as_os_str().to_str()) != Some("mnt") {
        return false;
    }
    let letter = match parts.peek().and_then(|c| c.as_os_str().to_str()) {
        Some(one) => one,
        None => return false,
    };
    letter.chars().count() == 1 && letter.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
}

/// What one line says when a folder sits on the Windows drive under WSL, where work is much slower and Linux file rights
/// are not kept by default: https://learn.microsoft.com/en-us/windows/wsl/filesystems and
/// https://learn.microsoft.com/en-us/windows/wsl/file-permissions. None off WSL, or off a Windows drive, and then a
/// person is told nothing at all. Nothing is refused and no question is asked either way: this is only a notice.
pub fn slow_windows_folder(proc_version: &str, root: &Path) -> Option<String> {
    if !proc_version.to_ascii_lowercase().contains("microsoft") || !windows_drive(root) {
        return None;
    }
    Some(format!("This folder is on the Windows drive, so work in {} is much slower, and Linux file rights are not kept there by default; the way out is to clone it into your Linux home instead: https://learn.microsoft.com/en-us/windows/wsl/filesystems", root.display()))
}

impl Tree<'_> {
    fn read(&self, path: &str) -> String {
        if !self.files.iter().any(|f| f == path) {
            return String::new();
        }
        trunk_git(self.root, &["show", &format!("{}:{path}", self.sha)], true).out
    }

    /// The folders that hold a file of this name, without those below another one, and without other people's code.
    fn tops(&self, name: &str) -> Vec<String> {
        let skip = Regex::new(r"(^|/)(vendor|third_party|node_modules|examples?|fixtures?|testdata|archive|templates?|sandbox-images?|benches|toys?)(/|$)").unwrap();
        let mut dirs: Vec<&str> = self.files.iter().filter(|f| !skip.is_match(f)).filter_map(|f| f.strip_suffix(name)).filter(|d| d.is_empty() || d.ends_with('/')).collect();
        dirs.sort_by_key(|d| (d.matches('/').count(), *d));
        let mut out: Vec<String> = Vec::new();
        for dir in dirs {
            if !out.iter().any(|o| dir.starts_with(o.as_str())) {
                out.push(dir.to_owned());
            }
        }
        out
    }

    fn tools(&self) -> (Vec<Tool>, Vec<String>) {
        let (mut tools, mut rest) = (Vec::new(), Vec::new());
        let has = |dir: &str, file: &str| self.files.contains(&format!("{dir}{file}"));
        let at = |dir: &str, command: String| if dir.is_empty() { command } else { format!("cd {} && {command}", quote(dir.trim_end_matches('/'))) };
        for dir in self.tops("Cargo.toml") {
            let lock = if has(&dir, "Cargo.lock") { " --locked" } else { "" };
            tools.push(Tool { quick: Some(at(&dir, format!("cargo check{lock} --workspace --all-targets"))), test: Some(at(&dir, format!("cargo test{lock} --workspace"))), dir });
        }
        for dir in self.tops("go.mod") {
            let tests = self.files.iter().any(|f| f.starts_with(&dir) && f.ends_with("_test.go"));
            tools.push(Tool { quick: Some(at(&dir, "go vet ./...".into())), test: tests.then(|| at(&dir, "go test ./...".into())), dir });
        }
        for dir in self.tops("Gemfile") {
            let rspec = self.read(&format!("{dir}Gemfile")).contains("rspec");
            let quick = r#"ruby -e 'Dir.glob("{app,lib,config,spec,test}/**/*.rb") { |f| RubyVM::InstructionSequence.compile_file(f) }'"#;
            tools.push(Tool { quick: Some(at(&dir, quick.into())), test: Some(at(&dir, if rspec { "bundle exec rspec" } else { "bundle exec rake test" }.into())), dir });
        }
        for dir in self.tops("package.json").into_iter().take(12) {
            // fail-open-allow: a package.json that does not read names no command, and that is what is shown
            let Ok(package) = serde_json::from_str::<Value>(&self.read(&format!("{dir}package.json"))) else { continue };
            let (with, install) = if has(&dir, "pnpm-lock.yaml") {
                ("pnpm", "pnpm install --frozen-lockfile")
            } else if has(&dir, "yarn.lock") {
                ("yarn", "yarn install --immutable")
            } else if has(&dir, "bun.lock") || has(&dir, "bun.lockb") {
                ("bun", "bun install --frozen-lockfile")
            } else if has(&dir, "package-lock.json") {
                ("npm", "npm ci")
            } else {
                ("npm", "npm install")
            };
            let deps = |of: &str, name: &str| !package[of][name].is_null();
            let bare = package["dependencies"].as_object().is_none_or(Map::is_empty) && package["devDependencies"].as_object().is_none_or(Map::is_empty) && package["workspaces"].is_null();
            let go = |command: String| at(&dir, if bare { command } else { format!("{install} && {command}") });
            let script = |name: &&str| package["scripts"][*name].is_string();
            let quick = ["typecheck", "type-check", "check-types", "check:types", "types", "tsc"].iter().find(|n| script(n)).map(|n| format!("{with} run {n}"));
            let quick = quick.or_else(|| ((deps("dependencies", "typescript") || deps("devDependencies", "typescript")) && has(&dir, "tsconfig.json")).then(|| "npx --no-install tsc --noEmit".into()));
            let quick = quick.or_else(|| script(&"build").then(|| format!("{with} run build")));
            let test = package["scripts"]["test"].as_str().filter(|t| !t.is_empty() && !t.contains("no test specified")).map(|_| format!("{with} run test"));
            rest.extend(package["scripts"].as_object().into_iter().flatten().map(|(n, _)| n).filter(|n| n.starts_with("test:") || n.starts_with("e2e")).map(|n| at(&dir, format!("{with} run {n}"))));
            tools.push(Tool { quick: quick.map(go), test: test.map(go), dir });
        }
        let mut python: Vec<String> = ["pyproject.toml", "setup.py", "requirements.txt"].iter().flat_map(|n| self.tops(n)).collect();
        python.sort_by_key(|d| (d.matches('/').count(), d.clone()));
        python.dedup();
        let is_test = Regex::new(r"(^|/)(test_[^/]*|[^/]*_test)\.py$").unwrap();
        for dir in python {
            let settings = self.read(&format!("{dir}pyproject.toml"));
            let tests: Vec<&String> = self.files.iter().filter(|f| f.starts_with(&dir) && is_test.is_match(f)).collect();
            let pytest = settings.contains("pytest") || self.files.iter().any(|f| f.ends_with("conftest.py")) || tests.iter().take(5).any(|f| self.read(f).contains("import pytest"));
            let quick = if settings.contains("[tool.mypy") || has(&dir, "mypy.ini") {
                "mypy ."
            } else if settings.contains("[tool.pyright") {
                "pyright"
            } else {
                "python3 -m compileall -q ."
            };
            let test = if pytest { "python3 -m pytest -q" } else { "python3 -m unittest discover" };
            tools.push(Tool { quick: Some(at(&dir, quick.into())), test: (!tests.is_empty()).then(|| at(&dir, test.into())), dir });
        }
        // The one nearest the top speaks for the project, then one that has tests, then the one with the most files.
        tools.sort_by_cached_key(|t| (t.dir.matches('/').count(), t.test.is_none(), std::cmp::Reverse(self.files.iter().filter(|f| f.starts_with(&t.dir)).count())));
        for (file, with) in [("Makefile", "make"), ("justfile", "just"), ("Justfile", "just")] {
            let body = self.read(file);
            let word = |w: &str| Regex::new(&format!(r"(?m)^{w}\b[^=\n]*:([^=]|$)")).unwrap().is_match(&body).then(|| format!("{with} {w}"));
            let (quick, test) = (word("check"), word("test"));
            if !tools.iter().any(|t| t.test.is_some()) && test.is_some() {
                tools.insert(0, Tool { dir: String::new(), quick: tools.first().and_then(|t| t.quick.clone()).or(quick), test });
            } else {
                rest.extend(quick.into_iter().chain(test));
            }
        }
        let gate = Regex::new(r"^((scripts|bin|checks)/(gate|ci|check|run|verify)(\.sh)?|check\.sh)$").unwrap();
        rest.extend(self.files.iter().filter(|f| gate.is_match(f)).cloned());
        let others = tools.iter().skip(1).flat_map(|t| t.quick.iter().chain(&t.test).cloned());
        let rest = others.chain(rest).collect();
        tools.truncate(1);
        (tools, rest)
    }

    /// By their names: how many files of each kind, and the patterns that cover them.
    fn risky(&self) -> BTreeMap<&'static str, (usize, Vec<String>)> {
        let kinds = [
            ("one_way_migration", r"(^|/)(migrations?|migrate)/|(^|/)(structure|schema)\.sql$|(^|/)schema\.(rb|prisma)$|\.sql$"),
            ("login", r"(^|[/_.-])(auth|authn|authz|oauth|login|session|sessions|password|passwd|credentials?|permissions?|identity|secrets?|token|tokens|keys?|crypto|acl|policy)([/_.-]|$)|/middleware/"),
            ("money", r"(^|[/_.-])(payments?|payouts?|billing|stripe|refunds?|invoices?|checkout|subscriptions?|pricing|charges?|wallet|ledger|balances?|transactions?|orders?)([/_.-]|$)"),
            ("deletes", r"(^|[/_.-])(delete|deleter|erase|erasure|eraser|purge|wipe|gc|cleanup|prune|destroy)([/_.-]|$)"),
            ("guard", r"^\.github/workflows/|^\.githooks/|^\.husky/|^(scripts|bin|ops|deploy)/.*(deploy|release|publish|gate|install)|^gate\.json$|^checks/|(^|/)Dockerfile$|^\.gitlab-ci"),
        ];
        let not = Regex::new(r"(?i)\.(md|mdx|txt|png|svg|jpg|snap|jsonl|lock)$|(^|/)(docs?|tests?|spec|__tests__|e2e|fixtures?|testdata|vendor|third_party|node_modules)/|[._](test|spec)\.|_test\.|(^|/)test_").unwrap();
        let mut found = BTreeMap::new();
        for (kind, rule) in kinds {
            let rule = Regex::new(&format!("(?i){rule}")).unwrap();
            let (mut count, mut paths) = (0, Vec::<String>::new());
            for file in self.files.iter().filter(|f| !not.is_match(f)) {
                let Some(hit) = rule.find(file) else { continue };
                count += 1;
                if paths.iter().any(|p| p.strip_suffix("**").is_some_and(|dir| file.starts_with(dir))) {
                    continue;
                }
                let end = file[..hit.end()].trim_end_matches('/').len();
                let path = file[end..].find('/').map_or_else(|| file.clone(), |i| format!("{}/**", &file[..end + i]));
                let path = path.replace(['[', ']', '{', '}', '\\'], "?");
                // `[id]` and `[name]` are the same here, and the setting refuses a word that stands already.
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
            if count > 0 {
                found.insert(kind, (count, paths));
            }
        }
        found
    }
}

/// How many tests an output says ran. None: it does not say.
fn count(out: &str) -> Option<(u64, &'static str)> {
    let tests = Regex::new(r"^(?:test result:.*?(\d+) passed|[#ℹ] pass (\d+)|Ran (\d+) tests?|(\d+) examples?,|(\d+) passing|Tests:? .*?(\d+) passed|=*\s*(?:\d+ [a-z]+, )*(\d+) passed)").unwrap();
    let none = Regex::new(r"no tests ran|No tests? files? found|\[no test files\]|no tests to run").unwrap();
    let (mut sum, mut packages, mut nothing) = (None, 0, false);
    for line in out.lines() {
        let line = line.trim();
        if let Some(n) = tests.captures(line).and_then(|c| c.iter().skip(1).flatten().next()).and_then(|m| m.as_str().parse::<u64>().ok()) {
            sum = Some(sum.unwrap_or(0) + n);
        } else if none.is_match(line) {
            nothing = true;
        } else if line.starts_with("ok ") && line.split_whitespace().count() > 2 {
            packages += 1;
        }
    }
    match sum {
        Some(n) => Some((n, "tests")),
        None if packages > 0 => Some((packages, "packages with tests")),
        None => nothing.then_some((0, "tests")),
    }
}

impl Tried {
    fn words(&self) -> String {
        let how = match (self.end, self.job.as_ref()) {
            (End::Passed, _) => "passed",
            (End::Red, _) => "FAILED",
            (End::Empty, _) => "ran NO TEST",
            (End::Late, _) => "did NOT END",
            (End::NotRun, _) => return format!("NOT RUN ({})", self.said),
        };
        let took = if self.seconds < 9.95 { format!("{:.1} s", self.seconds) } else { format!("{:.0} s", self.seconds) };
        let mut said = format!("{how}, {took}");
        // Of a red one the count may be of those that passed.
        if let Some(count) = self.count.as_ref().filter(|_| self.end != End::Red) {
            said += &format!(", {count}");
        }
        if let Some(job) = &self.job {
            said += &format!(" ({job})");
        }
        if self.end != End::Passed && !self.said.is_empty() {
            said += &format!(" ({})", self.said);
        }
        said
    }
}

impl Setup {
    fn flag(&self, name: &str) -> Option<&str> {
        opt(&self.flags, name)
    }

    fn land_file(&self, end: &str) -> PathBuf {
        self.fleet_home.join(fleetd_land::desk::DIR).join(format!("{}.{end}", self.name))
    }

    fn land_engine_hint(&self, kept: bool) -> Option<String> {
        let global = self.fleet_home.join("_global");
        let dir = fleetd_release::units::user_unit_dir_for(Some(&global))?;
        land_engine_hint_in(&dir, &self.land_file("jsonl"), &self.name, kept)
    }

    fn git(&self, args: &[&str]) -> Option<String> {
        let ran = trunk_git(&self.root, args, false);
        ran.ok().then(|| ran.out.trim().to_owned()).filter(|out| !out.is_empty())
    }

    fn own(&self, program: &str) -> PathBuf {
        let release = || Some(Path::new(&fleetd_infra::proc::own_program().ok()?).with_file_name("").join("../entry-points")); // fail-open-allow: the one on PATH then
        self.programs.clone().or_else(release).map(|dir| dir.join(program)).filter(|p| p.exists()).unwrap_or_else(|| program.into())
    }

    /// The release's own `fleet` or `fab`. Registration and settings need the caller's terminal
    /// for identity. Local setup does not, and must not ask a question in captured output.
    fn call(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let input = if program == "fab" && args.first() == Some(&"init-local") { Stdio::null() } else { Stdio::inherit() };
        let out = Command::new(self.own(program)).args(args).stdin(input).output().map_err(|e| format!("{program}: {e}"))?;
        let said = [out.stdout, out.stderr].map(|b| String::from_utf8_lossy(&b).trim().to_owned()).into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
        if out.status.success() { Ok(said) } else { Err(said) }
    }

    /// Main as this folder last fetched it: what was declared or said, else the remote's own word, else the one there is.
    fn main(&self, remote: Option<&str>, trunk: Option<&str>) -> Result<Main, String> {
        let names: Vec<String> = self.git(&["remote"]).unwrap_or_default().split_whitespace().map(str::to_owned).collect();
        let held = self.git(&["config", "--local", "--get", REMOTE]).filter(|r| names.contains(r));
        let remote = match remote.map(str::to_owned).or(held) {
            Some(r) if r == "." || names.contains(&r) => r,
            Some(r) => return Err(format!("there is no remote {r} here, only: {}", names.join(", "))),
            None if names.iter().any(|n| n == "origin") => "origin".into(),
            None if names.len() == 1 => names[0].clone(),
            None if names.is_empty() => ".".into(),
            None => return Err(format!("it has {} remotes ({}) and none is origin. Next: the same with --remote NAME", names.len(), names.join(", "))),
        };
        let at = |branch: &str| if remote == "." { format!("refs/heads/{branch}") } else { format!("refs/remotes/{remote}/{branch}") };
        let there = |branch: &str| self.git(&["rev-parse", "-q", "--verify", &format!("{}^{{commit}}", at(branch))]);
        let short = |r: &str| r.strip_prefix("refs/heads/").unwrap_or(r).to_owned();
        let head = || self.git(&["symbolic-ref", "-q", &format!("refs/remotes/{remote}/HEAD")]).and_then(|h| h.strip_prefix(&format!("refs/remotes/{remote}/")).map(str::to_owned));
        let only = || match ["main", "master"].map(|b| there(b).map(|_| b.to_owned())) {
            [Some(b), None] | [None, Some(b)] => Some(b),
            _ => None,
        };
        let local = || (remote == ".").then(|| self.git(&["symbolic-ref", "-q", "--short", "HEAD"])).flatten();
        let branch = trunk.map(short).or_else(|| self.git(&["config", "--local", "--get", REF]).map(|r| short(&r))).or_else(head).or_else(only).or_else(local);
        let branch = branch.ok_or_else(|| format!("which branch of {remote} is main is not clear. Next: the same with --trunk refs/heads/BRANCH"))?;
        let sha = there(&branch).ok_or_else(|| format!("{} is not here. Next: git -C {} fetch {remote}", at(&branch), quote(&self.root.display().to_string())))?;
        let age = self.git(&["log", "-1", "--format=%cr", &sha]).unwrap_or_default();
        Ok(Main { remote, branch, sha, age })
    }

    /// Whether fab has a node beside this machine that takes work.
    fn nodes(&self) -> bool {
        let mut fab = Command::new("fab");
        fab.args(["nodes", "--json"]).env("PATH", &self.door_path);
        // fail-open-allow: no answer is no node, and then the command runs here
        let Ok(out) = fleetd_infra::child::bounded(&mut fab, None, Duration::from_secs(20)) else { return false };
        let rows: Vec<Value> = serde_json::from_slice(&out.out).unwrap_or_default();
        out.ok() && rows.iter().any(|r| r["up"] == true && r["hold"].is_null() && r["host"] != "local")
    }

    /// The command as the door runs it: as a job on exactly the commit the door names, where fab has nodes.
    fn on_fab(&self, command: &str, more: &str) -> String {
        format!("fab test --repo {} --ref \"$LAND_HEAD\" {more}-- bash -c {}", quote(&self.root.display().to_string()), quote(command))
    }

    /// The command that [Self::on_fab] was given, of words that add wrote with it.
    fn off_fab(&self, set: &str) -> String {
        let Some(said) = set.strip_prefix(self.on_fab("", "").trim_end_matches('\'')) else { return set.to_owned() };
        let inner = said.strip_prefix('\'').and_then(|s| s.strip_suffix('\''));
        let ways = [Some(said.to_owned()), inner.map(|s| s.replace(r#"'"'"'"#, "'")), inner.map(|s| s.replace(r"'\''", "'"))];
        ways.into_iter().flatten().find(|way| quote(way) == said).unwrap_or_else(|| set.to_owned())
    }

    /// Runs a command once on main: in a copy without a .git, as the door does.
    fn run(&self, main: &Main, command: &str, wall: Duration) -> Result<(Option<i32>, String), String> {
        static COPIES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let copy = std::env::temp_dir().join(format!("fleet-project-{}-{}-{}", std::process::id(), (now() * 1e3) as u64, COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        let index = copy.with_extension("index");
        std::fs::create_dir_all(&copy).map_err(|e| format!("{}: {e}", copy.display()))?;
        let ran = (|| {
            let mut out = Command::new("git");
            out.arg("-C").arg(&self.root).arg("--work-tree").arg(&copy).args(["checkout", "-f", &main.sha, "--", "."]).env("GIT_INDEX_FILE", &index).env("GIT_CONFIG_GLOBAL", "/dev/null");
            let out = fleetd_infra::child::bounded(&mut out, None, Duration::from_secs(120)).map_err(|e| e.to_string())?;
            if !out.ok() {
                return Err(format!("no clean copy: {}", out.err_text().trim()));
            }
            let mut bash = Command::new("bash");
            bash.args(["-c", command]).current_dir(&copy).env("PATH", &self.door_path).env("LAND_BASE", &main.sha).env("LAND_HEAD", &main.sha);
            for name in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX"] {
                bash.env_remove(name);
            }
            let out = fleetd_infra::child::capped(&mut bash, None, wall, 16 << 20).map_err(|e| e.to_string())?;
            let said = format!("{}\n{}", out.out_text(), out.err_text());
            Ok((out.finished().then(|| out.code()).flatten(), said))
        })();
        drop(std::fs::remove_dir_all(&copy)); // fail-open-allow: a copy that stays is in the temporary folder
        drop(std::fs::remove_file(&index)); // fail-open-allow: the same
        ran
    }

    fn try_on(&self, main: &Main, what: &str, command: &str, is_test: bool) -> Tried {
        let kept = self.land_file("tried");
        // fail-open-allow: what was tried before only saves time
        let mut book: Map<String, Value> = std::fs::read(&kept).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default();
        book.retain(|_, row| row["at"].as_f64().is_some_and(|at| now() - at < KEPT_S));
        let key = format!("{} {command}", main.sha);
        if let Some(row) = book.get(&key) {
            let text = |k: &str| row[k].as_str().map(str::to_owned);
            return Tried { command: command.into(), end: End::Passed, seconds: row["seconds"].as_f64().unwrap_or(0.0), count: text("count"), said: String::new(), job: text("job") };
        }
        say(&format!("Trying the {what} on your main, in a clean copy (ten minutes at most): {command}"));
        let began = Instant::now();
        let mut tried = Tried { command: command.into(), end: End::NotRun, seconds: 0.0, count: None, said: String::new(), job: None };
        let mut ran = Ok((None, String::new()));
        let by_fab = !command.trim_start().starts_with("fab ") && self.nodes();
        if by_fab {
            ran = self.run(main, &self.on_fab(command, "--wall-min 10 --cancel-on-exit "), WALL + QUEUE);
            let footer = Regex::new(r"(?m)^fab: exit=\d+ .*id=(job_\w+)").unwrap();
            tried.job = ran.as_ref().ok().and_then(|(_, out)| footer.captures(out)).map(|c| c[1].to_owned()); // fail-open-allow: without a job it runs here
            if tried.job.is_none() {
                say("  fab gave no answer, so it runs on this machine");
            }
        }
        if tried.job.is_none() {
            ran = self.run(main, command, WALL);
        }
        tried.seconds = began.elapsed().as_secs_f64();
        let out = match ran {
            Err(why) => {
                tried.said = why;
                return tried;
            }
            Ok((code, out)) => {
                tried.end = match code {
                    Some(0) => End::Passed,
                    // The shell found no such command, or could not start it: no test said anything.
                    Some(126 | 127) => End::NotRun,
                    Some(_) => End::Red,
                    None => End::Late,
                };
                out
            }
        };
        let out = Regex::new(r"\x1b\[[0-9;]*[A-Za-z]").unwrap().replace_all(&out, "").into_owned();
        if tried.end != End::Passed {
            tried.said = fleetd_land::spoken(&out);
        }
        if is_test {
            let n = count(&out);
            tried.count = n.map(|(n, unit)| format!("{n} {}", if n == 1 { unit.replace("tests", "test").replace("packages", "package") } else { unit.to_owned() }));
            if tried.end == End::Passed && n.is_some_and(|(n, _)| n == 0) {
                tried.end = End::Empty;
            }
        }
        // Only a pass is kept: whoever asks again after a red has mended something.
        if tried.end == End::Passed {
            book.insert(key, json!({"at": now(), "seconds": tried.seconds, "count": tried.count, "job": tried.job}));
            drop(kept.parent().map(std::fs::create_dir_all)); // fail-open-allow: it runs again then
            drop(std::fs::write(&kept, Value::Object(book).to_string())); // fail-open-allow: the same
        }
        say(&format!("  {}", tried.words()));
        tried
    }

    /// The command for one of the two questions: what is said by a flag, else what was asked for before (`stood`, and whether
    /// it holds as it is), else what was found; each one tried first. None: no such check.
    fn command(&self, main: &Main, flag: &str, stood: Option<&(String, bool)>, found: Option<&String>, question: &dyn Fn(Option<&Tried>) -> String, (ask, behind): (bool, bool)) -> Result<Option<Tried>, String> {
        let is_test = flag == "--test";
        // Behind main a red test stops nobody, and the engine blames nobody for a red that is there without him too.
        let good = |t: &Tried| t.end == End::Passed || is_test && behind && t.end == End::Red;
        let what = if is_test { "test" } else { "quick check" };
        if let Some(said) = self.flag(flag) {
            if is_no(said) {
                return Ok(None);
            }
            let tried = self.try_on(main, what, said, is_test);
            if !good(&tried) && !has(&self.flags, "--even-red") {
                return Err(format!("the {what} {said:?} on your main as it is: {}. It would stop every change, so nothing was written. Next: mend it, name another with {flag}, or take it all the same with --even-red", tried.words()));
            }
            return Ok(Some(tried));
        }
        let found = if stood.is_some_and(|(said, _)| is_no(said)) { None } else { stood.map(|(said, _)| said).or(found) };
        let mut tried = found.map(|command| self.try_on(main, what, command, is_test));
        if ask {
            loop {
                let fine = tried.as_ref().is_some_and(good);
                let said = asked(&question(tried.as_ref()), if fine { "use it" } else { "none" })?;
                if said.is_empty() && fine || is_yes(&said) && tried.is_some() {
                    return Ok(tried);
                }
                if said.is_empty() || is_no(&said) || is_yes(&said) {
                    return Ok(None);
                }
                tried = Some(self.try_on(main, what, &said, is_test));
            }
        }
        if let Some(t) = tried.as_ref().filter(|t| !good(t)) {
            if stood.is_some_and(|(_, holds)| *holds) {
                say(&format!("  It stays, for somebody set it; as main is, it stops every change. To change it: {flag} COMMAND, or {flag} none"));
                return Ok(tried);
            }
            say(&format!("  NOT TAKEN: your main as it is does not pass it, so it would stop every change. To take it all the same: {flag} {} --even-red", quote(&t.command)));
        }
        Ok(tried.filter(good))
    }

    /// Where the tests are to run. A project that landed here before, or was told how, stays as it is without a word.
    fn tests(&self) -> Result<Tests, String> {
        let book = self.book().unwrap_or_default();
        let wish = &book["wish"];
        let open = wish["done"] == false;
        let kept = book["engine"] == keeper::BY_FLEETD;
        let named = self.words("fleet", ON)?.contains(&self.name);
        // A row, or a file that names the project: somebody wrote down how it lands, and runs its engine himself.
        let row = self.words("fleet", fleetd_land::project::PROJECTS)?.iter().any(|r| r.split('=').next().is_some_and(|n| n.trim() == self.name)) || self.land_file("json").exists();
        let new_ones = || Ok::<_, String>(self.lookup("fleet", NEW)? == "behind");
        let keep = self.keep()?;
        match self.flag("--tests") {
            Some("behind") if keep => Err(format!("people keep main of {}, and an engine that runs tests behind main puts changes there itself. Next: the same without --tests, or with --main land", self.name)),
            Some("behind" | "before") if row => Err(format!("{} has settings of its own for its landing engine (its row in {}, or {}), so --tests changes nothing here", self.name, fleetd_land::project::PROJECTS, self.land_file("json").display())),
            Some("behind") => Ok(if kept && named && !open { Tests::Stay(true) } else { Tests::Behind }),
            Some("before") => Ok(Tests::Before),
            Some(said) => Err(format!("--tests says where the tests run, behind main or before it, and {said:?} is neither. Next: --tests behind, or --tests before")),
            None if row => Ok(Tests::Stay(false)),
            // The tests run before the branch goes up, and no engine stands for it.
            None if keep => Ok(Tests::Before),
            None if open && wish["tests"] == "before" => Ok(Tests::Before),
            None if open && wish["tests"] == "behind" => Ok(if wish["by"] != NEW || new_ones()? { Tests::Behind } else { Tests::Before }),
            None if named => Ok(Tests::Stay(kept)),
            None => {
                let first = !self.land_file("added").exists() && !self.land_file("jsonl").exists() && self.setting(GATE).is_none();
                Ok(if first && new_ones()? { Tests::Behind } else { Tests::Stay(false) })
            }
        }
    }

    /// Whether people keep main from this add on.
    fn keep(&self) -> Result<bool, String> {
        match self.flag("--main") {
            Some("keep") => Ok(true),
            Some("land") => Ok(false),
            Some(said) => Err(format!("--main says who puts changes on main, and {said:?} says nothing of it. Next: --main keep, where people merge there, or --main land, where Fleet does")),
            // Resume protection, never an unfinished request to remove it.
            None if self.book().is_some_and(|b| b["wish"]["done"] == false && b["wish"]["main"] == "keep") => Ok(true),
            None => Ok(self.lookup("fab", MAIN)? == "keep"),
        }
    }

    /// Before anything else is set: from then on nothing of Fleet moves main, or all that is set after it may.
    fn write_keep(&self, book: &mut Value, keep: bool) -> Result<(), String> {
        let stands = self.setting(MAIN).as_deref() == Some("keep");
        if keep == stands {
            return Ok(());
        }
        let because = "fleet projects add --main";
        let ends = ["--because", because, "--project", &self.name];
        if !keep {
            self.call("fab", &[&["settings", "revert", MAIN, "--default"][..], &ends].concat())?;
            book["settings"].as_object_mut().and_then(|set| set.remove(MAIN));
            return self.write_book(book);
        }
        let before = book["settings"].clone();
        book["settings"][MAIN] = json!("keep");
        self.write_book(book)?;
        if let Err(why) = self.call("fab", &[&["settings", "set", MAIN, "keep"][..], &ends].concat()) {
            book["settings"] = before;
            self.write_book(book)?;
            return Err(why);
        }
        Ok(())
    }

    fn caller_seat(&self) -> Option<String> {
        self.caller_seat_in(std::env::var("FLEET_CHAT_NAME").ok().as_deref())
    }

    fn caller_seat_in(&self, raw: Option<&str>) -> Option<String> {
        let raw = raw.filter(|v| !v.is_empty())?;
        let global = self.fleet_home.join("_global");
        Some(fleetd_seats::record::current_name(&global, &global.join("fleetd-front"), raw.to_owned()))
    }

    /// What is asked of the project now, written down before the first step so that the next add goes on with it after a
    /// refusal or a stop: where the tests run and who said so, and the commands that somebody named. What is named anew
    /// takes the place of what was asked before. `done` turns true with the last step.
    fn wish(&self, before: &Value, tests: Tests, (test, quick): (&Value, &Value)) -> Value {
        let open = before["done"] == false;
        let by = match self.flag("--tests") {
            Some(_) => json!(self.caller_seat()
                .or_else(|| std::env::var("USER").ok().filter(|v| !v.is_empty()))
                .unwrap_or_else(|| "a person".into())),
            None if open && !before["by"].is_null() => before["by"].clone(),
            None => json!(NEW),
        };
        let tests = match tests {
            Tests::Behind | Tests::Stay(true) => json!("behind"),
            Tests::Before => json!("before"),
            Tests::Stay(false) => Value::Null,
        };
        let even_red = has(&self.flags, "--even-red") || self.flag("--test").is_none() && before["even_red"] == true;
        json!({"tests": tests, "by": by, "test": test, "quick": quick, "even_red": even_red, "done": false})
    }

    /// Whether a job of this project runs, after setting Fab up on this machine where that was missing.
    fn jobs_run(&self, main: &Main) -> Result<(), String> {
        let root = self.root.display().to_string();
        let job = || {
            let mut fab = Command::new(self.own("fab"));
            fab.args(["test", "--repo", &root, "--ref", &main.sha, "--wall-min", "2", "--cancel-on-exit", "--", "true"]).current_dir(&self.root);
            let ran = fleetd_infra::child::bounded(&mut fab, None, FIRST_JOB).map_err(|e| e.to_string())?;
            if ran.ok() { Ok(()) } else { Err(format!("{}{}", ran.out_text(), ran.err_text()).trim().to_owned()) }
        };
        if job().is_ok() {
            return Ok(());
        }
        match self.call("fab", &["init-local", "--project", &self.name]) {
            Ok(set_up) => {
                // On first use this includes the machine plan and how to opt in later.
                for line in set_up.lines() {
                    say(&format!("  {line}"));
                }
                job()
            }
            // Another add at this moment may be setting it up.
            Err(why) => (0..3).any(|_| (std::thread::sleep(INIT_RETRY), job().is_ok()).1).then_some(()).ok_or(why),
        }
    }

    /// Puts the project's changes to an engine that fleetd keeps. Whatever stops it leaves tests before main.
    fn go_behind(&self, book: &mut Value, because: &str) -> Result<(), String> {
        book["engine"] = json!(keeper::BY_FLEETD);
        self.write_book(book)?;
        // The setting refuses a name it has already, so after a stop it is not added again.
        let mut went = if self.words("fleet", ON)?.contains(&self.name) { Ok(()) } else { self.call("fleet", &["settings", "set", ON, "--add", &self.name, "--because", because]).map(drop) };
        if went.is_ok() {
            let since = Instant::now();
            while !keeper::stands(&self.fleet_home, &self.name) {
                if since.elapsed() > STANDS {
                    went = Err(keeper::comes_back(&self.fleet_home, &self.name).unwrap_or_default());
                    break;
                }
                std::thread::sleep(ENGINE_POLL);
            }
        }
        if went.is_err() {
            self.go_before(book, because)?;
        }
        went
    }

    /// Takes the project from its engine, and waits until that has let go of the log.
    fn go_before(&self, book: &mut Value, because: &str) -> Result<(), String> {
        if self.words("fleet", ON)?.contains(&self.name) {
            self.call("fleet", &["settings", "set", ON, "--drop", &self.name, "--because", because])?;
        }
        let since = Instant::now();
        while keeper::keeps(&self.fleet_home, &self.name) && keeper::stands(&self.fleet_home, &self.name) {
            if since.elapsed() > STANDS * 3 {
                return Err(format!("its engine still stands. Next: fleet-land stop {}, then the same again", quote(&self.name)));
            }
            std::thread::sleep(ENGINE_POLL);
        }
        book["engine"] = Value::Null;
        self.write_book(book)
    }

    fn setting(&self, key: &str) -> Option<String> {
        // fail-open-allow: a file that does not read is refused by the writer below, in its own words
        let doc: Value = serde_json::from_slice(&std::fs::read(self.fab_home.join(&self.name).join("settings.json")).ok()?).ok()?;
        doc[key].as_str().filter(|v| !v.trim().is_empty()).map(str::to_owned)
    }

    fn lookup(&self, product: &str, key: &str) -> Result<Value, String> {
        use fleetd_store::settings::{catalog::Catalog, products::Product};
        let global = self.fleet_home.join("_global");
        match product {
            "fab" => Product::fab(&self.fab_home, Some(&global), Catalog::shipped_fab_arc()).lookup_strict(key, Some(&self.name)),
            _ => Product::fleet(&global, Some(&self.fab_home), Catalog::shipped_fleet_arc()).lookup_strict(key, None),
        }
        .map_err(|why| format!("{key} does not read, so nothing was changed: {why}"))
    }

    fn words(&self, product: &str, key: &str) -> Result<Vec<String>, String> {
        serde_json::from_value(self.lookup(product, key)?).map_err(|e| format!("{key} does not read, so nothing was changed: {e}"))
    }

    fn book(&self) -> Option<Value> {
        // fail-open-allow: without the book forget takes back what every add wrote, and says so
        serde_json::from_slice(&std::fs::read(self.land_file("added")).ok()?).ok()
    }

    fn write_book(&self, book: &Value) -> Result<(), String> {
        let path = self.land_file("added");
        path.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(|e| format!("{}: {e}", path.display()))?;
        fleetd_infra::fs::replace_atomic(&path, format!("{book}\n").as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 }).map_err(|e| format!("{}: {e:?}", path.display()))
    }

    /// What an add goes by: it writes only where all of this is as it was when it looked.
    fn seen(&self) -> Result<(Tests, Value), String> {
        Ok((self.tests()?, json!([self.book(), self.setting(GATE), self.setting(QUICK), self.setting(MAIN)])))
    }

    /// One add or forget of a project at a time: a second one goes on from where the first one ended.
    fn alone(&self) -> Result<fleetd_infra::fs::LockGuard, String> {
        use fleetd_infra::fs::LockGuard;
        let path = self.land_file("added.lock");
        path.parent().map_or(Ok(()), std::fs::create_dir_all).map_err(|e| format!("{}: {e}", path.display()))?;
        LockGuard::try_exclusive(&path).or_else(|e| {
            if e.kind() == std::io::ErrorKind::WouldBlock {
                say("Another add or forget of it is at work: this one goes on when that has ended");
                return LockGuard::exclusive_until(&path, Instant::now() + OTHER, Duration::from_millis(500));
            }
            Err(e)
        }).map_err(|e| format!("{}: {e}. Nothing was written", path.display()))
    }

    fn set_git(&self, key: &str, value: Option<&str>) -> Result<(), String> {
        let ran = trunk_git(&self.root, &value.map_or_else(|| vec!["config", "--local", "--unset-all", key], |v| vec!["config", "--local", key, v]), false);
        // 5: there is no such key.
        if ran.ok() || value.is_none() && ran.code == 5 { Ok(()) } else { Err(format!("git config {key}: {}", ran.err.trim())) }
    }

    fn add(&self) -> Result<(), String> {
        let (apply, root) = (has(&self.flags, "--apply"), self.root.display().to_string());
        let ask = !apply && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        // Who waits for nobody's answer has the project to himself from the first look on. A question holds no other add up.
        let alone = apply.then(|| self.alone()).transpose()?;
        let seen = self.seen()?;
        let tests = seen.0;
        let behind = matches!(tests, Tests::Behind | Tests::Stay(true));
        let mut main = self.main(self.flag("--remote"), self.flag("--trunk"))?;
        let address = self.git(&["remote", "get-url", &main.remote]).map_or_else(String::new, |u| format!("{}, ", fleetd_land::right::http_clean_url(&u).unwrap_or(u)));
        say(&format!("{} in {root}: main is {} at {} ({}{}, {})", self.name, main.branch, main.remote, address, &main.sha[..main.sha.len().min(9)], main.age));
        // Said once, near the start, and only where it is true: a folder on a Windows drive under WSL. Off WSL or off such
        // a drive there is nothing to say, and the add goes on the same whatever this says.
        if let Some(line) = slow_windows_folder(&proc_version(), &self.root) {
            say(&line);
        }
        if ask {
            say("Press Enter to take the answer in brackets, or type your own. To have no such check, type none.");
            while self.flag("--remote").is_none() || self.flag("--trunk").is_none() {
                let said = asked(&format!("Finished changes go to {} at {}. Right?", main.branch, main.remote), "yes")?;
                if said.is_empty() || is_yes(&said) {
                    break;
                }
                let mut words = said.split_whitespace().filter(|w| *w != "at");
                let (branch, remote) = (words.next(), words.next());
                match self.main(remote.or(Some(&main.remote)), branch.filter(|b| !is_no(b))) {
                    Ok(other) if !is_no(&said) => main = other,
                    Ok(_) => say("Then say where: BRANCH at REMOTE, for example: develop at origin"),
                    Err(why) => say(&why),
                }
            }
        }
        let tree = trunk_git(&self.root, &["-c", "core.quotePath=false", "ls-tree", "-r", "--name-only", &main.sha], true);
        if !tree.ok() {
            return Err(format!("the files of main do not read: {}", tree.err.trim()));
        }
        let tree = Tree { root: &self.root, sha: &main.sha, files: tree.out.lines().map(str::to_owned).collect() };
        let (tools, rest) = tree.tools();
        let top = tools.first();
        // What somebody set by hand or asked for by name stands where the found one would. So does one that add wrote, for
        // who only says where the tests run. One that is red holds where it stopped changes before, not where it is to begin to.
        let book = self.book().unwrap_or_default();
        let stands = matches!(tests, Tests::Stay(_));
        let stood = |key: &str, word: &str| {
            let set = self.setting(key);
            if let Some(set) = set.as_ref().filter(|set| book["settings"][key] != **set) {
                return Some((set.clone(), true));
            }
            let holds = set.is_some() && stands || book["wish"]["even_red"] == true;
            let named = book["wish"][word].as_str().map(str::to_owned);
            named.or_else(|| set.filter(|_| self.flag("--tests").is_some()).map(|set| self.off_fab(&set))).map(|command| (command, holds))
        };
        let (gate, quick) = (stood(GATE, "test"), stood(QUICK, "quick"));
        let test_of = |t: Option<&Tried>| match t {
            Some(t) if behind && t.end == End::Red => format!("Which command tells you the project still works? I ran {} on your main: {}. That stops no change, for your tests run behind main, and no change goes out for it until it has been green.", t.command, t.words()),
            Some(t) if t.end != End::Passed => format!("Which command tells you the project still works? I ran {} on your main: {}. As it is it would stop every change; type yes to take it all the same.", t.command, t.words()),
            Some(t) => format!("Which command tells you the project still works? I ran {} on your main: {}.", t.command, t.words()),
            None => "Which command tells you the project still works? I found none.".into(),
        };
        let quick_of = |t: Option<&Tried>| match t {
            Some(t) => format!("Is there a faster command that finds a broken build? I found {}: {}.", t.command, t.words()),
            None => "Is there a faster command that finds a broken build? I found none.".into(),
        };
        let test = self.command(&main, "--test", gate.as_ref(), top.and_then(|t| t.test.as_ref()), &test_of, (ask, behind))?;
        let fast = self.command(&main, "--quick", quick.as_ref(), top.and_then(|t| t.quick.as_ref()), &quick_of, (ask, behind))?;
        // What somebody named, by a flag or at the question. Null: what is found may stand.
        let named = |flag: &str, word: &str, got: &Option<Tried>, found: Option<&String>| {
            let got = got.as_ref().map(|t| &t.command);
            if self.flag(flag).is_none() && !ask { book["wish"][word].clone() } else if got == found { Value::Null } else { json!(got.map_or("none", |c| c)) }
        };
        let asked_for = (named("--test", "test", &test, top.and_then(|t| t.test.as_ref())), named("--quick", "quick", &fast, top.and_then(|t| t.quick.as_ref())));

        let found = tree.risky();
        let all: Vec<String> = found.iter().flat_map(|(kind, (_, paths))| paths.iter().map(move |p| format!("{kind}={p}"))).collect();
        let named: Vec<String> = ["one_way_migration", "money", "login", "deletes", "guard"].iter().filter_map(|kind| {
            let (n, paths) = found.get(kind)?;
            let about = match *kind {
                "one_way_migration" => "that change the database",
                "money" => "about money",
                "login" => "about logins and keys",
                "deletes" => "that delete things",
                _ => "that build, check or release",
            };
            Some(format!("{n} {about} ({}{})", paths.iter().take(2).cloned().collect::<Vec<_>>().join(", "), if paths.len() > 2 { ", ..." } else { "" }))
        }).collect();
        let named = if named.is_empty() { "none".into() } else { named.join(", ") };
        let risky_said = match self.flag("--risky") {
            Some(said) => said.to_owned(),
            None if ask => {
                let words = if all.is_empty() { "By their names I found none.".into() } else { format!("By their names I found {named}. I may have missed some.") };
                asked(&format!("{RISKY_PROMPT} {words}"), if all.is_empty() { "none" } else { "these" })?
            }
            None => "found".into(),
        };
        let risky = if risky_said.is_empty() || risky_said == "found" || risky_said == "these" || is_yes(&risky_said) {
            all
        } else if is_no(&risky_said) {
            Vec::new()
        } else {
            risky_said.split([',', ' ']).filter(|p| !p.is_empty()).map(|p| if p.contains('=') { p.to_owned() } else { format!("guard={}{}", p.trim_end_matches('/'), if p.ends_with('/') { "/**" } else { "" }) }).collect()
        };
        for path in &risky {
            let (kind, path) = path.split_once('=').unwrap_or_default();
            serde_json::from_value::<BTreeMap<fleetd_land::kinds::Danger, Vec<fleetd_land::danger::Pattern>>>(json!({kind: [path]})).map_err(|e| format!("{path}: {e}"))?;
        }

        let public = self.public(&main);
        let yes = match (&public, self.flag("--public")) {
            (None, _) => false,
            (Some(_), Some(said)) => is_yes(said),
            (Some(_), None) if ask => is_yes(&asked("Everybody can read this repository. May changes that pass go there without asking you each time?", "no")?),
            _ => false,
        };

        let shown = |t: &Option<Tried>, none: &str| t.as_ref().map_or_else(|| none.to_owned(), |t| format!("{}   {}", t.command, t.words()));
        say("");
        let keep = self.keep()?;
        say(&format!("  Main:         {} at {}{}", main.branch, main.remote, if keep { ", kept by people: a finished change goes there as a branch of its own, and a person merges it" } else { "" }));
        say(&format!("  Test:         {}", shown(&test, "none, so no tests will run")));
        say(&format!("  Quick check:  {}", shown(&fast, "none")));
        if test.is_some() && (behind || !self.words("fleet", ON)?.contains(&self.name)) {
            say(&format!("  Tests run:    {}", if behind { "behind main: a change lands after the quick check, and one that breaks a test goes out again by itself" } else if keep { "before a branch goes up" } else { "before main: a change waits for them" }));
        }
        say(&format!("  Flagged:      {}", if risky.is_empty() { "none".into() } else if self.flag("--risky").is_some() || ask { risky.join(", ").chars().take(400).collect() } else { format!("{named}; found by their names, some may be missing") }));
        if !risky.is_empty() {
            say("                by default (flag) a change of these lands, stands in your Work veto list (one press takes it out), and asks another model family to read it; to wait for a reader first, set land.dangers_mode to read_first");
        }
        if public.is_some() {
            say(&format!("  Public:       everybody can read it; changes go there {}", if yes { "without asking you" } else { "only after your yes" }));
        }
        if let Some(line) = self.land_engine_hint(keep).filter(|_| !behind) {
            say(&format!("  {line}"));
        }
        let ran = |c: &String| [&test, &fast].iter().any(|t| t.as_ref().is_some_and(|t| t.command == *c));
        let rest: Vec<String> = rest.into_iter().filter(|c| !ran(c)).collect();
        if !rest.is_empty() {
            let more = if rest.len() > 6 { format!(" and {} more", rest.len() - 6) } else { String::new() };
            say(&format!("  Not run:      {}{more}", rest.iter().take(6).cloned().collect::<Vec<_>>().join("; ")));
        }
        if !apply && !ask {
            let one = |t: &Option<Tried>| t.as_ref().map_or("none".into(), |t| quote(&t.command));
            let look = self.flag("--risky").map_or_else(|| if risky.is_empty() { "none".into() } else { "found".into() }, quote);
            let public = public.map_or(String::new(), |_| format!(" --public {}", if yes { "yes" } else { "no" }));
            let red = if has(&self.flags, "--even-red") { " --even-red" } else { "" };
            let run: String = ["--main", "--tests"].iter().filter_map(|flag| Some(format!(" {flag} {}", self.flag(flag)?))).collect();
            say("\nNothing is written yet. To take this:");
            say(&format!("  fleet projects add {} --name {} --remote {} --trunk refs/heads/{} --test {} --quick {} --risky {look}{public}{run}{red} --apply", quote(&root), quote(&self.name), quote(&main.remote), quote(&main.branch), one(&test), one(&fast)));
            return Ok(());
        }
        if ask && !matches!(asked("Write this?", "yes")?.as_str(), said if said.is_empty() || is_yes(said)) {
            return Err("nothing was written".into());
        }
        let _alone = alone.map_or_else(|| self.alone(), Ok)?;
        if self.seen()? != seen {
            return Err("somebody changed its settings or added it while this one looked. Nothing was written. Next: the same again".into());
        }
        self.write(&main, (test, fast), &risky, public.filter(|_| yes).as_deref(), (ask, tests), &asked_for)
    }

    /// The address of a repository that answers without a login, as the setting for public pushes names it.
    fn public(&self, main: &Main) -> Option<String> {
        let url = self.git(&["remote", "get-url", "--push", &main.remote])?;
        let plain = fleetd_infra::routeread::plain_address(&url);
        if plain.starts_with('/') || !plain.contains('/') || !plain.split('/').next().is_some_and(|host| host.contains('.')) {
            return None;
        }
        if fleetd_land::right::probe_anonymous(&format!("https://{plain}.git")) != fleetd_land::right::AnonProbe::Public {
            return None;
        }
        // The setting names GitHub by OWNER/REPO and another host by the address without a name in it.
        plain.strip_prefix("github.com/").map(str::to_owned).or_else(|| fleetd_land::right::http_clean_url(&url))
    }

    fn write(&self, main: &Main, (mut test, fast): (Option<Tried>, Option<Tried>), risky: &[String], outward: Option<&str>, (ask, tests): (bool, Tests), (test_said, quick_said): &(Value, Value)) -> Result<(), String> {
        let (root, reference) = (self.root.display().to_string(), format!("refs/heads/{}", main.branch));
        let mut book = self.book().unwrap_or_else(|| {
            let before = |key: &str| self.git(&["config", "--local", "--get", key]);
            json!({"git": {REF: before(REF), REMOTE: before(REMOTE)}, "settings": {}, "outward": null})
        });
        let back = format!("What was written until here goes back with: fleet projects forget {} --apply", quote(&self.name));
        // The list never replaces a declaration; here somebody said it, by a flag or at the question.
        let other: Vec<(&str, &str, &str, String)> = [(REF, reference.as_str(), "--trunk"), (REMOTE, main.remote.as_str(), "--remote")].into_iter().filter_map(|(key, want, flag)| {
            Some((key, want, flag, self.git(&["config", "--local", "--get", key]).filter(|held| held != want)?))
        }).collect();
        if let Some((key, want, flag, held)) = other.iter().find(|(_, _, flag, _)| !ask && self.flag(flag).is_none()) {
            return Err(format!("{key} says {held} here, and I found {want}. Nothing was written. Next: the same with {flag} {want}, or {flag} {held}"));
        }
        // The book goes down before the first write: what is asked, for the add after a failure, and what stood, for
        // `fleet projects forget` to take back the git config this is about to change.
        let by_hand = self.setting(GATE).filter(|set| book["settings"][GATE] != **set);
        let keep = self.keep()?;
        book["wish"] = self.wish(&book["wish"], tests, (test_said, quick_said));
        if keep {
            book["wish"]["main"] = json!("keep");
        }
        self.write_book(&book)?;
        // Fab can set a project override by name before registration. Protect even a changed trunk first.
        if keep {
            self.write_keep(&mut book, true).map_err(|why| format!("main protection not confirmed; registration unchanged: {why}"))?;
            if self.lookup("fab", MAIN)? != "keep" {
                return Err("main protection not confirmed; registration unchanged".into());
            }
        }
        for (key, want, _, held) in &other {
            self.set_git(key, Some(want))?;
            say(&format!("  {key} was {held} and is {want} now"));
        }
        let reason = self.flag("--reason").unwrap_or("registered explicitly via `fleet projects add`");
        let listed = self.call("fleet", &["projects", "add", &root, "--name", &self.name, "--reason", reason, "--remote", &main.remote, "--trunk", &reference, "--list-only", "--apply"]);
        let listed = listed.map_err(|why| format!("it is not on the list of projects: {why}"))?;
        listed.lines().filter(|l| l.contains("team: ")).for_each(|l| say(&format!("  {}", l.trim())));
        if self.flag("--main") == Some("land") {
            self.write_keep(&mut book, false).map_err(|why| format!("who keeps main is not set, and nothing after it: {why}\n{back}"))?;
        }
        if self.nodes() {
            match self.call("fleet", &["projects", "onboard", &self.name, "--apply"]) {
                Ok(line) if !line.trim().is_empty() => say(&format!("  {}", line.trim())),
                Ok(_) => {}
                Err(why) => say(&format!("  fab onboard: {why}")),
            }
        }
        let because = format!("fleet projects add: tried on main {}", &main.sha[..main.sha.len().min(9)]);
        let red = |t: &Option<Tried>| t.as_ref().is_some_and(|t| t.end != End::Passed);
        let set = |test: &Option<Tried>, behind: bool, book: &mut Value| self.write_settings_with(&[(GATE, test), (QUICK, &fast)], behind, (risky, outward), &because, book, |program, args| self.call(program, args));
        let (mut behind, mut stays) = (tests == Tests::Stay(true), None);
        let mut missing = Vec::new();
        if tests == Tests::Before {
            self.go_before(&mut book, &because).map_err(|why| format!("the tests stay behind main: {why}"))?;
        }
        if tests == Tests::Behind && test.is_some() {
            let went = self.jobs_run(main).map_err(|why| format!("no test job runs here: {why}")).and_then(|()| {
                missing = set(&test, true, &mut book)?;
                if missing.is_empty() { self.go_behind(&mut book, &because) } else { Err("a setting it needs was refused, see above".into()) }
            });
            behind = went.is_ok();
            stays = went.err();
        }
        if !behind {
            // Before main a red test command stops every change, so what was taken for behind it is not taken here.
            let even_red = book["wish"]["even_red"] == true;
            let stays_red = |t: &Tried| tests != Tests::Behind || t.end == End::Passed || even_red || by_hand.as_ref() == Some(&t.command);
            test = test.filter(stays_red);
            let refused = std::mem::replace(&mut missing, set(&test, false, &mut book)?);
            let again: Vec<String> = missing.iter().map(|(key, _)| key.clone()).collect();
            missing.extend(refused.into_iter().filter(|(key, _)| !again.contains(key)));
        } else if tests == Tests::Stay(true) {
            missing = set(&test, true, &mut book)?;
        }
        book["wish"]["done"] = json!(missing.is_empty() && (behind || tests != Tests::Behind));
        self.write_book(&book)?;
        if !behind && (red(&test) || red(&fast)) {
            say("\nTaken though it is red on your main: until it is green there, every change is refused.");
        }
        if missing.is_empty() {
            say("\nWritten.");
        } else {
            say("\nWritten what could be set; still missing:");
            for (key, why) in &missing {
                say(&format!("  {key}: {why}"));
            }
        }
        let undo = format!("To undo all of this: fleet projects forget {} --apply", quote(&self.name));
        match self.call("fleet", &["land", "may", &root]) {
            Ok(_) if self.keep()? => say(&format!("Ready. In a finished branch, type: fleet land enter. It checks the branch, puts it up at {} and writes the text of a pull request; a person merges", main.remote)),
            Ok(_) => say("Ready. In a finished branch, type: fleet land enter"),
            Err(why) => say(&format!("NOT READY YET: {why}")),
        }
        let again = format!("fleet projects add {} --name {} --tests", quote(&root), quote(&self.name));
        if behind {
            say(&format!("Your tests run behind main, and fleetd keeps that going. For tests before main: {again} before --apply"));
            if red(&test) {
                say("They are red on your main today. Changes land all the same, and none goes out for that red. Once they have been green, a change that breaks them does.");
            }
            if let Some(why) = keeper::comes_back(&self.fleet_home, &self.name).filter(|_| !keeper::stands(&self.fleet_home, &self.name)) {
                say(&format!("NOT READY YET: {why}"));
            }
        } else if let Some(why) = stays {
            say(&format!("Your tests do NOT run behind main: {why}\nTo try that again: {again} behind --apply"));
        } else if let Some(line) = self.land_engine_hint(self.keep()?) {
            say(&line);
        }
        say(&undo);
        if !missing.is_empty() {
            let summary = missing.iter().map(|(k, w)| format!("{k} is not set: {w}")).collect::<Vec<_>>().join("\n");
            return Err(format!("{summary}\n{back}"));
        }
        Ok(())
    }

    /// Write each project setting whose desired value differs from what already stands, continuing
    /// past per-key refusals so every permitted word is written and returning every missing word
    /// with its refusal (which names who may set it). An engine sends each command as a job by itself, so `behind` main it is
    /// written as it was tried. `book` has each word before it is set, so that after a stop none reads as set by hand, and
    /// has it no more where it was refused.
    fn write_settings_with<F>(
        &self,
        settings: &[(&str, &Option<Tried>)],
        behind: bool,
        (risky, outward): (&[String], Option<&str>),
        because: &str,
        book: &mut Value,
        mut call: F,
    ) -> Result<Vec<(String, String)>, String>
    where
        F: FnMut(&str, &[&str]) -> Result<String, String>,
    {
        let mut missing: Vec<(String, String)> = Vec::new();
        let set = |program: &str,
                   key: &str,
                   words: &[&str],
                   book: &mut Value,
                   call: &mut F,
                   missing: &mut Vec<(String, String)>|
         -> Result<(), String> {
            let mut args = vec!["settings", "set", key];
            args.extend_from_slice(words);
            args.extend(["--because", because]);
            if program == "fab" {
                args.extend(["--project", &self.name]);
            }
            let at = |book: &mut Value, word: Value| std::mem::replace(if program == "fab" { &mut book["settings"][key] } else { &mut book["outward"] }, word);
            let before = at(book, json!(words.last()));
            self.write_book(book)?;
            if let Err(why) = call(program, &args) {
                missing.push((key.to_owned(), why));
                at(book, before);
                self.write_book(book)?;
            }
            Ok(())
        };
        for (key, tried) in settings {
            let (want, stands) = (tried.as_ref().map(|t| if t.job.is_some() && !behind { self.on_fab(&t.command, "") } else { t.command.clone() }), self.setting(key));
            match want {
                _ if want == stands => {}
                Some(command) => set("fab", key, &[&command], book, &mut call, &mut missing)?,
                None => {
                    if let Err(why) = call("fab", &["settings", "revert", key, "--default", "--because", because, "--project", &self.name]) {
                        missing.push(((*key).to_owned(), format!("still stands: {why}")));
                    }
                }
            }
        }
        if !risky.is_empty() {
            let held_risky = self.words("fab", RISKY).unwrap_or_default();
            let add_risky: Vec<&str> = risky
                .iter()
                .filter(|w| !held_risky.iter().any(|h| h == *w))
                .map(String::as_str)
                .collect();
            for part in add_risky.chunks(WORDS_A_CALL) {
                let (words, refused): (Vec<&str>, usize) = (part.iter().flat_map(|w| ["--add", *w]).collect(), missing.len());
                set("fab", RISKY, &words, book, &mut call, &mut missing)?;
                if missing.len() > refused {
                    break;
                }
            }
        }
        if let Some(slug) = outward {
            let held_outward = self.words("fleet", OUTWARD).unwrap_or_default();
            if !held_outward.iter().any(|h| h == slug) {
                set("fleet", OUTWARD, &["--add", slug], book, &mut call, &mut missing)?;
            }
        }
        Ok(missing)
    }

    /// Everything of this project that add wrote, and what it leaves.
    fn forget(&self) -> Result<(), String> {
        let (apply, keep_log) = (has(&self.flags, "--apply"), has(&self.flags, "--keep-log"));
        let _alone = apply.then(|| self.alone()).transpose()?;
        let book = self.book();
        let read = |path: PathBuf| -> Value { std::fs::read(path).ok().and_then(|raw| serde_json::from_slice(&raw).ok()).unwrap_or_default() }; // fail-open-allow: names nobody, and then nothing of it is touched
        let held = read(self.fab_home.join(&self.name).join("settings.json"));
        // What somebody set another way since then is theirs.
        let same = |key: &str, wrote: &Value| key == RISKY || held[key] == *wrote;
        let settings: Vec<String> = book.iter().flat_map(|b| b["settings"].as_object().into_iter().flatten()).filter(|(k, wrote)| !held[k.as_str()].is_null() && same(k, wrote)).map(|(k, _)| k.clone()).collect();
        let there = self.root.is_dir();
        let mut git: Vec<(&str, String, Option<String>)> = Vec::new();
        for key in [REF, REMOTE] {
            let Some(now) = there.then(|| self.git(&["config", "--local", "--get", key])).flatten() else { continue };
            let before = book.as_ref().and_then(|b| b["git"][key].as_str().map(str::to_owned));
            if before.as_deref() != Some(&now) {
                git.push((key, now, before));
            }
        }
        let outward = book.as_ref().and_then(|b| b["outward"].as_str().map(str::to_owned));
        // An engine's log and orders are not add's.
        let rows = fleetd_store::settings::products::Product::fleet(&self.fleet_home.join("_global"), Some(&self.fab_home), fleetd_store::settings::catalog::Catalog::shipped_fleet_arc()).lookup("land.next.projects", None);
        let rows = rows.and_then(|(v, _)| fleetd_store::settings::val::as_list(&v).map(|l| l.iter().filter_map(|w| Some(w.as_str()?.split_once('=')?.0.trim().to_owned())).collect::<Vec<_>>())).ok_or("land.next.projects does not read, so whether an engine stands for it is not known. Nothing was changed")?;
        let engine = rows.contains(&self.name) || self.land_file("json").exists();
        let ours = !engine && keeper::keeps(&self.fleet_home, &self.name);
        let named = ours && self.words("fleet", ON)?.contains(&self.name);
        let names: Vec<String> = read(self.fleet_home.join("_global/registry.json"))["projects"].as_object().map(|p| p.keys().cloned().collect()).unwrap_or_default();
        let mine = |file: &str| {
            let of = |name: &str| file == name || file.strip_prefix(name).is_some_and(|rest| rest.starts_with('.'));
            of(&self.name) && !names.iter().any(|n| n.len() > self.name.len() && n.starts_with(&self.name) && of(n))
        };
        let dir = self.fleet_home.join(fleetd_land::desk::DIR);
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten().filter(|e| e.file_name().to_str().is_some_and(mine)).map(|e| e.path()).collect();
        files.sort();
        let (own, log): (Vec<PathBuf>, Vec<PathBuf>) = files.into_iter().partition(|f| ["added", "added.lock", "tried"].iter().any(|own| *f == self.land_file(own)));
        let log_goes = !engine && !keep_log;

        say(&format!("fleet projects forget {}: {}", self.name, if apply { "this goes" } else { "a preview, nothing is changed. This would go:" }));
        say(&format!("  its line on the list of projects ({})", self.root.display()));
        for key in &settings {
            say(&format!("  setting {key} = {}", held[key.as_str()]));
        }
        if let Some(slug) = &outward {
            say(&format!("  {slug} from the setting {OUTWARD}"));
        }
        for (key, now, before) in &git {
            say(&format!("  git config {key} = {now}{}", before.as_ref().map_or(String::new(), |b| format!(", back to {b}"))));
        }
        if named {
            say(&format!("  its landing engine, which fleetd keeps, and its name in the setting {ON}"));
        }
        if log_goes && !log.is_empty() {
            say(&format!("  the log and copies of its landings: {}", log.iter().map(|f| f.display().to_string()).collect::<Vec<_>>().join(", ")));
        }
        say("What stays:");
        say("  your files, branches and commits, and everything already on main");
        let left: Vec<&String> = held.as_object().into_iter().flatten().map(|(k, _)| k).filter(|k| !settings.contains(k)).collect();
        if !left.is_empty() {
            say(&format!("  settings that add did not write: {}", left.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", ")));
        }
        if !log_goes && !log.is_empty() {
            say(&format!("  {} in {}{}", if engine { "the files of its landing engine" } else { "the log of its landings" }, dir.display(), if engine { ": an engine is set up for it, which add did not do" } else { "" }));
        }
        say("  its seats, its team, its tasks and its rooms");
        if !apply {
            say(&format!("To do it: fleet projects forget {}{} --apply", quote(&self.name), if keep_log { " --keep-log" } else { "" }));
            return Ok(());
        }
        if named {
            self.go_before(&mut book.clone().unwrap_or_default(), "fleet projects forget")?;
        }
        let record = self.land_file("jsonl");
        if log_goes && record.exists() && !fleetd_land::log::Rows::lock_free(&record) {
            return Err("a landing of it is under way; nothing was changed. Next: the same again when that has ended".into());
        }
        let because = "fleet projects forget";
        for key in &settings {
            self.call("fab", &["settings", "revert", key, "--default", "--because", because, "--project", &self.name]).map_err(|why| format!("setting {key} stays: {why}"))?;
        }
        if let Some(slug) = &outward {
            self.call("fleet", &["settings", "set", OUTWARD, "--drop", slug, "--because", because]).map_err(|why| format!("{OUTWARD} keeps {slug}: {why}"))?;
        }
        for (key, _, before) in &git {
            self.set_git(key, before.as_deref())?;
        }
        self.call("fleet", &["projects", "forget", &self.name, "--list-only", "--apply"]).map_err(|why| format!("it stays on the list of projects: {why}"))?;
        say(&format!("  {}", fleetd_housekeeping::member_rights::member_rights_took_back(&self.fleet_home, &self.fab_home, &self.name, &self.caller_seat().unwrap_or_default())));
        for file in own.iter().chain(log.iter().filter(|_| log_goes)) {
            let gone = if file.symlink_metadata().is_ok_and(|m| m.is_dir()) { std::fs::remove_dir_all(file) } else { std::fs::remove_file(file) };
            gone.map_err(|e| format!("{}: {e}", file.display()))?;
        }
        say(&format!("Done. To have it again: fleet projects add {}", quote(&self.root.display().to_string())));
        Ok(())
    }
}

/// None for a main that people keep: nothing is ordered of an engine there.
fn land_engine_hint_in(unit_dir: &Path, land_log: &Path, project: &str, kept: bool) -> Option<String> {
    if kept {
        return None;
    }
    let running = land_log.is_file() && !fleetd_land::log::Rows::lock_free(land_log);
    fleetd_release::units::land_engine_start_hint(unit_dir, project, running)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl_a_project_on_a_windows_drive_is_said_with_the_way_out() {
        let wsl = "Linux version 5.15.153.1-microsoft-standard-WSL2 (root@x) #1 SMP";
        let linux = "Linux version 6.8.0-45-generic (buildd@x) #45-Ubuntu SMP";
        let said = slow_windows_folder(wsl, Path::new("/mnt/c/Users/ann/shop")).expect("a Windows drive under WSL is said");
        for part in ["/mnt/c/Users/ann/shop", "slower", "Linux home", "https://learn.microsoft.com/en-us/windows/wsl/filesystems"] {
            assert!(said.contains(part), "{part:?} is missing from: {said}");
        }
        assert_eq!(said.lines().count(), 1, "{said}");
        assert!(slow_windows_folder(wsl, Path::new("/mnt/d/shop")).is_some());
        assert_eq!(slow_windows_folder(wsl, Path::new("/home/op/shop")), None);
        assert_eq!(slow_windows_folder(wsl, Path::new("/mnt/data/shop")), None, "a Linux disk mounted under /mnt is no Windows drive");
        assert_eq!(slow_windows_folder(linux, Path::new("/mnt/c/shop")), None, "plain Linux is told nothing");
    }

    /// danger: release: project setup must report off + start command when template is installed and stay silent otherwise
    #[test]
    fn land_engine_summary_names_project_instance_and_template() {
        let dir = std::env::temp_dir().join(format!("project-setup-land-hint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let units = dir.join("systemd-user");
        let log = dir.join("shop.jsonl");
        std::fs::create_dir_all(&units).unwrap();

        assert_eq!(land_engine_hint_in(&units, &log, "shop", false), None, "silent without template");

        std::fs::write(units.join("land-engine@.service"), "[Unit]\nDescription=landing engine for %i\n").unwrap();
        assert_eq!(
            land_engine_hint_in(&units, &log, "shop", false).as_deref(),
            Some("Landing engine: off. Start it: systemctl --user enable --now land-engine@shop"),
        );
        assert_eq!(land_engine_hint_in(&units, &log, "shop", true), None, "a kept main needs no engine");
        assert_eq!(land_engine_hint_in(&units, &log, "bad/name", false), None);

        std::fs::write(&log, b"").unwrap();
        let _held = fleetd_infra::fs::LockGuard::try_exclusive(&log).expect("hold engine lock");
        assert_eq!(land_engine_hint_in(&units, &log, "shop", false), None, "silent when engine is running");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: reached-people: a command that is red on the project's own main, or that ran no test, is set as its test without a word
    #[test]
    fn what_main_does_not_pass_is_never_taken_unless_somebody_says_so() {
        let home = std::env::temp_dir().join(format!("project-setup-{}", std::process::id()));
        let root = home.join("shop");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("Makefile"), "test:\n\t@echo 3 passing; exit 4\n").unwrap();
        let git = |args: &[&str]| {
            let ran = trunk_git(&root, args, false);
            assert!(ran.ok(), "{args:?}: {}", ran.err);
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "Makefile"]);
        git(&["-c", "user.name=a", "-c", "user.email=a@example.invalid", "commit", "-qm", "one"]);
        let ask_where = |flags: &[&str], found: &str, behind: bool| {
            let flags = flags.iter().map(|f| (*f).to_owned()).collect();
            let setup = Setup { programs: None, fleet_home: home.join("fleet"), fab_home: home.join("fab"), door_path: "/usr/bin:/bin".into(), root: root.clone(), name: "shop".into(), flags };
            let main = setup.main(None, None).unwrap();
            setup.command(&main, "--test", None, Some(&found.to_owned()), &|_| String::new(), (false, behind)).map(|t| t.map(|t| (t.command.clone(), t.words())))
        };
        let ask = |flags: &[&str], found: &str| ask_where(flags, found, false);
        // Behind main a red test stops nobody, so it is taken as it is; one that ran nothing is no test there either.
        assert!(ask_where(&[], "make test", true).unwrap().unwrap().1.contains("FAILED"));
        assert_eq!(ask_where(&[], "echo Ran 0 tests", true), Ok(None), "it ran no test");
        assert_eq!(ask(&[], "make test"), Ok(None), "red on main");
        assert_eq!(ask(&[], "echo Ran 0 tests"), Ok(None), "it ran no test");
        let why = ask(&["--test", "make test"], "true").unwrap_err();
        assert!(why.contains("FAILED") && why.contains("--even-red") && why.contains("nothing was written"), "{why}");
        assert!(ask(&["--test", "make test", "--even-red"], "true").unwrap().unwrap().1.contains("FAILED"));
        let (command, said) = ask(&[], "echo 3 passing").unwrap().unwrap();
        assert!(command == "echo 3 passing" && said.contains("passed") && said.contains("3 tests"), "{said}");
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: refusal: re-running `fleet projects add --apply` skips standing settings and continues past per-key refusals without polluting the undo book.
    #[test]
    fn write_settings_skips_standing_words_and_continues_past_refusal() {
        let home = std::env::temp_dir().join(format!("project-setup-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (fleet_home, fab_home) = (home.join("fleet"), home.join("fab"));
        for d in [fleet_home.join("_global"), fab_home.join("_global"), fab_home.join("shop")] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::write(fab_home.join("shop/settings.json"), json!({"land.gate_cmd": "cargo test", "land.risky_paths": ["guard=deploy/**"]}).to_string()).unwrap();
        std::fs::write(fleet_home.join("_global/settings.json"), json!({"judge.outward_allowed": ["acme/shop"]}).to_string()).unwrap();
        let setup = Setup { programs: None, fleet_home, fab_home, door_path: "/usr/bin:/bin".into(), root: home.join("shop"), name: "shop".into(), flags: vec!["--apply".into()] };
        let gate_tried = Some(Tried { command: "cargo test".into(), end: End::Passed, seconds: 1.0, count: Some("3 tests".into()), said: String::new(), job: None });
        let quick_tried = Some(Tried { command: "cargo check".into(), end: End::Passed, seconds: 0.5, count: None, said: String::new(), job: None });
        let mut book = json!({"git": {}, "settings": {}, "outward": null});
        let mut calls = Vec::new();
        let missing = setup.write_settings_with(&[(GATE, &gate_tried), (QUICK, &quick_tried)], false, (&["guard=deploy/**".into()], Some("acme/shop")), "rerun", &mut book, |_, a| {
            calls.push(a[2].to_owned());
            Ok(String::new())
        }).unwrap();
        assert!(missing.is_empty() && calls == vec![QUICK] && book["settings"][QUICK] == json!("cargo check") && book["settings"][GATE].is_null(), "{calls:?} {missing:?}");
        let (mut calls2, mut book2) = (Vec::new(), json!({"git": {}, "settings": {}, "outward": null}));
        let missing2 = setup.write_settings_with(&[(GATE, &gate_tried), (QUICK, &quick_tried)], false, (&["guard=deploy/**".into(), "money=billing/**".into()], Some("acme/other")), "partial", &mut book2, |p, a| {
            calls2.push(format!("{p}:{}", a[2]));
            if a[2] == RISKY { Err("fab: capability_denied: land.risky_paths — ask @lead-seat".into()) } else { Ok(String::new()) }
        }).unwrap();
        assert_eq!(calls2, vec!["fab:land.quick_cmd", "fab:land.risky_paths", "fleet:judge.outward_allowed"]);
        assert!(missing2.len() == 1 && missing2[0].0 == RISKY && missing2[0].1.contains("ask @lead-seat") && book2["settings"][RISKY].is_null() && book2["outward"] == json!("acme/other"));
        let many: Vec<String> = (0..60).map(|n| format!("money=shop/billing-{n}/**")).collect();
        let (mut sent, mut book3) = (Vec::new(), json!({"git": {}, "settings": {}, "outward": null}));
        let missing3 = setup.write_settings_with(&[], false, (&many, None), "many", &mut book3, |_, a| {
            assert!(a.len() <= 64, "{} tokens", a.len());
            sent.extend(a.windows(2).filter(|w| w[0] == "--add").map(|w| w[1].to_owned()));
            Ok(String::new())
        }).unwrap();
        let tree = Tree { root: &setup.root, sha: "", files: ["app/[id]/billing/a.ts", "app/[name]/billing/a.ts", "app/[id]/billing/b.ts"].map(str::to_owned).to_vec() };
        assert_eq!(tree.risky()["money"], (3, vec!["app/?id?/billing/**".to_owned(), "app/?name?/billing/**".to_owned()]), "a word stands once");
        assert!(missing3.is_empty() && sent == many && !book3["settings"][RISKY].is_null(), "{missing3:?} {sent:?}");
        let _ = std::fs::remove_dir_all(&home);
    }

    /// danger: refusal: an add that breaks off half way leaves a red test command before main, where it stops every change, or the next add forgets what was asked
    #[test]
    fn an_add_that_breaks_off_is_taken_up_by_the_next_one_as_it_was_asked() {
        // What is asked, and what stands when it is done. The tests of this project are red as it comes.
        let asked: [(&[&str], Option<&str>, bool); 6] = [
            (&[], Some("make test"), true),
            (&["--test", "echo 3 passing"], Some("echo 3 passing"), true),
            (&["--test", "echo 3 passing; exit 4"], Some("echo 3 passing; exit 4"), true),
            (&["--test", "none"], None, false),
            (&["--tests", "before"], None, false),
            (&["--tests", "before", "--test", "echo 3 passing"], Some("echo 3 passing"), false),
        ];
        std::thread::scope(|s| {
            for (n, (flags, gate, behind)) in asked.into_iter().enumerate() {
                s.spawn(move || comes_to_its_end(n, flags, gate, behind));
            }
        });
    }

    /// danger: refusal: a refused keep must neither register first nor lose its request on a plain retry.
    #[test]
    fn keep_survives_refusal_without_claiming_another_writers_setting() {
        comes_to_its_end(6, &["--main", "keep", "--test", "none"], None, false);
    }

    const FRESH_AT_TERMINAL: usize = 7;

    /// danger: release: the first add at a terminal must not wait on a question hidden in captured output.
    #[test]
    fn first_add_never_asks_inside_a_captured_command() {
        if std::env::var_os("ADD_TEST_PTY").is_some() {
            assert!(std::io::stdin().is_terminal());
            comes_to_its_end(FRESH_AT_TERMINAL, &["--test", "echo 3 passing"], Some("echo 3 passing"), true);
            return;
        }
        // Keep the terminal open without answering. Only the outer add may read it.
        let out = Command::new("python3").args(["-I", "-c", r#"
import os, pty, subprocess, sys, tempfile
master, slave = pty.openpty()
with tempfile.TemporaryDirectory() as home:
    env = dict(os.environ, ADD_TEST_PTY='1', HOME=home, TMPDIR=home, FLEET_HOME=home+'/.fleet', FAB_HOME=home+'/.fab')
    subprocess.run([sys.argv[1], 'first_add_never_asks_inside_a_captured_command', '--nocapture'],
                   env=env, stdin=slave, check=True, timeout=10)
"#]).arg(std::env::current_exe().unwrap()).output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && said.contains("Fab keeps its own defaults") && said.contains("fabd fit --state-root"),
            "{said}\n{}", String::from_utf8_lossy(&out.stderr));
    }

    fn comes_to_its_end(n: usize, flags: &[&str], gate: Option<&str>, behind: bool) {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("project-setup-behind-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (fleet_home, fab_home, programs, root) = (home.join("fleet"), home.join("fab"), home.join("programs"), home.join("shop"));
        for d in [fleet_home.join("_global/land"), fab_home.join("shop"), fab_home.join("_global"), programs.clone(), root.clone()] { std::fs::create_dir_all(d).unwrap(); }
        let state = [fleet_home.join("_global/land/shop.added"), fleet_home.join("_global/settings.json"), fab_home.join("shop/settings.json"), root.join(".git/config")];
        // Both programs write each setting where the real ones do, refuse what the file "refuses" names, and keep a copy of all
        // that is written before each call and after it (when stops/ exists): what an add leaves that is stopped there.
        let program = format!(r#"#!/bin/sh
set -eu
h={home}
s0={s0}
s1={s1}
s2={s2}
s3={s3}
copy() {{
    [ -d "$h/stops" ] || return 0
    n=0
    [ -f "$h/stops_n" ] && IFS= read -r n < "$h/stops_n" || true
    printf '%s\n' "$((n + 1))" > "$h/stops_n"
    d=$(printf '%s/stops/%03d' "$h" "$n")
    mkdir "$d"
    [ -e "$s0" ] && cp "$s0" "$d/0" || true
    [ -e "$s1" ] && cp "$s1" "$d/1" || true
    [ -e "$s2" ] && cp "$s2" "$d/2" || true
    [ -e "$s3" ] && cp "$s3" "$d/3" || true
}}
copy
no=""
[ -f "$h/refuses" ] && IFS= read -r no < "$h/refuses" || true
case " $no " in *" fresh "*)
    case "${{1:-}}" in projects|settings) [ -t 0 ] || exit 1 ;; esac
    if [ "${{1:-}}" = "test" ] && [ ! -e "$h/ready" ]; then
        echo "not set up" >&2
        exit 1
    fi
    if [ "${{1:-}}" = "init-local" ]; then
        [ "$#" -eq 3 ] && [ "$2" = "--project" ] && [ "$3" = "shop" ] || exit 1
        echo 'This computer:'
        if [ -t 0 ]; then
            printf 'Leave that much to you and your agents? '
            IFS= read -r _ || true
        fi
        echo 'Fab keeps its own defaults. To use the plan: fabd fit --state-root /example --apply'
        : > "$h/ready"
    fi
;; esac
for n in $no; do
    for arg in "$@"; do
        if [ "$arg" = "$n" ]; then
            echo "refused: $no" >&2
            exit 1
        fi
    done
done
if [ "${{1:-}}" = "projects" ] && [ "${{2:-}}" = "add" ]; then
    val="land"
    if [ -e "$s2" ]; then
        IFS= read -r raw < "$s2" || raw=""
        case "$raw" in *'"land.main":"keep"'*|*'"land.main": "keep"'*) val="keep" ;; esac
    fi
    printf '%s' "$val" > "$h/listed"
fi
if [ "${{1:-}}" = "settings" ]; then
    at="$s1"
    for arg in "$@"; do
        if [ "$arg" = "--project" ]; then at="$s2"; break; fi
    done
    raw=""
    [ -e "$at" ] && IFS= read -r raw < "$at" || true
    tmp="$at.$$.tmp"
    out=$(awk -v raw="$raw" -v subcmd="$2" -v key="$3" -v a4="${{4:-}}" -v a5="${{5:-}}" '
    BEGIN {{
        s = raw
        gsub(/^[ \t\r\n]*\{{|\}}[ \t\r\n]*$/, "", s)
        while (match(s, /"([^"\\]|\\.)*"[ \t]*:[ \t]*("([^"\\]|\\.)*"|\[[^\]]*\])/)) {{
            pair = substr(s, RSTART, RLENGTH)
            s = substr(s, RSTART + RLENGTH)
            sub(/^[ \t]*,[ \t]*/, "", s)
            colon = index(pair, ":")
            k = substr(pair, 1, colon - 1)
            sub(/^[ \t]*"/, "", k); sub(/"[ \t]*$/, "", k)
            v = substr(pair, colon + 1)
            sub(/^[ \t]+/, "", v); sub(/[ \t]+$/, "", v)
            kv[k] = v
        }}
        if (subcmd == "revert") {{
            delete kv[key]
        }} else if (a4 == "--add" || a4 == "--drop") {{
            has = (key in kv) && index(kv[key], "\"" a5 "\"") > 0
            if (has == (a4 == "--add")) {{
                print "REFUSED; nothing written: nothing to change" > "/dev/stderr"
                exit 1
            }}
            kv[key] = (a4 == "--add") ? ("[\"" a5 "\"]") : "[]"
        }} else {{
            esc = a4
            gsub(/\\/, "\\\\", esc)
            gsub(/"/, "\\\"", esc)
            kv[key] = "\"" esc "\""
        }}
        printf "{{"
        first = 1
        for (k in kv) {{
            if (!first) printf ","
            printf "\"%s\":%s", k, kv[k]
            first = 0
        }}
        printf "}}\n"
    }}')
    printf '%s\n' "$out" > "$tmp"
    mv "$tmp" "$at"
fi
copy
"#,
            home = quote(&home.display().to_string()),
            s0 = quote(&state[0].display().to_string()),
            s1 = quote(&state[1].display().to_string()),
            s2 = quote(&state[2].display().to_string()),
            s3 = quote(&state[3].display().to_string()),
        );
        for name in ["fleet", "fab"] {
            std::fs::write(programs.join(name), &program).unwrap();
            std::fs::set_permissions(programs.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(root.join("Makefile"), "check:\n\ttrue\ntest:\n\t@echo 3 passing; exit 4\n").unwrap();
        for args in [&["init", "-q", "-b", "main"][..], &["add", "Makefile"], &["-c", "user.name=a", "-c", "user.email=a@example.invalid", "commit", "-qm", "one"]] {
            assert!(trunk_git(&root, args, false).ok());
        }
        std::fs::copy(&state[3], home.join("config")).unwrap();
        let setup = |flags: &[&str]| Setup { programs: Some(programs.clone()), fleet_home: fleet_home.clone(), fab_home: fab_home.clone(), door_path: "/usr/bin:/bin".into(), root: root.clone(), name: "shop".into(), flags: flags.iter().map(|f| (*f).to_owned()).chain(["--apply".to_owned()]).collect() };
        let log = fleet_home.join("_global/land/shop.jsonl");
        let on_list = |path: &Path| {
            let Ok(raw) = std::fs::read(path) else { return false };
            let Ok(doc) = serde_json::from_slice::<Value>(&raw) else { return false };
            doc.get(ON).and_then(Value::as_array).is_some_and(|on| on.iter().any(|v| v.as_str() == Some("shop")))
        };
        let add = |flags: &[&str], refuses: &str| {
            std::fs::write(home.join("refuses"), refuses).unwrap();
            let (over, end) = std::sync::mpsc::channel::<()>();
            std::thread::scope(|s| {
                // What fleetd does: an engine stands, and holds the log, as long as the book and the list both want one.
                s.spawn(|| {
                    let (mut held, end) = (None, end);
                    while end.recv_timeout(Duration::from_millis(5)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                        let wanted = keeper::keeps(&fleet_home, "shop") && on_list(&state[1]);
                        if wanted && held.is_none() { held = fleetd_infra::fs::LockGuard::try_exclusive(&log).ok(); }
                        if !wanted { held = None; }
                    }
                });
                let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| setup(flags).add()));
                drop(over);
                done.unwrap()
            })
        };
        let clear = || {
            for f in state.iter().chain([&log]) { drop(std::fs::remove_file(f)); }
            std::fs::copy(home.join("config"), &state[3]).unwrap();
            drop(std::fs::remove_dir_all(home.join("stops")));
            drop(std::fs::remove_file(home.join("stops_n")));
        };
        // The test command, whether an engine is kept for it and named, and whether all is done.
        let now = || {
            let (s, book) = (setup(&[]), setup(&[]).book().unwrap());
            (s.setting(GATE), book["engine"] == keeper::BY_FLEETD, s.words("fleet", ON).unwrap().contains(&"shop".to_owned()), book["wish"]["done"] == true)
        };
        let is = |gate: Option<&str>, behind: bool| (gate.map(str::to_owned), behind, behind, true);
        let done = || { let mut want = is(gate, behind); want.3 = gate.is_some() || flags.contains(&"before"); want };
        if n == FRESH_AT_TERMINAL {
            clear();
            add(flags, "fresh").unwrap();
            assert_eq!(now(), done());
            std::fs::remove_dir_all(&home).unwrap();
            return;
        }
        if flags.contains(&"keep") {
            clear();
            let listed = home.join("listed");
            assert!(add(flags, MAIN).is_err());
            assert!(!listed.exists(), "registered before setting keep");
            let s = setup(&[]);
            assert!(s.book().unwrap()["settings"][MAIN].is_null());
            assert!(s.tests().is_ok_and(|t| t == Tests::Before));
            assert!(setup(&["--tests", "behind"]).tests().is_err());
            add(&[], "").unwrap();
            assert_eq!(std::fs::read_to_string(&listed).unwrap(), "keep");
            assert_eq!(s.setting(MAIN).as_deref(), Some("keep"));
            add(&[], "").unwrap();
            assert_eq!(s.setting(MAIN).as_deref(), Some("keep"));
            assert!(add(&["--main", "land"], MAIN).is_err());
            add(&[], "").unwrap();
            assert_eq!(s.setting(MAIN).as_deref(), Some("keep"));
            add(&["--main", "land"], "").unwrap();
            assert_eq!(s.setting(MAIN), None);
            assert!(add(flags, MAIN).is_err());
            std::fs::write(&state[2], json!({MAIN: "keep"}).to_string()).unwrap();
            add(&[], "").unwrap();
            assert!(s.book().unwrap()["settings"][MAIN].is_null(), "claimed a manual setting");
            std::fs::remove_dir_all(&home).unwrap();
            return;
        }
        // Stopped before and after each call: the same add without a word more comes to the same end, and so does one after it.
        clear();
        std::fs::create_dir(home.join("stops")).unwrap();
        add(flags, "").unwrap();
        assert_eq!(now(), done(), "{flags:?}");
        let stops = home.join("copies");
        drop(std::fs::remove_dir_all(&stops));
        std::fs::rename(home.join("stops"), &stops).unwrap();
        let mut all: Vec<PathBuf> = std::fs::read_dir(&stops).unwrap().map(|e| e.unwrap().path()).filter(|d| d.join("0").exists()).collect();
        all.sort();
        all.dedup_by_key(|stop| (0..state.len()).map(|n| std::fs::read(stop.join(n.to_string())).unwrap_or_default()).collect::<Vec<_>>());
        assert!(all.len() > 2, "{flags:?}: {}", all.len());
        for (n, stop) in all.iter().enumerate() {
            let back = || { clear(); for (n, f) in state.iter().enumerate() { if stop.join(n.to_string()).exists() { std::fs::copy(stop.join(n.to_string()), f).unwrap(); } } };
            back();
            for _ in 0..2 {
                add(&[], "").unwrap();
                assert_eq!(now(), done(), "{flags:?} stopped at {n}");
            }
            // Told to go before main instead, it goes there and stays, and takes no red test along.
            back();
            add(&["--tests", "before"], "").unwrap();
            let green = gate.filter(|g| *g == "echo 3 passing");
            assert_eq!(now(), is(green, false), "{flags:?} stopped at {n}, then before");
            add(&[], "").unwrap();
            assert_eq!(now(), is(green, false), "{flags:?} stopped at {n}, then before, then again");
        }
        // A plain add that began while another one was at work goes by what that one left.
        clear();
        let first = setup(&[]).alone().unwrap();
        std::fs::write(home.join("refuses"), "").unwrap();
        std::thread::scope(|s| {
            let (ended, end) = std::sync::mpsc::channel();
            let second = s.spawn(|| { let done = add(&[], ""); drop(ended); done });
            assert_eq!(end.recv_timeout(Duration::from_secs(1)), Err::<(), _>(std::sync::mpsc::RecvTimeoutError::Timeout), "{flags:?}: it waits");
            for (n, f) in state.iter().enumerate() { drop(std::fs::copy(all[all.len() - 1].join(n.to_string()), f)); }
            drop(first);
            second.join().unwrap().unwrap();
        });
        assert_eq!(now(), done(), "{flags:?} while another one was at work");
        // Refused at each step, twice: tests stay before main without a red command there, and the next add makes it good.
        for refuses in ["projects", "test init-local", GATE, QUICK, ON] {
            clear();
            for _ in 0..2 {
                drop(add(flags, refuses));
                let (stood, kept, named, _) = now();
                assert!(!kept && !named && (stood.is_none() || stood.as_deref() == Some("echo 3 passing")), "{flags:?} without {refuses}: {stood:?} {kept} {named}");
                drop(add(&[], refuses));
            }
            add(&[], "").unwrap();
            assert_eq!(now(), done(), "{flags:?} once refused {refuses}");
        }
        std::fs::remove_dir_all(&home).unwrap();
    }

    /// danger: refusal: a project that is here already changes its way of landing because somebody added it again
    #[test]
    fn a_project_that_is_here_already_stays_as_it_is() {
        let home = std::env::temp_dir().join(format!("project-setup-old-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (land, own) = (home.join("fleet/_global/land"), home.join("fab/shop/settings.json"));
        let settings = home.join("fleet/_global/settings.json");
        for d in [land.clone(), home.join("fab/_global"), home.join("fab/shop")] { std::fs::create_dir_all(d).unwrap(); }
        let tests = |flags: &[&str]| Setup { programs: None, fleet_home: home.join("fleet"), fab_home: home.join("fab"), door_path: String::new(), root: home.join("a shop"), name: "shop".into(), flags: flags.iter().map(|f| (*f).to_owned()).collect() }.tests();
        assert!(tests(&[]).unwrap() == Tests::Behind, "a new one");
        std::fs::write(&settings, json!({NEW: "before"}).to_string()).unwrap();
        assert!(tests(&[]).unwrap() == Tests::Stay(false) && tests(&["--tests", "behind"]).unwrap() == Tests::Behind, "the old way for new ones");
        std::fs::write(&settings, "{}").unwrap();
        for (file, text) in [(land.join("shop.added"), r#"{"git":{},"settings":{}}"#), (land.join("shop.jsonl"), ""), (own, r#"{"land.gate_cmd":"make test"}"#)] {
            std::fs::write(&file, text).unwrap();
            assert!(tests(&[]).unwrap() == Tests::Stay(false), "{}", file.display());
            std::fs::remove_file(&file).unwrap();
        }
        // One whose engine somebody runs by a row of his own is not touched, also when asked for.
        std::fs::write(&settings, json!({ON: ["shop"], "land.next.projects": ["shop={}"]}).to_string()).unwrap();
        assert!(tests(&[]).unwrap() == Tests::Stay(false) && tests(&["--tests", "behind"]).is_err() && tests(&["--tests", "before"]).is_err());
        let setup = Setup { programs: None, fleet_home: home.join("fleet"), fab_home: home.join("fab"), door_path: String::new(), root: home.join("a shop"), name: "shop".into(), flags: Vec::new() };
        for plain in ["make", "make test", "sh -c 'exit 0' && echo \"$HOME\""] {
            assert_eq!(setup.off_fab(&setup.on_fab(plain, "")), plain);
        }
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn renamed_agent_project_setup_resolves_old_chat_name() {
        let home = std::env::temp_dir().join(format!("project-setup-renamed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("fleet/_global/.state")).unwrap();
        std::fs::write(
            home.join("fleet/_global/.state/actors.json"),
            r#"{"by_name":{"old-setup":"a1"},"actors":{"a1":{"canonical_name":"new-setup"}}}"#,
        ).unwrap();
        let setup = Setup {
            programs: None, fleet_home: home.join("fleet"), fab_home: home.join("fab"),
            door_path: String::new(), root: home.join("repo"), name: "shop".into(),
            flags: vec!["--tests".into(), "behind".into()],
        };
        let got = setup.caller_seat_in(Some("old-setup"));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(got.as_deref(), Some("new-setup"), "Setup::caller_seat kept old FLEET_CHAT_NAME: {got:?}");
    }

    #[test]
    fn a_closed_pipe_does_not_stop_the_add() {
        // Run as the child (ADD_TEST_PIPE set by the parent below), this branch points standard output at a pipe whose
        // reading end is closed at once, runs the add, and exits with its code. Run by a filter it sets the ground up and
        // spawns that child, so the closed standard output touches the add and nothing of the harness running these tests.
        if std::env::var_os("ADD_TEST_PIPE").is_some() {
            let home = std::path::PathBuf::from(std::env::var("ADD_TEST_HOME").expect("the child is given ADD_TEST_HOME"));
            fleetd_infra::fs::stdout_onto_closed_pipe().expect("standard output onto a closed pipe");
            let (fleet_home, fab_home, programs, root) = (home.join("fleet"), home.join("fab"), home.join("programs"), home.join("shop"));
            let setup = Setup {
                door_path: programs.display().to_string(),
                programs: Some(programs),
                fleet_home,
                fab_home,
                root,
                name: "shop".into(),
                flags: ["--apply", "--test", "none", "--quick", "none", "--risky", "none"].iter().map(|f| (*f).to_owned()).collect(),
            };
            // The exit code tells the outcome: a closed pipe says nothing of it. A panic on the closed pipe is the fault this
            // test is about, so it is caught here and told by the exit code, not by the harness.
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| setup.add()));
            std::process::exit(match done { Ok(Ok(())) => 0, _ => 1 });
        }
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("project-setup-closed-pipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (fleet_home, fab_home, programs, root) = (home.join("fleet"), home.join("fab"), home.join("programs"), home.join("shop"));
        for d in [fleet_home.join("_global/land"), fab_home.join("shop"), fab_home.join("_global"), programs.clone(), root.clone()] { std::fs::create_dir_all(d).unwrap(); }
        std::fs::create_dir(home.join("stops")).unwrap();
        std::fs::write(home.join("refuses"), "").unwrap();
        // A repository with a commit and no tool file: the add finds no test or quick check, and with --test none --quick
        // none runs nothing on main, so the only act left is putting the project on the list.
        std::fs::write(root.join("README.md"), "one\n").unwrap();
        let git = |args: &[&str]| {
            let ran = trunk_git(&root, args, false);
            assert!(ran.ok(), "{args:?}: {}", ran.err);
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["add", "README.md"]);
        git(&["-c", "user.name=a", "-c", "user.email=a@example.invalid", "commit", "-qm", "one"]);
        // Both programs write each setting where the real ones do, and put the project on the list (`listed`) when asked to
        // add it. Nothing is refused here: the point is the closed pipe, not a refusal.
        let state = [fleet_home.join("_global/land/shop.added"), fleet_home.join("_global/settings.json"), fab_home.join("shop/settings.json"), root.join(".git/config")];
        let program = format!(r#"#!/usr/bin/env python3
import json, os, sys
w, h, state = sys.argv[1:], {home}, {state}
if w[0] == 'projects' and w[1] == 'add':
    open(h + '/listed', 'w').write('listed')
if w[0] == 'settings':
    at = state[2] if '--project' in w else state[1]
    doc = json.load(open(at)) if os.path.exists(at) else {{}}
    if w[1] == 'revert': doc.pop(w[2], None)
    else: doc[w[2]] = w[3]
    json.dump(doc, open(at, 'w'))
"#, home = json!(home), state = json!(state));
        for name in ["fleet", "fab"] {
            std::fs::write(programs.join(name), &program).unwrap();
            std::fs::set_permissions(programs.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The add runs in a child of this binary, alone, with its standard output a pipe whose reading end is closed at once,
        // as `| head` does. Before the cure the first printed line panics and the child dies without adding; after it the add
        // goes on to its end and the project stands on the list.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", "--test-threads=1", "project_setup::tests::a_closed_pipe_does_not_stop_the_add"])
            .env("ADD_TEST_HOME", home.display().to_string())
            .env("ADD_TEST_PIPE", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn().unwrap();
        let said = child.stderr.take().map(|mut s| { let mut t = String::new(); use std::io::Read; let _ = s.read_to_string(&mut t); t }).unwrap_or_default();
        let ended = child.wait().unwrap();
        let on_list = home.join("listed").is_file();
        let _ = std::fs::remove_dir_all(&home);
        assert!(ended.success(), "the add did not come to its end: child exited {ended}; stderr: {said}");
        assert!(on_list, "the project is not on the list; stderr: {said}");
    }
}
