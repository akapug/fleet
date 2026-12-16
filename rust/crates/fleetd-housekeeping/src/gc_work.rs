//! The work steps of the resident gc loop over the registered repositories: `work-gc` (gen3 fabd/workgc.py Cleanup.gc:
//! `fab work gc` over each repository, in process, through duty 8's own pass, crate fleetd_tasks::workgc), `work-reap`
//! (the same pass, one line), `worktree-gc` (one line: its rooms are work-gc's), and the repositories `pack-index` walks.
//!
//! THE POPULATION IS THE REGISTRY. Each pass reads the registered projects (<fleet global>/registry.json beside fab's
//! registry-authored.json, a missing file an empty population, an unreadable one a refusal) and keeps only canonical
//! primary checkouts: a row whose path is relative, a link, missing, no directory, no repository or another repository's
//! linked worktree is skipped and named, its rooms kept. `gcloop.repos` narrows the population and never widens it.
//!
//! THE ROOM VERDICTS ARE THE WORK PASS'S. Each repository's rooms are judged by the same pass `fab work gc` runs
//! (fleetd_tasks::workgc::pass_at over the lease book under the fleet's global root): lane-root rooms and the registered
//! rooms `work.reap.kinds` admits, kept when dirty, unlanded, leased, locked, in flight, occupied by a live process's cwd,
//! young, or in a partial/shallow repository. A scheduled pass collects only when `gcloop.worktree_auto_apply` is on; an
//! explicit `fleet gc --step work-gc --apply` collects. Collected rooms move to `work.gc_trash_dir`, never deleted.

use std::fs;
use std::path::{Path, PathBuf};

use fleetd_infra::routeread::common_gitdir;
use serde_json::{json, Map, Value};

use crate::settings::Settings;

/// The registered projects: {name: record}, registry.json's records over the authored ones. A missing file reads empty; a
/// file that is there and will not read refuses.
pub fn projects(global: &Path, fab_global: &Path) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for path in [fab_global.join("registry-authored.json"), global.join("registry.json")] {
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("OSError: {}", crate::py_os_error(&e, Some(&path.to_string_lossy())))),
        };
        let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("ValueError: registry {} unreadable: {e}", path.display()))?;
        match doc.get("projects") {
            None | Some(Value::Null) => {}
            Some(Value::Object(m)) => out.extend(m.iter().map(|(k, v)| (k.clone(), v.clone()))),
            Some(_) => return Err(format!("ValueError: registry {} projects is not an object", path.display())),
        }
    }
    Ok(out)
}

/// Why a registry row's repository path cannot be proven canonical, else None (gen3 gcwork._unprovable).
pub fn unprovable(path: Option<&str>) -> Option<String> {
    let Some(p) = path.filter(|p| p.starts_with('/')) else { return Some("not an absolute path".into()) };
    let real = crate::prune::lenient_realpath(Path::new(p)).to_string_lossy().into_owned();
    if real != p {
        return Some(format!("a link or alias of {real}"));
    }
    let md = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some("missing folder".into()),
        Err(e) => return Some(format!("unreadable ({})", crate::py_exc_name(&e))),
    };
    if !md.is_dir() { return Some("not a directory".into()); }
    let dotgit = Path::new(p).join(".git");
    if fs::symlink_metadata(&dotgit).is_err() { return Some("not a git repository (no .git)".into()); }
    let common = common_gitdir(Path::new(p)).unwrap_or_else(|| dotgit.clone());
    if common != dotgit {
        return Some(format!("not its repository's primary checkout (its git dir is {})", common.display()));
    }
    None
}

/// The repositories a pass walks and the rows it skipped (gen3 gcwork.Owner.repos).
pub struct Repos {
    pub roots: Vec<PathBuf>,
    pub unprovable: Vec<(String, String, String)>,
}

