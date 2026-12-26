
pub mod adopt;
pub mod book;
pub mod sdbus;
pub mod watch;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use fleetd_infra::fs::{read_regular, regular_files, replace_unsynced, ReplaceOptions};
use fleetd_infra::shell;
use serde_json::{json, Value};

/// Setting: the published book, relative to the fleet global dir.
pub const BOOK_FILE_KEY: &str = "hub_cost.book_file";
/// Setting: seconds a published book is fresh.
pub const BOOK_TTL_KEY: &str = "hub_cost.book_ttl_s";
pub const BOOK_VERSION: i64 = 1;

/// The trap wrappers' folder under the hook chain's state root (`ChainConfig::state_root`, the root
/// `hubcost.trap_env` hands rules/hub_cost.ts). Never the front's own state root: nothing is written there.
pub const TRAP_SCRIPTS: &str = ".state/hub-cost/scripts";

/// The hook chain's state root under a global dir, `<global>/.state/hooks` (`ChainConfig::for_global`).
pub fn trap_root(global_dir: &Path) -> PathBuf {
    global_dir.join(".state").join("hooks")
}

/// The command a hub-cost trap wrapper runs. rules/hub_cost.ts rewrites a seat's Bash call to
/// `bash '<trap_root>/.state/hub-cost/scripts/<id>.sh' '<cmd>'`, whose script ends `eval "$1"`, and Claude Code hands
/// the rewritten line to PostToolUse and PostToolUseFailure as `tool_input.command`. Matched by shape and folder only:
/// `sweep` deletes `<id>.sh` once the call ends, so the script is usually gone when the result is read.
/// A chat proof the hook put in front of the command (fleetd_chat::delivery::own_call_prefix) is not part of it.
pub fn trap_operand<'a>(trap_root: &Path, call: &'a shell::Command) -> Option<&'a str> {
    raw_operand(trap_root, call).map(fleetd_chat::delivery::without_own_call)
}

fn raw_operand<'a>(trap_root: &Path, call: &'a shell::Command) -> Option<&'a str> {
    let [script, operand] = call.args() else { return None };
    if call.program() != "bash" || script.dynamic || operand.dynamic || !script.text.ends_with(".sh") {
        return None;
    }
    let path = Path::new(&script.text);
    let name = path.strip_prefix(trap_root.join(TRAP_SCRIPTS)).ok()?;
    (path.is_absolute() && name.components().count() == 1).then_some(operand.text.as_str())
}

/// [`trap_operand`] of a whole command line: the command the seat ran, or `None` when the line is not one trap call.
pub fn trap_payload(trap_root: &Path, command: &str) -> Option<String> {
    raw_payload(trap_root, command).map(|raw| fleetd_chat::delivery::without_own_call(&raw).to_owned())
}

/// `command` with `prefix` in front of what the seat asked for: inside the trap wrapper when it is one trap call, so the
/// readers of that exact form still read it.
pub(crate) fn prefixed(trap_root: &Path, command: &str, prefix: &str) -> String {
    use crate::hosted::shell_quote;
    raw_payload(trap_root, command)
        .and_then(|inner| Some(format!("{}{}", command.strip_suffix(&shell_quote(&inner))?, shell_quote(&format!("{prefix}{inner}")))))
        .unwrap_or_else(|| format!("{prefix}{command}"))
}

fn raw_payload(trap_root: &Path, command: &str) -> Option<String> {
    let read = shell::read(command, None, &BTreeMap::new(), 1);
    let [call] = read.commands.as_slice() else { return None };
    (read.unread.is_none() && call.origin == "top").then(|| raw_operand(trap_root, call).map(str::to_owned))?
}

/// Recorders attribute the exit and stderr to this operand, unlike a hint. Require the exact
/// hub_cost.ts prefix for this tool use and hosted.rs quoting: no outer redirects or other shell syntax.
pub(crate) fn recorded_operand(global_dir: &Path, id: &str, command: &str) -> Option<String> {
    use crate::hosted::shell_quote;
    let args = command.strip_prefix("bash ")?;
    if id.is_empty() || id.contains('/') {
        return None;
    }
    let root = trap_root(global_dir);
    let script = root.join(TRAP_SCRIPTS).join(format!("{id}.sh"));
    let tail = args.strip_prefix(&shell_quote(script.to_str()?))?.strip_prefix(' ')?;
    let inner = raw_payload(&root, command)?;
    (tail == shell_quote(&inner)).then(|| fleetd_chat::delivery::without_own_call(&inner).to_owned())
}

fn setting<'a>(settings: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a Value> {
    settings.get(key).or_else(|| crate::facts::catalog_default(key))
}

