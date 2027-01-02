
use super::*;

/// What a git run said when it did not read: git's own line, or its exit code when it said nothing.
pub(crate) fn unread_why(ran: &crate::git::Ran) -> String {
    ran.err
        .lines()
        .next()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map_or_else(|| format!("rc {}", ran.code), str::to_owned)
}

pub(crate) const LANE_SHAPE: &str = "[A-Za-z0-9._-]{1,64}\\Z";

pub(crate) fn lane_ok(word: &str) -> bool {
    (1..=64).contains(&word.len())
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(crate) fn binding(
    grant: &Grant,
    seat: &str,
    lease: Option<&str>,
    session: Option<&str>,
) -> Option<String> {
    let word = |k: &str| grant.get(k).and_then(Value::as_str);
    let lease_ok = !lease.is_none_or(str::is_empty) && word("lease") == lease;
    // The holder is asked FIRST, because it is the answer that decides whether a missing lease is allowed:
    // `fab work release LANE` works on the name alone when the seat releases its OWN lane, and never for
    // another seat. A seat that does NOT hold the grant still needs the lease first so the refusal does not
    // name the holder without checking what the caller presented. When a lease id IS presented (e.g.
    // `release --lease WRONG` or `give_back` rolling back a specific token), it must still match.
    if word("holder") != Some(seat) {
        if !lease_ok {
            return Some("the granting lease id".into());
        }
        return Some(format!(
            "the holding seat ({})",
            word("holder").unwrap_or("None")
        ));
    }
    if lease.is_some() && !lease_ok {
        return Some("the granting lease id".into());
    }
    match (word("session"), session) {
        (Some(held), Some(now)) if !held.is_empty() && held != now => {
            Some("the granting session".into())
        }
        _ => None,
    }
}

/// One registered worktree: its path, branch and lock reason.
pub(crate) struct Room {
    pub(crate) path: String,
    pub(crate) admin: PathBuf,
    pub(crate) branch: Option<String>,
    pub(crate) head: Option<String>,
    pub(crate) locked: Option<String>,
}

/// Whether the lane's folder is gone while git still has it on record (removed by hand). Its parent must stand: a disk
/// that is not mounted is not a folder somebody removed.
pub(crate) fn folder_gone(room: &Room, branch: &str) -> bool {
    let path = Path::new(&room.path);
    room.branch.as_deref() == Some(&format!("refs/heads/{branch}"))
        && crate::retire::absent(path)
        && path.parent().is_some_and(Path::is_dir)
}

/// Read a small regular worktree metadata file without following symlinks.
pub(crate) fn read_wt_meta(path: &Path) -> Result<Option<String>, Stop> {
    match fleetd_infra::fs::read_no_follow(path, 4096, false) {
        Ok((bytes, false)) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| Stop::Refused(format!("fab work: the worktree registry is UNKNOWN ({e}); nothing changed"), 1)),
        Ok((_, true)) => refused(
            format!("fab work: the worktree registry is UNKNOWN ({} exceeds 4096 bytes); nothing changed", path.display()),
            1,
        ),
        Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => Ok(None),
        Err(e) => refused(
            format!("fab work: the worktree registry is UNKNOWN ({}); nothing changed", crate::text::strerror(&e)),
            1,
        ),
    }
}

/// Read ONLY one worktree's admin dir (`<common>/worktrees/<id>`) without scanning any other worktree.
pub(crate) fn read_room_admin(git: &Git, root: &Path, admin: &Path, path_str: &str) -> Result<Room, Stop> {
    let head_body = read_wt_meta(&admin.join("HEAD"))?
        .ok_or_else(|| Stop::Refused(format!("fab work: the worktree registry is UNKNOWN ({}/HEAD missing); nothing changed", admin.display()), 1))?;
    let head_line = head_body.trim();
    let (branch, head) = if let Some(rest) = head_line.strip_prefix("ref:") {
        let target = rest.trim().to_owned();
        let sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, &target)
            .or_else(|| {
                let ran = git.run(root, &["rev-parse", "--verify", "-q", "--end-of-options", &target]);
                ran.ok().then_some(ran.out).filter(|s| !s.is_empty())
            });
        (Some(target), sha)
    } else if !head_line.is_empty() {
        (None, Some(head_line.to_owned()))
    } else {
        (None, None)
    };
    let locked = read_wt_meta(&admin.join("locked"))?.map(|body| {
        let trimmed = body.trim();
        if trimmed.is_empty() {
            "locked".to_owned()
        } else {
            trimmed.to_owned()
        }
    });
    Ok(Room {
        path: path_str.to_owned(),
        admin: admin.to_path_buf(),
        branch,
        head,
        locked,
    })
}

