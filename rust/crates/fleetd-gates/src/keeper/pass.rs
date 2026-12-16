//! Keeper pass execution: `--apply` (`verdict_pass`), `--attribute` (`attribute_pass`),
//! `--incremental` (`incremental_pass`), and `--curing` / `--curing-test` (`curing_pass`).
//! Reuses `keeper::{conf, parts, plan, tree, state}` and `land::{git, lander::revert}`.

use super::conf::Conf;
use super::converge::converge_and_reconcile;
use super::landgate;
use super::parts::{part_slots, Walls};
use super::plan::{fmt_g, host_evidence, part_requests, part_requests_with_custody, part_sample, reread_groups, retry_argv, PartRequest, PassAsk};
use super::selection::Selection;
use super::state::*;
use super::tree::{module_name, GitTree, TESTS};
use crate::land::git::{self, is_oid, short};
use crate::land::lander::{self, revert};
use fleetd_infra::child::capped;
use fleetd_infra::crypto::{hex_encode, sha256};
use fleetd_infra::fs::LockGuard;
use fleetd_infra::pyjson::dumps_value;
use fleetd_infra::regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const RESULT_PREFIX: &str = "keeper-result: ";
const REFUSED_PREFIX: &str = "fab: REFUSED ";
const JOB_OUTPUT_CAP: usize = 16 * 1024 * 1024;
const UNSUBMITTED_RETRIES: usize = 2;
const FLAKE_BASE_PATIENCE: &str = "tasks.trunk_keeper.flake_base_patience_s";

/// gen3 3546546aa62f `base_bounded`: caps every host-flake base submission to `FLAKE_BASE_PATIENCE` from now.
struct BaseBoundedRunner<'a> {
    inner: &'a dyn JobRunner,
    deadline: Instant,
    patience_s: i64,
}

impl JobRunner for BaseBoundedRunner<'_> {
    fn run_job(&self, argv: &[String], timeout: Duration) -> JobOutput {
        let left = self.deadline.saturating_duration_since(Instant::now());
        let bound = timeout.min(left);
        if bound.is_zero() {
            return JobOutput {
                code: 124,
                text: format!(
                    "keeper: OVERDUE no answer from the base read on the raw host inside {FLAKE_BASE_PATIENCE} ({} s)\n",
                    self.patience_s
                ),
            };
        }
        let mut out = self.inner.run_job(argv, bound);
        if Instant::now() >= self.deadline && result_of(&out.text).is_none() {
            out.code = 124;
            if !out.text.contains(FLAKE_BASE_PATIENCE) {
                out.text.push_str(&format!(
                    "\nkeeper: OVERDUE no answer from the base read on the raw host inside {FLAKE_BASE_PATIENCE} ({} s)\n",
                    self.patience_s
                ));
            }
        }
        out
    }
    fn capacity(&self, timeout: Duration) -> Option<Map<String, Value>> {
        self.inner.capacity(timeout)
    }
    fn post_notice(&self, room: &str, text: &str, recipient: Option<&str>, timeout: Duration) -> Option<String> {
        self.inner.post_notice(room, text, recipient, timeout)
    }
}

/// Output of one executed `fab` command.
#[derive(Clone, Debug)]
pub struct JobOutput {
    pub code: i32,
    pub text: String,
}

/// A runner that keeps what each job it ran answered: the body of a pass's evidence log ([`Recording::keep`]).
pub(crate) struct Recording<'a> {
    inner: &'a dyn JobRunner,
    text: std::cell::RefCell<String>,
}

impl<'a> Recording<'a> {
    pub(crate) fn new(inner: &'a dyn JobRunner) -> Self {
        Self { inner, text: std::cell::RefCell::new(String::new()) }
    }

    /// Writes what the runs answered to `log_rel` under `state_dir` (the path every verdict names), and answers the path
    /// the verdict may name: `log_rel` once written. A log that cannot be written is never named as if it were: the
    /// answer is "UNWRITTEN <path>: <why>", with an error line for the pass's output.
    pub(crate) fn keep(&self, state_dir: &Path, log_rel: &str) -> (String, Option<String>) {
        let path = state_dir.join(log_rel);
        let wrote = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&path, self.text.borrow().as_bytes()));
        match wrote {
            Ok(()) => (log_rel.to_owned(), None),
            Err(e) => (
                format!("UNWRITTEN {log_rel}: {e}"),
                Some(format!("keeper: ERROR: the evidence log {} was not written: {e}", path.display())),
            ),
        }
    }
}

impl JobRunner for Recording<'_> {
    fn run_job(&self, argv: &[String], timeout: Duration) -> JobOutput {
        let out = self.inner.run_job(argv, timeout);
        let mut text = self.text.borrow_mut();
        text.push_str(&format!("== {} (exit {})\n", argv.join(" "), out.code));
        text.push_str(&out.text);
        if !out.text.ends_with('\n') {
            text.push('\n');
        }
        out
    }
    fn capacity(&self, timeout: Duration) -> Option<Map<String, Value>> {
        self.inner.capacity(timeout)
    }
    fn post_notice(&self, room: &str, text: &str, recipient: Option<&str>, timeout: Duration) -> Option<String> {
        self.inner.post_notice(room, text, recipient, timeout)
    }
}

/// Execution boundary for keeper jobs, capacity reads, and room notices (zero Python).
pub trait JobRunner {
    fn run_job(&self, argv: &[String], timeout: Duration) -> JobOutput;
    fn capacity(&self, timeout: Duration) -> Option<Map<String, Value>>;
    fn post_notice(&self, room: &str, text: &str, recipient: Option<&str>, timeout: Duration) -> Option<String>;
}

/// Production runner executing `fab` and `fleet` directly via `fleetd_infra::child::capped`.
pub(crate) struct ProcessRunner;

impl JobRunner for ProcessRunner {
    fn run_job(&self, argv: &[String], timeout: Duration) -> JobOutput {
        let Some((prog, env_pairs, rest)) = split_env_argv(argv) else {
            return JobOutput { code: -1, text: "keeper: empty job argv\n".into() };
        };
        let mut cmd = Command::new(prog);
        cmd.args(rest);
        for (k, v) in env_pairs {
            cmd.env(k, v);
        }
        match capped(&mut cmd, None, timeout.max(Duration::from_secs(1)), JOB_OUTPUT_CAP) {
            Ok(got) => {
                let mut text = String::from_utf8_lossy(&got.out).into_owned();
                text.push_str(&String::from_utf8_lossy(&got.err));
                let code = if got.finished() {
                    got.code().unwrap_or(-1)
                } else {
                    text.push_str(&format!("\nkeeper: OVERDUE job timed out after {}s\n", timeout.as_secs()));
                    124
                };
                JobOutput { code, text }
            }
            Err(e) => JobOutput { code: -1, text: format!("keeper: {prog} did not run: {e}\n") },
        }
    }

    fn capacity(&self, timeout: Duration) -> Option<Map<String, Value>> {
        let mut cmd = Command::new("fab");
        cmd.args(["capacity", "--json"]);
        let got = capped(&mut cmd, None, timeout.max(Duration::from_secs(1)), 2 * 1024 * 1024).ok()?;
        if !got.finished() || got.code() != Some(0) {
            return None;
        }
        let doc: Value = fleetd_infra::json::decode(&got.out).ok()?;
        doc.get("nodes").and_then(Value::as_object).or_else(|| doc.as_object()).cloned()
    }

    fn post_notice(&self, room: &str, text: &str, recipient: Option<&str>, timeout: Duration) -> Option<String> {
        post_via_fleet(room, text, recipient, timeout, false)
    }
}

fn post_via_fleet(room: &str, text: &str, recipient: Option<&str>, timeout: Duration, fallback: bool) -> Option<String> {
    let payload = dumps_value(&json!([room, text]), None, false);
    let key = format!("keeper-notice/{}", hex_encode(&sha256(&[payload.as_bytes()])));
    let mut cmd = Command::new("fleet");
    cmd.args(["chat", "post", "--idempotency-key", &key]);
    let body = if let Some(who) = recipient.filter(|s| !s.is_empty()) {
        cmd.args(["--require-recipient", "--dm", who]);
        text.to_owned()
    } else {
        cmd.args(["--room", room]);
        if fallback { format!("{text}\nUNKNOWN keeper notice recipient; retained in original room.") } else { text.to_owned() }
    };
    cmd.arg(&body);
    let got = match capped(&mut cmd, None, timeout.max(Duration::from_secs(1)), 256 * 1024) {
        Ok(g) if !g.finished() => return Some(format!("notification undelivered: timed out after {}s", timeout.as_secs())),
        Ok(g) => g,
        Err(e) => return Some(format!("notification undelivered: {e}")),
    };
    if got.code() == Some(0) {
        return None;
    }
    let detail = {
        let e = String::from_utf8_lossy(&got.err).trim().to_owned();
        if e.is_empty() { String::from_utf8_lossy(&got.out).trim().to_owned() } else { e }
    };
    if recipient.is_some() && !fallback && detail.contains("fleet chat: recipient UNKNOWN (") {
        return post_via_fleet(room, text, None, timeout, true);
    }
    Some(if detail.is_empty() { format!("exit {}", got.code().unwrap_or(-1)) } else { detail.chars().take(200).collect() })
}

type SplitArgv<'a> = (&'a str, Vec<(&'a str, &'a str)>, &'a [String]);
type NeedGroups = Vec<(Vec<String>, Vec<String>)>;

fn git_bound(conf: &Conf) -> Duration { Duration::from_secs(conf.git_timeout_s.max(5) as u64) }
fn notify_bound(conf: &Conf) -> Duration { Duration::from_secs(conf.notification_timeout_s.max(1) as u64) }
fn room_for<'a>(conf: &'a Conf, project: &'a str) -> &'a str { if conf.room.is_empty() { project } else { conf.room.as_str() } }
fn obj_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn obj_map<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a Map<String, Value>> { m.get(k).and_then(Value::as_object) }
fn obj_map_mut<'a>(m: &'a mut Map<String, Value>, k: &str) -> Option<&'a mut Map<String, Value>> { m.get_mut(k).and_then(Value::as_object_mut) }
fn obj_bool(m: &Map<String, Value>, k: &str) -> bool { m.get(k).and_then(Value::as_bool) == Some(true) }
fn json_map(v: Value) -> Map<String, Value> { match v { Value::Object(m) => m, _ => Map::new() } }
fn pub_timestamp(judged: &Map<String, Value>, fallback: f64) -> f64 { timestamp(judged.get("published_at")).or_else(|| timestamp(judged.get("at"))).unwrap_or(fallback) }

fn str_vec(m: &Map<String, Value>, k: &str) -> Vec<String> {
    m.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}
fn str_set(m: &Map<String, Value>, k: &str) -> BTreeSet<String> {
    m.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}
fn str_refs<'a>(m: &'a Map<String, Value>, k: &str) -> BTreeSet<&'a str> {
    m.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect()
}
fn all_modules(groups: &[(Vec<String>, Vec<String>)]) -> Vec<String> {
    groups.iter().flat_map(|(_, ms)| ms.iter().cloned()).collect()
}
fn filter_groups(groups: &[(Vec<String>, Vec<String>)], wanted: &BTreeSet<String>) -> NeedGroups {
    groups.iter().map(|(n, ms)| (n.clone(), ms.iter().filter(|m| wanted.contains(*m)).cloned().collect::<Vec<_>>())).filter(|(_, ms)| !ms.is_empty()).collect()
}
fn try_pass_lock(state_dir: &Path, name: &str) -> Result<Option<LockGuard>, String> {
    let lock_path = state_dir.join(name);
    std::fs::create_dir_all(state_dir.join(".state")).map_err(|e| format!("creating .state: {e}"))?;
    match LockGuard::try_exclusive(&lock_path) {
        Ok(g) => Ok(Some(g)),
        Err(e) if e.kind() == ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(format!("acquiring {}: {e}", lock_path.display())),
    }
}
fn busy_lock_answer(state_dir: &Path, name: &str) -> Result<(Vec<String>, Map<String, Value>), String> {
    Ok((vec![format!("keeper: another keeper pass holds {}; this one does nothing", state_dir.join(name).display())], load(state_dir)?))
}
fn rev_parse_commit(top: &Path, rev: &str, bound: Duration) -> Result<String, String> {
    let r = git::run(top, &["rev-parse", "--verify", "-q", &format!("{rev}^{{commit}}")], bound, &[]);
    let oid = git::py_strip(&r.out);
    if !r.ok() || !is_oid(oid) { Err(r.said(200)) } else { Ok(oid.to_owned()) }
}
fn is_open_culprit(ep: &Map<String, Value>, culprit: &str) -> bool {
    obj_str(ep, "state") == Some(OPEN) && obj_str(ep, "culprit") == Some(culprit)
}
fn judged_new_set(state: &Map<String, Value>) -> BTreeSet<String> {
    obj_map(state, "judged").map(|j| str_set(j, "new")).unwrap_or_default()
}
fn hex_sha_ok(s: &str) -> bool { (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit()) }
fn overdue_retry(text: &str, _: i32) -> bool { overdue_of(text) }
fn cancelled_retry(text: &str, code: i32) -> bool { cancelled_of(text, code) && !overdue_of(text) }

fn split_env_argv(argv: &[String]) -> Option<SplitArgv<'_>> {
    if argv.is_empty() { return None; }
    if argv[0] != "env" { return Some((argv[0].as_str(), Vec::new(), &argv[1..])); }
    let (mut i, mut envs) = (1, Vec::new());
    while let Some((k, v)) = argv.get(i).and_then(|s| s.split_once('=')) {
        envs.push((k, v));
        i += 1;
    }
    Some((argv.get(i)?.as_str(), envs, &argv[i + 1..]))
}

// --------------------------------------------------------------------------- suite discovery & answer parsing

/// gen3 `land/keeper.py modules_at`: `{needs: [module]}` read from git at `sha`, never touching the worktree.
pub(crate) fn modules_at(top: &Path, sha: &str, conf: &Conf) -> Result<NeedGroups, String> {
    let bound = git_bound(conf);
    let mut listed: Vec<String> = conf.modules.iter().filter(|m| m.as_str() != "suite").cloned().collect();
    if listed.is_empty() {
        let ran = git::run(top, &["ls-tree", "-r", "--name-only", sha, "--", TESTS], bound, &[]);
        if !ran.ok() {
            return Err(format!("git ls-tree at {}: {}", short(sha), ran.said(200)));
        }
        listed = ran
            .out
            .lines()
            .filter_map(module_name)
            .filter(|m| m.rsplit_once('.').is_some_and(|(_, leaf)| leaf.starts_with("test")))
            .collect();
        listed.sort();
        listed.dedup();
        // A gen5 tree (a Rust and Go workspace, no Python test module): its whole suite is scripts/land's gate.
        if listed.is_empty() && landgate::holds(top, sha, bound)? {
            return Ok(vec![(Vec::new(), vec![landgate::MODULE.to_owned()])]);
        }
    }
    let grep = git::run(top, &["grep", "-l", "-F", "FAB_NEEDS", sha, "--", TESTS], bound, &[]);
    if grep.code != 0 && grep.code != 1 {
        return Err(format!("reading module needs at {}: {}", short(sha), grep.said(200)));
    }
    let mut needs_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for hit in grep.out.lines().filter(|l| !l.trim().is_empty()) {
        let Some((_, path)) = hit.split_once(':') else { continue };
        let show = git::run(top, &["show", &format!("{sha}:{path}")], bound, &[]);
        if !show.ok() {
            return Err(format!("reading {path} at {}: {}", short(sha), show.said(200)));
        }
        let declared = parse_fab_needs(&show.out);
        if !declared.is_empty() {
            if let Some(m) = module_name(path) {
                needs_map.insert(m, declared);
            }
        }
    }
    let mut grouped: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
    for m in listed {
        let k = needs_map.get(&m).cloned().unwrap_or_default();
        grouped.entry(k).or_default().push(m);
    }
    Ok(grouped.into_iter().collect())
}

fn parse_fab_needs(text: &str) -> Vec<String> {
    let Ok(line_re) = Regex::new(r"(?m)^FAB_NEEDS\s*=\s*(.+)$") else { return Vec::new() };
    let Ok(str_re) = Regex::new(r#"['"]([A-Za-z0-9_.-]+=[A-Za-z0-9_.:/-]+)['"]"#) else { return Vec::new() };
    let mut out = BTreeSet::new();
    for cap in line_re.captures_iter(text) {
        for item in str_re.captures_iter(&cap[1]) {
            out.insert(item[1].to_owned());
        }
    }
    out.into_iter().collect()
}

fn result_of(text: &str) -> Option<Map<String, Value>> {
    text.lines()
        .rev()
        .find_map(|l| l.strip_prefix(RESULT_PREFIX))
        .and_then(|raw| fleetd_infra::json::decode::<Value>(raw.as_bytes()).ok())
        .and_then(|v| v.as_object().cloned())
}

fn job_of(text: &str) -> Option<String> {
    let re = Regex::new(r"(?m)^fab: job (\S+?)(?:: | ACCEPTED )").ok()?;
    re.captures(text).map(|c| c[1].to_owned())
}

/// Gen3 job_of/terminal_of: only the final native --json record for the first
/// client job is custody. Neither a body line nor a different job proves it ended.
fn terminal_of(text: &str, job: Option<&str>) -> Option<Value> {
    let id = job?;
    let end = text.lines().rev().filter(|line| line.starts_with('{'))
        .filter_map(|line| fleetd_infra::json::decode::<Value>(line.as_bytes()).ok())
        .find(|v| v.get("job_id").is_some() && v.get("terminal").is_some())?;
    (end["job_id"] == id && end["terminal"] == true && matches!(end["state"].as_str(), Some("SUCCEEDED" | "FAILED")))
        .then_some(end)
}

fn node_of(text: &str) -> Option<String> {
    if let Some(res) = result_of(text) {
        if let Some(n) = res.get("node").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            return Some(n.to_owned());
        }
    }
    let re = Regex::new(r"(?m)^fab: job \S+?: (?:DISPATCHED|RUNNING|SUCCEEDED|FAILED) (\S+)").ok()?;
    re.captures_iter(text).last().map(|c| c[1].to_owned())
}

