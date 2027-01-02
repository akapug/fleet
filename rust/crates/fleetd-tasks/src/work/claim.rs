
use super::*;

pub(crate) const CONFIG_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(100);

pub(crate) const INDEX_READ_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// One git config write of a claim, waited out past another git's hold on the checkout's `.git/config.lock`.
pub(crate) enum ReadOnlyArchive {
    /// A separate living repository the same claim would work in.
    Living(PathBuf),
    /// This folder IS the read only repository: there is no other one to name.
    Standalone,
    /// git said something else; the claim says what git said.
    NotAnArchive,
}

pub(crate) fn read_only_archive(root: &Path, err: &str) -> ReadOnlyArchive {
    if !err.contains("Permission denied") && !err.contains("Read-only file system") {
        return ReadOnlyArchive::NotAnArchive;
    }
    // git named no git directory for this folder: nothing more can be said, so the claim says what git said.
    let Some((_, common)) = crate::vcs::common_of(root) else {
        return ReadOnlyArchive::NotAnArchive;
    };
    let living = common.parent().map(Path::to_path_buf).unwrap_or_else(|| common.clone());
    let same = match (std::fs::canonicalize(&living), std::fs::canonicalize(root)) {
        (Ok(a), Ok(b)) => a == b,
        _ => living == root,
    };
    if same {
        return ReadOnlyArchive::Standalone;
    }
    ReadOnlyArchive::Living(living)
}

pub(crate) fn config_write(git: &Git, root: &Path, wait: std::time::Duration, args: &[&str]) -> crate::git::Ran {
    let mut ran = git.run(root, args);
    let Some(lock) = config_lock_of(root) else { return ran };
    let started = std::time::Instant::now();
    while !ran.ok() && ran.err.contains("could not lock config file") && started.elapsed() < wait {
        std::thread::sleep(CONFIG_LOCK_POLL.min(wait - started.elapsed()));
        ran = git.run(root, args);
    }
    if ran.ok() || !ran.err.contains("could not lock config file") {
        return ran;
    }
    ran.err = format!(
        "{}; {} ({}), waited {}s of work.config_lock_wait_s {}s",
        ran.err.trim(),
        lock.display(),
        lock_age(&lock).unwrap_or_else(|| "its age UNKNOWN: it does not read".to_owned()),
        started.elapsed().as_secs(),
        wait.as_secs(),
    );
    ran
}

/// The checkout's `config.lock` as it stands, when git refused to take it. None: no lock, or the git directory does
/// not read, so nothing may be named.
pub(crate) fn config_lock_of(root: &Path) -> Option<PathBuf> {
    let (gitdir, common) = crate::vcs::common_of(root)?;
    [gitdir, common]
        .iter()
        .map(|dir| dir.join("config.lock"))
        .find(|lock| lock.is_file())
}

