//! The class this closes: a new hook is installed by replacing the old one without ever running it, so a hook that
//! cannot run meets every commit and every push of that repository until someone notices. The trial runs the file that
//! would be written, so the failure is met here and the old hook stays.
//!
//! ## What counts as broken, and what does not
//!
//! A rung that REFUSES is the guard doing its work, so a refusal is never a reason to keep an old hook: a hook that
//! exits 0, refuses with a guard line, or refuses with its own `exit 2` NEED_FLEETD ran, and is met. What is broken is
//! a hook the shell itself could not run: it could not be started (no interpreter, not executable), or the shell could
//! not parse it (a syntax error with no guard line behind it). The rendered text never produces those on purpose — its
//! own refusals name the guard rung, not a shell error.
//!
//! ## Where it runs, and what it must not touch
//!
//! The throwaway repository is built under the system temporary directory, never inside a live repository, with the
//! environment cleared: no `GIT_DIR`, `GIT_INDEX_FILE` or ambient Git selector reaches it, `GIT_CONFIG_GLOBAL` is
//! `/dev/null` so no host configuration is read, and `HOME` and `TMPDIR` point into the throwaway folder. A hook that
//! records a refusal writes it beside its own git directory, which is the throwaway one.
//!
//! The trial is a note when it cannot judge (no `git`, no temporary directory): UNKNOWN is never a refusal, and a
//! guard that stops every install because `/tmp` is unwritable is worse than the day it ran.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use fleetd_infra::child::{self, Bounded};

/// The doors git runs before it changes anything. The trial tries these two, so a hook that cannot run is met where
/// every commit and every push would meet it; `post-commit` refuses nothing and `commit-msg` is a message door.
pub const TRIED_DOORS: [&str; 2] = ["pre-commit", "pre-push"];

/// One hook's bound. A throwaway repository holds one small file, so a hook still working after this is not one
/// anyone can wait for; the bound is a hang detector, not a performance budget.
const BOUND: Duration = Duration::from_secs(120);

/// The trial's answer: the lines each door printed, and the doors that could not be run with why.
type DoorTrial = (Vec<String>, Vec<(String, String)>);

/// The throwaway folder, dropped with everything in it.
struct Throwaway(PathBuf);