fn safe_rel_book(raw: &str) -> Option<&str> {
    let rel = raw.trim();
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    let mut has_normal = false;
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(_) => has_normal = true,
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    has_normal.then_some(rel)
}

/// The one path of the published book.
pub fn book_path(global_dir: &Path, settings: &BTreeMap<String, Value>) -> PathBuf {
    let rel = setting(settings, BOOK_FILE_KEY).and_then(Value::as_str).and_then(safe_rel_book);
    global_dir.join(rel.unwrap_or(".state/hooks/hub-cost-book.json"))
}

/// Seconds a published book is fresh (`hub_cost.book_ttl_s`).
pub fn book_ttl_s(settings: &BTreeMap<String, Value>) -> f64 {
    setting(settings, BOOK_TTL_KEY).and_then(Value::as_f64).filter(|f| f.is_finite() && *f > 0.0).unwrap_or(300.0)
}

/// Publish the book at [`book_path`]: when `<global_dir>/.state/hooks/.state` holds a learned snapshot, ledger,
/// seed, or `hub_cost.fab_cost_journal` is configured, fold, feed fab cost events, and publish via
/// [`book::SharedBook::publish_batched`] (compacting when `fold_due`); otherwise preserve the cells the prior
/// published book held (none on a first publish or over a corrupt version), stamped `published_at = now` and `ttl_s`.
/// Returns `now` once written.
pub fn publish_book(global_dir: &Path, settings: &BTreeMap<String, Value>, now: f64) -> Result<f64, String> {
    let path = book_path(global_dir, settings);
    let ttl_s = book_ttl_s(settings);
    let hooks_state = global_dir.join(".state/hooks");
    let conf = book::BookConf::from_settings(settings);
    if book::has_backing_files(&hooks_state) || !conf.fab_cost_journal.is_empty() {
        let shared = book::SharedBook::load(&hooks_state, &conf);
        let _ = shared.feed_fab_cost(&conf);
        if shared.fold_due(&conf) {
            shared
                .compact_batched(&conf, now)
                .map_err(|e| format!("{}: {e}", hooks_state.display()))?;
        }
        if shared.has_backing_data() {
            shared
                .publish_batched(&path, ttl_s, now, true)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            return Ok(now);
        }
    }
    let prev = read_regular(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .filter(|doc| doc.get("v").and_then(Value::as_i64) == Some(BOOK_VERSION));
    let cells = |key: &str| prev.as_ref().and_then(|d| d.get(key)).filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
    let doc = json!({
        "v": BOOK_VERSION,
        "published_at": now,
        "ttl_s": ttl_s,
        "rows": cells("rows"),
        "programs": cells("programs"),
    });
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let _write = crate::published::write_guard();
    let bytes = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    replace_unsynced(&path, &bytes, ReplaceOptions { mode: 0o644 }).map_err(|e| format!("{}: {e}", path.display()))?;
    let delta = book::book_delta_path(&path);
    let _ = fs::remove_file(&delta);
    book::prune_stale_staged_tmps(&path);
    book::prune_stale_staged_tmps(&delta);
    crate::published::note(&path, doc);
    Ok(now)
}

/// Read a call's shape keys from `<root>/.state/hubcost/pending/<id>.json` (preferred) or `<root>/.state/hub-cost/<id>.k`.
pub(crate) fn read_call_keys(root: &Path, id: &str) -> Vec<Value> {
    let from_file = |p: PathBuf| -> Option<Vec<Value>> {
        let bytes = read_regular(&p).ok()?;
        let doc: Value = serde_json::from_slice(&bytes).ok()?;
        let keys = doc.get("keys")?.as_array()?.clone();
        (!keys.is_empty()).then_some(keys)
    };
    from_file(root.join(".state/hubcost/pending").join(format!("{id}.json")))
        .or_else(|| from_file(root.join(".state/hub-cost").join(format!("{id}.k"))))
        .unwrap_or_default()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SweepReport {
    /// Finished call files retired (each a regular file; finished traps with keys are credited first).
    pub retired: usize,
}

pub const CALL_FILE_AGE_S: f64 = 172_800.0;

/// Resolve `hub_cost.call_file_age_s` from settings (catalog default `172800.0`).
pub fn call_file_age_s(settings: &BTreeMap<String, Value>) -> f64 {
    setting(settings, "hub_cost.call_file_age_s")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(CALL_FILE_AGE_S)
}

/// Retire finished call files in `<state_root>/.state/hub-cost` using default `hub_cost.call_file_age_s`.
pub fn sweep(state_root: &Path) -> SweepReport {
    sweep_with_settings(state_root, &BTreeMap::new())
}

/// Retire finished call files in `<state_root>/.state/hub-cost`, listing regular files only: the folder's fifos
/// (`.tick`, `.adopt`) and its `scripts` folder are never opened. Finished regular traps with keys and measurements
/// are credited into `<state_root>/.state/hub-cost-native.jsonl` before retirement; `.stop` traps, live scopes, and
/// in-progress traps are left to `watch`, and traps that say nothing yet stay until `hub_cost.call_file_age_s`
/// regardless of whether the call was foreground or background.
pub fn sweep_with_settings(state_root: &Path, settings: &BTreeMap<String, Value>) -> SweepReport {
    let traps = state_root.join(".state/hub-cost");
    let Ok(files) = regular_files(&traps) else { return SweepReport::default() };
    let cgroup_root = Path::new(watch::CGROUP_ROOT);
    let now = fleetd_infra::time::UtcTimestamp::now()
        .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
        .unwrap_or(0.0);
    let max_age_s = call_file_age_s(settings);
    let mut retired = 0usize;
    for path in files {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        if name.starts_with('.') || name.ends_with(".k") || name.ends_with(".stop") || name.ends_with(".sh") || name.ends_with(".tmp") {
            continue;
        }
        if traps.join(format!("{name}.stop")).exists() {
            continue;
        }
        let pending_path = state_root.join(".state/hubcost/pending").join(format!("{name}.json"));
        let said = watch::read_trap(&path);
        let retire = match said.as_ref() {
            Some(s) => {
                let live = s
                    .cgroup
                    .as_deref()
                    .is_some_and(|c| c.contains("/fleet-call-") && watch::cgroup_has_members(cgroup_root, c));
                if live {
                    false
                } else if s.done {
                    if s.cpu.is_some() || s.wall.is_some() {
                        let keys = read_call_keys(state_root, name);
                        if !keys.is_empty() {
                            let _ = book::append_native_row(state_root, &keys, s.cpu, s.wall, None, now);
                        }
                    }
                    true
                } else if s.cgroup.is_some() || s.start.is_some() {
                    false
                } else {
                    // A trap that says nothing yet stays until hub_cost.call_file_age_s, whoever the call is.
                    watch::call_age(state_root, name, &pending_path, now) >= max_age_s
                }
            }
            None => watch::call_age(state_root, name, &pending_path, now) >= max_age_s,
        };
        if !retire {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            let _ = fs::remove_file(traps.join(format!("{name}.k")));
            let _ = fs::remove_file(&pending_path);
            let _ = fs::remove_file(traps.join("scripts").join(format!("{name}.sh")));
            retired += 1;
        }
    }
    SweepReport { retired }
}

pub const PRUNE_BATCH: usize = 4096;
pub const SCRIPT_MAX_AGE_S: f64 = 21600.0;
/// `hub_cost.script_max_files` default: the newest kept past the age bound.
pub const SCRIPT_MAX_FILES: usize = 2000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PruneReport {
    /// Files removed this pass.
    pub removed: usize,
    /// `.sh` files left in place (younger than the age bound, or kept by the count bound).
    pub kept: usize,
    /// True when the batch bound stopped this pass with more due.
    pub capped: bool,
}

pub fn prune_scripts(state_root: &Path, now: f64, max_age_s: f64, max_files: usize, batch: usize) -> PruneReport {
    let scripts = state_root.join(".state/hub-cost/scripts");
    let Ok(files) = regular_files(&scripts) else { return PruneReport::default() };
    let mut young: Vec<(f64, PathBuf)> = Vec::new();
    let mut old: Vec<PathBuf> = Vec::new();
    for path in files {
        if path.extension().and_then(|e| e.to_str()) != Some("sh") { continue; }
        let mtime = fs::symlink_metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0.0, |d| d.as_secs_f64());
        if now - mtime > max_age_s { old.push(path); } else { young.push((mtime, path)); }
    }
    young.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let over = young.len().saturating_sub(max_files);
    let total = young.len() + old.len();
    let mut due: Vec<PathBuf> = young.iter().take(over).map(|(_, p)| p.clone()).collect();
    due.extend(old);
    let mut report = PruneReport { kept: total, ..PruneReport::default() };
    if batch == 0 || due.is_empty() {
        return report;
    }
    let cap = due.len().min(batch);
    report.capped = due.len() > cap;
    for path in due.into_iter().take(cap) {
        if fs::remove_file(&path).is_ok() { report.removed += 1; }
    }
    report.kept = total.saturating_sub(report.removed);
    report
}

pub fn prune_scripts_with_settings(state_root: &Path, settings: &BTreeMap<String, Value>, now: f64) -> PruneReport {
    let age = setting(settings, "hub_cost.script_max_age_s").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(SCRIPT_MAX_AGE_S).max(60.0);
    let max_files = setting(settings, "hub_cost.script_max_files").and_then(Value::as_u64).map_or(SCRIPT_MAX_FILES, |n| n.max(1) as usize);
    prune_scripts(state_root, now, age, max_files, PRUNE_BATCH)
}

/// Outcome of one [`maintain`] pass.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaintainReport {
    /// Raw JSONL lines consumed from `hub_cost.fab_cost_journal`.
    pub fab_events: usize,
    /// Finished call files retired by [`sweep_with_settings`].
    pub retired: usize,
    /// Spent wrapper scripts removed by [`prune_scripts_with_settings`].
    pub pruned: usize,
}

