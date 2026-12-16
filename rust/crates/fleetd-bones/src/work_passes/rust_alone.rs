//! The `fleetd/bones/goal.py` rust-alone tally slice (gen3 hotfix 414e514eb20e, duty 05-bones-timers):
//! `_rust_alone_live_release`, `_rust_alone_board_on_live_release`, `_read_rust_alone_tally` and
//! `_rust_alone_board_max_age_s`, as goalnative.rs carried them. The tally is what the cutover_flat stall sensor
//! reads; the sensor itself is still owed, so this module is the measured half only.
//!
//! The release relation splits three ways (owner 11-30, cured 12-05): a board whose `main_sha` IS the live release
//! sha is fresh at any age — the scoreboard follower rebuilds only on a release flip, so an unmoved release keeps
//! an old, correct board; a board on an ANCESTOR of the live release is judged by
//! `bones.goal.rust_alone_board_max_age_s` (default 21600); a board on a release the live one does not contain is
//! UNKNOWN at any age. The comparison is against the LIVE RELEASE, never main's tip.

use fleetd_infra::child::{bounded, QUIET_GIT};
use fleetd_infra::fs::read_no_follow;
use fleetd_infra::json::{decode_strict, truthy};
use fleetd_infra::time::days_from_civil;
use serde_json::{Map, Value};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// goal.py `_RUST_ALONE_BOARD_MAX_AGE_S`: the shipped `bones.goal.rust_alone_board_max_age_s` fallback.
const RUST_ALONE_BOARD_MAX_AGE_S: i64 = 21600;

/// Maximum JSON file size read for artifact manifests and rust-only scoreboards (16 MiB).
const MAX_JSON_BYTES: u64 = 16 * 1024 * 1024;

/// gen3 `run=subprocess.run` for the ancestry probe: argv as strings, the exit code, None when the run itself
/// failed (gen3's `.ok()` — an unread ancestry, never green). The production seam is [`system_git`].
pub type GitRun = dyn Fn(&[String]) -> Option<i32> + Send + Sync;

const GIT_BOUND: Duration = Duration::from_secs(30);

/// The word every native deferral carries (gen3 goalnative.rs `NOT_NATIVE`): a reader tells "not ported" from
/// "read and failed" by it, and every caller reads it as UNKNOWN, never as a value.
const NOT_NATIVE: &str = "op_not_native";

fn not_native(what: &str) -> String {
    format!("NotNativeError: {NOT_NATIVE}: {what}")
}

/// The production seam: `git` through the shared bounded child runner at gen3's `RunOpts::new(30)`.
pub fn system_git() -> impl Fn(&[String]) -> Option<i32> + Send + Sync {
    |argv: &[String]| {
        let (program, args) = argv.split_first()?;
        if program.is_empty() {
            return None;
        }
        let mut cmd = Command::new(program);
        cmd.args(QUIET_GIT).args(args);
        bounded(&mut cmd, None, GIT_BOUND).ok().and_then(|b| b.code())
    }
}

/// goal.py `_rust_alone_live_release(global_dir)`, moved to gen5 discovery (meta 37d4cb77): the basename of
/// the `artifacts/fleet/gen5/live` symlink's target — the release the fleet is running. The gen3-era
/// front/current links retired with the gen3 archive 12-12: no gen3 unit can still run, so no fallback
/// to them is kept.
fn live_release(global_dir: &Path) -> Option<String> {
    if let Ok(target) = std::fs::read_link(global_dir.join("artifacts/fleet/gen5/live")) {
        let t = target.to_string_lossy().into_owned();
        let t = t.trim_end_matches('/');
        let base = t.rsplit('/').next().unwrap_or("");
        return if base.is_empty() { None } else { Some(base.to_string()) };
    }
    None
}

fn hex_sha(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// How a board's `main_sha` relates to the live release (goal.py `_rust_alone_board_on_live_release`'s "same",
/// "ancestor", "other"; None is UNKNOWN).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoardRelease {
    Same,
    Ancestor,
    Other,
}

