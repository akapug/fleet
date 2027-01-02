//! Owns: the layout of a seat's config home as data (one place that answers "what is in a seat
//! home"), the bounded, link-refusing creation of that home, a four-way readability/trust query,
//! and folder trust for every family's new seat worktree.
//!
//! THE ONE RULE THIS MODULE EXISTS TO HOLD. `home` is a trust boundary, so "the directory does not
//! exist" and "I could not examine the directory" must never share a value. If they did, a
//! permissions error, a full disk, or a downloaded-but-untrusted folder would all read as "no home,
//! fine, create one" — the exact failure class the coordinator named six times tonight. [`HomeState`]
//! therefore keeps four answers apart (`Trusted`, `Untrusted`, `Absent`, `Unreadable`), [`create_private_dir`]
//! refuses rather than repairs an unexpected shape, [`check_links`] refuses a start whose home leads out of
//! fleet's folders, and every read is bounded.
//!
//! Red-first: `tests/home_teeth.rs` proves each of the four failure answers above was wrong on the
//! naive cut before the cure (`an_unreadable_home_is_not_an_absent_home`,
//! `a_symlink_resolving_outside_the_home_is_refused`,
//! `creation_refuses_an_unexpected_shape_rather_than_repairing_it`, and the parity case for a
//! symlinked admin dir); each then passes once the cure lands. The verbatim pre-cure panic lines are
//! recorded in the lane report.

use crate::pytext::one_line;
use crate::Error;
use fleetd_infra::fs::configwrite::Unsaved;
use fleetd_infra::fs::LockGuard;
use serde_json::Value;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const CLAUDE_STATE: &str = ".claude.json";

pub const CLAUDE_LOCK_WAIT: Duration = Duration::from_secs(5);

/// One entry a seat home comprises: its path relative to the home, whether it is a directory or a
/// file, and one line saying why it exists. Collected in [`LAYOUT`] so a later module cannot invent
/// a fourteenth path — "what is in a seat home" is answered in one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HomeEntry {
    /// The path, relative to the home root (`.claude.json` is Claude Code's own).
    pub path: &'static str,
    /// A directory or a file.
    pub kind: EntryKind,
    pub why: &'static str,
}

/// Whether a [`HomeEntry`] is a directory or a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// A directory the seat's config writers create and fill.
    Dir,
    /// A regular file a config writer renders.
    File,
}

pub const LAYOUT: &[HomeEntry] = &[
    HomeEntry {
        path: "agents",
        kind: EntryKind::Dir,
        why: "one rendered `<role>.md` recipe per role the seat composes",
    },
    HomeEntry {
        path: "skills",
        kind: EntryKind::Dir,
        why: "the seat's skill shelf, linked into the shared hub so a skill exists once (seatconfig.py plan_skills, line 564)",
    },
    HomeEntry {
        path: "settings.json",
        kind: EntryKind::File,
        why: "the hooks and settings render that runs this release's hook client (seathooks.py, lines 1-30)",
    },
    HomeEntry {
        path: "CLAUDE.md",
        kind: EntryKind::File,
        why: "the seat guide's managed block, replaced whole at each launch (seatconfig.py plan_guide, line 369)",
    },
    HomeEntry {
        path: CLAUDE_STATE,
        kind: EntryKind::File,
        why: "Claude Code's own per-project state, including the folder-trust map this module writes (seathooks.py CLAUDE_STATE, line 353)",
    },
];

/// A home's readability and trust, as FOUR answers that are never merged.
///
/// A `bool` was wrong because it would collapse three different facts into `false`: a home that does
/// not exist (safe to create), a home that exists but cannot be examined (a permissions error, a full
/// disk — NOT safe to create over), and a home that exists but must not be trusted (a symlink out, a
/// file where a directory belongs, group/other access). [`HomeState`] keeps them apart so a caller
/// can create only on [`HomeState::Absent`], and refuses on everything else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HomeState {
    /// Present, a real directory owned by this user, and safely readable.
    Trusted,
    /// Present but not a home to trust, with the reason (a link, a non-directory, another user's).
    Untrusted(String),
    /// Absent: the path does not exist, so a home may be created there.
    Absent,
    /// Present or unreachable, but the read failed for a reason that is not "not there": the answer
    /// is UNKNOWN, never `Absent`, and no home may be created over it.
    Unreadable(String),
}

impl HomeState {
    /// Is the home present and trusted?
    pub fn is_trusted(&self) -> bool {
        matches!(self, HomeState::Trusted)
    }
}

/// This user's effective uid. Used only to say whether a home is *ours*; `None` never downgrades
/// a trust answer on its own (the mode and readability checks still fail closed).
pub fn effective_uid() -> Option<u32> {
    Some(fleetd_infra::peer::effective_uid())
}

/// Examine `root` and answer with a [`HomeState`]. Never follows a symlink at the home root; opens the
/// directory only to prove it can be read. The four answers are kept apart:
pub fn probe_home(root: &Path) -> HomeState {
    probe_home_with_uid(root, effective_uid())
}

/// [`probe_home`] with the process uid supplied by the caller. The public probe reads it from
/// [`effective_uid`]; the unit tooth below hands `None` to exercise the fail-closed branch that a
/// `None` uid cannot otherwise reach on a host whose `/proc/self` always reads.
fn probe_home_with_uid(root: &Path, uid: Option<u32>) -> HomeState {
    let md = match fs::symlink_metadata(root) {
        Ok(md) => md,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return HomeState::Absent,
        Err(err) => {
            return HomeState::Unreadable(format!("cannot examine {}: {err}", root.display()))
        }
    };
    if md.file_type().is_symlink() {
        return HomeState::Untrusted(format!(
            "{} is a symlink; a home is the directory the owner trusts, not a redirect",
            root.display()
        ));
    }
    if !md.is_dir() {
        return HomeState::Untrusted(format!("{} is not a directory", root.display()));
    }
    match uid {
        Some(uid) if md.uid() == uid => {}
        Some(_) => {
            return HomeState::Untrusted(format!(
                "{} is owned by uid {}, not this user",
                root.display(),
                md.uid()
            ))
        }
        None => {
            return HomeState::Unreadable(format!(
                "cannot read this process's uid to prove {} is ours",
                root.display()
            ))
        }
    }
    // A real, owned directory: prove it can actually be read (chmod 0o000 passes the owner check but
    // fails open). This is the chmod-0o000 half of the headline tooth.
    match fs::read_dir(root) {
        Ok(_) => HomeState::Trusted,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => HomeState::Unreadable(
            format!("{} exists but cannot be read: {err}", root.display()),
        ),
        Err(err) => HomeState::Unreadable(format!("cannot read {}: {err}", root.display())),
    }
}

/// The user's own `~/.claude` is allowed on purpose, where a home shares it: a directory link into it (on the hub,
/// `~/.fleet/fleet-claude-home`'s `agents` is `~/.claude/agents`, which [`crate::roles::recipe_dir`] writes through too), or to
/// what its own entry of that name links to; and a `CLAUDE.md` that is the user's own rules file, which the guide leaves alone
/// (crate::guide). No other file is: a `settings.json` or `.claude.json` there is another session's.
///
/// A directory link that does not resolve to a directory refuses wherever it points.
pub fn check_links(root: &Path, user_home: &Path, fleet: &[&Path]) -> Result<(), Error> {
    let real = |p: &Path| fs::canonicalize(p).ok();
    let ours: Vec<PathBuf> = std::iter::once(root).chain(fleet.iter().copied()).filter_map(real).collect();
    let claude = user_home.join(".claude");
    for entry in LAYOUT {
        let path = root.join(entry.path);
        match fs::symlink_metadata(&path) {
            Ok(md) if md.file_type().is_symlink() => {}
            Ok(_) => continue,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(Error::unreadable(format!("cannot examine {}: {err}", path.display()))),
        }
        let to = link_end(&path);
        let dir = entry.kind == EntryKind::Dir;
        let users = |to: &Path| {
            (dir && real(&claude).is_some_and(|c| to.starts_with(c)))
                || ((dir || entry.path == "CLAUDE.md") && real(&claude.join(entry.path)).as_deref() == Some(to))
        };
        let held = to.as_deref().is_some_and(|to| (!dir || to.is_dir()) && (ours.iter().any(|o| to.starts_with(o)) || users(to)));
        if held {
            continue;
        }
        let at = to.map_or_else(|| "nowhere that can be read".to_owned(), |to| to.display().to_string());
        let (what, way) = if dir {
            ("a directory of the seat's home, of fleet's folders or of your own ~/.claude", "point the link at one of those, or remove it: the start makes its own")
        } else {
            ("a file of the seat's home or of fleet's folders", "put a copy of the file in the link's place, or remove the link: the start makes its own")
        };
        return Err(Error::refused(format!("{} is a link that leads to {at}, not to {what}; {way}", path.display())));
    }
    Ok(())
}

/// Where the link `path` leads: its real path, or, when it dangles, the path its last link names (a write through it would
/// make a file there). `None`: no answer (a loop, or a folder on the way that is not there or cannot be read).
fn link_end(path: &Path) -> Option<PathBuf> {
    let mut at = path.to_path_buf();
    // The kernel's own limit of links in one path.
    for _ in 0..40 {
        let real = realpath(&at)?;
        match fs::read_link(&real) {
            Ok(to) => at = real.parent()?.join(to),
            Err(_) => return Some(real),
        }
    }
    None
}

/// Create `path` and any missing ancestors as private (0700) directories, refusing any existing component that is a symlink or a non-directory, and any component owned by another user.
pub fn create_private_dir(path: &Path) -> Result<(), Error> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(Error::refused(format!(
            "{} is not an absolute path without `..`",
            path.display()
        )));
    }
    let me = effective_uid();
    let total = path.components().count();
    let mut here = PathBuf::new();
    for (idx, comp) in path.components().enumerate() {
        let is_final = idx + 1 == total;
        let was_root = here.as_os_str().is_empty() && comp == std::path::Component::RootDir;
        here.push(comp);
        if was_root {
            continue;
        }
        let mut there = fs::symlink_metadata(&here);
        if matches!(&there, Err(err) if err.kind() == io::ErrorKind::NotFound) {
            // Another start on this home may make the folder first; whoever made it, it is checked below.
            match fs::DirBuilder::new().mode(0o700).create(&here) {
                Err(err) if err.kind() != io::ErrorKind::AlreadyExists => {
                    return Err(Error::unreadable(format!("cannot create {}: {err}", here.display())));
                }
                _ => there = fs::symlink_metadata(&here),
            }
        }
        match there {
            Ok(md) => {
                if md.file_type().is_symlink() {
                    return Err(Error::refused(format!(
                        "{} is a link; a home is never created through one",
                        here.display()
                    )));
                }
                if !md.is_dir() {
                    return Err(Error::refused(format!(
                        "{} exists and is not a directory",
                        here.display()
                    )));
                }
                if is_final {
                    if let Some(uid) = me {
                        if md.uid() != uid {
                            return Err(Error::refused(format!(
                                "{} is owned by uid {}, not this user",
                                here.display(),
                                md.uid()
                            )));
                        }
                    }
                }
            }
            Err(err) => {
                return Err(Error::unreadable(format!(
                    "cannot examine {}: {err}",
                    here.display()
                )));
            }
        }
    }
    Ok(())
}

/// A plain folder (or an absent one) is itself. A link is accepted only when it is one of the homes the estate
/// names (`estate`, the caller's expansion of `door.hook_homes`), its parents below `user_home` carry no link, and
/// it names, absolutely, a real directory that is another of those homes. The live hub needs this:
/// `~/.fleet/fleet-claude-home`, the shared home of the native seats, links to an Orca profile home. Every other
/// link refuses; below the answer the no-link rule stands.
pub fn config_dir(cdir: &Path, estate: &[PathBuf], user_home: &Path) -> Result<PathBuf, Error> {
    let path = normalize(cdir);
    match fs::symlink_metadata(&path) {
        Ok(md) if md.file_type().is_symlink() => {}
        Ok(_) => return Ok(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(path),
        Err(err) => {
            return Err(Error::unreadable(format!(
                "cannot examine {}: {err}",
                path.display()
            )))
        }
    }
    let named: Vec<PathBuf> = estate
        .iter()
        .filter(|p| p.is_absolute())
        .map(|p| normalize(p))
        .collect();
    if !named.contains(&path) {
        return Err(Error::refused(format!(
            "config home {} is a link and not one of the homes fleet manages; nothing past it is fleet's",
            path.display()
        )));
    }
    if let Some(bad) = path.parent().and_then(|up| planted(up, user_home)) {
        return Err(Error::refused(format!(
            "config home {} sits under a link ({}); nothing past it is fleet's",
            path.display(),
            bad.display()
        )));
    }
    let real: Vec<&PathBuf> = named
        .iter()
        .filter(|p| fs::canonicalize(p).ok().as_ref() == Some(*p))
        .collect();
    let target = fs::read_link(&path).map_err(|err| {
        Error::unreadable(format!("cannot read the link {}: {err}", path.display()))
    })?;
    let target = normalize(&target);
    if !target.is_absolute() || !real.contains(&&target) {
        return Err(Error::refused(format!(
            "config home {} links to {}, not a real config home fleet manages; nothing past it is fleet's",
            path.display(),
            target.display()
        )));
    }
    match fs::symlink_metadata(&target) {
        Ok(md) if md.is_dir() => Ok(target),
        _ => Err(Error::refused(format!(
            "the config home target {} is not a directory",
            target.display()
        ))),
    }
}

fn planted(path: &Path, root: &Path) -> Option<PathBuf> {
    let root = if path.starts_with(root) {
        root
    } else {
        Path::new("/")
    };
    let mut head = root.to_path_buf();
    for comp in path.strip_prefix(root).ok()?.components() {
        head.push(comp);
        if fs::symlink_metadata(&head).is_ok_and(|md| md.file_type().is_symlink()) {
            return Some(head);
        }
    }
    None
}

// A seat's checkout must be trusted in its OWN config home before Claude Code launches, or the
// harness parks on the folder-trust dialog and the seat is dead until a hand answers. Trust is
// WRITTEN only for a worktree the repository itself ATTESTs, and only where the same home already
// trusts the repo the worktree belongs to: trust the owner never accepted is never widened.
// ---------------------------------------------------------------------------------------------

/// The top of the git checkout holding `path` (the folder whose `.git` is a dir or a `gitdir:` file), or `None`.
pub fn checkout_top(path: &Path) -> Option<PathBuf> {
    let mut here = realpath(path)?;
    loop {
        if fs::symlink_metadata(here.join(".git")).is_ok() {
            return Some(here);
        }
        here = here.parent()?.to_path_buf();
    }
}

/// `path` resolved to an absolute real path, tolerating a missing final component (its existing parent is resolved and the name re-joined).
fn realpath(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = fs::canonicalize(path) {
        return Some(real);
    }
    let parent = path.parent()?;
    let name = path.file_name()?;
    fs::canonicalize(parent).ok().map(|p| p.join(name))
}

fn own_regular(path: &Path) -> Option<String> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    let file = match fleetd_infra::fs::open_no_follow(path, &mut opts, true) {
        Ok(f) => f,
        Err(_) => return None,
    };
    let md = file.metadata().ok()?;
    if !md.file_type().is_file() {
        return None;
    }
    if Some(md.uid()) != effective_uid() {
        return None;
    }
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut io::Read::take(file, 4096), &mut bytes).ok()?;
    String::from_utf8(bytes).ok().map(|s| s.trim().to_owned())
}

