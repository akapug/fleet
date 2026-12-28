//! A seat's checkout must be trusted in its vendor CLI's own trust file before the CLI's TUI
//! launches, or the harness parks on the trust question and the seat is dead until a hand answers.
//! The writes go through [`fleetd_infra::fs::configwrite`]: the file's revision must be the one
//! read, the displaced bytes are backed up, and a `conflict` is retried a bounded number of times.
//!
//! An entry the owner answered No for (present and not `trusted = true`) refuses and is left as
//! it is; owner No is never overwritten.

use crate::home;
use crate::recipe::{self, Lookup, Settings};
use crate::Error;
use fleetd_infra::fs::configwrite::{self, Unsaved};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const VENDOR_TRUST_KEY: &str = "seats.vendor_cli_trust_file";
/// `_git_says`'s `timeout=20`.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(20);

pub struct VendorHome<'a> {
    /// The settings the `seats.vendor_cli_trust_file` word list and `owner_web.config_backups_dir`
    /// are read from.
    pub settings: &'a dyn Settings,
    /// The fleet home (`home.fleet_home`); its parent is the launch's user home when the seat is
    /// not isolated.
    pub fleet_home: &'a Path,
    /// `home.isolation["root"]` when the record's home carries one.
    pub isolation_root: Option<&'a Path>,
}

impl<'a> VendorHome<'a> {
    pub fn user_home(&self) -> &Path {
        self.isolation_root.unwrap_or_else(|| self.fleet_user())
    }

    fn fleet_user(&self) -> &Path {
        self.fleet_home.parent().unwrap_or_else(|| Path::new("/"))
    }

    pub fn backups_dir(&self) -> Result<PathBuf, Error> {
        match self.settings.setting("owner_web.config_backups_dir") {
            Lookup::Value(serde_json::Value::String(word)) => Ok(configwrite::expand_path(&word, Some(self.fleet_user()))),
            Lookup::Value(other) => Err(Error::unreadable(format!("owner_web.config_backups_dir is not a path: {other}"))),
            Lookup::Absent => Err(Error::unreadable("owner_web.config_backups_dir is not in this home's catalog")),
            Lookup::Unreadable(why) => Err(Error::unreadable(format!("owner_web.config_backups_dir: {why}"))),
        }
    }
}

fn rstr<'a>(record: &'a serde_json::Map<String, serde_json::Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(|v| v.as_str())
}

fn real_or(path: &Path) -> PathBuf { realpath(path).unwrap_or_else(|| path.to_path_buf()) }

pub(crate) fn vendor_cli(record: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    recipe::vendor_comm(record).map(|comm| comm.rsplit('/').next().unwrap_or(&comm).to_owned())
}

fn vendor_worktree(record: &serde_json::Map<String, serde_json::Value>) -> Result<PathBuf, Error> {
    let seat = rstr(record, "seat").unwrap_or("");
    let cli = vendor_cli(record).or_else(|| rstr(record, "cli").map(str::to_owned)).unwrap_or_else(|| "the CLI".to_owned());
    let words = recipe::split_words(rstr(record, "agent_cmd").unwrap_or("")).unwrap_or_default();
    if let Some(i) = words.iter().position(|w| w == "cd") {
        if i + 1 < words.len() && !words[i + 1].starts_with('-') {
            let path = &words[i + 1];
            if Path::new(path).is_absolute() && (normalize_slashes(path) == path.trim_end_matches('/') || path == "/") {
                return Ok(real_or(Path::new(path)));
            }
            return Err(Error::refused(format!("{seat}: {cli}'s command cd is not a clean absolute path; cannot trust its worktree")));
        }
        return Err(Error::refused(format!("{seat}: {cli}'s cd is not one explicit path; cannot trust its worktree")));
    }
    match rstr(record, "worktree") {
        Some(p) if !p.is_empty() && Path::new(p).is_absolute() && !p.contains('\0') => Ok(real_or(Path::new(p))),
        _ => Err(Error::refused(format!("{seat}: no exact worktree for {cli}'s workspace trust entry"))),
    }
}

/// `os.path.normpath(path) == path.rstrip(os.sep)` for a `/`-rooted spelling: no `.`, `..` or
/// doubled separators (the only shapes a clean absolute cd may carry).
fn normalize_slashes(path: &str) -> String {
    let norm = crate::pytext::normpath(path);
    if path.starts_with('/') { norm } else { norm[1..].to_owned() }
}

