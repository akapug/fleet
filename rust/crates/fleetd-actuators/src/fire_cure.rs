//! It lands nothing and holds no checkout: the repo it reads is `fire.repo`, read only.

use crate::fire::{FireConfig, FireHome, StepAnswer};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

pub const BRIDGE_MJS: &str = include_str!("fire_bridge.mjs");

/// One red the cure reads: what `land_runs.jsonl`'s RESULT red row names (resident.rs `land_reds`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandRed {
    pub lane: String,
    pub tip: String,
    /// The gate job the red's detail names (`job <id>`): the job whose command the proof reruns. Empty when none.
    pub job: String,
    /// The seat that queued the tip: the author the verdict is told to.
    pub seat: String,
    /// Main as the door judged the tip onto it (the row's `base`).
    pub base: String,
    /// The red ids after "new reds: " in the row's detail (the door's own itemized reds).
    pub ids: Vec<String>,
    /// When the door wrote the row, in epoch seconds (0 when it does not read).
    pub at: i64,
}

/// The red ids the door's detail names after `new reds: ` (scripts/land's RESULT line), up to the "; " its sets end at.
pub fn red_ids_of(detail: &str) -> Vec<String> {
    let Some((_, rest)) = detail.split_once("new reds: ") else { return Vec::new() };
    let rest = rest.split("; ").next().unwrap_or_default();
    rest.split(", ").map(str::trim).filter(|s| !s.is_empty() && !s.starts_with("(+")).map(str::to_owned).collect()
}

/// The bridge a cure's step runs: the file `fire.bridge_path` names, else the one this release carries, written to
/// `<fire home>/bridge.mjs` when its bytes differ. Err is the plain no, naming the setting and the path.
pub fn bridge_path(setting_value: &str, fire_root: &Path) -> Result<PathBuf, String> {
    let named = setting_value.trim();
    if !named.is_empty() {
        let path = PathBuf::from(named);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(format!("no bridge: {} is not a file (fire.bridge_path names it)", path.display()))
        };
    }
    let path = fire_root.join("bridge.mjs");
    // fail-open-allow: an unreadable copy is a copy to write again, which the write below does; its own error is the no.
    if std::fs::read(&path).ok().as_deref() != Some(BRIDGE_MJS.as_bytes()) {
        crate::atomic_write(&path, BRIDGE_MJS.as_bytes(), true)
            .map_err(|e| format!("no bridge: the shipped bridge did not write to {} ({e})", path.display()))?;
    }
    Ok(path)
}

// ---------------------------------------------------------------------------------------------------------------------
// The seams: Fab (the jobs' records and the proof runs) and git (the lane's tip, read only).
// ---------------------------------------------------------------------------------------------------------------------

/// One proof run asked of Fab: the failing job's own command on the tip, alone or with the patch.
pub struct ProofAsk<'a> {
    pub repo: &'a Path,
    pub tip: &'a str,
    pub patch: Option<&'a Path>,
    /// Fab's idempotency key: the same ask after a restart is the same job.
    pub key: String,
    pub argv: &'a [String],
}

/// What a proof run answered: its job id (empty when none was made), its exit (None: no verdict) and Fab's words.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Proved {
    pub job: String,
    pub exit: Option<i32>,
    pub said: String,
}

/// The Fab a cure reads and asks. [`FabCli`] is the real one; a test hands in its own.
pub trait Fab: Send + Sync {
    /// `fab job get JOB`: the job's record, None when it does not read.
    fn job(&self, job: &str) -> Option<Value>;
    /// `fab job log JOB`: the log fab keeps for it, None when it does not read.
    fn log(&self, job: &str) -> Option<String>;
    /// One proof job, waited on to its end.
    fn prove(&self, ask: &ProofAsk<'_>) -> Proved;
}

/// The `fab` on PATH, the client every seat runs.
pub struct FabCli;

/// How long a proof may take from submit to verdict: the failing job ran in minutes, and a cure past this is no answer.
const PROOF_WAIT: Duration = Duration::from_secs(30 * 60);

fn run_bounded(cmd: &mut Command, stdin: Option<&[u8]>, timeout: Duration, cap: usize) -> Result<fleetd_infra::child::Bounded, String> {
    if stdin.is_none() {
        cmd.stdin(Stdio::null());
    }
    fleetd_infra::child::capped(cmd, stdin, timeout, cap).map_err(|e| e.to_string())
}

/// The first `job_<24 hex>` word in a client's answer (`fab: id=job_...`).
pub fn job_id_in(text: &str) -> Option<String> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find(|w| w.len() == 28 && w.starts_with("job_") && w[4..].bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
}

/// A job record's state and its last attempt's exit.
pub fn job_exit(job: &Value) -> (String, Option<i32>) {
    let state = job.get("state").and_then(Value::as_str).unwrap_or_default().to_owned();
    let exit = job
        .get("attempts")
        .and_then(Value::as_array)
        .and_then(|a| a.last())
        .and_then(|a| a.get("exit_code"))
        .and_then(Value::as_i64)
        .or_else(|| job.get("exit_code").and_then(Value::as_i64))
        .map(|c| c as i32);
    (state, exit)
}

impl Fab for FabCli {
    fn job(&self, job: &str) -> Option<Value> {
        let got = run_bounded(Command::new("fab").args(["job", "get", job]), None, Duration::from_secs(60), 4 << 20).ok()?;
        if !got.ok() {
            return None;
        }
        // The answer leads with a line of prose (its expected finish), then the record as JSON.
        let text = got.out_text();
        let at = if text.starts_with('{') { 0 } else { text.find("\n{")? + 1 };
        serde_json::from_str(&text[at..]).ok()
    }

    fn log(&self, job: &str) -> Option<String> {
        let got = run_bounded(Command::new("fab").args(["job", "log", job]), None, Duration::from_secs(120), 8 << 20).ok()?;
        got.ok().then(|| got.out_text())
    }

    fn prove(&self, ask: &ProofAsk<'_>) -> Proved {
        let mut cmd = Command::new("fab");
        cmd.arg("test").arg("--repo").arg(ask.repo).args(["--ref", ask.tip, "--key", &ask.key, "--detach"]);
        if let Some(patch) = ask.patch {
            cmd.arg("--patch").arg(patch);
        }
        cmd.arg("--").args(ask.argv).current_dir(ask.repo);
        let submitted = match run_bounded(&mut cmd, None, Duration::from_secs(300), 1 << 20) {
            Ok(got) => got,
            Err(e) => return Proved { said: format!("fab test did not start: {e}"), ..Proved::default() },
        };
        let text = format!("{}{}", submitted.out_text(), submitted.err_text());
        let Some(job) = job_id_in(&text) else {
            return Proved { said: format!("fab test answered no job: {}", last_line(&text)), ..Proved::default() };
        };
        // Followed to its end (`fab job wait`); the verdict is the record's own exit, not the client's.
        let _ = run_bounded(Command::new("fab").args(["job", "wait", &job]), None, PROOF_WAIT, 1 << 20);
        match self.job(&job) {
            Some(rec) => {
                let (state, exit) = job_exit(&rec);
                Proved { job, exit, said: state }
            }
            None => Proved { job, exit: None, said: "its record did not read after the wait".into() },
        }
    }
}

fn last_line(text: &str) -> String {
    text.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("nothing").trim().chars().take(300).collect()
}

/// git in `repo`, read only, with no global config (the fleet's rule), bounded.
fn git(repo: &Path, args: &[&str], env: &[(&str, &Path)]) -> Result<String, String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_TERMINAL_PROMPT", "0");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let got = run_bounded(&mut cmd, None, Duration::from_secs(60), 8 << 20)?;
    if got.ok() {
        Ok(got.out_text())
    } else {
        Err(format!("git {} exited {}: {}", args.first().unwrap_or(&""), got.code().unwrap_or(-1), last_line(&got.err_text())))
    }
}


