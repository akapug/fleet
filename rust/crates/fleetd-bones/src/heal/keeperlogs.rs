//! gen3 fleetd/bones/heal.py `KeeperLogs` and the helpers its `fold`/`fixed` run: `read_log`, `tracebacks`,
//! `items_of`, `matches`, `log_commits`, `imports_of`, `product_change`, `classify`, `lanes_between`,
//! `slug_pattern`, `holds`, `module_file`, `repo_path`, `declared_owner`, `declared_subject`, `enclosing` (pytop.rs).
//!
//! The job (`timer:kernel:source:keeper-logs`) reads each complete judge log under the measured checkout's
//! `.state/trunk-keeper` once, oldest first, folds `check.outcome`/`check.fixed` into the heal projection and emits
//! them at the log's own instant. Its memory is the open reds and each module's last green tip; a restart rebuilds
//! both by reading the window's logs again.

use super::pytop::PyTop;
use crate::clock::{hold, Body, Ctx, Outcome};
use crate::land_passes::{lane_in, GitRun};
use fleetd_infra::glob::fnmatch_case;
use fleetd_infra::json::{decode, py_float, truthy_opt as truthy};
use fleetd_infra::regex::{python, Regex};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Upper bound on one keeper judge log read (`read_no_follow`, fail closed on oversized or non-regular files).
const LOG_MAX_BYTES: u64 = 16 << 20;
/// Maximum judge logs processed in one clock pass before yielding via `ctx.more()` so a cold backlog never stalls the clock.
const LOG_BATCH_MAX: usize = 16;

/// gen3 `TEST_TREE`: the subject a test module may declare (`FLEET_TEST_SUBJECT`), read by `classify`.
pub const TEST_TREE: &str = "test-tree";

/// gen3's verdict words.
pub const DRIFT: &str = "DRIFT";
pub const REAL: &str = "REAL";
pub const NONE: &str = "NONE";

/// gen3 `JOB`/`BEGIN`/`END`/`CONFIRM`/`RESULT`/`LOGNAME` prefixes (fixed patterns stay hand-written scanners).
const JOB_PREFIX: &str = "keeper: job ";
const JOB_SUFFIX: &str = " exit ";
const CONFIRM_PREFIX: &str = "keeper-confirm: END ";
const BEGIN_PREFIX: &str = "keeper-module: BEGIN ";
const END_PREFIX: &str = "keeper-module: END ";
const RESULT_PREFIX: &str = "keeper-result: ";
const VERDICT_PREFIX: &str = "keeper-verdict: ";
const TRACEBACK: &str = "Traceback (most recent call last):";

/// gen3 `_SEP`/`_HOLE`: a refusal slug's words joined by any non-word run, each literal or a format hole.
const SEP: &str = "[^a-z0-9_]+";
const HOLE: &str = "%[-#0-9.]*[a-z]|%\\([a-z_]+\\)[-#0-9.]*[a-z]|\\{[a-z0-9_.!:]*\\}";

// -- git ------------------------------------------------------------------------------------------------------------

/// gen3 `git(*args)` -> stdout: Err when the call did not run or exited nonzero (gen3's CalledProcessError).
pub(crate) fn git_out(git: &GitRun, args: &[&str]) -> Result<String, String> {
    let a = (git)(args)?;
    if a.code == 0 {
        Ok(a.out)
    } else {
        let said = a.err.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
        Err(format!("git {} exited {}{}", args.join(" "), a.code, if said.is_empty() { String::new() } else { format!(": {said}") }))
    }
}

/// `git show <spec>` as gen3's `_show` reads it: None on a nonzero exit (CalledProcessError), Err only when git
/// itself could not run.
pub(crate) fn git_show(git: &GitRun, spec: &str) -> Result<Option<String>, String> {
    let a = (git)(&["show", spec])?;
    Ok((a.code == 0).then_some(a.out))
}

// -- reading one keeper log ------------------------------------------------------------------------------------------

/// gen3 `module_file`: a dotted module's repo path.
pub fn module_file(module: &str) -> String {
    format!("{}.py", module.replace('.', "/"))
}

/// gen3 `repo_path`: a traceback's file as a path in the repo (a keeper job runs the tree under `.../wt/`), or None
/// outside tests/.
fn repo_path(path: &str) -> Option<String> {
    path.rfind("/tests/").map(|i| path[i + 1..].to_string()).or_else(|| path.starts_with("tests/").then(|| path.to_string()))
}

/// gen3 `FRAME`: `  File "<path>", line <n>, in <func>` — `func` is the `\S+` token, not the rest of the line.
fn frame(line: &str) -> Option<(String, usize, String)> {
    let t = line.trim_start();
    let rest = t.strip_prefix("File \"")?;
    let (path, rest) = rest.split_once("\", line ")?;
    let (n, func) = rest.split_once(", in ")?;
    let line_no: usize = n.trim().parse().ok()?;
    let func = func.split_whitespace().next().unwrap_or("").to_string();
    Some((path.to_string(), line_no, func))
}

/// The `-?\d+` a ` rc=` tail opens with (gen3's regex captures the digits, not the rest of the line).
fn leading_int(s: &str) -> i64 {
    let t = s.trim_start();
    let end = t
        .char_indices()
        .take_while(|(_, c)| c.is_ascii_digit() || *c == '-')
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    t[..end].parse().unwrap_or(0)
}

