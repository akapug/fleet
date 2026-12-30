//! The names a landed lane leaves: its local branch and its branch on the trunk's remote go in the pass that took its room.
//!
//! OFF UNTIL A HOST SAYS FROM WHEN. `work.gc_names_since` (an ISO time) is the switch: empty keeps every name.
//! A name goes when its room went in this pass, or when the trunk holds its tip whole — which is the proof, and on by
//! default: `work.gc_names_any_age` (true) retires it whatever its age, because the trunk already carries every commit in
//! it. With `work.gc_names_any_age` off the floor is a second test as well: the name must then have been made at or after
//! `work.gc_names_since` (its branch's first reflog line; a name with no reflog has no age and stays) and unmoved past
//! `work.gc_landed_idle_s`, so a claim that has cut its branch and not yet its room loses nothing. Names older than the
//! floor are somebody's to go through.
//! Remote names go only from a remote whose URL `work.gc_names_remotes` lists, so a shared or public repository's never do.
//!
//! WHAT MUST HOLD, EACH TIME: the name is one this pass reads — `lane/*` or `cure-a-red/*`, the two of `LOCAL_PREFIXES`,
//! and no other prefix outside `lane/`; no worktree has it checked out; no live lease names it; and one of the proofs
//! below. A lane has three: this pass took its room, or its holder filed it superseded (then the name goes whatever the
//! trunk holds — a room that is gone holds nothing, and a superseded lane's tip is by definition not on the trunk, so
//! waiting for that keeps the name for ever), or the trunk holds its tip, here and on the remote (one side ahead is a
//! lane still at work, and both stay). A `cure-a-red/` branch has no room and no receipt, so it has only two: made at or
//! after `work.gc_names_since` and unmoved past `work.gc_landed_idle_s`, and the trunk holding its tip.
//! `work.gc_names_any_age` is a lane's setting and does not count for one. A roomless name takes no remote name with it:
//! the rescue pin is local.
//! Commits only its reflog names (an amend, a reset) are pinned under `work.gc_rescue_namespace` first, as a room's are,
//! since the reflog goes with the name. Each deletion names the tip it was judged at, so a name that moved in between
//! stays: `update-ref` compares it here, `--force-with-lease` on the remote. An answer that does not read keeps all.
//!
//! Before a push, one merge-base of the tip with the trunk answers it (the cached reader of
//! `fleetd_infra::revlist_cache::merge_base_oid`, batched for free across lanes): with no common commit the push is
//! not attempted, the lane is KEPT and said once — one line and one row per tip, recorded in
//! `<common>/fleet-work-gc-orphan-said.json`, the rotation cursor's own file (preview reads, never writes; applying
//! writes). Every other lane is pushed as today, and nothing is deleted.

use super::{admin_branch, batch_unreached, cache, check_reflog_backend, idle_seconds_fast, made_here, read_head_reflog, resolve_room_gitdirs, GcGit, Room, Verdict, STANDING_S};
use crate::custody::{Book, Grants};
use crate::gitread::oid;
use crate::settings::Settings;
use fleetd_infra::fs::{open_no_follow, replace_atomic, ReplaceOptions};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// Most names one pass takes, here and on the remote each: one bounded transaction and one bounded push.
const PER_PASS: usize = 200;

/// The branch a landing cure makes beside the landing it cured (`rust/crates/fleetd-actuators/src/cure_land.rs`, whose
/// `LANES` is the maker). Nothing here makes it, so it has its own constant; what reads it is the list below.
const CURE_BRANCH: &str = "cure-a-red/";

/// The local names this pass reads: the lanes, and the branch a landing cure makes (`CURE_BRANCH`).
const LOCAL_PREFIXES: [&str; 2] = ["refs/heads/lane/", "refs/heads/cure-a-red/"];

/// Most lanes one pass pushes, each by its own `git push` so one the push hook refuses holds back no other.
const PUSHES_PER_PASS: usize = 16;

/// The said-once file of orphan tips, under the common git dir beside the rotation cursor
/// (`workgc_rotation::ROTATION_FILE`). A preview reads it and never writes it; an applying pass writes it.
const ORPHAN_SAID_FILE: &str = "fleet-work-gc-orphan-said.json";
/// Maximum byte length accepted for the said-once file (16 MiB, as the rotation cursor's).
const ORPHAN_SAID_LIMIT: u64 = 16 << 20;
/// Most tips the said-once file holds: one bounded read and one bounded write per pass.
const ORPHAN_SAID_CAP: usize = 4096;

/// The tips a pass has said are a history of their own, tip -> `{at, branch, seat}`, oldest first. The file's shape is
/// the rotation cursor's: a v1 object, read without following a link, written atomically at mode 0o600.
#[derive(Default)]
struct OrphanSaid {
    tips: BTreeMap<String, Value>,
}

