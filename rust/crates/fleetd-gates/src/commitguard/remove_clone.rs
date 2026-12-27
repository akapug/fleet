//! Whole-clone removal door (`fleetd commit-guard remove-clone` / `fleet projects remove-clone`): it removes a standalone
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

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use fleetd_infra::fs::open_no_follow;
use fleetd_infra::guardhooks;

use super::git::Repo;
use super::hooks;

pub const USAGE: &str = "usage: fleetd commit-guard remove-clone PATH [--dry-run] [--apply [--losing CODE]]";
pub const PROJECTS_USAGE: &str = "usage: fleet projects remove-clone PATH [--dry-run] [--apply [--losing CODE]]";
/// The record of what went, beside the registry.
pub const RECORD: &str = "removed-clones.jsonl";

/// Every Git steering variable dropped before a look at the clone, so the caller's environment can never redirect a read.
const GIT_STEERING_ENV: [&str; 18] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_CEILING_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CONFIG",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_ALTERNATE_REFS",
    "GIT_REPLACE_REF_BASE",
];

const FORBIDDEN_SYSTEM_ROOTS: [&str; 17] = [
    "/bin", "/boot", "/dev", "/etc", "/home", "/lib", "/lib64", "/opt", "/proc",
    "/root", "/run", "/sbin", "/srv", "/sys", "/tmp", "/usr", "/var",
];

/// Roots and caller context for the removal door.
pub struct Context<'a> {
    pub estate: &'a Path,
    pub global: &'a Path,
    pub projection: &'a Path,
    pub authored: &'a Path,
    pub cwd: Option<&'a Path>,
    /// Who asks, for the record: the front's proved caller, or the caller's own word on the command line.
    pub by: &'a str,
}

/// Parsed arguments for `remove-clone`.
#[derive(Debug, PartialEq, Eq)]
pub struct Args {
    pub target: String,
    pub apply: bool,
    /// The code of the preview whose named losses the caller accepts.
    pub losing: Option<String>,
}

/// Result of parsing `remove-clone` CLI arguments.
#[derive(Debug, PartialEq, Eq)]
pub enum ParseOutcome {
    Run(Args),
    Help,
    Error(String),
}

/// Concise receipt of a dry-run preview or completed whole-clone removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub path: PathBuf,
    pub dry_run: bool,
    pub hooks_only_remnant: bool,
    pub registry_removed: Vec<String>,
    pub guard_unrecorded: bool,
    pub hooks_lifted: bool,
    pub bytes: u64,
    pub files: u64,
    /// What goes with the folder and is not proven to stand anywhere else, one line each.
    pub losses: Vec<String>,
    /// Which remotes answered, and so vouch for the commits.
    pub proof: Vec<String>,
    /// What went wrong after the folder was gone.
    pub notes: Vec<String>,
}

/// Parse arguments after `remove-clone`. Leaving off `--apply` (or passing `--dry-run`) is a preview.
pub fn parse_args(args: &[String], usage: &str) -> ParseOutcome {
    let (mut target, mut apply, mut dry_run, mut losing) = (None::<String>, false, false, None::<String>);
    let mut it = args.iter();
    while let Some(word) = it.next() {
        match word.as_str() {
            "-h" | "--help" => return ParseOutcome::Help,
            "--apply" => apply = true,
            "--dry-run" => dry_run = true,
            "--losing" => match it.next() {
                Some(code) => losing = Some(code.clone()),
                None => return ParseOutcome::Error(format!("--losing wants the code the preview printed ({usage})")),
            },
            "--repo" => match it.next() {
                Some(path) => {
                    if target.replace(path.clone()).is_some() {
                        return ParseOutcome::Error(format!("target path given more than once ({usage})"));
                    }
                }
                None => return ParseOutcome::Error(format!("--repo wants a path ({usage})")),
            },
            other if other.starts_with('-') => {
                return ParseOutcome::Error(format!("{other} is not a flag of remove-clone ({usage})"));
            }
            path => {
                if target.replace(path.to_owned()).is_some() {
                    return ParseOutcome::Error(format!("expected one clone path ({usage})"));
                }
            }
        }
    }
    if apply && dry_run {
        return ParseOutcome::Error(format!("--dry-run and --apply are mutually exclusive ({usage})"));
    }
    let Some(target) = target else {
        return ParseOutcome::Error(usage.to_owned());
    };
    if target.trim().is_empty() {
        return ParseOutcome::Error("target path must not be empty".to_owned());
    }
    ParseOutcome::Run(Args { target, apply, losing })
}

/// CLI entry point for `fleetd commit-guard remove-clone`.
pub fn main(args: &[String], estate: &Path, global: &Path, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    match parse_args(args, USAGE) {
        ParseOutcome::Help => {
            let _ = writeln!(out, "{USAGE}");
            0
        }
        ParseOutcome::Error(msg) => {
            let _ = writeln!(err, "fleetd commit-guard remove-clone: {msg}");
            2
        }
        ParseOutcome::Run(parsed) => {
            let fab_home = fleetd_infra::fabhome::for_global(global);
            let projection = global.join("registry.json");
            let authored = fab_home.join("_global").join("registry-authored.json");
            let cwd = std::env::current_dir().ok();
            let by = std::env::var("FLEET_CHAT_NAME").unwrap_or_else(|_| format!("uid {}", real_uid()));
            let ctx = Context { estate, global, projection: &projection, authored: &authored, cwd: cwd.as_deref(), by: &by };
            match execute(&ctx, &parsed.target, parsed.apply, parsed.losing.as_deref()) {
                Ok(receipt) => {
                    for line in format_receipt(&receipt, "fleetd commit-guard remove-clone") {
                        let _ = writeln!(out, "{line}");
                    }
                    0
                }
                Err(why) => {
                    let _ = writeln!(err, "fleetd commit-guard remove-clone: REFUSED: {why}");
                    1
                }
            }
        }
    }
}

/// Entry point shared with `fleet projects remove-clone`: returns `(rc, stdout_lines, stderr_notes)`.
pub fn run_for_projects(ctx: &Context<'_>, args: &[String]) -> (i32, Vec<String>, Vec<String>) {
    match parse_args(args, PROJECTS_USAGE) {
        ParseOutcome::Help => (0, vec![PROJECTS_USAGE.to_owned()], Vec::new()),
        ParseOutcome::Error(msg) => (2, Vec::new(), vec![format!("fleet projects remove-clone: {msg}")]),
        ParseOutcome::Run(parsed) => match execute(ctx, &parsed.target, parsed.apply, parsed.losing.as_deref()) {
            Ok(receipt) => (0, format_receipt(&receipt, "fleet projects remove-clone"), Vec::new()),
            Err(why) => (1, Vec::new(), vec![format!("fleet projects remove-clone: REFUSED: {why}")]),
        },
    }
}

