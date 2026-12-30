//! Optional code-assistant command (`assistant.command`): opt-out (`["none"]`), binary lookup
//! across `PATH` and common user/Homebrew bin directories, and effective command resolution.
//!
//! Follows detect -> use-when-present -> degrade-without without hardcoding any private tool name:
//! - `["none"]` (case-insensitive single word): explicit opt-out, resolves to empty `[]`.
//! - `[]` (empty): unconfigured, resolves to empty `[]`.
//! - `[bin, ...]`: configured command; [`bin_available`] checks whether `bin` is executable on
//!   `PATH` or in standard per-user/Homebrew directories (`~/.local/bin`, `/opt/homebrew/bin`,
//!   `/usr/local/bin`).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Setting key naming the configured assistant command words.
pub const KEY: &str = "assistant.command";

/// Standard install directories checked when a daemon's `PATH` is minimal (systemd user unit,
/// macOS Homebrew).
const EXTRA_BIN_DIRS: &[&str] = &["~/.local/bin", "/opt/homebrew/bin", "/usr/local/bin"];

/// Whether `configured` is an explicit opt-out (`["none"]`, case-insensitive).
pub fn is_opt_out(configured: &[String]) -> bool {
    configured.len() == 1 && configured[0].trim().eq_ignore_ascii_case("none")
}

/// Effective command words after honoring `["none"]` opt-out and trimming empty words.
pub fn effective_command(configured: &[String]) -> Vec<String> {
    if is_opt_out(configured) {
        return Vec::new();
    }
    configured
        .iter()
        .map(|w| w.trim())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether `path` is a regular file with any execute bit set (on Unix).
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Whether `name` resolves to an executable file on `path_env` or in standard user/Homebrew bin
/// directories (`~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`).
pub fn bin_available(name: &str, path_env: Option<&OsStr>, home: Option<&Path>) -> bool {
    find_bin(name, path_env, home).is_some()
}

/// Resolve `name` to its executable path on `path_env` or in standard user/Homebrew bin dirs.
pub fn find_bin(name: &str, path_env: Option<&OsStr>, home: Option<&Path>) -> Option<PathBuf> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if name.contains('/') {
        let expanded = crate::fs::configwrite::expand_path(name, home);
        return is_executable_file(&expanded).then_some(expanded);
    }
    if let Some(p) = path_env {
        if let Some(found) = std::env::split_paths(p)
            .map(|dir| dir.join(name))
            .find(|candidate| is_executable_file(candidate))
        {
            return Some(found);
        }
    }
    EXTRA_BIN_DIRS
        .iter()
        .map(|dir| crate::fs::configwrite::expand_path(dir, home).join(name))
        .find(|candidate| is_executable_file(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn opt_out_and_effective_command_behave_cleanly() {
        assert!(is_opt_out(&["none".into()]));
        assert!(is_opt_out(&[" NONE ".into()]));
        assert!(!is_opt_out(&[]));
        assert!(!is_opt_out(&["tool".into(), "pa".into()]));
        assert!(effective_command(&["none".into()]).is_empty());
        assert!(effective_command(&[]).is_empty());
        assert_eq!(effective_command(&["tool".into(), "pa".into()]), ["tool", "pa"]);
    }

    #[test]
    fn find_bin_checks_path_and_user_local_bin() {
        let root = std::env::temp_dir().join(format!("fleet-assistant-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let local_bin = root.join(".local/bin");
        let path_dir = root.join("custom-path");
        std::fs::create_dir_all(&local_bin).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();

        let in_local = local_bin.join("assist-local-test");
        std::fs::write(&in_local, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&in_local, std::fs::Permissions::from_mode(0o755)).unwrap();

        let in_path = path_dir.join("assist-path-test");
        std::fs::write(&in_path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&in_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(find_bin("assist-path-test", Some(path_dir.as_os_str()), Some(&root)), Some(in_path));
        assert_eq!(find_bin("assist-local-test", Some(OsStr::new("")), Some(&root)), Some(in_local));
        assert_eq!(find_bin("assist-missing-test", Some(path_dir.as_os_str()), Some(&root)), None);

        let _ = std::fs::remove_dir_all(&root);
    }
}
