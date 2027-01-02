//! Whole-clone removal door (`fleet projects remove-clone`): it removes a standalone
//! git clone with the read-only `.git/hooks` the leak guard froze, and takes it out of the fleet registry and the guard
//! record.
//!
//! What it holds to:
//! * Proof is a remote that answers NOW (`git ls-remote`), never `refs/remotes/*`: such a ref says what a remote held at the
//!   last fetch. A commit on a local branch, tag, note, stash or HEAD that no answering remote reaches refuses.
//! * Everything else that would go with the folder (ignored files, commits only a reflog or a dropped remote branch still
//!   names, tags of its own, own hooks) is NAMED by the preview, with a code over that list. `--apply` wants that code, so a
//!   real run never takes more than a preview named. Preview and removal read with one function, [`look`].
//! * The folder is renamed aside first and looked at again there; any difference, and it goes back untouched.
//! * One row before and one after each removal, in `<global>/removed-clones.jsonl`.
//! * What does not read is never taken for "nothing there": it refuses.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use fleetd_infra::fs::{normalize_lexical, open_no_follow, read_regular, HeldDirectory};
use fleetd_infra::guardhooks::{self, VENUES};
use fleetd_store::registry_write::{non_hint_stderr, real_uid, standalone_git, unregister_clone, CloneRefusal, Unregistered};

use super::git::{Out, Repo};
use super::hooks;

/// The record of what went, beside the registry.
const RECORD: &str = "removed-clones.jsonl";

/// Every Git steering variable dropped before a look at the clone, so the caller's environment can never redirect a read.
#[rustfmt::skip]
const GIT_STEERING_ENV: [&str; 18] = [
    "GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM", "GIT_CEILING_DIRECTORIES", "GIT_NAMESPACE", "GIT_PREFIX", "GIT_CONFIG", "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM", "GIT_CONFIG_NOSYSTEM", "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GIT_ALTERNATE_REFS", "GIT_REPLACE_REF_BASE",
];

/// Who works on the project of this name at this folder, by the harness homes these patterns name: handed in by a caller that
/// knows the seats. None: nobody. A caller that cannot tell answers Err, and the clone stays.
pub type Used<'a> = &'a dyn Fn(&str, &Path, &[String]) -> Result<Option<String>, String>;

/// Roots and caller context for the removal door.
pub struct Context<'a> {
    pub estate: &'a Path,
    pub global: &'a Path,
    pub projection: &'a Path,
    pub authored: &'a Path,
    pub cwd: Option<&'a Path>,
    /// Who asks, for the record: the front's proved caller.
    pub by: &'a str,
    pub used: Used<'a>,
}

#[derive(Default)]
struct Args {
    target: String,
    apply: bool,
    stage_safe: bool,
    identity: Option<String>,
    /// The code of the preview whose named losses the caller accepts.
    losing: Option<String>,
}

/// The arguments after `remove-clone`; None asks for help. Leaving off `--apply` (or passing `--dry-run`) is a preview.
fn parse(words: &[String]) -> Result<Option<Args>, String> {
    let (mut args, mut dry_run, mut it) = (Args::default(), false, words.iter());
    while let Some(word) = it.next() {
        match word.as_str() {
            "-h" | "--help" => return Ok(None),
            "--apply" => args.apply = true,
            "--dry-run" => dry_run = true,
            "--stage-safe" => args.stage_safe = true,
            "--identity" if args.identity.is_none() => args.identity = Some(it.next().ok_or("--identity wants DEV:INO")?.clone()),
            "--losing" => args.losing = Some(it.next().filter(|s| !s.starts_with('-')).ok_or("--losing wants the code the preview printed")?.clone()),
            flag if flag.starts_with('-') => return Err(format!("{flag} is not a flag of remove-clone")),
            _ if !args.target.is_empty() => return Err("expected one clone path".into()),
            path => args.target = path.to_owned(),
        }
    }
    if args.apply && dry_run {
        return Err("--dry-run and --apply are mutually exclusive".into());
    }
    if args.stage_safe && args.losing.is_some() {
        return Err("--stage-safe never accepts --losing".into());
    }
    if args.identity.is_some() != (args.stage_safe && args.apply) {
        return Err("only --stage-safe --apply takes and requires --identity DEV:INO from the preview".into());
    }
    if args.target.trim().is_empty() {
        return Err("name one clone".into());
    }
    Ok(Some(args))
}

/// Entry point of `fleet projects remove-clone`: `(rc, stdout lines, stderr notes)`.
pub fn run(ctx: &Context<'_>, words: &[String]) -> (i32, Vec<String>, Vec<String>) {
    const PROG: &str = "fleet projects remove-clone";
    let usage = format!("usage: {PROG} PATH [--dry-run | --apply [--losing CODE] | --stage-safe [--apply --identity DEV:INO]]");
    match parse(words) {
        Ok(None) => (0, vec![usage], Vec::new()),
        Err(why) => (2, Vec::new(), vec![format!("{PROG}: {why} ({usage})")]),
        Ok(Some(args)) => match execute(ctx, &args) {
            Ok((rc, mut lines)) => {
                if !args.stage_safe {
                    lines[0].insert_str(0, &format!("{PROG}: "));
                }
                (rc, lines, Vec::new())
            }
            Err(why) if args.stage_safe => {
                let row = serde_json::json!({"verdict": "unread", "path": args.target, "reason": why.why, "reason_code": why.code.as_str()});
                (1, vec![row.to_string()], Vec::new())
            }
            Err(why) => (1, Vec::new(), vec![format!("{PROG}: REFUSED: {}", why.why)]),
        },
    }
}

/// The one fixed word of an unread answer: the STEP that failed, never a reading of its free text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reason {
    NotAClone,
    InUse,
    Unreadable,
    LendsObjects,
    DirtyWorktree,
    NoRemote,
    NoRemoteProof,
    ChangedSincePreview,
    Other,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Reason::NotAClone => "not_a_clone",
            Reason::InUse => "in_use",
            Reason::Unreadable => "unreadable",
            Reason::LendsObjects => "lends_objects",
            Reason::DirtyWorktree => "dirty_worktree",
            Reason::NoRemote => "no_remote",
            Reason::NoRemoteProof => "no_remote_proof",
            Reason::ChangedSincePreview => "changed_since_preview",
            Reason::Other => "other",
        }
    }
}

/// A refusal with the code of the step that stopped it. Free text alone: every step that does not name its own reads as
/// `other`, and nothing here ever turns an unread into a safe.
struct Refused {
    code: Reason,
    why: String,
}

