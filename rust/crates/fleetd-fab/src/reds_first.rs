//! What a cargo test job of a seat is told before it runs, read from its own words and from its lane's runs before it: - A whole crate or program asked again runs a part: the tests red since the run that answered it, those of the files the lane changed since, and the test files that name what it changed.
//!
//! failure_debug.sh runs them and says so in the log. Only a seat's own ask gets them (own_ask): a landing, a gate, a push's
//! tests or any program's own pass runs what it asked, whole and at once.

use crate::compiler_use::{split_shell_commands, tokenize_shell};
use crate::engine::log_says::{RedTest, MAX_RED_TESTS, RED_TESTS_KEY};
use crate::store::{JobRecord, JobState};
use crate::FabError;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// On a finished job that ran a part of a whole ask: the job that answered the rest.
pub(crate) const AGAIN_KEY: &str = "again_of";
pub(crate) const AGAIN_LINE: &str = "[fab.test.again] a part of what was asked: ";
/// The word before cargo that asks for all of it.
pub(crate) const WHOLE: &str = "FAB_WHOLE=1";
pub(crate) const NO_TEST_RAN: &str = "[fab.test.again] NO TEST RAN: ";
/// `fab.test.reds_first_max_age_min`: how old the run that answered the rest may be; 0: every ask runs whole.
const DEFAULT_MAX_AGE_MIN: u64 = 240;
/// `fab.test.unknown_name`: whether a name is looked for before the build.
const DEFAULT_UNKNOWN_NAME: bool = true;
/// Commands that neither build nor change the tree, so a part of the tests may run for all.
const BESIDE: &str = "cd set echo printf exit true test [ date wait tail head grep egrep tee cat sort uniq cut wc tr";
/// Those of them that may keep cargo's own count of its tests out of the log.
const CUTS: &str = "tail head grep egrep cut uniq";
const PLAIN_REDIRECTS: [&str; 5] = ["2>&1", "2>/dev/null", "&>/dev/null", ">/dev/null", ">&2"];

/// What failure_debug.sh gets, each empty for nothing.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Before {
    /// The script that runs a part of what was asked, in its place.
    pub(crate) again: String,
    /// What the log says at its end: of a part always, of a whole run when it was red.
    pub(crate) say: String,
    /// The test names of the one cargo test asked for.
    pub(crate) names: String,
    /// Whether the log will hold cargo's whole count for them.
    pub(crate) counted: bool,
}

/// The project's two settings.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Rules { max_age_min: u64, unknown_name: bool }

