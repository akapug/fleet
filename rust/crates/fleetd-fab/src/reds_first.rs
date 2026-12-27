//! What a cargo test job of a seat is told before it runs, read from its own words and from its lane's runs before
//! it:
//! - A whole test target or crate asked again after a red run starts with the tests that were red then. Still red,
//!   the job ends there, FAILED; green, all that was asked follows.
//! - A test name that stands nowhere in the tree's Rust sources ends the job before cargo builds for it.
//!
//! failure_debug.sh runs both and says so in the log. Only a seat's own ask gets them (own_ask): a landing, a gate, a push's
//! tests or any program's own pass runs what it asked, whole and at once.

use crate::compiler_use::split_shell_commands;
use crate::store::{JobRecord, JobState};
use crate::FabError;
use serde_json::Value;

/// On a finished job: the command that runs only its red tests again, as its log gave it.
pub(crate) const ONLY_RED_KEY: &str = "only_red";
const ONLY_RED_LINE: &str = "[fab.test.command] only the red again";
/// `fab.test.reds_first_max_age_min`: how old the red run may be; 0 turns it off.
const DEFAULT_MAX_AGE_MIN: u64 = 240;
/// `fab.test.unknown_name`: whether a name is looked for before the build.
const DEFAULT_UNKNOWN_NAME: bool = true;
/// Commands that neither build nor change the tree, so the red tests may run before them.
const BESIDE: &str = "cd set echo printf exit true test [ date wait tail head grep egrep tee cat sort uniq cut wc tr";
/// Those of them that may keep cargo's own count of its tests out of the log.
const CUTS: &str = "tail head grep egrep cut uniq";
const PLAIN_REDIRECTS: [&str; 5] = ["2>&1", "2>/dev/null", "&>/dev/null", ">/dev/null", ">&2"];

