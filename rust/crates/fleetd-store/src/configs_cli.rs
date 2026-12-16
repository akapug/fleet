//! Duty 11 `cli.run` bridge for `fleet configs edit` and `fleet configs restore`
//! (gen3 `fleetd/configsverb.py`, `rust/crates/fleetd-bin/src/cli_configs.rs`,
//! and `fleetd/configwrite.py` over `fleetd_infra::fs::configwrite`).
//!
//! `edit` saves stdin over one classified estate config file under the config writer's
//! exclusive flock and revision check, backing up the displaced bytes first.
//! `restore` puts a backup made by this writer back over the file its `.orig` sidecar names,
//! backing up what is there now first.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use fleetd_infra::argv::asks_help;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{configwrite, read_no_follow};
use serde_json::Value;

use crate::settings_ops::SettingsEngine;
use crate::store_obs;

/// Shipped settings read by `fleet configs edit|restore` (matches `shipped_fleet.json`).
pub(crate) const DEFAULTS: &str = r#"{"keys":{
    "owner_web.config_backups_dir": {"type":"text", "default":"~/.cache/fleet/config-backups"}
}}"#;

/// gen3 `fleetd/configsverb.py` `USAGE`.
const USAGE: &str = concat!(
    "usage: fleet configs edit <path>   (new content on stdin)\n",
    "       fleet configs restore <backup-path>\n",
    "edit saves stdin over one config file, restore puts one of its backups back: each backs the file up first, and refuses ",
    "when the file changed while it ran. The rest of `fleet configs` stays on the old release.",
);

const MAX_ORIG_BYTES: u64 = 1024 * 1024;
const MAX_PATH_BYTES: usize = 4096;
const DEFAULT_BACKUPS_DIR: &str = "~/.cache/fleet/config-backups";

struct Classified {
    path: PathBuf,
    typ: &'static str,
    revision: String,
}

fn usage_ok() -> CliAnswer {
    CliAnswer::out(0, USAGE.split('\n').map(String::from).collect())
}

fn refuse_lines(rc: i32, text: &str) -> CliAnswer {
    CliAnswer {
        lines: Vec::new(),
        notes: text.split('\n').map(String::from).collect(),
        rc,
    }
}

/// POSIX `os.path.normpath` for an already-joined path (handles `.`, `..`, and leading slashes).
fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let initial_slashes = if path.starts_with('/') {
        if path.starts_with("//") && !path.starts_with("///") {
            2
        } else {
            1
        }
    } else {
        0
    };
    let mut comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".."
            || (initial_slashes == 0 && comps.is_empty())
            || comps.last().copied() == Some("..")
        {
            comps.push(comp);
        } else if !comps.is_empty() {
            comps.pop();
        }
    }
    let prefix = "/".repeat(initial_slashes);
    let body = comps.join("/");
    if prefix.is_empty() && body.is_empty() {
        ".".to_string()
    } else {
        format!("{prefix}{body}")
    }
}

/// `os.path.normpath(os.path.join(cwd or "/", os.path.expanduser(word)))`.
fn full_path(cwd: Option<&str>, word: &str, user_home: Option<&Path>) -> String {
    let expanded = if word == "~" || word.starts_with("~/") {
        configwrite::expand_path(word, user_home)
            .to_string_lossy()
            .into_owned()
    } else {
        word.to_string()
    };
    let base = cwd.filter(|s| !s.is_empty()).unwrap_or("/");
    let joined = if expanded.starts_with('/') {
        expanded
    } else if base.ends_with('/') {
        format!("{base}{expanded}")
    } else {
        format!("{base}/{expanded}")
    };
    posix_normpath(&joined)
}

fn user_home_for(state_root: &Path) -> Option<PathBuf> {
    let fh = store_obs::fleet_home(state_root);
    fh.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| store_obs::home_dir().map(PathBuf::from))
}

fn backups_dir(state_root: &Path, settings: &SettingsEngine, now: f64) -> PathBuf {
    let raw = settings
        .get("owner_web.config_backups_dir", None, now)
        .ok()
        .and_then(|r| r.value.as_str().map(str::to_string))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_BACKUPS_DIR.to_string());
    let home = user_home_for(state_root);
    configwrite::expand_path(&raw, home.as_deref())
}

fn orig_sidecar_path(backup: &Path) -> PathBuf {
    let mut os = OsString::from(backup.as_os_str());
    os.push(".orig");
    PathBuf::from(os)
}

/// Read `<backup>.orig` (bounded, `O_NOFOLLOW`) and return its `orig` string if absolute.
fn read_orig(backup: &Path) -> Option<String> {
    let orig_path = orig_sidecar_path(backup);
    let (buf, truncated) = read_no_follow(&orig_path, MAX_ORIG_BYTES, false).ok()?;
    if truncated {
        return None;
    }
    let text = String::from_utf8(buf).ok()?;
    let doc: Value = serde_json::from_str(&text).ok()?;
    let orig = doc.as_object()?.get("orig")?.as_str()?;
    orig.starts_with('/').then(|| orig.to_string())
}