pub(crate) fn rules(doc: Option<&Value>) -> Result<Rules, FabError> {
    let test = doc.and_then(|d| d.get("fab")).and_then(|f| f.get("test"));
    let Some(test) = test else { return Ok(Rules { max_age_min: DEFAULT_MAX_AGE_MIN, unknown_name: DEFAULT_UNKNOWN_NAME }) };
    Ok(Rules {
        max_age_min: match test.get("reds_first_max_age_min") {
            None => DEFAULT_MAX_AGE_MIN,
            Some(v) => v.as_u64().ok_or_else(|| FabError::bad_request("fab.test.reds_first_max_age_min must be a whole number of minutes (0: off)"))?,
        },
        unknown_name: match test.get("unknown_name") {
            None => DEFAULT_UNKNOWN_NAME,
            Some(v) => v.as_bool().ok_or_else(|| FabError::bad_request("fab.test.unknown_name must be true or false"))?,
        },
    })
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CargoTest {
    /// The folder a `cd` before this run put cargo in; the line of it carries the cd, so a rerun fits its job's own form.
    dir: String,
    manifest: String,
    packages: Vec<String>,
    /// `--lib`, `--test NAME`, ...; none: every target.
    targets: Vec<String>,
    /// What changes the build: features, profile, target.
    build: Vec<String>,
    names: Vec<String>,
    exact: bool,
    ignored: bool,
    skips: bool,
}

impl CargoTest {
    /// The words after `cargo test`; None with a word not known here.
    fn read(words: &[String]) -> Option<Self> {
        let (mut out, mut ours, mut words) = (Self::default(), true, words.iter().map(String::as_str));
        while let Some(word) = words.next() {
            let (flag, held) = word.split_once('=').filter(|_| word.starts_with("--")).map_or((word, None), |(f, v)| (f, Some(v)));
            let mut value = || held.or_else(|| words.next()).map(str::to_owned);
            match flag {
                "--" if ours => ours = false,
                "-p" | "--package" if ours => out.packages.push(value()?),
                "--manifest-path" if ours => out.manifest = value()?,
                "--test" | "--bin" | "--bench" | "--example" if ours => out.targets.push(format!("{flag} {}", value()?)),
                "--lib" | "--bins" | "--tests" if ours => out.targets.push(flag.to_owned()),
                "--features" | "-F" | "--profile" | "--target" if ours => out.build.push(format!("{} {}", if flag == "-F" { "--features" } else { flag }, value()?)),
                "--release" | "--all-features" | "--no-default-features" if ours => out.build.push(flag.to_owned()),
                "-j" | "--jobs" | "--color" if ours => { value()?; }
                "--offline" | "--locked" | "--frozen" | "--no-fail-fast" | "-v" | "--verbose" if ours => {}
                "-q" | "--quiet" => {}
                "--exact" if !ours => out.exact = true,
                "--ignored" | "--include-ignored" if !ours => out.ignored = true,
                "--skip" if !ours => { value()?; out.skips = true; }
                "--test-threads" | "--color" | "--format" if !ours => { value()?; }
                "--nocapture" | "--no-capture" | "--show-output" if !ours => {}
                _ if word.starts_with('-') => return None,
                _ => out.names.push(word.to_owned()),
            }
        }
        out.build.sort();
        Some(out)
    }

    /// Its packages by name; cargo's own when it names none and its manifest is a crate's.
    fn packages(&self) -> Vec<&str> {
        if !self.packages.is_empty() { return self.packages.iter().map(String::as_str).collect(); }
        self.manifest.strip_suffix("/Cargo.toml").and_then(|dir| dir.rsplit('/').next()).filter(|name| !matches!(*name, "." | "..")).into_iter().collect()
    }

    /// Every test of its targets.
    fn whole(&self) -> bool { self.names.is_empty() && !self.skips && !self.ignored }

    fn asks(&self, target: &str) -> bool {
        self.targets.is_empty() || self.targets.iter().any(|t| t == target || (t == "--tests" && (target == "--lib" || target.starts_with("--test "))))
    }

    /// Whether this whole run held every test of the whole run `other`.
    fn held(&self, other: &Self) -> bool {
        let packages = self.packages();
        self.whole() && self.build == other.build && other.packages().iter().all(|p| packages.contains(p))
            && (self.targets.is_empty() || (!other.targets.is_empty() && other.targets.iter().all(|t| self.asks(t))))
    }

    /// Whether each of its words is one for the shell too.
    fn plain(&self) -> bool {
        self.names.iter().chain(&self.packages).all(|w| plain_word(w)) && [&self.manifest, &self.dir].iter().all(|w| w.is_empty() || plain_word(w))
            && self.build.iter().chain(&self.targets).all(|w| w.split(' ').all(|w| plain_word(w.trim_start_matches("--"))))
    }

    /// The run as a shell line; every word of it is plain (plain_word). A `cd` before it in its job comes along, so the line
    /// keeps the form of the job it came from.
    fn line(&self) -> String {
        let mut words = vec!["cargo test".to_owned()];
        if !self.manifest.is_empty() { words.push(format!("--manifest-path {}", self.manifest)); }
        words.extend(self.build.iter().cloned());
        words.extend(self.packages.iter().map(|p| format!("-p {p}")));
        words.extend(self.targets.iter().cloned());
        if !self.names.is_empty() { words.push("--".to_owned()); }
        if self.exact { words.push("--exact".to_owned()); }
        words.extend(self.names.iter().cloned());
        let line = words.join(" ");
        if self.dir.is_empty() { line } else { format!("cd {} && {line}", self.dir) }
    }
}

/// The cargo test runs of a command that does nothing else to the tree, and whether it cuts what they print; None for any
/// other command, and where a part of it cannot be read.
fn read(argv: &[String]) -> Option<(Vec<CargoTest>, bool)> {
    walk(&commands_of(argv)?)
}

/// The script a job asked in a subfolder of the repo is rerouted through: the folder stands as `$1`, and the words after
/// the `$0` are what runs. Read through it as programs.rs reads a script's own operands, or a rerouted ask is no command at all.
const REROUTE: &str = r#"cd "$1" && shift && exec "$@""#;

/// The commands of a script as word lists. A `bash -c` script is split into them, a reroute through its operands; any other
/// argv is one command.
fn commands_of(argv: &[String]) -> Option<Vec<Vec<String>>> {
    // `fab test` puts the caller's own word before a script too.
    let argv = match argv { [env, whole, rest @ ..] if env == "env" && whole == WHOLE => rest, all => all };
    match argv {
        [shell, flags, script, _zero, rest @ ..]
            if matches!(shell.rsplit('/').next(), Some("sh" | "bash")) && flags.starts_with('-') && flags.ends_with('c') && script == REROUTE => {
            Some(vec![vec!["cd".to_owned(), rest[0].clone()], rest[1..].to_vec()])
        }
        [shell, flags, script] if matches!(shell.rsplit('/').next(), Some("sh" | "bash")) && flags.starts_with('-') && flags.ends_with('c') => {
            let script = PLAIN_REDIRECTS.iter().fold(script.clone(), |s, r| s.replace(r, " "));
            if script.contains(['<', '>', '`']) { return None; }
            split_shell_commands(&script)
        }
        _ => Some(vec![argv.to_vec()]),
    }
}

/// The cargo test runs of a command that does nothing else to the tree, and whether it cuts what they print; None for any
/// other command, and where a part of it cannot be read. A `cd` stands over every run after it, so their lines carry it.
fn walk(commands: &[Vec<String>]) -> Option<(Vec<CargoTest>, bool)> {
    let (mut runs, mut cut, mut dir) = (Vec::new(), false, String::new());
    for command in commands {
        let command = match command.as_slice() { [timeout, _, rest @ ..] if timeout == "timeout" => rest, all => all };
        let command = match command { [env, whole, rest @ ..] if env == "env" && whole == WHOLE => rest, [whole, rest @ ..] if whole == WHOLE => rest, all => all };
        match command {
            [] => {}
            [cargo, test, rest @ ..] if cargo == "cargo" && test == "test" => {
                let mut run = CargoTest::read(rest)?;
                run.dir = dir.clone();
                runs.push(run);
            }
            [one] if crate::kind_identity::is_assign(one) && !one.contains("$(") => {}
            [name, rest @ ..] if BESIDE.split(' ').any(|b| b == name) => {
                if name == "cd" { dir = rest.first().cloned().unwrap_or_default(); }
                cut |= CUTS.split(' ').any(|c| c == name);
            }
            _ => return None,
        }
    }
    (!runs.is_empty()).then_some((runs, cut))
}

/// What a job builds and tests with cargo, as the pool its runs are learned in: its family, its crates in order,
/// whether every test run of it names tests, and its targets. None where a crate stands in a variable.
pub(crate) fn tests_of(family: Option<&str>, argv: &[String]) -> Option<String> {
    use std::collections::BTreeSet;
    let family = family?;
    let (mut crates, mut targets, mut any, mut tests, mut named) = (BTreeSet::new(), BTreeSet::new(), false, false, true);
    for call in crate::programs::Programs::of(argv).cargo {
        let (verb, rest) = call.split_first()?;
        if !["test", "nextest", "bench", "build", "check", "clippy", "run", "doc"].contains(&verb.as_str()) { continue; }
        let testing = matches!(verb.as_str(), "test" | "nextest" | "bench");
        let CargoWords { mut own, dir, targets: more, names } = cargo_words(rest);
        targets.extend(more);
        if own.is_empty() { own.push(dir.unwrap_or_else(|| "(here)".to_owned())); }
        if own.iter().any(|c| c != "(all)" && c != "(here)" && !plain_word(c)) { return None; }
        crates.extend(own);
        any = true; tests |= testing; named &= !testing || !names.is_empty();
    }
    // An interpreter says nothing of the work: its script's own runs do.
    if !any && crate::programs::is_interpreter(family) {
        return crate::programs::Programs::of(argv).whole().filter(|script| !script.contains(TESTS_MARK)).map(|script| format!("{family}{TESTS_MARK}{script}"));
    }
    let part = |words: BTreeSet<String>, mark: &str| crate::programs::cut_name(&words.into_iter().collect::<Vec<_>>().join(mark));
    any.then(|| {
        let of = format!("{family}{TESTS_MARK}{}{}", part(crates, TESTS_MARK), if tests && named { ", by name" } else { "" });
        if targets.is_empty() { of } else { format!("{of}{TARGETS_MARK}{}", part(targets, " ")) }
    })
}

/// What one cargo call's words after its verb name: its packages, its manifest's folder, its targets, and every other
/// word that is no flag, which for a test are the names it filters by.
struct CargoWords {
    own: Vec<String>,
    dir: Option<String>,
    targets: Vec<String>,
    names: Vec<String>,
}

fn cargo_words(rest: &[String]) -> CargoWords {
    let (mut out, mut ours) = (CargoWords { own: Vec::new(), dir: None, targets: Vec::new(), names: Vec::new() }, true);
    let mut words = rest.iter();
    while let Some(word) = words.next() {
        let (flag, held) = word.split_once('=').filter(|_| word.starts_with("--")).map_or((word.as_str(), None), |(f, v)| (f, Some(v)));
        let mut value = || held.or_else(|| words.next().map(String::as_str)).unwrap_or_default().to_owned();
        match flag {
            "--" => ours = false,
            "-p" | "--package" if ours => out.own.push(value()),
            "--workspace" | "--all" if ours => out.own.push("(all)".to_owned()),
            "--manifest-path" if ours => out.dir = value().strip_suffix("/Cargo.toml").and_then(|d| d.rsplit('/').next()).map(str::to_owned),
            "--test" | "--bin" | "--bench" | "--example" if ours => out.targets.push(format!("{flag} {}", value())),
            "--lib" | "--bins" | "--tests" | "--doc" | "--examples" | "--benches" | "--all-targets" if ours => out.targets.push(flag.to_owned()),
            "--features" | "-F" | "--profile" | "--target" | "--target-dir" | "--config" | "--color" | "-j" | "--jobs" | "--exclude" | "--message-format" | "-Z" if ours => { value(); }
            "--test-threads" | "--skip" | "--format" | "--color" if !ours => { value(); }
            // A number alone is the descriptor of a redirect (`2>&1`), never a test's name.
            _ if !word.starts_with('-') && !word.bytes().all(|b| b.is_ascii_digit()) => out.names.push(word.clone()),
            _ => {}
        }
    }
    out
}

/// The names each `cargo test` of a job's command filters by, one entry per call that runs tests, in order.
pub(crate) fn test_filters(argv: &[String]) -> Vec<Vec<String>> {
    crate::programs::Programs::of(argv).cargo.iter()
        .filter_map(|call| call.split_first())
        .filter(|(verb, rest)| *verb == "test" && !rest.iter().any(|w| w == "--no-run" || w == "--list"))
        .map(|(_, rest)| cargo_words(rest).names)
        .collect()
}

/// What stands between a family and the crates of `tests_of`, and between those and its targets.
pub(crate) const TESTS_MARK: &str = " -p ";
pub(crate) const TARGETS_MARK: &str = " : ";

fn plain_word(word: &str) -> bool {
    !word.is_empty() && !word.starts_with('-') && word.bytes().all(|b| b.is_ascii_alphanumeric() || b"_:./,-".contains(&b))
}

pub(crate) fn again_of(tail: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(tail);
    text.lines().rev().find_map(|l| [AGAIN_LINE, NO_TEST_RAN].into_iter().filter_map(|p| l.strip_prefix(p)).next()?.split(' ').next().map(str::to_owned))
}

/// Whether a seat asked for this job for itself: a class of its own (a landing, a gate, a push's tests, a keeper's run) is
/// the caller's to leave out; what a job says it serves tells a program's pass, a push and a land.
pub(crate) fn own_ask(job: &JobRecord) -> bool {
    let serves = |key: &str| job.extra.get("serves").and_then(|s| s.get(key)).is_some_and(|v| !v.is_null());
    serves("seat") && !["pass", "sha", "blocks", "land"].into_iter().any(serves) && !crate::incremental::judges(job)
}

fn lane(job: &JobRecord) -> Option<&str> {
    job.extra.get("serves")?.get("lane")?.as_str().filter(|l| !l.is_empty())
}

/// What `job` is told before it runs, beside a part (`Again::part`).
pub(crate) fn before(rules: Rules, job: &JobRecord) -> Before {
    let mut out = Before::default();
    if !own_ask(job) { return out; }
    let Some((asked, cut)) = read(&job.command) else { return out };
    if let ([one], true) = (asked.as_slice(), rules.unknown_name) {
        if one.names.iter().all(|n| plain_word(n)) {
            out.names = one.names.join(" ");
            out.counted = !cut || one.targets.len() == 1;
        }
    }
    if rules.max_age_min > 0 && lane(job).is_some() && asked.iter().all(CargoTest::whole) {
        out.say = format!("[fab.test.again] the same command again runs only the red tests and those of what you change; the landing runs the rest behind main; {WHOLE} before cargo runs all of it");
    }
    out
}

/// A seat's whole ask runs to its end: cargo stops at the first red program, and each ask after it then found the
/// next red.
pub(crate) fn to_the_end(job: &JobRecord, argv: &mut Vec<String>) {
    const TO_END: &str = "--no-fail-fast";
    let whole = own_ask(job) && read(&job.command).is_some_and(|(runs, _)| runs.iter().any(CargoTest::whole));
    if !whole || argv.iter().any(|w| w.contains(TO_END)) { return; }
    if let Some(at) = argv.windows(2).position(|w| w[0] == "cargo" && w[1] == "test") {
        argv.insert(at + 2, TO_END.to_owned());
    } else if let Some(script) = argv.iter_mut().find(|w| w.contains("cargo test")) {
        *script = script.replace("cargo test", &format!("cargo test {TO_END}"));
    }
}

/// A whole ask that a run of its lane has answered, and what may have changed the answer since.
pub(crate) struct Again {
    bare: PathBuf,
    asked: Vec<CargoTest>,
    from: String,
    minutes: u64,
    /// How many tests that run ran, where its record says.
    ran: Option<u64>,
    /// The trees actually tested and requested, including any patch.
    was: String,
    is: String,
    /// The tests red in that run or since, a run for each program.
    red: Vec<CargoTest>,
}

fn red_tests(job: &JobRecord) -> Vec<RedTest> {
    job.extra.get(RED_TESTS_KEY).and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default()
}

/// Whether the exit of `job`'s command is 0 only if every cargo test of it passed: a script holds cargo tests and `cd` alone,
/// joined by `&&`. A pipe behind one too where fab starts the script with pipefail (node_runner::with_pipefail, asked of the
/// same words), so the exit is cargo's own and not the last stage's. `;`, `||`, a subshell, `set` or `exit` can end green past
/// a test that is red or never ran.
fn exit_proves(job: &JobRecord) -> bool {
    let argv = job.command.as_slice();
    let mut started = job.command.clone();
    if job.extra.get("kind").and_then(Value::as_str) == Some("TEST") { crate::node_runner::with_pipefail(&mut started); }
    let pipefail = started != argv;
    let argv = match argv { [env, whole, rest @ ..] if env == "env" && whole == WHOLE => rest, all => all };
    let [shell, flags, script] = argv else { return true };
    if !(matches!(shell.rsplit('/').next(), Some("sh" | "bash")) && flags.starts_with('-') && flags.ends_with('c')) { return true; }
    let script = PLAIN_REDIRECTS.iter().fold(script.trim_end().to_owned(), |s, r| s.replace(r, " "));
    tokenize_shell(&script).is_some_and(|tokens| {
        tokens.iter().all(|(t, operator)| !operator || t == "&&" || (pipefail && (t == "|" || t == "|&")))
            // The first command of each pipeline; what stands behind a pipe only reads it.
            && tokens.split(|(t, operator)| *operator && t == "&&").all(|c| c.first().is_none_or(|(w, _)| w == "cd" || !BESIDE.split(' ').any(|b| b == w)))
    })
}

/// Whether `job` said of every test of `asked` whether it is red: a part did not, nor one that did not build, that a wall cut
/// or whose own pipe kept names out of the log.
fn answered(job: &JobRecord, asked: &[CargoTest]) -> bool {
    let Some((runs, cut)) = read(&job.command) else { return false };
    // Only cargo's own names say which cargo tests a run left red.
    let red = red_tests(job).iter().filter(|t| !matches!(t, RedTest::Python { .. })).count();
    let ended = match job.state {
        JobState::Succeeded => exit_proves(job) && !job.extra.contains_key("reason") && job.extra.get("tests_ran").and_then(Value::as_u64).is_some_and(|n| n > 0),
        _ => (1..MAX_RED_TESTS).contains(&red) && runs.len() == 1 && !cut,
    };
    ended && !job.extra.contains_key(AGAIN_KEY) && asked.iter().all(|a| runs.iter().any(|r| r.held(a)))
}

/// None: `job` runs what it asked. `jobs` holds the finished ones.
pub(crate) fn again<'a>(rules: Rules, job: &JobRecord, jobs: impl Iterator<Item = &'a JobRecord>, now_ms: u64, bare: &Path) -> Option<Again> {
    let mine = lane(job).filter(|_| own_ask(job) && !job.command.iter().any(|w| w.contains(WHOLE)))?;
    let (asked, _) = read(&job.command)?;
    if !asked.iter().all(|a| a.whole() && a.plain() && !a.packages().is_empty()) { return None; }
    let max_age_ms = rules.max_age_min.saturating_mul(60_000);
    let mut ended: Vec<&JobRecord> = jobs
        .filter(|j| j.job_id != job.job_id && j.project == job.project && j.repo == job.repo && lane(j) == Some(mine) && own_ask(j))
        .filter(|j| matches!(j.state, JobState::Succeeded | JobState::Failed) && j.finished_ms.is_some_and(|t| t.saturating_add(max_age_ms) > now_ms))
        .collect();
    ended.sort_by_key(|j| std::cmp::Reverse(j.finished_ms));
    let at = ended.iter().position(|j| answered(j, &asked))?;
    let mut red: Vec<CargoTest> = Vec::new();
    for test in ended[..=at].iter().flat_map(|j| red_tests(j)) {
        let RedTest::Cargo { crate_name, target, test, .. } = test else { continue };
        let (package, target) = crate_name.zip(target)?;
        let Some(ask) = asked.iter().find(|a| a.packages().contains(&package.as_str()) && a.asks(&target)) else { continue };
        let run = CargoTest { packages: vec![package], targets: vec![target], names: vec![test], exact: true, ..ask.clone() };
        if !run.plain() || run.targets[0] == "--doc" { return None; }
        match red.iter_mut().find(|r| r.packages == run.packages && r.targets == run.targets && r.build == run.build) {
            Some(held) if held.names.contains(&run.names[0]) => {}
            Some(held) => held.names.extend(run.names),
            None => red.push(run),
        }
    }
    let text = |j: &JobRecord, key: &str| j.extra.get(key).and_then(Value::as_str).map(str::to_owned);
    Some(Again {
        bare: bare.to_owned(), asked, red, from: ended[at].job_id.clone(),
        minutes: now_ms.saturating_sub(ended[at].finished_ms?) / 60_000,
        // A cut log counts a part of what ran.
        ran: ended[at].extra.get("tests_ran").and_then(Value::as_u64).filter(|_| read(&ended[at].command).is_some_and(|(_, cut)| !cut)),
        was: text(ended[at], "tree")?, is: text(job, "tree")?,
    })
}

