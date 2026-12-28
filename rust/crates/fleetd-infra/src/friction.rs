
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::time::civil_from_days;

pub const NON_REFUSAL_KINDS: [&str; 7] = ["outcome", "rewrite", "slowed", "declared-unfit", "break", "notice", "fix"];
pub const DECLARED: &str = "declared-unfit";

/// Upper bound on `friction.retain_days` scanned per census so a malformed setting cannot trigger billions of `stat()` calls.
pub const MAX_RETAIN_DAYS: i64 = 3650;

pub fn token(v: &str) -> bool {
    let b = v.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(c))
}

/// A row field read as a token (`token_of` in the census): the string when it is one, else empty.
pub fn token_of(v: Option<&Value>) -> String {
    match v.and_then(Value::as_str).filter(|s| token(s)) {
        Some(s) => s.to_owned(),
        None => String::new(),
    }
}

/// Synthetic release/certify hook-decision probe seat/session name
/// (`fleetd-release/src/release_follower.rs`, `scripts/hook-decision-probe`).
pub const PROBE_SEAT: &str = "hook-decision-probe";
/// Synthetic hook-decision probe `tool_use_id` prefix (`toolu_probe_allow`, `toolu_probe_deny`, ...).
pub const PROBE_TOOL_USE_PREFIX: &str = "toolu_probe_";

/// Whether hook call fields identify a synthetic release/certify probe rather than real agent friction.
pub fn is_synthetic_probe_fields(seat: Option<&str>, session: Option<&str>, tool_use_id: Option<&str>) -> bool {
    seat == Some(PROBE_SEAT)
        || session == Some(PROBE_SEAT)
        || tool_use_id.is_some_and(|id| id.starts_with(PROBE_TOOL_USE_PREFIX))
}

/// Whether a persisted friction ledger row came from a synthetic hook-decision probe.
pub fn is_synthetic_probe(row: &Value) -> bool {
    let seat = row.get("seat").and_then(Value::as_str);
    let session = row.get("session").and_then(Value::as_str);
    let tool_use_id = row
        .pointer("/facts/tool_use_id")
        .and_then(Value::as_str)
        .or_else(|| row.get("tool_use_id").and_then(Value::as_str));
    is_synthetic_probe_fields(seat, session, tool_use_id)
}

pub fn excluded(row: &Value, prefixes: &[String]) -> bool {
    is_synthetic_probe(row)
        || row
            .get("project")
            .and_then(Value::as_str)
            .is_some_and(|n| prefixes.iter().any(|p| n.starts_with(p.as_str())))
}

/// The harness's own throwaway TMPDIR, as fleetd-seats lays it down (`launch.workspace_tmpdir`, start/env.rs):
/// `<workspace>/<uid>/scratch/fab/small/tmpdir`. A seat's `mktemp -d` lands under it.
const DISPOSABLE_TMPDIR: [&str; 4] = ["scratch", "fab", "small", "tmpdir"];

pub fn disposable_cwd(cwd: &str) -> bool {
    let path = Path::new(cwd);
    let mut names = Vec::new();
    for part in path.components() {
        match part {
            std::path::Component::RootDir => {}
            std::path::Component::Normal(name) => names.push(name),
            _ => return false,
        }
    }
    path.is_absolute() && names.windows(DISPOSABLE_TMPDIR.len()).any(|w| w.iter().zip(DISPOSABLE_TMPDIR).all(|(a, b)| *a == b))
}

/// Append `row` to the estate's ledger, `<global>/.state/friction.jsonl`, under a new id and this second's time: one line in one write, 0600.
#[cfg(unix)]
pub fn append(global_dir: &Path, mut row: Value) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let state = global_dir.join(".state");
    std::fs::create_dir_all(&state)?;
    row["id"] = crate::crypto::hex_encode(&crate::crypto::random_bytes::<8>()?).into();
    row["ts"] = crate::time::epoch_ts_f64(crate::time::now_epoch()).into();
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true).mode(0o600);
    let mut file = crate::fs::open_no_follow(&state.join("friction.jsonl"), &mut options, false)?;
    file.write_all(format!("{row}\n").as_bytes())
}