fn config_kind(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("json") => Some("json"),
        Some("toml") => Some("toml"),
        Some("yaml" | "yml") => Some("yaml"),
        Some("md") => Some("md"),
        Some("ini" | "conf" | "cfg") => Some("ini"),
        Some("txt") => Some("text"),
        _ => None,
    }
}

fn is_secret_filename(path: &Path) -> bool {
    let lower = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    lower.ends_with(".key")
        || lower.ends_with(".pem")
        || lower.starts_with(".env")
        || lower.contains("secret")
        || lower.contains("token")
        || lower.contains("credentials")
        || matches!(
            lower.as_str(),
            "auth.json" | "ownerweb.json" | "ownerweb.token" | "owner-sessions.json"
        )
}

fn is_project_modules_json(fleet_home: &Path, path: &Path) -> bool {
    if path.file_name().and_then(|n| n.to_str()) != Some("modules.json") {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let project = parent.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if project.is_empty() || project.starts_with('.') || project == "_global" {
        return false;
    }
    let canon_home = fs::canonicalize(fleet_home).ok();
    parent.parent() == Some(fleet_home)
        || canon_home
            .as_deref()
            .is_some_and(|ch| parent.parent() == Some(ch))
}

fn is_under_run_dir(root: &Path, path: &Path) -> bool {
    path.starts_with(root.join("run"))
}

/// Estate config classifier gate + `configwrite::read` (gen3 `ownerforms.config_read` +
/// gen5's estate fence from `fleetd-console`).
fn classify_and_read(
    state_root: &Path,
    front_state_root: Option<&Path>,
    raw_path: &str,
) -> Result<Classified, String> {
    if raw_path.is_empty()
        || raw_path.len() > MAX_PATH_BYTES
        || raw_path.contains(['\n', '\r', '\0'])
        || !raw_path.starts_with('/')
    {
        return Err("say which file: its full path as Configs lists it".into());
    }
    let path = PathBuf::from(raw_path);
    let Some(typ) = config_kind(&path) else {
        return Err("Not opened: path is not a recognized config file".into());
    };
    if is_secret_filename(&path) {
        return Err("Not opened: credential or secret files are refused".into());
    }
    let fleet_home = store_obs::fleet_home(state_root);
    let roots: Vec<&Path> = [Some(state_root), Some(fleet_home.as_path()), front_state_root]
        .into_iter()
        .flatten()
        .collect();
    if roots.iter().any(|r| is_under_run_dir(r, &path)) {
        return Err("Not opened: runtime auth files are refused".into());
    }
    let canon_roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| fs::canonicalize(r).ok())
        .collect();
    let canon = match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err("Not opened: symlink config paths are refused".into());
            }
            fs::canonicalize(&path).map_err(|e| format!("Not opened: {e}"))?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let parent = path
                .parent()
                .ok_or_else(|| "Not opened: the config file's folder does not exist".to_string())?;
            let leaf = path
                .file_name()
                .ok_or_else(|| "Not opened: the config path names no file".to_string())?;
            let canon_parent = fs::canonicalize(parent)
                .map_err(|_| "Not opened: the config file's folder does not exist".to_string())?;
            canon_parent.join(leaf)
        }
        Err(e) => return Err(format!("Not opened: {e}")),
    };
    if !canon_roots.iter().any(|r| canon.starts_with(r)) {
        return Err("Not opened: path is outside the fleet estate".into());
    }
    if canon_roots.iter().any(|r| is_under_run_dir(r, &canon))
        || is_secret_filename(&canon)
        || config_kind(&canon).is_none()
    {
        return Err("Not opened: credential or secret files are refused".into());
    }
    if is_project_modules_json(&fleet_home, &path) || is_project_modules_json(&fleet_home, &canon) {
        return Err(
            "read-only: fleet's per-project module config; use `fleet modules apply` for its schema and change log"
                .into(),
        );
    }
    let read = configwrite::read(&canon).map_err(|e| format!("Not opened: {}", e.message))?;
    if read.newline == configwrite::Newline::Mixed {
        return Err("read-only: a file with mixed newline styles is read only".into());
    }
    Ok(Classified {
        path: canon,
        typ,
        revision: read.revision,
    })
}