pub fn maintain(
    global_dir: &Path,
    state_root: &Path,
    settings: &BTreeMap<String, Value>,
    now: f64,
) -> Result<MaintainReport, String> {
    let conf = book::BookConf::from_settings(settings);
    let shared = book::SharedBook::load(state_root, &conf);
    let fab_events = shared.feed_fab_cost(&conf);
    if shared.fold_due(&conf) {
        shared
            .compact_batched(&conf, now)
            .map_err(|e| format!("{}: {e}", state_root.display()))?;
    }
    if shared.has_backing_data() {
        let path = book_path(global_dir, settings);
        let ttl_s = book_ttl_s(settings);
        shared
            .publish_batched(&path, ttl_s, now, true)
            .map_err(|e| format!("{}: {e}", path.display()))?;
    } else {
        let _ = publish_book(global_dir, settings, now)?;
    }
    let swept = sweep_with_settings(state_root, settings);
    let pruned = prune_scripts_with_settings(state_root, settings, now);
    Ok(MaintainReport {
        fab_events,
        retired: swept.retired,
        pruned: pruned.removed,
    })
}

#[cfg(test)]
mod hardening_w4_tests {
    use super::*;

    #[test]
    fn book_path_and_publish_book_refuse_traversal_and_absolute_escape() {
        let root = std::env::temp_dir().join(format!("g5-hubcost-w4-trav-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("nested").join("global");
        fs::create_dir_all(&global).unwrap();
        let default_path = global.join(".state/hooks/hub-cost-book.json");

        let mut trav = BTreeMap::new();
        trav.insert(BOOK_FILE_KEY.into(), json!("../../escape.json"));
        assert_eq!(book_path(&global, &trav), default_path);
        assert!(publish_book(&global, &trav, 1_800_000_000.0).is_ok());
        assert!(!root.join("escape.json").exists(), "parent traversal must not write outside global_dir");

        let abs_target = root.join("abs-escape.json");
        let mut abs = BTreeMap::new();
        abs.insert(BOOK_FILE_KEY.into(), json!(abs_target.to_string_lossy()));
        assert_eq!(book_path(&global, &abs), default_path);
        assert!(publish_book(&global, &abs, 1_800_000_000.0).is_ok());
        assert!(!abs_target.exists(), "absolute book_file must not write outside global_dir");

        let mut ok = BTreeMap::new();
        ok.insert(BOOK_FILE_KEY.into(), json!("custom/book.json"));
        assert_eq!(book_path(&global, &ok), global.join("custom/book.json"));

        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod prefix_tests {
    use super::*;

    /// The chat proof goes inside the trap wrapper, and every reader of the wrapped line still reads the seat's own words.
    #[test]
    fn a_chat_proof_goes_inside_the_trap_and_no_recorder_reads_it() {
        use crate::hosted::shell_quote;
        let (global, asked) = (Path::new("/g"), "fleet chat read --id 'a b' | cut -c1-9");
        let (root, prefix) = (trap_root(global), fleetd_chat::delivery::own_call_prefix("s-1"));
        let head = format!("bash {} ", shell_quote(root.join(TRAP_SCRIPTS).join("toolu_1.sh").to_str().unwrap()));
        let changed = prefixed(&root, &format!("{head}{}", shell_quote(asked)), &prefix);
        assert_eq!(changed, format!("{head}{}", shell_quote(&format!("{prefix}{asked}"))));
        assert_eq!(recorded_operand(global, "toolu_1", &changed).as_deref(), Some(asked));
        assert_eq!(trap_payload(&root, &changed).as_deref(), Some(asked));
        assert_eq!(prefixed(&root, asked, &prefix), format!("{prefix}{asked}"), "no trap: in front of the whole command");
    }
}
