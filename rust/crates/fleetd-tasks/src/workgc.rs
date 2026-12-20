//! Per-mount trash (`gcmounts`, `trash.mount_dir` / `trash.copy_out_fstypes`) moves a victim on another mount into
//! `<victim mount top>/<trash.mount_dir>` via rename when that is safe and writable; when the configured trash is the
//! destination and still sits on another mount (a `/tmp` room, whose fstype `trash.copy_out_fstypes` copies out), the
//! move falls back to a verified copy-then-remove on EXDEV rather than failing. Each per-mount trash is registered in
//! `<configured trash>/.fleet-mount-trashes`, and the configured trash stands when the mount top is unwritable
//! or the mount table is unreadable.
//!
//! `work.gc_lane_root_extras` remains unported here.

#[path = "workgc_cache.rs"]
mod cache;
#[path = "workgc_units.rs"]
mod units;

use crate::custody::{Book, Grants};
use crate::workgc_rotation::{run_rotation_pass, CandidateRoom, REAP_PER_PASS_KEY};
use crate::git::{Git, How, Ran};
use crate::settings::Settings;
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

const MOUNT_REGISTRY: &str = ".fleet-mount-trashes";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Untouched, with the reason.
    Keep,
    /// Eligible for the trash.
    Collect,
    /// Abandoned admission under `work.reap.enabled=report`: named `REAP?`, never moved.
    Report,
    /// Gone room whose registry record is eligible for the trash.
    Record,
}

impl Verdict {
    fn word(self) -> &'static str {
        match self {
            Verdict::Keep => "KEEP",
            Verdict::Collect => "COLLECT",
            Verdict::Report => "REAP?",
            Verdict::Record => "RECORD",
        }
    }

    fn eligible(self) -> bool {
        matches!(self, Verdict::Collect | Verdict::Record)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Lane,
    Kind,
}

/// One row of the plan: a room, its verdict and the sentence a reader gets.
#[derive(Debug)]
pub struct Room {
    pub path: PathBuf,
    pub verdict: Verdict,
    pub why: String,
    admin: Option<PathBuf>,
    scope: Scope,
}

/// The trash root a pass collects into, after [`trash_root`] has checked it.
#[derive(Debug)]
pub struct Trash {
    pub dir: PathBuf,
}

/// Resolve and check the trash root (`fleetd/defaults.d/gc.json:62`'s rule).
pub fn trash_root(configured: &str) -> Result<Trash, String> {
    let raw = configured.trim();
    if raw.is_empty() {
        return Err("the trash root is empty; a pass must name where rooms go, so nothing is collected".to_owned());
    }
    let expanded = shellexpand_home(raw);
    let path = PathBuf::from(&expanded);
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "the trash root {expanded} must be an absolute path with no `..`; refusing"
        ));
    }
    if path == Path::new("/") {
        return Err("the trash root is `/`; refusing, since every room would move into the root filesystem".to_owned());
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if home.as_ref().is_some_and(|h| path == *h) {
        return Err("the trash root is the home directory; refusing, since a collect would move rooms into it"
            .to_owned());
    }
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if path
                .ancestors()
                .skip(1)
                .find_map(|a| std::fs::symlink_metadata(a).ok())
                .is_some_and(|m| m.file_type().is_symlink())
            {
                return Err(format!(
                    "the trash root {expanded} sits beneath a symlink; refusing, since what it points at is not the checked path"
                ));
            }
            return Ok(Trash { dir: path });
        }
        Err(e) => return Err(format!("the trash root {expanded} did not read ({e}); every room kept")),
    };
    if meta.file_type().is_symlink() {
        return Err(format!(
            "the trash root {expanded} is a symlink; refusing, since what it points at is not the checked path"
        ));
    }
    if !meta.is_dir() {
        return Err(format!("the trash root {expanded} is not a directory; every room kept"));
    }
    if let Ok(real) = std::fs::canonicalize(&path) {
        if real == Path::new("/") {
            return Err("the trash root is `/`; refusing, since every room would move into the root filesystem".to_owned());
        }
        if home
            .as_ref()
            .and_then(|h| std::fs::canonicalize(h).ok())
            .is_some_and(|h| real == h)
        {
            return Err("the trash root is the home directory; refusing, since a collect would move rooms into it"
                .to_owned());
        }
    }
    Ok(Trash { dir: path })
}

pub(crate) fn shellexpand_home(raw: &str) -> String {
    match (raw, std::env::var_os("HOME")) {
        ("~", Some(home)) => PathBuf::from(home).to_string_lossy().into_owned(),
        (r, Some(home)) => match r.strip_prefix("~/") {
            Some(rest) => Path::new(&home).join(rest).to_string_lossy().into_owned(),
            None => raw.to_owned(),
        },
        _ => raw.to_owned(),
    }
}

pub fn pass(root: &Path, settings: &Settings, apply: bool, now_s: i64) -> Result<Value, String> {
    pass_at(root, root, settings, apply, now_s)
}

impl Room {
    /// The source of the rename decides the mount. A gone checkout's record can be on a third filesystem.
    fn move_source(&self) -> Result<&Path, String> {
        if self.verdict == Verdict::Record {
            self.admin.as_deref().ok_or_else(|| "the registry record path is missing".to_owned())
        } else {
            Ok(&self.path)
        }
    }
}

/// Options for [`trash_bound_with`]: normal passes read move-time `collect.json` sizes O(change);
/// a rare audit walk re-measures every excess entry on disk and reports drift.
#[derive(Clone, Copy, Debug, Default)]
pub struct TrashBoundOpts {
    /// When true, walk every excess entry on disk to audit manifest drift instead of trusting `collect.json`.
    pub audit: bool,
    /// When true, write measured `bytes`/`nodes`/`sized_at` back into `collect.json` after walking an entry
    /// (backfilling legacy entries once and refreshing drifted entries during an audit).
    pub backfill: bool,
    /// Pass timestamp recorded in `sized_at` on backfill/refresh.
    pub now_s: i64,
}

/// All repositories in a step share the same trash limit and custody-book snapshot. Both kinds of move write a collect.json stamp.
#[derive(Default)]
pub struct TrashPlan {
    /// What the walk would move into the trash; a walk resumed after a cut puts back what it had planned.
    pub sources: Vec<PathBuf>,
    unit_holds: Option<Result<units::Holds, String>>,
    grants: Option<Option<Grants>>,
}

impl TrashPlan {
    pub fn bound(&self, settings: &Settings) -> Result<Value, String> {
        self.bound_with(settings, &TrashBoundOpts::default())
    }

    pub fn bound_with(&self, settings: &Settings, opts: &TrashBoundOpts) -> Result<Value, String> {
        trash_bound_with(settings, &self.sources, opts)
    }
}

/// One pass over `repo`, reading the custody book under `state_root`, on a host with no pane: a test's. Every door and the
/// gc loop hand `pass_in_step` their own reading.
pub fn pass_at(state_root: &Path, repo: &Path, settings: &Settings, apply: bool, now_s: i64) -> Result<Value, String> {
    pass_in_step(state_root, repo, settings, apply, now_s, &|| Ok(Default::default()), None)
}

/// Persist any in-memory `WorkGcCache` updates once at the end of a multi-repository `work-gc` step.
pub fn flush_cache(state_root: &Path, settings: &Settings) {
    if fs::symlink_metadata(state_root.join(".git")).is_err() {
        cache::save_disk_cache(state_root, settings.board.kept_bytes);
    }
}

fn cache_root_for<'a>(state_root: &'a Path, repo: &Path) -> Option<&'a Path> {
    (state_root != repo && fs::symlink_metadata(state_root.join(".git")).is_err()).then_some(state_root)
}

/// A multi-repository caller supplies one plan and reports its bound once, after all per-repo caps.
pub fn pass_in_step(state_root: &Path, repo: &Path, settings: &Settings, apply: bool, now_s: i64, panes: crate::retire::Panes,
                    step: Option<&mut TrashPlan>) -> Result<Value, String> {
    let started = Instant::now();
    if let Some(cache_root) = cache_root_for(state_root, repo) {
        cache::load_disk_cache(cache_root, settings.board.kept_bytes);
    }
    let trash = trash_root(&settings.gc_trash_dir)?;
    let cap = settings.gc_per_pass;
    let git = Git { timeout: settings.git_timeout };
    let gc = GcGit::new(&git);
    let common = common_dir_fast(repo, &gc);
    let trunk = trunk_of_fast(repo, common.as_deref(), &gc);
    let lane_opt = lane_root(repo).ok();
    let mut single = TrashPlan::default();
    let standalone = step.is_none();
    let forecast = step.unwrap_or(&mut single);
    let grants_ref = forecast.grants.get_or_insert_with(|| Book::open(state_root, settings).read().ok()).as_ref();
    let Plan { mut rooms, judged, max_deferred, storage_checked } = plan(state_root, repo, settings, &gc, now_s, trunk.as_deref(), common.as_deref(), grants_ref, apply)?;
    if rooms.iter().any(|r| r.verdict != Verdict::Keep) {
        let problem = match storage_checked {
            Some(p) => p,
            None => storage_problem(repo, common.as_deref(), &gc),
        };
        if let Some(problem) = problem {
            for r in rooms.iter_mut().filter(|r| r.verdict != Verdict::Keep) {
                r.verdict = Verdict::Keep;
                r.why = format!("{problem}, so its refs are no proof a commit's payload is held");
            }
        }
    }
    hold_occupied(&mut rooms, panes);
    if rooms.iter().any(|r| r.verdict.eligible()) {
        // Share a preview across the step. Refresh after each repository's potentially long
        // git checks, just before its apply loop, not once per room or once for the whole estate.
        if apply { forecast.unit_holds = None; }
        let holds = forecast.unit_holds.get_or_insert_with(|| units::Holds::read()
            .map_err(|e| format!("systemd reference census UNKNOWN: {e}"))).as_ref().map_err(Clone::clone)?;
        for room in rooms.iter_mut().filter(|r| r.verdict.eligible() && holds.names(&r.path)) {
            room.verdict = Verdict::Keep;
            room.why = "a systemd user unit or its launcher names this checkout".into();
        }
    }
    let eligible: Vec<&Room> = rooms.iter().filter(|r| r.verdict.eligible()).collect();
    let reported = rooms.iter().filter(|r| r.verdict == Verdict::Report).count();
    let mount_table = if apply { mounts().unwrap_or_default() } else { Vec::new() };
    let mut lines = vec![format!(
        "fab work gc — {}: {} room(s), {} to collect ({}); trunk {}; every branch kept; a landed room is removed once nothing in it can be lost, any other goes to the trash",
        repo.display(), rooms.len(), eligible.len(),
        if apply { "APPLYING" } else { "dry run; --apply collects" },
        trunk.clone().unwrap_or_else(|| "UNKNOWN".to_owned()),
    )];
    for r in rooms.iter().filter(|r| matches!(r.verdict, Verdict::Keep | Verdict::Report)) {
        lines.push(format!("  {:<7} {}  {}", r.verdict.word(), r.path.display(), r.why));
    }
    let (mut would, mut collected, mut deferred, mut refusals) = (Vec::new(), Vec::new(), 0usize, Vec::new());
    for (n, r) in eligible.iter().enumerate() {
        if n >= cap {
            lines.push(format!("  DEFER   {}  past work.gc_per_pass ({cap}) this pass; the next pass takes it", r.path.display()));
            deferred += 1;
        } else if !apply {
            lines.push(format!("  {} {}  {}", r.verdict.word(), r.path.display(), r.why));
            would.push(r.path.display().to_string());
            forecast.sources.push(r.move_source()?.to_path_buf());
        } else {
            let recheck = || {
                let grants = Book::open(state_root, settings).read().ok();
                let (verdict, why) = if r.verdict == Verdict::Record {
                    let Some(admin) = r.admin.as_deref() else { return Err("missing admin record".to_owned()) };
                    let fresh_trunk = trunk_of_fast(repo, common.as_deref(), &gc);
                    verdict_for_gone_record(&r.path, admin, repo, lane_opt.as_deref(), now_s, fresh_trunk.as_deref(), common.as_deref(), settings, grants.as_ref(), &gc, false)
                } else {
                    let fresh_trunk = trunk_of_fast(repo, common.as_deref(), &gc);
                    let (v, w, _) = verdict_for_live(&r.path, repo, &gc, now_s, fresh_trunk.as_deref(), common.as_deref(), settings, grants.as_ref(), r.scope);
                    (v, w)
                };
                if verdict != r.verdict { return Err(format!("fresh safety check says KEEP: {why}")); }
                if pin_word(&why) != pin_word(&r.why) {
                    return Err(format!("fresh safety check says KEEP: what holds its commits changed since the scan ({why})"));
                }
                // A gone directory is no proof that no pane is bound to its path, so a record is re-proven as a room is.
                match panes().map(|census| census.at(&r.path)) {
                    Err(why) => return Err(format!("fresh safety check says KEEP: pane binding UNKNOWN since the scan ({why})")),
                    Ok(bound) if !bound.is_empty() => return Err(format!("fresh safety check says KEEP: a pane took it since the scan ({})", bound.join(","))),
                    Ok(_) => {}
                }
                if r.verdict == Verdict::Record { return Ok(()); }
                occupants_keep(&r.path)
            };
            // A room the land record names landed is removed with its pins or kept: never the trash, whatever look fails.
            let owed = Cell::new(pins(r) || (finished(r) && recorded_lane(&r.path, settings)));
            let removed = if finished(r) { remove_landed(r, repo, state_root, settings, &gc, trunk.as_deref(), &recheck, panes, &owed) } else { Err(String::new()) };
            let removed = if owed.get() {
                removed.map_err(|kept| format!("kept where it is, never the trash (its reflog's own commits would go with a pruned admin): {kept}"))
            } else {
                removed.or_else(|kept| collect(r, repo, &trash, settings, &mount_table, now_s, &kept, recheck, occupants_keep))
            };
            match removed {
                Ok(line) => {
                    cache::evict_dirty(&r.path);
                    cache::evict_clean(&r.path);
                    lines.push(format!("  {line}"));
                    collected.push(r.path.display().to_string());
                }
                Err(e) => {
                    lines.push(format!("  FAILED {}: {e}; the room is where it was or in the trash, never deleted", r.path.display()));
                    refusals.push(json!({"path": r.path.display().to_string(), "reason": e}));
                }
            }
        }
    }
    let failed = refusals.len();
    // This pass only quarantines. Recount after a move; only trash-reap can delete reviewed entries.
    let bound = if !standalone { None } else {
        let got = forecast.bound_with(settings, &TrashBoundOpts { audit: false, backfill: apply, now_s })?;
        if let Some(line) = got.get("line").and_then(Value::as_str) { lines.push(line.to_owned()); }
        Some(got)
    };
    let (word, n) = if apply { ("collected", collected.len()) } else { ("would-collect", would.len()) };
    lines.push(format!(
        "fab work gc: {word}={n} kept={}{}{}{}",
        rooms.len().saturating_sub(eligible.len() + reported),
        if reported > 0 { format!(" would-reap={reported} (work.reap.enabled=report)") } else { String::new() },
        if deferred > 0 { format!(" deferred={deferred} (work.gc_per_pass)") } else { String::new() },
        if failed > 0 { format!(" failed={failed}") } else { String::new() },
    ));
    let remaining = rooms.len().saturating_sub(collected.len());
    let alarm = settings.reap_alarm_rooms > 0 && remaining > settings.reap_alarm_rooms;
    if alarm {
        lines.push(format!("fab work gc: ALARM {remaining} rooms stay registered, past work.reap.alarm_rooms ({})", settings.reap_alarm_rooms));
    }
    let mut kept = serde_json::Map::new();
    for r in rooms.iter().filter(|r| r.verdict == Verdict::Keep) {
        let n = kept.entry(reason_of(&r.why)).or_insert(json!(0));
        *n = json!(n.as_u64().unwrap_or(0) + 1);
    }
    let wall_s = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
    let mut got = json!({"lines": lines, "would": would, "collected": collected, "deferred": deferred, "pruned": 0,
        "rooms": rooms.len(), "reported": reported, "failed": failed, "refusals": refusals, "kept": kept, "judged_rooms": judged,
        "git_calls": gc.calls.get(), "wall_s": wall_s});
    if let Some(m) = max_deferred {
        got["status_deferred_max_passes"] = json!(m);
    }
    if let Some(b) = bound {
        got["trash_bound"] = b;
    }
    if alarm {
        got["alarm"] = json!(settings.reap_alarm_rooms);
    }
    if standalone {
        if let Some(cache_root) = cache_root_for(state_root, repo) {
            cache::save_disk_cache(cache_root, settings.board.kept_bytes);
        }
    }
    Ok(got)
}

/// The occupancy half of the fresh safety check, answered at whatever path the room currently
/// answers to: the original path while the source sits there, the `.gc-aside-` path after the
/// rename — a seat's cwd moves with the rename, so only the aside path still names it
/// (task/0b53f757).
fn occupants_keep(path: &Path) -> Result<(), String> {
    match crate::retire::occupants(path) {
        Ok(pids) if pids.is_empty() => Ok(()),
        Ok(pids) => Err(format!("fresh safety check says KEEP: occupied: cwd of pid {}", pids.join(","))),
        Err(_) => Err("fresh safety check says KEEP: occupancy UNKNOWN (the process census did not read)".to_owned()),
    }
}

/// The two safety looks one copy-path move makes, in order (task/0b53f757): `at_source` runs while
/// the source still sits at its original path — the fresh verdict and the occupancy census there —
/// after the copy verifies and before the source is renamed aside; `at_aside` runs after the aside
/// map-compare, scoped to the aside path alone. The verdict is never re-asked at the aside: the
/// room record's path moved with the rename, so that question was already answered at the source,
/// and reading the moved-from path would answer KEEP on a room that is merely mid-move.
#[derive(Clone, Copy)]
struct MoveChecks<'a> {
    at_source: &'a dyn Fn() -> Result<(), String>,
    at_aside: &'a dyn Fn(&Path) -> Result<(), String>,
}

/// Move one collected room (or gone room's registry record) into the trash, keeping its branch.
/// A same-mount move is a rename; a victim whose trash sits on another mount (a `/tmp` room,
/// `trash.copy_out_fstypes`) is copied, verified complete, and only then removed — never deleted.
/// `recheck` is the first look, before the move starts; `aside_check` is the occupancy-only look
/// the copy path runs against the renamed-aside source (task/0b53f757).
#[allow(clippy::too_many_arguments)]
fn collect(room: &Room, root: &Path, trash: &Trash, settings: &Settings, mount_table: &[(String, String)], now_s: i64, kept: &str, recheck: impl Fn() -> Result<(), String>, aside_check: impl Fn(&Path) -> Result<(), String>) -> Result<String, String> {
    let record_only = room.verdict == Verdict::Record;
    let source = room.move_source()?;
    let base = trash_base(source, &trash.dir, &settings.trash_mount_dir, &settings.trash_copy_out_fstypes, mount_table);
    create_dir_0700(&base).map_err(|e| format!("the trash root did not create ({e})"))?;
    if base != trash.dir {
        register_mount_trash(&trash.dir, &base).map_err(|e| format!("the per-mount trash did not register ({e})"))?;
    }
    let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "room".to_owned());
    let prefix = if record_only { format!("{name}-record") } else { name };
    let dest = reserve_stamp(&base, &prefix, now_s).map_err(|e| format!("the trash stamp did not create ({e})"))?;
    if let Err(e) = recheck() {
        let _ = std::fs::remove_dir(&dest);
        return Err(e);
    }
    // `recheck` runs again inside the copy path while the source still sits at its original path,
    // and the occupancy-only `aside_check` runs against the renamed-aside source before it is
    // removed — the second and third looks are what make a mid-copy arrival safe (task/0b53f757).
    let checks = MoveChecks { at_source: &recheck, at_aside: &aside_check };
    let (moved, residue) = if record_only {
        let dst = dest.join("admin");
        let residue = match move_entry(source, &dst, Some(checks)) {
            Ok(left) => left,
            Err(e) => { let _ = std::fs::remove_dir(&dest); return Err(format!("the record move failed ({e})")); }
        };
        (dst, residue)
    } else {
        let dst = dest.join("worktree");
        let residue = match move_entry(&room.path, &dst, Some(checks)) {
            Ok(left) => left,
            Err(e) => { let _ = std::fs::remove_dir(&dest); return Err(format!("the move failed ({e})")); }
        };
        if let Some(admin) = &room.admin { let _ = move_entry(admin, &dest.join("admin"), None); }
        (dst, residue)
    };
    let (bytes, nodes) = tree_stats(&dest);
    let mut record = json!({"room": room.path.display().to_string(), "repo": root.display().to_string(), "collected_at": now_s,
        "why": room.why, "record_only": record_only, "bytes": bytes, "nodes": nodes, "sized_at": now_s});
    if !kept.is_empty() { record["not_removed"] = json!(kept); }
    // The manifest lands before the outcome is reported: a verified copy whose source would not
    // fully remove is still a collected room — the residue is named, never lost to "move failed".
    let _ = std::fs::write(dest.join("collect.json"), record.to_string());
    let tag = if record_only { "record " } else { "" };
    let why = if kept.is_empty() { String::new() } else { format!("; not removed: {kept}") };
    Ok(match residue {
        Some(left) => format!("COLLECT {}  {tag}copied to {}; source not fully removed: {}{why}", room.path.display(), moved.display(), left.display()),
        None => format!("COLLECT {}  {tag}moved to {}{why}", room.path.display(), moved.display()),
    })
}

/// The word a finished room's verdict opens with: its tree is clean and the trunk or a remote holds every commit it
/// names.
const HELD: &str = "clean, held by ";

/// The word a landed lane room's verdict opens with when its HEAD reflog also names commits only the room holds (an amend, a reset before the land).
const PINNED: &str = "clean, recorded landed on ";

/// The word an abandoned room's verdict opens with when it names commits no branch, trunk or remote holds (a detached HEAD, an amend, a reset before the push).
const ABANDONED_PINS: &str = "abandoned: clean, commits only it names are pinned under work.gc_rescue_namespace at removal";

/// Which pin a verdict's words promise: none, a landed lane's reflog commits, or an abandoned room's own commits.
fn pin_word(why: &str) -> u8 { if why.starts_with(PINNED) { 1 } else if why.starts_with(ABANDONED_PINS) { 2 } else { 0 } }

/// Why an abandoned room stays inside its window: who holds its commits, and when it last moved.
fn abandoned_keep(private: bool, tip: &str, secs: i64, key: &str, bound: i64) -> String {
    let holds = if private { "only this room names" } else { "a local branch holds" };
    format!("unlanded, unpushed commits {holds} (HEAD {}); moved {secs}s ago, inside {key} ({bound}s)", &tip[..tip.len().min(12)])
}

