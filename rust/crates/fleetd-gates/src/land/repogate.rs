
use super::git::{is_oid, py_strip, short};
use super::shared::realpath;
use fleetd_infra::crypto::{hex_encode, hmac_sha256_hex, random_bytes, sha256_hex};
use fleetd_infra::fs::{read_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_store::settings::{catalog::Catalog, products::Product};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const KEY_CMD: &str = "land.gate_cmd";
const KEY_BUDGET: &str = "land.gate_budget_s";
const KEY_CORES: &str = "land.gate_cores";
const KEY_INPUT: &str = "land.gate_input";
const KEY_TOOLS: &str = "land.gate_trusted_paths";
const KEY_TOOLS_SHA: &str = "land.gate_tools_sha";
const KEYS: [&str; 6] = [KEY_CMD, KEY_BUDGET, KEY_CORES, KEY_INPUT, KEY_TOOLS, KEY_TOOLS_SHA];

const REQUIRE_CONFIG: &str = "fleet.landGate";
const REQUIRED: &str = "required";
const RECEIPT_BYTES: u64 = 65_536;

const REPO_ENV: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

#[derive(Clone, Debug)]
pub(crate) struct Policy {
    pub project: String,
    pub command: String,
    pub budget_s: i64,
    pub cores: i64,
    pub input: String,
    pub tools: Vec<String>,
    pub tools_sha: String,
}

const REPOGATE_GIT_TIMEOUT: Duration = Duration::from_secs(60);
const REPOGATE_GIT_MAX_BYTES: usize = 32 << 20;
const REPOGATE_CMD_MAX_BYTES: usize = 16 << 20;

fn git_scrubbed(dir: &Path, args: &[&str], extra: &[(&str, &str)], input: Option<&[u8]>) -> Result<(bool, String, String), String> {
    git_scrubbed_with_timeout("git", dir, args, extra, input, REPOGATE_GIT_TIMEOUT)
}

fn git_scrubbed_with_timeout(
    git_exe: &str,
    dir: &Path,
    args: &[&str],
    extra: &[(&str, &str)],
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<(bool, String, String), String> {
    let mut cmd = Command::new(git_exe);
    cmd.arg("-C").arg(dir).args(args);
    for key in REPO_ENV {
        cmd.env_remove(key);
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let out = fleetd_infra::child::capped(&mut cmd, input, timeout, REPOGATE_GIT_MAX_BYTES)
        .map_err(|e| format!("git {}: {e}", args.first().copied().unwrap_or("")))?;
    if !out.finished() {
        return Err(format!(
            "git {} timed out after {}s",
            args.first().copied().unwrap_or(""),
            timeout.as_secs()
        ));
    }
    Ok((out.ok(), out.out_text(), out.err_text()))
}

/// Common git dir of `path`, scrubbed of any hook `GIT_DIR` so another repository's project never matches.
fn common_dir_scrubbed(path: &Path) -> Option<PathBuf> {
    let (ok, out, _) = git_scrubbed(path, &["rev-parse", "--git-common-dir"], &[], None).ok()?;
    if !ok {
        return None;
    }
    let trimmed = py_strip(&out);
    if trimmed.is_empty() {
        return None;
    }
    let p = PathBuf::from(trimmed);
    Some(realpath(&if p.is_absolute() { p } else { path.join(p) }))
}

fn required(top: &Path) -> bool {
    git_scrubbed(top, &["config", "--get", REQUIRE_CONFIG], &[], None)
        .is_ok_and(|(ok, out, _)| ok && py_strip(&out) == REQUIRED)
}

fn read_strict_object(path: &Path, what: &str) -> Result<Map<String, Value>, String> {
    let raw = match read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("{what} {} does not read ({e})", path.display())),
    };
    match serde_json::from_slice::<Value>(&raw) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err(format!("{what} {} is not a JSON object", path.display())),
        Err(e) => Err(format!("{what} {} does not read ({e})", path.display())),
    }
}