/// gen3 `configwrite.py::backup_of`: verify `backup` belongs to `backups_dir` and names
/// `expected_orig` in its `.orig` sidecar, then read its non-empty UTF-8 body safely.
fn read_backup_content(
    backup: &Path,
    expected_orig: &Path,
    backups_dir: &Path,
) -> Result<String, String> {
    let leaf = backup.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !backup.is_absolute()
        || leaf.ends_with(".orig")
        || leaf.starts_with('.')
        || fs::symlink_metadata(backup).is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err("not a backup this writer made".into());
    }
    let root = fs::canonicalize(backups_dir)
        .map_err(|_| "not a backup this writer made".to_string())?;
    let backup_canon = fs::canonicalize(backup)
        .map_err(|_| "not a backup this writer made".to_string())?;
    if backup_canon.parent() != Some(root.as_path()) {
        return Err("not a backup this writer made".into());
    }
    let Some(orig) = read_orig(&backup_canon) else {
        return Err("the backup's record does not read".into());
    };
    let orig_matches = Path::new(&orig) == expected_orig
        || fs::canonicalize(&orig).ok().as_deref() == Some(expected_orig);
    if !orig_matches {
        return Err("not a backup of that file".into());
    }
    let read = configwrite::read(&backup_canon)
        .map_err(|_| "the backup could not be read safely".to_string())?;
    if !read.exists {
        return Err("the backup is gone".into());
    }
    if read.content.is_empty() {
        return Err("the backup is empty; an empty file is never written".into());
    }
    Ok(read.content)
}

fn format_cw_err(err: &configwrite::CwError) -> String {
    if err.published {
        format!("outcome UNKNOWN: {}", err.message)
    } else {
        err.message.clone()
    }
}

/// Serve `fleet configs edit|restore` over `cli.run` (`words` starts with `"configs"`).
pub(crate) fn serve(
    state_root: &Path,
    front_state_root: Option<&Path>,
    settings: &SettingsEngine,
    words: &[String],
    cwd: Option<&str>,
    stdin: Option<&str>,
    now: f64,
) -> CliAnswer {
    let args = words.get(1..).unwrap_or(&[]);
    let verb = args.first().map(String::as_str).unwrap_or("");
    if asks_help(&args[..args.len().min(1)]) {
        return usage_ok();
    }
    if verb != "edit" && verb != "restore" {
        return refuse_lines(
            2,
            &format!("fleet configs {verb} only reads, and stays on the old release"),
        );
    }
    if asks_help(&args[1..]) {
        return usage_ok();
    }
    let who = format!("fleet configs {verb}");
    if args.len() != 2 {
        return refuse_lines(2, USAGE);
    }
    let backups = backups_dir(state_root, settings, now);
    let user_home = user_home_for(state_root);
    if verb == "edit" {
        let body = stdin.unwrap_or("");
        if body.is_empty() {
            return refuse_lines(
                2,
                &format!(
                    "{who}: empty stdin \u{2014} refusing to write an empty file over {}",
                    args[1]
                ),
            );
        }
        let target = full_path(cwd, &args[1], user_home.as_deref());
        let got = match classify_and_read(state_root, front_state_root, &target) {
            Ok(g) => g,
            Err(why) => return refuse_lines(1, &format!("{who}: {why}")),
        };
        return match configwrite::write(&got.path, body, &got.revision, got.typ, &backups) {
            Ok(wrote) => {
                let bak = wrote
                    .backup
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none \u{2014} new file".into());
                CliAnswer::out(
                    0,
                    vec![format!(
                        "fleet configs: wrote {} (backup: {bak})",
                        wrote.path.display()
                    )],
                )
            }
            Err(err) => refuse_lines(1, &format!("{who}: {}", format_cw_err(&err))),
        };
    }

    // verb == "restore"
    let backup_str = full_path(cwd, &args[1], user_home.as_deref());
    let backup = Path::new(&backup_str);
    let Some(orig) = read_orig(backup) else {
        return refuse_lines(1, &format!("{who}: unknown backup"));
    };
    let got = match classify_and_read(state_root, front_state_root, &orig) {
        Ok(g) => g,
        Err(why) => return refuse_lines(1, &format!("{who}: {why}")),
    };
    let content = match read_backup_content(backup, &got.path, &backups) {
        Ok(c) => c,
        Err(why) => return refuse_lines(1, &format!("{who}: {why}")),
    };
    match configwrite::write(&got.path, &content, &got.revision, got.typ, &backups) {
        Ok(wrote) => {
            let bak = wrote
                .backup
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "none".into());
            CliAnswer::out(
                0,
                vec![format!(
                    "fleet configs: restored {} (pre-restore backup: {bak})",
                    wrote.path.display()
                )],
            )
        }
        Err(err) => refuse_lines(1, &format!("{who}: {}", format_cw_err(&err))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normpath_matches_posix() {
        assert_eq!(posix_normpath("/a/b/../c/./d"), "/a/c/d");
        assert_eq!(posix_normpath("///a//b"), "/a/b");
        assert_eq!(posix_normpath("//a/b"), "//a/b");
        assert_eq!(full_path(Some("/tmp/dir"), "foo.json", None), "/tmp/dir/foo.json");
        assert_eq!(full_path(Some("/tmp/dir"), "/abs/bar", None), "/abs/bar");
        assert_eq!(
            full_path(Some("/tmp/dir"), "~/cfg.json", Some(Path::new("/u/me"))),
            "/u/me/cfg.json"
        );
    }
}