/// `os.path.realpath` for a path that need not exist (its existing parent is resolved and the
/// name re-joined), the same helper `home.rs` keeps private. A parent that does not resolve falls
/// back to the spelled path, as `os.path.realpath` still answers one.
fn realpath(path: &Path) -> Option<PathBuf> {
    if let Ok(real) = fs::canonicalize(path) { return Some(real); }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(real) = fs::canonicalize(parent) { return Some(real.join(name)); }
    }
    path.is_absolute().then(|| path.to_path_buf())
}

pub fn trust_file(home: &VendorHome<'_>, cli: &str) -> Result<PathBuf, Error> {
    let where_ = recipe::keyed(home.settings, VENDOR_TRUST_KEY, cli)?
        .ok_or_else(|| Error::refused(format!("{VENDOR_TRUST_KEY} has no {cli}= word: {cli}'s workspace-trust file is unnamed")))?;
    let path = configwrite::expand_path(&where_, Some(home.user_home()));
    if !path.is_absolute() {
        return Err(Error::refused(format!("{cli}'s workspace-trust file is not absolute: {}", path.display())));
    }
    if let Some(parent) = path.parent().filter(|p| !p.exists()) {
        home::create_private_dir(parent)
            .map_err(|err| Error::refused(format!("{cli}'s workspace-trust directory cannot be prepared safely: {err}")))?;
    }
    Ok(path)
}

pub fn ensure_agy_workspace(
    record: &serde_json::Map<String, serde_json::Value>,
    home: &VendorHome<'_>,
) -> Result<Option<PathBuf>, Error> {
    if vendor_cli(record).as_deref() != Some("agy") { return Ok(None); }
    let (path, worktree, backups) = (real_or(&trust_file(home, "agy")?), vendor_worktree(record)?, home.backups_dir()?);
    save_trust(&path, "json", "its trust file", &backups, |got| {
        let mut doc: serde_json::Value = if got.exists {
            let doc: serde_json::Value = serde_json::from_str(&got.content)
                .map_err(|e| Error::refused(format!("{} is not JSON ({e})", path.display())))?;
            if !doc.is_object() { return Err(Error::refused(format!("{} is not a JSON object", path.display()))); }
            doc
        } else { serde_json::json!({}) };
        let folders = doc.get("trustedWorkspaces").cloned().unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
        let list = folders.as_array().filter(|l| l.iter().all(|f| f.is_string()))
            .ok_or_else(|| Error::refused(format!("{}: trustedWorkspaces is not a list of strings; left unchanged", path.display())))?;
        let worktree_text = worktree.to_string_lossy().to_string();
        if list.iter().any(|f| f.as_str() == Some(worktree_text.as_str())) { return Ok(None); }
        let mut next = list.clone();
        next.push(serde_json::Value::String(worktree_text));
        doc["trustedWorkspaces"] = serde_json::Value::Array(next);
        let text = serde_json::to_string_pretty(&doc).map_err(|e| Error::unreadable(format!("the trust document will not encode: {e}")))?;
        Ok(Some(format!("{text}\n")))
    })
}

/// Bring the trust file at `path` to the text `change` answers ([`configwrite::update`]): the path when it was written.
/// `what` names the entry in a refusal.
// writes: ~/.gemini/antigravity-cli/settings.json, ~/.codex/config.toml, ~/.grok/trusted_folders.toml; asked fleet seat start
fn save_trust(
    path: &Path, typ: &str, what: &str, backups: &Path, change: impl FnMut(&configwrite::Read) -> Result<Option<String>, Error>,
) -> Result<Option<PathBuf>, Error> {
    configwrite::update(path, typ, backups, change).map(|wrote| wrote.map(|w| w.path)).map_err(|why| match why {
        Unsaved::Change(why) => why,
        Unsaved::Read(e) => Error::unreadable(format!("{} will not read: {}", path.display(), e.message)),
        Unsaved::Write(e) => Error::refused(format!("{}: {what} could not be written: {}", path.display(), e.message)),
    })
}