impl Repos {
    pub fn lines(&self) -> Vec<String> {
        self.unprovable.iter().map(|(name, path, why)| {
            format!("registry row {name} skipped: repository path '{path}' is unprovable ({why}); its rooms are kept")
        }).collect()
    }
}

pub fn repos(settings: &Settings, global: &Path, fab_global: &Path) -> Result<Repos, String> {
    let projects = projects(global, fab_global)?;
    let (mut roots, mut unprov) = (std::collections::BTreeSet::new(), Vec::new());
    for (name, rec) in &projects {
        let path = rec.get("path").and_then(Value::as_str);
        match unprovable(path) {
            Some(why) => unprov.push((name.clone(), path.map(str::to_string).unwrap_or_else(|| "None".into()), why)),
            None => {
                roots.insert(path.unwrap_or_default().to_string());
            }
        }
    }
    let selected: std::collections::BTreeSet<String> = settings.words("gcloop.repos").iter()
        .map(|p| crate::gc_retain::expand_user(p).to_string_lossy().into_owned()).collect();
    let chosen: Vec<PathBuf> = if selected.is_empty() {
        roots.iter().map(PathBuf::from).collect()
    } else {
        let known: std::collections::BTreeSet<&String> = roots.iter().chain(unprov.iter().map(|r| &r.1)).collect();
        if selected.iter().any(|s| !known.contains(s)) {
            return Err("OSError: gcloop.repos names an unregistered repository".into());
        }
        selected.intersection(&roots).map(PathBuf::from).collect()
    };
    Ok(Repos { roots: chosen, unprovable: unprov })
}

/// One work step's answer.
#[derive(Default)]
pub struct RunOut {
    pub lines: Vec<String>,
    pub acts: Vec<Value>,
    pub would: Vec<Value>,
    pub errors: usize,
    /// Failed moves and repository-level refusals, in pass order. The producer's failed count remains authoritative.
    pub refusals: Vec<Value>,
    pub judged_rooms: Vec<String>,
    pub status_deferred_max_passes: Option<i64>,
    pub counts: Map<String, Value>,
    pub trash_bound: Option<Value>,
}

/// What `worktree-gc` answers. gen3 ran two collectors over the same lane rooms, fleetd/gcwork.py's landed-worktree
/// quarantine and fabd/workgc.py's `fab work gc`; gen5 keeps one, the work pass. gcwork.py's remote backup of a dirty or
/// unlanded room before its quarantine (`gcloop.worktree_backup_remotes`, empty by default, so it never ran) is not ported.
pub const WORKTREE_GC_IS_WORK_GC: &str = "worktree-gc: the lane rooms are handled by the work-gc pass; remote-backup quarantine (gcloop.worktree_backup_remotes) is not in fleet 0.1";

/// `worktree-gc`: the registry rows it skipped, then one line naming the pass that owns its rooms (gen3 gcwork.Owner.run's
/// rooms are work-gc's). With no repository registered it answers what gen3 answers: nothing.
pub fn worktree_gc(repos: &Repos) -> RunOut {
    let mut lines: Vec<String> = repos.lines().into_iter().map(|l| format!("worktree-gc: {l}")).collect();
    if !repos.roots.is_empty() {
        lines.push(WORKTREE_GC_IS_WORK_GC.into());
    }
    RunOut { lines, ..RunOut::default() }
}

/// The shape of a saved walk; a cursor of another shape starts the walk over.
const WALK_V: u64 = 1;

/// A walk of the repositories that outlives the resident: the one a cut left (None starts one), and where to keep this one
/// after each repository. gen3's walk took 3,094 s while releases restarted the front every 30-46 min, so a step that saved
/// only at its end was cut every time (gen3 72ab59444b). gen3 saved room by room; the work pass reads git for a
/// repository's rooms in one batch, so a cut loses at most the repository it was inside.
pub struct Walk<'a> {
    pub cursor: Option<&'a Value>,
    pub save: &'a mut dyn FnMut(&Value),
}