/// About five thousand tokens at the 3.2 characters a token the first live cures measured.
const CONTEXT_CHARS: usize = 15_000;
const FAILURE_CHARS: usize = 4000;
/// The least room the lane's diff gets, however long the rest is; it takes all that CONTEXT_CHARS leaves.
const DIFF_CHARS: usize = 3500;
const WINDOWS_CHARS: usize = 4000;
const TEST_CHARS: usize = 3000;
const WINDOW_LINES: usize = 25;
/// The most files shown a window of, each its share of WINDOWS_CHARS.
const WINDOWS: usize = 4;

fn cap(text: &str, n: usize) -> String {
    if text.len() <= n {
        return text.to_owned();
    }
    let mut end = n;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[... cut at {n} chars]", &text[..end])
}

fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-')
}

/// The files (and lines) the red ids name, resolved against the tip: a lane-changed file first, then any file the
/// tip holds; then those the red's own message `said` names, its panic's file and line first. A clippy id or a panic names
/// a path relative to `rust/` or under a node's build root; a ledger id trails its row key. A runner file every crate has
/// is no file of the red's unless a line in it is named; a lib test's id names its crate, whose file for the id's module is
/// taken last.
pub fn named_paths(ids: &[String], said: &str, changed: &[String], at_tip: &dyn Fn(&str) -> bool) -> Vec<(String, Option<usize>)> {
    let mut out: Vec<(String, Option<usize>)> = Vec::new();
    // A word of the message that reads as a file: it holds a folder and its last name an extension.
    let words = said
        .split_whitespace()
        .map(|w| w.trim_start_matches(|c: char| !is_path_char(c)).trim_end_matches(['.', ',', ';']))
        .filter(|w| w.split(':').next().is_some_and(|p| p.rsplit_once('/').is_some_and(|(_, name)| name.contains('.'))))
        .take(24);
    // `fleetd_seats:src/lib.rs::duty::...` is crate fleetd-seats.
    let crate_dir = |id: &str| {
        let name = id.split(':').next().filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))?;
        let dir = format!("rust/crates/{}", name.replace('_', "-"));
        at_tip(&format!("{dir}/Cargo.toml")).then_some(dir)
    };
    let mut modules = Vec::new();
    for (k, id) in ids.iter().map(String::as_str).chain(words).enumerate() {
        let parts: Vec<&str> = id.split(':').collect();
        let own = if k < ids.len() { crate_dir(id) } else { None };
        if let (Some(dir), Some((_, name))) = (&own, id.split_once("::")) {
            let mods: Vec<&str> = name.split("::").collect();
            let held = (1..mods.len()).rev().map(|n| mods[..n].join("/")).find_map(|m| {
                [format!("{dir}/src/{m}.rs"), format!("{dir}/src/{m}/mod.rs")].into_iter().find(|p| at_tip(p))
            });
            modules.extend(held.map(|p| (p, None)));
        }
        for (i, part) in parts.iter().enumerate() {
            let word: String = part.chars().take_while(|c| is_path_char(*c)).collect();
            if !(word.contains('/') || word.contains('.')) {
                continue;
            }
            let word = match word.find("rust/crates/") {
                Some(k) => word[k..].to_owned(),
                None => word.trim_start_matches('/').to_owned(),
            };
            // A key glued to a file (ledger/divergences.jsonl_'row'): cut back to the end of the last extension.
            let mut tries = vec![word.clone()];
            if let Some(dot) = word.rfind('.') {
                if let Some(e) = word[dot + 1..].find(|c: char| !c.is_ascii_alphanumeric()) {
                    tries.push(word[..dot + 1 + e].to_owned());
                }
            }
            let line = parts.get(i + 1).and_then(|n| n.trim().parse::<usize>().ok());
            if line.is_none() && shared_file(word.rsplit('/').next().unwrap_or_default()) {
                continue;
            }
            let found = tries.iter().find_map(|t| {
                own.as_ref()
                    .map(|dir| format!("{dir}/{t}"))
                    .filter(|p| at_tip(p))
                    .or_else(|| changed.iter().find(|c| *c == t || c.ends_with(&format!("/{t}"))).cloned())
                    .or_else(|| at_tip(t).then(|| t.clone()))
                    .or_else(|| {
                        let r = format!("rust/{t}");
                        at_tip(&r).then_some(r)
                    })
            });
            if let Some(path) = found {
                if !out.iter().any(|(p, l)| *p == path && *l == line) {
                    out.push((path, line));
                }
            }
        }
    }
    for held in modules {
        if !out.iter().any(|(p, _)| *p == held.0) {
            out.push(held);
        }
    }
    out
}

/// The lane's changed files, the likeliest cause of the red first: the files it names, then the first one's folder, its
/// crate, the crates that crate depends on (`manifest` is its Cargo.toml), the rest; a test after every source.
fn nearest(changed: &[String], named: &[String], manifest: &str) -> Vec<String> {
    let crate_of = |p: &str| p.strip_prefix("rust/crates/").and_then(|r| r.split('/').next()).map(str::to_owned);
    let first = named.first().map(String::as_str).unwrap_or_default();
    let folder = first.rsplit_once('/').map(|(dir, _)| format!("{dir}/")).unwrap_or_default();
    let mut out = changed.to_vec();
    out.sort_by_key(|p| {
        let of = crate_of(p);
        let far = if named.contains(p) {
            0
        } else if !folder.is_empty() && p.starts_with(&folder) {
            1
        } else if of.is_some() && of == crate_of(first) {
            2
        } else if of.is_some_and(|c| manifest.lines().any(|l| l.split([' ', '=', '.']).next() == Some(c.as_str()))) {
            3
        } else {
            4
        };
        (is_test_path(p), far)
    });
    out
}

/// The lane's diff in `files`, whole file by file while it fits `most`, no file over half of it; then the names of
/// those cut or left out, so the model knows what it has not read.
fn lane_diff(repo: &Path, from: &str, tip: &str, files: &[String], most: usize) -> String {
    let (mut out, mut unread) = (String::new(), Vec::new());
    for path in files {
        let left = most.saturating_sub(out.len()).min(most / 2);
        let diff = if left < 400 { String::new() } else { git(repo, &["diff", "-U3", from, tip, "--", path], &[]).unwrap_or_default() };
        if diff.is_empty() || diff.len() > left {
            unread.push(path.as_str());
        }
        if !diff.is_empty() {
            out.push_str(&cap(&diff, left));
            out.push('\n');
        }
    }
    if !unread.is_empty() {
        out.push_str(&format!("Changed files not shown, or cut above: {}\n", cap(&unread.join(", "), 1200)));
    }
    out
}