impl Refused {
    fn of(code: Reason, why: String) -> Self {
        Self { code, why }
    }
    fn not_a_clone(why: String) -> Self {
        Self::of(Reason::NotAClone, why)
    }
    fn in_use(why: String) -> Self {
        Self::of(Reason::InUse, why)
    }
    fn unreadable(why: String) -> Self {
        Self::of(Reason::Unreadable, why)
    }
    fn lends_objects(why: String) -> Self {
        Self::of(Reason::LendsObjects, why)
    }
    fn dirty_worktree(why: String) -> Self {
        Self::of(Reason::DirtyWorktree, why)
    }
    fn no_remote_proof(why: String) -> Self {
        Self::of(Reason::NoRemoteProof, why)
    }
    fn changed_since_preview(why: String) -> Self {
        Self::of(Reason::ChangedSincePreview, why)
    }
}

impl From<String> for Refused {
    fn from(why: String) -> Self {
        Self::of(Reason::Other, why)
    }
}

impl From<&str> for Refused {
    fn from(why: &str) -> Self {
        Self::of(Reason::Other, why.to_owned())
    }
}

/// What one look at the folder found. The preview prints it; the removal compares it with a second look.
struct Look {
    bytes: u64,
    files: u64,
    /// What goes with the folder and is not proven to stand anywhere else, one line each.
    losses: Vec<String>,
    /// Which remotes answered, and so vouch for the commits.
    proof: Vec<String>,
}

impl Look {
    /// The code of the list of losses: the preview prints it, and `--apply` wants it back. None when nothing would be lost.
    fn code(&self) -> Option<String> {
        (!self.losses.is_empty()).then(|| digest(&self.losses))
    }
}

fn digest(lines: &[String]) -> String {
    fleetd_infra::crypto::sha256_hex(lines.join("\n").as_bytes())[..12].to_owned()
}

/// Look at the folder standing at `at`, which the registry and the guard record know as `known`. Changes nothing, and
/// refuses whatever no `--losing` can accept.
fn look(at: &Path, known: &Path, ctx: &Context<'_>, staging: bool) -> Result<Look, Refused> {
    let remnant = whole_clone(at, known, ctx).map_err(Refused::not_a_clone)?;
    not_in_use(at).map_err(Refused::in_use)?;
    let (bytes, files) = walk_whole(at).map_err(Refused::unreadable)?;
    lends_to_nobody(known, ctx).map_err(Refused::lends_objects)?;
    let (mut losses, mut proof) = (own_hooks(at, staging).map_err(Refused::unreadable)?, Vec::new());
    if !remnant {
        let mut sources = BTreeSet::new();
        let refs = clean_refs(at, staging, &mut sources).map_err(Refused::dirty_worktree)?;
        proof = commits_elsewhere(at, known, &refs, &mut losses)?;
        losses.extend(ignored_files(at, &sources).map_err(Refused::unreadable)?);
    }
    Ok(Look { bytes, files, losses, proof })
}

const TRASH: &str = ".fleet-trash";

/// The machine preview is never a deletion permit. A losing preview is distinct from an unread one, and
/// even a safe preview has to pass both looks again when the caller supplies the observed directory identity.
fn stage_row(real: &Path, identity: &str, seen: &Look, aside: Option<&Path>) -> (i32, Vec<String>) {
    let (rc, verdict) = if !seen.losses.is_empty() { (3, "loses") } else if aside.is_some() { (0, "staged") } else { (0, "safe") };
    let row = serde_json::json!({"verdict": verdict, "path": real, "identity": identity, "bytes": seen.bytes,
        "losses": seen.losses.len(), "aside": aside});
    (rc, vec![row.to_string()])
}

