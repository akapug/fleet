//! - Leg 1 (**drain before power-down**): reads `<global>/.state/node-drain/<node>/latest.json`
//!   plus its custody pair `<epoch>.json` via [`fleetd_seats::nodedrain::read_latest`] (NNUTS:
//!   reuses the landed custody validator, fail-closed on missing/corrupt/symlink/failed members).
//! - Leg 2 (**hands-free hub boot**): reads `<global>/.state/boot-ready/latest.json` written once
//!   per boot by `fleetd-front/src/phase.rs` (`Publisher::publish_ready`), cross-checked against
//!   `<proc_root>/sys/kernel/random/boot_id` and `<proc_root>/stat` `btime` (fail-closed on
//!   missing/corrupt/symlink/stale/non-hands-free receipts).
//! - Leg 3 (**every live seat carries its full fleet culture**): evaluates 0 red seat-card badges
//!   across live seats from the console's in-process [`crate::backing::BackingStore::read_seats_stated`]
//!   records (`crate::seat_card::TRAITS`), matching `:8642` `currentgates.py::console_culture_reading`.

use crate::backing::PageData;
use fleetd_infra::fs::{is_symlink_error, read_no_follow};
use fleetd_seats::nodedrain::{self, DIR, DRAINED, FAILED, RETURNED, RETURNING};
use fleetd_seats::wake::Reader;
use serde_json::{json, Value};
use std::path::Path;

const DRAIN_LABEL: &str = "a drain before the power-down";
const DRAIN_BAR: &str = "a drain (seats parked, work kept) with a receipt";
const DRAIN_SWEEP: &str = "found: rust/crates/fleetd-seats/src/nodedrain.rs:243";

const BOOT_READY_LABEL: &str = "hands-free hub boot";
const BOOT_READY_BAR: &str = "current-boot hands-free boot-ready receipt (crypttab_absent && linger_enabled, ok=true)";
const BOOT_READY_SWEEP: &str = "found: rust/crates/fleetd-front/src/phase.rs";
const BOOT_READY_DIR: &str = "boot-ready";
const BOOT_READY_SCHEMA_VERSION: u64 = 1;
const MAX_BOOT_READY_BYTES: u64 = 64 * 1024;
const MAX_PROC_STAT_BYTES: u64 = 256 * 1024;

const CULTURE_LABEL: &str = "every live seat carries its full fleet culture";
const CULTURE_SWEEP: &str = "found: rust/crates/fleetd-console/src/seat_card.rs:22";

/// Live seat states, matching `fleetd-chat/src/beaconcensus.rs:980` and `currentgates.py::LIVE_SEAT_STATES`.
const LIVE_SEAT_STATES: &[&str] = &[
    "Listening",
    "Working",
    "Paused",
    "Unattended",
    "Frozen",
    "Not listening",
    "Stuck",
    "Cut off",
];

fn clip_str(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn make_reading(
    label: &str,
    value: Value,
    ok: Value,
    basis: &str,
    why: Option<String>,
    bar: &str,
    sweep: &str,
) -> Value {
    let mut r = json!({
        "label": label,
        "value": value,
        "ok": ok,
        "basis": basis,
        "bar": bar,
        "leg": true,
        "sweep": sweep,
    });
    if let Some(w) = why {
        r["why"] = json!(w);
    }
    r
}

/// Read `<global>/.state/node-drain/<node>/latest.json` custody pairs via `fleetd_seats::nodedrain::read_latest`.
pub(crate) fn read_node_drain(global: &Path) -> Value {
    let dir = global.join(".state").join(DIR);
    let basis_base = format!("{}/<node>/latest.json", dir.display());
    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return json!({
                "verdict": "FAIL",
                "ok": false,
                "records": [],
                "errors": [],
                "failed_members": [],
                "node_dirs": 0,
                "basis": format!("{basis_base} (directory absent)"),
            });
        }
        Err(e) => {
            return json!({
                "state": "UNKNOWN",
                "verdict": "UNKNOWN",
                "why": format!("node-drain dir {} unreadable: {e}", dir.display()),
                "basis": basis_base,
            });
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return json!({
                "state": "UNKNOWN",
                "verdict": "UNKNOWN",
                "why": format!("node-drain path {} is not a regular directory", dir.display()),
                "basis": basis_base,
            });
        }
        Ok(_) => {}
    }

    let entries = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) => {
            return json!({
                "state": "UNKNOWN",
                "verdict": "UNKNOWN",
                "why": format!("node-drain dir {} read_dir failed: {e}", dir.display()),
                "basis": basis_base,
            });
        }
    };

    let mut names = Vec::new();
    let mut errors = Vec::new();
    for item in entries {
        match item {
            Ok(entry) => {
                let name = entry.file_name().to_string_lossy().into_owned();
                match entry.file_type() {
                    Ok(ft) if ft.is_symlink() => errors.push(format!("{name}: symlink node entry refused")),
                    Ok(ft) if ft.is_dir() => names.push(name),
                    Ok(_) => {}
                    Err(e) => errors.push(format!("{name}: entry stat failed: {e}")),
                }
            }
            Err(e) => errors.push(format!("dir entry unreadable: {e}")),
        }
    }
    names.sort();

    let mut records = Vec::new();
    let mut failed_members = Vec::new();
    let mut node_dirs = 0usize;

    for node in &names {
        if !nodedrain::valid_node(node) {
            errors.push(format!("{node:?}: invalid node name"));
            continue;
        }
        node_dirs += 1;
        match nodedrain::read_latest(global, node) {
            Reader::Absent => {}
            Reader::Unknown(why) => errors.push(format!("{node}: {why}")),
            Reader::Read(m) => {
                if !matches!(m.phase.as_str(), DRAINED | RETURNING | RETURNED)
                    || !m.at.is_finite()
                    || m.at <= 0.0
                {
                    errors.push(format!("{node}: invalid drain manifest phase {:?} or timestamp", m.phase));
                    continue;
                }
                let mut node_failed = 0usize;
                for member in m.members.iter().filter(|x| x.state == FAILED) {
                    node_failed += 1;
                    let suffix = member
                        .why
                        .as_deref()
                        .filter(|w| !w.is_empty())
                        .map(|w| format!(" ({w})"))
                        .unwrap_or_default();
                    failed_members.push(format!("{node}/{}{suffix}", member.seat));
                }
                records.push(json!({
                    "node": m.node,
                    "epoch": m.epoch,
                    "gen": m.gen,
                    "phase": m.phase,
                    "at": m.at,
                    "by": m.by,
                    "members": m.members.len(),
                    "down": m.down().count(),
                    "failed": node_failed,
                }));
            }
        }
    }

    let (verdict, ok) = if !failed_members.is_empty() {
        ("FAIL", json!(false))
    } else if !errors.is_empty() {
        ("UNKNOWN", Value::Null)
    } else if records.is_empty() {
        ("FAIL", json!(false))
    } else {
        ("PASS", json!(true))
    };

    json!({
        "verdict": verdict,
        "ok": ok,
        "records": records,
        "errors": errors,
        "failed_members": failed_members,
        "node_dirs": node_dirs,
        "basis": format!("{basis_base} + <epoch>.json (fleetd-seats nodedrain::read_latest; {node_dirs} node dirs)"),
    })
}