/// A line that says something passed: never a failure, whoever printed it.
fn passing(line: &str) -> bool {
    let t = line.trim();
    t.ends_with("... ok") || ["ok ", "ok\t", "PASS", "test result: ok"].iter().any(|p| t.starts_with(p))
}

/// A crate's one test binary or a module root: a name every crate has, so it names no red and no file.
fn shared_file(name: &str) -> bool {
    matches!(name, "mod.rs" | "lib.rs" | "main.rs") || (name.starts_with("suite") && name.ends_with(".rs"))
}

/// One failure in a gate's log: how much it says of the red (0 the red itself, 1 another failure's own message, 2 a panic
/// no test's block holds, 3 a line that only says something failed) and its text.
struct Failure {
    rank: u8,
    text: String,
}

/// What the log says failed, the red's own message first. A failure is a test's `---- <name> stdout ----` block from
/// just before its panic, a check's or a gate's FAIL line with its findings, a panic outside a block, a compile error, or
/// a bare FAILED line; it is the red's own when it names the test, the file (never a runner every crate has) or the
/// check the red id names. A passing line is in none.
fn failures(log: &str, ids: &[String]) -> Vec<Failure> {
    let lines: Vec<&str> = log.lines().collect();
    // Letters, digits and _ only, so a staging id's joined words meet the words its FAIL line prints.
    let plain = |s: &str| s.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect::<String>();
    let tests: Vec<&str> = ids.iter().filter_map(|id| id.split_once("::").map(|(_, name)| name)).collect();
    let needles: Vec<String> = ids
        .iter()
        .flat_map(|id| {
            let last = id.rsplit("::").next().unwrap_or(id).rsplit('/').next().unwrap_or(id);
            let file = id.split(':').filter_map(|p| p.rsplit('/').next()).find(|f| f.contains('.') && !shared_file(f));
            [(!id.contains("::") || id.starts_with("suite:")).then_some(last), file].into_iter().flatten().map(plain).collect::<Vec<_>>()
        })
        .filter(|n| n.len() >= 6 && !n.starts_with("part_"))
        .collect();
    let block = |l: &str| l.strip_prefix("---- ").and_then(|r| r.strip_suffix(" stdout ----")).map(str::to_owned);
    let starts = |l: &str| -> Option<u8> {
        let t = l.trim_start();
        if passing(l) {
            None
        } else if block(l).is_some() || t.starts_with("FAIL ") || t.starts_with("--- FAIL") {
            Some(1)
        } else if l.contains("panicked at") {
            Some(2)
        } else if ["error: test failed", "error: could not compile"].iter().any(|p| t.starts_with(p)) || l.contains("FAILED") || l.ends_with(" failed:") {
            Some(3)
        } else {
            (l.starts_with("error[") || l.starts_with("error:")).then_some(1)
        }
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let Some(mut rank) = starts(lines[i]) else {
            i += 1;
            continue;
        };
        let name = block(lines[i]);
        // A block runs to the next one or the runner's own list; any other failure to the next, or twelve lines on.
        let most = if name.is_some() { lines.len() } else { (i + if rank == 3 { 1 } else { 12 }).min(lines.len()) };
        let end = (i + 1..most)
            .find(|&k| match name {
                Some(_) => lines[k] == "failures:" || block(lines[k]).is_some(),
                None => starts(lines[k]).is_some(),
            })
            .unwrap_or(most);
        let panic = (i..end).find(|&k| lines[k].contains("panicked at"));
        let mut kept = vec![lines[i]];
        // What the test printed before its panic is worth its last lines, not its first.
        let from = panic.filter(|_| name.is_some()).map_or(i + 1, |p| p.saturating_sub(4).max(i + 1));
        kept.extend(lines[from..end].iter().copied().filter(|l| !passing(l) && !l.trim().is_empty()).take(40));
        let own = match &name {
            Some(name) => tests.iter().any(|t| t == name),
            None => rank < 3 && kept.iter().any(|l| needles.iter().any(|n| plain(l).contains(n.as_str()))),
        };
        if own {
            rank = 0;
        }
        out.push(Failure { rank, text: kept.join("\n") });
        i = end;
    }
    out.sort_by_key(|f| f.rank);
    out
}

/// The failing job's failures as the model reads them ([`failures`]), the red's own first and each within its share, so
/// no later failure and no long one pushes the red's message out; the log's end when none reads.
fn shown(found: &[Failure], log: &str) -> String {
    if found.is_empty() {
        let start = log.len().saturating_sub(3000);
        let start = (start..log.len()).find(|i| log.is_char_boundary(*i)).unwrap_or(log.len());
        return log[start..].lines().filter(|l| !passing(l)).collect::<Vec<_>>().join("\n");
    }
    let own = found.iter().filter(|f| f.rank == 0).count().max(1);
    let each = (FAILURE_CHARS / own).clamp(600, 2000);
    cap(&found.iter().map(|f| cap(&f.text, each)).collect::<Vec<_>>().join("\n...\n"), FAILURE_CHARS)
}

/// [`window`] narrowed until it fits in `most` characters, so the named line stays in it.
fn window_in(text: &str, line: Option<usize>, mut around: usize, most: usize) -> String {
    loop {
        let w = window(text, line, around);
        if w.len() <= most || around < 3 {
            return cap(&w, most);
        }
        around -= 2;
    }
}

/// The window of one file at the tip around a line (the first lines when none is named), numbered as the file is.
fn window(text: &str, line: Option<usize>, around: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let at = line.unwrap_or(1).max(1) - 1;
    let from = at.saturating_sub(around);
    let to = (at + around + 1).min(lines.len());
    (from..to).map(|k| format!("{}: {}", k + 1, lines[k])).collect::<Vec<_>>().join("\n")
}

/// What the context was built from, kept on the record so a reader sees what the model read.
#[derive(Clone, Debug, Default)]
pub struct Context {
    pub prompt: String,
    pub merge_base: String,
    pub files: Vec<String>,
    /// Every file the lane changed.
    pub changed: Vec<String>,
    pub log_read: bool,
}

/// The cure's system words: the two forms an answer may take and what no answer may do.
pub const SYSTEM: &str = "You cure one red land attempt in a git repository. Decide the smallest change to the lane's tip \
that makes the named reds pass for the right reason. Answer in exactly one of two forms. \
1) A unified diff against the tip in one fenced block that starts with three backticks and the word diff, with a/ and b/ \
paths and hunk headers git apply accepts, then one line saying why. \
2) A line starting NO: and the reason, when the cure is not a code change you can see in this context (an \
infrastructure fault, a red that belongs to main, a cause you cannot see). When repository files you were not shown \
could change that answer, add one more line naming at most four, need_files: [\"path\", \"path:line\"], and you are asked \
once more with them. \
Never weaken, skip or delete a test or an assertion, never add a lint allowance, and never edit a check, its \
allow-list or its baseline to silence it. A Fab job reruns the failing job's own command on the tip plus your patch, \
and only a green run is offered.";