/// Verify `<admin>/gitdir` points back to `<cand>/.git`.
pub(crate) fn admin_matches_dot_git(admin: &Path, dot_git: &Path) -> Result<bool, Stop> {
    let Some(back) = read_wt_meta(&admin.join("gitdir"))? else {
        return Ok(false);
    };
    let back_path = Path::new(back.trim());
    if back_path == dot_git {
        return Ok(true);
    }
    match (
        back_path.parent().and_then(|p| std::fs::canonicalize(p).ok()),
        dot_git.parent().and_then(|p| std::fs::canonicalize(p).ok()),
    ) {
        (Some(a), Some(b)) => Ok(a == b && back_path.file_name() == dot_git.file_name()),
        _ => Ok(false),
    }
}

/// Direct O(1) lookup of a single lane worktree at `path_str` — reads ONLY that lane's `.git` link and admin dir
/// under `<common>/worktrees/`, never spawning `git worktree list` or scanning unrelated worktrees.
pub(crate) fn room_at_path(git: &Git, root: &Path, common: &Path, lane: &str, path_str: &str) -> Result<Option<Room>, Stop> {
    let cand = Path::new(path_str);
    let dot_git = cand.join(".git");
    let worktrees_dir = common.join("worktrees");

    if std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_file()) {
        if let Some(body) = read_wt_meta(&dot_git)? {
            if let Some(admin_real) = crate::gitread::gitdir_from_bytes(cand, body.as_bytes()) {
                if let Ok(wt_dir_real) = std::fs::canonicalize(&worktrees_dir) {
                    if admin_real.parent() == Some(wt_dir_real.as_path())
                        && std::fs::symlink_metadata(&admin_real).is_ok_and(|m| m.is_dir())
                        && admin_matches_dot_git(&admin_real, &dot_git)?
                    {
                        return Ok(Some(read_room_admin(git, root, &admin_real, path_str)?));
                    }
                }
            }
        }
        return Ok(None);
    }

    // Prunable / removed-directory fallback: check ONLY this lane's own admin dir names (O(1), never read_dir).
    for suffix in 0u8..=9 {
        let id = if suffix == 0 {
            lane.to_owned()
        } else {
            format!("{lane}{suffix}")
        };
        let admin = worktrees_dir.join(&id);
        if std::fs::symlink_metadata(&admin).is_ok_and(|m| m.is_dir()) && admin_matches_dot_git(&admin, &dot_git)? {
            return Ok(Some(read_room_admin(git, root, &admin, path_str)?));
        }
    }
    Ok(None)
}

/// The words every wrong-branch refusal carries: the lane-fill pass reads them to skip that row and name the folder.
pub(crate) const OFF_LANE: &str = ", not the lease branch lane/";

pub(crate) fn off_lane(room: &Room, lane: &str) -> String {
    format!(
        "holds {}{OFF_LANE}{lane}{}",
        room.branch.as_deref().unwrap_or("a detached HEAD"),
        room.head
            .as_deref()
            .map(|h| format!(" (HEAD at {})", crate::text::cut(h, 12)))
            .unwrap_or_default()
    )
}

pub(crate) fn switch_back(path: &str, lane: &str) -> String {
    format!("git -C {path} switch lane/{lane}")
}