pub(crate) fn lock_age(lock: &Path) -> Option<String> {
    let at = std::fs::metadata(lock).and_then(|m| m.modified()).ok()?;
    let held = std::time::SystemTime::now().duration_since(at).unwrap_or_default().as_secs_f64();
    Some(format!("stood {}", crate::clock::ago(held)))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn claim(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    args: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    notes: &mut Vec<String>,
) -> Result<Vec<String>, Stop> {
    let (opts, pos) = parse("claim", args)?;
    let Some(path) = opts.get("--path") else {
        return claim_lane(tasks, book, settings, &opts, &pos, cwd, caller, caller_pid, notes);
    };
    if !pos.is_empty()
        || ["--task", "--whole", "--part", "--lease"]
            .iter()
            .any(|f| opts.contains_key(f))
    {
        return refused(
            "fab work claim: --path claims a shared-checkout path lease and takes no lane, --task, --whole, --part, or --lease; nothing claimed",
            2,
        );
    }
    if opts.contains_key("--because") {
        return refused(
            "fab work claim: --path claims a shared-checkout path lease and takes no --because; nothing claimed",
            2,
        );
    }
    let ttl = match opts.get("--ttl") {
        Some(text) => ttl_capped(text, settings.claim_ttl_max_s, notes)?,
        None => settings.lease_ttl_s,
    };
    let root = root_of(&opts, cwd)?;
    if let Some(stop) = engine_clone_refusal(tasks.root(), &root) {
        return Err(stop);
    }
    let seat = actor("claim", &opts, caller)?;
    let (res, token, norm) = path_resource(&root, path)?;
    book.change(|g: &mut Grants| {
        g.sweep();
        let mut foreign: Vec<(&str, &str, String)> = g
            .all_live()
            .filter(|(_, grant)| grant.get("holder").and_then(Value::as_str) != Some(seat))
            .filter_map(|(r, grant)| {
                let (tok, held) = r.strip_prefix("path:")?.split_once(':')?;
                (tok == token && overlaps(held, &norm)).then(|| (r, held, g.holder(grant)))
            })
            .collect();
        foreign.sort();
        if let Some((fres, fpath, who)) = foreign.first() {
            return refused(format!("fab work: {res} overlaps {fpath} ({fres}) held by {who}; wait for release or expiry"), 1);
        }
        let mut grant = g.live(&res).cloned().unwrap_or_default();
        if grant.is_empty() {
            let lease = fleetd_infra::crypto::random_bytes::<8>().map_err(|e| format!("urandom: {e}"))?;
            grant.insert("lease".into(), fleetd_infra::crypto::hex_encode(&lease).into());
            grant.insert("fence".into(), g.next_fence().into());
        }
        crate::custody::set_end(&mut grant, g.now, ttl)?;
        for (k, v) in [
            ("holder", json!(seat)),
            ("session", json!(caller.session_id)),
            ("ts", json!(crate::clock::iso(g.now))),
            ("repo", json!(root.join(".git").to_string_lossy())),
        ] {
            grant.insert(k.into(), v);
        }
        let lease = grant["lease"].as_str().unwrap_or_default().to_owned();
        g.rows.insert(res.clone(), Value::Object(grant));
        Ok((vec![format!("{res}\t{lease}\t{ttl}")], true))
    })
}

/// The refusal names the project's registered folder when the registry gives one (`registry.json`'s `projects` row
/// whose KEY is the clone's directory name); when the registry gives no folder, it names no folder and says the
/// registry names none, so it never hands back the very path it just refused. `None` when the checkout is not the
/// engine's clone, so the claim goes on as today.
pub(crate) fn engine_clone_refusal(global: &Path, root: &Path) -> Option<Stop> {
    // The checkout's parent is `<global>/land` exactly when the checkout is `<global>/land/<PROJECT>`. Both sides are
    // canonicalized: `root` is already canonical (checkout_root), but `global` (the state root) is read as given, so a
    // state root reached through a symlink would otherwise mismatch and the guard would not fire.
    let parent = root.parent()?;
    let land = std::fs::canonicalize(global.join("land")).unwrap_or_else(|_| global.join("land"));
    let parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    if parent != land {
        return None;
    }
    let project = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let root_text = root.to_string_lossy().into_owned();
    match registry_path_of(global, &root) {
        Some(folder) => {
            let named = folder.display().to_string();
            Some(Stop::Refused(
                format!(
                    "fab work claim: {root_text} is the landing engine's own clone of {project}, not a checkout a lane is \
                     worked in; a room cut here would stand beside the engine's copy and read as no registered project's \
                     checkout. Claim the lane in the project's registered folder instead: `fab work claim <lane> --repo {named}`"
                ),
                2,
            ))
        }
        None => Some(Stop::Refused(
            format!(
                "fab work claim: the landing engine's own clone of {project} ({root_text}) is not a checkout a lane is \
                 worked in; a room cut here would stand beside the engine's copy and read as no registered project's \
                 checkout. The registry names no registered folder for {project}, so none is named here; claim the lane \
                 in the project's own checkout (`fab projects list` shows it), or register it first: \
                 `fleet projects add CHECKOUT --apply`"
            ),
            2,
        )),
    }
}

/// The registered folder of the project whose engine clone stands at `root` (`<global>/land/<PROJECT>`): the `path`
/// of the registry's `projects` row whose KEY is the project name (the clone's own directory name). None when the
/// registry does not read or names no such project.
pub(crate) fn registry_path_of(global: &Path, root: &Path) -> Option<PathBuf> {
    let registry = global.join("registry.json");
    let doc: Value = fleetd_infra::fs::shared_target(&registry)
        .and_then(|p| fleetd_infra::fs::read_regular(&p))
        .ok()
        .and_then(|b| fleetd_infra::json::decode(&b).ok())?;
    let project = root.file_name()?.to_string_lossy().into_owned();
    doc.get("projects")
        .and_then(Value::as_object)
        .and_then(|p| p.get(&project))
        .and_then(|r| r.get("path").and_then(Value::as_str))
        .map(PathBuf::from)
}

pub(crate) const LEASE_KEYS: [&str; 7] = [
    "fabLeaseGeneration",
    "fabLeaseHolder",
    "fabLeaseId",
    "fabLeaseFence",
    "fabLeaseEnds",
    "fabLeaseMove",
    "fabLeaseLeft",
];

pub(crate) fn shape_refusal(pos: &[String], opts: &Opts) -> String {
    let trap = if opts.contains_key("--part") || opts.contains_key("--whole") {
        "`--part`/`--whole` are booleans and take no value, so `--part 1` reads as the lane `--part` and `1` as a second word; "
    } else {
        ""
    };
    match pos {
        [] => format!("fab work claim: names no lane; nothing claimed. It takes exactly ONE bare lane matching {LANE_SHAPE} (no `lane/` prefix); {trap}run `fab work claim <lane>`"),
        [word] => {
            let expect = match word.strip_prefix("lane/").filter(|w| lane_ok(w)) {
                Some(bare) => format!("the bare lane {} - `lane/{bare}` is the BRANCH the claim derives for it, not the word it takes", repr(bare)),
                None => format!("one bare lane matching {LANE_SHAPE}, no `lane/` prefix"),
            };
            format!("fab work claim: {} is not a lane name; nothing claimed. It takes {expect}", repr(word))
        }
        many => format!(
            "fab work claim: takes one lane, got {} ({}); nothing claimed. The first is the lane and the rest are stray words; {trap}one bare lane matching {LANE_SHAPE}, no `lane/` prefix",
            many.len(),
            many.iter().map(|w| repr(w)).collect::<Vec<_>>().join(", ")
        ),
    }
}

pub(crate) fn back_on_lane(settings: &Settings, git: &Git, book: &Book, root: &Path, lane: &str, seat: &str, notes: &mut Vec<String>) -> Result<(), Stop> {
    let (path, Some(room)) = room_of(git, root, lane, true)? else { return Ok(()) };
    let want = format!("lane/{lane}");
    let Some(other) = room.branch.as_deref().and_then(|b| b.strip_prefix("refs/heads/")).filter(|b| *b != want) else { return Ok(()) };
    let token = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let grants = book.read()?;
    let anothers = [lane, other.strip_prefix("lane/").unwrap_or(other)].iter().any(|name| {
        grants.live(&format!("worktree:{token}:{name}")).is_some_and(|g| g.get("holder").and_then(Value::as_str) != Some(seat))
    });
    if anothers || !matches!(crate::retire::occupants(Path::new(&path)), Ok(None)) || dirty_of(git, &path).kept() {
        return Ok(());
    }
    let Ok((trunk_ref, _)) = trunk_here(settings, git, root) else { return Ok(()) };
    if !git.run(Path::new(&path), &["merge-base", "--is-ancestor", "HEAD", &trunk_ref]).ok() {
        return Ok(());
    }
    let claim = How { env: &[("FAB_WORK_CLAIM", "1")], ..How::default() };
    let moved = git.call(Path::new(&path), &["checkout", "--no-guess", "--no-overwrite-ignore", &want, "--"], claim);
    if moved.ok() {
        notes.push(format!("fab work: NOTE room {path} stood on {other}, clean, its HEAD on main and nobody in it: switched back to {want} by itself; {other} is kept"));
    }
    Ok(())
}

pub(crate) fn occupied_claim(
    occupied: Result<(Option<String>, bool), Keep>,
    holder: Option<&str>,
    seat: &str,
    path: &str,
    lane: &str,
) -> Result<Option<String>, String> {
    let (held, own_only) = occupied.map_err(|_| format!("fab work: occupancy of {path} is UNKNOWN (process census unreadable); nothing claimed"))?;
    let Some(held) = held else { return Ok(None) };
    if holder == Some(seat) {
        return Ok(Some(format!(
            "fab work: NOTE room {path} is OCCUPIED by live work ({held}); as its own recorded holder you may take it back, but if any of that work is not yours, stop and sort it out"
        )));
    }
    if holder.is_none() && own_only {
        return Ok(Some(format!(
            "fab work: NOTE room {path} is OCCUPIED by live work ({held}); the lane records no holder, and every pid in it runs in your own agent program, so this claim stands on its own work; if any of that work is not yours, stop and sort it out"
        )));
    }
    if holder != Some(seat) {
        return Err(format!(
            "fab work: room {path} is OCCUPIED by live work ({held}) and this lane's last recorded holder is {}, not you; claiming it is how two seats come to hold one lane. Nothing claimed: {} finishes or moves out of the room, then `fab work claim {lane}` re-opens it",
            holder.unwrap_or("UNKNOWN"),
            holder.unwrap_or("its holder"),
        ));
    }
    unreachable!("holder is Some(seat) above, or holder is None and own_only above")
}

/// Why a lease of `seat` leaves shut the files a write grant keeps for `id` (rules/file_write.ts `claimedTask`), or
/// None: they open for who may move the task (`handoff::may_move`), so a claim that only names another seat's task
/// opens nothing.
pub(crate) fn task_shut(tasks: &crate::Tasks, settings: &Settings, id: &str, seat: &str) -> Option<String> {
    let row = match tasks.row(id) {
        Ok(Some(row)) => row,
        Ok(None) => return Some(format!("No task {id} is recorded, so this lane's claim opens no file a grant keeps for it. Claim the lane for a task you own: `fab work claim LANE --task task/N`.")),
        Err(why) => return Some(format!("{id} did not read when this lane was claimed ({why}), so the claim opens no file a grant keeps for it. Claim the lane again: `fab work claim LANE --task {id}`.")),
    };
    if crate::handoff::may_move(tasks.root(), settings, &row, seat) {
        return None;
    }
    let owner = Some(crate::record::owner_of(&row)).filter(|o| !o.is_empty()).unwrap_or("nobody");
    Some(format!("{id} was owned by {owner} when {seat} claimed this lane, so the claim opens no file a grant keeps for it. Its owner, its project's lead or the integrator may open them: one of them runs `fab task handoff {id} {seat}`, and {seat} claims the lane again."))
}

/// The first remote (name, address) whose address is this repository: its folder, its `.git`, a linked room of it,
/// or a path that resolves to the same common git directory. A fetch from it copies our own branches under a second
/// name that then stands still. One git call reads every address; the paths are compared from the filesystem.
pub(crate) fn own_remote(git: &Git, root: &Path, session: Option<&crate::gitfiles::Session>) -> Option<(String, String)> {
    let (_, common) = crate::vcs::common_of(root)?;
    let read = session
        .and_then(|s| s.answer_config_get(&["config", "-z", "--get-regexp", r"^remote\..*\.url$"], How::default()))
        .unwrap_or_else(|| git.run(root, &["config", "-z", "--get-regexp", r"^remote\..*\.url$"]));
    read.out.split('\0').find_map(|entry| {
        let (key, url) = entry.split_once('\n')?;
        let at = root.join(url.strip_prefix("file://").unwrap_or(url));
        let theirs = crate::vcs::common_of(&at).map(|(_, common)| common).or_else(|| std::fs::canonicalize(&at).ok())?;
        let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
        (theirs == common).then(|| (name.to_owned(), url.to_owned()))
    })
}

/// Resolve the repository's trunk reference from an already-open `gitfiles::Session` before `claim_lane` writes
/// `.git/config` (avoiding post-write unsettled re-reads of a large `.git/config`).
pub(crate) fn pre_read_trunk_ref(session: &crate::gitfiles::Session, root: &Path) -> Option<Result<String, String>> {
    let listed = session.answer(&["config", "--local", "-z", "--list"], How { raw: true, unset: &crate::vcs::SELECTION_ENV, ..How::default() })?;
    if !listed.ok() {
        return None;
    }
    let mut vals: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for rec in listed.out.split('\0').filter(|r| !r.is_empty()) {
        let (k, v) = rec.split_once('\n').unwrap_or((rec, ""));
        vals.entry(k.to_ascii_lowercase()).or_default().push(v.to_owned());
    }
    let pick = |k: &str| -> Result<Option<String>, String> {
        match vals.get(k) {
            None => Ok(None),
            Some(v) if v.len() == 1 => Ok(Some(v[0].trim().to_owned())),
            Some(v) => Err(format!("the trunk declaration could not be read ({k} is ambiguous: it holds {} values)", v.len())),
        }
    };
    let (ref_k, rem_k) = if vals.contains_key("fab.trunkref") || vals.contains_key("fab.trunkremote") {
        ("fab.trunkref", "fab.trunkremote")
    } else if vals.contains_key("fleet.trunkref") || vals.contains_key("fleet.trunkremote") {
        ("fleet.trunkref", "fleet.trunkremote")
    } else {
        return None;
    };
    let reference = match pick(ref_k) { Ok(v) => v, Err(e) => return Some(Err(e)) };
    let remote = match pick(rem_k) { Ok(v) => v, Err(e) => return Some(Err(e)) };
    if reference.as_deref().is_none_or(str::is_empty) && remote.is_none() {
        return None;
    }
    let (mut branch, mut named) = (None, None);
    if let Some(r) = reference.as_deref().filter(|r| !r.is_empty()) {
        if let Some(b) = r.strip_prefix("refs/heads/") {
            branch = Some(b.to_owned());
        } else if let Some(rest) = r.strip_prefix("refs/remotes/") {
            let (n, b) = rest.split_once('/').unwrap_or((rest, ""));
            named = Some(n.to_owned());
            branch = Some(b.to_owned());
        } else if !r.contains('/') && !r.starts_with("refs") {
            branch = Some(r.to_owned());
        }
        let ok = branch.as_deref().is_some_and(|b| !b.is_empty() && crate::gitfiles::refname_ok(format!("refs/heads/{b}").as_bytes()));
        if !ok {
            return Some(Err(format!("fab.trunkRef {} names no branch (want refs/heads/BRANCH)", repr(r))));
        }
    }
    let remote = remote.map(|r| if r.is_empty() || r == "." { ".".to_owned() } else { r }).or(named).unwrap_or_else(|| "origin".into());
    let branch = match branch {
        Some(b) => b,
        None => {
            if fleetd_infra::revlist_cache::resolve_ref_sha_no_spawn(root, "refs/heads/main").is_some() {
                "main".into()
            } else {
                return None;
            }
        }
    };
    if remote == "." {
        return Some(Ok(format!("refs/heads/{branch}")));
    }
    let tracking = format!("refs/remotes/{remote}/{branch}");
    let rest = format!("{remote}/{branch}");
    let out = if crate::vcs::trunk_ref_full(&rest).as_deref() == Some(tracking.as_str()) {
        rest
    } else {
        format!("remotes/{rest}")
    };
    Some(Ok(out))
}

#[allow(clippy::too_many_arguments)] // the verb's request (opts, words, cwd, caller, notes) beside the duty it reads
pub(crate) fn claim_lane(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    opts: &Opts,
    pos: &[String],
    cwd: &str,
    caller: &Caller,
    caller_pid: Option<u32>,
    notes: &mut Vec<String>,
) -> Result<Vec<String>, Stop> {
    if pos.len() != 1 || pos[0].starts_with('-') {
        return refused(shape_refusal(pos, opts), 2);
    }
    // `lane/NAME` is the branch the claim derives for NAME; everywhere else fleet prints lanes with that
    // prefix, so a caller who copies it is met here by taking the name without it, not refused.
    let lane = match pos[0].strip_prefix("lane/") {
        Some(bare) if lane_ok(bare) => bare,
        _ if lane_ok(&pos[0]) => pos[0].as_str(),
        _ => return refused(shape_refusal(pos, opts), 2),
    };
    let (whole, part) = (opts.contains_key("--whole"), opts.contains_key("--part"));
    if lane.bytes().all(|b| b.is_ascii_digit()) && (whole || part) {
        return refused(format!("fab work claim: {} reads as the LANE, not a value for --part/--whole (both are booleans that take none); nothing claimed. Name the lane first: fab work claim <lane> --task task/N --part. A lane literally named {} is claimed with --task alone, no --part/--whole", repr(lane), repr(lane)), 2);
    }
    let ttl = match opts.get("--ttl") {
        Some(text) => ttl_capped(text, settings.claim_ttl_max_s, notes)?,
        None => settings.lease_ttl_s,
    };
    if (whole || part) && opts.get("--task").is_none() || whole && part {
        return refused("fab work claim: --whole or --part (one of them) goes with --task ID; nothing claimed", 2);
    }
    let task: Option<String> = match opts.get("--task") {
        None => None,
        Some(token) => Some(resolve_task(tasks, cwd, caller, token)?),
    };
    let because = match opts.get("--because") {
        None => None,
        Some(reason) => {
            if !reason.chars().any(char::is_alphanumeric) {
                return refused("fab work claim: --because needs a reason in words; nothing claimed", 2);
            }
            Some(reason.split_whitespace().collect::<Vec<_>>().join(" "))
        }
    };
    let root = root_of(opts, cwd)?;
    if let Some(stop) = engine_clone_refusal(tasks.root(), &root) {
        return Err(stop);
    }
    if let Some(task) = task.as_deref().filter(|_| !opts.contains_key("--repo") && !opts.contains_key("--lease")) {
        notes.extend(task_elsewhere(tasks, settings, &root, &start_path(opts, cwd), lane, task));
    }
    let seat = actor("claim", opts, caller)?;
    if !opts.contains_key("--lease") {
        notes.extend(sibling_live_lanes(tasks, book, settings, &root, lane, task.as_deref(), seat));
        notes.extend(being_built(settings, &root, lane, task.as_deref(), seat));
    }
    // `--at SHA` cuts the room from a commit that is not the trunk's tip, so a seat standing on another tip needs no
    // `git reset --hard`. Read before any room, lane record or grant is touched.
    let at = match opts.get("--at") {
        None => None,
        Some(sha) => {
            let git = Git { timeout: settings.git_timeout };
            let kind = git.run(&root, &["cat-file", "-t", "--end-of-options", sha]);
            let typed = kind.out.trim().to_owned();
            if typed != "commit" {
                let why = if kind.ok() {
                    format!("is a {typed}, not a commit")
                } else {
                    let first = kind.err.lines().next().map(str::trim).filter(|l| !l.is_empty()).map_or_else(
                        || format!("rc {}", kind.code),
                        str::to_owned,
                    );
                    format!("is not a commit ({first})")
                };
                return refused(
                    format!("fab work claim: --at {sha} {why}; nothing claimed. A room is cut from a commit, so name one this repository holds (`git rev-parse <ref>` proves it)"),
                    2,
                );
            }
            let branch = format!("lane/{lane}");
            let room_path = format!("{}-wt/{lane}", root.display());
            // The lane's own branch or room, as every other arm of the claim reads it: an arm that asks a narrower
            // question lets `--at` cut a second room onto the lane the claim's own later arm refuses.
            if room_of(&git, &root, lane, false).is_ok_and(|(_, room)| room.is_some())
                || git.run(&root, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("refs/heads/{branch}")]).ok()
                || !crate::gone::went(Path::new(&room_path))
            {
                return refused(
                    format!("fab work claim: --at {sha} cuts a NEW room, and {branch} (or its room {room_path}) already exists: nothing claimed. `--at` never moves a lane that stands: put the commit on a branch of your own (`git switch -c NEW {sha}` in a room you hold), or claim the lane you already hold with `fab work claim {lane}`"),
                    2,
                );
            }
            let resolved = git.run(&root, &["rev-parse", "--verify", "-q", "--end-of-options", &format!("{sha}^{{commit}}")]);
            if !resolved.ok() || !oid(resolved.out.trim()) {
                return refused(
                    format!("fab work claim: --at {sha} did not resolve to a commit; nothing claimed. A room is cut from a commit, so name one this repository holds (`git rev-parse <ref>` proves it)"),
                    2,
                );
            }
            Some(resolved.out.trim().to_owned())
        }
    };
    let token_of = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let res = format!("worktree:{token_of}:{lane}");
    let branch = format!("lane/{lane}");
    let git = Git {
        timeout: settings.git_timeout,
    };
    let presented = opts.get("--lease").map(String::as_str);
    let mut renewal = false;
    if let Some(lease) = presented {
        // The renewal arm extends the grant it names and nothing else; read before any room or grant is touched.
        let g = book.read()?;
        match g.live(&res) {
            Some(mine) if mine.get("lease").and_then(Value::as_str) == Some(lease) => {
                renewal = true;
                let holder = mine.get("holder").and_then(Value::as_str).unwrap_or("None");
                if holder != seat {
                    return refused(format!("fab work claim: --lease {lease} is {holder}'s live lease on {res}, not yours; nothing claimed. Only its holder renews it (`fab work list` reprints your own lease ids); claim a lane of your own with `fab work claim <lane>`"), 1);
                }
            }
            Some(mine) => {
                let holder = mine.get("holder").and_then(Value::as_str).unwrap_or("None");
                let whose = if holder == seat {
                    " (yours)".to_owned()
                } else {
                    format!(" (held by {holder})")
                };
                return refused(format!("fab work claim: {res} already holds a live lease {}{whose}, not --lease {lease}; nothing claimed. `fab work list` reprints the id that renews it", mine.get("lease").and_then(Value::as_str).unwrap_or("None")), 2);
            }
            None if !g
                .all_live()
                .any(|(_, v)| v.get("lease").and_then(Value::as_str) == Some(lease)) =>
            {
                return refused(format!("fab work claim: --lease {lease} names no live lease; nothing claimed. A lease id renews the grant it names and never mints a new one, so a mistyped id or one whose TTL passed is not a claim. Claim fresh with `fab work claim {lane}` (no --lease), or see your own live leases with `fab work list`"), 2);
            }
            None => {}
        }
    }
    let pre_session = crate::gitfiles::open_session(&root, settings.board.git_file_bytes);
    let pre_cfg_path = crate::vcs::common_of(&root).map(|(_, c)| c.join("config"));
    let pre_cfg_stamp = pre_cfg_path.as_deref().and_then(fleetd_infra::filecache::FileStamp::of_file);
    if !renewal {
        if let Some((name, url)) = own_remote(&git, &root, pre_session.as_ref()) {
            let at = root.display().to_string();
            return refused(format!("fab work claim: the remote {name} of {at} is this repository itself ({url}), so {name}/main reads as main and stands still between fetches; nothing claimed. Take it out: {}", crate::vcs::shlex_join(&["git", "-C", &at, "remote", "remove", &name])), 1);
        }
    }
    if !renewal {
        back_on_lane(settings, &git, book, &root, lane, seat, notes)?;
    }
    let (path, room) = room_of(&git, &root, lane, renewal)?;
    let mut taken = None;
    if room.as_ref().is_some_and(|r| r.branch.as_deref() == Some(&format!("refs/heads/{branch}"))) {
        let occupied = crate::retire::occupants_by(caller_pid, Path::new(&path));
        let held = book.read()?.live(&res).is_some();
        taken_back(tasks, settings, &git, &root, &path, notes, occupied, held, &mut taken);
    }
    if let Some(room) = room
        .as_ref()
        .filter(|r| r.branch.as_deref() != Some(&format!("refs/heads/{branch}")))
    {
        notes.push(format!("fab work: NOTE room {path} {}; the lease is renewed and the room left as it is. Back on its lane: {}", off_lane(room, lane), switch_back(&path, lane)));
    }
    let record = |key: &str| format!("branch.{branch}.{key}");
    let config_all = |key: &str| -> Result<Option<String>, String> {
        let ran = git.run(&root, &["config", "--get-all", &record(key)]);
        match ran.code {
            0 => Ok(Some(ran.out)),
            1 => Ok(None),
            _ => Err(format!(
                "fab work claim: the lane record ({}) could not read ({}); nothing claimed. A record that did not read is never an absent record",
                record(key),
                unread_why(&ran)
            )),
        }
    };
    let mut before: Vec<(&str, Option<String>)> = Vec::new();
    let pre_batched = pre_session
        .as_ref()
        .and_then(|s| s.read_branch_keys(&branch, &LEASE_KEYS, How::default()));
    if let Some(vals) = pre_batched {
        for (k, v) in LEASE_KEYS.iter().copied().zip(vals) {
            before.push((k, v));
        }
    } else {
        for k in LEASE_KEYS {
            match config_all(k) {
                Ok(v) => before.push((k, v)),
                Err(why) => return Err(Stop::Refused(why, 1)),
            }
        }
    }
    let pre_trunk_ref = (room.is_none() && at.is_none())
        .then(|| pre_session.as_ref().and_then(|s| pre_read_trunk_ref(s, &root)))
        .flatten();
    drop(pre_session);
    // The lane's record as it was before this claim, put back when the claim does not stand.
    let restore = || {
        for (key, value) in &before {
            git.run(&root, &["config", "--unset-all", &record(key)]);
            for line in value.iter().flat_map(|v| v.lines()) {
                git.run(&root, &["config", "--add", &record(key), line]);
            }
        }
    };
    // A renewal asks again for the task its row holds: the task may have a new owner since.
    let held = match task {
        Some(_) => None,
        None => book.read()?.live(&res).and_then(|row| row.get("task")).and_then(Value::as_str).map(str::to_owned),
    };
    let shut = task.as_deref().or(held.as_deref()).and_then(|id| task_shut(tasks, settings, id, seat));
    let wrote = std::cell::Cell::new(false);
    let claimed = book.change(|g: &mut Grants| -> Result<(String, bool), Stop> {
        // Read before any custody write: a clock that does not read leaves no lane record and no grant.
        let mono = crate::custody::monotonic()?;
        let ended = g.rows.get(&res).and_then(Value::as_object).filter(|_| g.live(&res).is_none()).cloned();
        g.sweep();
        let session = caller.session_id;
        let (token, fence, generation, mut grant) = match g.live(&res) {
            Some(row) => {
                if let Some(why) = binding(row, seat, presented, session) {
                    let holder = row.get("holder").and_then(Value::as_str).unwrap_or("None");
                    return refused(format!("fab work: {res} stays held; renewal needs {why} (held by {holder}; its holder releases it with `fab work release {lane} --lease ID`, or it lapses at its TTL)"), 1);
                }
                let word = |k: &str| row.get(k).cloned().unwrap_or(Value::Null);
                (word("lease").as_str().unwrap_or_default().to_owned(), word("fence"), word("generation"), row.clone())
            }
            None => {
                if let Some(lease) = presented {
                    if let Some((other, _)) = g.all_live().find(|(_, v)| v.get("lease").and_then(Value::as_str) == Some(lease)) {
                        return refused(format!("fab work: lease renews {other} instead; nothing claimed"), 1);
                    }
                }
                if g.rows.contains_key(&format!("landing:{res}")) {
                    return refused(format!("fab work: {res} is being landed; nothing claimed"), 1);
                }
                let want_tasks = crate::custody::grant_task_ids(lane, task.as_deref());
                if !want_tasks.is_empty() {
                    let mut candidates: Vec<(String, String)> = Vec::new();
                    for (r, existing) in g.all_live() {
                        if r == res {
                            continue;
                        }
                        if !existing.get("holder").and_then(Value::as_str).is_some_and(|h| h.eq_ignore_ascii_case(seat)) {
                            continue;
                        }
                        let Some(other_lane) = crate::custody::worktree_lane(r) else { continue };
                        let other_tasks = crate::custody::grant_task_ids(other_lane, existing.get("task").and_then(Value::as_str));
                        for tid in &want_tasks {
                            if other_tasks.iter().any(|t| t == tid) {
                                let pair = (tid.clone(), other_lane.to_owned());
                                if !candidates.contains(&pair) {
                                    candidates.push(pair);
                                }
                            }
                        }
                    }
                    let mut conflicts: Vec<(String, String)> = Vec::new();
                    if !candidates.is_empty() {
                        let mut cache = crate::resident::lanefill::StandingLaneCache::default();
                        let mut blocking_by_tid: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
                        for (tid, other_lane) in candidates {
                            let still_blocking = blocking_by_tid.entry(tid.clone()).or_insert_with(|| {
                                fleetd_infra::roomstatus::fresh(|| crate::resident::lanefill::blocking_lanes_for_row(&tasks.root, &g.rows, g.now, &tid, Some(seat), &mut cache))
                                    .into_iter()
                                    .map(|(l, _)| l)
                                    .collect()
                            });
                            if still_blocking.iter().any(|l| l == &other_lane) {
                                conflicts.push((tid, other_lane));
                            }
                        }
                    }
                    conflicts.sort();
                    if !conflicts.is_empty() {
                        let named: Vec<String> = conflicts.iter().map(|(tid, l)| format!("{tid} on lane {l}")).collect();
                        match &because {
                            None => {
                                return refused(
                                    format!(
                                        "fab work claim: {seat} already holds a live lane for {} ({}); nothing claimed. For a separate slice run `fab work claim {lane} --because 'REASON'`; else work in that standing lane, or let it go with `fab work release {}` in its repository (--repo DIR)",
                                        conflicts[0].0,
                                        named.join(", "),
                                        conflicts[0].1
                                    ),
                                    1,
                                );
                            }
                            Some(reason) => {
                                notes.push(format!(
                                    "fab work: NOTE {seat} already holds a live lane ({}); claiming {lane} with reason: {reason}",
                                    named.join(", ")
                                ));
                            }
                        }
                    }
                }
                if let Some(why) = room.as_ref().and_then(|r| r.locked.as_deref()).filter(|w| !w.starts_with("lease:")) {
                    return refused(format!("fab work: room {path} is locked ({why}), not by a lease; nothing claimed"), 1);
                }
                let cfg_same = !crate::git::has_git_bin_override()
                    && pre_cfg_stamp.is_some()
                    && pre_cfg_path.as_deref().and_then(fleetd_infra::filecache::FileStamp::of_file) == pre_cfg_stamp;
                let before_val = |k: &str| -> Option<String> {
                    before.iter().find(|(key, _)| *key == k).and_then(|(_, v)| v.clone())
                };
                if room.is_some() {
                    let holder_raw = if cfg_same { Ok(before_val("fabLeaseHolder")) } else { config_all("fabLeaseHolder") };
                    let holder = match holder_raw {
                        Ok(v) => v.as_deref().and_then(|v| v.lines().last()).map(str::to_owned),
                        Err(why) => return refused(why, 1),
                    };
                    match occupied_claim(crate::retire::occupants_claim(caller_pid, Path::new(&path)), holder.as_deref(), seat, &path, lane) {
                        Ok(Some(note)) => notes.push(note),
                        Ok(None) => {}
                        Err(why) => return refused(why, 1),
                    }
                }
                let fresh = fleetd_infra::crypto::random_bytes::<8>().map_err(|e| format!("urandom: {e}"))?;
                let token = fleetd_infra::crypto::hex_encode(&fresh);
                let fence = g.next_fence();
                let last_raw = if cfg_same { Ok(before_val("fabLeaseGeneration")) } else { config_all("fabLeaseGeneration") };
                let last = match last_raw {
                    Ok(v) => v.and_then(|v| v.lines().last().and_then(|l| l.trim().parse::<u64>().ok())).unwrap_or(0),
                    Err(why) => return refused(why, 1),
                };
                let was_raw = if cfg_same { Ok(before_val("fabLeaseHolder")) } else { config_all("fabLeaseHolder") };
                let was = match was_raw {
                    Ok(v) => v.and_then(|v| v.lines().last().map(|l| l.trim().to_owned())).filter(|s| !s.is_empty()),
                    Err(why) => return refused(why, 1),
                };
                let generation = if last > 0 && was.as_deref() == Some(seat) { last } else { last + 1 };
                let mut grant = Grant::new();
                if let Some(lease) = ended.as_ref().and_then(|e| e.get("lease")).filter(|l| l.is_string()) {
                    grant.insert("prior_lease".into(), lease.clone());
                }
                wrote.set(true);
                for (key, value) in [("fabLeaseGeneration", generation.to_string()), ("fabLeaseHolder", seat.to_owned()), ("fabLeaseId", crate::text::cut(&token, 8)), ("fabLeaseFence", fence.to_string())] {
                    let ran = config_write(&git, &root, settings.config_lock_wait, &["config", "--replace-all", &record(key), &value]);
                    if !ran.ok() {
                        return refused(match read_only_archive(&root, &ran.err) {
                            ReadOnlyArchive::Living(living) => format!("fab work: lane {lane}'s grant was not written: {} is a read only archive of the repository at {} and takes no grant. Nothing claimed: claim in the living one with `fab work claim {lane} --repo {}`", root.display(), living.display(), living.display()),
                            // The git error stays in the line: it is what the reader needs to see that the folder
                            // could not be written, and dropping it hid the permission error from a read-only claim.
                            ReadOnlyArchive::Standalone => format!("fab work: lane {lane}'s grant was not written: {} is a read only repository and takes no grant ({}). Nothing claimed, and there is no separate living repository of this folder to claim in: claim the lane in a living checkout with `fab work claim {lane} --repo PATH`", root.display(), ran.err),
                            ReadOnlyArchive::NotAnArchive => format!("fab work: lane {lane}'s record did not take this grant ({}), so the grant is refused", ran.err),
                        }, 1);
                    }
                }
                if let Some(from) = was.filter(|w| w != seat) {
                    let moved = json!({"from": from, "to": seat, "generation": generation, "was": last, "at": crate::clock::iso(g.now), "reason": "reassign"});
                    let moved = String::from_utf8(fleetd_infra::json::encode(&moved).map_err(|e| e.to_string())?).unwrap_or_default();
                    for (key, value) in [("fabLeaseMove", moved), ("fabLeaseLeft", format!("{from} {generation}"))] {
                        let ran = git.run(&root, &["config", "--add", &record(key), &value]);
                        if !ran.ok() {
                            return refused(format!("fab work: lane {lane}'s record did not take this grant ({}), so the grant is refused", ran.err), 1);
                        }
                    }
                }
                (token, json!(fence), json!(generation), grant)
            }
        };
        crate::custody::set_end_with(&mut grant, g.now, ttl, Some(mono))?;
        // The lane's record keeps the end after the book drops the grant, so a later refusal can say when it was.
        wrote.set(true);
        let ends = crate::clock::iso(g.now + ttl as f64);
        let ran = git.run(&root, &["config", "--replace-all", &record("fabLeaseEnds"), &ends]);
        if !ran.ok() {
            notes.push(format!("fab work: NOTE the lane's record did not take the lease's end ({}); the lease stands", ran.err));
        }
        for (k, v) in [
            ("holder", json!(seat)),
            ("session", json!(session)),
            ("lease", json!(token)),
            ("fence", fence),
            ("repo", json!(root.join(".git").to_string_lossy())),
            ("ts", json!(crate::clock::iso(g.now))),
        ] {
            grant.insert(k.into(), v);
        }
        if !generation.is_null() {
            grant.insert("generation".into(), generation);
        }
        // What a write grant trusts (rules/file_write.ts claimedTask): the branch's fabTask is any `git config`'s to write.
        if let Some(task) = task.as_ref() {
            grant.insert("task".into(), json!(task));
        }
        if let Some(reason) = &because {
            grant.insert("because".into(), json!(reason));
        }
        match &shut {
            Some(why) => grant.insert("task_shut".into(), json!(why)),
            None => grant.remove("task_shut"),
        };
        g.rows.insert(res.clone(), Value::Object(grant));
        Ok((token, true))
    });
    let token = match claimed {
        Ok(token) => token,
        Err(stop) => return Err(failed_grant(stop, || if wrote.get() { restore() })),
    };
    if let Some(why) = &shut {
        notes.push(format!("fab work: NOTE the lane is yours to work in. {why}"));
    }
    // From here a failure gives the grant back and restores the lane's record, so no half-claim stands. A give-back
    // whose publication failed or is UNKNOWN leaves the record with the grant that may still stand, and says so.
    let give_back = |why: String| -> Stop {
        let returned = book.change(|g: &mut Grants| -> Result<((), bool), String> {
            let ours = g
                .live(&res)
                .is_some_and(|r| binding(r, seat, Some(token.as_str()), None).is_none());
            if ours {
                g.rows.remove(&res);
            }
            Ok(((), ours))
        });
        match returned {
            Ok(()) => {
                restore();
                Stop::Refused(format!("fab work: {why} (lease returned)"), 1)
            }
            Err(e) if crate::custody::publication_unknown(&e) => Stop::Unknown(format!(
                "{why}; returning the lease is UNKNOWN ({e}), so the lane's record is left with it"
            )),
            Err(e) => Stop::Unknown(format!(
                "{why}; the lease was not returned ({e}) and stands until its TTL, the lane's record with it"
            )),
        }
    };
    let room = match room {
        Some(gone) if folder_gone(&gone, &branch) => {
            let to = crate::workgc::record_aside(&gone.admin, &gone.path, &root, settings).map_err(&give_back)?;
            notes.push(format!("fab work: NOTE the folder {path} was gone, so the room is made again from {branch}; git's record of the old one is in {}", to.display()));
            None
        }
        kept => kept,
    };
    if room.is_none() {
        let has = resolve_ref_fast(&git, &root, &format!("refs/heads/{branch}")).is_some();
        let claim = How { env: &[("FAB_WORK_CLAIM", "1")], ..How::default() };
        let out = left_out(&settings.claim_leave_out, &token_of);
        // `--at` names the start itself: the room stands on the commit asked for and needs no trunk or remote fetch.
        let base = if has {
            None
        } else if let Some(commit) = at {
            Some(commit)
        } else {
            Some(trunk_with_ref(tasks, settings, &git, &root, lane, pre_trunk_ref).map_err(&give_back)?)
        };
        let spare = if settings.retire.spare_rooms > 0 { crate::vcs::common_of(&root).and_then(|(_, common)| crate::spare::take(&git, &common, notes)) } else { None };
        let mut add = vec!["worktree", "add"];
        add.extend(if out.is_empty() && spare.is_none() { None } else { Some("--no-checkout") });
        add.extend(match &base {
            None => vec![path.as_str(), branch.as_str()],
            Some(base) => vec!["-b", branch.as_str(), path.as_str(), base.as_str()],
        });
        let placeholder = crate::gone::take(Path::new(&path));
        let added = git.call(&root, &add, claim);
        if !added.ok() {
            if placeholder && crate::retire::absent(Path::new(&path)) {
                crate::gone::leave(&root, Path::new(&path), settings.retire.gone_room_h);
            }
            if let Some(slot) = &spare {
                crate::spare::ready(slot);
            }
            return Err(give_back(format!("worktree add failed: {}", added.err)));
        }
        if let Some(slot) = &spare {
            let sparse = if out.is_empty() { Vec::new() } else { sparse_set(&out) };
            crate::spare::fill(&git, Path::new(&path), slot, &sparse).map_err(|why| give_back(format!("the new room did not fill: {why}")))?;
        }
        if !out.is_empty() {
            notes.push(fill_without(&git, Path::new(&path), &out));
        }
    }
    let mut issue = crate::peek::index_issue(&git, Path::new(&path));
    let started = std::time::Instant::now();
    while issue.is_some() && started.elapsed() < settings.index_read_wait {
        std::thread::sleep(INDEX_READ_POLL.min(settings.index_read_wait - started.elapsed()));
        issue = crate::peek::index_issue(&git, Path::new(&path));
    }
    if let Some(issue) = issue {
        return Err(give_back(format!(
            "worktree add returned success but {issue}; the room was read again for {}s of work.index_read_wait_s and still reads so; nothing claimed",
            settings.index_read_wait.as_secs()
        )));
    }
    let reason = format!("lease:{}", crate::text::cut(&token, 8));
    let Some((_, common)) = crate::vcs::common_of(&root) else {
        return refused(
            "fab work: the worktree registry is UNKNOWN (checkout git directory unreadable); nothing changed",
            1,
        );
    };
    let now_locked = room_at_path(&git, &root, &common, lane, &path)?.and_then(|r| r.locked);
    if now_locked.as_deref() != Some(&reason) {
        if now_locked.is_some() {
            git.run(&root, &["worktree", "unlock", &path]);
        }
        let locked = git.run(&root, &["worktree", "lock", "--reason", &reason, &path]);
        if !locked.ok() {
            notes.push(format!(
                "fab work: NOTE the room lock did not take ({}); the lease stands",
                locked.err
            ));
        }
    }
    if let Some(task) = task.as_deref() {
        for (key, value) in [
            ("fabTask", task),
            ("fabTaskWhole", if whole { "true" } else { "false" }),
        ] {
            let ran = config_write(&git, &root, settings.config_lock_wait, &["config", "--replace-all", &record(key), value]);
            if !ran.ok() {
                return Err(give_back(format!(
                    "the room was created but its task binding did not take ({}); nothing claimed",
                    ran.err
                )));
            }
        }
    }
    if let Some(Err(why)) = task.as_deref().map(|id| tasks.begun_after(id, crate::clock::now())) {
        notes.push(format!("fab work: NOTE the task's start stamp did not write ({why}); the lease stands"));
    }
    let root_text = root.display().to_string();
    tasks.board.record_lane(
        tasks.root(),
        LaneChange::Claim {
            root: root_text,
            lane: lane.to_owned(),
            branch: branch.clone(),
            path: path.clone(),
            holder: seat.to_owned(),
            ttl_s: ttl,
            moved: apart(settings, &git, &root, &path).map_or_else(|| ("?".to_owned(), "?".to_owned()), |a| (a.ahead.to_string(), a.behind.to_string())),
        },
    );
    // The third field is the lease token, not a commit: a lead who read it as a tip handed another
    // seat a hash `git cat-file -t` answers "Not a valid object name".
    //
    // The line keeps its ORIGINAL four fields. Two cuts here added a fifth and a sixth, and both
    // broke tests: lanes.rs compares a three-field tuple (path, branch, ttl), so an extra field
    // after the token reads as the ttl. The token prints BARE — the retire ledger already spells a
    // lease as `lease:<token>`, so a label here made a reader that fed the field back produce
    // `lease:lease_to`. What was missing was never a field: it was that nothing said the third field
    // is a LEASE and not a tip. That goes in the help, where a reader looks, not in the data.
    let mut line = vec![format!("{path}\t{branch}\t{token}\t{ttl}")];
    // The occupied room's how-far-behind goes on the answer's own line, after the four fields that keep their shape.
    if let Some(said) = taken {
        line.push(said);
    }
    notes.push(format!(
        "fab work: repo={token_of} lane={branch} lease={token} seconds={ttl} head={} (the lease gives the lane back: fab work release {lane} --lease {token}; head is the commit you start from) folder={path}",
        room_of_tip(&git, &path).unwrap_or_else(|| "unknown".to_owned())
    ));
    Ok(line)
}