/// Build the request's prompt for one red (2 to 5 thousand tokens): the red, the failing job's failure lines, the
/// lane's diff nearest the red first, the files the red names around the named lines, and the red test's source.
pub fn build_context(red: &LandRed, repo: &Path, log: Option<&str>) -> Context {
    let mut ctx = Context::default();
    let base = if red.base.is_empty() { "origin/main" } else { red.base.as_str() };
    let mb = git(repo, &["merge-base", base, &red.tip], &[]).map(|s| s.trim().to_owned()).unwrap_or_default();
    ctx.merge_base = mb.clone();
    let changed: Vec<String> = if mb.is_empty() {
        Vec::new()
    } else {
        git(repo, &["diff", "--name-only", &mb, &red.tip], &[]).map(|s| s.lines().map(str::to_owned).collect()).unwrap_or_default()
    };
    let at_tip = |p: &str| git(repo, &["cat-file", "-e", &format!("{}:{p}", red.tip)], &[]).is_ok();
    let found = log.map(|l| failures(l, &red.ids)).unwrap_or_default();
    // The red's own message; with no red itemized, the failure that says the most.
    let said: Vec<&str> = found.iter().filter(|f| f.rank == found[0].rank && f.rank < 3).take(3).map(|f| f.text.as_str()).collect();
    let named = named_paths(&red.ids, &said.join("\n"), &changed, &at_tip);
    ctx.files = named.iter().map(|(p, _)| p.clone()).collect();
    ctx.changed = changed.clone();
    ctx.log_read = log.is_some();
    let unknown = |s: &str| if s.is_empty() { "unknown".to_owned() } else { s.to_owned() };

    let mut p = format!(
        "A land attempt was refused red. Lane {}, tip {}, author {}, main as judged {}, the lane's merge-base with it {}.\n\
         The gate's new reds: {}\n\n",
        red.lane,
        red.tip,
        unknown(&red.seat),
        unknown(&red.base),
        unknown(&mb),
        if red.ids.is_empty() { "none itemized".to_owned() } else { red.ids.join(", ") },
    );
    match log {
        Some(log) => p.push_str(&format!("The failing gate job {}'s failure lines:\n{}\n\n", red.job, shown(&found, log))),
        None => p.push_str(&format!("The failing gate job {}'s log did not read.\n\n", red.job)),
    }
    // The red test's own source: a libtest or go id names the test last (`target:file::mod::name`, `go:pkg::TestName`).
    let mut tests = String::new();
    for id in red.ids.iter().filter(|i| i.contains("::") && !i.starts_with("clippy:") && !i.starts_with("check:")).take(3) {
        let name = id.rsplit("::").next().unwrap_or_default();
        if name.len() < 3 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let pat = format!("(fn|func) {name}\\b");
        let Ok(hits) = git(repo, &["grep", "-n", "-E", &pat, &red.tip, "--", "rust", "go"], &[]) else { continue };
        let Some(hit) = hits.lines().next() else { continue };
        // <tip>:<path>:<line>:<text>
        let mut f = hit.splitn(4, ':');
        let _ = f.next();
        let path = f.next().unwrap_or_default();
        let line = f.next().and_then(|l| l.parse::<usize>().ok());
        if let Ok(text) = git(repo, &["show", &format!("{}:{path}", red.tip)], &[]) {
            tests.push_str(&format!("--- the red test {name}, {path} at the tip ---\n{}\n", window(&text, line.map(|l| l + 28), 32)));
        }
    }
    let tests = cap(&tests, TEST_CHARS);
    let mut windows = String::new();
    // A line the red test's source already shows needs no window of its own.
    let apart: Vec<&(String, Option<usize>)> = named
        .iter()
        .filter(|(path, line)| !line.is_some_and(|l| tests.contains(&format!(", {path} at the tip")) && tests.contains(&format!("\n{l}: "))))
        .take(WINDOWS)
        .collect();
    let share = WINDOWS_CHARS / apart.len().max(1) - 160;
    for (path, line) in &apart {
        if let Ok(text) = git(repo, &["show", &format!("{}:{path}", red.tip)], &[]) {
            // With no line named, the one that names another of these files (an include, a fixture's reader), else the top.
            let others: Vec<&str> = named.iter().filter(|(p, _)| p != path).filter_map(|(p, _)| p.rsplit('/').next()).collect();
            let line = line.or_else(|| text.lines().position(|l| others.iter().any(|o| l.contains(o))).map(|k| k + 1));
            let at = line.map(|l| format!(", around line {l}")).unwrap_or_default();
            windows.push_str(&format!("--- {path} at the tip{at} ---\n{}\n", window_in(&text, line, WINDOW_LINES, share)));
        }
    }
    let windows = cap(&windows, WINDOWS_CHARS);
    if !mb.is_empty() {
        let stat = git(repo, &["diff", "--stat=160", &mb, &red.tip], &[]).unwrap_or_default();
        p.push_str(&format!("The lane's diff, by file:\n{}\n", cap(&stat, 1000)));
        let near = ctx.files.first().and_then(|f| f.strip_prefix("rust/crates/")).and_then(|r| r.split('/').next());
        let manifest = near.and_then(|c| git(repo, &["show", &format!("{}:rust/crates/{c}/Cargo.toml", red.tip)], &[]).ok());
        let files = nearest(&changed, &ctx.files, &manifest.unwrap_or_default());
        let room = CONTEXT_CHARS.saturating_sub(SYSTEM.len() + p.len() + tests.len() + windows.len()).max(DIFF_CHARS);
        p.push_str(&format!("The lane's diff, nearest the red first:\n{}\n", lane_diff(repo, &mb, &red.tip, &files, room)));
    }
    if !windows.is_empty() {
        p.push_str(&format!("The files the reds name:\n{windows}\n"));
    }
    if !tests.is_empty() {
        p.push_str(&format!("The red test's source:\n{tests}\n"));
    }
    p.push_str("Answer with the diff or with NO: and the reason.");
    ctx.prompt = p;
    ctx
}

// ---------------------------------------------------------------------------------------------------------------------
// The answer: its form, and whether it may be offered at all.
// ---------------------------------------------------------------------------------------------------------------------

/// The two forms an answer may take, or neither.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Patch(String),
    /// The reason, and the files its `need_files:` line asks to read.
    No(String, Vec<String>),
    Neither(String),
}

const FENCE: &str = "```";

/// The paths of an answer's `need_files: ["path", ...]` line, none when it has none or it is no such list.
fn need_files(text: &str) -> Vec<String> {
    let list = text.split_once("need_files:").map(|(_, rest)| rest.trim_start()).filter(|r| r.starts_with('['));
    let list = list.and_then(|r| r.split_inclusive(']').next()).unwrap_or_default();
    // fail-open-allow: a list that does not read asks for nothing, so the no stands as it was said.
    serde_json::from_str(list).unwrap_or_default()
}