impl OrphanSaid {
    /// Read the file. A missing or unreadable one reads empty (the pass says what it finds); a file that holds
    /// something else is refused, and its pass names why.
    fn read(path: &Path) -> Result<Self, String> {
        let shown = path.display();
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        let file = match open_no_follow(path, &mut options, true) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(format!("the work-gc orphan-said file {shown} could not be read: {e}")),
        };
        if !file.metadata().map_err(|e| format!("the work-gc orphan-said file {shown} stat failed: {e}"))?.is_file() {
            return Err(format!("the work-gc orphan-said file {shown} is not a regular file"));
        }
        let mut raw = Vec::new();
        file.take(ORPHAN_SAID_LIMIT + 1).read_to_end(&mut raw)
            .map_err(|e| format!("the work-gc orphan-said file {shown} read failed: {e}"))?;
        if raw.len() as u64 > ORPHAN_SAID_LIMIT {
            return Err(format!("the work-gc orphan-said file {shown} exceeds its read limit"));
        }
        let doc: Value = serde_json::from_slice(&raw).map_err(|e| format!("the work-gc orphan-said file {shown} does not read: {e}"))?;
        let obj = doc.as_object().filter(|o| o.get("v").and_then(Value::as_i64) == Some(1) && o.get("tips").map(Value::as_object).is_some())
            .ok_or_else(|| format!("the work-gc orphan-said file {shown} is not a v1 snapshot"))?;
        let tips: BTreeMap<String, Value> = obj.get("tips").and_then(Value::as_object).cloned().unwrap_or_default().into_iter().collect();
        if tips.len() > ORPHAN_SAID_CAP {
            return Err(format!("the work-gc orphan-said file {shown} holds {} tips, past its cap of {ORPHAN_SAID_CAP}", tips.len()));
        }
        Ok(Self { tips })
    }

    /// Atomically persist the snapshot with mode `0o600`, as the rotation cursor's write does.
    /// Trims the oldest entries if over `ORPHAN_SAID_CAP` so a write never produces a file `read()` refuses.
    fn write(&mut self, path: &Path) -> Result<(), String> {
        while self.tips.len() > ORPHAN_SAID_CAP {
            let Some(oldest) = self.tips.iter()
                .min_by_key(|(k, v)| (v.get("at").and_then(Value::as_i64).unwrap_or(i64::MIN), *k))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.tips.remove(&oldest);
        }
        let payload = json!({"v": 1, "tips": self.tips});
        let raw = serde_json::to_vec(&payload).map_err(|e| format!("serialize the work-gc orphan-said file: {e}"))?;
        replace_atomic(path, &raw, ReplaceOptions { mode: 0o600 })
            .map_err(|e| format!("write the work-gc orphan-said file {}: {e}", path.display()))
    }
}

#[derive(Default)]
pub(super) struct Pushed {
    pub lines: Vec<String>,
    /// `{branch, path, seat}` of each lane pushed: the seat its tip's `Fleet-Seat` trailer names.
    pub rows: Vec<Value>,
    pub failed: Vec<String>,
}