impl Again {
    fn git(&self, args: &[&str]) -> Option<String> {
        const CAP: usize = 4 << 20;
        let got = fleetd_infra::child::capped(crate::requirements::source_git(&self.bare).args(args), None, std::time::Duration::from_secs(10), CAP).ok()?;
        // grep ends 1 where nothing matches.
        ((got.ok() || (args[0] == "grep" && got.code() == Some(1))) && got.out.len() < CAP).then(|| got.out_text())
    }

    /// The part to run and what the log says of it; None where the sources do not say which tests a changed file has.
    pub(crate) fn part(&self) -> Option<(String, String)> {
        // A patch or older ref can put a file back to main's bytes, undoing the very fix under test.
        // Only the two job trees count. Even equal IDs must resolve in the source store.
        for id in [&self.was, &self.is] {
            if !matches!(id.len(), 40 | 64) || !id.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        }
        let diff = self.git(&["diff-tree", "-r", "-z", "--name-only", "--no-renames", &self.was, &self.is, "--"])?;
        let own: BTreeSet<String> = diff.split_terminator('\0').map(str::to_owned).collect();
        if own.is_empty() != (self.was == self.is) { return None; }
        let mut runs = self.red.clone();
        let of = if own.is_empty() { BTreeMap::new() } else { self.tests_of(&own)? };
        for ((package, target), names) in of {
            let names: Vec<String> = if names.contains("") { Vec::new() } else { names.into_iter().collect() };
            let ask = self.asked.iter().find(|a| a.packages().contains(&package.as_str()) && a.asks(&target))?;
            runs.push(CargoTest { packages: vec![package], targets: vec![target], names, ..ask.clone() });
        }
        if !runs.iter().all(CargoTest::plain) { return None; }
        let mut script = "r=0".to_owned();
        for run in &runs { script.push_str(&format!("\n({}) || r=$?", run.line())); }
        script.push_str("\nexit $r");
        let red: usize = self.red.iter().map(|r| r.names.len()).sum();
        let ran = self.ran.map_or_else(|| "all of it".to_owned(), |n| format!("{n} tests"));
        Some((script, if runs.is_empty() {
            format!("{NO_TEST_RAN}{} answered all of it {} min ago ({ran}). This ran nothing: no test of it was red since, and no file it changed since holds one. All of it: {WHOLE} before cargo", self.from, self.minutes)
        } else {
            format!("{AGAIN_LINE}{} answered all of it {} min ago. This ran the {red} tests red since, and those of and about the {} files changed since; the landing runs the rest behind main. All of it: {WHOLE} before cargo", self.from, self.minutes, own.len())
        }))
    }

