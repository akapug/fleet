use super::*;
pub(super) use crate::turnnote::owner_key;

/// The edited file a PostToolUse names: `file_path`, `notebook_path` or `path`, whichever the edit tool carries.
pub(super) fn edited_path(payload: &Map<String, Value>) -> Option<String> {
    let input = payload.get("tool_input").and_then(Value::as_object)?;
    ["file_path", "notebook_path", "path"]
        .iter()
        .filter_map(|k| input.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .find(|p| !p.is_empty())
        .map(str::to_string)
}

/// The session a scheduled check answers to, resolved once per event: the state key findings land under
/// ([`owner_key`], a subagent's its own), the seat counters bump for, and the snapshot every scheduled file of
/// the event shares — the caller's environment included, which the check runs under.
pub(super) fn session_snap(
    global_dir: &Path,
    front_root: &Path,
    _settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    knobs: &Knobs,
) -> Option<(String, Snap)> {
    let sid = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let seat = crate::facts::seat::chat_name(environ, global_dir, front_root).unwrap_or_else(|| sid.to_string());
    let mix = fleetd_seats::toolmix::Knobs::new(None, None, None);
    // A subagent's payload names its agent_id: its findings live in that agent's own dir, keyed apart from the
    // parent's pending set, so neither ever delivers the other's.
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    let session = owner_key(sid, agent);
    let sd = session_dir(global_dir, &session);
    Some((
        session,
        Snap {
            global_dir: global_dir.to_path_buf(),
            sd,
            seat,
            environ: Arc::new(environ.clone()),
            knobs: knobs.clone(),
            mix,
            content_sha256: None,
            swept: false,
            known: now_epoch(),
            suite_hinted: false,
            told: Arc::default(),
            told_elsewhere: Arc::default(),
        },
    ))
}

/// Words of an error no other file can cause or cure: it does not parse, or a name of its own is not used.
pub(super) const STANDS_ALONE: &[&str] = &[
    "syntax", "expected one of", "expected `", "unclosed", "unterminated", "was never closed", "unexpected ", "' expected",
    "unused", "never used", "not used",
];

pub(super) fn needs_another_file(msg: &str) -> bool {
    let msg = msg.to_ascii_lowercase();
    !STANDS_ALONE.iter().any(|word| msg.contains(word))
}

/// The home directory from `environ`, else the process environment, canonicalized when possible.
pub(super) fn home_of(environ: &BTreeMap<String, String>) -> Option<PathBuf> {
    let raw = environ
        .get("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").filter(|s| !s.is_empty()).map(PathBuf::from))?;
    Some(std::fs::canonicalize(&raw).unwrap_or(raw))
}

fn process_home() -> Option<PathBuf> {
    let raw = std::env::var_os("HOME").filter(|s| !s.is_empty()).map(PathBuf::from)?;
    Some(std::fs::canonicalize(&raw).unwrap_or(raw))
}

/// Whether `dir` is `home` itself or an ancestor of `home` (e.g. `/`, `/home`).
/// A stray `.git` in `$HOME` must never turn the whole home folder into a checked repository.
pub(super) fn is_home_or_ancestor(dir: &Path, home: Option<&Path>) -> bool {
    let Some(home) = home else { return false };
    if home == dir || home.starts_with(dir) {
        return true;
    }
    std::fs::canonicalize(dir).ok().is_some_and(|canon| home == canon || home.starts_with(&canon))
}

/// The nearest ancestor holding `.git`, unfiltered.
pub(super) fn raw_checkout(path: &Path) -> Option<&Path> {
    path.ancestors().skip(1).take(CHECKOUT_MAX_DEPTH).find(|dir| dir.join(".git").exists())
}

/// The nearest ancestor holding `.git`, excluding `$HOME` and its ancestors.
pub(super) fn checkout(path: &Path) -> Option<&Path> {
    let home = process_home();
    raw_checkout(path).filter(|dir| !is_home_or_ancestor(dir, home.as_deref()))
}

/// Whether `path` belongs to a repository whose root is `$HOME` (or an ancestor), or sits directly in `$HOME`.
pub(super) fn is_home_repo_file(path: &Path, environ: &BTreeMap<String, String>) -> bool {
    let home = home_of(environ);
    if raw_checkout(path).is_some_and(|dir| is_home_or_ancestor(dir, home.as_deref())) {
        return true;
    }
    is_home_or_ancestor(&workspace_root(path), home.as_deref())
}

pub(super) fn note_edit(sd: &Path, path: &Path) {
    let mut edited = EDITED.lock().unwrap_or_else(|e| e.into_inner());
    edited.retain(|(s, p, _)| s != sd || p != path);
    if edited.len() >= EDITS_CAP {
        edited.pop_front();
    }
    edited.push_back((sd.to_path_buf(), path.to_path_buf(), Instant::now()));
}

