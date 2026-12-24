//! The names a landed lane leaves: its local branch and its branch on the trunk's remote go in the pass that took its room.
//!
//! OFF UNTIL A HOST SAYS FROM WHEN. `work.gc_names_since` (an ISO time) is the switch and the floor: empty keeps every name.
//! A name goes when its room went in this pass, or when no room has it and it was made at or after that time (its branch's
//! first reflog line; a name with no reflog has no age and stays) and unmoved past `work.gc_landed_idle_s`, so a claim
//! that has cut its branch and not yet its room loses nothing. Names older than the floor are somebody's to go through.
//! Remote names go only from a remote whose URL `work.gc_names_remotes` lists, so a shared or public repository's never do.
//!
//! WHAT MUST HOLD, EACH TIME: the name is `lane/*`; the trunk holds its tip, here and on the remote (one side ahead is a
//! lane still at work, and both stay); no worktree has it checked out; no live lease
//! names it. Commits only its reflog names (an amend, a reset) are pinned under `work.gc_rescue_namespace` first, as a
//! room's are, since the reflog goes with the name. Each deletion names the tip it was judged at, so a name that moved in
//! between stays: `update-ref` compares it here, `--force-with-lease` on the remote. An answer that does not read keeps all.

use super::{admin_branch, batch_unreached, cache, check_reflog_backend, idle_seconds_fast, is_oid, made_here, read_head_reflog, resolve_room_gitdirs, GcGit, Room, Verdict, STANDING_S};
use crate::custody::{Book, Grants};
use crate::settings::Settings;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Most names one pass takes, here and on the remote each: one bounded transaction and one bounded push.
const PER_PASS: usize = 200;