/// The folders `work.claim_leave_out` keeps out of a new room of the checkout `name`, as sparse patterns. A row that is no
/// plain folder below the checkout's top names nothing.
pub(crate) fn left_out(rows: &[String], name: &str) -> Vec<String> {
    rows.iter().filter_map(|row| row.split_once('='))
        .filter(|(of, folder)| *of == name && !folder.contains(['*', '?', '[', '\\', '!', '\n']))
        .map(|(_, folder)| folder.trim_matches('/'))
        .filter(|f| !f.is_empty() && f.split('/').all(|part| !part.is_empty() && part != "." && part != ".."))
        .map(|f| format!("!/{f}/"))
        .collect()
}

/// The git words that leave `out` out of a room.
pub(crate) fn sparse_set(out: &[String]) -> Vec<&str> {
    let mut set = vec!["sparse-checkout", "set", "--no-cone", "/*"];
    set.extend(out.iter().map(String::as_str));
    set
}

/// Fill a room made with `--no-checkout` with everything but `out`; where git will not, with everything. The note says
/// which, and how to get the rest.
pub(crate) fn fill_without(git: &Git, room: &Path, out: &[String]) -> String {
    let sparse = git.run(room, &sparse_set(out));
    let filled = if sparse.ok() { git.run(room, &["read-tree", "-mu", "HEAD"]) } else { sparse };
    if filled.ok() {
        let folders = out.iter().map(|p| p.trim_matches(['!', '/'])).collect::<Vec<_>>().join(", ");
        let first = out[0].trim_matches(['!', '/']);
        let room = room.display();
        return format!("fab work: NOTE this room starts without {folders} (work.claim_leave_out); fab test has them, nothing to do. To read or add files under one here: git -C {room} sparse-checkout add {first}/FOLDER. Every file, only for a whole build by hand: git -C {room} sparse-checkout disable");
    }
    git.run(room, &["sparse-checkout", "disable"]);
    git.run(room, &["read-tree", "-mu", "HEAD"]);
    format!("fab work: NOTE work.claim_leave_out did not take in this room ({}), so it holds every file", filled.err)
}