/// What failure_debug.sh gets, each empty for nothing.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Before {
    /// The red tests' own command, a script of cargo test runs joined by `&&`, and the job they were red in.
    pub(crate) reds: String,
    pub(crate) from: String,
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

    /// Whether this run holds every test of `red`, and all else its targets have.
    fn covers(&self, red: &Self) -> bool {
        let target = |t: &String| self.targets.contains(t) || (self.targets.iter().any(|t| t == "--tests") && (t == "--lib" || t.starts_with("--test ")));
        let packages = self.packages();
        self.names.is_empty() && !self.skips && self.ignored == red.ignored && self.build == red.build
            && !red.packages().is_empty() && red.packages().iter().all(|p| packages.contains(p))
            && (self.targets.is_empty() || red.targets.iter().all(target))
    }

    /// The run as a shell line; every word of it is plain (plain_word). A `cd` before it in its job comes along, so the line
    /// keeps the form of the job it came from.
    fn line(&self) -> String {
        let mut words = vec!["cargo test".to_owned()];
        if !self.manifest.is_empty() { words.push(format!("--manifest-path {}", self.manifest)); }
        words.extend(self.build.iter().cloned());
        words.extend(self.packages.iter().map(|p| format!("-p {p}")));
        words.extend(self.targets.iter().cloned());
        words.push("-- --exact".to_owned());
        if self.ignored { words.push("--include-ignored".to_owned()); }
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

/// The red tests' command in the end of a log, kept only when it is one that failure_debug.sh writes.
pub(crate) fn only_red(tail: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(tail);
    let line = text.lines().rfind(|l| l.starts_with(ONLY_RED_LINE))?;
    let command = line.split_once("fab test --repo . -- ")?.1;
    reds(command).map(|_| command.to_owned())
}

/// The runs in a command that failure_debug.sh wrote: each names whole tests of one target. A `cd` in it stands over the
/// runs after it, and their lines carry it, so a rerun fits the form of the job it came from.
fn reds(command: &str) -> Option<Vec<CargoTest>> {
    let mut commands = Vec::new();
    for part in split_shell_commands(command)? {
        commands.extend(commands_of(&part)?);
    }
    let (runs, _) = walk(&commands)?;
    let words = |r: &CargoTest| r.names.iter().chain(&r.packages).all(|w| plain_word(w)) && (r.manifest.is_empty() || plain_word(&r.manifest))
        && (r.dir.is_empty() || plain_word(&r.dir))
        && r.build.iter().chain(&r.targets).all(|w| w.split(' ').all(|w| plain_word(w.trim_start_matches("--"))));
    runs.iter().all(|r| r.exact && !r.names.is_empty() && r.targets.len() == 1 && words(r)).then_some(runs)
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

/// What `job` is told before it runs. `jobs` holds the finished ones.
pub(crate) fn before<'a>(rules: Rules, job: &JobRecord, jobs: impl Iterator<Item = &'a JobRecord>, now_ms: u64) -> Before {
    let mut out = Before::default();
    if !own_ask(job) { return out; }
    let Some((asked, cut)) = read(&job.command) else { return out };
    if let ([one], true) = (asked.as_slice(), rules.unknown_name) {
        if one.names.iter().all(|n| plain_word(n)) {
            out.names = one.names.join(" ");
            out.counted = !cut || one.targets.len() == 1;
        }
    }
    if let Some((script, from)) = still_owed(&asked, rules.max_age_min.saturating_mul(60_000), job, jobs, now_ms) {
        (out.reds, out.from) = (script, from);
    }
    out
}

/// The red tests of the lane's last run that `asked` would run among others, and that run's id. None after a green run of
/// those crates. A repeat on the same tree as the last run keeps the red tests first too: the red is known, so the author
/// asking the same command again wants those red tests first, and all of them only once they are green.
fn still_owed<'a>(asked: &[CargoTest], max_age_ms: u64, job: &JobRecord, jobs: impl Iterator<Item = &'a JobRecord>, now_ms: u64) -> Option<(String, String)> {
    let mine = lane(job)?;
    let packages: Vec<&str> = asked.iter().filter(|r| r.names.is_empty()).flat_map(CargoTest::packages).collect();
    if packages.is_empty() { return None; }
    let mut ended: Vec<&JobRecord> = jobs
        .filter(|j| j.job_id != job.job_id && j.project == job.project && j.repo == job.repo && lane(j) == Some(mine) && own_ask(j))
        .filter(|j| matches!(j.state, JobState::Succeeded | JobState::Failed) && j.finished_ms.is_some_and(|t| t.saturating_add(max_age_ms) > now_ms))
        .collect();
    ended.sort_by_key(|j| std::cmp::Reverse(j.finished_ms));
    for j in ended {
        let red = j.extra.get(ONLY_RED_KEY).and_then(Value::as_str).and_then(reds);
        let ran = read(&j.command).map(|(runs, _)| runs).or_else(|| red.clone()).unwrap_or_default();
        if !ran.iter().flat_map(CargoTest::packages).any(|p| packages.contains(&p)) { continue; }
        let Some(red) = red else {
            // A red without the line (nothing built, or only the red ones ran) leaves the longer list before it standing.
            if j.state == JobState::Succeeded && !j.extra.contains_key("reason") { return None; }
            continue;
        };
        let owed: Vec<String> = red.iter().filter(|r| asked.iter().any(|a| a.covers(r))).map(CargoTest::line).collect();
        return (!owed.is_empty()).then(|| (owed.join(" && "), j.job_id.clone()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const RED: &str = "cargo test --manifest-path rust/Cargo.toml -p app --test suite -- --exact a::b c";

    fn job(id: &str, command: &str, state: &str, tree: &str, more: Value) -> JobRecord {
        let mut doc = serde_json::to_value(crate::incremental::tests::job(id, &["sh", "-c", command], state, false)).unwrap();
        doc["finished_ms"] = json!(id.trim_start_matches('j').parse::<u64>().ok());
        (doc["kind"], doc["tree"], doc["serves"]) = (json!("TEST"), json!(tree), json!({ "seat": "s", "lane": "lane/x" }));
        for (k, v) in more.as_object().unwrap() { doc[k] = v.clone(); }
        serde_json::from_value(doc).expect("a job record")
    }

    fn told(ask: &str, more: Value, jobs: &[JobRecord]) -> Before {
        before(rules(None).unwrap(), &job("new", ask, "ACCEPTED", "t9", more), jobs.iter(), 60_000)
    }

    /// A job whose argv is not a `sh -c` script but the reroute a subfolder ask is submitted through: `sh -c '<REROUTE>' _ <dir> <words>`.
    fn told_argv(argv: &[&str], more: Value, jobs: &[JobRecord]) -> Before {
        let mut doc = serde_json::to_value(crate::incremental::tests::job("new", argv, "ACCEPTED", false)).unwrap();
        doc["finished_ms"] = json!(9);
        (doc["kind"], doc["tree"], doc["serves"]) = (json!("TEST"), json!("t9"), json!({ "seat": "s", "lane": "lane/x" }));
        for (k, v) in more.as_object().unwrap() { doc[k] = v.clone(); }
        before(rules(None).unwrap(), &serde_json::from_value(doc).expect("a job record"), jobs.iter(), 60_000)
    }

    // danger: false-green: a landing's or a program's run that ends at the red ones answers for tests it never ran.
    #[test]
    fn a_whole_run_after_a_red_one_gets_the_red_tests_first_and_nothing_else_does() {
        let whole = "cd rust && cargo test -p app 2>&1 | tail -20";
        let red = |id: &str| job(id, whole, "FAILED", "t1", json!({ "only_red": RED }));
        let got = told(whole, json!({}), &[red("j1")]);
        assert_eq!((got.reds.as_str(), got.from.as_str(), got.names.as_str()), (RED, "j1", ""));
        // A job that began with `cd rust` gets its rerun line in that form: the cd comes along, the manifest fits the folder.
        let cd_red = "cd rust && cargo test --manifest-path Cargo.toml -p app --test suite -- --exact a::b c";
        let cd_job = job("j3", "cd rust && cargo test -p app --test suite -- --exact a::b c", "FAILED", "t3", json!({ "only_red": cd_red }));
        assert_eq!(told("cargo test -p app --test suite", json!({}), &[cd_job]).reds, cd_red);
        // A narrow red and a build error after it say no more; a green run settles it.
        let narrow = job("j2", RED, "FAILED", "t2", json!({}));
        assert_eq!(told(whole, json!({}), &[red("j1"), narrow]).from, "j1");
        assert_eq!(told(whole, json!({}), &[red("j1"), job("j2", RED, "SUCCEEDED", "t2", json!({}))]), Before::default());
        // Asked again on the same tree: the red tests run first (the red is known, so the author wants them first).
        let same_tree = told(whole, json!({ "tree": "t1" }), &[red("j1")]);
        assert_eq!((same_tree.reds.as_str(), same_tree.from.as_str()), (RED, "j1"));
        for more in [json!({ "serves": { "seat": "s", "lane": "lane/x", "pass": "keeper" } }), json!({ "serves": { "seat": "s", "lane": "lane/x", "blocks": "land" } }),
            json!({ "serves": { "seat": "s", "lane": "lane/x", "sha": "aa" } }), json!({ "serves": { "seat": "s", "lane": "lane/x", "land": { "head": "aa" } } }),
            json!({ "serves": null }), json!({ "land_priority": true }), json!({ "gate": { "class": "ordinary" } }), json!({ "kind": "LAND" }),
            json!({ "serves": { "seat": "s", "lane": "lane/y" } }), json!({ "repo": "other" })] {
            assert_eq!(told(whole, more.clone(), &[red("j1")]), Before::default(), "{more}");
        }
        // Asks that do not hold the red tests, or whose own work comes before cargo's.
        for ask in ["cargo test -p other", "cargo test -p app --lib", "cargo test -p app --release", "cargo test -p app -- --skip c", "cargo test -p app a::b",
            "DEPTH=2 cargo test -p app", "sed -i s/a/b/ src/lib.rs && cargo test -p app", "cargo test -p app > out.txt", "cargo test -p app --no-run"] {
            assert_eq!(told(ask, json!({}), &[red("j1")]).reds, "", "{ask}");
        }
        for ask in ["cargo test -p app --test suite", "cargo test -p other -p app --tests --no-fail-fast", "cargo test --manifest-path rust/crates/app/Cargo.toml"] {
            assert_eq!(told(ask, json!({}), &[red("j1")]).reds, RED, "{ask}");
        }
        // danger: the reroute a subfolder ask is submitted through is read through, or the red tests never run first for it.
        // These argv are the ones live jobs carried: job_40b64d483d786ef0b4fda531 ran 411 tests three times on one lane,
        // each ending with the line that names the red ones, and never once heard it.
        fn rerouted(words: &[&'static str]) -> Vec<String> {
            let mut argv: Vec<String> = vec!["sh", "-c", REROUTE, "_", "rust"].into_iter().map(str::to_owned).collect();
            argv.extend(words.iter().map(|w| (*w).to_owned()));
            argv
        }
        let ask = rerouted(&["cargo", "test", "-p", "app", "--test", "suite"]);
        let words = ask.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(told_argv(&words, json!({}), &[red("j1")]).reds, RED, "a rerouted whole run");
        // The folder stands over the run: its rerun line carries the cd, and the manifest fits the folder.
        let here = "cd rust && cargo test -p app --test suite -- --exact a::b c";
        let cd_job = job("j4", "cd rust && cargo test -p app --test suite", "FAILED", "t4", json!({ "only_red": here }));
        let again = rerouted(&["cargo", "test", "-p", "app", "--test", "suite"]);
        let again_words = again.iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!(told_argv(&again_words, json!({}), &[cd_job]).reds, here);
        // danger: false-green: a rerouted run that does not hold the red tests, or that runs a word of its own, says nothing.
        // The last is the other reroute a live job wore: a script of its own whose operands end in this one.
        let bad: Vec<Vec<String>> = vec![rerouted(&["cargo", "test", "-p", "other"]), rerouted(&["cargo", "test", "-p", "app", "--", "a::b"]),
            rerouted(&["rm", "-r", "x", "&&", "cargo", "test", "-p", "app"]),
            vec!["sh".to_owned(), "-c".to_owned(), r#"exec "$@" $FAB_INPUT_DIR/names.json"#.to_owned(), "tests".to_owned(),
                "sh".to_owned(), "-c".to_owned(), REROUTE.to_owned(), "_".to_owned(), "rust".to_owned(),
                "cargo".to_owned(), "test".to_owned(), "-p".to_owned(), "app".to_owned(), "--test".to_owned(), "suite".to_owned()]];
        for argv in &bad {
            let words = argv.iter().map(String::as_str).collect::<Vec<_>>();
            assert_eq!(told_argv(&words, json!({}), &[red("j1")]).reds, "", "{argv:?}");
        }
    }

    // danger: refusal: words of a log run as a command.
    #[test]
    fn the_log_gives_only_a_command_of_red_tests() {
        let said = |c: &str| only_red(format!("x\n{ONLY_RED_LINE}, the landing runs the rest behind main: fab test --repo . -- {c}\nfabd-node: end\n").as_bytes());
        let two = format!("sh -c '{RED} && {RED}'");
        assert_eq!((said(RED).as_deref(), said(&two).as_deref()), (Some(RED), Some(two.as_str())));
        assert_eq!(reds(&two).unwrap().len(), 2);
        // A cd in the line stands over the runs after it: their dir is the folder, and their line carries it.
        let cd = format!("cd rust && {RED}");
        assert_eq!(said(&cd).as_deref(), Some(cd.as_str()));
        assert_eq!(reds(&cd).unwrap()[0].dir, "rust");
        for bad in ["sh -c 'cargo test -p app --lib -- --exact a; rm -r x'", "cargo test -p app --lib", "cargo test -p app --lib -- --exact 'a;b'", "cargo test -p app --lib -- --exact '$(id)'"] {
            assert_eq!(said(bad), None, "{bad}");
        }
    }
}