pub fn launch_target(start: &recipe::Start) -> Result<PathBuf, Error> {
    let cwd = start.cwd.as_str();
    let mut folder: Option<PathBuf> = None;
    if start.argv.len() >= 11
        && start.argv[1] == "-n"
        && start.argv[2] == "-u"
        && start.argv[4] == "--"
        && start.argv[6] == "seat-exec"
    {
        let bad = "the launch line's cd is not one clean absolute folder; its launch folder is unknown";
        let mut pos = 7;
        while pos < start.argv.len() {
            match start.argv[pos].as_str() {
                "--" => break,
                "--chdir" => {
                    let Some(dir) = start.argv.get(pos + 1) else { return Err(Error::refused(bad)); };
                    if !Path::new(dir).is_absolute() || dir.contains('\0') {
                        return Err(Error::refused(bad));
                    }
                    folder = Some(real_or(Path::new(dir)));
                    pos += 2;
                }
                "--uid" | "--env" => pos += 2,
                _ => break,
            }
        }
    }
    for i in 1..start.argv.len().saturating_sub(1) {
        if start.argv[i] != "-c"
            || !matches!(Path::new(&start.argv[i - 1]).file_name().and_then(|n| n.to_str()), Some("sh" | "bash" | "dash"))
        {
            continue;
        }
        let line = start.argv[i + 1].as_str();
        if line == recipe::ISOLATED_CHDIR_SH {
            let bad = "the launch line's cd is not one clean absolute folder; its launch folder is unknown";
            let Some(dir) = start.argv.get(i + 3).filter(|_| start.argv.get(i + 2).map(String::as_str) == Some("sh")) else {
                return Err(Error::refused(bad));
            };
            if !Path::new(dir).is_absolute() || dir.contains('\0') {
                return Err(Error::refused(bad));
            }
            folder = Some(real_or(Path::new(dir)));
            continue;
        }
        let words = recipe::split_words(line)
            .map_err(|e| Error::refused(format!("the launch line does not parse ({e}); its launch folder is unknown")))?;
        if words.first().map(String::as_str) == Some("cd") {
            let bad = "the launch line's cd is not one clean absolute folder; its launch folder is unknown";
            if words.len() < 3 || words[2] != "&&" || !Path::new(&words[1]).is_absolute() || words[1].contains('\0') {
                return Err(Error::refused(bad));
            }
            folder = realpath(Path::new(&words[1]));
        }
        break;
    }
    if !Path::new(cwd).is_absolute() {
        return folder.ok_or_else(|| Error::refused("the start names no absolute launch folder"));
    }
    let real_cwd = real_or(Path::new(cwd));
    if let Some(folder) = &folder {
        if *folder != real_cwd {
            return Err(Error::refused(format!("the launch line cds into {} but the start's cwd is {cwd}; launch folder mismatch", folder.display())));
        }
    }
    Ok(real_cwd)
}

pub fn git_says(folder: &Path) -> Result<(bool, PathBuf, PathBuf), Error> { git_says_with_timeout(folder, GIT_TIMEOUT) }

/// Same as [`git_says`], with an explicit subprocess timeout (tests pass a short bound so a hung
/// git stub proves timeout enforcement without waiting 20 s).
pub fn git_says_with_timeout(folder: &Path, timeout: Duration) -> Result<(bool, PathBuf, PathBuf), Error> {
    let inherited: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os().collect();
    git_says_with_env(folder, timeout, Path::new("git"), &inherited)
}

