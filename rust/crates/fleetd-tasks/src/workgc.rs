//! Per-mount trash (`gcmounts`, `trash.mount_dir`, copy-out fstypes `tmpfs`/`ramfs`) moves a victim on another mount into
//! `<victim mount top>/<trash.mount_dir>` via rename when that is safe and writable; when the configured trash is the
//! destination and still sits on another mount (a `/tmp` room, whose memory fstype copies out), the
//! move falls back to a verified copy-then-remove on EXDEV rather than failing. Each per-mount trash is registered in
//! `<configured trash>/.fleet-mount-trashes`, and the configured trash stands when the mount top is unwritable
//! or the mount table is unreadable.
//!
//! `work.gc_lane_root_extras` remains unported here.


#[path = "workgc_cache.rs"]
mod cache;
#[path = "workgc_names.rs"]
mod names;
#[path = "workgc_pins.rs"]
mod pins;
#[path = "workgc_units.rs"]
mod units;
#[path = "workgc_judge.rs"]
pub(crate) mod judge;

use crate::custody::{Book, Grants};
use crate::workgc_rotation::{run_rotation_pass, CandidateRoom, REAP_PER_PASS_KEY};
use crate::git::{Git, How, Ran};
use crate::gitread::reflog_header;
use crate::gitread::oid;
use crate::settings::Settings;
use crate::work::{on_remote, Asked, OnRemote};
use fleetd_infra::gcmounts::{self, create_dir_0700, trash_base, MOUNT_REGISTRY};
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub use judge::step::{pass, pass_at, pass_in_step, trash_root, trash_bound_with};
pub(crate) use judge::step::{record_aside, shelf_of, trash_entries, with_mountinfo};
pub use judge::{bind_land_reader, land_doc_for, room_is_dirty};
pub(crate) use judge::{land_of, release_kind};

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
    /// One room somebody named (`fab work gc --room`): judged alone, by every check a whole pass makes, and nothing else
    /// of the repository is moved, retired or pushed.
    pub only: Option<PathBuf>,
    unit_holds: Option<Result<units::Holds, String>>,
    grants: Option<Option<Grants>>,
}

impl TrashPlan {
    /// A pass over this one room.
    pub fn of_one(room: PathBuf) -> TrashPlan {
        TrashPlan { only: Some(room), ..TrashPlan::default() }
    }

    pub fn bound_with(&self, settings: &Settings, opts: &TrashBoundOpts) -> Result<Value, String> {
        trash_bound_with(settings, &self.sources, opts)
    }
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

const MOVES_LEDGER: &str = "gc-moves.jsonl";

/// The moves ledger's canonical path under `<state root>/.state/gc-moves.jsonl`
/// (matching `gc_disk::moves_ledger`).
fn moves_ledger_path(state_root: &Path) -> PathBuf {
    state_root.join(".state").join(MOVES_LEDGER)
}

/// Append this pass's removal of `path` to the moves ledger. The row carries the occupancy answer at
/// removal (`clean`: the fresh look read the room before the move, and a held or unread room is kept
/// instead), the pass's own COLLECT line, and the room's verdict reason. A ledger that will not open is
/// answered as a line of its own: a removal the record cannot prove is a removal nobody can count.
/// Returns the failure's words, or None when the row is written.
// writes: fleet's own
fn ledger_row(ledger: &Path, path: &Path, line: &str, now_s: i64) -> Option<String> {
    use std::os::unix::fs::OpenOptionsExt;
    let row = json!({"v": 1, "at": now_s, "owner": "fleet", "mover": "gc:work", "path": path.display().to_string(),
        "why": line, "occupancy": "clean (the fresh occupancy look read the room before the move)"});
    let mut line_text = row.to_string();
    line_text.push('\n');
    let opened = (|| -> io::Result<()> {
        if let Some(dir) = ledger.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir)?;
        }
        let mut options = OpenOptions::new();
        options.append(true).create(true).mode(0o600);
        // A link in the ledger's place is refused, never written through (the disk mover's own rule).
        let mut file = fleetd_infra::fs::open_no_follow(ledger, &mut options, false)?;
        file.write_all(line_text.as_bytes())?;
        file.sync_all()
    })();
    opened.map_err(|e| format!("the moves ledger {} will not take the row for {} ({})", ledger.display(), path.display(), e)).err()
}

