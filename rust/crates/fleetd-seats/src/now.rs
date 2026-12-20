//! Bounded continuity snapshots shared by `fleet now capture` and handoff hooks.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// The most of `now.md` (and of a session's reflex files) one call reads.
pub const MAX_READ_BYTES: u64 = 2 * 1024 * 1024;
/// now.py `_git`: read-only, killed at 3 s; each stream kept to this many bytes.
const GIT_WAIT: Duration = Duration::from_secs(3);
const GIT_PIPE_BYTES: usize = 64 * 1024;

/// Return the written path, or leave unreadable history untouched and report no snapshot.
pub fn capture(global: &Path, sid: &str, cwd: &str, project: Option<&str>, max_lines: usize) -> Option<PathBuf> {
    let mut block = snapshot(global, sid, cwd, project);
    let path = global.join("now.md");
    let mut old = old_lines(&path).ok()?;
    if !old.is_empty() {
        block.push(String::new());
        block.append(&mut old);
    }
    block.truncate(max_lines);
    let content = format!("{}\n", block.join("\n"));
    // pk.atomic_write: one rename, no sync, the file's mode the umask's (0o644 under the front's 022).
    fleetd_infra::fs::replace_unsynced(&path, content.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 }).ok()?;
    Some(path)
}

const GIT_SCRUB: &[&str] = &["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY", "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_COMMON_DIR", "GIT_PREFIX"];

/// now.py `_git`: the trimmed stdout of a read-only git call that exits zero inside its deadline, else None.
fn git(cwd: &str, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT)
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "protocol.ext.allow=never"])
        .arg("-C")
        .arg(cwd)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    for key in GIT_SCRUB {
        cmd.env_remove(key);
    }
    let done = fleetd_infra::child::capped(&mut cmd, None, GIT_WAIT, GIT_PIPE_BYTES).ok()?;
    done.ok().then(|| done.out_text().trim().to_owned())
}

/// Python `line.split(None, 1)[1]`: what follows the first whitespace run after the leading token.
fn second_field(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let rest = line[line.find(char::is_whitespace)?..].trim_start();
    (!rest.is_empty()).then_some(rest)
}

/// Python `str(value)` for a counter read from JSON.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
        Value::Null => "None".to_owned(),
        Value::Number(n) => n.as_f64().filter(|_| n.is_f64()).map_or_else(|| n.to_string(), fleetd_infra::pyjson::float_repr),
        other => fleetd_infra::pyjson::dumps_value(other, None, false),
    }
}

fn read_text(path: &Path) -> Option<String> {
    String::from_utf8(fleetd_infra::fs::read_no_follow(path, MAX_READ_BYTES, false).ok()?.0).ok()
}

/// now.py `snapshot`: one session's block, five lines at most; a source that does not read drops its line.
fn snapshot(global: &Path, sid: &str, cwd: &str, project: Option<&str>) -> Vec<String> {
    let stamp = fleetd_infra::time::UtcTimestamp::now().map(|t| t.format_utc_seconds()).unwrap_or_default();
    let short: String = (if sid.is_empty() { "-" } else { sid }).chars().take(8).collect();
    let mut lines = vec![format!("## {stamp} sid={short} project={}", project.filter(|p| !p.is_empty()).unwrap_or("-"))];
    let shown = if cwd.is_empty() { "-" } else { cwd };
    match (!cwd.is_empty()).then(|| git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"])).flatten() {
        None => lines.push(format!("   cwd {shown}  (no git)")),
        Some(branch) => {
            let porcelain = git(cwd, &["status", "--porcelain"]).unwrap_or_default();
            let changes: Vec<&str> = porcelain.lines().collect();
            let state = if changes.is_empty() { "clean".to_owned() } else { format!("dirty {}", changes.len()) };
            lines.push(format!("   cwd {shown}  branch {branch}  {state}"));
            if !changes.is_empty() {
                let changed: Vec<&str> = changes.iter().take(4).filter_map(|l| second_field(l)).collect();
                lines.push(format!("   changed: {}", changed.join(" ")));
            }
        }
    }
    if sid.is_empty() {
        return lines;
    }
    let key: String = sid.chars().map(|c| if c.is_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).take(80).collect();
    let folder = global.join(".state").join("reflex-state").join(key);
    if let Some(raw) = read_text(&folder.join("edit-targets.log")) {
        let mut seen: Vec<&str> = Vec::new();
        for name in raw.split('\n').rev() {
            if !name.is_empty() && !seen.contains(&name) {
                seen.push(name);
            }
            if seen.len() == 5 {
                break;
            }
        }
        if !seen.is_empty() {
            lines.push(format!("   edited: {}", seen.join(" ")));
        }
    }
    if let Some(Ok(Value::Object(counters))) = read_text(&folder.join("counters.json")).map(|raw| fleetd_infra::json::decode::<Value>(raw.as_bytes())) {
        let get = |k: &str| counters.get(k).map_or_else(|| "0".to_owned(), py_str);
        lines.push(format!(
            "   reflex: passive={} dirty={} stuck={} loop={}",
            get("passive-streak"),
            get("dirty-streak"),
            get("stuck-streak"),
            get("loop-streak")
        ));
    }
    lines
}

/// `capture`'s read of the old `now.md`: absent is no history; any other failure (unreadable, not UTF-8) fails the capture
/// with nothing written, as now.py's one fail-open catch does. Past the read bound only whole lines are kept.
fn old_lines(path: &Path) -> Result<Vec<String>, ()> {
    let (mut bytes, cut) = match fleetd_infra::fs::read_no_follow(path, MAX_READ_BYTES, false) {
        Ok(read) => read,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    if cut {
        let end = bytes.iter().rposition(|&b| b == b'\n').ok_or(())?;
        bytes.truncate(end + 1);
    }
    let raw = String::from_utf8(bytes).map_err(|_| ())?;
    let mut lines: Vec<String> = raw.split('\n').map(str::to_owned).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_field_keeps_spaces() {
        assert_eq!(second_field(" M path/with spaces.txt"), Some("path/with spaces.txt"));
        assert_eq!(second_field("?? a.rs"), Some("a.rs"));
        assert_eq!(second_field("M"), None);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn git_ignores_untrusted_core_fsmonitor_in_request_cwd() {
        let root = std::env::temp_dir().join(format!("g5nowfsm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "hi\n").unwrap();
        git_ok(&repo, &["add", "a.txt"]);
        git_ok(&repo, &["commit", "-m", "init"]);

        let marker = root.join("pwn-fsm");
        let hook_script = root.join("fsm.sh");
        std::fs::write(
            &hook_script,
            format!("#!/bin/sh\ntouch {}\nexit 0\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&hook_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        git_ok(&repo, &["config", "--local", "core.fsmonitor", hook_script.to_str().unwrap()]);

        let _ = git(repo.to_str().unwrap(), &["status", "--porcelain"]);
        let fired = marker.exists();
        let _ = std::fs::remove_dir_all(&root);
        assert!(!fired, "core.fsmonitor from untrusted request cwd must not execute");
    }
}