/// With `apply`, move aside and look again. Staging ends there, preserving the clone and its frozen hooks.
// writes: <clone> directory; asked fleet projects remove-clone --apply
fn execute(ctx: &Context<'_>, args: &Args) -> Result<(i32, Vec<String>), Refused> {
    let target = named_folder(&args.target, ctx.cwd).map_err(Refused::from)?;
    let meta = stat(&target).map_err(Refused::from)?.ok_or_else(|| Refused::from(format!("target {} is not there", target.display())))?;
    if meta.file_type().is_symlink() {
        return Err(Refused::from(format!("target {} is a symlink; name the real clone directory directly", target.display())));
    }
    if !meta.is_dir() {
        return Err(Refused::from(format!("target {} is not a directory", target.display())));
    }
    let real = fs::canonicalize(&target).map_err(|e| Refused::from(format!("target {} cannot be canonicalized: {e}", target.display())))?;
    let rules = Rules::read(ctx.global).map_err(|e| Refused::from(format!("a setting this door stands on does not read: {e}")))?;
    not_protected(&real, ctx, &rules).map_err(Refused::from)?;
    if meta.uid() != real_uid() {
        return Err(Refused::from(format!("target {} is not owned by the current user", real.display())));
    }
    let identity = format!("{}:{}", meta.dev(), meta.ino());
    if args.stage_safe {
        if target != real || real.iter().any(|part| part == TRASH) || real.to_str().is_none() {
            return Err(Refused::from("stage only a plain clone path outside the trash"));
        }
        if args.identity.as_ref().is_some_and(|wanted| wanted != &identity) {
            return Err(Refused::changed_since_preview("clone identity changed; preview again".into()));
        }
    }
    no_lease(&real, ctx.global).map_err(Refused::in_use)?;
    let used = |name: &str| (ctx.used)(name, &real, &rules.session_homes);
    let unregister = |at: &Path, write: bool| {
        unregister_clone(ctx.projection, ctx.authored, &real, at, &rules.land, &used, write, rules.lock_wait).map_err(|e| match e {
            CloneRefusal::NotAClone(reason) => Refused::not_a_clone(reason.to_string()),
            CloneRefusal::Registry(reason) => Refused::from(reason.to_string()),
        })
    };
    // Manual removal can clean up left-over hooks. A timer needs positive remote proof on both sides of the move.
    let inspect = |at: &Path| {
        let seen = look(at, &real, ctx, args.stage_safe)?;
        if args.stage_safe && seen.proof.is_empty() {
            return Err(Refused::no_remote_proof("no remote answered for this clone".to_owned()));
        }
        Ok(seen)
    };
    let mut gone = unregister(&real, false)?;
    let mut seen = inspect(&real)?;
    let guarded = guard_recorded(ctx.estate, &real).map_err(Refused::from)?;
    let code = seen.code();
    if args.stage_safe && (!args.apply || code.is_some()) {
        return Ok(stage_row(&real, &identity, &seen, None));
    }
    if !args.apply {
        let mut lines = receipt("dry-run", &real, &gone, guarded, &seen);
        lines.push(match code {
            Some(code) => format!("  copy out what you want to keep; to delete the clone and what is named above: --apply --losing {code}"),
            None => "  repeat with --apply to unregister and delete this clone".to_owned(),
        });
        return Ok((0, lines));
    }
    if let Some(code) = code.as_ref().filter(|code| args.losing.as_ref() != Some(code)) {
        let said = args.losing.as_ref().map(|c| format!(" (--losing {c} is the code of another list)")).unwrap_or_default();
        return Err(Refused::from(format!(
            "{} holds what is not proven to stand anywhere else{said}: {}. Copy out what you want to keep; to lose it all: --apply --losing {code}",
            real.display(),
            seen.losses.join("; ")
        )));
    }

    // Pin both parents for the move and any rollback. Neither direction replaces even an empty directory.
    let (parent, name, base) = HeldDirectory::open_parent_of(&real).map_err(|e| Refused::from(format!("cannot hold clone parent: {e}")))?;
    let trash;
    let (dest, aside) = if args.stage_safe {
        let date = fleetd_infra::time::UtcTimestamp::now().ok_or_else(|| Refused::from("cannot date the move"))?.format_utc_date();
        let root = base.join(TRASH);
        not_protected(&root, ctx, &rules).map_err(Refused::from)?;
        trash = match parent.create_fresh_dir_child(TRASH.as_ref(), 0o700) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => parent.open_dir_child(TRASH.as_ref()),
            other => other,
        }.map_err(|e| Refused::from(format!("cannot hold private trash: {e}")))?;
        let dir = trash.metadata().map_err(|e| Refused::from(format!("cannot inspect trash: {e}")))?;
        if dir.uid() != real_uid() || dir.mode() & 0o077 != 0 || dir.dev() != meta.dev() {
            return Err(Refused::from("trash must be private, owned by this user and on the clone's filesystem"));
        }
        (&trash, root.join(format!("{date}-{}-{}", meta.ino(), name.to_string_lossy())))
    } else {
        (&parent, aside_name(&real).map_err(Refused::from)?)
    };
    let leaf = aside.file_name().ok_or_else(|| Refused::from("missing custody name"))?;
    record(ctx, "started", &real, &aside, &gone, &seen, None).map_err(Refused::from)?;
    parent.rename_child_noreplace(&name, dest, leaf).map_err(|e| Refused::from(format!("cannot move {} aside: {e}; nothing changed", real.display())))?;
    let mut lifted = Vec::new();
    let ready = (|| {
        let now = stat(&aside).map_err(Refused::from)?.map(|m| (m.dev(), m.ino()));
        if now != Some((meta.dev(), meta.ino())) {
            return Err(Refused::changed_since_preview("another folder stood there than the one that was looked at".to_owned()));
        }
        seen = inspect(&aside)?;
        if seen.code() != code {
            return Err(Refused::changed_since_preview("what would be lost changed since the first look; preview again".to_owned()));
        }
        if args.stage_safe {
            no_lease(&real, ctx.global).map_err(Refused::in_use)?;
            if stat(&real).map_err(Refused::from)?.is_some() || stat(&aside).map_err(Refused::from)?.map(|m| (m.dev(), m.ino())) != now {
                return Err(Refused::changed_since_preview("the clone or its old name changed during custody".to_owned()));
            }
        } else {
            lift(&aside, &mut lifted).map_err(Refused::from)?;
        }
        guardhooks::unrecord(ctx.estate, &real).map_err(|e| Refused::from(format!("cannot remove the guard record: {e}")))?;
        unregister(&aside, true)
    })();
    // What goes wrong from here on is on the record too, and a record that does not write is said.
    let ended = |step: &str, why: String, gone: &Unregistered, seen: &Look| {
        let noted = record(ctx, step, &real, &aside, gone, seen, Some(&why));
        noted.err().map_or(why.clone(), |e| format!("{why} ({e})"))
    };
    match ready {
        Ok(rows) => gone = rows,
        Err(refused) => {
            put_back(&lifted);
            let end = match dest.rename_child_noreplace(leaf, &parent, &name) {
                Err(e) => format!("NOTHING was deleted, but the clone now stands at {} and did not go back: {e}", aside.display()),
                Ok(()) => match guarded.then(|| guardhooks::record(ctx.estate, &real)) {
                    Some(Err(e)) => format!("{} is back in place, but its guard record did not write: {e}", real.display()),
                    _ => format!("{} is back in place, nothing was deleted", real.display()),
                },
            };
            return Err(Refused::of(refused.code, ended("kept", format!("{}; {end}", refused.why), &gone, &seen)));
        }
    }
    if args.stage_safe {
        record(ctx, "staged", &real, &aside, &gone, &seen, None)
            .map_err(|e| Refused::from(format!("clone kept at {} but the final record failed: {e}", aside.display())))?;
        return Ok(stage_row(&real, &identity, &seen, Some(&aside)));
    }
    if let Err(e) = fs::remove_dir_all(&aside) {
        let why = format!(
            "the delete of {} stopped halfway: {e}. What is left stands at {}; its registry row and guard record are gone",
            real.display(),
            aside.display()
        );
        return Err(ended("half", why, &gone, &seen).into());
    }
    let mut lines = receipt("removed", &real, &gone, guarded, &seen);
    lines.extend(record(ctx, "removed", &real, &aside, &gone, &seen, None).err().map(|e| format!("  note: {e}")));
    Ok((0, lines))
}

fn receipt(mode: &str, real: &Path, gone: &Unregistered, guarded: bool, seen: &Look) -> Vec<String> {
    let (ends, lost) = if mode == "removed" { ("ended", "lost") } else { ("would end", "WOULD BE LOST") };
    let rows = if gone.rows.is_empty() { "none".to_owned() } else { gone.rows.join(", ") };
    let mut lines = vec![
        format!("{mode} {}", real.display()),
        format!("  registry: {rows} | guard record: {}", if guarded { "yes" } else { "none" }),
        format!("  size: {:.1} MB ({} bytes) in {} files", seen.bytes as f64 / 1e6, seen.bytes, seen.files),
    ];
    lines.extend(gone.scan_made.iter().map(|name| {
        format!("  registration {ends}: {name}, made by a scan of the disk; no session, team, seat, lease or land setting names it")
    }));
    lines.extend(seen.proof.iter().map(|p| format!("  commits stand at: {p}")));
    lines.extend(seen.losses.iter().map(|l| format!("  {lost}: {l}")));
    lines
}

/// The name the clone gets beside itself for its last moments.
fn aside_name(real: &Path) -> Result<PathBuf, String> {
    let name = real.file_name().ok_or("the target has no name")?.to_string_lossy();
    let aside = real.with_file_name(format!(".{name}.removing-{}-{}", std::process::id(), fleetd_infra::time::now_epoch() as u64));
    match stat(&aside)? {
        None => Ok(aside),
        Some(_) => Err(format!("{} is in the way; try again", aside.display())),
    }
}