pub fn claimed_admin(top: &Path) -> Option<(PathBuf, PathBuf)> {
    let line = own_regular(&top.join(".git"))?;
    let rest = line.strip_prefix("gitdir:")?;
    let admin = normalize(&top.join(rest.trim()));
    let worktrees = admin.parent()?;
    let common = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees" || common.file_name()? != ".git" {
        return None;
    }
    Some((admin.clone(), common.parent()?.to_path_buf()))
}

pub fn attested_member(top: &Path, admin: &Path, repo: &Path) -> Option<String> {
    let common = repo.join(".git");
    let me = effective_uid();
    if realpath(top).as_deref() != Some(top) {
        return Some(format!(
            "the worktree {} is reached through a link",
            top.display()
        ));
    }
    let mut dirs: Vec<&Path> = Vec::new();
    dirs.push(repo);
    dirs.push(&common);
    if let Some(parent) = admin.parent() {
        dirs.push(parent);
    }
    dirs.push(admin);
    for path in dirs {
        // `symlink_metadata` never follows: a link here is NOT a directory this user owns.
        let md = match fs::symlink_metadata(path) {
            Ok(md) => md,
            Err(_) => return Some(format!("{} does not exist", path.display())),
        };
        if md.file_type().is_symlink() || !md.is_dir() {
            return Some(format!(
                "{} is not a directory this user owns (a link or another owner's)",
                path.display()
            ));
        }
        if Some(md.uid()) != me {
            return Some(format!(
                "{} is another owner's (or this user's uid did not read)",
                path.display()
            ));
        }
    }
    // The repository's own `.git` and the worktree's admin dir must not be reached through a link.
    if realpath(admin).as_deref() != Some(admin) || realpath(&common).as_deref() != Some(&common) {
        return Some(format!(
            "the repository's admin dir {} is reached through a link",
            admin.display()
        ));
    }
    let back = match own_regular(&admin.join("gitdir")) {
        Some(back) => back,
        None => {
            return Some(format!(
                "{}/gitdir is not a regular file this user owns",
                admin.display()
            ))
        }
    };
    if normalize(&admin.join(&back)) != top.join(".git") {
        return Some(format!(
            "the repository's {}/gitdir names {}, not this worktree's .git",
            admin.display(),
            back
        ));
    }
    let named = match own_regular(&admin.join("commondir")) {
        Some(named) => named,
        None => {
            return Some(format!(
                "{}/commondir is not a regular file this user owns",
                admin.display()
            ))
        }
    };
    if normalize(&admin.join(named)) != common {
        return Some(format!(
            "{}/commondir does not name {}",
            admin.display(),
            common.display()
        ));
    }
    None
}

/// The theme a fresh home's first-run page is answered with when `seats.claude_first_run_theme` is unread (the setting's shipped default).
pub const FIRST_RUN_THEME_DEFAULT: &str = "dark";

/// Claude Code's global-config key (`.claude.json`, never settings.json) for the prompt footer's PR status badge and the
/// `gh pr view` poll behind it, run again and again for every worktree branch a seat or its helpers sit on.
pub const PR_STATUS_FOOTER: &str = "prStatusFooterEnabled";

/// Shipped PR status footer preference (off).
pub const PR_STATUS_FOOTER_DEFAULT: bool = false;

/// The preferences a start seeds into a Claude home's `.claude.json`: they grant nothing. The theme is written only where
/// absent (the home's own answer is kept); the PR status footer is written only where the home holds no answer of its own,
/// so a home that sets the key itself keeps its value, and a home that never set it is held at fleet's value
/// ([`PR_STATUS_FOOTER_DEFAULT`], off), keeping the vendor's pull-request poll out of the seat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudePrefs {
    /// `seats.claude_first_run_theme`.
    pub theme: String,
    /// `prStatusFooterEnabled` seed value (off).
    pub pr_status_footer: bool,
}

/// Is `path` trusted in `doc`?
pub fn trusted(doc: &Value, path: &Path) -> bool {
    let key = match path.to_str() {
        Some(key) => key,
        None => return false,
    };
    doc.get("projects")
        .and_then(Value::as_object)
        .and_then(|projects| projects.get(key))
        .and_then(|row| row.get("hasTrustDialogAccepted"))
        .and_then(Value::as_bool)
        == Some(true)
}

fn trust_answered(doc: &Value, path: &Path) -> bool {
    path.to_str().is_some_and(|key| {
        doc.get("projects").and_then(Value::as_object).and_then(|p| p.get(key))
            .and_then(Value::as_object).is_some_and(|r| r.contains_key("hasTrustDialogAccepted"))
    })
}

/// Whether `doc` has a project row for `path` that recorded `hasTrustDialogAccepted` as anything other than `true`.
pub(crate) fn trust_declined(doc: &Value, path: &Path) -> bool {
    trust_answered(doc, path) && !trusted(doc, path)
}

/// Read the trust document at `path`.
pub fn read_trust_doc(path: &Path) -> Result<Value, Error> {
    match fleetd_infra::fs::read_regular(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Value::Object(Default::default())),
        Err(err) => Err(Error::unreadable(format!(
            "{} will not read: {err}",
            path.display()
        ))),
        Ok(bytes) => {
            let value: Value = serde_json::from_slice(&bytes).map_err(|err| {
                Error::unreadable(format!("{} is not JSON: {err}", path.display()))
            })?;
            if value.is_object() {
                Ok(value)
            } else {
                Err(Error::unreadable(format!(
                    "{} is not a JSON object",
                    path.display()
                )))
            }
        }
    }
}

/// Set `projects[<top>].hasTrustDialogAccepted = true` in `doc`, leaving every other key untouched.
/// Refuses a `doc` whose `projects` is present but not an object (a corrupt map is not repaired).
pub fn accept_trust(doc: &mut Value, top: &Path) -> Result<(), Error> {
    let key = top
        .to_str()
        .ok_or_else(|| Error::refused(format!("{} is not valid UTF-8", top.display())))?
        .to_owned();
    let obj = doc
        .as_object_mut()
        .ok_or_else(|| Error::unreadable("the trust document is not a JSON object"))?;
    let projects = obj
        .entry("projects")
        .or_insert_with(|| Value::Object(Default::default()));
    let map = projects
        .as_object_mut()
        .ok_or_else(|| Error::unreadable("the trust document's `projects` is not an object"))?;
    let row = map
        .entry(key)
        .or_insert_with(|| Value::Object(Default::default()));
    let row = row
        .as_object_mut()
        .ok_or_else(|| Error::unreadable("a trust project row is not an object"))?;
    row.entry("hasTrustDialogAccepted".to_owned())
        .or_insert(Value::Bool(true));
    Ok(())
}

#[derive(Debug)]
#[must_use = "dropping the guard releases the config lock"]
pub struct ConfigLock {
    path: PathBuf,
    /// The device and inode of the folder this guard created, so drop releases
    /// only THAT folder: a lock broken as stale and retaken by another resume
    /// is theirs, and an unconditional `remove_dir` by path would delete their
    /// live lock and let a third resume in beside them.
    dev: u64,
    ino: u64,
}

/// How long a lock folder's mtime must be stale before a dead holder's leftover is broken.
pub const STALE_LOCK_AFTER: Duration = Duration::from_secs(60);

impl ConfigLock {
    /// Take `<path>.lock`, retrying every 50 ms until `wait` elapses. A non-`AlreadyExists` create
    /// error is [`Error::Unreadable`]. When the wait runs out the lock is stale only if it is an
    /// EMPTY folder nobody alive can hold ([`lock_is_dead`]): then it is removed by `remove_dir`
    /// and taken once more by `create`. Younger, unreadable or non-empty: the wait refusal stands,
    /// naming the age and the exact `rmdir` line.
    pub fn acquire(path: &Path, wait: Duration) -> Result<Self, Error> {
        let lock = lock_path(path);
        let deadline = Instant::now().checked_add(wait);
        loop {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&lock) {
                Ok(()) => return ConfigLock::held(lock),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        // One stale break per acquire, fenced: the judge (`metadata`), the
                        // `remove_dir` and the retake `create` must be one step, or two resumes
                        // that judged the same dead folder interleave so the loser's `remove_dir`
                        // lands on the winner's fresh lock — both then hold it and write
                        // `.claude.json` at once. The sibling flock file serializes every fleet
                        // breaker of this lock, in this process and in any other (`fleet seat
                        // rehome` runs the same seed); Claude Code itself never breaks, it only
                        // waits on the folder. A breaker killed mid-fence leaves nothing: flock
                        // dies with its holder.
                        let fence = break_fence(&lock);
                        let fence_deadline = Instant::now().checked_add(wait).unwrap_or_else(Instant::now);
                        let _fence = LockGuard::exclusive_until(
                            &fence,
                            fence_deadline,
                            Duration::from_millis(50),
                        )
                        .map_err(|err| match err.kind() {
                            io::ErrorKind::TimedOut => Error::refused(format!(
                                "{} is being freed by another resume; no trust was written",
                                lock.display()
                            )),
                            _ => Error::unreadable(format!(
                                "cannot take the lock fence {}: {err}",
                                fence.display()
                            )),
                        })?;
                        // When the wait runs out, break a stale empty lock once, then take it
                        // once more by `create`. A fresh `create` by another resume wins the
                        // race: the loser sees `AlreadyExists` and refuses (a deliberate no),
                        // never breaking a lock that just became live.
                        if let Err(refusal) = stale_lock_break(&lock, wait) {
                            return Err(refusal);
                        }
                        let mut builder = fs::DirBuilder::new();
                        builder.mode(0o700);
                        match builder.create(&lock) {
                            Ok(()) => return ConfigLock::held(lock),
                            // The lock was taken between the break and this create: a deliberate
                            // no, never UNKNOWN — the loser refuses, one holder stands.
                            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                                return Err(Error::refused(format!(
                                    "{} is held by another resume that took it just now; no trust was written",
                                    lock.display()
                                )))
                            }
                            Err(err) => return Err(Error::unreadable(format!("cannot take {}: {err}", lock.display()))),
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(err) => {
                    return Err(Error::unreadable(format!(
                        "cannot take {}: {err}",
                        lock.display()
                    )))
                }
            }
        }
    }
}

impl ConfigLock {
    /// The guard for a folder `create` just made at `lock`: records the folder's
    /// device and inode so [`Drop`] releases only that folder.
    fn held(lock: PathBuf) -> Result<Self, Error> {
        let meta = fs::symlink_metadata(&lock).map_err(|err| {
            Error::unreadable(format!("cannot examine {}: {err}", lock.display()))
        })?;
        Ok(ConfigLock { path: lock, dev: meta.dev(), ino: meta.ino() })
    }
}

/// The fence that makes a stale-lock break and its retake one step: a sibling
/// flock file only this module takes (`<lock>.break`), so two resumes — threads
/// of one fleetd or the `fleet seat rehome` process beside it — cannot interleave
/// `remove_dir` and `create` on the same judged folder.
fn break_fence(lock: &Path) -> PathBuf {
    let mut name = lock.as_os_str().to_owned();
    name.push(".break");
    PathBuf::from(name)
}

/// When the wait has run out, break a lock folder left by a dead process and hand back nothing; else
/// hand back the wait refusal. Breaks only an EMPTY folder that is dead by its age or by this start of the computer
/// ([`lock_is_dead`]): `remove_dir` refuses a folder with content, so a lock that is not this lock
/// is never touched. Younger, unreadable or non-empty: the refusal names the age and the exact
/// `rmdir` line, so the person can decide with the fact in hand.
fn stale_lock_break(lock: &Path, wait: Duration) -> Result<(), Error> {
    let held = format!(
        "{} is held by a Claude Code save past {:.0}s; no trust was written",
        lock.display(),
        wait.as_secs_f64()
    );
    let meta = match fs::metadata(lock) {
        Ok(meta) => meta,
        Err(_) => return Err(Error::refused(held)),
    };
    if !meta.is_dir() {
        return Err(Error::refused(held));
    }
    let age = match meta.modified() {
        Ok(mtime) => std::time::SystemTime::now().duration_since(mtime).unwrap_or_default(),
        Err(_) => return Err(Error::refused(held)),
    };
    if !lock_is_dead(age, uptime()) {
        return Err(Error::refused(format!(
            "{held} (its mtime is {} old, within the {}s stale window; a live save keeps it fresh: `rmdir {}` breaks it only when its holder died)",
            humantime(age),
            STALE_LOCK_AFTER.as_secs(),
            lock.display()
        )));
    }
    match fs::remove_dir(lock) {
        Ok(()) => Ok(()),
        Err(_) => Err(Error::refused(format!(
            "{held} (its mtime is {} old, but `rmdir {}` was refused: the folder is not empty)",
            humantime(age),
            lock.display()
        ))),
    }
}

/// Whether nobody alive can hold a lock of this age: older than [`STALE_LOCK_AFTER`], or than this start of the computer.
pub fn lock_is_dead(age: Duration, up: Option<Duration>) -> bool {
    age >= STALE_LOCK_AFTER || up.is_some_and(|up| age > up)
}

/// How long the computer has been up; None where that does not read, and then the age alone decides.
fn uptime() -> Option<Duration> {
    // fail-open-allow: no uptime never makes a lock dead, the minute decides as before
    let secs: f64 = fs::read_to_string("/proc/uptime").ok()?.split_whitespace().next()?.parse().ok()?;
    Duration::try_from_secs_f64(secs).ok()
}

/// An age as `Ns`/`Nm`/`Nh`, for the refusal text.
fn humantime(age: Duration) -> String {
    let secs = age.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        // Release only the folder this guard created: when the path now names a
        // different folder — this lock was broken as stale and retaken by
        // another resume — that folder is theirs and stays.
        let ours = fs::symlink_metadata(&self.path)
            .is_ok_and(|md| md.dev() == self.dev && md.ino() == self.ino);
        if ours {
            let _ = fs::remove_dir(&self.path);
        }
    }
}

fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

pub fn minted_cwd(record: &serde_json::Map<String, Value>) -> Option<PathBuf> {
    let cdir = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let stamp = record.get("minted_home")?.as_object()?;
    if stamp.get("config_home").and_then(Value::as_str) != Some(cdir) {
        return None;
    }
    let cwd = Path::new(stamp.get("cwd").and_then(Value::as_str)?);
    cwd.is_absolute().then(|| realpath(cwd).unwrap_or_else(|| normalize(cwd)))
}

/// Whether `config_home` holds a person's yes to Claude Code's bypass-permissions page: `skipDangerousModePermissionPrompt` in
/// its settings.json (2.1.358: "Whether the user has accepted the bypass permissions mode dialog"), or the key .claude.json
/// kept before, which a newer Claude Code moves there as it starts. Read, never written; a file that is not there holds no yes.
pub fn bypass_page_accepted(config_home: &Path) -> Result<bool, Error> {
    let yes = |file: &str, key: &str| -> Result<bool, Error> { Ok(read_trust_doc(&config_home.join(file))?.get(key) == Some(&Value::Bool(true))) };
    Ok(yes("settings.json", "skipDangerousModePermissionPrompt")? || yes(CLAUDE_STATE, "bypassPermissionsModeAccepted")?)
}

/// The `minted_home` stamp a record gets when the operator approves its start (`--approve-start` on `fleet seat add` or
/// `fleet seat rehome`): the home and the one folder it is approved for, the shape `minted_cwd` reads back.
pub fn approval_stamp(config_home: &str, worktree: &str) -> Value {
    serde_json::json!({ "config_home": config_home, "cwd": worktree })
}

/// PREFERENCES grant nothing and are seeded into any Claude home (`prefs`, [`ClaudePrefs`]);
/// PERMISSIONS (the folder trust rows) only under `minted`, the approval bound to this home and this folder, and only for a
/// start in that folder. The yes to the bypass-permissions page is a person's: [`bypass_page_accepted`] reads it, nothing here writes it.
fn owed_seed(doc: &Value, cwd: &Path, top: Option<&Path>, minted: Option<&Path>, prefs: Option<&ClaudePrefs>) -> Result<Option<Value>, Error> {
    let mut new = doc.clone();
    let obj = new.as_object_mut().ok_or_else(|| Error::unreadable("the trust document is not a JSON object"))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(prefs) = prefs {
        obj.entry("hasCompletedOnboarding".to_owned()).or_insert(Value::Bool(true));
        obj.entry("theme".to_owned()).or_insert_with(|| Value::String(prefs.theme.clone()));
        obj.entry(PR_STATUS_FOOTER.to_owned()).or_insert(Value::Bool(prefs.pr_status_footer));
    }
    if let Some(approved) = minted {
        if realpath(cwd).as_deref() == Some(approved) {
            paths.push(approved.to_path_buf());
            if let Some(t) = top.filter(|t| *t != approved) {
                paths.push(t.to_path_buf());
            }
            // The repository the approved worktree belongs to, when that repository itself attests the worktree.
            let attested = top.and_then(|t| claimed_admin(t).filter(|(admin, repo)| attested_member(t, admin, repo).is_none()));
            if let Some((_, repo)) = attested.filter(|(_, repo)| !paths.contains(repo)) {
                paths.push(repo);
            }
        }
    }
    if let Some((t, (admin, repo))) = top.and_then(|t| claimed_admin(t).map(|c| (t, c))) {
        if doc.get("projects").is_some_and(|p| !p.is_object()) {
            return Err(Error::refused("projects in .claude.json is not an object"));
        }
        if !trust_answered(doc, t) && trusted(doc, &repo) {
            if let Some(why) = attested_member(t, &admin, &repo) {
                return Err(Error::refused(format!(
                    "{} claims to be a worktree of trusted {}, and the repository does not confirm it ({why}); no trust was written",
                    t.display(), repo.display()
                )));
            }
            if !paths.iter().any(|p| p == t) {
                paths.push(t.to_path_buf());
            }
        }
    }
    if !paths.is_empty() {
        if new.get("projects").is_some_and(|p| !p.is_object()) {
            return Err(Error::refused("projects in .claude.json is not an object"));
        }
        for path in &paths {
            accept_trust(&mut new, path)?;
        }
    }
    Ok((&new != doc).then_some(new))
}

pub fn seed_claude_state(
    config_home: &Path, cwd: &Path, minted: Option<&Path>, prefs: Option<&ClaudePrefs>, lock_wait: Duration, attempts: u32,
) -> Result<Option<PathBuf>, Error> {
    let path = config_home.join(CLAUDE_STATE);
    let top = checkout_top(cwd);
    if owed_seed(&read_trust_doc(&path)?, cwd, top.as_deref(), minted, prefs)?.is_none() {
        return Ok(None);
    }
    let _lock = ConfigLock::acquire(&path, lock_wait)?;
    for _ in 0..attempts.max(1) {
        let Some(want) = owed_seed(&read_trust_doc(&path)?, cwd, top.as_deref(), minted, prefs)? else {
            return Ok(Some(path));
        };
        publish_doc(&path, &want)?;
    }
    if owed_seed(&read_trust_doc(&path)?, cwd, top.as_deref(), minted, prefs)?.is_none() {
        Ok(Some(path))
    } else {
        Err(Error::refused(format!("{}: the seed of {} did not hold through {attempts} writes", path.display(), cwd.display())))
    }
}

/// Write folder trust for a seat's start cwd into its own config home (unminted home).
pub fn ensure_claude_trust(config_home: &Path, cwd: &Path, lock_wait: Duration, attempts: u32) -> Result<Option<PathBuf>, Error> {
    seed_claude_state(config_home, cwd, None, None, lock_wait, attempts)
}

/// Where `config_home`'s folder trust leaves a start in a cwd ([`start_trust`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartTrust {
    /// The home trusts the cwd or the checkout holding it, or a folder above a cwd that is in no checkout.
    Held,
    /// Not yet, and a seed is owed: the repository is trusted there, or fleet approved the folder at mint.
    Owed,
    /// The home does not trust this repository, so nothing may be seeded.
    Untrusted(PathBuf),
    /// The home's own row `row` for the folder, its checkout or the repository does not accept trust: an answer is never
    /// overwritten. `untrusted`: the repository, when the home does not trust that either.
    Declined { row: PathBuf, untrusted: Option<PathBuf> },
    /// The cwd is in no main checkout or linked worktree of one, so no repository can vouch for it.
    Unplaced,
}

/// The checkout that holds `cwd`, when git's own files on disk prove it: a main checkout, or a linked worktree its repository
/// attests ([`attested_member`]). -> the repository, and whether `cwd` stands in a linked worktree of it.
pub fn proven_checkout(cwd: &Path) -> Option<(PathBuf, bool)> {
    let top = checkout_top(cwd)?;
    match claimed_admin(&top) {
        Some((admin, repo)) => attested_member(&top, &admin, &repo).is_none().then_some((repo, true)),
        None => fs::symlink_metadata(top.join(".git")).is_ok_and(|m| m.is_dir()).then_some((top, false)),
    }
}

/// The page a start stops at when its home does not trust its folder.
const TRUST_PAGE: &str = "stop at Claude Code's folder-trust page until someone answers it";

/// What an operator runs to let a start seed the seat's own folder (the stamp [`approval_stamp`] writes).
const APPROVE_HINT: &str = "`--approve-start` on `fleet seat add` or `fleet seat rehome` approves this seat's own worktree, which the start then trusts";

impl StartTrust {
    /// The warning a verb prints when the seat's next start in `cwd` will or may stop at the folder-trust page, the one
    /// wording of every verb that says it; None when the home holds the trust or a start seeds it.
    pub fn warning(&self, cwd: &Path) -> Option<String> {
        Some(match self {
            StartTrust::Held | StartTrust::Owed => return None,
            StartTrust::Untrusted(repo) => format!(
                "WARNING the target home does not trust the repository {}, so no trust is seeded: the seat's next start will {TRUST_PAGE}; {APPROVE_HINT}", repo.display()),
            StartTrust::Declined { row, untrusted: Some(repo) } => format!(
                "WARNING the target home does not trust the repository {}, and its own row for {} says no, so no trust is seeded: the seat's next start will {TRUST_PAGE}", repo.display(), row.display()),
            StartTrust::Declined { row, untrusted: None } => format!(
                "WARNING the target home trusts the repository, but its row for {} does not accept trust, so no trust is seeded: the seat's next start may {TRUST_PAGE}", row.display()),
            StartTrust::Unplaced => format!(
                "WARNING the target home holds no trust for {}, which is in no main checkout or linked worktree of one, so no trust is seeded: the seat's next start may {TRUST_PAGE}; {APPROVE_HINT}", cwd.display()),
        })
    }
}

/// The warning when the home's trust did not read or seed.
pub fn trust_unread(err: &Error) -> String {
    format!("WARNING the target home's trust was not seeded ({err}), so a start there may stop at Claude Code's trust dialog")
}

/// Read, never write, what a start in `cwd` meets on `config_home`. [`seed_claude_state`]'s `None` is one value for every
/// reason to write nothing; this tells the reasons apart, by [`owed_seed`]'s own rule.
pub fn start_trust(config_home: &Path, cwd: &Path, minted: Option<&Path>) -> Result<StartTrust, Error> {
    let doc = read_trust_doc(&config_home.join(CLAUDE_STATE))?;
    let (real, top) = (realpath(cwd), checkout_top(cwd));
    let holds = |doc: &Value| [&real, &top].into_iter().flatten().any(|p| trusted(doc, p));
    // The user's home folder vouches for nothing: its trust is kept for a session only.
    let user = std::env::var_os("HOME").map(PathBuf::from);
    let above = |p: &Path| Some(p) != user.as_deref() && trusted(&doc, p);
    if holds(&doc) || (top.is_none() && real.iter().flat_map(|p| p.ancestors().skip(1)).any(above)) {
        return Ok(StartTrust::Held);
    }
    if owed_seed(&doc, cwd, top.as_deref(), minted, None)?.is_some_and(|seeded| holds(&seeded)) {
        return Ok(StartTrust::Owed);
    }
    let Some(top) = top else { return Ok(StartTrust::Unplaced) };
    let repo = match claimed_admin(&top) {
        Some((_, repo)) => repo,
        None if top.join(".git").is_dir() => top.clone(),
        None => return Ok(StartTrust::Unplaced),
    };
    // A row that says false is read as a no, though it is not always one: folders a session did run in hold the same
    // false. No key of a row says "asked, and refused", so every one of them is kept as a no.
    let said_no = |p: &Path| trust_answered(&doc, p) && !trusted(&doc, p);
    let no = [real.as_deref(), Some(top.as_path()), Some(repo.as_path())].into_iter().flatten().find(|p| said_no(p)).map(Path::to_path_buf);
    Ok(match (trusted(&doc, &repo), no) {
        (true, no) => StartTrust::Declined { row: no.unwrap_or(top), untrusted: None },
        (false, Some(row)) => StartTrust::Declined { row, untrusted: Some(repo) },
        (false, None) => StartTrust::Untrusted(repo),
    })
}

/// A folder `doc` already trusts (non-`$HOME` ancestor of `cwd` first, else an existing trusted directory in `projects`
/// sharing the longest path prefix with `cwd`), so a refused start can name a folder that asks nothing.
fn trusted_folder_in(doc: &Value, cwd: &Path) -> Option<PathBuf> {
    let user = std::env::var_os("HOME").map(PathBuf::from);
    let usable = |p: &Path| Some(p) != user.as_deref() && p.is_dir() && trusted(doc, p);
    let real = realpath(cwd).unwrap_or_else(|| normalize(cwd));
    if let Some(anc) = real.ancestors().skip(1).find(|p| usable(p)) {
        return Some(anc.to_path_buf());
    }
    let cwd_comps: Vec<_> = real.components().collect();
    let mut best: Option<(usize, PathBuf)> = None;
    for key in doc.get("projects").and_then(Value::as_object).into_iter().flat_map(|m| m.keys()) {
        let cand = Path::new(key);
        if !usable(cand) {
            continue;
        }
        let shared = cand.components().zip(cwd_comps.iter()).take_while(|(a, b)| a == *b).count();
        let better = match &best {
            None => true,
            Some((best_shared, best_path)) => shared > *best_shared || (shared == *best_shared && cand < best_path.as_path()),
        };
        if better {
            best = Some((shared, cand.to_path_buf()));
        }
    }
    best.map(|(_, p)| p)
}

/// A folder `config_home` already trusts near `cwd`, or `None` when the home trusts none.
fn trusted_folder(config_home: &Path, cwd: &Path) -> Result<Option<PathBuf>, Error> {
    let doc = read_trust_doc(&config_home.join(CLAUDE_STATE))?;
    Ok(trusted_folder_in(&doc, cwd))
}

/// What a pane start in `cwd` refuses when `config_home` does not trust it and no seed will grant it, naming a folder
/// the home does trust when one exists. `seat` is the start's own seat — its name and the worktree `--approve-start`
/// binds (`None` inside when the record names none), `None` outside when no seat's verbs apply (an expert wake's own
/// check): a start asked for another folder is told `fleet seat set --cwd`, the one verb that makes it the seat's own,
/// since approving the worktree never covers this `--cwd`. `Ok(None)` when trust is already held or seeded by the start.
pub fn start_trust_refusal(config_home: &Path, cwd: &Path, minted: Option<&Path>, seat: Option<(&str, Option<&Path>)>) -> Result<Option<String>, Error> {
    let trust = start_trust(config_home, cwd, minted)?;
    let reason = match trust {
        StartTrust::Held | StartTrust::Owed => return Ok(None),
        StartTrust::Untrusted(repo) => format!(
            "{} does not trust the repository {}, so no trust is seeded: the next page would {TRUST_PAGE}",
            config_home.display(), repo.display()
        ),
        StartTrust::Declined { row, untrusted: Some(repo) } => format!(
            "{} does not trust the repository {}, and its own row for {} says no: the next page would {TRUST_PAGE}",
            config_home.display(), repo.display(), row.display()
        ),
        StartTrust::Declined { row, untrusted: None } => format!(
            "{} trusts the repository, but its row for {} does not accept trust: the next page would {TRUST_PAGE}",
            config_home.display(), row.display()
        ),
        StartTrust::Unplaced => format!(
            "{} holds no trust for {}, which is in no main checkout or linked worktree of one: the next page would {TRUST_PAGE}",
            config_home.display(), cwd.display()
        ),
    };
    let at = |p: &Path| realpath(p).unwrap_or_else(|| normalize(p));
    let cwd_at = at(cwd);
    let way = match trusted_folder(config_home, cwd)? {
        Some(p) => format!("; that home trusts {0}, so `--cwd {0}` starts it there", p.display()),
        None if seat.is_some_and(|(_, wt)| wt.is_none_or(|wt| at(wt) != cwd_at)) => {
            let (seat, _) = seat.unwrap();
            let approve = match minted {
                Some(approved) => format!(", and the approval it holds for {} follows it", approved.display()),
                None => format!("; {APPROVE_HINT}"),
            };
            format!("; `--approve-start` binds {seat}'s own worktree, not this start's `--cwd`: `fleet seat set {seat} --cwd {}` makes it so{approve}", cwd.display())
        }
        // An approval never writes over a no in the seat's own folder, so it is named only where it would help.
        None if matches!(start_trust(config_home, cwd, realpath(cwd).as_deref())?, StartTrust::Owed) => format!("; {APPROVE_HINT}"),
        None => "; `fleet seat launch SEAT` in a terminal shows that page to the person who may answer it".to_owned(),
    };
    Ok(Some(format!("{reason}{way}")))
}

