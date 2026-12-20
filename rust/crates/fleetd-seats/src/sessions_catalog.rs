
use crate::host::Settings;
use fleetd_infra::duty::CliAnswer;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// catalog.py `CV_ABSENT`: the sentinel `rows`/`resolve` carry when cv is not on PATH.
pub const CV_ABSENT: &str = "cv-absent";
/// catalog.py `CV_CLAUSE`: the one clause every cv-absent line carries.
pub const CV_CLAUSE: &str = "cv is not installed — it installs from github.com/emberian/cv";
/// defaults.d/sessions.json shipped defaults, used only if a read ever answers None.
const DEFAULT_CV_EXE: &str = "cv";
const DEFAULT_CV_TIMEOUT_S: f64 = 30.0;
/// catalog.py `RESUME_UNSET`: the variables a resume line unsets first.
pub const RESUME_UNSET: [&str; 6] = [
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
];
const ENV_PAIR: [&str; 2] = ["CLAUDE_CONFIG_DIR", "CLAUDE_SECURESTORAGE_CONFIG_DIR"];

pub enum Res {
    Row(Value),
    Why(String),
    Defer(&'static str),
}

/// `float()` of a numeric setting, with `default` when the catalog answers none; a value Python's `float()` would
/// raise on is a deferral.
fn setting_f64(settings: &dyn Settings, key: &str, default: f64) -> Result<f64, &'static str> {
    match settings.get(key) {
        Ok(Value::Null) => Ok(default),
        Ok(Value::Number(n)) => n.as_f64().ok_or("cli.run.cmd.setting_value"),
        Ok(Value::String(s)) => s.trim().parse::<f64>().map_err(|_| "cli.run.cmd.setting_value"),
        Ok(Value::Bool(b)) => Ok(if b { 1.0 } else { 0.0 }),
        Ok(_) => Err("cli.run.cmd.setting_value"),
        Err(_) => Err("cli.run.cmd.setting"),
    }
}

/// `home.setting(key)` as argv[0] text; absent or Null takes `default`; a non-string defers (Python's argv would
/// raise `TypeError`, which no `cli.run` catch names).
fn setting_str(settings: &dyn Settings, key: &str, default: &str) -> Result<String, &'static str> {
    match settings.get(key) {
        Ok(Value::Null) => Ok(default.to_string()),
        Ok(Value::String(s)) => Ok(s),
        Ok(_) => Err("cli.run.cmd.setting_value"),
        Err(_) => Err("cli.run.cmd.setting"),
    }
}

/// `str(tmpdir or "").strip()` for `sessions.cv_tmpdir`: a string's own text, Null empty, anything else its JSON text
/// (a non-string never names a directory here anyway).
fn tmpdir_text(settings: &dyn Settings) -> String {
    match settings.get("sessions.cv_tmpdir") {
        Ok(Value::String(s)) => s.trim().to_string(),
        Ok(Value::Null) | Err(_) => String::new(),
        Ok(v) => v.to_string().trim().to_string(),
    }
}

/// catalog.py `seat_claude_roots`: every minted seat's Claude projects root, realpathed, sorted.
fn seat_claude_roots(global: &Path) -> Vec<String> {
    let root = global.join("seats");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = BTreeSet::new();
    for entry in entries.flatten() {
        let fam = entry.path();
        let mut found = vec![fam.join("claude").join("projects")];
        if let Ok(instances) = std::fs::read_dir(fam.join("instances")) {
            for inst in instances.flatten() {
                found.push(inst.path().join("claude").join("projects"));
            }
        }
        for path in found {
            if path.is_dir() {
                if let Ok(real) = std::fs::canonicalize(&path) {
                    out.insert(real.to_string_lossy().into_owned());
                }
            }
        }
    }
    out.into_iter().collect()
}

/// catalog.py `cv_env`'s two rewrites: the caller's own roots first, then every seat's transcript root (deduped in
/// first-seen order); `TMPDIR` to `sessions.cv_tmpdir` only when that is a directory here.
fn apply_cv_env(cmd: &mut Command, global: &Path, tmpdir: &str) {
    let mut roots: Vec<String> = std::env::var("CLUSTERVISION_CLAUDE_ROOTS")
        .unwrap_or_default()
        .split(':')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    for seat_root in seat_claude_roots(global) {
        if !roots.contains(&seat_root) {
            roots.push(seat_root);
        }
    }
    if !roots.is_empty() {
        cmd.env("CLUSTERVISION_CLAUDE_ROOTS", roots.join(":"));
    }
    if !tmpdir.is_empty() && Path::new(tmpdir).is_dir() {
        cmd.env("TMPDIR", tmpdir);
    }
}

