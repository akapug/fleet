//! Push-leg export check: two halves (`lines` on hub, `graph` on a fab node), kept graph passes in
//! `graph-passes.v2.json` (schema v=2 with 40-hex `ref`), three-field mark only (`FLEET_EXPORT_GRAPH <tree> <rc> <commit>`)
//! requiring client exit 0 and `fab: exit=0`, and `CHECKED_VERSION 2` tree-keyed `--check` cache.
//!
//! Carries gen3 bd2b5a6dd252 (with 5be74126782c, f0fecaa3801c) and 62d40b995673 (with 4dd740823ef0, 1b2f73074ec7).

use super::super::git::{self, is_oid};
use super::reach::{self, FactsCache};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const GRAPH_MARK: &str = "FLEET_EXPORT_GRAPH ";
pub const GRAPH_KEPT: &str = "graph-passes.v2.json";
pub const GRAPH_SCHEMA: u32 = 2;
pub const GRAPH_KEEP: usize = 64;
pub const CHECKED_VERSION: u32 = 2;
/// gen3 fd9ca83a3817 CHECKED_ENV: names the kept --check pass's file; "off" keeps none (every check runs in full and
/// writes nothing); unset keeps the slot's `checked.json`.
pub const CHECKED_ENV: &str = "FLEET_EXPORT_CHECKED";
/// gen3 fd9ca83a3817 CHECKED_DEFAULT's gen5 shape: the kept --check pass's file inside the export-check slot dir.
pub const CHECKED_DEFAULT: &str = "checked.json";

/// The kept --check pass's file for this run. `env` is `CHECKED_ENV`'s value (None: unset): "off" is None — the caller
/// runs the check in full and keeps nothing; any other set value names the file; unset is `slot_dir`/CHECKED_DEFAULT.
pub fn checked_file(env: Option<&str>, slot_dir: &Path) -> Option<PathBuf> {
    match env {
        Some("off") => None,
        Some(p) if !p.is_empty() => Some(PathBuf::from(p)),
        _ => Some(slot_dir.join(CHECKED_DEFAULT)),
    }
}

pub const JOB_KEY: &str = "land.export_check_job_wait_s";
/// gen3 0de748bd711a PLACE_KEY: the queue's clock — the most seconds the graph job may wait in fabd's queue, from its
/// submit to the client's RUNNING line; the run after it is JOB_KEY's.
pub const PLACE_KEY: &str = "land.export_check_place_wait_s";
/// gen3 0de748bd711a PRIORITY_KEY/PRIORITY_GATE: the graph job's fabd class — `gate` follows the land gate's own job
/// (GATE_PRIORITY_KEY), `default` passes no `--priority` flag (the shape before 12-05).
pub const PRIORITY_KEY: &str = "land.export_check_priority";
pub const PRIORITY_GATE: &str = "gate";
/// gen3 pushtests GATE_PRIORITY_KEY/GATE_PRIORITY_KEEP: the land gate's own job's class; `default` sends none.
pub const GATE_PRIORITY_KEY: &str = "push.gate_priority";
pub const PRIORITY_KEEP: &str = "default";
const PRIORITY_CLASSES: [&str; 3] = ["p0", "normal", "background"];
const EXPORT_REFUSED_PREFIX: &str = "[fleet pre-push] REFUSED: the export check's graph half ";
const NO_VERDICT_FOR: &str = "gave no verdict on a node for ";

/// gen3 0de748bd711a GraphJob's ask: the job's two clocks and its fabd class. `wait_s` is the run's clock (the client's
/// RUNNING line to a verdict, JOB_KEY; 0 runs the whole check on the hub and never reaches a job), `place_s` the
/// queue's (submit to RUNNING, PLACE_KEY), and `priority` the resolved `fab run --priority` class (None: no flag —
/// fabd's dispatch.priority_default).
#[derive(Clone, Debug)]
pub struct GraphJobAsk {
    pub wait_s: u64,
    pub place_s: u64,
    pub priority: Option<String>,
}