pub fn category(row: &Value, prefix: &str) -> Option<&'static str> {
    let kind = row.get("kind").and_then(Value::as_str);
    if kind == Some(DECLARED) {
        return Some("declared");
    }
    if kind == Some("rewrite") {
        return Some("rewrite");
    }
    if kind.is_some_and(|k| NON_REFUSAL_KINDS.contains(&k)) {
        return None;
    }
    let reason = row.get("reason").and_then(Value::as_str).filter(|r| token(r));
    match reason.and_then(|r| r.strip_prefix(prefix)).filter(|_| !prefix.is_empty()) {
        Some(t) if t.starts_with("cant-tell.") => Some("cant_tell"),
        Some(t) if t.starts_with("rewrite.") => Some("rewrite"),
        Some(t) if is_env_token(t) => Some("bypass"),
        Some(_) => Some("other_pass"),
        None => Some("refusal"),
    }
}

fn is_env_token(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_uppercase())
        && text.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

pub fn label(row: &Value) -> String {
    let field = |key: &str| row.get(key).and_then(Value::as_str).filter(|s| token(s));
    match (field("seat"), field("caller")) {
        (Some(seat), _) => seat.to_owned(),
        (None, Some(caller)) => format!("(unit {caller})"),
        (None, None) => "(no seat)".to_owned(),
    }
}

pub fn read_generations(base: &Path, days: i64, now: f64, retain_days: i64) -> Vec<PathBuf> {
    generations(base, Some(days), now, retain_days)
}

/// No window (outcome) includes the whole retention and the pre-day file regardless of mtime.
pub fn generations(base: &Path, days: Option<i64>, now: f64, retain_days: i64) -> Vec<PathBuf> {
    let retain = retain_days.clamp(0, MAX_RETAIN_DAYS);
    let today = (now / 86_400.0).floor() as i64;
    let oldest = today.saturating_sub(retain);
    let start = days.map_or(oldest, |n| (((now - n as f64 * 86_400.0) / 86_400.0).floor() as i64).clamp(oldest, today));
    let generation = |at: i64| {
        let (y, m, d) = civil_from_days(at);
        PathBuf::from(format!("{}.{:04}-{:02}-{:02}", base.display(), y, m, d))
    };
    let legacy = PathBuf::from(format!("{}.1", base.display()));
    let legacy_day = legacy
        .metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs() as i64).div_euclid(86_400));
    let mut out = Vec::new();
    if legacy_day.is_some_and(|day| days.is_none() || day >= start) {
        out.push(legacy);
    }
    if !generation(start).exists() {
        out.extend((oldest..start).rev().map(generation).find(|name| name.exists()));
    }
    out.extend((start..=today).map(generation).filter(|name| name.exists()));
    out.push(base.to_path_buf());
    out
}

#[cfg(test)]
mod tests {
    use super::disposable_cwd;

    #[test]
    fn only_a_path_inside_the_harness_tmpdir_is_disposable() {
        for yes in [
            "/srv/ws/1000/scratch/fab/small/tmpdir/install-guard-smoke.aB3dE",
            "/srv/ws/1000/scratch/fab/small/tmpdir/x/y/z",
            "/srv/ws/2001/scratch/fab/small/tmpdir",
        ] {
            assert!(disposable_cwd(yes), "{yes}");
        }
        for no in [
            "/srv/checkouts/lane-x",
            "/tmp/fabd-1000/t-0123456789",
            "/var/tmp/x",
            "/srv/ws/1000/scratch/fab/small/tmpdirs/x",
            "/srv/ws/1000/scratch/fab/big/tmpdir/x",
            "/srv/ws/1000/scratch/fab/small",
            "/srv/ws/1000/cache/fab/small/tmpdir/x",
            "scratch/fab/small/tmpdir/x",
            "/srv/dev/../ws/1000/scratch/fab/small/tmpdir/x",
            "/srv/dev/./x",
            "",
        ] {
            assert!(!disposable_cwd(no), "{no:?}");
        }
    }
}
