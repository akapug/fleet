//! Push-tests node selection, same-pair kept-verdict short-circuit, direct one-edge slow bypass,
//! and declared dynamic load edges (gen3 `bc5366ccde05`, `68ac4ba179e0`, `007711f0a674`,
//! `2013b22e0f10`, `0136448bd0dc`, `f50847b47493`).

use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// gen3 `pushtests.py` SELECTION_SHARE (0.5) and SELECT_JOB_SHARE (0.5).
pub const SELECTION_SHARE: f64 = 0.5;
pub const SELECT_JOB_SHARE: f64 = 0.5;
/// gen3 `push.tests_select_job_wait_s` default (180 s).
pub const SELECT_JOB_WAIT_DEFAULT_S: f64 = 180.0;
/// gen3 `6bb5c6edd739` `SELECT_SCRATCH_KEY` and default (1 GiB).
pub const SELECT_SCRATCH_KEY: &str = "push.tests_select_job_scratch_gb";
pub const SELECT_SCRATCH_DEFAULT_GB: f64 = 1.0;
/// gen3 `d2a23fbd3dc3` `RETRY_SIBLING_LIMIT_KEY` and defaults (default 2, max 4).
pub const RETRY_SIBLING_LIMIT_KEY: &str = "push.tests_retry_sibling_limit";
pub const RETRY_SIBLING_LIMIT_DEFAULT: usize = 2;
pub const RETRY_SIBLING_LIMIT_MAX: usize = 4;
/// gen3 `selection.py::MARK`: prefix of the selection job's JSON answer line on stdout.
pub const SELECT_MARK: &str = "FLEET_PUSH_SELECT ";
/// gen3 `SelectionUnanswered.code`.
pub const SELECT_JOB_UNANSWERED: &str = "SELECT_JOB_UNANSWERED";
/// gen3 `pushtests.py` PAST_BUDGET marker.
pub const PAST_BUDGET: &str = "past budget";
const SLOW_UNFINISHED_SHARE: f64 = 0.8;

/// Maximum seconds a push-tests pass waits for the node's selection job:
/// `min(left, max(left * SELECTION_SHARE * SELECT_JOB_SHARE, push.tests_select_job_wait_s))`.
pub fn select_job_timeout(left_s: f64, wait_s: f64) -> f64 {
    let left = left_s.max(0.0);
    left.min((left * SELECTION_SHARE * SELECT_JOB_SHARE).max(wait_s))
}

fn format_scratch_gb(gb: f64) -> String {
    let mut text = format!("{gb:.3}");
    while text.contains('.') && text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

/// Build the `--serves` map for a selection job (`land=<base>..<head>`, optional `blocks`).
pub fn select_serves_map(base: &str, head: &str, blocks: Option<&str>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if !base.is_empty() && !head.is_empty() {
        out.insert("land".to_owned(), format!("{base}..{head}"));
    }
    if let Some(b) = blocks.filter(|s| !s.is_empty()) {
        out.insert("blocks".to_owned(), b.to_owned());
    }
    out
}

/// gen3 `6bb5c6edd739` (`pushtests.py::select_job_words`): the selection job's class flags before `--`:
/// fresh push-proof `--key`, `--cores-max 1`, `--serves ...`, optional `--priority` (omitted when None or
/// `"default"`), optional `--scratch-gb` (omitted when `<= 0`), and NEVER `--min-core-speed`.
pub fn select_job_words(
    prefix: &str,
    priority: Option<&str>,
    serves: &BTreeMap<String, String>,
    scratch_gb: f64,
) -> Vec<String> {
    let norm_prefix = if (2..=96).contains(&prefix.len()) && prefix.ends_with('-') {
        prefix
    } else {
        "push-proof-"
    };
    let nonce = fleetd_infra::crypto::random_bytes::<16>().unwrap_or_else(|_| {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        n.to_le_bytes()
    });
    let mut words = vec![
        "--key".to_owned(),
        format!("{norm_prefix}{}", fleetd_infra::crypto::hex_encode(&nonce)),
        "--cores-max".to_owned(),
        "1".to_owned(),
    ];
    for (k, v) in serves {
        if !k.is_empty() && !v.is_empty() {
            words.push("--serves".to_owned());
            words.push(format!("{k}={v}"));
        }
    }
    if let Some(prio) = priority.filter(|p| !p.is_empty() && *p != "default") {
        words.push("--priority".to_owned());
        words.push(prio.to_owned());
    }
    if scratch_gb.is_finite() && scratch_gb > 0.0 {
        words.push("--scratch-gb".to_owned());
        words.push(format_scratch_gb(scratch_gb));
    }
    words
}

/// gen3 `4bfab6fc2547` (`selection.py::RUNNING`): true when a stderr line announces that fabd gave the
/// selection job a node and started running it.
pub fn is_selection_running_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("fab-run: node admission acquired") {
        return true;
    }
    let Some(rest) = trimmed.strip_prefix("fab: job ") else {
        return false;
    };
    let Some((id, after_id)) = rest.split_once(": ") else {
        return false;
    };
    if id.is_empty() || id.bytes().any(|b| b.is_ascii_whitespace()) {
        return false;
    }
    match after_id.strip_prefix("RUNNING") {
        Some("") => true,
        Some(tail) => tail.as_bytes().first().is_some_and(|b| !(b.is_ascii_alphanumeric() || *b == b'_')),
        None => false,
    }
}