/// What a start in `approved` says when `doc` holds no trust for it, with the way on: the folder above it that the home
/// does trust, when there is one.
fn mint_refused_path(config_home: &Path, doc: &Value, approved: &Path) -> Option<String> {
    if trusted(doc, approved) {
        return None;
    }
    let way = trusted_folder_in(doc, approved)
        .map(|p| format!("; that home trusts {0}, so `--cwd {0}` on the same verb starts it there", p.display())).unwrap_or_default();
    Some(format!(
        "{} does not hold the trust fleet approved for {} at mint: a writer replaced the file or the row says no{way}",
        config_home.display(), approved.display()
    ))
}

/// What a start in `cwd` says when fleet approved that folder at mint and `doc` holds no trust for it.
fn mint_refused(config_home: &Path, doc: &Value, cwd: &Path, minted: Option<&Path>) -> Option<String> {
    let approved = minted.filter(|a| realpath(cwd).as_deref() == Some(*a))?;
    mint_refused_path(config_home, doc, approved)
}

/// Canonicalize `path`, or its deepest existing ancestor plus remaining components for a pending move target not yet on disk.
pub(crate) fn future_realpath(path: &Path) -> PathBuf {
    if let Some(real) = realpath(path) {
        return real;
    }
    let norm = normalize(path);
    let mut tail = Vec::new();
    let mut cur = norm.as_path();
    while let Some(name) = cur.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else { break };
        if let Some(mut base) = realpath(parent) {
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return base;
        }
        cur = parent;
    }
    norm
}

/// What [`seed_claude_state`] and then [`claude_trust_held`] would refuse for a start in `cwd`, asked with nothing written.
pub fn claude_trust_would_refuse(config_home: &Path, cwd: &Path, minted: Option<&Path>) -> Result<Option<String>, Error> {
    let doc = read_trust_doc(&config_home.join(CLAUDE_STATE))?;
    let seeded = owed_seed(&doc, cwd, checkout_top(cwd).as_deref(), minted, None)?.unwrap_or(doc);
    Ok(mint_refused(config_home, &seeded, cwd, minted))
}

/// What a pending room move's start in `to` (which may not exist on disk yet) would refuse once `apply_pending_move` moves
/// `worktree` and `minted_home.cwd` to `to`: still refuses an unreadable `.claude.json`, a non-object `projects`, or an
/// explicit `hasTrustDialogAccepted: false` on `to`, without locking a live seat in an untrusted OLD folder it is leaving.
pub fn claude_trust_would_refuse_pending(config_home: &Path, to: &Path, minted: bool) -> Result<Option<String>, Error> {
    let doc = read_trust_doc(&config_home.join(CLAUDE_STATE))?;
    if doc.get("projects").is_some_and(|p| !p.is_object()) {
        return Err(Error::refused("projects in .claude.json is not an object"));
    }
    if !minted {
        return Ok(None);
    }
    let dest = future_realpath(to);
    if trust_answered(&doc, &dest) {
        return Ok(mint_refused_path(config_home, &doc, &dest));
    }
    Ok(None)
}

pub fn claude_trust_held(config_home: &Path, cwd: &Path, minted: Option<&Path>) -> Result<Option<String>, Error> {
    let doc = read_trust_doc(&config_home.join(CLAUDE_STATE))?;
    if let Some(why) = mint_refused(config_home, &doc, cwd, minted) {
        return Ok(Some(why));
    }
    if owed_seed(&doc, cwd, checkout_top(cwd).as_deref(), minted, None)?.is_none() {
        Ok(None)
    } else {
        Ok(Some(format!(
            "{} still owes a seed or the trust of {} at launch: a writer replaced the file after it was written",
            config_home.display(), cwd.display()
        )))
    }
}

/// Publish the trust document atomically (temp + fsync + rename, mode 0600), leaving every other key
/// intact. Uses the base crate's durable replacement; an unpublished write is [`Error::Unreadable`].
// writes: <the agent's claude home>/settings.json and .claude.json; asked fleet seat start
fn publish_doc(path: &Path, doc: &Value) -> Result<(), Error> {
    let mut bytes = serde_json::to_vec_pretty(doc)
        .map_err(|err| Error::unreadable(format!("the trust document will not encode: {err}")))?;
    bytes.push(b'\n');
    fleetd_infra::fs::replace_atomic(
        path,
        &bytes,
        fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
    )
    .map_err(|err| Error::unreadable(format!("{} could not be written: {err}", path.display())))
}

/// Lexical path normalization (`os.path.normpath`): collapse `.`, resolve `..` against the previous
/// component, and drop repeated separators, without touching the filesystem.
fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn config_homes(patterns: &[String], fleet_home: &Path) -> Vec<PathBuf> {
    let home = fleet_home.display().to_string();
    let user = fleet_home.parent().map(|p| p.display().to_string()).unwrap_or_default();
    let mut out: Vec<PathBuf> = Vec::new();
    for pattern in patterns {
        let mut pattern = pattern.replace("{fleet_home}", &home);
        if pattern == "~" || pattern.starts_with("~/") {
            pattern = format!("{user}{}", &pattern[1..]);
        }
        for path in glob(&pattern) {
            if let Ok(real) = std::fs::canonicalize(&path) {
                if real.is_dir() && !out.contains(&real) {
                    out.push(real);
                }
            }
        }
    }
    out
}

pub fn estate_homes(patterns: &[String], fleet_home: &Path) -> Vec<PathBuf> {
    let home = fleet_home.display().to_string();
    let user = fleet_home.parent().map(|p| p.display().to_string()).unwrap_or_default();
    let mut out: Vec<PathBuf> = Vec::new();
    for pattern in patterns {
        let mut pattern = pattern.replace("{fleet_home}", &home);
        if pattern == "~" || pattern.starts_with("~/") {
            pattern = format!("{user}{}", &pattern[1..]);
        }
        for path in glob(&pattern) {
            let norm = normalize(&path);
            let named = (norm.starts_with(fleet_home) && !pattern.contains(['*', '?', '['])).then(|| fs::read_link(&norm).ok()).flatten();
            for home in std::iter::once(norm).chain(named.filter(|t| t.is_absolute()).map(|t| normalize(&t))) {
                if !out.contains(&home) {
                    out.push(home);
                }
            }
        }
    }
    out
}

/// Python's glob.glob over `*`, `?` and `[...]` per component, sorted: a wildcard never matches a name that starts with a
/// dot unless its pattern does.
pub fn glob(pattern: &str) -> Vec<PathBuf> {
    let wild = |c: &str| c.contains(['*', '?', '[']);
    let (root, rest) = match pattern.strip_prefix('/') {
        Some(rest) => (PathBuf::from("/"), rest),
        None => (PathBuf::from("."), pattern),
    };
    let mut found = vec![root];
    for part in rest.split('/').filter(|p| !p.is_empty()) {
        let mut next = Vec::new();
        for dir in &found {
            if !wild(part) {
                let path = dir.join(part);
                if std::fs::symlink_metadata(&path).is_ok() {
                    next.push(path);
                }
                continue;
            }
            let Ok(entries) = std::fs::read_dir(dir) else { continue };
            let mut names: Vec<String> = entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| !n.starts_with('.') || part.starts_with('.'))
                .filter(|n| crate::recipe::fnmatch_case(n, part))
                .collect();
            names.sort();
            next.extend(names.into_iter().map(|n| dir.join(n)));
        }
        found = next;
    }
    found.sort();
    if pattern.starts_with('/') {
        found
    } else {
        found.into_iter().map(|p| p.strip_prefix(".").map(Path::to_path_buf).unwrap_or(p)).collect()
    }
}

pub const VENDOR_SKILLS_KEY: &str = "seats.vendor_cli_skills_home";
pub const CLAUDE_HOMES_KEY: &str = "seatconfig.claude_homes";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillsLinkStatus { Ok, Missing, Noncanonical, Unknown }

/// `[(label, real_path)]` for each catalog vendor CLI skills folder that exists here, one row per
/// real folder naming every CLI that reads it, in setting order (`seatconfig.py` `vendor_homes`).
pub fn vendor_homes(words: &[String], user_home: &Path) -> Vec<(String, PathBuf)> {
    let mut rows: Vec<(PathBuf, String, Vec<String>)> = Vec::new();
    for word in words {
        let Some((cli, folder)) = word.split_once('=') else { continue };
        let (cli, folder) = (cli.trim(), folder.trim());
        if cli.is_empty() || folder.is_empty() { continue; }
        let Ok(real) = fs::canonicalize(fleetd_infra::fs::configwrite::expand_path(folder, Some(user_home))) else { continue };
        if !real.is_dir() { continue; }
        if let Some(entry) = rows.iter_mut().find(|(r, _, _)| *r == real) { entry.2.push(cli.to_owned()); }
        else { rows.push((real, folder.to_owned(), vec![cli.to_owned()])); }
    }
    rows.into_iter().map(|(real, folder, clis)| (format!("{folder} ({})", clis.join(", ")), real)).collect()
}

/// The custom `HOME=` an `agy` vendor-cli seat launches under (`env HOME=... agy ...`), expanded against `user_home`.
pub fn agy_launch_home(record: &serde_json::Map<String, Value>, user_home: &Path) -> Option<PathBuf> {
    if vendor_cli_of(record) != Some("agy") {
        return None;
    }
    record
        .get("agent_cmd")
        .and_then(Value::as_str)
        .and_then(|cmd| crate::foldcarry::launch_home_for(cmd, user_home))
}

/// The host's shared `agy` config directory (`seats.vendor_cli_skills_home` `agy=` word expanded against `user_home`,
/// defaulting to `<user_home>/.gemini/config`).
pub fn agy_shared_config_dir(vendor_words: &[String], user_home: &Path) -> PathBuf {
    vendor_words
        .iter()
        .rev()
        .find_map(|w| {
            let (k, v) = w.split_once('=')?;
            (k.trim() == "agy" && !v.trim().is_empty()).then(|| fleetd_infra::fs::configwrite::expand_path(v.trim(), Some(user_home)))
        })
        .unwrap_or_else(|| user_home.join(".gemini/config"))
}

/// Every account home under `<fleet_home>/agy-homes/` (sorted by entry name).
pub fn agy_account_homes(fleet_home: &Path) -> Vec<(String, PathBuf)> {
    let dir = fleet_home.join("agy-homes");
    let Ok(entries) = fs::read_dir(&dir) else { return Vec::new() };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            out.push((name, path));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Result of inspecting or syncing one isolated `agy` account home (`~/.fleet/agy-homes/<acct>/.gemini/config`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgyAccountConfigReport {
    /// True when `<acct>/.gemini/config` already canonicalizes to the shared `~/.gemini/config` (e.g. whole-dir symlink).
    pub shared_whole_dir: bool,
    /// Fleet entries absent or stale (only populated when not cured, e.g. dry run or real `rules/` missing guide).
    pub missing: Vec<String>,
    /// Existing non-symlink or user-owned symlink entries left untouched.
    pub conflicts: Vec<String>,
    /// Human-readable plan/apply lines.
    pub lines: Vec<String>,
}

impl AgyAccountConfigReport {
    pub fn is_ok(&self) -> bool {
        self.missing.is_empty() && self.conflicts.is_empty()
    }
}

pub(crate) fn agy_link_is_ours(real_cfg: &Path, to: &Path, fleet_home: &Path, shared_cfg: &Path) -> bool {
    if skills_link_is_ours(real_cfg, to, fleet_home) {
        return true;
    }
    let at = real_cfg.join(to);
    let plain = !at.components().any(|part| part == std::path::Component::ParentDir);
    let shared = [Some(shared_cfg.to_path_buf()), fs::canonicalize(shared_cfg).ok()];
    plain && shared.iter().flatten().any(|dir| at.starts_with(dir))
}

struct AgySyncCtx<'a> {
    label: &'a str,
    acct_cfg: &'a Path,
    fleet_home: &'a Path,
    shared_cfg: &'a Path,
    apply: bool,
}

// writes: <agy account home>/.gemini/config/{skills,skills.json,hooks.json,rules}: linked when missing, never over the user's; shipped seats.vendor_cli_skills_home
fn sync_agy_subentry_link(
    ctx: &AgySyncCtx<'_>,
    leaf_name: &str,
    target: &Path,
    expect_dir: bool,
    report: &mut AgyAccountConfigReport,
) -> Result<(), Error> {
    let Ok(target_real) = fs::canonicalize(target) else {
        return Ok(());
    };
    if expect_dir && !target_real.is_dir() {
        return Ok(());
    }
    if !expect_dir && !target_real.is_file() {
        return Ok(());
    }
    let leaf = ctx.acct_cfg.join(leaf_name);
    match fs::symlink_metadata(&leaf) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            report.lines.push(format!("  {}: {leaf_name} link (absent)", ctx.label));
            if ctx.apply {
                std::os::unix::fs::symlink(target, &leaf)
                    .map_err(|e| Error::unreadable(format!("cannot link {}: {e}", leaf.display())))?;
            } else {
                report.missing.push(leaf_name.to_owned());
            }
        }
        Ok(md) if md.file_type().is_symlink() => {
            let to = fs::read_link(&leaf)
                .map_err(|e| Error::unreadable(format!("cannot read {}: {e}", leaf.display())))?;
            let resolved = fs::canonicalize(ctx.acct_cfg.join(&to)).ok();
            let valid_kind = if expect_dir {
                resolved.as_deref().is_some_and(Path::is_dir)
            } else {
                resolved.as_deref().is_some_and(Path::is_file)
            };
            if resolved.as_deref() == Some(target_real.as_path()) && valid_kind {
                return Ok(());
            }
            if !agy_link_is_ours(ctx.acct_cfg, &to, ctx.fleet_home, ctx.shared_cfg) {
                report.conflicts.push(leaf_name.to_owned());
                report.lines.push(format!(
                    "  {}: {leaf_name} link is yours, left as it is ({})",
                    ctx.label,
                    to.display()
                ));
            } else {
                report
                    .lines
                    .push(format!("  {}: {leaf_name} relink (was {})", ctx.label, to.display()));
                if ctx.apply {
                    fs::remove_file(&leaf)
                        .map_err(|e| Error::unreadable(format!("cannot unlink {}: {e}", leaf.display())))?;
                    std::os::unix::fs::symlink(target, &leaf)
                        .map_err(|e| Error::unreadable(format!("cannot relink {}: {e}", leaf.display())))?;
                } else {
                    report.missing.push(leaf_name.to_owned());
                }
            }
        }
        Ok(_) => {
            report.conflicts.push(leaf_name.to_owned());
            report
                .lines
                .push(format!("  {}: {leaf_name} conflict (left untouched)", ctx.label));
        }
        Err(err) => {
            return Err(Error::unreadable(format!("cannot examine {}: {err}", leaf.display())));
        }
    }
    Ok(())
}

