//! Gen3 `fleetd/storebackup.py`: `fleet store backup` — the age of the rules store's last good
//! backup copy, and its restore command (printed, never run). The copy is made by the hub's
//! `repo-backup` tool; this asks it `repo-backup entries` and reads the stamp it wrote.
//!
//! Served in gen3 through the seats `store` top-level verb (only `backup`, raw words after the
//! verb); gen5's front sends every `fleet store …` word as `store.command`, so the verb lives
//! here and takes its words RAW like gen3's `serve` — no flag grammar.

use std::path::Path;
use std::process::Command;

use crate::settings_ops::SettingsEngine;
use crate::store_obs;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::time::UtcTimestamp;

/// Shipped settings read by `fleet store backup` (matches `shipped_fleet.json`).
pub(crate) const DEFAULTS: &str = r#"{"keys":{
    "store_backup.list": {"type":"text", "default":"", "empty_ok":true},
    "store_backup.state_dir": {"type":"text", "default":"", "empty_ok":true},
    "store_backup.tool": {"type":"text", "default":"", "empty_ok":true},
    "store_backup.timeout_s": {"type":"number", "default":10, "min":1, "max":300},
    "store_backup.max_age_s": {"type":"number", "default":7200, "min":60, "max":2592000}
}}"#;

const USAGE: &str =
    "usage: fleet store backup  (the age of the rules store's last good backup copy, and its restore command)";
const HEADER: &str = "# repo-backup entries 1";
const FIELD_COUNT: usize = 6;
const PATH_KEYS: [&str; 3] = [
    "store_backup.tool",
    "store_backup.list",
    "store_backup.state_dir",
];
const RESTORE: &str = "  restore: ENV restore NAME --dry-run  # (a preview: drop --dry-run to restore; a day YYYY-MM-DD before it picks an older copy)";
const RESTORE_VIEW: &str = "    those paths are fleetd's own view of the disk, where your folder CWD isn't: it runs in a namespace of its own, so the command runs where fleetd does";

/// `shlex.quote`: bare when the word is all safe characters, else single-quoted with `'\''` escapes.
pub(crate) fn quote(word: &str) -> String {
    if !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        return word.to_string();
    }
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// `_paths(home)`: the three path settings, each an absolute path; the error names every unset one.
fn paths(settings: &SettingsEngine, now: f64) -> Result<Vec<String>, String> {
    let mut values = Vec::with_capacity(3);
    let mut unset = Vec::new();
    for key in PATH_KEYS {
        let v = settings
            .get(key, None, now)
            .ok()
            .and_then(|r| r.value.as_str().map(str::to_string))
            .unwrap_or_default();
        if !v.is_empty() && Path::new(&v).is_absolute() {
            values.push(v);
        } else {
            unset.push(key);
            values.push(String::new());
        }
    }
    if !unset.is_empty() {
        let one = unset.len() == 1;
        let names = if one {
            unset[0].to_string()
        } else {
            format!(
                "{} and {}",
                unset[..unset.len() - 1].join(", "),
                unset[unset.len() - 1]
            )
        };
        return Err(format!(
            "{names} {}; set {} with `fleet settings set KEY /absolute/path --because WHY` (`fleet settings explain KEY` says where {} usually is)",
            if one { "is not set to an absolute path" } else { "are not set to absolute paths" },
            if one { "it" } else { "each" },
            if one { "it" } else { "each" },
        ));
    }
    Ok(values)
}

/// `pwd.getpwuid(os.getuid()).pw_dir` — the account home the tool's timer runs with.
/// gen3 reads the REAL uid; this reads the effective one (`peer::effective_uid` is the crate's
/// sanctioned safe wrapper) — identical unless fleetd itself runs setuid.
fn account_home() -> String {
    let uid = fleetd_infra::peer::effective_uid();
    fleetd_infra::account::home(fleetd_infra::account::Account::Uid(uid))
        .ok()
        .flatten()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_string())
}