/// An abandoned room's verdict past its window: a branch keeps its commits, or retire pins the ones only it names.
fn abandoned_why(private: bool, secs: i64, report: bool) -> String {
    let what = if private {
        format!("{ABANDONED_PINS}, idle {secs}s")
    } else {
        format!("abandoned: unpushed commits a local branch keeps, clean, idle {secs}s")
    };
    if report { format!("{what} (work.reap.enabled=report: named, not moved)") } else { what }
}

/// What a finished room's verdict says was read: every commit held, or a landed HEAD whose reflog's own commits are pinned.
fn held_words(pinned: bool, trunk: &str) -> String {
    if pinned {
        format!("{PINNED}{trunk}; its HEAD reflog's own commits are pinned under work.gc_rescue_namespace at removal")
    } else {
        format!("{HELD}{trunk} or a remote")
    }
}

fn finished(room: &Room) -> bool { room.verdict == Verdict::Collect && (room.why.starts_with(HELD) || pins(room)) }

fn recorded_lane(path: &Path, settings: &Settings) -> bool {
    room_admin(path).and_then(|a| admin_branch(&a, settings))
        .is_some_and(|b| b.starts_with("lane/") && landed_lanes(settings).contains_key(&b))
}

/// A landed room whose reflog's own commits go to pins. It never goes to the trash: a trashed room's admin is pruned with
/// its reflog, and those commits would be lost.
fn pins(room: &Room) -> bool { room.verdict == Verdict::Collect && pin_word(&room.why) != 0 }

/// The lanes the land record says landed: each `lane/*` branch and the tips its `pushed` rows name (scripts/land
/// `record_land_run`, at `work.gc_land_record`). A missing, unreadable or empty-named record names none, so no room is
/// judged landed by it. Read once per change of the file (its size and mtime), not once per room.
type Landed = std::sync::Arc<HashMap<String, BTreeSet<String>>>;

fn landed_lanes(settings: &Settings) -> Landed {
    use std::sync::{Arc, Mutex};
    static SEEN: Mutex<Option<(PathBuf, u64, i64, Landed)>> = Mutex::new(None);
    let raw = settings.gc_land_record.trim();
    if raw.is_empty() { return Arc::default(); }
    let path = PathBuf::from(shellexpand_home(raw));
    let Ok(md) = fs::metadata(&path) else { return Arc::default() };
    let (len, mtime) = (md.len(), md.mtime());
    let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((p, l, m, got)) = seen.as_ref() {
        if *p == path && *l == len && *m == mtime { return got.clone(); }
    }
    let Ok(bytes) = fleetd_infra::fs::read_regular(&path) else { return Arc::default() };
    let mut lanes: HashMap<String, BTreeSet<String>> = HashMap::new();
    for line in String::from_utf8_lossy(&bytes).lines().filter(|l| l.contains("\"pushed\"")) {
        let Ok(row) = serde_json::from_str::<Value>(line) else { continue };
        let word = |k: &str| row.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
        if let (Some("pushed"), Some(lane), Some(tip)) = (word("outcome"), word("lane"), word("tip")) {
            if lane.starts_with("lane/") && is_oid(tip) { lanes.entry(lane.to_owned()).or_default().insert(tip.to_owned()); }
        }
    }
    let got: Landed = Arc::new(lanes);
    *seen = Some((path, len, mtime, got.clone()));
    got
}

/// Whether a room whose HEAD the trunk holds, and whose reflog names a commit neither the trunk nor a remote holds, is a landed lane that ends now: a `lane/*` branch the land record names pushed at a commit the room holds (its HEAD or one its reflog names), no repository of its own, its HEAD on the trunk.
#[allow(clippy::too_many_arguments)] // the room's readings, each one gate
fn landed_with_private_reflog(head_held: bool, reflog_held: bool, own: Option<bool>, branch: Option<&str>, tip: &str, roots: &BTreeSet<String>,
                              on_trunk: Option<bool>, record: &Landed) -> bool {
    head_held && !reflog_held && own == Some(false) && on_trunk == Some(true)
        && branch.filter(|b| b.starts_with("lane/")).and_then(|b| record.get(b))
            .is_some_and(|tips| tips.contains(tip) || roots.iter().any(|r| tips.contains(r)))
}

#[allow(clippy::too_many_arguments)] // the room, the proofs the pass already holds and the pane reading
fn remove_landed(room: &Room, root: &Path, state_root: &Path, settings: &Settings, gc: &GcGit, trunk: Option<&str>,
                 recheck: &dyn Fn() -> Result<(), String>, panes: crate::retire::Panes, owed: &Cell<bool>) -> Result<String, String> {
    use crate::retire::{self, Keep, Want};
    let path = room.path.as_path();
    let trunk = trunk.ok_or("the trunk is UNKNOWN")?;
    let admin = room_admin(path).ok_or("its .git file did not read")?;
    let lock = read_lock(&admin, settings)?;
    let cx = retire::Cx::new(settings, state_root);
    let want = Want { kind: retire::kind(root, path).unwrap_or(retire::ELSEWHERE), phantom: false, lease_lock: lock.as_deref() };
    let custody = || -> Result<(), Keep> {
        let pids = retire::occupants(path)?;
        if !pids.is_empty() {
            return Err(Keep::Refused("live-work", format!("occupied: cwd of pid {}", pids.join(","))));
        }
        match panes().map_err(|why| Keep::Unknown(format!("pane binding UNKNOWN ({why})")))?.at(path) {
            bound if bound.is_empty() => Ok(()),
            bound => Err(Keep::Refused("live-work", format!("a pane took it ({})", bound.join(",")))),
        }
    };
    let mut observe = || -> Result<retire::Snap, Keep> {
        custody()?;
        let mut snap = retire::snapshot(&cx, root, path, &want)?;
        let loose = |tips: &[String], held_by: &[&str]| batch_unreached(gc, root, &tips.iter().cloned().collect(), held_by)
            .ok_or_else(|| Keep::Unknown(format!("whether {} holds its commits is UNKNOWN", held_by.join(" or "))));
        let own = loose(&snap.roots, &[trunk])?;
        let recorded = || {
            let roots: BTreeSet<String> = snap.roots.iter().cloned().collect();
            let branch = snap.branch.as_deref().map(|b| b.strip_prefix("refs/heads/").unwrap_or(b));
            landed_with_private_reflog(true, false, Some(false), branch, &snap.head, &roots, Some(true), &landed_lanes(settings))
        };
        // An abandoned room's HEAD need not be the trunk's: every commit it names off the trunk, HEAD too, is pinned.
        let abandoned = pin_word(&room.why) == 2;
        let pinning = !own.is_empty() && (abandoned || (!own.contains(&snap.head) && (pins(room) || recorded())));
        // Once a pin is owed the room never falls back to the trash, even when the pin itself fails (fleet-codex).
        owed.set(owed.get() || pinning);
        if let Some(tip) = own.iter().find(|tip| !pinning || (!abandoned && **tip == snap.head)) {
            return Err(Keep::Refused("not-landed", format!("commit {tip} is not on {trunk}")));
        }
        snap.roots.retain(|tip| own.contains(tip));
        let fetched = loose(&snap.fetched, &[trunk, "--remotes"])?;
        snap.fetched.retain(|tip| fetched.contains(tip));
        Ok(snap)
    };
    let mut last = |snap: &retire::Snap| -> Result<(), Keep> {
        recheck().map_err(Keep::Unknown)?;
        if retire::lease_lock(&snap.admin, lock.as_deref(), settings.retire.output_bytes)? != snap.lease_lock {
            return Err(Keep::Refused("release-lock", "its lock changed since the scan".into()));
        }
        Ok(())
    };
    let mut remove = |snap: &retire::Snap| retire::remove_room(&cx, root, snap, lock.as_deref());
    let done = retire::retire(&cx, root, path, &mut observe, &mut last, &mut remove);
    match done.kept {
        None => Ok(format!("COLLECT {}  removed: {}", path.display(), room.why)),
        Some(keep) => Err(keep.why().to_owned()),
    }
}

/// The copy path (task/d70764d5fae0, reordered task/0b53f757): a copy takes seconds to minutes,
/// so the source is mapped BEFORE the copy (kind, size, mtime in ns, link target per entry), the
/// copy must equal the source on kind/size/link target (a copy stamps fresh mtimes, so mtime is
/// never compared src-vs-dst), and the second `at_source` look runs while the source still sits
/// at its original path. The source is then renamed ASIDE on its own mount — a seat sees a clean
/// ENOENT, never a half-removed room — mapped and compared again, and only then does the
/// occupancy-only `at_aside` look run, scoped to the aside path: a seat's cwd moved with the
/// rename, so only the aside path still names it, and the verdict is not re-asked because the
/// room record's path moved with it. Any difference drops the copy and restores the source,
/// naming the path that changed. `Ok(Some(path))` means the copy verified but the source would
/// not fully remove: the residue stays at `path` for the report.
fn move_entry(src: &Path, dst: &Path, checks: Option<MoveChecks<'_>>) -> Result<Option<PathBuf>, String> {
    match fs::rename(src, dst) {
        Ok(()) => return Ok(None),
        Err(e) if e.raw_os_error() != Some(18) => return Err(format!("the rename failed ({e})")),
        Err(_) => {}
    }
    let md = fs::symlink_metadata(src).map_err(|e| format!("the source did not read ({e})"))?;
    let before = tree_map(src).map_err(|e| format!("the source tree did not map ({e})"))?;
    let copied = if md.is_dir() {
        copy_tree(src, dst)
    } else if md.file_type().is_symlink() {
        fs::read_link(src).and_then(|t| std::os::unix::fs::symlink(t, dst))
    } else {
        fs::copy(src, dst).and_then(|_| fs::set_permissions(dst, md.permissions()))
    };
    if let Err(e) = copied {
        // The copy never completed: drop the partial destination; the source is untouched.
        drop_partial(dst, md.is_dir());
        return Err(format!("the copy failed ({e})"));
    }
    #[cfg(test)]
    copy_hook(CopyPoint::Copied(src.to_path_buf()));
    // The second look runs while the source still answers to its original path: the fresh verdict
    // and the occupancy census there. After the rename aside `src` no longer exists — the verdict
    // would read a mid-move room as KEEP and the census would miss a cwd now named `.gc-aside-`
    // (task/0b53f757). The source never left its path on this refusal, so there is nothing to
    // restore; only the partial copy drops.
    if let Some(c) = checks {
        if let Err(e) = (c.at_source)() {
            drop_partial(dst, md.is_dir());
            return Err(e);
        }
    }
    // Rename the source aside before the final compare: the compare runs against the aside, and a
    // refusal renames it straight back.
    let aside = aside_path(src);
    if let Err(e) = fs::rename(src, &aside) {
        drop_partial(dst, md.is_dir());
        return Err(format!("the source could not be renamed aside ({e}); the copy was dropped"));
    }
    let restore = |why: String| -> String {
        match fs::rename(&aside, src) {
            Ok(()) => format!("{why}; the source was restored"),
            Err(e) => format!("{why}; the source sits at {} (rename back failed: {e})", aside.display()),
        }
    };
    let after = match tree_map(&aside) {
        Ok(m) => m,
        Err(e) => {
            let why = restore(format!("the source tree did not map after the copy ({e})"));
            drop_partial(dst, md.is_dir());
            return Err(why);
        }
    };
    if let Some(rel) = map_diff(&before, &after, true) {
        let why = restore(format!("the source changed during the copy at {rel}"));
        drop_partial(dst, md.is_dir());
        return Err(why);
    }
    let dst_map = match tree_map(dst) {
        Ok(m) => m,
        Err(e) => {
            let why = restore(format!("the copy did not map ({e})"));
            drop_partial(dst, md.is_dir());
            return Err(why);
        }
    };
    if let Some(rel) = map_diff(&after, &dst_map, false) {
        let why = restore(format!("the copy differs from the source at {rel}"));
        drop_partial(dst, md.is_dir());
        return Err(why);
    }
    if let Some(c) = checks {
        #[cfg(test)]
        copy_hook(CopyPoint::BeforeAsideCheck(aside.clone()));
        // Only the occupancy census re-runs here, scoped to the aside path: the verdict's question
        // is about the room record, which moved with the rename, while a cwd or open folder inside
        // the renamed room now answers only to the aside path (task/0b53f757).
        if let Err(e) = (c.at_aside)(&aside) {
            let why = restore(e);
            drop_partial(dst, md.is_dir());
            return Err(why);
        }
    }
    #[cfg(test)]
    copy_hook(CopyPoint::BeforeRemove(aside.clone()));
    match if md.is_dir() { fs::remove_dir_all(&aside) } else { fs::remove_file(&aside) } {
        Ok(()) => Ok(None),
        // The copy is verified and the manifest will be written: report the residue, not a failure.
        Err(_) => Ok(Some(aside)),
    }
}

/// The rename-aside sibling of `src`: same directory, hence the same mount, under a `.gc-aside-`
/// name no room uses, unique per move by pid and nanos.
fn aside_path(src: &Path) -> PathBuf {
    let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "room".to_owned());
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    src.with_file_name(format!(".{name}.gc-aside-{}-{nanos}", std::process::id()))
}

/// Drop a destination a failed copy or compare left behind; the source is never touched here.
fn drop_partial(dst: &Path, is_dir: bool) {
    let _ = if is_dir { fs::remove_dir_all(dst) } else { fs::remove_file(dst) };
}

/// Test-only seam: `Copied` fires between a finished copy and the second look at the source,
/// `BeforeAsideCheck` between the aside map-compare and the occupancy-only aside look, and
/// `BeforeRemove` between that look and the source removal — the windows a fault can land in.
/// The path lets a hook act only on its own move when tests run in parallel.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
enum CopyPoint {
    Copied(PathBuf),
    BeforeAsideCheck(PathBuf),
    BeforeRemove(PathBuf),
}

#[cfg(test)]
type CopyHook = Box<dyn Fn(CopyPoint) + Send>;

#[cfg(test)]
static COPY_HOOK: std::sync::Mutex<Option<CopyHook>> = std::sync::Mutex::new(None);

/// One armed hook at a time: tests that set `COPY_HOOK` hold this for their whole run, so a
/// parallel test's guard cannot clear or replace the hook mid-move. The hook itself is still
/// path-checked, so other tests' moves firing `copy_hook` are no-ops.
#[cfg(test)]
static HOOK_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
fn copy_hook(point: CopyPoint) {
    if let Some(hook) = COPY_HOOK.lock().unwrap().as_ref() {
        hook(point);
    }
}

/// Depth-first copy of one tree for the EXDEV fallback: symlinks recreated, never followed,
/// and every entry's io result propagates so a partial copy is an error, not a truncation.
fn copy_tree(src: &Path, dst: &Path) -> io::Result<()> {
    let mode = fs::symlink_metadata(src)?.permissions();
    fs::create_dir(dst)?;
    let _ = fs::set_permissions(dst, mode);
    for e in fs::read_dir(src)? {
        let e = e?;
        let (s, d) = (e.path(), dst.join(e.file_name()));
        let t = e.file_type()?;
        if t.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&s)?, &d)?;
        } else if t.is_dir() {
            copy_tree(&s, &d)?;
        } else {
            fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

/// A pass uses one timestamp for every room. Never accept an existing directory as our own,
/// even an empty one. Keep seconds last so collect_key still orders every collision correctly.
fn reserve_stamp(base: &Path, prefix: &str, now_s: i64) -> io::Result<PathBuf> {
    for n in 0..1024 {
        let dest = base.join(if n == 0 { format!("{prefix}-{now_s}") } else { format!("{prefix}-{n}-{now_s}") });
        match fs::DirBuilder::new().mode(0o700).create(&dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "all trash stamp names in use"))
}

fn create_dir_0700(dir: &Path) -> io::Result<()> { fs::DirBuilder::new().recursive(true).mode(0o700).create(dir) }

/// The sort key of one collected entry: the `now_s` its name ends in (`<name>-<now_s>`,
/// `<name>-record-<now_s>`), else its marker's mtime, else 0 — never a guessed order.
fn collect_key(path: &Path) -> i64 {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        if let Some((_, stamp)) = name.rsplit_once('-') {
            if let Ok(secs) = stamp.parse::<i64>() {
                return secs;
            }
        }
    }
    fs::symlink_metadata(path.join("collect.json"))
        .map(|m| m.mtime())
        .unwrap_or(0)
}

/// Every trash the bound covers, the configured `root` first and then each per-mount trash it registered, with this
/// writer's own collected entries in each (a child directory holding a regular `collect.json`), oldest first.
pub(crate) fn trash_entries(root: &Path) -> Vec<(PathBuf, Vec<(i64, PathBuf)>)> {
    let mut roots = vec![root.to_path_buf()];
    // fail-open-allow: FAIL-CLOSED: an absent or unreadable mount registry bounds only the configured trash; it removes nothing more.
    if let Ok(reg) = fs::read_to_string(root.join(MOUNT_REGISTRY)) {
        roots.extend(reg.lines().map(str::trim).filter(|l| !l.is_empty()).map(PathBuf::from));
    }
    let mut out: Vec<(PathBuf, Vec<(i64, PathBuf)>)> = Vec::new();
    for base in roots {
        if out.iter().any(|(b, _)| *b == base) {
            continue;
        }
        let entries = entries_at(&base);
        out.push((base, entries));
    }
    out
}

fn entries_at(base: &Path) -> Vec<(i64, PathBuf)> {
    let mut entries = Vec::new();
    if let Ok(rd) = fs::read_dir(base) {
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            if !ft.is_dir() { continue; }
            let path = e.path();
            let Ok(marker) = fs::symlink_metadata(path.join("collect.json")) else { continue };
            if marker.is_file() {
                entries.push((collect_key(&path), path));
            }
        }
    }
    entries.sort_by_key(|(key, _)| *key);
    entries
}

/// Iterative (allocated bytes, nodes) of a tree on disk, links never followed.
fn tree_stats(path: &Path) -> (u64, u64) {
    let (mut total, mut nodes) = (0u64, 0u64);
    let mut stack = vec![path.to_path_buf()];
    while let Some(here) = stack.pop() {
        let Ok(md) = fs::symlink_metadata(&here) else { continue };
        let alloc = md.blocks().saturating_mul(512);
        total = total.saturating_add(if alloc == 0 { md.size() } else { alloc });
        nodes = nodes.saturating_add(1);
        if md.is_dir() {
            if let Ok(rd) = fs::read_dir(&here) {
                for e in rd.flatten() {
                    stack.push(e.path());
                }
            }
        }
    }
    (total, nodes)
}

/// One entry's fingerprint in a [`tree_map`]: kind (1 dir, 2 symlink, 3 other), size, mtime in
/// ns, and link target. `mtime_ns` is compared source-to-source only — a copy stamps fresh
/// mtimes, so src-vs-copy compares [`same_mark`] instead of whole-mark equality.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mark {
    kind: u8,
    size: u64,
    mtime_ns: i128,
    target: Option<PathBuf>,
}

/// Kind, size and link target — everything a copy must reproduce; the mtime is the copier's own.
fn same_mark(a: &Mark, b: &Mark) -> bool {
    a.kind == b.kind && a.size == b.size && a.target == b.target
}

/// The first relative path where two [`tree_map`]s disagree, named so a refusal says what
/// changed. `exact` compares whole marks (the source before vs after the copy, where even an
/// mtime move is a write); otherwise kind, size and link target (source vs its copy).
fn map_diff(a: &BTreeMap<String, Mark>, b: &BTreeMap<String, Mark>, exact: bool) -> Option<String> {
    for (rel, ma) in a {
        match b.get(rel) {
            None => return Some(format!("{rel} (gone)")),
            Some(mb) => {
                let same = if exact { ma == mb } else { same_mark(ma, mb) };
                if !same {
                    return Some(rel.clone());
                }
            }
        }
    }
    b.keys()
        .find(|rel| !a.contains_key(rel.as_str()))
        .map(|rel| format!("{rel} (added)"))
}

/// True only when two trees hold the same relative paths with the same kinds and sizes —
/// the bar the EXDEV copy must clear before the source is removed. Kept for the copy-verify
/// tooth; the move itself compares [`tree_map`]s through [`map_diff`].
#[cfg(test)]
fn same_tree(src: &Path, dst: &Path) -> io::Result<bool> {
    Ok(map_diff(&tree_map(src)?, &tree_map(dst)?, false).is_none())
}

/// The relative-path → [`Mark`] map of one tree on disk, links never followed: kind 1 is a
/// directory (size unrecorded), 2 a symlink, 3 anything else compared by `md.size()`. An entry
/// that cannot be read — its own metadata, its link target, or a directory listing — is an
/// ERROR, never a skip: a skipped entry must never count as equal.
fn tree_map(path: &Path) -> io::Result<BTreeMap<String, Mark>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(path.to_path_buf(), String::new())];
    while let Some((here, rel)) = stack.pop() {
        let md = fs::symlink_metadata(&here)?;
        let ft = md.file_type();
        let kind = if ft.is_dir() { 1 } else if ft.is_symlink() { 2 } else { 3 };
        let target = if ft.is_symlink() { Some(fs::read_link(&here)?) } else { None };
        let mtime_ns = i128::from(md.mtime()) * 1_000_000_000 + i128::from(md.mtime_nsec());
        out.insert(
            rel.clone(),
            Mark { kind, size: if ft.is_dir() { 0 } else { md.size() }, mtime_ns, target },
        );
        if ft.is_dir() {
            for e in fs::read_dir(&here)? {
                let e = e?;
                let name = e.file_name().to_string_lossy().into_owned();
                let child = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                stack.push((e.path(), child));
            }
        }
    }
    Ok(out)
}

const COLLECT_MANIFEST_MAX_BYTES: u64 = 64 << 10;

/// Read the move-time `bytes` recorded in `<entry>/collect.json`, without following symlinks.
fn read_manifest_bytes(entry: &Path) -> Option<u64> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(&entry.join("collect.json"), COLLECT_MANIFEST_MAX_BYTES, false).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    doc.get("bytes").and_then(Value::as_u64)
}