/// A room whose `lane/*` HEAD no remote holds, unmoved for a day and held by nobody, gets its commits pushed to its own lane
/// name on a listed remote (`work.gc_names_remotes`). From then on a remote holds its work, so the room waits only as long
/// as any pushed room does, and the backup is the name, not the folder. A remote name is moved only from a commit this room's
/// own HEAD reflog names (the draft it pushed before an amend, which the removal then pins), and only from there
/// (`--force-with-lease`); any other tip is somebody's version, and the room keeps its long window.
#[allow(clippy::too_many_arguments)] // the pass's own readings
pub(super) fn push_unpushed(root: &Path, common: Option<&Path>, trunk: Option<&str>, settings: &Settings, gc: &GcGit, now_s: i64, rooms: &[Room], panes: crate::retire::Panes, apply: bool) -> Pushed {
    let mut out = Pushed::default();
    let (Some(common), Some(trunk)) = (common, trunk) else { return out };
    let Some(remote) = trunk.strip_prefix("refs/remotes/").and_then(|t| t.split('/').next()) else { return out };
    if !listed(gc, root, remote, settings) { return out; }
    let common_canon = std::fs::canonicalize(common).unwrap_or_else(|_| common.to_path_buf());
    let tips: Vec<(&Room, String, String, PathBuf)> = rooms.iter().filter(|r| r.verdict == Verdict::Keep && r.why.starts_with("unlanded, unpushed commits")).filter_map(|r| {
        let (admin, room_common, own) = resolve_room_gitdirs(&r.path, gc)?;
        let room_common = std::fs::canonicalize(&room_common).unwrap_or(room_common);
        if own != Some(false) || room_common != common_canon { return None; }
        let branch = admin_branch(&admin, settings).filter(|b| b.starts_with("lane/"))?;
        let cache::HeadRead::Oid(tip) = cache::resolve_head_no_spawn(&r.path, &admin, common) else { return None };
        let (_, last) = read_head_reflog(&admin, Some(&tip), settings).ok()?;
        (idle_seconds_fast(&r.path, &admin, now_s, last)? > STANDING_S).then_some((r, branch, tip, admin))
    }).collect();
    let all: BTreeSet<String> = tips.iter().map(|t| t.2.clone()).collect();
    if all.is_empty() { return out; }
    let lane_over_there = format!("refs/remotes/{remote}/lane/");
    let (Some(off), Some(far)) = (batch_unreached(gc, root, &all, &[trunk, "--remotes"]), refs(gc, root, &[lane_over_there.as_str()])) else {
        out.failed.push("no lane pushed: which commits a remote holds is UNKNOWN".into());
        return out;
    };
    let at = |branch: &str| far.get(&format!("refs/remotes/{remote}/{branch}"));
    let ready: Vec<&(&Room, String, String, PathBuf)> = tips.iter()
        .filter(|t| off.contains(&t.2) && at(&t.1).is_none_or(|old| made_here(&t.3, old, settings)))
        .collect();
    if ready.is_empty() { return out; }
    let paths: Vec<String> = ready.iter().map(|t| t.0.path.to_string_lossy().into_owned()).collect();
    let keys: Vec<&str> = paths.iter().map(String::as_str).collect();
    let occupancy = crate::board::occupants(&keys);
    if !occupancy.read {
        out.failed.push("no lane pushed: occupancy UNKNOWN (the process census is incomplete)".into());
        return out;
    }
    let panes = match panes() {
        Ok(c) => c,
        Err(why) => {
            out.failed.push(format!("no lane pushed: pane binding UNKNOWN ({why})"));
            return out;
        }
    };
    // The tips a pass has already said are a history of their own (the said-once file, read for a preview too).
    // A file that does not read keeps every lane pushed as today and is never overwritten.
    let said_path = common.join(ORPHAN_SAID_FILE);
    let (said, said_readable) = match OrphanSaid::read(&said_path) {
        Ok(s) => (s, true),
        Err(why) => {
            out.failed.push(format!("the orphan-said record did not read: {why}"));
            (OrphanSaid::default(), false)
        }
    };
    // One merge-base of each tip with the trunk, out of the cached reader (batched for free across lanes).
    // Ok(None) is the orphan answer (git exits 1 with no common commit); Err keeps the lane pushed as today.
    let trunk_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, trunk);
    let mut orphans: BTreeSet<&str> = BTreeSet::new();
    for t in ready.iter() {
        let tip = t.2.as_str();
        if orphans.contains(tip) { continue; }
        // Ok(None) is the orphan answer (git exits 1 with no common commit); an Err or an unread trunk
        // keeps the lane pushed as today: nothing the orphan look answers may hold one back.
        let orphan = match trunk_sha.as_deref() {
            Some(trunk_sha) => match fleetd_infra::revlist_cache::merge_base_oid(common, tip, trunk_sha, || -> Result<Option<String>, ()> {
                let ran = gc.call(common, &["merge-base", "--end-of-options", tip, trunk_sha], None);
                if ran.ok() {
                    Ok(ran.out.lines().find(|l| oid(l.trim())).map(str::trim).map(str::to_owned))
                } else if ran.code == 1 && ran.err.trim().is_empty() {
                    Ok(None) // git's own answer for two histories that share no commit
                } else {
                    Err(())
                }
            }) {
                Ok(None) => true,
                _ => false,
            },
            None => false,
        };
        if orphan { orphans.insert(tip); }
    }
    let seat_of = |tip: &str| -> String {
        let seat = gc.call(root, &["log", "-1", "--format=%(trailers:key=Fleet-Seat,valueonly)", tip], None);
        seat.out.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().to_owned()
    };
    let mut said_added: BTreeMap<String, Value> = BTreeMap::new();
    let mut said_removed: BTreeSet<String> = BTreeSet::new();
    let mut said_tips: BTreeSet<&str> = BTreeSet::new();
    let mut pushed_count = 0usize;
    for (r, branch, tip, _) in ready.into_iter().filter(|t| {
        occupancy.why(&t.0.path.to_string_lossy()).is_none()
            && panes.at(&t.0.path).is_empty()
            && !crate::retire::runs_from(&t.0.path)
    }) {
        // A tip that shares no commit with the trunk is not pushed: the shared-history rung would refuse it,
        // and every pass would refuse it again. It is KEPT, and said once per tip — the file says which tips
        // were said, so a later pass says nothing for a tip it has already said. Orphans never consume the
        // PUSHES_PER_PASS budget of normal lanes.
        if orphans.contains(tip.as_str()) {
            if said_tips.insert(tip.as_str()) && !said.tips.contains_key(tip) {
                out.lines.push(format!("  KEPT    {branch}  {}: a history of its own, never pushed; its room stays", r.path.display()));
                if apply {
                    let seat = seat_of(tip);
                    out.rows.push(json!({"branch": branch, "path": r.path.display().to_string(), "seat": seat, "orphan": true}));
                    said_added.insert(tip.to_owned(), json!({"at": now_s, "branch": branch, "seat": seat}));
                }
            }
            continue;
        }
        if pushed_count >= PUSHES_PER_PASS {
            continue;
        }
        pushed_count += 1;
        if !apply {
            out.lines.push(format!("  PUSH    {branch}  {}: its commits would go to {remote}/{branch}", r.path.display()));
            continue;
        }
        let ran = gc.git.run_remote(root, &["push", "--porcelain", &format!("--force-with-lease=refs/heads/{branch}:{}", at(branch).map_or("", String::as_str)),
            remote, &format!("{tip}:refs/heads/{branch}")]);
        if !ran.ok() {
            out.failed.push(format!("{branch} is not pushed to {remote}: {}", ran.err.lines().last().unwrap_or("the push named no reason")));
            continue;
        }
        let seat = seat_of(tip);
        out.lines.push(format!("  PUSH    {branch}  {}: its commits are on {remote}/{branch} now", r.path.display()));
        out.rows.push(json!({"branch": branch, "path": r.path.display().to_string(), "seat": seat}));
        // The push holds: what the remote holds of this tip is no longer a question for the orphan look.
        if said.tips.contains_key(tip) {
            said_removed.insert(tip.to_owned());
        }
    }
    // The file is written only by an applying pass when the existing file read cleanly (never clobber corrupt state).
    // Re-read and merge under the exclusive lock so concurrent passes never lose each other's updates.
    if apply && said_readable && (!said_added.is_empty() || !said_removed.is_empty()) {
        let lock_path = PathBuf::from(format!("{}.lock", said_path.display()));
        match fleetd_infra::fs::LockGuard::exclusive_until(&lock_path, std::time::Instant::now() + std::time::Duration::from_secs(30), std::time::Duration::from_millis(10)) {
            Err(e) => out.failed.push(format!("the work-gc orphan-said lock {} failed: {e}", lock_path.display())),
            Ok(_lock) => match OrphanSaid::read(&said_path) {
                Err(why) => out.failed.push(format!("the orphan-said record did not read: {why}")),
                Ok(mut fresh) => {
                    for tip in &said_removed {
                        fresh.tips.remove(tip);
                    }
                    for (tip, entry) in said_added {
                        fresh.tips.entry(tip).or_insert(entry);
                    }
                    if let Err(e) = fresh.write(&said_path) {
                        out.failed.push(e);
                    }
                }
            },
        }
    }
    out
}

/// Whether `work.gc_names_remotes` lists EVERY push URL of this remote.
fn listed(gc: &GcGit, root: &Path, remote: &str, settings: &Settings) -> bool {
    if remote.is_empty() || settings.gc_names_remotes.is_empty() { return false; }
    let url = gc.call(root, &["remote", "get-url", "--push", "--all", remote], None);
    if !url.ok() || !url.err.is_empty() { return false; }
    let urls: Vec<&str> = url.out.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    !urls.is_empty() && urls.iter().all(|got| settings.gc_names_remotes.iter().any(|u| u == got))
}

#[derive(Default)]
pub(super) struct Names {
    pub lines: Vec<String>,
    pub retired: Vec<String>,
    /// Why names that should have gone stayed: each is a failure of the pass, said like a room's.
    pub failed: Vec<String>,
}

/// One name's reflog: when it was made, when it last moved, and every commit it names. None when it has none or it does not
/// read.
fn reflog(common: &Path, name: &str, cap: u64) -> Option<(i64, i64, BTreeSet<String>)> {
    parse_reflog(&crate::retire::read_small(&common.join("logs").join(name), cap, true).ok()?)
}