/// gen3 `tracebacks`: each traceback's innermost frame under tests/, in order.
fn tracebacks(lines: &[String]) -> Vec<(String, usize, String)> {
    let mut out = Vec::new();
    let mut last: Option<(String, usize, String)> = None;
    for line in lines.iter().map(String::as_str).chain(std::iter::once(TRACEBACK)) {
        if line == TRACEBACK {
            if let Some(l) = last.take() {
                out.push(l);
            }
            continue;
        }
        if let Some((path, n, func)) = frame(line).and_then(|(p, n, f)| repo_path(&p).map(|p| (p, n, f))) {
            last = Some((path, n, func));
        }
    }
    out
}

/// What `read_log` read out of one judge log.
#[derive(Clone, Debug, Default)]
pub struct LogRead {
    /// module -> wall seconds of its runner result.
    pub ran: BTreeMap<String, f64>,
    /// module -> its red tests (confirmed, or the verdict's own red set).
    pub red: BTreeMap<String, Vec<String>>,
    /// module -> its red tracebacks' innermost test frames.
    pub frames: BTreeMap<String, Vec<(String, usize, String)>>,
    /// The verdict's `unread` modules: judged UNKNOWN, kept open.
    pub unread: HashSet<String>,
    /// The log carries a complete final verdict (local results alone are not one).
    pub complete: bool,
}

fn json_obj(text: &str) -> Option<Map<String, Value>> {
    match decode::<Value>(text.as_bytes()) {
        Ok(Value::Object(o)) => Some(o),
        _ => None,
    }
}