/// Whether the errors for `path`, from a run that began at `began`, wait for one more run: its agent edited
/// another file of the checkout since, every error could be another file's doing, and one of the texts was not
/// held before. A text is held once, so an agent that edits without pause still hears its errors.
pub(super) fn hold<'a>(sd: &Path, path: &Path, began: Instant, msgs: impl Iterator<Item = &'a str> + Clone) -> bool {
    if !msgs.clone().all(needs_another_file) {
        return false;
    }
    let Some(root) = checkout(path) else { return false };
    let later = EDITED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(s, p, at)| s == sd && p != path && *at > began && p.starts_with(root));
    if !later {
        return false;
    }
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let mut fresh = false;
    for msg in msgs {
        if held.iter().any(|(s, p, m)| s == sd && p == path && m == msg) {
            continue;
        }
        if held.len() >= EDITS_CAP {
            held.pop_front();
        }
        held.push_back((sd.to_path_buf(), path.to_path_buf(), msg.to_string()));
        fresh = true;
    }
    fresh
}

/// Schedule one file for the session `session_snap` resolved: the skip roots and the extension filter apply
/// here so an edit-tool observation and a sweep candidate meet the same bar, then the worker's pending set
/// takes it exactly as [`observe`] always has. `tool_use_id` feeds hint-change tracking; a sweep has none.
pub(super) fn schedule_file(session: &str, snap: &Snap, path: &str, mtime: SystemTime, len: u64, tool_use_id: Option<&str>) {
    if under_skip_roots(path, &snap.knobs.skip_roots) {
        return;
    }
    if is_home_repo_file(Path::new(path), &snap.environ) {
        return;
    }
    if !snap.knobs.exts.is_empty() {
        let ext = Path::new(path)
            .extension()
            .map(|e| e.to_string_lossy().trim_start_matches('.').to_lowercase())
            .unwrap_or_default();
        if !snap.knobs.exts.contains(&ext) {
            return;
        }
    }
    note_hint_changed(&snap.global_dir, &snap.sd, &snap.seat, path, mtime, len, tool_use_id);
    let _ = worker().tx.send(Msg::Schedule {
        key: Key { global_dir: snap.global_dir.clone(), session: session.to_string(), path: path.to_string() },
        mtime,
        len,
        snap: Box::new(snap.clone()),
    });
}

pub(super) fn payload_sd(global_dir: &Path, payload: &Map<String, Value>) -> Option<PathBuf> {
    let sid = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    Some(session_dir(global_dir, &owner_key(sid, agent)))
}

pub(super) fn note_turn_start(sd: &Path) {
    let mut turns = TURN_MUTATED.lock().unwrap_or_else(|e| e.into_inner());
    turns.retain(|(s, _)| s != sd);
    if turns.len() >= EDITS_CAP {
        turns.pop_front();
    }
    turns.push_back((sd.to_path_buf(), false));
}

pub(super) fn note_turn_mutated(sd: &Path) {
    let mut turns = TURN_MUTATED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, mutated)) = turns.iter_mut().find(|(s, _)| s == sd) {
        *mutated = true;
    }
}

pub(super) fn turn_clean(sd: &Path) -> bool {
    TURN_MUTATED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(s, mutated)| s == sd && !*mutated)
}

pub(super) fn take_turn_mutated(sd: &Path) -> Option<bool> {
    let mut turns = TURN_MUTATED.lock().unwrap_or_else(|e| e.into_inner());
    let pos = turns.iter().position(|(s, _)| s == sd)?;
    turns.remove(pos).map(|(_, mutated)| mutated)
}