fn parse_reflog(bytes: &[u8]) -> Option<(i64, i64, BTreeSet<String>)> {
    let text = std::str::from_utf8(bytes).ok()?;
    if text.is_empty() || !text.ends_with('\n') { return None; }
    let (mut made, mut moved) = (None, 0);
    let mut tips = BTreeSet::new();
    for line in text.lines() {
        let (at, old, new) = crate::gitread::reflog_header(line.split('\t').next()?)?;
        made.get_or_insert(at);
        moved = moved.max(at);
        tips.extend([old, new].into_iter().filter(|o| o.bytes().any(|b| b != b'0')).map(str::to_owned));
    }
    Some((made?, moved, tips))
}

/// Every commit a local lane's reflog names. Only an absent or an empty reflog names none (git empties the file when its
/// lines expire); any unreadable one is an error. The bytes read decide, never a second look at the file.
fn own_commits(common: &Path, lane: &str, cap: u64) -> Result<BTreeSet<String>, String> {
    match crate::retire::read_small(&common.join("logs/refs/heads").join(lane), cap, true) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeSet::new()),
        Err(e) => Err(e.to_string()),
        Ok(bytes) if bytes.is_empty() => Ok(BTreeSet::new()),
        Ok(bytes) => parse_reflog(&bytes).map(|(_, _, tips)| tips).ok_or_else(|| "not a reflog".to_owned()),
    }
}

/// `{name: tip}` of every ref under any of `prefixes`; None when git did not answer.
fn refs(gc: &GcGit, root: &Path, prefixes: &[&str]) -> Option<BTreeMap<String, String>> {
    let mut asked = vec!["for-each-ref", "--format=%(objectname) %(refname)"];
    asked.extend(prefixes);
    let ran = gc.call(root, &asked, None);
    if !ran.ok() || !ran.err.is_empty() { return None; }
    ran.out.lines().map(|l| l.split_once(' ').filter(|(o, _)| oid(o)).map(|(o, n)| (n.to_owned(), o.to_owned()))).collect()
}

/// The roomless lanes this host filed as SUPERSEDED (`fab work release <lane> --superseded REASON`, whose receipt
/// [`crate::retire::file_superseded`] writes): (lane, tip), by the seat its branch's own `fabLeaseHolder` names. A
/// lane whose holder git does not record, or whose receipt does not read, is named by nobody and stays.
fn superseded_here(state_root: &Path, root: &Path, common: &Path, gc: &GcGit, now_s: i64, lanes: &BTreeMap<String, String>) -> BTreeSet<String> {
    let got = gc.call(root, &["config", "--get-regexp", r"^branch\.lane/.*\.fableaseholder$"], None);
    // An absent key set is git's own answer for none (rc 1); a failed read names nobody, as every other read here does.
    if !got.ok() && got.code != 1 { return BTreeSet::new(); }
    // The reader keys a row by the WHOLE lane name — the receipt's `snapshot.branch` once its `refs/heads/` prefix is
    // taken — as `crate::work::old::superseded` already builds them. The key here is `branch.lane/<name>`, so the
    // `lane/` prefix is put back once, here.
    let mut by_seat: BTreeMap<&str, Vec<(String, String)>> = BTreeMap::new();
    for line in got.out.lines() {
        let Some((key, seat)) = line.split_once(' ') else { continue };
        let Some(name) = key.strip_prefix("branch.lane/").and_then(|k| k.strip_suffix(".fableaseholder")) else { continue };
        if let Some(tip) = lanes.get(&format!("refs/heads/lane/{name}")) {
            by_seat.entry(seat.trim()).or_default().push((format!("lane/{name}"), tip.clone()));
        }
    }
    // The receipt must postdate nothing the pass has not judged: a pass run at a fixed past instant takes no receipt
    // filed after that instant, even where wall clock has moved on past it.
    let now = crate::clock::now().min(now_s as f64);
    by_seat.into_iter().flat_map(|(seat, rows)| {
        let rows: BTreeMap<(&str, &str), i64> = rows.iter().map(|(l, t)| ((l.as_str(), t.as_str()), 0)).collect();
        crate::retire::superseded_tips(state_root, common, seat, &rows, now).into_iter()
            .filter(|(lane, _, _)| lanes.contains_key(&format!("refs/heads/{lane}")))
            .map(|(lane, _, _)| lane)
    }).collect()
}

/// Every branch a worktree has checked out, or is rebasing or bisecting; None when git did not answer. It asks for every
/// prefix the pass reads ([`LOCAL_PREFIXES`]), so a branch a worktree holds is RUNNING whatever its name.
fn in_use(gc: &GcGit, root: &Path) -> Option<BTreeSet<String>> {
    let mut asked = vec!["for-each-ref", "--format=%(worktreepath)%09%(refname)"];
    asked.extend(LOCAL_PREFIXES);
    let ran = gc.call(root, &asked, None);
    if !ran.ok() || !ran.err.is_empty() { return None; }
    Some(ran.out.lines().filter_map(|l| l.split_once('\t')).filter(|(at, _)| !at.is_empty()).map(|(_, n)| n.to_owned()).collect())
}

/// The lanes somebody is on, as one look found them: a branch a worktree has checked out, and the live leases.
struct Busy {
    used: BTreeSet<String>,
    grants: Grants,
    token: String,
}

impl Busy {
    fn read(state_root: &Path, root: &Path, settings: &Settings, gc: &GcGit) -> Option<Self> {
        let token = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        Some(Self { used: in_use(gc, root)?, grants: Book::open(state_root, settings).read().ok()?, token })
    }

    fn free(&self, lane: &str) -> bool {
        !self.used.contains(&format!("refs/heads/{lane}"))
            && self.grants.live(&format!("worktree:{}:{}", self.token, lane.strip_prefix("lane/").unwrap_or(lane))).is_none()
    }
}