/// gen3 `4bfab6fc2547` (`selection.py::job`): run a selection job command with two clocks.
/// - `timeout`: answer wall counted from the client's `RUNNING` stderr line (or from start when `queue` is `None`).
/// - `queue`: when `Some`, whole allowance from entry bounding both node wait and run together.
///
/// Returns the parsed JSON object from the last `SELECT_MARK` stdout line, or a distinct refusal reason
/// naming `"was given no node in N s (its whole allowance)"` vs `"gave no answer in N s RUNNING"`.
pub fn selection_job(
    argv: &[String],
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
    timeout: Duration,
    queue: Option<Duration>,
    drain: Duration,
) -> Result<Value, String> {
    let Some((prog, rest)) = argv.split_first() else {
        return Err("no fab client".to_owned());
    };
    if prog.trim().is_empty() {
        return Err("no fab client".to_owned());
    }
    if timeout.is_zero() {
        return Err("no budget left for a node job".to_owned());
    }
    let entered = Instant::now();
    let whole = queue.map_or(timeout, |q| timeout.max(q));
    let deadline = entered + whole;

    let mut cmd = Command::new(prog);
    cmd.args(rest)
        .current_dir(cwd)
        .env_remove("FAB_EXPECT_S")
        .env_remove("FAB_REPLACE_X")
        .env("FAB_CANCEL_ON_EXIT", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    for (k, v) in extra_env {
        if k != "FAB_EXPECT_S" && k != "FAB_REPLACE_X" {
            cmd.env(k, v);
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("the job did not start ({e})"))?;
    let mut child_out = child.stdout.take().ok_or_else(|| "selection job missing stdout".to_owned())?;
    let child_err = child.stderr.take().ok_or_else(|| "selection job missing stderr".to_owned())?;

    let running_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let running_writer = Arc::clone(&running_at);

    let out_handle = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        let _ = child_out.read_to_end(&mut buf);
        buf
    });
    let err_handle = std::thread::spawn(move || -> Vec<u8> {
        let mut reader = BufReader::new(child_err);
        let mut all = Vec::new();
        let mut line_buf = Vec::new();
        loop {
            line_buf.clear();
            match reader.read_until(b'\n', &mut line_buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let already = running_writer.lock().map(|g| g.is_some()).unwrap_or(true);
                    if !already {
                        let text = String::from_utf8_lossy(&line_buf);
                        if is_selection_running_line(&text) {
                            if let Ok(mut g) = running_writer.lock() {
                                if g.is_none() {
                                    *g = Some(Instant::now());
                                }
                            }
                        }
                    }
                    all.extend_from_slice(&line_buf);
                }
            }
        }
        all
    });

    let until = || -> Instant {
        if queue.is_none() {
            return deadline;
        }
        match running_at.lock().ok().and_then(|g| *g) {
            None => deadline,
            Some(started) => (started + timeout).min(deadline),
        }
    };

    let mut status = None;
    loop {
        match child.try_wait() {
            Ok(Some(st)) => {
                status = Some(st);
                break;
            }
            Ok(None) => {
                let now = Instant::now();
                let bound = until();
                if now >= bound {
                    break;
                }
                let step = bound.saturating_duration_since(now).min(Duration::from_millis(20));
                std::thread::sleep(step);
            }
            Err(_) => break,
        }
    }

    if status.is_none() {
        let _ = fleetd_infra::isolation::kill_process_group(child.id());
        let stop_deadline = Instant::now() + drain.max(Duration::from_millis(100));
        while Instant::now() < stop_deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.wait();
        let _ = out_handle.join();
        let _ = err_handle.join();
        let saw_running = running_at.lock().ok().and_then(|g| *g).is_some();
        if queue.is_some() && !saw_running {
            return Err(format!(
                "the job was given no node in {} s (its whole allowance)",
                whole.as_secs()
            ));
        }
        let suffix = if queue.is_some() { " RUNNING" } else { "" };
        return Err(format!(
            "the job gave no answer in {} s{suffix}",
            timeout.as_secs()
        ));
    }

    let out_bytes = out_handle.join().unwrap_or_default();
    let err_bytes = err_handle.join().unwrap_or_default();
    let out_text = String::from_utf8_lossy(&out_bytes);
    let err_text = String::from_utf8_lossy(&err_bytes);
    let code = status.and_then(|s| s.code()).unwrap_or(-1);
    let mark_line = out_text
        .lines()
        .filter_map(|l| l.strip_prefix(SELECT_MARK))
        .next_back();
    let Some(payload) = mark_line else {
        let tail: String = err_text.trim().chars().rev().take(300).collect::<String>().chars().rev().collect();
        return Err(format!("the job exited {code} with no answer ({tail})"));
    };
    if code != 0 {
        let tail: String = err_text.trim().chars().rev().take(300).collect::<String>().chars().rev().collect();
        return Err(format!("the job exited {code} with no answer ({tail})"));
    }
    serde_json::from_str::<Value>(payload)
        .map_err(|e| format!("the selection job wrote unreadable json: {e}"))
}

/// One rerun plan answer priced by `cheapest_retry` (gen3 `d2a23fbd3dc3`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RerunPlanAnswer {
    pub modules: Vec<String>,
    pub unknown: Vec<String>,
    /// Per-module reasons (e.g. `["pair"]`, `["new"]`, `["red"]`) used by `retry_linked_modules`.
    pub by: BTreeMap<String, Vec<String>>,
}

impl RerunPlanAnswer {
    pub fn is_known(&self) -> bool {
        self.unknown.is_empty()
    }
}

/// gen3 `d2a23fbd3dc3` (`selection.py::retry_plans`): price optional sibling rerun plans within `budget`,
/// keeping indices aligned (`None` on a failed read) and stopping cleanly when `budget` expires so the
/// required ordinary proof is never lost.
pub fn retry_plans<T, F>(specs: &[T], budget: Duration, mut eval: F) -> Vec<Option<RerunPlanAnswer>>
where
    F: FnMut(&T) -> Result<RerunPlanAnswer, String>,
{
    let mut answers = Vec::new();
    if specs.is_empty() || budget.is_zero() {
        return answers;
    }
    let started = Instant::now();
    for spec in specs {
        if started.elapsed() >= budget {
            break;
        }
        match eval(spec) {
            Ok(ans) => answers.push(Some(ans)),
            Err(_) => answers.push(None),
        }
    }
    answers
}

/// Apply the linked-audit filter to a rerun plan for pricing (gen3 `pushtests.py::retry_linked`):
/// a tree audit in `audits` whose only reason is main's incoming commits (`"pair"`/`"pair_edges"`) and
/// that `reused_ran` already ran green is left to the keeper and excluded from the retry's module count.
pub fn retry_linked_modules(
    plan: &RerunPlanAnswer,
    audits: &BTreeSet<String>,
    reused_ran: &BTreeSet<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    for m in &plan.modules {
        if audits.contains(m) && reused_ran.contains(m) {
            let main_only = plan.by.get(m).is_some_and(|reasons| {
                !reasons.is_empty()
                    && reasons.iter().all(|r| r == "pair" || r == "pair_edges" || r == "main")
            });
            if main_only {
                continue;
            }
        }
        out.push(m.clone());
    }
    out.sort();
    out.dedup();
    out
}

/// gen3 `d2a23fbd3dc3` (`pushtests.py::cheapest_retry`): pick the strictly cheapest known sibling plan
/// over `original` under the active `linked` audit policy. An unknown plan never beats a known plan,
/// comparing proofs cannot rescue an unknown required selection, and ties keep the earlier (newer) choice.
pub fn cheapest_retry<'a, D>(
    original_ran: &BTreeSet<String>,
    plan: &RerunPlanAnswer,
    alternatives: &'a [(D, BTreeSet<String>, Option<RerunPlanAnswer>)],
    audits: &BTreeSet<String>,
    linked: bool,
) -> Option<(&'a D, &'a RerunPlanAnswer, usize)> {
    if !plan.is_known() {
        return None;
    }
    let price = |ran: &BTreeSet<String>, ans: &RerunPlanAnswer| -> usize {
        if linked {
            retry_linked_modules(ans, audits, ran).len()
        } else {
            ans.modules.len()
        }
    };
    let mut best = price(original_ran, plan);
    let mut chosen: Option<(&'a D, &'a RerunPlanAnswer, usize)> = None;
    for (doc, ran, maybe_ans) in alternatives {
        let Some(ans) = maybe_ans.as_ref().filter(|a| a.is_known()) else {
            continue;
        };
        let amount = price(ran, ans);
        if amount < best {
            best = amount;
            chosen = Some((doc, ans, amount));
        }
    }
    chosen
}

/// Outcome of resolving a push's selection under `push.tests_select_job`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeSelectionOutcome {
    Selected { modules: Vec<String>, notes: Vec<String> },
    Failed { code: String, hold_land: bool, plain_unchecked: bool, notes: Vec<String> },
}

/// Resolve selection with `push.tests_select_job`. When enabled, a missing/failed node answer NEVER
/// falls back to the hub: a land is held and a plain push is left unchecked (`SELECT_JOB_UNANSWERED`).
pub fn resolve_node_selection<F: FnOnce() -> Vec<String>>(select_job_on: bool, land: bool, node_answer: Option<Vec<String>>, node_why: &str, elapsed_s: f64, hub_select: F) -> NodeSelectionOutcome {
    if !select_job_on { return NodeSelectionOutcome::Selected { modules: hub_select(), notes: Vec::new() }; }
    match node_answer {
        Some(modules) => NodeSelectionOutcome::Selected {
            modules,
            notes: vec![format!("SELECTION ON A NODE: one fab job answered this pass's selection {elapsed_s:.1} s after dispatch (push.tests_select_job)")],
        },
        None => NodeSelectionOutcome::Failed {
            code: SELECT_JOB_UNANSWERED.to_owned(), hold_land: land, plain_unchecked: !land,
            notes: vec![format!("SELECTION NOT MADE: {node_why}, {elapsed_s:.1} s after dispatch; the hub selects nothing in its place (push.tests_select_job, push.tests_select_job_wait_s)")],
        },
    }
}