pub(crate) fn gate10_drain_reading(nd: &Value) -> Value {
    let basis = nd.get("basis").and_then(Value::as_str).unwrap_or("");
    if nd.get("state").and_then(Value::as_str) == Some("UNKNOWN") {
        let why = nd
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or("drain custody unread")
            .to_owned();
        return make_reading(DRAIN_LABEL, Value::Null, Value::Null, basis, Some(why), DRAIN_BAR, DRAIN_SWEEP);
    }
    let records = nd.get("records").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let errors: Vec<&str> = nd
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let failed: Vec<&str> = nd
        .get("failed_members")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();

    let rec_summary = records
        .iter()
        .map(|r| {
            format!(
                "{} epoch {} ({})",
                r.get("node").and_then(Value::as_str).unwrap_or("?"),
                r.get("epoch").and_then(Value::as_str).unwrap_or("?"),
                r.get("phase").and_then(Value::as_str).unwrap_or("?"),
            )
        })
        .collect::<Vec<_>>()
        .join(", ");

    if !failed.is_empty() {
        let failed_txt = clip_str(&failed.join(", "), 600);
        let value = if rec_summary.is_empty() {
            format!("FAILED members: {failed_txt}")
        } else {
            format!("{rec_summary}; FAILED members: {failed_txt}")
        };
        return make_reading(
            DRAIN_LABEL,
            Value::from(value),
            json!(false),
            basis,
            Some(format!("drain failed members: {failed_txt}")),
            DRAIN_BAR,
            DRAIN_SWEEP,
        );
    }
    if !errors.is_empty() {
        let err_txt = clip_str(&errors.join("; "), 600);
        return make_reading(
            DRAIN_LABEL,
            Value::Null,
            Value::Null,
            basis,
            Some(format!("corrupt drain custody: {err_txt}")),
            DRAIN_BAR,
            DRAIN_SWEEP,
        );
    }
    if records.is_empty() {
        return make_reading(
            DRAIN_LABEL,
            Value::from("never run: no node-drain/<node>/latest.json"),
            json!(false),
            basis,
            Some("never run: no node-drain/<node>/latest.json".into()),
            DRAIN_BAR,
            DRAIN_SWEEP,
        );
    }
    make_reading(DRAIN_LABEL, Value::from(rec_summary), json!(true), basis, None, DRAIN_BAR, DRAIN_SWEEP)
}

fn valid_boot_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn boot_id_prefix(id: &str) -> String {
    id.chars().take(8).collect()
}

fn read_current_boot(proc_root: &Path) -> Result<(String, u64), String> {
    let id_path = proc_root.join("sys/kernel/random/boot_id");
    let (id_bytes, _) = read_no_follow(&id_path, 4096, false)
        .map_err(|e| format!("current boot_id unread ({}): {e}", id_path.display()))?;
    let boot_id = std::str::from_utf8(&id_bytes)
        .map_err(|e| format!("current boot_id not UTF-8 ({}): {e}", id_path.display()))?
        .trim()
        .to_owned();
    if !valid_boot_id(&boot_id) {
        return Err(format!("current boot_id invalid in {}", id_path.display()));
    }

    let stat_path = proc_root.join("stat");
    let (stat_bytes, _) = read_no_follow(&stat_path, MAX_PROC_STAT_BYTES, false)
        .map_err(|e| format!("current btime unread ({}): {e}", stat_path.display()))?;
    let stat_text = std::str::from_utf8(&stat_bytes)
        .map_err(|e| format!("current /proc/stat not UTF-8 ({}): {e}", stat_path.display()))?;
    let btime = stat_text
        .lines()
        .find_map(|line| {
            let rest = line.strip_prefix("btime ")?;
            let val = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            (val > 0).then_some(val)
        })
        .ok_or_else(|| format!("current btime missing in {}", stat_path.display()))?;

    Ok((boot_id, btime))
}

fn boot_ready_unknown(basis: &str, why: String) -> Value {
    json!({
        "state": "UNKNOWN",
        "verdict": "UNKNOWN",
        "ok": Value::Null,
        "why": why,
        "basis": basis,
    })
}

fn boot_ready_missing(basis: &str) -> Value {
    let msg = format!("never run: no boot-ready receipt at {basis}");
    json!({
        "verdict": "FAIL",
        "ok": false,
        "summary": msg,
        "why": format!("never run: no boot-ready receipt at {basis}"),
        "basis": basis,
    })
}

