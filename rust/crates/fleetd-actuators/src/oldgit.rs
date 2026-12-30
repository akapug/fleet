//! A `git` a test hands to code under test through its program seam (fleetd-land's `git_bin`,
//! fire_cure's `program`): it exits 129 on any `--<flag>=` argument, as a git too old for the flag
//! does, and runs the real git for everything else.

use std::path::{Path, PathBuf};

/// Writes `dir/git`, an executable that refuses each `--<flag>=*` in `flags` and `exec`s the real git
/// (the first `git` on PATH) for all else, and answers its path.
pub fn refusing(dir: &Path, flags: &[&str]) -> PathBuf {
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("git"))
        .find(|p| p.is_file())
        .expect("a git on PATH");
    let arms = flags.iter().map(|f| format!("--{f}=*) echo \"error: unknown option: $a\" >&2; exit 129;;")).collect::<Vec<_>>().join(" ");
    let git = dir.join("git");
    std::fs::write(&git, format!("#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in {arms} esac; done\nexec '{}' \"$@\"\n", real.display())).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    git
}