/// Python's exception class name for an OSError a spawn raised.
fn os_error_class(e: &std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::NotFound => "FileNotFoundError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    }
}

/// Python's `%g` of the timeout bound, for the timeout sentence.
fn bound_g(bound: f64) -> String {
    if bound.fract() == 0.0 && bound.abs() < 1e15 {
        format!("{}", bound as i64)
    } else {
        format!("{bound}")
    }
}

enum Rows {
    Found(Vec<Value>),
    Why(String),
    Defer(&'static str),
}

/// catalog.py `rows(home)`: one `cv ls --json` call, newest first, deduped by id. cv lists a few dozen rows when no
/// limit is named, so each read names its own: the Sessions page's newest (`console.sessions_shown`), or with `whole`
/// its "every session" view (`console.sessions_all`, read from the index as it stands).
fn cv_rows(settings: &dyn Settings, global: &Path, whole: bool) -> Rows {
    let exe = match setting_str(settings, "sessions.cv_exe", DEFAULT_CV_EXE) {
        Ok(exe) => exe,
        Err(why) => return Rows::Defer(why),
    };
    let bound = match setting_f64(settings, "sessions.cv_timeout_s", DEFAULT_CV_TIMEOUT_S) {
        Ok(bound) if bound.is_finite() && bound >= 0.0 => bound,
        _ => return Rows::Defer("cli.run.cmd.setting_value"),
    };
    let mut cmd = Command::new(&exe);
    let (key, fallback) = if whole { ("console.sessions_all", 20_000) } else { ("console.sessions_shown", 60) };
    let limit = settings.get(key).ok().and_then(|v| v.as_u64()).and_then(|n| usize::try_from(n).ok()).unwrap_or(fallback);
    cmd.args(crate::sessions::cv_list_argv(limit, whole));
    apply_cv_env(&mut cmd, global, &tmpdir_text(settings));

    let got = match fleetd_infra::child::capped(
        &mut cmd,
        None,
        fleetd_infra::time::safe_duration_secs(bound),
        crate::sessions::CV_MAX_OUTPUT_BYTES,
    ) {
        Ok(got) => got,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Rows::Why(CV_ABSENT.to_string()),
        Err(e) => return Rows::Why(format!("cv ls: {}", os_error_class(&e))),
    };
    if !got.finished() {
        return Rows::Why(format!(
            "cv ls did not answer within {}s, so nothing is known about the sessions",
            bound_g(bound)
        ));
    }
    if got.code() == Some(crate::sessions::CV_BUSY_EXIT) {
        return Rows::Why(crate::sessions::CV_BUSY.to_owned());
    }
    if !got.ok() {
        return Rows::Why(format!("cv ls: rc={}", got.code().unwrap_or(-1)));
    }
    let parsed = match fleetd_infra::json::decode::<Value>(&got.out) {
        Ok(value) => value,
        Err(_) => return Rows::Why("cv ls: no JSON".to_string()),
    };
    let Value::Array(items) = parsed else {
        return Rows::Defer("cli.run.cmd.cv_shape");
    };
    if !items.iter().all(Value::is_object) {
        return Rows::Defer("cli.run.cmd.cv_row_shape");
    }
    let mut seen: BTreeSet<Option<String>> = BTreeSet::new();
    let mut found = Vec::with_capacity(items.len());
    for row in items {
        let id = match row.get("id") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Null) | None => None,
            Some(other) => Some(other.to_string()),
        };
        if seen.insert(id) {
            found.push(row);
        }
    }
    Rows::Found(found)
}