/// Inspect (when `!apply`) or wire (when `apply`) Fleet's sub-entries (`skills`, `skills.json`, `hooks.json`, `rules`)
/// into an isolated `agy` account home (`<acct_home>/.gemini/config`), preserving account-local files (`config.json`,
/// `projects/`, `.migrated`, `mcp_config.json`) and leaving an existing whole-dir symlink to `shared_cfg` intact.
pub fn sync_agy_account_config(
    label: &str,
    acct_home: &Path,
    shared_cfg: &Path,
    shared_hooks: Option<&Path>,
    hub: Option<&Path>,
    fleet_home: &Path,
    apply: bool,
) -> Result<AgyAccountConfigReport, Error> {
    let mut report = AgyAccountConfigReport::default();
    let acct_cfg = acct_home.join(".gemini/config");
    if let (Ok(acct_real), Ok(shared_real)) = (fs::canonicalize(&acct_cfg), fs::canonicalize(shared_cfg)) {
        if acct_real == shared_real {
            report.shared_whole_dir = true;
            report.lines.push(format!("  {label}: agy config ok (shared dir)"));
            return Ok(report);
        }
    }
    match fs::symlink_metadata(&acct_cfg) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if apply {
                fs::create_dir_all(&acct_cfg)
                    .map_err(|e| Error::unreadable(format!("cannot create {}: {e}", acct_cfg.display())))?;
            }
        }
        Ok(md) if md.is_dir() => {}
        Ok(md) if md.file_type().is_symlink() && fs::metadata(&acct_cfg).is_ok_and(|t| t.is_dir()) => {}
        Ok(_) => {
            report.conflicts.push(".gemini/config".to_owned());
            report
                .lines
                .push(format!("  {label}: .gemini/config conflict (left untouched)"));
            return Ok(report);
        }
        Err(err) => {
            return Err(Error::unreadable(format!(
                "cannot examine {}: {err}",
                acct_cfg.display()
            )));
        }
    }
    let real_cfg = fs::canonicalize(&acct_cfg).unwrap_or(acct_cfg);
    let ctx = AgySyncCtx { label, acct_cfg: &real_cfg, fleet_home, shared_cfg, apply };
    if let Some(hub) = hub.filter(|h| h.is_dir()) {
        sync_agy_subentry_link(&ctx, "skills", hub, true, &mut report)?;
    }
    let shared_skills_json = shared_cfg.join("skills.json");
    if shared_skills_json.is_file() {
        sync_agy_subentry_link(&ctx, "skills.json", &shared_skills_json, false, &mut report)?;
    }
    let default_hooks = shared_cfg.join("hooks.json");
    let hooks_src = shared_hooks.unwrap_or(&default_hooks);
    if hooks_src.is_file() {
        sync_agy_subentry_link(&ctx, "hooks.json", hooks_src, false, &mut report)?;
    }
    let rules_leaf = real_cfg.join("rules");
    let shared_rules = shared_cfg.join("rules");
    match fs::symlink_metadata(&rules_leaf) {
        Ok(md) if md.is_dir() && !md.file_type().is_symlink() => {
            if !rules_leaf.join("fleet-seat-guide.md").is_file() {
                report.missing.push("rules/fleet-seat-guide.md".to_owned());
                report
                    .lines
                    .push(format!("  {label}: rules dir missing fleet-seat-guide.md (left untouched)"));
            }
        }
        _ if shared_rules.is_dir() => {
            sync_agy_subentry_link(&ctx, "rules", &shared_rules, true, &mut report)?;
        }
        _ => {}
    }
    if report.lines.is_empty() {
        report.lines.push(format!("  {label}: agy config ok"));
    }
    Ok(report)
}

/// The vendor CLI name a `vendor-cli` seat record resolves to (`cli`, catalog row, or `family`), `None` for non-vendor seats.
pub(crate) fn vendor_cli_of(record: &serde_json::Map<String, Value>) -> Option<&str> {
    if record.get("harness").and_then(Value::as_str) != Some(crate::recipe::VENDOR_CLI) {
        return None;
    }
    record.get("cli").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        .or_else(|| crate::recipe::program_row(record).and_then(|f| f.cli))
        .or_else(|| record.get("family").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
}

pub(crate) fn vendor_skills_dir(record: &serde_json::Map<String, Value>, vendor_words: &[String], user_home: &Path) -> Option<PathBuf> {
    let cli = vendor_cli_of(record)?;
    let base_home = if cli == "agy" {
        agy_launch_home(record, user_home).unwrap_or_else(|| user_home.to_path_buf())
    } else {
        user_home.to_path_buf()
    };
    vendor_words.iter().rev().find_map(|w| {
        let (k, v) = w.split_once('=')?;
        (k.trim() == cli && !v.trim().is_empty()).then(|| fleetd_infra::fs::configwrite::expand_path(v.trim(), Some(&base_home)))
    })
}

/// Codex makes `skills` a folder of its own at its first run (its own skills lie in `skills/.system`), so no link
/// can stand there and every new Codex agent had none of the hub's skills. There each hub skill is linked by its
/// own name; a name that is there already stays, whoever made it. -> the hub skills the folder lacks; None: no such
/// folder.
// writes: ~/.codex/skills/<skill>: made when missing, never over the user's; shipped seats.vendor_cli_skills_home
pub fn program_skills_lack(leaf: &Path, hub: &Path, write: bool) -> Option<usize> {
    if is_link(leaf) || !leaf.join(".system/.codex-system-skills.marker").is_file() { return None; }
    let skills = fs::read_dir(hub).ok()?.flatten().filter(|e| e.path().join("SKILL.md").is_file());
    Some(skills.filter(|e| {
        let at = leaf.join(e.file_name());
        fs::symlink_metadata(&at).is_err() && !(write && std::os::unix::fs::symlink(hub.join(e.file_name()), &at).is_ok())
    }).count())
}

/// Check (and optionally create if absent) a seat home's `skills` symlink (`seatconfig.py` `seat_skills_link`).
// writes: <claude home>/skills, ~/.gemini/config/skills: made when missing, never over the user's; shipped seats.vendor_cli_skills_home
pub fn seat_skills_link(
    record: &serde_json::Map<String, Value>, vendor_words: &[String], user_home: &Path, hub: Option<&Path>, write: bool,
) -> (SkillsLinkStatus, String) {
    let Some(hub) = hub.filter(|h| h.is_dir()) else {
        return (SkillsLinkStatus::Unknown, "canonical skills hub is absent or unconfigured; needs user".into());
    };
    let Ok(hub_real) = fs::canonicalize(hub) else {
        return (SkillsLinkStatus::Unknown, "skills home or canonical hub unreadable; needs user".into());
    };
    let cdir = if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) {
        vendor_skills_dir(record, vendor_words, user_home)
    } else {
        record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from)
    };
    let Some(cdir) = cdir.filter(|p| probe_home(p).is_trusted()) else {
        return (SkillsLinkStatus::Unknown, "skills home or canonical hub unreadable; needs user".into());
    };
    let leaf = cdir.join("skills");
    let md = match fs::symlink_metadata(&leaf) {
        Ok(md) => md,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if !write { return (SkillsLinkStatus::Missing, "seat home missing skills link".into()); }
            let _ = std::os::unix::fs::symlink(hub, &leaf);
            match fs::symlink_metadata(&leaf) {
                Ok(md) => md,
                Err(_) => return (SkillsLinkStatus::Unknown, "skills home or canonical hub unreadable; needs user".into()),
            }
        }
        Err(_) => return (SkillsLinkStatus::Unknown, "skills home or canonical hub unreadable; needs user".into()),
    };
    if md.file_type().is_symlink() {
        if let Ok(raw) = fs::read_link(&leaf) {
            let target = if raw.is_absolute() { raw } else { cdir.join(raw) };
            if fs::canonicalize(&target).ok().as_deref() == Some(hub_real.as_path()) && target.is_dir() {
                return (SkillsLinkStatus::Ok, "skills resolves to canonical hub".into());
            }
        }
    }
    match program_skills_lack(&leaf, hub, write) {
        Some(0) => return (SkillsLinkStatus::Ok, "each hub skill is linked in the program's own skills folder".into()),
        Some(n) => return (SkillsLinkStatus::Missing, format!("{n} hub skill(s) not linked in the program's own skills folder")),
        None => {}
    }
    (SkillsLinkStatus::Noncanonical, "skills is an existing directory, file or noncanonical link; needs user; left untouched".into())
}

/// Whether the pass may point `skills` at the hub where it links `to` now: fleet's own link, its text a path inside the
/// fleet home (an older hub), or a broken one. Any other link is one the user made (0.1.2 replaced it).
fn skills_link_is_ours(real: &Path, to: &Path, fleet_home: &Path) -> bool {
    let at = real.join(to);
    let plain = !at.components().any(|part| part == std::path::Component::ParentDir);
    let homes = [Some(fleet_home.to_path_buf()), fs::canonicalize(fleet_home).ok()];
    plain && homes.iter().flatten().any(|home| at.starts_with(home))
        || fs::metadata(&at).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

#[allow(clippy::too_many_arguments)]
// writes: <claude home>/skills, ~/.gemini/config/skills: made when missing, never over the user's; shipped seats.vendor_cli_skills_home
pub fn sync_skills_homes(
    claude_homes: &[(String, PathBuf)], aside: &std::collections::BTreeMap<PathBuf, (String, String, Vec<String>)>,
    vendor_words: &[String], user_home: &Path, hub: &Path, fleet_home: &Path, apply: bool,
) -> Result<Vec<String>, Error> {
    let hub_real = fs::canonicalize(hub).map_err(|e| Error::unreadable(format!("skills hub unreadable: {e}")))?;
    let (mut rendered, mut lines) = (std::collections::BTreeSet::<PathBuf>::new(), Vec::new());
    let vendor = vendor_homes(vendor_words, user_home);
    for (label, cdir, claude_home) in claude_homes.iter().map(|(l, p)| (l.as_str(), p.as_path(), true))
        .chain(vendor.iter().map(|(l, p)| (l.as_str(), p.as_path(), false)))
    {
        let real = fs::canonicalize(cdir).unwrap_or_else(|_| cdir.to_path_buf());
        if claude_home {
            if let Some((state, why, seats)) = aside.get(&real) {
                lines.push(format!("  SKIP     {label}: set aside ({state}), not rendered: {why}; seat(s) {}", seats.join(", ")));
                continue;
            }
            rendered.insert(real.clone());
        } else if rendered.contains(&real) { continue; }
        let leaf = real.join("skills");
        match fs::symlink_metadata(&leaf) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                lines.push(format!("  {label}: skills link (absent)"));
                if apply { std::os::unix::fs::symlink(hub, &leaf).map_err(|e| Error::unreadable(format!("cannot link {}: {e}", leaf.display())))?; }
            }
            Ok(md) if md.file_type().is_symlink() => {
                let to = fs::read_link(&leaf).map_err(|e| Error::unreadable(format!("cannot read {}: {e}", leaf.display())))?;
                if fs::canonicalize(real.join(&to)).ok().as_deref() == Some(hub_real.as_path()) {
                    lines.push(format!("  {label}: skills ok"));
                } else if !skills_link_is_ours(&real, &to, fleet_home) {
                    lines.push(format!("  {label}: skills link is yours, left as it is ({})", to.display()));
                } else {
                    lines.push(format!("  {label}: skills relink (was {})", to.display()));
                    if apply {
                        fs::remove_file(&leaf).map_err(|e| Error::unreadable(format!("cannot unlink {}: {e}", leaf.display())))?;
                        std::os::unix::fs::symlink(hub, &leaf).map_err(|e| Error::unreadable(format!("cannot relink {}: {e}", leaf.display())))?;
                    }
                }
            }
            Ok(_) => lines.push(match program_skills_lack(&leaf, hub, apply) {
                Some(0) => format!("  {label}: skills ok, each linked in the program's own folder"),
                Some(n) => format!("  {label}: {n} skill link(s) (absent) in the program's own folder"),
                None => format!("  {label}: skills conflict (left untouched)"),
            }),
            Err(err) => return Err(Error::unreadable(format!("cannot examine {}: {err}", leaf.display()))),
        }
    }
    let shared_cfg = agy_shared_config_dir(vendor_words, user_home);
    for (acct_name, acct_home) in agy_account_homes(fleet_home) {
        let report = sync_agy_account_config(
            &format!("agy-homes/{acct_name}"),
            &acct_home,
            &shared_cfg,
            None,
            Some(hub),
            fleet_home,
            apply,
        )?;
        lines.extend(report.lines);
    }
    Ok(lines)
}


pub const RULES_HOMES_KEY: &str = "door.hook_homes";
const RULES_COPY: &str = "byte copy of {src}: the operator's rules load twice every session (fleet/684); move it to ~/.trash and symlink it to {src}, as the other seat homes do";

pub type Flags = Vec<(String, String)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub name: String,
    pub home: PathBuf,
    pub real: String,
    pub hash: Option<String>,
    pub has_manifest: bool,
}

