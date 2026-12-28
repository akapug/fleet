//! `fleet projects add PATH` from the first look to the next `fleet land enter`, and `fleet projects forget NAME` back again. The
//! front answers both with an exec of `fleetd project-setup`, which runs here, in the caller's terminal: trying a project's
//! own checks takes minutes, and only this process knows whether a person sits there.
//!
//! What is found is only a proposal: each command first runs on the project's main, in a clean copy and with the PATH of the
//! door that will run it. One that is red there is never taken without a word. Everything is written by the commands that
//! write it by hand (`fab settings set`, `fleet projects add --list-only`), so the caller's own rights count; NAME.added in the
//! folder of the landings holds what was written, for forget.

use crate::projects::{opt, trunk_git};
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
const RISKY_PROMPT: &str = "Which files should land flagged for your veto and a second reader?";
const OUTWARD: &str = "judge.outward_allowed";
const REF: &str = "fab.trunkRef";
const REMOTE: &str = "fab.trunkRemote";
/// How long one command may run on main, and how long a job of it may also wait for a node.
const WALL: Duration = Duration::from_secs(600);
const QUEUE: Duration = Duration::from_secs(600);
/// How long the answer of a command on the same commit is kept, so that taking what was shown runs nothing again.
const KEPT_S: f64 = 3600.0;

pub(crate) const ADD_FLAGS: [&str; 3] = ["--apply", "--list-only", "--even-red"];
pub(crate) const ADD_VALUED: [&str; 8] = ["--name", "--reason", "--trunk", "--remote", "--test", "--quick", "--risky", "--public"];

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
    let setup = Setup { fleet_home, fab_home, door_path: door_path.clone(), root: path.into(), name: name.clone(), flags: flags.to_vec() };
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

fn say(line: &str) {
    println!("{line}");
    drop(std::io::stdout().flush()); // fail-open-allow: a closed terminal is no reason to stop half way
}