/// The registered room that has `lane/<lane>` checked out, wherever its folder is: git lets one room at a time hold a
/// branch. Reads each registry record's HEAD and no room.
pub(crate) fn room_by_branch(git: &Git, root: &Path, common: &Path, lane: &str) -> Result<Option<Room>, Stop> {
    let want = format!("ref: refs/heads/lane/{lane}");
    let entries = match std::fs::read_dir(common.join("worktrees")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return refused(format!("fab work: the worktree registry is UNKNOWN ({}); nothing changed", crate::text::strerror(&e)), 1),
    };
    for entry in entries {
        let admin = entry.map_err(|e| Stop::Refused(format!("fab work: the worktree registry is UNKNOWN ({}); nothing changed", crate::text::strerror(&e)), 1))?.path();
        if read_wt_meta(&admin.join("HEAD"))?.is_none_or(|head| head.trim() != want) {
            continue;
        }
        let back = read_wt_meta(&admin.join("gitdir"))?.unwrap_or_default();
        let Some(path) = Path::new(back.trim()).parent().filter(|p| p.is_absolute() && p.is_dir()) else { continue };
        let path = path.to_string_lossy().into_owned();
        return room_at_path(git, root, common, lane, &path);
    }
    Ok(None)
}

pub(crate) fn room_of(git: &Git, root: &Path, lane: &str, held: bool) -> Result<(String, Option<Room>), Stop> {
    let Some((_, common)) = crate::vcs::common_of(root) else {
        return refused(
            "fab work: the worktree registry is UNKNOWN (checkout git directory unreadable); nothing changed",
            1,
        );
    };
    let base = format!("{}-wt", root.display());
    for cand in [format!("{base}/{lane}"), format!("{base}/seats/{lane}")] {
        let Some(room) = room_at_path(git, root, &common, lane, &cand)? else {
            continue;
        };
        let path = room.path.clone();
        if room.branch.as_deref() != Some(&format!("refs/heads/lane/{lane}")) && !held {
            return refused(
                format!(
                    "fab work: room {path} {}; nothing claimed. If it is this lane's room, put it back on its lane (commit its work first): {}, then claim again",
                    off_lane(&room, lane),
                    switch_back(&path, lane)
                ),
                1,
            );
        }
        return Ok((path, Some(room)));
    }
    if let Some(room) = room_by_branch(git, root, &common, lane)? {
        return Ok((room.path.clone(), Some(room)));
    }
    Ok((format!("{base}/{lane}"), None))
}

/// What a refusal says while another read is at the repository: nothing was decided, the next ask may go through.
pub(crate) const BUSY: &str = "holds the kept git answers";

pub(crate) fn board_busy(held_by: &str) -> String {
    format!("{held_by} {BUSY} past {}ms; ask again", crate::settings::BOARD_WARM_WAIT.as_millis())
}

/// `f` over the repository as the board reads it, through the resident's kept answers (one per duty).
pub(crate) fn with_repo<T>(resident: &mut crate::board::Resident, st: &Settings, git: &Git, root: &Path, f: impl FnOnce(&mut crate::vcs::Repo) -> T) -> Result<T, String> {
    let (_, common) = crate::vcs::common_of(root).ok_or("the checkout's git directory does not read")?;
    let b = &st.board;
    let caps = crate::vcs::CAPS;
    let walk = Git { timeout: b.walk_timeout };
    let mut repo = crate::vcs::Repo::new(resident.kept(st), git, &walk, root.to_path_buf(), common, caps, b.watch_max);
    Ok(f(&mut repo))
}

/// O(log N) loose-or-packed ref resolution via `revlist_cache` without opening `.git/config`, falling back to
/// `git rev-parse` when loose/packed state is uncertain or when a test overrides the git binary.
pub(crate) fn resolve_ref_fast(git: &Git, root: &Path, full_ref: &str) -> Option<String> {
    if !crate::git::has_git_bin_override() {
        if let Some(sha) = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, full_ref) {
            return Some(sha);
        }
        if let Some((_, common)) = crate::vcs::common_of(root) {
            let loose_missing = matches!(
                std::fs::symlink_metadata(common.join(full_ref)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            );
            if loose_missing {
                use fleetd_infra::revlist_cache::{lookup_packed_ref_status, PackedRefStatus};
                if matches!(
                    lookup_packed_ref_status(&common, full_ref),
                    PackedRefStatus::Absent | PackedRefStatus::Missing
                ) {
                    return None;
                }
            }
        }
    }
    let ran = git.run(root, &["rev-parse", "--verify", "-q", "--end-of-options", full_ref]);
    ran.ok().then_some(ran.out).filter(|s| !s.is_empty())
}