/// A grant that did not stand, and the lane's record already written for it: a clean failure (a refusal, or a publish
/// that renamed nothing into the book) puts the record back as it was; a publication whose rename or sync is UNKNOWN may
/// have left the grant standing, so the record is left as written and the answer is UNKNOWN, never a blind rollback.
pub(crate) fn failed_grant(stop: Stop, restore: impl FnOnce()) -> Stop {
    match stop {
        Stop::Unknown(why) if crate::custody::publication_unknown(&why) => {
            Stop::Unknown(format!("{why}; the lane's record is left as written, since the grant may stand"))
        }
        stop => {
            restore();
            stop
        }
    }
}

pub(crate) fn resolve_task(tasks: &crate::Tasks, cwd: &str, caller: &Caller, token: &str) -> Result<String, Stop> {
    let state = tasks.state_root();
    let asker = crate::verbs::Asker { root: tasks.root(), state: &state, seat: caller.name, cwd: Some(cwd) };
    let read = |why: String| Stop::Refused(format!("fab work claim: --task {token} did not read ({why}); nothing claimed"), 1);
    let got = tasks
        .with_record(|record| {
            record.refresh()?;
            Ok(crate::verbs::resolve_task_id(token, record, &asker))
        })
        .map_err(read)?;
    let id = got.map_err(|why| Stop::Refused(format!("fab work claim: {why}; nothing claimed"), 2))?;
    let foreign = id.split_once('/').is_some_and(|(prefix, _)| prefix != "task") && !crate::verbs::goal_id(&id);
    if foreign {
        match tasks.row(&id) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(Stop::Refused(format!(
                    "fab work claim: {id} is no row any project holds; nothing claimed. Name a row your own project holds: --task task/N"
                ), 2));
            }
            Err(why) => return Err(read(why)),
        }
    }
    Ok(id)
}