pub(super) fn shell_is_readonly(global_dir: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>) -> bool {
    let Some(raw) = payload
        .get("tool_input")
        .and_then(|v| v.get("command"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    let id = payload.get("tool_use_id").and_then(Value::as_str).unwrap_or_default();
    let cmd = crate::hubcost::recorded_operand(global_dir, id, raw)
        .unwrap_or_else(|| fleetd_chat::delivery::without_own_call(raw).to_owned());
    crate::settle::record::is_readonly_bash(settings, &cmd)
}

/// PreToolUse hook for turn-mutation tracking: if a non-passive, non-edit, non-readonly tool is allowed to start,
/// mark the turn mutated before execution so an interrupted tool (no PostToolUse/PostToolUseFailure) still triggers
/// the turn-end `Stop` sweep. Fast-paths out with no command parsing when the turn is untracked or already mutated.
pub fn note_tool_start(global_dir: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>) {
    let Some(sd) = payload_sd(global_dir, payload) else { return };
    if !turn_clean(&sd) {
        return;
    }
    let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if PASSIVE_TOOLS.contains(&tool) || crate::hosted::EDIT_TOOLS.contains(&tool) {
        return;
    }
    if (tool == "Bash" || tool == "Monitor") && shell_is_readonly(global_dir, settings, payload) {
        return;
    }
    note_turn_mutated(&sd);
}

/// PostToolUseFailure hook for turn-mutation tracking: a failed non-passive, non-readonly call (e.g. a shell command
/// that wrote a file and exited non-zero, or a partially-applied edit) marks the turn mutated so `Stop` sweeps it.
pub fn note_tool_failure(global_dir: &Path, settings: &BTreeMap<String, Value>, payload: &Map<String, Value>) {
    let Some(sd) = payload_sd(global_dir, payload) else { return };
    if !turn_clean(&sd) {
        return;
    }
    let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if PASSIVE_TOOLS.contains(&tool) {
        return;
    }
    if (tool == "Bash" || tool == "Monitor") && shell_is_readonly(global_dir, settings, payload) {
        return;
    }
    note_turn_mutated(&sd);
}

/// The PostToolUse observation: an edit tool's call records (session, path) into the worker's pending set. Called
/// from the chain's PostToolUse arm on an Allow verdict — the settlement path has no caller environment, and the
/// check must run under the seat's, so the snapshot is taken here where `environ` is in hand.
pub fn observe(global_dir: &Path, front_root: &Path, settings: &BTreeMap<String, Value>, environ: &BTreeMap<String, String>, payload: &Map<String, Value>) {
    observe_with(global_dir, front_root, settings, environ, payload, EditCheckOverrides::default());
}

pub fn observe_with(
    global_dir: &Path,
    front_root: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    overrides: EditCheckOverrides,
) {
    let Some(knobs) = knobs(settings, overrides) else { return };
    ask_owed(global_dir, front_root, settings, environ, payload, &knobs);
    let tool = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
    if tool == "Bash" || tool == "Monitor" {
        // A provably read-only shell call changed no file: skip the off-clock git sweep and keep the turn clean.
        if shell_is_readonly(global_dir, settings, payload) {
            return;
        }
        if let Some(sd) = payload_sd(global_dir, payload) {
            note_turn_mutated(&sd);
        }
        sweep_edited(global_dir, front_root, settings, environ, payload, &knobs);
        return;
    }
    if PASSIVE_TOOLS.contains(&tool) {
        return;
    }
    if !crate::hosted::EDIT_TOOLS.contains(&tool) {
        if let Some(sd) = payload_sd(global_dir, payload) {
            note_turn_mutated(&sd);
        }
        return;
    }
    let Some(raw) = edited_path(payload) else {
        if let Some(sd) = payload_sd(global_dir, payload) {
            note_turn_mutated(&sd);
        }
        return;
    };
    let path = if Path::new(&raw).is_absolute() {
        PathBuf::from(&raw)
    } else {
        environ
            .get("PWD")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")))
            .join(&raw)
    };
    let path = path.to_string_lossy().into_owned();
    let Ok(meta) = std::fs::metadata(&path) else {
        if let Some(sd) = payload_sd(global_dir, payload) {
            note_turn_mutated(&sd);
        }
        return;
    };
    let Ok(mtime) = meta.modified() else { return };
    let len = meta.len();
    let Some((session, snap)) = session_snap(global_dir, front_root, settings, environ, payload, &knobs) else { return };
    note_edit(&snap.sd, Path::new(&path));
    schedule_file(&session, &snap, &path, mtime, len, payload.get("tool_use_id").and_then(Value::as_str));
}

/// The paths this session has edited with an edit tool, newest first.
pub(super) fn edited_paths(sd: &Path) -> Vec<PathBuf> {
    EDITED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .filter(|(s, ..)| s == sd)
        .map(|(_, path, _)| path.clone())
        .collect()
}

/// The first file the session `sd` edited in the checkout `root`, of the same language as `sibling`, whose modification time is after `since`; `None` when none.
pub(super) fn edited_after_since(sd: &Path, since: f64, root: &Path, sibling: &Path) -> Option<PathBuf> {
    let ext = sibling.extension()?;
    let sibling = sibling.to_path_buf();
    EDITED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .filter(|(s, p, _)| s == sd && p != &sibling && p.starts_with(root) && p.extension() == Some(ext))
        .filter_map(|(_, p, _)| {
            let mtime = std::fs::metadata(p).and_then(|m| m.modified()).ok()?;
            let secs = mtime.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs_f64();
            (secs > since).then_some(p.clone())
        })
        .next()
}

/// Single-worker bounded queue for off-clock shell sweeps: catches panics per job so one bad job cannot kill
/// host-wide sweeps, and respawns on `Disconnected` (or after a transient spawn failure) instead of caching a
/// dead sender forever.
pub(super) struct SweepLine<T: Send + 'static> {
    pub(super) tx: Mutex<Option<std::sync::mpsc::SyncSender<T>>>,
    run: fn(T),
}

impl<T: Send + 'static> SweepLine<T> {
    pub(super) const fn new(run: fn(T)) -> Self {
        Self { tx: Mutex::new(None), run }
    }

    pub(super) fn enqueue(&self, item: T) {
        let mut guard = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        let item = match guard.as_ref() {
            Some(tx) => match tx.try_send(item) {
                Ok(()) | Err(std::sync::mpsc::TrySendError::Full(_)) => return,
                Err(std::sync::mpsc::TrySendError::Disconnected(item)) => {
                    *guard = None;
                    item
                }
            },
            None => item,
        };
        let (tx, rx) = std::sync::mpsc::sync_channel::<T>(SWEEP_LINE);
        let run = self.run;
        if std::thread::Builder::new()
            .name("editcheck-sweep".into())
            .spawn(move || {
                for job in rx {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(job)));
                }
            })
            .is_ok()
        {
            let _ = tx.try_send(item);
            *guard = Some(tx);
        }
    }
}