/// The trunk a new room is cut from: reads ONLY this repository's trunk declaration/refs directly via `Kept::direct` (in-process `gitfiles` with live git fallback), never acquiring `tasks.board`'s shared resident lock or waiting on a `work.list` refill.
#[cfg(test)]
pub(crate) fn trunk(_tasks: &crate::Tasks, st: &Settings, git: &Git, root: &Path, lane: &str) -> Result<String, String> {
    trunk_with_ref(_tasks, st, git, root, lane, None)
}

pub(crate) fn trunk_with_ref(
    _tasks: &crate::Tasks,
    st: &Settings,
    git: &Git,
    root: &Path,
    lane: &str,
    pre_ref: Option<Result<String, String>>,
) -> Result<String, String> {
    let reference = match pre_ref {
        Some(res) => res?,
        None => {
            let (_, common) = crate::vcs::common_of(root)
                .ok_or("the checkout's git directory does not read, so a fresh room has no base")?;
            let mut kept = crate::kept::Kept::direct(st.board.git_file_bytes);
            let b = &st.board;
            let caps = crate::vcs::CAPS;
            let walk = Git { timeout: b.walk_timeout };
            let mut repo = crate::vcs::Repo::new(&mut kept, git, &walk, root.to_path_buf(), common, caps, 0);
            repo.trunk_read(false)?.0
        }
    };
    if reference.is_empty() {
        return Err("the trunk does not resolve here, so a fresh room has no base".into());
    }
    let full = crate::vcs::trunk_ref_full(&reference)
        .filter(|r| valid_full_ref(r))
        .ok_or_else(|| format!("fab work claim: the trunk {reference} names an unsafe remote or branch; nothing claimed."))?;
    let at = crate::vcs::shlex_quote(&root.display().to_string());
    let qlane = crate::vcs::shlex_quote(lane);
    if let Some(rest) = full.strip_prefix("refs/remotes/") {
        let (remote, branch) = rest.split_once('/').ok_or_else(|| {
            format!("fab work claim: the trunk {reference} names an unsafe remote or branch; nothing claimed.")
        })?;
        let spec = format!("+refs/heads/{branch}:{full}");
        let held = || fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, &full);
        let before = held();
        let fetch = || {
            let ran = git.run_remote(root, &["fetch", "--quiet", "--end-of-options", remote, &spec]);
            if ran.ok() { Ok(()) } else if ran.err.trim().is_empty() { Err(format!("rc {}", ran.code)) } else { Err(ran.err) }
        };
        if let Err(said) = fleetd_infra::trunk::past_other_fetches(fetch, || held() != before, None) {
            let first = said.lines().next().map(str::trim).unwrap_or_default();
            if said.contains("couldn't find remote ref") {
                return Err(format!(
                    "fab work claim: remote {remote} has no branch {branch} ({first}), so the trunk {reference} cannot be fetched; nothing claimed. Next: cut from a commit here (`fab work claim {qlane} --at <sha> --repo {at}`), or set this repository's trunk (`git -C {at} config --local fab.trunkRef refs/heads/<branch>`, and `fab.trunkRemote <remote>|.` if not on {remote})"
                ));
            }
            if !git.run(root, &["config", "--get", &format!("remote.{remote}.url")]).ok() {
                return Err(format!(
                    "fab work claim: remote {remote} is not configured here ({first}), so the trunk {reference} cannot be fetched; nothing claimed. Next: cut from a commit here (`fab work claim {qlane} --at <sha> --repo {at}`), or set this repository's trunk (`git -C {at} config --local fab.trunkRemote <remote>` and `fab.trunkRef refs/heads/<branch>`)"
                ));
            }
            return Err(format!("fab work claim: the trunk {reference} could not be fetched ({first}), and a room cut from this checkout's last fetch may be behind the trunk; nothing claimed. Next: git fetch {remote}"));
        }
    }
    // Fetched above: resolve the exact trunk ref directly via loose/packed-refs without re-reading unsettled `.git/config`.
    if !crate::git::has_git_bin_override() {
        if let Some(sha) = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, &full).filter(|s| oid(s)) {
            return Ok(sha);
        }
    }
    if let Some(start) = fleetd_infra::trunk::start_from(root, None)?.filter(|t| t.name == full && oid(&t.sha)) {
        return Ok(start.sha);
    }
    let proved = git.run(root, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{full}^{{commit}}")]);
    if !proved.ok() || !oid(&proved.out) {
        return Err(format!(
            "fab work claim: the trunk {reference} ({full}) did not resolve to a commit; nothing claimed. Next: cut from a commit here (`fab work claim {qlane} --at <sha> --repo {at}`), or set this repository's trunk (`git -C {at} config --local fab.trunkRef refs/heads/<branch>`)"
        ));
    }
    Ok(proved.out)
}