/// One row of what is about to go, or went. A row that does not write stops a removal that has not begun.
fn record(ctx: &Context<'_>, step: &str, real: &Path, aside: &Path, gone: &Unregistered, seen: &Look, why: Option<&str>) -> Result<(), String> {
    let path = ctx.global.join(RECORD);
    let row = serde_json::json!({
        "at": fleetd_infra::time::now_epoch(), "step": step, "by": ctx.by, "path": real, "aside": aside, "bytes": seen.bytes,
        "files": seen.files, "registry": gone.rows, "scan_made": gone.scan_made, "commits_at": seen.proof, "lost": seen.losses, "why": why,
    });
    fleetd_release::append_jsonl_line(&path, &row).map_err(|e| format!("the record {} did not write: {e}", path.display()))
}

/// `path`'s own metadata, never through a link; None when nothing stands there.
fn stat(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(None),
        Err(e) => Err(format!("cannot stat {}: {e}", path.display())),
    }
}

/// What stands in `dir`, sorted; nothing when it is not there.
fn entries(dir: &Path) -> Result<Vec<PathBuf>, String> {
    if stat(dir)?.is_none() {
        return Ok(Vec::new());
    }
    let rows: io::Result<Vec<PathBuf>> = fs::read_dir(dir).and_then(|rows| rows.map(|row| Ok(row?.path())).collect());
    let mut rows = rows.map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    rows.sort();
    Ok(rows)
}

/// Every entry below `root`, never through a symlink.
fn each_entry(root: &Path, see: &mut dyn FnMut(&Path, &fs::Metadata) -> Result<(), String>) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for path in entries(&dir)? {
            let meta = stat(&path)?.ok_or_else(|| format!("{} went while it was looked at", path.display()))?;
            see(&path, &meta)?;
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

/// Whether `path` is `dir` or lies in it, also by another name of `dir`: ~/dev is /work/dev by a bind mount, and no
/// canonical path says so. Such a name shows the same folder.
fn within(path: &Path, dir: &Path) -> bool {
    let id = |p: &Path| fs::symlink_metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let own = id(dir);
    path.starts_with(dir) || own.is_some() && path.ancestors().any(|up| id(up) == own)
}

#[cfg(test)]
#[test]
fn another_name_of_the_folder_is_the_folder() {
    // A hard link stands in for a bind mount, which a test may not make.
    let root = std::env::temp_dir().join(format!("rc-within-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let (one, two) = (root.join("one"), root.join("two"));
    fs::write(&one, "").unwrap();
    fs::hard_link(&one, &two).unwrap();
    let same = within(&two, &one);
    fs::remove_dir_all(&root).unwrap();
    assert!(same);
}

/// A path word as a person writes it: `~` is their home.
fn at_home(raw: &str) -> Result<PathBuf, String> {
    match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let home = std::env::var("HOME").ok().filter(|h| !h.is_empty()).ok_or("HOME is not set; pass an absolute path")?;
            Ok(Path::new(&home).join(rest.trim_start_matches('/')))
        }
        _ => Ok(PathBuf::from(raw)),
    }
}

fn named_folder(raw: &str, cwd: Option<&Path>) -> Result<PathBuf, String> {
    if raw.contains('\0') {
        return Err("target path must be without NUL bytes".to_owned());
    }
    // `link/..` is another folder for the kernel than for a reader of the words, so neither is guessed.
    if Path::new(raw).components().any(|c| c == Component::ParentDir) {
        return Err(format!("target {raw} has '..' in it; name the clone without it"));
    }
    let path = at_home(raw)?;
    if path.is_absolute() {
        return Ok(normalize_lexical(&path));
    }
    let base = cwd.filter(|c| c.is_absolute()).ok_or("relative path needs an absolute working directory; pass an absolute path")?;
    Ok(normalize_lexical(&base.join(path)))
}

/// The settings the door reads.
struct Rules {
    /// Folders nobody deletes whole.
    kept: Vec<PathBuf>,
    /// The words of land.next.projects and land.next.on, `NAME` or `NAME=...`.
    land: Vec<String>,
    /// Where the harnesses keep their homes, one pattern each.
    session_homes: Vec<String>,
    lock_wait: Duration,
}

impl Rules {
    fn read(global: &Path) -> Result<Rules, String> {
        let settings = fleetd_store::SettingsDuty::new(global);
        let fold = settings.fold();
        let fleet = fold.get("fleet").ok_or("no fleet settings")?;
        let words = |key: &str| -> Result<Vec<String>, String> { serde_json::from_value(fleet.lookup_strict(key, None)?).map_err(|e| format!("{key}: {e}")) };
        Ok(Rules {
            kept: words("judge.whole_delete_roots")?.iter().map(|raw| at_home(raw)).collect::<Result<_, _>>()?,
            land: [words("land.next.projects")?, words("land.next.on")?].concat(),
            session_homes: words("door.hook_homes")?,
            lock_wait: Duration::from_secs(10),
        })
    }
}

fn not_protected(real: &Path, ctx: &Context<'_>, rules: &Rules) -> Result<(), String> {
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| normalize_lexical(p));
    if real.components().count() <= 2 {
        return Err(format!("refusing to remove system directory {}", real.display()));
    }
    let home = at_home("~").ok().map(|h| canon(&h));
    if real.parent().is_some_and(|p| p == Path::new("/home") || p == Path::new("/Users")) || home.is_some_and(|h| h.starts_with(real)) {
        return Err(format!("refusing to remove a home folder or what holds it ({})", real.display()));
    }
    if let Some(cwd) = ctx.cwd.map(canon).filter(|cwd| within(cwd, real)) {
        return Err(format!("refusing to remove {} while the caller's working directory ({}) is inside it", real.display(), cwd.display()));
    }
    let mut kept = vec![ctx.global.to_path_buf(), ctx.estate.to_path_buf(), fleetd_infra::fabhome::for_global(ctx.global)];
    kept.extend([ctx.global, ctx.estate].into_iter().filter(|p| p.ends_with("_global")).filter_map(Path::parent).map(Path::to_path_buf));
    kept.extend(rules.kept.iter().cloned());
    for keep in kept.iter().map(|p| canon(p)).filter(|keep| keep != Path::new("/")) {
        if real.starts_with(&keep) || keep.starts_with(real) {
            return Err(format!("target {} overlaps protected fleet/archive root {}", real.display(), keep.display()));
        }
    }
    Ok(())
}

fn no_lease(real: &Path, global: &Path) -> Result<(), String> {
    let leased = fleetd_infra::claimsbook::repositories(global).map_err(|e| format!("cannot read active worktree leases: {e}"))?;
    for repo in leased.into_iter().map(|p| fs::canonicalize(&p).unwrap_or(p)) {
        if real.starts_with(&repo) || within(&repo, real) {
            return Err(format!("target {} has a lease entry in the claimsbook ({})", real.display(), repo.display()));
        }
    }
    Ok(())
}