/// Result of evaluating whether a lane's prior receipts cover modules of a merge push.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaneCoverResult { pub covered: BTreeSet<String>, pub said: Vec<String> }

fn short12(s: &str) -> &str {
    &s[..s.char_indices().nth(12).map_or(s.len(), |(i, _)| i)]
}

/// gen3 `68ac4ba179e0` (`pushtests.py` `lane_cover`): when `on_hub` is false (`push.tests_select_job`
/// on) and the node job gave no merge-rerun answer for `commit`, the hub never computes `rerun_plan`;
/// the receipt is not taken and its modules run.
pub fn lane_cover<F: FnOnce() -> BTreeSet<String>>(on_hub: bool, commit: &str, receipt_modules: &BTreeSet<String>, node_rerun: Option<&BTreeSet<String>>, hub_rerun: F) -> LaneCoverResult {
    let rerun = match node_rerun {
        Some(mods) => mods.clone(),
        None if !on_hub => {
            return LaneCoverResult {
                covered: BTreeSet::new(),
                said: vec![format!(
                    "the node job gave no answer for the merge of main's pair set for {} (push.tests_select_job), and the hub selects nothing for a lane receipt: its modules run",
                    short12(commit)
                )],
            };
        }
        None => hub_rerun(),
    };
    LaneCoverResult { covered: receipt_modules.difference(&rerun).cloned().collect(), said: Vec::new() }
}

/// A kept proof verdict recorded for `(base, head)` (gen3 `007711f0a674`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeptVerdictRecord {
    pub base: String,
    pub head: String,
    pub moved: bool,
    pub modules: Vec<String>,
    pub reds: Vec<String>,
    pub flaky: Vec<String>,
    pub unjudged: Vec<String>,
    pub scoped: Vec<String>,
}

/// Short-circuit answer when a pass matches the exact `(base, head)` pair a kept verdict judged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SamePairAnswer {
    pub selected: usize,
    pub rerun: usize,
    pub rerun_mode: String,
    pub notes: Vec<String>,
}

/// gen3 `007711f0a674`: an exact `(base, head)` match against a kept verdict answers directly with
/// no selection job, unless a policy move (`moved`) or the land all-since opt-out (`!reuse_clean_merge`)
/// requires re-selecting.
pub fn same_pair_verdict(
    reused: Option<&KeptVerdictRecord>,
    base: &str,
    head: &str,
    land: bool,
    reuse_clean_merge: bool,
) -> Option<SamePairAnswer> {
    let kept = reused?;
    if kept.base != base || kept.head != head || kept.moved || (land && !reuse_clean_merge) {
        return None;
    }
    let held: BTreeSet<&str> = kept
        .modules
        .iter()
        .chain(&kept.reds)
        .chain(&kept.flaky)
        .chain(&kept.unjudged)
        .chain(&kept.scoped)
        .map(String::as_str)
        .collect();
    let count = held.len();
    let b12 = short12(base);
    let h12 = short12(head);
    Some(SamePairAnswer {
        selected: count,
        rerun: 0,
        rerun_mode: "same pair".to_owned(),
        notes: vec![
            format!("SAME PAIR: kept verdict of {b12}..{h12} stands; no selection job dispatched"),
            format!("SINCE TESTED {b12}..{h12}: 0 of {count} selected modules rerun (same pair; 0 paths the merge made new)"),
            format!("PASS: the tested run of {b12}..{h12} stands for this merge: nothing it made new reaches a selected test"),
        ],
    })
}

/// One host-seconds memo row (`push-tests-seconds.json`).
#[derive(Clone, Debug, PartialEq)]
pub struct MemoRow {
    pub s: f64,
    pub done: bool,
    pub at: f64,
    pub wall: Option<f64>,
}

fn fresh_memo(row: &MemoRow, max_age: f64, now: f64) -> bool {
    row.s.is_finite() && row.s >= 0.0 && (now - row.at) <= max_age
}

/// gen3 `2013b22e0f10` (`pushtests.py` `fit_budget`): modules left to the keeper to fit `wall * slots`.
/// Modules in `direct` (one edge from the change) skip both slow rules (unfinished & over-cap),
/// running as their pieces while still counting against room.
#[allow(clippy::too_many_arguments)]
pub fn fit_budget(
    memo: &BTreeMap<String, MemoRow>,
    protected: &[String],
    candidates: &[String],
    wall: f64,
    slots: usize,
    cap: f64,
    max_age: f64,
    now: f64,
    direct: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    let limit = if cap > 0.0 { cap } else { wall };
    let room = wall.max(0.0) * (slots.max(1) as f64);
    let seen_of = |m: &str| memo.get(m).filter(|r| fresh_memo(r, max_age, now));
    let work = |m: &str| seen_of(m).filter(|r| r.done).map(|r| r.s);
    let finished: Vec<f64> = protected
        .iter()
        .chain(candidates.iter())
        .filter_map(|m| work(m))
        .collect();
    let mean = (!finished.is_empty()).then(|| finished.iter().sum::<f64>() / finished.len() as f64);
    let mut used: f64 = match mean {
        Some(avg) => protected.iter().map(|m| work(m).unwrap_or(avg)).sum(),
        None => 0.0,
    };
    let mut out = BTreeMap::new();
    for module in candidates {
        let seen = seen_of(module);
        if !direct.contains(module) {
            if let Some(row) = seen {
                let ref_wall = row.wall.map_or(wall, |w| wall.min(w));
                if !row.done && row.s >= SLOW_UNFINISHED_SHARE * ref_wall {
                    out.insert(
                        module.clone(),
                        format!("unfinished after {} s last time", row.s as i64),
                    );
                    continue;
                }
                if row.done && row.s > limit {
                    out.insert(
                        module.clone(),
                        format!("took {} s last time, over {} s", row.s as i64, limit as i64),
                    );
                    continue;
                }
            }
        }
        if let Some(avg) = mean {
            let took = work(module).unwrap_or(avg);
            if used + took > room {
                out.insert(module.clone(), PAST_BUDGET.to_owned());
                continue;
            }
            used += took;
        }
    }
    out
}

/// gen3 `2013b22e0f10` (`pushtests.py` `budget_order`): mandatory (`named`) tier 0, one-edge `direct`
/// tier 1, other wider readers tier 2, domain selectors tier 3; cheapest fresh memo first within tier.
pub fn budget_order(
    candidates: &[String],
    named: &BTreeMap<String, String>,
    wider: &BTreeMap<String, String>,
    memo: &BTreeMap<String, MemoRow>,
    max_age: f64,
    now: f64,
    direct: &BTreeSet<String>,
) -> Vec<String> {
    let mut out = candidates.to_vec();
    out.sort_by(|a, b| {
        let key = |m: &String| {
            let why = named.get(m).or_else(|| wider.get(m)).map(String::as_str).unwrap_or("");
            let tier: u8 = if named.contains_key(m) {
                0
            } else if direct.contains(m) {
                1
            } else if why.starts_with("domain in ") {
                3
            } else {
                2
            };
            let fresh = memo.get(m).filter(|r| r.done && fresh_memo(r, max_age, now));
            let (unmeasured, secs) = match fresh {
                Some(r) => (0u8, r.s),
                None => (1u8, f64::INFINITY),
            };
            (tier, unmeasured, secs.to_bits())
        };
        key(a).cmp(&key(b)).then_with(|| a.cmp(b))
    });
    out
}