/// The occupancy half of the fresh safety check, answered at whatever path the room currently
/// answers to: the original path while the source sits there, the `.gc-aside-` path after the
/// rename — a seat's cwd moves with the rename, so only the aside path still names it
/// (task/0b53f757).
fn occupants_keep(path: &Path) -> Result<(), String> {
    match crate::retire::occupants(path) {
        Ok(None) => Ok(()),
        Ok(Some(why)) => Err(format!("fresh safety check says KEEP: {why}")),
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

/// The word a landed lane room's verdict opens with when its HEAD reflog also names commits only the room holds (an amend, a reset before the land).
const PINNED: &str = "clean, recorded landed on ";

/// The word an abandoned room's verdict opens with when it names commits no branch, trunk or remote holds (a detached HEAD, an amend, a reset before the push).
const ABANDONED_PINS: &str = "abandoned: clean, commits only it names are pinned under work.gc_rescue_namespace at removal";

/// The word an abandoned room's verdict opens with when a LOCAL BRANCH still names its commits: the removal takes the
/// checkout and leaves the name, so the branch is NOT ended and the names pass takes nothing on its account.
const ABANDONED_BRANCH: &str = "abandoned: unpushed commits a local branch keeps, clean";

/// Which pin a verdict's words promise: none, a landed lane's reflog commits, or an abandoned room's own commits.
pub(crate) fn pin_word(why: &str) -> u8 { if why.starts_with(PINNED) { 1 } else if why.starts_with(ABANDONED_PINS) { 2 } else { 0 } }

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
        format!("{ABANDONED_BRANCH}, idle {secs}s")
    };
    if report { format!("{what} (work.reap.enabled=report: named, not moved)") } else { what }
}

/// By lane, the tips its author handed in that are on main. No folder of logs, or one that does not read, names none, so no
/// room is judged landed by it.
pub type Landed = HashMap<String, BTreeSet<String>>;

/// What the landing logs answer a pass, read off the disk once for what was written since the last look.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct LandDoc {
    /// `lane/*` branches.
    pub lanes: Landed,
    /// Who landed each branch last.
    pub seats: HashMap<String, String>,
    /// Handed in, and not answered yet.
    pub waits: BTreeSet<String>,
    /// Landed and taken out of main again: main holds the commit and not what it changed.
    pub out: BTreeSet<String>,
    /// By the tip handed in: what `fleet lanes blame` says of its landing.
    pub rows: HashMap<String, LandRow>,
    /// True when a configured land record could not be read (unbound reader or log read fault).
    /// Callers fail closed: `lane_bound` keeps rooms for `work.gc_idle_s` (never shortening to
    /// `work.gc_landed_idle_s` or the 6h reap bound), and `recorded_lane` never falls back to trash.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unreadable: bool,
}

/// One landing, as `fleet lanes blame` prints it. Thousands are held, so the names many landings share are held once.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct LandRow {
    pub project: std::sync::Arc<str>,
    pub lane: std::sync::Arc<str>,
    pub seat: std::sync::Arc<str>,
    /// The commit main took.
    pub commit: Box<str>,
    pub at: Box<str>,
    /// The commit that took it out of main again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dangers: Vec<Box<str>>,
}

impl LandDoc {
    /// Fail-closed marker returned when a configured land record is unreadable or unbound.
    pub fn unreadable() -> Self {
        Self { unreadable: true, ..Self::default() }
    }
}

/// The land record's read: the [`LandDoc`] of one record folder (`work.gc_land_record`'s), bound by the front's
/// composition — this crate may not depend on fleetd-land, whose `lands::Every` parses the logs.
pub type LandReader = std::sync::Arc<dyn Fn(&Path) -> std::sync::Arc<LandDoc> + Send + Sync>;

