//! The writable copy a launch loads in place of a plugin folder inside a sealed release ([`super::start_env::out_of_seal`]).
//!
//! Claude Code writes `.claude-plugin/types/` (a .gitignore, a tsconfig.json, claude-code*/index.d.ts) into every
//! plugin folder it loads or hot-reloads. Launches used to hand it the fleet-carry plugin straight from the release
//! (`<estate>/live/plugins/fleet-carry`), so a live seat wrote files the release manifest does not list, and the
//! release door's tamper check (fleetd-release door.rs `verify_artifact`, "unexpected extra file in sealed artifact")
//! then refused that release as a rollback target. The copy lives under the fleet state dir, one tree per release sha
//! ([`super::start_env::plugin_copy_dir`]); it is made only from files whose bytes match the release manifest's
//! digests, so a source that does not match is refused rather than copied. The harness's own writes land in the copy.
//! This is the start's only plugin write: start_env stays a pure read that a print or a dry run calls as a start does.

use super::start_env::{loadable, out_of_seal, plugin_copy_dir, release_manifest, sealed_plugin, SealedPlugin};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::LockGuard;
use serde_json::{Map, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// One manifest record under the plugin: its path below the plugin folder, whether it is a symlink, and its digest
/// (a file's bytes, or `symlink:<target>` as the door records a link).
struct Entry { sub: String, link: bool, sha256: String }

/// How long a start waits for another start that is building the same copy (a copy is a few files; a minute is a stuck
/// builder, and the start then loads nothing for that folder rather than a copy it did not check).
const COPY_LOCK_WAIT: Duration = Duration::from_secs(60);

/// Make (or keep) the writable copy of `folder` when it lives inside a sealed release, and name it. Ok(None) when the
/// folder lives outside every sealed release (it loads as it is). One start at a time builds a given copy: it holds an
/// exclusive lock beside it (`.<name>.lock`) and rechecks the copy under it, so a start that finds a copy another start
/// just made returns that one and never removes it (two seats of one release starting together used to each stage a
/// copy, and the later rename removed the copy the earlier start had already handed its harness). A copy is kept when
/// every file the manifest lists under the plugin still matches its digest (files the harness added are its own and
/// stay); only a copy that fails that check is replaced, whole, by one staged beside it. Err when the lock is not taken,
/// the release names no sha, its manifest records no per-file digests, or a source file does not match its digest: then
/// no copy is made, and [`loads`] leaves the folder out of the launch even when an older copy is still on disk.
pub fn ensure(global: &Path, folder: &str) -> Result<Option<PathBuf>, String> {
    let Some(sealed) = sealed_plugin(folder) else { return Ok(None) };
    let sealed = sealed?;
    let dest = plugin_copy_dir(global, &sealed);
    let entries = listed(&release_manifest(&sealed.release)?, &sealed)?;
    let parent = dest.parent().ok_or_else(|| format!("{} has no parent", dest.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let lock = parent.join(format!(".{name}.lock"));
    let _held = LockGuard::exclusive_until(&lock, Instant::now() + COPY_LOCK_WAIT, Duration::from_millis(50))
        .map_err(|e| format!("{}: the copy lock was not taken ({e})", lock.display()))?;
    if dest.is_dir() && matches(&dest, &entries).is_ok() { return Ok(Some(dest)); }
    // Under the lock no other start is staging this copy, so one stage name serves, and a stage a killed start left
    // behind is cleared rather than kept beside it.
    let stage = parent.join(format!(".stage-{name}"));
    if fs::symlink_metadata(&stage).is_ok() { fs::remove_dir_all(&stage).map_err(|e| format!("{}: {e}", stage.display()))?; }
    if let Err(why) = build(&sealed, &stage, &entries) {
        let _ = fs::remove_dir_all(&stage);
        return Err(why);
    }
    // A copy that no longer matches its manifest is replaced whole, never patched.
    if fs::symlink_metadata(&dest).is_ok() { fs::remove_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?; }
    fs::rename(&stage, &dest).map_err(|e| {
        let _ = fs::remove_dir_all(&stage);
        format!("{}: {e}", dest.display())
    })?;
    Ok(Some(dest))
}

/// What a launch hands the harness for the plugin folders a start decided ([`super::start_env::decided_sources`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Loads {
    /// The folders that load: one outside every sealed release as it is, a sealed one as the copy [`ensure`] returned.
    pub dirs: Vec<String>,
    /// The folders left out, each the path the launch would have loaded and why: a sealed folder whose copy was refused.
    pub left_out: Vec<(String, String)>,
}

impl Loads {
    /// `list` (a colon-separated plugin list a seat record saved) without the folders this launch left out: a list saved
    /// while a copy loaded names that copy, and a copy whose rebuild was refused must not ride back in through it.
    pub fn without_left_out(&self, list: &str) -> String {
        list.split(':').filter(|dir| !self.left_out.iter().any(|(at, _)| at == dir)).collect::<Vec<_>>().join(":")
    }
}

/// Make each decided folder loadable ([`ensure`]) and keep only those that are: the one list both launch paths (the
/// computed list and the merge with a saved one) take, so a copy a failed ensure left on disk is never loaded.
pub fn loads(global: &Path, sources: Vec<String>) -> Loads {
    let mut out = Loads::default();
    for folder in sources {
        match ensure(global, &folder) {
            Ok(copy) => out.dirs.extend(loadable([copy.map_or(folder, |c| c.to_string_lossy().into_owned())])),
            Err(why) => {
                let at = out_of_seal(global, folder.clone());
                let why = format!("plugin {folder} is left out of this launch: {why}");
                out.left_out.push((if at.is_empty() { folder } else { at }, why));
            }
        }
    }
    out
}

/// The manifest's records under the plugin folder, each a file or a symlink with a contained relative path.
fn listed(manifest: &Map<String, Value>, sealed: &SealedPlugin) -> Result<Vec<Entry>, String> {
    let digests = manifest.get("record_digests").and_then(Value::as_object)
        .ok_or_else(|| format!("the manifest of {} records no per-file digests, so {} is not copied", sealed.release.display(), sealed.rel))?;
    let prefix = format!("{}/", sealed.rel);
    let mut out = Vec::new();
    for (key, rec) in digests {
        let Some(sub) = key.strip_prefix(&prefix) else { continue };
        let kind = rec.get("kind").and_then(Value::as_str).unwrap_or("");
        let sha256 = rec.get("sha256").and_then(Value::as_str).unwrap_or("");
        let contained = !sub.is_empty() && sub.split('/').all(|p| !p.is_empty() && p != "." && p != "..");
        if !contained || sha256.is_empty() || !matches!(kind, "file" | "symlink") {
            return Err(format!("manifest record {key} of {} is not a copyable file record", sealed.release.display()));
        }
        out.push(Entry { sub: sub.to_owned(), link: kind == "symlink", sha256: sha256.to_owned() });
    }
    if out.is_empty() { return Err(format!("the manifest of {} lists nothing under {}", sealed.release.display(), sealed.rel)); }
    Ok(out)
}

/// The digest the door records for the entry at `path`.
fn digest_at(path: &Path, link: bool) -> Result<String, String> {
    if link {
        let target = fs::read_link(path).map_err(|e| format!("{}: {e}", path.display()))?;
        return Ok(sha256_hex(format!("symlink:{}", target.to_string_lossy()).as_bytes()));
    }
    fleetd_infra::fs::read_regular(path).map(|bytes| sha256_hex(&bytes)).map_err(|e| format!("{}: {e}", path.display()))
}

/// Every listed entry under `dest` matches its manifest digest.
fn matches(dest: &Path, entries: &[Entry]) -> Result<(), String> {
    for e in entries {
        let at = dest.join(&e.sub);
        if digest_at(&at, e.link)? != e.sha256 { return Err(format!("{} does not match its manifest digest", at.display())); }
    }
    Ok(())
}

/// Copy every listed entry from the release into `stage`, refusing the first source whose digest does not match.
fn build(sealed: &SealedPlugin, stage: &Path, entries: &[Entry]) -> Result<(), String> {
    let source = sealed.release.join(&sealed.rel);
    for e in entries {
        let (from, to) = (source.join(&e.sub), stage.join(&e.sub));
        if let Some(dir) = to.parent() { fs::create_dir_all(dir).map_err(|err| format!("{}: {err}", dir.display()))?; }
        let refused = || format!("refused: {} does not match the digest its release manifest records", from.display());
        if e.link {
            if digest_at(&from, true)? != e.sha256 { return Err(refused()); }
            let target = fs::read_link(&from).map_err(|err| format!("{}: {err}", from.display()))?;
            std::os::unix::fs::symlink(&target, &to).map_err(|err| format!("{}: {err}", to.display()))?;
            continue;
        }
        let bytes = fleetd_infra::fs::read_regular(&from).map_err(|err| format!("{}: {err}", from.display()))?;
        if sha256_hex(&bytes) != e.sha256 { return Err(refused()); }
        fs::write(&to, &bytes).map_err(|err| format!("{}: {err}", to.display()))?;
        // The release's own mode bits (an executable hook stays executable), writable by its owner: the copy is not sealed.
        let mode = fs::symlink_metadata(&from).map_err(|err| format!("{}: {err}", from.display()))?.permissions().mode() & 0o7777;
        fs::set_permissions(&to, fs::Permissions::from_mode(mode | 0o200)).map_err(|err| format!("{}: {err}", to.display()))?;
    }
    Ok(())
}