/// `occupied` is the census's own answer read before this ran. A claim NEVER moves a folder that somebody works in, clean
/// or not: where there is an occupant the room is left exactly as it is and nothing is pushed to the notes (the occupancy
/// arm says what has to happen first); `out` takes the one line that says how far the lane stands from the trunk, so the
/// caller can say it on the answer's own line beside the claim's four fields.
///
/// `held`: a live lease stands on the lane, so this claim renews it and takes nothing back. The folder is not moved: a
/// room cut with `--at` stands behind main on purpose.
#[allow(clippy::too_many_arguments)]
pub(crate) fn taken_back(tasks: &crate::Tasks, settings: &Settings, git: &Git, root: &Path, path: &str, notes: &mut Vec<String>, occupied: Result<Option<String>, Keep>, held: bool, out: &mut Option<String>) {
    let Ok(occupied) = occupied else {
        *out = Some(format!("fab work: occupancy of {path} is UNKNOWN (process census unreadable); the folder is left as it is and main is not merged into it"));
        return;
    };
    let Some(Apart { trunk_ref, trunk_sha, tip, behind, ahead: not_on_main }) = apart(settings, git, root, path) else { return };
    let room = Path::new(path);
    let short = crate::vcs::trunk_ref_full(&trunk_ref).map(|r| r.trim_start_matches("refs/remotes/").to_owned()).unwrap_or_else(|| trunk_ref.clone());
    let main_word = short.rsplit('/').next().unwrap_or(&short);
    if let Some(held) = occupied {
        // The folder stays where it is: nobody merges into a room a live process stands in.
        *out = Some(format!(
            "fab work: old lane: {behind} behind main ({short}), {not_on_main} commits not on main; the room is OCCUPIED ({held}), so the folder is left as it is and main is not merged into it: finish or move that work out, then `git -C {path} merge {short}`"
        ));
        return;
    }
    // What was READ of the old lane, not what was done with it: this claim may still refuse below, so nothing has been
    // taken back here. A lane standing exactly on main stands nowhere from it: there is nothing read and no line.
    if behind != 0 || not_on_main != 0 {
        notes.push(format!("fab work: NOTE old lane: {behind} behind main ({short}), {not_on_main} commits not on main"));
    }
    if behind == 0 {
        return;
    }
    let dirt = dirty_of(git, path);
    let mut why = String::new();
    if not_on_main == 0 && !held && !dirt.kept() {
        match record_stands(tasks, settings, root, &tip) {
            Standing::TakenOut => {
                notes.push(format!("fab work: NOTE the lane is taken out of {main_word} by SHA: {}: the landing record names this tip as taken out, so the branch is left where it is ({} -> {}), and main is not merged into it", crate::text::cut(&tip, 12), crate::text::cut(&tip, 12), crate::text::cut(&trunk_sha, 12)));
                return;
            }
            Standing::Unread => {
                notes.push(format!("fab work: NOTE the landing record could not be read, so the lane is left where it is ({}): nothing is moved on a record that did not answer", crate::text::cut(&tip, 12)));
                return;
            }
            Standing::Moves => {}
        }
        let moved = git.run(room, &["merge", "--ff-only", &trunk_sha]);
        if moved.ok() {
            notes.push(format!("fab work: NOTE the lane is on {main_word} and the folder was clean: moved to it by itself ({} -> {})", crate::text::cut(&tip, 12), crate::text::cut(&trunk_sha, 12)));
            return;
        }
        why = format!(" ({})", moved.err.trim());
    }
    let files = dirt.files.len();
    let way = if dirt.read && !dirt.no_index && files > 0 {
        format!(
            "{files} uncommitted file{} here: commit {} first (`git -C {path} add -A` and commit), then `git -C {path} merge {short}`",
            plural(files),
            if files == 1 { "it" } else { "them" }
        )
    } else {
        format!("the one command that merges main: git -C {path} merge {short}{why}")
    };
    notes.push(format!("fab work: NOTE {way}"));
}