/// Best-effort atomic backfill of `bytes`/`nodes`/`sized_at` into `<entry>/collect.json` preserving existing fields.
fn backfill_manifest_size(entry: &Path, size: u64, nodes: u64, now_s: i64) {
    let path = entry.join("collect.json");
    let Ok((raw, _)) = fleetd_infra::fs::read_no_follow(&path, COLLECT_MANIFEST_MAX_BYTES, false) else { return };
    let Ok(Value::Object(mut doc)) = serde_json::from_slice::<Value>(&raw) else { return };
    doc.insert("bytes".into(), json!(size));
    doc.insert("nodes".into(), json!(nodes));
    if now_s > 0 {
        doc.insert("sized_at".into(), json!(now_s));
    }
    let tmp = entry.join(format!(".collect.json.tmp.{}", std::process::id()));
    if fs::write(&tmp, Value::Object(doc).to_string()).is_ok() && fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Advisory overflow above `work.gc_trash_keep`, now and after proposed arrivals. This is not
/// a deletion list: trash-reap still checks retention, custody and the reviewed manifest.
/// Each names the count, the bytes those entries hold and the oldest one's collection time, per trash and in total.
pub fn trash_bound(settings: &Settings, incoming: &[PathBuf]) -> Result<Value, String> {
    trash_bound_with(settings, incoming, &TrashBoundOpts::default())
}

/// Like [`trash_bound`], honoring O(change) manifest sizing vs a rare full-tree audit walk.
pub fn trash_bound_with(settings: &Settings, incoming: &[PathBuf], opts: &TrashBoundOpts) -> Result<Value, String> {
    let trash = trash_root(&settings.gc_trash_dir)?;
    let keep = settings.gc_trash_keep;
    if keep == 0 {
        return Ok(json!({"keep": 0, "off": true}));
    }
    Ok(bound_on_mounts(settings, incoming, &trash, &mounts().unwrap_or_default(), opts))
}

fn bound_on_mounts(settings: &Settings, incoming: &[PathBuf], trash: &Trash,
                   table: &[(String, String)], opts: &TrashBoundOpts) -> Value {
    let keep = settings.gc_trash_keep;
    let mut bases = trash_entries(&trash.dir);
    let registered = bases.len();
    let mut arriving = BTreeMap::<PathBuf, usize>::new();
    for room in incoming {
        let base = trash_base(room, &trash.dir, &settings.trash_mount_dir, &settings.trash_copy_out_fstypes, table);
        if !bases.iter().any(|(b, _)| *b == base) {
            // First registration on this pass does not imply an empty per-mount trash.
            bases.push((base.clone(), entries_at(&base)));
        }
        *arriving.entry(base).or_default() += 1;
    }
    let (mut manifest_sized, mut walked, mut audit_drift_bytes) = (0usize, 0usize, 0i64);
    let mut size_of = |p: &Path| -> u64 {
        let recorded = read_manifest_bytes(p);
        if !opts.audit {
            if let Some(b) = recorded {
                manifest_sized += 1;
                return b;
            }
        }
        let (bytes, nodes) = tree_stats(p);
        walked += 1;
        if opts.audit {
            if let Some(prev) = recorded {
                let diff = (bytes as i128 - prev as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
                audit_drift_bytes = audit_drift_bytes.saturating_add(diff);
            }
        }
        if opts.backfill {
            backfill_manifest_size(p, bytes, nodes, opts.now_s);
        }
        bytes
    };
    let (mut rows, mut now_total, mut after_total) = (Vec::new(), (0usize, 0u64, None::<i64>), (0usize, 0u64, None::<i64>));
    let fold = |t: &mut (usize, u64, Option<i64>), (n, b, o): (usize, u64, Option<i64>)| {
        t.0 += n;
        t.1 += b;
        t.2 = match (t.2, o) { (Some(a), Some(b)) => Some(a.min(b)), (a, b) => a.or(b) };
    };
    for (index, (base, entries)) in bases.iter().enumerate() {
        let incoming_n = arriving.get(base).copied().unwrap_or(0);
        let now_n = if index < registered { entries.len().saturating_sub(keep) } else { 0 };
        // Past the existing entries, the excess includes this pass's own collects: counted, their bytes unread.
        let after_n = (entries.len() + incoming_n).saturating_sub(keep);
        let span = now_n.max(after_n).min(entries.len());
        let sizes: Vec<u64> = entries[..span].iter().map(|(_, p)| size_of(p)).collect();
        let now_bytes: u64 = sizes.iter().take(now_n).copied().sum();
        let now_oldest = entries.iter().take(now_n).map(|(k, _)| *k).min();
        let after_bytes: u64 = sizes.iter().take(after_n).copied().sum();
        let after_oldest = entries.iter().take(after_n).map(|(k, _)| *k).min();
        let now_t = (now_n.min(entries.len()), now_bytes, now_oldest);
        let after_t = (after_n, after_bytes, after_oldest);
        rows.push(json!({"trash": base.display().to_string(), "entries": entries.len(), "incoming": incoming_n,
            "now": {"count": now_t.0, "bytes": now_t.1, "oldest": now_t.2.map(|s| crate::clock::iso(s as f64))},
            "after": {"count": after_t.0, "bytes": after_t.1, "oldest": after_t.2.map(|s| crate::clock::iso(s as f64))}}));
        fold(&mut now_total, now_t);
        fold(&mut after_total, after_t);
    }
    let words = |(n, b, o): (usize, u64, Option<i64>)| format!("{n} entr{} {:.2} GB{}", if n == 1 { "y" } else { "ies" }, b as f64 / 1e9,
        o.map(|s| format!(", oldest collected {}", crate::clock::iso(s as f64))).unwrap_or_default());
    let line = format!("fab work gc: work.gc_trash_keep ({keep}) excess (work-gc deletes nothing FOR GOOD; removal needs a reviewed trash-reap manifest): now {}; after this pass's {} collect(s) {}",
        words(now_total), incoming.len(), words(after_total));
    json!({"keep": keep, "advisory": true, "line": line, "trashes": rows,
        "manifest_sized": manifest_sized, "walked": walked, "audited": opts.audit, "audit_drift_bytes": audit_drift_bytes,
        "now": {"count": now_total.0, "bytes": now_total.1, "oldest": now_total.2.map(|s| crate::clock::iso(s as f64))},
        "after": {"count": after_total.0, "bytes": after_total.1, "oldest": after_total.2.map(|s| crate::clock::iso(s as f64))}})
}

fn unescape_mountinfo(field: &str) -> String {
    let (b, mut out, mut i) = (field.as_bytes(), Vec::new(), 0);
    while i < b.len() {
        if b[i] == b'\\' && i + 4 <= b.len() && b[i + 1..i + 4].iter().all(u8::is_ascii_digit) {
            out.push(u8::from_str_radix(&field[i + 1..i + 4], 8).unwrap_or(b'?'));
            i += 4;
        } else { out.push(b[i]); i += 1; }
    }
    String::from_utf8_lossy(&out).into_owned()
}

thread_local! {
    static GC_MOUNTINFO: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// Run `f` with this thread's `mounts()` routed to `path` (when `Some`), restoring the prior binding on return or panic.
pub(crate) fn with_mountinfo<T>(path: Option<&Path>, f: impl FnOnce() -> T) -> T {
    let Some(path) = path else { return f() };
    struct Restore(Option<PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            GC_MOUNTINFO.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let prev = GC_MOUNTINFO.with(|slot| slot.borrow_mut().replace(path.to_path_buf()));
    let _guard = Restore(prev);
    f()
}

/// `[(mount point, fstype)]` from thread-local override, `FLEET_GC_MOUNTINFO`, or `/proc/self/mountinfo`, or None when unreadable.
fn mounts() -> Option<Vec<(String, String)>> {
    let path = GC_MOUNTINFO
        .with(|slot| slot.borrow().clone())
        .or_else(|| std::env::var_os("FLEET_GC_MOUNTINFO").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/proc/self/mountinfo"));
    let text = fs::read_to_string(&path).ok()?;
    let out: Vec<(String, String)> = text.lines().filter_map(|line| {
        let parts: Vec<&str> = line.split(' ').collect();
        let sep = parts.iter().skip(5).position(|p| *p == "-").map(|i| i + 5)?;
        Some((unescape_mountinfo(parts.get(4)?), parts.get(sep + 1).copied().unwrap_or("").to_owned()))
    }).collect();
    (!out.is_empty()).then_some(out)
}

fn mount_of(path: &Path, table: &[(String, String)]) -> Option<(String, String)> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().into_owned();
    table.iter()
        .filter(|(pt, _)| real == *pt || real.starts_with(&format!("{}/", pt.trim_end_matches('/'))))
        .max_by_key(|(pt, _)| pt.len()).cloned()
}

fn access_wx(path: &Path) -> bool {
    fs::metadata(path).map(|m| {
        let (uid, mode) = (fleetd_infra::peer::effective_uid(), m.permissions().mode());
        if uid == 0 { true } else if m.uid() == uid { mode & 0o300 == 0o300 } else { mode & 0o003 == 0o003 }
    }).unwrap_or(false)
}

fn trash_base(victim: &Path, configured: &Path, mount_dir: &str, copy_out: &[String], table: &[(String, String)]) -> PathBuf {
    let name = mount_dir.trim();
    if name.is_empty() || name.contains('/') || name == "." || name == ".." || table.is_empty() { return configured.to_path_buf(); }
    let Some(holder) = mount_of(victim.parent().unwrap_or(victim), table) else { return configured.to_path_buf() };
    if copy_out.iter().any(|fs| fs == &holder.1) || mount_of(configured, table).is_some_and(|h| h.0 == holder.0) { return configured.to_path_buf(); }
    let candidate = Path::new(&holder.0).join(name);
    if table.iter().any(|(p, _)| Path::new(p) == candidate) { return configured.to_path_buf(); }
    match fs::symlink_metadata(&candidate) {
        Err(e) if e.kind() == io::ErrorKind::NotFound && access_wx(Path::new(&holder.0)) => candidate,
        Ok(md) if md.is_dir() && md.uid() == fleetd_infra::peer::effective_uid() && access_wx(&candidate) => candidate,
        _ => configured.to_path_buf(),
    }
}

fn register_mount_trash(configured: &Path, base: &Path) -> io::Result<()> {
    create_dir_0700(configured)?;
    let (reg, name) = (configured.join(MOUNT_REGISTRY), base.to_string_lossy().into_owned());
    let existing: BTreeSet<String> = match fleetd_infra::fs::read_no_follow(&reg, 1 << 20, false) {
        Ok((bytes, _)) => String::from_utf8_lossy(&bytes).lines().map(|l| l.trim().to_owned()).collect(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeSet::new(),
        Err(e) => return Err(e),
    };
    if existing.contains(&name) { return Ok(()); }
    let mut opts = OpenOptions::new();
    opts.append(true).create(true);
    let mut f = fleetd_infra::fs::open_no_follow(&reg, &mut opts, true)?;
    if !f.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "mount registry is not a regular file"));
    }
    writeln!(f, "{name}")
}

/// Counted git runner for one `work-gc` pass, passing `QUIET_GIT` flags so git never runs background maintenance or index preload threads.
struct GcGit<'a> {
    git: &'a Git,
    calls: Cell<u64>,
}

impl<'a> GcGit<'a> {
    fn new(git: &'a Git) -> Self {
        Self { git, calls: Cell::new(0) }
    }

    fn call(&self, cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Ran {
        const UNSET: &[&str] = &[
            "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_NAMESPACE", "GIT_CONFIG", "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS",
        ];
        self.calls.set(self.calls.get().saturating_add(1));
        let mut cmd = vec![
            "--no-replace-objects",
            "-c", "advice.graftFileDeprecated=false",
            "-c", "maintenance.auto=false",
            "-c", "gc.auto=0",
            "-c", "core.preloadIndex=false",
        ];
        cmd.extend_from_slice(args);
        self.git.call(cwd, &cmd, How {
            stdin, raw: true, read: true, unset: UNSET,
            env: &[("GIT_GRAFT_FILE", "/dev/null"), ("GIT_NO_LAZY_FETCH", "1")],
        })
    }
}

/// The trunk this repository judges laidness against, or None when it cannot be read.
fn trunk_of_fast(root: &Path, common: Option<&Path>, gc: &GcGit) -> Option<String> {
    if let Some(c) = common {
        if let Some(ans) = cache::trunk_of_no_spawn(root, c) {
            return ans;
        }
    }
    let ran = gc.call(root, &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"], None);
    if ran.ok() {
        let t = ran.out.trim();
        if !t.is_empty() {
            return Some(t.to_owned());
        }
    }
    for name in [
        "refs/remotes/origin/main",
        "refs/remotes/origin/master",
        "refs/heads/main",
        "refs/heads/master",
    ] {
        if gc.call(root, &["rev-parse", "--verify", "--quiet", name], None).ok() {
            return Some(name.to_owned());
        }
    }
    None
}

const CLOCKS: [&str; 5] = ["HEAD", "ORIG_HEAD", "FETCH_HEAD", "COMMIT_EDITMSG", "locked"];

fn common_dir_fast(root: &Path, gc: &GcGit) -> Option<PathBuf> {
    if let Some((_, common)) = fleetd_infra::revlist_cache::gitdirs_no_spawn(root) {
        return Some(common);
    }
    let ran = gc.call(root, &["rev-parse", "--path-format=absolute", "--git-common-dir"], None);
    let raw = ran.out.trim();
    (ran.ok() && ran.err.is_empty() && !raw.is_empty()).then(|| PathBuf::from(raw))
}

fn abandon_bound_s(s: &Settings) -> i64 {
    if s.reap_enabled == "off" {
        0
    } else {
        i64::try_from(s.reap_abandon_days)
            .unwrap_or(i64::MAX)
            .saturating_mul(86_400_i64)
    }
}

fn linked_admin(admin: &Path, common: Option<&Path>) -> Option<PathBuf> {
    let wt_dir = fs::canonicalize(common?.join("worktrees")).ok()?;
    let real = fs::canonicalize(admin).ok()?;
    (real.parent() == Some(wt_dir.as_path())).then_some(real)
}

fn lease_keep(room: &Path, root: &Path, grants: Option<&Grants>) -> Option<&'static str> {
    let lane = room.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let token = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match grants {
        None => Some("the lease book did not read, so whether a lease holds it is UNKNOWN"),
        Some(g) if g.live(&format!("worktree:{token}:{lane}")).is_some() => Some("under a live lease"),
        Some(_) => None,
    }
}

fn mtime_secs(p: &Path) -> Option<i64> {
    fs::metadata(p).and_then(|m| m.modified()).ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_secs() as i64)
}

fn read_lock(admin: &Path, settings: &Settings) -> Result<Option<String>, &'static str> {
    match crate::retire::read_small(&admin.join("locked"), settings.retire.output_bytes, true) {
        Ok(b) => Ok(Some(String::from_utf8_lossy(&b).trim().to_owned())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("its lock file did not read"),
    }
}

fn in_flight(admin: &Path) -> Option<&'static str> {
    const MARKERS: [&str; 7] = ["MERGE_HEAD", "REBASE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "BISECT_LOG", "rebase-merge", "rebase-apply"];
    MARKERS.into_iter().find(|m| fs::symlink_metadata(admin.join(m)).is_ok())
}

fn reason_of(why: &str) -> String {
    let has = |w: &str| why.contains(w);
    let word = if has("shared checkout") { "shared" }
        else if has("seat's home") { "seat-home" }
        else if why.starts_with("the lease book did not read") { "lease-unknown" }
        else if why.starts_with("a systemd user unit") { "systemd" }
        else if why == "under a live lease" { "leased" }
        else if has("locked (") { "locked" }
        else if has("outside the declared lane root") { "out-of-scope" }
        else if has("unlanded") { "unpushed" }
        else if has("in flight") { "in-flight" }
        else if has("status reads this pass") { "deferred" }
        else if has("moved ") && has(" ago, inside ") { "young" }
        else if has("occup") || has("running fleet") || why.starts_with("a pane is bound") || why.starts_with("pane binding UNKNOWN") { "in-use" }
        else if has("uncommitted") { "dirty" }
        else { "unreadable" };
    word.to_owned()
}

/// The plan's rooms, and which kind-admitted rooms this pass read with `git status` (the rotation's window).
struct Plan {
    rooms: Vec<Room>,
    judged: Vec<String>,
    max_deferred: Option<i64>,
    storage_checked: Option<Option<String>>,
}

struct Phase1Room {
    path: PathBuf,
    scope: Scope,
    admin_dir: PathBuf,
    room_common: PathBuf,
    own: Option<bool>,
    tip: String,
    roots: BTreeSet<String>,
    last_event: Option<i64>,
}

struct Phase1Gone {
    room_path: PathBuf,
    admin: PathBuf,
    tip: String,
    roots: BTreeSet<String>,
    idle: Option<i64>,
    stale: bool,
    lock: Option<String>,
}

struct StatusCandidate {
    path: PathBuf,
    scope: Scope,
    admin_dir: PathBuf,
    room_common: PathBuf,
    linked: Option<PathBuf>,
    last_event: Option<i64>,
    bound: i64,
    key: &'static str,
    abandoned_tip: Option<String>,
    verdict: Verdict,
    why: String,
}

fn resolve_room_gitdirs(room: &Path, gc: &GcGit) -> Option<(PathBuf, PathBuf, Option<bool>)> {
    if fs::symlink_metadata(room.join(".git")).is_err() {
        return None;
    }
    if let Some((gitdir, common)) = fleetd_infra::revlist_cache::gitdirs_no_spawn(room) {
        let own = fs::canonicalize(room).ok().map(|canon| gitdir.starts_with(&canon) || common.starts_with(&canon));
        return Some((gitdir, common, own));
    }
    let ran = gc.call(room, &["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"], None);
    if !ran.ok() || !ran.err.is_empty() {
        return None;
    }
    let mut lines = ran.out.lines();
    let (Some(gd), Some(cd), None) = (lines.next(), lines.next(), lines.next()) else {
        return None;
    };
    let (gd_p, cd_p) = (PathBuf::from(gd), PathBuf::from(cd));
    let own = fs::canonicalize(room).ok().and_then(|canon| {
        let g = fs::canonicalize(&gd_p).ok()?;
        let c = fs::canonicalize(&cd_p).ok()?;
        Some(g.starts_with(&canon) || c.starts_with(&canon))
    });
    Some((gd_p, cd_p, own))
}

fn resolve_head_oid(room: &Path, admin_dir: &Path, room_common: &Path, gc: &GcGit) -> Option<String> {
    match cache::resolve_head_no_spawn(room, admin_dir, room_common) {
        cache::HeadRead::Oid(oid) => Some(oid),
        cache::HeadRead::Unborn => None,
        cache::HeadRead::Fallback => {
            let head = gc.call(room, &["rev-parse", "--verify", "HEAD"], None);
            let tip = head.out.trim();
            (head.ok() && head.err.is_empty() && is_oid(tip) && !tip.bytes().all(|b| b == b'0')).then(|| tip.to_owned())
        }
    }
}

fn check_reflog_backend_cached(
    cwd: &Path,
    common: &Path,
    gc: &GcGit,
    memo: &mut HashMap<PathBuf, Result<(), &'static str>>,
) -> Result<(), &'static str> {
    if let Some(&res) = memo.get(common) {
        return res;
    }
    let res = match cache::config_fast_checks(common).0 {
        Some(true) => Ok(()),
        _ => check_reflog_backend(cwd, gc),
    };
    memo.insert(common.to_path_buf(), res);
    res
}