pub(crate) fn task_elsewhere(tasks: &crate::Tasks, settings: &Settings, root: &Path, asked: &Path, lane: &str, task: &str) -> Option<String> {
    let row = tasks.row(task).ok()??;
    let project = row.get("project").and_then(Value::as_str)?;
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let folder = crate::commitproof::project_folder(tasks.root(), project)?;
    let theirs = real(&folder);
    if real(root).starts_with(&theirs) || real(asked).starts_with(&theirs) {
        return None;
    }
    let common = crate::vcs::common_of(&folder).map(|(_, common)| common);
    if !common.is_some_and(|common| !std::fs::metadata(&common).is_ok_and(|m| m.permissions().readonly())) {
        return None;
    }
    let git = Git { timeout: settings.git_timeout };
    if git.run(root, &["rev-parse", "--verify", "-q", &format!("refs/heads/lane/{lane}")]).ok() {
        return None;
    }
    Some(format!(
        "fab work: NOTE {task} is of project {project}, which works in {}; this lane is in {}. If the change belongs there: fab work release {lane}, then fab work claim {lane} --task {task} --repo DIR",
        folder.display(),
        root.display()
    ))
}

/// Resolve the worktree room folder for a custody grant (`worktree`/`room`/`path`/`dir`, else `<repo>-wt/<lane>`).
pub(crate) fn grant_room_path(grant: &Map<String, Value>, lane: &str, fallback_root: &Path) -> PathBuf {
    for key in ["worktree", "room", "path", "dir"] {
        if let Some(path) = grant.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return PathBuf::from(path);
        }
    }
    let repo_root = grant
        .get("repo")
        .and_then(Value::as_str)
        .map(str::trim)
        .and_then(|r| r.trim_end_matches('/').strip_suffix("/.git"))
        .filter(|s| !s.is_empty());
    match repo_root {
        Some(base) => PathBuf::from(format!("{base}-wt/{lane}")),
        None => PathBuf::from(format!("{}-wt/{lane}", fallback_root.display())),
    }
}