fn refusal_of(text: &str) -> Option<String> {
    let line = text.lines().rev().find(|l| l.starts_with(REFUSED_PREFIX))?;
    let msg = line.strip_prefix(REFUSED_PREFIX)?.trim();
    let stripped = Regex::new(r"\s*\(key [^)]*\)\s*$").map(|re| re.replace(msg, "").into_owned()).unwrap_or_else(|_| msg.to_owned());
    Some(stripped.trim().to_owned())
}

/// gen3 land/keeper.py KEY_CONFLICT: fabd's refusal of a key it already holds for another request
/// (fabd/server.py `_existing_op`), and the `fab: key K` / `fab: source: uploading ` lines its text carries.
const KEY_CONFLICT: &str = "PAYLOAD_CONFLICT";
const UPLOADED: &str = "fab: source: uploading ";

/// gen3 key_of: the key the job's client sent (its last `fab: key K` line), else None.
fn key_of(text: &str) -> Option<String> {
    let re = Regex::new(r"(?m)^fab: key (\S+)").ok()?;
    re.captures_iter(text).last().map(|c| c[1].to_owned())
}

/// gen3 conflict_field: what differed between two requests under one keeper key. `request_key` digests every word the
/// keeper sends, so a PAYLOAD_CONFLICT names a field the fab client derives from the checkout: a client that uploaded
/// the source shipped a commit fabd did not hold (a shallow checkout's snapshot, or a commit only `top` holds), and a
/// shallow `top` says so itself; anything else names the derived fields, never a guess.
fn conflict_field(text: &str, top: &Path, conf: &Conf) -> String {
    if text.lines().any(|l| l.starts_with(UPLOADED)) {
        return format!(
            "tip: the client uploaded a commit fabd did not hold under this key's --ref (a shallow checkout's snapshot, or a commit only {} holds)",
            top.display()
        );
    }
    let bound = Duration::from_secs(conf.git_timeout_s.max(5) as u64);
    let shallow = git::run(top, &["rev-parse", "--is-shallow-repository"], bound, &[])
        .out
        .trim()
        == "true";
    if shallow {
        return format!("tip: {} is a shallow checkout, whose client sends a snapshot commit of the tree", top.display());
    }
    format!(
        "tip, tree or repo: what the fab client derives from {}, the only words the key does not digest",
        top.display()
    )
}

fn overdue_of(text: &str) -> bool {
    text.contains("keeper: OVERDUE ") || text.contains("WALL_EXCEEDED")
}

fn cancelled_of(text: &str, code: i32) -> bool {
    code == 130 || text.contains(": CANCELLED ")
}

fn unsubmitted_of(text: &str, code: i32) -> bool {
    code != 0 && !overdue_of(text) && job_of(text).is_none() && refusal_of(text).is_none() && result_of(text).is_none()
}

// --------------------------------------------------------------------------- judge wave & verdict publication

#[derive(Default)]
pub(crate) struct JudgeSeen {
    pub red: BTreeSet<String>,
    pub raw_red: BTreeSet<String>,
    pub flaky: BTreeSet<String>,
    /// gen3 4e405cd69925: one entry per module red in its part's run and green when its job ran it again alone,
    /// naming the colliding modules (keeper::flakes::part_contention) - a contention event, filed as one thread per
    /// colliding module pair, never one per test per commit.
    pub contention: Vec<Value>,
    pub unread: BTreeSet<String>,
    pub ran_unread: BTreeSet<String>,
    pub refused_mods: BTreeSet<String>,
    pub module_nodes: BTreeMap<String, String>,
    pub confirm_nodes: BTreeMap<String, String>,
    pub module_red: BTreeSet<String>,
    pub watchdog: BTreeSet<String>,
    /// gen3 9c65b35dd82f: split modules whose single piece hit the watchdog cleanly (`{module: piece}`) and modules
    /// whose piece-scoped independent rerun passed cleanly with accounted outcomes.
    pub watchdog_pieces: BTreeMap<String, String>,
    pub selected_passes: BTreeSet<String>,
    /// gen3 c5b8731c65a3: modules one job ran as pieces, and modules whose own retry in that job failed the same named
    /// tests again. Both together mean the red is the test's, never the host's.
    pub split: BTreeSet<String>,
    pub reproduced: BTreeSet<String>,
    pub unloaded: BTreeSet<String>,
    pub exists: BTreeMap<String, bool>,
    pub host_issues: BTreeMap<String, String>,
    pub nodes: BTreeSet<String>,
    pub walls: Walls,
    pub jobs: Vec<String>,
    pub blocked: Vec<Value>,
    pub diagnostics: BTreeMap<String, String>,
    /// gen3 dcfcb6566d43 judge_once `signatures`: the exception lines each red module's run ended with (the job body's
    /// `signatures`), which `code_breaks` reads across hosts.
    pub signatures: BTreeMap<String, Vec<String>>,
    pub isolated_home: Option<bool>,
    pub samples: Vec<Value>,
    /// Reds no alone re-run read (a clippy, check or Go item on the gen5 suite): red on one run's word, never published
    /// as "confirmed alone".
    pub first_sight: BTreeSet<String>,
    /// The runs this reading rests on, each {role, job, node, isolation, cached} as fab reports it (the gen5 suite's
    /// first run and its confirm), so a verdict names where each read happened.
    pub runs: Vec<Value>,
    pair_base: Option<Box<JudgeSeen>>,
    skipped: BTreeSet<String>,
    flattened: BTreeSet<String>,
    ended: BTreeSet<String>,
    verified: BTreeSet<String>,
    accounted_red: BTreeMap<String, BTreeSet<String>>,
    passed: BTreeMap<String, BTreeSet<String>>,
    reread: Option<Value>,
}

impl JudgeSeen {
    /// The shipped job body reports per-module rows, not just a flattened list of reds.
    /// A failure not reproduced by the in-job retry is not a passing control.
    fn read_rows(
        &mut self,
        doc: &Map<String, Value>,
        modules: &[String],
        node: &str,
        verified: bool,
        tests: Option<&BTreeMap<String, Vec<String>>>,
    ) {
        let rows = obj_map(doc, "modules");
        for m in modules {
            let Some(row) = rows.and_then(|rows| obj_map(rows, m)) else {
                self.unread.insert(m.clone());
                continue;
            };
            let rc = row.get("rc").and_then(Value::as_i64);
            let confirm = row.get("confirm_rc").and_then(Value::as_i64);
            let first = str_set(row, "red");
            let again = str_set(row, "confirm_red");
            if rc.is_none() || obj_bool(row, "instrument_fault")
                || (rc != Some(0) && first.is_empty()) || !row.get("red").is_some_and(Value::is_array)
            {
                self.unread.insert(m.clone());
                continue;
            }
            self.module_nodes.insert(m.clone(), node.to_owned());
            let named_mod = tests.and_then(|t| t.get(m)).filter(|v| !v.is_empty());
            if verified {
                self.verified.insert(m.clone());
                if !row.contains_key("tests") && named_mod.is_none() {
                    if obj_bool(row, "outcomes") && rc == Some(0) && first.is_empty() {
                        self.passed.insert(m.clone(), str_set(row, "passed"));
                    }
                    // 894f9147038f: whole, isolated, fully accounted and reproduced *identically*.
                    let empty = |key: &str| row.get(key).is_none_or(|v| v.as_array().is_some_and(Vec::is_empty));
                    if rc != Some(0) && rc != Some(-9) && confirm.is_some_and(|c| c != 0 && c != -9) && obj_bool(row, "outcomes")
                        && !first.is_empty() && first == again
                        && ["red", "confirm_red"].iter().all(|key| row[*key].as_array().is_some_and(|ids| ids.iter().all(Value::is_string)))
                        && first.iter().all(|id| id.strip_prefix(m.as_str()).is_some_and(|s| s.starts_with('.') && s.len() > 1))
                        && empty("pieces") && empty("skipped") && !obj_bool(row, "watchdog")
                        && !row.contains_key("confirm_skipped") && !row.contains_key("diagnostic")
                    {
                        self.accounted_red.insert(m.clone(), first.clone());
                    }
                }
                if let Some(selection) = named_mod {
                    let row_tests: Option<Vec<String>> = row.get("tests").and_then(Value::as_array).map(|a| {
                        a.iter().filter_map(Value::as_str).map(str::to_owned).collect()
                    });
                    let no_skipped = row.get("skipped").is_none_or(|v| v.as_array().is_some_and(Vec::is_empty));
                    if row_tests.as_deref() == Some(selection.as_slice())
                        && rc == Some(0)
                        && first.is_empty()
                        && obj_bool(row, "outcomes")
                        && no_skipped
                    {
                        let ok = str_vec(row, "passed");
                        if selection.iter().all(|scope| ok.iter().any(|t| t == scope || t.starts_with(&format!("{scope}.")))) {
                            self.selected_passes.insert(m.clone());
                        }
                    }
                }
                if obj_bool(row, "watchdog")
                    && obj_str(row, "confirm_skipped") == Some("watchdog")
                    && rc.is_some_and(|c| c != 0)
                    && first.len() == 1
                    && first.contains(m)
                {
                    if let Some(piece) = obj_str(row, "watchdog_piece") {
                        let in_pieces = row
                            .get("pieces")
                            .and_then(Value::as_array)
                            .is_some_and(|arr| arr.iter().any(|p| p.as_str() == Some(piece)));
                        if in_pieces && super::plan::selectable(m, &[piece.to_owned()]).is_some() {
                            self.watchdog_pieces.insert(m.clone(), piece.to_owned());
                        }
                    }
                }
            }
            if rc == Some(-9) || confirm == Some(-9) {
                self.raw_red.extend(first);
                self.unread.insert(m.clone());
                continue;
            }
            self.raw_red.extend(first.iter().cloned());
            self.skipped.extend(str_vec(row, "skipped"));
            let confirm_skipped_wd = obj_str(row, "confirm_skipped") == Some("watchdog");
            for test in first {
                if rc != Some(0) && (confirm_skipped_wd || (confirm.is_some_and(|c| c != 0) && again.contains(&test))) {
                    if &test == m { self.module_red.insert(m.clone()); }
                    self.red.insert(test);
                } else {
                    self.flaky.insert(test);
                }
            }
        }
    }

    /// A whole-module red and a different named red do not confirm one another.
    /// The latter may serve as the next raw read, but only for the entire retry batch.
    fn reread_first(&self, independent: &Self, modules: &[String]) -> Option<Self> {
        let mut seed = Self { isolated_home: Some(true), ..Self::default() };
        for m in modules {
            let here = |t: &&String| module_of(t, modules) == Some(m.as_str());
            if !self.verified.contains(m) || !self.red.contains(m) || self.raw_red.iter().filter(here).count() != 1
                || self.unread.contains(m) || independent.unread.contains(m) { return None; }
            let node = independent.module_nodes.get(m)?;
            if self.module_nodes.get(m)? == node { return None; }
            let ids = independent.accounted_red.get(m)?;
            seed.module_nodes.insert(m.clone(), node.clone());
            seed.verified.insert(m.clone());
            seed.red.extend(ids.iter().cloned());
            seed.raw_red.extend(ids.iter().cloned());
        }
        Some(seed)
    }

    pub(crate) fn to_map(&self) -> Map<String, Value> {
        json_map(json!({
            "red": self.red.iter().cloned().collect::<Vec<_>>(),
            "unread": self.unread.iter().cloned().collect::<Vec<_>>(),
            "module_red": self.module_red.iter().cloned().collect::<Vec<_>>(),
            "unloaded": self.unloaded.iter().cloned().collect::<Vec<_>>(),
            "exists": self.exists,
        }))
    }
}

pub(crate) type PlanMap = BTreeMap<String, Vec<String>>;

pub(crate) struct CustodyPlans<'a> {
    pub plans: &'a std::cell::RefCell<PlanMap>,
    pub on_change: &'a dyn Fn(&PlanMap),
}

#[derive(Default)]
pub(crate) struct JudgeOpts<'a> {
    pub walls: Option<&'a Walls>,
    pub cores: Option<&'a Map<String, Value>>,
    pub fabric: Option<&'a super::parts::Fabric>,
    pub exists: &'a [String],
    pub hosts: Option<&'a BTreeMap<String, String>>,
    pub tests: Option<&'a BTreeMap<String, Vec<String>>>,
    pub pair: Option<&'a str>,
    pub alone: bool,
    pub now: f64,
    /// gen3 `keeper_flakes.raw_host_history`: the record's (module, raw host) host-flake observations, so a module the
    /// record holds red on another host is red on two or more hosts and never settled as one host's flake.
    pub flake_history: Vec<(String, String)>,
    /// gen3 3546546aa62f: prior judged/baseline ancestor SHA checked on the raw host before settling a disagreement.
    pub host_flake_base: Option<&'a str>,
    /// A reread never schedules a third wave. A proven independent first reading skips only its raw job.
    pub again: bool,
    pub first_reading: Option<JudgeSeen>,
    pub reread_end: Option<Instant>,
    pub custody: Option<CustodyPlans<'a>>,
}

/// gen3 c5b8731c65a3 `keeper_flakes.raw_host_history`, read over the record's kept host-flake events: every
/// (module, raw host) pair the record names a module red on inside `tasks.trunk_keeper.flake_window_s` before `now`
/// (an event with no numeric `at`, or outside the window, is no history: gen3 reads the kept window only).
fn flake_history(state: &Map<String, Value>, window_s: f64, now: f64) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let named = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
            .map(str::to_owned)
    };
    if let Some(events) = state.get("flakes").and_then(|f| f.get("events")).and_then(Value::as_array) {
        for e in events {
            let (Some(module), Some(raw), Some(confirm)) = (
                named(e.get("module")),
                named(e.get("raw_host")),
                named(e.get("confirm_host")),
            ) else {
                continue;
            };
            let at = e.get("at").and_then(Value::as_f64);
            if raw != confirm && at.is_some_and(|at| now - window_s <= at && at <= now) {
                out.push((module, raw));
            }
        }
    }
    out
}

/// gen3 c5b8731c65a3 `deterministic_words`: why a red the other host passed stays RED, in one line: it reproduces split
/// from its module, it is red on two or more hosts, or neither.
fn deterministic_words(raw: &str, other: &str, split: bool, elsewhere: &[String]) -> String {
    let mut said: Vec<String> = Vec::new();
    if split {
        said.push(format!(
            "reproduces split from its module: red as its pieces on {raw} and again on their retry alone there, \
             while the whole module passed on {other}"
        ));
    }
    if !elsewhere.is_empty() {
        said.push(format!(
            "red on {} hosts ({raw} here, {} in the flake record), so not a host flake",
            elsewhere.len() + 1,
            elsewhere.join(",")
        ));
    }
    if !said.is_empty() {
        return format!("red on {raw}, passed on {other}; the test's red, not a host's: {}", said.join("; "));
    }
    format!("red on {raw}, passed on {other}; no same-host base failure or flake history")
}