/// catalog.py `resolve(home, sid)`: an exact id, else exactly one prefix, 6 characters at least.
pub fn resolve(settings: &dyn Settings, global: &Path, sid: &str) -> Res {
    let sid = sid.trim();
    if sid.chars().count() < 6 {
        return Res::Why("need a session id (or a unique prefix, 6+ chars)".to_string());
    }
    let exact = |rows: &[Value]| rows.iter().find(|row| row.get("id").and_then(Value::as_str) == Some(sid)).cloned();
    // The newest page first: it is the cheap read and holds most asks. Only a whole id may be answered from it, since a
    // prefix that is unique there can still name an older session too.
    let mut found = Vec::new();
    for whole in [false, true] {
        match cv_rows(settings, global, whole) {
            Rows::Found(rows) => {
                if let Some(row) = exact(&rows) { return Res::Row(row); }
                let known: BTreeSet<String> = found.iter().filter_map(|row: &Value| row.get("id").and_then(Value::as_str).map(str::to_owned)).collect();
                found.extend(rows.into_iter().filter(|row| row.get("id").and_then(Value::as_str).is_none_or(|id| !known.contains(id))));
            }
            Rows::Why(why) => return Res::Why(why),
            Rows::Defer(why) => return Res::Defer(why),
        }
    }
    let hits: Vec<&Value> = found
        .iter()
        .filter(|row| {
            row.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with(sid))
        })
        .collect();
    if hits.len() == 1 {
        return Res::Row(hits[0].clone());
    }
    Res::Why(if hits.is_empty() {
        format!("unknown session {sid} (not in catalog)")
    } else {
        format!("ambiguous prefix {sid} matches {} sessions", hits.len())
    })
}

/// verbs.py `_cv_why`: the cv-absent sentinel becomes the one cv-absent clause.
pub fn cv_why(why: &str) -> &str {
    if why == CV_ABSENT {
        CV_CLAUSE
    } else {
        why
    }
}

/// Python `shlex.quote`.
pub fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-')
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// catalog.py `resume_line(row, model)`: the pasteable resume line for a session's own harness.
pub fn resume_line(row: &Value, model: Option<&str>) -> String {
    resume_line_in(row, model, None)
}

/// What names one program's home in a resume line: the variables that carry it, the default home's folder under `$HOME`,
/// and the folder in a home that holds its transcripts. None for a program fleet knows no resume line for.
fn home_words(harness: &str) -> Option<(&'static [&'static str], &'static str, &'static str)> {
    match harness {
        "claude" => Some((&ENV_PAIR, ".claude", "/projects/")),
        "codex" => Some((&["CODEX_HOME"], ".codex", "/sessions/")),
        _ => None,
    }
}

/// Whether fleet knows how to resume a session of this row's program.
pub fn resumable(row: &Value) -> bool {
    row.get("harness").and_then(Value::as_str).is_some_and(|harness| home_words(harness).is_some())
}

/// The home that owns a row's transcript: `row.path` is `<home>/projects/<slug>/<id>.jsonl` (Claude) or
/// `<home>/sessions/<day>/rollout-<id>.jsonl` (Codex), realpath'd first so a symlink under the default home resolves to
/// the home that really holds the file. The LAST such folder is the home's own: a home may itself lie below a folder of
/// that name. None for a row of another program, or one whose path names no such folder.
pub fn owning_home(row: &Value) -> Option<PathBuf> {
    let (_, _, holds) = home_words(row.get("harness").and_then(Value::as_str)?)?;
    let path = row.get("path").and_then(Value::as_str).filter(|p| !p.is_empty())?;
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path));
    let text = real.to_string_lossy();
    let home = &text[..text.rfind(holds)?];
    (!home.is_empty()).then(|| PathBuf::from(home))
}

pub fn named_home(row: &Value, home: Option<&Path>) -> Option<PathBuf> {
    let (_, default, _) = home_words(row.get("harness").and_then(Value::as_str)?)?;
    let real = std::fs::canonicalize(home?).unwrap_or_else(|_| home.unwrap_or(Path::new("")).to_path_buf());
    (!is_user_default(&real, default)?).then_some(real)
}

/// Whether `real` is the user's own default home (`$HOME/<default>`); None when HOME is unset.
fn is_user_default(real: &Path, default: &str) -> Option<bool> {
    let user = PathBuf::from(std::env::var_os("HOME").filter(|h| !h.is_empty())?).join(default);
    Some(*real == std::fs::canonicalize(&user).unwrap_or(user))
}

pub fn pin_claude_home(cmd: &mut Command, home: &str) {
    let real = std::fs::canonicalize(home).unwrap_or_else(|_| PathBuf::from(home));
    if is_user_default(&real, ".claude") == Some(true) {
        ENV_PAIR.iter().for_each(|name| { cmd.env_remove(name); });
    } else {
        ENV_PAIR.iter().for_each(|name| { cmd.env(name, home); });
    }
}