/// Format a concise operator receipt for stdout.
pub fn format_receipt(r: &Receipt, prog: &str) -> Vec<String> {
    let mode = if r.dry_run { "dry-run" } else { "removed" };
    let reg = if r.registry_removed.is_empty() {
        "none".to_owned()
    } else {
        r.registry_removed.join(", ")
    };
    let kind = if r.hooks_only_remnant { "guarded hooks-only remnant" } else { "standalone clone" };
    let hooks_note = match (r.dry_run, r.hooks_lifted) {
        (true, true) => "will lift read-only .git/hooks right before delete",
        (true, false) => ".git/hooks writable",
        (false, true) => "lifted read-only .git/hooks and deleted",
        (false, false) => "deleted",
    };
    let guard_note = if r.guard_unrecorded {
        if r.dry_run { "will unrecord from estate guarded" } else { "unrecorded from estate guarded" }
    } else {
        "not in estate guarded"
    };
    let mut lines = vec![
        format!("{prog}: {mode} {} ({kind})", r.path.display()),
        format!("  registry: {reg} | guard: {guard_note} | hooks: {hooks_note}"),
        format!("  size: {} ({} bytes) in {} files", human_bytes(r.bytes), r.bytes, r.files),
    ];
    lines.extend(r.proof.iter().map(|p| format!("  commits stand at: {p}")));
    lines.extend(r.losses.iter().map(|l| format!("  {}: {l}", if r.dry_run { "WOULD BE LOST" } else { "lost" })));
    lines.extend(r.notes.iter().map(|n| format!("  note: {n}")));
    if r.dry_run {
        lines.push(match losing_code(&r.losses) {
            Some(code) => format!("  copy out what you want to keep; to delete the clone and what is named above: --apply --losing {code}"),
            None => "  repeat with --apply to unregister and delete this clone".to_owned(),
        });
    }
    lines
}

/// What one look at the folder found. The preview prints it; the removal compares it with a second look.
struct Look {
    hooks_only_remnant: bool,
    bytes: u64,
    files: u64,
    losses: Vec<String>,
    proof: Vec<String>,
}

/// The code of a list of losses: the preview prints it, and `--apply` wants it back. None when nothing would be lost.
fn losing_code(losses: &[String]) -> Option<String> {
    (!losses.is_empty()).then(|| fleetd_infra::crypto::sha256_hex(losses.join("\n").as_bytes())[..12].to_owned())
}

/// Look at the folder standing at `at`, which the registry and the guard record know as `known`. Changes nothing, and
/// refuses whatever no `--losing` can accept.
fn look(at: &Path, known: &Path, ctx: &Context<'_>) -> Result<Look, String> {
    check_no_git_symlinks(at)?;
    check_no_mounts(at)?;
    check_not_in_use(at)?;
    let hooks_only_remnant = verify_clone_or_remnant(at, known, ctx.estate)?;
    let (bytes, files) = walk_whole(at)?;
    check_no_borrower(known, ctx.estate)?;
    let (mut losses, mut proof) = (own_hooks(at)?, Vec::new());
    if !hooks_only_remnant {
        check_git_clean(at)?;
        proof = check_commits_elsewhere(at, known, &mut losses)?;
        losses.extend(ignored_files(at)?);
    }
    Ok(Look { hooks_only_remnant, bytes, files, losses, proof })
}

/// Look at the clone; with `apply`, move it aside, look again, take it out of the registry and the guard record, and delete it.
// writes: <clone> directory; asked fleetd commit-guard remove-clone --apply
pub fn execute(ctx: &Context<'_>, raw_target: &str, apply: bool, losing: Option<&str>) -> Result<Receipt, String> {
    let target = resolve_raw_target(raw_target, ctx.cwd)?;
    let raw_meta = fs::symlink_metadata(&target)
        .map_err(|e| format!("target {} does not read: {e}", target.display()))?;
    if raw_meta.file_type().is_symlink() {
        return Err(format!("target {} is a symlink; name the real clone directory directly", target.display()));
    }
    if !raw_meta.is_dir() {
        return Err(format!("target {} is not a directory", target.display()));
    }
    let real = fs::canonicalize(&target)
        .map_err(|e| format!("target {} cannot be canonicalized: {e}", target.display()))?;
    let real_meta = fs::symlink_metadata(&real)
        .map_err(|e| format!("target {} does not read: {e}", real.display()))?;
    if real_meta.uid() != real_uid() {
        return Err(format!("target {} is not owned by the current user", real.display()));
    }

    check_forbidden_paths(&real, ctx)?;
    check_claimsbook(&real, ctx.global)?;
    let (land_active, lock_wait) = read_fleet_settings(ctx.global);
    let unregister = |at: &Path, write: bool| {
        fleetd_store::registry_write::unregister_clone(
            ctx.projection,
            ctx.authored,
            &real,
            at,
            &land_active,
            write,
            lock_wait,
        )
        .map_err(|e| e.to_string())
    };
    let registry_removed = unregister(&real, false)?;
    let first = look(&real, &real, ctx)?;
    let guard_recorded = is_guard_recorded(ctx.estate, &real)?;
    let mut receipt = Receipt {
        path: real.clone(),
        dry_run: true,
        hooks_only_remnant: first.hooks_only_remnant,
        registry_removed,
        guard_unrecorded: guard_recorded,
        hooks_lifted: has_readonly_hooks(&real)?,
        bytes: first.bytes,
        files: first.files,
        losses: first.losses,
        proof: first.proof,
        notes: Vec::new(),
    };
    if !apply {
        return Ok(receipt);
    }
    let code = losing_code(&receipt.losses);
    if let Some(code) = code.as_deref().filter(|c| losing != Some(*c)) {
        let said = losing.map(|c| format!(" (--losing {c} is the code of another list)")).unwrap_or_default();
        return Err(format!(
            "{} holds what is not proven to stand anywhere else{said}: {}. Copy out what you want to keep; to lose it all: --apply --losing {code}",
            real.display(),
            receipt.losses.join("; ")
        ));
    }

    // Aside first: one rename in the same folder, so whoever writes by the old name no longer reaches it, and a failure up
    // to the delete puts the whole clone back.
    let aside = aside_name(&real)?;
    record(ctx, "started", &receipt, &aside, None)?;
    fs::rename(&real, &aside).map_err(|e| format!("cannot move {} aside: {e}; nothing changed", real.display()))?;
    let mut saved = Vec::new();
    let ready = (|| {
        let now = fs::symlink_metadata(&aside).map_err(|e| format!("cannot stat {}: {e}", aside.display()))?;
        if (now.dev(), now.ino()) != (real_meta.dev(), real_meta.ino()) {
            return Err("another folder stood there than the one that was looked at".to_owned());
        }
        let again = look(&aside, &real, ctx)?;
        if losing_code(&again.losses) != code {
            return Err("what would be lost changed since the first look; preview again".to_owned());
        }
        (receipt.bytes, receipt.files) = (again.bytes, again.files);
        lift_hooks_modes(&aside, &mut saved)?;
        receipt.guard_unrecorded = guardhooks::unrecord(ctx.estate, &real)
            .map_err(|e| format!("cannot remove the guard record: {e}"))?;
        unregister(&aside, true)
    })();
    receipt.registry_removed = match ready {
        Ok(removed) => removed,
        Err(why) => {
            restore_saved_modes(&saved);
            let back = fs::rename(&aside, &real);
            if guard_recorded && back.is_ok() {
                // fail-open-allow: the clone is back whole; a guard record that does not write is said, never hidden
                if let Err(e) = guardhooks::record(ctx.estate, &real) {
                    return Err(format!("{why}; {} is back in place, but its guard record did not write: {e}", real.display()));
                }
            }
            let end = match back {
                Ok(()) => format!("{} is back in place, nothing was deleted", real.display()),
                Err(e) => format!("NOTHING was deleted, but the clone now stands at {} and did not go back: {e}", aside.display()),
            };
            let why = format!("{why}; {end}");
            let noted = record(ctx, "kept", &receipt, &aside, Some(&why));
            return Err(noted.err().map_or(why.clone(), |e| format!("{why} ({e})")));
        }
    };
    receipt.hooks_lifted = !saved.is_empty();
    receipt.dry_run = false;
    if let Err(err) = fs::remove_dir_all(&aside) {
        let why = format!(
            "the delete of {} stopped halfway: {err}. What is left stands at {}; its registry row and guard record are gone",
            real.display(),
            aside.display()
        );
        let noted = record(ctx, "half", &receipt, &aside, Some(&why));
        return Err(noted.err().map_or(why.clone(), |e| format!("{why} ({e})")));
    }
    if let Err(e) = record(ctx, "removed", &receipt, &aside, None) {
        receipt.notes.push(e);
    }
    Ok(receipt)
}