/// Concise sorted list of files changed in a sibling lane's room (committed off trunk plus uncommitted/untracked),
/// or `None` when the room is missing or unreadable. Runs bounded, fail-open git reads outside any writer lock.
pub(crate) fn lane_changed_files(git: &Git, room: &Path) -> Option<Vec<String>> {
    if !room.is_dir() {
        return None;
    }
    let mut files: BTreeSet<String> = BTreeSet::new();
    let mut any_ok = false;
    for args in [
        &["diff", "--name-only", "HEAD"][..],
        &["ls-files", "--others", "--exclude-standard"][..],
    ] {
        let ran = git.run(room, args);
        if ran.ok() {
            any_ok = true;
            for line in ran.out.lines().map(str::trim).filter(|s| !s.is_empty()) {
                files.insert(line.to_owned());
            }
        }
    }
    let refs = git.run(
        room,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/remotes/origin/main",
            "refs/heads/main",
            "refs/remotes/origin/master",
            "refs/heads/master",
        ],
    );
    let base = refs.ok().then(|| {
        let have: BTreeSet<&str> = refs.out.lines().map(str::trim).filter(|s| !s.is_empty()).collect();
        [
            "refs/remotes/origin/main",
            "refs/heads/main",
            "refs/remotes/origin/master",
            "refs/heads/master",
        ]
        .into_iter()
        .find(|cand| have.contains(cand))
    }).flatten();
    if let Some(base_ref) = base {
        let diff = git.run(room, &["diff", "--name-only", &format!("{base_ref}...HEAD")]);
        if diff.ok() {
            any_ok = true;
            for line in diff.out.lines().map(str::trim).filter(|s| !s.is_empty()) {
                files.insert(line.to_owned());
            }
        }
    }
    any_ok.then(|| files.into_iter().collect())
}