/// Most lanes one pass pushes, each by its own `git push` so one the push hook refuses holds back no other.
const PUSHES_PER_PASS: usize = 16;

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
    let (Some(off), Some(far)) = (batch_unreached(gc, root, &all, &[trunk, "--remotes"]), refs(gc, root, &format!("refs/remotes/{remote}/lane/"))) else {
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
    let (found, complete) = crate::board::occupants(&keys);
    if !complete {
        out.failed.push("no lane pushed: occupancy UNKNOWN (the process census is incomplete)".into());
        return out;
    }
    let census = match panes() {
        Ok(c) => c,
        Err(why) => {
            out.failed.push(format!("no lane pushed: pane binding UNKNOWN ({why})"));
            return out;
        }
    };
    for (r, branch, tip, _) in ready.into_iter().filter(|t| {
        let key = t.0.path.to_string_lossy();
        found.get(key.as_ref()).is_none_or(Vec::is_empty)
            && census.at(&t.0.path).is_empty()
            && !crate::retire::runs_from(&t.0.path)
    }).take(PUSHES_PER_PASS) {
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
        let seat = gc.call(root, &["log", "-1", "--format=%(trailers:key=Fleet-Seat,valueonly)", tip], None);
        let seat = seat.out.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default().to_owned();
        out.lines.push(format!("  PUSH    {branch}  {}: its commits are on {remote}/{branch} now", r.path.display()));
        out.rows.push(json!({"branch": branch, "path": r.path.display().to_string(), "seat": seat}));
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
    let bytes = crate::retire::read_small(&common.join("logs").join(name), cap, true).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    if text.is_empty() || !text.ends_with('\n') { return None; }
    let (mut made, mut moved) = (None, 0);
    let mut tips = BTreeSet::new();
    for line in text.lines() {
        let len = line.split(' ').next()?.len();
        let (old, new) = crate::retire::reflog_line(line, len)?;
        let at = super::parse_reflog_header(line.split('\t').next()?)?.0;
        made.get_or_insert(at);
        moved = moved.max(at);
        tips.extend([old, new].into_iter().filter(|o| o.bytes().any(|b| b != b'0')));
    }
    Some((made?, moved, tips))
}

/// `{name: tip}` of every ref under `prefix`; None when git did not answer.
fn refs(gc: &GcGit, root: &Path, prefix: &str) -> Option<BTreeMap<String, String>> {
    let ran = gc.call(root, &["for-each-ref", "--format=%(objectname) %(refname)", prefix], None);
    if !ran.ok() || !ran.err.is_empty() { return None; }
    ran.out.lines().map(|l| l.split_once(' ').filter(|(o, _)| is_oid(o)).map(|(o, n)| (n.to_owned(), o.to_owned()))).collect()
}

/// Every branch a worktree has checked out, or is rebasing or bisecting; None when git did not answer.
fn in_use(gc: &GcGit, root: &Path) -> Option<BTreeSet<String>> {
    let ran = gc.call(root, &["for-each-ref", "--format=%(worktreepath)%09%(refname)", "refs/heads/lane/"], None);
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

/// Take the landed names (see the module's rules). `ended` are the `lane/*` branches whose rooms this pass removed.
#[allow(clippy::too_many_arguments)] // the pass's own readings
pub(super) fn retire(state_root: &Path, root: &Path, common: Option<&Path>, trunk: Option<&str>, settings: &Settings, gc: &GcGit,
                     ended: &BTreeSet<String>, now_s: i64, apply: bool) -> Names {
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
    let look = || Busy::read(state_root, root, settings, gc);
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
    let far = if remote.is_empty() { Some(BTreeMap::new()) } else { refs(gc, root, &format!("{tracked}lane/")) };
    let (Some(local), Some(far)) = (refs(gc, root, "refs/heads/lane/"), far) else {
        keep(&mut out, "the lane names did not read");
        return out;
    };
    let cap = settings.retire.output_bytes;
    let young = |name: &str| reflog(common, name, cap)
        .is_some_and(|(made, moved, _)| made as f64 >= since && now_s - moved >= settings.gc_landed_idle_s);
    let here: Vec<(String, String)> = local.iter().filter_map(|(n, tip)| Some((n.strip_prefix("refs/heads/")?.to_owned(), tip.clone())))
        .filter(|(lane, _)| busy.free(lane) && (ended.contains(lane) || young(&format!("refs/heads/{lane}")))).collect();
    let listed = listed(gc, root, remote, settings);
    let there: Vec<(String, String)> = far.iter().filter(|_| listed).filter_map(|(n, tip)| Some((n.strip_prefix(&tracked)?.to_owned(), tip.clone())))
        .filter(|(lane, _)| busy.free(lane) && (ended.contains(lane) || here.iter().any(|(l, _)| l == lane) || young(&format!("{tracked}{lane}")))).collect();
    if here.is_empty() && there.is_empty() { return out; }
    // Both sides of each lane, whichever is up for it.
    let sides = |lane: &str| [local.get(&format!("refs/heads/{lane}")), far.get(&format!("{tracked}{lane}"))].into_iter().flatten().cloned();
    let tips: BTreeSet<String> = here.iter().chain(&there).flat_map(|(lane, _)| sides(lane)).collect();
    let Some(off) = batch_unreached(gc, root, &tips, &[trunk]) else {
        keep(&mut out, "whether the trunk holds their tips is UNKNOWN");
        return out;
    };
    let landed = |mut v: Vec<(String, String)>| { v.retain(|(lane, _)| sides(lane).all(|tip| !off.contains(&tip))); v.truncate(PER_PASS); v };
    let (here, mut there) = (landed(here), landed(there));
    // Whether the trunk holds them took a while to say; who is on them is asked again before the push.
    if apply && !there.is_empty() {
        let Some(busy) = look() else {
            keep(&mut out, "the lease book or the worktrees did not read again before the push");
            return out;
        };
        there.retain(|(lane, _)| busy.free(lane));
    }
    // The remote first: a name still here is judged again next pass, so a push that fails is asked again.
    let mut stay: BTreeSet<&str> = BTreeSet::new();
    if apply && !there.is_empty() {
        let mut args = vec!["push".to_owned(), "--porcelain".to_owned()];
        args.extend(there.iter().map(|(l, tip)| format!("--force-with-lease=refs/heads/{l}:{tip}")));
        args.push(remote.to_owned());
        args.extend(there.iter().map(|(l, _)| format!(":refs/heads/{l}")));
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        let ran = gc.git.run_remote(root, &words);
        for (lane, _) in &there {
            // One `-\t:refs/heads/<lane>\t[deleted]` line for each name the remote took away.
            if ran.out.lines().any(|l| l.starts_with('-') && l.split('\t').nth(1) == Some(&format!(":refs/heads/{lane}"))) {
                out.retired.push(format!("{remote}/{lane}"));
            } else {
                stay.insert(lane);
            }
        }
        if !stay.is_empty() {
            let why = format!("{} landed name(s) stay on {remote}: {}", stay.len(), ran.err.lines().last().unwrap_or("the push named no reason"));
            out.lines.push(format!("fab work gc: {why}"));
            out.failed.push(why);
        }
    }
    let there_names: BTreeSet<&str> = there.iter().map(|(l, _)| l.as_str()).collect();
    let going: Vec<&(String, String)> = here.iter().filter(|(l, _)| {
        !stay.contains(l.as_str()) && !(listed && far.contains_key(&format!("{tracked}{l}")) && !there_names.contains(l.as_str()))
    }).collect();
    if !apply {
        for (lane, _) in going { out.lines.push(format!("  NAME    {lane}  landed, no room and no lease: its local name would go")); }
        for (lane, _) in &there { out.lines.push(format!("  NAME    {remote}/{lane}  landed, no room and no lease: its remote name would go")); }
        return out;
    }
    if going.is_empty() { return out; }
    match take_local(root, common, trunk, settings, gc, going, &look) {
        Ok(gone) => out.retired.extend(gone),
        Err(why) => keep(&mut out, &why),
    }
    if !out.retired.is_empty() {
        out.lines.push(format!("fab work gc: {} landed name(s) retired: {}", out.retired.len(), out.retired.join(", ")));
    }
    out
}

/// One transaction: pin what only the reflogs name, delete each name at the tip it was judged at. All of it or none of it.
/// `look` says who is on a lane, asked after every slow read and right before the transaction; answers the names that went.
fn take_local(root: &Path, common: &Path, trunk: &str, settings: &Settings, gc: &GcGit, mut going: Vec<&(String, String)>, look: &dyn Fn() -> Option<Busy>) -> Result<Vec<String>, String> {
    let mut own: Vec<(String, BTreeSet<String>)> = Vec::new();
    for (lane, _) in &going {
        let name = format!("refs/heads/{lane}");
        // Only a provably absent reflog names no commit; any unreadable one fails closed.
        match common.join("logs").join(&name).symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("the reflog of {lane} did not read ({e})")),
            Ok(_) => {}
        }
        let (_, _, tips) = reflog(common, &name, settings.retire.output_bytes).ok_or_else(|| format!("the reflog of {lane} did not read"))?;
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