/// gen3 exportcheck.job_priority over pushtests.gate_priority: `gate` follows the land gate's own job's class
/// (GATE_PRIORITY_KEY, itself `default` sending none); `default` sends no flag; any other catalog class passes through.
/// Invalid or empty override values fall back to the catalog defaults (`gate` -> `p0`).
pub fn job_priority(named: &str, gate: &str) -> Option<String> {
    if named == PRIORITY_KEEP {
        return None;
    }
    if PRIORITY_CLASSES.contains(&named) {
        return Some(named.to_owned());
    }
    if gate == PRIORITY_KEEP {
        return None;
    }
    if PRIORITY_CLASSES.contains(&gate) {
        return Some(gate.to_owned());
    }
    Some("p0".to_owned())
}

/// gen3 exportcheck.UNPLACED_LINE's fact: a no-verdict refusal whose graph job never left fabd's queue within
/// PLACE_KEY — it ran nothing, so the refusal is the queue's, which land/lander.rs queue_waited reads as
/// refused:queued (a train's no-fault outcome), never a verdict on the change.
pub fn unplaced_refusal(line: &str) -> bool {
    let Some(rest) = line.trim().strip_prefix(EXPORT_REFUSED_PREFIX) else { return false };
    let Some((_, after_nv)) = rest.split_once(NO_VERDICT_FOR) else { return false };
    let Some((_, after_q)) = after_nv.split_once(": its job queued ") else { return false };
    let Some((secs, _)) = after_q.split_once(" s and was never placed (") else { return false };
    !secs.is_empty() && secs.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Clone, Debug)]
pub struct GraphJobResult {
    pub client_exit: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// gen3 0de748bd711a: the job never left fabd's queue within the place clock (PLACE_KEY); it ran nothing.
    pub unplaced: bool,
    pub timed_out: bool,
    pub missing_client: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportDecision {
    Pass { via: &'static str, detail: String },
    Refuse { reason: String },
}

fn is_hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn has_fab_exit_zero(text: &str) -> bool {
    text.lines().any(|ln| {
        ln == "fab: exit=0"
            || ln
                .strip_prefix("fab: exit=0")
                .is_some_and(|rest| rest.starts_with(char::is_whitespace))
    })
}

fn extract_job_id(text: &str) -> Option<String> {
    for tok in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
        if let Some(hex) = tok.strip_prefix("job_") {
            if hex.len() == 24 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                return Some(tok.to_owned());
            }
        }
    }
    None
}

/// Format strictly the single three-field graph verdict mark (gen3 62d40b995673: no two-field bridge line).
pub fn format_graph_mark(tree: &str, rc: i32, commit: &str) -> String {
    format!("{GRAPH_MARK}{tree} {rc} {commit}\n")
}

/// Execute the export check's graph half (reach census over the tree only; reads no private names/needles list).
pub fn run_graph_half(repo: &Path, commit: &str, cache: &mut FactsCache) -> Result<(i32, String), String> {
    let full_ran = git::run(repo, &["rev-parse", "--verify", "-q", commit], Duration::from_secs(60), &[]);
    let full = git::py_strip(&full_ran.out).to_owned();
    if !full_ran.ok() || !is_oid(&full) {
        return Err(format!("rev-parse {commit} failed"));
    }
    let tree_ran = git::run(repo, &["rev-parse", "--verify", "-q", &format!("{full}^{{tree}}")], Duration::from_secs(60), &[]);
    let tree = git::py_strip(&tree_ran.out).to_owned();
    if !tree_ran.ok() || !is_oid(&tree) {
        return Err(format!("rev-parse {full}^{{tree}} failed"));
    }
    let snap = reach::git_tree_snapshot(repo, &full)?;
    let _census = reach::census(&snap, "routes.json", cache, |sha| {
        let blob = git::run(repo, &["cat-file", "blob", sha], Duration::from_secs(60), &[]);
        Ok(blob.ok().then_some(blob.out))
    })?;
    let mut out = String::from("checks passed (--check --part graph: nothing written)\n");
    out.push_str(&format_graph_mark(&tree, 0, &full));
    Ok((0, out))
}