pub(crate) enum Standing {
    /// The record holds the tip, or says nothing of it: the room moves as it did.
    Moves,
    /// The record names the tip as not landed: taken out of main again, or handed in and not answered yet.
    TakenOut,
    /// The record did not read, or its row is of another project: nothing moves on it.
    Unread,
}

pub(crate) fn record_stands(tasks: &crate::Tasks, settings: &Settings, root: &Path, tip: &str) -> Standing {
    if settings.land_record_first != "on" {
        return Standing::Moves;
    }
    let doc = crate::workgc::land_doc_for(tasks.root());
    match crate::vcs::record_word(&doc, tip, project_of_root(tasks.root(), root).as_deref()) {
        crate::vcs::RecordWord::Unlanded => Standing::TakenOut,
        crate::vcs::RecordWord::Unknown => Standing::Unread,
        crate::vcs::RecordWord::Landed | crate::vcs::RecordWord::Unmentioned => Standing::Moves,
    }
}

/// How far a room stands from the trunk.
pub(crate) struct Apart {
    pub(crate) trunk_ref: String,
    pub(crate) trunk_sha: String,
    pub(crate) tip: String,
    pub(crate) behind: u64,
    pub(crate) ahead: u64,
}

/// None when a read did not answer: a count nobody read is never a 0.
pub(crate) fn apart(settings: &Settings, git: &Git, root: &Path, path: &str) -> Option<Apart> {
    let (trunk_ref, common) = trunk_here(settings, git, root).ok()?;
    let tip = room_of_tip(git, path)?;
    let trunk_sha = fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, &trunk_ref)?;
    let count = |from: &str, to: &str| {
        if from == to {
            return Some(0);
        }
        fleetd_infra::revlist_cache::count_one_way(&common, from, to, || {
            let ran = git.run(Path::new(path), &["rev-list", "--count", "--end-of-options", &format!("{from}..{to}")]);
            ran.ok().then(|| ran.out.trim().parse::<u64>().ok()).flatten().ok_or_else(|| "git rev-list did not answer".to_owned())
        })
        .ok()
    };
    let (behind, ahead) = (count(&tip, &trunk_sha)?, count(&trunk_sha, &tip)?);
    Some(Apart { trunk_ref, trunk_sha, tip, behind, ahead })
}

/// The tip a room stands on, read from its own HEAD; None when it does not read.
pub(crate) fn room_of_tip(git: &Git, path: &str) -> Option<String> {
    let ran = git.run(Path::new(path), &["rev-parse", "--verify", "-q", "--end-of-options", "HEAD"]);
    ran.ok().then_some(ran.out.trim().to_owned()).filter(|s| !s.is_empty())
}

/// The trunk as this checkout last saw it, with the checkout's git directory.
pub(crate) fn trunk_here(settings: &Settings, git: &Git, root: &Path) -> Result<(String, PathBuf), String> {
    let (_, common) = crate::vcs::common_of(root).ok_or("the checkout's git directory does not read")?;
    let caps = crate::vcs::CAPS;
    let walk = Git { timeout: settings.board.walk_timeout };
    let mut kept = crate::kept::Kept::direct(settings.board.git_file_bytes);
    let main = crate::vcs::Repo::new(&mut kept, git, &walk, root.to_path_buf(), common.clone(), caps, 0).trunk_read(false)?.0;
    Ok((main, common))
}