impl Drop for Throwaway {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Apply the cleared throwaway environment to `cmd`: no inherited Git selectors, no host Git config, throwaway `HOME`/`TMPDIR`.
fn clear_env(cmd: &mut Command, root: &Path) -> Result<(), String> {
    cmd.current_dir(root);
    cmd.env_clear();
    let home = root.to_str().ok_or("the throwaway path is not UTF-8")?.to_owned();
    for key in ["GIT_CONFIG_PARAMETERS", "GIT_CONFIG_COUNT", "GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_EXTERNAL_DIFF", "GIT_SSH", "GPG_AGENT_INFO"] {
        cmd.env_remove(key);
    }
    for (key, value) in [("PATH", std::env::var("PATH").unwrap_or_default()), ("HOME", home.clone()), ("TMPDIR", home),
        ("GIT_CONFIG_GLOBAL", "/dev/null".to_owned()), ("GIT_CONFIG_NOSYSTEM", "1".to_owned()), ("GIT_CONFIG_SYSTEM", "/dev/null".to_owned())] {
        cmd.env(key, value);
    }
    Ok(())
}

/// A git call in the throwaway repository: no inherited environment, no host configuration, its own `HOME`.
fn in_throwaway(root: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Bounded, String> {
    let mut cmd = Command::new("git");
    cmd.args(child::QUIET_GIT).args(args);
    clear_env(&mut cmd, root)?;
    // No `commit.gpgsign` from a host configuration is read: GIT_CONFIG_GLOBAL is /dev/null and GIT_CONFIG_NOSYSTEM is
    // set, so the throwaway commit signs nothing and needs no key this trial has no right to ask for.
    for (key, value) in [("GIT_AUTHOR_NAME", "Hook Trial"), ("GIT_AUTHOR_EMAIL", "hook-trial@localhost"),
        ("GIT_COMMITTER_NAME", "Hook Trial"), ("GIT_COMMITTER_EMAIL", "hook-trial@localhost")] {
        cmd.env(key, value);
    }
    child::capped(&mut cmd, stdin, BOUND, usize::MAX).map_err(|e| format!("git {}: {e}", args.join(" ")))
}

/// Parse the whole script without executing it (`<shell> -n <path>`) when the hook targets a POSIX shell.
/// Direct execution alone misses syntax errors after an early exit (e.g. NEED_FLEETD or an earlier refusing rung)
/// because POSIX `sh` parses top-level commands one at a time, and any `[fab ...]` note printed earlier on stderr
/// would mask a later parse error.
fn check_shell_syntax(root: &Path, path: &Path, text: &str) -> Result<Option<String>, String> {
    const SHELLS: [&str; 6] = ["sh", "dash", "bash", "ash", "ksh", "zsh"];
    fn base(p: &str) -> &str {
        Path::new(p).file_name().and_then(|n| n.to_str()).unwrap_or("")
    }
    let first = text.lines().next().unwrap_or("");
    let (prog, extra): (&str, Option<&str>) = if let Some(rest) = first.strip_prefix("#!") {
        let mut parts = rest.split_whitespace();
        let Some(p) = parts.next() else { return Ok(None); };
        if base(p) == "env" {
            let Some(sh) = parts.next().filter(|s| SHELLS.contains(&base(s))) else { return Ok(None); };
            (p, Some(sh))
        } else if SHELLS.contains(&base(p)) {
            (p, None)
        } else {
            return Ok(None);
        }
    } else {
        ("/bin/sh", None)
    };
    let mut cmd = Command::new(prog);
    if let Some(sh) = extra {
        cmd.arg(sh);
    }
    cmd.arg("-n").arg(path);
    clear_env(&mut cmd, root)?;
    let out = match child::capped(&mut cmd, None, BOUND, usize::MAX) {
        Ok(o) => o,
        Err(e) => return Ok(Some(format!("{} could not be parsed ({e})", path.display()))),
    };
    if !out.finished() {
        return Ok(None);
    }
    if !out.ok() {
        return Ok(Some(format!("cannot be parsed: {}", out.err_text().trim())));
    }
    Ok(None)
}

/// Run one placed hook the way git runs it: the hook file itself, with the arguments git hands it and its stdin, in
/// the throwaway repository and the cleared environment. A hook whose interpreter is missing, or whose file is not
/// executable, cannot even be started, and that is a spawn error here.
fn run_hook(root: &Path, path: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Bounded, String> {
    let mut cmd = Command::new(path);
    cmd.args(args);
    clear_env(&mut cmd, root)?;
    child::capped(&mut cmd, stdin, BOUND, usize::MAX).map_err(|e| format!("{} could not be started ({e})", path.display()))
}

/// Place one door's text where git runs it. The throwaway repository is the only one the trial knows, so every file
/// there is the installer's: git runs a hook only when it is executable, and a hook that is not is a hook git skips,
/// which would try nothing.
fn place(root: &Path, door: &str, text: &str) -> Result<PathBuf, String> {
    let path = root.join(".git").join("hooks").join(door);
    std::fs::write(&path, text).map_err(|e| format!("cannot place the trial {door}: {e}"))?;
    #[cfg(unix)]
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755))
        .map_err(|e| format!("cannot make the trial {door} executable: {e}"))?;
    Ok(path)
}

fn try_doors(root: &Path, tried: &[(&str, &String)]) -> Result<DoorTrial, String> {
    let mut lines = Vec::new();
    let mut broken: Vec<(String, String)> = Vec::new();
    for (door, text) in tried {
        let path = place(root, door, text)?;
        if let Some(why) = check_shell_syntax(root, &path, text)? {
            broken.push(((*door).to_owned(), format!("{door} cannot be run: {why}")));
            continue;
        }
        let trial_text = text.replace("if [ -x \"$user_hook\" ]; then", "if false && [ -x \"$user_hook\" ]; then");
        if trial_text != **text {
            let _ = place(root, door, &trial_text)?;
        }
        // Git runs pre-commit with no arguments; it runs pre-push with the remote name, the remote url, and the ref
        // lines (`<local ref> <local sha> <remote ref> <remote sha>`) on stdin. The trial hands each hook the same,
        // so what is judged is the hook git would run, never the plumbing around it: no remote is contacted.
        let stdin: Option<Vec<u8>> = if *door == "pre-push" {
            Some(b"refs/heads/main 0000000000000000000000000000000000000000 refs/heads/main 0000000000000000000000000000000000000000\n".to_vec())
        } else {
            None
        };
        let url = root.join("remote.git").to_string_lossy().into_owned();
        let args: Vec<&str> = if *door == "pre-push" { vec!["origin", url.as_str()] } else { vec![] };
        let out = match run_hook(root, &path, &args, stdin.as_deref()) {
            Ok(o) => o,
            // The hook could not even be started: no interpreter, or a file the shell will not run. That is broken.
            Err(e) => { broken.push(((*door).to_owned(), e)); continue; }
        };
        if !out.finished() {
            lines.push(format!("hook trial: {door} did not answer inside {}s, so it is not known to run", BOUND.as_secs()));
            continue;
        }
        let err = out.err_text();
        // A hook that ran answers: it exits 0, or it refuses with a guard line (`[fab <rung>] REFUSED`, or its own
        // `exit 2` NEED_FLEETD refusal). What is broken is a hook the shell itself could not run: not executable, no
        // program to run (126, 127), or a runtime syntax error.
        let parse_marker = err.contains("Syntax error") || err.contains("syntax error");
        let shell_could_not = out.code() == Some(126) || out.code() == Some(127)
            || (parse_marker && !err.contains("[fab "));
        if shell_could_not {
            broken.push(((*door).to_owned(), format!("{door} cannot be run: {}", err.trim())));
        } else {
            lines.push(format!("hook trial: {door} ran once on a throwaway repository and answered"));
        }
    }
    Ok((lines, broken))
}

/// The trials this process already ran, by the text of the tried doors with the repository's own hooks directory
/// taken out of it. A sweep renders the same hook for most of the repositories it arms, and each trial starts some
/// twenty processes; the same text runs the same way.
static TRIED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashMap<String, DoorTrial>>> = std::sync::LazyLock::new(Default::default);

/// `hooks` is the directory the new hooks would be written into: the hook already there is the one a hook that cannot
/// run must leave in place, so it is placed beside the new one and the trial names which git ran.
///
/// Try each rendered door that git runs before it changes anything, on one throwaway repository, once a process for each
/// distinct text ([`TRIED`]). `Ok` carries the lines
/// to print (a note where the trial could not judge); `Err` is the hook that cannot run, and the caller keeps the old
/// hook and says so.
pub fn run(rendered: &[(&'static str, String)], hooks: &Path) -> Result<Vec<String>, String> {
    let tried: Vec<(&str, &String)> = rendered.iter()
        .filter(|(door, _)| TRIED_DOORS.contains(door))
        .map(|(d, t)| (*d, t)).collect();
    if tried.is_empty() {
        return Ok(vec!["hook trial: no pre-commit or pre-push to try".into()]);
    }
    let dir = hooks.to_string_lossy();
    // The seal sums the hook's own text, the directory in it, so it is left out as the directory is.
    let same = |text: &str| text.lines().filter(|l| !l.starts_with(super::hooks::DIGEST)).collect::<Vec<_>>().join("\n").replace(dir.as_ref(), "\u{1}");
    let key = tried.iter().map(|(door, text)| format!("{door}\n{}", same(text))).collect::<Vec<_>>().join("\u{2}");
    let known = TRIED.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
    if let Some(trial) = known {
        return answer(trial, hooks);
    }
    let root = std::env::temp_dir().join(format!("fleet-hook-trial-{}-{:x}", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())));
    if let Err(e) = std::fs::create_dir_all(&root) {
        return Ok(vec![format!("hook trial: NOT JUDGED, the throwaway repository could not be built ({e}); the hooks are installed as planned")]);
    }
    let throwaway = Throwaway(root.clone());
    let init = match in_throwaway(&root, &["init", "-q", "-b", "main"], None) {
        Ok(o) => o,
        Err(e) => return Ok(vec![format!("hook trial: NOT JUDGED, {e}; the hooks are installed as planned")]),
    };
    if !init.ok() {
        return Ok(vec![format!("hook trial: NOT JUDGED, git init failed ({}); the hooks are installed as planned", init.err_text().trim())]);
    }
    let trial = try_doors(&root, &tried)?;
    drop(throwaway);
    TRIED.lock().unwrap_or_else(|e| e.into_inner()).insert(key, trial.clone());
    answer(trial, hooks)
}

/// What a trial says of the repository whose hooks are in `hooks`.
fn answer((lines, broken): DoorTrial, hooks: &Path) -> Result<Vec<String>, String> {
    if !broken.is_empty() {
        let msgs: Vec<String> = broken.into_iter().map(|(door, why)| {
            let kept = hooks.join(&door);
            // The trial names the hook that stays. The read goes through fleetd-infra, which carries its own error: an
            // unreadable hook is still the hook that stays, and the error is said rather than passed over.
            let kept_as = match fleetd_infra::fs::read_regular(&kept) {
                Ok(_) => format!("{} is kept as it is, nothing was written", kept.display()),
                Err(e) => format!("{} could not be read ({e}), and nothing was written", kept.display()),
            };
            format!("{why}; {kept_as}")
        }).collect();
        return Err(msgs.join("\n"));
    }
    Ok(lines)
}

