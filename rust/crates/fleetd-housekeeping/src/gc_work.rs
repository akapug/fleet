//! THE POPULATION IS THE REGISTRY. Each pass reads the registered projects (<fleet global>/registry.json beside fab's
//! registry-authored.json, a missing file an empty population, an unreadable one a refusal) and keeps only canonical
//! primary checkouts: a row whose path is relative, a link, missing, no directory, no repository or another repository's
//! linked worktree is skipped and named, its rooms kept. `gcloop.repos` narrows the population and never widens it.
//!
//! THE ROOM VERDICTS ARE THE WORK PASS'S. Each repository's rooms are judged by the same pass `fab work gc` runs
//! (fleetd_tasks::workgc::pass_at over the lease book under the fleet's global root): lane-root rooms and the registered
//! rooms `work.reap.kinds` admits, kept when dirty, unlanded, leased, locked, in flight, occupied by a live process's cwd,
//! young, or in a partial/shallow repository. A scheduled pass collects only when `gcloop.worktree_auto_apply` is on; an
//! explicit `fleet gc --step work-gc --apply` collects. A room the trunk holds whole is removed, any other moves to `work.gc_trash_dir`.

use std::fs;
use std::path::{Path, PathBuf};

use fleetd_infra::routeread::common_gitdir;
use fleetd_store::registry_write;
use serde_json::{json, Map, Value};

use crate::settings::Settings;