/// The name the clone gets beside itself for its last moments.
fn aside_name(real: &Path) -> Result<PathBuf, String> {
    let (Some(parent), Some(name)) = (real.parent(), real.file_name()) else {
        return Err(format!("{} has no parent folder", real.display()));
    };
    let mut aside = std::ffi::OsString::from(".");
    aside.push(name);
    aside.push(format!(".removing-{}-{}", std::process::id(), fleetd_infra::time::now_epoch() as u64));
    let aside = parent.join(aside);
    match fs::symlink_metadata(&aside) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(aside),
        _ => Err(format!("{} is in the way; try again", aside.display())),
    }
}

/// One row of what is about to go, or went. A row that does not write stops a removal that has not begun.
fn record(ctx: &Context<'_>, step: &str, r: &Receipt, aside: &Path, why: Option<&str>) -> Result<(), String> {
    let path = ctx.global.join(RECORD);
    let row = serde_json::json!({
        "at": fleetd_infra::time::now_epoch(), "step": step, "by": ctx.by, "path": r.path, "aside": aside, "bytes": r.bytes,
        "files": r.files, "registry": r.registry_removed, "commits_at": r.proof, "lost": r.losses, "why": why,
    });
    fleetd_release::append_jsonl_line(&path, &row).map_err(|e| format!("the record {} did not write: {e}", path.display()))
}

fn resolve_raw_target(raw: &str, cwd: Option<&Path>) -> Result<PathBuf, String> {
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err("target path must be a non-empty path without NUL bytes".to_owned());
    }
    // `link/..` is another folder for the kernel than for a reader of the words, so neither is guessed.
    if Path::new(raw).components().any(|c| c == Component::ParentDir) {
        return Err(format!("target {raw} has '..' in it; name the clone without it"));
    }
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty());
    let expanded = if raw == "~" {
        home.ok_or("HOME is not set; pass an absolute path")?
    } else if let Some(rest) = raw.strip_prefix("~/") {
        let h = home.ok_or("HOME is not set; pass an absolute path")?;
        format!("{}/{rest}", h.trim_end_matches('/'))
    } else {
        raw.to_owned()
    };
    let joined = if Path::new(&expanded).is_absolute() {
        PathBuf::from(&expanded)
    } else {
        let base = cwd
            .filter(|c| c.is_absolute())
            .ok_or("relative path needs an absolute working directory; pass an absolute path")?;
        base.join(&expanded)
    };
    Ok(normalize_lexical(&joined))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

fn check_forbidden_paths(real: &Path, ctx: &Context<'_>) -> Result<(), String> {
    if real == Path::new("/") {
        return Err("refusing to remove filesystem root '/'".to_owned());
    }
    if FORBIDDEN_SYSTEM_ROOTS.iter().any(|sys| real == Path::new(sys)) {
        return Err(format!("refusing to remove system directory {}", real.display()));
    }
    if real.parent().is_some_and(|p| p == Path::new("/home") || p == Path::new("/Users")) {
        return Err(format!("refusing to remove a home folder ({})", real.display()));
    }
    if let Some(home) = std::env::var("HOME").ok().filter(|h| !h.is_empty()) {
        let home_real = fs::canonicalize(&home).unwrap_or_else(|_| PathBuf::from(&home));
        if real == home_real || home_real.starts_with(real) {
            return Err(format!("refusing to remove $HOME or an ancestor ({})", real.display()));
        }
    }
    if let Some(cwd) = ctx.cwd.map(|c| fs::canonicalize(c).unwrap_or_else(|_| normalize_lexical(c))) {
        if cwd == real || cwd.starts_with(real) {
            return Err(format!(
                "refusing to remove {} while the caller's working directory ({}) is inside it",
                real.display(),
                cwd.display()
            ));
        }
    }
    let mut protected: Vec<PathBuf> = Vec::new();
    for p in [ctx.global, ctx.estate] {
        protected.push(fs::canonicalize(p).unwrap_or_else(|_| normalize_lexical(p)));
        if let Some(parent) = p.parent() {
            if p.file_name().and_then(|n| n.to_str()) == Some("_global") {
                protected.push(fs::canonicalize(parent).unwrap_or_else(|_| normalize_lexical(parent)));
            }
        }
    }
    let fab_home = fleetd_infra::fabhome::for_global(ctx.global);
    protected.push(fs::canonicalize(&fab_home).unwrap_or_else(|_| normalize_lexical(&fab_home)));
    for root in whole_delete_roots(ctx.global) {
        protected.push(root);
    }
    for keep in protected {
        if keep == Path::new("/") {
            continue;
        }
        if real == keep || real.starts_with(&keep) || keep.starts_with(real) {
            return Err(format!(
                "target {} overlaps protected fleet/archive root {}",
                real.display(),
                keep.display()
            ));
        }
    }
    Ok(())
}

fn whole_delete_roots(global: &Path) -> Vec<PathBuf> {
    let settings = fleetd_store::SettingsDuty::new(global);
    let fold = settings.fold();
    let raw: Vec<String> = fold
        .get("fleet")
        .and_then(|p| p.lookup("judge.whole_delete_roots", None))
        .map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
        .and_then(|v| v.as_array().cloned())
        .map(|arr| arr.into_iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty());
    let mut out = Vec::new();
    for item in raw {
        let expanded = if item == "~" {
            match &home { Some(h) => h.clone(), None => continue }
        } else if let Some(rest) = item.strip_prefix("~/") {
            match &home { Some(h) => format!("{}/{rest}", h.trim_end_matches('/')), None => continue }
        } else {
            item
        };
        let path = PathBuf::from(&expanded);
        if path.is_absolute() {
            out.push(fs::canonicalize(&path).unwrap_or_else(|_| normalize_lexical(&path)));
        }
    }
    out
}

fn check_no_git_symlinks(real: &Path) -> Result<(), String> {
    let dot_git = real.join(".git");
    let dot_meta = fs::symlink_metadata(&dot_git)
        .map_err(|_| format!("{} is not a standalone git clone (missing .git directory)", real.display()))?;
    if dot_meta.file_type().is_symlink() {
        return Err(format!("{} has a symlinked .git entry; refusing", real.display()));
    }
    if !dot_meta.is_dir() {
        return Err(format!(
            "{} is not a standalone git clone (.git is a file — linked worktree or submodule)",
            real.display()
        ));
    }
    for part in ["hooks", "fab-hooks", "worktrees", "objects", "refs", "HEAD", "config", "commondir"] {
        let p = dot_git.join(part);
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("{} has a symlinked .git/{part}; refusing", real.display()));
            }
            Ok(_) if part == "commondir" => {
                return Err(format!("{} shares another repository's git directory; refusing", real.display()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot inspect {}: {e}", p.display())),
        }
    }
    Ok(())
}