pub(super) fn run_sweep_edited((edited, session, snap): (Vec<PathBuf>, String, Snap)) {
    let mut swept = BTreeSet::new();
    for root in edited.iter().filter_map(|path| checkout(path)) {
        if swept.len() >= SWEEP_MAX_ROOTS {
            break;
        }
        sweep_root(&snap.global_dir, root, &session, &snap, snap.knobs.sweep_max, false, true, &mut swept);
    }
}

pub(super) fn sweep_edited(
    global_dir: &Path,
    front_root: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    knobs: &Knobs,
) {
    if knobs.sweep_max == 0 {
        return;
    }
    let Some((session, mut snap)) = session_snap(global_dir, front_root, settings, environ, payload, knobs) else { return };
    let edited = edited_paths(&snap.sd);
    if edited.is_empty() {
        return;
    }
    snap.swept = true;
    // Off the clock: git takes 0.1 to 0.4 s of a checkout, and the agent waits for this answer. One thread, so one
    // sweep at a time for the whole host. A full line drops this one: the next shell call or the turn's end takes it.
    static LINE: SweepLine<(Vec<PathBuf>, String, Snap)> = SweepLine::new(run_sweep_edited);
    LINE.enqueue((edited, session, snap));
}

/// The workspace roots a boundary event sweeps: the payload's `cwd` and the caller's `PWD`, each anchored to its
/// nearest workspace marker ([`workspace_root`]), deduplicated, bounded. `workspace_root` reads its input as a
/// file path, so the directory itself is named through a probe component.
pub(super) fn sweep_roots(payload: &Map<String, Value>, environ: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for cwd in [
        payload.get("cwd").and_then(Value::as_str),
        environ.get("PWD").map(String::as_str),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|s| !s.is_empty())
    {
        let root = workspace_root(&Path::new(cwd).join(".sweep-probe"));
        if !roots.contains(&root) {
            roots.push(root);
            if roots.len() >= SWEEP_MAX_ROOTS {
                break;
            }
        }
    }
    roots
}

/// The trunk merge-base a first-sight sweep diffs from, so a lane's already-committed work is met once:
/// `origin/main`, then `origin/HEAD`; None where neither resolves (a local-only repo then diffs nothing until
/// its HEAD first moves).
pub(super) fn sweep_merge_base(root: &Path, head: &str) -> Option<String> {
    for reference in ["origin/main", "origin/HEAD"] {
        if let Some(out) = crate::facts::git::run_git_quiet_ok(root, &["merge-base", "HEAD", reference], SWEEP_GIT_BOUND, SWEEP_GIT_CAP) {
            let base = out.trim();
            if !base.is_empty() && base != head {
                return Some(base.to_string());
            }
        }
    }
    None
}

/// Whether a commit subject is mechanical estate churn, never this seat's edits: lands, take-outs and reverts
/// bring or undo whole lanes, so their files were judged on the lane (or need no judgment at all).
pub(super) fn sweep_mechanical(subject: &str) -> bool {
    let s = subject.trim_start();
    s.starts_with("land lane/") || s.starts_with("take out lane/") || s.starts_with("revert ")
}

/// The other side of each merge, cherry-pick or revert open in this checkout: what it brought differs from HEAD
/// too, so a file is the agent's own only when it differs from these as well.
pub(super) fn sweep_open_sides(root: &Path) -> Vec<String> {
    let Some(gitdir) = root.to_str().and_then(crate::facts::git::find_git_dir) else { return Vec::new() };
    let mut sides = Vec::new();
    // A revert brings what stood before the commit it undoes.
    for (head, before) in [("MERGE_HEAD", ""), ("CHERRY_PICK_HEAD", ""), ("REVERT_HEAD", "^")] {
        // fail-open-allow: no such file is no such operation; an unread one leaves every difference to be checked
        let Ok(text) = fleetd_infra::fs::read_regular(&Path::new(&gitdir).join(head)) else { continue };
        sides.extend(String::from_utf8_lossy(&text).split_whitespace().map(|sha| format!("{sha}{before}")));
    }
    sides
}