fn sha12(path: &Path) -> Option<String> {
    fs::read(path).ok().map(|b| fleetd_infra::crypto::sha256_hex(&b)[..12].to_owned())
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn link_text(path: &Path) -> String {
    fs::read_link(path).map(|t| t.display().to_string()).unwrap_or_default()
}

fn glob_sorted(pattern: &str) -> Vec<PathBuf> {
    let mut out = glob(pattern);
    out.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    out
}

pub fn census_homes(user_home: &Path) -> (Vec<PathBuf>, Flags) {
    let mut candidates = vec![user_home.join(".claude").join("skills")];
    candidates.extend(glob_sorted(&format!("{}/.claude-homes/*/skills", user_home.display())));
    let (mut seen, mut homes, mut bad) = (std::collections::BTreeSet::new(), Vec::new(), Vec::new());
    for c in candidates {
        if !c.exists() {
            if is_link(&c) {
                bad.push((c.display().to_string(), format!("broken symlink -> {}", link_text(&c))));
            }
            continue;
        }
        if is_link(&c) && link_text(&c).trim_end_matches('/') == c.display().to_string().trim_end_matches('/') {
            bad.push((c.display().to_string(), "self-referential symlink".to_owned()));
            continue;
        }
        if seen.insert(fs::canonicalize(&c).unwrap_or_else(|_| c.clone())) {
            homes.push(c);
        }
    }
    (homes, bad)
}

pub fn rules_copies(patterns: &[String], fleet_home: &Path, user_home: &Path) -> Flags {
    let source = user_home.join(".claude").join("CLAUDE.md");
    let Some(want) = sha12(&source) else { return Vec::new() };
    let (mut out, mut seen) = (Vec::new(), std::collections::BTreeSet::new());
    for pattern in patterns {
        let mut spelled = pattern.replace("{fleet_home}", &fleet_home.display().to_string());
        if let Some(rest) = spelled.strip_prefix('~') {
            spelled = format!("{}{rest}", user_home.display());
        }
        for path in glob_sorted(&Path::new(&spelled).join("rules").join("*.md").display().to_string()) {
            let real = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if seen.contains(&real) || is_link(&path) || !path.is_file() {
                continue;
            }
            seen.insert(real);
            if sha12(&path).as_deref() == Some(want.as_str()) {
                let src = source.display().to_string();
                out.push((path.display().to_string(), RULES_COPY.replace("{src}", &src)));
            }
        }
    }
    out
}

pub fn skills_census(user_home: &Path, rules: Option<(&[String], &Path)>) -> Result<(Vec<SkillEntry>, Flags), Error> {
    let (homes, mut bad) = census_homes(user_home);
    if let Some((patterns, fleet_home)) = rules {
        bad.extend(rules_copies(patterns, fleet_home, user_home));
    }
    let mut skills = Vec::new();
    for h in homes {
        let mut names: Vec<String> = match fs::read_dir(&h) {
            Ok(rd) => rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
            Err(err) => return Err(Error::unreadable(format!("cannot list {}: {err}", h.display()))),
        };
        names.sort();
        for name in names {
            let d = h.join(&name);
            if is_link(&d) && !d.exists() {
                bad.push((d.display().to_string(), format!("broken skill symlink -> {}", link_text(&d))));
                continue;
            }
            if !d.is_dir() {
                continue;
            }
            let md = d.join("SKILL.md");
            let real = fs::canonicalize(&d).unwrap_or_else(|_| d.clone()).display().to_string();
            skills.push(SkillEntry { name, home: h.clone(), real, hash: sha12(&md), has_manifest: md.is_file() });
        }
    }
    Ok((skills, bad))
}

type Groups<'a> = std::collections::BTreeMap<String, Vec<&'a SkillEntry>>;

fn skill_dupes(skills: &[SkillEntry]) -> (Groups<'_>, Groups<'_>) {
    let (mut by_name, mut by_hash) = (Groups::new(), Groups::new());
    for s in skills {
        by_name.entry(s.name.clone()).or_default().push(s);
        if let Some(h) = &s.hash {
            by_hash.entry(h.clone()).or_default().push(s);
        }
    }
    let distinct = |v: &Vec<&SkillEntry>, f: &dyn Fn(&SkillEntry) -> &str| v.iter().map(|s| f(s)).collect::<std::collections::BTreeSet<_>>().len();
    by_name.retain(|_, v| distinct(v, &|s| s.real.as_str()) > 1);
    by_hash.retain(|_, v| distinct(v, &|s| s.name.as_str()) > 1);
    (by_name, by_hash)
}

pub fn census_lines(skills: &[SkillEntry], bad: &[(String, String)]) -> Vec<String> {
    let mut uniq: Vec<&SkillEntry> = Vec::new();
    for s in skills {
        if !uniq.iter().any(|u| u.real == s.real) {
            uniq.push(s);
        }
    }
    let mut lines = vec![format!("fleet skills ({} unique across {} entries):", uniq.len(), skills.len())];
    uniq.sort_by(|a, b| a.name.cmp(&b.name));
    for s in uniq {
        lines.push(format!("  {:<28} {}{}", s.name, s.real, if s.has_manifest { "" } else { "  [no SKILL.md]" }));
    }
    if !bad.is_empty() {
        lines.push(format!("hygiene flags ({}) — see `fleet skills dupes`", bad.len()));
    }
    lines
}

pub fn dupes_lines(skills: &[SkillEntry], bad: &[(String, String)]) -> Vec<String> {
    let (name_dupes, content_dupes) = skill_dupes(skills);
    if name_dupes.is_empty() && content_dupes.is_empty() && bad.is_empty() {
        return vec![format!("fleet skills: no duplicates, no hygiene flags ({} skills).", skills.len())];
    }
    let same = |v: &Vec<&SkillEntry>| v.iter().map(|s| &s.hash).collect::<std::collections::BTreeSet<_>>().len() == 1;
    let identical = name_dupes.values().filter(|v| same(v)).count();
    let mut lines = vec![format!(
        "fleet skills dupes: {} names multi-homed ({identical} identical everywhere = safe to consolidate; {} DIVERGED):",
        name_dupes.len(),
        name_dupes.len() - identical
    )];
    for (n, v) in &name_dupes {
        let same = same(v);
        lines.push(format!("  {:<11} '{n}' in {} homes:", if same { "identical" } else { "DIVERGED" }, v.len()));
        for s in v {
            let tag = if same { String::new() } else { format!("  [{}]", s.hash.as_deref().unwrap_or("None")) };
            lines.push(format!("      {}{tag}", s.real));
        }
    }
    for (h, v) in &content_dupes {
        let names: std::collections::BTreeSet<&str> = v.iter().map(|s| s.name.as_str()).collect();
        lines.push(format!("SAME CONTENT {h} under different names: {}", names.into_iter().collect::<Vec<_>>().join(", ")));
    }
    lines.extend(bad.iter().map(|(path, why)| format!("HYGIENE {path}: {why}")));
    lines
}

/// Bulk-render skip states: Archived, Retired, Gone.
pub const SET_ASIDE: [&str; 3] = [crate::state::ARCHIVED, crate::state::RETIRED, crate::state::GONE];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderRow { pub seat: String, pub action: String, pub state: Option<String>, pub why: String }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetAsideHome { pub state: String, pub why: String, pub seats: Vec<String> }

pub type VerdictFn<'a> = &'a dyn Fn(&str) -> Option<(String, String)>;

pub fn named_skip(state: &str, why: Option<&str>) -> String {
    let said = one_line(why.unwrap_or(""));
    if said.is_empty() { return state.to_owned(); }
    if said.len() >= state.len() && said.is_char_boundary(state.len()) && said[..state.len()].eq_ignore_ascii_case(state) {
        return said;
    }
    format!("{state}: {said}")
}

pub fn render_line(row: &RenderRow) -> String {
    let cut = |text: &str| one_line(text).chars().take(160).collect::<String>();
    // A plan's reason is a head and one line per differing key; every other reason is one line.
    let mut why = if row.action == "would-render" { row.why.lines().collect() } else { vec![row.why.as_str()] }.into_iter();
    let mut out = format!("  {:<10} {:<40} {}", row.action, row.seat, cut(why.next().unwrap_or("")));
    for line in why {
        out.push_str(&format!("\n             {}", cut(line)));
    }
    out
}

/// Whether an agent has left the mood list and its totals: archived, retired or gone (the states the Agents page leaves
/// out too), closed by `fleet seat close`, or a TEST seat somebody stopped. A state that did not read keeps it, and so does
/// a close that carries a date, which is a wall's rest.
pub fn left(rest_dir: &Path, seat: &str, record: &serde_json::Map<String, serde_json::Value>, state: &str, now: f64) -> bool {
    if state.eq_ignore_ascii_case(crate::state::UNKNOWN) {
        return false;
    }
    if SET_ASIDE.iter().any(|word| word.eq_ignore_ascii_case(state)) {
        return true;
    }
    let test = crate::record::is_test_seat(record);
    if test && record.get("desired_down").is_some_and(|mark| !mark.is_null()) {
        return true;
    }
    match crate::wake::read::rest_record_in(rest_dir, seat) {
        crate::wake::Reader::Read(rest) => !crate::wake::rest::over(&rest, now) && rest.rest.contains_key(crate::wake::rest::CLOSED) && (test || rest.until.is_none()),
        _ => false,
    }
}

pub fn set_aside_of(global_dir: &Path, seat: &str, verdict: Option<(&str, Option<&str>)>) -> Option<(String, String)> {
    if let Some((state, reason)) = verdict {
        if SET_ASIDE.contains(&state) { return Some((state.to_owned(), reason.unwrap_or("").to_owned())); }
    }
    match crate::record::archive_live(global_dir, seat) {
        Ok((Some(rec), _)) => Some((crate::state::ARCHIVED.to_owned(), crate::record::archive_phrase(&rec))),
        Ok((None, Some(err))) | Err(err) => Some((crate::state::ARCHIVED.to_owned(), format!("archive record will not read ({err})"))),
        Ok((None, None)) => None,
    }
}

/// One seat's hook files through the writer its start runs ([`crate::seathooks::seat_hooks`]), rendered when `apply`, else
/// judged by the same call (`would-render`, `current` or `skip`). A set-aside seat is skipped; a file the writer refuses is
/// the error, and stays as it is.
pub fn render_seat(record: &serde_json::Map<String, Value>, global_dir: &Path, verdict: Option<(&str, Option<&str>)>, apply: bool) -> Result<RenderRow, Error> {
    use crate::seathooks::SeatHooks;
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
    if let Some((state, why)) = set_aside_of(global_dir, &seat, verdict) {
        return Ok(RenderRow { seat, action: "skip".into(), why: named_skip(&state, Some(&why)), state: Some(state) });
    }
    let fleet_home = global_dir.parent().unwrap_or(global_dir);
    let found = crate::seathooks::seat_hooks(&seat, record, &global_dir.join("seats"), fleet_home, &crate::duty::hook_settings(global_dir), apply).map_err(Error::refused)?;
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    let skip = |why: String| ("skip", Some("no hooks file".to_owned()), why);
    let (action, state, why) = match found {
        SeatHooks::Hookless if harness == crate::recipe::VENDOR_CLI => skip("its CLI has no hooks file fleet renders".into()),
        SeatHooks::Hookless => skip(format!("its harness ({}) has no settings file fleet renders hooks into", if harness.is_empty() { "none" } else { harness })),
        SeatHooks::Unnamed if matches!(harness, crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY) => return Err(Error::refused(format!("{seat} names no config_home"))),
        SeatHooks::Unnamed => skip("its record names no config_home, so its hooks file is unknown".into()),
        SeatHooks::Current => ("current", None, "its hooks are as fleet writes them now".into()),
        SeatHooks::Stale if apply => ("rendered", None, format!("its hooks were rendered; {}", crate::seathooks::taken_up(record))),
        SeatHooks::Stale => ("would-render", None, format!("its hooks are not as fleet writes them now; {}", crate::seathooks::taken_up(record))),
    };
    Ok(RenderRow { seat, action: action.into(), state, why })
}

pub type ProxyRenderer<'a> =
    &'a (dyn Fn(&serde_json::Map<String, Value>) -> Result<PathBuf, String> + Send + Sync);

/// The same renderer asked what it would change, writing nothing (`fleetd_store::proxyconfig::plan`, bound as
/// `SeatsDuty::proxy_plan`): the second argument is what this duty does to the rendered text afterwards, and the answer is
/// one line per differing key, none when the file is current.
pub type ProxyPlanner<'a> = &'a (dyn Fn(&serde_json::Map<String, Value>, &dyn Fn(String) -> String) -> Result<Vec<String>, String> + Send + Sync);

fn http1_wanted(seat: &str, record: &serde_json::Map<String, Value>, global_dir: &Path, user_home: Option<&Path>) -> Result<Option<(PathBuf, Option<&'static str>)>, String> {
    let settings = crate::duty::start_settings_map(global_dir)?;
    let names: Vec<String> = settings
        .get("proxy.http1_families")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let family = crate::duty::start_env::families(record);
    if family.is_empty() {
        return Ok(None);
    }
    let wanted = names.iter().any(|name| family.iter().any(|f| f.contains(name.as_str())));
    let home = match user_home {
        Some(h) => h.to_path_buf(),
        None => PathBuf::from(std::env::var("HOME").map_err(|_| "HOME is unset, so the drop-in directory cannot be placed".to_owned())?),
    };
    let path = home.join(".config").join("systemd").join("user").join(format!("morph-proxy@{seat}.service.d")).join("http1.conf");
    let text = "[Service]\n# Rendered from proxy.http1_families by `fleet seat rerender`. Do not hand-edit:\n# a family taken out of that setting has this file removed.\nEnvironment=GODEBUG=http2client=0\n";
    Ok(Some((path, wanted.then_some(text))))
}

// writes: ~/.config/systemd/user/morph-proxy@*; asked fleet seat start
fn http1_dropin(seat: &str, record: &serde_json::Map<String, Value>, global_dir: &Path, user_home: Option<&Path>) -> Result<Option<String>, String> {
    let Some((path, wanted)) = http1_wanted(seat, record, global_dir, user_home)? else { return Ok(None) };
    if let Some(text) = wanted {
        let dir = path.parent().unwrap_or(&path);
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o755);
        builder.create(dir).map_err(|e| format!("the drop-in directory {} would not be made: {e}", dir.display()))?;
        fs::write(&path, text).map_err(|e| format!("the drop-in {} would not be written: {e}", path.display()))?;
        return Ok(Some("http1 drop-in written".to_owned()));
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(Some("http1 drop-in removed".to_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("the drop-in {} would not be removed: {e}", path.display())),
    }
}

/// What [`http1_dropin`] would change, in the plan's own words.
fn http1_owed(seat: &str, record: &serde_json::Map<String, Value>, global_dir: &Path, user_home: Option<&Path>) -> Result<Option<&'static str>, String> {
    let Some((path, wanted)) = http1_wanted(seat, record, global_dir, user_home)? else { return Ok(None) };
    let held = match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("the drop-in {} did not read ({})", path.display(), e.kind())),
    };
    Ok(match (held, wanted) {
        (None, Some(_)) => Some("added http1 drop-in"),
        (Some(_), None) => Some("gone http1 drop-in"),
        (Some(held), Some(text)) if held != text.as_bytes() => Some("changed http1 drop-in"),
        _ => None,
    })
}