/// goal.py `_rust_alone_board_on_live_release`: Some(relation) or None (UNKNOWN — unreadable live release,
/// manifest, home repo or ancestry).
fn board_on_live_release(
    global_dir: &Path,
    board_sha: &str,
    run: &GitRun,
) -> Result<Option<BoardRelease>, String> {
    let Some(live) = live_release(global_dir) else { return Ok(None) };
    if board_sha == live {
        return Ok(Some(BoardRelease::Same));
    }
    if !hex_sha(board_sha) {
        return Ok(Some(BoardRelease::Other));
    }
    if !hex_sha(&live) {
        return Ok(None);
    }
    // gen5's live link resolves inside `artifacts/fleet/gen5/releases/<sha>/` — the release dir the link
    // itself names, so the manifest discovery follows the gen5 layout, never a hardcoded sibling.
    let manifest = global_dir
        .join("artifacts/fleet/gen5/releases")
        .join(&live)
        .join("artifact-manifest.json");
    let home_repo = match read_no_follow(&manifest, MAX_JSON_BYTES, false) {
        Err(_) => None,
        Ok((bytes, _)) => match decode_strict(&bytes) {
            Ok(Value::Object(m)) => m.get("home_repo").and_then(Value::as_str).map(str::to_string),
            Ok(v) if !truthy(&v) => None,
            Ok(_) => {
                return Err(not_native(
                    "the live release's artifact-manifest.json is no mapping",
                ))
            }
            Err(_) => None,
        },
    };
    let Some(home_repo) = home_repo.filter(|h| Path::new(h).is_dir()) else {
        return Ok(None);
    };
    let git = |args: &[&str]| -> Option<i32> {
        let mut argv = vec!["git".to_string(), "-C".to_string(), home_repo.clone()];
        argv.extend(args.iter().map(|a| a.to_string()));
        run(&argv)
    };
    for sha in [board_sha, live.as_str()] {
        if git(&["cat-file", "-e", &format!("{sha}^{{commit}}")]) != Some(0) {
            return Ok(None);
        }
    }
    Ok(match git(&["merge-base", "--is-ancestor", board_sha, &live]) {
        Some(0) => Some(BoardRelease::Ancestor),
        Some(1) => Some(BoardRelease::Other),
        _ => None,
    })
}

/// `datetime.fromisoformat(str(at).replace("Z", "+00:00")).timestamp()` for the spellings proven equal to Python's:
/// a date, `T` or a space, HH:MM:SS with no fraction or a 3- or 6-digit one, and an explicit `±HH:MM` UTC offset.
/// A naive stamp reads as local time in Python, which this process does not prove: it defers (`op_not_native`).
fn iso_epoch(at: &Value) -> Result<f64, String> {
    let s = match at {
        Value::String(s) => s.replace('Z', "+00:00"),
        other => {
            return Err(not_native(&format!(
                "updated_at {} has no proven str()",
                py_repr(other)
            )))
        }
    };
    let b = s.as_bytes();
    let unproven = || not_native(&format!("updated_at {s:?} is a spelling the port does not prove"));
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        if t.bytes().all(|c| c.is_ascii_digit()) {
            t.parse().ok()
        } else {
            None
        }
    };
    if b.len() < 25
        || b[4] != b'-'
        || b[7] != b'-'
        || !(b[10] == b'T' || b[10] == b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return Err(unproven());
    }
    let (y, mo, d, h, mi, se) = match (
        num(0..4),
        num(5..7),
        num(8..10),
        num(11..13),
        num(14..16),
        num(17..19),
    ) {
        (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) => (y, mo, d, h, mi, se),
        _ => return Err(unproven()),
    };
    let mut i = 19;
    let mut frac = 0.0;
    if b[i] == b'.' {
        let n = b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
        if n != 3 && n != 6 {
            return Err(unproven());
        }
        frac = num(i + 1..i + 1 + n).ok_or_else(unproven)? as f64 / 10f64.powi(n as i32);
        i += 1 + n;
    }
    let rest = &s[i..];
    let rb = rest.as_bytes();
    if rb.len() != 6 || !(rb[0] == b'+' || rb[0] == b'-') || rb[3] != b':' {
        return Err(unproven());
    }
    let (oh, om) = match (num(i + 1..i + 3), num(i + 4..i + 6)) {
        (Some(a), Some(c)) if a < 24 && c < 60 => (a, c),
        _ => return Err(unproven()),
    };
    // A real day is one the one calendar (fleetd-infra time.rs) gives back unchanged.
    let real_day = y >= 1
        && (1..=12).contains(&mo)
        && d >= 1
        && fleetd_infra::time::civil_from_days(fleetd_infra::time::days_from_civil(y, mo, d)) == (y, mo, d);
    if !real_day
        || h > 23
        || mi > 59
        || se > 59
        || y < 1
    {
        return Err(not_native(&format!(
            "updated_at {s:?} is no valid time"
        )));
    }
    let offset = (oh * 3600 + om * 60) * if rb[0] == b'-' { -1 } else { 1 };
    // gu::timegm: the UTC fields as epoch seconds (fleetd_infra's civil conversion, as gen3's).
    let epoch = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset;
    Ok(epoch as f64 + frac)
}

/// goal.py `_rust_alone_board_max_age_s(ctx)` from the setting's value: a positive int setting, else the shipped
/// `_RUST_ALONE_BOARD_MAX_AGE_S`.
pub fn rust_alone_max_age_s(got: Option<&Value>) -> i64 {
    match got.and_then(Value::as_i64) {
        Some(i) if i > 0 => i,
        _ => RUST_ALONE_BOARD_MAX_AGE_S,
    }
}