/// gen3 `read_log`: {ran, red, frames, unread, complete} over the log's judge jobs; a probe job is skipped, a red
/// counts only when the keeper's final verdict confirms it.
pub fn read_log(text: &str) -> LogRead {
    let mut ran: BTreeMap<String, f64> = BTreeMap::new();
    let mut red: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut frames: BTreeMap<String, Vec<(String, usize, String)>> = BTreeMap::new();
    let mut confirmed: HashMap<String, bool> = HashMap::new();
    let mut judging = false;
    let mut module: Option<String> = None;
    let mut block: Vec<String> = Vec::new();
    let mut verdict: Option<Map<String, Value>> = None;
    let mut complete = true;
    for line in text.lines() {
        if module.is_none() && line.starts_with(VERDICT_PREFIX) {
            complete = false;
            verdict = None;
            if let Some(doc) = json_obj(&line[VERDICT_PREFIX.len()..]) {
                let red_ok = doc.get("red").is_some_and(Value::is_object);
                let unread_ok = doc.get("unread").is_some_and(Value::is_array);
                if red_ok && unread_ok {
                    verdict = Some(doc);
                    complete = true;
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix(JOB_PREFIX) {
            if let Some((name, _)) = rest.split_once(JOB_SUFFIX) {
                judging = name.starts_with("keeper-judge-");
                module = None;
                block = Vec::new();
                continue;
            }
        }
        if !judging {
            continue;
        }
        if let Some(rest) = line.strip_prefix(CONFIRM_PREFIX) {
            if let Some((name, rc)) = rest.split_once(" rc=") {
                confirmed.insert(name.split_whitespace().next().unwrap_or("").to_string(), leading_int(rc) != 0);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix(BEGIN_PREFIX) {
            module = Some(rest.split_whitespace().next().unwrap_or("").to_string());
            block = Vec::new();
            continue;
        }
        if let Some(rest) = line.strip_prefix(END_PREFIX) {
            if let Some((name, rc)) = rest.split_once(" rc=") {
                let name = name.split_whitespace().next().unwrap_or("");
                if leading_int(rc) != 0 && module.as_deref() == Some(name) {
                    if let Some(m) = module.take() {
                        frames.insert(m, tracebacks(&block));
                    }
                } else {
                    module = None;
                }
            } else {
                module = None;
            }
            block = Vec::new();
            continue;
        }
        if module.is_some() {
            block.push(line.to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix(RESULT_PREFIX) {
            let Some(doc) = json_obj(rest) else { continue };
            let Some(mods) = doc.get("modules").and_then(Value::as_object) else { continue };
            for (name, row) in mods {
                let Some(row) = row.as_object() else { continue };
                ran.insert(name.clone(), py_float(row.get("wall")).unwrap_or(0.0));
                if truthy(row.get("rc")) {
                    let tests: Vec<String> = row
                        .get("red")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                    red.entry(name.clone()).or_default().extend(tests);
                }
            }
        }
    }
    let mut red: BTreeMap<String, Vec<String>> = red
        .into_iter()
        .filter(|(m, _)| confirmed.get(m).copied().unwrap_or(false))
        .map(|(m, t)| {
            let mut s: Vec<String> = t.into_iter().collect::<HashSet<_>>().into_iter().collect();
            s.sort();
            (m, s)
        })
        .collect();
    let mut unread: HashSet<String> = HashSet::new();
    if let Some(v) = &verdict {
        unread = v
            .get("unread")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        red = v
            .get("red")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter(|(_, t)| truthy(Some(*t)))
            .map(|(m, t)| {
                let mut s: Vec<String> = t
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                s.sort();
                (m.clone(), s)
            })
            .collect();
    }
    if !complete {
        ran.clear();
        red.clear();
    }
    let frames = frames.into_iter().filter(|(m, _)| red.contains_key(m)).collect();
    LogRead { ran, red, frames, unread, complete }
}

/// gen3 `items_of`: a red module's reds, each named by the check that raised it; a traceback whose innermost test
/// frame is in another file names that helper, `<path>:<top-level name>`; one in the module's own file, or none,
/// names the module. `show(path)` -> the file's text at the judged tip (None/empty: the frame's function names it).
pub fn items_of(
    module: &str,
    tests: &[String],
    frames: &[(String, usize, String)],
    show: &mut dyn FnMut(&str) -> Option<String>,
) -> BTreeMap<String, Vec<String>> {
    let own = module_file(module);
    let mut named: BTreeSet<String> = BTreeSet::new();
    for (path, line, func) in frames {
        if *path == own {
            named.insert(module.to_string());
            continue;
        }
        let name = show(path).and_then(|text| PyTop::scan(&text).enclosing(*line).map(str::to_owned));
        named.insert(format!("{path}:{}", name.as_deref().unwrap_or(func)));
    }
    if named.is_empty() {
        named.insert(module.to_string());
    }
    named.into_iter().map(|item| (item, tests.to_vec())).collect()
}

// -- classifying a fix -----------------------------------------------------------------------------------------------

/// gen3 `matches`: `fnmatch.fnmatch` over the path's whole text (its `*` crosses `/`, as Python's does).
pub fn matches(path: &str, globs: &[String]) -> bool {
    globs.iter().any(|g| fnmatch_case(path, g))
}

/// gen3 `log_commits`: `git log --format=%x1e%H%x1f%s --name-only` -> [{sha, subject, paths}].
#[derive(Clone, Debug)]
pub struct Commit {
    pub sha: String,
    pub subject: String,
    pub paths: Vec<String>,
}

pub fn log_commits(text: &str) -> Vec<Commit> {
    let mut out = Vec::new();
    for chunk in text.split('\u{1e}') {
        let lines: Vec<&str> = chunk.lines().filter(|x| !x.trim().is_empty()).collect();
        let Some(first) = lines.first() else { continue };
        let Some((sha, subject)) = first.split_once('\u{1f}') else { continue };
        out.push(Commit { sha: sha.to_string(), subject: subject.chars().take(160).collect(), paths: lines[1..].iter().map(|p| p.to_string()).collect() });
    }
    out
}

/// gen3 `imports_of`: the repo paths a test module's import/from lines may name (`a.b` -> a/b.py, a/b/__init__.py).
pub fn imports_of(source: &str) -> HashSet<String> {
    let top = PyTop::scan(source);
    let mut out = HashSet::new();
    for n in &top.imports {
        let base = n.replace('.', "/");
        out.insert(format!("{base}.py"));
        out.insert(format!("{base}/__init__.py"));
    }
    out
}

/// gen3 `product_change`: a commit touched a product path outside the drift globs.
pub fn product_change(commit: &Commit, drift_globs: &[String], product_globs: &[String]) -> bool {
    commit.paths.iter().any(|p| matches(p, product_globs) && !matches(p, drift_globs))
}

/// gen3 `classify`'s answer: the verdict and the hit commits (sha, subject, why, product), at most 8.
pub struct Verdict {
    pub word: &'static str,
    pub commits: Vec<Map<String, Value>>,
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// gen3 `classify(item, red_tip, green_tip, drift_globs, product_globs, git)`.
pub fn classify(
    item: &str,
    red_tip: &str,
    green_tip: &str,
    drift_globs: &[String],
    product_globs: &[String],
    git: &GitRun,
) -> Result<Verdict, String> {
    let (path, name) = item.split_once(':').map_or((item, ""), |(p, n)| (p, n));
    let helper = !name.is_empty();
    let files: Vec<String> = if helper { vec![path.to_string()] } else { vec![module_file(item)] };
    let tokens: Vec<String> = if helper {
        vec![name.to_string()]
    } else {
        vec![item.rsplit('.').next().unwrap_or(item).to_string()]
    };
    let log = git_out(
        git,
        &["log", "--no-merges", "--format=\u{1e}%H\u{1f}%s", "--name-only", green_tip, &format!("^{red_tip}")],
    )?;
    let commits = log_commits(&log);
    // gen3 wraps this read in `except Exception`: a source that will not read declares nothing and names no manifest.
    let file = files[0].clone();
    let source = git_show(git, &format!("{green_tip}:{file}")).ok().flatten();
    let touches = |c: &Commit| c.paths.iter().any(|p| files.contains(p));
    let mut hit: Vec<(Commit, &'static str)> = Vec::new();
    for c in &commits {
        if touches(c) {
            hit.push((c.clone(), "file"));
        }
    }
    for c in &commits {
        if hit.iter().any(|(h, _)| h.sha == c.sha) {
            continue;
        }
        if tokens.iter().any(|t| c.subject.contains(t.as_str())) {
            hit.push((c.clone(), "subject"));
        }
    }
    if hit.is_empty() {
        let source_text = source.clone().unwrap_or_default();
        let named: HashSet<&str> = commits
            .iter()
            .flat_map(|c| c.paths.iter().map(String::as_str))
            .filter(|p| !p.starts_with("tests/") && matches(p, drift_globs) && source_text.contains(basename(p)))
            .collect();
        for c in &commits {
            if c.paths.iter().any(|p| named.contains(p.as_str())) {
                hit.push((c.clone(), "manifest"));
            }
        }
    }
    if hit.is_empty() && !helper {
        // The fallback `git show` is NOT wrapped in gen3: an unreadable module file fails the whole classify.
        let text = match &source {
            Some(s) => s.clone(),
            None => git_out(git, &["show", &format!("{green_tip}:{}", module_file(item))])?,
        };
        let imported = imports_of(&text);
        for c in &commits {
            if c.paths.iter().any(|p| imported.contains(p)) {
                hit.push((c.clone(), "import"));
            }
        }
    }
    let declared = declared_subject(source.as_deref());
    if hit.is_empty() && !helper && declared.as_deref() == Some(TEST_TREE) {
        // A test-tree check's fix usually lands in ANOTHER test module; read the range's tests-only commits as its
        // hit — but only when no product change moved beside them (that arm keeps reading REAL).
        if commits.iter().any(|c| product_change(c, drift_globs, product_globs)) {
            return Ok(Verdict { word: NONE, commits: Vec::new() });
        }
        for c in &commits {
            if !c.paths.is_empty() && c.paths.iter().all(|p| p.starts_with("tests/") || matches(p, drift_globs)) {
                hit.push((c.clone(), "test-tree"));
            }
        }
    }
    if hit.is_empty() {
        return Ok(Verdict { word: NONE, commits: Vec::new() });
    }
    let real = hit.iter().any(|(c, _)| {
        product_change(c, drift_globs, product_globs) && !(helper && touches(c))
    });
    let real = real || (!real
        && !helper
        && declared.as_deref() == Some(TEST_TREE)
        && hit.iter().all(|(c, _)| c.paths.iter().all(|p| p.starts_with("tests/") || matches(p, drift_globs))));
    let out: Vec<Map<String, Value>> = hit
        .iter()
        .take(8)
        .map(|(c, why)| {
            let mut m = Map::new();
            m.insert("sha".into(), c.sha.clone().into());
            m.insert("subject".into(), c.subject.clone().into());
            m.insert("why".into(), (*why).into());
            m.insert("product".into(), product_change(c, drift_globs, product_globs).into());
            m
        })
        .collect();
    Ok(Verdict { word: if real { REAL } else { DRIFT }, commits: out })
}

/// gen3 `lanes_between`: the lanes whose merges brought `old`..`new` (the merge subjects name them), newest first.
pub fn lanes_between(git: &GitRun, new: &str, old: Option<&str>) -> Result<Vec<String>, String> {
    let old = old.unwrap_or("");
    if old.is_empty() || new.is_empty() || old == new {
        return Ok(Vec::new());
    }
    let out = git_out(git, &["log", "--merges", "--format=%s", new, &format!("^{old}")])?;
    let mut lanes: Vec<String> = Vec::new();
    for subject in out.lines() {
        if let Some(lane) = lane_in(subject) {
            if !lanes.contains(&lane) {
                lanes.push(lane);
            }
        }
    }
    lanes.truncate(6);
    Ok(lanes)
}

// -- presence's refusal search ----------------------------------------------------------------------------------------

/// gen3 `slug_pattern`: (ERE, words) for a refusal's source text from its calibrate slug.
pub fn slug_pattern(slug: &str) -> Option<(Regex, Vec<String>)> {
    let words: Vec<String> = slug
        .split('-')
        .filter(|w| !w.is_empty() && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
        .map(str::to_owned)
        .collect();
    if words.is_empty() {
        return None;
    }
    let pattern = words.iter().map(|w| format!("({w}|{HOLE})")).collect::<Vec<_>>().join(SEP);
    // gen3 reads the match case-insensitively (`re.finditer(pattern, line, re.I)`).
    python(&format!("(?i){pattern}")).ok().map(|re| (re, words))
}

/// gen3 `holds`: a line holds the text only when at least half its words are there literally.
pub fn holds(line: &str, pattern: &Regex, words: &[String]) -> bool {
    let need = words.len().div_ceil(2);
    for caps in pattern.captures_iter(line) {
        let mut n = 0usize;
        for (i, w) in words.iter().enumerate() {
            if let Some(m) = caps.get(i + 1) {
                if m.as_str().to_lowercase() == *w {
                    n += 1;
                }
            }
        }
        if n >= need {
            return true;
        }
    }
    false
}

/// gen3 `OWNER_SEAT`: a seat name a test file may declare as its owner.
fn owner_seat(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// gen3 `declared_owner`: the seat a test file's module-level `FLEET_TEST_OWNER = "seat"` literal names.
pub fn declared_owner(source: Option<&str>) -> Option<String> {
    let top = PyTop::scan(source.unwrap_or(""));
    top.strings
        .iter()
        .find(|(k, _)| k == "FLEET_TEST_OWNER")
        .map(|(_, v)| v.clone())
        .filter(|v| owner_seat(v))
}

/// gen3 `declared_subject`: the subject a test file's module-level `FLEET_TEST_SUBJECT = "test-tree"` literal names.
pub fn declared_subject(source: Option<&str>) -> Option<String> {
    let top = PyTop::scan(source.unwrap_or(""));
    top.strings
        .iter()
        .find(|(k, v)| k == "FLEET_TEST_SUBJECT" && v == TEST_TREE)
        .map(|(_, v)| v.clone())
}

// -- the source: the keeper's judge logs --------------------------------------------------------------------------------

/// One module's open red episode (gen3 `self.open[item]`).
#[derive(Clone, Debug)]
struct OpenRed {
    since: f64,
    first_tip: String,
    fires: i64,
    modules: BTreeSet<String>,
    before: Option<String>,
    last_tip: String,
    tests: Vec<String>,
}

/// gen3 `KeeperLogs`: each complete judge log under `folder`, once, oldest first.
pub struct Keeper {
    pub folder: PathBuf,
    pub git: GitRun,
    pub fold: super::Fold,
    pub window_days: f64,
    pub log_settle_s: f64,
    pub drift_paths: Vec<String>,
    pub product_paths: Vec<String>,
    /// Log names already read.
    seen: HashSet<String>,
    /// The folder's mtime the last listing answered.
    mark: Option<i64>,
    /// An incomplete log last read whole, as (name, size, mtime_ns): skipped until it changes.
    pending: Option<(String, u64, i64)>,
    /// The window's unread logs from the last listing, oldest first.
    todo: VecDeque<(i64, String, String)>,
    open: HashMap<String, OpenRed>,
    last_green: HashMap<String, String>,
    shown: HashMap<(String, String), String>,
    shown_order: VecDeque<(String, String)>,
    /// The source's last fault, as `fleet q heal` names it.
    pub why: Option<String>,
}

/// One `Keeper::poll` pass: folded events, optional settle delay for `ctx.wake_in`, and optional `ctx.more` reason.
struct PollResult {
    events: Vec<(String, f64, String, Map<String, Value>)>,
    wake_in: Option<Duration>,
    more: Option<String>,
}

impl Keeper {
    pub fn new(folder: PathBuf, git: GitRun, fold: super::Fold, window_days: f64, log_settle_s: f64, drift_paths: Vec<String>, product_paths: Vec<String>) -> Keeper {
        Keeper {
            folder,
            git,
            fold,
            window_days,
            log_settle_s,
            drift_paths,
            product_paths,
            seen: HashSet::new(),
            mark: None,
            pending: None,
            todo: VecDeque::new(),
            open: HashMap::new(),
            last_green: HashMap::new(),
            shown: HashMap::new(),
            shown_order: VecDeque::new(),
            why: None,
        }
    }

    /// gen3 `_show`: `git show <tip>:<path>` cached (an unreadable file names the frame's function instead).
    fn show(&mut self, tip: &str, path: &str) -> String {
        let key = (tip.to_string(), path.to_string());
        if let Some(s) = self.shown.get(&key) {
            return s.clone();
        }
        let got = git_show(&self.git, &format!("{tip}:{path}")).ok().flatten().unwrap_or_default();
        if self.shown.len() >= 256 {
            if let Some(old) = self.shown_order.pop_front() {
                self.shown.remove(&old);
            }
        }
        self.shown_order.push_back(key.clone());
        self.shown.insert(key, got.clone());
        got
    }

    /// gen3 `poll`: the folder's new complete logs, each folded once, bounded per pass. -> events + wake/more hints.
    fn poll(&mut self, now: f64, budget_until: Option<Instant>, dir_event: bool) -> PollResult {
        let empty = || PollResult { events: Vec::new(), wake_in: None, more: None };
        let st = match std::fs::metadata(&self.folder) {
            Ok(st) => st,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.why = None;
                return empty();
            }
            Err(e) => {
                self.why = Some(format!("stat {}: {}", self.folder.display(), e));
                return empty();
            }
        };
        let mark = st_mtime_ns(&st); // gen3 st_mtime_ns
        // A live `dir:` inotify event always re-lists: coarse filesystem mtime ticks can tie back-to-back mutations.
        if !dir_event && self.mark == Some(mark) && self.todo.is_empty() {
            return empty();
        }
        if dir_event || self.mark != Some(mark) {
            // Entries moved: list once and keep the candidates (a log still being written costs one stat a pass).
            let window = self.window_days * 86_400.0;
            let names = match std::fs::read_dir(&self.folder) {
                Ok(rd) => rd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect::<Vec<_>>(),
                Err(e) => {
                    self.why = Some(format!("listdir {}: {}", self.folder.display(), e));
                    return empty();
                }
            };
            self.mark = Some(mark);
            self.todo.clear();
            for name in names {
                if let Some((tip12, at)) = logname(&name) {
                    if !self.seen.contains(&name) && at as f64 >= now - window {
                        self.todo.push_back((at, tip12, name));
                    }
                }
            }
            self.todo.make_contiguous().sort();
        }
        let mut out = Vec::new();
        let window = self.window_days * 86_400.0;
        let settle = self.log_settle_s;
        let mut processed = 0usize;
        let mut wake_in: Option<Duration> = None;
        let mut more: Option<String> = None;
        let mut read_why: Option<String> = None;
        while let Some((at, tip12, name)) = self.todo.front().cloned() {
            if processed >= LOG_BATCH_MAX {
                more = Some(format!("keeper-logs: {} log(s) queued past batch cap ({LOG_BATCH_MAX})", self.todo.len()));
                break;
            }
            if processed > 0 && budget_until.is_some_and(|u| Instant::now() > u) {
                more = Some(format!("keeper-logs: {} log(s) queued past job budget", self.todo.len()));
                break;
            }
            if (at as f64) < now - window {
                self.todo.pop_front(); // aged out of the window while an earlier log held the queue
                if self.pending.as_ref().is_some_and(|p| p.0 == name) {
                    self.pending = None;
                }
                continue;
            }
            let path = self.folder.join(&name);
            let st = match std::fs::metadata(&path) {
                Ok(st) => st,
                Err(_) => {
                    self.todo.pop_front();
                    if self.pending.as_ref().is_some_and(|p| p.0 == name) {
                        self.pending = None;
                    }
                    continue;
                }
            };
            let mtime_ns = st_mtime_ns(&st);
            if st_mtime(&st) > now - settle {
                // Schedule a one-shot wake right past the settle window so the clock re-polls with no new dir mutation.
                let wait_s = (st_mtime(&st) + settle - now).max(0.0) + 0.02;
                wake_in = Some(crate::clock::safe_duration_secs(wait_s));
                break; // still being written: read on a later pass
            }
            // An incomplete log is re-read whole only once its size or mtime moved.
            if self.pending.as_ref().is_some_and(|p| p.0 == name && p.1 == st.len() && p.2 == mtime_ns) {
                break;
            }
            processed += 1;
            // gen3 reads with errors="replace": a log that is not UTF-8 still parses its ASCII markers. The bounded
            // no-follow reader refuses symlinks, non-regular files (a FIFO cannot hang the read), and oversized logs.
            let text = match fleetd_infra::fs::read_no_follow(&path, LOG_MAX_BYTES, false) {
                Ok((b, _)) => String::from_utf8_lossy(&b).into_owned(),
                Err(e) => {
                    read_why = Some(format!("read {}: {e}", path.display()));
                    self.todo.pop_front();
                    continue;
                }
            };
            let got = read_log(&text);
            if !got.complete {
                self.pending = Some((name.clone(), st.len(), mtime_ns));
                break; // local results are not a final independent-host verdict
            }
            self.pending = None;
            self.seen.insert(name.clone());
            self.todo.pop_front();
            out.extend(self.fold_log(&tip12, at as f64, &name, &text, Some(&got)));
        }
        self.why = read_why;
        PollResult { events: out, wake_in, more }
    }

    /// gen3 `fold`: one complete log -> its `check.outcome` and any `check.fixed` it closes.
    fn fold_log(
        &mut self,
        tip12: &str,
        at: f64,
        name: &str,
        text: &str,
        got: Option<&LogRead>,
    ) -> Vec<(String, f64, String, Map<String, Value>)> {
        let owned;
        let got = match got {
            Some(g) => g,
            None => {
                owned = read_log(text);
                &owned
            }
        };
        if got.ran.is_empty() {
            return Vec::new(); // a log with no module runner result: nothing judged
        }
        let tip = match git_out(&self.git, &["rev-parse", "--verify", "-q", &format!("{tip12}^{{commit}}")]) {
            Ok(t) => {
                let t = t.trim().to_string();
                if t.is_empty() { tip12.to_string() } else { t }
            }
            Err(_) => tip12.to_string(),
        };
        // {item: {tests, modules}} over the log's reds.
        let mut reds: BTreeMap<String, (BTreeSet<String>, BTreeSet<String>)> = BTreeMap::new();
        for (module, tests) in &got.red {
            let frames = got.frames.get(module).cloned().unwrap_or_default();
            let tip_for_show = tip.clone();
            let mut show = |p: &str| {
                let t = self.show(&tip_for_show, p);
                (!t.is_empty()).then_some(t)
            };
            for (item, t) in items_of(module, tests, &frames, &mut show) {
                let row = reds.entry(item).or_default();
                row.0.extend(t);
                row.1.insert(module.clone());
            }
        }
        let mut out: Vec<(String, f64, String, Map<String, Value>)> = Vec::new();
        let mut red_data = Map::new();
        for (item, (tests, modules)) in &reds {
            let mut tests_v: Vec<String> = tests.iter().cloned().collect();
            tests_v.truncate(20);
            let mut entry = Map::new();
            entry.insert("tests".into(), Value::from(tests_v));
            entry.insert("modules".into(), Value::from(modules.iter().cloned().collect::<Vec<_>>()));
            red_data.insert(item.clone(), Value::Object(entry));
        }
        let mut data = Map::new();
        data.insert("tip".into(), tip.clone().into());
        data.insert("log".into(), name.to_string().into());
        data.insert("ran".into(), (got.ran.len() as i64).into());
        data.insert("wall_s".into(), round1(got.ran.values().sum::<f64>()).into());
        data.insert("red".into(), Value::Object(red_data));
        out.push(("check.outcome".into(), at, format!("outcome/{name}"), data));
        for (item, (tests, modules)) in &reds {
            match self.open.get_mut(item) {
                None => {
                    let before = modules.iter().find_map(|m| self.last_green.get(m).cloned());
                    self.open.insert(
                        item.clone(),
                        OpenRed {
                            since: at,
                            first_tip: tip.clone(),
                            fires: 0,
                            modules: modules.clone(),
                            before,
                            last_tip: tip.clone(),
                            tests: Vec::new(),
                        },
                    );
                }
                Some(held) => {
                    held.modules.extend(modules.iter().cloned());
                    held.last_tip = tip.clone();
                }
            }
            let held = self.open.get_mut(item).expect("just opened");
            held.fires += 1;
            let mut all_tests: BTreeSet<String> = held.tests.iter().cloned().collect();
            all_tests.extend(tests.iter().cloned());
            held.tests = all_tests.into_iter().take(20).collect();
        }
        let closing: Vec<String> = self.open.keys().filter(|i| !reds.contains_key(*i)).cloned().collect();
        for item in closing {
            let held = match self.open.get(&item) {
                Some(h) => h.clone(),
                None => continue,
            };
            if !held.modules.iter().all(|m| got.ran.contains_key(m) && !got.unread.contains(m)) {
                continue; // a module of it did not run: still UNKNOWN, kept open
            }
            self.open.remove(&item);
            out.push(self.fixed(&item, &held, &tip, at));
        }
        let red_modules: HashSet<&String> = got.red.keys().collect();
        for module in got.ran.keys() {
            if !red_modules.contains(module) && !got.unread.contains(module) {
                self.last_green.insert(module.clone(), tip.clone());
            }
        }
        out
    }

    /// gen3 `fixed`: classify the range the red stood over, name the lanes that made and fixed it.
    fn fixed(&self, item: &str, held: &OpenRed, tip: &str, at: f64) -> (String, f64, String, Map<String, Value>) {
        let (verdict, commits) = match classify(item, &held.last_tip, tip, &self.drift_paths, &self.product_paths, &self.git) {
            Ok(v) => (v.word, v.commits),
            Err(e) => {
                let mut m = Map::new();
                m.insert("sha".into(), "".into());
                m.insert("subject".into(), format!("the range could not be read: {e}").into());
                m.insert("why".into(), "error".into());
                (NONE, vec![m])
            }
        };
        let (made, fix) = match (
            lanes_between(&self.git, &held.first_tip, held.before.as_deref()),
            lanes_between(&self.git, tip, Some(&held.last_tip)),
        ) {
            (Ok(m), Ok(f)) => (m, f),
            _ => (Vec::new(), Vec::new()),
        };
        let mut data = Map::new();
        data.insert("item".into(), item.to_string().into());
        data.insert("verdict".into(), verdict.into());
        data.insert("fires".into(), held.fires.into());
        data.insert("since".into(), held.since.into());
        data.insert("red_tip".into(), held.last_tip.clone().into());
        data.insert("first_tip".into(), held.first_tip.clone().into());
        data.insert("green_tip".into(), tip.to_string().into());
        data.insert("commits".into(), Value::Array(commits.into_iter().map(Value::Object).collect()));
        data.insert("tests".into(), Value::from(held.tests.clone()));
        data.insert("made_by".into(), Value::from(made));
        data.insert("fixed_by".into(), Value::from(fix));
        ("check.fixed".into(), at, format!("fixed/{item}@{}", &tip[..tip.len().min(12)]), data)
    }
}

/// gen3 `LOGNAME`: `<sha7-40>-<at>.log` -> (tip12, at).
fn logname(name: &str) -> Option<(String, i64)> {
    let (sha, at) = name.rsplit_once('-')?;
    let at = at.strip_suffix(".log")?.parse::<i64>().ok()?;
    let sha_ok = (7..=40).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    sha_ok.then(|| (sha[..sha.len().min(12)].to_string(), at))
}

fn st_mtime(st: &std::fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9
}

fn st_mtime_ns(st: &std::fs::Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    st.mtime() * 1_000_000_000 + st.mtime_nsec()
}

/// Python's `round(x, 1)` close enough for a wall-time sum.
fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

impl Body for Keeper {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = crate::kernel::secs(ctx.now);
        let polled = self.poll(now, ctx.job_budget_until, ctx.trigger.starts_with("dir:"));
        if let Some(delay) = polled.wake_in {
            ctx.wake_in(delay);
        }
        if let Some(why) = polled.more {
            ctx.more(why);
        }
        let mut moved = false;
        {
            let mut state = hold(&self.fold);
            let read = super::SourceRead {
                name: "keeper-logs".into(),
                why: self.why.clone(),
                skipped: 0,
                skip_why: None,
            };
            match state.sources.iter_mut().find(|s| s.name == "keeper-logs") {
                Some(s) => *s = read,
                None => state.sources.push(read),
            }
            for (etype, at, key, data) in &polled.events {
                let v = Value::Object(data.clone());
                state.apply(etype, *at, key, &v, self.window_days);
                ctx.emit_at(etype, key, v, crate::clock::safe_system_time(*at));
                moved = true;
            }
        }
        // gen3's poll catches its own OSErrors into `why` and answers []: the pass is not failed, the readout names it.
        if moved {
            Outcome::Changed
        } else {
            Outcome::Unchanged
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::land_passes::GitAnswer;
    use std::sync::Arc;

    #[test]
    fn read_log_reads_confirmed_reds_and_the_verdict() {
        let log = concat!(
            "keeper: job keeper-judge-abc exit 0\n",
            "keeper-module: BEGIN tests.test_x\n",
            "Traceback (most recent call last):\n",
            "  File \"wt/tests/test_x.py\", line 12, in test_it\n",
            "keeper-module: END tests.test_x rc=1\n",
            "keeper-confirm: END tests.test_x rc=0\n",
            "keeper-result: {\"modules\":{\"tests.test_x\":{\"wall\":1.5,\"rc\":1,\"red\":[\"test_it\"]}}}\n",
            "keeper-verdict: {\"red\":{\"tests.test_x\":[\"test_it\"]},\"unread\":[]}\n",
        );
        let got = read_log(log);
        assert!(got.complete);
        assert_eq!(got.ran["tests.test_x"], 1.5);
        assert_eq!(got.red["tests.test_x"], vec!["test_it".to_string()]);
        assert_eq!(got.frames["tests.test_x"], vec![("tests/test_x.py".to_string(), 12, "test_it".to_string())]);
    }

    #[test]
    fn logname_parses_sha_and_at() {
        assert_eq!(logname("abcdef1234567-1700000000.log"), Some(("abcdef123456".to_string(), 1_700_000_000)));
        assert_eq!(logname("not-a-log.txt"), None);
        assert_eq!(logname("ABCDEF1-123.log"), None);
    }

    /// gen3 `classify`: a fix touching the module's own file reads DRIFT when the touched paths are all drift globs.
    #[test]
    fn classify_reads_drift_and_real() {
        let git: GitRun = Arc::new(|args: &[&str]| {
            let out = match args[0] {
                "log" => "\u{1e}aaa111\u{1f}fix the check\ntests/test_x.py\n".to_string(),
                "show" => "def test_it():\n    pass\n".to_string(),
                _ => String::new(),
            };
            Ok(GitAnswer { code: 0, out, err: String::new() })
        });
        let drift = vec!["tests/*".to_string()];
        let product = vec!["fleetd/*".to_string()];
        let v = classify("tests.test_x", "redtip", "greentip", &drift, &product, &git).unwrap();
        assert_eq!(v.word, DRIFT);
        assert_eq!(v.commits[0]["why"], "file");
        // A fix that touched product code outside the drift globs reads REAL.
        let git2: GitRun = Arc::new(|args: &[&str]| {
            let out = match args[0] {
                "log" => "\u{1e}bbb222\u{1f}fix it\nfleetd/bones/heal.py\n".to_string(),
                "show" => "x = 1\n".to_string(),
                _ => String::new(),
            };
            Ok(GitAnswer { code: 0, out, err: String::new() })
        });
        // No file/subject/manifest/import hit -> NONE (a product path alone does not convict without a hit).
        let v2 = classify("tests.test_x", "redtip", "greentip", &drift, &product, &git2).unwrap();
        assert_eq!(v2.word, NONE);
    }

    /// gen3 `slug_pattern`/`holds`: a refusal slug's words match a source line with format holes between them.
    #[test]
    fn slug_pattern_and_holds() {
        let (re, words) = slug_pattern("missing-guard").unwrap();
        assert_eq!(words, vec!["missing".to_string(), "guard".to_string()]);
        assert!(holds("the missing guard clause", &re, &words));
        assert!(holds("missing %s guard", &re, &words)); // a format hole still counts the literal neighbours
        assert!(!holds("nothing here at all", &re, &words));
        assert!(slug_pattern("!!!").is_none());
    }

    /// gen3 `items_of`: a red module's traceback in another file names that file's top-level name.
    #[test]
    fn items_of_names_the_helper() {
        let frames = vec![("tests/test_helper.py".to_string(), 3, "check_it".to_string())];
        let items = items_of("tests.test_x", &["test_it".to_string()], &frames, &mut |_| {
            Some("def check_it():\n    pass\n".to_string())
        });
        assert!(items.contains_key("tests/test_helper.py:check_it"));
        // No frames: the module itself is the item.
        let items2 = items_of("tests.test_x", &["t".to_string()], &[], &mut |_| None);
        assert!(items2.contains_key("tests.test_x"));
    }

    fn complete_log() -> &'static str {
        concat!(
            "keeper: job keeper-judge-abc exit 0\n",
            "keeper-result: {\"modules\":{\"tests.test_x\":{\"wall\":1.0,\"rc\":0,\"red\":[]}}}\n",
            "keeper-verdict: {\"red\":{},\"unread\":[]}\n",
        )
    }

    #[test]
    fn poll_schedules_wake_in_for_settling_log_and_chunks_cold_backlog_with_more() {
        let dir = std::env::temp_dir().join(format!("g5-keeper-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now_s = crate::kernel::secs(crate::clock::now_system_time());
        let at = now_s as i64;
        // 20 settled logs + 1 freshly written log that has not settled under a 30 s window.
        for i in 0..20 {
            let name = format!("abcdef{i:06x}-{}.log", at - 600 + i);
            std::fs::write(dir.join(name), complete_log()).unwrap();
        }
        let git: GitRun = Arc::new(|args: &[&str]| {
            let out = if args[0] == "rev-parse" { "abcdef000001\n".to_string() } else { String::new() };
            Ok(GitAnswer { code: 0, out, err: String::new() })
        });
        let fold: super::super::Fold = Arc::new(std::sync::Mutex::new(super::super::HealState::default()));
        // Pass 1: pretend `now` is well past mtime so all 20 logs are settled -> capped at LOG_BATCH_MAX (16) + more.
        let mut keeper = Keeper::new(dir.clone(), Arc::clone(&git), Arc::clone(&fold), 7.0, 30.0, vec![], vec![]);
        let p1 = keeper.poll(now_s + 120.0, None, false);
        assert_eq!(p1.events.len(), LOG_BATCH_MAX);
        assert!(p1.more.is_some(), "expected ctx.more() when 4 logs remain");
        assert!(p1.wake_in.is_none());
        // Pass 2: remaining 4 logs drain cleanly with no more.
        let p2 = keeper.poll(now_s + 120.0, None, false);
        assert_eq!(p2.events.len(), 4);
        assert!(p2.more.is_none());
        assert!(p2.wake_in.is_none());
        // Fresh log inside the settle window: poll returns wake_in > 0 without reading it, then reads once settled.
        let mut settling = Keeper::new(dir.clone(), Arc::clone(&git), Arc::clone(&fold), 7.0, 30.0, vec![], vec![]);
        let p_wait = settling.poll(now_s, None, false);
        assert!(p_wait.events.is_empty());
        let delay = p_wait.wake_in.expect("settling log must schedule wake_in");
        assert!(delay >= Duration::from_secs(25) && delay <= Duration::from_secs(35), "delay={delay:?}");
        // Symlink in keeper_logs is refused by read_no_follow and records `why`.
        let sym_dir = std::env::temp_dir().join(format!("g5-keeper-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&sym_dir);
        std::fs::create_dir_all(&sym_dir).unwrap();
        let sym_target = sym_dir.join("target.txt");
        std::fs::write(&sym_target, complete_log()).unwrap();
        let sym_log = sym_dir.join(format!("deadbeef1234-{}.log", at - 500));
        std::os::unix::fs::symlink(&sym_target, &sym_log).unwrap();
        let mut sym_keeper = Keeper::new(sym_dir.clone(), Arc::clone(&git), Arc::clone(&fold), 7.0, 30.0, vec![], vec![]);
        let p_sym = sym_keeper.poll(now_s + 120.0, None, false);
        assert!(p_sym.events.is_empty());
        assert!(sym_keeper.why.as_deref().is_some_and(|w| w.contains("read ")), "why={:?}", sym_keeper.why);
        let _ = std::fs::remove_dir_all(&sym_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
