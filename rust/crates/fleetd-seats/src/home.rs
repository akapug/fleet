//! `home` — B5 config homes and folder trust (MAP.md section 4, budget 1,000).
//!
//! Owns: the layout of a seat's config home as data (one place that answers "what is in a seat
//! home"), the bounded, link-refusing creation of that home, a four-way readability/trust query,
//! and folder trust for every family's new seat worktree.
//!
//! Ported from gen3 `fleetd/seatconfig.py` (the home layout and creation: `config_dir` line 117,
//! `seat_config_dir` 141, `prepare_home` 252, `plan_roles` 497, `plan_skills` 564, `plan_guide` 369)
//! and `fleetd/seathooks.py` (folder trust: `CLAUDE_STATE` 353, `checkout_top` 356, `_own_regular`
//! 368, `_claimed_admin` 380, `attested_member` 395, `_trusted` 424, `claude_config_lock` 434,
//! `ensure_claude_trust` 456, `claude_trust_held` 497) at the origin/main of
//! `akapug/fleet-rebuild` (hotfix `b34b05afc3`). The parity fixture `tests/home_cases.json` holds the
//! trust outcomes the REAL gen3 functions produced when run over real scaffold layouts;
//! `tests/home_parity.rs` rebuilds the same layouts and diffs the port against them.
//!
//! THE ONE RULE THIS MODULE EXISTS TO HOLD. `home` is a trust boundary, so "the directory does not
//! exist" and "I could not examine the directory" must never share a value. If they did, a
//! permissions error, a full disk, or a downloaded-but-untrusted folder would all read as "no home,
//! fine, create one" — the exact failure class the coordinator named six times tonight. [`HomeState`]
//! therefore keeps four answers apart (`Trusted`, `Untrusted`, `Absent`, `Unreadable`), [`ensure_home`]
//! refuses rather than repairs an unexpected shape, and every read is bounded.
//!
//! Red-first: `tests/home_teeth.rs` proves each of the four failure answers above was wrong on the
//! naive cut before the cure (`an_unreadable_home_is_not_an_absent_home`,
//! `a_symlink_resolving_outside_the_home_is_refused`,
//! `creation_refuses_an_unexpected_shape_rather_than_repairing_it`, and the parity case for a
//! symlinked admin dir); each then passes once the cure lands. The verbatim pre-cure panic lines are
//! recorded in the lane report.

use crate::pytext::one_line;
use crate::Error;
use serde_json::Value;
use std::fs::{self, DirBuilder};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The file Claude Code keeps its per-project records in, inside a config home (gen3
/// `seathooks.py:353` `CLAUDE_STATE`).
pub const CLAUDE_STATE: &str = ".claude.json";

/// How long a trust write waits on Claude Code's own config lock (`<file>.lock`, a lock directory)
/// before it refuses (gen3 `seathooks.py:430` `CLAUDE_LOCK_WAIT_S`).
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
    /// Why the entry exists, with the gen3 line it comes from.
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

/// Every path a seat config home comprises, each with the gen3 source it mirrors.
///
/// The set is the Claude-shaped config home gen3's `seatconfig.py` renders (`agents/`, `skills/`,
/// `settings.json`, `CLAUDE.md`) plus Claude Code's own `.claude.json` (the file folder trust lives
/// in, `seathooks.py:353`). A family that needs another entry adds it here, not with a bare `join`.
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
    /// May a caller create a fresh home here? Only when the path is genuinely [`HomeState::Absent`].
    pub fn may_create(&self) -> bool {
        matches!(self, HomeState::Absent)
    }

    /// Is the home present and trusted?
    pub fn is_trusted(&self) -> bool {
        matches!(self, HomeState::Trusted)
    }
}

/// This user's effective uid, read from `/proc/self` (owned by the euid on Linux), or `None` when it
/// cannot be read. Used only to say whether a home is *ours*; `None` never downgrades a trust answer
/// on its own (the mode and readability checks still fail closed).
pub fn effective_uid() -> Option<u32> {
    fs::metadata("/proc/self").ok().map(|md| md.uid())
}

/// Examine `root` and answer with a [`HomeState`]. Never follows a symlink at the home root; opens the
/// directory only to prove it can be read. The four answers are kept apart:
///
/// - `symlink_metadata` failing `NotFound` is [`HomeState::Absent`] (safe to create);
/// - any other stat error (EACCES on an ancestor, ENOTDIR, ELOOP) is [`HomeState::Unreadable`] — the
///   read failed, so the answer is UNKNOWN and no home may be created over it;
/// - a symlink, a non-directory, or another user's directory is [`HomeState::Untrusted`] (an existing
///   home's mode is kept, as gen3 keeps it; a home this module CREATES is 0700);
/// - a real owned directory that cannot be opened is [`HomeState::Unreadable`] (chmod 0o000);
/// - otherwise [`HomeState::Trusted`].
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
    // OWNER, not mode: gen3 keeps an existing home's permissions (seatconfig.py:255, 265) and refuses one another
    // user owns (`_skills_parent`, :207). 72 of the hub's 87 live homes are 0775. A uid that cannot be read
    // fails closed: the answer is UNKNOWN, never "ours".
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

/// Create a seat home at `root` if and only if it is absent, and return the resulting [`HomeState`].
///
/// Idempotent: an existing trusted home is returned unchanged. Refuses (`Error::Refused`) an existing
/// path of an unexpected shape — a file where the home belongs, a link escaping the home, a file-kind
/// layout entry that is a symlink (gen3 `seatconfig.py:117`: "a planted CLAUDE.md or settings.json
/// link still refuses"). A home it could not examine is [`Error::Unreadable`], never created over.
pub fn ensure_home(root: &Path) -> Result<HomeState, Error> {
    match probe_home(root) {
        HomeState::Trusted => {
            validate_entries(root)?;
            Ok(HomeState::Trusted)
        }
        HomeState::Unreadable(why) => Err(Error::unreadable(format!(
            "cannot create a home at {}: {why}",
            root.display()
        ))),
        HomeState::Untrusted(why) => Err(Error::refused(format!(
            "refusing the home at {}: {why}",
            root.display()
        ))),
        HomeState::Absent => {
            create_private_dir(root)?;
            validate_entries(root)?;
            probe_home_or_err(root)
        }
    }
}