/// goal.py `_read_rust_alone_tally(global_dir, now, run, max_age_s)`: None when no board is published, the tally
/// when one describes the live release and is fresh, Err (UNKNOWN) otherwise.
pub fn rust_alone_tally(
    global_dir: Option<&Path>,
    now: f64,
    run: &GitRun,
    max_age_s: i64,
) -> Result<Option<Value>, String> {
    let Some(global_dir) = global_dir.filter(|g| !g.as_os_str().is_empty()) else {
        return Ok(None);
    };
    let sb = global_dir.join("artifacts/fleet/rust-only/scoreboard.json");
    let sbs = sb.to_string_lossy().into_owned();
    let bytes = match read_no_follow(&sb, MAX_JSON_BYTES, false) {
        Ok((b, _)) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("OSError: {e}")),
    };
    let doc = match decode_strict(&bytes) {
        Ok(v) => v,
        Err(e) => {
            return Err(not_native(&format!(
                "rust-alone scoreboard {sbs} does not parse strictly: {e}"
            )))
        }
    };
    let empty = Value::Object(Map::new());
    let doc = if doc.is_object() { doc } else if truthy(&doc) {
        return Err(not_native(&format!(
            "rust-alone scoreboard {sbs} is no mapping"
        )));
    } else {
        empty
    };
    let cov = doc.get("coverage").and_then(Value::as_object);
    let int = |k: &str| -> Result<Option<i64>, String> {
        match cov.and_then(|m| m.get(k)) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(_)) => Err(not_native("a scoreboard count that is a bool (Python's int subclass)")),
            Some(v) => match v.as_i64() {
                Some(i) => Ok(Some(i)),
                None => Ok(None),
            },
        }
    };
    let (passed, total) = match (int("passed"), int("total")) {
        (Ok(Some(p)), Ok(Some(t))) if t > 0 => (p, t),
        (Ok(_), Ok(_)) => {
            return Err(format!(
                "ValueError: rust-alone scoreboard {sbs} has no integer coverage.passed/total"
            ))
        }
        (Err(e), _) | (_, Err(e)) => return Err(e),
    };
    let board_sha = match doc.get("main_sha") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.clone(),
        _ => {
            return Err(format!(
                "ValueError: rust-alone scoreboard {sbs} records no main_sha, so it names no release it describes"
            ))
        }
    };
    let short: String = board_sha.chars().take(12).collect();
    let relation = board_on_live_release(global_dir, board_sha.trim(), run)?;
    match relation {
        None => {
            return Err(format!(
                "ValueError: rust-alone scoreboard {sbs} (main_sha {short}) cannot be measured against the live release: its ancestry is unread"
            ))
        }
        Some(BoardRelease::Other) => {
            return Err(format!(
                "ValueError: rust-alone scoreboard {sbs} describes release {short}, not the live release; it is UNKNOWN until the board is rebuilt for the live release"
            ))
        }
        Some(BoardRelease::Same | BoardRelease::Ancestor) => {}
    }
    let stamp = match doc.get("updated_at") {
        None | Some(Value::Null) => {
            return Err(format!(
                "ValueError: rust-alone scoreboard {sbs} has no readable updated_at"
            ))
        }
        Some(at) => iso_epoch(at)?,
    };
    // A board on the live release sha itself is fresh at any age (the follower rebuilds it only on a flip); the age
    // bound judges only a board on an ancestor of the live release.
    if relation == Some(BoardRelease::Ancestor) && now - stamp > max_age_s as f64 {
        return Err(format!(
            "ValueError: rust-alone scoreboard {sbs} is {}s old on release {short}, an ancestor of the live release (max {max_age_s}s)",
            (now - stamp) as i64
        ));
    }
    let mut out = Map::new();
    out.insert("python".into(), Value::from(total - passed));
    out.insert("rust".into(), Value::from(passed));
    out.insert("total".into(), Value::from(total));
    out.insert("basis".into(), Value::from("rust-alone"));
    out.insert("coverage_passed".into(), Value::from(passed));
    out.insert("coverage_total".into(), Value::from(total));
    if let Ok(Some(e)) = int("exercised") {
        out.insert("coverage_exercised".into(), Value::from(e));
    }
    Ok(Some(Value::Object(out)))
}

/// goal.py's `pyfmt.repr` for the one value kind this module can meet off the JSON path (the error text only).
fn py_repr(v: &Value) -> String {
    match v {
        Value::String(s) => format!("'{}'", s.replace('\'', "\\'")),
        Value::Null => "None".into(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}