/// Result of running budget fitting with direct one-edge slow bypass (`2013b22e0f10` + `0136448bd0dc`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectBudgetPlan {
    pub left: BTreeMap<String, String>,
    pub direct_slow_run: Vec<String>,
    pub notes: Vec<String>,
    pub decision: BTreeMap<String, Value>,
}

/// Apply `budget_order` + `fit_budget` with direct one-edge bypass. Slow direct modules that survive
/// ride the human note (`RUN, ONE EDGE FROM THE CHANGE`), NEVER a new signed `decision` key (`0136448bd0dc`).
#[allow(clippy::too_many_arguments)]
pub fn plan_budget_with_direct(
    order: &[String],
    protected: &BTreeSet<String>,
    named: &BTreeMap<String, String>,
    wider: &BTreeMap<String, String>,
    direct_candidates: &BTreeSet<String>,
    memo: &BTreeMap<String, MemoRow>,
    wall: f64,
    slots: usize,
    cap: f64,
    max_age: f64,
    now: f64,
) -> DirectBudgetPlan {
    let prot_list: Vec<String> = order.iter().filter(|m| protected.contains(*m)).cloned().collect();
    let rest: Vec<String> = order.iter().filter(|m| !protected.contains(*m)).cloned().collect();
    let direct: BTreeSet<String> = direct_candidates
        .iter()
        .filter(|m| order.contains(*m) && !protected.contains(*m))
        .cloned()
        .collect();
    let empty = BTreeSet::new();
    let mut pieces: Vec<String> = direct
        .iter()
        .filter(|m| {
            !fit_budget(memo, &[], std::slice::from_ref(m), wall, 1, cap, max_age, now, &empty)
                .is_empty()
        })
        .cloned()
        .collect();
    let ordered = budget_order(&rest, named, wider, memo, max_age, now, &direct);
    let left = fit_budget(memo, &prot_list, &ordered, wall, slots, cap, max_age, now, &direct);
    pieces.retain(|m| !left.contains_key(m));
    pieces.sort();
    let mut notes = Vec::new();
    if !pieces.is_empty() {
        notes.push(format!(
            "RUN, ONE EDGE FROM THE CHANGE (never left for being slow; a slow one runs as its pieces, push.tests_shard_over_s): {}",
            pieces.join(" ")
        ));
    }
    DirectBudgetPlan {
        left,
        direct_slow_run: pieces,
        notes,
        decision: BTreeMap::new(),
    }
}

/// Selection import traversal mode (gen3 `land/checks/select.py`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportMode {
    OneLevel,
    TwoLevel,
    Closure,
}

/// Selected test modules, one-edge `direct` modules, and selection reasons.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectionPick {
    pub modules: Vec<String>,
    pub direct: Vec<String>,
    pub why: BTreeMap<String, String>,
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let (p, t) = (pattern.as_bytes(), text.as_bytes());
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// gen3 `f50847b47493` (`select.py` `declared_loads`): resolve each loader's glob patterns against
/// `known_names` once per pick.
pub fn declared_loads(
    declared: &BTreeMap<String, Vec<String>>,
    known_names: &BTreeSet<String>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut out = BTreeMap::new();
    for (loader, patterns) in declared {
        if patterns.is_empty() {
            continue;
        }
        let got: BTreeSet<String> = known_names
            .iter()
            .filter(|name| patterns.iter().any(|pat| glob_match(pat, name)))
            .cloned()
            .collect();
        if !got.is_empty() {
            out.insert(loader.clone(), got);
        }
    }
    out
}

fn local_prefixes(dotted: &str, known: &BTreeSet<String>) -> BTreeSet<String> {
    let parts: Vec<&str> = dotted.split('.').collect();
    (1..=parts.len())
        .map(|i| parts[..i].join("."))
        .filter(|prefix| known.contains(prefix))
        .collect()
}

/// gen3 `f50847b47493` + `2013b22e0f10`: one unified edge function (static imports + declared
/// dynamic loads) drives `one-level`, `two-level`, and `closure` selection and computes `direct`.
pub fn select_modules(
    mode: ImportMode,
    tests: &BTreeSet<String>,
    known: &BTreeSet<String>,
    static_imports: &BTreeMap<String, BTreeSet<String>>,
    parents: &BTreeMap<String, BTreeSet<String>>,
    declared: &BTreeMap<String, Vec<String>>,
    changed_modules: &BTreeSet<String>,
) -> SelectionPick {
    let loads_raw = declared_loads(declared, known);
    let mut all_edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for name in known.iter().chain(tests.iter()) {
        let mut deps = BTreeSet::new();
        if let Some(imps) = static_imports.get(name) {
            for imp in imps {
                deps.extend(local_prefixes(imp, known));
            }
        }
        if let Some(targets) = loads_raw.get(name) {
            for target in targets {
                deps.extend(local_prefixes(target, known));
            }
        }
        if !deps.is_empty() {
            all_edges.insert(name.clone(), deps);
        }
    }
    let edges_of = |m: &str| all_edges.get(m);

    let mut selected = BTreeSet::new();
    let mut why = BTreeMap::new();
    match mode {
        ImportMode::OneLevel | ImportMode::TwoLevel => {
            for test in tests {
                if changed_modules.contains(test) {
                    selected.insert(test.clone());
                    why.insert(test.clone(), "touched".to_owned());
                    continue;
                }
                let Some(own) = edges_of(test) else {
                    continue;
                };
                if let Some(hit) = own.iter().find(|d| changed_modules.contains(*d)) {
                    selected.insert(test.clone());
                    why.insert(test.clone(), format!("imports {hit}"));
                    continue;
                }
                if mode == ImportMode::TwoLevel {
                    for dep in own {
                        if let Some(second) = edges_of(dep) {
                            if let Some(hit) = second.iter().find(|d| changed_modules.contains(*d)) {
                                selected.insert(test.clone());
                                why.insert(
                                    test.clone(),
                                    format!("imports its subject {dep}, which imports {hit}"),
                                );
                                break;
                            }
                        }
                    }
                }
            }
        }
        ImportMode::Closure => {
            let mut rev: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for (src, deps) in &all_edges {
                for dep in deps {
                    rev.entry(dep.clone()).or_default().insert(src.clone());
                }
            }
            let mut visited: BTreeSet<String> = changed_modules.clone();
            let mut queue: VecDeque<String> = changed_modules.iter().cloned().collect();
            while let Some(cur) = queue.pop_front() {
                if tests.contains(&cur) {
                    selected.insert(cur.clone());
                    why.entry(cur.clone())
                        .or_insert_with(|| "reachable in closure".to_owned());
                }
                if let Some(importers) = rev.get(&cur) {
                    for imp in importers {
                        if visited.insert(imp.clone()) {
                            queue.push_back(imp.clone());
                        }
                    }
                }
            }
        }
    }

    let direct: Vec<String> = selected
        .iter()
        .filter(|m| {
            changed_modules.contains(*m)
                || edges_of(m).is_some_and(|e| e.iter().any(|d| changed_modules.contains(d)))
                || parents.get(*m).is_some_and(|ps| {
                    ps.iter()
                        .any(|p| edges_of(p).is_some_and(|e| e.iter().any(|d| changed_modules.contains(d))))
                })
        })
        .cloned()
        .collect();

    SelectionPick {
        modules: selected.into_iter().collect(),
        direct,
        why,
    }
}