/// Take the names a finished lane leaves (see the module's rules). `ended` are the `lane/*` branches whose rooms this pass
/// removed, and in a dry pass those whose rooms it would remove: each is a proof on its own, for a room that is gone holds
/// nothing. `ending` are the leases that end with them, so a dry pass names what would go.
#[allow(clippy::too_many_arguments)] // the pass's own readings
pub(super) fn retire(state_root: &Path, root: &Path, common: Option<&Path>, trunk: Option<&str>, settings: &Settings, gc: &GcGit,
                     ended: &BTreeSet<String>, ending: &BTreeSet<String>, now_s: i64, apply: bool) -> Names {
    let mut out = Names::default();
    let raw = settings.gc_names_since.as_str();
    if raw.is_empty() { return out; }
    let keep = |out: &mut Names, why: &str| {
        out.lines.push(format!("fab work gc: every name kept: {why}"));
        out.failed.push(format!("every name kept: {why}"));
    };
    let Some(since) = crate::clock::parse_stamp(raw) else {
        keep(&mut out, &format!("work.gc_names_since wants an ISO time, not {raw:?}"));
        return out;
    };
    let look = || {
        let mut busy = Busy::read(state_root, root, settings, gc)?;
        if !apply {
            busy.used.retain(|name| !name.strip_prefix("refs/heads/").is_some_and(|lane| ended.contains(lane)));
            busy.grants.rows.retain(|res, _| !ending.contains(res));
        }
        Some(busy)
    };
    // A checkout that holds none of the names a trunk goes by has nothing to judge. Git must have answered to say so.
    if trunk.is_none() {
        let asked = gc.call(root, &["for-each-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/main", "refs/remotes/origin/master", "refs/heads/main", "refs/heads/master"], None);
        // A broken trunk ref is only a warning to git, so silence is part of the answer.
        if asked.ok() && asked.err.trim().is_empty() && asked.out.trim().is_empty() {
            out.lines.push("fab work gc: names skipped: no trunk (no origin/HEAD, main or master)".into());
            return out;
        }
    }
    let (Some(common), Some(trunk), Some(busy)) = (common, trunk, look()) else {
        keep(&mut out, "the common store, the trunk, the lease book or the worktrees did not read");
        return out;
    };
    if let Err(why) = check_reflog_backend(root, gc) {
        keep(&mut out, why);
        return out;
    }
    // A trunk that is a local branch has no remote: its lanes have only their local names.
    let remote = trunk.strip_prefix("refs/remotes/").and_then(|t| t.split('/').next()).unwrap_or_default();
    let tracked = format!("refs/remotes/{remote}/");
    let lanes_over_there = format!("{tracked}lane/");
    let far = if remote.is_empty() { Some(BTreeMap::new()) } else { refs(gc, root, &[lanes_over_there.as_str()]) };
    let (Some(local), Some(far)) = (refs(gc, root, &LOCAL_PREFIXES), far) else {
        keep(&mut out, "the lane names did not read");
        return out;
    };
    let cap = settings.retire.output_bytes;
    // The floor and the idle bound say when a name MADE HERE is old enough to judge. A name the trunk holds whole is on
    // main whatever its age: `landed` below proves it, so the floor is no second test on it.
    let aged = |name: &str| reflog(common, name, cap)
        .is_some_and(|(made, moved, _)| made as f64 >= since && now_s - moved >= settings.gc_landed_idle_s);
    let any_age = settings.gc_names_any_age;
    let lanes: BTreeMap<String, String> = local.iter()
        .filter(|(n, _)| !busy.used.contains(n.as_str()))
        .map(|(n, tip)| (n.clone(), tip.clone()))
        .collect();
    let superseded = if lanes.is_empty() { BTreeSet::new() } else { superseded_here(state_root, root, common, gc, now_s, &lanes) };
    let proof = |lane: &str| {
        if lane.starts_with(CURE_BRANCH) { return aged(&format!("refs/heads/{lane}")); }
        ended.contains(lane) || superseded.contains(lane) || any_age || aged(&format!("refs/heads/{lane}"))
    };
    let here: Vec<(String, String)> = local.iter().filter_map(|(n, tip)| Some((n.strip_prefix("refs/heads/")?.to_owned(), tip.clone())))
        .filter(|(lane, _)| busy.free(lane) && proof(lane)).collect();
    let listed = listed(gc, root, remote, settings);
    let there: Vec<(String, String)> = far.iter().filter(|_| listed).filter_map(|(n, tip)| Some((n.strip_prefix(&tracked)?.to_owned(), tip.clone())))
        .filter(|(lane, _)| busy.free(lane) && (ended.contains(lane) || here.iter().any(|(l, _)| l == lane) || any_age || aged(&format!("{tracked}{lane}")))).collect();
    if here.is_empty() && there.is_empty() { return out; }
    // Both sides of each lane, whichever is up for it.
    let sides = |lane: &str| [local.get(&format!("refs/heads/{lane}")), far.get(&format!("{tracked}{lane}"))].into_iter().flatten().cloned();
    let tips: BTreeSet<String> = here.iter().chain(&there).flat_map(|(lane, _)| sides(lane)).collect();
    let Some(off) = batch_unreached(gc, root, &tips, &[trunk]) else {
        keep(&mut out, "whether the trunk holds their tips is UNKNOWN");
        return out;
    };
    // A lane whose room ENDED in this pass has no room left to hold its tip, so `ended` is the proof on its own and its
    // LOCAL name goes whatever the trunk holds: a superseded lane was never landed, so waiting for the trunk to hold its
    // tip keeps the name for ever. So does a lane whose holder FILED it superseded and left no room to end with. Its own
    // tip is pinned first, whatever its reflog says, so nothing goes that the room did not carry. A name with NO room and
    // no receipt needs the trunk to hold every side's tip whole, or its work is still somebody's. The remote side keeps
    // only that ancestry proof: a rescue pin is local, so taking a remote name away would leave its commits unreachable
    // there with nothing here holding them.
    let mut here = here.into_iter()
        .filter(|(lane, _)| ended.contains(lane) || superseded.contains(lane) || sides(lane).all(|tip| !off.contains(&tip)))
        .collect::<Vec<_>>();
    let mut there = there.into_iter()
        .filter(|(lane, _)| sides(lane).all(|tip| !off.contains(&tip)))
        .collect::<Vec<_>>();
    // A name whose reflog does not read stays, is said, and takes none of the PER_PASS places from the names behind it.
    let mut unread = Vec::new();
    here.retain(|(lane, _)| own_commits(common, lane, cap).map_err(|why| unread.push(format!("{lane} ({why})"))).is_ok());
    here.truncate(PER_PASS);
    there.truncate(PER_PASS);
    if !unread.is_empty() {
        let why = format!("{} name(s) kept, their reflog did not read: {}", unread.len(), unread.join(", "));
        out.lines.push(format!("fab work gc: {why}"));
        out.failed.push(why);
    }
    // Whether the trunk holds them took a while to say; who is on them is asked again before the push.
    if apply && !there.is_empty() {
        let Some(busy) = look() else {
            keep(&mut out, "the lease book or the worktrees did not read again before the push");
            return out;
        };
        there.retain(|(lane, _)| busy.free(lane));
    }
    // The remote first: a name still here is judged again next pass, so a push that fails is asked again.
    // A tracking ref is this checkout's stale memory of a remote (workgc_remote_truth): a name already gone there reads
    // stale here, and its lease then refuses the WHOLE batch — one `stale info` line spoils every other name with it.
    // So the remote is asked what it holds, in ONE `ls-remote` (the room path's own remote, read-only, never a fetch):
    // a name the remote does not hold is already gone and retires with no push; one it holds at another tip stays (a
    // moved name is somebody's version); one it holds at the tip judged is deleted at that tip. A remote that does not
    // read keeps every name UNKNOWN, as the room path does.
    let mut stay: BTreeSet<&str> = BTreeSet::new();
    if apply && !there.is_empty() {
        let asked = crate::work::on_remote(gc.git, root, remote, &there.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>());
        let mut stale_local: Vec<&(String, String)> = Vec::new();
        let mut held_at_tip: Vec<&(String, String)> = Vec::new();
        for item in &there {
            let (lane, tip) = item;
            match asked.get(lane.as_str()) {
                Some(a) if matches!(a.state, crate::work::OnRemote::No) => {
                    // The remote answered and names no such branch: it is already gone, so prune its stale tracking ref locally.
                    stale_local.push(item);
                }
                Some(a) if matches!(a.state, crate::work::OnRemote::Yes) && a.oid.as_deref() == Some(tip.as_str()) => {
                    held_at_tip.push(item);
                }
                // Yes at another tip (moved: somebody's version) or Unknown (the remote did not read): it stays.
                _ => {
                    stay.insert(lane);
                }
            }
        }
        if !stale_local.is_empty() {
            let mut tx = String::from("start\n");
            for (lane, tip) in &stale_local {
                tx.push_str(&format!("option no-deref\ndelete {tracked}{lane} {tip}\n"));
            }
            tx.push_str("prepare\ncommit\n");
            let ran = gc.call(root, &["update-ref", "--stdin"], Some(tx.as_bytes()));
            if ran.ok() {
                for (lane, _) in &stale_local {
                    out.retired.push(format!("{remote}/{lane}"));
                }
            } else {
                for (lane, _) in &stale_local {
                    stay.insert(lane);
                }
            }
        }
        // The remote's own refusal, kept for the line that says a name stays: a protected branch is not a lost right.
        let mut refused: Option<String> = None;
        if !held_at_tip.is_empty() {
            let mut args = vec!["push".to_owned(), "--porcelain".to_owned()];
            args.extend(held_at_tip.iter().map(|(l, tip)| format!("--force-with-lease=refs/heads/{l}:{tip}")));
            args.push(remote.to_owned());
            args.extend(held_at_tip.iter().map(|(l, _)| format!(":refs/heads/{l}")));
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            let ran = gc.git.run_remote(root, &words);
            if !ran.ok() {
                // One `!<tab>:refs/heads/<name><tab>[remote rejected] (REASON)` line per refusal; when nothing was
                // answered, the first line of ran.err that is not empty. An address with a login in it is never
                // printed, so a reason holding "://" is dropped whole.
                refused = ran.out.lines()
                    .find(|l| l.starts_with('!'))
                    .and_then(|l| l.split('\t').nth(2))
                    .map(str::to_owned)
                    .or_else(|| ran.err.lines().find(|l| !l.trim().is_empty()).map(str::to_owned))
                    .filter(|r| !r.contains("://"))
                    .map(|r| r.chars().take(200).collect::<String>());
            }
            for (lane, _) in &held_at_tip {
                // One `-\t:refs/heads/<lane>\t[deleted]` line for each name the remote took away.
                if ran.out.lines().any(|l| l.starts_with('-') && l.split('\t').nth(1) == Some(&format!(":refs/heads/{lane}"))) {
                    out.retired.push(format!("{remote}/{lane}"));
                } else {
                    stay.insert(lane);
                }
            }
        }
        if !stay.is_empty() {
            // A name that moved, or a remote that did not read, is not a refusal: the sentence stays as it is.
            let why = match &refused {
                Some(r) => format!("{} landed name(s) stay on {remote}: {r}", stay.len()),
                None => format!("{} landed name(s) stay on {remote}", stay.len()),
            };
            out.lines.push(format!("fab work gc: {why}"));
            out.failed.push(why);
        }
    }
    let there_names: BTreeSet<&str> = there.iter().map(|(l, _)| l.as_str()).collect();
    let going: Vec<&(String, String)> = here.iter().filter(|(l, _)| {
        !stay.contains(l.as_str()) && !(listed && far.contains_key(&format!("{tracked}{l}")) && !there_names.contains(l.as_str()))
    }).collect();
    if !apply {
        for (lane, tip) in &going {
            // What is true of THIS name: the room it belongs to ended, its holder filed it superseded, or the trunk
            // holds its tip whole.
            let why = if ended.contains(lane.as_str()) { "its room ended and no lease holds it" }
                else if superseded.contains(lane.as_str()) { "filed superseded, no room and no lease" }
                else { "landed, no room and no lease" };
            out.lines.push(format!("  NAME    {lane}  {why} (at {}): its local name would go", &tip[..tip.len().min(12)]));
        }
        for (lane, _) in &there { out.lines.push(format!("  NAME    {remote}/{lane}  landed, no room and no lease: its remote name would go")); }
        return out;
    }
    if !going.is_empty() {
        match take_local(root, common, trunk, settings, gc, going, &look) {
            Ok(gone) => out.retired.extend(gone),
            Err(why) => keep(&mut out, &why),
        }
    }
    if !out.retired.is_empty() {
        let local = out.retired.iter().filter(|n| !n.starts_with(&format!("{remote}/"))).count();
        out.lines.push(format!("fab work gc: {} name(s) retired ({local} local, {} on {remote}): {}", out.retired.len(), out.retired.len() - local, out.retired.join(", ")));
    }
    out
}