/// The walk as it is saved: the repositories done and everything found in them, which the finished walk answers with.
fn walk_doc(out: &RunOut, done: &[String], started_at: i64, apply: bool, sources: &[PathBuf]) -> Value {
    json!({"v": WALK_V, "started_at": started_at, "apply": apply, "done": done, "lines": out.lines, "acts": out.acts, "would": out.would,
        "errors": out.errors, "refusals": out.refusals, "judged_rooms": out.judged_rooms, "counts": out.counts,
        "status_deferred_max_passes": out.status_deferred_max_passes, "sources": sources})
}

/// A saved walk read back: what it found, the repositories done, when it began and the moves its trash forecast counts.
/// None when it is of another shape, or was begun with the other answer to `apply`: its rooms were judged for another act.
fn walk_back(doc: &Value, apply: bool) -> Option<(RunOut, Vec<String>, i64, Vec<PathBuf>)> {
    if doc.get("v").and_then(Value::as_u64) != Some(WALK_V) || doc.get("apply").and_then(Value::as_bool) != Some(apply) {
        return None;
    }
    fn held<T: serde::de::DeserializeOwned>(doc: &Value, key: &str) -> Option<T> {
        serde_json::from_value(doc.get(key)?.clone()).ok()
    }
    let out = RunOut {
        lines: held(doc, "lines")?,
        acts: held(doc, "acts")?,
        would: held(doc, "would")?,
        errors: held(doc, "errors")?,
        refusals: held(doc, "refusals")?,
        judged_rooms: held(doc, "judged_rooms")?,
        status_deferred_max_passes: held(doc, "status_deferred_max_passes")?,
        counts: held(doc, "counts")?,
        trash_bound: None,
    };
    Some((out, held(doc, "done")?, held(doc, "started_at")?, held(doc, "sources")?))
}

/// Fold one repository's answer into the walk: its lines, acts, refusals and counts, or why it was not read (its rooms are
/// kept, one error, and the next repository still runs).
fn repository(out: &mut RunOut, key: &str, got: Result<Value, String>) {
    let got = match got {
        Ok(got) => got,
        Err(why) => {
            out.errors += 1;
            out.lines.push(format!("fab work gc — {key}: UNKNOWN: {why}; every room kept"));
            out.refusals.push(json!({"path": key, "reason": why}));
            out.counts.insert(key.to_owned(), json!({"error": why}));
            return;
        }
    };
    let words = |k: &str| -> Vec<String> {
        got.get(k).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default()
    };
    let n = |k: &str| got.get(k).and_then(Value::as_u64).unwrap_or(0);
    out.lines.extend(words("lines"));
    out.acts.extend(words("collected").into_iter().map(|p| json!(["work-gc", p])));
    out.would.extend(words("would").into_iter().map(|p| json!(["work-gc", p])));
    out.judged_rooms.extend(words("judged_rooms"));
    out.errors += n("failed") as usize;
    if let Some(refusals) = got.get("refusals").and_then(Value::as_array) {
        out.refusals.extend(refusals.iter().cloned());
    }
    if let Some(m) = got.get("status_deferred_max_passes").and_then(Value::as_i64) {
        out.status_deferred_max_passes = Some(out.status_deferred_max_passes.map_or(m, |prev| prev.max(m)));
    }
    let wall_s = got.get("wall_s").and_then(Value::as_f64).unwrap_or(0.0);
    let mut counts = json!({"rooms": n("rooms"), "collected": words("collected").len(), "would": words("would").len(),
        "report": n("reported"), "deferred": n("deferred"), "failed": n("failed"), "git_calls": n("git_calls"),
        "wall_s": wall_s, "kept": got.get("kept").cloned().unwrap_or_else(|| json!({}))});
    if let Some(limit) = got.get("alarm").and_then(Value::as_u64) {
        counts["alarm"] = json!(limit);
    }
    out.counts.insert(key.to_owned(), counts);
}