/// Inputs for gen3 `e72ebc07cfef` + `91eb7556d9` Go/Rust build-reach selection in `push-hook select`.
pub struct BuildReachInput<'a> {
    pub changed: &'a [String],
    pub modules: &'a BTreeMap<String, String>,
    pub texts: &'a BTreeMap<String, String>,
    pub go_roots: &'a [String],
    pub crate_inputs: &'a BTreeMap<String, Vec<String>>,
}

/// Merge Go and Rust build-reach hits (`e72ebc07cfef`) into a `select_modules` pick so `push-hook select`
/// carries them through `selected`, `direct`, `why`, and downstream budget planning.
pub fn extend_with_build_reach(
    pick: &mut SelectionPick,
    tests: &BTreeSet<String>,
    input: &BuildReachInput<'_>,
) {
    if input.changed.is_empty() || input.modules.is_empty() || input.texts.is_empty() {
        return;
    }
    let mut selected: BTreeSet<String> = pick.modules.iter().cloned().collect();
    let mut direct: BTreeSet<String> = pick.direct.iter().cloned().collect();
    if !input.go_roots.is_empty() {
        for (m, (pkg, seed)) in select_go_build_reach(
            input.changed,
            tests,
            input.modules,
            input.texts,
            input.go_roots,
        ) {
            selected.insert(m.clone());
            direct.insert(m.clone());
            pick.why
                .entry(m)
                .or_insert_with(|| format!("go build {pkg} via {seed}"));
        }
    }
    if !input.crate_inputs.is_empty() {
        for (m, seed) in select_rust_build_reach(
            input.changed,
            tests,
            input.modules,
            input.texts,
            input.crate_inputs,
        ) {
            selected.insert(m.clone());
            direct.insert(m.clone());
            pick.why
                .entry(m)
                .or_insert_with(|| format!("rust build via {seed}"));
        }
    }
    pick.modules = selected.into_iter().collect();
    pick.direct = direct.into_iter().collect();
}

#[derive(Default)]
struct UnitInfo { refs: BTreeSet<String>, imports: BTreeSet<String>, lines: Vec<String>, local: BTreeMap<String, BTreeSet<String>> }

#[derive(Default)]
struct ModuleFacts { units: BTreeMap<String, UnitInfo>, exports: BTreeMap<String, Vec<String>>, assigned: BTreeSet<String>, star: Vec<String>, top: BTreeMap<String, BTreeSet<String>> }

fn strip_py_comment(line: &str) -> &str {
    let (mut sq, mut dq, mut esc) = (false, false, false);
    for (i, b) in line.bytes().enumerate() {
        if esc { esc = false; continue; }
        match b {
            b'\\' if sq || dq => esc = true,
            b'\'' if !dq => sq = !sq,
            b'"' if !sq => dq = !dq,
            b'#' if !sq && !dq => return &line[..i],
            _ => {}
        }
    }
    line
}

fn is_ident_byte(b: u8) -> bool { b.is_ascii_alphanumeric() || b == b'_' }

fn py_ident_after(s: &str) -> Option<&str> {
    let t = s.trim_start();
    let end = t.bytes().take_while(|b| is_ident_byte(*b)).count();
    (end > 0).then(|| &t[..end])
}

fn resolve_from(raw: &str, pkg: &[String]) -> Option<String> {
    let dots = raw.bytes().take_while(|b| *b == b'.').count();
    let rest = &raw[dots..];
    if dots == 0 {
        return (!rest.is_empty()).then(|| rest.to_owned());
    }
    if dots - 1 > pkg.len() { return None; }
    let base = &pkg[..pkg.len() - (dots - 1)];
    if rest.is_empty() { (!base.is_empty()).then(|| base.join(".")) }
    else if base.is_empty() { Some(rest.to_owned()) }
    else { Some(format!("{}.{rest}", base.join("."))) }
}

/// The bracket bytes a Python expression nests on (parens, lists, dicts), opening then closing.
const OPENERS: [u8; 3] = *b"([{";
const CLOSERS: [u8; 3] = *b")]}";

fn bracket_delta(s: &str) -> i32 {
    let (b, mut i, mut sq, mut dq, mut esc, mut delta) = (s.as_bytes(), 0usize, false, false, false, 0i32);
    while i < b.len() {
        if esc { esc = false; i += 1; continue; }
        if (sq || dq) && b[i] == b'\\' { esc = true; i += 1; continue; }
        if !dq && b[i] == b'\'' { sq = !sq; i += 1; continue; }
        if !sq && b[i] == b'"' { dq = !dq; i += 1; continue; }
        if !sq && !dq {
            match b[i] {
                c if OPENERS.contains(&c) => delta += 1,
                c if CLOSERS.contains(&c) => delta -= 1,
                _ => {}
            }
        }
        i += 1;
    }
    delta
}

fn parse_getattr_two_args(after: &str) -> Option<(&str, &str)> {
    let b = after.as_bytes();
    let (mut i, mut depth, mut sq, mut dq, mut esc) = (0usize, 0i32, false, false, false);
    let mut commas = Vec::new();
    let mut end = None;
    while i < b.len() {
        if esc { esc = false; i += 1; continue; }
        if (sq || dq) && b[i] == b'\\' { esc = true; i += 1; continue; }
        if !dq && b[i] == b'\'' { sq = !sq; i += 1; continue; }
        if !sq && b[i] == b'"' { dq = !dq; i += 1; continue; }
        if !sq && !dq {
            match b[i] {
                c if OPENERS.contains(&c) => depth += 1,
                b')' if depth == 0 => { end = Some(i); break; }
                c if CLOSERS.contains(&c) => depth -= 1,
                b',' if depth == 0 => commas.push(i),
                _ => {}
            }
        }
        i += 1;
    }
    let end = end?;
    let c0 = *commas.first()?;
    let a0 = after[..c0].trim();
    let a1_end = commas.get(1).copied().unwrap_or(end);
    let a1 = after[c0 + 1..a1_end].trim();
    Some((a0, a1))
}

fn parse_py_binds(lines: &[String], pkg: &[String], under: &str) -> (BTreeMap<String, BTreeSet<String>>, Vec<String>, BTreeSet<String>) {
    let (mut bound, mut star, mut imports) = (BTreeMap::<String, BTreeSet<String>>::new(), Vec::new(), BTreeSet::new());
    let mut idx = 0usize;
    while idx < lines.len() {
        let s = strip_py_comment(&lines[idx]).trim();
        idx += 1;
        if let Some(rest) = s.strip_prefix("import ") {
            let mut full = rest.to_owned();
            while full.trim_end().ends_with('\\') && idx < lines.len() {
                let trimmed_len = full.trim_end().len() - 1;
                full.truncate(trimmed_len);
                full.push(' ');
                full.push_str(strip_py_comment(&lines[idx]).trim());
                idx += 1;
            }
            for item in full.split(',') {
                let parts: Vec<&str> = item.split_whitespace().collect();
                let Some(&name) = parts.first() else { continue };
                let head = name.split('.').next().unwrap_or(name);
                if parts.len() >= 3 && parts[1] == "as" {
                    bound.entry(parts[2].to_owned()).or_default().insert(name.to_owned());
                } else {
                    bound.entry(head.to_owned()).or_default().insert(head.to_owned());
                }
                if name.starts_with(under) { imports.insert(name.to_owned()); }
            }
        } else if let Some(rest) = s.strip_prefix("from ") {
            let Some((lhs, rhs_start)) = rest.split_once(" import ") else { continue };
            let Some(target) = resolve_from(lhs.trim(), pkg) else { continue };
            let mut rhs_buf = rhs_start.trim().to_owned();
            if rhs_buf.starts_with('(') {
                let mut depth = bracket_delta(&rhs_buf);
                while depth > 0 && idx < lines.len() {
                    let cont = strip_py_comment(&lines[idx]).trim();
                    idx += 1;
                    depth += bracket_delta(cont);
                    rhs_buf.push(' ');
                    rhs_buf.push_str(cont);
                }
            } else {
                while rhs_buf.trim_end().ends_with('\\') && idx < lines.len() {
                    let trimmed_len = rhs_buf.trim_end().len() - 1;
                    rhs_buf.truncate(trimmed_len);
                    rhs_buf.push(' ');
                    rhs_buf.push_str(strip_py_comment(&lines[idx]).trim());
                    idx += 1;
                }
            }
            let rhs = rhs_buf.trim().trim_start_matches('(').trim_end_matches(')');
            if target.starts_with(under) || format!("{target}.").starts_with(under) { imports.insert(target.clone()); }
            for item in rhs.split(',') {
                let parts: Vec<&str> = item.split_whitespace().collect();
                let Some(&name) = parts.first() else { continue };
                if name == "*" {
                    star.push(target.clone());
                } else {
                    let full = format!("{target}.{name}");
                    let alias = if parts.len() >= 3 && parts[1] == "as" { parts[2] } else { name };
                    bound.entry(alias.to_owned()).or_default().insert(full.clone());
                    if full.starts_with(under) { imports.insert(full); }
                }
            }
        }
    }
    (bound, star, imports)
}