/// One transaction: pin what only the reflogs name, delete each name at the tip it was judged at. All of it or none of it.
/// `look` says who is on a lane, asked after every slow read and right before the transaction; answers the names that went.
fn take_local(root: &Path, common: &Path, trunk: &str, settings: &Settings, gc: &GcGit, mut going: Vec<&(String, String)>, look: &dyn Fn() -> Option<Busy>) -> Result<Vec<String>, String> {
    let mut own: Vec<(String, BTreeSet<String>)> = Vec::new();
    for (lane, tip) in &going {
        // Read again here, right before the deletion: one that stopped reading since the look above fails closed.
        let mut tips = own_commits(common, lane, settings.retire.output_bytes).map_err(|why| format!("the reflog of {lane} did not read ({why})"))?;
        // The tip judged here is pinned whatever the reflog says: git empties a reflog file when its lines expire, so a
        // name whose reflog no longer names this tip would otherwise go with nothing holding it.
        tips.insert(tip.clone());
        own.push((lane.clone(), tips));
    }
    let all: BTreeSet<String> = own.iter().flat_map(|(_, t)| t.iter().cloned()).collect();
    // A commit git already pruned (its reflog line outlives it only in a broken store) has nothing left to pin.
    let real = if all.is_empty() { BTreeSet::new() } else { super::batch_is_commits(gc, root, &all).ok_or("a reflog's commits did not read")? };
    let off = if real.is_empty() { BTreeSet::new() } else { batch_unreached(gc, root, &real, &[trunk]).ok_or("whether the trunk holds a reflog's commits is UNKNOWN")? };
    let space = settings.retire.rescue_namespace.trim_end_matches('/');
    if !space.starts_with("refs/rescue/") { return Err("work.gc_rescue_namespace must remain below refs/rescue/".into()); }
    let busy = look().ok_or("the lease book or the worktrees did not read again before the deletion")?;
    going.retain(|(lane, _)| busy.free(lane));
    own.retain(|(lane, _)| busy.free(lane));
    if going.is_empty() { return Ok(Vec::new()); }
    let mut tx = String::from("start\n");
    for (lane, tips) in &own {
        for tip in tips.intersection(&off) {
            // `update` with no old value: the pin's own name holds the commit, so one already there is the same pin.
            tx.push_str(&format!("option no-deref\nupdate {space}/{lane}/{tip} {tip}\n"));
        }
    }
    for (lane, tip) in &going { tx.push_str(&format!("option no-deref\ndelete refs/heads/{lane} {tip}\n")); }
    tx.push_str("prepare\ncommit\n");
    let ran = gc.call(root, &["update-ref", "--stdin"], Some(tx.as_bytes()));
    if ran.ok() { Ok(going.iter().map(|(l, _)| l.clone()).collect()) } else { Err(format!("the deletion did not commit ({})", ran.err)) }
}