/// Whether the room holds what no commit holds, so that a release of its lane is refused; one that does not read counts.
pub(crate) fn holds_files(git: &Git, path: &str) -> bool {
    dirty_of(git, path).kept()
}

/// Whether a branch is on a remote, asked rather than inferred.
#[derive(Clone)]
pub(crate) enum OnRemote {
    /// The remote named the branch: its commits are on it.
    Yes,
    /// The remote answered and named no such branch.
    No,
    /// The remote did not answer. NOT "no remote": an unreachable remote is an unknown, never an absence.
    Unknown,
}

/// One answer of [`on_remote`], with what git said when it did not read, and the oid the remote's own ref names when it
/// did. `workgc` reads it to prove a room's HEAD sits on the remote at the very commit it holds: a remote branch that has
/// moved since is no proof of the older commits, and answering that would need a fetch, which the reaper never does.
#[derive(Clone)]
pub(crate) struct Asked {
    pub(crate) state: OnRemote,
    pub(crate) why: String,
    pub(crate) oid: Option<String>,
}

/// Ask a remote whether it holds `branches`. A remote-tracking ref (`refs/remotes/...`) is this checkout's stale memory
/// of a remote, not the remote: a branch pushed and then pruned, or pushed from another clone, has no tracking ref
/// and sits on the remote all the same. So this reads the remote itself.
///
/// ONE PROCESS for the whole set: every asked branch is a refspec of the same `ls-remote`, so a caller judging many
/// rooms pays one remote read, not one per room. An empty set asks nothing and answers nothing.
///
/// It only ever READS: no fetch, no push, no ref written. [`Git::run_remote`] is used because the sandbox's
/// `GIT_CONFIG_GLOBAL=/dev/null` hides the stored credential helper and an https remote would answer "could not read
/// Username"; that is the documented exception for a remote op. A remote that cannot be reached is `Unknown`, so no
/// caller may take it for "on no remote" and release on an unread remote.
pub(crate) fn on_remote(git: &Git, root: &Path, remote: &str, branches: &[&str]) -> BTreeMap<String, Asked> {
    let mut out = BTreeMap::new();
    if branches.is_empty() {
        return out;
    }
    let wanted: Vec<String> = branches.iter().map(|b| format!("refs/heads/{b}")).collect();
    let mut args = vec!["ls-remote", "--heads", remote];
    args.extend(wanted.iter().map(String::as_str));
    let ran = git.run_remote(root, &args);
    if !ran.ok() {
        let why = ran.err.trim().to_owned();
        for b in branches {
            out.insert((*b).to_owned(), Asked { state: OnRemote::Unknown, why: why.clone(), oid: None });
        }
        return out;
    }
    // `<oid>\t<ref>` per line. A ref the remote did not name is `No`; one it named at another commit is `Yes` with that
    // oid, which the caller compares against its own tip before taking it as proof.
    let named: BTreeMap<&str, &str> = ran.out.lines().filter_map(|line| {
        let (oid, r) = line.split_once('\t')?;
        Some((r.trim(), oid.trim()))
    }).collect();
    for b in branches {
        let want = format!("refs/heads/{b}");
        match named.get(want.as_str()) {
            Some(oid) => out.insert((*b).to_owned(), Asked {
                state: OnRemote::Yes,
                why: String::new(),
                // The oid the remote's own ref names: a caller compares it with the tip it holds before taking it
                // as proof, so a branch that has moved since is not proof of the older commits.
                oid: (!oid.is_empty()).then(|| (*oid).to_owned()),
            }),
            None => out.insert((*b).to_owned(), Asked { state: OnRemote::No, why: String::new(), oid: None }),
        };
    }
    out
}

/// The one remote a release judges a room against: `origin` when it is there, else the first.
pub(crate) fn remote_of(git: &Git, root: &Path) -> (Option<String>, Option<String>) {
    let ran = git.run(root, &["remote"]);
    if !ran.ok() {
        return (None, Some(ran.err.trim().to_owned()));
    }
    match ran.out.lines().find(|line| *line == "origin").or_else(|| ran.out.lines().next()) {
        Some(line) => (Some(line.to_owned()), None),
        None => (None, None),
    }
}