/// The registered projects: {name: record}, registry.json's records over the authored ones. A missing file reads empty; a
/// file that is there and will not read refuses.
pub fn projects(global: &Path, fab_global: &Path) -> Result<Map<String, Value>, String> {
    let mut out = Map::new();
    for (path, shared) in [
        (fab_global.join("registry-authored.json"), false),
        (global.join("registry.json"), true),
    ] {
        let bytes = match if shared {
            fleetd_infra::fs::shared_target(&path)
                .and_then(|target| fleetd_infra::fs::read_regular(&target))
        } else {
            fleetd_infra::fs::read_regular(&path)
        } {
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

/// The one reason that means a row's folder is not there at all.
pub const GONE: &str = "missing folder";

/// The names the authored registry marks retired. An authored file that does not read retires none: its rows stay named.
fn authored_retired(fab_global: &Path) -> std::collections::BTreeSet<String> {
    let doc = fleetd_infra::fs::read_regular(&fab_global.join("registry-authored.json")).ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok()).unwrap_or(Value::Null);
    let set = |v: &Value| !matches!(v, Value::Null | Value::Bool(false)) && v.as_str() != Some("");
    doc.get("projects").and_then(Value::as_object).into_iter().flatten()
        .filter(|(_, r)| r.get("retired").is_some_and(set)).map(|(n, _)| n.clone()).collect()
}

/// Whether `path` was removed, not merely out of reach: its immediate parent directory exists, is not `/` and holds
/// something. A disk that is not mounted leaves its empty mount point or removes its mount directory altogether.
fn removed(path: &Path) -> bool {
    if fs::symlink_metadata(path).err().map(|e| e.kind()) != Some(std::io::ErrorKind::NotFound) { return false; }
    path.parent().is_some_and(|p| {
        p != Path::new("/")
            && fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
            && fs::read_dir(p).is_ok_and(|mut d| d.next().is_some())
    })
}

const GC_SEAT: &str = "gcloop";

/// Take off the registry each row whose folder is gone, through the registry's own door (`fleet projects forget`, which
/// archives the row; `fleet projects restore NAME` brings it back). `before` are the rows the last pass skipped, as the
/// status names them: a row goes on the second pass that finds it gone, so a folder being moved is never forgotten.
pub fn forget_gone(repos: &Repos, global: &Path, fab_global: &Path, before: &[String], apply: bool, out: &mut RunOut) {
    for (name, path, why) in repos.unprovable.iter().filter(|(_, p, w)| w == GONE && removed(Path::new(p))) {
        if !before.contains(&skipped_row(name, path, why)) { continue; }
        if !apply {
            out.would.push(json!(["forget-project", name]));
            continue;
        }
        let (projection, authored) = (global.join("registry.json"), fab_global.join("registry-authored.json"));
        let projection = fleetd_infra::fs::shared_target(&projection).unwrap_or(projection);
        // The homes the rights ask reads: the fleet's own, and the folder beside it whose `_global` holds the settings
        // fold the box's routing is read from (the same `fab_home` the front's forget passes).
        let (_, fleet_home, _) = crate::estate_roots(global);
        let fab_home = fab_global.parent().unwrap_or(fab_global);
        match registry_write::forget(&projection, &authored, name, true, std::time::Duration::from_secs(5)) {
            Ok(_) => {
                out.acts.push(json!(["forget-project", name]));
                out.lines.push(format!("worktree-gc: {name} left the project list: {path} is gone (`fleet projects restore {name} --apply` brings the row back)"));
                out.lines.push(format!("worktree-gc: {}", crate::member_rights::member_rights_took_back(&fleet_home, fab_home, name, GC_SEAT)));
            }
            // Forgotten already; the hourly publish has not rebuilt the list yet. The rights its first test gave at
            // fabd are asked again here: a pass whose forget archived the row but whose ask could not reach fabd
            // (Ok(None) or Err) would otherwise leave them standing for good, and the ask is harmless twice — it
            // answers 0 when there is nothing left to take back.
            Err(registry_write::Refusal::Unchanged(_)) => {
                out.lines.push(format!("worktree-gc: {}", crate::member_rights::member_rights_took_back(&fleet_home, fab_home, name, GC_SEAT)));
            }
            Err(e) => {
                out.errors += 1;
                out.refusals.push(json!({"path": path, "reason": format!("{name} stays on the project list: {e}")}));
            }
        }
    }
}

/// A skipped registry row as the status and the step's record name it.
pub fn skipped_row(name: &str, path: &str, why: &str) -> String {
    format!("{name} {path} ({why})")
}

pub fn unprovable(path: Option<&str>) -> Option<String> {
    let Some(p) = path.filter(|p| p.starts_with('/')) else { return Some("not an absolute path".into()) };
    let real = crate::prune::lenient_realpath(Path::new(p)).to_string_lossy().into_owned();
    if real != p {
        return Some(format!("a link or alias of {real}"));
    }
    let md = match fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(GONE.into()),
        Err(e) => return Some(format!("unreadable ({})", crate::py_exc_name(&e))),
    };
    if !md.is_dir() { return Some("not a directory".into()); }
    let dotgit = Path::new(p).join(".git");
    let Ok(dotgit_md) = fs::symlink_metadata(&dotgit) else { return Some("not a git repository (no .git)".into()) };
    // A .git folder with no HEAD (a project folder holding only hooks) is no repository either: every git read of it
    // fails, so pack-index counted it refused on every pass. It is skipped with this reason and left as it is. A .git
    // FILE is a linked worktree or submodule, judged below by its common git dir.
    if dotgit_md.is_dir() && fs::symlink_metadata(dotgit.join("HEAD")).is_err() {
        return Some("not a git repository (its .git holds no HEAD)".into());
    }
    let common = common_gitdir(Path::new(p)).unwrap_or_else(|| dotgit.clone());
    if common != dotgit {
        return Some(format!("not its repository's primary checkout (its git dir is {})", common.display()));
    }
    None
}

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

pub fn repos(_settings: &Settings, global: &Path, fab_global: &Path) -> Result<Repos, String> {
    let mut projects = projects(global, fab_global)?;
    // A row its author retired, whose folder is gone, is history the registry keeps: nothing walks it.
    let authored = authored_retired(fab_global);
    projects.retain(|name, rec| !(authored.contains(name) && unprovable(rec.get("path").and_then(Value::as_str)).as_deref() == Some(GONE)));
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
    let chosen: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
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
    /// The finished rooms left standing (`workgc` standing_landed), and how many rooms did not answer.
    pub landed: Vec<Value>,
    pub landed_unread: u64,
    /// The lanes whose unpushed commits went to their own name on the remote.
    pub pushed: Vec<Value>,
    pub dirty_rescue_mode: Option<String>,
    pub dirty_rescue_candidates: Vec<Value>,
    pub dirty_rescue_rescued: Vec<Value>,
    pub status_deferred_max_passes: Option<i64>,
    pub counts: Map<String, Value>,
    pub trash_bound: Option<Value>,
}

/// What `worktree-gc` answers.
pub const WORKTREE_GC_IS_WORK_GC: &str = "worktree-gc: the lane rooms are handled by the work-gc pass; remote-backup quarantine is not in fleet 0.1";

pub fn worktree_gc(repos: &Repos) -> RunOut {
    let mut lines: Vec<String> = repos.lines().into_iter().map(|l| format!("worktree-gc: {l}")).collect();
    if !repos.roots.is_empty() {
        lines.push(WORKTREE_GC_IS_WORK_GC.into());
    }
    RunOut { lines, ..RunOut::default() }
}

/// The shape of a saved walk; a cursor of another shape starts the walk over.
const WALK_V: u64 = 2;

/// A walk of the repositories that outlives the resident: the one a cut left (None starts one), and where to keep this one after each repository.
pub struct Walk<'a> {
    pub cursor: Option<&'a Value>,
    pub save: &'a mut dyn FnMut(&Value),
}

