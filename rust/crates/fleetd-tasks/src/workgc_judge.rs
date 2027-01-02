use super::*;

#[path = "workgc_step.rs"]
pub(crate) mod step;

/// The word a finished room's verdict opens with: its tree is clean and the trunk or a remote holds every commit it
/// names.
const HELD: &str = "clean, held by ";

/// Whether a room's verdict says the lane ENDED with its room: its commits are landed or pinned, or the room was abandoned with commits no branch keeps.
fn ended_with_room(why: &str) -> bool {
    why.starts_with(HELD) || why.starts_with(PINNED) || why.starts_with(ABANDONED_PINS)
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

fn recorded_lane(path: &Path, root: &Path, trunk: Option<&str>, common: Option<&Path>, gc: &GcGit, settings: &Settings) -> bool {
    let Some(admin) = room_admin(path) else { return false };
    let Some(b) = admin_branch(&admin, settings) else { return false };
    if !b.starts_with("lane/") {
        return false;
    }
    let doc = land_doc(settings);
    if doc.unreadable {
        return true;
    }
    if !doc.lanes.contains_key(&b) {
        return false;
    }
    let Some(trunk) = trunk else { return true };
    let room_common = common.map(Path::to_path_buf).or_else(|| crate::vcs::common_of(path).map(|(_, c)| c));
    let Some(room_common) = room_common else { return true };
    let Some(tip) = resolve_head_oid(path, &admin, &room_common, gc) else { return true };
    on_trunk(gc, root, trunk, &tip) != Some(false)
}

/// A landed room whose reflog's own commits go to pins. It never goes to the trash: a trashed room's admin is pruned with
/// its reflog, and those commits would be lost.
fn pins(room: &Room) -> bool { room.verdict == Verdict::Collect && pin_word(&room.why) != 0 }

static LAND_READER: std::sync::RwLock<Option<LandReader>> = std::sync::RwLock::new(None);

/// Bind the land record's read where the duties are composed (the front, once): every pass and `fleet lanes blame` asks
/// it for the doc of `work.gc_land_record`'s folder.
pub fn bind_land_reader(reader: LandReader) {
    *LAND_READER.write().unwrap_or_else(|e| e.into_inner()) = Some(reader);
}

fn land_doc(settings: &Settings) -> std::sync::Arc<LandDoc> {
    let reader = LAND_READER.read().unwrap_or_else(|e| e.into_inner()).clone();
    land_doc_with(reader, settings)
}

pub fn land_doc_for(global: &Path) -> std::sync::Arc<LandDoc> {
    let reader = LAND_READER.read().unwrap_or_else(|e| e.into_inner()).clone();
    let folder = match crate::resident::values_arc(global).get("work.gc_land_record").and_then(Value::as_str) {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return std::sync::Arc::default();
            }
            PathBuf::from(shellexpand_home(trimmed))
        }
        None => global.join("land"),
    };
    match reader {
        Some(read) => read(&folder),
        None => match fs::symlink_metadata(&folder) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => std::sync::Arc::default(),
            _ => std::sync::Arc::new(LandDoc::unreadable()),
        },
    }
}

fn land_doc_with(reader: Option<LandReader>, settings: &Settings) -> std::sync::Arc<LandDoc> {
    let raw = settings.gc_land_record.trim();
    if raw.is_empty() {
        return std::sync::Arc::default();
    }
    let folder = PathBuf::from(shellexpand_home(raw));
    match reader {
        Some(read) => read(&folder),
        None => match fs::symlink_metadata(&folder) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => std::sync::Arc::default(),
            _ => std::sync::Arc::new(LandDoc::unreadable()),
        },
    }
}

/// The landing of the commit that was handed in, by the logs.
pub(crate) fn land_of(settings: &Settings, tip: &str) -> Option<Value> {
    land_doc(settings).rows.get(tip).and_then(|row| serde_json::to_value(row).ok())
}

/// Whether a room whose HEAD the trunk holds, and whose reflog names a commit neither the trunk nor a remote holds, is a landed lane that ends now: no repository of its own, its HEAD on the trunk, and its work landed.
#[allow(clippy::too_many_arguments)] // the room's readings, each one gate
fn landed_with_private_reflog(head_held: bool, reflog_held: bool, own: Option<bool>, admin: &Path, tip: &str, roots: &BTreeSet<String>,
                              on_trunk: Option<bool>, record: &Landed, settings: &Settings) -> bool {
    head_held && !reflog_held && own == Some(false) && on_trunk == Some(true)
        && (made_here(admin, tip, settings)
            || admin_branch(admin, settings).filter(|b| b.starts_with("lane/")).and_then(|b| record.get(&b).cloned())
                .is_some_and(|tips| tips.contains(tip) || roots.iter().any(|r| tips.contains(r))))
}

