//! Hub-cost: the call-file sweep and wrapper prune (`gen3-hotfix-15040581d639`: every swept directory is listed through
//! `fleetd_infra::fs::regular_files`, so a writerless FIFO, socket, symlink or subdirectory is never opened), and the
//! book gen5 publishes for its own hub-cost rule.
//!
//! THE BOOK. One path, the `hub_cost.book_file` setting under the fleet global dir, written here and read by the
//! `hubcost.book_entries` fact (facts/capacity_hubcost.rs). gen3's published schema (fleetd/hooks/hubcost.py
//! `book_snapshot_path`, :849; gen3 rust/crates/fleetd-hooks/src/hubcost.rs `Book::publish_text`): `{"v": 1,
//! "published_at", "ttl_s", "rows": {shape: {bucket: cell}}, "programs": {family: cell}}`, a cell gen3's twelve numbers.
//! gen5 publishes it itself, on the resident's look clock from start (facts/capacity_hubcost.rs `SnapshotClock`), so the
//! rule never reads it missing or stale while the front runs; it never reads or writes gen3's
//! `.state/rulehost/hub-cost-book.json`, so a front sharing a home with gen3 cannot clobber gen3's learned book, and after
//! cutover nothing it needs is gen3's. A publish carries the cells its last publish held.
//!
//! THE LEARNED BOOK. [`book`] ports gen3's measurement ledgers (`hub-cost.jsonl` and `hub-cost-native.jsonl`),
//! v2 snapshot (`hub-cost.book.json`), credit/fade/blame-sparing/running-rate fold (`Book::credit`/`fold`), and
//! batched short-hold compaction and publication (`SharedBook::compact_batched`/`publish_batched`, hotfixes
//! `0729de1bf45f` and `43c1fa846d3f`: at most `PUBLISH_BATCH` = 50 shapes per lock hold, sort/naming and roll union
//! outside the lock). Completed calls settle into `hub-cost-native.jsonl` via `hubcost_settle`, `watch`, and `sweep`,
//! and `SnapshotClock` tails, compacts, and publishes them to [`book_path`]. Still owed in [`watch`]: the long-call
//! rate-window/quiet-spin/per-seat bounds, full `_host_of` transport proof, and stop-note placement advice; and in
//! [`book`]: the fab cost journal feed and one-time seed (`cursor` and `seeded` are preserved untouched).
//!
//! THE WATCH. [`watch`] is the resident's bound clock (gen3 `watch_pending`/`tick`/`_stop`): it reads each pending
//! call's trap half and scope `cpu.stat`, stops a short call past `hub_cost.heavy_cpu_s` (SIGTERM, then `cgroup.kill`),
//! notes a Fab-transport call instead, credits stopped and finished calls into `hub-cost-native.jsonl`, and reclaims
//! ended calls' files. Its owed slice — the rate-window, quiet-spin and per-seat judgments, the full transport proof,
//! and the note's placement advice — is named in `watch`'s head.

pub mod adopt;
pub mod book;
pub mod sdbus;
pub mod watch;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use fleetd_infra::fs::{read_regular, regular_files, replace_unsynced, ReplaceOptions};
use serde_json::{json, Value};

/// Setting: the published book, relative to the fleet global dir.
pub const BOOK_FILE_KEY: &str = "hub_cost.book_file";
/// Setting: seconds a published book is fresh.
pub const BOOK_TTL_KEY: &str = "hub_cost.book_ttl_s";
/// gen3's published book version (`BOOK_SNAPSHOT_VERSION`); a book of another version reads corrupt.
pub const BOOK_VERSION: i64 = 1;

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

/// Publish the book at [`book_path`]: when `<global_dir>/.state/hooks/.state` holds a learned snapshot or ledger,
/// fold and publish via [`book::SharedBook::publish_batched`] (and compact when `fold_due`); otherwise preserve the
/// cells the prior published book held (none on a first publish or over a corrupt version), stamped `published_at = now`
/// and `ttl_s`. Returns `now` once written.
pub fn publish_book(global_dir: &Path, settings: &BTreeMap<String, Value>, now: f64) -> Result<f64, String> {
    let path = book_path(global_dir, settings);
    let ttl_s = book_ttl_s(settings);
    let hooks_state = global_dir.join(".state/hooks");
    if book::has_backing_files(&hooks_state) {
        let conf = book::BookConf::from_settings(settings);
        let shared = book::SharedBook::load(&hooks_state, &conf);
        if shared.fold_due(&conf) {
            shared
                .compact_batched(&conf, now)
                .map_err(|e| format!("{}: {e}", hooks_state.display()))?;
        }
        shared
            .publish_batched(&path, ttl_s, now, true)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        return Ok(now);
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
    // Write and note under the one publish lock (crate::published::write_guard), as every noted
    // writer does (row 615689b3c6f9).
    let _write = crate::published::write_guard();
    let bytes = serde_json::to_vec(&doc).map_err(|e| e.to_string())?;
    replace_unsynced(&path, &bytes, ReplaceOptions { mode: 0o644 }).map_err(|e| format!("{}: {e}", path.display()))?;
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

/// `hub_cost.call_file_age_s` default (gen3 `_reclaim`, shipped_fleet.json): seconds a call's state files may sit
/// with no live scope before settle/sweep/watch reclaims them.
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

/// The most wrapper scripts one prune pass removes: a bounded batch per pass so a folder of hundreds of thousands
/// of spent wrappers never holds a hook or the resident's clock in one unlink storm (gen3 `_prune_scripts` removes
/// every match in one pass; gen5 spreads them over passes).
pub const PRUNE_BATCH: usize = 4096;
/// `hub_cost.script_max_age_s` default (gen3 `_prune_scripts`): past this age a wrapper (`.sh`, read once by its own
/// shell at start) is spent.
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

/// Retention for the hub-cost wrapper scripts in `<state_root>/.state/hub-cost/scripts` (gen3 `_prune_scripts`,
/// fleetd/hooks/hubcost.py:3070): a `.sh` wrapper past `max_age_s` goes; of those younger, only the newest `max_files`
/// stay; at most `batch` files are removed per call. FIFOs, symlinks and subdirectories are never opened (the folder is
/// listed through `regular_files`). `state_root` is the hook chain's state root (`<global>/.state/hooks`), the root
/// `hubcost.trap_env` hands the rule and so the folder the `hubcost_trap` effect writes.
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

/// The prune the resident runs each `hub_cost.sweep_s` (gen5 `warm` and the hub-cost watch thread): age, count and
/// batch read from the shipped settings (`hub_cost.script_max_age_s`, `hub_cost.script_max_files`), the age clamped to
/// gen3's 60 s floor.
pub fn prune_scripts_with_settings(state_root: &Path, settings: &BTreeMap<String, Value>, now: f64) -> PruneReport {
    let age = setting(settings, "hub_cost.script_max_age_s").and_then(Value::as_f64).filter(|v| v.is_finite()).unwrap_or(SCRIPT_MAX_AGE_S).max(60.0);
    let max_files = setting(settings, "hub_cost.script_max_files").and_then(Value::as_u64).map_or(SCRIPT_MAX_FILES, |n| n.max(1) as usize);
    prune_scripts(state_root, now, age, max_files, PRUNE_BATCH)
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
