//! The fleet intent log's lines a hook call writes with its answer (gen3 fleetd/hooks/rungs/pkill_pattern.py `_intent`,
//! its native twin gen3 rust/crates/fleetd-hooks/src/rungs/mod.rs `intent_append`): a rule's `intent_append` effect is
//! one line `<time in clock.zone, ISO with its offset> <seat>: <text>` appended to `home.intent_log_file` under the fleet
//! global dir (an absolute value as given, `~/` from HOME). pkill-pattern's unit-stop arm asks it for a core unit's stop
//! it refused or ran; the line is written before the answer leaves, a refusal's included. The seat is the friction
//! ledger's reading of it ([`super::friction`]), `unknown-seat` when none answers. Fail-open: a line that cannot be
//! written is lost, never the verdict.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use fleetd_infra::time::{civil_from_days, Zone};
use serde_json::Value;

use super::{record, Settlement};
use crate::effects::ValidatedEffect;

/// The effect's op.
pub const OP: &str = "intent_append";
const DEFAULT_FILE: &str = "intent-log.txt";
const DEFAULT_ZONE: &str = "America/Los_Angeles";

/// Whether settlement writes this effect itself: an `intent_append`, committed with the answer.
pub fn owns(effect: &ValidatedEffect) -> bool {
    effect.op == OP
}

/// The call's intent lines, written with its answer (crate::settle::committed).
pub fn committed(env: &record::Env<'_>, s: &Settlement) {
    for effect in s.after.iter().filter(|e| owns(e)) {
        let _ = append(env, s, effect);
    }
}

fn append(env: &record::Env<'_>, s: &Settlement, effect: &ValidatedEffect) -> Option<()> {
    let body = effect.args.get("text").and_then(Value::as_str).filter(|t| !t.is_empty())?;
    let seat = s.friction.seat.as_deref().filter(|v| !v.is_empty()).unwrap_or("unknown-seat");
    let text = |key: &str, default: &'static str| {
        env.settings.get(key).and_then(Value::as_str).filter(|v| !v.is_empty()).unwrap_or(default).to_string()
    };
    let dest = destination(env.global_dir, env.home, &text("home.intent_log_file", DEFAULT_FILE));
    let zone = Zone::load(Path::new("/usr/share/zoneinfo"), &text("clock.zone", DEFAULT_ZONE)).unwrap_or_else(|_| Zone::utc());
    let now = s.at as i64;
    let line = format!(
        "{} {}: {}\n",
        local_iso(now, zone.offset_at(now)),
        sanitize_line_part(seat),
        sanitize_line_part(body)
    );
    std::fs::create_dir_all(dest.parent()?).ok()?;
    let mut f = super::append_to(&dest, std::fs::OpenOptions::new().mode(0o644))?;
    f.write_all(line.as_bytes()).ok()
}

fn sanitize_line_part(s: &str) -> String {
    s.replace(['\r', '\n'], " ")
}

/// `home.intent_log_path`: an absolute name as given, `~/` from the daemon's HOME, else under the fleet global dir.
fn destination(global_dir: &Path, home: Option<&str>, name: &str) -> PathBuf {
    if let (Some(rest), Some(home)) = (name.strip_prefix("~/"), home.filter(|h| !h.is_empty())) {
        return Path::new(home).join(rest);
    }
    if name.starts_with('/') {
        return PathBuf::from(name);
    }
    global_dir.join(name)
}

/// `datetime.now(zone).isoformat(timespec="seconds")`: `YYYY-MM-DDTHH:MM:SS±HH:MM` for `epoch` at `offset` seconds east.
fn local_iso(epoch: i64, offset: i64) -> String {
    let local = epoch.saturating_add(offset);
    let (y, m, d) = civil_from_days(local.div_euclid(86_400));
    let secs = local.rem_euclid(86_400);
    let sign = if offset < 0 { '-' } else { '+' };
    let off = offset.unsigned_abs();
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}{sign}{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60, off / 3600, off % 3600 / 60)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_stamp_is_iso_with_its_offset() {
        assert_eq!(super::local_iso(1_796_515_200, -8 * 3600), "2026-12-05T16:00:00-08:00");
        assert_eq!(super::local_iso(0, 0), "1970-01-01T00:00:00+00:00");
    }

    #[test]
    fn sanitize_and_local_iso_handle_crlf_and_extreme_bounds() {
        assert_eq!(super::sanitize_line_part("seat\r\nforged"), "seat  forged");
        let _ = super::local_iso(i64::MAX, 3600);
        let _ = super::local_iso(i64::MIN, -3600);
        let _ = super::local_iso(0, i64::MIN);
    }
}