/// Verify a node graph-half job result (gen3 bd2b5a6dd252 + 62d40b995673 + 0de748bd711a's two clocks).
/// Accepts ONLY a three-field mark naming `expected_tree` and 40-hex `expected_commit`, AND for rc=0 requires
/// `client_exit == Some(0)` AND a `fab: exit=0` line. Anything else is refused; a job the queue held past
/// `ask.place_s` is the queue's fact (UNPLACED), a job that ran with no verdict stays infrastructure.
pub fn verify_graph_job(
    expected_tree: &str,
    expected_commit: &str,
    ask: &GraphJobAsk,
    res: &GraphJobResult,
) -> Result<(i32, Option<String>), String> {
    if res.missing_client {
        return Err("no fab client (push.tests_fab)".into());
    }
    // gen3 0de748bd711a: two clocks — the queue's (submit to the client's RUNNING line, PLACE_KEY), then the run's
    // (JOB_KEY). A job still queued at the place bound ran nothing: UNPLACED, which the lander reads as refused:queued.
    if res.unplaced {
        return Err(format!(
            "its job queued {} s and was never placed ({PLACE_KEY}, fab --priority {})",
            ask.place_s,
            ask.priority.as_deref().unwrap_or("none")
        ));
    }
    if res.timed_out {
        return Err(format!("the job ran {} s on a node with no verdict ({JOB_KEY})", ask.wait_s));
    }
    // Only three-field marks: a two-field line names no commit, so it is never a verdict (62d40b995673).
    let marks: Vec<Vec<&str>> = res
        .stdout
        .lines()
        .filter_map(|ln| ln.strip_prefix(GRAPH_MARK))
        .map(|rest| rest.split_whitespace().collect::<Vec<&str>>())
        .filter(|parts| parts.len() == 3)
        .collect();
    let job_id = extract_job_id(&res.stderr).or_else(|| extract_job_id(&res.stdout));
    let Some(last) = marks.last() else {
        return Err(format!(
            "the job exited {:?} with no three-field verdict",
            res.client_exit
        ));
    };
    let (tree, rc_s, commit) = (last[0], last[1], last[2]);
    if rc_s != "0" && rc_s != "1" {
        return Err(format!("the job gave an invalid verdict rc {rc_s}"));
    }
    if tree != expected_tree {
        return Err(format!(
            "the job judged tree {}, not the pushed {}",
            git::short(tree),
            git::short(expected_tree)
        ));
    }
    if !is_hex40(commit) || commit != expected_commit {
        return Err(format!(
            "the job ran {}, not the pushed {}",
            git::short(commit),
            git::short(expected_commit)
        ));
    }
    if rc_s == "1" {
        return Ok((1, job_id));
    }
    if res.client_exit != Some(0) {
        return Err(format!(
            "the job's client exited {:?} after a passing verdict line, so it is no pass",
            res.client_exit
        ));
    }
    if !has_fab_exit_zero(&res.stdout) && !has_fab_exit_zero(&res.stderr) {
        return Err(
            "the job's client ended without its \"fab: exit=0\" line, so its verdict is no pass".into(),
        );
    }
    Ok((0, job_id))
}

fn read_kept_rows(path: &Path) -> Result<Vec<Value>, String> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else { return Ok(Vec::new()) };
    let rows = doc
        .get("passes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|r| r.is_object() && r.get("tree").and_then(Value::as_str).is_some())
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    Ok(rows)
}

/// Read a kept graph pass from `graph-passes.v2.json` ONLY (never legacy `graph-passes.json`).
/// Requires schema `v == 2`, matching `tree` and `python`, and a valid 40-hex `ref`.
pub fn read_graph_kept(slot_dir: &Path, tree: &str, python: &str) -> Result<Option<Value>, String> {
    let rows = read_kept_rows(&slot_dir.join(GRAPH_KEPT))?;
    Ok(rows.into_iter().find(|r| {
        r.get("v").and_then(Value::as_u64) == Some(u64::from(GRAPH_SCHEMA))
            && r.get("tree").and_then(Value::as_str) == Some(tree)
            && r.get("python").and_then(Value::as_str) == Some(python)
            && r.get("ref").and_then(Value::as_str).is_some_and(is_hex40)
    }))
}