fn batch_is_commits(gc: &GcGit, root: &Path, oids: &BTreeSet<String>) -> Option<BTreeSet<String>> {
    if oids.is_empty() {
        return Some(BTreeSet::new());
    }
    let mut stdin = String::with_capacity(oids.len() * 41);
    for o in oids {
        stdin.push_str(o);
        stdin.push('\n');
    }
    let ran = gc.call(root, &["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(stdin.as_bytes()));
    if !ran.ok() || !ran.err.is_empty() {
        return None;
    }
    let mut valid = BTreeSet::new();
    for line in ran.out.lines() {
        if let Some((oid, kind)) = line.split_once(' ') {
            if kind == "commit" {
                valid.insert(oid.to_owned());
            }
        }
    }
    Some(valid)
}

fn batch_unreached(gc: &GcGit, root: &Path, oids: &BTreeSet<String>, exclude: &[&str]) -> Option<BTreeSet<String>> {
    if oids.is_empty() {
        return Some(BTreeSet::new());
    }
    let mut stdin = String::with_capacity(oids.len() * 41);
    for o in oids {
        stdin.push_str(o);
        stdin.push('\n');
    }
    let mut args = vec!["rev-list", "--stdin", "--not"];
    args.extend_from_slice(exclude);
    let ran = gc.call(root, &args, Some(stdin.as_bytes()));
    if !ran.ok() || !ran.err.is_empty() {
        return None;
    }
    let listed: BTreeSet<&str> = ran.out.split_whitespace().collect();
    Some(oids.iter().filter(|o| listed.contains(o.as_str())).cloned().collect())
}

#[allow(clippy::too_many_arguments)]
fn plan(
    state_root: &Path,
    root: &Path,
    settings: &Settings,
    gc: &GcGit,
    now_s: i64,
    trunk: Option<&str>,
    common: Option<&Path>,
    grants: Option<&Grants>,
    advance: bool,
) -> Result<Plan, String> {
    let lane = lane_root(root);
    let lane_opt = lane.as_ref().ok().map(PathBuf::as_path);
    let mut rooms = Vec::new();
    let keep = |path: PathBuf, why: String, scope: Scope| Room { path, verdict: Verdict::Keep, why, admin: None, scope };
    let mut to_judge: Vec<(PathBuf, Scope)> = Vec::new();

    match &lane {
        Ok(lane_dir) => match std::fs::read_dir(lane_dir) {
            Ok(entries) => for path in entries.flatten().map(|e| e.path()).filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())) {
                if let Some(why) = room_admin(&path).and_then(|a| admin_branch(&a, settings)).and_then(|b| seat_home(&b, settings)) {
                    rooms.push(keep(path, why, Scope::Lane));
                    continue;
                }
                to_judge.push((path, Scope::Lane));
            },
            Err(e) => rooms.push(keep(lane_dir.clone(), format!("the lane root did not read ({e}); every room kept"), Scope::Lane)),
        },
        Err(_) => rooms.push(keep(root.to_path_buf(), "the shared checkout".to_owned(), Scope::Lane)),
    }

    let worktree_admins: Vec<PathBuf> = common
        .and_then(|c| fs::read_dir(c.join("worktrees")).ok())
        .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())).collect())
        .unwrap_or_default();

    // Zero-worktree fast path: single-room repositories need no lifecycle scan, rotation, or git subprocesses.
    if to_judge.is_empty() && worktree_admins.is_empty() {
        return Ok(Plan { rooms, judged: Vec::new(), max_deferred: None, storage_checked: None });
    }

    let abandon_s = abandon_bound_s(settings);
    let record = landed_lanes(settings);
    let mut reflog_backend_memo: HashMap<PathBuf, Result<(), &'static str>> = HashMap::new();
    let repo_common_canon = common.map(|c| fs::canonicalize(c).unwrap_or_else(|_| c.to_path_buf()));
    let mut gone_candidates: Vec<Phase1Gone> = Vec::new();
    let mut kinds: Vec<CandidateRoom> = Vec::new();
    let owners = if worktree_admins.is_empty() {
        Vec::new()
    } else {
        crate::retire::lifecycles(root, state_root, &fleetd_infra::fabhome::process_env)
    };
    let keep_gone = |path: PathBuf, why: String, admin: PathBuf| Room {
        path,
        verdict: Verdict::Keep,
        why,
        admin: Some(admin),
        scope: Scope::Lane,
    };
    for admin in worktree_admins {
        let Ok(bytes) = crate::retire::read_small(&admin.join("gitdir"), settings.retire.output_bytes, true) else { continue };
        let raw = String::from_utf8_lossy(&bytes).trim().to_owned();
        if raw.is_empty() { continue; }
        let p = Path::new(&raw);
        let room_path = if p.file_name().is_some_and(|n| n == ".git") { p.parent().unwrap_or(p).to_path_buf() } else { p.to_path_buf() };
        match fs::symlink_metadata(&room_path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Some(why) = lease_keep(&room_path, root, grants) {
                    rooms.push(keep_gone(room_path, why.to_owned(), admin));
                    continue;
                }
                let lock = match read_lock(&admin, settings) {
                    Ok(l) => l.filter(|s| !s.starts_with("lease:")),
                    Err(why) => {
                        rooms.push(keep_gone(room_path, why.to_owned(), admin));
                        continue;
                    }
                };
                let in_lane = lane_opt.is_some_and(|lr| room_path.parent() == Some(lr));
                let idle = gone_record_idle_s(&admin, now_s, settings);
                let stale = abandon_s > 0 && idle.is_some_and(|secs| secs >= abandon_s);
                if let Some(reason) = lock.as_deref().filter(|_| !stale) {
                    rooms.push(keep_gone(room_path, format!("locked ({reason}), not by a lease"), admin));
                    continue;
                }
                if !in_lane && !stale {
                    rooms.push(keep_gone(room_path, "outside the declared lane root and work.reap.kinds".to_owned(), admin));
                    continue;
                }
                if in_flight(&admin).is_some() {
                    rooms.push(keep_gone(room_path, "its record has an operation in flight".to_owned(), admin));
                    continue;
                }
                let backend_res = match repo_common_canon.as_deref() {
                    Some(rc) => check_reflog_backend_cached(root, rc, gc, &mut reflog_backend_memo),
                    None => check_reflog_backend(root, gc),
                };
                if let Err(why) = backend_res {
                    rooms.push(keep_gone(room_path, why.to_owned(), admin));
                    continue;
                }
                let tip = match repo_common_canon.as_deref().map(|c| cache::resolve_head_no_spawn(&admin, &admin, c)) {
                    Some(cache::HeadRead::Oid(oid)) => oid,
                    Some(cache::HeadRead::Unborn) => {
                        rooms.push(keep_gone(room_path, "its record has no readable HEAD commit".to_owned(), admin));
                        continue;
                    }
                    _ => {
                        let head = gc.call(&admin, &["--git-dir=.", "rev-parse", "--verify", "HEAD"], None);
                        let t = head.out.trim();
                        if !head.ok() || !head.err.is_empty() || !is_oid(t) {
                            rooms.push(keep_gone(room_path, "its record has no readable HEAD commit".to_owned(), admin));
                            continue;
                        }
                        t.to_owned()
                    }
                };
                let (roots, _) = match read_head_reflog(&admin, Some(&tip), settings) {
                    Ok(log) => log,
                    Err(why) => {
                        rooms.push(keep_gone(room_path, why.to_owned(), admin));
                        continue;
                    }
                };
                if trunk.is_none() {
                    rooms.push(keep_gone(room_path, "the trunk is UNKNOWN for its record".to_owned(), admin));
                    continue;
                }
                gone_candidates.push(Phase1Gone { room_path, admin, tip, roots, idle, stale, lock });
            }
            Err(e) => rooms.push(keep(room_path, format!("its directory cannot be read ({e})"), Scope::Kind)),
            Ok(_) if lane_opt.is_some_and(|lr| room_path.parent() == Some(lr)) => {}
            Ok(md) => match kind_admits(&room_path, &admin, root, settings, &owners) {
                Err(why) => rooms.push(keep(room_path, why, Scope::Kind)),
                Ok(()) => kinds.push(CandidateRoom {
                    status_moved_ms: md.mtime() * 1000 + md.mtime_nsec() / 1_000_000,
                    path: room_path.to_string_lossy().into_owned(),
                }),
            },
        }
    }

    let (mut judged, mut max_deferred) = (Vec::new(), None);
    if !kinds.is_empty() {
        let common = common.ok_or("the git common directory did not read, so the status rotation cursor cannot be named")?;
        let budget = settings.reap_max_per_pass;
        let pass = run_rotation_pass(common, &kinds, budget, advance, |_| true)?;
        for room in pass.selected {
            let path = PathBuf::from(&room.path);
            to_judge.push((path, Scope::Kind));
            judged.push(room.path);
        }
        for (room, age) in pass.deferred {
            let why = format!("past {REAP_PER_PASS_KEY} ({budget}) status reads this pass; deferred for {age} pass(es)");
            rooms.push(keep(PathBuf::from(room.path), why, Scope::Kind));
        }
        max_deferred = pass.max_deferred_passes;
    }

    // Phase 1: cheap in-process gates (lease, lock, in-flight, HEAD, trunk, reflog) before any packfile or status work.
    let mut same_store: Vec<Phase1Room> = Vec::new();
    let mut foreign_store: Vec<Phase1Room> = Vec::new();

    for (path, scope) in to_judge {
        let Some((admin_dir, room_common, own)) = resolve_room_gitdirs(&path, gc) else {
            rooms.push(keep(path, "its status did not read, and an unread answer is not proof of safety".to_owned(), scope));
            continue;
        };
        if let Some(why) = lease_keep(&path, root, grants) {
            rooms.push(keep(path, why.to_owned(), scope));
            continue;
        }
        match read_lock(&admin_dir, settings) {
            Ok(Some(lock)) if !lock.starts_with("lease:") => {
                rooms.push(keep(path, format!("locked ({lock}), not by a lease"), scope));
                continue;
            }
            Ok(_) => {}
            Err(why) => {
                rooms.push(keep(path, why.to_owned(), scope));
                continue;
            }
        }
        if let Some(m) = in_flight(&admin_dir) {
            rooms.push(keep(path, format!("an operation in flight ({m})"), scope));
            continue;
        }
        let Some(tip) = resolve_head_oid(&path, &admin_dir, &room_common, gc) else {
            rooms.push(keep(path, "it has no readable HEAD commit".to_owned(), scope));
            continue;
        };
        if trunk.is_none() {
            rooms.push(keep(path, "the trunk is UNKNOWN, so whether its commits are held elsewhere cannot be answered".to_owned(), scope));
            continue;
        }
        if let Err(why) = check_reflog_backend_cached(&path, &room_common, gc, &mut reflog_backend_memo) {
            rooms.push(keep(path, format!("its last move could not be read: {why}"), scope));
            continue;
        }
        let (roots, last_event) = match read_head_reflog(&admin_dir, Some(&tip), settings) {
            Ok(log) => log,
            Err(why) => {
                rooms.push(keep(path, format!("its last move could not be read: {why}"), scope));
                continue;
            }
        };
        let r = Phase1Room { path, scope, admin_dir, room_common, own, tip, roots, last_event };
        if repo_common_canon.as_ref().is_some_and(|rc| *rc == r.room_common) {
            same_store.push(r);
        } else {
            foreign_store.push(r);
        }
    }

    let kept_bytes = settings.board.kept_bytes;
    let mut status_candidates: Vec<StatusCandidate> = Vec::new();
    let mut storage_checked: Option<Option<String>> = None;

    // Phase 2 + 3 for linked worktrees and gone records of `root`: batched + O(change)-cached reachability, then idle-age filter.
    if let (false, Some(trunk), Some(repo_common)) = (same_store.is_empty() && gone_candidates.is_empty(), trunk, repo_common_canon.as_deref()) {
        let trunk_oid = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, trunk).or_else(|| {
            let r = gc.call(root, &["rev-parse", "--verify", "--quiet", trunk], None);
            let s = r.out.trim();
            (r.ok() && r.err.is_empty() && is_oid(s)).then(|| s.to_owned())
        });
        let fp = cache::repo_fingerprint(repo_common, trunk, trunk_oid.as_deref(), settings.board.git_file_bytes);

        // 2a. Batched + cached `cat-file --batch-check` for all unique OIDs (live rooms + gone records).
        let mut all_oids: BTreeSet<String> = BTreeSet::new();
        for r in &same_store {
            for o in &r.roots {
                all_oids.insert(o.clone());
            }
        }
        for g in &gone_candidates {
            for o in &g.roots {
                all_oids.insert(o.clone());
            }
        }
        let mut commit_ok: HashMap<String, bool> = HashMap::with_capacity(all_oids.len());
        let mut need_cat: BTreeSet<String> = BTreeSet::new();
        for o in &all_oids {
            if cache::cached_is_commit(repo_common, fp.objects_fp, o, kept_bytes) {
                commit_ok.insert(o.clone(), true);
            } else {
                need_cat.insert(o.clone());
            }
        }
        if !need_cat.is_empty() {
            if let Some(valid) = batch_is_commits(gc, root, &need_cat) {
                let mut newly_valid = Vec::new();
                for o in &need_cat {
                    let is_c = valid.contains(o);
                    commit_ok.insert(o.clone(), is_c);
                    if is_c {
                        newly_valid.push(o.clone());
                    }
                }
                cache::record_is_commits(repo_common, fp.objects_fp, &newly_valid, kept_bytes);
            }
        }

        let mut valid_rooms: Vec<Phase1Room> = Vec::with_capacity(same_store.len());
        for r in same_store {
            if r.roots.iter().all(|o| commit_ok.get(o).copied() == Some(true)) {
                valid_rooms.push(r);
            } else {
                rooms.push(keep(r.path, "reachability UNKNOWN: HEAD or a HEAD reflog object is unreadable or not a commit".to_owned(), r.scope));
            }
        }
        let mut valid_gone: Vec<Phase1Gone> = Vec::with_capacity(gone_candidates.len());
        for g in gone_candidates {
            if g.roots.iter().all(|o| commit_ok.get(o).copied() == Some(true)) {
                valid_gone.push(g);
            } else {
                rooms.push(keep_gone(g.room_path, "reachability UNKNOWN: HEAD or a HEAD reflog object is unreadable or not a commit".to_owned(), g.admin));
            }
        }

        // 2b. Batched + cached reachability against `{trunk} U --remotes`.
        let mut rem_held: HashMap<String, bool> = HashMap::new();
        let mut need_rem: BTreeSet<String> = BTreeSet::new();
        for r in &valid_rooms {
            for o in &r.roots {
                if rem_held.contains_key(o) || need_rem.contains(o) {
                    continue;
                }
                if trunk_oid.as_deref() == Some(o.as_str()) {
                    rem_held.insert(o.clone(), true);
                } else if let Some(b) = cache::cached_remotes_held(repo_common, fp.remotes_fp, o, kept_bytes) {
                    rem_held.insert(o.clone(), b);
                } else {
                    need_rem.insert(o.clone());
                }
            }
        }
        let mut rem_unknown = false;
        if !need_rem.is_empty() {
            match batch_unreached(gc, root, &need_rem, &[trunk, "--remotes"]) {
                Some(unreached) => {
                    let mut newly = Vec::with_capacity(need_rem.len());
                    for o in need_rem {
                        let h = !unreached.contains(&o);
                        rem_held.insert(o.clone(), h);
                        newly.push((o, h));
                    }
                    cache::record_remotes_held(repo_common, fp.remotes_fp, &newly, kept_bytes);
                }
                None => rem_unknown = true,
            }
        }

        // 2c. Batched + cached `--branches` reachability for unpushed abandoned-eligible rooms AND gone records.
        let mut br_held: HashMap<String, bool> = HashMap::new();
        let mut br_unknown = false;
        let need_br_rooms = !rem_unknown
            && abandon_s > 0
            && valid_rooms
                .iter()
                .any(|r| r.own == Some(false) && r.roots.iter().any(|o| rem_held.get(o).copied() == Some(false)));
        let need_br_gone = valid_gone.iter().any(|g| {
            g.roots.iter().any(|o| {
                trunk_oid.as_deref() != Some(o.as_str())
                    && rem_held.get(o).copied() != Some(true)
                    && cache::cached_remotes_held(repo_common, fp.remotes_fp, o, kept_bytes) != Some(true)
            })
        });
        if need_br_rooms || need_br_gone {
            let br_fp = fp.remotes_fp.and_then(|rfp| cache::branches_fingerprint(repo_common, rfp));
            let mut need_br: BTreeSet<String> = BTreeSet::new();
            if need_br_rooms {
                for r in &valid_rooms {
                    if r.own != Some(false) || !r.roots.iter().any(|o| rem_held.get(o).copied() == Some(false)) {
                        continue;
                    }
                    for o in &r.roots {
                        if rem_held.get(o).copied() == Some(true) || br_held.contains_key(o) || need_br.contains(o) {
                            continue;
                        }
                        if let Some(b) = cache::cached_branches_held(repo_common, br_fp, o, kept_bytes) {
                            br_held.insert(o.clone(), b);
                        } else {
                            need_br.insert(o.clone());
                        }
                    }
                }
            }
            for g in &valid_gone {
                for o in &g.roots {
                    if trunk_oid.as_deref() == Some(o.as_str())
                        || rem_held.get(o).copied() == Some(true)
                        || cache::cached_remotes_held(repo_common, fp.remotes_fp, o, kept_bytes) == Some(true)
                        || br_held.contains_key(o)
                        || need_br.contains(o)
                    {
                        continue;
                    }
                    if let Some(b) = cache::cached_branches_held(repo_common, br_fp, o, kept_bytes) {
                        br_held.insert(o.clone(), b);
                    } else {
                        need_br.insert(o.clone());
                    }
                }
            }
            if !need_br.is_empty() {
                match batch_unreached(gc, root, &need_br, &[trunk, "--remotes", "--branches"]) {
                    Some(unreached) => {
                        let mut newly = Vec::with_capacity(need_br.len());
                        for o in need_br {
                            let h = !unreached.contains(&o);
                            br_held.insert(o.clone(), h);
                            newly.push((o, h));
                        }
                        cache::record_branches_held(repo_common, br_fp, &newly, kept_bytes);
                    }
                    None => br_unknown = true,
                }
            }
        }

        // Evaluate batched gone records; only run `diff-index --cached` when all roots are provably held.
        for g in valid_gone {
            let all_held = g.roots.iter().all(|o| {
                trunk_oid.as_deref() == Some(o.as_str())
                    || rem_held.get(o).copied() == Some(true)
                    || cache::cached_remotes_held(repo_common, fp.remotes_fp, o, kept_bytes) == Some(true)
                    || (!br_unknown && br_held.get(o).copied() == Some(true))
            });
            if !all_held {
                rooms.push(keep_gone(
                    g.room_path,
                    "its record has unlanded HEAD or reflog history not proved held by a surviving ref".to_owned(),
                    g.admin,
                ));
                continue;
            }
            if let Some(problem) = storage_checked.get_or_insert_with(|| storage_problem(root, common, gc)).as_deref() {
                rooms.push(keep_gone(
                    g.room_path,
                    format!("{problem}, so its refs are no proof a commit's payload is held"),
                    g.admin,
                ));
                continue;
            }
            let (verdict, why) = finalize_held_gone_record(
                &g.room_path,
                &g.admin,
                &g.tip,
                g.idle,
                g.stale,
                g.lock.as_deref(),
                settings,
                gc,
            );
            rooms.push(Room { path: g.room_path, verdict, why, admin: Some(g.admin), scope: Scope::Lane });
        }

        // 2d. Batched + cached `on_trunk` ONLY for non-unpushed `Scope::Lane` `lane/*` rooms.
        let mut trunk_held: HashMap<String, bool> = HashMap::new();
        let mut trunk_unknown = false;
        if !rem_unknown {
            let mut need_trunk: BTreeSet<String> = BTreeSet::new();
            for r in &valid_rooms {
                if r.own != Some(false) || rem_held.get(&r.tip).copied() != Some(true) {
                    continue;
                }
                if r.scope != Scope::Lane && r.roots.iter().all(|o| rem_held.get(o).copied() == Some(true)) {
                    continue;
                }
                if !admin_branch(&r.admin_dir, settings).is_some_and(|b| b.starts_with("lane/")) {
                    continue;
                }
                if trunk_held.contains_key(&r.tip) || need_trunk.contains(&r.tip) {
                    continue;
                }
                if let Some(ref toid) = trunk_oid {
                    if let Some(b) = cache::cached_on_trunk(repo_common, toid, &r.tip, kept_bytes) {
                        trunk_held.insert(r.tip.clone(), b);
                        continue;
                    }
                }
                need_trunk.insert(r.tip.clone());
            }
            if !need_trunk.is_empty() {
                match batch_unreached(gc, root, &need_trunk, &[trunk]) {
                    Some(unreached) => {
                        let mut newly = Vec::with_capacity(need_trunk.len());
                        for o in need_trunk {
                            let h = !unreached.contains(&o);
                            trunk_held.insert(o.clone(), h);
                            newly.push((o, h));
                        }
                        if let Some(ref toid) = trunk_oid {
                            cache::record_on_trunk(repo_common, toid, &newly, kept_bytes);
                        }
                    }
                    None => trunk_unknown = true,
                }
            }
        }

        // Phase 3: evaluate reachability + own-repo + idle-age for each `same_store` room.
        for r in valid_rooms {
            if rem_unknown {
                rooms.push(keep(r.path, "HEAD reachability from the trunk or remote-tracking refs is UNKNOWN".to_owned(), r.scope));
                continue;
            }
            let head_held = rem_held.get(&r.tip).copied().unwrap_or(false);
            let reflog_held = r.roots.iter().all(|o| rem_held.get(o).copied().unwrap_or(false));
            let pinned = landed_with_private_reflog(head_held, reflog_held, r.own, admin_branch(&r.admin_dir, settings).as_deref(),
                &r.tip, &r.roots, if trunk_unknown { None } else { trunk_held.get(&r.tip).copied() }, &record);
            let mut abandoned = false;
            let mut private = false;
            if (!head_held || !reflog_held) && !pinned {
                if abandon_s > 0 && r.own == Some(false) {
                    if br_unknown {
                        rooms.push(keep(r.path, "reachability from the local branches is UNKNOWN".to_owned(), r.scope));
                        continue;
                    }
                    // A commit no branch holds no longer keeps the room for good: past the window it is pinned at removal.
                    abandoned = true;
                    private = !r.roots.iter().all(|o| {
                        rem_held.get(o).copied() == Some(true) || br_held.get(o).copied() == Some(true)
                    });
                }
                if !abandoned {
                    let why = if !head_held {
                        format!("unlanded, unpushed commits (HEAD {} is not on {trunk} or a remote-tracking ref)", &r.tip[..12])
                    } else {
                        "unlanded, unpushed commits (its HEAD reflog names a commit not held by the trunk or a remote-tracking ref)".to_owned()
                    };
                    rooms.push(keep(r.path, why, r.scope));
                    continue;
                }
            }
            if r.own != Some(false) {
                let why = if r.own.is_some() {
                    "it is its own repository: its branches, stash and their reflogs would move with it, and only its HEAD reflog was read"
                } else {
                    "whether its refs stay behind when it moves is UNKNOWN"
                };
                rooms.push(keep(r.path, why.to_owned(), r.scope));
                continue;
            }
            let linked = linked_admin(&r.admin_dir, common);
            if abandoned {
                match admin_idle_seconds(&r.admin_dir, now_s, r.last_event) {
                    None => rooms.push(keep(r.path, "its last move could not be read".to_owned(), r.scope)),
                    Some(secs) if secs < abandon_s => rooms.push(keep(
                        r.path,
                        abandoned_keep(private, &r.tip, secs, "work.reap.abandon_days", abandon_s),
                        r.scope,
                    )),
                    Some(secs) => {
                        let (verdict, why) = if settings.reap_enabled != "on" {
                            (Verdict::Report, abandoned_why(private, secs, true))
                        } else {
                            (Verdict::Collect, abandoned_why(private, secs, false))
                        };
                        status_candidates.push(StatusCandidate {
                            path: r.path,
                            scope: r.scope,
                            admin_dir: r.admin_dir,
                            room_common: r.room_common,
                            linked,
                            last_event: r.last_event,
                            bound: abandon_s,
                            key: "work.reap.abandon_days",
                            abandoned_tip: Some(r.tip),
                            verdict,
                            why,
                        });
                    }
                }
                continue;
            }
            let (bound, key) = match r.scope {
                Scope::Lane => {
                    let is_lane = admin_branch(&r.admin_dir, settings).map(|b| b.starts_with("lane/"));
                    match is_lane {
                        None => {
                            rooms.push(keep(r.path, "whether its HEAD is on the trunk is UNKNOWN".to_owned(), r.scope));
                            continue;
                        }
                        Some(false) => (settings.gc_idle_s, "work.gc_idle_s"),
                        Some(true) => {
                            if trunk_unknown {
                                rooms.push(keep(r.path, "whether its HEAD is on the trunk is UNKNOWN".to_owned(), r.scope));
                                continue;
                            }
                            match trunk_held.get(&r.tip).copied() {
                                Some(true) => (settings.gc_landed_idle_s, "work.gc_landed_idle_s"),
                                Some(false) => (settings.gc_idle_s, "work.gc_idle_s"),
                                None => {
                                    rooms.push(keep(r.path, "whether its HEAD is on the trunk is UNKNOWN".to_owned(), r.scope));
                                    continue;
                                }
                            }
                        }
                    }
                }
                Scope::Kind => (i64::try_from(settings.reap_min_idle_h).unwrap_or(i64::MAX).saturating_mul(3_600), "work.reap.min_idle_h"),
            };
            match admin_idle_seconds(&r.admin_dir, now_s, r.last_event) {
                None => rooms.push(keep(r.path, "its last move could not be read".to_owned(), r.scope)),
                Some(secs) if secs < bound => rooms.push(keep(r.path, format!("moved {secs}s ago, inside {key} ({bound}s)"), r.scope)),
                Some(_) => {
                    let (verdict, why) = if r.scope == Scope::Kind && settings.reap_enabled != "on" {
                        (Verdict::Report, format!("{}, and idle past {bound}s (work.reap.enabled=report: named, not moved)", held_words(pinned, trunk)))
                    } else {
                        (Verdict::Collect, format!("{}, and idle past {bound}s", held_words(pinned, trunk)))
                    };
                    status_candidates.push(StatusCandidate {
                        path: r.path,
                        scope: r.scope,
                        admin_dir: r.admin_dir,
                        room_common: r.room_common,
                        linked,
                        last_event: r.last_event,
                        bound,
                        key,
                        abandoned_tip: None,
                        verdict,
                        why,
                    });
                }
            }
        }
    }

    // Foreign-store rooms (e.g. a clone or worktree of another repository sitting under `<repo>-wt`):
    // check reachability against both `room` and `root` verbatim so foreign clones never widen eligibility.
    if let Some(trunk) = trunk {
        for r in foreign_store {
            let stdin = match checked_commits(gc, root, &r.roots) {
                Ok(s) => s,
                Err(why) => {
                    rooms.push(keep(r.path, why.to_owned(), r.scope));
                    continue;
                }
            };
            let Some(head_held) = held(gc, &r.path, trunk, &format!("{}\n", r.tip), false) else {
                rooms.push(keep(r.path, "HEAD reachability from the trunk or remote-tracking refs is UNKNOWN".to_owned(), r.scope));
                continue;
            };
            let Some(reflog_held) = held(gc, root, trunk, &stdin, false) else {
                rooms.push(keep(r.path, "reachability from the trunk or remote-tracking refs is UNKNOWN".to_owned(), r.scope));
                continue;
            };
            let mut abandoned = false;
            // A foreign store's room is no linked worktree of this repository, so retire cannot pin for it: only a room
            // whose every commit a branch holds is abandoned here.
            let private = false;
            if !head_held || !reflog_held {
                if abandon_s > 0 && r.own == Some(false) {
                    match held(gc, root, trunk, &stdin, true) {
                        Some(true) => abandoned = true,
                        Some(false) => {}
                        None => {
                            rooms.push(keep(r.path, "reachability from the local branches is UNKNOWN".to_owned(), r.scope));
                            continue;
                        }
                    }
                }
                if !abandoned {
                    let why = if !head_held {
                        format!("unlanded, unpushed commits (HEAD {} is not on {trunk} or a remote-tracking ref)", &r.tip[..12])
                    } else {
                        "unlanded, unpushed commits (its HEAD reflog names a commit not held by the trunk or a remote-tracking ref)".to_owned()
                    };
                    rooms.push(keep(r.path, why, r.scope));
                    continue;
                }
            }
            if r.own != Some(false) {
                let why = if r.own.is_some() {
                    "it is its own repository: its branches, stash and their reflogs would move with it, and only its HEAD reflog was read"
                } else {
                    "whether its refs stay behind when it moves is UNKNOWN"
                };
                rooms.push(keep(r.path, why.to_owned(), r.scope));
                continue;
            }
            let linked = linked_admin(&r.admin_dir, common);
            if abandoned {
                match admin_idle_seconds(&r.admin_dir, now_s, r.last_event) {
                    None => rooms.push(keep(r.path, "its last move could not be read".to_owned(), r.scope)),
                    Some(secs) if secs < abandon_s => rooms.push(keep(
                        r.path,
                        abandoned_keep(private, &r.tip, secs, "work.reap.abandon_days", abandon_s),
                        r.scope,
                    )),
                    Some(secs) => {
                        let (verdict, why) = if settings.reap_enabled != "on" {
                            (Verdict::Report, abandoned_why(private, secs, true))
                        } else {
                            (Verdict::Collect, abandoned_why(private, secs, false))
                        };
                        status_candidates.push(StatusCandidate {
                            path: r.path,
                            scope: r.scope,
                            admin_dir: r.admin_dir,
                            room_common: r.room_common,
                            linked,
                            last_event: r.last_event,
                            bound: abandon_s,
                            key: "work.reap.abandon_days",
                            abandoned_tip: Some(r.tip),
                            verdict,
                            why,
                        });
                    }
                }
                continue;
            }
            let pinned = false;
            let landed_lane = || -> Option<bool> {
                if !admin_branch(&r.admin_dir, settings)?.starts_with("lane/") { return Some(false); }
                on_trunk(gc, root, trunk, &r.tip)
            };
            let (bound, key) = match r.scope {
                Scope::Lane => match landed_lane() {
                    Some(true) => (settings.gc_landed_idle_s, "work.gc_landed_idle_s"),
                    Some(false) => (settings.gc_idle_s, "work.gc_idle_s"),
                    None => {
                        rooms.push(keep(r.path, "whether its HEAD is on the trunk is UNKNOWN".to_owned(), r.scope));
                        continue;
                    }
                },
                Scope::Kind => (i64::try_from(settings.reap_min_idle_h).unwrap_or(i64::MAX).saturating_mul(3_600), "work.reap.min_idle_h"),
            };
            match admin_idle_seconds(&r.admin_dir, now_s, r.last_event) {
                None => rooms.push(keep(r.path, "its last move could not be read".to_owned(), r.scope)),
                Some(secs) if secs < bound => rooms.push(keep(r.path, format!("moved {secs}s ago, inside {key} ({bound}s)"), r.scope)),
                Some(_) => {
                    let (verdict, why) = if r.scope == Scope::Kind && settings.reap_enabled != "on" {
                        (Verdict::Report, format!("{}, and idle past {bound}s (work.reap.enabled=report: named, not moved)", held_words(pinned, trunk)))
                    } else {
                        (Verdict::Collect, format!("{}, and idle past {bound}s", held_words(pinned, trunk)))
                    };
                    status_candidates.push(StatusCandidate {
                        path: r.path,
                        scope: r.scope,
                        admin_dir: r.admin_dir,
                        room_common: r.room_common,
                        linked,
                        last_event: r.last_event,
                        bound,
                        key,
                        abandoned_tip: None,
                        verdict,
                        why,
                    });
                }
            }
        }
    }

    // Phase 4: ONLY rooms that cleared lease, lock, in-flight, reachability, own-repo, and idle-age
    // run occupancy + dirty/clean scan cache / live `git status --porcelain`.
    // Destructive collection (`verdict_for_live`) never trusts the clean cache and always re-checks live.
    if !status_candidates.is_empty() {
        let mut live_check: Vec<StatusCandidate> = Vec::new();
        for c in status_candidates {
            if cache::is_dirty_cached(&c.path, &c.admin_dir, &c.room_common, kept_bytes) {
                rooms.push(keep(c.path, "it holds uncommitted work".to_owned(), c.scope));
            } else {
                live_check.push(c);
            }
        }
        if !live_check.is_empty() {
            // Check shallow/promisor storage BEFORE spawning live `git status` across every clean
            // candidate: a shallow/partial repository keeps every room regardless of status, so
            // skipping per-worktree status avoids wasting tens of seconds on repos like shallow clones.
            if let Some(problem) = storage_checked.get_or_insert_with(|| storage_problem(root, common, gc)).as_deref() {
                let why = format!("{problem}, so its refs are no proof a commit's payload is held");
                for c in live_check {
                    rooms.push(keep(c.path, why.clone(), c.scope));
                }
            } else {
                let paths: Vec<String> = live_check.iter().map(|c| c.path.to_string_lossy().into_owned()).collect();
                let keys: Vec<&str> = paths.iter().map(String::as_str).collect();
                let (found, complete) = crate::board::occupants(&keys);
                for c in live_check {
                    let pids = found.get(c.path.to_string_lossy().as_ref()).filter(|p| !p.is_empty());
                    if !complete {
                        rooms.push(keep(c.path, "occupancy UNKNOWN (the process census is incomplete)".to_owned(), c.scope));
                        continue;
                    }
                    if let Some(pids) = pids {
                        rooms.push(keep(c.path, format!("occupied: cwd of pid {}", pids.join(",")), c.scope));
                        continue;
                    }
                    if crate::retire::runs_from(&c.path) {
                        rooms.push(keep(c.path, "this running fleet is loaded from it".to_owned(), c.scope));
                        continue;
                    }
                    if !cache::is_clean_cached(&c.path, &c.admin_dir, &c.room_common, now_s, kept_bytes) {
                        let status = gc.call(&c.path, &["status", "--porcelain"], None);
                        if !status.ok() || !status.err.is_empty() {
                            cache::evict_clean(&c.path);
                            rooms.push(keep(c.path, "its status did not read, and an unread answer is not proof of safety".to_owned(), c.scope));
                            continue;
                        }
                        if !status.out.trim().is_empty() {
                            cache::record_dirty(&c.path, &c.admin_dir, &c.room_common, &status.out, now_s, kept_bytes);
                            rooms.push(keep(c.path, "it holds uncommitted work".to_owned(), c.scope));
                            continue;
                        }
                        cache::evict_dirty(&c.path);
                        cache::record_clean(&c.path, &c.admin_dir, &c.room_common, now_s, kept_bytes);
                    }
                    match idle_seconds_fast(&c.path, &c.admin_dir, now_s, c.last_event) {
                        None => rooms.push(keep(c.path, "its last move could not be read".to_owned(), c.scope)),
                        Some(secs) if secs < c.bound => {
                            let why = match c.abandoned_tip.as_deref() {
                                Some(tip) => abandoned_keep(pin_word(&c.why) == 2, tip, secs, c.key, c.bound),
                                None => format!("moved {secs}s ago, inside {} ({}s)", c.key, c.bound),
                            };
                            rooms.push(keep(c.path, why, c.scope));
                        }
                        Some(_) => rooms.push(Room { path: c.path, verdict: c.verdict, why: c.why, admin: c.linked, scope: c.scope }),
                    }
                }
            }
        }
    }

    rooms.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Plan { rooms, judged, max_deferred, storage_checked })
}