/// Read the model's answer: a fenced diff (or a bare one) is a patch, a line starting `NO:` is a no, else neither.
pub fn parse_answer(text: &str) -> Answer {
    for word in ["diff", "patch"] {
        let fence = format!("{FENCE}{word}");
        if let Some(at) = text.find(&fence) {
            let body = text[at + fence.len()..].split_once('\n').map(|(_, rest)| rest).unwrap_or_default();
            let end = body.find(&format!("\n{FENCE}")).map(|e| e + 1).unwrap_or(body.len());
            let patch = body[..end].to_owned();
            if patch.contains("@@") {
                return Answer::Patch(patch);
            }
        }
    }
    if let Some(at) = text.find("diff --git ").filter(|a| *a == 0 || text[..*a].ends_with('\n')) {
        let patch = text[at..].split(&format!("\n{FENCE}")).next().unwrap_or_default().to_owned();
        if patch.contains("@@") {
            return Answer::Patch(patch + "\n");
        }
    }
    if let Some(at) = text.lines().position(|l| l.trim_start().starts_with("NO:")) {
        let rest = text.lines().skip(at).collect::<Vec<_>>().join("\n");
        let said = rest.split("need_files:").next().unwrap_or_default();
        let why: String = said.trim().trim_start_matches("NO:").trim().chars().take(800).collect();
        return Answer::No(why, need_files(&rest));
    }
    let need = need_files(text);
    if !need.is_empty() {
        return Answer::No("it asks for files it was not shown".into(), need);
    }
    Answer::Neither(text.chars().take(300).collect())
}

fn is_test_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.starts_with("tests/")
        || path.contains("/tests/")
        || path.contains("/testdata/")
        || path.contains("/fixtures/")
        || path.starts_with("blackbox/")
        || name.ends_with("_test.go")
        || name.ends_with("_test.rs")
        || name.ends_with("_tests.rs")
        || (name.starts_with("test_") && name.ends_with(".py"))
        || name.ends_with("-test")
}

/// Removed lines that carry an assertion or a test's own attribute: a patch dropping one weakens a test.
const ASSERTION_WORDS: [&str; 9] = ["assert", "#[test]", "#[tokio::test]", "should_panic", "expect_err", "t.Fatal", "t.Error", "t.Fail", "panic!("];
/// Added lines that skip a test or silence a check or a lint.
const SKIP_WORDS: [&str; 12] = [
    "#[ignore", "t.Skip", ".Skip(", "pytest.mark.skip", "unittest.skip", "@skip", "#[cfg(any())]", "#[cfg(FALSE)]",
    "#[allow(", "#![allow(", "-allow:", "nolint",
];

/// Why a patch weakens a test, or None. The check is code, not the model's word: a patch that removes an assertion or a
/// test attribute, adds a skip, an ignore or a lint/check allowance, deletes a test file, or edits a check (`checks/`: its
/// code, allow-lists and baselines) is refused before any job runs, however green it might go.
pub fn weakens_a_test(patch: &str) -> Option<String> {
    let mut path = String::new();
    let mut deleting = false;
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            path = rest.rsplit(" b/").next().unwrap_or_default().to_owned();
            deleting = false;
            if path.starts_with("checks/") {
                return Some(format!("the patch edits {path}, a check (its code, allow-list or baseline): a cure never changes the check that judged it"));
            }
            continue;
        }
        if line.starts_with("deleted file mode") {
            deleting = true;
            continue;
        }
        if let Some(p) = line.strip_prefix("+++ ") {
            match p.trim() {
                "/dev/null" => deleting = true,
                b => path = b.strip_prefix("b/").unwrap_or(b).to_owned(),
            }
            if path.starts_with("checks/") {
                return Some(format!("the patch edits {path}, a check (its code, allow-list or baseline): a cure never changes the check that judged it"));
            }
            if deleting && is_test_path(&path) {
                return Some(format!("the patch deletes the test file {path}"));
            }
            continue;
        }
        if let Some(p) = line.strip_prefix("--- ") {
            if path.is_empty() {
                path = p.trim().trim_start_matches("a/").to_owned();
            }
            continue;
        }
        if let Some(removed) = line.strip_prefix('-') {
            if let Some(w) = ASSERTION_WORDS.iter().find(|w| removed.contains(*w)) {
                return Some(format!("the patch removes a line carrying {w:?} in {path}: {}", removed.trim()));
            }
        }
        if let Some(added) = line.strip_prefix('+') {
            if let Some(w) = SKIP_WORDS.iter().find(|w| added.contains(*w)) {
                return Some(format!("the patch adds {w:?} in {path}, which skips a test or silences a check: {}", added.trim()));
            }
        }
    }
    if deleting && is_test_path(&path) {
        return Some(format!("the patch deletes the test file {path}"));
    }
    None
}

/// The patch as git makes it: the model's diff applied to the tip's tree in a scratch index (its hunk counts
/// recounted), and git's own diff of the tip against that tree. Err is git's words when it does not apply.
pub fn canonical_patch(repo: &Path, tip: &str, patch: &str, dir: &Path) -> Result<String, String> {
    let answer = dir.join("answer.diff");
    crate::atomic_write(&answer, patch.as_bytes(), true).map_err(|e| format!("the patch did not write: {e}"))?;
    let index = dir.join("cure.index");
    let _ = std::fs::remove_file(&index);
    let env = [("GIT_INDEX_FILE", index.as_path())];
    git(repo, &["read-tree", tip], &env)?;
    let answer_s = answer.to_string_lossy().into_owned();
    let applied = git(repo, &["apply", "--cached", "--recount", "--whitespace=nowarn", &answer_s], &env);
    let tree = applied.and_then(|_| git(repo, &["write-tree"], &env));
    let _ = std::fs::remove_file(&index);
    let tree = tree.map_err(|why| format!("the patch does not apply to the tip: {why}"))?;
    let out = git(repo, &["diff", "--full-index", tip, tree.trim()], &[])?;
    if out.trim().is_empty() {
        return Err("the patch changes nothing".into());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------------------------------
// One cure: context, step, checks, proof.
// ---------------------------------------------------------------------------------------------------------------------

/// A cure's end: a proven patch, a plain no the author is told, or a box that cannot cure at all (no repo, no bridge,
/// no model endpoint, the model down), recorded but told to nobody, since it says nothing about the author's red.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Patch { patch: String, job: String, red_job: String },
    No(String),
    Unready(String),
}

/// What one cure reads besides its red: the settings' answers, the Fab it asks, and the bridge.
pub struct CureEnv<'a> {
    /// `fire.repo`: the checkout the lane's tip is read from and its proof jobs ship from.
    pub repo: String,
    /// `console.voice_front_url`: the local model's OpenAI-compatible endpoint.
    pub url: String,
    /// The model arm the request names (resident.rs `cure_arm`).
    pub arm: String,
    pub bridge: Result<PathBuf, String>,
    /// The budget and the day's cap the request is held to (`fire.budget_*`, `fire.cures_per_day`).
    pub(crate) cfg: FireConfig,
    pub fab: &'a dyn Fab,
    pub home: &'a FireHome,
}

fn note(home: &FireHome, id: &str, kind: &str, payload: Value) {
    let _ = home.record_event(id, kind, payload, crate::now_secs());
}