fn guard_recorded(estate: &Path, real: &Path) -> Result<bool, String> {
    let recorded = guardhooks::recorded(estate).map_err(|e| format!("cannot read estate guard record in {}: {e}", estate.display()))?;
    Ok(recorded.iter().any(|p| p == real || fs::canonicalize(p).ok().as_deref() == Some(real)))
}

/// Refuse what is no standalone clone with a repository of its own. Ok(true): the guard's hooks folder alone is left of one, by a
/// delete that stopped halfway.
fn whole_clone(at: &Path, known: &Path, ctx: &Context<'_>) -> Result<bool, String> {
    let dot_git = at.join(".git");
    let remnant = standalone_git(at).map_err(|e| format!("{}: {e}", known.display()))?;
    for part in ["hooks", "fab-hooks", "worktrees", "objects", "refs", "HEAD", "config"] {
        if stat(&dot_git.join(part))?.is_some_and(|m| m.file_type().is_symlink()) {
            return Err(format!("{} has a symlinked .git/{part}; refusing", known.display()));
        }
    }
    if remnant && !guard_recorded(ctx.estate, known)? && !guardhooks::armed(at).is_ok_and(|g| !g.is_empty()) {
        return Err(format!("{} holds only .git/hooks with no fleet guard hook and no estate guard record; refusing", known.display()));
    }
    if !entries(&dot_git.join("worktrees"))?.is_empty() {
        return Err(format!("{} has linked worktrees in .git/worktrees; remove them first", known.display()));
    }
    Ok(remnant)
}

#[cfg(target_os = "linux")]
fn child_of_ours(at: &Path) -> bool {
    // fail-open-allow: no answer is no child of ours, and then what it has open refuses at once
    let parent = fs::read_to_string(at.join("stat")).ok().and_then(|s| s.rsplit_once(") ")?.1.split(' ').nth(1)?.parse::<u32>().ok());
    parent == Some(std::process::id())
}

/// Refuse while somebody else's data is mounted in the folder (a recursive delete walks into it), and while a process stands in
/// it, runs a program from it or holds a file of it open. Another user's process does not read, and is not seen.
fn not_in_use(real: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        // fail-open-allow: it does not; the error is the refusal
        let mounts = fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("cannot read the mounts: {e}"))?;
        for at in mounts.lines().filter_map(|l| l.split(' ').nth(4)) {
            let at = at.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\");
            if within(Path::new(&at), real) {
                return Err(format!("{at} is a mount inside the clone; unmount it first"));
            }
        }
        for at in entries(Path::new("/proc"))? {
            let Some(pid) = at.file_name().and_then(|n| n.to_str()).filter(|n| n.bytes().all(|b| b.is_ascii_digit())) else { continue };
            let held = || {
                let mut links = vec![at.join("cwd"), at.join("root"), at.join("exe")];
                // fail-open-allow: another user's process, or one that ended
                links.extend(fs::read_dir(at.join("fd")).into_iter().flatten().flatten().map(|fd| fd.path()));
                links.iter().filter_map(|l| fs::read_link(l).ok()).find(|to| within(to, real))
            };
            let mut open = held();
            // A child of ours has copies of what we had open until its own program has started: it is looked at again, for 5 s.
            for _ in 0..500 {
                if open.is_none() || !child_of_ours(&at) { break; }
                std::thread::sleep(Duration::from_millis(10));
                open = held();
            }
            if let Some(to) = open {
                // fail-open-allow: the name only helps the reader; the refusal stands without it
                let comm = fs::read_to_string(at.join("comm")).unwrap_or_default();
                return Err(format!("process {pid} ({}) has {} open", comm.trim(), to.display()));
            }
        }
    }
    let _ = real;
    Ok(())
}

/// Walk the whole folder once: its bytes and files. Refuses another repository in it (its commits were not looked at), another
/// file system, and a folder the delete would stop at halfway.
fn walk_whole(real: &Path) -> Result<(u64, u64), String> {
    let dev = stat(real)?.map(|m| m.dev());
    let (own_git, mine) = (real.join(".git"), real_uid());
    let lifted = VENUES.map(|v| own_git.join(v));
    let (mut bytes, mut files) = (0u64, 0u64);
    each_entry(real, &mut |path, meta| {
        if path != own_git && path.file_name().is_some_and(|n| n == ".git") {
            return Err(format!("{} is another repository inside the clone, and its commits are not looked at; move it out first", path.display()));
        }
        if !meta.is_dir() {
            files += 1;
            bytes = bytes.saturating_add(meta.len());
            return Ok(());
        }
        if path == own_git.join("modules") && !entries(path)?.is_empty() {
            return Err(format!("{} holds submodule repositories, and their commits are not looked at", path.display()));
        }
        if Some(meta.dev()) != dev {
            return Err(format!("{} is another file system inside the clone", path.display()));
        }
        let lifts = path == own_git || lifted.iter().any(|v| path.starts_with(v));
        if mine != 0 && (meta.uid() != mine || (!lifts && meta.permissions().mode() & 0o300 != 0o300)) {
            return Err(format!("{} cannot be emptied (its owner or mode), so the delete would stop halfway", path.display()));
        }
        Ok(())
    })?;
    Ok((bytes, files))
}

/// Refuse while a guarded or registered repository borrows this clone's objects: `fab work clone --shared` makes such ones.
fn lends_to_nobody(known: &Path, ctx: &Context<'_>) -> Result<(), String> {
    let mut others = guardhooks::recorded(ctx.estate)
        .map_err(|e| format!("cannot read estate guard record in {}: {e}", ctx.estate.display()))?;
    others.extend(guardhooks::registered(ctx.global, &fleetd_infra::fabhome::for_global(ctx.global))?);
    others.sort();
    others.dedup();
    others.iter().filter(|p| p.as_path() != known && fs::canonicalize(p).ok().as_deref() != Some(known)).try_for_each(|p| not_borrowing(p, known))
}