pub(crate) fn sibling_live_lanes(
    tasks: &crate::Tasks,
    book: &Book,
    settings: &Settings,
    root: &Path,
    lane: &str,
    task: Option<&str>,
    seat: &str,
) -> Vec<String> {
    let want_tasks = crate::custody::grant_task_ids(lane, task);
    if want_tasks.is_empty() {
        return Vec::new();
    }
    let Ok(g) = book.read() else {
        return Vec::new();
    };
    let aliases = fleetd_seats::record::current_names(&tasks.root);
    let mut candidates: Vec<(String, String, String, PathBuf)> = Vec::new();
    for (resource, existing) in g.all_live() {
        let Some(other_lane) = crate::custody::worktree_lane(resource) else { continue };
        if other_lane == lane {
            continue;
        }
        let holder = existing.get("holder").and_then(Value::as_str).unwrap_or("").trim();
        if holder.is_empty() || fleetd_bones::seat_passes::lifecycle::same_seat(holder, seat, &aliases) {
            continue;
        }
        let other_tasks = crate::custody::grant_task_ids(other_lane, existing.get("task").and_then(Value::as_str));
        for tid in &want_tasks {
            if other_tasks.iter().any(|t| t == tid) {
                let room = grant_room_path(existing, other_lane, root);
                if !candidates.iter().any(|(t, l, h, _)| t == tid && l == other_lane && h.eq_ignore_ascii_case(holder)) {
                    candidates.push((tid.clone(), other_lane.to_owned(), holder.to_owned(), room));
                }
            }
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let mut cache = crate::resident::lanefill::StandingLaneCache::default();
    let mut blocking_by_tid: std::collections::HashMap<String, Vec<(String, String)>> = std::collections::HashMap::new();
    let mut live: Vec<(String, String, String, PathBuf)> = Vec::new();
    for (tid, other_lane, holder, room) in candidates {
        let blocking = blocking_by_tid.entry(tid.clone()).or_insert_with(|| {
            fleetd_infra::roomstatus::fresh(|| {
                crate::resident::lanefill::blocking_lanes_for_row(&tasks.root, &g.rows, g.now, &tid, None, &mut cache)
            })
        });
        if blocking.iter().any(|(l, h)| l == &other_lane && h.eq_ignore_ascii_case(&holder)) {
            live.push((tid, other_lane, holder, room));
        }
    }
    live.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    const MAX_FILES: usize = 8;
    let git = Git { timeout: settings.git_timeout };
    live.into_iter()
        .map(|(tid, other_lane, holder, room)| {
            let summary = match lane_changed_files(&git, &room) {
                None => "room unreadable".to_owned(),
                Some(files) if files.is_empty() => "no changed files yet".to_owned(),
                Some(files) if files.len() <= MAX_FILES => format!("changed: {}", files.join(", ")),
                Some(files) => format!("changed: {}, +{} more", files[..MAX_FILES].join(", "), files.len() - MAX_FILES),
            };
            format!("fab work: NOTE {tid} has another live lane: {holder} on lane {other_lane} ({summary})")
        })
        .collect()
}

pub(crate) fn being_built(settings: &Settings, root: &Path, lane: &str, task: Option<&str>, seat: &str) -> Vec<String> {
    let mut ids = fleetd_infra::taskid::lane_task_ids(lane);
    if let Some(task) = task.filter(|t| !ids.iter().any(|id| id == t)) {
        ids.push(task.to_owned());
    }
    if ids.is_empty() {
        return Vec::new();
    }
    let git = Git { timeout: settings.git_timeout };
    let greps: Vec<String> = ids.iter().map(|id| format!("--grep=({id})")).collect();
    let mut args = vec![
        "log", "--ignore-missing", "--fixed-strings", "--since=1.day.ago", "--source",
        "--format=%x1e%S%x1f%ct%x1f%(trailers:key=Fleet-Seat,valueonly,separator=%x2C)%x1f%B",
    ];
    args.extend(greps.iter().map(String::as_str));
    args.extend(["--glob=refs/heads/lane/", "--not", "refs/heads/main", "refs/remotes/origin/main", "--"]);
    let ran = git.run(root, &args);
    if !ran.ok() {
        return Vec::new();
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let mut told = std::collections::BTreeSet::new();
    let mut lines = Vec::new();
    for entry in ran.out.split('\u{1e}') {
        let mut field = entry.splitn(4, '\u{1f}');
        let (Some(source), Some(at), Some(trailer), Some(message)) = (field.next(), field.next(), field.next(), field.next()) else { continue };
        let Some(theirs) = source.strip_prefix("refs/heads/lane/").filter(|l| *l != lane) else { continue };
        let holder = || git.run(root, &["config", "--get", &format!("branch.lane/{theirs}.fabLeaseHolder")]).out.trim().to_owned();
        let who = Some(trailer.trim().to_owned()).filter(|w| !w.is_empty()).unwrap_or_else(holder);
        if who == seat {
            continue;
        }
        for id in ids.iter().filter(|id| message.contains(&format!("({id})"))) {
            if !told.insert((id.clone(), theirs.to_owned())) {
                continue;
            }
            let tip = git.run(root, &["rev-parse", "--short=11", source]).out.trim().to_owned();
            let ago = at.parse::<i64>().map_or(0, |at| (now - at).max(0) / 60);
            let who = if who.is_empty() { "an unnamed agent" } else { &who };
            lines.push(format!("fab work: NOTE {id} is being built: {who}, lane {theirs}, tip {tip}, {ago} min ago"));
        }
    }
    lines
}