#[allow(clippy::too_many_arguments)] // the room's readings, each one gate
fn ended_by_landing(room: &Path, admin: &Path, common: &Path, root: &Path, trunk: Option<&str>, grants: Option<&Grants>, gc: &GcGit, settings: &Settings, now_s: i64) -> Option<Ended> {
    let (branch, trunk) = (admin_branch(admin, settings)?, trunk?);
    let lane = branch.strip_prefix("lane/")?;
    let token = root.file_name()?.to_string_lossy().into_owned();
    let res = format!("worktree:{token}:{lane}");
    let folder = format!("worktree:{token}:{}", room.file_name()?.to_string_lossy());
    let grants = grants?;
    let grant = grants.live(&res)?;
    if folder != res && grants.live(&folder).is_some() {
        return None;
    }
    let since = grant.get("ts").and_then(Value::as_str).and_then(crate::clock::parse_stamp)?;
    let log = crate::retire::read_small(&admin.join("logs/HEAD"), settings.retire.output_bytes, true).ok()?;
    let text = String::from_utf8_lossy(&log);
    let last = reflog_time(text.lines().last()?.split('\t').next()?)?;
    let tip = resolve_head_oid(room, admin, common, gc)?;
    if (made_at(&log, &tip)? as f64) < since || now_s.saturating_sub(last) < settings.gc_landed_idle_s {
        return None;
    }
    let logs = land_doc(settings);
    (!logs.unreadable && names_the_landing(&logs, &branch, &tip) && !logs.out.contains(&tip)
        && on_trunk(gc, root, trunk, &tip) == Some(true)).then(|| (res, grant.clone()))
}