fn kind_admits(room: &Path, admin: &Path, root: &Path, settings: &Settings, owners: &[crate::retire::Lifecycle]) -> Result<(), String> {
    const OUT: &str = "outside the declared lane root and work.reap.kinds (or owned by another room lifecycle)";
    if settings.reap_enabled == "off" || settings.reap_kinds.is_empty() {
        return Err(OUT.to_owned());
    }
    if fs::canonicalize(room).ok().as_deref() != Some(room) {
        return Err(OUT.to_owned());
    }
    if let Some(name) = crate::retire::owner(root, room, owners) {
        return Err(format!("owned by the {name} room lifecycle, which removes its own rooms ({OUT})"));
    }
    let Some(branch) = admin_branch(admin, settings) else {
        return Err("its HEAD did not read, so its branch kind is UNKNOWN".to_owned());
    };
    if let Some(why) = seat_home(&branch, settings) {
        return Err(why);
    }
    if settings.reap_kinds.iter().any(|k| !k.trim().is_empty() && fleetd_bones::lane_passes::fnmatch_case(k, &branch)) {
        Ok(())
    } else {
        Err(OUT.to_owned())
    }
}

/// The registry record a live room's `.git` file names, or None.
fn room_admin(room: &Path) -> Option<PathBuf> {
    let text = String::from_utf8(crate::retire::read_small(&room.join(".git"), 4096, true).ok()?).ok()?;
    let rel = text.trim().strip_prefix("gitdir: ")?;
    Some(room.join(rel))
}

fn admin_branch(admin: &Path, settings: &Settings) -> Option<String> {
    let bytes = crate::retire::read_small(&admin.join("HEAD"), settings.retire.output_bytes, true).ok()?;
    let head = String::from_utf8(bytes).ok()?;
    let head = head.trim();
    if let Some(r) = head.strip_prefix("ref: ") {
        return Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_owned());
    }
    is_oid(head).then(|| "detached".to_owned())
}

fn seat_home(branch: &str, settings: &Settings) -> Option<String> {
    let head = settings.board.home_branch_template.split('{').next().unwrap_or("");
    let prefix = if head.is_empty() { "seat/" } else { head };
    branch.starts_with(prefix).then(|| format!("a seat's home ({branch})"))
}

fn hold_occupied(rooms: &mut [Room], panes: crate::retire::Panes) {
    let moving = |r: &Room| matches!(r.verdict, Verdict::Collect | Verdict::Report);
    let paths: Vec<String> = rooms.iter().filter(|r| moving(r)).map(|r| r.path.to_string_lossy().into_owned()).collect();
    if paths.is_empty() {
        return;
    }
    let keys: Vec<&str> = paths.iter().map(String::as_str).collect();
    let (found, complete) = crate::board::occupants(&keys);
    for r in rooms.iter_mut().filter(|r| moving(r)) {
        let pids = found.get(r.path.to_string_lossy().as_ref()).filter(|p| !p.is_empty());
        let why = if !complete {
            Some("occupancy UNKNOWN (the process census is incomplete)".to_owned())
        } else if let Some(pids) = pids {
            Some(format!("occupied: cwd of pid {}", pids.join(",")))
        } else if crate::retire::runs_from(&r.path) {
            Some("this running fleet is loaded from it".to_owned())
        } else {
            None
        };
        if let Some(why) = why {
            r.verdict = Verdict::Keep;
            r.why = why;
        }
    }
    if !rooms.iter().any(moving) {
        return;
    }
    let census = panes();
    for r in rooms.iter_mut().filter(|r| moving(r)) {
        let why = match &census {
            Err(why) => format!("pane binding UNKNOWN ({why})"),
            Ok(census) => match census.at(&r.path) {
                bound if bound.is_empty() => continue,
                bound => format!("a pane is bound to it ({})", bound.join(",")),
            },
        };
        r.verdict = Verdict::Keep;
        r.why = why;
    }
}

fn storage_problem(repo: &Path, common: Option<&Path>, gc: &GcGit) -> Option<String> {
    let Some(common) = common else { return Some("its git directory did not read".to_owned()) };
    if cache::config_fast_checks(common).1 != Some(true) {
        let pattern = r"^(extensions\.partialclone|remote\..*\.promisor|remote\..*\.partialclonefilter)$";
        let cfg = gc.call(repo, &["config", "--local", "--name-only", "--get-regexp", pattern], None);
        match (cfg.code, cfg.out.trim().is_empty(), cfg.err.trim().is_empty()) {
            (1, true, true) => {}
            (0, false, _) => return Some("its repository is a partial clone (promisor configuration)".to_owned()),
            _ => return Some("its repository configuration did not read".to_owned()),
        }
    }
    match fs::read_dir(common.join("objects").join("pack")) {
        Ok(rd) => {
            if rd.flatten().any(|e| e.file_name().to_string_lossy().ends_with(".promisor")) {
                return Some("its repository is a partial clone (promisor packs)".to_owned());
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Some("its repository pack metadata did not read".to_owned()),
    }
    match fs::symlink_metadata(common.join("shallow")) {
        Ok(_) => Some("its repository is shallow".to_owned()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some("its repository shallow metadata did not read".to_owned()),
    }
}

#[allow(clippy::too_many_arguments)]
fn finalize_held_gone_record(
    room: &Path,
    admin: &Path,
    tip: &str,
    idle: Option<i64>,
    stale: bool,
    lock: Option<&str>,
    settings: &Settings,
    gc: &GcGit,
) -> (Verdict, String) {
    if !fs::symlink_metadata(admin.join("index")).is_ok_and(|m| m.is_file()) {
        return (Verdict::Keep, "its record has no readable regular index".to_owned());
    }
    let diff = gc.call(admin, &["--git-dir=.", "diff-index", "--cached", "--quiet", "--ignore-submodules=none", tip, "--"], None);
    if !diff.ok() || !diff.err.is_empty() {
        return (Verdict::Keep, "its record has uncommitted staged work or an unreadable index".to_owned());
    }
    // Also checked at the move: the directory could have returned since the registry walk.
    if !matches!(fs::symlink_metadata(room), Err(e) if e.kind() == io::ErrorKind::NotFound) {
        return (Verdict::Keep, "its directory is no longer provably gone".to_owned());
    }
    let mut why = if stale {
        format!("its directory is gone and its record has not moved for {}s (abandoned{})", idle.unwrap_or(0), lock.map(|l| format!("; lock: {l}")).unwrap_or_default())
    } else { "its directory is gone".to_owned() };
    if stale && settings.reap_enabled != "on" {
        why.push_str(" (work.reap.enabled=report: named, not moved)");
        (Verdict::Report, why)
    } else { (Verdict::Record, why) }
}

#[allow(clippy::too_many_arguments)]
fn verdict_for_gone_record(
    room: &Path,
    admin: &Path,
    root: &Path,
    lane_root: Option<&Path>,
    now_s: i64,
    trunk: Option<&str>,
    common: Option<&Path>,
    settings: &Settings,
    grants: Option<&Grants>,
    gc: &GcGit,
    use_cache: bool,
) -> (Verdict, String) {
    if let Some(why) = lease_keep(room, root, grants) { return (Verdict::Keep, why.to_owned()); }
    let lock = match read_lock(admin, settings) {
        Ok(l) => l.filter(|s| !s.starts_with("lease:")),
        Err(why) => return (Verdict::Keep, why.to_owned()),
    };
    let in_lane = lane_root.is_some_and(|lr| room.parent() == Some(lr));
    let abandon_s = abandon_bound_s(settings);
    let idle = gone_record_idle_s(admin, now_s, settings);
    let stale = abandon_s > 0 && idle.is_some_and(|secs| secs >= abandon_s);
    if let Some(reason) = lock.as_deref().filter(|_| !stale) {
        return (Verdict::Keep, format!("locked ({reason}), not by a lease"));
    }
    if !in_lane && !stale { return (Verdict::Keep, "outside the declared lane root and work.reap.kinds".to_owned()); }
    let tip = match record_custody(root, admin, trunk, common, settings, gc, use_cache) {
        Ok(tip) => tip,
        Err(why) => return (Verdict::Keep, why.to_owned()),
    };
    finalize_held_gone_record(room, admin, &tip, idle, stale, lock.as_deref(), settings, gc)
}

/// Moving an admin record out of Git's registry removes its index, detached HEAD and private
/// reflog from Git's reachability roots. A trash copy of their object IDs is not a copy of the objects.
fn record_custody(
    root: &Path,
    admin: &Path,
    trunk: Option<&str>,
    common: Option<&Path>,
    settings: &Settings,
    gc: &GcGit,
    use_cache: bool,
) -> Result<String, &'static str> {
    if in_flight(admin).is_some() { return Err("its record has an operation in flight"); }
    let refstorage_fast = common.and_then(|c| cache::config_fast_checks(c).0);
    if refstorage_fast != Some(true) {
        check_reflog_backend(root, gc)?;
    }
    let tip = match common.map(|c| cache::resolve_head_no_spawn(admin, admin, c)) {
        Some(cache::HeadRead::Oid(oid)) => oid,
        Some(cache::HeadRead::Unborn) => return Err("its record has no readable HEAD commit"),
        _ => {
            let head = gc.call(admin, &["--git-dir=.", "rev-parse", "--verify", "HEAD"], None);
            let t = head.out.trim();
            if !head.ok() || !head.err.is_empty() || !is_oid(t) {
                return Err("its record has no readable HEAD commit");
            }
            t.to_owned()
        }
    };
    let (roots, _) = read_head_reflog(admin, Some(&tip), settings)?;
    let trunk = trunk.ok_or("the trunk is UNKNOWN for its record")?;
    let kept_bytes = if use_cache { settings.board.kept_bytes } else { 0 };
    if let (true, Some(c)) = (kept_bytes > 0, common) {
        let c_canon = fs::canonicalize(c).unwrap_or_else(|_| c.to_path_buf());
        let trunk_oid = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, trunk);
        let fp = cache::repo_fingerprint(&c_canon, trunk, trunk_oid.as_deref(), settings.board.git_file_bytes);
        if roots.iter().all(|o| cache::cached_is_commit(&c_canon, fp.objects_fp, o, kept_bytes)) {
            let br_fp = fp.remotes_fp.and_then(|rfp| cache::branches_fingerprint(&c_canon, rfp));
            let mut any_false = false;
            let mut all_known = true;
            for o in &roots {
                if trunk_oid.as_deref() == Some(o.as_str())
                    || cache::cached_remotes_held(&c_canon, fp.remotes_fp, o, kept_bytes) == Some(true)
                {
                    continue;
                }
                match cache::cached_branches_held(&c_canon, br_fp, o, kept_bytes) {
                    Some(true) => {}
                    Some(false) => any_false = true,
                    None => all_known = false,
                }
            }
            if any_false {
                return Err("its record has unlanded HEAD or reflog history not proved held by a surviving ref");
            }
            if all_known {
                return Ok(tip);
            }
        }
    }
    let stdin = checked_commits(gc, root, &roots)?;
    // Branch refs remain in the common repository, including the branch of an abandoned room.
    if held(gc, root, trunk, &stdin, true) != Some(true) {
        return Err("its record has unlanded HEAD or reflog history not proved held by a surviving ref");
    }
    Ok(tip)
}

fn gone_record_idle_s(admin: &Path, now_s: i64, settings: &Settings) -> Option<i64> {
    let (_, last_event) = read_head_reflog(admin, None, settings).ok()?;
    let mut newest = last_event;
    for path in std::iter::once(admin.to_path_buf()).chain(CLOCKS.into_iter().map(|n| admin.join(n))) {
        if let Some(secs) = mtime_secs(&path) { newest = Some(newest.map_or(secs, |n| n.max(secs))); }
    }
    newest.map(|t| now_s.saturating_sub(t))
}

/// Live uncached safety recheck for one room immediately before `collect()` or `remove_landed()`
/// moves/removes it. Never consults the scan-path clean cache and evicts any stale clean entry if
/// live `git status --porcelain` finds uncommitted work or fails.
#[allow(clippy::too_many_arguments)]
fn verdict_for_live(room: &Path, root: &Path, gc: &GcGit, now_s: i64, trunk: Option<&str>, common: Option<&Path>, settings: &Settings, grants: Option<&Grants>, scope: Scope) -> (Verdict, String, Option<PathBuf>) {
    let keep = |why: String| (Verdict::Keep, why, None);
    let status = gc.call(room, &["status", "--porcelain"], None);
    if !status.ok() || !status.err.is_empty() {
        cache::evict_clean(room);
        return keep("its status did not read, and an unread answer is not proof of safety".to_owned());
    }
    if !status.out.trim().is_empty() {
        cache::evict_clean(room);
        return keep("it holds uncommitted work".to_owned());
    }
    if let Some(why) = lease_keep(room, root, grants) { return keep(why.to_owned()); }
    let Some((admin_dir, room_common, own)) = resolve_room_gitdirs(room, gc) else {
        return keep("its last move could not be read: its HEAD reflog path did not read".to_owned());
    };
    let Some(tip) = resolve_head_oid(room, &admin_dir, &room_common, gc) else {
        return keep("it has no readable HEAD commit".to_owned());
    };
    let Some(trunk) = trunk else { return keep("the trunk is UNKNOWN, so whether its commits are held elsewhere cannot be answered".to_owned()); };
    if cache::config_fast_checks(&room_common).0 != Some(true) {
        if let Err(why) = check_reflog_backend(room, gc) {
            return keep(format!("its last move could not be read: {why}"));
        }
    }
    let (roots, last_event) = match read_head_reflog(&admin_dir, Some(&tip), settings) {
        Ok(log) => log,
        Err(why) => return keep(format!("its last move could not be read: {why}")),
    };
    match read_lock(&admin_dir, settings) {
        Ok(Some(lock)) if !lock.starts_with("lease:") => return keep(format!("locked ({lock}), not by a lease")),
        Ok(_) => {}
        Err(why) => return keep(why.to_owned()),
    }
    if let Some(m) = in_flight(&admin_dir) { return keep(format!("an operation in flight ({m})")); }
    let stdin = match checked_commits(gc, root, &roots) {
        Ok(stdin) => stdin,
        Err(why) => return keep(why.to_owned()),
    };
    let same_store = common
        .map(|c| fs::canonicalize(c).unwrap_or_else(|_| c.to_path_buf()))
        .is_some_and(|rc| rc == room_common);
    let (head_held, reflog_held) = if same_store {
        let Some(reflog_held) = held(gc, root, trunk, &stdin, false) else {
            return keep("reachability from the trunk or remote-tracking refs is UNKNOWN".to_owned());
        };
        let head_held = if reflog_held {
            true
        } else {
            match held(gc, root, trunk, &format!("{tip}\n"), false) {
                Some(b) => b,
                None => return keep("HEAD reachability from the trunk or remote-tracking refs is UNKNOWN".to_owned()),
            }
        };
        (head_held, reflog_held)
    } else {
        let Some(head_held) = held(gc, room, trunk, &format!("{tip}\n"), false) else {
            return keep("HEAD reachability from the trunk or remote-tracking refs is UNKNOWN".to_owned());
        };
        let Some(reflog_held) = held(gc, root, trunk, &stdin, false) else {
            return keep("reachability from the trunk or remote-tracking refs is UNKNOWN".to_owned());
        };
        (head_held, reflog_held)
    };
    let pinned = landed_with_private_reflog(head_held, reflog_held, own, admin_branch(&admin_dir, settings).as_deref(), &tip, &roots,
        if head_held && !reflog_held { on_trunk(gc, root, trunk, &tip) } else { None }, &landed_lanes(settings));
    let abandon_s = abandon_bound_s(settings);
    let mut abandoned = false;
    let mut private = false;
    if (!head_held || !reflog_held) && !pinned {
        if abandon_s > 0 && own == Some(false) {
            match held(gc, root, trunk, &stdin, true) {
                Some(true) => abandoned = true,
                // retire pins only for a linked worktree of this repository (the scan's same-store rooms).
                Some(false) if same_store => (abandoned, private) = (true, true),
                Some(false) => {}
                None => return keep("reachability from the local branches is UNKNOWN".to_owned()),
            }
        }
        if !abandoned {
            return keep(if !head_held {
                format!("unlanded, unpushed commits (HEAD {} is not on {trunk} or a remote-tracking ref)", &tip[..12])
            } else { "unlanded, unpushed commits (its HEAD reflog names a commit not held by the trunk or a remote-tracking ref)".to_owned() });
        }
    }
    if own != Some(false) {
        return keep(if own.is_some() { "it is its own repository: its branches, stash and their reflogs would move with it, and only its HEAD reflog was read" } else { "whether its refs stay behind when it moves is UNKNOWN" }.to_owned());
    }
    let linked = linked_admin(&admin_dir, common);
    if abandoned {
        return match idle_seconds_fast(room, &admin_dir, now_s, last_event) {
            None => keep("its last move could not be read".to_owned()),
            Some(secs) if secs < abandon_s => keep(abandoned_keep(private, &tip, secs, "work.reap.abandon_days", abandon_s)),
            Some(secs) if settings.reap_enabled != "on" => (Verdict::Report, abandoned_why(private, secs, true), linked),
            Some(secs) => (Verdict::Collect, abandoned_why(private, secs, false), linked),
        };
    }
    let landed_lane = || -> Option<bool> {
        if !admin_branch(&admin_dir, settings)?.starts_with("lane/") { return Some(false); }
        if fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, trunk).as_deref() == Some(tip.as_str()) {
            return Some(true);
        }
        on_trunk(gc, root, trunk, &tip)
    };
    let (bound, key) = match scope {
        Scope::Lane => match landed_lane() {
            Some(true) => (settings.gc_landed_idle_s, "work.gc_landed_idle_s"),
            Some(false) => (settings.gc_idle_s, "work.gc_idle_s"),
            None => return keep("whether its HEAD is on the trunk is UNKNOWN".to_owned()),
        },
        Scope::Kind => (i64::try_from(settings.reap_min_idle_h).unwrap_or(i64::MAX).saturating_mul(3_600), "work.reap.min_idle_h"),
    };
    match idle_seconds_fast(room, &admin_dir, now_s, last_event) {
        None => keep("its last move could not be read".to_owned()),
        Some(secs) if secs < bound => keep(format!("moved {secs}s ago, inside {key} ({bound}s)")),
        Some(_) if scope == Scope::Kind && settings.reap_enabled != "on" => {
            (Verdict::Report, format!("{}, and idle past {bound}s (work.reap.enabled=report: named, not moved)", held_words(pinned, trunk)), linked)
        }
        Some(_) => (Verdict::Collect, format!("{}, and idle past {bound}s", held_words(pinned, trunk)), linked),
    }
}