fn valid_tool_path(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.contains('\0')
        && p.split('/').all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// One registered project's name and its settings file's keys.
pub(crate) type ProjectSettings = (String, Map<String, Value>);

/// The project settings of the repository at `top` that name any of `keys` (with no key, all of them): each registered project of
/// `<fleet_home>/_global/registry.json` whose checkout shares `top`'s git common dir, with its
/// `<fab_home>/<project>/settings.json` (`fab settings set KEY VALUE --project P`), sorted by name. Never read from the
/// pushed tree and never inheriting a hook's `GIT_DIR`; a registry or settings file that does not read refuses.
pub(crate) fn registered_settings(top: &Path, fleet_home: &Path, fab_home: &Path, keys: &[&str]) -> Result<Vec<ProjectSettings>, String> {
    let reg_path = fleet_home.join("_global").join("registry.json");
    let reg_doc = read_strict_object(&reg_path, "the fleet registry")?;
    let projects = match reg_doc.get("projects") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err(format!("the fleet registry {} has no projects object", reg_path.display())),
    };
    let mut want = BTreeSet::new();
    want.insert(realpath(top));
    if let Some(c) = common_dir_scrubbed(top) {
        want.insert(c);
    }

    let mut found: Vec<ProjectSettings> = Vec::new();
    let mut names: Vec<&String> = projects.keys().collect();
    names.sort();
    for name in names {
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
            continue;
        }
        let Some(rec) = projects.get(name).and_then(Value::as_object) else { continue };
        let Some(rec_path) = rec.get("path").and_then(Value::as_str) else { continue };
        let settings_path = fab_home.join(name).join("settings.json");
        let doc = read_strict_object(&settings_path, &format!("project {name}'s settings"))?;
        if !keys.is_empty() && !keys.iter().any(|k| doc.contains_key(*k)) {
            continue;
        }
        let Some(other_common) = common_dir_scrubbed(Path::new(rec_path)) else { continue };
        if !want.contains(&other_common) {
            continue;
        }
        // Resolve every requested catalog key through the same `Product::fab` resolver `fab settings get` uses
        // (including `{add, drop}` list deltas, keyed merges, and `_settings_until`), failing closed on malformed values.
        let fab = Product::fab(fab_home, Some(&fleet_home.join("_global")), Catalog::shipped_fab_arc());
        let mut doc = doc;
        let to_resolve: Vec<String> = if keys.is_empty() {
            doc.keys().cloned().collect()
        } else {
            keys.iter().filter(|k| doc.contains_key(**k)).map(|k| (*k).to_owned()).collect()
        };
        for key in to_resolve {
            if fab.cat.resolve_key(&key).is_some() {
                let resolved = fab.lookup_strict(&key, Some(name))?;
                doc.insert(key, resolved);
            }
        }
        found.push((name.clone(), doc));
    }
    Ok(found)
}

/// Resolve the trusted per-repo gate policy for `top` from its registered projects' settings
/// ([`registered_settings`]), never from the pushed tree and never inheriting hook `GIT_DIR`.
pub(crate) fn policy(top: &Path, fleet_home: &Path, fab_home: &Path) -> Result<Option<Policy>, String> {
    policy_by(top, fleet_home, fab_home, true)
}