/// Same as [`git_says_with_timeout`], with an explicit `git_exe` and caller environment seam so
/// callers/tests can verify `GIT_*` scrubbing, `GIT_CEILING_DIRECTORIES` passthrough, and timeout
/// enforcement without mutating the process-wide environment.
pub fn git_says_with_env(
    folder: &Path,
    timeout: Duration,
    git_exe: &Path,
    inherited_env: &[(std::ffi::OsString, std::ffi::OsString)],
) -> Result<(bool, PathBuf, PathBuf), Error> {
    let mut cmd = Command::new(git_exe);
    cmd.arg("-C").arg(folder).args(["rev-parse", "--is-inside-work-tree", "--show-toplevel", "--path-format=absolute", "--git-common-dir"]);
    // gitident.scrub_git_env(keep=GIT_DISCOVERY_BOUNDS, extra={GIT_CONFIG_GLOBAL: /dev/null,
    // GIT_CONFIG_NOSYSTEM: 1}): every GIT_* goes but the ceiling bound, then the two pins land.
    cmd.env_clear();
    for (key, value) in inherited_env {
        let name = key.to_string_lossy();
        if !name.starts_with("GIT_") || name == "GIT_CEILING_DIRECTORIES" {
            cmd.env(key, value);
        }
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1");
    let ran = fleetd_infra::child::bounded(&mut cmd, None, timeout)
        .map_err(|e| Error::refused(format!("git rev-parse in {} did not run ({e})", folder.display())))?;
    let Some(status) = ran.status else {
        return Err(Error::refused(format!("git rev-parse in {} did not answer (timed out)", folder.display())));
    };
    let text = String::from_utf8_lossy(&ran.out);
    let lines: Vec<&str> = text.lines().collect();
    if !status.success() || lines.len() != 3 {
        let said = String::from_utf8_lossy(&ran.err);
        let said = said.trim();
        let detail = if said.is_empty() { status.code().map(|c| c.to_string()).unwrap_or_default() } else { said.chars().take(200).collect() };
        return Err(Error::refused(format!("git rev-parse in {} did not answer ({detail})", folder.display())));
    }
    Ok((lines[0].trim() == "true", real_or(Path::new(lines[1].trim())), real_or(Path::new(lines[2].trim()))))
}

fn grok_trust_root(folder: &Path) -> Result<PathBuf, Error> {
    let folder = real_or(folder);
    let top = home::checkout_top(&folder);
    if top.as_deref() != Some(folder.as_path()) {
        return Err(Error::refused(format!(
            "the launch folder {} is not the top of its checkout ({})",
            folder.display(), top.map_or_else(|| "none".into(), |t| t.display().to_string())
        )));
    }
    let dot = folder.join(".git");
    let root = if dot.is_dir() && !dot.is_symlink() {
        folder.clone()
    } else {
        let claimed = home::claimed_admin(&folder).ok_or_else(|| Error::refused(format!(
            "{} is no main checkout and no linked worktree of one; its trust root is unknown", folder.display()
        )))?;
        if let Some(why) = home::attested_member(&folder, &claimed.0, &claimed.1) {
            return Err(Error::refused(format!(
                "{} claims to be a worktree of {}, and the repository does not confirm it ({why})",
                folder.display(), claimed.1.display()
            )));
        }
        claimed.1
    };
    let (inside, toplevel, common) = git_says(&folder)?;
    if !inside || toplevel != folder || common != root.join(".git") {
        return Err(Error::refused(format!(
            "git in {} says inside={inside} toplevel={} common={}, not a work tree of {}; no trust was written",
            folder.display(), toplevel.display(), common.display(), root.display()
        )));
    }
    Ok(root)
}

/// The signature is the boundary: it takes the [`recipe::Start`] the launch is about to run, so
/// no hooks re-render and no add can reach it. `Some(path)` is the file written; `None` is "not
/// a grok record" or "already trusted". A folder with an entry that is not `trusted = true`
/// (the owner answered No) refuses and is left as it is.
pub fn ensure_grok_trust(
    record: &serde_json::Map<String, serde_json::Value>,
    home: &VendorHome<'_>,
    start: &recipe::Start,
) -> Result<Option<PathBuf>, Error> {
    if vendor_cli(record).as_deref() != Some("grok") { return Ok(None); }
    let (target, seat, recorded) = (launch_target(start)?, rstr(record, "seat").unwrap_or(""), rstr(record, "worktree"));
    let recorded_real = recorded.filter(|r| Path::new(r).is_absolute() && !r.contains('\0')).map(|r| real_or(Path::new(r)));
    if recorded_real.as_ref() != Some(&target) {
        return Err(Error::refused(format!(
            "{seat} launches in {}, which is not its recorded worktree {}; launch target mismatch, no trust was written",
            target.display(), recorded.unwrap_or("<none>")
        )));
    }
    let folder = grok_trust_root(&target)?;
    if folder.to_string_lossy().chars().any(|c| (c as u32) < 32) {
        return Err(Error::refused(format!("{seat}: its checkout path holds a control character; grok's trust entry is not written")));
    }
    let (path, backups) = (trust_file(home, "grok")?, home.backups_dir()?);
    save_trust(&path, "toml", "grok's trust entry", &backups, |got| {
        let text = if got.exists { got.content.as_str() } else { "" };
        let doc: toml::Table = toml::from_str(text)
            .map_err(|e| Error::refused(format!("{} is not TOML ({e}); left unchanged", path.display())))?;
        let folders = doc.get("folders").map(|v| {
            v.as_table().ok_or_else(|| Error::refused(format!("{}: folders is not a table; left unchanged", path.display())))
        }).transpose()?;
        let folder_key = folder.to_string_lossy().to_string();
        if let Some(entry) = folders.and_then(|t| t.get(folder_key.as_str())) {
            if entry.as_table().and_then(|t| t.get("trusted")).and_then(|v| v.as_bool()) == Some(true) { return Ok(None); }
            return Err(Error::refused(format!(
                "{}: grok's entry for {} is not trusted (answered No, or a shape fleet does not read); left unchanged",
                path.display(), folder.display()
            )));
        }
        let block = format!("[folders.{}]\ntrusted = true\ndecided_at = {}\n", toml_key(&folder_key), unix_now());
        let content = if text.trim().is_empty() { block } else { format!("{}\n\n{block}", text.trim_end_matches('\n')) };
        Ok(Some(content))
    })
}

/// Add `[projects."<worktree>"] trust_level = "trusted"` to codex's `config.toml` for THIS START
/// so the Codex CLI does not block on its interactive folder-trust dialog. Preserves all unrelated
/// TOML keys/comments through configwrite CAS + backup, and never overwrites an explicit non-trusted
/// decision (such as `trust_level = "untrusted"`).
pub fn ensure_codex_trust(
    record: &serde_json::Map<String, serde_json::Value>,
    home: &VendorHome<'_>,
    start: &recipe::Start,
) -> Result<Option<PathBuf>, Error> {
    if vendor_cli(record).as_deref() != Some("codex") { return Ok(None); }
    let (target, seat, recorded) = (launch_target(start)?, rstr(record, "seat").unwrap_or(""), rstr(record, "worktree"));
    let recorded_real = recorded.filter(|r| Path::new(r).is_absolute() && !r.contains('\0')).map(|r| real_or(Path::new(r)));
    if recorded_real.as_ref() != Some(&target) {
        return Err(Error::refused(format!(
            "{seat} launches in {}, which is not its recorded worktree {}; launch target mismatch, no trust was written",
            target.display(), recorded.unwrap_or("<none>")
        )));
    }
    if target.to_string_lossy().chars().any(|c| (c as u32) < 32) {
        return Err(Error::refused(format!("{seat}: its checkout path holds a control character; codex's trust entry is not written")));
    }
    let (path, backups) = (trust_file(home, "codex")?, home.backups_dir()?);
    save_trust(&path, "toml", "codex's trust entry", &backups, |got| {
        let text = if got.exists { got.content.as_str() } else { "" };
        let doc: toml::Table = toml::from_str(text)
            .map_err(|e| Error::refused(format!("{} is not TOML ({e}); left unchanged", path.display())))?;
        let projects = doc.get("projects").map(|v| {
            v.as_table().ok_or_else(|| Error::refused(format!("{}: projects is not a table; left unchanged", path.display())))
        }).transpose()?;
        let folder_key = target.to_string_lossy().to_string();
        if let Some(entry) = projects.and_then(|t| t.get(folder_key.as_str())) {
            if entry.as_table().and_then(|t| t.get("trust_level")).and_then(|v| v.as_str()) == Some("trusted") {
                return Ok(None);
            }
            return Err(Error::refused(format!(
                "{}: codex's entry for {} is not trusted (explicitly untrusted, or a shape fleet does not read); left unchanged",
                path.display(), target.display()
            )));
        }
        let block = format!("[projects.{}]\ntrust_level = \"trusted\"\n", toml_key(&folder_key));
        let content = if text.trim().is_empty() { block } else { format!("{}\n\n{block}", text.trim_end_matches('\n')) };
        Ok(Some(content))
    })
}

pub fn vendor_trust_at_launch(
    record: &serde_json::Map<String, serde_json::Value>,
    home: &VendorHome<'_>,
    start: &recipe::Start,
) -> Result<Option<PathBuf>, Error> {
    if rstr(record, "harness") != Some(recipe::VENDOR_CLI) { return Ok(None); }
    match vendor_cli(record).as_deref() {
        Some("grok") => ensure_grok_trust(record, home, start),
        Some("codex") => ensure_codex_trust(record, home, start),
        _ => Ok(None),
    }
}

fn is_seat_word(seat: &str) -> bool {
    let b = seat.as_bytes();
    !b.is_empty() && seat != "." && seat != ".." && b[0].is_ascii_alphanumeric()
        && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || matches!(*c, b'.' | b'_' | b'-'))
}