fn on_trunk(gc: &GcGit, root: &Path, trunk: &str, tip: &str) -> Option<bool> {
    let ran = gc.call(root, &["rev-list", "--count", "--max-count=1", tip, "--not", trunk], None);
    match (ran.ok() && ran.err.is_empty(), ran.out.as_str()) { (true, "0\n") => Some(true), (true, "1\n") => Some(false), _ => None }
}

/// Whether `trunk` + remote-tracking refs (and local branches when `branches` is true) hold every commit in `roots`.
fn held(gc: &GcGit, root: &Path, trunk: &str, roots: &str, branches: bool) -> Option<bool> {
    let mut args = vec!["rev-list", "--count", "--max-count=1", "--not", trunk, "--remotes"];
    if branches { args.push("--branches"); }
    args.push("--stdin");
    let ran = gc.call(root, &args, Some(roots.as_bytes()));
    match (ran.ok() && ran.err.is_empty(), ran.out.as_str()) { (true, "0\n") => Some(true), (true, "1\n") => Some(false), _ => None }
}

/// Seconds since the room's git admin metadata last moved (reflog + five per-worktree CLOCKS),
/// excluding the working-tree root directory mtime so writing an untracked file into an aged room
/// reports `dirty` rather than `young` before Phase 4 verifies the full `idle_seconds_fast`.
fn admin_idle_seconds(admin_dir: &Path, now_s: i64, last_event: Option<i64>) -> Option<i64> {
    let mut newest = last_event;
    for name in CLOCKS {
        if let Some(s) = mtime_secs(&admin_dir.join(name)) {
            newest = Some(newest.map_or(s, |n| n.max(s)));
        }
    }
    newest.map(|t| now_s.saturating_sub(t))
}

fn idle_seconds_fast(room: &Path, admin_dir: &Path, now_s: i64, last_event: Option<i64>) -> Option<i64> {
    let mut newest = last_event;
    let mut consider = |p: &Path| { if let Some(s) = mtime_secs(p) { newest = Some(newest.map_or(s, |n| n.max(s))); } };
    consider(room);
    for name in CLOCKS {
        consider(&admin_dir.join(name));
    }
    newest.map(|t| now_s.saturating_sub(t))
}

fn read_head_reflog(admin_dir: &Path, tip: Option<&str>, settings: &Settings) -> Result<(BTreeSet<String>, Option<i64>), &'static str> {
    let logs = admin_dir.join("logs");
    if !logs.symlink_metadata().map_or_else(|e| e.kind() == io::ErrorKind::NotFound, |m| m.is_dir()) { return Err("its HEAD reflog directory is unreadable"); }
    let mut roots: BTreeSet<String> = tip.into_iter().map(str::to_owned).collect();
    let bytes = match crate::retire::read_small(&logs.join("HEAD"), settings.retire.output_bytes, true) {
        Ok(bytes) => bytes,
        // fail-open-allow: FAIL-CLOSED: only an absent file on the files backend means no HEAD reflog; all other errors keep.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((roots, None)),
        Err(_) => return Err("its HEAD reflog is unreadable or exceeds the byte bound"),
    };
    if bytes.is_empty() { return Ok((roots, None)); }
    let text = std::str::from_utf8(&bytes).map_err(|_| "its HEAD reflog has unreadable bytes")?;
    let complete = text.strip_suffix('\n').ok_or("its HEAD reflog is truncated")?;
    let mut last_event = None;
    for (i, line) in complete.split('\n').enumerate() {
        if i as u64 + 1 >= settings.retire.reflog_cap { return Err("its HEAD reflog reaches work.reflog_only_cap"); }
        let (at, old, new) = parse_reflog_header(line.split('\t').next().unwrap_or(line)).ok_or("its HEAD reflog has a malformed record")?;
        if line.contains('\0') || tip.is_some_and(|t| old.len() != t.len() || new.len() != t.len()) { return Err("its HEAD reflog has a malformed record"); }
        last_event = Some(at);
        if tip.is_some() { roots.extend([old, new].into_iter().filter(|oid| oid.bytes().any(|b| b != b'0')).map(str::to_owned)); }
    }
    Ok((roots, last_event))
}

fn checked_commits(gc: &GcGit, root: &Path, roots: &BTreeSet<String>) -> Result<String, &'static str> {
    let stdin: String = roots.iter().map(|o| format!("{o}\n")).collect();
    let want: String = roots.iter().map(|o| format!("{o} commit\n")).collect();
    let types = gc.call(root, &["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(stdin.as_bytes()));
    if !types.ok() || !types.err.is_empty() || types.out != want {
        return Err("reachability UNKNOWN: HEAD or a HEAD reflog object is unreadable or not a commit");
    }
    Ok(stdin)
}

fn check_reflog_backend(room: &Path, gc: &GcGit) -> Result<(), &'static str> {
    let backend = gc.call(room, &["config", "--local", "--get-all", "extensions.refstorage"], None);
    if !backend.err.is_empty() || !matches!((backend.code, backend.out.as_str()), (1, "") | (0, "files\n")) {
        return Err("its HEAD reflog storage is unsupported or UNKNOWN");
    }
    Ok(())
}