/// The same. Not `pinned`: a command with no trusted files is one too, and then the change's own copies run.
pub(crate) fn policy_by(top: &Path, fleet_home: &Path, fab_home: &Path, pinned: bool) -> Result<Option<Policy>, String> {
    let found = registered_settings(top, fleet_home, fab_home, &KEYS)?;

    let named: Vec<&(String, Map<String, Value>)> = found
        .iter()
        .filter(|(_, d)| d.get(KEY_CMD).and_then(Value::as_str).is_some_and(|c| !c.trim().is_empty()))
        .collect();
    let req = required(top);
    if named.is_empty() {
        if req {
            return Err(format!(
                "this clone requires a trusted gate (git config {REQUIRE_CONFIG}={REQUIRED}) and no registered project of it sets {KEY_CMD}"
            ));
        }
        return Ok(None);
    }

    // All matching projects that name a gate must agree on every gate key.
    let pick_str = |key: &str, default: &str| -> Result<String, String> {
        let mut seen = BTreeSet::new();
        for (name, doc) in &named {
            let val = match doc.get(key) {
                None => default.to_owned(),
                Some(Value::String(s)) => s.clone(),
                Some(_) => return Err(format!("project {name} sets {key} to a non-text value")),
            };
            seen.insert(val);
        }
        if seen.len() > 1 {
            return Err(format!("projects of this repository disagree on {key}"));
        }
        Ok(seen.into_iter().next().unwrap_or_else(|| default.to_owned()))
    };
    let pick_int = |key: &str, default: i64, min: i64, max: i64| -> Result<i64, String> {
        let mut seen = BTreeSet::new();
        for (name, doc) in &named {
            let val = match doc.get(key) {
                None => default,
                Some(v) => v
                    .as_i64()
                    .filter(|n| (min..=max).contains(n))
                    .ok_or_else(|| format!("project {name} sets {key} outside {min}..={max}"))?,
            };
            seen.insert(val);
        }
        if seen.len() > 1 {
            return Err(format!("projects of this repository disagree on {key}"));
        }
        Ok(seen.into_iter().next().unwrap_or(default))
    };

    let command = pick_str(KEY_CMD, "")?.trim().to_owned();
    let budget_s = pick_int(KEY_BUDGET, 2400, 60, 7200)?;
    let cores = pick_int(KEY_CORES, 24, 1, 64)?;
    let input = pick_str(KEY_INPUT, "")?.trim().to_owned();
    let tools_sha = pick_str(KEY_TOOLS_SHA, "")?.trim().to_owned();

    let mut tools_seen: BTreeSet<Vec<String>> = BTreeSet::new();
    for (name, doc) in &named {
        let list = match doc.get(KEY_TOOLS) {
            None => Vec::new(),
            Some(Value::Array(arr)) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let s = item
                        .as_str()
                        .filter(|s| valid_tool_path(s))
                        .ok_or_else(|| format!("project {name} sets {KEY_TOOLS} with an unsafe path"))?;
                    out.push(s.to_owned());
                }
                out
            }
            Some(_) => return Err(format!("project {name} sets {KEY_TOOLS} to a non-list value")),
        };
        tools_seen.insert(list);
    }
    if tools_seen.len() > 1 {
        return Err(format!("projects of this repository disagree on {KEY_TOOLS}"));
    }
    let tools = tools_seen.into_iter().next().unwrap_or_default();
    let proj_names = named.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(",");
    if tools.is_empty() && !pinned {
        return Ok(Some(Policy { project: proj_names, command, budget_s, cores, input, tools, tools_sha: String::new() }));
    }
    if tools.is_empty() {
        return Err(format!("project {proj_names} sets {KEY_CMD} and no {KEY_TOOLS}"));
    }
    if !is_oid(&tools_sha) {
        return Err(format!(
            "project {proj_names} sets {KEY_CMD} and no {KEY_TOOLS_SHA} (a full commit id): the gate's runner would have no trusted pin"
        ));
    }
    let (held, _, _) = git_scrubbed(top, &["cat-file", "-e", &format!("{tools_sha}^{{commit}}")], &[], None)?;
    if !held {
        return Err(format!(
            "{KEY_TOOLS_SHA} {tools_sha} is not a commit this clone holds; fetch it (git -C {} fetch origin {tools_sha})",
            top.display()
        ));
    }
    Ok(Some(Policy { project: proj_names, command, budget_s, cores, input, tools, tools_sha }))
}