/// The seats a re-render is not for, said by name: the same answer to a plan and to an apply.
fn not_rerendered(record: &serde_json::Map<String, Value>, global_dir: &Path, verdict: Option<(&str, Option<&str>)>) -> Option<RenderRow> {
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    if harness != crate::recipe::CLAUDE_PROXY {
        return Some(RenderRow { seat, action: "skip".into(), state: None, why: format!("not a proxy seat ({})", if harness.is_empty() { "no harness" } else { harness }) });
    }
    if crate::proxy::external(record) {
        return Some(RenderRow { seat, action: "skip".into(), state: None, why: "its proxy is run outside fleet: fleet renders none of its config".into() });
    }
    let (state, why) = set_aside_of(global_dir, &seat, verdict)?;
    let said = one_line(&why);
    Some(RenderRow { seat, action: "skip".into(), why: format!("set aside ({state}): {}", if said.is_empty() { &state } else { &said }), state: Some(state) })
}

/// The seat's proxy folder: the record's own, else the register's.
fn proxy_seat_dir(record: &serde_json::Map<String, Value>, global_dir: &Path, seat: &str) -> Result<PathBuf, String> {
    match record.get("directory").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => crate::record::seat_dir(&global_dir.join("seats"), seat).map_err(|err| err.to_string()),
    }
}

pub fn plan_proxy(
    record: &serde_json::Map<String, Value>,
    global_dir: &Path,
    verdict: Option<(&str, Option<&str>)>,
    planner: Option<ProxyPlanner<'_>>,
    user_home: Option<&Path>,
) -> RenderRow {
    if let Some(row) = not_rerendered(record, global_dir, verdict) {
        return row;
    }
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
    let Some(planner) = planner else {
        return RenderRow { seat, action: "refused".into(), state: None, why: "no proxy renderer is wired on this duty; nothing is planned".into() };
    };
    let planned = (|| -> Result<(Vec<String>, Option<&'static str>), String> {
        let dir = proxy_seat_dir(record, global_dir, &seat)?;
        let settings = crate::duty::start_settings_map(global_dir).map_err(|why| format!("the settings did not read: {why}"))?;
        let gate = |text: String| notary_gated(&text, &seat, &dir, global_dir, &settings);
        Ok((planner(record, &gate)?, http1_owed(&seat, record, global_dir, user_home)?))
    })();
    match planned {
        Err(why) => RenderRow { seat, action: "unknown".into(), state: None, why: format!("UNKNOWN: {}", one_line(&why)) },
        Ok((mut lines, dropin)) => {
            if lines.is_empty() && dropin.is_none() {
                return RenderRow { seat, action: "current".into(), state: None, why: "proxy config current".into() };
            }
            // Neither half of an apply restarts a unit here; a drop-in is read only when a unit starts.
            let restart = if dropin.is_some() { "an apply restarts no proxy, and the drop-in waits for the proxy's next start" } else { "an apply restarts no proxy" };
            lines.extend(dropin.map(str::to_owned));
            RenderRow { seat, action: "would-render".into(), state: None, why: format!("{restart}\n{}", lines.join("\n")) }
        }
    }
}

pub fn rerender_proxy(
    record: &serde_json::Map<String, Value>,
    global_dir: &Path,
    verdict: Option<(&str, Option<&str>)>,
    ensure: Option<ProxyRenderer<'_>>,
) -> Result<RenderRow, Error> {
    rerender_proxy_with_home(record, global_dir, verdict, ensure, None)
}

/// Same as [`rerender_proxy`], with an explicit `user_home` seam for the systemd user drop-in directory
/// (when `None`, reads `HOME` from the process environment).
pub fn rerender_proxy_with_home(
    record: &serde_json::Map<String, Value>,
    global_dir: &Path,
    verdict: Option<(&str, Option<&str>)>,
    ensure: Option<ProxyRenderer<'_>>,
    user_home: Option<&Path>,
) -> Result<RenderRow, Error> {
    if let Some(row) = not_rerendered(record, global_dir, verdict) {
        return Ok(row);
    }
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
    let Some(render) = ensure else {
        // No renderer wired: the honest answer is a refusal that writes NOTHING. The old stub wrote
        // `seat:`/`model:` over the real config.yaml — a silent clobber of every key the renderer owns.
        return Ok(RenderRow { seat, action: "refused".into(), state: None,
            why: "no proxy renderer is wired on this duty; its config.yaml is left as it is".into() });
    };
    let dir = match proxy_seat_dir(record, global_dir, &seat) {
        Ok(dir) => dir,
        Err(why) => return Ok(RenderRow { seat, action: "refused".into(), state: None, why }),
    };
    let cfg = dir.join("config.yaml");
    // Read before anything is written: settings that did not read name no notary seat, and a render over them would end a
    // seat's recording without a word.
    let settings = match crate::duty::start_settings_map(global_dir) {
        Ok(map) => map,
        Err(why) => return Ok(RenderRow { seat, action: "failed".into(), state: None, why: format!("the settings did not read, so its config.yaml is left as it is: {why}") }),
    };
    let before = crate::wake::read::read_regular(&cfg).ok().flatten();
    match render(record) {
        Ok(_) => {
            let after = match gate_notary(&cfg, &seat, &dir, global_dir, &settings) {
                Ok(Some(bytes)) => Some(bytes),
                Ok(None) => crate::wake::read::read_regular(&cfg).ok().flatten(),
                Err(err) => return Ok(RenderRow { seat: seat.clone(), action: "failed".into(), state: None, why: format!("notary gate: {err}") }),
            };
            let action = if before == after { "current" } else { "rendered" };
            let mut why = format!("proxy config {action}");
            match http1_dropin(&seat, record, global_dir, user_home) {
                Ok(Some(note)) => why.push_str(&format!("; {note}")),
                Ok(None) => {}
                Err(why_dropin) => return Ok(RenderRow { seat, action: "failed".into(), state: None, why: format!("http1 drop-in failed: {why_dropin}") }),
            }
            Ok(RenderRow { seat, action: action.into(), state: None, why })
        }
        Err(err) => Ok(RenderRow { seat, action: "failed".into(), state: None, why: format!("render failed: {err}") }),
    }
}

fn notary_block(seat: &str, dir: &Path, fleet_home: &Path, settings: &serde_json::Map<String, Value>) -> Option<String> {
    let get = |key: &str| settings.get(key).or_else(|| crate::duty::shipped_defaults().get(key));
    let named = match get("notary.seats") {
        Some(Value::Array(words)) => words.iter().filter_map(Value::as_str).any(|w| w == seat),
        Some(Value::String(words)) => words.split_whitespace().any(|w| w == seat),
        _ => false,
    };
    if !named { return None; }
    let own = dir.join("notary");
    let key = own.join("box-key.json");
    let paths = fleetd_infra::settings_read::ShippedView::fleet(settings);
    let core = notary_home_path("{fleet_home}/_global/notary/core", fleet_home);
    if core.is_empty() || !key.is_file() { return None; }
    // Proxies require a positive periodic interval (>= 5 s); values < 5 (including 0, the
    // non-proxy hook per-entry rollback) fall back to the shipped catalog default (60 s).
    let default_seconds = crate::duty::shipped_defaults()
        .get("notary.sign_interval_s")
        .and_then(Value::as_i64)
        .filter(|&v| v >= 5)
        .unwrap_or(60);
    let seconds = get("notary.sign_interval_s")
        .and_then(Value::as_i64)
        .filter(|&v| v >= 5)
        .unwrap_or(default_seconds);
    let mut out = format!("notary:\n  enabled: true\n  core: {}\n  log: {}\n  key: {}\n  box: {}\n  sign-interval-seconds: {seconds}\n",
        yaml_str(&Path::new(&core).join("notary.py").to_string_lossy()), yaml_str(&own.join("notary.jsonl").to_string_lossy()),
        yaml_str(&key.to_string_lossy()), yaml_str(seat));
    let fabc = notary_home_path(&paths.text("notary.fabc"), fleet_home);
    let shipped_fabc = notary_home_path(&fleetd_infra::settings_read::fleet_default_text("notary.fabc"), fleet_home);
    let client_root = own.join("fabd-client");
    let has_root_cfg = ["fabd-client.json", "witness.json", "client.json"]
        .iter()
        .any(|name| client_root.join(name).is_file());
    let has_seat_key = ["id_ed25519", "identity"]
        .iter()
        .any(|name| client_root.join(name).is_file());
    let witness_root = notary_home_path(&paths.text("notary.witness_client_root"), fleet_home);
    let has_witness_host = get("notary.witness_host")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let is_default_fabc = !fabc.is_empty()
        && fabc == shipped_fabc
        && Path::new(&fabc).file_name().and_then(|n| n.to_str()) == Some("fabc-client");
    let (witness_bin, is_fleetd) = if Path::new(&fabc).file_name().and_then(|n| n.to_str()) == Some("fleetd") {
        (fabc, true)
    } else if has_witness_host && !has_root_cfg && is_default_fabc {
        (Path::new(&fabc).with_file_name("fleetd").to_string_lossy().into_owned(), true)
    } else {
        (fabc, false)
    };
    if !witness_bin.is_empty() && (has_root_cfg || (is_fleetd && has_witness_host)) {
        let client_root_s = client_root.to_string_lossy();
        out.push_str("  witness-command:\n");
        let words: Vec<&str> = if is_fleetd && (has_root_cfg || has_seat_key) {
            vec![witness_bin.as_str(), "notary", "witness-put", "--client-root", client_root_s.as_ref()]
        } else if is_fleetd && !witness_root.is_empty() {
            vec![witness_bin.as_str(), "notary", "witness-put", "--client-root", witness_root.as_str()]
        } else if is_fleetd {
            vec![witness_bin.as_str(), "notary", "witness-put"]
        } else {
            vec![witness_bin.as_str(), "witness", "put", "--client-root", client_root_s.as_ref()]
        };
        for word in words {
            out.push_str(&format!("    - {}\n", yaml_str(word)));
        }
    }
    Some(out)
}

fn notary_home_path(value: &str, fleet_home: &Path) -> String {
    let out = value.replace("{fleet_home}", &fleet_home.to_string_lossy());
    let home = std::env::var_os("HOME").map(|h| h.to_string_lossy().into_owned());
    if out == "~" {
        return home.unwrap_or(out);
    }
    let tilde = out.strip_prefix("~/").map(str::to_owned);
    match (home, tilde) {
        (Some(h), Some(rest)) => format!("{h}/{rest}"),
        _ => out,
    }
}

fn yaml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The rendered text with the seat's own `notary:` block in place of any other: what [`gate_notary`] leaves on disk.
fn notary_gated(text: &str, seat: &str, dir: &Path, global_dir: &Path, settings: &serde_json::Map<String, Value>) -> String {
    let fleet_home = global_dir.parent().unwrap_or(global_dir);
    let mut gated = String::new();
    let mut skip = false;
    for line in text.lines() {
        if skip {
            if line.trim().is_empty() || line.starts_with([' ', '\t']) { continue; }
            skip = false;
        }
        if !skip && line == "notary:" { skip = true; continue; }
        gated.push_str(line);
        gated.push('\n');
    }
    if let Some(block) = notary_block(seat, dir, fleet_home, settings) { gated.push_str(&block); }
    gated
}

// writes: fleet's own
fn gate_notary(cfg: &Path, seat: &str, dir: &Path, global_dir: &Path, settings: &serde_json::Map<String, Value>) -> Result<Option<Vec<u8>>, String> {
    // Fail-closed, as every other read of the seat's files here: a link, a FIFO or a non-UTF-8 config is an error, never
    // an empty config the gate would then write back.
    let bytes = fleetd_infra::fs::read_regular(cfg).map_err(|err| format!("{} will not read: {err}", cfg.display()))?;
    let text = String::from_utf8(bytes).map_err(|err| format!("{} is not UTF-8: {err}", cfg.display()))?;
    let gated = notary_gated(&text, seat, dir, global_dir, settings);
    if gated == text { return Ok(None); }
    let mode = fs::symlink_metadata(cfg).map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777)
        .map_err(|err| format!("{} will not stat: {err}", cfg.display()))?;
    fleetd_infra::fs::replace_in_place(cfg, gated.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode })
        .map_err(|err| format!("{} will not take the notary gate: {err}", cfg.display()))?;
    Ok(Some(gated.into_bytes()))
}

/// Seconds a refused or failed follow waits before the seat is tried again.
const PROXY_FOLLOW_RETRY_DEFAULT_S: f64 = 3600.0;
pub(crate) const RERENDER_FAILED: [&str; 3] = ["unknown", "refused", "failed"];

#[derive(Debug, Default)]
pub struct ProxyFollowLatch {
    aside: std::collections::BTreeMap<String, String>,
    refused: std::collections::BTreeMap<String, (f64, String)>,
    owed: std::collections::BTreeMap<String, f64>,
}

pub(crate) fn follow_share(route: &Path) -> f64 {
    let real = fs::canonicalize(route).unwrap_or_else(|_| route.to_path_buf());
    let hex = fleetd_infra::crypto::sha256_hex(real.to_string_lossy().as_bytes());
    u32::from_str_radix(&hex[..8], 16).map(|v| v as f64 / u32::MAX as f64).unwrap_or(0.0)
}