/// The files the lane's own new commits touched since `from`: `git log --first-parent --no-merges` with each
/// commit's subject ahead of its names (`\x1fCOMMIT\x1f` markers), mechanical subjects skipped, the newest
/// `SWEEP_MAX_COMMITS` commits read. First-parent keeps a merge's brought-in trunk changes out, and a commit the
/// trunk already holds is left: a fast-forward or a move to the trunk's tip brings other agents' work.
pub(super) fn sweep_commit_files(root: &Path, from: &str, head: &str) -> Vec<PathBuf> {
    let range = format!("{from}..{head}");
    let Some(out) = crate::facts::git::run_git_quiet_ok(
        root,
        &[
            "log", "--ignore-missing", "--first-parent", "--no-merges", "--pretty=format:%x1fCOMMIT%x1f%s", "--name-only",
            &range, "^origin/main", "^origin/HEAD",
        ],
        SWEEP_GIT_BOUND,
        SWEEP_GIT_CAP,
    ) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for chunk in out.split("\u{1f}COMMIT\u{1f}").skip(1).take(SWEEP_MAX_COMMITS) {
        let mut lines = chunk.lines();
        let Some(subject) = lines.next() else { continue };
        if sweep_mechanical(subject) {
            continue;
        }
        files.extend(lines.filter(|l| !l.trim().is_empty()).map(|p| root.join(p.trim())));
    }
    files
}

/// Parse one NUL-delimited `git status --porcelain=v1 -z` record (`XY PATH`) into `([X, Y], path)`.
pub(super) fn parse_status_entry(entry: &str) -> Option<([u8; 2], &str)> {
    let bytes = entry.as_bytes();
    if bytes.len() < 4 || bytes[2] != b' ' {
        return None;
    }
    Some(([bytes[0], bytes[1]], &entry[3..]))
}

/// The sweep's `git status` arguments, verbatim: the answer is cached per checkout, so they must never drift.
pub(super) const SWEEP_STATUS_ARGS: [&str; 6] = [
    "status",
    "--porcelain=v1",
    "-z",
    "--untracked-files=all",
    "--no-renames",
    "--ignore-submodules=dirty",
];

/// One checkout's cached `git status` answer and everything that makes it true: the HEAD commit it was taken
/// at, the stamps of the `.git` files the answer can read (the index — staged state is half the porcelain —
/// the configs `status` honors, `info/exclude`, `info/attributes`), the worktree ctime horizon it was spawned
/// at, and its age for the TTL backstop. Held answers are shared across sessions: a checkout's status is a
/// fact about the checkout, not the seat asking (goal/12 — the sweep was the hub's clearest items×time spawn).
pub(super) struct SweepStatus {
    pub(super) head: String,
    pub(super) stamps: Vec<Option<fleetd_infra::filecache::FileStamp>>,
    pub(super) changed_after_ns: i128,
    pub(super) at: f64,
    pub(super) out: Arc<str>,
}

/// The sweep's status answers by checkout. A hit costs one bounded ctime walk and a handful of stats, never a
/// spawn; a miss pays exactly the spawn it would have run anyway.
pub(super) static SWEEP_STATUS: Mutex<BTreeMap<PathBuf, SweepStatus>> = Mutex::new(BTreeMap::new());

/// The `.git` files a `git status` answer can depend on, as stat stamps: the index, the configs, and the
/// info-dir exclude/attribute files in both the per-worktree gitdir and the common dir (which one git reads
/// differs by layout, so both are stamped). `None` where a file does not exist — one appearing later still
/// differs. `None` overall where the checkout's git layout cannot be read without spawning git: such a root
/// simply never caches and pays the spawn every sweep, exactly as before.
pub(super) fn sweep_status_stamps(git_root: &Path) -> Option<Vec<Option<fleetd_infra::filecache::FileStamp>>> {
    let (gitdir, common) = fleetd_infra::revlist_cache::gitdirs_no_spawn(git_root)?;
    let mut paths = vec![
        gitdir.join("index"),
        gitdir.join("config"),
        gitdir.join("config.worktree"),
        gitdir.join("info").join("exclude"),
        gitdir.join("info").join("attributes"),
        common.join("config"),
        common.join("info").join("exclude"),
        common.join("info").join("attributes"),
    ];
    paths.sort();
    paths.dedup();
    Some(paths.iter().map(|p| fleetd_infra::filecache::FileStamp::of_file(p)).collect())
}

