//! `fleet now show|capture|carry` (duty 1: ledger rows `invocation:routes:fleet now*` name 01-front-router).

use fleetd_infra::argv::{verb_parse, VerbStop};
use fleetd_infra::duty::CliAnswer;
use fleetd_seats::host::Settings as _;
use fleetd_seats::now::{self, MAX_READ_BYTES};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const CARRY_USAGE: &str = "usage: fleet now carry --transcript T [--session S] [--seat X] [--whole] [--recover]";
const USAGE: &str = "usage: fleet now capture [--session S]\n       fleet now show\n       fleet now carry --transcript T [--session S] [--seat X] [--whole] [--recover]";
const CAPTURE_FAILED: &str = "fleet now: capture failed (fail-open — nothing written)";

/// `fleet now <show|capture|carry>` with the request's `cwd` and `session` and the caller's seat name.
pub(crate) fn answer(global: &Path, state_root: &Path, request: &Map<String, Value>, caller: Option<&str>, args: &[String]) -> CliAnswer {
    let text = |key: &str| request.get(key).and_then(Value::as_str).unwrap_or("");
    match args.split_first() {
        Some((verb, rest)) if verb == "show" && rest.is_empty() => show(global, state_root),
        Some((verb, rest)) if verb == "capture" => capture(global, state_root, text("session"), text("cwd"), rest),
        Some((verb, rest)) if verb == "carry" => carry(global, caller, rest),
        _ => usage(),
    }
}

/// verbs.py `refused(now.USAGE)`: the usage, one note per line, exit 2.
fn usage() -> CliAnswer {
    CliAnswer { lines: Vec::new(), notes: USAGE.split('\n').map(str::to_owned).collect(), rc: 2 }
}

/// `now capture` writes `now.md` (help asks nothing of it); `show` and `carry` read.
pub(crate) fn writes(words: &[&str]) -> bool {
    words.get(1) == Some(&"capture") && !fleetd_infra::argv::asks_help(words)
}

fn setting(global: &Path, state_root: &Path, key: &str) -> Result<Value, String> {
    crate::server::FleetSettings::new(global, state_root).get(key)
}

fn show(global: &Path, state_root: &Path) -> CliAnswer {
    let fresh_h = match setting(global, state_root, "handoff.fresh_h").map(|v| v.as_f64()) {
        Ok(Some(h)) => h,
        Ok(None) => return CliAnswer::refuse(1, "fleet now show: handoff.fresh_h is not a number".into()),
        Err(why) => return CliAnswer::refuse(1, format!("fleet now show: {why}")),
    };
    let path = global.join("now.md");
    let Ok(mtime) = std::fs::metadata(&path).and_then(|m| m.modified()) else { return CliAnswer::out(0, Vec::new()) };
    let age = SystemTime::now().duration_since(mtime).map(|d| d.as_secs_f64()).unwrap_or(0.0);
    if age >= fresh_h * 3600.0 {
        return CliAnswer::out(0, Vec::new());
    }
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(&path, MAX_READ_BYTES, false) else { return CliAnswer::out(0, Vec::new()) };
    let Ok(raw) = String::from_utf8(bytes) else { return CliAnswer::out(0, Vec::new()) };
    let text = raw.trim();
    if text.is_empty() {
        return CliAnswer::out(0, Vec::new());
    }
    let mut lines = vec!["fleet now (session-continuity snapshots, newest first):".to_owned()];
    lines.extend(text.split('\n').map(str::to_owned));
    CliAnswer::out(0, lines)
}

fn capture(global: &Path, state_root: &Path, ctx_session: &str, cwd: &str, rest: &[String]) -> CliAnswer {
    let flags = match verb_parse(rest, &["--session"], &[]) {
        Ok((words, _)) if !words.is_empty() => return usage(),
        Ok((_, flags)) => flags,
        Err(VerbStop::Usage(_)) => return usage(),
        Err(VerbStop::NotServed(word)) => return CliAnswer::refuse(2, format!("{word} is not served here")),
    };
    let max_lines = match setting(global, state_root, "now.lines").map(|v| v.as_u64()) {
        Ok(Some(n)) => usize::try_from(n).unwrap_or(usize::MAX),
        Ok(None) => return CliAnswer::refuse(1, "fleet now capture: now.lines is not a whole number".into()),
        Err(why) => return CliAnswer::refuse(1, format!("fleet now capture: {why}")),
    };
    let sid = flags.get("--session").and_then(Option::as_deref).filter(|s| !s.is_empty()).unwrap_or(ctx_session);
    let project = if cwd.is_empty() { None } else { fleetd_store::ProjectLens::new(global).project_for_cwd(cwd) };
    let Some(path) = now::capture(global, sid, cwd, project.as_deref(), max_lines) else {
        return CliAnswer::refuse(1, CAPTURE_FAILED.into());
    };
    CliAnswer::out(0, vec![format!("fleet now: snapshot -> {}", path.display())])
}

/// carry.py `ring`: the recorder's working-set ring for `session`, the file the compaction hook reads.
fn ring(global: &Path, session: &str) -> PathBuf {
    let key: String = session.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).take(80).collect();
    global.join(".state").join("reflex-state").join(key).join("working-set.jsonl")
}

fn carry(global: &Path, caller: Option<&str>, rest: &[String]) -> CliAnswer {
    let valued = ["--transcript", "--session", "--seat"];
    let switches = ["--no-ledger", "--capture", "--print", "--kept", "--whole", "--recover"];
    let flags = match verb_parse(rest, &valued, &switches) {
        Ok((words, flags)) if words.is_empty() && !flags.contains_key("--capture") && !flags.contains_key("--kept") => flags,
        Ok(_) | Err(VerbStop::Usage(_)) => return CliAnswer::refuse(2, CARRY_USAGE.into()),
        Err(VerbStop::NotServed(word)) => return CliAnswer::refuse(2, format!("{word} is not served here")),
    };
    let value = |k: &str| flags.get(k).and_then(Option::as_deref).filter(|s| !s.is_empty());
    let Some(transcript) = value("--transcript") else {
        return CliAnswer::refuse(2, "fleet now carry: --transcript is required".into());
    };
    let ring = value("--session").map(|s| ring(global, s));
    let options = fleetd_seats::carry::CarryOptions {
        transcript: Path::new(transcript),
        ring: ring.as_deref(),
        seat: value("--seat").or(caller),
        recover: flags.contains_key("--recover"),
        git_exe: None,
        git_budget_ms: fleetd_seats::carry::GIT_BUDGET_MS,
    };
    match fleetd_seats::carry::render_block(&options) {
        Ok(text) => CliAnswer::out(0, text.lines().map(str::to_owned).collect()),
        Err(err) => CliAnswer::refuse(1, format!("fleet now carry: {err}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_key_is_carry_py_regex() {
        let p = ring(Path::new("/g"), "a/b é");
        assert_eq!(p, Path::new("/g/.state/reflex-state/a_b__/working-set.jsonl"));
    }
}