pub fn opencode_config_dir(
    record: &serde_json::Map<String, serde_json::Value>,
    seats_root: &Path,
) -> Result<PathBuf, Error> {
    let seat = rstr(record, "seat").unwrap_or("");
    if !is_seat_word(seat) { return Err(Error::refused(format!("opencode config: {seat:?} is no seat name"))); }
    let root = fs::canonicalize(seats_root).map_err(|e| Error::refused(format!("opencode config seats root {} cannot be resolved: {e}", seats_root.display())))?;
    let global = seats_root.parent().unwrap_or(seats_root);
    let target = crate::opencodestore::seat_folder(global, &root, seat).join("opencode").join("config");
    home::create_private_dir(&target).map_err(|e| Error::refused(format!("opencode config dir {} cannot be prepared inside the seat's own folder: {e}", target.display())))?;
    let real = fs::canonicalize(&target).map_err(|e| Error::refused(format!("opencode config dir {} cannot be resolved: {e}", target.display())))?;
    if real != target {
        return Err(Error::refused(format!("opencode config dir {} resolves to {}, outside the seat's own folder", target.display(), real.display())));
    }
    Ok(target)
}

// writes: fleet's own
pub fn ensure_opencode_config(
    record: &serde_json::Map<String, serde_json::Value>,
    settings: &dyn Settings,
    seats_root: &Path,
    model_override: Option<&str>,
    guide: Option<&Path>,
) -> Result<Option<PathBuf>, Error> {
    if vendor_cli(record).as_deref() != Some("opencode") { return Ok(None); }
    let seat = rstr(record, "seat").unwrap_or("");
    let chosen = model_override.filter(|s| !s.is_empty()).map(str::to_owned)
        .or_else(|| rstr(record, "model").filter(|s| !s.is_empty()).map(str::to_owned))
        .or(recipe::keyed(settings, "seats.vendor_cli_model", "opencode")?)
        .ok_or_else(|| Error::refused(format!("opencode config: {seat} names no model")))?;
    if let Some(shape) = recipe::keyed(settings, "seats.vendor_cli_model_regex", "opencode")? {
        let rx = fleetd_infra::regex::python(&format!("^(?:{shape})\\z")).map_err(|e| Error::refused(format!("opencode model regex invalid: {e}")))?;
        if !rx.is_match(&chosen) {
            return Err(Error::refused(format!("{seat}: model {chosen:?} is outside CLI 'opencode's models (seats.vendor_cli_model_regex {shape}); nothing was started")));
        }
    }
    let path = opencode_config_dir(record, seats_root)?.join("opencode.json");
    let mut config = serde_json::json!({"model": format!("opencode/{chosen}"), "autoupdate": false});
    if let Some(guide) = guide { config["instructions"] = serde_json::json!([guide]); }
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&config)
            .map_err(|e| Error::unreadable(format!("opencode config encode failed: {e}")))?
    );
    match fs::symlink_metadata(&path) {
        Ok(md) if md.file_type().is_symlink() => return Err(Error::refused(format!("opencode config {} is a symlink; refused", path.display()))),
        Ok(md) => {
            use std::os::unix::fs::PermissionsExt;
            if md.permissions().mode() & 0o777 == 0o600
                && fleetd_infra::fs::read_regular(&path).map_err(|e| Error::refused(format!("opencode config {} will not read: {e}", path.display())))? == body.as_bytes()
            { return Ok(None); }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::refused(format!("opencode config {} will not stat: {e}", path.display()))),
    }
    fleetd_infra::fs::replace_atomic(&path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| Error::refused(format!("opencode config {} was not written: {e}", path.display())))?;
    Ok(Some(path))
}

/// `json.dumps(folder, ensure_ascii=False)` as a TOML basic-string key body: the folder is
/// emitted quoted, so `[folders."<path>"]` parses back to the same key.
fn toml_key(folder: &str) -> String {
    let mut out = String::from("\"");
    for ch in folder.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}