/// The worktree half of a cached status's validity: true while no entry at or under `root` carries a ctime
/// newer than `changed_after_ns` — the instant the answer's `git status` was spawned, so anything the scan
/// could not have seen is newer. `.git` internals are the stamps' and HEAD's job and are never walked; a
/// directory or entry that cannot be read proves nothing, so the walk calls the tree busy — the sweep pays
/// the fresh status it would have run anyway, never a guessed-quiet answer. Deletions need no entry of their
/// own: a file gone since the answer fails the same `metadata`/`lately` reads a fresh ` D` line would.
pub(super) fn sweep_worktree_quiet(root: &Path, changed_after_ns: i128) -> bool {
    let deadline = Instant::now() + SWEEP_PROBE_BOUND;
    let mut stack = vec![root.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { return false };
        for entry in entries {
            seen += 1;
            if seen > SWEEP_PROBE_MAX_ENTRIES || ((seen & 0x3FF) == 0 && Instant::now() >= deadline) {
                return false;
            }
            let Ok(entry) = entry else { return false };
            if entry.file_name().to_str() == Some(".git") {
                continue;
            }
            // `DirEntry::metadata` does not traverse symlinks: a link's own times are what `git status`
            // reports for it, and a link to a directory is never descended (git does not follow either).
            let Ok(meta) = entry.metadata() else { return false };
            #[cfg(unix)]
            let changed = {
                use std::os::unix::fs::MetadataExt as _;
                i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec())
            };
            #[cfg(not(unix))]
            let changed = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(i128::MIN, |t| i128::try_from(t.as_nanos()).unwrap_or(i128::MAX));
            if changed > changed_after_ns {
                return false;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    true
}

/// The sweep's one `git status`, from the per-checkout cache while it still answers what a fresh spawn
/// would: HEAD, the `.git` stamps and the TTL hold, and the ctime walk proves no worktree entry moved since
/// the answer was taken. Anything else pays the spawn and refills the cache. `head` is the commit
/// [`sweep_root`] already resolved — the same string the baseline records, so the key costs nothing extra.
pub(super) fn sweep_status(git_root: &Path, head: &str) -> Option<Arc<str>> {
    let run_status = || crate::facts::git::run_git_quiet_ok(git_root, &SWEEP_STATUS_ARGS, SWEEP_GIT_BOUND, SWEEP_GIT_CAP);
    let Some(stamps) = sweep_status_stamps(git_root) else {
        return run_status().map(Arc::from);
    };
    let now = now_epoch();
    let held = {
        let map = SWEEP_STATUS.lock().unwrap_or_else(|e| e.into_inner());
        map.get(git_root)
            .filter(|entry| entry.head == head && entry.stamps == stamps && now - entry.at < SWEEP_STATUS_TTL_S)
            .map(|entry| (entry.changed_after_ns, Arc::clone(&entry.out)))
    };
    if let Some((changed_after_ns, out)) = held {
        if sweep_worktree_quiet(git_root, changed_after_ns) {
            return Some(out);
        }
    }
    // The horizon is taken before the spawn: a write that lands while git starts still postdates it, so the
    // next sweep's walk sees it and pays the fresh status this answer may have missed.
    let Some(changed_after_ns) = fleetd_infra::time::unix_now_ns() else {
        return run_status().map(Arc::from);
    };
    let out = run_status()?;
    let arc: Arc<str> = Arc::from(out);
    if arc.len() <= SWEEP_STATUS_MAX_BYTES {
        let mut map = SWEEP_STATUS.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= SWEEP_STATUS_CAP {
            if let Some(oldest) = map.iter().min_by(|a, b| a.1.at.total_cmp(&b.1.at)).map(|(k, _)| k.clone()) {
                map.remove(&oldest);
            }
        }
        map.insert(
            git_root.to_path_buf(),
            SweepStatus { head: head.to_string(), stamps, changed_after_ns, at: now_epoch(), out: Arc::clone(&arc) },
        );
    }
    Some(arc)
}

/// One workspace root's sweep: every file whose bytes changed since the last answer — uncommitted work first
/// (the common blind write: a shell redirection, a script, `cargo fmt`), then the lane's own new commits —
/// scheduled through the same path an edit-tool write takes, newest first, at most `max`. The baseline file
/// records the HEAD this sweep answered, so a moved HEAD diffs exactly the commits since; a first sight diffs
/// from the trunk merge-base so a lane's existing committed work is met once. The baseline is written after the
/// schedules are sent: a lost write re-sweeps (the content cache makes the repeat cheap), a lost schedule would
/// be the blind spot again. `new_only` (a shell call's sweep) takes just what changed since the last one: the rest
/// is queued, running or answered, and naming it again while its run is out would start a second run of it.
#[allow(clippy::too_many_arguments)]
pub(super) fn sweep_root(global_dir: &Path, root: &Path, session: &str, snap: &Snap, max: usize, force: bool, new_only: bool, swept: &mut BTreeSet<PathBuf>) {
    let Ok(root) = std::fs::canonicalize(root) else { return };
    // The sweep answers for the checkout, not the anchor: `workspace_root` can land on a crate's Cargo.toml
    // inside a repo, while git reports `--name-only` paths toplevel-relative and scopes `ls-files` to its cwd.
    // Everything below runs at the toplevel so paths join once and no untracked file outside the anchor hides;
    // two anchors in one checkout (`cwd` and `PWD` in different crates) sweep it once.
    // The two ref questions are read from the repository's files; git is started only where that reader declines.
    let top = fleetd_infra::revlist_cache::show_toplevel_no_spawn(&root)
        .or_else(|| crate::facts::git::run_git_quiet_ok(&root, &["rev-parse", "--show-toplevel"], SWEEP_GIT_BOUND, SWEEP_GIT_CAP).map(|top| PathBuf::from(top.trim())));
    let Some(Ok(git_root)) = top.map(std::fs::canonicalize) else { return };
    if is_home_or_ancestor(&git_root, home_of(&snap.environ).as_deref()) {
        return;
    }
    if !swept.insert(git_root.clone()) {
        return;
    }
    let dir = global_dir.join(".state").join(SWEEP_DIR);
    let _ = std::fs::create_dir_all(&dir);
    let base_path = dir.join(format!("{}.json", fleetd_infra::crypto::sha256_hex(git_root.to_string_lossy().as_bytes())));
    let prior: Option<(String, f64)> = fleetd_infra::fs::read_regular(&base_path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| Some((v.get("head")?.as_str()?.to_string(), v.get("at")?.as_f64()?)));
    let started = now_epoch();
    if !force && prior.as_ref().is_some_and(|(_, at)| started - at < SWEEP_MIN_INTERVAL_S) {
        return;
    }
    let head = fleetd_infra::revlist_cache::resolve_commit_ref_no_spawn(&git_root, "HEAD")
        .or_else(|| crate::facts::git::run_git_quiet_ok(&git_root, &["rev-parse", "--verify", "HEAD^{commit}"], SWEEP_GIT_BOUND, SWEEP_GIT_CAP));
    let Some(head) = head else { return };
    let head = head.trim().to_string();
    if head.is_empty() {
        return;
    }
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut candidates: Vec<PathBuf> = Vec::new();
    // Uncommitted work: tracked differences to HEAD, then untracked files (.gitignore already applied) — only what
    // changed lately, or a file left lying in a checkout is asked at every boundary for good. The margin reaches
    // back before the last sweep, so a check a restart lost is asked again. "Changed" is ctime — change time —
    // not mtime: tar, cp -p, rsync -a and touch -r preserve mtime but never ctime, so a file placed with its old
    // timestamp is still taken; the chmods and renames that also move ctime cost one schedule apiece, which
    // fire()'s (mtime, len) check and content-sha cache answer without a rerun.
    let since = match prior.as_ref() {
        // A second of margin for the kernel's coarse change times.
        Some((_, at)) if new_only => at - 1.0,
        Some((_, at)) => at - snap.knobs.sweep_age_s,
        None => started - snap.knobs.sweep_age_s,
    };
    let lately = |path: &Path| {
        let Ok(meta) = std::fs::metadata(path) else { return false };
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt as _;
            meta.ctime() as f64 + meta.ctime_nsec() as f64 / 1e9
        };
        #[cfg(not(unix))]
        let changed = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(f64::NEG_INFINITY, |t| t.as_secs_f64());
        changed >= since
    };
    let mut brought: Option<Vec<BTreeSet<String>>> = None;
    // One `git status` answers both tracked changes against HEAD and untracked non-ignored files (`-uall` lists
    // every file inside untracked directories; `--no-renames` avoids rename scoring and extra ORIG_PATH records;
    // `--ignore-submodules=dirty` matches `git diff HEAD`). The answer comes from the per-checkout cache while
    // HEAD, the `.git` stamps and the worktree's ctimes say it still holds — the sweep's hottest spawn was this
    // full-worktree read per event per root (goal/12).
    if let Some(out) = sweep_status(&git_root, &head) {
        let mut entries = out.split('\0');
        while let Some(entry) = entries.next() {
            let Some((xy, p)) = parse_status_entry(entry) else {
                continue;
            };
            if matches!(xy[0], b'R' | b'C') || matches!(xy[1], b'R' | b'C') {
                // Defensive: even with `--no-renames`, consume any trailing ORIG_PATH NUL record if emitted.
                let _ = entries.next();
            }
            if xy == *b"!!" || p.is_empty() {
                continue;
            }
            let tracked = xy != *b"??";
            if tracked {
                let sides = brought.get_or_insert_with(|| {
                    sweep_open_sides(&git_root)
                        .iter()
                        .filter_map(|side| crate::facts::git::run_git_quiet_ok(&git_root, &["diff", "--name-only", "-z", side], SWEEP_GIT_BOUND, SWEEP_GIT_CAP))
                        .map(|out| out.split('\0').map(str::to_string).collect())
                        .collect()
                });
                if !sides.iter().all(|differs| differs.contains(p)) {
                    continue;
                }
            }
            let path = git_root.join(p);
            if lately(&path) && seen.insert(path.clone()) {
                candidates.push(path);
            }
        }
    }
    // Committed work: the commits since the last answer, or since the trunk merge-base on a first sight.
    // Never gate committed files on `lately()`: `from..head` is already strictly the unseen commits, and
    // advancing `base_path`'s `head` below would drop any skipped commit file permanently.
    let from = match prior.as_ref().map(|(h, _)| h.as_str()) {
        Some(old) if old != head => Some(old.to_string()),
        Some(_) => None,
        None => sweep_merge_base(&git_root, &head),
    };
    if let Some(from) = from {
        for path in sweep_commit_files(&git_root, &from, &head) {
            if seen.insert(path.clone()) {
                candidates.push(path);
            }
        }
    }
    // Stat once, keep real files the filters admit, newest first, at most `max` scheduled.
    let mut eligible: Vec<(PathBuf, SystemTime, u64)> = candidates
        .into_iter()
        .filter_map(|path| {
            let p = path.to_string_lossy().into_owned();
            let meta = std::fs::metadata(&path).ok()?;
            if !meta.is_file() {
                return None;
            }
            let mtime = meta.modified().ok()?;
            Some((path, mtime, meta.len(), p))
        })
        .filter(|(_, _, _, p)| {
            !under_skip_roots(p, &snap.knobs.skip_roots)
                && (snap.knobs.exts.is_empty() || {
                    let ext = Path::new(p)
                        .extension()
                        .map(|e| e.to_string_lossy().trim_start_matches('.').to_lowercase())
                        .unwrap_or_default();
                    snap.knobs.exts.contains(&ext)
                })
        })
        .map(|(path, mtime, len, _)| (path, mtime, len))
        .collect();
    eligible.sort_by_key(|e| std::cmp::Reverse(e.1));
    for (path, mtime, len) in eligible.into_iter().take(max) {
        schedule_file(session, snap, &path.to_string_lossy(), mtime, len, None);
    }
    let doc = serde_json::json!({"head": head, "at": started});
    let _ = atomic_write_no_sync(&base_path, format!("{doc}\n").as_bytes(), 0o600);
}

pub fn sweep(
    global_dir: &Path,
    front_root: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    turn_end: bool,
) {
    sweep_with(global_dir, front_root, settings, environ, payload, turn_end, EditCheckOverrides::default());
}

pub fn sweep_with(
    global_dir: &Path,
    front_root: &Path,
    settings: &BTreeMap<String, Value>,
    environ: &BTreeMap<String, String>,
    payload: &Map<String, Value>,
    turn_end: bool,
    overrides: EditCheckOverrides,
) {
    let Some(knobs) = knobs(settings, overrides) else { return };
    ask_owed(global_dir, front_root, settings, environ, payload, &knobs);
    if knobs.sweep_max == 0 {
        return;
    }
    let Some((session, mut snap)) = session_snap(global_dir, front_root, settings, environ, payload, &knobs) else { return };
    if turn_end {
        if take_turn_mutated(&snap.sd) == Some(false) {
            return;
        }
    } else {
        note_turn_start(&snap.sd);
    }
    snap.swept = true;
    let mut swept = BTreeSet::new();
    let mut queued_roots = sweep_roots(payload, environ);
    for path in edited_paths(&snap.sd) {
        if let Some(root) = checkout(&path) {
            let root = root.to_path_buf();
            if !queued_roots.contains(&root) {
                queued_roots.push(root);
            }
        }
    }
    for root in queued_roots {
        if swept.len() >= SWEEP_MAX_ROOTS {
            break;
        }
        sweep_root(global_dir, &root, &session, &snap, knobs.sweep_max, turn_end, false, &mut swept);
    }
}

/// A Stop's settlement: run every still-pending check for the session now — the turn-end pass the spec asks for.
/// The worker does the running; this only moves the deadlines.
pub fn flush(global_dir: &Path, payload: &Map<String, Value>) {
    let Some(sid) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return };
    // A subagent's Stop settles its own pending checks; the parent's Stop settles the parent's.
    let agent = payload.get("agent_id").and_then(Value::as_str).filter(|a| !a.is_empty()).unwrap_or("");
    let _ = worker().tx.send(Msg::Flush { global_dir: global_dir.to_path_buf(), session: owner_key(sid, agent) });
}