/// Refuse a layout entry that is a link the trust rule forbids: a `File` entry (a rendered
/// `settings.json`, `CLAUDE.md`, `.claude.json`) that is a symlink is refused, because a planted file
/// link would let the writer follow it out of the home (gen3 `seatconfig.py:117`). A `Dir` entry that
/// is a symlink is allowed only when it resolves to an existing directory (the shared skills hub is a
/// legitimate out-of-home link); a dangling directory link is refused.
fn validate_entries(root: &Path) -> Result<(), Error> {
    for entry in LAYOUT {
        let path = root.join(entry.path);
        let md = match fs::symlink_metadata(&path) {
            Ok(md) => md,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(Error::unreadable(format!(
                    "cannot examine {}: {err}",
                    path.display()
                )))
            }
        };
        if !md.file_type().is_symlink() {
            continue;
        }
        match entry.kind {
            EntryKind::File => {
                return Err(Error::refused(format!(
                    "{} is a link where a file belongs; a planted file link is refused, not followed",
                    path.display()
                )));
            }
            EntryKind::Dir => {
                let target = fs::metadata(&path);
                if !matches!(&target, Ok(m) if m.is_dir()) {
                    return Err(Error::refused(format!(
                        "{} is a link that does not resolve to a directory",
                        path.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Create `path` and any missing ancestors as private (0700) directories, refusing any existing
/// component that is a symlink or a non-directory, and any component owned by another user. This is
/// gen3 `seats/mcp.py:private_dir` (line 390) without `O_NOFOLLOW`: every existing component is
/// `lstat`-checked as a real directory this user owns before descending.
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
        // The filesystem root and every existing ancestor are not ours to own or type-check (gen3
        // `private_dir` checks ownership only on the final directory; here the final component is the
        // seat home, which must be ours).
        if was_root {
            continue;
        }
        match fs::symlink_metadata(&here) {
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
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                builder.create(&here).map_err(|err| {
                    Error::unreadable(format!("cannot create {}: {err}", here.display()))
                })?;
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

/// `probe_home`, but a non-`Trusted` answer after a create is an error (the create did not produce a
/// private owned directory).
fn probe_home_or_err(root: &Path) -> Result<HomeState, Error> {
    match probe_home(root) {
        HomeState::Trusted => Ok(HomeState::Trusted),
        HomeState::Untrusted(why) => Err(Error::refused(format!(
            "the home at {} was created but is not private: {why}",
            root.display()
        ))),
        HomeState::Unreadable(why) => Err(Error::unreadable(why)),
        HomeState::Absent => Err(Error::unreadable(format!(
            "the home at {} vanished after it was created",
            root.display()
        ))),
    }
}

/// The folder a seat's recorded config home is written in, resolved ONCE through a link the estate made (gen3
/// `seatconfig.py:117` `config_dir` over `linkanchor.anchor`).
///
/// A plain folder (or an absent one) is itself. A link is accepted only when it is one of the homes the estate
/// names (`estate`, the caller's expansion of `door.hook_homes`), its parents below `user_home` carry no link, and
/// it names, absolutely, a real directory that is another of those homes. The live hub needs this:
/// `~/.fleet/fleet-claude-home`, the shared home of the native seats, links to an Orca profile home (11-11). Every
/// other link refuses; below the answer the no-link rule stands.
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

/// The first component of `path` strictly below `root` that is a link (gen3 `linkanchor.planted`). A `path`
/// outside `root` is judged from `/`.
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

/// A bounded directory read: the names read (sorted), how many were skipped past the cap, and whether
/// the cap was hit. Never recurses. An entry whose name is not UTF-8 is counted as skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bounded {
    /// The names read, up to the cap.
    pub names: Vec<String>,
    /// Entries not read because the cap was reached, plus names that were not UTF-8.
    pub skipped: usize,
    /// Whether the cap stopped the read early.
    pub truncated: bool,
}

/// Read at most `max` entry names from `dir`, reporting what it skipped. A read error is
/// [`Error::Unreadable`], never an empty answer.
pub fn read_bounded(dir: &Path, max: usize) -> Result<Bounded, Error> {
    let mut names = Vec::new();
    let mut skipped = 0usize;
    let mut truncated = false;
    let rd = fs::read_dir(dir)
        .map_err(|err| Error::unreadable(format!("cannot read {}: {err}", dir.display())))?;
    for entry in rd {
        let entry = entry.map_err(|err| {
            Error::unreadable(format!("cannot read an entry of {}: {err}", dir.display()))
        })?;
        if names.len() >= max {
            truncated = true;
            skipped += 1;
            continue;
        }
        match entry.file_name().to_str() {
            Some(name) => names.push(name.to_owned()),
            None => skipped += 1,
        }
    }
    names.sort();
    Ok(Bounded {
        names,
        skipped,
        truncated,
    })
}

// ---------------------------------------------------------------------------------------------
// Folder trust for a seat worktree (gen3 `seathooks.py`, hotfix `b34b05afc3`).
//
// A seat's checkout must be trusted in its OWN config home before Claude Code launches, or the
// harness parks on the folder-trust dialog and the seat is dead until a hand answers. Trust is
// WRITTEN only for a worktree the repository itself ATTESTs, and only where the same home already
// trusts the repo the worktree belongs to: trust the owner never accepted is never widened.
// ---------------------------------------------------------------------------------------------

/// The top of the git checkout holding `path` (the folder whose `.git` is a dir or a `gitdir:` file),
/// or `None`. `path` is resolved first (gen3 `seathooks.py:356` `checkout_top`).
pub fn checkout_top(path: &Path) -> Option<PathBuf> {
    let mut here = realpath(path)?;
    loop {
        if fs::symlink_metadata(here.join(".git")).is_ok() {
            return Some(here);
        }
        here = here.parent()?.to_path_buf();
    }
}

/// `path` resolved to an absolute real path, tolerating a missing final component (its existing
/// parent is resolved and the name re-joined). gen3 uses `os.path.realpath`, which does not require
/// the path to exist.
fn realpath(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = fs::canonicalize(path) {
        return Some(real);
    }
    let parent = path.parent()?;
    let name = path.file_name()?;
    fs::canonicalize(parent).ok().map(|p| p.join(name))
}

/// The text of `path` when it is a regular file (never a link) this user owns, else `None` (gen3
/// `seathooks.py:368` `_own_regular`). Reads at most 4096 bytes.
fn own_regular(path: &Path) -> Option<String> {
    let md = fs::symlink_metadata(path).ok()?;
    if !md.file_type().is_file() {
        return None;
    }
    // gen3 compares with `os.getuid()`, which always answers; an unread uid is no proof of ownership.
    if Some(md.uid()) != effective_uid() {
        return None;
    }
    // Bounded: read at most 4096 bytes, as gen3's `fh.read(4096)` does, never the whole file.
    let mut bytes = Vec::new();
    io::Read::read_to_end(
        &mut io::Read::take(fs::File::open(path).ok()?, 4096),
        &mut bytes,
    )
    .ok()?;
    String::from_utf8(bytes).ok().map(|s| s.trim().to_owned())
}

/// `(admin dir, repo)` a linked worktree's own `.git` file CLAIMS: `<repo>/.git/worktrees/<id>`, by its
/// words alone; `None` when `top` is not a linked worktree of a main checkout (gen3 `seathooks.py:380`
/// `_claimed_admin`). A claim, never proof — [`attested_member`] proves it.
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

/// `None` when the REPOSITORY attests `top` is its linked worktree, else the reason it does not (gen3
/// `seathooks.py:395` `attested_member`). Both directions, no link anywhere: the worktree's `.git`
/// names `<repo>/.git/worktrees/<id>`; that admin dir is a real directory under the repo's own `.git`;
/// its `commondir` resolves to that `.git`; and its `gitdir` file names exactly this worktree's
/// `.git`. Every directory is `lstat`ed (never followed), must be owned by this user, and `top`'s and
/// the admin/common dirs' real paths must equal their spelled paths — a symlinked admin dir is not
/// attested.
pub fn attested_member(top: &Path, admin: &Path, repo: &Path) -> Option<String> {
    let common = repo.join(".git");
    let me = effective_uid();
    // The worktree itself must not be reached through a link (gen3 `realpath(top) != top`).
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

/// Is `path` trusted in `doc`? A project row with `hasTrustDialogAccepted` exactly `true` (gen3
/// `seathooks.py:424` `_trusted`).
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

/// Read the trust document at `path`. Absent is an empty object (nothing trusted yet — an answer);
/// unreadable, not JSON, or not a JSON object is [`Error::Unreadable`], never an empty object (gen3
/// `seathooks.py:690` `_read_object`).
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

/// What folder trust owes for a seat's start cwd, decided against the config home's trust document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustPlan {
    /// Mark `top` trusted in the config home (the caller writes it under the config lock).
    Write {
        /// The checkout top to trust.
        top: PathBuf,
    },
    /// Nothing is owed (no checkout, a main checkout, already trusted, or a repo this home never
    /// trusts).
    Nothing,
    /// Owed but unprovable: refuse and write nothing, carrying the reason (gen3
    /// `ensure_claude_trust`'s refusal branches).
    Refuse(String),
}

/// Decide what folder trust owes for `cwd`, against the config home's trust `doc`. The order is gen3's
/// (`seathooks.py:456` `ensure_claude_trust`): no checkout or no claim is nothing owed; an already
/// trusted top or an untrusted repo is nothing owed; a claimed worktree the repository does not attest
/// is a refusal; otherwise a write.
pub fn plan_trust(doc: &Value, cwd: &Path) -> TrustPlan {
    let top = match checkout_top(cwd) {
        Some(top) => top,
        None => return TrustPlan::Nothing,
    };
    let (admin, repo) = match claimed_admin(&top) {
        Some(pair) => pair,
        None => return TrustPlan::Nothing,
    };
    if trust_answered(doc, &top) || !trusted(doc, &repo) {
        return TrustPlan::Nothing;
    }
    if let Some(why) = attested_member(&top, &admin, &repo) {
        return TrustPlan::Refuse(format!(
            "{} claims to be a worktree of trusted {}, and the repository does not confirm it ({why}); no trust was written",
            top.display(),
            repo.display()
        ));
    }
    TrustPlan::Write { top }
}

/// `None` when the checkout holding `cwd` is trusted in `doc` (or owes no trust), else why not — the
/// re-read a start makes right before the harness launches (gen3 `seathooks.py:497`
/// `claude_trust_held`).
pub fn trust_held(doc: &Value, cwd: &Path) -> Option<String> {
    let top = checkout_top(cwd)?;
    let (_, repo) = claimed_admin(&top)?;
    if trusted(doc, &top) || !trusted(doc, &repo) {
        return None;
    }
    Some(format!(
        "{} is not trusted though its repo is: a writer that does not take Claude Code's config lock replaced the file after the trust was written",
        top.display()
    ))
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

/// Claude Code's own lock on its config file: the directory `<path>.lock` (gen3 `seathooks.py:434`
/// `claude_config_lock`). Acquired by `mkdir`; released on drop. A lock held past `wait` refuses and
/// is never broken.
#[derive(Debug)]
#[must_use = "dropping the guard releases the config lock"]
pub struct ConfigLock {
    path: PathBuf,
}

impl ConfigLock {
    /// Take `<path>.lock`, retrying every 50 ms until `wait` elapses, then refusing. A non-`AlreadyExists`
    /// create error is [`Error::Unreadable`].
    pub fn acquire(path: &Path, wait: Duration) -> Result<Self, Error> {
        let lock = lock_path(path);
        let deadline = Instant::now().checked_add(wait);
        loop {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(&lock) {
                Ok(()) => return Ok(ConfigLock { path: lock }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        return Err(Error::refused(format!(
                            "{} is held by a Claude Code save past {:.0}s; no trust was written",
                            lock.display(),
                            wait.as_secs_f64()
                        )));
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

impl Drop for ConfigLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.path);
    }
}

/// The lock directory path gen3 uses: `<path>.lock`.
fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// The approved folder fleet recorded when it minted this seat's own config home (`minted_home`),
/// or `None` (gen3 `seathooks.py:463` `minted_cwd`). Never reads legacy `minted`.
pub fn minted_cwd(record: &serde_json::Map<String, Value>) -> Option<PathBuf> {
    let cdir = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let stamp = record.get("minted_home")?.as_object()?;
    if stamp.get("config_home").and_then(Value::as_str) != Some(cdir) {
        return None;
    }
    let cwd = Path::new(stamp.get("cwd").and_then(Value::as_str)?);
    cwd.is_absolute().then(|| realpath(cwd).unwrap_or_else(|| normalize(cwd)))
}

fn owed_seed(doc: &Value, cwd: &Path, top: Option<&Path>, minted: Option<&Path>) -> Result<Option<Value>, Error> {
    let mut new = doc.clone();
    let obj = new.as_object_mut().ok_or_else(|| Error::unreadable("the trust document is not a JSON object"))?;
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Some(approved) = minted {
        for key in ["hasCompletedOnboarding", "bypassPermissionsModeAccepted"] {
            obj.entry(key.to_owned()).or_insert(Value::Bool(true));
        }
        obj.entry("theme".to_owned()).or_insert_with(|| Value::String("dark".to_owned()));
        if realpath(cwd).as_deref() == Some(approved) {
            paths.push(approved.to_path_buf());
            if let Some(t) = top.filter(|t| *t != approved) {
                paths.push(t.to_path_buf());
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

/// Seed `config_home`'s Claude state for a start in `cwd`, with optional minted-home approval
/// (gen3 `seathooks.py:514` `ensure_claude_trust`). Written under Claude Code's config lock and read back.
pub fn seed_claude_state(
    config_home: &Path, cwd: &Path, minted: Option<&Path>, lock_wait: Duration, attempts: u32,
) -> Result<Option<PathBuf>, Error> {
    let path = config_home.join(CLAUDE_STATE);
    let top = checkout_top(cwd);
    if owed_seed(&read_trust_doc(&path)?, cwd, top.as_deref(), minted)?.is_none() {
        return Ok(None);
    }
    let _lock = ConfigLock::acquire(&path, lock_wait)?;
    for _ in 0..attempts.max(1) {
        let Some(want) = owed_seed(&read_trust_doc(&path)?, cwd, top.as_deref(), minted)? else {
            return Ok(Some(path));
        };
        publish_doc(&path, &want)?;
    }
    if owed_seed(&read_trust_doc(&path)?, cwd, top.as_deref(), minted)?.is_none() {
        Ok(Some(path))
    } else {
        Err(Error::refused(format!("{}: the seed of {} did not hold through {attempts} writes", path.display(), cwd.display())))
    }
}

/// Write folder trust for a seat's start cwd into its own config home (unminted home).
pub fn ensure_claude_trust(config_home: &Path, cwd: &Path, lock_wait: Duration, attempts: u32) -> Result<Option<PathBuf>, Error> {
    seed_claude_state(config_home, cwd, None, lock_wait, attempts)
}

/// Where `config_home`'s folder trust leaves a start in a cwd ([`start_trust`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartTrust {
    /// The home trusts the cwd or the checkout holding it.
    Held,
    /// Not yet, and a seed is owed: the repository is trusted there, or fleet approved the folder at mint.
    Owed,
    /// The home does not trust this repository, so nothing may be seeded.
    Untrusted(PathBuf),
    /// The repository is trusted, and the row of this checkout says otherwise: an answer is never overwritten.
    Declined(PathBuf),
    /// The cwd is in no main checkout or linked worktree of one, so no repository can vouch for it.
    Unplaced,
}

/// The page a start stops at when its home does not trust its folder.
const TRUST_PAGE: &str = "stop at Claude Code's folder-trust page until someone answers it";

impl StartTrust {
    /// The warning a verb prints when the seat's next start in `cwd` will or may stop at the folder-trust page, the one
    /// wording of every verb that says it; None when the home holds the trust or a start seeds it.
    pub fn warning(&self, cwd: &Path) -> Option<String> {
        Some(match self {
            StartTrust::Held | StartTrust::Owed => return None,
            StartTrust::Untrusted(repo) => format!(
                "WARNING the target home does not trust the repository {}, so no trust is seeded: the seat's next start will {TRUST_PAGE}", repo.display()),
            StartTrust::Declined(top) => format!(
                "WARNING the target home trusts the repository, but its row for {} does not accept trust, so no trust is seeded: the seat's next start may {TRUST_PAGE}", top.display()),
            StartTrust::Unplaced => format!(
                "WARNING the target home holds no trust for {}, which is in no main checkout or linked worktree of one, so no trust is seeded: the seat's next start may {TRUST_PAGE}", cwd.display()),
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
    if holds(&doc) {
        return Ok(StartTrust::Held);
    }
    if owed_seed(&doc, cwd, top.as_deref(), minted)?.is_some_and(|seeded| holds(&seeded)) {
        return Ok(StartTrust::Owed);
    }
    let Some(top) = top else { return Ok(StartTrust::Unplaced) };
    let repo = match claimed_admin(&top) {
        Some((_, repo)) => repo,
        None if top.join(".git").is_dir() => top.clone(),
        None => return Ok(StartTrust::Unplaced),
    };
    Ok(if trusted(&doc, &repo) { StartTrust::Declined(top) } else { StartTrust::Untrusted(repo) })
}

/// Launch re-read (gen3 `seathooks.py:537` `claude_trust_held`): `Ok(None)` when the approved trust holds.
pub fn claude_trust_held(config_home: &Path, cwd: &Path, minted: Option<&Path>) -> Result<Option<String>, Error> {
    let doc = read_trust_doc(&config_home.join(CLAUDE_STATE))?;
    if let Some(approved) = minted.filter(|a| realpath(cwd).as_deref() == Some(*a) && !trusted(&doc, a)) {
        return Ok(Some(format!(
            "{} does not hold the trust fleet approved for {} at mint: a writer replaced the file or the row says no",
            config_home.display(), approved.display()
        )));
    }
    if owed_seed(&doc, cwd, checkout_top(cwd).as_deref(), minted)?.is_none() {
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


/// The config homes `patterns` name (gen3 fleetd/history.py `config_homes`; the same expansion as seatconfig.homes): `~` is
/// the fleet home's user (the fleet home's parent), `{fleet_home}` the fleet home; each pattern globbed, each home once by
/// its real path, in sorted glob order. `door.hook_homes` and `seatconfig.claude_homes` are read through it.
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

/// Every path `patterns` name (gen3 `seatconfig.py:101` `estate_homes`), uncanonicalized so [`config_dir`] sees both
/// an estate-managed symlink (`{fleet_home}/fleet-claude-home`) and the real directory it links to.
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
            if !out.contains(&norm) {
                out.push(norm);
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
/// The Claude config homes `fleet seat supervise --skills-sync` links to the hub (gen3 `seatconfig.claude_homes`, scripts/seat_config.py).
pub const CLAUDE_HOMES_KEY: &str = "seatconfig.claude_homes";

/// Result of checking a seat's `skills` symlink (`seatconfig.py` `seat_skills_link`, hotfix `41ea2f5faf81`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillsLinkStatus { Ok, Missing, Noncanonical, Unknown }

pub(crate) fn expand_tilde(raw: &str, user_home: &Path) -> PathBuf {
    if raw == "~" { user_home.to_path_buf() } else if let Some(rest) = raw.strip_prefix("~/") { user_home.join(rest) } else { PathBuf::from(raw) }
}

/// `[(label, real_path)]` for each catalog vendor CLI skills folder that exists here, one row per
/// real folder naming every CLI that reads it, in setting order (`seatconfig.py` `vendor_homes`).
pub fn vendor_homes(words: &[String], user_home: &Path) -> Vec<(String, PathBuf)> {
    let mut rows: Vec<(PathBuf, String, Vec<String>)> = Vec::new();
    for word in words {
        let Some((cli, folder)) = word.split_once('=') else { continue };
        let (cli, folder) = (cli.trim(), folder.trim());
        if cli.is_empty() || folder.is_empty() { continue; }
        let Ok(real) = fs::canonicalize(expand_tilde(folder, user_home)) else { continue };
        if !real.is_dir() { continue; }
        if let Some(entry) = rows.iter_mut().find(|(r, _, _)| *r == real) { entry.2.push(cli.to_owned()); }
        else { rows.push((real, folder.to_owned(), vec![cli.to_owned()])); }
    }
    rows.into_iter().map(|(real, folder, clis)| (format!("{folder} ({})", clis.join(", ")), real)).collect()
}

/// Check (and optionally create if absent) a seat home's `skills` symlink (`seatconfig.py` `seat_skills_link`).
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
        // gen3 seatconfig.py:148 vendor_cli_word: record's `cli`, else the CLI its family row runs (`family_of` reads
        // `agent_cmd`, so live agy/devin seats without a `cli` field still resolve their skills folder), else `family`.
        let cli = record.get("cli").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            .or_else(|| crate::recipe::family_of(record).and_then(|f| f.cli))
            .or_else(|| record.get("family").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
            .unwrap_or("");
        vendor_words.iter().rev().find_map(|w| {
            let (k, v) = w.split_once('=')?;
            (k.trim() == cli && !v.trim().is_empty()).then(|| expand_tilde(v.trim(), user_home))
        })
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
    (SkillsLinkStatus::Noncanonical, "skills is an existing directory, file or noncanonical link; needs user; left untouched".into())
}

/// Plan/apply skills symlinks across Claude homes and vendor CLI homes (`scripts/seat_config.py`, `41ea2f5faf81`).
pub fn sync_skills_homes(
    claude_homes: &[(String, PathBuf)], aside: &std::collections::BTreeMap<PathBuf, (String, String, Vec<String>)>,
    vendor_words: &[String], user_home: &Path, hub: &Path, apply: bool,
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
                let tgt = fs::read_link(&leaf).map(|t| if t.is_absolute() { t } else { real.join(t) }).ok();
                if tgt.as_deref().and_then(|t| fs::canonicalize(t).ok()).as_deref() == Some(hub_real.as_path()) {
                    lines.push(format!("  {label}: skills ok"));
                } else {
                    lines.push(format!("  {label}: skills relink"));
                    if apply {
                        fs::remove_file(&leaf).map_err(|e| Error::unreadable(format!("cannot unlink {}: {e}", leaf.display())))?;
                        std::os::unix::fs::symlink(hub, &leaf).map_err(|e| Error::unreadable(format!("cannot relink {}: {e}", leaf.display())))?;
                    }
                }
            }
            Ok(_) => lines.push(format!("  {label}: skills conflict (left untouched)")),
            Err(err) => return Err(Error::unreadable(format!("cannot examine {}: {err}", leaf.display()))),
        }
    }
    Ok(lines)
}

// --------------------------------------------------------------------------- the skills census (gen 1's `fleet skills [dupes]`)

/// The setting naming every Claude config home fleet manages, proxy seat homes included: the homes whose `rules/` a byte
/// copy of the operator's rules can hide in (gen3 seatconfig.py `RULES_HOMES_KEY`, ops.py:570).
pub const RULES_HOMES_KEY: &str = "door.hook_homes";
/// Why a byte copy is flagged: the census line names it and the cure (gen3 seatconfig.py `RULES_COPY`).
const RULES_COPY: &str = "byte copy of {src}: the operator's rules load twice every session (fleet/684); move it to ~/.trash and symlink it to {src}, as the other seat homes do";

/// The census's hygiene flags: `(path, why)` (gen3 `bad`).
pub type Flags = Vec<(String, String)>;

/// One skill directory a census home lists (gen3 seatconfig.py `census`'s dict).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub name: String,
    pub home: PathBuf,
    pub real: String,
    pub hash: Option<String>,
    pub has_manifest: bool,
}

/// gen3 `_sha`: the first 12 hex digits of the file's sha256, None when it will not read.
fn sha12(path: &Path) -> Option<String> {
    // gen3 `_sha` answers None on OSError: an unreadable SKILL.md prints hash None ([None], DIVERGED) and a rules file that
    // will not read is no copy, so the census reads on and the gap shows.
    // fail-open-allow: gen3 _sha answers None on OSError; the None is printed, never a silent pass
    fs::read(path).ok().map(|b| fleetd_infra::crypto::sha256_hex(&b)[..12].to_owned())
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn link_text(path: &Path) -> String {
    fs::read_link(path).map(|t| t.display().to_string()).unwrap_or_default()
}

/// [`glob`] in Python's `sorted(glob.glob(..))` order: by the whole string, so `fleet-x/skills` sorts before `fleet/skills`
/// as gen3 lists them (a path's component order would put it after).
fn glob_sorted(pattern: &str) -> Vec<PathBuf> {
    let mut out = glob(pattern);
    out.sort_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    out
}

/// gen 1's skill homes (gen3 `census_homes`): `~/.claude/skills` and every `~/.claude-homes/*/skills`, deduped on real path
/// (the first spelling kept), and the broken ones as `(path, why)`.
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

/// gen3 `rules_copies`: `(path, why)` for each regular file under a home's `rules/` whose bytes are `~/.claude/CLAUDE.md`'s. A
/// symlink to that file is read once; a copy is read again beside it, so every session pays the operator's rules twice. The
/// homes are the `door.hook_homes` patterns, `{fleet_home}` and `~` spelled, proxy seat homes kept.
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

/// gen3 `census`: every skill directory the homes list, name order within each home, and the hygiene flags; `rules`,
/// (patterns, fleet home), adds each `rules/` byte copy of the operator's rules file. A home that will not list is an error,
/// as gen3's `os.listdir` raised.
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

/// gen3 `dupes`: names held at more than one real path, and contents held under more than one name.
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

/// gen 1's bare `fleet skills` lines (gen3 `census_lines`): one line per real path, by name.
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

/// gen 1's `fleet skills dupes` lines (gen3 `dupes_lines`).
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
    let why: String = one_line(&row.why).chars().take(160).collect();
    format!("  {:<10} {:<40} {why}", row.action, row.seat)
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

/// The document a launch render merges into (gen3 `seathooks._read`, fleetd/seathooks.py:182-197):
/// an absent file reads `{}`, and a file that will not read, is not JSON, is not an object, or whose
/// `hooks` is not an object is REFUSED — the launch fails closed and the file is left exactly as it
/// is. Every key the file already holds is kept; the render sets only the keys it owns
/// (`seathooks.ensure`, :267-303, writes `dict(doc, hooks=block)` back over the held document).
fn launch_settings_doc(path: &Path) -> Result<serde_json::Map<String, Value>, Error> {
    let Some(bytes) = crate::wake::read::read_regular(path).map_err(Error::unreadable)? else {
        return Ok(serde_json::Map::new());
    };
    let doc = fleetd_infra::json::decode::<Value>(&bytes).map_err(|e| {
        Error::refused(format!("{} is not JSON ({e}): its settings are left as they are", path.display()))
    })?;
    let Value::Object(map) = doc else {
        return Err(Error::refused(format!("{} is not a JSON object", path.display())));
    };
    if map.get("hooks").is_some_and(|h| !h.is_object()) {
        return Err(Error::refused(format!("{} is not a settings object with a hooks object", path.display())));
    }
    Ok(map)
}

/// Launch-time hook render (`for_seat` / `for_vendor`), ungated by bulk skip so unarchive -> resume restores.
pub fn render_for_launch(record: &serde_json::Map<String, Value>, global_dir: &Path) -> Result<RenderRow, Error> {
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    let is_claude = matches!(harness, crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY | "claude");
    let (target, cur_why, ren_why) = if harness == crate::recipe::VENDOR_CLI {
        let is_agy = record.get("cli").and_then(Value::as_str) == Some("agy")
            || crate::recipe::family_of(record).is_some_and(|f| f.hooks == Some("gemini-hooks"));
        if is_agy {
            let settings = crate::duty::hook_settings(global_dir);
            let p = record.get("hooks_file").and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from)
                .or_else(|| settings.get(crate::seathooks::AGY_FILE_KEY).and_then(Value::as_str).filter(|s| !s.is_empty()).map(PathBuf::from))
                .ok_or_else(|| Error::refused(format!("{} has no agy= word: agy's hooks file is unnamed", crate::seathooks::AGY_FILE_KEY)))?;
            let wrote = crate::seathooks::ensure_agy(&p, &settings).map_err(Error::unreadable)?;
            let (action, why) = if wrote {
                ("rendered", "its CLI's hooks file was rendered")
            } else {
                ("current", "its CLI's hooks file is current")
            };
            return Ok(RenderRow { seat, action: action.into(), state: None, why: why.into() });
        }
        let p = if let Some(f) = record.get("hooks_file").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            PathBuf::from(f)
        } else {
            return Ok(RenderRow { seat, action: "skip".into(), state: Some("no hooks file".into()), why: "its CLI has no hooks file fleet renders".into() });
        };
        (p, "its CLI's hooks file is current", "its CLI's hooks file was rendered")
    } else if is_claude {
        let Some(cdir) = record.get("config_home").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return Err(Error::refused(format!("{seat} names no config_home")));
        };
        (Path::new(cdir).join("settings.json"), "its settings file was already so", "its settings file was rendered")
    } else {
        let h = if harness.is_empty() { "none" } else { harness };
        return Ok(RenderRow { seat, action: "skip".into(), state: Some("no hooks file".into()), why: format!("its harness ({h}) has no settings file fleet renders hooks into") });
    };
    // MERGE, never replace: the held document keeps every key it has (gen3 `seathooks.ensure`
    // writes the held doc back with only the fleet-owned keys set). A file the render cannot read
    // as a settings object is refused above, before anything is written.
    let mut doc = launch_settings_doc(&target)?;
    let held = doc.clone();
    // A bad or unreadable seats.claude_attribution must never refuse a launch (a seat that cannot start is an arrest,
    // a missing attribution only a visible trailer the land rung refuses): the seed is skipped and the launch goes on.
    if is_claude && !doc.contains_key("attribution") {
        if let Ok(settings) = crate::duty::read_settings_map(global_dir) {
            let _ = crate::seathooks::seed_claude_attribution(&mut doc, &settings);
        }
    }
    doc.insert("fleet_hooks".to_owned(), Value::Bool(true));
    doc.insert("seat".to_owned(), Value::String(seat.clone()));
    if doc == held {
        return Ok(RenderRow { seat, action: "current".into(), state: None, why: cur_why.into() });
    }
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(doc)).map_err(|e| Error::unreadable(e.to_string()))?;
    bytes.push(b'\n');
    if let Some(p) = target.parent() { fs::create_dir_all(p).map_err(|e| Error::unreadable(e.to_string()))?; }
    fleetd_infra::fs::replace_atomic(&target, &bytes, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| Error::unreadable(e.to_string()))?;
    Ok(RenderRow { seat, action: "rendered".into(), state: None, why: ren_why.into() })
}

pub fn render_seat(record: &serde_json::Map<String, Value>, global_dir: &Path, verdict: Option<(&str, Option<&str>)>) -> Result<RenderRow, Error> {
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
    if let Some((state, why)) = set_aside_of(global_dir, &seat, verdict) {
        return Ok(RenderRow { seat, action: "skip".into(), why: named_skip(&state, Some(&why)), state: Some(state) });
    }
    render_for_launch(record, global_dir)
}

/// The proxy renderer a duty wires in (gen3 `proxyrerender.rerender` calls `proxyconfig.plan`/`ensure`,
/// fleetd/seats/proxyrerender.py:34-80): it renders `<seat dir>/config.yaml` from today's settings and
/// carries every key the file holds. Gen5's renderer is `fleetd_store::proxyconfig::ensure`, bound as
/// `SeatsDuty::proxy_ensure` by the front; this module never writes a config.yaml itself.
pub type ProxyRenderer<'a> =
    &'a (dyn Fn(&serde_json::Map<String, Value>) -> Result<PathBuf, String> + Send + Sync);

/// The http1 drop-in half of the re-render (gen3 `fleetd/seats/http1dropin.py`, task/12050; the re-render that calls it
/// is `fleetd/seats/proxyrerender.py` `rerender`): `proxy.http1_families` names the families whose proxy credential
/// renders HTTP/1.1-off, and each named family's proxy unit gets `Environment=GODEBUG=http2client=0` in
/// `~/.config/systemd/user/morph-proxy@<seat>.service.d/http1.conf` (gen3 `http1dropin.directory`/`_render`). The setting
/// is the single source: a family taken out of it has its drop-in taken away (gen3 `http1dropin.remove`), and the
/// setting resolves the way every other reader resolves it — the shipped default under the host's file (gen3's
/// `_words` reads `home.setting`, not the raw mapping).
fn http1_dropin(seat: &str, record: &serde_json::Map<String, Value>, global_dir: &Path) -> Result<Option<String>, String> {
    let settings = crate::duty::start_settings_map(global_dir)?;
    let names: Vec<String> = settings
        .get("proxy.http1_families")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    // gen3 `http1dropin.wanted` over `proxyconfig.families(record)`: a listed name that is a substring of one of the
    // seat's families wants the drop-in.
    let family = crate::duty::start_env::families(record);
    // The check that guards the removal below, as gen3 does: `http1dropin.plan` reaches its removing state
    // ("changed") only when `wanted` is decided — a record that names no family is "unknown-family"
    // ("undecidable", proxyrerender.py "http1 drop-in undecidable (no family on the record)"), and its drop-in is
    // neither written nor taken away. So a family-less record leaves any drop-in untouched.
    if family.is_empty() {
        return Ok(None);
    }
    let wanted = names.iter().any(|name| family.iter().any(|f| f.contains(name.as_str())));
    let home = std::env::var("HOME").map_err(|_| "HOME is unset, so the drop-in directory cannot be placed".to_owned())?;
    let dir = Path::new(&home).join(".config").join("systemd").join("user").join(format!("morph-proxy@{seat}.service.d"));
    let path = dir.join("http1.conf");
    if wanted {
        let text = "[Service]\n# Rendered from proxy.http1_families by `fleet seat rerender`. Do not hand-edit:\n# a family taken out of that setting has this file removed.\nEnvironment=GODEBUG=http2client=0\n";
        let mut builder = DirBuilder::new();
        builder.recursive(true).mode(0o755);
        builder.create(&dir).map_err(|e| format!("the drop-in directory {} would not be made: {e}", dir.display()))?;
        fs::write(&path, text).map_err(|e| format!("the drop-in {} would not be written: {e}", path.display()))?;
        return Ok(Some("http1 drop-in written".to_owned()));
    }
    match fs::remove_file(&path) {
        Ok(()) => Ok(Some("http1 drop-in removed".to_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("the drop-in {} would not be removed: {e}", path.display())),
    }
}

pub fn rerender_proxy(
    record: &serde_json::Map<String, Value>,
    global_dir: &Path,
    apply: bool,
    verdict: Option<(&str, Option<&str>)>,
    ensure: Option<ProxyRenderer<'_>>,
) -> Result<RenderRow, Error> {
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    if harness != crate::recipe::CLAUDE_PROXY {
        return Ok(RenderRow { seat, action: "skip".into(), state: None, why: format!("not a proxy seat ({})", if harness.is_empty() { "no harness" } else { harness }) });
    }
    if crate::proxy::external(record) {
        return Ok(RenderRow { seat, action: "skip".into(), state: None, why: "its proxy is run outside fleet: fleet renders none of its config".into() });
    }
    if let Some((state, why)) = set_aside_of(global_dir, &seat, verdict) {
        let said = one_line(&why);
        return Ok(RenderRow { seat, action: "skip".into(), why: format!("set aside ({state}): {}", if said.is_empty() { &state } else { &said }), state: Some(state) });
    }
    let Some(render) = ensure else {
        // No renderer wired: the honest answer is a refusal that writes NOTHING. The old stub wrote
        // `seat:`/`model:` over the real config.yaml — a silent clobber of every key the renderer owns.
        return Ok(RenderRow { seat, action: "refused".into(), state: None,
            why: "no proxy renderer is wired on this duty; its config.yaml is left as it is".into() });
    };
    if !apply {
        // gen3's plan half (`proxyconfig.plan`, proxyrerender.py:34) is not ported; a plan that cannot
        // read the desired text must not claim one, and it writes nothing either way.
        return Ok(RenderRow { seat, action: "refused".into(), state: None,
            why: "a plan needs proxyconfig.plan, which is not ported; --apply renders through the wired renderer".into() });
    }
    let dir = match record.get("directory").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => match crate::record::seat_dir(&global_dir.join("seats"), &seat) {
            Ok(dir) => dir,
            Err(err) => return Ok(RenderRow { seat, action: "refused".into(), state: None, why: err.to_string() }),
        },
    };
    let cfg = dir.join("config.yaml");
    let before = crate::wake::read::read_regular(&cfg).ok().flatten();
    match render(record) {
        Ok(_) => {
            // gen3 `proxyconfig.render` owns the seat's `notary` block (`_notary`, proxyconfig.py:697-714):
            // a seat named in `"notary.seats"` renders it, any other seat's render drops it. gen5's wired
            // renderer (fleetd-store) predates the block, so the gate rides the re-render here.
            let settings = crate::duty::read_settings_map(global_dir).unwrap_or_default();
            let after = match gate_notary(&cfg, &seat, &dir, global_dir, &settings) {
                Ok(Some(bytes)) => Some(bytes),
                Ok(None) => crate::wake::read::read_regular(&cfg).ok().flatten(),
                Err(err) => return Ok(RenderRow { seat: seat.clone(), action: "failed".into(), state: None, why: format!("notary gate: {err}") }),
            };
            let action = if before == after { "current" } else { "rendered" };
            let mut why = format!("proxy config {action}");
            match http1_dropin(&seat, record, global_dir) {
                Ok(Some(note)) => why.push_str(&format!("; {note}")),
                Ok(None) => {}
                Err(why_dropin) => return Ok(RenderRow { seat, action: "failed".into(), state: None, why: format!("http1 drop-in failed: {why_dropin}") }),
            }
            Ok(RenderRow { seat, action: action.into(), state: None, why })
        }
        Err(err) => Ok(RenderRow { seat, action: "failed".into(), state: None, why: format!("render failed: {err}") }),
    }
}

/// gen3 `proxyconfig._notary` (fleetd/seats/proxyconfig.py:697-714), read through the host settings
/// (`<global>/settings.json`, the way `crate::duty::read_settings_map` reads them): the seat's `notary`
/// block's YAML text, or None — the seat is not named in `"notary.seats"`, `"notary.core"` names nothing,
/// or `<dir>/notary/box-key.json` is not made yet. A seat out of the list, or one whose box key fleet
/// has not made, renders no block: gen3's `_notary` answers None and `render` omits the key.
fn notary_block(seat: &str, dir: &Path, fleet_home: &Path, settings: &serde_json::Map<String, Value>) -> Option<String> {
    let named = match settings.get("notary.seats") {
        Some(Value::Array(words)) => words.iter().filter_map(Value::as_str).any(|w| w == seat),
        Some(Value::String(words)) => words.split_whitespace().any(|w| w == seat),
        _ => false,
    };
    if !named { return None; }
    let own = dir.join("notary");
    let key = own.join("box-key.json");
    let core = notary_home_path(settings.get("notary.core").and_then(Value::as_str).unwrap_or(""), fleet_home);
    if core.is_empty() || !key.is_file() { return None; }
    // gen3's `int(_setting(home, "notary.sign_interval_s"))` reads the shipped default (60,
    // fleetd/defaults.d/notary.json) when the file holds none.
    let seconds = settings.get("notary.sign_interval_s").and_then(Value::as_i64).unwrap_or(60);
    let mut out = format!("notary:\n  enabled: true\n  core: {}\n  log: {}\n  key: {}\n  box: {}\n  sign-interval-seconds: {seconds}\n",
        yaml_str(&Path::new(&core).join("notary.py").to_string_lossy()), yaml_str(&own.join("notary.jsonl").to_string_lossy()),
        yaml_str(&key.to_string_lossy()), yaml_str(seat));
    let fabc = notary_home_path(settings.get("notary.fabc").and_then(Value::as_str).unwrap_or(""), fleet_home);
    let client_root = own.join("fabd-client");
    if !fabc.is_empty() && client_root.join("fabd-client.json").is_file() {
        let client_root_s = client_root.to_string_lossy();
        out.push_str("  witness-command:\n");
        for word in [fabc.as_str(), "witness", "put", "--client-root", client_root_s.as_ref()] {
            out.push_str(&format!("    - {}\n", yaml_str(word)));
        }
    }
    Some(out)
}

/// gen3 `proxyconfig._home_path` (proxyconfig.py:692-694): `{fleet_home}` is the fleet home, `~` the user's.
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

/// A YAML double-quoted scalar for a path (gen3 `yaml.safe_dump` quotes what carries spaces).
fn yaml_str(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// gen3 `proxyconfig.render`'s ownership of the top-level `notary:` key (NOTARY_KEY, proxyconfig.py:96,
/// in the render's `owned` set): the render holds the block the seat is entitled to and drops any other.
/// `Ok(Some(bytes))` says the file was rewritten; `Ok(None)` says it already held what the gate wants.
fn gate_notary(cfg: &Path, seat: &str, dir: &Path, global_dir: &Path, settings: &serde_json::Map<String, Value>) -> Result<Option<Vec<u8>>, String> {
    // Fail-closed, as every other read of the seat's files here: a link, a FIFO or a non-UTF-8 config is an error, never
    // an empty config the gate would then write back.
    let bytes = fleetd_infra::fs::read_regular(cfg).map_err(|err| format!("{} will not read: {err}", cfg.display()))?;
    let text = String::from_utf8(bytes).map_err(|err| format!("{} is not UTF-8: {err}", cfg.display()))?;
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
    if gated == text { return Ok(None); }
    // One rename, the file's own mode kept: the proxy never reads a half-written config.yaml.
    let mode = fs::symlink_metadata(cfg).map(|m| std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o777)
        .map_err(|err| format!("{} will not stat: {err}", cfg.display()))?;
    fleetd_infra::fs::replace_atomic(cfg, gated.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode })
        .map_err(|err| format!("{} will not take the notary gate: {err}", cfg.display()))?;
    Ok(Some(gated.into_bytes()))
}

/// Gen3 `seatwake._follow_proxies` (seatwake.py:414) reads `proxy.rerender_follow_retry_s`
/// (seats.json, type int, default 3600): Seconds a refused or failed follow waits before the seat
/// is tried again.
pub const PROXY_FOLLOW_RETRY_KEY: &str = "proxy.rerender_follow_retry_s";
/// The shipped default (fleetd/defaults.d/seats.json).
const PROXY_FOLLOW_RETRY_DEFAULT_S: f64 = 3600.0;
/// Gen3 `proxyrerender.RERENDER_FAILED` (proxyrerender.py:9): the acts that latch the seat.
pub(crate) const RERENDER_FAILED: [&str; 3] = ["unknown", "refused", "failed"];

/// `float(self.setting("proxy.rerender_follow_retry_s"))`, the estate's settings.json over the catalog default.
fn proxy_follow_retry_s(global_dir: &Path) -> f64 {
    crate::duty::read_settings_map(global_dir)
        .ok().and_then(|map| map.get(PROXY_FOLLOW_RETRY_KEY).and_then(Value::as_f64))
        .filter(|v| v.is_finite())
        .unwrap_or(PROXY_FOLLOW_RETRY_DEFAULT_S)
}

#[derive(Debug, Default)]
pub struct ProxyFollowLatch {
    aside: std::collections::BTreeMap<String, String>,
    /// Gen3 `proxy_refused`: seat -> (earliest retry, the refusal's reason).
    refused: std::collections::BTreeMap<String, (f64, String)>,
    /// seat → the epoch this seat's render was last read owed and acted on (gen3 `proxy_owed`,
    /// `bones/seatwake.py:179`): the follow's spread counts from here, so a settings flip spreads its
    /// re-renders the way a release flip does instead of firing every proxy together.
    owed: std::collections::BTreeMap<String, f64>,
}

/// This proxy's stable share of the spread, in [0, 1] (`seats/wallhold.py:76-79` `follow_share`): the
/// first 8 hex digits of the sha256 of the config file's realpath, over 0xffffffff — the same hash the
/// fronts' unit is named by, so a seat's share is stable for its whole life.
pub(crate) fn follow_share(route: &Path) -> f64 {
    let real = fs::canonicalize(route).unwrap_or_else(|_| route.to_path_buf());
    let hex = fleetd_infra::crypto::sha256_hex(real.to_string_lossy().as_bytes());
    u32::from_str_radix(&hex[..8], 16).map(|v| v as f64 / u32::MAX as f64).unwrap_or(0.0)
}

impl ProxyFollowLatch {
    pub fn step(&mut self, record: &serde_json::Map<String, Value>, global_dir: &Path, ensure: Option<ProxyRenderer<'_>>, verdict: Option<(&str, Option<&str>)>) -> Result<(RenderRow, bool), Error> {
        let seat = record.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
        // THE SPREAD (gen3 `bones/seatwake.py` `_proxy_ready`, 474-480): no proxy re-renders before the
        // epoch its render was last read owed plus its own stable share of
        // `proxy.freeze_front_follow_spread_s` — `due = first + spread_s * follow_share(key)` — and the
        // deferral is unlogged, emitted never, with the owed stamp kept. gen3 asks the gate only once a
        // plan moves; gen5 has no plan port (`rerender_proxy` renders directly), so the gate guards every
        // seat whose follow would act, before any write.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0);
        // seatwake.py:419-423, ahead of the spread: inside the retry window the seat is not tried again;
        // the pass only reports "refused; retried at <stamp>: <why>" and emits nothing new.
        if let Some((until, why)) = self.refused.get(&seat) {
            if now < *until {
                let said = format!("refused; retried at {until:.0}: {why}");
                return Ok((RenderRow { seat, action: "refused".into(), state: None, why: said }, false));
            }
        }
        let gated = record.get("harness").and_then(Value::as_str) == Some(crate::recipe::CLAUDE_PROXY)
            && !crate::proxy::external(record)
            && ensure.is_some()
            && set_aside_of(global_dir, &seat, verdict).is_none();
        if gated {
            let dir = match record.get("directory").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                Some(dir) => PathBuf::from(dir),
                None => crate::record::seat_dir(&global_dir.join("seats"), &seat).unwrap_or_else(|_| global_dir.join("seats").join(&seat)),
            };
            let spread = crate::duty::read_settings_map(global_dir).ok()
                .and_then(|m| m.get("proxy.freeze_front_follow_spread_s").and_then(Value::as_f64))
                .unwrap_or(600.0);
            if let Some(&first) = self.owed.get(&seat) {
                let due = first + spread * follow_share(&dir.join("config.yaml"));
                if now < due {
                    return Ok((RenderRow { seat, action: "deferred".into(), state: None,
                        why: format!("its share of proxy.freeze_front_follow_spread_s runs to {}", fleetd_infra::time::epoch_ts_f64(due)) }, false));
                }
            }
        }
        let row = rerender_proxy(record, global_dir, true, verdict, ensure)?;
        // seatwake.py:437: a refused or failed act latches the seat for proxy.rerender_follow_retry_s;
        // any other act clears the latch.
        if RERENDER_FAILED.contains(&row.action.as_str()) {
            self.refused.insert(row.seat.clone(), (now + proxy_follow_retry_s(global_dir), row.why.clone()));
        } else {
            self.refused.remove(&row.seat);
        }
        if gated {
            // gen3 `seatwake.py:439-440`: any action but the deferral clears the owed read; this pass's
            // act stamps the seat for the next pass's share of the spread.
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

// -----------------------------------------------------------------------------------------------
// Idle compaction off for leads: gen3 `fleetd/seats/idlecompact.py`.
// -----------------------------------------------------------------------------------------------

/// The roles whose config home renders `idleCompaction: false` (`idlecompact.py:16` `KEY`).
pub const IDLE_COMPACTION_KEY: &str = "seat.idle_compaction_off_roles";
/// The Claude Code settings field (`idlecompact.py:17` `FIELD`).
pub const IDLE_COMPACTION_FIELD: &str = "idleCompaction";

/// The seat's role for this render (`idlecompact.role_of`, `idlecompact.py:21-36`): `lead` when its record says so
/// or it is its project's authored lead (`lead_of`, the project's lead seat when one is authored), else its
/// record's role case-folded, else `worker`.
pub fn idle_compaction_role(record: &serde_json::Map<String, Value>, lead_of: Option<&str>) -> String {
    let role = record.get("role").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    if role == "lead" {
        return role;
    }
    let seat = record.get("seat").and_then(Value::as_str).unwrap_or("");
    let has_project = record.get("project").and_then(Value::as_str).is_some_and(|p| !p.is_empty());
    if has_project && !seat.is_empty() && lead_of.is_some_and(|lead| lead.to_lowercase() == seat.to_lowercase()) {
        return "lead".to_owned();
    }
    if role.is_empty() { "worker".to_owned() } else { role }
}

/// Write `idleCompaction: false` into the seat home's `settings.json` when its role is in `roles`
/// (`idlecompact.apply`, `idlecompact.py:39-68`); the path written (or that would be, `write` false), else None:
/// another harness, no config home, a role outside the setting, already off, a symlinked file, or a file that
/// is not a JSON object (left exactly as it is). The render only ever turns the key OFF.
pub fn apply_idle_compaction(
    record: &serde_json::Map<String, Value>,
    roles: &[String],
    lead_of: Option<&str>,
    write: bool,
) -> Result<Option<PathBuf>, Error> {
    let harness = record.get("harness").and_then(Value::as_str).unwrap_or("");
    if harness != crate::recipe::CLAUDE_NATIVE && harness != crate::recipe::CLAUDE_PROXY {
        return Ok(None);
    }
    let Some(config_home) = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
        return Ok(None);
    };
    let wanted: std::collections::BTreeSet<String> = roles.iter().map(|w| w.trim().to_lowercase()).collect();
    if !wanted.contains(&idle_compaction_role(record, lead_of)) {
        return Ok(None);
    }
    let path = Path::new(config_home).join("settings.json");
    if path.symlink_metadata().is_ok_and(|m| m.file_type().is_symlink()) {
        return Ok(None);
    }
    // A file not ours to parse (unreadable, not JSON, not an object) is left exactly as it is: no answer.
    let mut document = match fleetd_infra::fs::read_regular(&path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => serde_json::Map::new(),
        Err(_) => return Ok(None),
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) { Ok(Value::Object(map)) => map, _ => return Ok(None) },
    };
    if document.get(IDLE_COMPACTION_FIELD) == Some(&Value::Bool(false)) {
        return Ok(None);
    }
    if write {
        document.insert(IDLE_COMPACTION_FIELD.to_owned(), Value::Bool(false));
        let mode = fs::metadata(&path).map(|m| m.mode() & 0o7777).unwrap_or(0o600);
        let body = serde_json::to_vec_pretty(&Value::Object(document)).map_err(|e| Error::unreadable(e.to_string()))?;
        fs::create_dir_all(Path::new(config_home)).map_err(|e| Error::unreadable(format!("{config_home}: {e}")))?;
        fleetd_infra::fs::replace_atomic(&path, &[body, b"\n".to_vec()].concat(), fleetd_infra::fs::ReplaceOptions { mode })
            .map_err(|e| Error::unreadable(format!("{}: {e}", path.display())))?;
    }
    Ok(Some(path))
}

/// The compaction words a proxy start sheds from its process env, which Claude Code ALSO reads from the seat home's
/// `settings.json` `env` (gen3 fleetd/seatconfig.py `COMPACTION_WORDS`): a start that shed one from its env alone left
/// the file still setting it.
pub const COMPACTION_WORDS: [&str; 1] = [crate::recipe::PCT_ENV];

/// Remove from a claude-proxy seat home's `settings.json` `env` every [`COMPACTION_WORDS`] name this start does NOT carry
/// (gen3 fleetd/seatconfig.py `retire_compaction_words`, called after the start is built by verbs.py `_launch` and
/// `fleet launch`); the names removed (or that would be, `write` false).
///
/// WHY (gen3 task/3458, 11-15): the start sheds `CLAUDE_AUTOCOMPACT_PCT_OVERRIDE` from a proxy's process env so Claude
/// Code uses its own 0.85w arm, but the same word stayed in the home's settings file, which Claude Code reads beside the
/// env. Precompute read the env, placed its head start at 0.85w, and the seat compacted at 0.80w: 0 of 12 compactions
/// were precomputed. gen5 ported the shed (duty/start.rs) without this half (task/13732: a live proxy home still set 80).
///
/// A word `start_env` carries (a `seat.env` family word, laid over last) is intent and stays. Another harness, no config
/// home, a symlinked, non-regular, unreadable or malformed file, a non-object root or `env`, or nothing to remove is a
/// no-op: a file fleet cannot read is left exactly as a person last wrote it.
pub fn retire_compaction_words(
    record: &serde_json::Map<String, Value>,
    start_env: &std::collections::BTreeMap<String, String>,
    write: bool,
) -> Result<Vec<&'static str>, Error> {
    if record.get("harness").and_then(Value::as_str) != Some(crate::recipe::CLAUDE_PROXY) {
        return Ok(Vec::new());
    }
    let Some(config_home) = record.get("config_home").and_then(Value::as_str).filter(|h| !h.is_empty()) else {
        return Ok(Vec::new());
    };
    let path = Path::new(config_home).join("settings.json");
    // gen3 `os.path.isfile(path) and not os.path.islink(path)`: a regular file, never through a link.
    if !path.symlink_metadata().is_ok_and(|m| m.file_type().is_file()) {
        return Ok(Vec::new());
    }
    let Ok(bytes) = fleetd_infra::fs::read_regular(&path) else { return Ok(Vec::new()) };
    let Ok(Value::Object(mut document)) = serde_json::from_slice::<Value>(&bytes) else { return Ok(Vec::new()) };
    let Some(Value::Object(env)) = document.get_mut("env") else { return Ok(Vec::new()) };
    let retired: Vec<&'static str> = COMPACTION_WORDS.into_iter()
        .filter(|name| env.contains_key(*name) && start_env.get(*name).is_none_or(|v| v.is_empty()))
        .collect();
    if retired.is_empty() || !write {
        return Ok(retired);
    }
    for name in &retired {
        env.remove(*name);
    }
    let mode = fs::metadata(&path).map(|m| m.mode() & 0o7777).unwrap_or(0o600);
    let body = serde_json::to_vec_pretty(&Value::Object(document)).map_err(|e| Error::unreadable(e.to_string()))?;
    fleetd_infra::fs::replace_atomic(&path, &[body, b"\n".to_vec()].concat(), fleetd_infra::fs::ReplaceOptions { mode })
        .map_err(|e| Error::unreadable(format!("{}: {e}", path.display())))?;
    Ok(retired)
}

impl ProxyFollowLatch {
    /// The seats set aside from following their proxy.
    pub fn census(&self) -> fleetd_infra::heap::Reading {
        fleetd_infra::heap::Reading::new("seats.proxy_aside", "home.rs:ProxyFollowLatch::aside", "seats").of(self.aside.len(), &self.aside)
    }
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

    const STALE: &str = "{\"env\": {\"CLAUDE_AUTOCOMPACT_PCT_OVERRIDE\": \"80\", \"KEEP\": \"1\"}, \"model\": \"opus\"}";

    #[test]
    fn a_proxy_home_loses_the_word_its_start_shed_and_keeps_everything_else() {
        let dir = home("shed");
        fs::write(dir.join("settings.json"), STALE).unwrap();
        let rec = record(crate::recipe::CLAUDE_PROXY, &dir);
        assert_eq!(retire_compaction_words(&rec, &BTreeMap::new(), false).unwrap(), vec![PCT], "a dry ask names it");
        assert_eq!(fs::read_to_string(dir.join("settings.json")).unwrap(), STALE, "and writes nothing");
        assert_eq!(retire_compaction_words(&rec, &BTreeMap::new(), true).unwrap(), vec![PCT]);
        let doc: Value = serde_json::from_slice(&fs::read(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(doc, json!({"env": {"KEEP": "1"}, "model": "opus"}));
        assert!(retire_compaction_words(&rec, &BTreeMap::new(), true).unwrap().is_empty(), "nothing left to remove");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_carried_word_another_harness_a_link_or_an_unreadable_file_is_a_no_op() {
        let dir = home("noop");
        let path = dir.join("settings.json");
        fs::write(&path, STALE).unwrap();
        let proxy = record(crate::recipe::CLAUDE_PROXY, &dir);
        let carried = BTreeMap::from([(PCT.to_owned(), "80".to_owned())]);
        assert!(retire_compaction_words(&proxy, &carried, true).unwrap().is_empty(), "a word the start carries stays");
        // An empty carried value is no word (gen3 `not start_env.get(name)`).
        let empty = BTreeMap::from([(PCT.to_owned(), String::new())]);
        assert_eq!(retire_compaction_words(&proxy, &empty, false).unwrap(), vec![PCT]);
        assert!(retire_compaction_words(&record(crate::recipe::CLAUDE_NATIVE, &dir), &BTreeMap::new(), true).unwrap().is_empty());
        let mut homeless = proxy.clone();
        homeless.insert("config_home".into(), json!(""));
        assert!(retire_compaction_words(&homeless, &BTreeMap::new(), true).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), STALE);

        fs::rename(&path, dir.join("real.json")).unwrap();
        std::os::unix::fs::symlink(dir.join("real.json"), &path).unwrap();
        assert!(retire_compaction_words(&proxy, &BTreeMap::new(), true).unwrap().is_empty(), "a link is not fleet's to rewrite");
        assert_eq!(fs::read_to_string(dir.join("real.json")).unwrap(), STALE);
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_symlink());

        for body in ["{\"env\": {\"CLAUDE_AUTOCOMPACT_PCT_OVERRIDE\": \"80\"", "[\"CLAUDE_AUTOCOMPACT_PCT_OVERRIDE\"]", "{\"env\": \"CLAUDE_AUTOCOMPACT_PCT_OVERRIDE=80\"}"] {
            let _ = fs::remove_file(&path);
            fs::write(&path, body).unwrap();
            assert!(retire_compaction_words(&proxy, &BTreeMap::new(), true).unwrap().is_empty(), "{body}");
            assert_eq!(fs::read_to_string(&path).unwrap(), body, "left as a person wrote it");
        }
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(retire_compaction_words(&proxy, &BTreeMap::new(), true).unwrap().is_empty(), "a directory is no file");
        let _ = fs::remove_dir_all(&dir);
    }
}