#[allow(clippy::too_many_arguments)]
fn execute_requests(
    reqs: &[PartRequest],
    conf: &Conf,
    runner: &dyn JobRunner,
    walls: &Walls,
    now: f64,
    ask: &PassAsk<'_>,
    ambient: &BTreeSet<String>,
    seen: &mut JudgeSeen,
    top: &Path,
    deadline: Option<Instant>,
) {
    let job_wall = Duration::from_secs((conf.part_wall_s + conf.queue_allowance_s).max(60) as u64);
    for req in reqs {
        let send = |argv: &[String]| {
            let left = deadline.map_or(job_wall, |end| job_wall.min(end.saturating_duration_since(Instant::now())));
            if left < Duration::from_secs(1) { return None; }
            Some(runner.run_job(argv, left))
        };
        let Some(mut ans) = send(&req.argv) else {
            seen.unread.extend(req.modules.iter().cloned());
            continue;
        };
        // gen3 judge_once: a request that placed nothing goes again as it is. A job that ended without a reading needs a
        // key of its own, or fabd answers with that same ended job; one not proven ended keeps its key and is reattached.
        for (limit, pred, word) in [
            (UNSUBMITTED_RETRIES as i64, unsubmitted_of as fn(&str, i32) -> bool, None),
            (conf.cancelled_retries, cancelled_retry, Some("resubmit")),
            (conf.overdue_retries, overdue_retry, Some("retry")),
        ] {
            let mut tries = 0i64;
            while pred(&ans.text, ans.code) && tries < limit {
                tries += 1;
                let cancelled = word == Some("resubmit");
                let ended = cancelled && ans.text.contains(": CANCELLED ")
                    || terminal_of(&ans.text, job_of(&ans.text).as_deref()).is_some();
                let argv = match word.filter(|_| ended) {
                    // A lost client says nothing about its node; a job that ran to its bound implicates the one it ran on.
                    Some(word) => retry_argv(&req.argv, word, tries, node_of(&ans.text).as_deref().filter(|_| !cancelled)),
                    None => Some(req.argv.clone()),
                };
                let Some(retry) = argv.and_then(|argv| send(&argv)) else { break };
                ans = retry;
            }
        }
        let job = job_of(&ans.text);
        let terminal = terminal_of(&ans.text, job.as_deref());
        let succeeded = terminal.as_ref().is_some_and(|end| end["state"] == "SUCCEEDED");
        if let Some(j) = job {
            if !seen.jobs.contains(&j) { seen.jobs.push(j); }
        }
        let node = node_of(&ans.text);
        if let Some(ref n) = node { seen.nodes.insert(n.clone()); }
        if let Some(why) = refusal_of(&ans.text) {
            for m in &req.modules {
                seen.unread.insert(m.clone());
                seen.refused_mods.insert(m.clone());
            }
            // gen3 judge_once: a PAYLOAD_CONFLICT is a key-conflict block naming the key and the differing field.
            let key_conflict = why.starts_with(KEY_CONFLICT);
            let mut block = json!({"needs": req.part.needs, "modules": req.modules, "why": why});
            if key_conflict {
                if let Some(obj) = block.as_object_mut() {
                    obj.insert("kind".into(), json!("key-conflict"));
                    obj.insert("key".into(), json!(key_of(&ans.text)));
                    obj.insert("differs".into(), json!(conflict_field(&ans.text, top, conf)));
                }
            }
            seen.blocked.push(block);
            continue;
        }
        let Some(res) = result_of(&ans.text) else {
            for m in &req.modules {
                seen.unread.insert(m.clone());
                if succeeded { seen.ran_unread.insert(m.clone()); }
            }
            continue;
        };
        if let Some(iso) = res.get("isolated_home").and_then(Value::as_bool) {
            seen.isolated_home = Some(seen.isolated_home.map_or(iso, |prev| prev && iso));
        }
        if let Some(mismatch) = host_evidence(node.as_deref(), &req.part, &req.modules, &ask.exclude, ambient) {
            for m in &req.modules {
                seen.unread.insert(m.clone());
                if terminal.is_some() { seen.ran_unread.insert(m.clone()); }
                seen.diagnostics.insert(m.clone(), mismatch.clone());
                seen.host_issues.insert(m.clone(), mismatch.clone());
            }
            continue;
        }
        if let Some(sample) = part_sample(&req.argv, &Value::Object(res.clone()), node.as_deref(), walls, now, None) {
            seen.samples.push(sample);
        }
        if let Some(ref n) = node {
            if res.get("red").is_some_and(Value::is_array) {
                seen.flattened.extend(req.modules.iter().cloned());
                for m in &req.modules { seen.module_nodes.insert(m.clone(), n.clone()); }
                seen.raw_red.extend(str_vec(&res, "raw_red"));
                seen.flaky.extend(str_vec(&res, "flaky"));
            } else {
                let verified = ans.code == 0 && succeeded && obj_bool(&res, "isolated_home")
                    && !n.eq_ignore_ascii_case("unknown") && !n.contains(char::is_whitespace)
                    && terminal.as_ref().and_then(|end| end["node"].as_str()) == Some(n.as_str());
                seen.read_rows(&res, &req.modules, n, verified, ask.tests);
            }
            if let (Some(base), Some(doc)) = (ask.pair, obj_map(&res, "pair_base")) {
                if obj_str(doc, "sha") == Some(base) && !doc.contains_key("error") {
                    seen.pair_base.get_or_insert_with(Default::default).read_rows(doc, &req.modules, n, false, ask.tests);
                }
            }
        }
        if let Some(mw) = obj_map(&res, "walls") {
            for (m, w) in mw {
                if let Some(v) = w.as_f64().filter(|v| *v > 0.0 && v.is_finite()) { seen.walls.insert(m.clone(), v); }
            }
        }
        for t in str_vec(&res, "red") {
            seen.raw_red.insert(t.clone());
            seen.red.insert(t);
        }
        seen.unread.extend(str_vec(&res, "unread"));
        if terminal.is_some() {
            seen.ended.extend(req.modules.iter().cloned());
            seen.ran_unread.extend(req.modules.iter().filter(|m| seen.unread.contains(*m)).cloned());
        }
        seen.module_red.extend(str_vec(&res, "module_red"));
        seen.watchdog.extend(str_vec(&res, "watchdog"));
        if let Some(mods) = obj_map(&res, "modules") {
            for (m, row) in mods {
                if !seen.walls.contains_key(m) {
                    let w = row.get("serial").or_else(|| row.get("wall")).and_then(Value::as_f64);
                    if let Some(v) = w.filter(|v| *v > 0.0 && v.is_finite()) {
                        seen.walls.insert(m.clone(), v);
                    }
                }
                if row.get("watchdog").and_then(Value::as_bool) == Some(true) {
                    seen.watchdog.insert(m.clone());
                }
                // gen3 c5b8731c65a3 judge_once: a module this job ran as pieces, and a module whose own retry in this job
                // failed the same named tests again (a watchdog-skipped confirm is the alone job's, not the job's retry).
                if row.get("pieces").and_then(Value::as_array).is_some_and(|p| !p.is_empty()) {
                    seen.split.insert(m.clone());
                }
                let raised: Vec<String> = row.get("signatures").and_then(Value::as_array).map_or_else(Vec::new, |a| {
                    a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).collect()
                });
                if !raised.is_empty() {
                    seen.signatures.insert(m.clone(), raised);
                }
                if row.get("confirm_skipped").and_then(Value::as_str) == Some("watchdog") {
                    // The independent wave owns this confirmation; a skipped
                    // local retry neither clears the raw failure nor proves it.
                    if !ask.alone && seen.watchdog.contains(m) && !seen.unread.contains(m) && req.modules.contains(m) {
                        for id in row.get("red").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
                            seen.flaky.remove(id);
                            seen.red.insert(id.to_owned());
                        }
                    }
                    continue;
                }
                let first: BTreeSet<String> = row.get("red").and_then(Value::as_array).map_or_else(BTreeSet::new, |a| {
                    a.iter().filter_map(Value::as_str).map(str::to_owned).collect()
                });
                let again: BTreeSet<String> = if row.get("confirm_rc").and_then(Value::as_i64).is_some_and(|c| c != 0) {
                    row.get("confirm_red").and_then(Value::as_array).map_or_else(BTreeSet::new, |a| {
                        a.iter().filter_map(Value::as_str).map(str::to_owned).collect()
                    })
                } else {
                    BTreeSet::new()
                };
                if !first.is_empty() && !first.is_disjoint(&again) {
                    seen.reproduced.insert(m.clone());
                }
            }
        }
        if let Some(diag) = obj_map(&res, "diagnostics") {
            for (m, v) in diag {
                if let Some(s) = v.as_str().filter(|s| !s.is_empty()) { seen.diagnostics.insert(m.clone(), s.to_owned()); }
            }
        }
        if let Some(ex) = obj_map(&res, "exists") {
            for (test_id, v) in ex {
                match v.as_bool() {
                    Some(b) => { seen.exists.insert(test_id.clone(), b); }
                    None if v.is_null() => {
                        if let Some(m) = module_of(test_id, &req.modules) { seen.unloaded.insert(m.to_owned()); }
                    }
                    None => {}
                }
            }
        }
    }
}

pub(crate) fn module_of<'a>(test_id: &str, modules: &'a [String]) -> Option<&'a str> {
    modules
        .iter()
        .map(String::as_str)
        .filter(|m| test_id == *m || test_id.starts_with(&format!("{m}.")))
        .max_by_key(|m| m.len())
}

/// gen3 800161b019 `timed_out_under_load`: modules whose raw run died at its watchdog after at least `factor`
/// times its recorded wall and passed whole alone on another host are held unread (never red, never flaky).
fn timed_out_under_load(
    seen: &JudgeSeen,
    confirm_nodes: &BTreeMap<String, String>,
    walls: &Walls,
    modules: &BTreeSet<String>,
    all_mods: &[String],
    factor: f64,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if factor <= 0.0 || !factor.is_finite() || walls.is_empty() {
        return out;
    }
    for module in modules {
        if !seen.watchdog.contains(module) {
            continue;
        }
        let mine: Vec<&String> = seen
            .raw_red
            .iter()
            .filter(|t| module_of(t, all_mods) == Some(module.as_str()))
            .collect();
        if mine.len() != 1 || mine[0] != module {
            continue;
        }
        let (Some(&base), Some(&wall)) = (walls.get(module), seen.walls.get(module)) else {
            continue;
        };
        if !base.is_finite() || base <= 0.0 || !wall.is_finite() || wall < factor * base {
            continue;
        }
        let raw_node = seen.module_nodes.get(module).map(String::as_str).unwrap_or("unknown");
        let other_node = confirm_nodes.get(module).map(String::as_str).unwrap_or("unknown");
        out.insert(
            module.clone(),
            format!(
                "timed out at its watchdog on {raw_node} at {:.0}x its recorded wall ({} s against {} s), and passed whole alone on {other_node}: a timeout under load, not a code red; held until an alone run reproduces it",
                wall / base,
                fmt_g(wall),
                fmt_g(base),
            ),
        );
    }
    out
}

pub(crate) fn judge_with(
    top: &Path,
    sha: &str,
    groups: &[(Vec<String>, Vec<String>)],
    conf: &Conf,
    tag: &str,
    runner: &dyn JobRunner,
    opts: JudgeOpts<'_>,
) -> Result<JudgeSeen, String> {
    if landgate::is_suite(groups) {
        return Ok(landgate::judge(top, sha, conf, runner));
    }
    let empty_walls = Walls::new();
    let empty_cores = Map::new();
    let walls = opts.walls.unwrap_or(&empty_walls);
    let cores = opts.cores.unwrap_or(&empty_cores);
    let bound = git_bound(conf);
    let tree = GitTree::new(top, sha, bound);
    let top_s = top.to_string_lossy().into_owned();
    let ambient = BTreeSet::new();
    let pass_ask = PassAsk {
        top: &top_s,
        sha,
        tag,
        exists: opts.exists,
        hosts: opts.hosts,
        tests: opts.tests,
        pair: opts.pair,
        strict: (opts.alone && opts.hosts.is_some()).then_some(true),
        walls: (!walls.is_empty()).then_some(walls),
        census: (!cores.is_empty()).then_some(cores),
        slots: opts.fabric,
        alone: opts.alone,
        confirm_watchdog: conf.watchdog_confirms > 1,
        caller_exclusions: Some(&[]),
        ..PassAsk::default()
    };
    let deadline = if opts.again { opts.reread_end } else { None };
    let plan_with_custody = |g: &[(Vec<String>, Vec<String>)], ask: &PassAsk<'_>| -> Result<Vec<PartRequest>, String> {
        if let Some(c) = opts.custody.as_ref() {
            let mut guard = c.plans.borrow_mut();
            let res = part_requests_with_custody(g, ask, conf, &tree, Some(&mut guard));
            (c.on_change)(&guard);
            res
        } else {
            part_requests(g, ask, conf, &tree)
        }
    };
    let reqs = if opts.first_reading.is_some() { Vec::new() } else { plan_with_custody(groups, &pass_ask)? };
    let mut seen = opts.first_reading.unwrap_or_default();
    if opts.hosts.is_some() {
        let covered: BTreeSet<&str> = reqs.iter().flat_map(|r| r.modules.iter().map(String::as_str)).collect();
        for (_, ms) in groups {
            for m in ms {
                if !covered.contains(m.as_str()) {
                    seen.unread.insert(m.clone());
                    seen.host_issues.insert(m.clone(), "no host recorded for module".into());
                }
            }
        }
    }
    execute_requests(&reqs, conf, runner, walls, opts.now, &pass_ask, &ambient, &mut seen, top, deadline);

    // Confirm the in-job reproductions, not local flakes. Only after that wave
    // do we know the full batch eligible for the pass's single reread.
    let all_mods = all_modules(groups);
    let mut alternate = None;
    let settle = conf.host_disagreement == "flake" && opts.hosts.is_none();
    if !opts.alone && (!seen.red.is_empty() || (settle && !seen.watchdog_pieces.is_empty())) {
        let mut red_mods: BTreeSet<String> = seen.red.iter().filter_map(|t| module_of(t, &all_mods))
            .filter(|m| !seen.unread.contains(*m)).map(str::to_owned).collect();
        if settle {
            for m in seen.watchdog_pieces.keys() {
                if all_mods.contains(m) {
                    red_mods.insert(m.clone());
                }
            }
        }
        if !red_mods.is_empty() {
            let pieces: BTreeMap<String, String> = if settle {
                seen.watchdog_pieces
                    .iter()
                    .filter(|(m, _)| red_mods.contains(*m))
                    .map(|(m, p)| (m.clone(), p.clone()))
                    .collect()
            } else {
                BTreeMap::new()
            };
            let selection: BTreeMap<String, Vec<String>> = pieces
                .iter()
                .map(|(m, p)| (m.clone(), vec![p.clone()]))
                .collect();
            let confirm_groups = filter_groups(groups, &red_mods);
            let excl: BTreeMap<String, Vec<String>> = red_mods
                .iter()
                .filter_map(|m| seen.module_nodes.get(m).map(|h| (m.clone(), vec![h.clone()])))
                .collect();
            let confirm_ask = PassAsk {
                top: &top_s, sha, tag: if opts.again { "judge-reread-independent" } else { "confirm" },
                exists: opts.exists, alone: true, exclude: excl,
                tests: (!selection.is_empty()).then_some(&selection),
                confirm_watchdog: conf.watchdog_confirms > 2, caller_exclusions: Some(&[]), ..PassAsk::default()
            };
            let confirm_reqs = plan_with_custody(&confirm_groups, &confirm_ask)?;
            let mut conf_seen = JudgeSeen::default();
            execute_requests(&confirm_reqs, conf, runner, walls, opts.now, &confirm_ask, &ambient, &mut conf_seen, top, deadline);
            // gen3 dcfcb6566d43: a red no confirm read (never placed, cancelled, unread) whose error reached modules on
            // tasks.trunk_keeper.code_signature_hosts or more hosts is one code break, red wherever it ran.
            let broke = code_breaks(&seen, &conf_seen, &red_mods, conf.code_signature_hosts);
            if settle && tag == "judge" && !opts.again {
                let eligible: Vec<_> = conf_seen.accounted_red.keys().filter(|m| seen.module_red.contains(*m)).cloned().collect();
                if !eligible.is_empty() { alternate = seen.reread_first(&conf_seen, &eligible); }
            }
            seen.jobs.extend(conf_seen.jobs);
            seen.nodes.extend(conf_seen.nodes);
            seen.confirm_nodes = conf_seen.module_nodes;
            seen.unread.extend(conf_seen.unread.iter().cloned());
            seen.ran_unread.extend(conf_seen.ran_unread);
            seen.refused_mods.extend(conf_seen.refused_mods);
            seen.blocked.extend(conf_seen.blocked);
            seen.host_issues.extend(conf_seen.host_issues);
            let piece_flakes: BTreeSet<String> = pieces
                .keys()
                .filter(|m| conf_seen.selected_passes.contains(*m) && !conf_seen.unread.contains(*m))
                .cloned()
                .collect();
            let passed_mods: BTreeSet<String> = red_mods.iter().filter(|m| {
                !pieces.contains_key(*m)
                    && !conf_seen.unread.contains(*m)
                    && !conf_seen.raw_red.iter().any(|t| module_of(t, &all_mods) == Some(m.as_str()))
            }).cloned().collect();
            let timed = timed_out_under_load(&seen, &seen.confirm_nodes, walls, &passed_mods, &all_mods, conf.watchdog_slow_x);
            for (m, why) in &timed {
                seen.unread.insert(m.clone());
                seen.ran_unread.insert(m.clone());
                seen.host_issues.insert(m.clone(), why.clone());
            }
            // gen3 c5b8731c65a3: neither signature settles a red that is the test's and not a host's: one its retry in the
            // job reproduced in a module the raw run ran as pieces, or one the record holds red on another host. Each stays
            // RED and says which; no settlement is spent on it.
            let shape: BTreeSet<String> = seen.split.iter().filter(|m| seen.reproduced.contains(*m)).cloned().collect();
            let mut elsewhere: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (mod_, host) in &opts.flake_history {
                match seen.module_nodes.get(mod_) {
                    Some(raw) if raw != host => {
                        let row = elsewhere.entry(mod_.clone()).or_default();
                        if !row.contains(host) {
                            row.push(host.clone());
                        }
                    }
                    _ => {}
                }
            }
            for row in elsewhere.values_mut() {
                row.sort();
            }
            let covered_mod = |m: &str| {
                if conf_seen.flattened.contains(m) {
                    return true;
                }
                if !seen.verified.contains(m) {
                    return false;
                }
                let mine: Vec<&String> = seen.red.iter().filter(|t| module_of(t, &all_mods) == Some(m)).collect();
                !mine.is_empty()
                    && mine.iter().all(|t| {
                        conf_seen.passed.get(m).is_some_and(|passed| {
                            passed.iter().any(|id| id == *t || id.starts_with(&format!("{t}.")))
                                && !conf_seen.skipped.iter().any(|id| id == *t || id.starts_with(&format!("{t}.")) || t.starts_with(&format!("{id}.")))
                        })
                    })
            };
            let disagreements: BTreeSet<String> = if settle {
                passed_mods
                    .iter()
                    .filter(|m| !timed.contains_key(*m) && covered_mod(m))
                    .cloned()
                    .collect()
            } else {
                BTreeSet::new()
            };
            let historical: BTreeSet<String> = disagreements
                .iter()
                .filter(|m| {
                    !shape.contains(*m)
                        && !elsewhere.contains_key(*m)
                        && seen.module_nodes.get(*m).is_some_and(|raw| {
                            opts.flake_history.iter().any(|(hm, hh)| hm == *m && hh == raw)
                        })
                })
                .cloned()
                .collect();
            let base_ask: BTreeSet<String> = disagreements
                .iter()
                .filter(|m| !shape.contains(*m) && !elsewhere.contains_key(*m) && !historical.contains(*m))
                .cloned()
                .collect();
            let (base_failed, base_read, base_ran) = match opts.host_flake_base {
                Some(base_sha) if !base_ask.is_empty() => {
                    let (failed, read) = flake_base_failures(
                        top, base_sha, &base_ask, &mut seen, &all_mods, conf, tag, runner, opts.now, deadline,
                    );
                    (failed, read, true)
                }
                _ => (BTreeSet::new(), BTreeSet::new(), false),
            };
            let mut kept_by_break = BTreeSet::new();
            let mut confirmed = BTreeSet::new();
            let mut flaky_mods: BTreeMap<String, Vec<String>> = BTreeMap::new();
            // gen3 9c65b35dd82f: settle watchdogged split pieces from their piece-scoped independent rerun.
            for m in pieces.keys() {
                // The independent job spent this piece's retry. Neither a raw -9 nor
                // an inconclusive confirm may put it back in the whole-module wave.
                seen.ran_unread.remove(m);
                if piece_flakes.contains(m) {
                    seen.flaky.insert(m.clone());
                    flaky_mods.entry(m.clone()).or_default().push(m.clone());
                    seen.unread.remove(m);
                    seen.host_issues.remove(m);
                } else if !conf_seen.unread.contains(m)
                    && ((conf_seen.verified.contains(m)
                        && conf_seen.reproduced.contains(m)
                        && conf_seen.red.iter().any(|t| module_of(t, &all_mods) == Some(m.as_str())))
                        || (seen.red.contains(m) && conf_seen.red.contains(m)))
                {
                    confirmed.insert(m.clone());
                    // A raw -9 skipped read_rows' module_red insertion. An unnamed
                    // module failure cannot prove a named episode fixed.
                    seen.module_red.insert(m.clone());
                    seen.unread.remove(m);
                    seen.host_issues.remove(m);
                } else {
                    seen.unread.insert(m.clone());
                    seen.host_issues.entry(m.clone()).or_insert_with(|| format!("raw red {m} not independently confirmed"));
                }
            }
            for t in &seen.red {
                let Some(m) = module_of(t, &all_mods) else { continue };
                if !red_mods.contains(m) || timed.contains_key(m) || pieces.contains_key(m) { continue; }
                let unconfirmed = conf_seen.unread.contains(m) || !seen.confirm_nodes.contains_key(m);
                if let Some(why) = broke.get(m).filter(|_| unconfirmed) {
                    // A confirm that ran and passed it is evidence and leaves it to the arms below; none read it here.
                    seen.host_issues.insert(m.to_owned(), why.clone());
                    kept_by_break.insert(m.to_owned());
                    confirmed.insert(t.clone());
                    continue;
                }
                if conf_seen.unread.contains(m) { continue; }
                if conf_seen.red.contains(t) {
                    confirmed.insert(t.clone());
                    continue;
                }
                let others = elsewhere.get(m).cloned().unwrap_or_default();
                if passed_mods.contains(m) && (shape.contains(m) || !others.is_empty()) {
                    let raw = seen.module_nodes.get(m).cloned().unwrap_or_else(|| "unknown".into());
                    let other = seen.confirm_nodes.get(m).cloned().unwrap_or_else(|| "unknown".into());
                    let why = deterministic_words(&raw, &other, shape.contains(m), &others);
                    seen.host_issues.insert(m.to_owned(), why);
                    confirmed.insert(t.clone());
                    continue;
                }
                if base_ran && base_ask.contains(m) {
                    if base_failed.contains(m) {
                        seen.flaky.insert(t.clone());
                        flaky_mods.entry(m.to_owned()).or_default().push(t.clone());
                        seen.host_issues.remove(m);
                    } else {
                        let raw = seen.module_nodes.get(m).cloned().unwrap_or_else(|| "unknown".into());
                        let other = seen.confirm_nodes.get(m).cloned().unwrap_or_else(|| "unknown".into());
                        let mut why = deterministic_words(&raw, &other, false, &[]);
                        if !base_read.contains(m) {
                            let inside = if conf.flake_base_patience_s > 0 {
                                format!(" inside {FLAKE_BASE_PATIENCE} ({} s)", conf.flake_base_patience_s)
                            } else {
                                String::new()
                            };
                            why.push_str(&format!("; its base read on {raw} gave no answer{inside}"));
                        }
                        seen.host_issues.insert(m.to_owned(), why);
                        confirmed.insert(t.clone());
                    }
                    continue;
                }
                // A different failure is not a pass. Native whole-module outcomes
                // must actually cover the red, not merely report a clean exit.
                let covered = conf_seen.passed.get(m).is_some_and(|passed| {
                    passed.iter().any(|id| id == t || id.starts_with(&format!("{t}.")))
                        && !conf_seen.skipped.iter().any(|id| id == t || id.starts_with(&format!("{t}.")) || t.starts_with(&format!("{id}.")))
                });
                if settle && passed_mods.contains(m) && (conf_seen.flattened.contains(m) || (seen.verified.contains(m) && covered)) {
                    seen.flaky.insert(t.clone());
                    flaky_mods.entry(m.to_owned()).or_default().push(t.clone());
                } else {
                    seen.unread.insert(m.to_owned());
                    if conf_seen.ended.contains(m) { seen.ran_unread.insert(m.to_owned()); }
                    seen.host_issues.entry(m.to_owned()).or_insert_with(|| format!("raw red {t} not independently confirmed"));
                }
            }
            seen.red = confirmed;
            seen.module_red.retain(|m| seen.red.contains(m));
            for m in &kept_by_break {
                seen.unread.remove(m);
                seen.ran_unread.remove(m);
            }
            if !flaky_mods.is_empty() {
                // gen3 judge_once's `part_flaky` -> `keeper_flakes.part_contention`: the part's own record names the
                // modules that ran beside each red one; gen5's job body reports no `ran` span yet, so the rows are
                // empty and the key names the red module(s) alone - the shape gen3 files by when the record cannot.
                for tests in flaky_mods.values_mut() {
                    tests.sort();
                }
                let node = seen.nodes.iter().next().cloned().unwrap_or_default();
                seen.contention = super::flakes::part_contention(&flaky_mods, &Map::new(), &node);
            }
        }
    }
    // Gen3 reread_unread: one bounded wave for the union of raw, independent
    // and timeout holds. A refused placement or a possibly live job is not retried.
    if opts.again || opts.alone || opts.hosts.is_some() || seen.ran_unread.is_empty() { return Ok(seen); }
    if let Some(mine) = reread_groups(groups, &seen.unread.iter().cloned().collect::<Vec<_>>(),
        &seen.ran_unread.iter().cloned().collect::<Vec<_>>(), &seen.refused_mods.iter().cloned().collect::<Vec<_>>()) {
        let held: BTreeSet<_> = all_modules(&mine).into_iter().collect();
        let phase = Duration::from_secs((conf.part_wall_s + conf.queue_allowance_s).max(0) as u64);
        if opts.reread_end.is_some_and(|end| end.saturating_duration_since(Instant::now()) < phase) {
            seen.reread = Some(json!({"modules": held, "read": [], "why": "the pass's bound leaves no room for another run"}));
            return Ok(seen);
        }
        let first_reading = alternate.filter(|seed| seed.module_nodes.keys().eq(held.iter()));
        let reused = first_reading.is_some();
        let again = judge_with(top, sha, &mine, conf, super::plan::REREAD_TAG, runner,
            JudgeOpts { again: true, first_reading, ..opts })?;
        let read: BTreeSet<String> = held.iter().filter(|m| !again.unread.contains(*m)).cloned().collect();
        let mut receipt = json!({"modules": held, "read": read});
        if reused { receipt["reused_first"] = json!(held); }
        seen.reread = Some(receipt);
        let in_read = |t: &String| module_of(t, &all_mods).is_some_and(|m| read.contains(m));
        let cleared: Vec<String> = seen.raw_red.iter().filter(|t| in_read(t) && !again.red.contains(*t)).cloned().collect();
        seen.flaky.extend(cleared);
        seen.red.extend(again.red.iter().filter(|t| in_read(t)).cloned());
        seen.raw_red.extend(again.raw_red.iter().filter(|t| in_read(t)).cloned());
        seen.flaky.extend(again.flaky.iter().filter(|t| in_read(t)).cloned());
        seen.module_red.extend(again.module_red.iter().filter(|m| read.contains(*m)).cloned());
        for m in &read {
            seen.unread.remove(m);
            seen.ran_unread.remove(m);
            seen.unloaded.remove(m);
            for (from, into) in [(&again.module_nodes, &mut seen.module_nodes), (&again.confirm_nodes, &mut seen.confirm_nodes),
                (&again.host_issues, &mut seen.host_issues), (&again.diagnostics, &mut seen.diagnostics)] {
                into.remove(m);
                if let Some(v) = from.get(m) { into.insert(m.clone(), v.clone()); }
            }
        }
        seen.exists.extend(again.exists);
        seen.unloaded.extend(again.unloaded);
        seen.blocked.extend(again.blocked);
        seen.contention.extend(again.contention);
        seen.jobs.extend(again.jobs);
        seen.nodes.extend(again.nodes);
    }
    Ok(seen)
}