fn scan_unit_refs(lines: &[String], local: &BTreeMap<String, BTreeSet<String>>, top: &BTreeMap<String, BTreeSet<String>>, own: &BTreeSet<String>, has_star: bool, under: &str) -> BTreeSet<String> {
    let mut refs = BTreeSet::new();
    let mut emit = |chain: &[&str]| {
        if chain.is_empty() { return; }
        if let Some(targets) = local.get(chain[0]).or_else(|| top.get(chain[0])) {
            for t in targets {
                let dotted = if chain.len() == 1 { t.clone() } else { format!("{t}.{}", chain[1..].join(".")) };
                if dotted.starts_with(under) { refs.insert(dotted); }
            }
        } else if chain.len() == 1 && (own.contains(chain[0]) || has_star) {
            refs.insert(format!(".{}", chain[0]));
        }
    };
    let mut in_import_parens = 0i32;
    let mut in_import_backslash = false;
    for raw in lines {
        let s = strip_py_comment(raw).trim();
        if in_import_parens > 0 {
            in_import_parens += bracket_delta(s);
            continue;
        }
        if in_import_backslash {
            in_import_backslash = s.ends_with('\\');
            continue;
        }
        if s.is_empty() { continue; }
        if let Some(rest) = s.strip_prefix("from ") {
            if let Some((_, rhs)) = rest.split_once(" import ") {
                let rhs = rhs.trim();
                if rhs.starts_with('(') {
                    in_import_parens = bracket_delta(rhs);
                } else if rhs.ends_with('\\') {
                    in_import_backslash = true;
                }
            }
            continue;
        }
        if s.starts_with("import ") {
            if s.ends_with('\\') {
                in_import_backslash = true;
            }
            continue;
        }
        // Handle literal `getattr(expr, "attr")` / `getattr(expr, 'attr', default)`.
        let mut rest = s;
        while let Some(pos) = rest.find("getattr(") {
            let after = &rest[pos + 8..];
            let preceded_by_ident = pos > 0 && is_ident_byte(rest.as_bytes()[pos - 1]);
            if !preceded_by_ident {
                if let Some((a0, a1)) = parse_getattr_two_args(after) {
                    let unq = a1
                        .strip_prefix('"')
                        .and_then(|x| x.strip_suffix('"'))
                        .or_else(|| a1.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')));
                    if let Some(attr_name) = unq.filter(|n| !n.is_empty() && n.bytes().all(is_ident_byte) && !n.as_bytes()[0].is_ascii_digit()) {
                        let mut parts: Vec<&str> = a0.split('.').filter(|p| !p.is_empty()).collect();
                        parts.push(attr_name);
                        emit(&parts);
                    }
                }
            }
            rest = after;
        }
        // Scan dotted identifier chains outside string literals; skip def/class own name.
        let scan_str = if let Some(after_cls) = s.strip_prefix("class ") {
            after_cls.find('(').map_or("", |i| &after_cls[i..])
        } else if let Some(after_def) = s.strip_prefix("def ").or_else(|| s.strip_prefix("async def ")) {
            after_def.find('(').map_or("", |i| &after_def[i..])
        } else { s };
        let b = scan_str.as_bytes();
        let (mut i, mut sq, mut dq, mut esc) = (0usize, false, false, false);
        while i < b.len() {
            if esc { esc = false; i += 1; continue; }
            if (sq || dq) && b[i] == b'\\' { esc = true; i += 1; continue; }
            if !dq && b[i] == b'\'' { sq = !sq; i += 1; continue; }
            if !sq && b[i] == b'"' { dq = !dq; i += 1; continue; }
            if !sq && !dq && (b[i].is_ascii_alphabetic() || b[i] == b'_') {
                let start = i;
                while i < b.len() && (is_ident_byte(b[i]) || b[i] == b'.') { i += 1; }
                let token = scan_str[start..i].trim_end_matches('.');
                let parts: Vec<&str> = token.split('.').filter(|p| !p.is_empty()).collect();
                emit(&parts);
            } else { i += 1; }
        }
    }
    refs
}

fn parse_module_facts(module: &str, path: &str, text: &str, root: &str) -> ModuleFacts {
    let under = format!("{root}.");
    let pkg: Vec<String> = if path.ends_with("/__init__.py") {
        module.split('.').map(str::to_owned).collect()
    } else {
        let mut p: Vec<String> = module.split('.').map(str::to_owned).collect();
        p.pop();
        p
    };
    let mut unit_lines: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut own = BTreeSet::new();
    let mut cur = String::new();
    let mut pending_dec: Vec<String> = Vec::new();
    let mut dec_depth = 0i32;
    for line in text.lines() {
        let stripped = strip_py_comment(line);
        let t = stripped.trim();
        if t.is_empty() { continue; }
        if dec_depth > 0 {
            dec_depth += bracket_delta(stripped);
            pending_dec.push(line.to_owned());
            continue;
        }
        let indent = line.bytes().take_while(|b| *b == b' ' || *b == b'\t').count();
        if indent == 0 {
            if t.starts_with('@') {
                cur.clear();
                dec_depth = bracket_delta(stripped);
                pending_dec.push(line.to_owned());
                continue;
            }
            if let Some(after) = t.strip_prefix("def ").or_else(|| t.strip_prefix("async def ")).or_else(|| t.strip_prefix("class ")) {
                if let Some(name) = py_ident_after(after) {
                    cur = name.to_owned();
                    own.insert(cur.clone());
                    if !pending_dec.is_empty() {
                        unit_lines.entry(cur.clone()).or_default().append(&mut pending_dec);
                    }
                }
            } else {
                if !pending_dec.is_empty() {
                    unit_lines.entry(String::new()).or_default().append(&mut pending_dec);
                }
                cur.clear();
            }
        }
        unit_lines.entry(cur.clone()).or_default().push(line.to_owned());
    }
    if !pending_dec.is_empty() {
        unit_lines.entry(String::new()).or_default().append(&mut pending_dec);
    }
    let top_lines = unit_lines.get("").cloned().unwrap_or_default();
    let (top, raw_star, _) = parse_py_binds(&top_lines, &pkg, &under);
    let star: Vec<String> = raw_star.into_iter().filter(|s| s.starts_with(&under)).collect::<BTreeSet<_>>().into_iter().collect();
    let mut exports = BTreeMap::new();
    for (name, targets) in &top {
        if !own.contains(name) {
            let under_t: Vec<String> = targets.iter().filter(|t| t.starts_with(&under)).cloned().collect();
            if !under_t.is_empty() { exports.insert(name.clone(), under_t); }
        }
    }
    let mut assigned = BTreeSet::new();
    for line in &top_lines {
        let s = strip_py_comment(line).trim();
        if let Some((lhs, _)) = s.split_once('=') {
            if !lhs.ends_with(['!', '<', '>', '=']) {
                if let Some(id) = py_ident_after(lhs) {
                    if id == lhs.trim() { assigned.insert(id.to_owned()); }
                }
            }
        }
    }
    for k in top.keys() { assigned.insert(k.clone()); }
    for k in own.iter().chain(exports.keys()) { assigned.remove(k); }

    let mut units = BTreeMap::new();
    for (name, lines) in unit_lines {
        let (local, _, imports) = if name.is_empty() {
            (BTreeMap::new(), Vec::new(), parse_py_binds(&lines, &pkg, &under).2)
        } else {
            parse_py_binds(&lines, &pkg, &under)
        };
        let refs = scan_unit_refs(&lines, &local, &top, &own, !star.is_empty(), &under);
        units.insert(name, UnitInfo { refs, imports, lines, local });
    }
    ModuleFacts { units, exports, assigned, star, top }
}

fn ref_targets(r: &str, module: &str, modules: &BTreeMap<String, String>, own: &BTreeSet<String>, star: &[String]) -> Vec<(String, String)> {
    if let Some(name) = r.strip_prefix('.') {
        return if own.contains(name) { vec![(module.to_owned(), name.to_owned())] }
        else { star.iter().filter(|s| modules.contains_key(*s)).map(|s| (s.clone(), name.to_owned())).collect() };
    }
    let parts: Vec<&str> = r.split('.').collect();
    for cut in (1..=parts.len()).rev() {
        let head = parts[..cut].join(".");
        if modules.contains_key(&head) {
            return if cut < parts.len() { vec![(head, parts[cut].to_owned())] } else { Vec::new() };
        }
    }
    Vec::new()
}

fn settle_ref(init: (String, String), parsed: &BTreeMap<String, ModuleFacts>) -> Vec<(String, String)> {
    let (mut out, mut todo, mut seen) = (Vec::new(), vec![init], BTreeSet::new());
    while let Some((module, name)) = todo.pop() {
        if !seen.insert((module.clone(), name.clone())) { continue; }
        let Some(got) = parsed.get(&module) else { out.push((module, name)); continue; };
        if got.units.contains_key(&name) || got.exports.contains_key(&name) {
            out.push((module, name));
            continue;
        }
        out.push((module.clone(), String::new()));
        if got.assigned.contains(&name) { continue; }
        if got.units.contains_key("__getattr__") { out.push((module.clone(), "__getattr__".to_owned())); }
        for s in &got.star { todo.push((s.clone(), name.clone())); }
    }
    out
}

fn build_reach_graph<F>(root: &str, modules: &BTreeMap<String, String>, texts: &BTreeMap<String, String>, mut seed: F) -> BTreeMap<String, BTreeSet<(String, String)>>
where
    F: FnMut(&str, &str, &UnitInfo, &ModuleFacts) -> bool,
{
    let mut parsed = BTreeMap::new();
    for (module, path) in modules {
        if let Some(text) = texts.get(path) {
            parsed.insert(module.clone(), parse_module_facts(module, path, text, root));
        }
    }
    let mut reach: BTreeMap<(String, String), BTreeSet<(String, String)>> = BTreeMap::new();
    for (module, facts) in &parsed {
        for (unit, info) in &facts.units {
            if seed(module, unit, info, facts) {
                let k = (module.clone(), unit.clone());
                reach.entry(k.clone()).or_default().insert(k);
            }
        }
    }
    let mut targets: BTreeMap<(String, String), Vec<(String, String)>> = BTreeMap::new();
    let mut exported: BTreeSet<(String, String)> = BTreeSet::new();
    for (module, facts) in &parsed {
        let own: BTreeSet<String> = facts.units.keys().cloned().collect();
        for (unit, info) in &facts.units {
            let mut refs: Vec<(String, String)> = info.refs.iter().flat_map(|r| ref_targets(r, module, modules, &own, &facts.star)).collect();
            for dep in &info.imports { if modules.contains_key(dep) { refs.push((dep.clone(), String::new())); } }
            targets.insert((module.clone(), unit.clone()), refs.into_iter().flat_map(|r| settle_ref(r, &parsed)).collect());
        }
        for (name, dotted) in &facts.exports {
            let key = (module.clone(), name.clone());
            exported.insert(key.clone());
            let settled = dotted.iter().flat_map(|r| ref_targets(r, module, modules, &own, &facts.star)).flat_map(|r| settle_ref(r, &parsed)).collect();
            targets.insert(key, settled);
        }
    }
    for _ in 0..=targets.len() {
        let mut moved = false;
        for (key, refs) in &targets {
            let mut got = BTreeSet::new();
            for r in refs { if let Some(s) = reach.get(r) { got.extend(s.iter().cloned()); } }
            if !got.is_empty() {
                let entry = reach.entry(key.clone()).or_default();
                let before = entry.len();
                entry.extend(got);
                if entry.len() > before { moved = true; }
            }
        }
        if !moved { break; }
    }
    let mut out: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for (key, seeds) in reach {
        if !exported.contains(&key) { out.entry(key.0).or_default().extend(seeds); }
    }
    out
}

fn quoted_strings(line: &str) -> Vec<String> {
    let (mut out, b, mut i) = (Vec::new(), line.as_bytes(), 0usize);
    while i < b.len() {
        if b[i] == b'\'' || b[i] == b'"' {
            let q = b[i];
            i += 1;
            let start = i;
            while i < b.len() && b[i] != q {
                if b[i] == b'\\' && i + 1 < b.len() { i += 2; } else { i += 1; }
            }
            out.push(line[start..i].to_owned());
            if i < b.len() { i += 1; }
        } else { i += 1; }
    }
    out
}

fn extract_kwarg_expr<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let b = s.as_bytes();
    let k = key.as_bytes();
    let (mut i, mut sq, mut dq, mut esc) = (0usize, false, false, false);
    let mut start = None;
    while i < b.len() {
        if esc { esc = false; i += 1; continue; }
        if (sq || dq) && b[i] == b'\\' { esc = true; i += 1; continue; }
        if !dq && b[i] == b'\'' { sq = !sq; i += 1; continue; }
        if !sq && b[i] == b'"' { dq = !dq; i += 1; continue; }
        if !sq && !dq && b[i..].starts_with(k) && (i == 0 || !is_ident_byte(b[i - 1])) {
            start = Some(i + k.len());
            break;
        }
        i += 1;
    }
    let start = start?;
    let (mut j, mut depth) = (start, 0i32);
    sq = false;
    dq = false;
    esc = false;
    while j < b.len() {
        if esc { esc = false; j += 1; continue; }
        if (sq || dq) && b[j] == b'\\' { esc = true; j += 1; continue; }
        if !dq && b[j] == b'\'' { sq = !sq; j += 1; continue; }
        if !sq && b[j] == b'"' { dq = !dq; j += 1; continue; }
        if !sq && !dq {
            match b[j] {
                c if OPENERS.contains(&c) => depth += 1,
                c if CLOSERS.contains(&c) && depth == 0 => break,
                c if CLOSERS.contains(&c) => depth -= 1,
                b',' if depth == 0 => break,
                _ => {}
            }
        }
        j += 1;
    }
    Some(s[start..j].trim())
}