/// `work-gc` (gen3 fabd/workgc.py Cleanup.gc): one `fab work gc` pass over each repository, its rows merged. A repository
/// that cannot be read keeps its rooms and counts one error, and the next repository still runs. `apply` is the step's
/// live answer: false plans and moves nothing. The work keys are fab's, read from the fab home over `fab_global` (gen3
/// gcloop.build's `work_setting`, fleetd_tasks::settings::Settings::load_work_gc), so the pass runs on what
/// `fab settings get` shows. `audit` asks the trash bound's rare audit walk (`trash.size_audit_every_s`), and `walk`
/// resumes the walk a cut left and keeps this one as it goes. `panes` is the pane host's reading: a room a pane is bound to
/// is kept.
#[allow(clippy::too_many_arguments)] // the estate, the pass's switches and the readings it acts on
pub fn work_gc_walk(repos: &Repos, state_root: &Path, fab_global: &Path, apply: bool, now_s: i64, audit: bool, panes: fleetd_tasks::retire::Panes, mut walk: Option<Walk>) -> RunOut {
    let fresh = RunOut { lines: repos.lines().into_iter().map(|l| format!("work-gc: {l}")).collect(), ..RunOut::default() };
    if repos.roots.is_empty() {
        return fresh;
    }
    let mut forecast = fleetd_tasks::workgc::TrashPlan::default();
    let (mut out, mut done, started_at) = match walk.as_ref().and_then(|w| walk_back(w.cursor?, apply)) {
        None => (fresh, Vec::new(), now_s),
        Some((mut out, done, started_at, sources)) => {
            let at = fleetd_infra::time::UtcTimestamp::from_unix_parts(started_at, 0).map(|t| t.format_utc_seconds()).unwrap_or_default();
            out.lines.push(format!("work-gc: resumed the walk begun {at}: {} repositor{} done", done.len(), if done.len() == 1 { "y" } else { "ies" }));
            forecast.sources = sources;
            (out, done, started_at)
        }
    };
    let fab_home = fab_global.parent().unwrap_or(fab_global);
    let settings = match fleetd_tasks::settings::Settings::load_work_gc(state_root, fab_home) {
        Ok(s) => s,
        Err(e) => {
            out.errors += 1;
            out.lines.push(format!("fab work gc: the work settings did not read ({e}); every room kept"));
            return out;
        }
    };
    for root in &repos.roots {
        let key = root.display().to_string();
        if done.contains(&key) {
            continue;
        }
        repository(&mut out, &key, fleetd_tasks::workgc::pass_in_step(state_root, root, &settings, apply, now_s, panes, Some(&mut forecast)));
        done.push(key);
        if let Some(w) = walk.as_mut() {
            (w.save)(&walk_doc(&out, &done, started_at, apply, &forecast.sources));
        }
    }
    fleetd_tasks::workgc::flush_cache(state_root, &settings);
    // Forecast once across repositories on dry runs; report actual overflow after collection.
    if out.errors == 0 {
        let bound_opts = fleetd_tasks::workgc::TrashBoundOpts { audit, backfill: apply, now_s };
        match forecast.bound_with(&settings, &bound_opts) {
            Ok(bound) => {
                if let Some(line) = bound.get("line").and_then(Value::as_str) {
                    out.lines.push(line.to_owned());
                }
                out.trash_bound = Some(bound);
            }
            Err(why) => {
                out.errors += 1;
                out.lines.push(format!("work-gc: trash bound UNKNOWN: {why}"));
            }
        }
    }
    out
}

/// `work-reap` (gen3 workgc.Cleanup.reap): the same pass as work-gc.
pub fn work_reap() -> RunOut {
    RunOut { lines: vec!["fab work reap: the same pass as work-gc; its rooms are handled by work-gc".into()], ..RunOut::default() }
}