/// Read `<global>/.state/boot-ready/latest.json` (fail-closed on symlinks, corruption, wrong schema,
/// unreadable `/proc`, stale boot_id/btime, or `hands_free == false` / `ok == false`).
pub(crate) fn read_boot_ready(global: &Path, proc_root: &Path) -> Value {
    let state_dir = global.join(".state");
    let dir = state_dir.join(BOOT_READY_DIR);
    let latest = dir.join("latest.json");
    let basis = latest.display().to_string();

    match std::fs::symlink_metadata(&state_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return boot_ready_missing(&basis),
        Err(e) => {
            return boot_ready_unknown(&basis, format!("state dir {} unreadable: {e}", state_dir.display()));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return boot_ready_unknown(&basis, format!("state path {} is not a regular directory", state_dir.display()));
        }
        Ok(_) => {}
    }

    match std::fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return boot_ready_missing(&basis),
        Err(e) => {
            return boot_ready_unknown(&basis, format!("boot-ready dir {} unreadable: {e}", dir.display()));
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return boot_ready_unknown(&basis, format!("boot-ready path {} is not a regular directory", dir.display()));
        }
        Ok(_) => {}
    }

    let bytes = match read_no_follow(&latest, MAX_BOOT_READY_BYTES, false) {
        Ok((b, _)) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return boot_ready_missing(&basis),
        Err(e) if is_symlink_error(&e) => {
            return boot_ready_unknown(&basis, format!("symlinked boot-ready receipt refused: {basis}"));
        }
        Err(e) => {
            return boot_ready_unknown(&basis, format!("boot-ready receipt unreadable ({basis}): {e}"));
        }
    };

    let doc = match fleetd_infra::json::decode_strict(&bytes) {
        Ok(v) => v,
        Err(e) => {
            return boot_ready_unknown(&basis, format!("corrupt boot-ready receipt JSON ({basis}): {e}"));
        }
    };
    let Some(obj) = doc.as_object() else {
        return boot_ready_unknown(&basis, format!("boot-ready receipt ({basis}) is not a JSON object"));
    };

    let Some(schema_version) = obj.get("schema_version").and_then(Value::as_u64) else {
        return boot_ready_unknown(&basis, format!("boot-ready receipt missing integer schema_version ({basis})"));
    };
    if schema_version != BOOT_READY_SCHEMA_VERSION {
        return boot_ready_unknown(
            &basis,
            format!("boot-ready receipt schema_version {schema_version}, want {BOOT_READY_SCHEMA_VERSION}"),
        );
    }

    let Some(rec_boot_id) = obj.get("boot_id").and_then(Value::as_str).filter(|s| valid_boot_id(s)) else {
        return boot_ready_unknown(&basis, format!("boot-ready receipt missing valid boot_id ({basis})"));
    };
    let Some(rec_btime) = obj.get("btime").and_then(Value::as_u64).filter(|&b| b > 0) else {
        return boot_ready_unknown(&basis, format!("boot-ready receipt missing valid btime ({basis})"));
    };
    let Some(uptime_s) = obj
        .get("uptime_s")
        .and_then(Value::as_f64)
        .filter(|u| u.is_finite() && *u >= 0.0)
    else {
        return boot_ready_unknown(&basis, format!("boot-ready receipt missing valid uptime_s ({basis})"));
    };
    let Some(crypttab_absent) = obj.get("crypttab_absent").and_then(Value::as_bool) else {
        return boot_ready_unknown(&basis, format!("boot-ready receipt missing boolean crypttab_absent ({basis})"));
    };
    let Some(linger_enabled) = obj.get("linger_enabled").and_then(Value::as_bool) else {
        return boot_ready_unknown(&basis, format!("boot-ready receipt missing boolean linger_enabled ({basis})"));
    };
    let Some(hands_free) = obj.get("hands_free").and_then(Value::as_bool) else {
        return boot_ready_unknown(&basis, format!("boot-ready receipt missing boolean hands_free ({basis})"));
    };
    let Some(rec_ok) = obj.get("ok").and_then(Value::as_bool) else {
        return boot_ready_unknown(&basis, format!("boot-ready receipt missing boolean ok ({basis})"));
    };

    let (cur_boot_id, cur_btime) = match read_current_boot(proc_root) {
        Ok(pair) => pair,
        Err(why) => return boot_ready_unknown(&basis, why),
    };

    let ts_utc = obj.get("ts_utc").and_then(Value::as_str).unwrap_or("");
    let rec_prefix = boot_id_prefix(rec_boot_id);
    let cur_prefix = boot_id_prefix(&cur_boot_id);

    if rec_boot_id != cur_boot_id || rec_btime != cur_btime {
        let msg = format!(
            "STALE: receipt boot_id {rec_prefix} (btime {rec_btime}) does not match current boot {cur_prefix} (btime {cur_btime})"
        );
        return json!({
            "verdict": "FAIL",
            "ok": false,
            "boot_id": rec_boot_id,
            "btime": rec_btime,
            "current_boot_id": cur_boot_id,
            "current_btime": cur_btime,
            "uptime_s": uptime_s,
            "ts_utc": ts_utc,
            "crypttab_absent": crypttab_absent,
            "linger_enabled": linger_enabled,
            "hands_free": hands_free,
            "receipt_ok": rec_ok,
            "summary": msg,
            "why": format!("STALE: receipt boot_id {rec_prefix} (btime {rec_btime}) does not match current boot {cur_prefix} (btime {cur_btime})"),
            "basis": basis,
        });
    }

    if !hands_free || !rec_ok || !crypttab_absent || !linger_enabled {
        let msg = format!(
            "FAIL: boot {rec_prefix} ready at uptime {uptime_s:.1}s not hands-free (crypttab_absent={crypttab_absent}, linger_enabled={linger_enabled}, hands_free={hands_free}, ok={rec_ok})"
        );
        return json!({
            "verdict": "FAIL",
            "ok": false,
            "boot_id": rec_boot_id,
            "btime": rec_btime,
            "current_boot_id": cur_boot_id,
            "current_btime": cur_btime,
            "uptime_s": uptime_s,
            "ts_utc": ts_utc,
            "crypttab_absent": crypttab_absent,
            "linger_enabled": linger_enabled,
            "hands_free": hands_free,
            "receipt_ok": rec_ok,
            "summary": msg,
            "why": format!("FAIL: boot {rec_prefix} not hands-free (crypttab_absent={crypttab_absent}, linger_enabled={linger_enabled}, hands_free={hands_free}, ok={rec_ok})"),
            "basis": basis,
        });
    }

    let summary = format!(
        "PASS: ready at uptime {uptime_s:.1}s, boot {rec_prefix} (crypttab_absent={crypttab_absent}, linger_enabled={linger_enabled})"
    );
    json!({
        "verdict": "PASS",
        "ok": true,
        "boot_id": rec_boot_id,
        "btime": rec_btime,
        "current_boot_id": cur_boot_id,
        "current_btime": cur_btime,
        "uptime_s": uptime_s,
        "ts_utc": ts_utc,
        "crypttab_absent": crypttab_absent,
        "linger_enabled": linger_enabled,
        "hands_free": hands_free,
        "receipt_ok": rec_ok,
        "summary": summary,
        "basis": basis,
    })
}

pub(crate) fn gate10_boot_ready_reading(br: &Value) -> Value {
    let basis = br.get("basis").and_then(Value::as_str).unwrap_or("");
    if br.get("state").and_then(Value::as_str) == Some("UNKNOWN")
        || br.get("verdict").and_then(Value::as_str) == Some("UNKNOWN")
    {
        let why = br
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or("boot-ready receipt unread")
            .to_owned();
        return make_reading(
            BOOT_READY_LABEL,
            Value::Null,
            Value::Null,
            basis,
            Some(why),
            BOOT_READY_BAR,
            BOOT_READY_SWEEP,
        );
    }
    let summary = br.get("summary").cloned().unwrap_or(Value::Null);
    let ok = br.get("ok").cloned().unwrap_or(Value::Null);
    let why = br.get("why").and_then(Value::as_str).map(str::to_owned);
    make_reading(BOOT_READY_LABEL, summary, ok, basis, why, BOOT_READY_BAR, BOOT_READY_SWEEP)
}

/// Evaluate live-seat culture badges from the in-process `BackingStore::read_seats_stated` PageData.
pub(crate) fn read_seat_culture(seats_page: Option<&PageData>) -> Value {
    let basis = "in-process console seat cards (BackingStore::read_seats_stated; badges from fleetd-console seat_card::TRAITS)";
    let Some(page) = seats_page else {
        return json!({
            "state": "UNKNOWN",
            "verdict": "UNKNOWN",
            "why": "console seat cards not read this pass",
            "basis": basis,
        });
    };
    if page.state != "ok" {
        let why = page
            .sources
            .iter()
            .find_map(|s| s.why.as_deref())
            .filter(|w| !w.is_empty())
            .unwrap_or("console seat cards unread");
        return json!({
            "state": "UNKNOWN",
            "verdict": "UNKNOWN",
            "why": why,
            "basis": basis,
        });
    }
    let Some(records) = page.facts.get("records").and_then(Value::as_array) else {
        return json!({
            "state": "UNKNOWN",
            "verdict": "UNKNOWN",
            "why": "console seat cards missing records array",
            "basis": basis,
        });
    };

    let total = records.len();
    let mut live_n = 0usize;
    let mut red_lines = Vec::new();
    let mut red_seats = Vec::new();
    let mut bare = Vec::new();

    for rec in records {
        let Some(obj) = rec.as_object() else { continue };
        let state = obj.get("state").and_then(Value::as_str).unwrap_or("");
        if !LIVE_SEAT_STATES.contains(&state) {
            continue;
        }
        live_n += 1;
        let seat = obj.get("seat").and_then(Value::as_str).unwrap_or("?");
        let family = obj.get("family").and_then(Value::as_str).unwrap_or("?");
        let Some(traits) = obj.get("traits").and_then(Value::as_object).filter(|m| !m.is_empty()) else {
            bare.push(seat.to_owned());
            continue;
        };
        let mut keys: Vec<&String> = traits.keys().collect();
        keys.sort();
        let mut bad = Vec::new();
        let mut bad_names = Vec::new();
        for key in keys {
            if let Some(v) = traits.get(key).and_then(Value::as_object) {
                if v.get("color").and_then(Value::as_str) == Some("red") {
                    let detail = v.get("detail").and_then(Value::as_str).unwrap_or("");
                    bad.push(format!("{key} ({})", clip_str(detail, 80)));
                    bad_names.push(key.clone());
                }
            }
        }
        if !bad.is_empty() {
            red_lines.push(format!("{seat} [{state}, {family}]: {}", bad.join("; ")));
            red_seats.push(json!({
                "seat": seat,
                "state": state,
                "family": family,
                "red_traits": bad_names,
            }));
        }
    }

    let (verdict, ok, why) = if !red_lines.is_empty() {
        ("FAIL", json!(false), Some(format!("RED: {}", clip_str(&red_lines.join(" | "), 900))))
    } else if !bare.is_empty() {
        ("UNKNOWN", Value::Null, Some(format!("no badges for {}", bare.join(", "))))
    } else if live_n == 0 {
        ("UNKNOWN", Value::Null, Some("the console lists no live seat".to_owned()))
    } else {
        ("PASS", json!(true), None)
    };

    let mut summary = format!(
        "{live_n} live seats of {total}: {} with a red badge{}",
        red_lines.len(),
        if bare.is_empty() { String::new() } else { format!("; {} without badges", bare.len()) }
    );
    if !red_lines.is_empty() {
        summary.push_str(". RED: ");
        summary.push_str(&clip_str(&red_lines.join(" | "), 900));
    }

    let mut out = json!({
        "verdict": verdict,
        "ok": ok,
        "total_seats": total,
        "live_seats": live_n,
        "red_count": red_lines.len(),
        "bare_count": bare.len(),
        "red_seats": red_seats,
        "bare_seats": bare,
        "summary": summary,
        "basis": basis,
    });
    if let Some(w) = why {
        out["why"] = json!(w);
    }
    out
}