#[allow(clippy::too_many_arguments)] // the room, the proofs the pass already holds and the pane reading
fn remove_landed(room: &Room, root: &Path, state_root: &Path, settings: &Settings, gc: &GcGit, trunk: Option<&str>,
                 recheck: &dyn Fn() -> Result<(), String>, panes: crate::retire::Panes, owed: &Cell<bool>) -> Result<String, crate::retire::Keep> {
    use crate::retire::{self, Keep, Want};
    let path = room.path.as_path();
    let trunk = trunk.ok_or_else(|| "the trunk is UNKNOWN".to_owned())?;
    let admin = room_admin(path).ok_or_else(|| "its .git file did not read".to_owned())?;
    let lock = read_lock(&admin, settings).map_err(str::to_owned)?;
    let cx = retire::Cx::new(settings, state_root);
    let want = Want { kind: retire::kind(root, path).unwrap_or(retire::ELSEWHERE), phantom: false, lease_lock: lock.as_deref() };
    let custody = || -> Result<(), Keep> {
        if let Some(why) = retire::occupants(path)? {
            return Err(Keep::Refused("live-work", why));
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
        let abandoned = pin_word(&room.why) == 2;
        let pinning = !own.is_empty() && (abandoned || !own.contains(&snap.head));
        let extra_pins = (abandoned || !own.contains(&snap.head)) && (!snap.tree_roots.is_empty() || !snap.blob_roots.is_empty());
        // Once a pin is owed the room never falls back to the trash, even when the pin itself fails (demo-codex).
        owed.set(owed.get() || pinning || extra_pins);
        if let Some(tip) = own.iter().find(|tip| !pinning || (!abandoned && **tip == snap.head)) {
            return Err(Keep::Refused("not-landed", format!("commit {tip} is not on {trunk}")));
        }
        snap.roots.retain(|tip| own.contains(tip));
        let fetched = loose(&snap.fetched, &[trunk, "--remotes"])?;
        snap.fetched.retain(|tip| fetched.contains(tip));
        Ok(snap)
    };
    let mut last = |snap: &retire::Snap| -> Result<(), Keep> {
        // Somebody who came in since the scan is a room in use, not a pass that failed: the custody look names him.
        recheck().map_err(|why| custody().err().unwrap_or(Keep::Unknown(why)))?;
        if retire::lease_lock(&snap.admin, lock.as_deref(), settings.retire.output_bytes)? != snap.lease_lock {
            return Err(Keep::Refused("release-lock", "its lock changed since the scan".into()));
        }
        Ok(())
    };
    let mut remove = |snap: &retire::Snap| retire::remove_room(&cx, root, snap, lock.as_deref(), pin_word(&room.why) != 2);
    let done = retire::retire(&cx, root, path, &mut observe, &mut last, &mut remove);
    match done.kept {
        None => Ok(format!("COLLECT {}  removed: {}", path.display(), room.why)),
        Some(keep) => Err(keep),
    }
}

#[cfg(test)]
static COPY_HOOK: std::sync::Mutex<Option<CopyHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn copy_hook(point: CopyPoint) {
    if let Some(hook) = COPY_HOOK.lock().unwrap().as_ref() {
        hook(point);
    }
}

/// Iterative (allocated bytes, nodes) of a tree on disk, links never followed.
pub fn room_is_dirty(room: &Path, admin_dir: &Path, common: &Path, trunk_ignores: &dyn Fn(&str) -> String, kept_bytes: usize) -> bool {
    cache::is_dirty_cached(room, admin_dir, common, trunk_ignores, kept_bytes)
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

#[allow(clippy::too_many_arguments)]
fn phase_1_cheap_gates(
    to_judge: Vec<(PathBuf, Scope)>,
    rooms: &mut Vec<Room>,
    gc: &GcGit,
    settings: &Settings,
    root: &Path,
    grants: Option<&Grants>,
    trunk: Option<&str>,
    now_s: i64,
    owners: &[crate::retire::Lifecycle],
    repo_common_canon: Option<&Path>,
    reflog_backend_memo: &mut HashMap<PathBuf, Result<(), &'static str>>,
) -> (Vec<Phase1Room>, Vec<Phase1Room>) {
    let keep = |path: PathBuf, why: String, scope: Scope| Room { path, verdict: Verdict::Keep, why, admin: None, scope };
    let mut same_store: Vec<Phase1Room> = Vec::new();
    let mut foreign_store: Vec<Phase1Room> = Vec::new();

    for (path, scope) in to_judge {
        let Some((admin_dir, room_common, own)) = resolve_room_gitdirs(&path, gc) else {
            rooms.push(keep(path, "its status did not read, and an unread answer is not proof of safety".to_owned(), scope));
            continue;
        };
        if let Some(why) = lease_keep(&path, admin_branch(&admin_dir, settings).as_deref(), root, grants)
            .filter(|_| ended_by_landing(&path, &admin_dir, &room_common, root, trunk, grants, gc, settings, now_s).is_none()) {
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
        // BOTH scopes: `meta-017-checks` lay under `<repo>-wt`, so it was Scope::Lane (workgc.rs:1962) and an arm gated on
        // Scope::Kind never reached it. Its bound there was `lane_bound`'s hour of landed idle (`work.gc_landed_idle_s`),
        // read by `admin_idle_seconds`, which never reads `index` nor a working-tree file (workgc.rs:3276).
        //
        // The seat-home gate comes FIRST, as `kind_admits` runs it: a room a seat record names is kept by that record, and
        // a touch clock must never answer for a room another lifecycle owns. A lane room is already past that gate -- the
        // lane scan drops a seat's home before it is judged here (workgc.rs:1958) -- so this reads the same answer for
        // either scope.
        //
        // `retire::owner` gates ONLY `Scope::Kind`, where `kind_admits` already ran it at the scan (:2788) and this re-reads
        // the same answer. It must NOT gate a lane room: `retire::kind` answers `lane` for every room whose parent is
        // `<root>-wt` (retire.rs:244), so an `owner().is_none()` conjunct would keep the arm from ever firing for the very
        // room this row is about -- `meta-017-checks` lay under `<repo>-wt` and is Scope::Lane.
        if admin_branch(&admin_dir, settings).as_deref() == Some("detached")
            && seat_home(admin_branch(&admin_dir, settings).as_deref().unwrap_or("detached"), settings).is_none()
            && (scope != Scope::Kind || crate::retire::owner(root, &path, &owners).is_none())
        {
            if let Some(why) = touch_keep(&path, &admin_dir, settings, now_s) {
                rooms.push(keep(path, why, scope));
                continue;
            }
        }
        let Some(tip) = resolve_head_oid(&path, &admin_dir, &room_common, gc) else {
            rooms.push(keep(path, "it has no readable HEAD commit".to_owned(), scope));
            continue;
        };
        if trunk.is_none() {
            rooms.push(keep(path, "the trunk is UNKNOWN, so whether its commits are held elsewhere cannot be answered".to_owned(), scope));
            continue;
        }
        if let Err(why) = check_reflog_backend_cached(&path, &room_common, gc, reflog_backend_memo) {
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

    (same_store, foreign_store)
}

#[allow(clippy::too_many_arguments)]
fn phase_2_3_reachability_and_idle(
    same_store: Vec<Phase1Room>,
    gone_candidates: Vec<Phase1Gone>,
    rooms: &mut Vec<Room>,
    status_candidates: &mut Vec<StatusCandidate>,
    storage_checked: &mut Option<Option<String>>,
    ctx: &GcCtx,
    kept_bytes: usize,
    repo_common_canon: Option<&Path>,
) {
    let GcCtx { gc, settings, root, common, trunk, now_s, abandon_s, logs, asked } = *ctx;
    let keep = |path: PathBuf, why: String, scope: Scope| Room { path, verdict: Verdict::Keep, why, admin: None, scope };
    let keep_gone = |path: PathBuf, why: String, admin: PathBuf| Room {
        path,
        verdict: Verdict::Keep,
        why,
        admin: Some(admin),
        scope: Scope::Lane,
    };

    if let (false, Some(trunk), Some(repo_common)) = (same_store.is_empty() && gone_candidates.is_empty(), trunk, repo_common_canon.as_deref()) {
        let trunk_oid = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, trunk).or_else(|| {
            let r = gc.call(root, &["rev-parse", "--verify", "--quiet", trunk], None);
            let s = r.out.trim();
            (r.ok() && r.err.is_empty() && oid(s)).then(|| s.to_owned())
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

        // 2d. Batched + cached `on_trunk` ONLY for non-unpushed `Scope::Lane` rooms and those that may owe a pin.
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
            // The remote's own answer (`local-state-read-as-remote-truth`), for a commit this checkout knows nowhere
            // else: a landed room, or one a tracking ref holds, is proved without it and goes its ordinary way.
            if let Some(why) = remote_keep(&asked, &r.path, &r.tip).filter(|_| !head_held) {
                rooms.push(keep(r.path, why, r.scope));
                continue;
            }
            let reflog_held = r.roots.iter().all(|o| rem_held.get(o).copied().unwrap_or(false));
            let pinned = landed_with_private_reflog(head_held, reflog_held, r.own, &r.admin_dir,
                &r.tip, &r.roots, if trunk_unknown { None } else { trunk_held.get(&r.tip).copied() }, &logs.lanes, settings);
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
                let (window, key) = abandon_window(head_held && made_here(&r.admin_dir, &r.tip, settings), abandon_s, settings);
                match admin_idle_seconds(&r.admin_dir, now_s, r.last_event) {
                    None => rooms.push(keep(r.path, "its last move could not be read".to_owned(), r.scope)),
                    Some(secs) if secs < window => rooms.push(keep(r.path, abandoned_keep(private, &r.tip, secs, key, window), r.scope)),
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
                            bound: IdleBound::of(window, key),
                            abandoned_tip: Some(r.tip.clone()),
                            tip: r.tip,
                            landed: Some(false),
                            verdict,
                            why,
                        });
                    }
                }
                continue;
            }
            let bound = match r.scope {
                Scope::Lane => {
                    match trunk_held.get(&r.tip).copied().filter(|_| !trunk_unknown) {
                        Some(landed) => lane_bound(landed, &r.tip, &logs, settings),
                        None => {
                            rooms.push(keep(r.path, "whether its HEAD is on the trunk is UNKNOWN".to_owned(), r.scope));
                            continue;
                        }
                    }
                }
                Scope::Kind => kind_bound(root, &r.path, settings),
            };
            match admin_idle_seconds(&r.admin_dir, now_s, r.last_event) {
                None => rooms.push(keep(r.path, "its last move could not be read".to_owned(), r.scope)),
                Some(secs) if secs < bound.secs => rooms.push(keep(r.path, bound.keep_why(secs), r.scope)),
                Some(_) => {
                    let (verdict, why) = if r.scope == Scope::Kind && settings.reap_enabled != "on" {
                        (Verdict::Report, format!("{}, and idle past {}s (work.reap.enabled=report: named, not moved)", held_words(pinned, trunk), bound.secs))
                    } else {
                        (Verdict::Collect, format!("{}, and idle past {}s", held_words(pinned, trunk), bound.secs))
                    };
                    let landed = if trunk_unknown { None } else { trunk_held.get(&r.tip).copied() };
                    status_candidates.push(StatusCandidate {
                        path: r.path,
                        scope: r.scope,
                        admin_dir: r.admin_dir,
                        room_common: r.room_common,
                        linked,
                        last_event: r.last_event,
                        bound,
                        abandoned_tip: None,
                        tip: r.tip,
                        landed,
                        verdict,
                        why,
                    });
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn foreign_rooms(
    foreign_store: Vec<Phase1Room>,
    rooms: &mut Vec<Room>,
    status_candidates: &mut Vec<StatusCandidate>,
    ctx: &GcCtx,
) {
    let GcCtx { gc, settings, root, common, trunk, now_s, abandon_s, logs, asked } = *ctx;
    let keep = |path: PathBuf, why: String, scope: Scope| Room { path, verdict: Verdict::Keep, why, admin: None, scope };

    if let Some(trunk) = trunk {
        for r in foreign_store {
            let stdin = match checked_commits(gc, root, &r.roots) {
                Ok(s) => s,
                Err(why) => {
                    rooms.push(keep(r.path, why.to_owned(), r.scope));
                    continue;
                }
            };
            let Some(head_held) = held(gc, &r.path, trunk, &format!("{}\n", r.tip), false)
            else {
                rooms.push(keep(r.path, "HEAD reachability from the trunk or remote-tracking refs is UNKNOWN".to_owned(), r.scope));
                continue;
            };
            if let Some(why) = remote_keep(&asked, &r.path, &r.tip).filter(|_| !head_held) {
                rooms.push(keep(r.path, why, r.scope));
                continue;
            }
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
                            bound: IdleBound::of(abandon_s, "work.reap.abandon_days"),
                            abandoned_tip: Some(r.tip.clone()),
                            tip: r.tip,
                            landed: Some(false),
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
            let bound = match r.scope {
                Scope::Lane => match landed_lane() {
                    Some(landed) => lane_bound(landed, &r.tip, &logs, settings),
                    None => {
                        rooms.push(keep(r.path, "whether its HEAD is on the trunk is UNKNOWN".to_owned(), r.scope));
                        continue;
                    }
                },
                Scope::Kind => IdleBound::of(i64::try_from(settings.reap_min_idle_h).unwrap_or(i64::MAX).saturating_mul(3_600), "6h reap idle bound"),
            };
            match admin_idle_seconds(&r.admin_dir, now_s, r.last_event) {
                None => rooms.push(keep(r.path, "its last move could not be read".to_owned(), r.scope)),
                Some(secs) if secs < bound.secs => rooms.push(keep(r.path, bound.keep_why(secs), r.scope)),
                Some(_) => {
                    let (verdict, why) = if r.scope == Scope::Kind && settings.reap_enabled != "on" {
                        (Verdict::Report, format!("{}, and idle past {}s (work.reap.enabled=report: named, not moved)", held_words(pinned, trunk), bound.secs))
                    } else {
                        (Verdict::Collect, format!("{}, and idle past {}s", held_words(pinned, trunk), bound.secs))
                    };
                    status_candidates.push(StatusCandidate {
                        path: r.path,
                        scope: r.scope,
                        admin_dir: r.admin_dir,
                        room_common: r.room_common,
                        linked,
                        last_event: r.last_event,
                        bound,
                        abandoned_tip: None,
                        tip: r.tip,
                        landed: None,
                        verdict,
                        why,
                    });
                }
            }
        }
    }
}

/// Whose removal an explicit release of `room` is: its lane's own (`lane`), or a lane room cut elsewhere, which this pass
/// admits by kind. None keeps the folder: a seat's home, a peek, or a room another lifecycle removes.
pub(crate) fn release_kind(root: &Path, state_root: &Path, room: &Path, settings: &Settings) -> Option<&'static str> {
    if let Some(kind) = crate::retire::kind(root, room) {
        return (kind == "lane").then_some(kind);
    }
    let owners = crate::retire::lifecycles(root, state_root, &fleetd_infra::fabhome::process_env);
    kind_admits(room, &room_admin(room)?, root, settings, &owners).ok().map(|()| crate::retire::ELSEWHERE)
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
            if !head.ok() || !head.err.is_empty() || !oid(t) {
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

/// Live uncached safety recheck for one room immediately before `collect()` or `remove_landed()`
/// moves/removes it. Never consults the scan-path clean cache and evicts any stale clean entry if
/// live `git status --porcelain` finds uncommitted work or fails.
#[allow(clippy::too_many_arguments)]
fn verdict_for_live(room: &Path, root: &Path, gc: &GcGit, now_s: i64, trunk: Option<&str>, common: Option<&Path>, settings: &Settings, grants: Option<&Grants>, scope: Scope) -> (Verdict, String, Option<PathBuf>) {
    let keep = |why: String| (Verdict::Keep, why, None);
    if let Some((admin_dir, _, _)) = resolve_room_gitdirs(room, gc) {
        if admin_branch(&admin_dir, settings).as_deref() == Some("detached")
            && seat_home(admin_branch(&admin_dir, settings).as_deref().unwrap_or("detached"), settings).is_none()
        {
            if let Some(why) = touch_keep(room, &admin_dir, settings, now_s) {
                return keep(why);
            }
        }
    }
    let status = gc.call(room, &["status", "--porcelain"], None);
    if !status.ok() || !status.err.is_empty() {
        cache::evict_clean(room);
        return keep("its status did not read, and an unread answer is not proof of safety".to_owned());
    }
    if uncommitted(gc, room, &status.out, || trunk_ignores(gc, root).1) {
        cache::evict_clean(room);
        return keep("it holds uncommitted work".to_owned());
    }
    let Some((admin_dir, room_common, own)) = resolve_room_gitdirs(room, gc) else {
        return keep("its last move could not be read: its HEAD reflog path did not read".to_owned());
    };
    if let Some(why) = lease_keep(room, admin_branch(&admin_dir, settings).as_deref(), root, grants)
        .filter(|_| ended_by_landing(room, &admin_dir, &room_common, root, trunk, grants, gc, settings, now_s).is_none()) {
        return keep(why.to_owned());
    }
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
    // As in the scan: a commit neither the trunk nor a tracking ref holds asks the remote, in ONE `ls-remote` for this
    // room. Neither a remote that named it nor one that did not read may make the room eligible.
    if !head_held {
        let asked = remote_asks(gc.git, &[AskRoom { path: room.to_path_buf(), admin: admin_dir.clone(), ask_from: room.to_path_buf() }], settings);
        if let Some(why) = remote_keep(&asked, room, &tip) {
            return keep(why);
        }
    }
    let pinned = landed_with_private_reflog(head_held, reflog_held, own, &admin_dir, &tip, &roots,
        if head_held && !reflog_held { on_trunk(gc, root, trunk, &tip) } else { None }, &land_doc(settings).lanes, settings);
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
        // As in the scan: a foreign store's room waits the whole window, since retire cannot pin for it.
        let (window, key) = abandon_window(head_held && same_store && made_here(&admin_dir, &tip, settings), abandon_s, settings);
        return match idle_seconds_fast(room, &admin_dir, now_s, last_event) {
            None => keep("its last move could not be read".to_owned()),
            Some(secs) if secs < window => keep(abandoned_keep(private, &tip, secs, key, window)),
            Some(secs) if settings.reap_enabled != "on" => (Verdict::Report, abandoned_why(private, secs, true), linked),
            Some(secs) => (Verdict::Collect, abandoned_why(private, secs, false), linked),
        };
    }
    let landed = || -> Option<bool> {
        if fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, trunk).as_deref() == Some(tip.as_str()) {
            return Some(true);
        }
        on_trunk(gc, root, trunk, &tip)
    };
    let bound = match scope {
        Scope::Lane => match landed() {
            Some(landed) => lane_bound(landed, &tip, &land_doc(settings), settings),
            None => return keep("whether its HEAD is on the trunk is UNKNOWN".to_owned()),
        },
        Scope::Kind => kind_bound(root, room, settings),
    };
    match idle_seconds_fast(room, &admin_dir, now_s, last_event) {
        None => keep("its last move could not be read".to_owned()),
        Some(secs) if secs < bound.secs => keep(bound.keep_why(secs)),
        Some(_) if scope == Scope::Kind && settings.reap_enabled != "on" => {
            (Verdict::Report, format!("{}, and idle past {}s (work.reap.enabled=report: named, not moved)", held_words(pinned, trunk), bound.secs), linked)
        }
        Some(_) => (Verdict::Collect, format!("{}, and idle past {}s", held_words(pinned, trunk), bound.secs), linked),
    }
}