/// `entries(home)`: run `<tool> entries` under the backup env, parse the six-field rows.
fn entries(settings: &SettingsEngine, now: f64) -> Result<Vec<[String; FIELD_COUNT]>, String> {
    let paths = paths(settings, now)?;
    let tool = paths[0].clone();
    let timeout = settings
        .get("store_backup.timeout_s", None, now)
        .ok()
        .and_then(|r| r.value.as_f64())
        .unwrap_or(10.0);
    let mut cmd = Command::new(&tool);
    cmd.arg("entries")
        .env_clear()
        .env("HOME", account_home())
        // os.defpath on Linux: the tool's own PATH, never this process's.
        .env("PATH", "/bin:/usr/bin")
        .env("REPO_BACKUP_LIST", &paths[1])
        .env("REPO_BACKUP_STATE", &paths[2])
        .env("REPO_BACKUP_DAY", "entries");
    let got = fleetd_infra::child::bounded(&mut cmd, None, fleetd_infra::time::safe_duration_secs(timeout.max(0.0)))
        .map_err(|e| format!("{tool} entries: {e}"))?;
    let Some(status) = got.status else {
        return Err(format!("{tool} entries did not answer within store_backup.timeout_s"));
    };
    let (stdout, stderr) = (got.out, got.err);
    let stdout = String::from_utf8_lossy(&stdout);
    let stderr = String::from_utf8_lossy(&stderr);
    let lines: Vec<&str> = stdout.lines().collect();
    let rc = status.code().unwrap_or(-1);
    if rc != 0 || lines.is_empty() || !lines[0].starts_with(HEADER) {
        let why = stderr
            .lines()
            .next()
            .map(str::to_string)
            .unwrap_or_else(|| format!("exit {rc}"));
        return Err(format!(
            "{tool} has no `entries` it can answer (an older repo-backup?): {why}"
        ));
    }
    let mut rows = Vec::new();
    for line in &lines[1..] {
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() != FIELD_COUNT {
            return Err(format!(
                "{tool} entries printed a row of {} fields, not {FIELD_COUNT}",
                cols.len()
            ));
        }
        let mut row: [String; FIELD_COUNT] = Default::default();
        for (i, c) in cols.iter().enumerate() {
            row[i] = (*c).to_string();
        }
        rows.push(row);
    }
    Ok(rows)
}

/// `span(seconds)`: gen3's compact age (`45m`, `3h 12m`, `2d`), `int()` truncation first.
fn span(seconds: f64) -> String {
    let s = seconds as i64;
    if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 172800 {
        format!("{}h {}m", s / 3600, s % 3600 / 60)
    } else {
        format!("{}d", s / 86400)
    }
}

/// `restore_lines(name, paths, caller_cwd)`.
fn restore_lines(name: &str, paths: &[String], caller_cwd: Option<&str>) -> Vec<String> {
    let env = format!(
        "REPO_BACKUP_LIST={} REPO_BACKUP_STATE={} {}",
        quote(&paths[1]),
        quote(&paths[2]),
        quote(&paths[0])
    );
    let mut lines = vec![RESTORE
        .replacen("ENV", &env, 1)
        .replacen("NAME", &quote(name), 1)];
    if let Some(cwd) = caller_cwd {
        if !cwd.is_empty() && !Path::new(cwd).is_dir() {
            lines.push(RESTORE_VIEW.replacen("CWD", cwd, 1));
        }
    }
    lines
}

/// `os.path.realpath` best-effort: canonicalize, else the path unchanged.
fn realpath(p: &str) -> String {
    match std::fs::canonicalize(Path::new(p)) {
        Ok(c) => c.display().to_string(),
        Err(_) => p.to_string(),
    }
}