pub(crate) fn gate10_culture_reading(sc: &Value) -> Value {
    let bar = format!(
        "no red seat-card badge on a live seat (console /seats: {}; waiter has no badge of its own, the assistant tool counts under mcps)",
        crate::seat_card::TRAITS.join(", ")
    );
    let basis = sc.get("basis").and_then(Value::as_str).unwrap_or("");
    if sc.get("state").and_then(Value::as_str) == Some("UNKNOWN") {
        let why = sc
            .get("why")
            .and_then(Value::as_str)
            .unwrap_or("console seat cards not read this pass")
            .to_owned();
        return make_reading(CULTURE_LABEL, Value::Null, Value::Null, basis, Some(why), &bar, CULTURE_SWEEP);
    }
    let summary = sc
        .get("summary")
        .cloned()
        .unwrap_or(Value::Null);
    let ok = sc.get("ok").cloned().unwrap_or(Value::Null);
    let why = sc.get("why").and_then(Value::as_str).map(str::to_owned);
    make_reading(CULTURE_LABEL, summary, ok, basis, why, &bar, CULTURE_SWEEP)
}

/// Attach `node_drain`, `boot_ready`, and `seat_culture` facts and wire Gate 10's readings onto `page`.
pub(crate) fn attach(page: &mut PageData, global: &Path, seats: Option<&PageData>) {
    attach_with_proc(page, global, seats, Path::new("/proc"));
}

/// Testable inner form of [`attach`] with a parameterized `/proc` root.
pub(crate) fn attach_with_proc(page: &mut PageData, global: &Path, seats: Option<&PageData>, proc_root: &Path) {
    let nd = read_node_drain(global);
    let br = read_boot_ready(global, proc_root);
    let sc = read_seat_culture(seats);
    let drain_r = gate10_drain_reading(&nd);
    let boot_ready_r = gate10_boot_ready_reading(&br);
    let culture_r = gate10_culture_reading(&sc);

    page.facts.insert("node_drain".into(), nd);
    page.facts.insert("boot_ready".into(), br);
    page.facts.insert("seat_culture".into(), sc);

    if let Some(rows) = page
        .facts
        .get_mut("gates")
        .and_then(|g| g.get_mut("rows"))
        .and_then(Value::as_array_mut)
    {
        if let Some(g10) = rows.iter_mut().find(|r| r.get("gate").and_then(Value::as_u64) == Some(10)) {
            if let Some(readings) = g10.get_mut("readings").and_then(Value::as_array_mut) {
                readings.insert(0, drain_r);
                readings.insert(1, boot_ready_r);
                readings.push(culture_r);
            }
        }
    }
}

pub(crate) fn fallback_gate10_row(readings: Vec<Value>) -> Value {
    json!({
        "gate": 10,
        "name": "power down / up",
        "verdict": Value::Null,
        "seed_measured": "not on the 12-07 board",
        "items": Value::Null,
        "a_main": Value::Null,
        "a_lanes_seeded": Value::Null,
        "a_lanes_left": Value::Null,
        "a_landed_since_seed": Value::Null,
        "b": Value::Null,
        "c": Value::Null,
        "unclassified": Value::Null,
        "tips": {"landed": [], "on_lane": [], "unread": []},
        "readings": readings
    })
}

pub(crate) fn draw_drain_summary(v: &Value) -> String {
    let verdict = v.get("verdict").and_then(Value::as_str).unwrap_or("UNKNOWN");
    let recs = v.get("records").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let errs = v.get("errors").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    format!("{verdict} ({recs} node record(s), {errs} custody error(s))")
}