fn expr_path_lit(expr: &str) -> Option<String> {
    let segs: Vec<String> = quoted_strings(expr)
        .into_iter()
        .map(|seg| seg.trim_start_matches("./").trim_matches('/').to_owned())
        .filter(|seg| !seg.is_empty())
        .collect();
    (!segs.is_empty()).then(|| segs.join("/"))
}

fn go_unit_packages(lines: &[String], go_roots: &[String]) -> Vec<String> {
    let mut var_paths: BTreeMap<String, String> = BTreeMap::new();
    let mut pkgs = Vec::new();
    for raw in lines {
        let s = strip_py_comment(raw);
        let t = s.trim();
        if let Some((lhs, rhs)) = t.split_once('=') {
            if !lhs.ends_with(['!', '<', '>', '=']) && !rhs.starts_with('=') {
                if let Some(id) = py_ident_after(lhs) {
                    if id == lhs.trim() {
                        if let Some(path) = expr_path_lit(rhs) {
                            var_paths.insert(id.to_owned(), path);
                        }
                    }
                }
            }
        }
        let lits = quoted_strings(s);
        let has_go = lits.windows(2).any(|w| w[0] == "go" && matches!(w[1].as_str(), "build" | "test" | "vet"))
            || s.contains("go build") || s.contains("go test") || s.contains("go vet");
        if !has_go { continue; }
        let cwds: Vec<String> = if let Some(expr) = extract_kwarg_expr(s, "cwd=") {
            if let Some(lit) = expr_path_lit(expr) {
                vec![lit]
            } else if let Some(resolved) = py_ident_after(expr).filter(|id| *id == expr).and_then(|id| var_paths.get(id)) {
                vec![resolved.clone()]
            } else if !go_roots.is_empty() {
                go_roots.to_vec()
            } else {
                vec![String::new()]
            }
        } else if !go_roots.is_empty() {
            go_roots.to_vec()
        } else {
            vec![String::new()]
        };
        let rels: Vec<String> = lits.iter().filter(|l| l.starts_with("./")).map(|l| l.trim_start_matches("./").trim_end_matches("/...").to_owned()).collect();
        for cwd in cwds {
            if rels.is_empty() {
                if !cwd.is_empty() { pkgs.push(cwd); }
            } else {
                for rel in &rels {
                    pkgs.push(if cwd.is_empty() { rel.clone() } else if rel.is_empty() { cwd.clone() } else { format!("{cwd}/{rel}") });
                }
            }
        }
    }
    pkgs
}