/// gen3 3546546aa62f `flake_base_failures`: run the base SHA's red modules alone on their raw host,
/// bounded by `tasks.trunk_keeper.flake_base_patience_s` (`BaseBoundedRunner`); returns `(failed, read)`.
#[allow(clippy::too_many_arguments)]
fn flake_base_failures(
    top: &Path,
    base_sha: &str,
    wanted: &BTreeSet<String>,
    seen: &mut JudgeSeen,
    all_mods: &[String],
    conf: &Conf,
    tag: &str,
    runner: &dyn JobRunner,
    now: f64,
    deadline: Option<Instant>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let Ok(groups) = modules_at(top, base_sha, conf) else {
        return (BTreeSet::new(), BTreeSet::new());
    };
    let sub_groups = filter_groups(&groups, wanted);
    if sub_groups.is_empty() {
        return (BTreeSet::new(), BTreeSet::new());
    }
    let mut named: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut hosts: BTreeMap<String, String> = BTreeMap::new();
    for m in wanted {
        let ids: Vec<String> = seen
            .red
            .iter()
            .filter(|t| module_of(t, all_mods) == Some(m.as_str()))
            .cloned()
            .collect();
        if !ids.is_empty() {
            named.insert(m.clone(), ids);
        }
        if let Some(h) = seen.module_nodes.get(m) {
            hosts.insert(m.clone(), h.clone());
        }
    }
    let top_s = top.to_string_lossy().into_owned();
    let base_tag = format!("{tag}-flake-base");
    let bound = git_bound(conf);
    let tree = GitTree::new(top, base_sha, bound);
    let base_ask = PassAsk {
        top: &top_s,
        sha: base_sha,
        tag: &base_tag,
        hosts: Some(&hosts),
        alone: true,
        tests: Some(&named),
        strict: Some(true),
        caller_exclusions: Some(&[]),
        ..PassAsk::default()
    };
    let Ok(reqs) = part_requests(&sub_groups, &base_ask, conf, &tree) else {
        return (BTreeSet::new(), BTreeSet::new());
    };
    let base_conf = Conf { overdue_retries: 0, ..conf.clone() };
    let mut answer = JudgeSeen::default();
    let ambient = BTreeSet::new();
    let empty_walls = Walls::new();
    if conf.flake_base_patience_s > 0 {
        let end = Instant::now() + fleetd_infra::time::safe_duration_secs(conf.flake_base_patience_s as f64);
        let capped = Some(deadline.map_or(end, |d| d.min(end)));
        let bounded = BaseBoundedRunner { inner: runner, deadline: end, patience_s: conf.flake_base_patience_s };
        execute_requests(&reqs, &base_conf, &bounded, &empty_walls, now, &base_ask, &ambient, &mut answer, top, capped);
    } else {
        execute_requests(&reqs, &base_conf, runner, &empty_walls, now, &base_ask, &ambient, &mut answer, top, deadline);
    }
    for j in answer.jobs {
        if !seen.jobs.contains(&j) {
            seen.jobs.push(j);
        }
    }
    // A verified job can still report a killed module or a timed-out retry.
    let read: BTreeSet<String> = answer
        .verified
        .difference(&answer.unread)
        .filter(|m| answer.module_nodes.get(*m) == seen.module_nodes.get(*m))
        .cloned()
        .collect();
    let failed: BTreeSet<String> = read
        .intersection(&answer.reproduced)
        .filter(|m| {
            named
                .get(*m)
                .is_some_and(|ids| !ids.is_empty() && ids.iter().all(|t| answer.red.contains(t)))
        })
        .cloned()
        .collect();
    (failed, read)
}