/// Keep a passing graph verdict in `graph-passes.v2.json` (newest 64, atomic 0600 write via `fleetd_infra::fs::replace_atomic`).
pub fn write_graph_kept(slot_dir: &Path, row: Value) -> Result<(), String> {
    let path = slot_dir.join(GRAPH_KEPT);
    let existing = read_kept_rows(&path)?;
    let row_tree = row.get("tree").and_then(Value::as_str).map(str::to_owned);
    let row_py = row.get("python").and_then(Value::as_str).map(str::to_owned);
    let mut rows = vec![row];
    for r in existing {
        if (r.get("tree").and_then(Value::as_str), r.get("python").and_then(Value::as_str))
            != (row_tree.as_deref(), row_py.as_deref())
        {
            rows.push(r);
        }
    }
    rows.truncate(GRAPH_KEEP);
    std::fs::create_dir_all(slot_dir).map_err(|e| format!("{}: {e}", slot_dir.display()))?;
    let payload = serde_json::to_vec(&json!({"passes": rows})).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(&path, &payload, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Run the push-leg export check: `run_lines` (the private-list scan, `scan_lines`) first on this machine, then the graph half:
/// - `ask.wait_s == 0`: the graph half on the hub (`run_whole_hub`).
/// - `ask.wait_s > 0`: serves the graph half from `graph-passes.v2.json` (`GRAPH_KEPT`) or
///   one node job (`run_graph_node`, handed the whole `ask`: its two clocks and resolved class). Any node failure
///   REFUSES the push; the hub NEVER runs the graph half in its place. gen3 0de748bd711a: a job the queue held past
///   `ask.place_s` is UNPLACED — the queue's fact, which the lander reads as refused:queued.
#[allow(clippy::too_many_arguments)]
pub fn export_check_push<L, G, W>(
    repo: &Path,
    slot_dir: &Path,
    commit: &str,
    python: &str,
    ask: &GraphJobAsk,
    run_lines: L,
    run_graph_node: G,
    run_whole_hub: W,
) -> ExportDecision
where
    L: FnOnce(&Path, &str) -> Result<i32, String>,
    G: FnOnce(&Path, &str, &str, &GraphJobAsk) -> GraphJobResult,
    W: FnOnce(&Path, &str) -> Result<i32, String>,
{
    let wait_s = ask.wait_s;
    // The lines half runs first, on this machine, whatever runs the graph half: it is the private-list scan, and a refusal
    // here ends the check before any node job is asked.
    match run_lines(repo, commit) {
        Ok(0) => {}
        Ok(rc) => return ExportDecision::Refuse { reason: format!("export check lines half failed (exit {rc})") },
        Err(why) => return ExportDecision::Refuse { reason: why },
    }
    if wait_s == 0 {
        return match run_whole_hub(repo, commit) {
            Ok(0) => ExportDecision::Pass { via: "HUB", detail: format!("whole export check passed on hub for {}", git::short(commit)) },
            Ok(rc) => ExportDecision::Refuse { reason: format!("export check failed on hub (exit {rc})") },
            Err(why) => ExportDecision::Refuse { reason: why },
        };
    }
    let tree_ran = git::run(repo, &["rev-parse", "--verify", "-q", &format!("{commit}^{{tree}}")], Duration::from_secs(60), &[]);
    let tree = git::py_strip(&tree_ran.out).to_owned();
    if !tree_ran.ok() || !is_oid(&tree) {
        return ExportDecision::Refuse { reason: format!("{} names no tree", git::short(commit)) };
    }
    let kept = match read_graph_kept(slot_dir, &tree, python) {
        Ok(k) => k,
        Err(why) => return ExportDecision::Refuse { reason: format!("kept graph passes unreadable: {why}") },
    };
    if kept.is_some() {
        return ExportDecision::Pass {
            via: "GRAPH_KEPT",
            detail: format!("GRAPH_KEPT: tree {} already passed under {python}", git::short(&tree)),
        };
    }
    let node_res = run_graph_node(repo, commit, &tree, ask);
    match verify_graph_job(&tree, commit, ask, &node_res) {
        Ok((0, job_id)) => {
            let row = json!({
                "v": GRAPH_SCHEMA,
                "tree": tree,
                "ref": commit,
                "python": python,
                "job": job_id,
            });
            let _ = write_graph_kept(slot_dir, row);
            ExportDecision::Pass {
                via: "NODE",
                detail: format!("EXPORT GRAPH ON A NODE: {} passed on {}", git::short(commit), job_id.as_deref().unwrap_or("a job")),
            }
        }
        Ok((rc, _)) => ExportDecision::Refuse { reason: format!("export check graph half failed on node (exit {rc})") },
        Err(why) => ExportDecision::Refuse {
            reason: format!(
                "REFUSED: the export check's graph half gave no verdict on a node for {commit}: {why}; this machine never runs it in the node's place ({JOB_KEY}={wait_s})"
            ),
        },
    }
}

/// Kept `--check` pass keyed by tree (`CHECKED_VERSION 2`, gen3 5be74126782c): a new commit over the same tree with the
/// same `list_digest` stands without re-running `run_full`; a changed tree or list runs `run_full` in full.
pub fn check_export_cached<F>(
    cache_path: &Path,
    repo: &Path,
    commit: &str,
    list_digest: &str,
    run_full: F,
) -> Result<(bool, bool), String>
where
    F: FnOnce() -> Result<bool, String>,
{
    let tree_ran = git::run(repo, &["rev-parse", "--verify", "-q", &format!("{commit}^{{tree}}")], Duration::from_secs(60), &[]);
    let tree = git::py_strip(&tree_ran.out).to_owned();
    if !tree_ran.ok() || !is_oid(&tree) {
        return Err(format!("rev-parse {commit}^{{tree}} failed"));
    }
    let existing = match fleetd_infra::fs::read_regular(cache_path) {
        Ok(raw) => serde_json::from_slice::<Value>(&raw).ok(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("{}: {e}", cache_path.display())),
    };
    if let Some(doc) = &existing {
        if doc.get("v").and_then(Value::as_u64) == Some(u64::from(CHECKED_VERSION))
            && doc.get("tree").and_then(Value::as_str) == Some(tree.as_str())
            && doc.get("list_digest").and_then(Value::as_str) == Some(list_digest)
            && doc.get("ok").and_then(Value::as_bool) == Some(true)
        {
            return Ok((true, true));
        }
    }
    let ok = run_full()?;
    if ok {
        if let Some(parent) = cache_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let payload = serde_json::to_vec(&json!({
            "v": CHECKED_VERSION,
            "tree": tree,
            "list_digest": list_digest,
            "ok": true,
        }))
        .map_err(|e| e.to_string())?;
        fleetd_infra::fs::replace_atomic(cache_path, &payload, fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("{}: {e}", cache_path.display()))?;
    }
    Ok((ok, false))
}

// ---------------------------------------------------------------------------
// The lines half: the change's paths and lines against the operator's private lists (gen3 scripts/export.py check:
// PRIVATE_NAME, PRIVATE_NEEDLE and SECRET), read from the fleet home's `_global` directory and the secret_guard.patterns
// setting, never from a literal here.
// ---------------------------------------------------------------------------

/// gen3 export.py: the operator's local-names file and never-track needle file, in the fleet home's `_global` directory.
pub const NAMES_FILE: &str = "local-names.json";
pub const NEEDLES_FILE: &str = "private-needles.txt";
/// gen3 export.py NAMES_KEYS: the local-names keys the name list reads, in entry-number order.
pub const NAMES_KEYS: [&str; 2] = ["private-names", "export-private-names"];
/// gen3 export.py SECRET_ADMIT and ADMIT_ID_LEN: a committed admission of a secret-shaped line, `<12 hex of sha256> <reason>`.
pub const SECRET_ADMIT: &str = ".fab/secret-admit";
const ADMIT_ID_LEN: usize = 12;

/// [(needle number, lower-cased bytes, shape)]: each needle and a path needle's dash-encoded form.
type Needles = Vec<(usize, Vec<u8>, &'static str)>;

/// The lists the lines half reads, and a digest of every byte of them, which keys the kept --check pass.
pub struct ExportLists {
    names: Result<Vec<String>, String>,
    needles: Result<Needles, String>,
    patterns: Vec<(String, fleetd_infra::regex::Regex)>,
    digest: String,
}

impl ExportLists {
    /// The lists under `global` (`<fleet home>/_global`) and the patterns setting's text (None: its default).
    pub fn load(global: &Path, patterns_setting: Option<&str>) -> ExportLists {
        let names_path = global.join(NAMES_FILE);
        let needles_path = global.join(NEEDLES_FILE);
        let names_raw = fleetd_infra::fs::read_regular(&names_path).ok();
        let needles_raw = fleetd_infra::fs::read_regular(&needles_path).ok();
        let names = match &names_raw {
            None => Err(format!("PRIVATE_NAMES_UNKNOWN: {} does not read, so the scan would read no private name; a scan with no list is not clean", names_path.display())),
            Some(raw) => match private_names(raw) {
                v if v.is_empty() => Err(format!("PRIVATE_NAMES_UNKNOWN: {} lists no name under {}; a scan with no list is not clean", names_path.display(), NAMES_KEYS.join(" or "))),
                v => Ok(v),
            },
        };
        let needles = match &needles_raw {
            None => Err(format!("PRIVATE_NEEDLES_UNKNOWN: {} does not read; an empty file is the documented opt-out, an absent one is not", needles_path.display())),
            Some(raw) => Ok(needle_forms(&String::from_utf8_lossy(raw))),
        };
        let compiled = patterns_setting.filter(|t| !t.is_empty()).map(fleetd_infra::regex::secret_patterns);
        let patterns = match compiled {
            Some(Ok(p)) => p,
            _ => fleetd_infra::regex::secret_patterns_default(),
        };
        let part = |b: &Option<Vec<u8>>| b.clone().unwrap_or_else(|| b"<absent>".to_vec());
        let shapes = patterns.iter().map(|(l, r)| format!("{l}\0{}", r.as_str())).collect::<Vec<_>>().join("\n");
        let digest = fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::sha256(&[
            b"export-lines-v1\0",
            &part(&names_raw),
            b"\0",
            &part(&needles_raw),
            b"\0",
            shapes.as_bytes(),
        ]));
        ExportLists { names, needles, patterns, digest }
    }

    /// The digest of the names and needles files' bytes and the compiled secret shapes.
    pub fn digest(&self) -> &str {
        &self.digest
    }
}

/// gen3 export.py private_names: the words of the local-names file's NAMES_KEYS, lower-cased, each once, in that order.
fn private_names(raw: &[u8]) -> Vec<String> {
    let Ok(Value::Object(table)) = serde_json::from_slice::<Value>(raw) else { return Vec::new() };
    let mut out: Vec<String> = Vec::new();
    for key in NAMES_KEYS {
        for n in table.get(key).and_then(Value::as_array).into_iter().flatten() {
            if let Some(n) = n.as_str().map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
                if !out.contains(&n) {
                    out.push(n);
                }
            }
        }
    }
    out
}

/// gen3 export.py needle_shape: 'address', 'path' or 'word', printed in place of the value.
fn needle_shape(needle: &str) -> &'static str {
    if needle.contains('@') {
        "address"
    } else if needle.contains('/') || needle.starts_with('~') {
        "path"
    } else {
        "word"
    }
}