/// Whether the room's HEAD reflog says `tip` was made in it: a commit, an amend, a true merge, a picked or rebased commit,
/// and not a later reset/checkout back to an earlier commit after making unpushed work. No reflog, no proof.
pub(super) fn made_here(admin: &Path, tip: &str, settings: &Settings) -> bool {
    crate::retire::read_small(&admin.join("logs/HEAD"), settings.retire.output_bytes, true)
        .is_ok_and(|log| made_at(&log, tip).is_some())
}

/// When the room of this HEAD reflog last came to stand on `tip` by making it; None when it only reached it, or never did.
fn made_at(log: &[u8], tip: &str) -> Option<i64> {
    // Check the most recent transition INTO `tip` (skipping trailing no-op lines like `rebase (finish)` where old == new).
    let text = String::from_utf8_lossy(log);
    let line = text.lines().rev().find(|line| {
        let Some((head, _)) = line.split_once('\t') else { return false };
        let mut parts = head.split(' ');
        let (old, new) = (parts.next(), parts.next());
        new == Some(tip) && old != Some(tip)
    })?;
    let (head, said) = line.split_once('\t')?;
    let said = said.to_ascii_lowercase();
    let made = !said.contains("fast-forward")
        && (["commit:", "commit (", "cherry-pick:", "revert:"].iter().any(|w| said.starts_with(w))
            || (said.starts_with("merge ") && said.contains("merge made by"))
            || ["rebase (pick)", "rebase (reword)", "rebase (squash)", "rebase (fixup)", "rebase (continue)"].iter().any(|w| said.starts_with(w)));
    if made { reflog_time(head) } else { None }
}

/// The unix time of a reflog line, read from its part before the tab.
fn reflog_time(head: &str) -> Option<i64> { head.rsplit(' ').nth(1)?.parse().ok() }

/// The lease a landing ended: its resource and its row in the book.
type Ended = (String, crate::custody::Grant);

/// Whether the land record names `tip` as this lane's landing: the record's own word, not the absence of one.
fn names_the_landing(logs: &LandDoc, branch: &str, tip: &str) -> bool {
    logs.lanes.get(branch).is_some_and(|tips| tips.contains(tip))
}

/// Take from the book the lease a landing ended, now that its room is gone. A row that changed since, or a room somebody
/// opened again, keeps its lease.
fn drop_ended(state_root: &Path, settings: &Settings, room: &Path, (res, grant): &Ended) -> Result<(), String> {
    Book::open(state_root, settings).change(|g: &mut Grants| {
        let same = crate::gone::went(room) && g.live(res) == Some(grant);
        if same { g.rows.remove(res); }
        Ok::<((), bool), String>(((), same))
    })
}

/// How long a clean room waits before the pass takes it, the setting that chose it, and an optional
/// fail-closed reason explaining why the longer bound was chosen (e.g. an unreadable landing record).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IdleBound {
    secs: i64,
    key: &'static str,
    note: Option<&'static str>,
}

impl IdleBound {
    const fn of(secs: i64, key: &'static str) -> Self {
        Self { secs, key, note: None }
    }

    fn keep_why(self, moved_s: i64) -> String {
        match self.note {
            Some(note) => format!("moved {moved_s}s ago, inside {} ({}s): {note}", self.key, self.secs),
            None => format!("moved {moved_s}s ago, inside {} ({}s)", self.key, self.secs),
        }
    }
}

/// How long a clean room elsewhere, admitted by its branch kind, sits unmoved before the pass takes it, and the bound's name.
fn kind_bound(root: &Path, room: &Path, settings: &Settings) -> IdleBound {
    if crate::retire::harness_room(root, room) {
        return IdleBound::of(crate::retire::HARNESS_IDLE_S, "a subagent room's day (retire::HARNESS_IDLE_S)");
    }
    IdleBound::of(i64::try_from(settings.reap_min_idle_h).unwrap_or(i64::MAX).saturating_mul(3_600), "6h reap idle bound")
}

