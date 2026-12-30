
use std::collections::HashMap;
use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use serde_json::{Map, Value};

#[derive(Default)]
struct Watch { calls: u64, same: HashMap<u64, u64>, told: [bool; 2] }

static WATCHES: LazyLock<Mutex<HashMap<String, Watch>>> = LazyLock::new(Mutex::default);

/// Whether the worktree holds a changed or new file, or a commit of its own since `since`. None: git did not answer.
fn edited(cwd: &Path, since: i64) -> Option<bool> {
    let git = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C").arg(cwd).args(fleetd_infra::child::QUIET_GIT).args(args).stdin(std::process::Stdio::null());
        fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(5)).ok().filter(|got| got.ok()).map(|got| !got.out_text().trim().is_empty())
    };
    let since = format!("--since=@{since}");
    Some(git(&["status", "--porcelain"])? || git(&["log", "-1", "--no-merges", "--format=%h", &since, "HEAD", "--not", "--remotes=origin/ma[i]n"])?)
}

/// One tool result of a headless helper: the line it hears with it, or None. `limits` are N and K, 0 off; `row` gives the
/// row's words and is read only when a line is due.
pub fn note(payload: &Map<String, Value>, limits: [u64; 2], row: &dyn Fn() -> Option<String>) -> Option<String> {
    let text = |k: &str| payload.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    if text("agent_type") != Some(crate::duty::HEADLESS_HELPER) { return None; }
    let session = text("session_id")?;
    // A model words a command's description anew each time.
    let input = payload.get("tool_input").map(|i| i.get("command").unwrap_or(i).to_string());
    let call = BuildHasherDefault::<DefaultHasher>::default().hash_one((text("tool_name"), input));
    let (calls, times, due) = {
        let mut held = WATCHES.lock().unwrap_or_else(|e| e.into_inner());
        // ponytail: far more sessions than a box runs; all start again from zero past it.
        if held.len() >= 512 && !held.contains_key(session) { held.clear(); }
        let watch = held.entry(session.to_owned()).or_default();
        watch.calls += 1;
        let times = *watch.same.entry(call).and_modify(|n| *n += 1).or_insert(1);
        let reached = [watch.calls, times];
        // A line is marked said as it falls due, so two calls side by side cannot both say it.
        let due = [0, 1].map(|i| limits[i] > 0 && reached[i] >= limits[i] && !std::mem::replace(&mut watch.told[i], true));
        (watch.calls, times, due)
    };
    if due == [false, false] {
        return None;
    }
    let row = row()?;
    let change = row.lines().rev().map(str::trim).find(|l| l.starts_with("change:"))?.chars().take(300).collect::<String>();
    let born = text("transcript_path").and_then(|p| std::fs::metadata(p).ok()?.created().ok()?.duration_since(std::time::UNIX_EPOCH).ok());
    if edited(Path::new(text("cwd")?), born.map_or(0, |d| d.as_secs() as i64))? {
        return None;
    }
    let mark = if due[1] { "times, no edit yet" } else { "calls, no edit yet" };
    if text("transcript_path").is_some_and(|p| fleetd_infra::filecache::read_bounded(Path::new(p), 1 << 26).is_ok_and(|t| String::from_utf8_lossy(&t).contains(mark))) { return None; }
    let seen = if due[1] { format!("The same call {times} times") } else { format!("{calls} calls") };
    Some(format!("{seen}, no edit yet. Your brief says: {} Make that edit now, or end with: NOT DONE, what is missing in one line.", change.trim_end_matches('.').to_owned() + "."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t"]).args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
        assert!(ok.status.success(), "{args:?}: {ok:?}");
    }

    #[test]
    fn a_helper_with_no_edit_hears_it_once_and_once_more_for_a_repeated_call() {
        let root = std::env::temp_dir().join(format!("g5-wander-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        const HEADLESS: &str = crate::duty::HEADLESS_HELPER;
        // (name, agent_type, the row's text, the worktree's state, calls, the same call each time, (N, K), said at)
        type Case<'a> = (&'a str, &'a str, &'a str, &'a str, u64, bool, (u64, u64), &'a [u64]);
        const ROW: &str = "cause: x\nchange: cut the line at a.rs:7.\nkeep: y";
        let cases: &[Case] = &[
            ("reads on", HEADLESS, ROW, "clean", 12, false, (10, 5), &[10]),
            ("same call", HEADLESS, ROW, "clean", 12, true, (10, 5), &[5, 10]),
            ("earlier commit, as a draft test merged first", HEADLESS, ROW, "old commit", 6, false, (4, 0), &[4]),
            ("told before the swap", HEADLESS, ROW, "told before the swap", 12, false, (10, 5), &[]),
            ("changed file", HEADLESS, ROW, "dirty", 12, true, (10, 5), &[]),
            ("own commit", HEADLESS, ROW, "new commit", 12, false, (10, 5), &[]),
            ("a reader's row", HEADLESS, "read the changes", "clean", 12, true, (10, 5), &[]),
            ("not headless", "general-purpose", ROW, "clean", 12, true, (10, 5), &[]),
            ("off", HEADLESS, ROW, "clean", 12, true, (0, 0), &[]),
            ("no worktree", HEADLESS, ROW, "none", 12, true, (10, 5), &[]),
        ];
        for (i, &(name, agent, row, state, calls, same, (n, k), want)) in cases.iter().enumerate() {
            let dir = root.join(format!("w{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            // The session's transcript begins before anything the helper does.
            let transcript = root.join(format!("w{i}.jsonl"));
            std::fs::write(&transcript, if state == "told before the swap" { "10 calls, no edit yet." } else { "" }).unwrap();
            if state != "none" {
                git(&dir, &["init", "-q"]);
                let date = if state == "old commit" { "2020-01-01T00:00:00Z" } else { "" };
                if !date.is_empty() || state == "new commit" {
                    let ok = std::process::Command::new("git").arg("-C").arg(&dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "c"])
                        .envs((!date.is_empty()).then_some(("GIT_COMMITTER_DATE", date))).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap();
                    assert!(ok.success());
                } else {
                    git(&dir, &["commit", "-q", "--allow-empty", "-m", "base"]);
                    git(&dir, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
                }
                if state == "dirty" {
                    std::fs::write(dir.join("new.rs"), "x").unwrap();
                }
            }
            let mut said = Vec::new();
            for call in 1..=calls {
                let command = if same { "cat a.rs".to_owned() } else { format!("sed -n {call}p a.rs") };
                let payload = json!({"agent_type": agent, "session_id": format!("s{i}-{}", std::process::id()), "cwd": dir, "transcript_path": transcript, "tool_name": "Bash",
                    "tool_input": {"command": command, "description": format!("try {call}")}});
                if let Some(line) = note(payload.as_object().unwrap(), [n, k], &|| Some(row.to_owned())) {
                    assert!(line.contains("no edit yet. Your brief says: change: cut the line at a.rs:7. Make that edit now, or end with: NOT DONE"), "{name}: {line}");
                    said.push(call);
                }
            }
            assert_eq!(said, want, "{name}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