pub(crate) fn draw_culture_summary(v: &Value) -> String {
    let verdict = v.get("verdict").and_then(Value::as_str).unwrap_or("UNKNOWN");
    match v.get("summary").and_then(Value::as_str) {
        Some(s) => format!("{verdict}: {s}"),
        None => verdict.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use crate::backing::PageData;
    use crate::door::{BackendOutcome, OwnerDoor, OwnerDoorBackend};
    use crate::console_board::{ConsoleBoard, ConsoleSources, CONFIG_FILE, PAGE as BOARD_PAGE};
    use crate::http::{Console, DomainWrite, WriteError, WriteOutcome};
    use crate::listen::ListenerKind;
    use crate::seat_card::TRAITS;
    use crate::seat_walk::{Culture, SeatWalk, WalkResult};
    use crate::settings::{ConsoleSettings, OwnerDoorSettings};
    use fleetd_seats::nodedrain::{self, Manifest, Member, DRAINED, FAILED, HELD_DOWN, MANIFEST_V, RETURNED};
    use serde_json::{json, Map, Value};
    use std::collections::BTreeMap;
    use std::io::Cursor;
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    fn tmp(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let d = std::env::temp_dir().join(format!("g5b-g10-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn ok_health() -> PageData {
        let facts = json!({
            "status": "ok",
            "gauges": {
                "uptime_s": 100,
                "hook_p50_ms": 2.0,
                "hook_p95_ms": 10.0,
                "hook_samples": 1,
                "unanswered_calls": 0,
                "refused_calls": 0,
                "total_calls": 1
            },
            "bars": {},
            "reasons": [],
            "notes": []
        });
        PageData {
            state: "ok".into(),
            sources: Vec::new(),
            facts: facts.as_object().cloned().unwrap(),
        }
    }

    fn plant_board(root: &Path, include_gate10_in_seed: bool) -> ConsoleSources {
        let g = root.join("global");
        let journal = root.join("journal");
        let ps = root.join("proc/self");
        put(&g.join(CONFIG_FILE), &json!({"journal": journal, "land": root.join("land")}).to_string());
        put(&ps.join("stat"), "4242 (fleetd) S 1 4242");
        put(&ps.join("status"), "Name:\tfleetd\nRssAnon:\t 2048 kB\n");
        let mut gates = vec![json!({
            "gate": 1, "name": "hub usable", "verdict": "PARTIAL", "measured": "m",
            "items": 1, "a_main": 0, "a_lanes": 0, "b": 0, "c": 0, "unclassified": 0, "tips": []
        })];
        if include_gate10_in_seed {
            gates.push(json!({
                "gate": 10, "name": "power down / up", "verdict": Value::Null, "measured": "not on the 12-07 board",
                "items": 0, "a_main": 0, "a_lanes": 0, "b": 0, "c": 0, "unclassified": 0, "tips": []
            }));
        }
        put(
            &journal.join("gates-seed.json"),
            &json!({"source": "table.md", "measured": "12-07", "base_main": "abc", "gates": gates}).to_string(),
        );
        ConsoleSources {
            global: g,
            proc_root: root.join("proc"),
            proc_self: ps,
            cgroup_root: root.join("cg"),
            home: Some(root.join("home")),
            state_home: None,
        }
    }

    fn gate10_reading_by_label<'a>(d: &'a Value, label: &str) -> &'a Value {
        let rows = d["gates"]["rows"].as_array().expect("gates.rows array");
        let g10 = rows.iter().find(|r| r["gate"] == json!(10)).expect("gate 10 row present");
        let rs = g10["readings"].as_array().expect("gate 10 readings array");
        rs.iter()
            .find(|r| r["label"] == json!(label))
            .unwrap_or_else(|| panic!("missing Gate 10 reading {label:?} in {rs:?}"))
    }

    fn manifest(node: &str, gen: &str, phase: &str, members: Vec<Member>) -> Manifest {
        Manifest {
            v: MANIFEST_V,
            node: node.to_owned(),
            gen: gen.to_owned(),
            epoch: nodedrain::epoch_of(node, gen),
            because: "hub reboot".to_owned(),
            by: "ops-seat".to_owned(),
            at: 1_797_200_000.0,
            phase: phase.to_owned(),
            force: false,
            return_by: None,
            opened: None,
            held: None,
            members,
        }
    }

    fn all_green_traits() -> Value {
        let mut m = Map::new();
        for t in TRAITS {
            m.insert(t.to_owned(), json!({"color": "green", "detail": format!("{t} ok")}));
        }
        Value::Object(m)
    }

    fn seats_page(records: Vec<Value>) -> PageData {
        let mut facts = Map::new();
        facts.insert("count".into(), json!(records.len()));
        facts.insert("records".into(), Value::Array(records));
        PageData { state: "ok".into(), sources: Vec::new(), facts }
    }

    #[test]
    fn gate10_missing_node_drain_fails_closed() {
        let root = tmp("drain-missing");
        let src = plant_board(&root, false);
        let board = ConsoleBoard::new(src.clone(), false);

        let d = Value::Object(board.read_at_with_seats(&ok_health(), None, None, 1_797_200_100.0, true).facts);
        let r = gate10_reading_by_label(&d, "a drain before the power-down");
        assert_eq!(r["ok"], json!(false), "missing node-drain must fail closed: {r}");
        assert!(
            r["value"].as_str().unwrap_or("").contains("never run"),
            "missing drain value should explain never run: {r}"
        );
        assert_eq!(d["node_drain"]["verdict"], json!("FAIL"), "{}", d["node_drain"]);

        // Empty node dir with no latest.json must also FAIL.
        std::fs::create_dir_all(src.global.join(".state/node-drain/hub")).unwrap();
        let d2 = Value::Object(board.read_at_with_seats(&ok_health(), None, None, 1_797_200_100.0, true).facts);
        let r2 = gate10_reading_by_label(&d2, "a drain before the power-down");
        assert_eq!(r2["ok"], json!(false), "empty node-drain dir must fail closed: {r2}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate10_corrupt_symlink_torn_and_failed_node_drain_fail_closed() {
        let root = tmp("drain-corrupt");
        let src = plant_board(&root, true);
        let board = ConsoleBoard::new(src.clone(), false);
        let hub_dir = src.global.join(".state/node-drain/hub");

        // 1. Corrupt JSON -> UNKNOWN (fail-closed).
        put(&hub_dir.join("latest.json"), "{not-valid-json");
        let d = Value::Object(board.read_at_with_seats(&ok_health(), None, None, 1_797_200_100.0, true).facts);
        let r = gate10_reading_by_label(&d, "a drain before the power-down");
        assert!(r["ok"].is_null() && r["value"].is_null(), "corrupt JSON must be UNKNOWN: {r}");
        assert!(!r["why"].as_str().unwrap_or("").is_empty(), "corrupt JSON must name why: {r}");

        // 2. Torn custody (latest.json valid manifest, epoch pair missing) -> UNKNOWN (fail-closed).
        let m_torn = manifest("hub", "g1", DRAINED, vec![]);
        put(&hub_dir.join("latest.json"), &serde_json::to_string(&m_torn).unwrap());
        let d2 = Value::Object(board.read_at_with_seats(&ok_health(), None, None, 1_797_200_100.0, true).facts);
        let r2 = gate10_reading_by_label(&d2, "a drain before the power-down");
        assert!(r2["ok"].is_null() && r2["value"].is_null(), "missing epoch pair must be UNKNOWN: {r2}");

        // 3. Symlinked latest.json -> UNKNOWN (fail-closed).
        let outside = root.join("outside.json");
        put(&outside, &serde_json::to_string(&m_torn).unwrap());
        std::fs::remove_file(hub_dir.join("latest.json")).unwrap();
        std::os::unix::fs::symlink(&outside, hub_dir.join("latest.json")).unwrap();
        let d3 = Value::Object(board.read_at_with_seats(&ok_health(), None, None, 1_797_200_100.0, true).facts);
        let r3 = gate10_reading_by_label(&d3, "a drain before the power-down");
        assert!(r3["ok"].is_null() && r3["value"].is_null(), "symlinked receipt must be UNKNOWN: {r3}");
        std::fs::remove_file(hub_dir.join("latest.json")).unwrap();

        // 4. Valid custody manifest with a failed member -> FAIL.
        let m_fail = manifest(
            "hub",
            "g2",
            DRAINED,
            vec![Member {
                seat: "fleet-alpha".into(),
                picked: "process".into(),
                state: FAILED.into(),
                stop: "queued".into(),
                why: Some("waiter not armed".into()),
                ..Default::default()
            }],
        );
        nodedrain::write(&src.global, &m_fail).unwrap();
        let d4 = Value::Object(board.read_at_with_seats(&ok_health(), None, None, 1_797_200_100.0, true).facts);
        let r4 = gate10_reading_by_label(&d4, "a drain before the power-down");
        assert_eq!(r4["ok"], json!(false), "failed member in drain receipt must FAIL: {r4}");
        assert!(
            r4["value"].as_str().unwrap_or("").contains("fleet-alpha")
                || r4["why"].as_str().unwrap_or("").contains("fleet-alpha"),
            "failed drain must name the failed seat: {r4}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate10_valid_node_drain_receipt_passes() {
        let root = tmp("drain-pass");
        let src = plant_board(&root, false);
        let board = ConsoleBoard::new(src.clone(), false);

        // Drained receipt with parked member -> PASS.
        let m_drained = manifest(
            "hub",
            "g10",
            DRAINED,
            vec![Member {
                seat: "fleet-alpha".into(),
                picked: "process".into(),
                state: HELD_DOWN.into(),
                stop: "already stopped".into(),
                ..Default::default()
            }],
        );
        nodedrain::write(&src.global, &m_drained).unwrap();
        let d = Value::Object(board.read_at_with_seats(&ok_health(), None, None, 1_797_200_100.0, true).facts);
        let r = gate10_reading_by_label(&d, "a drain before the power-down");
        assert_eq!(r["ok"], json!(true), "valid drained receipt must PASS: {r}");
        assert!(r["value"].as_str().unwrap_or("").contains("hub epoch hub-g10"), "{r}");
        assert_eq!(d["node_drain"]["verdict"], json!("PASS"), "{}", d["node_drain"]);

        // Returned receipt -> PASS.
        let m_ret = manifest(
            "hub",
            "g11",
            RETURNED,
            vec![Member {
                seat: "fleet-alpha".into(),
                picked: "process".into(),
                state: RETURNED.into(),
                stop: "already stopped".into(),
                ..Default::default()
            }],
        );
        nodedrain::write(&src.global, &m_ret).unwrap();
        let d2 = Value::Object(board.read_at_with_seats(&ok_health(), None, None, 1_797_200_100.0, true).facts);
        let r2 = gate10_reading_by_label(&d2, "a drain before the power-down");
        assert_eq!(r2["ok"], json!(true), "valid returned receipt must PASS: {r2}");
        assert!(r2["value"].as_str().unwrap_or("").contains("hub epoch hub-g11"), "{r2}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate10_seat_culture_red_badge_fails_and_names_seat_and_traits() {
        let root = tmp("culture-red");
        let src = plant_board(&root, false);
        let board = ConsoleBoard::new(src, false);

        let mut bad_traits = all_green_traits();
        bad_traits["hooks"] = json!({"color": "red", "detail": "no settings.json"});
        bad_traits["rules"] = json!({"color": "red", "detail": "CLAUDE.md missing"});
        let mut retired_traits = all_green_traits();
        retired_traits["skills"] = json!({"color": "red", "detail": "retired seat ignored"});

        let sp = seats_page(vec![
            json!({"seat": "fleet-alpha", "state": "Listening", "family": "anthropic", "traits": bad_traits}),
            json!({"seat": "fleet-beta", "state": "Working", "family": "codex", "traits": all_green_traits()}),
            json!({"seat": "old-seat", "state": "Retired", "family": "anthropic", "traits": retired_traits}),
        ]);
        let d = Value::Object(board.read_at_with_seats(&ok_health(), None, Some(&sp), 1_797_200_100.0, true).facts);
        let r = gate10_reading_by_label(&d, "every live seat carries its full fleet culture");
        assert_eq!(r["ok"], json!(false), "red badge on live seat must FAIL: {r}");
        let v = r["value"].as_str().unwrap_or("");
        assert!(v.contains("2 live seats of 3: 1 with a red badge"), "{r}");
        assert!(v.contains("fleet-alpha") && v.contains("hooks") && v.contains("rules"), "{r}");
        assert!(!v.contains("old-seat"), "retired seat must not fail live culture: {r}");
        assert_eq!(d["seat_culture"]["verdict"], json!("FAIL"), "{}", d["seat_culture"]);

        // Live seat without traits -> UNKNOWN (fail-closed).
        let sp_bare = seats_page(vec![
            json!({"seat": "fleet-bare", "state": "Listening", "family": "anthropic"}),
        ]);
        let d_bare = Value::Object(board.read_at_with_seats(&ok_health(), None, Some(&sp_bare), 1_797_200_100.0, true).facts);
        let r_bare = gate10_reading_by_label(&d_bare, "every live seat carries its full fleet culture");
        assert!(r_bare["ok"].is_null(), "live seat without badges must be UNKNOWN: {r_bare}");
        assert!(r_bare["why"].as_str().unwrap_or("").contains("fleet-bare"), "{r_bare}");

        // Zero live seats -> UNKNOWN (fail-closed).
        let sp_none = seats_page(vec![
            json!({"seat": "old-seat", "state": "Retired", "family": "anthropic", "traits": all_green_traits()}),
        ]);
        let d_none = Value::Object(board.read_at_with_seats(&ok_health(), None, Some(&sp_none), 1_797_200_100.0, true).facts);
        let r_none = gate10_reading_by_label(&d_none, "every live seat carries its full fleet culture");
        assert!(r_none["ok"].is_null(), "zero live seats must be UNKNOWN: {r_none}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate10_seat_culture_zero_red_badges_passes() {
        let root = tmp("culture-pass");
        let src = plant_board(&root, false);
        let board = ConsoleBoard::new(src, false);

        let mut yellow_ok = all_green_traits();
        yellow_ok["mcps"] = json!({"color": "yellow", "detail": "astool on PATH"});
        let sp = seats_page(vec![
            json!({"seat": "fleet-alpha", "state": "Listening", "family": "anthropic", "traits": all_green_traits()}),
            json!({"seat": "fleet-beta", "state": "Working", "family": "codex", "traits": yellow_ok}),
            json!({"seat": "fleet-gone", "state": "Gone", "family": "codex", "traits": {"hooks": {"color": "red", "detail": "gone"}}}),
        ]);
        let d = Value::Object(board.read_at_with_seats(&ok_health(), None, Some(&sp), 1_797_200_100.0, true).facts);
        let r = gate10_reading_by_label(&d, "every live seat carries its full fleet culture");
        assert_eq!(r["ok"], json!(true), "0 red badges on live seats must PASS: {r}");
        assert!(
            r["value"].as_str().unwrap_or("").contains("2 live seats of 3: 0 with a red badge"),
            "{r}"
        );
        assert_eq!(d["seat_culture"]["verdict"], json!("PASS"), "{}", d["seat_culture"]);

        let _ = std::fs::remove_dir_all(&root);
    }


    struct NoBackend;
    impl OwnerDoorBackend for NoBackend {
        fn read_api(&self, path: &str, _param: &str) -> Result<Value, (u16, String)> {
            Err((503, format!("{path} unbound")))
        }
        fn write_api(&self, path: &str, _payload: Value) -> BackendOutcome {
            BackendOutcome::Unknown(format!("{path} unbound"))
        }
    }

    struct NoWriter;
    impl DomainWrite for NoWriter {
        fn write(&self, path: &str, _payload: Value) -> Result<WriteOutcome, WriteError> {
            Err(WriteError::unknown(format!("{path} unbound")))
        }
    }

    struct Stream {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }
    impl std::io::Read for Stream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.input.read(buf)
        }
    }
    impl std::io::Write for Stream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct FixedWalk {
        global: PathBuf,
        user_home: PathBuf,
        waiters: BTreeMap<String, Vec<i32>>,
    }
    impl SeatWalk for FixedWalk {
        fn states(&self, records: &[(String, Map<String, Value>)]) -> Vec<(String, String)> {
            records.iter().map(|_| ("Listening".to_owned(), "live in test".to_owned())).collect()
        }
        fn global_dir(&self) -> Option<&Path> {
            Some(&self.global)
        }
        fn walk(&self, records: &[(String, Map<String, Value>)]) -> WalkResult {
            WalkResult {
                states: self.states(records),
                waiters: Some(self.waiters.clone()),
                culture: Some(Culture {
                    vendor_words: Vec::new(),
                    user_home: Some(self.user_home.clone()),
                    assistant_on_path: true,
                    assistant_name: "astool".to_string(),
                    guides: None,
                }),
                ..Default::default()
            }
        }
    }

    fn http_get(console: &Console, path: &str) -> (u16, String) {
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:7433\r\n\r\n");
        let mut s = Stream { input: Cursor::new(req.into_bytes()), output: Vec::new() };
        console
            .handle_stream(&mut s, IpAddr::V4(Ipv4Addr::LOCALHOST), ListenerKind::Loopback)
            .unwrap();
        let raw = String::from_utf8_lossy(&s.output).into_owned();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        (status, body.to_owned())
    }

    #[test]
    fn gate10_http_current_wires_in_process_seat_card_and_node_drain() {
        let root = tmp("http-e2e");
        let global = root.join("global");
        let journal = root.join("journal");
        let user_home = root.join("user-home");
        let cfg_home = root.join("seat-cfg");
        let worktree = root.join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&user_home).unwrap();
        put(&global.join("skills-hub/demo/SKILL.md"), "# Demo\n");
        put(&global.join(CONFIG_FILE), &json!({"journal": journal, "land": root.join("land")}).to_string());
        // Seed omits Gate 10 (exact live hub shape).
        put(
            &journal.join("gates-seed.json"),
            &json!({
                "source": "seed.md", "measured": "12-07", "base_main": "abc",
                "gates": [{"gate": 1, "name": "hub usable", "verdict": "PARTIAL", "measured": "m",
                           "items": 1, "a_main": 0, "a_lanes": 0, "b": 0, "c": 0, "unclassified": 0, "tips": []}]
            })
            .to_string(),
        );
        // Plant one live seat initially missing hooks/rules/skills/carry/creds -> red seat_card badges!
        put(
            &global.join("seats/fleet-demo.json"),
            &json!({
                "seat": "fleet-demo",
                "project": "fleet",
                "family": "anthropic",
                "config_home": cfg_home,
                "cred_home": cfg_home,
                "worktree": worktree
            })
            .to_string(),
        );
        nodedrain::write(&global, &manifest("hub", "e2e", DRAINED, vec![])).unwrap();

        let mut waiters = BTreeMap::new();
        waiters.insert("fleet-demo".to_owned(), vec![12345]);
        let walk = Arc::new(FixedWalk {
            global: global.clone(),
            user_home: user_home.clone(),
            waiters,
        });
        let make_console = || {
            let door = Arc::new(
                OwnerDoor::new_unpublished(
                    OwnerDoorSettings { state_root: global.clone(), ..Default::default() },
                    Arc::new(NoBackend),
                )
                .unwrap(),
            );
            Console::try_new(global.clone(), ConsoleSettings::default(), None, door, Arc::new(NoWriter))
                .unwrap()
                .with_global_root(global.clone())
                .with_seat_walk(walk.clone())
        };

        // Pass 1: drain PASS, culture FAIL (red badges computed in-process by seat_card).
        let (st, body) = http_get(&make_console(), "/current?format=json");
        assert_eq!(st, 200, "{body}");
        let doc: Value = serde_json::from_str(&body).unwrap();
        let data = &doc["data"];
        let drain_r = gate10_reading_by_label(data, "a drain before the power-down");
        assert_eq!(drain_r["ok"], json!(true), "drain must PASS over HTTP: {drain_r}");
        let cult_r = gate10_reading_by_label(data, "every live seat carries its full fleet culture");
        assert_eq!(cult_r["ok"], json!(false), "missing seat culture must FAIL over HTTP: {cult_r}");
        assert!(cult_r["value"].as_str().unwrap_or("").contains("fleet-demo"), "{cult_r}");

        // Pass 2: plant all culture files for fleet-demo -> culture PASS over HTTP!
        put(
            &cfg_home.join("settings.json"),
            &Value::Object(fleetd_seats::seathooks::HookRows::of_estate(&global).written("claude-settings", &Map::new()).unwrap().unwrap()).to_string(),
        );
        put(&cfg_home.join("CLAUDE.md"), "# Rules\n");
        put(&cfg_home.join("skills/demo/SKILL.md"), "# Demo\n");
        put(&cfg_home.join(".credentials.json"), "{}");
        put(&global.join(".state/faces.json"), &json!({"fleet-demo": "Atlas"}).to_string());
        put(&global.join("carry/fleet-demo.json"), &json!({"seat": "fleet-demo", "items": []}).to_string());

        let (st2, body2) = http_get(&make_console(), "/current?format=json");
        assert_eq!(st2, 200, "{body2}");
        let doc2: Value = serde_json::from_str(&body2).unwrap();
        let cult_r2 = gate10_reading_by_label(&doc2["data"], "every live seat carries its full fleet culture");
        assert_eq!(cult_r2["ok"], json!(true), "planted seat culture must PASS over HTTP: {cult_r2}");

        let (st_html, html) = http_get(&make_console(), "/current");
        assert_eq!(st_html, 200);
        assert!(html.contains("node drain") && html.contains("seat culture"), "{html}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn one_grader_page_and_q_goal_agree_and_an_unowned_red_stops_the_release() {
        let root = tmp("one-grader");
        let global = root.join("global");
        let journal = root.join("journal");
        put(&global.join(CONFIG_FILE), &json!({"journal": journal, "land": root.join("land")}).to_string());
        put(&journal.join("gates-seed.json"), &json!({"source": "seed.md", "measured": "12-07", "base_main": "abc",
            "gates": [{"gate": 1, "name": "hub usable", "verdict": "PARTIAL", "tips": []},
                      {"gate": 3, "name": "seat off the hub", "verdict": "MOSTLY MET", "tips": []},
                      {"gate": 6, "name": "big asks", "verdict": "NOT STARTED", "tips": []}]}).to_string());
        // No node-drain record: gate 10's drain leg reads FAIL, the planted red.
        let make_console = || {
            let door = Arc::new(OwnerDoor::new_unpublished(OwnerDoorSettings { state_root: global.clone(), ..Default::default() }, Arc::new(NoBackend)).unwrap());
            Arc::new(Console::try_new(global.clone(), ConsoleSettings::default(), None, door, Arc::new(NoWriter)).unwrap().with_global_root(global.clone()))
        };
        let verdicts = |gates: &Value| -> BTreeMap<u64, String> {
            gates.as_array().unwrap().iter().map(|g| (g["gate"].as_u64().unwrap(), g["verdict"].as_str().unwrap().to_owned())).collect()
        };
        for owned in [false, true] {
            if owned {
                put(&global.join("settings.json"), &json!({"incidents.board_owners": ["gate:10=seat-x"]}).to_string());
            }
            let console = make_console();
            let (st, body) = http_get(&console, &format!("{}?format=json", BOARD_PAGE.path));
            assert_eq!(st, 200, "{body}");
            let page: Value = serde_json::from_str(&body).unwrap();
            let page_verdicts = verdicts(&page["data"]["gates"]["rows"]);
            let card = console.goal_card();
            assert_eq!(verdicts(&card["gates"]), page_verdicts, "the card and the page grade alike: {card}");
            let duty = crate::ConsoleDuty::new(&global, &global, &root.join("chat"));
            let c = Arc::clone(&console);
            duty.bind_goal(Arc::new(move || c.goal_card()));
            let answer = duty.goal_answer(&["q", "compat", "fleet", "q", "goal", "--json"].map(String::from));
            assert_eq!(answer.rc, 0, "{:?}", answer.notes);
            let verb: Value = serde_json::from_str(&answer.lines[0]).unwrap();
            assert_eq!(verdicts(&verb["gates"]), page_verdicts, "fleet q goal --json and the page grade alike");
            let (_, html) = http_get(&console, BOARD_PAGE.path);
            for v in page_verdicts.values() {
                assert!(html.contains(&crate::render::esc(v)), "the page draws {v}: {html}");
            }
            // The card carries the kept, merged and pending gates the seed names, never a retired one, and no seed words.
            assert_eq!(page_verdicts.keys().copied().collect::<Vec<_>>(), vec![1, 3, 10], "{page_verdicts:?}");
            assert_eq!(page_verdicts[&3], "PENDING RETIREMENT");
            assert_eq!(page_verdicts[&10], "FAIL", "{card}");
            assert!(!body.contains("MOSTLY MET") && !body.contains("NOT STARTED"), "seed verdict words are gone");
            assert_eq!(card["retired"].as_array().map(Vec::len), Some(2));
            let stops: Vec<u64> = card["release"]["stops"].as_array().unwrap().iter().filter_map(|s| s["gate"].as_u64()).collect();
            let owned_reds: Vec<u64> = card["release"]["owned_reds"].as_array().unwrap().iter().filter_map(|s| s["gate"].as_u64()).collect();
            if owned {
                assert!(!stops.contains(&10) && owned_reds == vec![10], "an owned red is listed, not a stop: {card}");
            } else {
                assert!(stops.contains(&10) && card["release"]["go"] == json!(false), "an unowned red stops the release: {card}");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    fn plant_proc_boot(proc_root: &Path, boot_id: &str, btime: u64) {
        put(&proc_root.join("sys/kernel/random/boot_id"), &format!("{boot_id}\n"));
        put(&proc_root.join("stat"), &format!("cpu 0 0 0 0\nbtime {btime}\nprocesses 42\n"));
    }

    fn boot_ready_doc(
        schema_version: u64,
        boot_id: &str,
        btime: u64,
        uptime_s: f64,
        (crypttab_absent, linger_enabled, hands_free, ok): (bool, bool, bool, bool),
    ) -> String {
        json!({
            "schema_version": schema_version,
            "boot_id": boot_id,
            "btime": btime,
            "ts_utc": "2026-12-14T12:00:00Z",
            "ready_at": 1_797_249_600.0,
            "uptime_s": uptime_s,
            "pid": 1234,
            "start_ticks": 5678,
            "crypttab_absent": crypttab_absent,
            "linger_enabled": linger_enabled,
            "hands_free": hands_free,
            "ok": ok,
        })
        .to_string()
    }

    #[test]
    fn gate10_boot_ready_missing_symlink_corrupt_stale_and_non_hands_free_fail_closed() {
        let root = tmp("boot-ready-fail-closed");
        let global = root.join("global");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&global).unwrap();
        let cur_boot = "11111111-2222-3333-4444-555555555555";
        let cur_btime = 1_797_240_000u64;
        plant_proc_boot(&proc_root, cur_boot, cur_btime);

        // 1. Missing receipt -> ok: false (never run).
        let br_missing = super::read_boot_ready(&global, &proc_root);
        let r_missing = super::gate10_boot_ready_reading(&br_missing);
        assert_eq!(r_missing["ok"], json!(false), "missing receipt must FAIL: {r_missing}");
        assert_eq!(r_missing["leg"], json!(true));
        assert!(r_missing["value"].as_str().unwrap_or("").contains("never run"), "{r_missing}");

        // 2. Corrupt JSON -> ok: null (UNKNOWN, fail-closed).
        let latest = global.join(".state/boot-ready/latest.json");
        put(&latest, "{corrupt");
        let r_corrupt = super::gate10_boot_ready_reading(&super::read_boot_ready(&global, &proc_root));
        assert!(r_corrupt["ok"].is_null() && r_corrupt["value"].is_null(), "corrupt must be UNKNOWN: {r_corrupt}");

        // 3. Wrong schema_version -> ok: null (UNKNOWN).
        put(&latest, &boot_ready_doc(2, cur_boot, cur_btime, 12.5, (true, true, true, true)));
        let r_schema = super::gate10_boot_ready_reading(&super::read_boot_ready(&global, &proc_root));
        assert!(r_schema["ok"].is_null(), "wrong schema_version must be UNKNOWN: {r_schema}");

        // 4. Symlinked latest.json -> ok: null (UNKNOWN, fail-closed).
        let outside = root.join("outside.json");
        put(&outside, &boot_ready_doc(1, cur_boot, cur_btime, 12.5, (true, true, true, true)));
        std::fs::remove_file(&latest).unwrap();
        std::os::unix::fs::symlink(&outside, &latest).unwrap();
        let r_sym = super::gate10_boot_ready_reading(&super::read_boot_ready(&global, &proc_root));
        assert!(r_sym["ok"].is_null() && r_sym["value"].is_null(), "symlink must be UNKNOWN: {r_sym}");
        std::fs::remove_file(&latest).unwrap();

        // 5. Stale boot_id -> ok: false (STALE).
        put(
            &latest,
            &boot_ready_doc(1, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", cur_btime, 12.5, (true, true, true, true)),
        );
        let r_stale_id = super::gate10_boot_ready_reading(&super::read_boot_ready(&global, &proc_root));
        assert_eq!(r_stale_id["ok"], json!(false), "stale boot_id must FAIL: {r_stale_id}");
        assert!(r_stale_id["why"].as_str().unwrap_or("").contains("STALE"), "{r_stale_id}");

        // 6. Stale btime -> ok: false (STALE).
        put(&latest, &boot_ready_doc(1, cur_boot, cur_btime - 60, 12.5, (true, true, true, true)));
        let r_stale_btime = super::gate10_boot_ready_reading(&super::read_boot_ready(&global, &proc_root));
        assert_eq!(r_stale_btime["ok"], json!(false), "stale btime must FAIL: {r_stale_btime}");
        assert!(r_stale_btime["why"].as_str().unwrap_or("").contains("STALE"), "{r_stale_btime}");

        // 7. hands_free: false -> ok: false (FAIL).
        put(&latest, &boot_ready_doc(1, cur_boot, cur_btime, 12.5, (false, true, false, false)));
        let r_not_hf = super::gate10_boot_ready_reading(&super::read_boot_ready(&global, &proc_root));
        assert_eq!(r_not_hf["ok"], json!(false), "hands_free=false must FAIL: {r_not_hf}");
        assert!(r_not_hf["why"].as_str().unwrap_or("").contains("FAIL"), "{r_not_hf}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate10_boot_ready_valid_receipt_passes_and_attaches_leg2_after_drain() {
        let root = tmp("boot-ready-pass");
        let global = root.join("global");
        let proc_root = root.join("proc");
        std::fs::create_dir_all(&global).unwrap();
        let cur_boot = "abcdef12-3456-7890-abcd-ef1234567890";
        let cur_btime = 1_797_245_000u64;
        plant_proc_boot(&proc_root, cur_boot, cur_btime);

        let latest = global.join(".state/boot-ready/latest.json");
        put(&latest, &boot_ready_doc(1, cur_boot, cur_btime, 15.4, (true, true, true, true)));

        let mut facts = Map::new();
        facts.insert(
            "gates".into(),
            json!({
                "rows": [
                    super::fallback_gate10_row(vec![json!({"label": "reboot-acceptance", "ok": Value::Null, "leg": true})])
                ]
            }),
        );
        let mut page = PageData { state: "ok".into(), sources: Vec::new(), facts };
        super::attach_with_proc(&mut page, &global, None, &proc_root);

        let doc = Value::Object(page.facts);
        assert_eq!(doc["boot_ready"]["verdict"], json!("PASS"), "{}", doc["boot_ready"]);
        assert_eq!(doc["boot_ready"]["ok"], json!(true), "{}", doc["boot_ready"]);

        let rows = doc["gates"]["rows"].as_array().unwrap();
        let g10 = rows.iter().find(|r| r["gate"] == json!(10)).unwrap();
        let readings = g10["readings"].as_array().unwrap();
        assert_eq!(readings[0]["label"], json!("a drain before the power-down"), "{readings:?}");
        assert_eq!(readings[1]["label"], json!("hands-free hub boot"), "{readings:?}");
        assert_eq!(readings[1]["ok"], json!(true), "{}", readings[1]);
        assert_eq!(readings[1]["leg"], json!(true), "{}", readings[1]);
        let val = readings[1]["value"].as_str().unwrap_or("");
        assert!(
            val.contains("15.4s")
                && val.contains("abcdef12")
                && val.contains("crypttab_absent=true")
                && val.contains("linger_enabled=true"),
            "{}",
            readings[1]
        );
        assert_eq!(readings[2]["label"], json!("reboot-acceptance"), "{readings:?}");
        assert_eq!(readings[3]["label"], json!("every live seat carries its full fleet culture"), "{readings:?}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