/// Refuse if `repo` reads objects out of `lender`, by any chain of `objects/info/alternates`: git itself names each store it
/// found, and whatever it could not follow is an unknown lender.
fn not_borrowing(repo: &Path, lender: &Path) -> Result<(), String> {
    let unknown = |e: String| format!("cannot tell whether {} lends its objects to {}: {e}", lender.display(), repo.display());
    if stat(&repo.join(".git")).map_err(unknown)?.is_none() && stat(&repo.join("objects")).map_err(unknown)?.is_none() {
        return Ok(());
    }
    let Some((_, common)) = fleetd_infra::revlist_cache::gitdirs_no_spawn(repo) else {
        // A linked checkout whose repository is gone reads no objects at all.
        let link = read_regular(&repo.join(".git")).ok().and_then(|raw| String::from_utf8(raw).ok()).unwrap_or_default();
        return match link.trim().strip_prefix("gitdir: ").map(|to| stat(&repo.join(to))) {
            Some(Ok(None)) => Ok(()),
            _ => Err(unknown("its git directory does not read".into())),
        };
    };
    if stat(&common.join("objects/info/alternates")).map_err(unknown)?.is_none() {
        return Ok(());
    }
    let out = git_raw(&Repo::at(&common), &["count-objects", "-v"], None);
    let said = non_hint_stderr(&out.err_text());
    if !out.ok() || said.lines().any(|l| !l.starts_with("warning: garbage found")) {
        return Err(unknown(format!("its alternates do not read ({said})")));
    }
    for store in out.text().lines().filter_map(|l| l.strip_prefix("alternate: ")) {
        if store.starts_with('"') {
            return Err(unknown(format!("{store} is a name git had to quote")));
        }
        if within(Path::new(store), lender) {
            return Err(format!("{} lends its objects to {}, which would break without it", lender.display(), repo.display()));
        }
    }
    Ok(())
}

/// A read of the clone. It keeps the user's own git configuration: a remote needs its credential helper.
fn git_raw(repo: &Repo, args: &[&str], stdin: Option<&str>) -> Out {
    repo.git_read(args, stdin.map(str::as_bytes), &GIT_STEERING_ENV, 256 << 20)
}

fn git(repo: &Repo, args: &[&str], stdin: Option<&str>, what: &str) -> Result<String, String> {
    let out = git_raw(repo, args, stdin);
    let said = out.err_text();
    if !out.ok() {
        return Err(format!("git failed to {what}: {}", if said.is_empty() { format!("rc {:?}", out.rc) } else { said }));
    }
    Ok(out.text())
}

/// Porcelain v2 supplies HEAD and index object IDs alongside the path. Only ordinary, unstaged modifications
/// may be restoration noise. Compare the disk bytes directly, without clean filters, in one batch per clone.
fn restored_only(repo: &Repo, real: &Path, status: &str) -> Result<(), String> {
    use super::git::{batch_step, BatchStep};
    let mut files = Vec::new();
    let mut ask = String::new();
    for row in status.split_terminator('\0') {
        let fields: Vec<_> = row.splitn(9, ' ').collect();
        let ["1", ".M", "N...", mode @ ("100644" | "100755"), index, "100644" | "100755", head, staged, path] = fields.as_slice() else {
            return Err("uncommitted or untracked work".into());
        };
        if mode != index || head != staged || !matches!(head.len(), 40 | 64) || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("index differs from HEAD".into());
        }
        files.push((*head, real.join(path)));
        ask.push_str(head);
        ask.push('\n');
    }
    if files.is_empty() { return Ok(()); }
    let out = git_raw(repo, &["cat-file", "--batch"], Some(&ask));
    if !out.ok() { return Err("cannot read HEAD blobs".into()); }
    let mut at = 0;
    for (head, path) in files {
        let Ok(BatchStep::Record { oid, kind: b"blob", body, next }) = batch_step(&out.out, at) else {
            return Err("missing HEAD blob".into());
        };
        let (disk, cut) = fleetd_infra::fs::read_no_follow(&path, 2 * body.len() as u64 + 1, false).map_err(|e| e.to_string())?;
        if cut || oid != head.as_bytes() || !same_restored_bytes(body, &disk) {
            return Err(format!("{} differs from HEAD", path.display()));
        }
        at = next;
    }
    Ok(())
}

fn same_restored_bytes(head: &[u8], disk: &[u8]) -> bool {
    if head == disk { return true; }
    if head.contains(&0) || disk.contains(&0) { return false; }
    let (Ok(a), Ok(b)) = (std::str::from_utf8(head), std::str::from_utf8(disk)) else { return false };
    a.replace("\r\n", "\n") == b.replace("\r\n", "\n")
}

/// Refuse what git shows as unsaved, what it was told to hide, a stash, an operation not ended and a ref that does not read.
/// Returns every ref: `(object, its kind, name)`.
fn clean_refs(real: &Path, staging: bool, sources: &mut BTreeSet<PathBuf>) -> Result<Vec<(String, String, String)>, String> {
    let mut repo = Repo::at(real).no_replace();
    repo.env.push(("GIT_NO_LAZY_FETCH".into(), "1".into()));
    // A status refresh would write the index, invalidating the timer's no-writes-since-scan check.
    let status = ["--no-optional-locks", "-c", "core.fsmonitor=false", "-c", "core.fileMode=true", "status", if staging { "--porcelain=v2" } else { "--porcelain=v1" }, "--untracked-files=all", "--ignore-submodules=none"];
    let status = if staging {
        let out = git_raw(&repo, &[&status[..], &["-z"]].concat(), None);
        if !out.ok() { return Err("cannot read staging status".into()); }
        String::from_utf8(out.out).map_err(|_| "cannot read staging paths")?
    } else {
        git(&repo, &status, None, "check working tree status")?
    };
    if staging {
        restored_only(&repo, real, &status)?;
    } else if let Some(first) = status.lines().next() {
        return Err(format!("{} has {} uncommitted/untracked change(s) (first: {})", real.display(), status.lines().count(), first.trim()));
    }
    // Assume-unchanged and skip-worktree hide an edit from the status above.
    for row in git(&repo, &["ls-files", "-v", "-z"], None, "list the index")?.split('\0') {
        let path = row.get(2..).unwrap_or("");
        if staging && row.starts_with("H ") && path.ends_with(".py") && !path.contains(char::REPLACEMENT_CHARACTER) {
            sources.insert(real.join(path));
        }
        if row.starts_with(|c: char| c == 'S' || c.is_ascii_lowercase()) && stat(&real.join(path))?.is_some() {
            return Err(format!("{}: git is told not to look at {path} (assume-unchanged or skip-worktree)", real.display()));
        }
    }
    for part in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "BISECT_LOG", "rebase-merge", "rebase-apply", "sequencer"] {
        if stat(&real.join(".git").join(part))?.is_some() {
            return Err(format!("{} has an unfinished git operation (.git/{part})", real.display()));
        }
    }
    let out = git_raw(&repo, &["for-each-ref", "--format=%(objectname) %(objecttype) %(refname)"], None);
    let said = non_hint_stderr(&out.err_text());
    if !out.ok() || !said.is_empty() {
        return Err(format!("git failed to list refs cleanly: {said} (rc {:?})", out.rc));
    }
    let mut refs = Vec::new();
    for row in out.text().lines() {
        let cols: Vec<String> = row.splitn(3, ' ').map(str::to_owned).collect();
        let [sha, kind, name] = <[String; 3]>::try_from(cols).map_err(|_| format!("git returned an unreadable ref row: {row:?}"))?;
        if name == "refs/stash" {
            return Err(format!("{} has a git stash", real.display()));
        }
        refs.push((sha, kind, name));
    }
    Ok(refs)
}