/// Returns `Ok(false)` for a normal standalone git clone, or `Ok(true)` for a verified
/// hooks-only remnant of a previously half-deleted guarded clone.
fn verify_clone_or_remnant(real: &Path, known: &Path, estate: &Path) -> Result<bool, String> {
    if is_hooks_only_shell(real)? {
        if has_guard_hook(real) || is_guard_recorded(estate, known)? {
            return Ok(true);
        }
        return Err(format!(
            "{} holds only .git/hooks with no fleet guard hook and no estate guard record; refusing",
            real.display()
        ));
    }
    let repo = scrubbed_repo(real);
    let bare = git_ok(&repo, &["rev-parse", "--is-bare-repository"], "verify repository")?;
    if bare.trim() != "false" {
        return Err(format!("{} is a bare repository, not a standalone clone", real.display()));
    }
    let top = git_ok(&repo, &["rev-parse", "--show-toplevel"], "resolve toplevel")?;
    let top_real = fs::canonicalize(top.trim())
        .map_err(|e| format!("cannot canonicalize toplevel {}: {e}", top.trim()))?;
    if top_real != real {
        return Err(format!(
            "{} is not the root of a git clone (toplevel is {})",
            real.display(),
            top_real.display()
        ));
    }
    let git_dir = git_ok(&repo, &["rev-parse", "--absolute-git-dir"], "resolve git-dir")?;
    let common_dir = git_ok(&repo, &["rev-parse", "--path-format=absolute", "--git-common-dir"], "resolve git-common-dir")?;
    let expected_git = real.join(".git");
    let git_real = fs::canonicalize(git_dir.trim())
        .map_err(|e| format!("cannot canonicalize git-dir: {e}"))?;
    let common_real = fs::canonicalize(common_dir.trim())
        .map_err(|e| format!("cannot canonicalize git-common-dir: {e}"))?;
    if git_real != expected_git || common_real != expected_git {
        return Err(format!(
            "{} does not own a standalone .git directory (git-dir={}, common-dir={})",
            real.display(),
            git_real.display(),
            common_real.display()
        ));
    }
    // Check active linked worktrees via both `.git/worktrees` and `git worktree list --porcelain`.
    let wt_dir = expected_git.join("worktrees");
    match fs::read_dir(&wt_dir) {
        Ok(mut rows) => {
            if rows.next().is_some() {
                return Err(format!("{} has active linked worktrees in .git/worktrees", real.display()));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot read {}: {e}", wt_dir.display())),
    }
    let wt_out = git_ok(&repo, &["worktree", "list", "--porcelain"], "list worktrees")?;
    let wt_count = wt_out.lines().filter(|l| l.starts_with("worktree ")).count();
    if wt_count != 1 {
        return Err(format!("{} has {wt_count} worktrees; remove linked worktrees first", real.display()));
    }
    Ok(false)
}

/// True iff `real` contains ONLY `.git` and `real/.git` contains ONLY `hooks` (and optional `fab-hooks`).
fn is_hooks_only_shell(real: &Path) -> Result<bool, String> {
    let mut top_entries = Vec::new();
    for entry in fs::read_dir(real).map_err(|e| format!("cannot read {}: {e}", real.display()))? {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", real.display()))?;
        top_entries.push(entry.file_name());
    }
    if top_entries.len() != 1 || top_entries[0].to_str() != Some(".git") {
        return Ok(false);
    }
    let mut git_entries = Vec::new();
    let dot_git = real.join(".git");
    for entry in fs::read_dir(&dot_git).map_err(|e| format!("cannot read {}: {e}", dot_git.display()))? {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", dot_git.display()))?;
        git_entries.push(entry.file_name());
    }
    if git_entries.is_empty() {
        return Ok(false);
    }
    let only_hooks = git_entries.iter().all(|name| matches!(name.to_str(), Some("hooks" | "fab-hooks")));
    Ok(only_hooks)
}

fn has_guard_hook(real: &Path) -> bool {
    if guardhooks::armed(real).is_ok_and(|g| !g.is_empty()) {
        return true;
    }
    for venue in guardhooks::VENUES {
        let dir = real.join(".git").join(venue);
        for door in guardhooks::DOORS {
            let Ok(raw) = fleetd_infra::fs::read_regular(&dir.join(door)) else { continue };
            let text = String::from_utf8_lossy(&raw);
            if hooks::sealed(&text) || hooks::managed(&text) {
                return true;
            }
        }
    }
    false
}

fn is_guard_recorded(estate: &Path, real: &Path) -> Result<bool, String> {
    let recorded = guardhooks::recorded(estate)
        .map_err(|e| format!("cannot read estate guard record in {}: {e}", estate.display()))?;
    Ok(recorded
        .iter()
        .any(|p| p == real || fs::canonicalize(p).ok().as_deref() == Some(real)))
}

fn check_claimsbook(real: &Path, global: &Path) -> Result<(), String> {
    let repos = fleetd_infra::claimsbook::repositories(global)
        .map_err(|e| format!("cannot read active worktree leases: {e}"))?;
    for leased in repos {
        let leased_real = fs::canonicalize(&leased).unwrap_or(leased);
        if leased_real == real || real.starts_with(&leased_real) || leased_real.starts_with(real) {
            return Err(format!(
                "target {} has a lease entry in the claimsbook ({})",
                real.display(),
                leased_real.display()
            ));
        }
    }
    Ok(())
}

fn check_git_clean(real: &Path) -> Result<(), String> {
    let repo = scrubbed_repo(real);

    // 1) Working tree + staged + untracked files + submodules
    let status = git_ok(
        &repo,
        &["-c", "core.fsmonitor=false", "-c", "core.fileMode=true", "status", "--porcelain=v1", "--untracked-files=all", "--ignore-submodules=none"],
        "check working tree status",
    )?;
    if !status.trim().is_empty() {
        let count = status.lines().count();
        let sample = status.lines().next().unwrap_or("").trim();
        return Err(format!(
            "{} has {count} uncommitted/untracked change(s) (first: {sample})",
            real.display()
        ));
    }

    // 2) Stashes (`git stash list` + `refs/stash`)
    let stashes = git_ok(&repo, &["stash", "list"], "check git stashes")?;
    if !stashes.trim().is_empty() {
        let count = stashes.lines().count();
        return Err(format!("{} has {count} git stash(es)", real.display()));
    }
    if probe_ref(&repo, "refs/stash", "refs/stash")? {
        return Err(format!("{} has a refs/stash entry", real.display()));
    }
    match fs::symlink_metadata(real.join(".git/refs/stash")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(format!(
                "git failed to check refs/stash: {} exists on disk but could not be resolved",
                real.join(".git/refs/stash").display()
            ));
        }
        Err(e) => return Err(format!("git failed to check refs/stash: cannot inspect .git/refs/stash: {e}")),
    }

    // 3) A file git was told not to look at (assume-unchanged, skip-worktree) hides an edit from the status above.
    let marked = git_ok(&repo, &["ls-files", "-v", "-z"], "list the index")?;
    let mut hidden = Vec::new();
    for path in marked
        .split('\0')
        .filter(|row| row.starts_with(|c: char| c == 'S' || c.is_ascii_lowercase()))
        .filter_map(|row| row.get(2..))
    {
        match fs::symlink_metadata(real.join(path)) {
            Ok(_) => hidden.push(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot stat {}: {e}", real.join(path).display())),
        }
    }
    if let Some(one) = hidden.first() {
        return Err(format!(
            "{} has {} file(s) git is told not to look at (assume-unchanged or skip-worktree; first: {one})",
            real.display(),
            hidden.len()
        ));
    }

    // 4) A merge, rebase, pick or bisect that was begun and not ended.
    for part in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "BISECT_LOG", "rebase-merge", "rebase-apply", "sequencer"] {
        match fs::symlink_metadata(real.join(".git").join(part)) {
            Ok(_) => return Err(format!("{} has an unfinished git operation (.git/{part})", real.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot inspect .git/{part}: {e}")),
        }
    }
    Ok(())
}

/// Every remote asked now, and every commit of this clone held against what they answer. A commit on a ref of its own that no
/// answering remote reaches refuses; what only a reflog, a remote-tracking ref or a tag object still names goes to `losses`.
/// Returns the remotes that answered.
fn check_commits_elsewhere(real: &Path, known: &Path, losses: &mut Vec<String>) -> Result<Vec<String>, String> {
    // No grafts or replacements, which redraw history, and no fetch behind our back in a partial clone.
    let mut repo = scrubbed_repo(real).no_replace();
    repo.env.push(("GIT_NO_LAZY_FETCH".into(), "1".into()));
    repo.env.push(("GIT_TERMINAL_PROMPT".into(), "0".into()));

    let (mut held, mut proof, mut silent) = (BTreeSet::new(), Vec::new(), Vec::new());
    for remote in git_ok(&repo, &["remote"], "list remotes")?.lines().filter(|r| !r.is_empty()) {
        let url = git_ok(&repo, &["remote", "get-url", "--", remote], "read a remote's address")?;
        let url = url.trim();
        if let Some(folder) = local_folder(url, real) {
            if folder.starts_with(real) || folder.starts_with(known) {
                silent.push(format!("{remote} is a folder inside this clone"));
                continue;
            }
            check_not_borrowing(&folder, known)?;
        }
        // Heads, tags and notes only: a host's own refs (a closed pull request's) may go any day.
        let answer = repo.git_read(
            &["ls-remote", "--", remote, "refs/heads/*", "refs/tags/*", "refs/notes/*"],
            None,
            &GIT_STEERING_ENV,
            64 << 20,
        );
        if !answer.ok() {
            let why = answer.err_text();
            silent.push(format!("{remote} did not answer ({})", why.lines().next().unwrap_or("no reason given")));
            continue;
        }
        let rows = answer.text();
        let shas: BTreeSet<String> = rows.lines().filter_map(|l| l.split('\t').next()).map(str::to_owned).collect();
        proof.push(format!("{remote} {} (asked now, {} refs)", bare_url(url), shas.len()));
        held.extend(shas);
    }

    // Only what this clone has too can be walked from.
    let ask: String = held.iter().map(|s| format!("{s}\n")).collect();
    let here = repo.git_read(&["cat-file", "--batch-check=%(objectname) %(objecttype)"], Some(ask.as_bytes()), &GIT_STEERING_ENV, 64 << 20);
    if !here.ok() {
        return Err(format!("git failed to look up the remotes' commits: {}", here.err_text()));
    }
    let not: String = here
        .text()
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(_, kind)| matches!(*kind, "commit" | "tag"))
        .map(|(sha, _)| format!("^{sha}\n"))
        .collect();
    let only_here = |walk: &[&str]| -> Result<Vec<String>, String> {
        let mut argv = vec!["rev-list"];
        argv.extend_from_slice(walk);
        argv.push("--stdin");
        let out = repo.git_read(&argv, Some(not.as_bytes()), &GIT_STEERING_ENV, 256 << 20);
        if !out.ok() {
            return Err(format!("git failed to list commits that stand only here: {}", out.err_text()));
        }
        Ok(out.text().lines().map(str::to_owned).collect())
    };
    let brief = |shas: &[String]| {
        let first: Vec<&str> = shas.iter().take(3).map(|s| s.get(..12).unwrap_or(s)).collect();
        format!("{}{}", first.join(", "), if shas.len() > 3 { ", ..." } else { "" })
    };
    let head = probe_head_commit(&repo)?;
    let mut own = vec!["--exclude=refs/remotes/*", "--all"];
    if head {
        own.push("HEAD");
    }
    let unpushed = only_here(&own)?;
    if !unpushed.is_empty() {
        let who = if proof.is_empty() && silent.is_empty() { "it has no remote".to_owned() } else { silent.join("; ") };
        return Err(format!(
            "{} has {} local commit(s) that no remote is proven to hold ({}){}. A commit that was pushed counts once this clone knows the remote's present tips: git fetch --all --tags",
            known.display(),
            unpushed.len(),
            brief(&unpushed),
            if who.is_empty() { String::new() } else { format!(": {who}") }
        ));
    }
    let mut any = vec!["--all", "--reflog"];
    if head {
        any.push("HEAD");
    }
    let loose = only_here(&any)?;
    if !loose.is_empty() {
        let mut sorted = loose.clone();
        sorted.sort();
        let digest = fleetd_infra::crypto::sha256_hex(sorted.join("\n").as_bytes());
        losses.push(format!(
            "{} commit(s) that only a reflog or a remote-tracking ref still names, and no remote holds now ({}; set {})",
            loose.len(),
            brief(&loose),
            &digest[..12]
        ));
    }
    let refs_out = repo.git_read(
        &["for-each-ref", "--format=%(objectname) %(objecttype) %(refname)"],
        None,
        &GIT_STEERING_ENV,
        64 << 20,
    );
    if !refs_out.ok() {
        return Err(format!("git failed to list refs: {}", out_detail(&refs_out)));
    }
    let refs_err = non_hint_stderr(&refs_out.err_text());
    if !refs_err.is_empty() {
        return Err(format!("git failed to list refs cleanly: {refs_err}"));
    }
    for row in refs_out.text().lines().filter(|r| !r.is_empty()) {
        let mut cols = row.splitn(3, ' ');
        let (Some(sha), Some(kind), Some(name)) = (cols.next(), cols.next(), cols.next()) else {
            return Err(format!("git returned an unreadable ref row: {row:?}"));
        };
        if sha.is_empty() || kind.is_empty() || name.is_empty() {
            return Err(format!("git returned an incomplete ref row: {row:?}"));
        }
        if kind != "commit" && !held.contains(sha) {
            losses.push(format!("{name} ({sha}): a {kind} object no remote holds"));
        }
    }
    let lfs_dir = repo.root.join(".git/lfs/objects");
    match fs::symlink_metadata(&lfs_dir) {
        Ok(m) if m.is_dir() => {
            let (mut files, mut bytes, mut entries) = (0u64, 0u64, Vec::new());
            each_entry(&lfs_dir, &mut |p, meta| {
                if !meta.is_dir() {
                    files += 1;
                    bytes = bytes.saturating_add(meta.len());
                    let rel = p.strip_prefix(&lfs_dir).unwrap_or(p).display();
                    entries.push(format!("{rel}\t{}", meta.len()));
                }
                Ok(())
            })?;
            entries.sort();
            let digest = fleetd_infra::crypto::sha256_hex(entries.join("\n").as_bytes());
            losses.push(format!(
                ".git/lfs/objects ({files} files, {bytes} bytes, set {}): large files, not checked against any server",
                &digest[..12]
            ));
        }
        Ok(_) => losses.push(".git/lfs/objects: unexpected LFS entry, not checked against any server".to_owned()),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
        Err(e) => return Err(format!("cannot inspect .git/lfs/objects: {e}")),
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
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            format!("{scheme}://{}/{path}", host.rsplit('@').next().unwrap_or(host))
        }
        None => url.to_owned(),
    }
}

/// Parse one `objects/info/alternates` line per git (`#` comments, blank lines, optional C-style quotes).
fn parse_alternate_line(raw: &str) -> Result<Option<PathBuf>, String> {
    let line = raw.strip_suffix('\r').unwrap_or(raw);
    if line.is_empty() || line.starts_with('#') {
        return Ok(None);
    }
    let Some(rest) = line.strip_prefix('"') else {
        return Ok(Some(PathBuf::from(line)));
    };
    let bytes = rest.as_bytes();
    let (mut out, mut i, mut closed) = (Vec::with_capacity(bytes.len()), 0, false);
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                if i + 1 != bytes.len() {
                    return Err(format!("trailing bytes after quoted alternates entry {raw:?}"));
                }
                closed = true;
                break;
            }
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return Err(format!("unterminated escape in alternates entry {raw:?}"));
                }
                match bytes[i] {
                    b'\\' => out.push(b'\\'),
                    b'"' => out.push(b'"'),
                    b'a' => out.push(0x07),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0c),
                    b'n' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'v' => out.push(0x0b),
                    c @ b'0'..=b'3'
                        if i + 2 < bytes.len()
                            && (b'0'..=b'7').contains(&bytes[i + 1])
                            && (b'0'..=b'7').contains(&bytes[i + 2]) =>
                    {
                        out.push(((c - b'0') << 6) | ((bytes[i + 1] - b'0') << 3) | (bytes[i + 2] - b'0'));
                        i += 2;
                    }
                    _ => return Err(format!("invalid escape in alternates entry {raw:?}")),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    if !closed {
        return Err(format!("unterminated quote in alternates entry {raw:?}"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(Some(PathBuf::from(std::ffi::OsString::from_vec(out))))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(out)
            .map(|s| Some(PathBuf::from(s)))
            .map_err(|e| format!("non-UTF-8 alternates entry {raw:?}: {e}"))
    }
}

/// Candidate `objects` directories for `repo` (bare, standalone `.git`, linked worktree `.git` file + `commondir`).
fn borrower_objects_dirs(repo: &Path) -> Result<Vec<PathBuf>, String> {
    let mut dirs = vec![repo.join("objects")];
    let dot_git = repo.join(".git");
    let meta = match fs::symlink_metadata(&dot_git) {
        Ok(m) => m,
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(dirs),
        Err(e) => return Err(format!("cannot inspect {}: {e}", dot_git.display())),
    };
    let resolve_gitdir = |path: &Path, is_file: bool| -> Result<PathBuf, String> {
        if !is_file {
            return Ok(path.to_path_buf());
        }
        let raw = fleetd_infra::fs::read_regular(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let text = std::str::from_utf8(&raw)
            .map_err(|e| format!("non-UTF-8 gitdir file {}: {e}", path.display()))?;
        let target = text
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("gitdir:"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("malformed gitdir file {}", path.display()))?;
        Ok(if Path::new(target).is_absolute() { PathBuf::from(target) } else { repo.join(target) })
    };
    let gitdir = if meta.file_type().is_symlink() {
        let target = fs::canonicalize(&dot_git)
            .map_err(|e| format!("cannot resolve symlink {}: {e}", dot_git.display()))?;
        let tmeta = fs::symlink_metadata(&target)
            .map_err(|e| format!("cannot stat {}: {e}", target.display()))?;
        resolve_gitdir(&target, tmeta.is_file())?
    } else if meta.is_dir() || meta.is_file() {
        resolve_gitdir(&dot_git, meta.is_file())?
    } else {
        return Err(format!("unexpected file type at {}", dot_git.display()));
    };
    dirs.push(gitdir.join("objects"));
    let commondir = gitdir.join("commondir");
    match fleetd_infra::fs::read_regular(&commondir) {
        Ok(raw) => {
            let text = std::str::from_utf8(&raw)
                .map_err(|e| format!("non-UTF-8 {}: {e}", commondir.display()))?;
            let rel = text.trim();
            if rel.is_empty() {
                return Err(format!("empty {}", commondir.display()));
            }
            let common = if Path::new(rel).is_absolute() { PathBuf::from(rel) } else { gitdir.join(rel) };
            dirs.push(common.join("objects"));
        }
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
        Err(e) => return Err(format!("cannot read {}: {e}", commondir.display())),
    }
    Ok(dirs)
}

/// Refuse if `repo` reads objects out of `lender` (`git clone --shared`), or if its `objects/info/alternates` cannot be
/// read or resolved (unknown lender fails closed). Relative lines resolve against the borrower's own `objects` directory.
fn check_not_borrowing(repo: &Path, lender: &Path) -> Result<(), String> {
    const MAX_ALT_DEPTH: usize = 5;
    let dirs = borrower_objects_dirs(repo).map_err(|e| {
        format!("cannot tell whether {} lends its objects to {}: {e}", lender.display(), repo.display())
    })?;
    let mut visited = BTreeSet::new();
    let mut queue: Vec<(PathBuf, usize)> = dirs.into_iter().map(|d| (d, 0)).collect();
    while let Some((objects_dir, depth)) = queue.pop() {
        let file = objects_dir.join("info/alternates");
        let raw = match fleetd_infra::fs::read_regular(&file) {
            Ok(raw) => raw,
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => continue,
            Err(e) => {
                return Err(format!(
                    "cannot tell whether {} lends its objects to {}: cannot read {} ({e})",
                    lender.display(),
                    repo.display(),
                    file.display()
                ));
            }
        };
        let text = std::str::from_utf8(&raw).map_err(|e| {
            format!(
                "cannot tell whether {} lends its objects to {}: non-UTF-8 {} ({e})",
                lender.display(),
                repo.display(),
                file.display()
            )
        })?;
        let canon_obj = fs::canonicalize(&objects_dir).ok();
        for line in text.lines() {
            let Some(entry) = parse_alternate_line(line).map_err(|e| {
                format!(
                    "cannot tell whether {} lends its objects to {}: {e} in {}",
                    lender.display(),
                    repo.display(),
                    file.display()
                )
            })? else {
                continue;
            };
            let resolved = if entry.is_absolute() { entry.clone() } else { objects_dir.join(&entry) };
            let lexical_hit = normalize_lexical(&resolved).starts_with(lender)
                || canon_obj.as_ref().is_some_and(|base| {
                    let joined = if entry.is_absolute() { entry.clone() } else { base.join(&entry) };
                    normalize_lexical(&joined).starts_with(lender)
                });
            if lexical_hit {
                return Err(format!(
                    "{} lends its objects to {}, which would break without it",
                    lender.display(),
                    repo.display()
                ));
            }
            let canon = fs::canonicalize(&resolved).map_err(|e| {
                format!(
                    "cannot tell whether {} lends its objects to {}: alternates entry {} in {} could not be resolved ({e})",
                    lender.display(),
                    repo.display(),
                    entry.display(),
                    file.display()
                )
            })?;
            if canon.starts_with(lender) {
                return Err(format!(
                    "{} lends its objects to {}, which would break without it",
                    lender.display(),
                    repo.display()
                ));
            }
            if visited.insert(canon.clone()) {
                if depth < MAX_ALT_DEPTH {
                    queue.push((canon, depth + 1));
                } else {
                    match fs::symlink_metadata(canon.join("info/alternates")) {
                        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {}
                        _ => {
                            return Err(format!(
                                "cannot tell whether {} lends its objects to {}: alternates chain exceeds depth {MAX_ALT_DEPTH} at {}",
                                lender.display(),
                                repo.display(),
                                canon.display()
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Refuse while a guarded repository borrows this clone's objects: `fab work clone --shared` makes such ones.
fn check_no_borrower(known: &Path, estate: &Path) -> Result<(), String> {
    let recorded = guardhooks::recorded(estate)
        .map_err(|e| format!("cannot read estate guard record in {}: {e}", estate.display()))?;
    for p in recorded {
        if p.as_path() == known || fs::canonicalize(&p).ok().as_deref() == Some(known) {
            continue;
        }
        check_not_borrowing(&p, known)?;
    }
    Ok(())
}

/// Hooks in the guard's folders that neither git's samples nor the guard put there.
fn own_hooks(real: &Path) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for venue in guardhooks::VENUES {
        let dir = real.join(".git").join(venue);
        let rows = match fs::read_dir(&dir) {
            Ok(rows) => rows,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("cannot read {}: {e}", dir.display())),
        };
        for entry in rows {
            let entry = entry.map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // The guard's own scanner folder is a dot folder; git's samples end in .sample.
            if name.ends_with(".sample") || name.starts_with(".fab-") {
                continue;
            }
            // fail-open-allow: a hook that does not read as a plain file is nobody's known one, so it is named
            match fleetd_infra::fs::read_regular(&entry.path()) {
                Ok(raw) => {
                    let text = String::from_utf8_lossy(&raw);
                    if !hooks::sealed(&text) && !hooks::managed(&text) {
                        let digest = fleetd_infra::crypto::sha256_hex(&raw);
                        out.push(format!(".git/{venue}/{name} ({}): a hook of its own", &digest[..12]));
                    }
                }
                Err(_) => out.push(format!(".git/{venue}/{name} (unreadable): a hook of its own")),
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Every ignored file, a folder that is ignored whole as one line with what it holds and the names in it that read like a
/// secret or a database. `git status` never shows any of these.
fn ignored_files(real: &Path) -> Result<Vec<String>, String> {
    let repo = scrubbed_repo(real);
    let list = git_ok(
        &repo,
        &["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"],
        "list ignored files",
    )?;
    let mut out = Vec::new();
    for rel in list.split('\0').filter(|r| !r.is_empty()) {
        let path = real.join(rel.trim_end_matches('/'));
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
        if !meta.is_dir() {
            out.push(format!("{rel} (ignored by git, {} bytes)", meta.len()));
            continue;
        }
        let (mut files, mut bytes, mut telling) = (0u64, 0u64, Vec::new());
        each_entry(&path, &mut |p, m| {
            if !m.is_dir() {
                files += 1;
                bytes = bytes.saturating_add(m.len());
                if telling_name(p) {
                    telling.push(p.strip_prefix(real).unwrap_or(p).display().to_string());
                }
            }
            Ok(())
        })?;
        telling.sort();
        let count = telling.len();
        telling.truncate(5);
        let telling = match count {
            0 => String::new(),
            _ => format!(", among them {}{}", telling.join(", "), if count > 5 { format!(" and {} more such", count - 5) } else { String::new() }),
        };
        out.push(format!("{rel} (ignored by git, {files} files, {bytes} bytes{telling})"));
    }
    out.sort();
    Ok(out)
}

/// A file name that reads like a secret or like data somebody made.
fn telling_name(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    name.starts_with(".env")
        || name.starts_with("id_")
        || [".db", ".sqlite", ".sqlite3", ".key", ".pem", ".p12", ".sql", ".jsonl", ".csv", ".parquet", ".safetensors", ".gguf"].iter().any(|end| name.ends_with(end))
}

/// A mount in the folder is somebody else's data, and a recursive delete walks into it.
fn check_no_mounts(real: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        // fail-open-allow: it does not; the error is the refusal
        let raw = fs::read_to_string("/proc/self/mountinfo").map_err(|e| format!("cannot read the mounts: {e}"))?;
        for at in raw.lines().filter_map(|l| l.split(' ').nth(4)) {
            let at = at.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\");
            if Path::new(&at).starts_with(real) {
                return Err(format!("{at} is a mount inside the clone; unmount it first"));
            }
        }
    }
    let _ = real;
    Ok(())
}

/// Refuse while a process stands in the folder, runs a program from it or holds a file of it open. Another user's process
/// does not read, and is not seen.
fn check_not_in_use(real: &Path) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    for entry in fs::read_dir("/proc").map_err(|e| format!("cannot read the processes: {e}"))?.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().filter(|n| n.bytes().all(|b| b.is_ascii_digit())) else { continue };
        let at = entry.path();
        let mut links = vec![at.join("cwd"), at.join("root"), at.join("exe")];
        // fail-open-allow: another user's process, or one that ended
        links.extend(fs::read_dir(at.join("fd")).into_iter().flatten().flatten().map(|fd| fd.path()));
        if let Some(to) = links.iter().filter_map(|l| fs::read_link(l).ok()).find(|to| to.starts_with(real)) {
            // fail-open-allow: the name only helps the reader; the refusal stands without it
            let comm = fs::read_to_string(at.join("comm")).unwrap_or_default();
            return Err(format!("process {pid} ({}) has {} open", comm.trim(), to.display()));
        }
    }
    let _ = real;
    Ok(())
}

/// The clone's repository. Its reads keep the user's own git configuration: a remote needs its credential helper.
fn scrubbed_repo(real: &Path) -> Repo {
    Repo::at(real)
}

fn out_detail(out: &super::git::Out) -> String {
    let detail = out.err_text();
    if detail.is_empty() { format!("rc {:?}", out.rc) } else { detail }
}

fn non_hint_stderr(err: &str) -> String {
    err.lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with("hint:"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Verify an optional git ref: `Ok(true)` if it resolves cleanly, `Ok(false)` ONLY on clean exit-1 absence with no
/// non-hint stderr, and `Err` naming `what` on any git error, timeout, or stderr warning.
fn probe_ref(repo: &Repo, spec: &str, what: &str) -> Result<bool, String> {
    let out = repo.git_read(&["rev-parse", "--verify", "-q", spec], None, &GIT_STEERING_ENV, 4096);
    let err = non_hint_stderr(&out.err_text());
    if out.ok() {
        if !err.is_empty() {
            return Err(format!("git failed to check {what}: {err}"));
        }
        return Ok(true);
    }
    if out.rc == Some(1) && err.is_empty() {
        return Ok(false);
    }
    let detail = if err.is_empty() { format!("rc {:?}", out.rc) } else { err };
    Err(format!("git failed to check {what}: {detail}"))
}

/// Whether `HEAD` resolves to a commit (`Ok(true)`), is a genuinely unborn symbolic branch (`Ok(false)`), or failed
/// to answer cleanly (`Err` naming `HEAD^{commit}`).
fn probe_head_commit(repo: &Repo) -> Result<bool, String> {
    if probe_ref(repo, "HEAD^{commit}", "HEAD^{commit}")? {
        return Ok(true);
    }
    let sym = repo.git_read(&["symbolic-ref", "-q", "HEAD"], None, &GIT_STEERING_ENV, 4096);
    let sym_err = non_hint_stderr(&sym.err_text());
    let sym_text = sym.text();
    let sym_ref = sym_text.trim();
    if sym.ok() && sym_err.is_empty() && sym_ref.starts_with("refs/") {
        let loose = repo.root.join(".git").join(sym_ref);
        return match fs::symlink_metadata(&loose) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Ok(_) => Err(format!(
                "git failed to check HEAD^{{commit}}: {sym_ref} exists on disk but did not resolve to a commit"
            )),
            Err(e) => Err(format!(
                "git failed to check HEAD^{{commit}}: cannot inspect {}: {e}",
                loose.display()
            )),
        };
    }
    let detail = if sym_err.is_empty() { format!("rc {:?}", sym.rc) } else { sym_err };
    Err(format!("git failed to check HEAD^{{commit}} (symbolic-ref HEAD: {detail})"))
}

fn git_ok(repo: &Repo, args: &[&str], what: &str) -> Result<String, String> {
    let out = repo.git_read(args, None, &GIT_STEERING_ENV, 16 << 20);
    if !out.ok() {
        return Err(format!("git failed to {what}: {}", out_detail(&out)));
    }
    Ok(out.text())
}

fn read_fleet_settings(global: &Path) -> (Vec<String>, Duration) {
    let settings = fleetd_store::SettingsDuty::new(global);
    let fold = settings.fold();
    let mut active = BTreeSet::new();
    if let Some(fleet) = fold.get("fleet") {
        for key in ["land.next.projects", "land.next.on"] {
            if let Some((val, _)) = fleet.lookup(key, None) {
                if let Some(arr) = fleetd_store::settings::val::to_serde(&val).as_array() {
                    for item in arr.iter().filter_map(|v| v.as_str()) {
                        let name = item.split('=').next().unwrap_or(item).trim();
                        if !name.is_empty() {
                            active.insert(name.to_owned());
                        }
                    }
                }
            }
        }
    }
    let wait_s = fold
        .get("fleet")
        .and_then(|p| p.lookup("projects.lock_wait_s", None))
        .map(|(v, _)| fleetd_store::settings::val::to_serde(&v))
        .and_then(|v| v.as_f64())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .unwrap_or(10.0);
    (active.into_iter().collect(), fleetd_infra::time::safe_duration_secs(wait_s))
}

/// Every entry below `root`, never through a symlink.
fn each_entry(root: &Path, see: &mut dyn FnMut(&Path, &fs::Metadata) -> Result<(), String>) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let rows = fs::read_dir(&dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
        for entry in rows {
            let path = entry.map_err(|e| format!("cannot read {}: {e}", dir.display()))?.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
            see(&path, &meta)?;
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(())
}

/// Walk the whole folder once: its bytes and files. Refuses another repository in it (its commits were not looked at), another
/// file system, and a folder the delete would stop at halfway.
fn walk_whole(real: &Path) -> Result<(u64, u64), String> {
    let dev = fs::symlink_metadata(real).map_err(|e| format!("cannot stat {}: {e}", real.display()))?.dev();
    let (own_git, mine) = (real.join(".git"), real_uid());
    let lifted: Vec<PathBuf> = guardhooks::VENUES.iter().map(|v| own_git.join(v)).collect();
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
        if path.parent() == Some(own_git.as_path()) && path.file_name().is_some_and(|n| n == "modules")
            && fs::read_dir(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?.next().is_some()
        {
            return Err(format!("{} holds submodule repositories, and their commits are not looked at", path.display()));
        }
        if meta.dev() != dev {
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

fn has_readonly_hooks(real: &Path) -> Result<bool, String> {
    for venue in guardhooks::VENUES {
        let dir = real.join(".git").join(venue);
        match fs::symlink_metadata(&dir) {
            Ok(m) if !m.file_type().is_symlink() && m.is_dir() => {
                if (m.permissions().mode() & 0o200) == 0 {
                    return Ok(true);
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot stat {}: {e}", dir.display())),
        }
    }
    Ok(false)
}

/// Lift read-only permissions inside `<clone>/.git/hooks` (and `.git/fab-hooks` if present, plus `.git`
/// if read-only) ONLY right before `remove_dir_all`. Never follows symlinks. `saved` gets `(path, old_mode)`
/// pairs in order of modification, also of a lift that stopped, so [`restore_saved_modes`] can put them back.
fn lift_hooks_modes(real: &Path, saved: &mut Vec<(PathBuf, u32)>) -> Result<(), String> {
    let dot_git = real.join(".git");
    lift_dir_write_bit(&dot_git, saved)?;
    for venue in guardhooks::VENUES {
        let hooks_dir = dot_git.join(venue);
        match fs::symlink_metadata(&hooks_dir) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!("refusing to chmod symlink {}", hooks_dir.display()));
            }
            Ok(m) if m.is_dir() => {
                lift_tree_no_follow(&hooks_dir, saved)?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot stat {}: {e}", hooks_dir.display())),
        }
    }
    Ok(())
}

// writes: <repository>/.git/hooks; asked fleetd commit-guard remove-clone --apply
fn lift_dir_write_bit(dir: &Path, saved: &mut Vec<(PathBuf, u32)>) -> Result<(), String> {
    let file = open_no_follow(dir, OpenOptions::new().read(true), true)
        .map_err(|e| format!("cannot open {}: {e}", dir.display()))?;
    let meta = file.metadata().map_err(|e| format!("cannot stat {}: {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    let old = meta.permissions().mode() & 0o7777;
    if (old & 0o200) == 0 {
        let next = old | 0o300;
        file.set_permissions(Permissions::from_mode(next))
            .map_err(|e| format!("cannot lift mode on {}: {e}", dir.display()))?;
        saved.push((dir.to_path_buf(), old));
    }
    Ok(())
}

// writes: <repository>/.git/hooks; asked fleetd commit-guard remove-clone --apply
fn lift_tree_no_follow(root: &Path, saved: &mut Vec<(PathBuf, u32)>) -> Result<(), String> {
    lift_dir_write_bit(root, saved)?;
    let rows = fs::read_dir(root).map_err(|e| format!("cannot read {}: {e}", root.display()))?;
    for entry in rows {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", root.display()))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot stat {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            lift_tree_no_follow(&path, saved)?;
        } else {
            let old = meta.permissions().mode() & 0o7777;
            if (old & 0o200) == 0 {
                let file = open_no_follow(&path, OpenOptions::new().read(true), false)
                    .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
                file.set_permissions(Permissions::from_mode(old | 0o200))
                    .map_err(|e| format!("cannot lift mode on {}: {e}", path.display()))?;
                saved.push((path, old));
            }
        }
    }
    Ok(())
}

// writes: <repository>/.git/hooks; asked fleetd commit-guard remove-clone --apply
fn restore_saved_modes(saved: &[(PathBuf, u32)]) {
    for (path, old) in saved.iter().rev() {
        let Ok(meta) = fs::symlink_metadata(path) else { continue };
        if meta.file_type().is_symlink() {
            continue;
        }
        // fail-open-allow: best-effort rollback of lifted hook mode on surviving paths when the clone is kept
        if let Ok(file) = open_no_follow(path, OpenOptions::new().read(true), meta.is_dir()) {
            let _ = file.set_permissions(Permissions::from_mode(*old));
        }
    }
}

fn human_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn real_uid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        // fail-open-allow: unreadable /proc/self/status falls back to effective uid (matches registry_write::real_uid)
        fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines().find_map(|l| {
                    l.strip_prefix("Uid:")
                        .and_then(|r| r.split_whitespace().next())
                        .and_then(|n| n.parse().ok())
                })
            })
            .unwrap_or_else(fleetd_infra::peer::effective_uid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        fleetd_infra::peer::effective_uid()
    }
}
