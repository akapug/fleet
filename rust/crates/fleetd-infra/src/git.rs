//! git as fleet asks it on its own behalf: the caller's `GIT_*` selection and its global config put aside, so a question
//! of a repository cannot be answered by whatever the caller's environment or `~/.gitconfig` happens to say.

use std::process::Command;

/// `bin -C at` for a question fleet asks on its own behalf: the caller's `GIT_*` selection and the global config put
/// aside, the repository's hooks, file monitor and `ext::` transport off, no optional lock taken and no missing object
/// fetched.
pub fn hardened(bin: impl AsRef<std::ffi::OsStr>, at: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(bin);
    for (name, _) in std::env::vars_os() {
        let n = name.to_string_lossy();
        if n.starts_with("GIT_") && n != "GIT_CEILING_DIRECTORIES" {
            cmd.env_remove(&name);
        }
    }
    cmd.arg("-C")
        .arg(at)
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "protocol.ext.allow=never"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_callers_git_selection_and_global_config_are_put_aside() {
        // danger: git-rce: without this test a repository's own core.hooksPath or fsmonitor runs when fleet asks it a
        // question, and the caller's GIT_DIR or global config answers for a repository it did not name.
        let cmd = hardened("git", "/repo");
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(&args[..5], &["-C", "/repo", "-c", "core.fsmonitor=false", "-c"]);
        assert!(args.contains(&"core.hooksPath=/dev/null".to_string()));
        assert!(args.contains(&"protocol.ext.allow=never".to_string()));
        let envs: Vec<(String, Option<String>)> = cmd.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        for name in ["GIT_CONFIG_GLOBAL", "GIT_OPTIONAL_LOCKS", "GIT_TERMINAL_PROMPT", "GIT_NO_LAZY_FETCH"] {
            assert!(envs.iter().any(|(k, v)| k == name && v.is_some()), "{name} is set: {envs:?}");
        }
        assert!(envs.iter().any(|(k, v)| k == "GIT_CONFIG_GLOBAL" && v.as_deref() == Some("/dev/null")));
    }
}