/// The sweep is its own step of the pass, not a gate of `work.gc_names_since`: the switch decides which NAMES end, and
/// the dead sections are left by names that ended earlier, so the switch being empty does not keep the sweep from
/// running. A read that does not answer keeps every section: whether a name is gone is UNKNOWN, and an UNKNOWN stays.
pub(super) fn sweep_config(root: &Path, common: &Path, gc: &GcGit, apply: bool) -> Names {
    let mut out = Names::default();
    let path = common.join("config");
    // Hold git's lock across the snapshot and census, not only the final write.
    struct Cleanup<'a>(Option<&'a Path>);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            if let Some(path) = self.0 { let _ = std::fs::remove_file(path); }
        }
    }
    let lock = common.join("config.lock");
    let mut cleanup = Cleanup(None);
    let file = if apply {
        match create_private(&lock) {
            Ok(f) => { cleanup.0 = Some(&lock); Some(f) }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                out.lines.push(format!("fab work gc: the config lock {} is held: the dead-section sweep waits for the next pass", lock.display()));
                return out;
            }
            Err(e) => { out.failed.push(format!("the config sweep kept every section: the lock {} could not be made ({e})", lock.display())); return out; }
        }
    } else { None };
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return out, // no config, nothing to sweep
        Err(e) => { out.failed.push(format!("the config sweep kept every section: {} did not read ({e})", path.display())); return out; }
    };
    if !meta.is_file() || meta.len() > CONFIG_LIMIT {
        out.failed.push(format!("the config sweep kept every section: {} is not a regular file or past its read limit", path.display()));
        return out;
    }
    let raw = match crate::retire::read_small(&path, CONFIG_LIMIT, true) {
        Ok(b) => b,
        Err(e) => { out.failed.push(format!("the config sweep kept every section: {} did not read ({e})", path.display())); return out; }
    };
    let text = match std::str::from_utf8(&raw) {
        Ok(t) => t,
        Err(_) => { out.failed.push(format!("the config sweep kept every section: {} is not UTF-8", path.display())); return out; }
    };
    // The `[branch "X"]` sections of the file, in order.
    let sections = branch_sections(text);
    if sections.is_empty() { return out; }
    // The names that exist: every local branch, and every branch a worktree has checked out.
    let mut alive: BTreeSet<String> = BTreeSet::new();
    let heads = gc.call(root, &["for-each-ref", "--format=%(refname)", "refs/heads/"], None);
    if !heads.ok() || !heads.err.is_empty() {
        out.failed.push("the config sweep kept every section: the local names did not read".into());
        return out;
    }
    alive.extend(heads.out.lines().filter_map(|l| l.strip_prefix("refs/heads/").map(str::to_owned)));
    let wts = gc.call(root, &["worktree", "list", "--porcelain"], None);
    if !wts.ok() || !wts.err.is_empty() {
        out.failed.push("the config sweep kept every section: the worktrees did not read".into());
        return out;
    }
    alive.extend(wts.out.lines().filter_map(|l| l.strip_prefix("branch refs/heads/").map(str::to_owned)));
    // The sections whose name no longer exists, here or in a worktree.
    let dead: Vec<&BranchSection> = sections.iter()
        .filter(|s| !alive.contains(&s.name))
        .collect();
    if dead.is_empty() { return out; }
    let names: Vec<String> = dead.iter().map(|s| s.name.clone()).collect();
    let Some(file) = file else {
        out.lines.push(format!("fab work gc: {} dead branch section(s) would go from {}: {}", names.len(), path.display(), names.join(", ")));
        return out;
    };
    // ONE rewrite: the old bytes minus the dead sections, under git's own lock.
    let mut kept = Vec::with_capacity(raw.len());
    let mut from = 0usize;
    for s in &dead {
        kept.extend_from_slice(&raw[from..s.start]);
        from = s.end;
    }
    kept.extend_from_slice(&raw[from..]);
    let mode = std::os::unix::fs::PermissionsExt::from_mode(meta.permissions().mode() & 0o7777);
    let backup = common.join(format!("config.gc-backup-{}", std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default()));
    let finish = (|| -> Result<(), String> {
        write_backup(&backup, &raw)?;
        let mut file = file;
        file.write_all(&kept).map_err(|e| format!("the config rewrite {} could not be written ({e})", lock.display()))?;
        file.sync_all().map_err(|e| format!("the config rewrite {} could not be synced ({e})", lock.display()))?;
        file.set_permissions(mode).map_err(|e| format!("the config rewrite {} could not take the old file's mode ({e})", lock.display()))?;
        drop(file);
        std::fs::rename(&lock, &path).map_err(|e| format!("the config rewrite could not be renamed over {} ({e})", path.display()))?;
        cleanup.0 = None; // After rename, config.lock may already belong to another git.
        Ok(())
    })();
    if let Err(why) = finish {
        out.failed.push(why);
        return out;
    }
    // The copies older than a day go: a copy beside a config is for a day, not forever.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or_default();
    if let Ok(entries) = std::fs::read_dir(common) {
        for e in entries.flatten() {
            let Some(secs) = e.file_name().to_string_lossy().strip_prefix("config.gc-backup-").and_then(|s| s.parse::<u64>().ok()) else { continue };
            if now.saturating_sub(secs) > CONFIG_BACKUP_KEEP_S {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    out.retired.extend(names);
    out.lines.push(format!("fab work gc: {} dead branch section(s) went from {}: {}", out.retired.len(), path.display(), out.retired.join(", ")));
    out
}

/// Most bytes accepted for `<common>/config` (16 MiB, as the orphan-said file's): a config past it is not swept.
const CONFIG_LIMIT: u64 = 16 << 20;

/// How long the pre-rewrite copy of a config stays beside it: a day.
const CONFIG_BACKUP_KEEP_S: u64 = 86_400;

/// One `[branch "X"]` section of a config file: the name it names, and the byte span it covers — the header line and
/// every line up to the next section header or the end of the file.
struct BranchSection {
    name: String,
    start: usize,
    end: usize,
}

/// Even an unknown or indented header ends the preceding section. Keep the whole file if a
/// continuation could make a value look like a header.
fn branch_sections(text: &str) -> Vec<BranchSection> {
    let bytes = text.as_bytes();
    let mut headers: Vec<usize> = Vec::new();
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        if line.ends_with("\\\n") || line.ends_with("\\\r\n") { return Vec::new(); }
        if line.trim_start().starts_with('[') {
            headers.push(offset);
        }
        offset += line.len();
    }
    let mut out = Vec::new();
    for (i, &start) in headers.iter().enumerate() {
        let end = headers.get(i + 1).copied().unwrap_or(bytes.len());
        let header = &text[start..end];
        let first = header.lines().next().unwrap_or("");
        let Some(name) = branch_header_name(first.trim_start()) else { continue };
        out.push(BranchSection { name, start, end });
    }
    out
}

/// The name a `[branch "X"]` header names, in git's own quoting: the section is `branch` and the subsection is a
/// quoted string. None when the header is not a `[branch ...]` one or does not read.
fn branch_header_name(line: &str) -> Option<String> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?.trim();
    let (name, rest) = inner.split_once(|c: char| c.is_whitespace())?;
    if name != "branch" { return None; }
    let rest = rest.trim();
    if !rest.starts_with('"') || !rest.ends_with('"') || rest.len() < 2 { return None; }
    // git's C-style unquoting of a subsection: `\"` and `\\` are the escapes a branch name can hold; any other
    // escape, or an unescaped quote inside, does not read and keeps the section.
    let quoted = &rest[1..rest.len() - 1];
    let mut chars = quoted.chars();
    let mut name = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return None,
            '\\' => match chars.next()? {
                escaped @ ('"' | '\\') => name.push(escaped),
                _ => return None,
            },
            c => name.push(c),
        }
    }
    Some(name)
}

fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    open_no_follow(path, &mut options, false)
}

/// The copy of the old config beside the rewrite: written before the rename, mode 0o600, so a rewrite that corrupts
/// nothing still has what was there to come back to.
fn write_backup(path: &Path, raw: &[u8]) -> Result<(), String> {
    let mut file = create_private(path)
        .map_err(|e| format!("the config backup {} could not be made ({e})", path.display()))?;
    file.write_all(raw).map_err(|e| format!("the config backup {} could not be written ({e})", path.display()))?;
    file.sync_all().map_err(|e| format!("the config backup {} could not be synced ({e})", path.display()))?;
    Ok(())
}