/// gen3 export.py private_needles + needle_forms: [(number, lower-cased bytes, shape)] for each needle line ('#' comments
/// and blank lines dropped), and each path needle's dash-encoded form under the same number.
fn needle_forms(text: &str) -> Needles {
    let mut out = Vec::new();
    let loaded = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'));
    for (i, needle) in loaded.enumerate() {
        let (number, low, shape) = (i + 1, needle.to_lowercase(), needle_shape(needle));
        out.push((number, low.as_bytes().to_vec(), shape));
        let dashed: String = low.trim_start_matches('~').chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        if shape == "path" && !dashed.trim_matches('-').is_empty() && dashed != low {
            out.push((number, dashed.into_bytes(), shape));
        }
    }
    out
}

/// gen3 export.py name_spans: [(start, end, entry number)] of each private name in `line`: a whole word, or a hyphenated
/// name's two words joined by '-', '.' or '_'.
fn name_spans(line: &str, names: &[String]) -> Vec<(usize, usize, usize)> {
    let b = line.as_bytes();
    let mut words = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_alphanumeric() {
            let s = i;
            while i < b.len() && b[i].is_ascii_alphanumeric() {
                i += 1;
            }
            words.push((line[s..i].to_ascii_lowercase(), s, i));
        } else {
            i += 1;
        }
    }
    let number = |n: &str| names.iter().position(|x| x == n).map(|p| p + 1);
    let mut found = Vec::new();
    for (k, (word, start, end)) in words.iter().enumerate() {
        if !word.contains('-') {
            if let Some(n) = number(word) {
                found.push((*start, *end, n));
            }
        }
        if let Some((next, nstart, nend)) = words.get(k + 1) {
            if *nstart == end + 1 && matches!(b[*end], b'-' | b'.' | b'_') {
                if let Some(n) = number(&format!("{word}-{next}")) {
                    found.push((*start, *nend, n));
                }
            }
        }
    }
    found
}