impl ProxyFollowLatch {
    pub fn step(&mut self, record: &serde_json::Map<String, Value>, global_dir: &Path, ensure: Option<ProxyRenderer<'_>>, planner: Option<ProxyPlanner<'_>>, verdict: Option<(&str, Option<&str>)>) -> Result<(RenderRow, bool), Error> {
        let seat = record.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        if let Some((until, why)) = self.refused.get(&seat) {
            if now < *until {
                let said = format!("refused; retried at {until:.0}: {why}");
                return Ok((RenderRow { seat, action: "refused".into(), state: None, why: said }, false));
            }
        }
        let planned = plan_proxy(record, global_dir, verdict, planner, None);
        let owes = planned.action == "would-render";
        let gated = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY)
            && !crate::proxy::external(record)
            && ensure.is_some()
            && set_aside_of(global_dir, &seat, verdict).is_none();
        if gated && owes {
            const PROXY_FOLLOW_SPREAD_S: f64 = 600.0;
            let dir = proxy_seat_dir(record, global_dir, &seat).unwrap_or_else(|_| global_dir.join("seats").join(&seat));
            if let Some(&first) = self.owed.get(&seat) {
                let due = first + PROXY_FOLLOW_SPREAD_S * follow_share(&dir.join("config.yaml"));
                if now < due {
                    return Ok((RenderRow { seat, action: "deferred".into(), state: None,
                        why: format!("its share of the follow spread runs to {}", fleetd_infra::time::epoch_ts_f64(due)) }, false));
                }
            }
        }
        let row = if owes { rerender_proxy(record, global_dir, verdict, ensure)? } else { planned };
        if RERENDER_FAILED.contains(&row.action.as_str()) {
            self.refused.insert(row.seat.clone(), (now + PROXY_FOLLOW_RETRY_DEFAULT_S, row.why.clone()));
        } else {
            self.refused.remove(&row.seat);
        }
        if gated {
            match row.action.as_str() {
                "rendered" | "current" | "rerendered" => { self.owed.insert(seat, now); }
                _ => { self.owed.remove(&seat); }
            }
        }
        let emitted = if row.action == "skip" {
            row.state.as_ref().is_some_and(|st| self.aside.insert(row.seat.clone(), st.clone()).as_ref() != Some(st))
        } else if matches!(row.action.as_str(), "current" | "rendered" | "rerendered") {
            self.aside.remove(&row.seat);
            row.action != "current"
        } else { true };
        Ok((row, emitted))
    }
}

pub fn set_aside_homes(register: &crate::record::Register, global_dir: &Path, verdict: Option<VerdictFn<'_>>) -> Result<std::collections::BTreeMap<PathBuf, SetAsideHome>, Error> {
    type SeatAside = (String, Option<(String, String)>);
    let proxy_root = fs::canonicalize(global_dir.join("seats")).unwrap_or_else(|_| global_dir.join("seats"));
    let mut named: std::collections::BTreeMap<PathBuf, Vec<SeatAside>> = std::collections::BTreeMap::new();
    for seat in register.names()? {
        let Ok(Some(rec)) = register.get_map(&seat) else { continue };
        let Some(cdir) = rec.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let real = fs::canonicalize(cdir).unwrap_or_else(|_| PathBuf::from(cdir));
        if real.starts_with(&proxy_root) { continue; }
        let v = verdict.and_then(|f| f(&seat));
        named.entry(real).or_default().push((seat.clone(), set_aside_of(global_dir, &seat, v.as_ref().map(|(s, w)| (s.as_str(), Some(w.as_str()))))));
    }
    let mut out = std::collections::BTreeMap::new();
    for (real, seats) in named {
        if !seats.is_empty() && seats.iter().all(|(_, a)| a.is_some()) {
            let (state, why) = seats[0].1.clone().unwrap();
            let mut names: Vec<String> = seats.into_iter().map(|(s, _)| s).collect();
            names.sort();
            out.insert(real, SetAsideHome { state, why, seats: names });
        }
    }
    Ok(out)
}


/// The roles whose config home renders `idleCompaction: false` (inlined constant: `["lead"]`).
pub const IDLE_COMPACTION_OFF_ROLES: &[&str] = &["lead"];
pub const IDLE_COMPACTION_FIELD: &str = "idleCompaction";

pub fn idle_compaction_role(global: &Path, record: &serde_json::Map<String, Value>) -> String {
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or("");
    if crate::duty::leads(global, seat, record) {
        return "lead".to_owned();
    }
    let role = record.get("role").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    if role.is_empty() || role == "lead" { "worker".to_owned() } else { role }
}

// writes: <the agent's claude home>/settings.json and .claude.json; asked fleet seat start
pub fn apply_idle_compaction(
    global: &Path,
    record: &serde_json::Map<String, Value>,
    roles: &[String],
    backups: Option<&Path>,
) -> Result<Option<PathBuf>, Error> {
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    if harness != crate::recipe::CLAUDE_NATIVE && harness != crate::recipe::CLAUDE_PROXY {
        return Ok(None);
    }
    let Some(config_home) = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
        return Ok(None);
    };
    let wanted: std::collections::BTreeSet<String> = roles.iter().map(|w| w.trim().to_lowercase()).collect();
    if !wanted.contains(&idle_compaction_role(global, record)) {
        return Ok(None);
    }
    let path = Path::new(config_home).join("settings.json");
    let off = Value::Bool(false);
    let wrote = settle_or_leave(&path, crate::seathooks::update_json(&path, backups, |doc, _| {
        Ok(doc.insert(IDLE_COMPACTION_FIELD.to_owned(), off.clone()) != Some(off.clone()))
    }))?;
    Ok(wrote.then_some(path))
}

/// A settings file not ours to change (a link, unreadable, no JSON object) is left exactly as a person last wrote it, and
/// the start goes on; a write that failed is said.
fn settle_or_leave(path: &Path, done: Result<bool, Unsaved<String>>) -> Result<bool, Error> {
    match done {
        Ok(wrote) => Ok(wrote),
        Err(Unsaved::Read(_) | Unsaved::Change(_)) => Ok(false),
        Err(Unsaved::Write(e)) => Err(Error::unreadable(format!("{}: {e}", path.display()))),
    }
}

pub const COMPACTION_WORDS: [&str; 1] = [crate::recipe::PCT_ENV];

/// A word `start_env` carries (a `seat.env` family word, laid over last) is intent and stays. Another harness, no config
/// home, a symlinked, non-regular, unreadable or malformed file, a non-object root or `env`, or nothing to remove is a
/// no-op: a file fleet cannot read is left exactly as a person last wrote it.
// writes: <the agent's claude home>/settings.json and .claude.json; asked fleet seat start
pub fn retire_compaction_words(
    record: &serde_json::Map<String, Value>,
    start_env: &std::collections::BTreeMap<String, String>,
    backups: Option<&Path>,
) -> Result<Vec<&'static str>, Error> {
    if record.get("harness").and_then(Value::as_str) != Some(crate::recipe::CLAUDE_PROXY) {
        return Ok(Vec::new());
    }
    let Some(config_home) = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
        return Ok(Vec::new());
    };
    let path = Path::new(config_home).join("settings.json");
    let mut retired = Vec::new();
    let wrote = settle_or_leave(&path, crate::seathooks::update_json(&path, backups, |doc, _| {
        let Some(Value::Object(env)) = doc.get_mut("env") else { return Ok(false) };
        retired = COMPACTION_WORDS.into_iter()
            .filter(|name| start_env.get(*name).is_none_or(|v| v.is_empty()) && env.remove(*name).is_some())
            .collect();
        Ok(!retired.is_empty())
    }))?;
    Ok(if wrote { retired } else { Vec::new() })
}

impl ProxyFollowLatch {
}

#[cfg(test)]
mod uid_tooth {
    use super::{probe_home_with_uid, HomeState};
    use std::os::unix::fs::PermissionsExt;

    /// A uid that cannot be read (`None`) must FAIL CLOSED: `Unreadable` naming why, never `Trusted`.
    /// The public `probe_home` reads the uid from `/proc/self`, which always answers on this host, so
    /// `probe_home_with_uid` is the seam that reaches the `None` branch. RED against a probe that
    /// silently skips the owner check (it would return `Trusted` here).
    #[test]
    fn an_unreadable_uid_refuses_rather_than_trusting() {
        let base = std::env::temp_dir().join(format!("fleetd-home-uid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("temp base");
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).expect("chmod");

        let state = probe_home_with_uid(&base, None);
        let _ = std::fs::remove_dir_all(&base);

        match &state {
            HomeState::Unreadable(why) => assert!(
                why.contains("uid"),
                "the refusal should name the unreadable uid, got: {why:?}"
            ),
            other => panic!("a None uid must be Unreadable, never Trusted; got {other:?}"),
        }
        assert!(!state.is_trusted(), "an unreadable uid is never Trusted");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn config_lock_acquire_handles_duration_max_without_instant_overflow_panic() {
        let dir = std::env::temp_dir().join(format!("g5-w2-home-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("settings.json");
        let lock = ConfigLock::acquire(&target, Duration::MAX).expect("acquire succeeds");
        drop(lock);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod retire_compaction_words_teeth {
    use super::retire_compaction_words;
    use serde_json::{json, Map, Value};
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    const PCT: &str = crate::recipe::PCT_ENV;

    fn home(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fleetd-retire-pct-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn record(harness: &str, dir: &std::path::Path) -> Map<String, Value> {
        json!({"harness": harness, "config_home": dir.to_string_lossy()}).as_object().unwrap().clone()
    }

    fn backups(dir: &std::path::Path) -> PathBuf { dir.join("backups") }

    const STALE: &str = "{\"env\": {\"CLAUDE_AUTOCOMPACT_PCT_OVERRIDE\": \"80\", \"KEEP\": \"1\"}, \"model\": \"opus\"}";

    #[test]
    fn a_proxy_home_loses_the_word_its_start_shed_and_keeps_everything_else() {
        let dir = home("shed");
        fs::write(dir.join("settings.json"), STALE).unwrap();
        let rec = record(crate::recipe::CLAUDE_PROXY, &dir);
        assert_eq!(retire_compaction_words(&rec, &BTreeMap::new(), None).unwrap(), vec![PCT], "a dry ask names it");
        assert_eq!(fs::read_to_string(dir.join("settings.json")).unwrap(), STALE, "and writes nothing");
        assert_eq!(retire_compaction_words(&rec, &BTreeMap::new(), Some(&backups(&dir))).unwrap(), vec![PCT]);
        let doc: Value = serde_json::from_slice(&fs::read(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(doc, json!({"env": {"KEEP": "1"}, "model": "opus"}));
        assert!(retire_compaction_words(&rec, &BTreeMap::new(), Some(&backups(&dir))).unwrap().is_empty(), "nothing left to remove");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_carried_word_another_harness_a_link_or_an_unreadable_file_is_a_no_op() {
        let dir = home("noop");
        let path = dir.join("settings.json");
        fs::write(&path, STALE).unwrap();
        let proxy = record(crate::recipe::CLAUDE_PROXY, &dir);
        let carried = BTreeMap::from([(PCT.to_owned(), "80".to_owned())]);
        assert!(retire_compaction_words(&proxy, &carried, Some(&backups(&dir))).unwrap().is_empty(), "a word the start carries stays");
        let empty = BTreeMap::from([(PCT.to_owned(), String::new())]);
        assert_eq!(retire_compaction_words(&proxy, &empty, None).unwrap(), vec![PCT]);
        assert!(retire_compaction_words(&record(crate::recipe::CLAUDE_NATIVE, &dir), &BTreeMap::new(), Some(&backups(&dir))).unwrap().is_empty());
        let mut homeless = proxy.clone();
        homeless.insert("config_home".into(), json!(""));
        assert!(retire_compaction_words(&homeless, &BTreeMap::new(), Some(&backups(&dir))).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), STALE);

        fs::rename(&path, dir.join("real.json")).unwrap();
        std::os::unix::fs::symlink(dir.join("real.json"), &path).unwrap();
        assert!(retire_compaction_words(&proxy, &BTreeMap::new(), Some(&backups(&dir))).unwrap().is_empty(), "a link is not fleet's to rewrite");
        assert_eq!(fs::read_to_string(dir.join("real.json")).unwrap(), STALE);
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_symlink());

        for body in ["{\"env\": {\"CLAUDE_AUTOCOMPACT_PCT_OVERRIDE\": \"80\"", "[\"CLAUDE_AUTOCOMPACT_PCT_OVERRIDE\"]", "{\"env\": \"CLAUDE_AUTOCOMPACT_PCT_OVERRIDE=80\"}"] {
            let _ = fs::remove_file(&path);
            fs::write(&path, body).unwrap();
            assert!(retire_compaction_words(&proxy, &BTreeMap::new(), Some(&backups(&dir))).unwrap().is_empty(), "{body}");
            assert_eq!(fs::read_to_string(&path).unwrap(), body, "left as a person wrote it");
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(retire_compaction_words(&proxy, &BTreeMap::new(), Some(&backups(&dir))).unwrap().is_empty(), "a directory is no file");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn own_regular_reads_regular_and_refuses_symlink_and_dir_wave6() {
        let dir = home("own-regular-w6");
        let reg = dir.join("regular.txt");
        fs::write(&reg, format!("  {}\n", "a".repeat(5000))).unwrap();
        let got = super::own_regular(&reg).expect("owned regular file reads");
        assert!(got.len() <= 4096, "own_regular must bound reads to 4096 bytes: {}", got.len());
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&reg, &link).unwrap();
        assert!(super::own_regular(&link).is_none(), "own_regular must refuse a symlink");
        let sub = dir.join("subdir");
        fs::create_dir_all(&sub).unwrap();
        assert!(super::own_regular(&sub).is_none(), "own_regular must refuse a directory");
        assert!(super::own_regular(&dir.join("missing")).is_none(), "own_regular must refuse a missing path");
        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod notary_gate_inode_tests {
    use super::gate_notary;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn the_gate_keeps_config_yamls_inode() {
        let base = std::env::temp_dir().join(format!("fleetd-gate-ino-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (dir, global) = (base.join("seats").join("seat-a"), base.join("_global"));
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&global).unwrap();
        let cfg = dir.join("config.yaml");
        fs::write(&cfg, "port: 1\nnotary:\n  enabled: true\n  log: \"/tmp/x.jsonl\"\n").unwrap();
        let ino = fs::symlink_metadata(&cfg).unwrap().ino();
        // `notary.seats` names no seat: the gate strips the stale block — a real rewrite.
        let settings = json!({"notary.seats": []}).as_object().unwrap().clone();
        let gated = gate_notary(&cfg, "seat-a", &dir, &global, &settings).unwrap();
        assert!(gated.is_some(), "the stale notary block is gated out");
        assert_eq!(fs::symlink_metadata(&cfg).unwrap().ino(), ino, "the gate renamed config.yaml");
        assert!(!fs::read_to_string(&cfg).unwrap().contains("notary:"));
        assert_eq!(gate_notary(&cfg, "seat-a", &dir, &global, &settings).unwrap(), None, "an already-gated file writes nothing");
        let _ = fs::remove_dir_all(&base);
    }
}