/// What a room's dirt is: the files it holds, or that git could not read them and the room is dirty UNKNOWN. `kept` is
/// the yes/no a release asks ("does this room hold work?"), true either way: an unread status keeps the room.
pub(crate) struct Dirty {
    /// The paths `git status --porcelain` named, empty when the status did not read.
    pub(crate) files: Vec<String>,
    pub(crate) read: bool,
    /// The room's git directory holds no `index`. Git then compares against an empty index and names EVERY tracked path
    /// as deleted, which reads as a room holding twelve thousand files of work. It holds none: the deletions are the
    /// missing index itself. A commit made there records the deletion of the whole tree against the trunk, so this is
    /// the one dirt that is never committed, parked or named as uncommitted work.
    pub(crate) no_index: bool,
}

impl Dirty {
    pub(crate) fn kept(&self) -> bool { !self.read || !self.files.is_empty() }
}

/// A missing index's repair, in the words every refusal says: what is wrong, what to run, and that nothing was lost.
pub(crate) fn no_index_why() -> String {
    "its index is missing, so git reads every file as deleted; run `git reset` (no --hard) in the folder to write it anew, and nothing is lost".to_owned()
}

/// Whether a room's git directory holds no `index`, read with no git process of its own: the room's `.git` file alone.
pub(crate) fn no_index_of(path: &Path) -> bool {
    crate::vcs::gitdir_of(path).is_some_and(|dir| !dir.join("index").exists())
}

/// Read a room's dirt by naming its files. A bare "DIRTY" sends the reader back with nothing to act on, so every
/// refusal that says a room is dirty names what it is dirty of.
pub(crate) fn dirty_of(git: &Git, path: &str) -> Dirty {
    dirty_with(git, path, How::default())
}

/// Same status and verdict for the notice, with optional writes and lazy fetching disabled there.
pub(crate) fn dirty_with(git: &Git, path: &str, how: How) -> Dirty {
    let status = git.call(Path::new(path), &["status", "--porcelain", "--untracked-files=all"], how);
    let no_index = no_index_of(Path::new(path));
    if !status.ok() {
        return Dirty { files: Vec::new(), read: false, no_index };
    }
    let files: Vec<String> = status.out.lines().map(str::to_owned).collect();
    Dirty { files, read: true, no_index }
}

/// The dirt for a refusal to speak: what is wrong with the room, the named files, or the one word that says the status
/// did not read. A room with no index says so first, never as a list of files: those names are the missing index, not
/// work, and naming them sends the reader to commit the deletion of every file in the tree.
pub(crate) fn dirt_words(dirty: &Dirty) -> String {
    if dirty.no_index {
        return no_index_why();
    }
    if dirty.files.is_empty() {
        "the room's status did not read (dirty UNKNOWN)".to_owned()
    } else {
        dirty.files.join(", ")
    }
}

pub(crate) fn project_of_root(state_root: &Path, root: &Path) -> Option<String> {
    let root_text = root.to_str()?;
    let doc: Value = fleetd_infra::fs::shared_target(&state_root.join("registry.json"))
        .and_then(|p| fleetd_infra::fs::read_regular(&p))
        .ok()
        .and_then(|b| fleetd_infra::json::decode(&b).ok())?;
    doc.get("projects")
        .and_then(Value::as_object)
        .and_then(|p| p.iter().find(|(_, r)| r.get("path").and_then(Value::as_str) == Some(root_text)).map(|(k, _)| k.clone()))
}

/// Retirement re-reads both witnesses at each check; the notice supplies one pass for all rooms.
pub(crate) fn room_custody(held: Option<String>, panes: impl FnOnce() -> Result<Vec<String>, String>) -> Result<(), Keep> {
    if let Some(held) = held {
        return Err(Keep::Refused("live-work", format!("OCCUPIED ({held})")));
    }
    match panes().map_err(|why| Keep::Unknown(format!("cannot prove the room is pane-free: {why}")))? {
        bound if bound.is_empty() => Ok(()),
        // A bound pane keeps the claim too, unlike live work.
        bound => Err(Keep::Refused("pane-bound", format!("pane(s) bound to the room: {}", bound.join(",")))),
    }
}