fn name_hits(line: &str, names: &[String]) -> Vec<usize> {
    let mut hits: Vec<usize> = name_spans(line, names).into_iter().map(|(_, _, n)| n).collect();
    hits.sort_unstable();
    hits.dedup();
    hits
}

fn needle_hits(folded: &[u8], needles: &[(usize, Vec<u8>, &'static str)]) -> Vec<(usize, &'static str)> {
    let mut hits: Vec<(usize, &'static str)> = needles
        .iter()
        .filter(|(_, n, _)| !n.is_empty() && folded.windows(n.len()).any(|w| w == n.as_slice()))
        .map(|(number, _, shape)| (*number, *shape))
        .collect();
    hits.sort_unstable();
    hits.dedup();
    hits
}

/// gen3 export.py shown: a path as a refusal may print it, each private name and needle in it written as its number.
fn shown(path: &str, names: &[String], needles: &[(usize, Vec<u8>, &'static str)]) -> String {
    let mut out = path.to_owned();
    let mut spans = name_spans(&out, names);
    spans.sort_unstable_by_key(|s| std::cmp::Reverse(s.0));
    for (start, end, n) in spans {
        out.replace_range(start..end, &format!("<private-name {n}>"));
    }
    for (number, needle, _) in needles {
        let text = String::from_utf8_lossy(needle).into_owned();
        while let Some(at) = out.to_lowercase().find(&text) {
            out.replace_range(at..at + text.len(), &format!("<needle {number}>"));
        }
    }
    out
}

/// gen3 export.py line_id: the first 12 hex digits of the line's sha256, upper-case.
fn line_id(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    fleetd_infra::crypto::sha256_hex(line)[..ADMIT_ID_LEN].to_uppercase()
}

/// The secret-shaped lines `commit` admits in SECRET_ADMIT: {line id: reason}. A malformed row admits nothing.
fn admitted(repo: &Path, commit: &str) -> std::collections::BTreeMap<String, String> {
    let got = git::run(repo, &["show", &format!("{commit}:{SECRET_ADMIT}")], Duration::from_secs(60), &[]);
    let mut out = std::collections::BTreeMap::new();
    if !got.ok() {
        return out;
    }
    for row in got.out.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if let Some((id, why)) = row.split_once([' ', '\t']) {
            if id.len() == ADMIT_ID_LEN && id.bytes().all(|b| b.is_ascii_hexdigit()) && !why.trim().is_empty() {
                out.insert(id.to_uppercase(), why.trim().to_owned());
            }
        }
    }
    out
}

/// The lines half: every path and added line of `base..commit` (with no base, every line of `commit`'s tree) against the
/// lists. -> the refusals (empty: the half passes), or why the change could not be read (the caller refuses on that too).
pub fn scan_lines(repo: &Path, base: Option<&str>, commit: &str, lists: &ExportLists) -> Result<Vec<String>, String> {
    let mut refusals = Vec::new();
    let names: &[String] = match &lists.names {
        Ok(n) => n,
        Err(why) => {
            refusals.push(why.clone());
            &[]
        }
    };
    let needles: &[(usize, Vec<u8>, &'static str)] = match &lists.needles {
        Ok(n) => n,
        Err(why) => {
            refusals.push(why.clone());
            &[]
        }
    };
    let bound = Duration::from_secs(120);
    let from = match base {
        Some(b) => b.to_owned(),
        None => {
            let (code, out, err) = git::run_bytes(repo, &["hash-object", "-t", "tree", "--stdin"], bound, &[], Some(b""));
            let empty = String::from_utf8_lossy(&out).trim().to_owned();
            if code != 0 || !is_oid(&empty) {
                return Err(format!("the empty tree's id cannot be read: {err}"));
            }
            empty
        }
    };
    let (code, diff, err) = git::run_bytes(
        repo,
        &["-c", "core.quotePath=false", "diff", "--no-color", "--no-ext-diff", "--no-renames", "--text", "-U0", &from, commit],
        bound,
        &[],
        None,
    );
    if code != 0 {
        return Err(format!("the change {}..{} cannot be read: {}", git::short(&from), git::short(commit), git::said(code, "", &err, 300)));
    }
    let admits = admitted(repo, commit);
    let (mut path, mut seen, mut at) = (String::new(), String::new(), 0usize);
    for raw in diff.split(|b| *b == b'\n') {
        if let Some(p) = raw.strip_prefix(b"+++ ") {
            let p = String::from_utf8_lossy(p).into_owned();
            path = p.strip_prefix("b/").unwrap_or(&p).to_owned();
            seen = shown(&path, names, needles);
            if path != "/dev/null" {
                for n in name_hits(&path, names) {
                    refusals.push(format!("PRIVATE_NAME: {seen}: the path names private-name entry {n}"));
                }
                for (n, shape) in needle_hits(path.to_lowercase().as_bytes(), needles) {
                    refusals.push(format!("PRIVATE_NEEDLE: {seen}: the path carries needle {n} ({shape})"));
                }
            }
            continue;
        }
        if raw.starts_with(b"@@ ") {
            // @@ -a,b +c,d @@: the next added line is line c of the new file.
            let text = String::from_utf8_lossy(raw);
            at = text.split(' ').find_map(|w| w.strip_prefix('+')).and_then(|w| w.split(',').next()).and_then(|n| n.parse().ok()).unwrap_or(0);
            continue;
        }
        let Some(line) = raw.strip_prefix(b"+") else { continue };
        if path.is_empty() || path == "/dev/null" {
            continue;
        }
        let where_ = format!("{seen}:{at}");
        let text = String::from_utf8_lossy(line);
        for n in name_hits(&text, names) {
            refusals.push(format!("PRIVATE_NAME: {where_} names private-name entry {n}"));
        }
        for (n, shape) in needle_hits(&line.to_ascii_lowercase(), needles) {
            refusals.push(format!("PRIVATE_NEEDLE: {where_} carries needle {n} ({shape})"));
        }
        let trimmed = text.strip_suffix('\r').unwrap_or(&text);
        if let Some((label, _)) = lists.patterns.iter().find(|(_, rx)| rx.is_match(trimmed)) {
            let lid = line_id(line);
            if !admits.contains_key(&lid) {
                refusals.push(format!("SECRET: {where_} matches {label:?}, line id {lid} (admit it in {SECRET_ADMIT} only if it is a fixture)"));
            }
        }
        at += 1;
    }
    Ok(refusals)
}
