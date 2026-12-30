//! Every `fabd` reader of a seat, job `serves.seat`, booking `holder`/`booked_from`, maintenance
//! `hold_from`, `fab.p0_seats`, or `fab src` caller resolves here instead of comparing raw names.

use serde_json::{json, Value};
use std::io;
use std::path::Path;

/// Resolve a bare seat name or `<seat>/<helper>` holder name to today's seat name through
/// `fleetd_infra::seat_name::current_name_with`, keeping the original name when a live record
/// still stands at `<global>/fleetd-front/seats/<seat>.json` (or when that check cannot confirm
/// absence).
pub fn current_name(global_dir: Option<&Path>, name: &str) -> String {
    let Some(global) = global_dir.filter(|_| !name.is_empty()) else {
        return name.to_owned();
    };
    let (seat, suffix) = match name.split_once('/') {
        Some((head, rest)) if crate::route_read::holder_seat(name) == Some(head) => (head, Some(rest)),
        _ => (name, None),
    };
    let resolved = fleetd_infra::seat_name::current_name_with(global, seat.to_owned(), |s| {
        let live = global.join("fleetd-front").join("seats").join(format!("{s}.json"));
        match std::fs::symlink_metadata(&live) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Ok(_) => Ok(true),
            Err(_) => Err(()),
        }
    });
    if resolved == seat {
        return name.to_owned();
    }
    match suffix {
        Some(rest) => format!("{resolved}/{rest}"),
        None => resolved,
    }
}

/// ONE predicate comparing caller and holder seat names through the rename lineage.
pub fn same_seat(global_dir: Option<&Path>, a: &str, b: &str) -> bool {
    current_name(global_dir, a) == current_name(global_dir, b)
}

/// Whether `from` (`{seat, session}`) names the same seat (through lineage) or session as `made`.
pub fn same_from(global_dir: Option<&Path>, made: Option<&Value>, from: &Value) -> bool {
    let Some(made) = made else { return false };
    let seat_match = from
        .get("seat")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .zip(made.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()))
        .is_some_and(|(ask, held)| same_seat(global_dir, ask, held));
    let session_match = from
        .get("session")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .is_some_and(|s| made.get("session").and_then(Value::as_str) == Some(s));
    seat_match || session_match
}

/// Normalize `from["seat"]` (when present and non-empty) to today's seat name.
pub fn normalize_from(global_dir: Option<&Path>, mut from: Value) -> Value {
    if let Some(obj) = from.as_object_mut() {
        if let Some(seat) = obj.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            let now = current_name(global_dir, seat);
            if now != seat {
                obj.insert("seat".to_owned(), json!(now));
            }
        }
    }
    from
}

/// Resolve `FLEET_CHAT_NAME` / `FAB_CHAT_NAME` for CLI subcommands (`fab src`) using `env` to
/// locate `<fleet_home>/_global`.
pub fn src_seat_in(env: &dyn Fn(&str) -> Option<String>) -> String {
    let raw = ["FLEET_CHAT_NAME", "FAB_CHAT_NAME"]
        .iter()
        .find_map(|k| env(k).filter(|v| !v.is_empty()))
        .unwrap_or_default();
    if raw.is_empty() {
        return raw;
    }
    let global = fleetd_infra::fabhome::fleet_home_in(env).map(|h| h.join("_global"));
    current_name(global.as_deref(), &raw)
}