/// The `env` words a resume line carries for its owning home: the named home pinned, or for the default home whatever
/// home the shell carries taken off, since that one would open the session's program on another account. Empty when the
/// row does not say whose the session is.
fn home_env(row: &Value, home: Option<&Path>) -> String {
    let Some((names, _, _)) = row.get("harness").and_then(Value::as_str).and_then(home_words) else { return String::new() };
    if home.is_none() { return String::new(); }
    match named_home(row, home) {
        Some(named) => names.iter().map(|name| format!("{name}={} ", shlex_quote(&named.to_string_lossy()))).collect(),
        None => names.iter().map(|name| format!("-u {name} ")).collect(),
    }
}

/// The command itself (no `cd` prefix): `env -u ... [CLAUDE_CONFIG_DIR=<home> CLAUDE_SECURESTORAGE_CONFIG_DIR=<home>]
/// claude [--model M] --resume <sid>`, or `env -u ... [CODEX_HOME=<home>] codex resume <sid>`. A pane host's start line carries this; its
/// own cwd is the row's cwd.
pub fn resume_exec_in(row: &Value, model: Option<&str>, home: Option<&Path>) -> String {
    let sid = shlex_quote(row.get("id").and_then(Value::as_str).unwrap_or(""));
    let unset = format!(
        "env {} ",
        RESUME_UNSET
            .iter()
            .map(|name| format!("-u {name}"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let pin = home_env(row, home);
    if row.get("harness").and_then(Value::as_str) == Some("codex") {
        return format!("{unset}{pin}codex resume {sid}");
    }
    let mut body = format!("{unset}{pin}claude");
    if let Some(model) = model.filter(|m| !m.is_empty()) {
        body.push_str(&format!(" --model {}", shlex_quote(model)));
    }
    body.push_str(&format!(" --resume {sid}"));
    body
}

pub fn resume_line_in(row: &Value, model: Option<&str>, home: Option<&Path>) -> String {
    let body = resume_exec_in(row, model, home);
    let cwd = row.get("cwd").and_then(Value::as_str).unwrap_or("");
    if !cwd.is_empty() && Path::new(cwd).is_dir() {
        format!("cd {} && {}", shlex_quote(cwd), body)
    } else {
        body
    }
}

pub fn defer(verb: &str, why: &str) -> CliAnswer {
    CliAnswer::refuse(2, format!("fleet {verb}: not served in fleet 0.1 yet ({why})"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn shlex_quote_matches_python() {
        assert_eq!(shlex_quote("plain-1.2/x"), "plain-1.2/x");
        assert_eq!(shlex_quote(""), "''");
        assert_eq!(shlex_quote("a b"), "'a b'");
        assert_eq!(shlex_quote("it's"), "'it'\"'\"'s'");
    }

    #[test]
    fn resume_line_matches_catalog() {
        let unset = "env -u CLAUDE_CODE_CHILD_SESSION -u CLAUDE_CODE_SESSION_ID \
                    -u CLAUDE_CODE_BRIDGE_SESSION_ID -u ANTHROPIC_BASE_URL \
                    -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_API_KEY ";
        let claude = json!({"id":"abcdef12-3456","harness":"claude","cwd":"/nonexistent-dir-xyz"});
        assert_eq!(resume_line(&claude, None), format!("{unset}claude --resume abcdef12-3456"));
        assert_eq!(
            resume_line(&claude, Some("claude-opus-4-6")),
            format!("{unset}claude --model claude-opus-4-6 --resume abcdef12-3456")
        );
        let codex = json!({"id":"abcdef12","harness":"codex"});
        assert_eq!(resume_line(&codex, Some("gpt-5")), format!("{unset}codex resume abcdef12"));
    }

    #[test]
    fn a_short_sid_never_reaches_cv() {
        // The resolve's own floor fires before any settings read, so a temp dir with no settings answers it.
        let dir = std::env::temp_dir();
        let settings = NoSettings;
        match resolve(&settings, &dir, "abc") {
            Res::Why(why) => assert!(why.contains("6+ chars")),
            _ => panic!("expected the length refusal"),
        }
    }

    struct NoSettings;
    impl Settings for NoSettings {
        fn get(&self, key: &str) -> Result<Value, String> { Err(format!("{key} unset")) }
    }
}