/// The same for a lane-root room. One whose HEAD the trunk holds waits `work.gc_landed_idle_s` whatever its branch,
/// a reviewer's detached HEAD like a lane: landed is landed, and the hour only outlasts a pause between two
/// commands. One whose HEAD was handed in and has no answer yet waits 6h, never longer than `work.gc_idle_s`; any
/// other pushed room waits `work.gc_idle_s`: one that a log calls landed while the trunk does not hold its HEAD,
/// for the removal would refuse it on every pass, and one whose change was taken out of main again, for its author
/// mends it there.
fn lane_bound(landed: bool, tip: &str, logs: &LandDoc, settings: &Settings) -> IdleBound {
    // An unreadable land record cannot prove a landed tip was not taken out (`out`) or that a waiting
    // tip was not refused (`waits`), so fail closed to the full `work.gc_idle_s` bound.
    if logs.unreadable {
        return IdleBound {
            secs: settings.gc_idle_s,
            key: "work.gc_idle_s",
            note: Some("the landing record does not read"),
        };
    }
    let short = i64::try_from(settings.reap_min_idle_h).unwrap_or(i64::MAX).saturating_mul(3_600);
    if landed && !logs.out.contains(tip) {
        IdleBound::of(settings.gc_landed_idle_s, "work.gc_landed_idle_s")
    } else if short < settings.gc_idle_s && logs.waits.contains(tip) {
        IdleBound::of(short, "6h reap idle bound")
    } else {
        IdleBound::of(settings.gc_idle_s, "work.gc_idle_s")
    }
}

/// How long a room with commits no remote holds waits, and the bound's name.
fn abandon_window(work_held: bool, abandon_s: i64, settings: &Settings) -> (i64, &'static str) {
    if work_held && settings.gc_idle_s < abandon_s { (settings.gc_idle_s, "work.gc_idle_s") } else { (abandon_s, "work.reap.abandon_days") }
}

/// A standing reason a finished room stays, which no later pass changes by itself: work or files only the room
/// holds, content git does not carry, or a program at work in it.
fn standing(keep: &crate::retire::Keep) -> bool {
    matches!(keep.code(), "nested-material" | "ignored-keepsake" | "dirty" | "live-work" | "admin-material")
}

/// The rename-aside sibling of `src`: same directory, hence the same mount, under a `.gc-aside-`
/// name no room uses, unique per move by pid and nanos.
fn aside_path(src: &Path) -> PathBuf {
    let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "room".to_owned());
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    src.with_file_name(format!(".{name}.gc-aside-{}-{nanos}", std::process::id()))
}

/// Drop a destination a failed copy or compare left behind; the source is never touched here.
// writes: fleet's own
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

/// One armed hook at a time: tests that set `COPY_HOOK` hold this for their whole run, so a
/// parallel test's guard cannot clear or replace the hook mid-move. The hook itself is still
/// path-checked, so other tests' moves firing `copy_hook` are no-ops.
#[cfg(test)]
static HOOK_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Depth-first copy of one tree for the EXDEV fallback: symlinks recreated, never followed,
/// and every entry's io result propagates so a partial copy is an error, not a truncation.
// writes: ~/.trash, for retired lanes; asked fab work gc --apply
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

/// Whether the work pass's own kept answers prove `room` clean within their TTL. The same read as [`room_is_dirty`],
/// for a room that is not being moved: the scan path's clean cache, never a live status.
pub fn room_is_clean(room: &Path, admin_dir: &Path, common: &Path, now_s: i64, kept_bytes: usize) -> bool {
    cache::is_clean_cached(room, admin_dir, common, now_s, kept_bytes)
}

pub fn tree_stats(path: &Path) -> (u64, u64) {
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

/// Counted git runner for one `work-gc` pass, passing `QUIET_GIT` flags so git never runs background maintenance or index preload threads.
pub(crate) struct GcGit<'a> {
    pub(crate) git: &'a Git,
    pub(crate) calls: Cell<u64>,
}

impl<'a> GcGit<'a> {
    pub(crate) fn new(git: &'a Git) -> Self {
        Self { git, calls: Cell::new(0) }
    }