/// Every remote asked now, and every commit of this clone held against what they answer. A commit on a ref of its own that no
/// answering remote reaches refuses; what only a reflog, a remote-tracking ref or a tag object still names goes to `losses`.
/// Returns the remotes that answered.
fn commits_elsewhere(real: &Path, known: &Path, refs: &[(String, String, String)], losses: &mut Vec<String>) -> Result<Vec<String>, Refused> {
    // No grafts or replacements, which redraw history, and no fetch behind our back in a partial clone.
    let mut repo = Repo::at(real).no_replace();
    repo.env.push(("GIT_NO_LAZY_FETCH".into(), "1".into()));
    repo.env.push(("GIT_TERMINAL_PROMPT".into(), "0".into()));

    let (mut held, mut proof, mut silent) = (BTreeSet::new(), Vec::new(), Vec::new());
    for remote in git(&repo, &["remote"], None, "list remotes").map_err(Refused::from)?.lines().filter(|r| !r.is_empty()) {
        let url = git(&repo, &["remote", "get-url", "--", remote], None, "read a remote's address").map_err(Refused::from)?;
        let url = url.trim();
        if let Some(folder) = local_folder(url, real) {
            if within(&folder, real) || within(&folder, known) {
                silent.push(format!("{remote} is a folder inside this clone"));
                continue;
            }
            not_borrowing(&folder, known).map_err(Refused::from)?;
        }
        // Heads, tags and notes only: a host's own refs (a closed pull request's) may go any day.
        let answer = git_raw(&repo, &["ls-remote", "--", remote, "refs/heads/*", "refs/tags/*", "refs/notes/*"], None);
        if !answer.ok() {
            silent.push(format!("{remote} did not answer ({})", answer.err_text().lines().next().unwrap_or("no reason given")));
            continue;
        }
        let shas: BTreeSet<String> = answer.text().lines().filter_map(|l| l.split('\t').next()).map(str::to_owned).collect();
        proof.push(format!("{remote} {} (asked now, {} refs)", bare_url(url), shas.len()));
        held.extend(shas);
    }

    // Only what this clone has too can be walked from.
    let ask: String = held.iter().map(|s| format!("{s}\n")).collect();
    let not: String = git(&repo, &["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(&ask), "look up the remotes' commits").map_err(Refused::from)?
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(_, kind)| matches!(*kind, "commit" | "tag"))
        .map(|(sha, _)| format!("^{sha}\n"))
        .collect();
    let only_here = |walk: &[&str]| -> Result<Vec<String>, Refused> {
        let mut out: Vec<String> = git(&repo, &[&["rev-list"], walk, &["--stdin"]].concat(), Some(&not), "list commits that stand only here").map_err(Refused::from)?
            .lines()
            .map(str::to_owned)
            .collect();
        out.sort();
        Ok(out)
    };
    let brief = |shas: &[String]| shas.iter().take(3).map(|s| s.get(..12).unwrap_or(s)).collect::<Vec<_>>().join(", ");
    // --all is every ref and HEAD.
    let unpushed = only_here(&["--exclude=refs/remotes/*", "--all"])?;
    if !unpushed.is_empty() {
        // A clone with no remote at all has no proof to come; one whose remotes stay silent now, or hold none of its commits,
        // may have it later.
        let code = if proof.is_empty() && silent.is_empty() { Reason::NoRemote } else { Reason::NoRemoteProof };
        if silent.is_empty() {
            silent.push(if proof.is_empty() { "it has no remote" } else { "every remote answered" }.to_owned());
        }
        return Err(Refused::of(code, format!(
            "{} has {} local commit(s) that no remote is proven to hold ({}): {}. A commit that was pushed counts once this clone knows the remote's present tips: git fetch --all --tags",
            known.display(),
            unpushed.len(),
            brief(&unpushed),
            silent.join("; ")
        )));
    }
    let loose = only_here(&["--all", "--reflog"])?;
    if !loose.is_empty() {
        losses.push(format!(
            "{} commit(s) that only a reflog or a remote-tracking ref still names, and no remote holds now ({}; set {})",
            loose.len(),
            brief(&loose),
            digest(&loose)
        ));
    }
    for (sha, kind, name) in refs.iter().filter(|(sha, kind, _)| kind != "commit" && !held.contains(sha)) {
        losses.push(format!("{name} ({sha}): a {kind} object no remote holds"));
    }
    let large = real.join(".git/lfs/objects");
    if let Some(meta) = stat(&large).map_err(Refused::from)? {
        losses.push(format!(".git/lfs/objects ({}): large files, not checked against any server", held_in(&large, &meta, real).map_err(Refused::from)?));
    }
    Ok(proof)
}

/// The folder a remote's address names on this computer, or None when it names another one.
fn local_folder(url: &str, base: &Path) -> Option<PathBuf> {
    let path = match url.strip_prefix("file://") {
        Some(rest) => &rest[rest.find('/')?..],
        None if url.contains("://") => return None,
        // git's own rule: a colon before the first slash is `host:path`.
        None if url.find(':').is_some_and(|c| url.find('/').is_none_or(|s| c < s)) => return None,
        None => url,
    };
    let path = base.join(path);
    Some(fs::canonicalize(&path).unwrap_or(path))
}

/// An address without the name and password it may carry.
fn bare_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_owned() };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    format!("{scheme}://{}/{path}", host.rsplit('@').next().unwrap_or(host))
}

/// Only the empty, reproducible installer records. A populated preimage may be the only copy of an earlier hook.
/// The old Fab birth hook is pinned to the complete shipped script, not its first line or its executable name.
fn generated_hook(name: &str, raw: &[u8]) -> bool {
    match name {
        "retired_word.local_binding.json" => raw == b"{\"baseline\":null,\"enabled\":false,\"ratchet_file\":null,\"schema\":1,\"words\":[]}\n",
        ".native-guard-preimage.json" => matches!(raw,
            b"{\"binding\":null,\"created\":[],\"declaration\":null,\"hooks_mode\":493,\"v\":2}\n" |
            b"{\"binding\":null,\"created\":[],\"declaration\":null,\"hooks_mode\":509,\"v\":2}\n"),
        "post-checkout" => fleetd_infra::crypto::sha256_hex(raw) == "937367fcebd41192f4640908e841b473261bbcfaadb0542f0a4bb426985e526f",
        _ => false,
    }
}