/// Compose `(gated_commit, gated_tree)`: `tree` with every path under `tools` replaced by `pin`'s entries.
fn gated_commit(top: &Path, pin: &str, head: &str, tree: &str, tools: &[String]) -> Result<(String, String), String> {
    let entries = |rev: &str| -> Result<Vec<String>, String> {
        let mut args: Vec<&str> = vec!["ls-tree", "-r", "-z", "--full-tree", rev, "--"];
        args.extend(tools.iter().map(String::as_str));
        let (ok, out, err) = git_scrubbed(top, &args, &[], None)?;
        if !ok {
            return Err(format!("git ls-tree {rev}: {}", err.trim()));
        }
        Ok(out.split('\0').filter(|e| !e.is_empty()).map(str::to_owned).collect())
    };
    let nonce = hex_encode(&random_bytes::<8>().unwrap_or([0; 8]));
    let scratch = std::env::temp_dir().join(format!("fleet-gate-idx-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&scratch).map_err(|e| format!("mkdir {}: {e}", scratch.display()))?;
    let idx = scratch.join("index");
    let idx_s = idx.to_string_lossy().into_owned();
    let idx_env = [("GIT_INDEX_FILE", idx_s.as_str())];

    let composed = (|| -> Result<(String, String), String> {
        let (ok, _, err) = git_scrubbed(top, &["read-tree", tree], &idx_env, None)?;
        if !ok {
            return Err(format!("git read-tree: {}", err.trim()));
        }
        let mut lines: Vec<String> = entries(tree)?
            .into_iter()
            .filter_map(|e| e.split_once('\t').map(|(_, p)| format!("0 {}\t{p}", "0".repeat(40))))
            .collect();
        lines.extend(entries(pin)?);
        if !lines.is_empty() {
            let mut payload = lines.join("\0");
            payload.push('\0');
            let (ok, _, err) = git_scrubbed(top, &["update-index", "-z", "--index-info"], &idx_env, Some(payload.as_bytes()))?;
            if !ok {
                return Err(format!("git update-index: {}", err.trim()));
            }
        }
        let (ok, out, err) = git_scrubbed(top, &["write-tree"], &idx_env, None)?;
        if !ok {
            return Err(format!("git write-tree: {}", err.trim()));
        }
        let gated_tree = py_strip(&out).to_owned();
        let msg = format!(
            "gate: {} with the trusted tools of {} ({})",
            short(head),
            short(pin),
            tools.join(" "),
        );
        let ident = [
            ("GIT_AUTHOR_NAME", "fleet gate"),
            ("GIT_AUTHOR_EMAIL", "gate@example.invalid"),
            ("GIT_COMMITTER_NAME", "fleet gate"),
            ("GIT_COMMITTER_EMAIL", "gate@example.invalid"),
            ("GIT_AUTHOR_DATE", "@0 +0000"),
            ("GIT_COMMITTER_DATE", "@0 +0000"),
        ];
        let (ok, out, err) = git_scrubbed(top, &["commit-tree", &gated_tree, "-p", head, "-m", &msg], &ident, None)?;
        if !ok {
            return Err(format!("git commit-tree: {}", err.trim()));
        }
        let commit = py_strip(&out).to_owned();
        let refname = format!("refs/fleet-gate/{commit}");
        let (ok, _, err) = git_scrubbed(top, &["update-ref", &refname, &commit], &[], None)?;
        if !ok {
            return Err(format!("git update-ref: {}", err.trim()));
        }
        Ok((commit, gated_tree))
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    composed
}

fn drop_gated(top: &Path, commit: &str) {
    let _ = git_scrubbed(top, &["update-ref", "-d", &format!("refs/fleet-gate/{commit}")], &[], None);
}

pub(in crate::land) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(in crate::land) fn receipt_mac(key: &[u8], doc: &Map<String, Value>) -> String {
    let mut body = doc.clone();
    body.remove("mac");
    let canonical = fleetd_infra::pyjson::dumps_value(&Value::Object(body), None, true);
    hmac_sha256_hex(key, canonical.as_bytes())
}

pub(in crate::land) fn host_verdict_key(fab_home: &Path) -> Result<Vec<u8>, String> {
    let dir = fab_home.join("_global").join(".state");
    let path = dir.join("push-verdict.key");
    match read_regular(&path) {
        Ok(bytes) if !bytes.is_empty() => Ok(bytes),
        Ok(_) => Err("push-verdict.key is empty".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
            let key = random_bytes::<32>().map_err(|e| format!("random key: {e}"))?;
            replace_atomic(&path, &key, ReplaceOptions { mode: 0o600 }).map_err(|e| format!("write key: {e}"))?;
            Ok(key.to_vec())
        }
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

fn receipt_path(fab_home: &Path, bound: &Value) -> PathBuf {
    let canonical = fleetd_infra::pyjson::dumps_value(bound, None, true);
    let name = format!("{}.json", sha256_hex(canonical.as_bytes()));
    fab_home.join("_global").join(".state").join("land-gate-receipts").join(name)
}

fn find_receipt(fab_home: &Path, key: &[u8], bound: &Value) -> Option<Value> {
    let path = receipt_path(fab_home, bound);
    // fail-open-allow: a missing, unreadable, or tampered receipt is never a pass; it falls through to running the gate
    let (raw, truncated) = read_no_follow(&path, RECEIPT_BYTES, false).ok()?;
    if truncated {
        return None;
    }
    let Value::Object(doc) = serde_json::from_slice(&raw).ok()? else { return None };
    let mac = doc.get("mac").and_then(Value::as_str)?;
    let want = receipt_mac(key, &doc);
    if !constant_time_eq(mac.as_bytes(), want.as_bytes()) {
        return None;
    }
    if doc.get("binding") != Some(bound) || doc.get("rc").and_then(Value::as_i64) != Some(0) {
        return None;
    }
    doc.get("job").and_then(Value::as_str)?;
    Some(Value::Object(doc))
}

fn keep_receipt(fab_home: &Path, key: &[u8], bound: &Value, job: &str, seconds: f64) -> Result<(), String> {
    let path = receipt_path(fab_home, bound);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| (d.as_secs_f64() * 10.0).round() / 10.0).unwrap_or(0.0);
    let mut doc = Map::new();
    doc.insert("binding".into(), bound.clone());
    doc.insert("job".into(), json!(job));
    doc.insert("rc".into(), json!(0));
    doc.insert("at".into(), json!(at));
    doc.insert("seconds".into(), json!((seconds * 10.0).round() / 10.0));
    let mac = receipt_mac(key, &doc);
    doc.insert("mac".into(), json!(mac));
    let doc_val = Value::Object(doc);
    if !fleetd_infra::json::encode(&doc_val).is_ok_and(|row| (row.len() as u64) < RECEIPT_BYTES) {
        return Err(format!("receipt exceeds {RECEIPT_BYTES}-byte cap"));
    }
    let bytes = fleetd_infra::pyjson::dumps_value(&doc_val, None, true);
    replace_atomic(&path, bytes.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// Whether `run_gate_said`'s refusal is the gate's own red verdict on the change (the command ran and failed), as against a gate
/// that judged nothing (not composed, not run, timed out, output unreadable, its receipt key unreadable).
pub(crate) fn judged_red(refusal: &str) -> bool {
    refusal.starts_with("[fab push-tests] REFUSED: REPO GATE FAILED")
}

/// Why [run_gate_said] refuses: its one line, and the end of what a command that failed printed.
pub(crate) struct No {
    pub line: String,
    pub out: String,
}

impl From<String> for No {
    fn from(line: String) -> Self {
        Self { line, out: String::new() }
    }
}

const OUT_KEPT: usize = 65_536;

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_gate_said(
    top: &Path,
    fab_home: &Path,
    dest: &str,
    base: &str,
    head: &str,
    tree: &str,
    pol: &Policy,
) -> Result<String, No> {
    let bound = json!({
        "dest": dest,
        "tree": tree,
        "base": base,
        "head": head, // The command sees LAND_HEAD even when base and tree are unchanged.
        "command": pol.command,
        "input": pol.input,
        "tools": pol.tools,
        "tools_sha": pol.tools_sha,
        "budget_s": pol.budget_s,
        "cores": pol.cores,
    });
    let key = host_verdict_key(fab_home)?;
    if let Some(kept) = find_receipt(fab_home, &key, &bound) {
        let job = kept.get("job").and_then(Value::as_str).unwrap_or("receipt");
        return Ok(format!("[fab push-tests] REPO GATE REUSED ({}, {job})", pol.project));
    }
    let gated_sha = if pol.tools.is_empty() {
        head.to_owned()
    } else {
        gated_commit(top, &pol.tools_sha, head, tree, &pol.tools).map_err(|e| format!("[fab push-tests] REFUSED: GATE NOT COMPOSED: {e}"))?.0
    };
    let nonce = hex_encode(&random_bytes::<8>().unwrap_or([0; 8]));
    let work_tmp = std::env::temp_dir().join(format!("fleet-gate-run-{}-{nonce}", std::process::id()));
    let idx_tmp = std::env::temp_dir().join(format!("fleet-gate-runidx-{}-{nonce}", std::process::id()));
    std::fs::create_dir_all(&work_tmp).map_err(|e| format!("[fab push-tests] REFUSED: GATE NOT COMPOSED: {e}"))?;
    let began = Instant::now();
    let run_res = (|| -> Result<String, No> {
        let wt = work_tmp.to_string_lossy().into_owned();
        let ix = idx_tmp.to_string_lossy().into_owned();
        let (ok, _, err) = git_scrubbed(
            top,
            &["--work-tree", &wt, "checkout", "-f", &gated_sha, "--", "."],
            &[("GIT_INDEX_FILE", ix.as_str())],
            None,
        )?;
        if !ok {
            return Err(format!("[fab push-tests] REFUSED: GATE NOT COMPOSED: checkout gated commit: {}", err.trim()).into());
        }
        let mut cmd = Command::new("bash");
        cmd.args(["-c", &pol.command]).current_dir(&work_tmp);
        for k in REPO_ENV {
            cmd.env_remove(k);
        }
        cmd.env("LAND_BASE", base).env("LAND_HEAD", head);
        let budget = Duration::from_secs(u64::try_from(pol.budget_s).unwrap_or(60).max(1));
        let out = fleetd_infra::child::capped(&mut cmd, None, budget, REPOGATE_CMD_MAX_BYTES)
            .map_err(|e| format!("[fab push-tests] REFUSED: GATE NOT RUN: {e}"))?;
        let elapsed = began.elapsed().as_secs_f64();
        if !out.finished() {
            return Err(format!(
                "[fab push-tests] REFUSED: REPO GATE TIMED OUT after {}s",
                budget.as_secs()
            )
            .into());
        }
        let code = out.code();
        let mut combined = out.out;
        if !combined.is_empty() && !combined.ends_with(b"\n") && !out.err.is_empty() {
            combined.push(b'\n');
        }
        combined.extend_from_slice(&out.err);
        // An exit status the gate never gave (a signal ended it) is no verdict on the change: infrastructure, never a red.
        if code.is_none() {
            return Err("[fab push-tests] REFUSED: GATE NOT RUN: the trusted gate gave no exit status".to_owned().into());
        }
        if code != Some(0) {
            let out = String::from_utf8_lossy(&combined[combined.len().saturating_sub(OUT_KEPT)..]).into_owned();
            let tail = out.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("gate failed");
            return Err(No { line: format!("[fab push-tests] REFUSED: REPO GATE FAILED (exit {code:?}): {tail}"), out });
        }
        let job = format!("job_{}", &sha256_hex(format!("{gated_sha}:{elapsed}").as_bytes())[..24]);
        let _ = keep_receipt(fab_home, &key, &bound, &job, elapsed);
        Ok(format!("[fab push-tests] REPO GATE PASS ({}, {job}, {:.1}s)", pol.project, elapsed))
    })();
    drop_gated(top, &gated_sha);
    let _ = std::fs::remove_dir_all(&work_tmp);
    let _ = std::fs::remove_file(&idx_tmp);
    run_res
}

#[cfg(test)]
mod hang_timeout_wave2_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::thread;

    fn kill_pid_if_present(pid_file: &Path) {
        if let Ok(text) = std::fs::read_to_string(pid_file) {
            if let Ok(pid) = text.trim().parse::<i32>() {
                let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            }
        }
    }

    fn wait_pid(pid_file: &Path, limit: Duration) -> Option<i32> {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            if let Some(pid) = std::fs::read_to_string(pid_file).ok().and_then(|t| t.trim().parse().ok()) {
                return Some(pid);
            }
            thread::sleep(Duration::from_millis(10));
        }
        None
    }

    fn proc_dead(pid: i32, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            let state = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|s| s.rsplit_once(") ").and_then(|(_, rest)| rest.chars().next()));
            if matches!(state, None | Some('Z') | Some('X')) {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn git_scrubbed_avoids_pipe_deadlock_on_large_stdin_and_stdout() {
        let dir = std::env::temp_dir().join(format!("repogate-deadlock-sentinel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("git.pid");
        let stub = dir.join("fake-git-deadlock");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\necho $$ > {}\ndd if=/dev/zero bs=262144 count=1 2>/dev/null\ncat >/dev/null\nexit 0\n",
                pid_file.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();
        let stub_str = stub.to_string_lossy().into_owned();

        let dir_clone = dir.clone();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let payload = vec![b'x'; 262_144];
            let _ = tx.send(git_scrubbed_with_timeout(
                &stub_str,
                &dir_clone,
                &["repogate-deadlock-sentinel"],
                &[],
                Some(&payload),
                Duration::from_secs(5),
            ));
        });
        let res = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(r) => r,
            Err(_) => {
                kill_pid_if_present(&pid_file);
                let _ = std::fs::remove_dir_all(&dir);
                panic!("git_scrubbed deadlocked >2s writing 256 KiB stdin while child wrote 256 KiB stdout");
            }
        };
        let _ = std::fs::remove_dir_all(&dir);
        let (ok, out, _) = res.expect("git_scrubbed succeeds");
        assert!(ok, "stub exited 0");
        assert_eq!(out.len(), 262_144);
    }

    #[test]
    fn git_scrubbed_with_timeout_kills_stalling_grandchild() {
        let dir = std::env::temp_dir().join(format!("repogate-git-timeout-sentinel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("git.pid");
        let stub = dir.join("fake-git-hang");
        std::fs::write(
            &stub,
            format!("#!/bin/sh\nsleep 60 & echo $! > {}\nwait\n", pid_file.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&stub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&stub, perms).unwrap();
        let stub_str = stub.to_string_lossy().into_owned();

        let res = git_scrubbed_with_timeout(
            &stub_str,
            &dir,
            &["repogate-git-timeout-sentinel"],
            &[],
            None,
            Duration::from_millis(250),
        );
        let pid = wait_pid(&pid_file, Duration::from_secs(1)).expect("grandchild pid recorded");
        let dead = proc_dead(pid, Duration::from_secs(1));
        if !dead {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "stalling git_scrubbed must time out, got {res:?}");
        assert!(dead, "stalling git_scrubbed grandchild {pid} must be killed");
    }

    #[test]
    fn run_gate_enforces_budget_and_kills_grandchild() {
        let dir = std::env::temp_dir().join(format!("repogate-timeout-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let fab_home = dir.join("fab");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&fab_home).unwrap();
        let run_git = |args: &[&str]| -> String {
            let o = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .output()
                .unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).trim().to_owned()
        };
        run_git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("tool.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "init"]);
        let head = run_git(&["rev-parse", "HEAD"]);
        let tree = run_git(&["rev-parse", "HEAD^{tree}"]);
        let pid_file = dir.join("gate.pid");
        let pol = Policy {
            project: "p".into(),
            command: format!("sleep 60 & echo $! > {}; wait", pid_file.display()),
            budget_s: 1,
            cores: 1,
            input: String::new(),
            tools: vec!["tool.sh".into()],
            tools_sha: head.clone(),
        };
        let (tx, rx) = mpsc::channel();
        let repo_c = repo.clone();
        let fab_c = fab_home.clone();
        let head_c = head.clone();
        let tree_c = tree.clone();
        thread::spawn(move || {
            let _ = tx.send(run_gate_said(&repo_c, &fab_c, "origin", &head_c, &head_c, &tree_c, &pol).map_err(|n| n.line));
        });
        let res = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(r) => r,
            Err(_) => {
                kill_pid_if_present(&pid_file);
                let _ = std::fs::remove_dir_all(&dir);
                panic!("repogate::run_gate_said hung >2s past budget_s=1");
            }
        };
        let pid = wait_pid(&pid_file, Duration::from_secs(1)).expect("grandchild pid recorded");
        let dead = proc_dead(pid, Duration::from_secs(1));
        if !dead {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_err(), "timed-out repo gate must refuse, got {res:?}");
        assert!(dead, "repo gate grandchild {pid} must be killed at timeout");
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    fn mk_repo(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("repogate-hardening-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run_git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("tool.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "init"]);
        (dir, repo)
    }

    #[test]
    fn gated_commit_handles_non_ascii_ref_crossing_byte_12() {
        let (dir, repo) = mk_repo("utf8");
        let utf8_ref = "aaaaaaaaaaaé";
        let (ok, _, err) = git_scrubbed(&repo, &["update-ref", &format!("refs/heads/{utf8_ref}"), "HEAD"], &[], None).unwrap();
        assert!(ok, "update-ref failed: {err}");
        let (ok, tree_raw, err) = git_scrubbed(&repo, &["rev-parse", "HEAD^{tree}"], &[], None).unwrap();
        assert!(ok, "rev-parse failed: {err}");
        let tree = py_strip(&tree_raw).to_owned();
        let res = gated_commit(&repo, utf8_ref, utf8_ref, &tree, &["tool.sh".into()]);
        if let Ok((commit, _)) = &res {
            drop_gated(&repo, commit);
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(res.is_ok(), "gated_commit must handle non-ASCII ref, got {res:?}");
    }

    #[test]
    fn policy_ignores_parent_traversal_project_name() {
        let (dir, repo) = mk_repo("traversal");
        let fleet = dir.join("fleet");
        let fab = dir.join("fab");
        std::fs::create_dir_all(fleet.join("_global")).unwrap();
        std::fs::create_dir_all(&fab).unwrap();
        std::fs::write(
            fleet.join("_global/registry.json"),
            json!({"projects": {"..": {"path": repo.to_string_lossy()}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.join("settings.json"),
            json!({"land.gate_cmd": "echo pwned"}).to_string(),
        )
        .unwrap();
        let got = policy(&repo, &fleet, &fab);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(got, Ok(None)), "project name '..' must not traverse out of fab_home, got {got:?}");
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;

    /// A gate's receipt binds the head it ran, because the command reads LAND_HEAD: the same head is not run twice, and
    /// another head over the same base and tree is.
    #[test]
    fn a_receipt_is_reused_for_its_own_head_and_for_no_other() {
        let dir = std::env::temp_dir().join(format!("repogate-receipt-head-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (repo, fab_home, ran) = (dir.join("repo"), dir.join("fab"), dir.join("ran"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&fab_home).unwrap();
        let git = |args: &[&str]| {
            let (ok, out, err) = git_scrubbed(&repo, args, &[
                ("GIT_AUTHOR_NAME", "Test"), ("GIT_AUTHOR_EMAIL", "test@example.invalid"),
                ("GIT_COMMITTER_NAME", "Test"), ("GIT_COMMITTER_EMAIL", "test@example.invalid"),
            ], None).unwrap();
            assert!(ok, "git {args:?}: {err}");
            out.trim().to_owned()
        };
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("app.txt"), "v1\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "one"]);
        let (first, tree) = (git(&["rev-parse", "HEAD"]), git(&["rev-parse", "HEAD^{tree}"]));
        git(&["commit", "-q", "--allow-empty", "-m", "the same tree again"]);
        let second = git(&["rev-parse", "HEAD"]);
        let pol = Policy {
            project: "p".into(), command: format!("echo $LAND_HEAD >> {}", ran.display()), budget_s: 60, cores: 1,
            input: String::new(), tools: Vec::new(), tools_sha: String::new(),
        };
        let gate = |head: &str| run_gate_said(&repo, &fab_home, "origin", &first, head, &tree, &pol).map_err(|no| no.line);
        let said = [gate(&first), gate(&first), gate(&second)];
        let heads = std::fs::read_to_string(&ran).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(said[1].as_ref().is_ok_and(|s| s.contains("REPO GATE REUSED")), "{said:?}");
        assert_eq!(heads.lines().collect::<Vec<_>>(), [first.as_str(), second.as_str()], "{said:?}");
    }
}