/// `status(home, now, caller_cwd)` -> (stdout lines, stderr lines, rc).
fn status(
    state_root: &Path,
    settings: &SettingsEngine,
    caller_cwd: Option<&str>,
    now: f64,
) -> (Vec<String>, Vec<String>, u8) {
    let unknown = |msg: String| (vec![], vec![format!("fleet store backup: UNKNOWN: {msg}")], 1);
    let limit = settings
        .get("store_backup.max_age_s", None, now)
        .ok()
        .and_then(|r| r.value.as_f64())
        .unwrap_or(7200.0);
    let rows = match entries(settings, now) {
        Ok(r) => r,
        Err(e) => return unknown(e),
    };
    let paths = match paths(settings, now) {
        Ok(p) => p,
        Err(e) => return unknown(e),
    };
    let fleet_home = realpath(&store_obs::fleet_home(state_root).display().to_string());
    let found: Vec<&[String; FIELD_COUNT]> = rows
        .iter()
        .filter(|row| row[1] == "dir" && realpath(&row[2]) == fleet_home)
        .collect();
    if found.is_empty() {
        return (
            vec![],
            vec![format!(
                "fleet store backup: NOT BACKED UP: repo-backup lists no dir entry for {fleet_home}; add one (repo-backup.tsv.example shows the line)"
            )],
            1,
        );
    }
    let row = found[0];
    let name = row[0].clone();
    let kind_desc = if row[5] == "-" { "whole dir" } else { "its include list" };
    let mut where_lines = vec![format!(
        "  entry {name}: {fleet_home} -> {} ({kind_desc})",
        row[3]
    )];
    where_lines.extend(restore_lines(&name, &paths, caller_cwd));
    let raw = row[4].clone();
    if raw == "-" {
        return (
            where_lines,
            vec![format!(
                "fleet store backup: NO COPY: repo-backup has no stamp for {name}, so it has never finished a copy of it"
            )],
            1,
        );
    }
    let Some(when) = UtcTimestamp::parse_utc_seconds(&raw).map(UtcTimestamp::as_unix_f64) else {
        return unknown(format!(
            "the stamp for {name} does not read as a UTC time: '{raw}'"
        ));
    };
    let age = now - when;
    if age < 0.0 {
        return (
            where_lines,
            vec![format!(
                "fleet store backup: UNKNOWN: the stamp for {name} ({raw}) is {} in the future, so its age is not known",
                span(-age)
            )],
            1,
        );
    }
    let head = format!(
        "the rules store's last good copy is {} old ({raw})",
        span(age)
    );
    if age > limit {
        return (
            where_lines,
            vec![format!(
                "fleet store backup: STALE: {head}, older than store_backup.max_age_s ({})",
                span(limit)
            )],
            1,
        );
    }
    let mut lines = vec![format!(
        "fleet store backup: OK: {head}, within store_backup.max_age_s ({})",
        span(limit)
    )];
    lines.extend(where_lines);
    (lines, vec![], 0)
}

/// `storebackup.serve(home, ctx, args)` as a `cli.run` [`CliAnswer`] — the RAW words after
/// `backup`: `--help`/`-h` -> usage rc 0; anything else -> usage refusal rc 2; none -> status.
pub(crate) fn serve(
    state_root: &Path,
    settings: &SettingsEngine,
    rest: &[&str],
    caller_cwd: Option<&str>,
    now: f64,
) -> CliAnswer {
    if rest == ["--help"] || rest == ["-h"] {
        return CliAnswer::out(0, vec![USAGE.to_string()]);
    }
    if !rest.is_empty() {
        return CliAnswer::refuse(2, USAGE.to_string());
    }
    let (lines, notes, rc) = status(state_root, settings, caller_cwd, now);
    CliAnswer {
        lines,
        notes,
        rc: i32::from(rc),
    }
}

/// `storebackup.serve(home, ctx, args)` for `store.command` (stdout, stderr, rc).
pub fn cmd_backup(
    state_root: &Path,
    settings: &SettingsEngine,
    rest: &[&str],
    caller_cwd: Option<&str>,
    now: f64,
) -> (String, String, u8) {
    let ans = serve(state_root, settings, rest, caller_cwd, now);
    let out = if ans.lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", ans.lines.join("\n"))
    };
    let err = if ans.notes.is_empty() {
        String::new()
    } else {
        format!("{}\n", ans.notes.join("\n"))
    };
    (out, err, ans.rc as u8)
}