/// What a person types; Err at the end of the input, and then nothing is written.
fn asked(question: &str, take: &str) -> Result<String, String> {
    print!("\n{question} [{take}] ");
    drop(std::io::stdout().flush()); // fail-open-allow: the question is asked all the same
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
                paths.push(path.replace(['[', ']', '{', '}', '\\'], "?"));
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

    fn land_engine_hint(&self) -> Option<String> {
        let global = self.fleet_home.join("_global");
        let dir = fleetd_release::units::user_unit_dir_for(Some(&global))?;
        land_engine_hint_in(&dir, &self.land_file("jsonl"), &self.name)
    }

    fn git(&self, args: &[&str]) -> Option<String> {
        let ran = trunk_git(&self.root, args, false);
        ran.ok().then(|| ran.out.trim().to_owned()).filter(|out| !out.is_empty())
    }

    /// The release's own `fleet` or `fab`, at this terminal and so with this caller's key.
    fn call(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let own = fleetd_infra::proc::own_program().ok().map(|exe| Path::new(&exe).with_file_name("").join("../entry-points").join(program)).filter(|p| p.exists()); // fail-open-allow: the one on PATH then
        let out = Command::new(own.unwrap_or_else(|| program.into())).args(args).stdin(Stdio::inherit()).output().map_err(|e| format!("{program}: {e}"))?;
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

    /// Runs a command once on main: in a copy without a .git, as the door does.
    fn run(&self, main: &Main, command: &str, wall: Duration) -> Result<(Option<i32>, String), String> {
        let copy = std::env::temp_dir().join(format!("fleet-project-{}-{}", std::process::id(), (now() * 1e3) as u64));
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

    /// The command for one of the two questions: what is said by a flag, else what stands in the settings, else what was
    /// found; each one tried first. None: no such check.
    fn command(&self, main: &Main, flag: &str, stood: Option<&String>, found: Option<&String>, question: &dyn Fn(Option<&Tried>) -> String, ask: bool) -> Result<Option<Tried>, String> {
        let is_test = flag == "--test";
        let what = if is_test { "test" } else { "quick check" };
        if let Some(said) = self.flag(flag) {
            if is_no(said) {
                return Ok(None);
            }
            let tried = self.try_on(main, what, said, is_test);
            if tried.end != End::Passed && !has(&self.flags, "--even-red") {
                return Err(format!("the {what} {said:?} on your main as it is: {}. It would stop every change, so nothing was written. Next: mend it, name another with {flag}, or take it all the same with --even-red", tried.words()));
            }
            return Ok(Some(tried));
        }
        let mut tried = stood.or(found).map(|command| self.try_on(main, what, command, is_test));
        if ask {
            loop {
                let good = tried.as_ref().is_some_and(|t| t.end == End::Passed);
                let said = asked(&question(tried.as_ref()), if good { "use it" } else { "none" })?;
                if said.is_empty() && good || is_yes(&said) && tried.is_some() {
                    return Ok(tried);
                }
                if said.is_empty() || is_no(&said) || is_yes(&said) {
                    return Ok(None);
                }
                tried = Some(self.try_on(main, what, &said, is_test));
            }
        }
        if let Some(t) = tried.as_ref().filter(|t| t.end != End::Passed) {
            if stood.is_some() {
                say(&format!("  It stays, for somebody set it; as main is, it stops every change. To change it: {flag} COMMAND, or {flag} none"));
                return Ok(tried);
            }
            say(&format!("  NOT TAKEN: your main as it is does not pass it, so it would stop every change. To take it all the same: {flag} {} --even-red", quote(&t.command)));
        }
        Ok(tried.filter(|t| t.end == End::Passed))
    }

    fn setting(&self, key: &str) -> Option<String> {
        // fail-open-allow: a file that does not read is refused by the writer below, in its own words
        let doc: Value = serde_json::from_slice(&std::fs::read(self.fab_home.join(&self.name).join("settings.json")).ok()?).ok()?;
        doc[key].as_str().filter(|v| !v.trim().is_empty()).map(str::to_owned)
    }

    fn setting_words(&self, product: &str, key: &str) -> Vec<String> {
        let global = self.fleet_home.join("_global");
        let prod = if product == "fab" {
            fleetd_store::settings::products::Product::fab(
                &self.fab_home,
                Some(&global),
                fleetd_store::settings::catalog::Catalog::shipped_fab_arc(),
            )
        } else {
            fleetd_store::settings::products::Product::fleet(
                &global,
                Some(&self.fab_home),
                fleetd_store::settings::catalog::Catalog::shipped_fleet_arc(),
            )
        };
        let proj = (product == "fab").then_some(self.name.as_str());
        prod.lookup(key, proj)
            .and_then(|(v, _)| fleetd_store::settings::val::as_list(&v).map(|l| l.iter().filter_map(|w| w.as_str().map(str::to_owned)).collect()))
            .unwrap_or_default()
    }

    fn book(&self) -> Option<Value> {
        // fail-open-allow: without the book forget takes back what every add wrote, and says so
        serde_json::from_slice(&std::fs::read(self.land_file("added")).ok()?).ok()
    }

    fn write_book(&self, book: &Value) -> Result<(), String> {
        let path = self.land_file("added");
        let made = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|()| std::fs::write(&path, format!("{book}\n")));
        made.map_err(|e| format!("{}: {e}", path.display()))
    }

    fn set_git(&self, key: &str, value: Option<&str>) -> Result<(), String> {
        let ran = trunk_git(&self.root, &value.map_or_else(|| vec!["config", "--local", "--unset-all", key], |v| vec!["config", "--local", key, v]), false);
        // 5: there is no such key.
        if ran.ok() || value.is_none() && ran.code == 5 { Ok(()) } else { Err(format!("git config {key}: {}", ran.err.trim())) }
    }

    fn add(&self) -> Result<(), String> {
        let (apply, root) = (has(&self.flags, "--apply"), self.root.display().to_string());
        let ask = !apply && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
        let mut main = self.main(self.flag("--remote"), self.flag("--trunk"))?;
        let address = self.git(&["remote", "get-url", &main.remote]).map_or_else(String::new, |u| format!("{}, ", fleetd_land::right::http_clean_url(&u).unwrap_or(u)));
        say(&format!("{} in {root}: main is {} at {} ({}{}, {})", self.name, main.branch, main.remote, address, &main.sha[..main.sha.len().min(9)], main.age));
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
        // A command somebody set by hand stands where the found one would; it is tried and never written over by itself.
        let by_hand = |key: &str| self.setting(key).filter(|v| self.book().is_none_or(|b| b["settings"][key] != **v));
        let (gate, quick) = (by_hand(GATE), by_hand(QUICK));
        let test_of = |t: Option<&Tried>| match t {
            Some(t) if t.end != End::Passed => format!("Which command tells you the project still works? I ran {} on your main: {}. As it is it would stop every change; type yes to take it all the same.", t.command, t.words()),
            Some(t) => format!("Which command tells you the project still works? I ran {} on your main: {}.", t.command, t.words()),
            None => "Which command tells you the project still works? I found none.".into(),
        };
        let quick_of = |t: Option<&Tried>| match t {
            Some(t) => format!("Is there a faster command that finds a broken build? I found {}: {}.", t.command, t.words()),
            None => "Is there a faster command that finds a broken build? I found none.".into(),
        };
        let test = self.command(&main, "--test", gate.as_ref(), top.and_then(|t| t.test.as_ref()), &test_of, ask)?;
        let fast = self.command(&main, "--quick", quick.as_ref(), top.and_then(|t| t.quick.as_ref()), &quick_of, ask)?;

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
        say(&format!("  Main:         {} at {}", main.branch, main.remote));
        say(&format!("  Test:         {}", shown(&test, "none, so no tests will run")));
        say(&format!("  Quick check:  {}", shown(&fast, "none")));
        say(&format!("  Flagged:      {}", if risky.is_empty() { "none".into() } else if self.flag("--risky").is_some() || ask { risky.join(", ").chars().take(400).collect() } else { format!("{named}; found by their names, some may be missing") }));
        if !risky.is_empty() {
            say("                by default (flag) a change of these lands, stands in your Work veto list (one press takes it out), and asks another model family to read it; to wait for a reader first, set land.dangers_mode to read_first");
        }
        if public.is_some() {
            say(&format!("  Public:       everybody can read it; changes go there {}", if yes { "without asking you" } else { "only after your yes" }));
        }
        if let Some(line) = self.land_engine_hint() {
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
            say("\nNothing is written yet. To take this:");
            say(&format!("  fleet projects add {} --name {} --remote {} --trunk refs/heads/{} --test {} --quick {} --risky {look}{public}{red} --apply", quote(&root), quote(&self.name), quote(&main.remote), quote(&main.branch), one(&test), one(&fast)));
            return Ok(());
        }
        if ask && !matches!(asked("Write this?", "yes")?.as_str(), said if said.is_empty() || is_yes(said)) {
            return Err("nothing was written".into());
        }
        self.write(&main, &[(GATE, &test), (QUICK, &fast)], &risky, public.filter(|_| yes).as_deref(), ask)
    }

    /// The address of a repository that answers without a login, as the setting for public pushes names it.
    fn public(&self, main: &Main) -> Option<String> {
        let url = self.git(&["remote", "get-url", "--push", &main.remote])?;
        let plain = fleetd_infra::routeread::normalize_remote(&url);
        if plain.starts_with('/') || !plain.contains('/') || !plain.split('/').next().is_some_and(|host| host.contains('.')) {
            return None;
        }
        if fleetd_land::right::probe_anonymous(&format!("https://{plain}.git")) != fleetd_land::right::AnonProbe::Public {
            return None;
        }
        // The setting names GitHub by OWNER/REPO and another host by the address without a name in it.
        plain.strip_prefix("github.com/").map(str::to_owned).or_else(|| fleetd_land::right::http_clean_url(&url))
    }

    fn write(&self, main: &Main, settings: &[(&str, &Option<Tried>)], risky: &[String], outward: Option<&str>, ask: bool) -> Result<(), String> {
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
        // The book of what was written goes down before the first write: a failure after it still lets
        // `fleet projects forget` take back the git config this is about to change.
        self.write_book(&book)?;
        for (key, want, _, held) in &other {
            self.set_git(key, Some(want))?;
            say(&format!("  {key} was {held} and is {want} now"));
        }
        let reason = self.flag("--reason").unwrap_or("registered explicitly via `fleet projects add`");
        let listed = self.call("fleet", &["projects", "add", &root, "--name", &self.name, "--reason", reason, "--remote", &main.remote, "--trunk", &reference, "--list-only", "--apply"]);
        let listed = listed.map_err(|why| format!("it is not on the list of projects: {why}"))?;
        listed.lines().filter(|l| l.contains("team: ")).for_each(|l| say(&format!("  {}", l.trim())));
        if self.nodes() {
            match self.call("fleet", &["projects", "onboard", &self.name, "--apply"]) {
                Ok(line) if !line.trim().is_empty() => say(&format!("  {}", line.trim())),
                Ok(_) => {}
                Err(why) => say(&format!("  fab onboard: {why}")),
            }
        }
        let because = format!("fleet projects add: tried on main {}", &main.sha[..main.sha.len().min(9)]);
        let missing = self.write_settings_with(settings, risky, outward, &because, &mut book, |program, args| self.call(program, args))?;
        if settings.iter().any(|(_, t)| t.as_ref().is_some_and(|t| t.end != End::Passed)) {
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
            Ok(_) => say("Ready. In a finished branch, type: fleet land enter"),
            Err(why) => say(&format!("NOT READY YET: {why}")),
        }
        if let Some(line) = self.land_engine_hint() {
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
    /// with its refusal (which names who may set it). Updates `book` only after each write succeeds.
    fn write_settings_with<F>(
        &self,
        settings: &[(&str, &Option<Tried>)],
        risky: &[String],
        outward: Option<&str>,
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
            match call(program, &args) {
                Ok(_) => {
                    if program == "fab" {
                        book["settings"][key] = json!(words.last());
                    } else {
                        book["outward"] = json!(words.last());
                    }
                    self.write_book(book)?;
                    Ok(())
                }
                Err(why) => {
                    missing.push((key.to_owned(), why));
                    Ok(())
                }
            }
        };
        for (key, tried) in settings {
            let (want, stands) = (tried.as_ref().map(|t| if t.job.is_some() { self.on_fab(&t.command, "") } else { t.command.clone() }), self.setting(key));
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
            let held_risky = self.setting_words("fab", RISKY);
            let add_risky: Vec<&str> = risky
                .iter()
                .filter(|w| !held_risky.iter().any(|h| h == *w))
                .map(String::as_str)
                .collect();
            if !add_risky.is_empty() {
                let words: Vec<&str> = add_risky.iter().flat_map(|w| ["--add", *w]).collect();
                set("fab", RISKY, &words, book, &mut call, &mut missing)?;
            }
        }
        if let Some(slug) = outward {
            let held_outward = self.setting_words("fleet", OUTWARD);
            if !held_outward.iter().any(|h| h == slug) {
                set("fleet", OUTWARD, &["--add", slug], book, &mut call, &mut missing)?;
            }
        }
        Ok(missing)
    }

    /// Everything of this project that add wrote, and what it leaves.
    fn forget(&self) -> Result<(), String> {
        let (apply, keep_log) = (has(&self.flags, "--apply"), has(&self.flags, "--keep-log"));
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
        let names: Vec<String> = read(self.fleet_home.join("_global/registry.json"))["projects"].as_object().map(|p| p.keys().cloned().collect()).unwrap_or_default();
        let mine = |file: &str| {
            let of = |name: &str| file == name || file.strip_prefix(name).is_some_and(|rest| rest.starts_with('.'));
            of(&self.name) && !names.iter().any(|n| n.len() > self.name.len() && n.starts_with(&self.name) && of(n))
        };
        let dir = self.fleet_home.join(fleetd_land::desk::DIR);
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten().filter(|e| e.file_name().to_str().is_some_and(mine)).map(|e| e.path()).collect();
        files.sort();
        let (own, log): (Vec<PathBuf>, Vec<PathBuf>) = files.into_iter().partition(|f| *f == self.land_file("added") || *f == self.land_file("tried"));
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
        say(&format!("  {}", fleetd_housekeeping::member_rights::member_rights_took_back(&self.fleet_home, &self.fab_home, &self.name, &std::env::var("FLEET_CHAT_NAME").unwrap_or_default())));
        for file in own.iter().chain(log.iter().filter(|_| log_goes)) {
            let gone = if file.symlink_metadata().is_ok_and(|m| m.is_dir()) { std::fs::remove_dir_all(file) } else { std::fs::remove_file(file) };
            gone.map_err(|e| format!("{}: {e}", file.display()))?;
        }
        say(&format!("Done. To have it again: fleet projects add {}", quote(&self.root.display().to_string())));
        Ok(())
    }
}

fn land_engine_hint_in(unit_dir: &Path, land_log: &Path, project: &str) -> Option<String> {
    let running = land_log.is_file() && !fleetd_land::log::Rows::lock_free(land_log);
    fleetd_release::units::land_engine_start_hint(unit_dir, project, running)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: release: project setup must report off + start command when template is installed and stay silent otherwise
    #[test]
    fn land_engine_summary_names_project_instance_and_template() {
        let dir = std::env::temp_dir().join(format!("project-setup-land-hint-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let units = dir.join("systemd-user");
        let log = dir.join("shop.jsonl");
        std::fs::create_dir_all(&units).unwrap();

        assert_eq!(land_engine_hint_in(&units, &log, "shop"), None, "silent without template");

        std::fs::write(units.join("land-engine@.service"), "[Unit]\nDescription=landing engine for %i\n").unwrap();
        assert_eq!(
            land_engine_hint_in(&units, &log, "shop").as_deref(),
            Some("Landing engine: off. Start it: systemctl --user enable --now land-engine@shop"),
        );
        assert_eq!(land_engine_hint_in(&units, &log, "bad/name"), None);

        std::fs::write(&log, b"").unwrap();
        let _held = fleetd_infra::fs::LockGuard::try_exclusive(&log).expect("hold engine lock");
        assert_eq!(land_engine_hint_in(&units, &log, "shop"), None, "silent when engine is running");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: false-green: a command that is red on the project's own main, or that ran no test, is set as its test without a word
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
        let ask = |flags: &[&str], found: &str| {
            let flags = flags.iter().map(|f| (*f).to_owned()).collect();
            let setup = Setup { fleet_home: home.join("fleet"), fab_home: home.join("fab"), door_path: "/usr/bin:/bin".into(), root: root.clone(), name: "shop".into(), flags };
            let main = setup.main(None, None).unwrap();
            setup.command(&main, "--test", None, Some(&found.to_owned()), &|_| String::new(), false).map(|t| t.map(|t| (t.command.clone(), t.words())))
        };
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
        let setup = Setup { fleet_home, fab_home, door_path: "/usr/bin:/bin".into(), root: home.join("shop"), name: "shop".into(), flags: vec!["--apply".into()] };
        let gate_tried = Some(Tried { command: "cargo test".into(), end: End::Passed, seconds: 1.0, count: Some("3 tests".into()), said: String::new(), job: None });
        let quick_tried = Some(Tried { command: "cargo check".into(), end: End::Passed, seconds: 0.5, count: None, said: String::new(), job: None });
        let mut book = json!({"git": {}, "settings": {}, "outward": null});
        let mut calls = Vec::new();
        let missing = setup.write_settings_with(&[(GATE, &gate_tried), (QUICK, &quick_tried)], &["guard=deploy/**".into()], Some("acme/shop"), "rerun", &mut book, |_, a| {
            calls.push(a[2].to_owned());
            Ok(String::new())
        }).unwrap();
        assert!(missing.is_empty() && calls == vec![QUICK] && book["settings"][QUICK] == json!("cargo check") && book["settings"][GATE].is_null(), "{calls:?} {missing:?}");
        let (mut calls2, mut book2) = (Vec::new(), json!({"git": {}, "settings": {}, "outward": null}));
        let missing2 = setup.write_settings_with(&[(GATE, &gate_tried), (QUICK, &quick_tried)], &["guard=deploy/**".into(), "money=billing/**".into()], Some("acme/other"), "partial", &mut book2, |p, a| {
            calls2.push(format!("{p}:{}", a[2]));
            if a[2] == RISKY { Err("fab: capability_denied: land.risky_paths — ask @lead-seat".into()) } else { Ok(String::new()) }
        }).unwrap();
        assert_eq!(calls2, vec!["fab:land.quick_cmd", "fab:land.risky_paths", "fleet:judge.outward_allowed"]);
        assert!(missing2.len() == 1 && missing2[0].0 == RISKY && missing2[0].1.contains("ask @lead-seat") && book2["settings"][RISKY].is_null() && book2["outward"] == json!("acme/other"));
        let _ = std::fs::remove_dir_all(&home);
    }
}