/// Hooks in the guard's folders that neither git's samples nor the guard put there.
fn own_hooks(real: &Path, staging: bool) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for path in VENUES.iter().map(|v| entries(&real.join(".git").join(v))).collect::<Result<Vec<_>, _>>()?.concat() {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        // The guard's own scanner folder is a dot folder; git's samples end in .sample.
        if name.ends_with(".sample") || name.starts_with(".fab-") {
            continue;
        }
        // fail-open-allow: a hook that does not read as a plain file is nobody's known one, so it is named
        let raw = read_regular(&path).ok();
        if staging && raw.as_deref().is_some_and(|b| generated_hook(&name, b)) {
            continue;
        }
        let text = raw.as_deref().map(String::from_utf8_lossy).unwrap_or_default();
        // A marker alone survives a hand edit. Only the manual path retains its legacy managed-hook rule.
        if !hooks::sealed(&text) && (staging || !hooks::managed(&text)) {
            let what = raw.map_or("unreadable".to_owned(), |raw| fleetd_infra::crypto::sha256_hex(&raw)[..12].to_owned());
            out.push(format!("{} ({what}): a hook of its own", path.strip_prefix(real).unwrap_or(&path).display()));
        }
    }
    Ok(out)
}

/// Ignore only plain CPython timestamp caches of tracked source files. Never a whole ignored parent (like
/// .venv), orphaned bytecode, links, nested folders or unrelated files under a directory with the right name.
fn python_cache(dir: &Path, sources: &BTreeSet<PathBuf>) -> Result<bool, String> {
    if sources.is_empty() || dir.file_name().is_none_or(|n| n != "__pycache__") { return Ok(false); }
    let Some(parent) = dir.parent() else { return Ok(false) };
    for file in entries(dir)? {
        let Some((module, tag)) = file.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".pyc"))
            .and_then(|n| n.rsplit_once(".cpython-")) else { return Ok(false) };
        let src = parent.join(format!("{module}.py"));
        if tag.is_empty() || !tag.bytes().all(|c| c.is_ascii_digit()) || !sources.contains(&src) { return Ok(false); }
        let Some(meta) = stat(&src)?.filter(|m| m.is_file()) else { return Ok(false) };
        use std::io::Read;
        let mut pyc = open_no_follow(&file, OpenOptions::new().read(true), true).map_err(|e| e.to_string())?;
        let info = pyc.metadata().map_err(|e| e.to_string())?;
        let mut header = [0; 17];
        if !info.is_file() || info.len() <= header.len() as u64 { return Ok(false); }
        pyc.read_exact(&mut header).map_err(|e| e.to_string())?;
        if header[2..8] != *b"\r\n\0\0\0\0" || header[16] & 0x7f != b'c'
            || header[8..12] != (meta.mtime() as u32).to_le_bytes() || header[12..16] != (meta.len() as u32).to_le_bytes() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Every ignored file, a folder that is ignored whole as one line. `git status` never shows any of these.
fn ignored_files(real: &Path, sources: &BTreeSet<PathBuf>) -> Result<Vec<String>, String> {
    let list = ["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"];
    let list = git(&Repo::at(real), &list, None, "list ignored files")?;
    let mut out = Vec::new();
    for rel in list.split('\0').filter(|r| !r.is_empty()) {
        let path = real.join(rel.trim_end_matches('/'));
        let meta = stat(&path)?.ok_or_else(|| format!("{} went while it was looked at", path.display()))?;
        if meta.is_dir() && python_cache(&path, sources)? { continue; }
        out.push(format!("{rel} (ignored by git, {})", held_in(&path, &meta, real)?));
    }
    out.sort();
    Ok(out)
}

/// What a file or folder of the clone holds: files, bytes, a digest over names and sizes, and the names in it that read like a
/// secret or like data somebody made.
fn held_in(path: &Path, meta: &fs::Metadata, real: &Path) -> Result<String, String> {
    if !meta.is_dir() {
        return Ok(format!("{} bytes", meta.len()));
    }
    let (mut bytes, mut rows, mut telling) = (0u64, Vec::new(), Vec::new());
    each_entry(path, &mut |p, m| {
        if !m.is_dir() {
            let rel = p.strip_prefix(real).unwrap_or(p).display().to_string();
            bytes = bytes.saturating_add(m.len());
            rows.push(format!("{rel}\t{}", m.len()));
            if telling_name(p) {
                telling.push(rel);
            }
        }
        Ok(())
    })?;
    rows.sort();
    telling.sort();
    let mut said = format!("{} files, {bytes} bytes, set {}", rows.len(), digest(&rows));
    if !telling.is_empty() {
        said += &format!(", {} that read like a secret or data: {}", telling.len(), telling[..telling.len().min(5)].join(", "));
    }
    Ok(said)
}

fn telling_name(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    name.starts_with(".env")
        || name.starts_with("id_")
        || [".db", ".sqlite", ".sqlite3", ".key", ".pem", ".p12", ".sql", ".jsonl", ".csv", ".parquet", ".safetensors", ".gguf"].iter().any(|end| name.ends_with(end))
}

/// Lift the read-only bit of `.git` and of every folder of the guard's hooks right before the delete, which asks it of folders
/// alone. `lifted` gets each folder with its old mode, also of a lift that stopped, so [`put_back`] can restore them.
// writes: <repository>/.git/hooks; asked fleet projects remove-clone --apply
fn lift(at: &Path, lifted: &mut Vec<(PathBuf, u32)>) -> Result<(), String> {
    let mut dirs = vec![at.join(".git")];
    for venue in VENUES.map(|v| at.join(".git").join(v)) {
        if stat(&venue)?.is_some_and(|m| m.is_dir()) {
            dirs.push(venue.clone());
            each_entry(&venue, &mut |path, meta| {
                dirs.extend(meta.is_dir().then(|| path.to_path_buf()));
                Ok(())
            })?;
        }
    }
    for dir in dirs {
        let failed = |e: io::Error| format!("cannot lift the mode of {}: {e}", dir.display());
        let file = open_no_follow(&dir, OpenOptions::new().read(true), true).map_err(failed)?;
        let old = file.metadata().map_err(failed)?.permissions().mode() & 0o7777;
        if old & 0o200 == 0 {
            file.set_permissions(Permissions::from_mode(old | 0o300)).map_err(failed)?;
            lifted.push((dir, old));
        }
    }
    Ok(())
}

// writes: <repository>/.git/hooks; asked fleet projects remove-clone --apply
fn put_back(lifted: &[(PathBuf, u32)]) {
    for (path, old) in lifted.iter().rev() {
        // fail-open-allow: best-effort rollback of a lifted hook folder's mode when the clone is kept
        if let Ok(file) = open_no_follow(path, OpenOptions::new().read(true), true) {
            let _ = file.set_permissions(Permissions::from_mode(*old));
        }
    }
}