    /// The tests of the changed files `own` and of the test files that name one: for a package and its target the filters, one
    /// of them empty for the whole program.
    fn tests_of(&self, own: &BTreeSet<String>) -> Option<BTreeMap<(String, String), BTreeSet<String>>> {
        let packages: BTreeSet<&str> = self.asked.iter().flat_map(CargoTest::packages).collect();
        let any = packages.iter().copied().collect::<Vec<_>>().join("|");
        let grep = |flag: &str, pattern: &str, paths: &[String]| {
            let mut args = vec!["grep", flag, pattern, self.is.as_str(), "--"];
            args.extend(paths.iter().map(String::as_str));
            let text = self.git(&args)?;
            Some(text.lines().filter_map(|l| l.split_once(':')).map(|(_, l)| l.to_owned()).collect::<Vec<_>>())
        };
        // Each asked package's folder.
        let mut folders: BTreeMap<String, String> = BTreeMap::new();
        for line in grep("-E", &format!("^name *= *\"({any})\""), &[":(glob)**/Cargo.toml".to_owned()])? {
            let (at, name) = line.split_once("Cargo.toml:")?;
            if folders.insert(name.split('"').nth(1)?.to_owned(), at.to_owned()).is_some_and(|other| other != at) { return None; }
        }
        if folders.len() != packages.len() { return None; }
        // Which test file declares which module: a file nobody declares is a target of its own.
        let mut holders: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        let tests: Vec<String> = folders.values().map(|dir| format!("{dir}tests")).collect();
        for line in grep("-E", "^ *(pub(\\([a-z]+\\))? )?mod [A-Za-z0-9_]+;", &tests)? {
            let (path, module) = line.split_once(':')?;
            let module = module.split_once("mod ")?.1.split(';').next()?;
            for (package, dir) in &folders {
                if path.starts_with(&format!("{dir}tests/")) { holders.entry((package.clone(), module.to_owned())).or_default().insert(module_of(path)?.to_owned()); }
            }
        }
        let mut held: BTreeSet<(String, String)> = BTreeSet::new();
        for (package, dir) in &folders {
            let lines = grep("-E", r#"#\[\s*path\s*=\s*"[^"]+\.rs"\]"#, &[format!(":(glob){dir}src/**/*.rs")])?;
            for line in lines {
                // Each line is "file:path-attribute"; the attribute's quoted path is relative to the file that holds it.
                let Some((at, content)) = line.split_once(':') else { continue };
                let Some(held_path) = content.split_once('"').and_then(|(_, rest)| rest.split_once('"')).map(|(p, _)| p.to_owned()).filter(|p| p.ends_with(".rs")) else { continue };
                let holder_dir = at.rsplit_once('/').map(|(d, _)| d.to_owned()).unwrap_or_default();
                let resolved = normalize(&format!("{holder_dir}/{held_path}"));
                if resolved.starts_with(&format!("{dir}tests/")) {
                    held.insert((package.clone(), resolved));
                }
            }
        }
        // A module name alone may filter down to zero tests. Require test evidence in every changed file,
        // including when another file maps cleanly or earlier reds already supply a run. Deleted files fail too.
        if own.iter().any(|path| !plain_word(path) || !path.ends_with(".rs") || path.contains(':')) { return None; }
        let paths: Vec<_> = own.iter().cloned().collect();
        let tested = grep("-lE", r"^[[:space:]]*#\[(test|[[:alnum:]_]+::test)(\(|\])", &paths)?;
        if tested.into_iter().collect::<BTreeSet<_>>() != *own { return None; }
        let mut out: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        let mut covered = BTreeSet::new();
        let mut record = |path: &str, package: &String, target: String, filter: String| {
            // Related tests outside the ask are optional, but cannot cover a changed path.
            if !self.asked.iter().any(|a| a.packages().contains(&package.as_str()) && a.asks(&target)) { return; }
            covered.insert(path.to_owned());
            out.entry((package.clone(), target)).or_default().insert(filter);
        };
        let (mut names, mut files) = (BTreeSet::new(), BTreeSet::new());
        for path in own {
            if matches!(path.rsplit('/').next()?, "build.rs" | "lib.rs" | "main.rs") { return None; }
            let module = module_of(path)?;
            names.insert(format!(r"\<{module}\>(::|\.rs|[,}}])"));
            names.insert(format!(r"::\<{module}\>"));
            if let Some((package, dir)) = folders.iter().find(|(_, dir)| path.starts_with(&format!("{dir}src/"))) {
                if path.starts_with(&format!("{dir}src/bin/")) { return None; }
                record(path, package, "--lib".to_owned(), format!("{module}::"));
            } else {
                files.insert(path.clone());
            }
        }
        files.extend(grep("-lE", &names.into_iter().collect::<Vec<_>>().join("|"), &[":(glob)**/tests/**/*.rs".to_owned()])?);
        for path in &files {
            // A file in an asked library's own sources is one of its modules (src/k/tests/mod.rs): it runs with --lib under
            // the folder that holds it. A program's own (src/bin) does not.
            if let Some((package, inside)) = folders.iter().find_map(|(p, dir)| Some((p, path.strip_prefix(&format!("{dir}src/"))?))) {
                let top = inside.split('/').next()?;
                if top == "bin" { return None; }
                record(path, package, "--lib".to_owned(), format!("{}::", top.trim_end_matches(".rs")));
                continue;
            }
            // Only an asked package's own tests/mod.rs leaves the part unknown; another crate's holds no test asked for.
            let Some(module) = module_of(path) else {
                if folders.values().any(|dir| path.starts_with(dir.as_str())) { return None; }
                continue;
            };
            for (package, dir) in &folders {
                if !path.starts_with(&format!("{dir}tests/")) { continue; }
                let mut at: BTreeSet<String> = holders.get(&(package.clone(), module.to_owned())).cloned().unwrap_or_default();
                if at.is_empty() {
                    // A file held by #[path] in src runs with --lib, not as a separate target.
                    if held.contains(&(package.clone(), path.clone())) {
                        record(path, package, "--lib".to_owned(), format!("{module}::"));
                        continue;
                    }
                    // A suite's own list says nothing of its tests.
                    let suite = holders.iter().any(|((p, _), by)| p == package && by.contains(module));
                    if !suite && *path == format!("{dir}tests/{module}.rs") { record(path, package, format!("--test {module}"), String::new()); }
                    continue;
                }
                for _ in 0..8 {
                    at = at.iter().flat_map(|m| holders.get(&(package.clone(), m.clone())).cloned().unwrap_or_else(|| BTreeSet::from([m.clone()]))).collect();
                }
                for target in at { record(path, package, format!("--test {target}"), format!("{module}::")); }
            }
        }
        if !own.is_subset(&covered) { return None; }
        // A package without a library has no --lib to ask.
        for (package, _) in out.keys().filter(|(_, target)| target == "--lib") {
            if self.git(&["ls-tree", "--name-only", &self.is, &format!("{}src/lib.rs", folders[package])])?.is_empty() { return None; }
        }
        Some(out)
    }
}

/// The module a source file holds; the folder's for the names every folder has. None for one at the top of a library.
fn module_of(path: &str) -> Option<&str> {
    let (dir, file) = path.rsplit_once('/')?;
    match file.strip_suffix(".rs")? {
        "mod" | "tests" => dir.rsplit('/').next().filter(|d| !matches!(*d, "src" | "tests")),
        stem => Some(stem),
    }
}

/// Resolve `.` and `..` in a path, so a `#[path = "../tests/NAME.rs"]` can be checked against the package's own folder.
fn normalize(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => { out.pop(); }
            other => out.push(other),
        }
    }
    out.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mirror::hang_timeout_cure_teeth::TempDir;
    use serde_json::json;

    fn job(id: &str, command: &[&str], state: &str, tree: &str, more: Value) -> JobRecord {
        let mut doc = serde_json::to_value(crate::incremental::tests::job(id, command, state, false)).unwrap();
        doc["finished_ms"] = json!(id.trim_start_matches('j').parse::<u64>().ok());
        (doc["kind"], doc["tree"], doc["serves"]) = (json!("TEST"), json!(tree), json!({ "seat": "s", "lane": "lane/x" }));
        for (k, v) in more.as_object().unwrap() { doc[k] = v.clone(); }
        serde_json::from_value(doc).expect("a job record")
    }

    /// The bare store of a repo whose crate `app` has modules node and other, and the trees of its states in turn.
    fn store(states: &[&[(&str, &str)]]) -> (TempDir, PathBuf, Vec<String>) {
        let tmp = TempDir::new("again");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(tmp.path()).env("GIT_CONFIG_GLOBAL", "/dev/null").args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        let trees = states.iter().map(|files| {
            for (path, text) in *files {
                let at = tmp.path().join(path);
                std::fs::create_dir_all(at.parent().unwrap()).unwrap();
                std::fs::write(at, text).unwrap();
            }
            git(&["add", "-A"]);
            git(&["write-tree"])
        }).collect();
        let bare = tmp.path().join(".git");
        (tmp, bare, trees)
    }

    const APP: &[(&str, &str)] = &[("rust/crates/app/Cargo.toml", "[package]\nname = \"app\"\n"), ("rust/crates/app/src/lib.rs", "#[path = \"../tests/held.rs\"]\nmod held;\nmod node;\nmod other;\n"),
        ("rust/crates/app/src/node.rs", "// 1"), ("rust/crates/app/src/other.rs", "// 1"), ("rust/crates/app/tests/suite.rs", "mod slots;\nmod far;\nmod new;\n"),
        ("rust/crates/app/tests/slots.rs", "use app::node::Run;"), ("rust/crates/app/tests/far.rs", "use app::other;"), ("rust/crates/app/tests/new.rs", "// a node"),
        ("rust/crates/app/tests/held.rs", "// 1"), ("rust/crates/app/tests/alone.rs", "// 1")];

    fn reds(tests: &[(&str, &str)]) -> Value {
        json!(tests.iter().map(|(target, test)| json!({ "runner": "cargo", "crate": "app", "target": target, "test": test })).collect::<Vec<_>>())
    }

    // danger: reached-people: a part that leaves out a test the change can turn red, or stands for a run that never answered.
    #[test]
    fn a_whole_ask_again_runs_the_red_tests_and_those_of_what_changed_and_only_after_a_whole_answer() {
        let (_tmp, bare, trees) = store(&[APP, &[("rust/crates/app/src/node.rs", "#[test] fn changed() {}"), ("rust/crates/app/tests/alone.rs", "#[test] fn changed() {}"), ("rust/crates/app/tests/held.rs", "#[test] fn changed() {}")],
            &[("rust/crates/app/Cargo.toml", "[package]\nname = \"app\"\nversion = \"2\"\n")]]);
        let whole: &[&str] = &["sh", "-c", "cd rust && cargo test -p app"];
        let part = |ask: &[&str], tree: usize, more: Value, jobs: &[JobRecord]| {
            again(rules(None).unwrap(), &job("new", ask, "ACCEPTED", &trees[tree], more), jobs.iter(), 60_000, &bare).and_then(|a| a.part())
        };
        let red = |id: &str| job(id, whole, "FAILED", &trees[0], json!({ "red_tests": reds(&[("--test suite", "far::was_red"), ("--lib", "other::red")]) }));
        let green = |id: &str| job(id, whole, "SUCCEEDED", &trees[0], json!({ "tests_ran": 9 }));
        let (script, say) = part(whole, 1, json!({}), &[red("j1")]).unwrap();
        let line = |rest: &str| format!("(cd rust && cargo test -p app {rest}) || r=$?");
        assert_eq!(script.lines().collect::<Vec<_>>(), ["r=0", &line("--test suite -- --exact far::was_red"), &line("--lib -- --exact other::red"),
            &line("--lib -- held:: node::"), &line("--test alone"), &line("--test suite -- slots::"), "exit $r"], "{script}");
        assert!(part(&["cargo", "test", "-p", "app", "--lib"], 1, json!({}), &[green("j1")]).is_none(), "alone.rs is outside the ask");
        let (same, _) = part(whole, 0, json!({}), &[red("j1")]).unwrap();
        assert_eq!(same.lines().collect::<Vec<_>>(), ["r=0", &line("--test suite -- --exact far::was_red"), &line("--lib -- --exact other::red"), "exit $r"]);
        // A red of a part since then is owed too, by the whole run's own answer.
        let since = job("j2", whole, "FAILED", &trees[0], json!({ "again_of": "j1", "red_tests": reds(&[("--test suite", "slots::late")]) }));
        assert!(part(whole, 1, json!({}), &[red("j1"), since]).unwrap().0.contains("--test suite -- --exact slots::late far::was_red"));
        let (script, none) = part(whole, 0, json!({}), &[green("j1")]).unwrap();
        assert_eq!(script, "r=0\nexit $r");
        // Nothing to run still says a result, and says whose.
        assert!(none.starts_with(NO_TEST_RAN) && none.contains(" (9 tests)") && !say.contains("test result"), "{none}");
        assert_eq!(again_of(none.as_bytes()).as_deref(), Some("j1"));
        // The last line the caller sees says no test ran, and again_of still reads the earlier job's id out of it.
        let out = std::process::Command::new("bash").args(["-c", include_str!("failure_debug.sh"), "x", "", "5", "9999999999", &script, &none, "", "", "", "0", "0", "true"]).output().unwrap();
        let log = String::from_utf8_lossy(&out.stdout).trim_end().to_owned();
        assert!(out.status.code() == Some(0) && !log.contains("the ask"), "{log}");
        assert_eq!(log.lines().last(), Some(none.as_str()), "{log}");
        // The wrapper runs the part, is red when one of its runs is, and the end of the log names the run that answered the rest.
        let out = std::process::Command::new("bash").args(["-c", include_str!("failure_debug.sh"), "x", "", "5", "9999999999", "r=0\n(exit 101) || r=$?\n(echo ran) || r=$?\nexit $r", &say, "", "", "", "0", "0", "echo", "the ask"]).output().unwrap();
        let log = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.code() == Some(101) && log.starts_with("ran\n") && !log.contains("the ask"), "{log}");
        assert_eq!(again_of(&out.stdout).as_deref(), Some("j1"));

        // The reroute a subfolder ask is submitted through is read through, or no repeat of it is ever a part.
        let rerouted: &[&str] = &["sh", "-c", REROUTE, "_", "rust", "cargo", "test", "-p", "app", "--test", "suite"];
        let (_tmp_suite, bare_suite, suite) = store(&[APP, &[("rust/crates/app/tests/slots.rs", "#[test] fn changed() {}")]]);
        let ask = job("new", rerouted, "ACCEPTED", &suite[1], json!({}));
        let script = again(rules(None).unwrap(), &ask, [red("j1")].iter(), 60_000, &bare_suite).and_then(|a| a.part()).unwrap().0;
        assert!(script.contains("cd rust && cargo test -p app --test suite -- slots::"));
        let held: &[(&str, &str)] = &[("rust/crates/app/Cargo.toml", "[package]\nname = \"app\"\n"),
            ("rust/crates/app/src/lib.rs", "#[path = \"../tests/held.rs\"]\nmod held;\n"),
            ("rust/crates/app/tests/held.rs", "// held")];
        let (_tmp2, bare2, trees2) = store(&[held, &[("rust/crates/app/tests/held.rs", "#[test] fn changed() {}")]]);
        let ask = job("new", whole, "ACCEPTED", &trees2[1], json!({}));
        let answered = job("j1", whole, "SUCCEEDED", &trees2[0], json!({ "tests_ran": 1 }));
        let again_result = again(rules(None).unwrap(), &ask, [answered].iter(), 60_000, &bare2);
        assert!(again_result.is_some(), "again should find a held file");
        let part_result = again_result.and_then(|a| a.part());
        assert!(part_result.is_some(), "part should be Some for a held file");
        let (script, _) = part_result.unwrap();
        // The held file runs with --lib and the filter held::, never --test held.
        assert!(script.contains("--lib -- held::"), "script should have --lib -- held::, got: {script}");
        assert!(!script.contains("--test held"), "script should not have --test held, got: {script}");
        let with_src = [APP, &[("rust/crates/app/src/k/tests/mod.rs", "use crate::node;"), ("rust/vendor/dep/src/tests/mod.rs", "use dep::node;")]].concat();
        let (_tmp3, bare3, trees3) = store(&[&with_src, &[("rust/crates/app/src/node.rs", "#[test] fn changed() {}")]]);
        let ask = job("new", whole, "ACCEPTED", &trees3[1], json!({}));
        let answered = job("j1", whole, "SUCCEEDED", &trees3[0], json!({ "tests_ran": 9 }));
        let (script, say) = again(rules(None).unwrap(), &ask, [answered].iter(), 60_000, &bare3).and_then(|a| a.part()).expect("a part");
        assert_eq!(script.lines().collect::<Vec<_>>(), ["r=0", &line("--lib -- k:: node::"), &line("--test suite -- slots::"), "exit $r"], "{script}");
        assert!(say.starts_with(AGAIN_LINE), "{say}");
        // The asked package's own tests/mod.rs, or one of a program in src/bin, leaves the part unknown: the ask runs whole.
        for path in ["rust/crates/app/tests/mod.rs", "rust/crates/app/src/bin/x/tests/mod.rs"] {
            let with = [APP, &[(path, "use app::node;")]].concat();
            let (_tmp4, bare4, trees4) = store(&[&with, &[("rust/crates/app/src/node.rs", "#[test] fn changed() {}")]]);
            let ask = job("new", whole, "ACCEPTED", &trees4[1], json!({}));
            let answered = job("j1", whole, "SUCCEEDED", &trees4[0], json!({ "tests_ran": 9 }));
            let found = again(rules(None).unwrap(), &ask, [answered].iter(), 60_000, &bare4).expect("an answer");
            assert!(found.part().is_none(), "{path}");
        }
        // No whole answer to stand on, or an ask for all of it.
        for (why, jobs) in [("a part", vec![job("j1", whole, "SUCCEEDED", &trees[0], json!({ "tests_ran": 9, "again_of": "j0" }))]),
            ("it did not build", vec![job("j1", whole, "FAILED", &trees[0], json!({}))]), ("no test ran", vec![job("j1", whole, "SUCCEEDED", &trees[0], json!({ "tests_ran": 0 }))]),
            ("another lane's", vec![job("j1", whole, "SUCCEEDED", &trees[0], json!({ "tests_ran": 9, "serves": { "seat": "s", "lane": "lane/y" } }))]),
            ("its lib alone", vec![job("j1", &["cargo", "test", "-p", "app", "--lib"], "SUCCEEDED", &trees[0], json!({ "tests_ran": 9 }))]),
            ("its names were cut", vec![job("j1", &["sh", "-c", "cargo test -p app | tail -3"], "FAILED", &trees[0], json!({ "red_tests": reds(&[("--lib", "a")]) }))]),
            ("a red of no crate", vec![job("j1", whole, "FAILED", &trees[0], json!({ "red_tests": [{ "runner": "cargo", "test": "a" }] }))])] {
            assert!(part(whole, 1, json!({}), &jobs).is_none(), "{why}");
        }
        for ask in ["cd rust && FAB_WHOLE=1 cargo test -p app", "cargo test -p app --release", "cargo test -p app -- --skip c", "sed -i s/a/b/ src/lib.rs && cargo test -p app", "cargo test -p other"] {
            assert!(part(&["sh", "-c", ask], 1, json!({}), &[green("j1")]).is_none(), "{ask}");
        }
        for serves in [json!({ "seat": "s", "lane": "lane/x", "pass": "keeper" }), json!({ "seat": "s", "lane": "lane/x", "blocks": "land" }), json!({ "seat": "s", "lane": "lane/x", "sha": "aa" }), json!(null)] {
            assert!(part(whole, 1, json!({ "serves": serves }), &[green("j1")]).is_none(), "{serves}");
        }
        assert!(part(whole, 2, json!({}), &[green("j1")]).is_none(), "the crate's own manifest changed");
        // The first whole run goes to its end, once.
        for (ask, want) in [(whole, "cd rust && cargo test --no-fail-fast -p app"), (rerouted, "--no-fail-fast"), (&["sh", "-c", "cargo test -p app --no-fail-fast"][..], "cargo test -p app --no-fail-fast")] {
            let ask = job("new", ask, "ACCEPTED", &trees[0], json!({}));
            let mut argv = ask.command.clone();
            to_the_end(&ask, &mut argv);
            assert!(argv.iter().any(|w| w == want), "{argv:?}");
        }
    }

    // danger: reached-people: job_88f70308d48b1c51f3401e36 took out the cure and got the cured tree's green.
    #[test]
    fn only_the_answered_tree_can_skip_every_test() {
        let file = "rust/crates/app/tests/alone.rs";
        let broken = "#[test]\nfn proof() { assert!(false); }\n";
        let fixed = "#[test]\nfn proof() { assert!(true); }\n";
        let (_tmp, bare, trees) = store(&[APP, &[(file, broken)], &[(file, fixed)], &[(file, broken)],
            &[("rust/crates/app/src/other.rs", "pub fn changed() {}")], &[("rust/crates/app/src/other.rs", "// 1"), ("unknown path", "?")]]);
        let whole = &["cargo", "test", "-p", "app"];
        let repeat = |tree: &str, trunk: &str, ask: &[&str], more: Value| {
            let prior = job("j1", whole, "SUCCEEDED", &trees[2], more);
            let now = job("new", ask, "ACCEPTED", tree, json!({ "lane_head": { "trunk": trunk } }));
            again(rules(None).unwrap(), &now, [prior].iter(), 60_000, &bare).and_then(|a| a.part())
        };
        let green = json!({ "tests_ran": 9 });
        // The patch restores trunk's bytes. An older ref selects those bytes directly.
        for (tree, trunk) in [(&trees[3], &trees[1]), (&trees[1], &trees[2])] {
            let (script, say) = repeat(tree, trunk, whole, green.clone()).expect("known test target");
            // This case ran tests, so it keeps its own saying; the retired "0 run now" words are gone with the empty
            // case's NO_TEST_RAN line, which this one must not say.
            assert!(script.contains("cargo test -p app --test alone") && say.starts_with(AGAIN_LINE) && !say.contains(NO_TEST_RAN), "{script}: {say}");
        }
        let (_, say) = repeat(&trees[2], &trees[1], whole, green.clone()).unwrap();
        assert!(say.starts_with(NO_TEST_RAN));
        for tree in ["", &"f".repeat(40), &trees[4], &trees[5]] {
            assert!(repeat(tree, tree, whole, green.clone()).is_none(), "{tree}");
        }
        // An excluded target cannot be answered by nothing, or just by a previous red.
        let lib = &["cargo", "test", "-p", "app", "--lib"];
        for prior in [green, json!({ "tests_ran": 9, "red_tests": reds(&[("--lib", "other::red")]) })] {
            assert!(repeat(&trees[1], &trees[2], lib, prior).is_none());
        }
    }

    // danger: refusal: a "0 run now" for tests that the green exit of the run before does not prove.
    #[test]
    fn only_a_green_that_proves_its_tests_answers_a_repeat() {
        let (_tmp, bare, trees) = store(&[APP]);
        let answers = |ran: &[&str]| {
            let held = [job("j1", ran, "SUCCEEDED", &trees[0], json!({ "tests_ran": 9 }))];
            let ask = job("new", &["sh", "-c", "cargo test -p app"], "ACCEPTED", &trees[0], json!({}));
            again(rules(None).unwrap(), &ask, held.iter(), 60_000, &bare).and_then(|a| a.part()).is_some()
        };
        // A pipe fab does not run with pipefail (an early close, a grep in the middle) ends as its last stage does.
        for script in ["cargo test -p app; true", "cargo test -p app | head -3", "cargo test -p app 2>&1 | grep -v ok | tail -3",
            "cargo test -p app | tail -3; cargo test -p two | tail -3", "cargo test -p app | tail -3 || true", "tail -3 log && cargo test -p app | cat",
            "set -- -e; cargo test -p app; cargo test -p two", "set -e; (cargo test -p app; true) && cargo test -p two", "cargo test -p app || true", "exit 0 && cargo test -p app"] {
            assert!(!answers(&["sh", "-c", script]), "{script}");
        }
        // Words with_pipefail leaves alone, though read() takes them.
        assert!(!answers(&["env", WHOLE, "sh", "-c", "cargo test -p app | tail -3"]));
        assert!(answers(&["cargo", "test", "-p", "app"]));
        for script in ["cargo test -p app", "cd rust && cargo test -p app 2>&1", "cargo test -p app && cargo test -p two\n",
            "cargo test -p app | tail -3", "cd rust && cargo test -p app 2>&1 | grep FAILED", "cargo test -p app | tee log | tail -3 && cargo test -p two | tail -3"] {
            assert!(answers(&["sh", "-c", script]), "{script}");
            assert!(answers(&["bash", "-lc", script]), "bash -lc {script}");
        }
        // Only a TEST job's command is run that way.
        let mut other = job("j1", &["sh", "-c", "cargo test -p app | tail -3"], "SUCCEEDED", &trees[0], json!({ "tests_ran": 9 }));
        other.extra.insert("kind".to_owned(), json!("BUILD"));
        let ask = job("new", &["sh", "-c", "cargo test -p app"], "ACCEPTED", &trees[0], json!({}));
        assert!(again(rules(None).unwrap(), &ask, [other].iter(), 60_000, &bare).is_none());
        // A cut log counts a part of what ran: that number is not said of all of it.
        let cut = job("j1", &["sh", "-c", "cargo test -p app | tail -3"], "SUCCEEDED", &trees[0], json!({ "tests_ran": 9 }));
        let (_, none) = again(rules(None).unwrap(), &ask, [cut].iter(), 60_000, &bare).and_then(|a| a.part()).expect("a part");
        assert!(none.starts_with(NO_TEST_RAN) && none.contains("(all of it)"), "{none}");
    }

    // danger: reached-people: a red hidden by a pipe answers a repeat and its tests are skipped; what stands on is the exit the shell gives, as fab starts it.
    #[test]
    fn a_piped_cargo_line_ends_with_cargos_own_exit_as_fab_starts_it() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("piped");
        let cargo = tmp.path().join("cargo");
        std::fs::write(&cargo, "#!/bin/sh\necho ran >>\"$0.ran\"\ncase \"$*\" in *red*) exit 101;; *killed*) kill -9 $$;; esac\n").unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", tmp.path().display(), std::env::var("PATH").unwrap());
        for shell in ["sh", "bash"] {
            for (script, code, runs) in [("cargo test red | tail -3", 101, 1), ("cargo test green | tail -3", 0, 1), ("cargo test killed 2>&1 | tail -3", 137, 1),
                ("cargo test red | tail -3 && cargo test green | tail -3", 101, 1), ("cargo test green | tail -3 && cargo test green | tee log", 0, 2)] {
                let mut argv: Vec<String> = [shell, "-c", script].map(str::to_owned).to_vec();
                crate::node_runner::with_pipefail(&mut argv);
                let _ = std::fs::remove_file(tmp.path().join("cargo.ran"));
                let out = std::process::Command::new(&argv[0]).args(&argv[1..]).current_dir(tmp.path()).env("PATH", &path).output().unwrap();
                let ran = std::fs::read_to_string(tmp.path().join("cargo.ran")).unwrap().lines().count();
                assert_eq!((out.status.code(), ran), (Some(code), runs), "{shell} {script}");
            }
        }
        // No shell with pipefail: nothing runs, so no exit 0 is ever the pipe's.
        let out = std::process::Command::new("/bin/sh").args(["-c", crate::node_runner::SH_PIPEFAIL_WRAP, "fab-pipefail", "false", "-c", "echo ran"])
            .env("PATH", tmp.path()).output().unwrap();
        assert_eq!((out.status.code(), out.stdout.len()), (Some(97), 0), "{}", String::from_utf8_lossy(&out.stderr));
    }
}