/// The longest answer a cure asks for: a whole patch and its reason. Its price is in every request's.
const MAX_ANSWER_TOKENS: u64 = 8192;

/// Characters to one token, for pricing a prompt before any endpoint has counted it: the measured divisor
/// fleetd-front's contextloop.rs uses, low enough that code and logs are not under-priced.
const CHARS_PER_TOKEN: f64 = 2.7;

/// The ledger kind of a cure's one model request, written before it is sent.
const REQUEST: &str = "request";

/// Held over the count and the `request` event it admits, so cures running together cannot pass the cap together.
static ADMIT: Mutex<()> = Mutex::new(());

/// The most requests one red gets: the step, and one second look at files its no asked for.
const REQUESTS: usize = 2;

/// The shortest answer a second look is worth asking for; the first is always priced at the longest.
const LEAST_SECOND_TOKENS: u64 = 2048;

/// The cures that asked the model since `day`, and how many of today's cure ledgers do not read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CuresToday {
    pub asked: u64,
    pub unread: u64,
}

/// Count the day's cures from their own ledgers, but for `own`. The fire home also keeps thousands of other trajectories,
/// most in an older form, so no `record.json` is opened: a cure's folder is named `land-`, its ledger is opened only when
/// it was written since `day`, and one that does not read then is counted apart.
pub fn cures_today(home: &FireHome, day: u64, own: &str) -> Result<CuresToday, String> {
    let mut count = CuresToday::default();
    for entry in std::fs::read_dir(home.root().join("traj")).map_err(|e| format!("readdir traj: {e}"))? {
        let Ok(entry) = entry else {
            count.unread += 1;
            continue;
        };
        let Some(id) = entry.file_name().to_str().filter(|n| n.starts_with("land-") && *n != own).map(str::to_owned) else { continue };
        match std::fs::metadata(entry.path().join("log.jsonl")).and_then(|m| m.modified()) {
            Ok(at) if at.duration_since(std::time::UNIX_EPOCH).is_ok_and(|d| d.as_secs() < day) => {}
            Ok(_) => match home.log_ledger(&id).verify_and_read() {
                Ok(events) => count.asked += u64::from(events.iter().any(|e| e.kind == REQUEST && e.ts >= day)),
                Err(_) => count.unread += 1,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => count.unread += 1,
        }
    }
    Ok(count)
}

/// Admit one model request on the trajectory `id` and answer the longest answer it may ask, or say which setting refuses it.
fn admit(home: &FireHome, id: &str, cfg: &FireConfig, arm: &str, prompt: &str, second: bool) -> Result<u64, Verdict> {
    let unread = |e: String| Verdict::Unready(format!("the cure's own record does not read: {e}"));
    let events = home.log_ledger(id).verify_and_read().map_err(|e| unread(e.to_string()))?;
    let count = |e: &crate::fire::SealedEntry, key: &str| e.payload[key].as_u64().unwrap_or(0);
    let used: u64 = events
        .iter()
        .filter(|e| e.kind == "step")
        .map(|e| cfg.weighted_tokens(count(e, "prompt_tokens"), count(e, "completion_tokens")))
        .sum();
    let prompt_tokens = ((prompt.chars().count() + SYSTEM.chars().count()) as f64 / CHARS_PER_TOKEN).ceil() as u64;
    let left = cfg.budget_tokens.saturating_sub(used + prompt_tokens) as f64 / cfg.budget_output_weight;
    let answer = if second { (left as u64).clamp(LEAST_SECOND_TOKENS, MAX_ANSWER_TOKENS) } else { MAX_ANSWER_TOKENS };
    let price = used + cfg.weighted_tokens(prompt_tokens, answer);
    if price > cfg.budget_tokens {
        return Err(Verdict::No(format!(
            "over budget, so no model was asked: {used} used, about {prompt_tokens} prompt tokens and an answer of up to {answer} weigh {price} > fire.budget_tokens ({})",
            cfg.budget_tokens
        )));
    }
    let now = crate::now_secs();
    let day = now - now % 86_400;
    let _held = ADMIT.lock().unwrap_or_else(|e| e.into_inner());
    let uncounted = |e: String| Verdict::Unready(format!("the cures already run cannot be counted: {e}"));
    let own: Vec<u64> = events.iter().filter(|e| e.kind == REQUEST).map(|e| e.ts).collect();
    if own.len() as u64 >= cfg.budget_requests {
        return Err(Verdict::No(format!("budget exhausted: {} >= fire.budget_requests ({})", own.len(), cfg.budget_requests)));
    }
    if own.len() >= REQUESTS {
        return Err(Verdict::No(format!("this red already had its {REQUESTS} requests")));
    }
    // A ledger that does not read counts as a cure: it can close the cap early, never open it, and stops no cure under it.
    let mut today = CuresToday::default();
    if !own.iter().any(|ts| *ts >= day) {
        today = cures_today(home, day, id).map_err(uncounted)?;
        if today.asked + today.unread >= cfg.cures_per_day {
            return Err(Verdict::No(format!(
                "the day's cap is reached, so no model was asked: {} cures since 00:00 UTC and {} cure ledgers that do not read >= fire.cures_per_day ({})",
                today.asked, today.unread, cfg.cures_per_day
            )));
        }
    }
    home.record_event(id, REQUEST, json!({"asked": arm, "prompt_tokens_est": prompt_tokens, "max_tokens": answer, "price": price, "cures_today": today.asked, "unread": today.unread}), now)
        .map(|_| answer)
        .map_err(|(_, why)| Verdict::Unready(format!("the request did not record: {why}")))
}

/// The step: the request on the bridge's stdin, its JSON answer read back.
fn step(bridge: &Path, url: &str, arm: &str, prompt: &str, most: u64, id: &str) -> Result<Value, String> {
    let request = json!({"url": url, "model": arm, "system": SYSTEM, "prompt": prompt, "max_tokens": most, "timeout_s": 240});
    let mut env = BTreeMap::new();
    env.insert(crate::fire_store::TRAJ_ENV.to_string(), id.to_string());
    let StepAnswer { answer, failure } = crate::fire::run_step(bridge, &request.to_string(), &env);
    if !failure.is_empty() {
        return Err(failure);
    }
    let line = answer.lines().rev().find(|l| l.trim_start().starts_with('{')).unwrap_or("");
    serde_json::from_str::<Value>(line)
        .map_err(|_| format!("no answer: {} wrote no JSON line ({})", bridge.display(), answer.chars().take(200).collect::<String>()))
}

/// A second look starts within this of the cure's start: one more step (240 s) after it still answers inside ten minutes.
const SECOND_LOOK_BY: Duration = Duration::from_secs(300);

/// About eight thousand tokens, the whole of a second request.
const SECOND_CHARS: usize = 24_000;

/// The second look's prompt: the first with windows of the files its no asked for that the tip holds, around the line
/// asked for, else the lane's first change in the file; and the paths shown. None when the tip holds none of them.
fn second_look(repo: &Path, tip: &str, ctx: &Context, why: &str, need: &[String]) -> Option<(String, Vec<String>)> {
    let blob = |p: &str| git(repo, &["cat-file", "-t", &format!("{tip}:{p}")], &[]).is_ok_and(|t| t.trim() == "blob");
    let mut files: Vec<(String, Option<usize>)> = Vec::new();
    for asked in need.iter().take(4) {
        let (path, line) = match asked.rsplit_once(':') {
            Some((path, n)) if n.parse::<usize>().is_ok() => (path, n.parse().ok()),
            _ => (asked.as_str(), None),
        };
        let path = path.trim_start_matches("./");
        let held = blob(path).then(|| (path.to_owned(), line));
        let held = held.or_else(|| named_paths(std::slice::from_ref(asked), "", &ctx.changed, &blob).into_iter().next());
        if let Some(held) = held.filter(|h| !files.iter().any(|f| f.0 == h.0)) {
            files.push(held);
        }
    }
    let mut prompt = format!(
        "{}\n\nYou answered NO: {why}\nThe files you asked for, at the tip, follow. This is the last look: answer with the diff, or with NO: and the reason.\n",
        ctx.prompt
    );
    let share = SECOND_CHARS.saturating_sub(prompt.len() + SYSTEM.len()) / files.len().max(1);
    let mut shown = Vec::new();
    for (path, line) in files {
        let Ok(text) = git(repo, &["show", &format!("{tip}:{path}")], &[]) else { continue };
        let changed = || {
            let diff = git(repo, &["diff", "-U0", &ctx.merge_base, tip, "--", &path], &[]).ok()?;
            let at = diff.lines().find(|l| l.starts_with("@@ "))?.split('+').nth(1)?;
            at.split([',', ' ']).next()?.parse().ok()
        };
        let line = line.or_else(changed);
        prompt.push_str(&format!("--- {path} at the tip ---\n{}\n", window_in(&text, line, 200, share.saturating_sub(path.len() + 40))));
        shown.push(path);
    }
    (!shown.is_empty()).then_some((prompt, shown))
}

/// Cure one red, recording each stage on the trajectory `id`: context, step, a second look when the no asks for one,
/// checks, proof.
pub fn cure(red: &LandRed, id: &str, env: &CureEnv<'_>) -> Verdict {
    let started = std::time::Instant::now();
    let home = env.home;
    let repo = PathBuf::from(env.repo.trim());
    if env.repo.trim().is_empty() || !repo.is_dir() {
        return Verdict::Unready(format!("fire.repo names no checkout ({:?}), so the lane's tip cannot be read", env.repo));
    }
    let bridge = match &env.bridge {
        Ok(b) => b.clone(),
        Err(why) => return Verdict::Unready(why.clone()),
    };
    if env.url.trim().is_empty() {
        return Verdict::Unready("console.voice_front_url names no model endpoint, so the local model cannot be asked".into());
    }
    if git(&repo, &["cat-file", "-e", &format!("{}^{{commit}}", red.tip)], &[]).is_err() {
        return Verdict::No(format!("the tip {} is not in {}, so nothing can be read or proven on it", red.tip, repo.display()));
    }
    if red.job.is_empty() {
        return Verdict::No("the red names no gate job, so there is no command to prove a patch with".into());
    }
    let argv: Vec<String> = env
        .fab
        .job(&red.job)
        .as_ref()
        .and_then(|j| j.get("argv"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    if argv.is_empty() {
        return Verdict::No(format!("Fab keeps no command for the failing job {}, so no proof can rerun it", red.job));
    }
    let log = env.fab.log(&red.job);
    let ctx = build_context(red, &repo, log.as_deref());
    let files = home.traj_dir(id).join("files");
    let _ = crate::ensure_dir_0700(&files);
    let _ = crate::atomic_write(&files.join("context.txt"), ctx.prompt.as_bytes(), true);
    note(home, id, "context", json!({"chars": ctx.prompt.len() + SYSTEM.len(), "files": ctx.files, "log_read": ctx.log_read, "merge_base": ctx.merge_base}));

    let mut prompt = ctx.prompt.clone();
    // The first no, while a second look at the files it asked for runs.
    let mut first: Option<String> = None;
    let patch = loop {
        let second = first.is_some();
        // A second look that cannot run leaves the first no standing, never a box's fault in its place.
        let kept = |why: String, first: &Option<String>| first.as_ref().map(|no| Verdict::No(format!("the model says no: {no} (no second look: {why})")));
        let most = match admit(home, id, &env.cfg, &env.arm, &prompt, second) {
            Ok(most) => most,
            Err(refused) => {
                let (Verdict::No(why) | Verdict::Unready(why)) = &refused else { return refused };
                return kept(why.clone(), &first).unwrap_or(refused);
            }
        };
        let answered = match step(&bridge, &env.url, &env.arm, &prompt, most, id) {
            Ok(a) => a,
            Err(why) => {
                note(home, id, "step", json!({"failure": why}));
                return kept(why.clone(), &first).unwrap_or_else(|| Verdict::Unready(format!("the model step failed: {why}")));
            }
        };
        let text = answered.get("answer").and_then(Value::as_str).unwrap_or_default().to_owned();
        let _ = crate::atomic_write(&files.join(if second { "answer-2.txt" } else { "answer.txt" }), text.as_bytes(), true);
        // `model` is the endpoint's own word for what answered (null when it named none), `asked` what the request named.
        note(home, id, "step", json!({
            "model": answered.get("model"), "asked": env.arm, "prompt_tokens": answered.get("prompt_tokens"),
            "completion_tokens": answered.get("completion_tokens"), "ms": answered.get("ms"), "finish": answered.get("finish"),
        }));
        match parse_answer(&text) {
            Answer::Patch(p) => break p,
            Answer::No(why, need) => {
                let look = (!second && started.elapsed() < SECOND_LOOK_BY).then(|| second_look(&repo, &red.tip, &ctx, &why, &need)).flatten();
                let Some((more, shown)) = look else { return Verdict::No(format!("the model says no: {why}")) };
                let _ = crate::atomic_write(&files.join("context-2.txt"), more.as_bytes(), true);
                note(home, id, "look", json!({"asked": need, "files": shown, "chars": more.len() + SYSTEM.len()}));
                prompt = more;
                first = Some(why);
            }
            Answer::Neither(said) => return Verdict::No(format!("the model answered neither a patch nor a no: {said}")),
        }
    };
    if let Some(why) = weakens_a_test(&patch) {
        return Verdict::No(format!("the model's patch is refused: {why}"));
    }
    let patch = match canonical_patch(&repo, &red.tip, &patch, &files) {
        Ok(p) => p,
        Err(why) => return Verdict::No(why),
    };
    if let Some(why) = weakens_a_test(&patch) {
        return Verdict::No(format!("the model's patch is refused: {why}"));
    }
    let patch_file = files.join("patch.diff");
    if let Err(e) = crate::atomic_write(&patch_file, patch.as_bytes(), true) {
        return Verdict::Unready(format!("the patch did not write: {e}"));
    }
    // The failing job's own command, on the tip alone and on the tip plus the patch. Main's sha in its words is the
    // lane's merge-base here: the proof runs on the tip, not on the merge the door judged.
    let argv: Vec<String> = argv
        .into_iter()
        .map(|w| if !red.base.is_empty() && w == red.base && !ctx.merge_base.is_empty() { ctx.merge_base.clone() } else { w })
        .collect();
    let sha = fleetd_infra::crypto::sha256_hex(patch.as_bytes());
    let alone = ProofAsk { repo: &repo, tip: &red.tip, patch: None, key: format!("fire-{id}-red"), argv: &argv };
    let cured = ProofAsk { repo: &repo, tip: &red.tip, patch: Some(&patch_file), key: format!("fire-{id}-cure-{}", &sha[..12]), argv: &argv };
    let (red_run, cure_run) = std::thread::scope(|s| {
        let a = s.spawn(|| env.fab.prove(&alone));
        let b = s.spawn(|| env.fab.prove(&cured));
        (a.join().unwrap_or_default(), b.join().unwrap_or_default())
    });
    note(home, id, "proof", json!({
        "tip_alone": {"job": red_run.job, "exit": red_run.exit, "said": red_run.said},
        "with_patch": {"job": cure_run.job, "exit": cure_run.exit, "said": cure_run.said},
    }));
    let named = |j: &str| if j.is_empty() { "none".to_owned() } else { j.to_owned() };
    match (red_run.exit, cure_run.exit) {
        (Some(0), _) => Verdict::No(format!(
            "the red does not reproduce on the lane's tip alone: the failing job's own command exits 0 there (Fab job {}), so it is the merge's red or a flake; re-cut onto main and queue again",
            named(&red_run.job)
        )),
        (None, _) => Verdict::No(format!("the tip-alone run gave no verdict (Fab job {}: {})", named(&red_run.job), red_run.said)),
        (_, Some(0)) => Verdict::Patch { patch, job: cure_run.job, red_job: red_run.job },
        (_, exit) => Verdict::No(format!(
            "the model's patch did not turn the red green: the failing job's own command {} on the tip plus the patch (Fab job {}; the tip alone was red in {})",
            exit.map(|c| format!("exits {c}")).unwrap_or_else(|| format!("gave no verdict ({})", cure_run.said)),
            named(&cure_run.job),
            named(&red_run.job)
        )),
    }
}

/// The row the author is told: the proven patch with both jobs, or the plain no. An unready box tells nobody.
pub fn verdict_text(red: &LandRed, verdict: &Verdict, patch_path: &Path) -> Option<String> {
    let tip: String = red.tip.chars().take(12).collect();
    let reds = if red.ids.is_empty() { "not itemized".to_owned() } else { red.ids.iter().take(4).cloned().collect::<Vec<_>>().join(", ") };
    match verdict {
        Verdict::Patch { patch, job, red_job } => Some(format!(
            "[FYI] cure-a-red for your red on {} at {tip} ({reds}): a patch proven by Fab job {job} (the failing job's own command, green on the tip plus this patch; the tip alone was red in {red_job}). It lands nothing: apply it on your lane (git apply {}) and queue again.\n{FENCE}diff\n{}{FENCE}",
            red.lane,
            patch_path.display(),
            cap(patch, 6000)
        )),
        Verdict::No(why) => Some(format!("[FYI] cure-a-red: no patch for your red on {} at {tip} ({reds}): {why}", red.lane)),
        Verdict::Unready(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn red_ids_read_the_new_reds_set_only() {
        let d = "alone onto main abc (pre-gate): job job_08af73dcaf0f88034ac11f59 on fc83; new reds: check:leak:HOST_PATH:a.rs:9, suite:tests/suite.rs::m::t; red on main too: x";
        assert_eq!(red_ids_of(d), vec!["check:leak:HOST_PATH:a.rs:9".to_owned(), "suite:tests/suite.rs::m::t".to_owned()]);
        assert!(red_ids_of("the export check before any gate").is_empty());
        assert_eq!(red_ids_of("new reds: part:checks, (+2 more)"), vec!["part:checks".to_owned()]);
    }

    #[test]
    fn named_paths_resolve_clippy_ledger_and_check_ids() {
        let changed = vec!["rust/crates/fleetd-planner/src/vendorread.rs".to_owned(), "ledger/divergences.jsonl".to_owned()];
        let at_tip = |p: &str| p == "rust/crates/fleetd-fab/src/jobmeter.rs";
        let ids = [
            "clippy:crates/fleetd-planner/src/vendorread.rs:487:clippy::type-complexity",
            "check:ledger-rows:LEDGER_ROW_REFUSED:ledger/divergences.jsonl_'seat-key-esc'",
            "check:wallclock:TEST_SLEEP:rust/crates/fleetd-fab/src/jobmeter.rs:184",
            "clippy:/tmp/fab-sccache/src/rust/crates/fleetd-planner/src/vendorread.rs:12:unused",
        ]
        .map(str::to_owned);
        let got = named_paths(&ids, "", &changed, &at_tip);
        assert_eq!(
            got,
            vec![
                ("rust/crates/fleetd-planner/src/vendorread.rs".to_owned(), Some(487)),
                ("ledger/divergences.jsonl".to_owned(), None),
                ("rust/crates/fleetd-fab/src/jobmeter.rs".to_owned(), Some(184)),
                ("rust/crates/fleetd-planner/src/vendorread.rs".to_owned(), Some(12)),
            ]
        );
    }

    #[test]
    fn failure_lines_keep_the_fail_block_and_drop_the_passes() {
        let log = "PASS a\nPASS b\nFAIL leak: 1 finding(s)\n  HOST_PATH x.rs:3: a host path\n".to_owned() + &"PASS z\n".repeat(40);
        let got = shown(&failures(&log, &[]), &log);
        assert!(got.contains("FAIL leak") && got.contains("HOST_PATH x.rs:3"), "{got}");
        assert!(got.matches("PASS z").count() < 15, "the passes past the block are dropped: {got}");
    }

    #[test]
    fn an_answer_is_a_patch_a_no_or_neither() {
        let fenced = format!("here\n{FENCE}diff\ndiff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n{FENCE}\nbecause");
        assert_eq!(parse_answer(&fenced), Answer::Patch("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n".into()));
        assert_eq!(parse_answer("NO: an infrastructure fault"), Answer::No("an infrastructure fault".into(), vec![]));
        assert_eq!(
            parse_answer("NO: the widen is not shown\nneed_files: [\"a/b.rs\", \"c.rs:12\"]"),
            Answer::No("the widen is not shown".into(), vec!["a/b.rs".into(), "c.rs:12".into()])
        );
        assert_eq!(parse_answer("NO: x\nneed_files: the rest"), Answer::No("x".into(), vec![]));
        assert!(matches!(parse_answer("I think it is fine"), Answer::Neither(_)));
    }

    #[test]
    fn job_ids_and_exits_read_from_fabs_words() {
        assert_eq!(job_id_in("fab: id=job_00392084d178001d5bba5696 queued").as_deref(), Some("job_00392084d178001d5bba5696"));
        assert_eq!(job_id_in("no job here job_12"), None);
        let rec = json!({"state": "FAILED", "attempts": [{"exit_code": 1}, {"exit_code": 17}]});
        assert_eq!(job_exit(&rec), ("FAILED".to_owned(), Some(17)));
    }
}