    pub(crate) fn call(&self, cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Ran {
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

    pub(crate) fn call_bytes(&self, cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> (i32, Vec<u8>, String) {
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
        self.git.call_bytes(cwd, &cmd, How {
            stdin, raw: true, read: true, unset: UNSET,
            env: &[("GIT_GRAFT_FILE", "/dev/null"), ("GIT_NO_LAZY_FETCH", "1")],
        })
    }

    pub(crate) fn call_with_index(&self, cwd: &Path, index: &Path, args: &[&str], stdin: Option<&[u8]>) -> Ran {
        const UNSET: &[&str] = &[
            "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY",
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
        let idx = index.to_string_lossy();
        self.git.call(cwd, &cmd, How {
            stdin, raw: true, read: false, unset: UNSET,
            env: &[
                ("GIT_GRAFT_FILE", "/dev/null"),
                ("GIT_NO_LAZY_FETCH", "1"),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
                ("GIT_INDEX_FILE", idx.as_ref()),
                ("GIT_AUTHOR_NAME", "fleet-gc-rescue"),
                ("GIT_AUTHOR_EMAIL", "fleet-gc-rescue@local"),
                ("GIT_COMMITTER_NAME", "fleet-gc-rescue"),
                ("GIT_COMMITTER_EMAIL", "fleet-gc-rescue@local"),
            ],
        })
    }
}

/// The trunk's own ignore rules now (`retire::trunk_ignores`), nothing where they do not read.
fn trunk_ignores(gc: &GcGit, root: &Path) -> (String, Vec<String>) {
    let ran = gc.call(root, &["cat-file", "--batch"], Some(crate::retire::TRUNK_IGNORES_ASK.as_bytes()));
    ran.ok().then(|| crate::retire::trunk_ignores(&ran.out)).flatten().unwrap_or_default()
}

/// Whether a room's `git status --porcelain` tells of work: any change to a file git holds, or a file neither the room's own
/// ignore rules nor the trunk's of today name. What an ignore rule names is the trash release's to judge.
fn uncommitted(gc: &GcGit, room: &Path, status: &str, trunk: impl FnOnce() -> Vec<String>) -> bool {
    if status.trim().is_empty() {
        return false;
    }
    if !status.lines().all(|l| l.starts_with("?? ")) {
        return true;
    }
    let trunk = trunk();
    if trunk.is_empty() {
        return true;
    }
    let args: Vec<&str> = ["ls-files", "--others", "--exclude-standard"].into_iter().chain(trunk.iter().map(String::as_str)).collect();
    let ran = gc.call(room, &args, None);
    !ran.ok() || !ran.err.is_empty() || !ran.out.is_empty()
}

/// Whether the checkout of this room broke off before git wrote its index: there is none, and git's lock for it is
/// empty and has been for a day. Its files are part of its HEAD and no work; without an index git reads each as
/// deleted, so the pass called such a room uncommitted work for good.
fn broke_off(admin: &Path, now_s: i64) -> bool {
    let lock = admin.join("index.lock");
    fs::symlink_metadata(admin.join("index")).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        && fs::symlink_metadata(&lock).is_ok_and(|m| m.is_file() && m.len() == 0)
        && mtime_secs(&lock).is_some_and(|at| now_s.saturating_sub(at) > STANDING_S)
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

fn lease_keep(room: &Path, branch: Option<&str>, root: &Path, grants: Option<&Grants>) -> Option<&'static str> {
    let lane = room.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    // A room elsewhere (a subagent's, a scratch checkout) can hold a claimed lane under another folder name.
    let named = branch.and_then(|b| b.strip_prefix("lane/"));
    let token = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match grants {
        None => Some("the lease book did not read, so whether a lease holds it is UNKNOWN"),
        Some(g) if std::iter::once(lane.as_str()).chain(named).any(|l| g.live(&format!("worktree:{token}:{l}")).is_some()) => Some("under a live lease"),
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
    // Same marker set as `board::OP_MARKERS` and `retire::snapshot` (including `sequencer`), so
    // `plan()` never hands an in-flight room to `remove_landed()` to fail on every pass.
    // No REBASE_HEAD: git leaves it behind a finished rebase, whose own state is rebase-merge or rebase-apply.
    crate::board::OP_MARKERS.iter().find(|(m, _)| fs::symlink_metadata(admin.join(m)).is_ok()).map(|(m, _)| *m)
}

/// A claim-less detached room's own clock: the newest mtime among the room's top directory, the regular files directly
/// beneath it, and the `index` beside its registry record, with the newest of the three named.
///
/// Gated: `work.reap.touch_idle_s` 0 reads no touch clock, and the caller asks only for a `Scope::Kind` room whose HEAD
/// is a bare OID ([`admin_branch`] answers `detached`) and no other room lifecycle owns it. A lane room's bound and the
/// lane-push age gate ([`crate::workgc_names`]) are untouched by this arm.
fn touch_keep(room: &Path, admin: &Path, settings: &Settings, now_s: i64) -> Option<String> {
    let bound = settings.gc_touch_idle_s;
    if bound <= 0 {
        return None;
    }
    const TOUCH_KEY: &str = "work.reap.touch_idle_s";
    // The room's own top directory: writing a file into it re-stamps it.
    let mut newest = mtime_secs(room).map(|t| (t, room.to_path_buf()));
    // The regular files directly beneath it, without following a link and without opening one (fs::regular_files).
    if let Ok(files) = fleetd_infra::fs::regular_files(room) {
        for f in files {
            if let Some(t) = mtime_secs(&f) {
                newest = Some(newest.map_or((t, f.clone()), |(n, _)| if t > n { (t, f.clone()) } else { (n, f) }));
            }
        }
    }
    // The index beside the registry record: git's own last write to this worktree's staging.
    if let Some(t) = mtime_secs(&admin.join("index")) {
        newest = Some(newest.map_or((t, PathBuf::from("index")), |(n, w)| if t > n { (t, PathBuf::from("index")) } else { (n, w) }));
    }
    let (moved_at, what) = newest?;
    let moved_s = now_s.saturating_sub(moved_at);
    if moved_s < bound {
        let name = what.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| what.to_string_lossy().into_owned());
        // What else moved, so a reader knows which clock held: the room's own directory and the index when neither is the
        // newest. `name` is the newest; these are the rest.
        let dir = mtime_secs(room).filter(|t| *t != moved_at).map(|_| "the room's directory");
        let index = mtime_secs(&admin.join("index")).filter(|t| *t != moved_at).map(|_| "index");
        let also = [dir, index].into_iter().flatten().collect::<Vec<_>>().join(" and ");
        let also = if also.is_empty() { String::new() } else { format!(", and {also} too") };
        return Some(format!(
            "touched {name} {moved_s}s ago{also}, inside {} ({}s): a claim-less detached room somebody worked in stays",
            TOUCH_KEY, bound
        ));
    }
    None
}

/// A room whose lane landed is a copy of what the trunk holds; one still here this long after it last moved is standing.
const STANDING_S: i64 = 86_400;

/// The plan's rooms, and which kind-admitted rooms this pass read with `git status` (the rotation's window).
struct Plan {
    rooms: Vec<Room>,
    judged: Vec<String>,
    max_deferred: Option<i64>,
    storage_checked: Option<Option<String>>,
    dirty_candidates: Vec<DirtyCandidate>,
}

struct DirtyCandidate {
    path: PathBuf,
    scope: Scope,
    admin_dir: PathBuf,
    room_common: PathBuf,
    linked: Option<PathBuf>,
    idle_s: i64,
    branch: String,
    seat: Option<String>,
    pin_word: u8,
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
    bound: IdleBound,
    abandoned_tip: Option<String>,
    tip: String,
    landed: Option<bool>,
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
            (head.ok() && head.err.is_empty() && oid(tip) && !tip.bytes().all(|b| b == b'0')).then(|| tip.to_owned())
        }
    }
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

/// The read-only inputs the workgc phases share, borrowed so each phase's signature shows what it writes: the
/// repository, its settings and git runner, the trunk and common directory, the pass clock, the abandon bound, the
/// landing record, and the remote's own answer per room. Built once in [`plan`], passed as `&`.
struct GcCtx<'a> {
    gc: &'a GcGit<'a>,
    settings: &'a Settings,
    root: &'a Path,
    common: Option<&'a Path>,
    trunk: Option<&'a str>,
    now_s: i64,
    abandon_s: i64,
    logs: &'a std::sync::Arc<LandDoc>,
    asked: &'a BTreeMap<PathBuf, Asked>,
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
    if settings.reap_kinds.iter().any(|k| !k.trim().is_empty() && fleetd_infra::glob::fnmatch_case(&branch, k)) {
        Ok(())
    } else {
        Err(OUT.to_owned())
    }
}

/// How much of a room's `.git` link this pass reads the record's name at; the estate's reader bounds it wider, and the
/// pass keeps the narrower bound it had before.
const ROOM_ADMIN_BYTES: u64 = 4096;

/// The registry record a live room's `.git` file names, or None.
fn room_admin(room: &Path) -> Option<PathBuf> {
    let bytes = crate::retire::read_small(&room.join(".git"), ROOM_ADMIN_BYTES, true).ok()?;
    crate::gitread::gitdir_from_bytes(room, &bytes)
}

fn admin_branch(admin: &Path, settings: &Settings) -> Option<String> {
    let bytes = crate::retire::read_small(&admin.join("HEAD"), settings.retire.output_bytes, true).ok()?;
    let head = String::from_utf8(bytes).ok()?;
    let head = head.trim();
    if let Some(r) = head.strip_prefix("ref: ") {
        return Some(r.strip_prefix("refs/heads/").unwrap_or(r).to_owned());
    }
    oid(head).then(|| "detached".to_owned())
}

fn seat_home(branch: &str, settings: &Settings) -> Option<String> {
    let head = settings.board.home_branch_template.split('{').next().unwrap_or("");
    let prefix = if head.is_empty() { "seat/" } else { head };
    branch.starts_with(prefix).then(|| format!("a seat's home ({branch})"))
}

fn held_by(census: &crate::board::Census, room: &Path) -> Option<String> {
    census.held(room, Path::new(crate::board::PROC))
}

/// A room a seat record names stays, whatever its branch or age and with no process in it ([`crate::retire::recorded_homes`]);
/// records that did not read keep them all.
fn hold_seat_homes(rooms: &mut [Room], global: &Path) {
    let moving = |r: &Room| matches!(r.verdict, Verdict::Collect | Verdict::Report | Verdict::Record);
    if !rooms.iter().any(moving) {
        return;
    }
    let homes = crate::retire::recorded_homes(global);
    for r in rooms.iter_mut().filter(|r| moving(r)) {
        let why = match &homes {
            Err(why) => why.clone(),
            Ok(homes) => match crate::retire::home_of_a_seat(homes, &r.path) {
                Some(why) => why,
                None => continue,
            },
        };
        r.verdict = Verdict::Keep;
        r.why = why;
    }
}

fn hold_occupied(rooms: &mut [Room], panes: crate::retire::Panes) {
    let moving = |r: &Room| matches!(r.verdict, Verdict::Collect | Verdict::Report);
    let paths: Vec<String> = rooms.iter().filter(|r| moving(r)).map(|r| r.path.to_string_lossy().into_owned()).collect();
    if paths.is_empty() {
        return;
    }
    let keys: Vec<&str> = paths.iter().map(String::as_str).collect();
    let census = crate::board::occupants(&keys);
    for r in rooms.iter_mut().filter(|r| moving(r)) {
        let why = if !census.read {
            Some("occupancy UNKNOWN (the process census is incomplete)".to_owned())
        } else if let Some(why) = held_by(&census, &r.path) {
            Some(why)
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

fn gone_record_idle_s(admin: &Path, now_s: i64, settings: &Settings) -> Option<i64> {
    let (_, last_event) = read_head_reflog(admin, None, settings).ok()?;
    let mut newest = last_event;
    for path in std::iter::once(admin.to_path_buf()).chain(CLOCKS.into_iter().map(|n| admin.join(n))) {
        if let Some(secs) = mtime_secs(&path) { newest = Some(newest.map_or(secs, |n| n.max(secs))); }
    }
    newest.map(|t| now_s.saturating_sub(t))
}

fn on_trunk(gc: &GcGit, root: &Path, trunk: &str, tip: &str) -> Option<bool> {
    let ran = gc.call(root, &["rev-list", "--count", "--max-count=1", tip, "--not", trunk], None);
    match (ran.ok() && ran.err.is_empty(), ran.out.as_str()) { (true, "0\n") => Some(true), (true, "1\n") => Some(false), _ => None }
}

/// One room to ask the remote about: its path, the admin dir whose HEAD names its branch, and the directory to ask
/// FROM (the room itself for a foreign store's room, this repository's root for its own).
struct AskRoom {
    path: PathBuf,
    admin: PathBuf,
    ask_from: PathBuf,
}

/// The keep of a room whose HEAD neither the trunk nor a remote-tracking ref holds, by its remote's own answer: `None`
/// when the answer leaves the room to the reaper's own reading. Its callers ask it of no other room: a landed room that
/// was also pushed would never go again. Only `Yes` at exactly this commit keeps a room; a remote that did not read keeps its room
/// UNKNOWN and is never rendered as either answer, and one it names nothing of says nothing either way.
fn remote_keep(asked: &BTreeMap<PathBuf, Asked>, path: &Path, tip: &str) -> Option<String> {
    match asked.get(path) {
        Some(a) if matches!(a.state, OnRemote::Unknown) => {
            Some("whether its branch is on a remote is UNKNOWN: git ls-remote did not read".to_owned())
        }
        Some(a) if matches!(a.state, OnRemote::Yes) && a.oid.as_deref() == Some(tip) => {
            Some("its branch is already on the remote (git ls-remote named it at this commit), so nothing here is alone".to_owned())
        }
        _ => None,
    }
}

/// Every room's branch asked of its own remote, in `BTreeMap<room path, answer>` (`work::on_remote`). A room whose
/// branch does not read, a detached HEAD, or a store with no remote gets NO entry: an absent answer is UNKNOWN.
///
/// ONE `ls-remote` per directory asked from: every branch of every room asked from a directory is a refspec of that
/// directory's one call, so judging many rooms never becomes a loop of remote calls. The remote is named the way
/// `fab work release` names it: `origin` when it exists, else the first remote the store names.
fn remote_asks(git: &Git, rooms: &[AskRoom], settings: &Settings) -> BTreeMap<PathBuf, Asked> {
    let mut out = BTreeMap::new();
    let mut stores: BTreeMap<&Path, Vec<&AskRoom>> = BTreeMap::new();
    for r in rooms {
        stores.entry(r.ask_from.as_path()).or_default().push(r);
    }
    for (dir, rooms) in stores {
        let names = git.run(dir, &["remote"]);
        let remote = names.out.lines().find(|r| *r == "origin").or(names.out.lines().next()).filter(|_| names.ok()).map(str::to_owned);
        let Some(remote) = remote else { continue };
        let branches: Vec<String> = rooms.iter().filter_map(|r| admin_branch(&r.admin, settings)).collect();
        let asked: Vec<&str> = branches.iter().map(String::as_str).collect();
        let answers = on_remote(git, dir, &remote, &asked);
        for r in rooms {
            if let Some(branch) = admin_branch(&r.admin, settings) {
                if let Some(a) = answers.get(&branch) {
                    out.insert(r.path.clone(), a.clone());
                }
            }
        }
    }
    out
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
    for (t, file) in tip.into_iter().flat_map(|t| crate::retire::ADMIN_COMMITS.map(|file| (t, file))) {
        match crate::retire::read_small(&admin_dir.join(file), settings.retire.output_bytes, true) {
            Ok(raw) => {
                let named = std::str::from_utf8(&raw).map_err(|_| "its REBASE_HEAD or CLAUDE_BASE has unreadable bytes")?.trim();
                if !named.is_empty() {
                    if !oid(named) || named.len() != t.len() {
                        return Err("its REBASE_HEAD or CLAUDE_BASE has a malformed commit id");
                    }
                    roots.insert(named.to_owned());
                }
            }
            // fail-open-allow: FAIL-CLOSED: only an absent file adds no root; any unreadable/oversized file keeps.
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err("its REBASE_HEAD or CLAUDE_BASE is unreadable or exceeds the byte bound"),
        }
    }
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
        let (at, old, new) = reflog_header(line.split('\t').next().unwrap_or(line)).ok_or("its HEAD reflog has a malformed record")?;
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