/// gen3 `e72ebc07cfef` + `91eb7556d9` (`land/checks/select.py::_build_reach` + `_go_selected`):
/// select test modules whose code uses (subclasses, calls, reads, re-exports, literal `getattr`,
/// lazy `__getattr__`, or per-scope alias) a unit that builds a Go package reached by `changed`.
pub fn select_go_build_reach(
    changed: &[String],
    tests: &BTreeSet<String>,
    modules: &BTreeMap<String, String>,
    texts: &BTreeMap<String, String>,
    go_roots: &[String],
) -> BTreeMap<String, (String, String)> {
    let mut unit_pkgs: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    let reach = build_reach_graph("tests", modules, texts, |module, unit, info, _| {
        let pkgs = go_unit_packages(&info.lines, go_roots);
        if pkgs.is_empty() { false } else { unit_pkgs.insert((module.to_owned(), unit.to_owned()), pkgs); true }
    });
    let mut out = BTreeMap::new();
    for (module, seeds) in reach {
        if !tests.contains(&module) { continue; }
        'outer: for seed in seeds {
            if let Some(pkgs) = unit_pkgs.get(&seed) {
                for pkg in pkgs {
                    let prefix = format!("{pkg}/");
                    let owner_go_mod: Option<String> = go_roots
                        .iter()
                        .filter(|r| {
                            let r = r.trim_end_matches('/');
                            r.is_empty() || pkg.as_str() == r || pkg.starts_with(&format!("{r}/"))
                        })
                        .max_by_key(|r| r.trim_end_matches('/').len())
                        .map(|r| {
                            let r = r.trim_end_matches('/');
                            if r.is_empty() {
                                "go.mod".to_owned()
                            } else {
                                format!("{r}/go.mod")
                            }
                        });
                    if changed.iter().any(|c| {
                        c == pkg
                            || c.starts_with(&prefix)
                            || owner_go_mod.as_deref() == Some(c.as_str())
                    }) {
                        out.insert(module.clone(), (pkg.clone(), seed.0.clone()));
                        break 'outer;
                    }
                }
            }
        }
    }
    out
}

/// gen3 `e72ebc07cfef` + `91eb7556d9` (`land/checks/select.py::_build_reach` + `cargodomain.domain_tests`):
/// select test modules whose code uses a unit that builds a Rust crate reached by `changed`.
pub fn select_rust_build_reach(
    changed: &[String],
    tests: &BTreeSet<String>,
    modules: &BTreeMap<String, String>,
    texts: &BTreeMap<String, String>,
    crate_inputs: &BTreeMap<String, Vec<String>>,
) -> BTreeMap<String, String> {
    let mut unit_crates: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let reach = build_reach_graph("tests", modules, texts, |module, unit, info, facts| {
        let uses_rb = info.refs.iter().any(|r| r == "tests.rustbuild" || r.starts_with("tests.rustbuild."))
            || (facts.top.values().chain(info.local.values()).flatten().any(|t| t == "tests.rustbuild" || t.starts_with("tests.rustbuild."))
                && info.lines.iter().any(|l| { let s = strip_py_comment(l).trim(); !s.starts_with("import ") && !s.starts_with("from ") && s.contains("rustbuild") }));
        if !uses_rb { return false; }
        let mut crates = BTreeSet::new();
        for l in &info.lines {
            for lit in quoted_strings(strip_py_comment(l)) {
                if crate_inputs.contains_key(&lit) { crates.insert(lit); }
            }
        }
        if crates.is_empty() { crates.extend(crate_inputs.keys().cloned()); }
        unit_crates.insert((module.to_owned(), unit.to_owned()), crates);
        true
    });
    let mut out = BTreeMap::new();
    for (module, seeds) in reach {
        if !tests.contains(&module) { continue; }
        'outer: for seed in seeds {
            if let Some(crates) = unit_crates.get(&seed) {
                for cr in crates {
                    if let Some(prefixes) = crate_inputs.get(cr) {
                        if changed.iter().any(|c| prefixes.iter().any(|p| c.starts_with(p))) {
                            out.insert(module.clone(), seed.0.clone());
                            break 'outer;
                        }
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod panic_audit_tests {
    use super::*;

    #[test]
    fn non_ascii_commit_and_pair_shas_do_not_panic() {
        let res = lane_cover(false, "aaaaaaaaaaaé", &BTreeSet::new(), None, BTreeSet::new);
        assert!(!res.said.is_empty());
        let kept = KeptVerdictRecord {
            base: "aaaaaaaaaaaé".into(),
            head: "bbbbbbbbbbbé".into(),
            ..Default::default()
        };
        let ans = same_pair_verdict(Some(&kept), "aaaaaaaaaaaé", "bbbbbbbbbbbé", false, true);
        assert!(ans.is_some());
    }
}