/// gen3 dcfcb6566d43 `code_breaks`: {module: why} for each of `candidates` whose raw red raised a signature that red modules
/// on `hosts_min` or more distinct hosts raised, over the raw run and its confirm (each module's signatures and node);
/// empty while `hosts_min` is under 2. 12-04 22:35 PT pass 45e0cc5d: one AttributeError failed 2,496 modules on four
/// hosts, yet 82 whose confirms a killed pass had cancelled were held "not independently confirmed" and main read UNKNOWN.
fn code_breaks(seen: &JudgeSeen, again: &JudgeSeen, candidates: &BTreeSet<String>, hosts_min: i64) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if hosts_min < 2 {
        return out;
    }
    let mut reached: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for run in [seen, again] {
        for (module, said) in &run.signatures {
            let Some(node) = run.module_nodes.get(module) else { continue };
            for signature in said {
                reached.entry(signature.as_str()).or_default().insert(node.as_str());
            }
        }
    }
    for module in candidates {
        let wide = seen.signatures.get(module).into_iter().flatten().find(|s| {
            reached.get(s.as_str()).is_some_and(|hosts| hosts.len() as i64 >= hosts_min)
        });
        if let Some(signature) = wide {
            let hosts: Vec<&str> = reached[signature.as_str()].iter().copied().collect();
            out.insert(
                module.clone(),
                format!(
                    "red by one code break, the same error on {} hosts ({}), so no host of its own is needed to agree: {signature}",
                    hosts.len(),
                    hosts.join(", ")
                ),
            );
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn publish(
    state_dir: &Path,
    top: &Path,
    seen: &JudgeSeen,
    tip: &str,
    tree: &str,
    now: f64,
    published_at: f64,
    log_rel: &str,
    suite_count: usize,
    conf: &Conf,
    ends_pass: bool,
    incremental: Option<Value>,
) -> Result<(bool, Map<String, Value>), String> {
    let bound = git_bound(conf);
    let mut is_current = true;
    let final_state = with_record_lock(state_dir, || {
        let mut state = load(state_dir)?;
        let prev_judged = obj_map(&state, "judged").cloned().unwrap_or_default();
        let (order, stale) = publication_order(&prev_judged, tip, tree, top, bound);
        let suite = conf.modules == ["suite"];
        let whole = seen.unread.is_empty() && suite;
        let red_vec: Vec<String> = seen.red.iter().cloned().collect();
        let unread_vec: Vec<String> = seen.unread.iter().cloned().collect();
        let nodes_vec: Vec<String> = seen.nodes.iter().cloned().collect();
        let coverage = if ends_pass { suite_count } else { seen.module_nodes.len().max(1) };

        if stale {
            is_current = false;
            if let Some(j) = obj_map_mut(&mut state, "judged") {
                j.insert("keeper_published_at".into(), json!(published_at));
            }
            if ends_pass { state.remove("running"); }
            save_state(state_dir, &mut state)?;
            let sup = obj_map(&state, "judged").and_then(|j| obj_str(j, "sha"));
            let row = json!({
                "v": 1, "id": format!("{tip}@{published_at}"), "sha": tip, "tree": tree,
                "verdict": if !red_vec.is_empty() { "RED" } else if whole { "GREEN" } else { "UNKNOWN" },
                "provenance": if incremental.is_some() { "incremental" } else if whole { "whole" } else { "focused" },
                "coverage": if whole && incremental.is_none() { "whole" } else { "partial" },
                "modules": coverage, "suite_modules": suite_count,
                "red": red_vec.len(), "unread": unread_vec.len(), "new": 0,
                "jobs": seen.jobs, "log": log_rel, "at": now, "published_at": published_at,
                "by": BY, "current": false, "superseded_by": sup,
            });
            append_verdict(state_dir, &row)?;
            return Ok(state);
        }

        let prev_sha = obj_str(&prev_judged, "sha").filter(|s| !s.is_empty());
        let moved = prev_sha.is_some_and(|s| s != tip);
        // gen3 8d82c93317 (task/13763): the baseline is "the reds main already had", and a rewrite of main makes that
        // false while nothing reset it -- publish took it only from the previous verdict, so a red that survived the
        // rewrite stayed carried forever, never new, never routed, never paged. `merge-base --is-ancestor` answers 1
        // for a genuine rewrite (comparable, and not an ancestor), 0 for a forward move, and anything else (128 for a
        // tip the checkout does not hold, -1 for a timeout) when the ancestry cannot be read: both reset nothing,
        // which is gen3's `except Unread: rewritten = False`.
        let rewritten = moved && {
            let prev = prev_sha.unwrap_or(tip);
            git::run(top, &["merge-base", "--is-ancestor", prev, tip], bound, &[]).code == 1
        };
        if rewritten {
            state.insert("baseline".into(), json!({
                "sha": tip,
                "red": red_vec.clone(),
                "at": now,
                "unread": unread_vec.clone(),
                "module_red": seen.module_red.iter().cloned().collect::<Vec<_>>(),
                "whole": whole,
                "suite": suite,
                "why": format!("main was rewritten: the judged tip {} is no ancestor of {}",
                               short(prev_sha.unwrap_or(tip)), short(tip)),
            }));
        }
        let pending_attr = obj_map(&prev_judged, "attribution")
            .and_then(|a| obj_str(a, "state"))
            .is_some_and(|s| matches!(s, "OWED" | "UNKNOWN" | "UNDELIVERED"))
            && state.get("baseline").is_some_and(|b| !b.is_null());
        if moved && !rewritten && !pending_attr {
            state.insert("baseline".into(), json!({
                "sha": prev_judged.get("sha"),
                "red": prev_judged.get("red").cloned().unwrap_or_else(|| json!([])),
                "at": prev_judged.get("at"),
                "unread": prev_judged.get("unread").cloned().unwrap_or_else(|| json!([])),
                "module_red": prev_judged.get("module_red").cloned().unwrap_or_else(|| json!([])),
                "whole": obj_bool(&prev_judged, "whole"),
                "suite": obj_bool(&prev_judged, "suite"),
            }));
        }
        let base_map = obj_map(&state, "baseline");
        let base_sha = base_map.and_then(|b| obj_str(b, "sha")).is_some();
        let base_reds = base_map.map(|b| str_set(b, "red")).unwrap_or_default();
        // A rewrite re-derives from this verdict, so nothing of the old line is carried and every red it saw is new.
        let carried: Vec<String> = if rewritten { Vec::new() } else { red_vec.iter().filter(|t| base_reds.contains(*t)).cloned().collect() };
        let new_reds: Vec<String> = if rewritten { red_vec.clone() }
            else if base_sha { red_vec.iter().filter(|t| !base_reds.contains(*t)).cloned().collect() } else { Vec::new() };

        let prev_first = obj_map(&prev_judged, "first_red_at");
        let prev_red_set = str_set(&prev_judged, "red");
        let prev_pub = pub_timestamp(&prev_judged, published_at);
        let first_red_at: Map<String, Value> = red_vec.iter().map(|t| {
            let at = prev_first.and_then(|m| m.get(t)).and_then(Value::as_f64)
                .unwrap_or_else(|| if prev_red_set.contains(t) { prev_pub } else { published_at });
            (t.clone(), json!(at))
        }).collect();

        let mut judged = json_map(json!({
            "sha": tip, "tree": tree, "at": now, "published_at": published_at, "keeper_published_at": published_at,
            "by": BY, "whole": whole, "suite": suite, "green": whole && red_vec.is_empty(), "log": log_rel,
            "node": seen.module_nodes.values().next().or(nodes_vec.first()), "nodes": nodes_vec, "modules": coverage,
            "red": red_vec, "raw_red": seen.raw_red.iter().cloned().collect::<Vec<_>>(),
            "flaky": seen.flaky.iter().cloned().collect::<Vec<_>>(), "contention": seen.contention,
            "unread": unread_vec,
            "new": new_reds, "carried": carried, "first_red_at": Value::Object(first_red_at),
            "module_nodes": seen.module_nodes, "confirm_nodes": seen.confirm_nodes,
            "module_red": seen.module_red.iter().cloned().collect::<Vec<_>>(),
            "blocked": seen.blocked, "diagnostics": seen.diagnostics,
            "confirmed": if seen.red.iter().any(|t| seen.first_sight.contains(t)) { "first sight" } else { "alone" },
            "first_sight": seen.first_sight.iter().filter(|t| seen.red.contains(*t)).cloned().collect::<Vec<_>>(),
            "runs": seen.runs, "main_order": order,
            "attribution": {"state": if new_reds.is_empty() { "NONE" } else { "OWED" }, "at": now},
        }));
        if let Some(reread) = &seen.reread { judged.insert("reread".into(), reread.clone()); }
        if !seen.host_issues.is_empty() { judged.insert("host_issues".into(), json!(seen.host_issues)); }
        if !seen.exists.is_empty() { judged.insert("exists".into(), json!(seen.exists)); }
        if !seen.unloaded.is_empty() { judged.insert("unloaded".into(), json!(seen.unloaded.iter().cloned().collect::<Vec<_>>())); }
        if let Some(iso) = seen.isolated_home { judged.insert("isolated_home".into(), json!(iso)); }
        if let Some(inc) = incremental { judged.insert("incremental".into(), inc); }

        let current_view = mainstate_view(&judged, None);
        if !matches!(current_view.colour, "GREEN" | "PROVISIONAL") {
            if let Some(run) = prev_judged.get("red_run").filter(|r| r.is_object()) {
                judged.insert("red_run".into(), run.clone());
            } else if current_view.colour == "RED" {
                judged.insert("red_run".into(), json!({"at": published_at, "tip": tip}));
            }
        }
        remember_green(&mut state, &judged);
        remember_release(&mut state, &judged);
        super::flakes::remember(&mut state, &Value::Object(judged.clone()), conf);
        let row = json!({
            "v": 1, "id": verdict_id(&judged), "sha": tip, "tree": tree,
            "verdict": current_view.colour, "why": current_view.why, "provenance": current_view.provenance,
            "coverage": if current_view.provenance == "whole" && suite { "whole" } else { "partial" },
            "modules": coverage, "suite_modules": suite_count,
            "red": red_vec.len(), "unread": unread_vec.len(), "new": new_reds.len(),
            "jobs": seen.jobs, "log": log_rel, "at": now, "published_at": published_at,
            "by": BY, "current": true,
        });
        state.insert("judged".into(), Value::Object(judged));
        if ends_pass { state.remove("running"); }
        save_state(state_dir, &mut state)?;
        append_verdict(state_dir, &row)?;
        Ok(state)
    })?;
    Ok((is_current, final_state))
}

pub(crate) fn fetch_and_tip(top: &Path, conf: &Conf) -> Result<(String, String), String> {
    let bound = git_bound(conf);
    let reference = revert::trunk_ref(top, bound)?;
    let (remote, branch) = revert::split_ref(&reference);
    if let Some(r) = remote {
        revert::fetch(top, r, branch, &reference, bound).map_err(|e| format!("fetching {reference}: {e}"))?;
    }
    let tip = rev_parse_commit(top, &reference, bound).map_err(|e| format!("reading {reference}: {e}"))?;
    Ok((reference, tip))
}

// --------------------------------------------------------------------------- Pass 1: --apply (ci_trunk)

#[allow(clippy::too_many_arguments)]
pub(crate) fn verdict_pass(
    top: &Path,
    project: &str,
    state_dir: &Path,
    conf: &Conf,
    now: f64,
    force: bool,
    unit_timeout_s: i64,
    attr_period_s: f64,
    runner: &dyn JobRunner,
) -> Result<(Vec<String>, Map<String, Value>), String> {
    let Some(_guard) = try_pass_lock(state_dir, LOCK)? else { return busy_lock_answer(state_dir, LOCK); };
    let (mut lines, mut state) = verdict_inner(top, state_dir, conf, now, force, unit_timeout_s, runner)?;
    // gen3 land/keeper.py main (--apply): chase once when main moved during the pass (follow=false so LOCK never loops).
    match chase(top, state_dir, conf, now, false, false, runner) {
        Ok((chased, _)) if !chased.is_empty() => {
            lines.extend(chased);
            state = load(state_dir)?;
        }
        Ok(_) => {}
        Err(why) => lines.push(format!("keeper: incremental rejudge UNKNOWN: {why}")),
    }
    let (routed, next_state) = route_red(top, project, state_dir, conf, &state, now, attr_period_s, runner)?;
    lines.extend(routed);
    let (blocked, final_state) = route_blocked(project, state_dir, conf, &next_state, now, runner)?;
    lines.extend(blocked);
    Ok((lines, final_state))
}

#[allow(clippy::too_many_arguments)]
fn verdict_inner(
    top: &Path,
    state_dir: &Path,
    conf: &Conf,
    now: f64,
    force: bool,
    unit_timeout_s: i64,
    runner: &dyn JobRunner,
) -> Result<(Vec<String>, Map<String, Value>), String> {
    let (reference, tip) = fetch_and_tip(top, conf)?;
    let mut state = load(state_dir)?;
    let judged = obj_map(&state, "judged").cloned().unwrap_or_default();
    let pending = obj_map(&state, "running").is_some();

    if !pending
        && !force
        && obj_str(&judged, "sha") == Some(tip.as_str())
        && judged.get("incremental").is_none_or(Value::is_null)
        && mainstate_view(&judged, None).colour != "UNKNOWN"
    {
        let updated = write_checked_at(state_dir, &tip, now)?;
        return Ok((vec![format!("keeper: main has not moved since the keeper judged {}", short(&tip))], updated));
    }
    let last_run = timestamp(state.get("last_run_at")).unwrap_or(0.0);
    if !pending && !force && conf.min_gap_s > 0 && now - last_run < conf.min_gap_s as f64 {
        return Ok((
            vec![format!("keeper: main {} waits: the last run began under tasks.trunk_keeper.min_gap_s ({}s) ago", short(&tip), conf.min_gap_s)],
            state,
        ));
    }
    if let Some(refusal) = bound_refusal(conf, unit_timeout_s) { return Err(refusal); }
    let bound = git_bound(conf);
    let tree_r = git::run(top, &["rev-parse", &format!("{tip}^{{tree}}")], bound, &[]);
    let tree_oid = git::py_strip(&tree_r.out).to_owned();
    if !tree_r.ok() || !is_oid(&tree_oid) {
        return Err(format!("reading tree of {}: {}", short(&tip), tree_r.said(200)));
    }
    let groups = modules_at(top, &tip, conf)?;
    let suite_count: usize = groups.iter().map(|(_, ms)| ms.len()).sum();
    if suite_count == 0 {
        return Err(format!("the selected suite at {} contains no test modules", short(&tip)));
    }
    let (walls, cores, speeds) = (read_walls(state_dir)?, read_cores(state_dir)?, keeper_speeds(state_dir, conf, now)?);
    let load_map = runner.capacity(Duration::from_secs(30)).unwrap_or_default();
    let fabric = part_slots(conf, &load_map, &speeds);

    let prior_plans: BTreeMap<String, Vec<String>> = obj_map(&state, "running")
        .filter(|r| obj_str(r, "sha") == Some(tip.as_str()))
        .and_then(|r| obj_map(r, "plans"))
        .map(|p| {
            p.iter()
                .filter_map(|(k, v)| {
                    v.as_array().map(|arr| {
                        (
                            k.clone(),
                            arr.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect(),
                        )
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let log_rel = format!("{LOGS}/{}-{}.log", short(&tip), now as i64);
    let mut running = json!({ "sha": tip, "tree": tree_oid, "at": now, "by": BY, "log": log_rel });
    if !prior_plans.is_empty() {
        if let Some(obj) = running.as_object_mut() {
            obj.insert("plans".into(), json!(prior_plans));
        }
    }
    let reread_end = (conf.part_wall_s > 0).then(|| {
        let rec = if conf.reconcile_ambiguous { conf.reconcile_timeout_s } else { 0 };
        let b = pass_bound(conf.part_wall_s, conf.queue_allowance_s, rec, conf.overdue_retries, conf.cancelled_retries);
        if let Some(obj) = running.as_object_mut() { obj.insert("bound_s".into(), json!(b)); }
        Instant::now() + Duration::from_secs((b - CANCEL_GRACE_S - rec).max(0) as u64)
    });
    state.insert("running".into(), running);
    state.insert("last_run_at".into(), json!(now));
    let state = std::cell::RefCell::new(write_judging(state_dir, &state)?);
    let custody_plans = std::cell::RefCell::new(prior_plans);
    let persist_plans = |plans: &BTreeMap<String, Vec<String>>| {
        let mut st = state.borrow_mut();
        if let Some(r) = obj_map_mut(&mut st, "running") {
            if plans.is_empty() {
                r.remove("plans");
            } else {
                r.insert("plans".into(), json!(plans));
            }
        }
        let _ = write_judging(state_dir, &st);
    };

    let rec = Recording::new(runner);
    let host_flake_base = if conf.host_disagreement == "flake" {
        let prior_owned = if obj_str(&judged, "sha") != Some(tip.as_str()) {
            obj_str(&judged, "sha").map(str::to_owned)
        } else {
            obj_map(&state.borrow(), "baseline").and_then(|b| obj_str(b, "sha")).map(str::to_owned)
        };
        prior_owned.filter(|p| {
            !p.is_empty() && git::run(top, &["merge-base", "--is-ancestor", p, &tip], bound, &[]).code == 0
        })
    } else {
        None
    };
    let seen = {
        let fh = flake_history(&state.borrow(), conf.flake_window_s, now);
        match judge_with(
            top, &tip, &groups, conf, "judge", &rec,
            JudgeOpts {
                walls: Some(&walls), cores: Some(&cores), fabric: fabric.as_ref(), alone: false, now, reread_end,
                flake_history: fh,
                host_flake_base: host_flake_base.as_deref(),
                custody: Some(CustodyPlans { plans: &custody_plans, on_change: &persist_plans }),
                ..JudgeOpts::default()
            },
        ) {
            Ok(s) => s,
            Err(why) => {
                let (_, unwritten) = rec.keep(state_dir, &log_rel);
                let why = unwritten.map_or(why.clone(), |e| format!("{why}; {e}"));
                let mut st = state.borrow_mut();
                if let Some(r) = obj_map_mut(&mut st, "running") { r.insert("why".into(), json!(why)); }
                let _ = write_judging(state_dir, &st);
                return Err(why);
            }
        }
    };
    let (log_rel, unwritten) = rec.keep(state_dir, &log_rel);
    let first_n = seen.red.iter().filter(|t| seen.first_sight.contains(*t)).count();
    let (current, published) = publish(state_dir, top, &seen, &tip, &tree_oid, now, now, &log_rel, suite_count, conf, true, None)?;
    let all_mods: BTreeSet<String> = all_modules(&groups).into_iter().collect();
    let _ = write_walls(state_dir, &walls, &seen.walls, &all_mods);

    let mut lines = if current {
        let new_n = obj_map(&published, "judged").and_then(|j| j.get("new")).and_then(Value::as_array).map_or(0, Vec::len);
        vec![format!(
            "keeper: main {} judged: {suite_count} module(s), {} red confirmed alone{}, {new_n} new, {} flaky, {} unread; log {log_rel}; repo {}",
            short(&tip), seen.red.len() - first_n,
            if first_n > 0 { format!(", {first_n} red on first sight") } else { String::new() },
            seen.flaky.len(), seen.unread.len(), lander::project_identity(top)
        )]
    } else {
        vec![format!("keeper: superseded: the whole suite on main {} cannot replace the descendant publication", short(&tip))]
    };
    lines.extend(unwritten);
    if current && seen.unread.is_empty() && obj_map(&published, "judged").is_some_and(|j| {
        obj_bool(j, "whole") && j.get("new").and_then(Value::as_array).is_some_and(Vec::is_empty)
    }) {
        // An incomplete read is not a non-catch. Serialize aging with attribution's snapshot.
        let age = || {
            let Some(_lock) = try_pass_lock(state_dir, ATTRIBUTE_LOCK)? else { return Ok(()) };
            if let Some(selection) = Selection::read(top, &tip, bound)? { selection.age(&reference, state_dir)?; }
            Ok::<_, String>(())
        };
        if let Err(why) = age() { lines.push(format!("keeper: learned edges not aged: {why}")); }
    }
    Ok((lines, published))
}

// --------------------------------------------------------------------------- Pass 2: --incremental & post-verdict chase

pub(crate) fn incremental_pass(
    top: &Path,
    state_dir: &Path,
    conf: &Conf,
    now: f64,
    wait: bool,
    runner: &dyn JobRunner,
) -> Result<(Vec<String>, Map<String, Value>), String> {
    chase(top, state_dir, conf, now, wait, true, runner)
}

pub(crate) fn chase(
    top: &Path,
    state_dir: &Path,
    conf: &Conf,
    now: f64,
    wait: bool,
    follow: bool,
    runner: &dyn JobRunner,
) -> Result<(Vec<String>, Map<String, Value>), String> {
    let _guard = if wait {
        let lock_path = state_dir.join(INCREMENTAL_LOCK);
        std::fs::create_dir_all(state_dir.join(".state")).map_err(|e| format!("creating .state: {e}"))?;
        LockGuard::exclusive_until(&lock_path, Instant::now() + Duration::from_secs(300), Duration::from_millis(25))
            .map_err(|e| format!("acquiring {}: {e}", lock_path.display()))?
    } else {
        let Some(g) = try_pass_lock(state_dir, INCREMENTAL_LOCK)? else {
            return Ok((vec!["keeper: an incremental rejudge is in flight; it takes main's newest tip when it ends".into()], load(state_dir)?));
        };
        g
    };
    let mut lines = Vec::new();
    loop {
        let (_reference, tip) = fetch_and_tip(top, conf)?;
        let state = load(state_dir)?;
        let judged = obj_map(&state, "judged").cloned().unwrap_or_default();
        let Some(prior_sha) = obj_str(&judged, "sha").filter(|s| is_oid(s)) else { return Ok((lines, state)); };
        if prior_sha == tip { return Ok((lines, state)); }
        let prior_at = judged.get("at").cloned().unwrap_or(Value::Null);
        if obj_map(&state, TRIED).is_some_and(|t| {
            obj_str(t, "prior") == Some(prior_sha) && t.get("prior_at") == Some(&prior_at) && obj_str(t, "tip") == Some(tip.as_str())
        }) {
            return Ok((lines, state));
        }
        let record_refusal = |why: &str| -> Result<(String, Map<String, Value>), String> {
            let updated = with_record_lock(state_dir, || {
                let mut fresh = load(state_dir)?;
                fresh.insert(TRIED.into(), json!({"prior": prior_sha, "prior_at": prior_at, "tip": tip, "why": why, "at": now}));
                save_state(state_dir, &mut fresh)?;
                Ok(fresh)
            })?;
            Ok((format!("keeper: no incremental rejudge: {why}"), updated))
        };

        let bound = git_bound(conf);
        let prior_reds = str_vec(&judged, "red");
        let refusal = if git::run(top, &["merge-base", "--is-ancestor", prior_sha, &tip], bound, &[]).code != 0 {
            Some(format!("judged {} is not an ancestor of {}", short(prior_sha), short(&tip)))
        } else if prior_reds.is_empty() {
            Some("the current verdict has no confirmed red modules to rejudge incrementally".into())
        } else {
            None
        };
        if let Some(why) = refusal {
            let (msg, updated) = record_refusal(&why)?;
            lines.push(msg);
            if !follow { return Ok((lines, updated)); }
            continue;
        }
        let groups = modules_at(top, &tip, conf)?;
        let suite_count: usize = groups.iter().map(|(_, ms)| ms.len()).sum();
        let all_mods = all_modules(&groups);
        let wanted: BTreeSet<String> = prior_reds.iter().filter_map(|t| module_of(t, &all_mods).map(str::to_owned)).collect();
        if wanted.is_empty() {
            let (msg, updated) = record_refusal("none of the prior reds name a module in the suite")?;
            lines.push(msg);
            if !follow { return Ok((lines, updated)); }
            continue;
        }
        let sub_groups = filter_groups(&groups, &wanted);
        let tree_r = git::run(top, &["rev-parse", &format!("{tip}^{{tree}}")], bound, &[]);
        let tree_oid = git::py_strip(&tree_r.out).to_owned();
        let (walls, cores) = (read_walls(state_dir)?, read_cores(state_dir)?);
        let rec = Recording::new(runner);
        let seen = judge_with(
            top, &tip, &sub_groups, conf, "incremental", &rec,
            JudgeOpts { walls: Some(&walls), cores: Some(&cores), alone: false, now, ..JudgeOpts::default() },
        )?;
        let (log_rel, unwritten) = rec.keep(state_dir, &format!("{LOGS}/{}-inc-{}.log", short(&tip), now as i64));
        lines.extend(unwritten);
        let wanted_vec: Vec<String> = wanted.into_iter().collect();
        let proof = (seen.red.is_empty() && seen.unread.is_empty()).then(|| json!({
            "prior": {"sha": prior_sha, "at": judged.get("at").cloned().unwrap_or(json!(now)), "red": prior_reds},
            "rerun": {"at": now, "log": log_rel, "modules": wanted_vec},
            "cleared": {"modules": wanted_vec, "red": prior_reds},
            "recovered": {"modules": [], "lands": []},
            "lands": [{"sha": tip, "said": "PASS", "selection": "own"}],
        }));
        let (_current, published) = publish(state_dir, top, &seen, &tip, &tree_oid, now, now, &log_rel, suite_count, conf, false, proof)?;
        lines.push(format!(
            "keeper: incremental rejudge on main {}: {} module(s), {} red, {} unread",
            short(&tip), wanted_vec.len(), seen.red.len(), seen.unread.len()
        ));
        return Ok((lines, published));
    }
}

// --------------------------------------------------------------------------- Pass 3: --attribute, route_red, route_blocked

pub(crate) fn seat_of(top: &Path, commit: &str, bound: Duration, state_dir: &Path) -> Option<String> {
    for row in ledger_rows(state_dir) {
        if obj_str(&row, "sha") == Some(commit) {
            if let Some(by) = obj_str(&row, "by").filter(|s| !s.is_empty()) { return Some(by.to_owned()); }
        }
    }
    let msg = git::run(top, &["log", "-1", "--format=%B", commit], bound, &[]);
    if msg.ok() {
        for line in msg.out.lines() {
            if let Some(s) = line.strip_prefix("Fleet-Seat:").map(str::trim).filter(|s| !s.is_empty()) {
                return Some(s.to_owned());
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn page_red(
    project: &str,
    state_dir: &Path,
    conf: &Conf,
    state: &Map<String, Value>,
    now: f64,
    attr_period_s: f64,
    unavailable: &BTreeSet<String>,
    runner: &dyn JobRunner,
) -> Result<(Vec<String>, Map<String, Value>), String> {
    let Some(judged) = obj_map(state, "judged") else { return Ok((Vec::new(), state.clone())) };
    let reds = str_set(judged, "red");
    if reds.is_empty() { return Ok((Vec::new(), state.clone())); }
    let owed = obj_map(judged, "attribution");
    let (mut delivered, mut coming_all) = (BTreeSet::new(), BTreeSet::new());
    for ep in obj_map(state, "converge").and_then(|c| c.get("episodes")).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
        if obj_str(ep, "state") == Some(OPEN) {
            let target = if obj_bool(ep, "delivery_pending") { &mut coming_all } else { &mut delivered };
            target.extend(str_vec(ep, "tests"));
        }
    }
    let attr_state = owed.and_then(|o| obj_str(o, "state")).unwrap_or("UNKNOWN");
    if attr_state == "ROUTED" {
        if let Some(culprits) = owed.and_then(|o| obj_map(o, "culprits")) {
            delivered.extend(culprits.keys().cloned());
        }
    }
    if matches!(attr_state, "ROUTED" | "PRE_EXISTING") {
        if let Some(o) = owed { delivered.extend(str_vec(o, "pre_existing")); }
    }
    let paged = if owed.is_some_and(|o| obj_bool(o, "page_routed")) {
        owed.map(|o| str_set(o, "page_tests")).unwrap_or_default()
    } else {
        BTreeSet::new()
    };
    let first = obj_map(judged, "first_red_at");
    let pub_at = pub_timestamp(judged, now);
    let proving = attr_state == "OWED" || (attr_state == "UNDELIVERED" && owed.and_then(|o| o.get("why")).is_none());
    let has_base = obj_map(state, "baseline").and_then(|b| b.get("sha")).is_some();
    let new_set = str_set(judged, "new");

    let unowned: Vec<String> = reds.into_iter().filter(|t| {
        if delivered.contains(t) || paged.contains(t) { return false; }
        if proving && has_base && new_set.contains(t) && !unavailable.contains(t) && attr_period_s > 0.0 {
            let began = first.and_then(|f| timestamp(f.get(t))).unwrap_or(pub_at);
            if now < began + attr_period_s { return false; }
        }
        true
    }).collect();
    if unowned.is_empty() { return Ok((Vec::new(), state.clone())); }
    let coming: Vec<String> = unowned.iter().filter(|t| coming_all.contains(*t)).cloned().collect();
    let needs_assign = unowned.iter().any(|t| !coming_all.contains(t));
    let seat = conf.escalation_seat.as_str();
    let room = room_for(conf, project);
    let sha = obj_str(judged, "sha").unwrap_or("?");
    let assign_part = if needs_assign { "assign recovery now; " } else { "" };
    let coming_part = if coming.is_empty() { String::new() } else { format!("the episode for {} is pending delivery to the land's seat; ", coming.join(" ")) };
    let text = format!(
        "[ACT] @{seat} trunk keeper: unattributed or undelivered RED on main {}: {}. Attribution {attr_state}; {assign_part}{coming_part}the first-red deadline does not wait for attribution or delivery. Log: {}",
        short(sha), unowned.join(" "), obj_str(judged, "log").unwrap_or("?")
    );
    let refused = if seat.is_empty() {
        Some("no escalation seat is configured".into())
    } else {
        runner.post_notice(room, &text, Some(seat), notify_bound(conf))
    };
    let next = with_record_lock(state_dir, || {
        let mut fresh = load(state_dir)?;
        if same_verdict(Some(judged), obj_map(&fresh, "judged")) {
            if let Some(j) = obj_map_mut(&mut fresh, "judged") {
                if !j.get("attribution").is_some_and(Value::is_object) {
                    j.insert("attribution".into(), json!({"state": "UNKNOWN"}));
                }
                if let Some(receipt) = obj_map_mut(j, "attribution") {
                    if refused.is_none() || !obj_bool(receipt, "page_routed") {
                        let mut prior = if obj_bool(receipt, "page_routed") { str_set(receipt, "page_tests") } else { BTreeSet::new() };
                        prior.extend(unowned.iter().cloned());
                        receipt.insert("page_routed".into(), json!(refused.is_none()));
                        receipt.insert("page_at".into(), json!(now));
                        receipt.insert("page_tests".into(), json!(prior.into_iter().collect::<Vec<_>>()));
                    }
                    receipt.insert("page_refusal".into(), json!(refused));
                }
            }
            save_state(state_dir, &mut fresh)?;
        }
        Ok(fresh)
    })?;
    let line = match refused {
        Some(why) => format!("keeper: red page UNDELIVERED: {why}"),
        None => format!("keeper: red page delivered to @{seat}"),
    };
    Ok((vec![line], next))
}

/// gen3 `land/keeper.py route_red`: first-verdict no-job fast path under non-blocking `ATTRIBUTE_LOCK`,
/// followed by `page_red` for any unresolved reds.
#[allow(clippy::too_many_arguments)]
fn route_red(
    top: &Path,
    project: &str,
    state_dir: &Path,
    conf: &Conf,
    state: &Map<String, Value>,
    now: f64,
    attr_period_s: f64,
    runner: &dyn JobRunner,
) -> Result<(Vec<String>, Map<String, Value>), String> {
    let mut lines = Vec::new();
    let mut unavailable = BTreeSet::new();
    let _guard = try_pass_lock(state_dir, ATTRIBUTE_LOCK)?;
    if _guard.is_some() {
        let mut work = state.clone();
        match attribute_core(top, project, state_dir, conf, &mut work, now, true, runner) {
            Ok(mut out) => {
                lines.append(&mut out);
                if superseded(state_dir, state, Some(&work))?.is_some() { unavailable = judged_new_set(state); }
            }
            Err(why) => {
                lines.push(format!("keeper: immediate attribution UNKNOWN: {why}"));
                unavailable = judged_new_set(state);
            }
        }
    }
    let (more, next) = page_red(project, state_dir, conf, &load(state_dir)?, now, attr_period_s, &unavailable, runner)?;
    lines.extend(more);
    Ok((lines, next))
}

fn blocker_key(needs: &[String], why: &str) -> String {
    let payload = dumps_value(&json!([needs, why]), None, false);
    hex_encode(&sha256(&[payload.as_bytes()]))[..12].to_owned()
}

/// gen3 `land/keeper.py route_blocked`: route placement refusals, host-evidence disagreements, and non-yielded
/// abandoned passes once to `tasks.trunk_keeper.escalation_seat`, persisting `state.blockers` under `JUDGE_OWN`.
fn route_blocked(
    project: &str,
    state_dir: &Path,
    conf: &Conf,
    state: &Map<String, Value>,
    now: f64,
    runner: &dyn JobRunner,
) -> Result<(Vec<String>, Map<String, Value>), String> {
    let judged = obj_map(state, "judged");
    let mut live: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    if let Some(j) = judged {
        for b in j.get("blocked").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
            live.insert(blocker_key(&str_vec(b, "needs"), obj_str(b, "why").unwrap_or("")), b.clone());
        }
        if let Some(issues) = obj_map(j, "host_issues") {
            for (module, why_v) in issues {
                let Some(why) = why_v.as_str() else { continue };
                let key = blocker_key(&[], why);
                if let Some(existing) = live.get_mut(&key) {
                    if let Some(arr) = existing.get_mut("modules").and_then(Value::as_array_mut) { arr.push(json!(module)); }
                } else {
                    live.insert(key, json_map(json!({"needs": [], "modules": [module], "why": why, "kind": "host-evidence"})));
                }
            }
        }
    }
    for row in state.get(ABANDONED).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
        if obj_bool(row, "yielded") { continue; }
        let sha = obj_str(row, "sha").unwrap_or("?");
        let ab_at = row.get("abandoned_at").map(Value::to_string).unwrap_or_else(|| "?".into());
        let why = format!("{} at {ab_at}: {}", short(sha), obj_str(row, "why").unwrap_or(""));
        let key = blocker_key(&[], &why);
        live.insert(key, json_map(json!({
            "needs": [], "modules": [], "kind": "abandoned-pass", "sha": sha,
            "log": row.get("log").cloned().unwrap_or(Value::Null), "why": why,
        })));
    }

    let empty_book = Map::new();
    let book = obj_map(state, "blockers").unwrap_or(&empty_book);
    let mut kept: Map<String, Value> = book.iter().filter(|(k, _)| live.contains_key(k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    let seat = conf.escalation_seat.as_str();
    let room = room_for(conf, project);
    let at_seat = if seat.is_empty() { String::new() } else { format!("@{seat} ") };
    let jsha = judged.and_then(|j| obj_str(j, "sha")).unwrap_or("?");
    let jlog = judged.and_then(|j| obj_str(j, "log")).unwrap_or("?");
    let timeout = notify_bound(conf);
    let mut lines = Vec::new();

    for (key, block) in &live {
        if obj_map(&kept, key).and_then(|r| obj_str(r, "state")) == Some("ROUTED") { continue; }
        let (needs, mods) = (str_vec(block, "needs"), str_vec(block, "modules"));
        let why = obj_str(block, "why").unwrap_or("");
        let text = match obj_str(block, "kind").unwrap_or("") {
            "key-conflict" => format!(
                "[ACT] {at_seat}trunk keeper: main {} cannot read GREEN: fabd refused key {} for {} module(s) ({}) as {why}: that key already names another request. A keeper fault, not a missing grant: differing {}. Until a request under the key matches, they stay unread. Log: {jlog}",
                short(jsha), obj_str(block, "key").unwrap_or("?"), mods.len(), mods.join(" "), obj_str(block, "differs").unwrap_or("UNKNOWN"),
            ),
            "host-evidence" => format!(
                "[ACT] {at_seat}trunk keeper: main {} UNKNOWN for {}: {why}. Host-dependent evidence is held, not attributed to a land or used to revert it. Log: {jlog}",
                short(jsha), mods.join(" "),
            ),
            "abandoned-pass" => format!(
                "[ACT] {at_seat}trunk keeper: abandoned the judging pass on {}: {}. The next pass judges main fresh; nothing was edited by hand. Its log: {}",
                short(obj_str(block, "sha").unwrap_or("?")),
                why.split_once(": ").map_or(why, |(_, r)| r),
                obj_str(block, "log").unwrap_or("?"),
            ),
            _ => format!(
                "[ACT] {at_seat}trunk keeper: main {} cannot read GREEN: fabd refused to place {} module(s) declaring FAB_NEEDS {} ({}): {why}. Grant the keeper's principal that need on this repo, or the module drops the need; until then they stay unread. Log: {jlog}",
                short(jsha), mods.len(), needs.join(" "), mods.join(" "),
            ),
        };
        let refused = runner.post_notice(room, &text, (!seat.is_empty()).then_some(seat), timeout);
        let mut entry = block.clone();
        entry.insert("seat".into(), json!(seat));
        entry.insert("room".into(), json!(room));
        entry.insert("at".into(), json!(now));
        entry.insert("state".into(), json!(if refused.is_some() { "UNDELIVERED" } else { "ROUTED" }));
        if let Some(ref why_ref) = refused { entry.insert("undelivered".into(), json!(why_ref)); }
        kept.insert(key.clone(), Value::Object(entry));
        let dest = match refused {
            Some(why_ref) => format!("UNDELIVERED ({why_ref}) to"),
            None => format!("routed to @{seat} in"),
        };
        lines.push(format!("keeper: blocked {} ({}): {dest} room {room}", needs.join(" "), mods.join(" ")));
    }

    if kept != *book {
        let mut next = state.clone();
        if kept.is_empty() { next.remove("blockers"); } else { next.insert("blockers".into(), Value::Object(kept)); }
        return Ok((lines, write_judging(state_dir, &next)?));
    }
    Ok((lines, state.clone()))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn attribute_pass(
    top: &Path,
    project: &str,
    state_dir: &Path,
    conf: &Conf,
    now: f64,
    attr_period_s: f64,
    runner: &dyn JobRunner,
) -> Result<(Vec<String>, Map<String, Value>), String> {
    let Some(_guard) = try_pass_lock(state_dir, ATTRIBUTE_LOCK)? else { return busy_lock_answer(state_dir, ATTRIBUTE_LOCK); };
    let request = load(state_dir)?;
    let req_new = judged_new_set(&request);
    let notify_timeout = notify_bound(conf);
    let mut post_fn = |room: &str, text: &str, rec: Option<&str>| runner.post_notice(room, text, rec, notify_timeout);
    let held_off = attribute_run(state_dir, conf, project, now, &mut post_fn)?;
    let (mut lines, mut unavailable) = (Vec::new(), BTreeSet::new());
    if let Some(msg) = held_off {
        lines.push(msg);
    } else {
        let mut state = request.clone();
        match attribute_core(top, project, state_dir, conf, &mut state, now, false, runner) {
            Ok(mut out) => {
                lines.append(&mut out);
                if superseded(state_dir, &request, Some(&state))?.is_some() { unavailable = req_new; }
            }
            Err(why) => {
                lines.push(format!("keeper: attribution UNKNOWN: {why}"));
                unavailable = req_new;
            }
        }
        lines.extend(attribute_ended(state_dir, now)?);
    }
    let current = load(state_dir)?;
    let (paged, mut state) = page_red(project, state_dir, conf, &current, now, attr_period_s, &unavailable, runner)?;
    lines.extend(paged);
    let (conv, next) = converge_and_reconcile(top, project, state_dir, conf, &mut state, now, runner)?;
    lines.extend(conv);
    Ok((lines, next))
}

/// Gen3 samehost.red_nodes. Older Gen5 verdicts put the raw node in module_nodes
/// and ended deterministic issues with the classification instead of prefixing it.
fn split_hosts(judged: &Map<String, Value>, wanted: &BTreeSet<String>) -> BTreeMap<String, String> {
    let mut hosts = BTreeMap::new();
    let Some(issues) = obj_map(judged, "host_issues") else { return hosts };
    for module in wanted {
        let Some(issue) = obj_str(issues, module) else { continue };
        let recorded = obj_map(judged, "module_nodes").and_then(|nodes| obj_str(nodes, module));
        let node = if let Some((raw, rest)) = issue.strip_prefix("red on ").and_then(|s| s.split_once(", passed on ")) {
            let Some((other, why)) = rest.split_once("; ") else { continue };
            // An unanswered base still needs a pinned pair, not a plain bisect.
            let kept = why.strip_prefix("no same-host base failure or flake history").is_some_and(|suffix| {
                suffix.is_empty() || suffix.strip_prefix(&format!("; its base read on {raw} gave no answer")).is_some_and(|bound| {
                    bound.is_empty() || bound.strip_prefix(&format!(" inside {FLAKE_BASE_PATIENCE} ("))
                        .and_then(|s| s.strip_suffix(" s)")).is_some_and(|s| s.parse::<u64>().is_ok())
                })
            });
            if !kept && !why.starts_with("the test's red, not a host's: ") { continue; }
            (other != raw && recorded.is_none_or(|n| n == raw)).then_some(raw)
        } else if issue.ends_with(": the test's red, not a host's") {
            recorded
        } else {
            continue;
        };
        // A split with no reliable host must not fall back to an unrestricted probe.
        let node = node.filter(|n| *n != "unknown" && !n.contains(char::is_whitespace)).unwrap_or("");
        hosts.insert(module.clone(), node.to_owned());
    }
    hosts
}

fn on_node(seen: &JudgeSeen, module: &str, test: &str, node: &str) -> Option<bool> {
    if seen.module_nodes.get(module).map(String::as_str) != Some(node) || seen.unread.contains(module)
        || seen.skipped.contains(test) || seen.flaky.contains(test) { return None; }
    if seen.red.contains(test) { return Some(true); }
    if seen.raw_red.contains(test) || seen.module_red.contains(module) { return None; }
    Some(false)
}

#[allow(clippy::too_many_arguments)]
fn attribute_core(
    top: &Path,
    project: &str,
    state_dir: &Path,
    conf: &Conf,
    state: &mut Map<String, Value>,
    now: f64,
    quick: bool,
    runner: &dyn JobRunner,
) -> Result<Vec<String>, String> {
    let judged = obj_map(state, "judged").cloned().unwrap_or_default();
    let base = obj_map(state, "baseline").cloned().unwrap_or_default();
    let owed_state = obj_map(&judged, "attribution").and_then(|a| obj_str(a, "state"));
    let new_reds = str_vec(&judged, "new");
    let Some(base_sha) = obj_str(&base, "sha").filter(|s| !s.is_empty()) else {
        return Ok(vec!["keeper: attribution: nothing owed".into()]);
    };
    if !matches!(owed_state, Some("OWED" | "UNKNOWN" | "UNDELIVERED")) || new_reds.is_empty() {
        return Ok(vec!["keeper: attribution: nothing owed".into()]);
    }
    let judged_sha = obj_str(&judged, "sha").unwrap_or("");
    let bound = git_bound(conf);
    let reference = revert::trunk_ref(top, bound)?;
    let steps = mainline(top, base_sha, judged_sha, &reference, bound, state_dir)?;
    if steps.is_empty() {
        if let Some(j) = obj_map_mut(state, "judged") {
            j.insert("attribution".into(), json!({"state": "UNKNOWN", "why": format!("the baseline {} is no ancestor of the judged tip", short(base_sha))}));
        }
        *state = write_attribution(state_dir, state)?;
        return Ok(vec![format!("keeper: attribution UNKNOWN: the baseline {} is no ancestor of the judged tip", short(base_sha))]);
    }
    let groups = modules_at(top, judged_sha, conf)?;
    let all_mods = all_modules(&groups);
    let mut wanted = BTreeSet::new();
    for test in &new_reds {
        wanted.insert(module_of(test, &all_mods).ok_or("a new red names no module in the judged suite")?.to_owned());
    }
    let hosts = split_hosts(&judged, &wanted);
    if quick {
        let base_whole = obj_bool(&base, "whole") || obj_bool(&base, "suite");
        let (base_mod_red, base_unread, base_red) = (str_refs(&base, "module_red"), str_refs(&base, "unread"), str_refs(&base, "red"));
        let baseline_read = base_whole
            && wanted.iter().all(|m| !base_mod_red.contains(m.as_str()) && !base_unread.contains(m.as_str()))
            && new_reds.iter().all(|t| !base_red.contains(t.as_str()));
        if steps.len() != 1 || !baseline_read || conf.base_probe_runs > 0 || !hosts.is_empty() {
            return Ok(vec!["keeper: attribution pending: the attribution pass must establish the first red land".into()]);
        }
    }
    let mut named: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut nodes = BTreeMap::new();
    for test in &new_reds {
        let module = module_of(test, &all_mods).expect("checked above");
        if let Some(node) = hosts.get(module) {
            named.entry(module.to_owned()).or_default().push(test.clone());
            nodes.insert(test.clone(), node.clone());
        }
    }
    let mut receipt = json!({"at": now});
    let mut pre = Vec::new();
    let mut held = Vec::new();
    if !hosts.is_empty() {
        let selected = filter_groups(&groups, &hosts.keys().cloned().collect());
        let tip = judge_with(top, judged_sha, &selected, conf, "same", runner, JudgeOpts {
            hosts: Some(&hosts), tests: Some(&named), pair: Some(base_sha), alone: true, now, ..JudgeOpts::default()
        })?;
        let mut verdicts = BTreeMap::new();
        for (test, node) in &nodes {
            let module = module_of(test, &all_mods).expect("checked above");
            let before = tip.pair_base.as_deref().and_then(|b| on_node(b, module, test, node));
            let verdict = match (on_node(&tip, module, test, node), before) {
                (Some(true), Some(false)) => "new",
                (Some(true), Some(true)) => { pre.push(test.clone()); "shared" }
                (Some(false), _) => { held.push(test.clone()); "pass" }
                _ => { held.push(test.clone()); "unread" }
            };
            verdicts.insert(test, verdict);
        }
        receipt["same_node"] = json!({"base": base_sha, "tip": judged_sha, "nodes": nodes, "verdicts": verdicts});
        named.retain(|_, tests| {
            tests.retain(|t| !pre.contains(t) && !held.contains(t));
            !tests.is_empty()
        });
    }

    // Bisect each test independently. Cache by step and placement: an unrestricted
    // green cannot clear a state for a test that only failed on its own node.
    let plain = filter_groups(&groups, &wanted.iter().filter(|m| !hosts.contains_key(*m)).cloned().collect());
    let mut cache = BTreeMap::new();
    let mut by_step: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let mut culprits = BTreeMap::new();
    'test: for test in &new_reds {
        if pre.contains(test) || held.contains(test) { continue; }
        let module = module_of(test, &all_mods).expect("checked above");
        let node = hosts.get(module);
        let (mut lo, mut hi) = (0usize, steps.len() - 1);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let sha = &steps[mid].1;
            let key = (mid, node.is_some());
            if let std::collections::btree_map::Entry::Vacant(entry) = cache.entry(key) {
                let seen = if node.is_some() {
                    let at = modules_at(top, sha, conf)?;
                    let selected = filter_groups(&at, &named.keys().cloned().collect());
                    judge_with(top, sha, &selected, conf, "probe", runner, JudgeOpts {
                        hosts: Some(&hosts), tests: Some(&named), alone: true, now, ..JudgeOpts::default()
                    })?
                } else {
                    judge_with(top, sha, &plain, conf, "probe", runner, JudgeOpts { alone: true, now, ..JudgeOpts::default() })?
                };
                entry.insert(seen);
            }
            let seen = &cache[&key];
            let red = if let Some(node) = node {
                let Some(red) = on_node(seen, module, test, node) else {
                    held.push(test.clone());
                    continue 'test;
                };
                red
            } else {
                // gen3 fefcb8fa974e `red_at` -> Unprobed: a probe that does not read the test (its module unread, or red as a whole)
                // makes the attribution UNKNOWN in the record, never a culprit guessed past it (a module red as a whole names no
                // test, so its new red would read green here and the bisect would walk past the step that broke it).
                let unprobed: Vec<&str> = seen.unread.iter().chain(seen.module_red.iter()).map(String::as_str).collect();
                if !unprobed.is_empty() {
                    let why = format!("probe at {} did not read the new tests ({})", short(sha), unprobed.join(" "));
                    if let Some(j) = obj_map_mut(state, "judged") {
                        j.insert("attribution".into(), json!({"state": "UNKNOWN", "why": why}));
                    }
                    *state = write_attribution(state_dir, state)?;
                    return Ok(vec![format!("keeper: attribution UNKNOWN: {why}")]);
                }
                seen.red.contains(test)
            };
            if red { hi = mid; } else { lo = mid + 1; }
        }
        by_step.entry(lo).or_default().push(test.clone());
        culprits.insert(test.clone(), steps[lo].1.clone());
    }
    // Matching red names on a later verdict do not establish the same node or tip.
    if !hosts.is_empty() {
        let current = load(state_dir)?;
        if !same_verdict(Some(&judged), obj_map(&current, "judged"))
            || obj_map(&current, "baseline").and_then(|b| obj_str(b, "sha")) != Some(base_sha)
        {
            return Ok(vec!["keeper: attribution dropped: same-node control superseded".into()]);
        }
    }
    let room = room_for(conf, project);
    let mut lines = Vec::new();
    let mut refused = None;
    if !pre.is_empty() {
        receipt["pre_existing"] = json!(pre);
        let seat = conf.escalation_seat.as_str();
        let text = format!("[ACT] @{seat} trunk keeper: {} also red at base {} on the same node; no land named. Assign recovery.", pre.join(" "), short(base_sha));
        refused = if seat.is_empty() { Some("no escalation seat configured".to_owned()) }
            else { runner.post_notice(room, &text, Some(seat), notify_bound(conf)) };
        lines.push(format!("keeper: attribution: pre-existing at {}: {}", short(base_sha), pre.join(" ")));
    }
    if !held.is_empty() {
        let why = format!("same-node reading passed or unread for {}", held.join(" "));
        receipt["why"] = json!(why);
        lines.push(format!("keeper: attribution UNKNOWN: {why}"));
    }
    if !culprits.is_empty() {
        receipt["culprits"] = json!(culprits);
        if by_step.len() == 1 { receipt["culprit"] = json!(culprits.values().next()); }
    }
    receipt["state"] = json!("UNDELIVERED");
    if let Some(j) = obj_map_mut(state, "judged") { j.insert("attribution".into(), receipt); }
    let mut known = landed_tips(top, &reference, bound, state_dir);
    known.insert(base_sha.to_owned());
    known.insert(judged_sha.to_owned());
    // Gen3 94140a9386fd: every merge reads the same pre-attribution selection.
    // A retry reuses the journaled evidence, including an empty selection.
    let selection = if by_step.is_empty() { None } else {
        Selection::read(top, judged_sha, bound).unwrap_or_else(|why| {
            lines.push(format!("keeper: learned edges unavailable: {why}"));
            None
        })
    };
    let previous = obj_map(&judged, "attribution").filter(|a| a.get("culprits") == Some(&json!(culprits)))
        .and_then(|a| obj_map(a, "carried_by"));
    let mut carriers = BTreeMap::new();
    let mut caught = BTreeMap::new();
    let mut notices = Vec::new();
    let read_by = match runs_words(&judged) {
        w if w.is_empty() => String::new(),
        w => format!(" (read by {w})"),
    };
    for (lo, tests) in by_step {
        let (before, culprit) = &steps[lo];
        let modules: BTreeSet<&str> = tests.iter().filter_map(|t| module_of(t, &all_mods)).collect();
        let carried = match previous {
            Some(prior) => str_vec(prior, culprit),
            None => selection.as_ref().and_then(|s| s.carried_by(before, culprit, &modules)).unwrap_or_default(),
        };
        let evidence = if carried.is_empty() { String::new() } else {
            format!("; its own commits reaching this module: {}", carried.join(", "))
        };
        carriers.insert(culprit, carried);
        let exact = known.contains(culprit) && known.contains(before);
        let subject_r = git::run(top, &["log", "-1", "--format=%h %s", culprit], bound, &[]);
        let s = git::py_strip(&subject_r.out);
        let subject = if subject_r.ok() && !s.is_empty() { s } else { short(culprit) };
        let ctree_r = git::run(top, &["rev-parse", &format!("{culprit}^{{tree}}")], bound, &[]);
        let seat = seat_of(top, culprit, bound, state_dir).unwrap_or_else(|| conf.escalation_seat.clone());
        let first_red_map = obj_map(&judged, "first_red_at");
        let pub_at = pub_timestamp(&judged, now);
        let first_red = tests.iter().filter_map(|t| first_red_map.and_then(|m| timestamp(m.get(t)))).fold(pub_at, f64::min);
        let deadline = first_red + (conf.red_fix_window_min as f64) * 60.0;
        let conv = state.entry("converge").or_insert_with(|| json!({})).as_object_mut().ok_or("converge is not an object")?;
        let eps = conv.entry("episodes").or_insert_with(|| json!([])).as_array_mut().ok_or("episodes is not an array")?;
        if !eps.iter().filter_map(Value::as_object).any(|e| is_open_culprit(e, culprit)) {
            eps.push(json!({
                "state": OPEN, "culprit": culprit, "culprit_tree": git::py_strip(&ctree_r.out), "parent": before,
                "subject": subject, "exact": exact, "seat": seat, "room": room,
                "tests": tests, "modules": modules, "judged": judged_sha,
                "window_min": conf.red_fix_window_min, "opened_at": now, "first_red_at": first_red,
                "deadline": deadline, "delivery_pending": true,
            }));
        }
        caught.insert(lo, modules);
        notices.push((culprit, tests.join(" "), seat, deadline, evidence));
    }
    if !carriers.is_empty() {
        if let Some(a) = obj_map_mut(state, "judged").and_then(|j| obj_map_mut(j, "attribution")) {
            a.insert("carried_by".into(), json!(carriers));
        }
    }
    // Journal every episode and its prior reach before learning or delivery.
    *state = write_attribution(state_dir, state)?;
    if let Some(selection) = selection.filter(|_| same_verdict(Some(&judged), obj_map(state, "judged"))) {
        if let Err(why) = selection.learn(&steps, &caught, now) {
            lines.push(format!("keeper: learned edges not written: {why}"));
        }
    }
    for (culprit, tests, seat, deadline, evidence) in notices {
        let text = format!(
            "[ACT] @{seat} trunk keeper: land {} turned {tests} red on main {}{read_by}{evidence}. Fix window until {}.",
            short(culprit), short(judged_sha), when_fmt(Some(&json!(deadline)))
        );
        let failure = if seat.is_empty() { Some("no attributed or escalation seat".into()) }
            else { runner.post_notice(room, &text, Some(&seat), notify_bound(conf)) };
        if let Some(why) = failure {
            lines.push(format!("keeper: attributed {tests} to {} (UNDELIVERED: {why})", short(culprit)));
            refused = Some(why);
            continue;
        }
        if let Some(eps) = obj_map_mut(state, "converge").and_then(|c| c.get_mut("episodes")).and_then(Value::as_array_mut) {
            for o in eps.iter_mut().filter_map(Value::as_object_mut).filter(|o| is_open_culprit(o, culprit)) {
                o.insert("delivery_pending".into(), json!(false));
                o.entry("routed_at").or_insert_with(|| json!(now));
            }
            trim_episodes(eps, conf.episodes_kept.max(1) as usize, now);
        }
        lines.push(format!("keeper: attributed {tests} to {} (@{seat})", short(culprit)));
    }
    if let Some(a) = obj_map_mut(state, "judged").and_then(|j| obj_map_mut(j, "attribution")) {
        if let Some(why) = refused {
            a.insert("why".into(), json!(why));
        } else if culprits.is_empty() && pre.is_empty() {
            a.insert("state".into(), json!("UNKNOWN"));
        } else {
            a.insert("state".into(), json!(if culprits.is_empty() { "PRE_EXISTING" } else { "ROUTED" }));
            a.insert("routed_at".into(), json!(now));
        }
    }
    *state = write_attribution(state_dir, state)?;
    Ok(lines)
}

// --------------------------------------------------------------------------- --curing & --curing-test

#[allow(clippy::too_many_arguments)]
pub(crate) fn curing_pass(
    top: &Path,
    state_dir: &Path,
    conf: &Conf,
    culprit_arg: Option<&str>,
    curing_tests: &[String],
    cure_sha: &str,
    seat: &str,
    now: f64,
) -> Result<(Vec<String>, Map<String, Value>), String> {
    // gen3 28f0146ef744: a curing reply takes RECORD_LOCK alone via `write_reply`, never ATTRIBUTE_LOCK.
    let bound = git_bound(conf);
    if !hex_sha_ok(cure_sha) {
        return Err("curing requires an in-flight commit SHA, not a revision expression".into());
    }
    let cure = rev_parse_commit(top, cure_sha, bound)
        .map_err(|_| format!("curing SHA {cure_sha} is not a commit in {}", top.display()))?;
    if let Some(culprit_tok) = culprit_arg {
        if !hex_sha_ok(culprit_tok) {
            return Err("curing requires land and in-flight commit SHAs, not revision expressions".into());
        }
        let full = rev_parse_commit(top, culprit_tok, bound)
            .map_err(|_| format!("culprit SHA {culprit_tok} is not a commit"))?;
        return write_reply(state_dir, |state| {
            let open_idx = obj_map(state, "converge")
                .and_then(|c| c.get("episodes"))
                .and_then(Value::as_array)
                .and_then(|list| list.iter().position(|v| v.as_object().is_some_and(|e| is_open_culprit(e, &full))));
            let Some(idx) = open_idx else {
                let closed = obj_map(state, "converge")
                    .and_then(|c| c.get("episodes"))
                    .and_then(Value::as_array)
                    .and_then(|list| {
                        list.iter().filter_map(Value::as_object).find(|e| {
                            obj_str(e, "culprit") == Some(full.as_str())
                                && obj_str(e, "state") != Some(OPEN)
                                && obj_map(e, "curing").and_then(|c| obj_str(c, "sha")) == Some(cure.as_str())
                        })
                    });
                if let Some(ep) = closed {
                    return Ok((
                        vec![format!(
                            "keeper: curing reply already recorded for {} (on main); the episode closed {} at {}",
                            short(&cure),
                            obj_str(ep, "state").unwrap_or("?"),
                            when_fmt(ep.get("closed_at"))
                        )],
                        false,
                    ));
                }
                return Err(format!("curing reply has no open episode for {full} in state {}", state_dir.display()));
            };
            let ep = obj_map_mut(state, "converge")
                .and_then(|c| c.get_mut("episodes"))
                .and_then(Value::as_array_mut)
                .expect("checked")[idx]
                .as_object_mut()
                .expect("object");
            let attr_seat = obj_str(ep, "seat").unwrap_or("");
            if seat.is_empty() || seat != attr_seat {
                return Err(format!(
                    "curing reply requires the attributed seat: caller {}, attributed seat {}",
                    if seat.is_empty() { "UNKNOWN" } else { seat },
                    if attr_seat.is_empty() { "UNKNOWN" } else { attr_seat }
                ));
            }
            if obj_bool(ep, "delivery_pending") {
                return Err(format!("curing reply cannot extend an episode whose delivery is pending to {seat}"));
            }
            if let Some(existing) = obj_map(ep, "curing") {
                if obj_str(existing, "sha") == Some(cure.as_str()) {
                    let on_main = if obj_bool(existing, "on_main") { " (on main)" } else { "" };
                    return Ok((
                        vec![format!("keeper: curing reply already recorded for {}{on_main}; deadline unchanged", short(&cure))],
                        false,
                    ));
                }
                return Err("curing extension already used; deadline unchanged".into());
            }
            let deadline = timestamp(ep.get("deadline")).unwrap_or(0.0);
            if now >= deadline || cure == full {
                return Err("curing requires a commit in flight and a reply before the original deadline".into());
            }
            let ext = conf.red_curing_extension_min;
            let next_deadline = deadline + (ext as f64) * 60.0;
            ep.insert("curing".into(), json!({"sha": cure, "seat": seat, "at": now, "extension_min": ext}));
            ep.insert("deadline".into(), json!(next_deadline));
            Ok((
                vec![format!("keeper: curing {}; one extension until {}", short(&cure), when_fmt(Some(&json!(next_deadline))))],
                true,
            ))
        });
    }

    // --curing-test
    let mut tests: Vec<String> = curing_tests.iter().filter(|t| !t.is_empty()).cloned().collect();
    tests.sort();
    tests.dedup();
    if tests.is_empty() { return Err("--curing-test names the red test ids it cures".into()); }
    write_reply(state_dir, |state| {
        let judged = obj_map(state, "judged").cloned().unwrap_or_default();
        let red_set = str_set(&judged, "red");
        let missing: Vec<&str> = tests.iter().filter(|t| !red_set.contains(*t)).map(String::as_str).collect();
        if !missing.is_empty() {
            return Err(format!(
                "--curing-test names a test the verdict on {} does not hold red: {}",
                short(obj_str(&judged, "sha").unwrap_or("?")), missing.join(", ")
            ));
        }
        if let Some(eps) = obj_map(state, "converge").and_then(|c| c.get("episodes")).and_then(Value::as_array) {
            for ep in eps.iter().filter_map(Value::as_object) {
                if obj_str(ep, "state") != Some(OPEN) { continue; }
                let ep_tests = str_set(ep, "tests");
                let overlap: Vec<&str> = tests.iter().filter(|t| ep_tests.contains(*t)).map(String::as_str).collect();
                if !overlap.is_empty() {
                    let c = short(obj_str(ep, "culprit").unwrap_or("?"));
                    return Err(format!("{} is attributed to land {c}: cure it with --curing {c} --cure-sha SHA", overlap.join(", ")));
                }
            }
        }
        let deadline = now + (conf.red_fix_window_min as f64) * 60.0;
        let conv = state.entry("converge").or_insert_with(|| json!({})).as_object_mut().ok_or("converge is not an object")?;
        let book = conv.entry("unattributed_cures").or_insert_with(|| json!([])).as_array_mut().ok_or("unattributed_cures is not an array")?;
        book.retain(|c| c.as_object().and_then(|o| timestamp(o.get("deadline"))).is_some_and(|d| d > now));
        let standing = book.iter().filter_map(Value::as_object).find(|c| {
            let mut ct = str_vec(c, "tests");
            ct.sort();
            ct == tests
        });
        if let Some(st) = standing {
            let st_sha = obj_map(st, "curing").and_then(|c| obj_str(c, "sha")).unwrap_or("");
            if st_sha == cure.as_str() {
                return Ok((vec![format!("keeper: curing {} for {} already recorded; nothing changed", short(&cure), tests.join(", "))], false));
            }
            return Err(format!(
                "{} already has a recorded cure {} until {}; one cure a red",
                tests.join(", "), short(st_sha), when_fmt(st.get("deadline"))
            ));
        }
        book.push(json!({
            "state": OPEN, "culprit": Value::Null, "cause": "no-culprit", "tests": tests,
            "judged": judged.get("sha"), "deadline": deadline,
            "curing": {"sha": cure, "seat": seat, "at": now},
        }));
        Ok((
            vec![format!("keeper: curing {} for {} (no culprit land); until {}", short(&cure), tests.join(", "), when_fmt(Some(&json!(deadline))))],
            true,
        ))
    })
}

#[cfg(test)]
mod retry_key_tests {
    use super::*;
    use std::cell::RefCell;

    /// fabd for one part: the first job ends as `first` says, a key it has answered before gets that same answer again,
    /// and a new key runs green on node-b.
    struct Keyed {
        first: &'static str,
        held: RefCell<Vec<(String, String)>>,
        asked: RefCell<Vec<Vec<String>>>,
    }

    impl JobRunner for Keyed {
        fn run_job(&self, argv: &[String], _timeout: Duration) -> JobOutput {
            self.asked.borrow_mut().push(argv.to_vec());
            let key = argv[argv.iter().position(|w| w == "--key").unwrap() + 1].clone();
            let mut held = self.held.borrow_mut();
            let text = match held.iter().find(|(k, _)| *k == key) {
                Some((_, text)) => text.clone(),
                None if held.is_empty() => self.first.to_owned(),
                None => format!(
                    "fab: job job_2 ACCEPTED\nfab: job job_2: SUCCEEDED node-b\nkeeper-result: {}\n{}\n",
                    json!({"modules": {"tests.fixture_a": {"rc": 0, "red": [], "wall": 1.0}}, "isolated_home": true}),
                    json!({"job_id": "job_2", "state": "SUCCEEDED", "terminal": true, "node": "node-b"})
                ),
            };
            held.push((key, text.clone()));
            JobOutput { code: if text.contains("SUCCEEDED") { 0 } else { 130 }, text }
        }
        fn capacity(&self, _timeout: Duration) -> Option<Map<String, Value>> { None }
        fn post_notice(&self, _room: &str, _text: &str, _recipient: Option<&str>, _timeout: Duration) -> Option<String> { None }
    }

    fn run(first: &'static str, words: &[&str]) -> (Vec<Vec<String>>, JudgeSeen) {
        let argv: Vec<String> = ["env", "FAB_EXCLUDE_HOSTS=node-z", "fab", "test", "--repo", "/repo", "--key", "keeper-k"]
            .iter().chain(words).chain(&["--", "python3", "--key", "body"]).map(|w| (*w).to_owned()).collect();
        let part = super::super::plan::Part { needs: Vec::new(), host: String::new(), excluded: Vec::new(), one: String::new() };
        let req = PartRequest { part, modules: vec!["tests.fixture_a".into()], key: "keeper-k".into(), argv };
        let runner = Keyed { first, held: RefCell::default(), asked: RefCell::default() };
        let mut seen = JudgeSeen::default();
        execute_requests(&[req], &Conf::default(), &runner, &Walls::new(), 0.0, &PassAsk::default(), &BTreeSet::new(), &mut seen,
            Path::new("/nonexistent"), None);
        (runner.asked.into_inner(), seen)
    }

    fn key(argv: &[String]) -> &str { &argv[argv.iter().position(|w| w == "--key").unwrap() + 1] }

    #[test]
    fn a_cancelled_job_is_submitted_again_under_a_key_of_its_own_on_any_node() {
        let (asked, seen) = run("fab: job job_1 ACCEPTED\nfab: job job_1: CANCELLED node-a (cancelled before dispatch)\n", &[]);
        assert_eq!(asked.iter().map(|a| key(a)).collect::<Vec<_>>(), ["keeper-k", "keeper-k-resubmit"]);
        assert_eq!(asked[1][1], "FAB_EXCLUDE_HOSTS=node-z", "a lost client implicates no node");
        assert!(seen.unread.is_empty(), "the second job was read: {:?}", seen.unread);
    }

    #[test]
    fn a_job_that_ran_to_its_bound_is_retried_off_the_node_it_died_on() {
        const ENDED: &str = "fab: job job_1 ACCEPTED\nfab: job job_1: RUNNING node-a\nfab: job job_1: FAILED node-a (WALL_EXCEEDED)\n\
            {\"job_id\": \"job_1\", \"state\": \"FAILED\", \"terminal\": true, \"node\": \"node-a\"}\n";
        let (asked, seen) = run(ENDED, &[]);
        assert_eq!(asked.iter().map(|a| key(a)).collect::<Vec<_>>(), ["keeper-k", "keeper-k-retry"]);
        assert_eq!(asked[1][1], "FAB_EXCLUDE_HOSTS=node-a,node-z");
        assert!(asked[1].iter().any(|w| w == "--strict") && !asked[0].iter().any(|w| w == "--strict"), "{:?}", asked[1]);
        assert_eq!(asked[1][asked[1].len() - 4..], ["--", "python3", "--key", "body"], "the command is untouched");
        assert!(seen.unread.is_empty(), "{:?}", seen.unread);
    }

    #[test]
    fn a_job_not_proven_ended_is_reattached_and_a_pinned_one_is_never_moved() {
        let open = "fab: job job_1 ACCEPTED\nfab: job job_1: RUNNING node-a\n\nkeeper: OVERDUE job timed out after 60s\n";
        let (asked, seen) = run(open, &[]);
        assert_eq!(asked.iter().map(|a| key(a)).collect::<Vec<_>>(), ["keeper-k", "keeper-k"]);
        assert!(seen.unread.contains("tests.fixture_a"));
        let (asked, _) = run("fab: job job_1 ACCEPTED\nfab: job job_1: CANCELLED node-a (x)\n", &["--host", "node-a"]);
        assert_eq!(asked.len(), 1);
    }
}

#[cfg(test)]
mod watchdog_slow_x_tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::process::Command;

    struct SeqRunner {
        responses: RefCell<Vec<JobOutput>>,
        calls: RefCell<usize>,
    }

    impl SeqRunner {
        fn new(responses: Vec<JobOutput>) -> Self {
            Self { responses: RefCell::new(responses), calls: RefCell::new(0) }
        }
    }

    impl JobRunner for SeqRunner {
        fn run_job(&self, _argv: &[String], _timeout: Duration) -> JobOutput {
            *self.calls.borrow_mut() += 1;
            let mut q = self.responses.borrow_mut();
            if q.is_empty() {
                JobOutput { code: 0, text: String::new() }
            } else {
                q.remove(0)
            }
        }
        fn capacity(&self, _timeout: Duration) -> Option<Map<String, Value>> {
            None
        }
        fn post_notice(&self, _room: &str, _text: &str, _recipient: Option<&str>, _timeout: Duration) -> Option<String> {
            None
        }
    }

    fn temp_repo(tag: &str) -> (PathBuf, String) {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("keeper-wd-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        run_git(&["init", "-b", "main"]);
        std::fs::write(dir.join("tests/__init__.py"), "").unwrap();
        std::fs::write(dir.join("tests/fixture_a.py"), "import unittest\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-m", "fixture"]);
        let sha = run_git(&["rev-parse", "HEAD"]);
        (dir, sha)
    }

    fn job_res(job: &str, node: &str, red: &[&str], watchdog: &[&str], wall: f64) -> JobOutput {
        let payload = json!({
            "red": red,
            "unread": [],
            "module_red": [],
            "watchdog": watchdog,
            "walls": {"tests.fixture_a": wall},
            "isolated_home": true,
            "node": node,
        });
        JobOutput {
            code: if red.is_empty() { 0 } else { 1 },
            text: format!("fab: job {job} ACCEPTED\nfab: job {job}: SUCCEEDED {node}\nkeeper-result: {payload}\n"),
        }
    }

    /// gen3 9f5dea30a94e + 800161b019: a watchdog kill many times its recorded wall (`tasks.trunk_keeper.watchdog_slow_x`,
    /// default 5) that passes whole alone on another node is held unread (`ran_unread`, never red and never flaky) with
    /// the load-timeout diagnostic in `host_issues`, and `watchdog` never leaks into `to_map()`. Setting `0` disables the hold.
    #[test]
    fn a_watchdog_kill_under_load_that_passes_whole_elsewhere_is_held_not_red() {
        let (repo, sha) = temp_repo("held");
        let m = "tests.fixture_a";
        let groups = [(Vec::new(), vec![m.to_owned()])];
        let mut recorded = Walls::new();
        recorded.insert(m.to_owned(), 6.829);

        // Default (watchdog_slow_x = 5): 311.75 s vs 6.829 s (~46x) watchdog kill passing alone on node-2 is held unread.
        let conf_default = Conf::default();
        let runner = SeqRunner::new(vec![
            job_res("j1", "node-1", &[m], &[m], 311.75),
            job_res("j2", "node-2", &[], &[], 8.0),
        ]);
        let seen = judge_with(
            &repo,
            &sha,
            &groups,
            &conf_default,
            "judge",
            &runner,
            JudgeOpts { walls: Some(&recorded), now: 1000.0, ..JudgeOpts::default() },
        )
        .unwrap();
        assert!(seen.red.is_empty(), "held timeout under load must not be red: {:?}", seen.red);
        assert!(seen.flaky.is_empty(), "held timeout under load must not be flaky: {:?}", seen.flaky);
        assert!(seen.unread.contains(m), "must be held unread: {:?}", seen.unread);
        assert!(seen.ran_unread.contains(m), "must be marked ran_unread to be read again: {:?}", seen.ran_unread);
        let issue = seen.host_issues.get(m).expect("host_issues must record timeout under load");
        assert!(issue.contains("timeout under load, not a code red"), "issue={issue}");
        assert!(issue.contains("46x its recorded wall"), "issue={issue}");
        assert!(!seen.to_map().contains_key("watchdog"), "watchdog set must stay out of verdict record");
        // Raw run, one alone confirm, and the held module's reading again (no reading here: held still).
        assert_eq!(*runner.calls.borrow(), 3, "raw run + one alone confirm + the reading again");

        // Disabled (watchdog_slow_x = 0): NOT held unread.
        let off_doc: Map<String, Value> = [("tasks.trunk_keeper.watchdog_slow_x".to_owned(), json!(0))].into_iter().collect();
        let conf_off = Conf::from_doc(&off_doc, 0.0);
        let runner_off = SeqRunner::new(vec![
            job_res("j3", "node-1", &[m], &[m], 311.75),
            job_res("j4", "node-2", &[], &[], 8.0),
        ]);
        let seen_off = judge_with(
            &repo,
            &sha,
            &groups,
            &conf_off,
            "judge",
            &runner_off,
            JudgeOpts { walls: Some(&recorded), now: 1000.0, ..JudgeOpts::default() },
        )
        .unwrap();
        assert!(!seen_off.unread.contains(m), "watchdog_slow_x=0 must not hold module unread: {:?}", seen_off.unread);

        let _ = std::fs::remove_dir_all(&repo);
    }

    /// gen3 800161b019 (`reread_unread` after the hold): a module held as a timeout under load is read again in the same
    /// pass, raw then alone as its first reading was, never left unread for the next pass. A reading again that passes
    /// reads it green, its first raw red noted flaky; one that dies at its watchdog again stays held, named, and is read
    /// no third time.
    #[test]
    fn a_module_held_as_a_timeout_under_load_is_read_again_in_the_same_pass() {
        let (repo, sha) = temp_repo("again");
        let m = "tests.fixture_a";
        let groups = [(Vec::new(), vec![m.to_owned()])];
        let mut recorded = Walls::new();
        recorded.insert(m.to_owned(), 6.829);
        let conf = Conf::default();

        let runner = SeqRunner::new(vec![
            job_res("j1", "node-1", &[m], &[m], 311.75),
            job_res("j2", "node-2", &[], &[], 8.0),
            job_res("j3", "node-3", &[], &[], 7.0),
        ]);
        let seen = judge_with(&repo, &sha, &groups, &conf, "judge", &runner, JudgeOpts { walls: Some(&recorded), now: 1000.0, ..JudgeOpts::default() })
            .unwrap();
        assert_eq!(*runner.calls.borrow(), 3, "raw run, alone confirm, and the held module's reading again");
        assert!(!seen.unread.contains(m), "read again green, it is read: {:?}", seen.unread);
        assert!(!seen.ran_unread.contains(m), "{:?}", seen.ran_unread);
        assert!(seen.red.is_empty(), "never red on the one reading: {:?}", seen.red);
        assert!(seen.flaky.contains(m), "its first raw red is noted, never dropped silently: {:?}", seen.flaky);
        assert!(!seen.host_issues.contains_key(m), "{:?}", seen.host_issues);

        let again = SeqRunner::new(vec![
            job_res("j1", "node-1", &[m], &[m], 311.75),
            job_res("j2", "node-2", &[], &[], 8.0),
            job_res("j3", "node-3", &[m], &[m], 309.0),
            job_res("j4", "node-1", &[], &[], 8.0),
        ]);
        let held = judge_with(&repo, &sha, &groups, &conf, "judge", &again, JudgeOpts { walls: Some(&recorded), now: 1000.0, ..JudgeOpts::default() })
            .unwrap();
        assert_eq!(*again.calls.borrow(), 4, "a reading again that times out again is not read a third time");
        assert!(held.unread.contains(m), "still held unread: {:?}", held.unread);
        assert!(held.red.is_empty() && held.flaky.is_empty(), "{:?} {:?}", held.red, held.flaky);
        assert!(held.host_issues.get(m).is_some_and(|w| w.contains("timeout under load")), "{:?}", held.host_issues);
        let _ = std::fs::remove_dir_all(&repo);
    }

    /// gen3 9f5dea30a94e + 800161b019: the hold is narrow — near its recorded wall, with no recorded wall, reproduced alone,
    /// or a named assertion red (even with watchdog set) are NOT held as timeouts under load.
    #[test]
    fn a_watchdog_hold_needs_the_slow_wall_the_pass_and_a_watchdog() {
        let (repo, sha) = temp_repo("narrow");
        let m = "tests.fixture_a";
        let a = "tests.fixture_a.Case.test_a";
        let groups = [(Vec::new(), vec![m.to_owned()])];
        let mut recorded = Walls::new();
        recorded.insert(m.to_owned(), 6.829);
        let empty = Walls::new();
        let conf = Conf::default();

        // 1. Near its recorded wall (20s < 5 * 6.829s): not held unread.
        let r1 = SeqRunner::new(vec![
            job_res("j1", "node-1", &[m], &[m], 20.0),
            job_res("j2", "node-2", &[], &[], 7.0),
        ]);
        let s1 = judge_with(&repo, &sha, &groups, &conf, "judge", &r1, JudgeOpts { walls: Some(&recorded), now: 1000.0, ..JudgeOpts::default() }).unwrap();
        assert!(!s1.unread.contains(m), "near recorded wall must not be held unread");

        // 2. No recorded wall: not held unread.
        let r2 = SeqRunner::new(vec![
            job_res("j3", "node-1", &[m], &[m], 311.75),
            job_res("j4", "node-2", &[], &[], 8.0),
        ]);
        let s2 = judge_with(&repo, &sha, &groups, &conf, "judge", &r2, JudgeOpts { walls: Some(&empty), now: 1000.0, ..JudgeOpts::default() }).unwrap();
        assert!(!s2.unread.contains(m), "no recorded wall must not be held unread");

        // 3. Reproduced alone: stays red, not held unread.
        let r3 = SeqRunner::new(vec![
            job_res("j5", "node-1", &[m], &[m], 311.75),
            job_res("j6", "node-2", &[m], &[m], 305.0),
        ]);
        let s3 = judge_with(&repo, &sha, &groups, &conf, "judge", &r3, JudgeOpts { walls: Some(&recorded), now: 1000.0, ..JudgeOpts::default() }).unwrap();
        assert!(s3.red.contains(m), "reproduced watchdog must stay red");
        assert!(!s3.unread.contains(m), "reproduced watchdog must not be held unread");

        // 4. Named assertion red that passed elsewhere (even if watchdog flagged): not held unread.
        let r4 = SeqRunner::new(vec![
            job_res("j7", "node-1", &[a], &[m], 311.75),
            job_res("j8", "node-2", &[], &[], 8.0),
        ]);
        let s4 = judge_with(&repo, &sha, &groups, &conf, "judge", &r4, JudgeOpts { walls: Some(&recorded), now: 1000.0, ..JudgeOpts::default() }).unwrap();
        assert!(!s4.unread.contains(m), "assertion red is never a timeout under load");

        let _ = std::fs::remove_dir_all(&repo);
    }
}