/// The epoch on a reflog line's header, or None when the header is not one git wrote.
fn is_oid(t: &str) -> bool {
    matches!(t.len(), 40 | 64) && t.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn parse_reflog_header(head: &str) -> Option<(i64, &str, &str)> {
    let mut fields = head.splitn(3, ' ');
    let (old, new, rest) = (fields.next()?, fields.next()?, fields.next()?);
    if !is_oid(old) || !is_oid(new) {
        return None;
    }
    // The identity's email bracket: a space, then `<...>`. A header without one is not a reflog line.
    let open = rest.rfind('<')?;
    if open == 0 || rest.as_bytes()[open - 1] != b' ' {
        return None;
    }
    let close = open + rest[open..].find('>')?;
    let after = rest[close + 1..].strip_prefix(' ')?;
    let (epoch, zone) = after.split_once(' ')?;
    if zone.contains(' ') {
        return None;
    }
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let zone_ok = zone.len() == 5 && zone.starts_with(['+', '-']) && digits(&zone[1..]);
    if !zone_ok || !digits(epoch.strip_prefix('-').unwrap_or(epoch)) {
        return None;
    }
    let at = epoch.parse::<i64>().ok().filter(|at| at.unsigned_abs() <= (1_u64 << 53))?;
    Some((at, old, new))
}

fn lane_root(root: &Path) -> Result<PathBuf, String> {
    let base = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| "the checkout has no name, so its lane root cannot be named".to_owned())?;
    let sibling = root.with_file_name(format!("{base}-wt"));
    if sibling.is_dir() {
        return Ok(sibling);
    }
    Err(format!("no lane root at {} (lanes are collected under <repo>-wt); nothing to plan", sibling.display()))
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;
    use std::process::Command;
    use std::sync::mpsc;
    use std::time::Duration;

    fn tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("g5-workgc-w3-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lease_counts_exclude_locks_and_release_lifecycle_names() {
        assert_eq!(reason_of("locked (initializing), not by a lease"), "locked");
        assert_eq!(reason_of("owned by the release-follow room lifecycle (outside the declared lane root)"), "out-of-scope");
    }

    #[test]
    fn trash_root_rejects_traversal_relative_bare_tilde_and_symlink_ancestor() {
        let dir = tmp("trash");
        let real_dir = dir.join("real");
        let link_dir = dir.join("link");
        fs::create_dir_all(&real_dir).unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        assert!(trash_root("/tmp/..").is_err(), "parent traversal to / must be refused");
        assert!(trash_root("relative/trash").is_err(), "relative trash root must be refused");
        assert!(trash_root("~").is_err(), "bare tilde home directory must be refused");
        let via_link = link_dir.join("new-trash");
        assert!(
            trash_root(&via_link.to_string_lossy()).is_err(),
            "missing trash root under symlinked ancestor must be refused"
        );
        let valid = real_dir.join("new-trash");
        assert!(
            trash_root(&valid.to_string_lossy()).is_ok(),
            "missing trash root under real directory must still be accepted"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn abandon_bound_s_saturates_without_overflow_panic() {
        let mut st = Settings::from_values(&serde_json::Map::new()).unwrap();
        st.reap_enabled = "on".to_owned();
        st.reap_abandon_days = u64::MAX;
        assert_eq!(abandon_bound_s(&st), i64::MAX);
        st.reap_abandon_days = (i64::MAX as u64 / 86_400) + 1;
        assert_eq!(abandon_bound_s(&st), i64::MAX);
    }

    #[test]
    fn gone_record_uses_the_admin_mount_not_the_missing_room_or_home() {
        let dir = tmp("gone-mount").canonicalize().unwrap();
        let mount = dir.join("source");
        let trash = Trash { dir: dir.join("home-trash") };
        let mut st = Settings::from_values(&serde_json::Map::new()).unwrap();
        st.trash_mount_dir = "trash".into();
        st.trash_copy_out_fstypes.clear();
        let admin = mount.join("repo/.git/worktrees/wt");
        fs::create_dir_all(&admin).unwrap();
        fs::write(admin.join("HEAD"), "kept").unwrap();
        let room = Room { path: dir.join("gone"), admin: Some(admin.clone()), verdict: Verdict::Record, why: "gone".into(), scope: Scope::Lane };
        let table = [(mount.display().to_string(), "ext4".into())];
        collect(&room, &dir, &trash, &st, &table, 123, "", || Ok(()), |_| Ok(())).unwrap();
        let stamp = mount.join("trash/wt-record-123");
        assert_eq!(fs::read_to_string(stamp.join("admin/HEAD")).unwrap(), "kept");
        assert!(stamp.join("collect.json").is_file() && !admin.exists());
        assert_eq!(trash_entries(&trash.dir)[1].0, mount.join("trash"));
        let _ = fs::remove_dir_all(dir);
    }

    /// Resolve a second writable filesystem root distinct from `trash_parent` for real `EXDEV` tests.
    /// On Linux this keeps `/dev/shm` mandatory and unchanged. Off Linux (e.g. macOS without `/dev/shm`
    /// or `/proc/self/mountinfo`), probes `FLEET_TEST_XDEV_DIR`, `/dev/shm`, and `/tmp` by `st_dev`
    /// and writeability, returning `None` with a premise note when no second mount exists.
    fn xdev_source_parent(trash_parent: &Path, test_name: &str) -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        {
            let _ = (trash_parent, test_name);
            let shm = Path::new("/dev/shm");
            assert!(shm.is_dir(), "/dev/shm must exist: this tooth needs a second real mount");
            Some(shm.to_path_buf())
        }
        #[cfg(not(target_os = "linux"))]
        {
            use std::os::unix::fs::MetadataExt;
            let trash_dev = fs::metadata(trash_parent).ok()?.dev();
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(dir) = std::env::var_os("FLEET_TEST_XDEV_DIR") {
                candidates.push(PathBuf::from(dir));
            }
            candidates.push(PathBuf::from("/dev/shm"));
            candidates.push(PathBuf::from("/tmp"));
            let probe_name = format!(
                ".g5-workgc-xdev-probe-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            );
            for cand in candidates {
                let Ok(meta) = fs::metadata(&cand) else { continue };
                if !meta.is_dir() || meta.dev() == trash_dev {
                    continue;
                }
                let probe = cand.join(&probe_name);
                if fs::create_dir(&probe).is_ok() {
                    let _ = fs::remove_dir(&probe);
                    return Some(cand);
                }
            }
            eprintln!(
                "SKIP {test_name}: no second writable mount distinct from {} (set FLEET_TEST_XDEV_DIR to exercise EXDEV off Linux)",
                trash_parent.display()
            );
            None
        }
    }

    fn assert_distinct_mounts(src_root: &Path, trash_root: &Path, msg: &str) {
        #[cfg(target_os = "linux")]
        {
            let table = mounts().expect("mount table");
            assert_ne!(
                mount_of(src_root, &table).map(|m| m.0),
                mount_of(trash_root, &table).map(|m| m.0),
                "{msg}"
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            use std::os::unix::fs::MetadataExt;
            let src_dev = fs::metadata(src_root).expect("stat src_root").dev();
            let trash_meta = fs::metadata(trash_root)
                .or_else(|_| fs::metadata(trash_root.parent().unwrap_or(trash_root)))
                .expect("stat trash_root");
            assert_ne!(src_dev, trash_meta.dev(), "{msg}");
        }
    }

    /// task/c7dd01f2857f: `trash.copy_out_fstypes` sends a tmpfs victim to the configured trash, which can sit on
    /// another mount where rename answers EXDEV. The retire must copy, verify the copy complete, and only then remove
    /// the source.
    #[test]
    fn cross_device_room_copies_verifies_then_removes_source() {
        let trash_parent = std::env::temp_dir();
        let Some(shm) = xdev_source_parent(&trash_parent, "cross_device_room_copies_verifies_then_removes_source") else {
            return;
        };
        let tag = format!(
            "g5-workgc-xdev-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let src_root = shm.join(&tag);
        let trash_dir = trash_parent.join(&tag);
        let _ = fs::remove_dir_all(&src_root);
        let _ = fs::remove_dir_all(&trash_dir);
        fs::create_dir_all(src_root.join("lane-a/nested")).unwrap();
        fs::write(src_root.join("lane-a/payload"), "cross-device bytes\n").unwrap();
        fs::write(src_root.join("lane-a/nested/deep"), "deep\n").unwrap();
        std::os::unix::fs::symlink("payload", src_root.join("lane-a/link")).unwrap();
        assert_distinct_mounts(&src_root, &trash_dir, "the tooth needs source and trash on different mounts");
        let room = Room {
            path: src_root.join("lane-a"),
            admin: None,
            verdict: Verdict::Collect,
            why: "landed".into(),
            scope: Scope::Lane,
        };
        let trash = Trash { dir: trash_dir.clone() };
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let said = collect(&room, &src_root, &trash, &st, &[], 123, "", || Ok(()), |_| Ok(())).expect("cross-device collect must succeed");
        assert!(said.contains("COLLECT"), "{said}");
        assert!(!room.path.exists(), "the source must be gone only after its copy verified");
        let stamps: Vec<PathBuf> = fs::read_dir(&trash_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        assert_eq!(stamps.len(), 1, "one stamp: {stamps:?}");
        let moved = stamps[0].join("worktree");
        assert_eq!(fs::read_to_string(moved.join("payload")).unwrap(), "cross-device bytes\n");
        assert_eq!(fs::read_to_string(moved.join("nested/deep")).unwrap(), "deep\n");
        assert_eq!(fs::read_link(moved.join("link")).unwrap(), Path::new("payload"));
        assert!(stamps[0].join("collect.json").is_file());
        let _ = fs::remove_dir_all(&src_root);
        let _ = fs::remove_dir_all(&trash_dir);
    }

    /// The EXDEV fallback removes the source only after the copy verifies: a copy that fails
    /// partway (here a unix socket `fs::copy` cannot open) leaves the worktree untouched and
    /// drops the partial destination rather than falling back to the rename error.
    #[test]
    fn failed_cross_device_copy_leaves_the_source_untouched() {
        let trash_parent = std::env::temp_dir();
        let Some(shm) = xdev_source_parent(&trash_parent, "failed_cross_device_copy_leaves_the_source_untouched") else {
            return;
        };
        let tag = format!(
            "g5-workgc-xdevfail-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        );
        let src_root = shm.join(&tag);
        let trash_dir = trash_parent.join(&tag);
        let _ = fs::remove_dir_all(&src_root);
        let _ = fs::remove_dir_all(&trash_dir);
        fs::create_dir_all(src_root.join("lane-a")).unwrap();
        fs::write(src_root.join("lane-a/payload"), "keep me\n").unwrap();
        let listener = std::os::unix::net::UnixListener::bind(src_root.join("lane-a/sock")).unwrap();
        assert_distinct_mounts(&src_root, &trash_dir, "the tooth needs source and trash on different mounts");
        let room = Room {
            path: src_root.join("lane-a"),
            admin: None,
            verdict: Verdict::Collect,
            why: "landed".into(),
            scope: Scope::Lane,
        };
        let trash = Trash { dir: trash_dir.clone() };
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let got = collect(&room, &src_root, &trash, &st, &[], 123, "", || Ok(()), |_| Ok(()));
        let err = got.expect_err("an unreadable entry must fail the move");
        assert!(
            !err.contains("cross-device"),
            "the rename's EXDEV must have fallen back to the copy, whose socket error this is: {err}"
        );
        assert_eq!(fs::read_to_string(room.path.join("payload")).unwrap(), "keep me\n", "the source must be untouched");
        assert!(room.path.join("sock").exists(), "the uncopied entry must still be there");
        let left = fs::read_dir(&trash_dir).map(|rd| rd.flatten().count()).unwrap_or(0);
        assert_eq!(left, 0, "a failed copy must not leave a partial stamp in the trash");
        drop(listener);
        let _ = fs::remove_dir_all(&src_root);
        let _ = fs::remove_dir_all(&trash_dir);
    }

    /// task/b1abd1aa148a: the EXDEV verify compared node counts only, so two trees of equal
    /// shape passed even when a copied file landed truncated (a full disk cuts `fs::copy`
    /// short without an error). `copy_tree` has no fault-injection seam, so this tooth
    /// exercises `same_tree` — the exact comparison `move_entry` runs before removing the
    /// source — on two trees whose node counts match but whose bytes do not.
    #[test]
    fn copy_verify_catches_a_truncated_file_of_equal_node_count() {
        let dir = tmp("xdev-trunc").canonicalize().unwrap();
        let src = dir.join("src");
        let dst = dir.join("dst");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::create_dir_all(dst.join("nested")).unwrap();
        fs::write(src.join("payload"), "the whole payload\n").unwrap();
        fs::write(dst.join("payload"), "short\n").unwrap();
        fs::write(src.join("nested/deep"), "deep bytes\n").unwrap();
        fs::write(dst.join("nested/deep"), "deep bytes\n").unwrap();
        std::os::unix::fs::symlink("payload", src.join("link")).unwrap();
        std::os::unix::fs::symlink("payload", dst.join("link")).unwrap();
        assert_eq!(
            tree_stats(&src).1,
            tree_stats(&dst).1,
            "the retired node-count check saw these trees as equal"
        );
        assert!(!same_tree(&src, &dst).unwrap(), "a truncated file must fail the copy verify");
        // Content that moved between paths of different sizes fails the same way.
        fs::write(dst.join("payload"), "the whole payload\n").unwrap();
        fs::write(dst.join("nested/deep"), "deep\n").unwrap();
        fs::write(dst.join("nested/extra"), "deep bytes\n").unwrap();
        assert!(!same_tree(&src, &dst).unwrap(), "moved content must fail the copy verify");
        fs::remove_file(dst.join("nested/extra")).unwrap();
        fs::write(dst.join("nested/deep"), "deep bytes\n").unwrap();
        assert!(same_tree(&src, &dst).unwrap(), "an identical tree must pass the copy verify");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn simultaneous_same_name_rooms_never_reuse_a_stamp() {
        let dir = tmp("same-name").canonicalize().unwrap();
        let trash = Trash { dir: dir.join("trash") };
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        for parent in ["one", "two"] {
            let path = dir.join(parent).join("example-org");
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("payload"), parent).unwrap();
            let room = Room { path, admin: None, verdict: Verdict::Collect, why: "landed".into(), scope: Scope::Lane };
            collect(&room, &dir, &trash, &st, &[], 123, "", || Ok(()), |_| Ok(())).unwrap();
        }
        let stamps = entries_at(&trash.dir);
        assert_eq!(stamps.len(), 2);
        for (at, stamp) in stamps {
            assert_eq!(at, 123);
            let meta: Value = serde_json::from_slice(&fs::read(stamp.join("collect.json")).unwrap()).unwrap();
            let payload = fs::read_to_string(stamp.join("worktree/payload")).unwrap();
            assert_eq!(meta["room"], dir.join(payload).join("example-org").to_string_lossy().as_ref());
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn first_mount_registration_includes_prior_stamps_only_in_after() {
        let dir = tmp("first-mount").canonicalize().unwrap();
        let mount = dir.join("mount");
        let trash = Trash { dir: dir.join("home-trash") };
        let mut st = Settings::from_values(&serde_json::Map::new()).unwrap();
        st.gc_trash_keep = 1;
        st.trash_mount_dir = "trash".into();
        st.trash_copy_out_fstypes.clear();
        for name in ["old-100", "old-200"] {
            let stamp = mount.join("trash").join(name);
            fs::create_dir_all(&stamp).unwrap();
            fs::write(stamp.join("collect.json"), "{}").unwrap();
        }
        let table = [(mount.display().to_string(), "ext4".into())];
        let got = bound_on_mounts(&st, &[mount.join("room"), dir.join("repo/.git/worktrees/gone")], &trash, &table, &TrashBoundOpts::default());
        assert_eq!(got["now"]["count"], 0, "not registered yet: {got}");
        assert_eq!(got["trashes"][0]["incoming"], 1, "gone record uses home trash: {got}");
        assert_eq!(got["after"]["count"], 2, "first arrival registers an existing trash: {got}");
        assert!(!trash.dir.exists(), "the dry plan never registers the mount");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn register_mount_trash_refuses_fifo_without_blocking() {
        let dir = tmp("fifo");
        let reg = dir.join(MOUNT_REGISTRY);
        let status = Command::new("mkfifo").arg(&reg).status().unwrap();
        assert!(status.success(), "mkfifo failed");

        let (tx, rx) = mpsc::channel();
        let dir_clone = dir.clone();
        let handle = std::thread::spawn(move || {
            let res = register_mount_trash(&dir_clone, Path::new("/mnt/other/.fleet-trash"));
            let _ = tx.send(res.is_ok());
        });
        let got = rx.recv_timeout(Duration::from_millis(300));
        if got.is_err() {
            let _ = OpenOptions::new().write(true).open(&reg);
        }
        let _ = handle.join();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(got, Ok(false), "register_mount_trash must refuse a FIFO without blocking");
    }

    #[test]
    fn disk_cache_reloads_warm_on_fresh_cache_misses_on_change_and_ignores_corrupt_or_symlink() {
        let _guard = cache::lock_cache_for_test();
        use std::fs::{File, FileTimes};
        use std::time::{SystemTime, UNIX_EPOCH};

        let dir = tmp("disk-cache").canonicalize().unwrap();
        let repo = dir.join("repo");
        let lane_root = dir.join("repo-wt");
        let state_root = dir.join("state");
        let trash = dir.join("trash");
        for d in [&repo, &lane_root, &state_root, &trash] {
            fs::create_dir_all(d).unwrap();
        }
        let git = |cwd: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let age = |room: &Path, at: i64| {
            let p = PathBuf::from(git(room, &["rev-parse", "--git-path", "logs/HEAD"]));
            let log = if p.is_absolute() { p } else { room.join(p) };
            if let Ok(bytes) = fs::read(&log) {
                let mut out = String::new();
                for line in String::from_utf8_lossy(&bytes).lines() {
                    let (h, m) = match line.split_once('\t') { Some((h, m)) => (h, Some(m)), None => (line, None) };
                    let parts: Vec<&str> = h.rsplitn(3, ' ').collect();
                    if parts.len() == 3 { out.push_str(&format!("{} {} {}", parts[2], at, parts[0])); } else { out.push_str(h); }
                    if let Some(m) = m { out.push('\t'); out.push_str(m); }
                    out.push('\n');
                }
                let _ = fs::write(&log, out);
            }
            let times = FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(at as u64));
            let _ = File::open(room).and_then(|f| f.set_times(times));
            for n in ["HEAD", "ORIG_HEAD", "FETCH_HEAD", "COMMIT_EDITMSG", "locked", "index", "logs/HEAD"] {
                let q = PathBuf::from(git(room, &["rev-parse", "--git-path", n]));
                let path = if q.is_absolute() { q } else { room.join(q) };
                if path.exists() { let _ = File::open(&path).and_then(|f| f.set_times(times)); }
            }
        };

        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        let aged = now - 2 * 86_400;

        let dirty = lane_root.join("dirty-0");
        git(&repo, &["worktree", "add", "-q", dirty.to_str().unwrap(), "-b", "lane/dirty-0"]);
        fs::write(dirty.join("scratch.txt"), "dirty\n").unwrap();
        age(&dirty, aged);

        let unpushed = lane_root.join("unpushed-0");
        git(&repo, &["worktree", "add", "-q", unpushed.to_str().unwrap(), "-b", "lane/unpushed-0"]);
        fs::write(unpushed.join("u.txt"), "u\n").unwrap();
        git(&unpushed, &["add", "."]);
        git(&unpushed, &["commit", "-qm", "u"]);
        age(&unpushed, aged);

        fs::write(
            state_root.join("settings.json"),
            json!({
                "work.gc_trash_dir": trash.to_string_lossy(),
                "work.gc_per_pass": 32,
                "work.gc_landed_idle_s": 3_600,
                "work.gc_idle_s": 3 * 86_400,
                "work.reap.abandon_days": 14,
                "trash.mount_dir": "",
            })
            .to_string(),
        )
        .unwrap();
        let settings = Settings::load(&state_root).unwrap();

        // 1. Cold pass populates and persists `<state_root>/.state/workgc-cache.json`.
        cache::evict_root_for_test(&dir);
        let p1 = pass_at(&state_root, &repo, &settings, false, now).unwrap();
        assert_eq!(p1["kept"]["dirty"], 1);
        assert_eq!(p1["kept"]["unpushed"], 1);
        let cache_file = state_root.join(".state").join("workgc-cache.json");
        assert!(cache_file.is_file(), "persisted cache file must exist");

        // 2. Simulate cold restart: evict only this test's root from memory; next pass loads from disk and runs 0 git calls.
        cache::evict_root_for_test(&dir);
        let p2 = pass_at(&state_root, &repo, &settings, false, now + 5).unwrap();
        assert_eq!(p2["kept"], p1["kept"]);
        assert_eq!(p2["git_calls"], 0, "fresh cache loading persisted snapshot must spawn 0 git calls: {p2}");

        // 3. Corrupt cache file is ignored fail-closed (no panic/error, recomputes exact verdicts).
        fs::write(&cache_file, b"{corrupt json").unwrap();
        cache::evict_root_for_test(&dir);
        let p3 = pass_at(&state_root, &repo, &settings, false, now + 10).unwrap();
        assert_eq!(p3["kept"], p1["kept"]);
        assert!(p3["git_calls"].as_u64().unwrap_or(0) > 0, "corrupt cache must miss and run live git");

        // 4. Symlinked cache file is ignored fail-closed (read_no_follow refuses symlink).
        let backup = dir.join("cache-target.json");
        fs::rename(&cache_file, &backup).unwrap();
        std::os::unix::fs::symlink(&backup, &cache_file).unwrap();
        cache::evict_root_for_test(&dir);
        let p4 = pass_at(&state_root, &repo, &settings, false, now + 15).unwrap();
        assert_eq!(p4["kept"], p1["kept"]);
        assert!(p4["git_calls"].as_u64().unwrap_or(0) > 0, "symlinked cache must fail closed and run live git");

        // 5. Cleaning dirty room invalidates disk-loaded witness safely and names it for collection.
        fs::remove_file(dirty.join("scratch.txt")).unwrap();
        age(&dirty, aged);
        cache::evict_root_for_test(&dir);
        let p5 = pass_at(&state_root, &repo, &settings, false, now + 20).unwrap();
        assert_eq!(p5["would"].as_array().map(Vec::len), Some(1), "cleaned room must miss disk witness safely: {p5}");

        cache::evict_root_for_test(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A source tree on /dev/shm (or a probed second mount off Linux) and a trash root on another
    /// mount — the EXDEV pair the copy path needs. Returns Some((src_root, trash_dir)) and asserts
    /// the mounts really differ; returns None off Linux when no second writable mount exists.
    fn xdev_pair(tag: &str, test_name: &str) -> Option<(PathBuf, PathBuf)> {
        let trash_parent = std::env::temp_dir();
        let shm = xdev_source_parent(&trash_parent, test_name)?;
        let src_root = shm.join(tag);
        let trash_dir = trash_parent.join(tag);
        let _ = fs::remove_dir_all(&src_root);
        let _ = fs::remove_dir_all(&trash_dir);
        fs::create_dir_all(&src_root).unwrap();
        fs::create_dir_all(&trash_dir).unwrap();
        assert_distinct_mounts(&src_root, &trash_dir, "the tooth needs source and trash on different mounts");
        Some((src_root, trash_dir))
    }

    fn xdev_room(src_root: &Path) -> Room {
        Room {
            path: src_root.join("lane-a"),
            admin: None,
            verdict: Verdict::Collect,
            why: "landed".into(),
            scope: Scope::Lane,
        }
    }

    /// Arms the copy hook for the rest of this test; dropping the guard disarms it.
    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            if let Ok(mut g) = COPY_HOOK.lock() {
                *g = None;
            }
        }
    }

    /// task/d70764d5fae0 fault 1: a same-size rewrite landing between the copy and the compare
    /// must refuse the move and keep the source — the old check ran once before the rename and
    /// a copy takes minutes, so a seat writing mid-copy lost work to a same-size `same_tree`.
    #[test]
    fn a_same_size_rewrite_during_the_copy_refuses_the_move() {
        let _serial = HOOK_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tag = format!("g5-workgc-xdevrw-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let Some((src_root, trash_dir)) = xdev_pair(&tag, "a_same_size_rewrite_during_the_copy_refuses_the_move") else {
            return;
        };
        fs::create_dir_all(src_root.join("lane-a/nested")).unwrap();
        fs::write(src_root.join("lane-a/payload"), "cross-device bytes\n").unwrap();
        fs::write(src_root.join("lane-a/nested/deep"), "deep\n").unwrap();
        let room = xdev_room(&src_root);
        let trash = Trash { dir: trash_dir.clone() };
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        // Flip one byte of payload at identical size the moment the copy finishes.
        let firing = room.path.clone();
        *COPY_HOOK.lock().unwrap() = Some(Box::new(move |point| {
            if let CopyPoint::Copied(src) = point {
                if src == firing {
                    let p = src.join("payload");
                    if let Ok(mut bytes) = fs::read(&p) {
                        bytes[0] ^= 0xFF;
                        let _ = fs::write(&p, &bytes);
                    }
                }
            }
        }));
        let _guard = HookGuard;
        let got = collect(&room, &src_root, &trash, &st, &[], 123, "", || Ok(()), |_| Ok(()));
        let err = got.expect_err("a mid-copy rewrite must refuse the move");
        assert!(err.contains("payload"), "the refusal must name the changed path: {err}");
        assert!(err.contains("restored"), "the source must be restored: {err}");
        let mut back = fs::read(room.path.join("payload")).expect("the source must survive");
        assert_eq!(back[0], b'c' ^ 0xFF, "the rewrite must be the bytes that survive");
        back[0] = b'c';
        assert_eq!(back, b"cross-device bytes\n", "only the first byte may differ");
        assert!(room.path.join("nested/deep").exists(), "the rest of the room must be intact");
        let left = fs::read_dir(&trash_dir).map(|rd| rd.flatten().count()).unwrap_or(0);
        assert_eq!(left, 0, "a refused copy must not leave a stamp in the trash");
        let _ = fs::remove_dir_all(&src_root);
        let _ = fs::remove_dir_all(&trash_dir);
    }

    /// task/d70764d5fae0 fault 1: the second `recheck` runs after the copy verifies and before
    /// the source is removed; its refusal drops the copy and keeps the source. task/0b53f757 moved
    /// this second look ahead of the rename-aside, so the refusal lands before the source ever left
    /// its path — nothing to restore, the copy just drops.
    #[test]
    fn a_second_recheck_refusal_drops_the_copy_and_keeps_the_source() {
        let tag = format!("g5-workgc-xdevrc-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let Some((src_root, trash_dir)) = xdev_pair(&tag, "a_second_recheck_refusal_drops_the_copy_and_keeps_the_source") else {
            return;
        };
        fs::create_dir_all(src_root.join("lane-a")).unwrap();
        fs::write(src_root.join("lane-a/payload"), "keep me\n").unwrap();
        let room = xdev_room(&src_root);
        let trash = Trash { dir: trash_dir.clone() };
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        let calls = std::cell::Cell::new(0);
        let recheck = || {
            calls.set(calls.get() + 1);
            if calls.get() == 1 { Ok(()) } else { Err("fresh safety check says KEEP: occupied: cwd of pid 1".to_owned()) }
        };
        let got = collect(&room, &src_root, &trash, &st, &[], 123, "", recheck, |_| Ok(()));
        let err = got.expect_err("the second recheck must refuse the move");
        assert!(err.contains("occupied"), "{err}");
        assert!(!err.contains("restored"), "the refusal precedes the rename-aside, so nothing was restored: {err}");
        assert_eq!(fs::read_to_string(room.path.join("payload")).unwrap(), "keep me\n", "the source must be intact");
        let left = fs::read_dir(&trash_dir).map(|rd| rd.flatten().count()).unwrap_or(0);
        assert_eq!(left, 0, "a refused copy must not leave a stamp in the trash");
        let _ = fs::remove_dir_all(&src_root);
        let _ = fs::remove_dir_all(&trash_dir);
    }

    /// task/d70764d5fae0 fault 2: when the verified source will not fully remove, the manifest
    /// is still written and the outcome names the residue — never "the move failed".
    #[test]
    fn a_partial_source_removal_still_writes_the_manifest_and_names_the_residue() {
        use std::os::unix::fs::PermissionsExt;
        let _serial = HOOK_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tag = format!("g5-workgc-xdevrm-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let Some((src_root, trash_dir)) = xdev_pair(&tag, "a_partial_source_removal_still_writes_the_manifest_and_names_the_residue") else {
            return;
        };
        fs::create_dir_all(src_root.join("lane-a/sub")).unwrap();
        fs::write(src_root.join("lane-a/payload"), "cross-device bytes\n").unwrap();
        fs::write(src_root.join("lane-a/sub/inner"), "inner\n").unwrap();
        let room = xdev_room(&src_root);
        let trash = Trash { dir: trash_dir.clone() };
        let st = Settings::from_values(&serde_json::Map::new()).unwrap();
        // At BeforeRemove the source already sits at its `.gc-aside-` name: make `sub`
        // unwritable so remove_dir_all fails partway, exactly like a busy or protected dir.
        let firing = src_root.clone();
        *COPY_HOOK.lock().unwrap() = Some(Box::new(move |point| {
            if let CopyPoint::BeforeRemove(aside) = point {
                if aside.parent() == Some(firing.as_path()) && aside.file_name().is_some_and(|n| n.to_string_lossy().starts_with(".lane-a.gc-aside-")) {
                    let sub = aside.join("sub");
                    if let Ok(meta) = fs::metadata(&sub) {
                        let mut perm = meta.permissions();
                        perm.set_mode(0o555);
                        let _ = fs::set_permissions(&sub, perm);
                    }
                }
            }
        }));
        let _guard = HookGuard;
        let said = collect(&room, &src_root, &trash, &st, &[], 123, "", || Ok(()), |_| Ok(())).expect("a verified copy with residue is a collected room");
        assert!(said.contains("source not fully removed"), "{said}");
        assert!(said.contains(".gc-aside-"), "the residue path must be named: {said}");
        assert!(!said.contains("move failed"), "{said}");
        let stamps: Vec<PathBuf> = fs::read_dir(&trash_dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        assert_eq!(stamps.len(), 1, "the verified copy must sit in the trash: {stamps:?}");
        assert!(stamps[0].join("collect.json").is_file(), "the manifest must be written");
        assert_eq!(fs::read_to_string(stamps[0].join("worktree/payload")).unwrap(), "cross-device bytes\n");
        assert!(!room.path.exists(), "the source was renamed aside before the removal");
        let residue: Vec<PathBuf> = fs::read_dir(&src_root).unwrap().flatten().map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(".lane-a.gc-aside-"))).collect();
        assert_eq!(residue.len(), 1, "the residue must remain where the report names it: {residue:?}");
        // Restore perms so cleanup can remove the residue.
        for r in &residue {
            let _ = fs::set_permissions(r.join("sub"), fs::Permissions::from_mode(0o755));
        }
        let _ = fs::remove_dir_all(&src_root);
        let _ = fs::remove_dir_all(&trash_dir);
    }

    /// task/d70764d5fae0: an entry the map cannot read is an ERROR, never a skip — a skipped
    /// entry must never count as equal on either side of the copy verify.
    #[test]
    fn an_unreadable_tree_entry_is_an_error_not_a_skip() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tmp("unreadable").canonicalize().unwrap();
        let src = dir.join("src");
        fs::create_dir_all(src.join("locked")).unwrap();
        fs::write(src.join("locked/file"), "x").unwrap();
        fs::set_permissions(src.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();
        // Where permissions are not enforced (root) there is no unreadable entry to prove.
        if fs::read_dir(src.join("locked")).is_err() {
            assert!(tree_map(&src).is_err(), "an unreadable directory must fail the map, not skip");
        }
        fs::set_permissions(src.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(tree_map(&src).is_ok(), "a readable tree must map");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A real landed lane room on /dev/shm (or a probed second mount off Linux) whose configured
    /// trash sits on another mount — the EXDEV pair the copy path needs — built as a real git
    /// worktree so the pass's REAL recheck closure (`verdict_for_live` + `occupants`) is what runs,
    /// not a handed-in fake. Returns Some((base, repo, state_root, room, trash, settings)) and
    /// asserts the mounts really differ; returns None off Linux when no second writable mount exists.
    fn xdev_landed_fixture(tag: &str, test_name: &str) -> Option<(PathBuf, PathBuf, PathBuf, PathBuf, PathBuf, Settings)> {
        let tmp_root = std::env::temp_dir();
        let shm = xdev_source_parent(&tmp_root, test_name)?;
        let base = shm.join(tag);
        let _ = fs::remove_dir_all(&base);
        let trash_parent = tmp_root.join(tag);
        let _ = fs::remove_dir_all(&trash_parent);
        let repo = base.join("repo");
        let lane_root = base.join("repo-wt");
        let state = base.join("state");
        let trash = trash_parent.join("trash");
        for d in [&repo, &lane_root, &state, &trash] {
            fs::create_dir_all(d).unwrap();
        }
        assert_distinct_mounts(&lane_root, &trash, "the tooth needs room and trash on different mounts");
        let git = |cwd: &Path, args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a"), "1\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "trunk"]);
        // A linked worktree whose HEAD is the trunk commit: clean, landed, unleased — the COLLECT shape.
        let room = lane_root.join("lane-a");
        git(&repo, &["worktree", "add", "-q", room.to_str().unwrap(), "-b", "lane/a"]);
        // Ignored by git and rebuilt by nothing, so the room is moved to the trash and not removed.
        fs::write(repo.join(".git/info/exclude"), ".env\n").unwrap();
        fs::write(room.join(".env"), "SECRET=1\n").unwrap();
        fs::write(
            state.join("settings.json"),
            json!({
                "work.gc_trash_dir": trash.to_string_lossy(),
                "work.gc_per_pass": 32,
                "work.gc_landed_idle_s": 0,
                "work.gc_idle_s": 0,
            })
            .to_string(),
        )
        .unwrap();
        let settings = Settings::load(&state).unwrap();
        Some((base, repo, state, room, trash, settings))
    }

    fn now_unix() -> i64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
    }

    /// task/0b53f757: a whole APPLYING pass over a real landed worktree on /dev/shm whose
    /// configured trash sits on another mount. The copy path's REAL recheck closure is what runs;
    /// before the reorder its second look ran after the source was renamed aside, so
    /// `verdict_for_live` read the moved-from path as KEEP and `occupants` missed a cwd now named
    /// `.gc-aside-` — no cross-device collect ever completed, and handed-in closures could not see
    /// it. This drives `pass_at` itself: the room must collect end to end.
    #[test]
    fn a_cross_device_pass_collects_a_real_landed_room_end_to_end() {
        let tag = format!("g5-workgc-xdevpass-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let Some((base, repo, state, room, trash, settings)) = xdev_landed_fixture(&tag, "a_cross_device_pass_collects_a_real_landed_room_end_to_end") else {
            return;
        };
        let got = pass_at(&state, &repo, &settings, true, now_unix()).expect("the applying pass runs");
        assert_eq!(
            got["collected"].as_array().map(|a| a.len()),
            Some(1),
            "the cross-device collect must complete end to end under the real recheck closure: {}",
            got["lines"]
        );
        assert!(!room.exists(), "the room moved out of the lane root");
        let stamps: Vec<PathBuf> = fs::read_dir(&trash).unwrap().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        assert_eq!(stamps.len(), 1, "one trash stamp: {stamps:?}");
        assert!(stamps[0].join("collect.json").is_file(), "the manifest must be written");
        assert!(stamps[0].join("worktree/a").is_file(), "the room's bytes are in the trash, not deleted");
        assert_eq!(
            fs::read_dir(base.join("repo-wt")).unwrap().flatten().count(),
            0,
            "no .gc-aside residue may remain in the lane root"
        );
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(std::env::temp_dir().join(&tag));
    }

    /// task/0b53f757 fault: an occupant that takes the room DURING the copy — after the second
    /// look at the original path, while the source sits at its `.gc-aside-` name — is caught only
    /// by the occupancy census scoped to the aside path; the old `occupants(&r.path)` read the
    /// moved-from path and saw nothing. A child `sleep` is spawned with its cwd inside the aside
    /// room by the `BeforeAsideCheck` hook: the pass must refuse, restore the source in place,
    /// and leave the process alive.
    #[test]
    fn an_occupant_inside_the_aside_room_restores_the_source() {
        let _serial = HOOK_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let tag = format!("g5-workgc-xdevocc-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let Some((base, repo, state, room, _trash, settings)) = xdev_landed_fixture(&tag, "an_occupant_inside_the_aside_room_restores_the_source") else {
            return;
        };
        let lane_root = base.join("repo-wt");
        let child = std::sync::Arc::new(std::sync::Mutex::new(None::<std::process::Child>));
        let slot = child.clone();
        let firing = lane_root.clone();
        *COPY_HOOK.lock().unwrap() = Some(Box::new(move |point| {
            if let CopyPoint::BeforeAsideCheck(aside) = point {
                if aside.parent() == Some(firing.as_path())
                    && aside.file_name().is_some_and(|n| n.to_string_lossy().starts_with(".lane-a.gc-aside-"))
                {
                    if let Ok(c) = Command::new("sleep").arg("60").current_dir(&aside).spawn() {
                        *slot.lock().unwrap() = Some(c);
                    }
                }
            }
        }));
        let _guard = HookGuard;
        let got = pass_at(&state, &repo, &settings, true, now_unix()).expect("the pass runs");
        let lines: Vec<&str> = got["lines"].as_array().unwrap().iter().filter_map(|l| l.as_str()).collect();
        let text = lines.join("\n");
        assert_eq!(got["collected"].as_array().map(|a| a.len()), Some(0), "an occupied room must not collect: {text}");
        assert_eq!(got["failed"].as_u64(), Some(1), "the move must be refused by name: {text}");
        assert!(text.contains("occupied"), "the refusal must name the occupant: {text}");
        assert!(text.contains("restored"), "the refusal must restore the source: {text}");
        assert!(room.is_dir(), "the source was restored in place");
        assert!(room.join("a").is_file(), "the room's bytes are intact");
        assert!(
            fs::read_dir(&lane_root).unwrap().flatten().all(|e| {
                !e.file_name().to_string_lossy().starts_with(".lane-a.gc-aside-")
            }),
            "no .gc-aside residue may remain after the restore"
        );
        let mut c = child.lock().unwrap().take().expect("the hook must have spawned the occupant");
        assert!(c.try_wait().unwrap().is_none(), "the occupant process must still be alive");
        let _ = c.kill();
        let _ = c.wait();
        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(std::env::temp_dir().join(&tag));
    }

    #[test]
    fn clean_cache_skips_status_on_scan_invalidates_on_change_or_ttl_and_apply_verifies_live() {
        use std::fs::{File, FileTimes};
        use std::time::{SystemTime, UNIX_EPOCH};

        const TEST_DAY_S: i64 = 86_400;
        const TEST_LANDED_IDLE_S: i64 = 3_600;
        const TEST_AGE_DAYS: i64 = 2;
        const TEST_IDLE_DAYS: i64 = 3;
        const TEST_ABANDON_DAYS: i64 = 14;
        const TEST_PER_PASS: usize = 32;
        const TEST_STEP_S: i64 = 5;
        const TEST_INDEX_BUMP_S: i64 = 60;

        let _guard = cache::lock_cache_for_test();
        let dir = tmp("clean-cache").canonicalize().unwrap();
        let repo = dir.join("repo");
        let lane_root = dir.join("repo-wt");
        let state_root = dir.join("state");
        let trash = dir.join("trash");
        for d in [&repo, &lane_root, &state_root, &trash] {
            fs::create_dir_all(d).unwrap();
        }
        let git = |cwd: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let age = |room: &Path, at: i64| {
            let p = PathBuf::from(git(room, &["rev-parse", "--git-path", "logs/HEAD"]));
            let log = if p.is_absolute() { p } else { room.join(p) };
            if let Ok(bytes) = fs::read(&log) {
                let mut out = String::new();
                for line in String::from_utf8_lossy(&bytes).lines() {
                    let (h, m) = match line.split_once('\t') { Some((h, m)) => (h, Some(m)), None => (line, None) };
                    let parts: Vec<&str> = h.rsplitn(3, ' ').collect();
                    if parts.len() == 3 { out.push_str(&format!("{} {} {}", parts[2], at, parts[0])); } else { out.push_str(h); }
                    if let Some(m) = m { out.push('\t'); out.push_str(m); }
                    out.push('\n');
                }
                let _ = fs::write(&log, out);
            }
            let times = FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(at as u64));
            let _ = File::open(room).and_then(|f| f.set_times(times));
            for n in ["HEAD", "ORIG_HEAD", "FETCH_HEAD", "COMMIT_EDITMSG", "locked", "index", "logs/HEAD"] {
                let q = PathBuf::from(git(room, &["rev-parse", "--git-path", n]));
                let path = if q.is_absolute() { q } else { room.join(q) };
                if path.exists() { let _ = File::open(&path).and_then(|f| f.set_times(times)); }
            }
        };

        git(&repo, &["init", "-q", "-b", "main"]);
        fs::create_dir_all(repo.join("sub")).unwrap();
        fs::write(repo.join("sub/nested.txt"), "clean\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        let aged = now - TEST_AGE_DAYS * TEST_DAY_S;

        let clean_a = lane_root.join("clean-a");
        git(&repo, &["worktree", "add", "-q", clean_a.to_str().unwrap(), "-b", "lane/clean-a"]);
        age(&clean_a, aged);
        let (admin_a, common) = fleetd_infra::revlist_cache::gitdirs_no_spawn(&clean_a).unwrap();

        fs::write(
            state_root.join("settings.json"),
            json!({
                "work.gc_trash_dir": trash.to_string_lossy(),
                "work.gc_per_pass": TEST_PER_PASS,
                "work.gc_landed_idle_s": TEST_LANDED_IDLE_S,
                "work.gc_idle_s": TEST_IDLE_DAYS * TEST_DAY_S,
                "work.reap.abandon_days": TEST_ABANDON_DAYS,
                "trash.mount_dir": "",
            })
            .to_string(),
        )
        .unwrap();
        let settings = Settings::load(&state_root).unwrap();

        // 1. Cold pass runs live `git status` and populates the clean cache.
        cache::evict_root_for_test(&dir);
        let p1 = pass_at(&state_root, &repo, &settings, false, now).unwrap();
        assert_eq!(p1["would"].as_array().map(Vec::len), Some(1), "cold clean room named: {p1}");
        assert!(p1["git_calls"].as_u64().unwrap_or(0) > 0, "cold pass must run live git: {p1}");

        // 2. Warm second pass over unchanged clean worktree hits clean cache (0 git calls).
        let p2 = pass_at(&state_root, &repo, &settings, false, now + TEST_STEP_S).unwrap();
        assert_eq!(p2["would"].as_array().map(Vec::len), Some(1), "warm clean room still named: {p2}");
        assert_eq!(p2["git_calls"], 0, "warm clean pass must spawn 0 git calls: {p2}");

        // 3. Top-level directory change invalidates clean cache and re-runs `git status`.
        fs::write(clean_a.join("untracked.txt"), "dirty\n").unwrap();
        let p3 = pass_at(&state_root, &repo, &settings, false, now + 2 * TEST_STEP_S).unwrap();
        assert_eq!(p3["kept"]["dirty"], 1, "top-level dir edit must invalidate clean cache: {p3}");
        assert_eq!(p3["would"].as_array().map(Vec::len), Some(0));
        assert!(p3["git_calls"].as_u64().unwrap_or(0) > 0, "invalidated pass must re-run git status: {p3}");

        // Clean up and re-warm clean cache.
        fs::remove_file(clean_a.join("untracked.txt")).unwrap();
        age(&clean_a, aged);
        let p4 = pass_at(&state_root, &repo, &settings, false, now + 3 * TEST_STEP_S).unwrap();
        assert_eq!(p4["would"].as_array().map(Vec::len), Some(1));

        // 4. Touching git index invalidates clean cache and re-runs `git status`.
        let bumped = FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs((aged + TEST_INDEX_BUMP_S) as u64));
        File::open(admin_a.join("index")).unwrap().set_times(bumped).unwrap();
        let p5 = pass_at(&state_root, &repo, &settings, false, now + 4 * TEST_STEP_S).unwrap();
        assert_eq!(p5["would"].as_array().map(Vec::len), Some(1));
        assert!(p5["git_calls"].as_u64().unwrap_or(0) > 0, "index touch must invalidate clean cache: {p5}");

        // 5. Expiring CLEAN_CACHE_TTL_S invalidates clean cache and re-runs `git status`.
        let after_ttl = now + 4 * TEST_STEP_S + cache::CLEAN_CACHE_TTL_S;
        let p6 = pass_at(&state_root, &repo, &settings, false, after_ttl).unwrap();
        assert_eq!(p6["would"].as_array().map(Vec::len), Some(1));
        assert!(p6["git_calls"].as_u64().unwrap_or(0) > 0, "TTL expiry must invalidate clean cache: {p6}");

        // Refreshed clean entry hits again immediately after re-check.
        let p7 = pass_at(&state_root, &repo, &settings, false, after_ttl + TEST_STEP_S).unwrap();
        assert_eq!(p7["git_calls"], 0, "refreshed clean entry must hit with 0 git calls: {p7}");

        // 6. CRITICAL SAFETY INVARIANT: nested tracked file edit does NOT bump root dir/index/HEAD,
        // so the scan clean cache is warm/stale, yet destructive `apply = true` MUST run live
        // `git status` via `verdict_for_live`, refuse removal, preserve the edit, and evict clean.
        fs::write(clean_a.join("sub/nested.txt"), "uncommitted nested edit\n").unwrap();
        let apply_at = after_ttl + 2 * TEST_STEP_S;
        assert!(
            cache::is_clean_cached(&clean_a, &admin_a, &common, apply_at, settings.board.kept_bytes),
            "precondition: scan clean cache is stale for nested in-place edit within TTL"
        );
        let p8 = pass_at(&state_root, &repo, &settings, true, apply_at).unwrap();
        assert_eq!(
            p8["collected"].as_array().map(Vec::len),
            Some(0),
            "destructive apply must never collect a dirty room from stale clean cache: {p8}"
        );
        assert!(clean_a.is_dir(), "dirty worktree must remain in place");
        assert_eq!(
            fs::read_to_string(clean_a.join("sub/nested.txt")).unwrap(),
            "uncommitted nested edit\n",
            "uncommitted nested edit must survive untouched"
        );
        let trash_entries = fs::read_dir(&trash).map(|rd| rd.flatten().count()).unwrap_or(0);
        assert_eq!(trash_entries, 0, "refused apply must leave trash empty");
        assert!(
            !cache::is_clean_cached(&clean_a, &admin_a, &common, apply_at, settings.board.kept_bytes),
            "live dirty recheck must evict stale clean cache entry"
        );

        let p9 = pass_at(&state_root, &repo, &settings, false, apply_at + TEST_STEP_S).unwrap();
        assert_eq!(p9["kept"]["dirty"], 1, "next scan must observe dirty after eviction: {p9}");
        assert_eq!(p9["would"].as_array().map(Vec::len), Some(0));

        cache::evict_root_for_test(&dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workgc_survives_branch_config_and_packed_refs_churn_hourly_and_shallow_skips_status() {
        use std::fs::{File, FileTimes};
        use std::process::Command;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        const WORKTREE_COUNT: usize = 12;
        const HOURLY_PASS_S: i64 = 3_600;
        const TEST_DAY_S: i64 = 86_400;
        const TEST_AGE_DAYS: i64 = 3;

        let _guard = cache::lock_cache_for_test();
        let dir = std::env::temp_dir().join(format!(
            "workgc-part13i-churn-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let repo = dir.join("repo");
        let lane_root = dir.join("repo-wt");
        let state_root = dir.join("state");
        let trash = dir.join("trash");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&lane_root).unwrap();
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&trash).unwrap();
        let dir = fs::canonicalize(&dir).unwrap();
        let repo = dir.join("repo");
        let lane_root = dir.join("repo-wt");
        let state_root = dir.join("state");
        let trash = dir.join("trash");

        let git = |cwd: &Path, args: &[&str]| -> String {
            let out = Command::new("git")
                .args(args)
                .current_dir(cwd)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .expect("git runs");
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let age = |room: &Path, at: i64| {
            let p = PathBuf::from(git(room, &["rev-parse", "--git-path", "logs/HEAD"]));
            let log = if p.is_absolute() { p } else { room.join(p) };
            if let Ok(bytes) = fs::read(&log) {
                let mut out = String::new();
                for line in String::from_utf8_lossy(&bytes).lines() {
                    let (h, m) = match line.split_once('\t') { Some((h, m)) => (h, Some(m)), None => (line, None) };
                    let parts: Vec<&str> = h.rsplitn(3, ' ').collect();
                    if parts.len() == 3 { out.push_str(&format!("{} {} {}", parts[2], at, parts[0])); } else { out.push_str(h); }
                    if let Some(m) = m { out.push('\t'); out.push_str(m); }
                    out.push('\n');
                }
                let _ = fs::write(&log, out);
            }
            let times = FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(at as u64));
            let _ = File::open(room).and_then(|f| f.set_times(times));
            for n in ["HEAD", "ORIG_HEAD", "FETCH_HEAD", "COMMIT_EDITMSG", "locked", "index", "logs/HEAD"] {
                let q = PathBuf::from(git(room, &["rev-parse", "--git-path", n]));
                let path = if q.is_absolute() { q } else { room.join(q) };
                if path.exists() { let _ = File::open(&path).and_then(|f| f.set_times(times)); }
            }
        };

        git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("base.txt"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "base"]);
        // A branch whose name contains "includes" must not defeat config_fast_checks.
        git(&repo, &["config", "branch.lane/docs-includes-test.remote", "origin"]);

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        let aged = now - TEST_AGE_DAYS * TEST_DAY_S;
        let mut wts = Vec::new();
        for i in 0..WORKTREE_COUNT {
            let wt = lane_root.join(format!("wt-{i:02}"));
            let br = format!("lane/wt-{i:02}");
            git(&repo, &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", &br]);
            if i % 2 == 0 {
                fs::write(wt.join("dirty.txt"), format!("dirty-{i}\n")).unwrap();
            }
            age(&wt, aged);
            wts.push(wt);
        }
        // Pack all refs so every worktree's HEAD resolves through packed-refs (like live hub repos).
        git(&repo, &["pack-refs", "--all"]);

        fs::write(
            state_root.join("settings.json"),
            json!({
                "work.gc_trash_dir": trash.to_string_lossy(),
                "work.gc_per_pass": 64,
                "work.gc_landed_idle_s": 60,
                "work.gc_idle_s": 60,
                "work.reap.abandon_days": 3,
                "trash.mount_dir": "",
            })
            .to_string(),
        )
        .unwrap();
        let settings = Settings::load(&state_root).unwrap();

        // 1. Cold pass populates cache across all 12 dirty+clean packed-ref worktrees.
        cache::evict_root_for_test(&dir);
        let p1 = pass_at(&state_root, &repo, &settings, false, now).unwrap();
        let cold_git = p1["git_calls"].as_u64().unwrap();
        assert!(cold_git >= WORKTREE_COUNT as u64, "cold pass must run git status per worktree: {p1}");
        assert_eq!(p1["kept"]["dirty"], WORKTREE_COUNT / 2);
        assert_eq!(p1["would"].as_array().map(Vec::len), Some(WORKTREE_COUNT / 2));

        // 2. Simulate 1 hour of hub churn: add unrelated [branch "..."] config entries + unrelated
        // tag packed into packed-refs, then run the next hourly scheduled pass (+3600s).
        for j in 0..5 {
            git(&repo, &["config", &format!("branch.lane/churn-{j}.remote"), "origin"]);
        }
        git(&repo, &["tag", "unrelated-pack-bump"]);
        git(&repo, &["pack-refs"]);

        let p2 = pass_at(&state_root, &repo, &settings, false, now + HOURLY_PASS_S).unwrap();
        let warm_git = p2["git_calls"].as_u64().unwrap();
        assert_eq!(p2["kept"]["dirty"], WORKTREE_COUNT / 2, "parity on dirty kept: {p2}");
        assert_eq!(p2["would"].as_array().map(Vec::len), Some(WORKTREE_COUNT / 2), "parity on clean would: {p2}");
        assert!(
            warm_git == 0 || cold_git >= warm_git * 10,
            "hourly pass after unrelated branch-config + packed-refs churn must cut git calls >10x: cold={cold_git} warm={warm_git} ({p2})"
        );

        // 3. Real [core] config mutation must invalidate immediately.
        git(&repo, &["config", "core.autocrlf", "true"]);
        let p3 = pass_at(&state_root, &repo, &settings, false, now + HOURLY_PASS_S + 10).unwrap();
        assert!(
            p3["git_calls"].as_u64().unwrap() >= WORKTREE_COUNT as u64,
            "real [core] config edit must invalidate status cache: {p3}"
        );
        git(&repo, &["config", "--unset", "core.autocrlf"]);

        // 4. Moving one packed worktree's branch OID in packed-refs invalidates that worktree
        // immediately while leaving sibling packed worktrees warm.
        let wt0_tip = git(&repo, &["rev-parse", "HEAD"]);
        let new_commit = git(&repo, &["commit-tree", &format!("{wt0_tip}^{{tree}}"), "-p", &wt0_tip, "-m", "advance"]);
        let p4_warm = pass_at(&state_root, &repo, &settings, false, now + HOURLY_PASS_S + 20).unwrap();
        assert_eq!(p4_warm["kept"]["dirty"], WORKTREE_COUNT / 2);
        let (admin0, common0) = fleetd_infra::revlist_cache::gitdirs_no_spawn(&wts[0]).unwrap();
        let (admin2, common2) = fleetd_infra::revlist_cache::gitdirs_no_spawn(&wts[2]).unwrap();
        assert!(cache::is_dirty_cached(&wts[0], &admin0, &common0, settings.board.kept_bytes));
        assert!(cache::is_dirty_cached(&wts[2], &admin2, &common2, settings.board.kept_bytes));
        git(&repo, &["update-ref", "refs/heads/lane/wt-00", &new_commit]);
        git(&repo, &["pack-refs", "--all"]);
        assert!(
            !cache::is_dirty_cached(&wts[0], &admin0, &common0, settings.board.kept_bytes),
            "moving wt-00's packed ref OID must invalidate wt-00 immediately"
        );
        assert!(
            cache::is_dirty_cached(&wts[2], &admin2, &common2, settings.board.kept_bytes),
            "sibling packed worktree wt-02 must stay warm across wt-00 packed-ref move"
        );
        // Remove dirty.txt from wt-00 too and confirm the next pass immediately sees it is no longer dirty.
        fs::remove_file(wts[0].join("dirty.txt")).unwrap();
        let p5 = pass_at(&state_root, &repo, &settings, false, now + HOURLY_PASS_S + 30).unwrap();
        assert_eq!(p5["kept"]["dirty"], WORKTREE_COUNT / 2 - 1, "cleaned wt-00 must no longer report dirty: {p5}");

        // 5. Shallow repository skips live `git status` for all clean candidates with exact Keep parity.
        let shallow_dir = dir.join("shallow-repo");
        let shallow_wt_root = dir.join("shallow-repo-wt");
        fs::create_dir_all(&shallow_dir).unwrap();
        fs::create_dir_all(&shallow_wt_root).unwrap();
        git(&shallow_dir, &["init", "-q", "-b", "main"]);
        fs::write(shallow_dir.join("a.txt"), "a\n").unwrap();
        git(&shallow_dir, &["add", "."]);
        git(&shallow_dir, &["commit", "-qm", "base"]);
        let shallow_tip = git(&shallow_dir, &["rev-parse", "HEAD"]);
        fs::write(shallow_dir.join(".git/shallow"), format!("{shallow_tip}\n")).unwrap();
        for i in 0..WORKTREE_COUNT {
            let wt = shallow_wt_root.join(format!("sw-{i:02}"));
            git(&shallow_dir, &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", &format!("lane/sw-{i:02}")]);
            age(&wt, aged);
        }
        cache::evict_root_for_test(&shallow_dir);
        let ps = pass_at(&state_root, &shallow_dir, &settings, false, now).unwrap();
        assert_eq!(ps["would"].as_array().map(Vec::len), Some(0), "shallow repo must collect nothing: {ps}");
        assert!(
            ps["git_calls"].as_u64().unwrap() < WORKTREE_COUNT as u64 / 2,
            "shallow repo must skip per-worktree git status calls: {ps}"
        );
        assert!(
            ps["lines"].as_array().unwrap().iter().filter(|l| l.as_str().is_some_and(|s| s.contains("its repository is shallow"))).count() == WORKTREE_COUNT,
            "all {WORKTREE_COUNT} clean rooms in shallow repo must report shallow Keep reason: {ps}"
        );

        cache::evict_root_for_test(&dir);
        let _ = fs::remove_dir_all(&dir);
    }
}