/// The walk as it is saved: the repositories done and everything found in them, which the finished walk answers with.
fn walk_doc(out: &RunOut, done: &[String], started_at: i64, apply: bool, sources: &[PathBuf]) -> Value {
    json!({"v": WALK_V, "started_at": started_at, "apply": apply, "done": done, "lines": out.lines, "acts": out.acts, "would": out.would,
        "errors": out.errors, "refusals": out.refusals, "judged_rooms": out.judged_rooms, "landed": out.landed, "landed_unread": out.landed_unread, "pushed": out.pushed, "counts": out.counts,
        "dirty_rescue_mode": out.dirty_rescue_mode, "dirty_rescue_candidates": out.dirty_rescue_candidates, "dirty_rescue_rescued": out.dirty_rescue_rescued,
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
        landed: held(doc, "landed")?,
        landed_unread: held(doc, "landed_unread")?,
        pushed: held(doc, "pushed")?,
        dirty_rescue_mode: held(doc, "dirty_rescue_mode").unwrap_or_default(),
        dirty_rescue_candidates: held(doc, "dirty_rescue_candidates").unwrap_or_default(),
        dirty_rescue_rescued: held(doc, "dirty_rescue_rescued").unwrap_or_default(),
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
    out.acts.extend(words("names_retired").into_iter().map(|n| json!(["lane-name", format!("{key} {n}")])));
    out.pushed.extend(got.get("pushed").and_then(Value::as_array).cloned().unwrap_or_default());
    if let Some(dr) = got.get("dirty_rescue").and_then(Value::as_object) {
        if out.dirty_rescue_mode.is_none() {
            out.dirty_rescue_mode = dr.get("mode").and_then(Value::as_str).map(str::to_owned);
        }
        if let Some(cands) = dr.get("candidates").and_then(Value::as_array) {
            out.dirty_rescue_candidates.extend(cands.iter().cloned());
        }
        if let Some(rescued) = dr.get("rescued").and_then(Value::as_array) {
            out.dirty_rescue_rescued.extend(rescued.iter().cloned());
        }
    }
    out.landed.extend(got.pointer("/landed/rows").and_then(Value::as_array).cloned().unwrap_or_default());
    out.landed_unread += got.pointer("/landed/unread").and_then(Value::as_u64).unwrap_or(0);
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
    let mut last_save: Option<std::time::Instant> = None;
    let total_roots = repos.roots.len();
    for (idx, root) in repos.roots.iter().enumerate() {
        let key = root.display().to_string();
        if done.contains(&key) {
            continue;
        }
        let (prev_acts, prev_errors) = (out.acts.len(), out.errors);
        let got = fleetd_tasks::workgc::pass_in_step(state_root, root, &settings, apply, now_s, panes, Some(&mut forecast));
        repository(&mut out, &key, got);
        done.push(key);
        // The cursor is the step's whole record, rewritten each time: at once after this run's first repository, one
        // that moved or failed something, and the last; else every ten seconds, which is what a cut then reads again.
        let moved = out.acts.len() != prev_acts || out.errors != prev_errors;
        if let Some(w) = walk.as_mut() {
            if moved || idx + 1 == total_roots || last_save.is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(10)) {
                (w.save)(&walk_doc(&out, &done, started_at, apply, &forecast.sources));
                last_save = Some(std::time::Instant::now());
            }
        }
    }
    fleetd_tasks::workgc::flush_cache(state_root, &settings);
    // Rooms already in the trash: each one work gc can prove again is pinned and gets its release receipt, which the
    // unattended trash reap requires (fleetd_tasks::trash_release); a dry pass names them and writes nothing.
    let rel = fleetd_tasks::trash_release::pass(&settings, state_root, apply, now_s);
    out.lines.extend(rel.lines);
    out.errors += rel.errors;
    let named = rel.released.into_iter().map(|p| json!(["trash-release", p]));
    if apply { out.acts.extend(named) } else { out.would.extend(named) }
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

pub fn work_reap() -> RunOut {
    RunOut { lines: vec!["fab work reap: the same pass as work-gc; its rooms are handled by work-gc".into()], ..RunOut::default() }
}

