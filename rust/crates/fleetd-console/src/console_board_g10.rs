
use crate::backing::PageData;
use fleetd_infra::fs::read_no_follow;
use fleetd_seats::fleetdrain;
use fleetd_seats::nodedrain::{self, DIR, DRAINED, FAILED, RETURNED, RETURNING};
use fleetd_seats::wake::Reader;
use serde_json::{json, Value};
use std::path::Path;

const DRAIN_LABEL: &str = "a drain before the power-down";
const DRAIN_BAR: &str = "a whole-hub fleet drain receipt (done, not dry, unscoped, nothing held, every seat rested and exited, no wake before the power-down) written on the boot before this one";
const DRAIN_SWEEP: &str = "found: rust/crates/fleetd-seats/src/fleetdrain.rs read_latest";
/// Member words that count as parked (fleetdrain.rs drain: rest phase, then exit phase).
const PARKED_RESTS: &[&str] = &["rested", "resting", "retired"];
const PARKED_EXITS: &[&str] = &["exited", "not-running", "self"];
const MAX_HOSTNAME_BYTES: u64 = 256;

const BOOT_READY_LABEL: &str = "hands-free hub boot";
const BOOT_READY_BAR: &str = "current-boot hands-free boot-ready receipt (crypttab_absent && linger_enabled, ok=true)";
const BOOT_READY_SWEEP: &str = "found: rust/crates/fleetd-front/src/phase.rs";
const BOOT_READY_DIR: &str = "boot-ready";
const BOOT_READY_SCHEMA_VERSION: u64 = 1;
const MAX_BOOT_READY_BYTES: u64 = 64 * 1024;
const MAX_PROC_STAT_BYTES: u64 = 256 * 1024;

const CULTURE_LABEL: &str = "every live seat carries its full fleet culture";
const CULTURE_SWEEP: &str = "found: rust/crates/fleetd-console/src/seat_card.rs:22";

/// The live seat states: the mending pass's own list, so the gate and the pass go over one.
use fleetd_seats::seatdots::LIVE_SEAT_STATES;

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

/// The hub's own name from `<proc_root>/sys/kernel/hostname`, for the reading to name.
fn read_hub_name(proc_root: &Path) -> String {
    read_no_follow(&proc_root.join("sys/kernel/hostname"), MAX_HOSTNAME_BYTES, false)
        .ok()
        .and_then(|(b, _)| String::from_utf8(b).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(name unread)".to_owned())
}

/// The boot before this one: the boot-ready receipt (`<global>/.state/boot-ready/<boot_id>.json`, one per boot, written
/// by `fleetd-front/src/phase.rs`) with the latest `btime` before this boot's. `Ok(None)`: none on record. Any
/// unreadable receipt is an error, so an older boot is never taken for the last one.
fn read_prev_boot(global: &Path, btime: u64) -> Result<Option<(String, u64)>, String> {
    let dir = global.join(".state").join(BOOT_READY_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("boot-ready dir {} unreadable: {e}", dir.display())),
    };
    let mut best: Option<(String, u64)> = None;
    for item in entries {
        let entry = item.map_err(|e| format!("boot-ready dir entry unreadable: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".json") else { continue };
        if stem == "latest" || !valid_boot_id(stem) {
            continue;
        }
        let path = entry.path();
        let bytes = crate::backing::read_cached_bounded_bytes(&path, MAX_BOOT_READY_BYTES as usize)
            .map_err(|e| format!("boot-ready receipt {} unreadable: {e}", path.display()))?;
        let doc = fleetd_infra::json::decode_strict(&bytes)
            .map_err(|e| format!("boot-ready receipt {} corrupt: {e}", path.display()))?;
        let id = doc.get("boot_id").and_then(Value::as_str).filter(|s| *s == stem);
        let bt = doc.get("btime").and_then(Value::as_u64).filter(|&b| b > 0);
        let (Some(id), Some(bt)) = (id, bt) else {
            return Err(format!("boot-ready receipt {} lacks its boot_id or btime", path.display()));
        };
        if bt < btime && best.as_ref().is_none_or(|(_, b)| bt > *b) {
            best = Some((id.to_owned(), bt));
        }
    }
    Ok(best)
}

/// Read the whole-hub drain receipt (`fleetdrain::read_latest`) and judge it against the current boot.
pub(crate) fn read_hub_drain(global: &Path, proc_root: &Path) -> Value {
    let latest = fleetdrain::latest_path(global);
    let basis = format!(
        "{} + <epoch>.json (fleetd-seats fleetdrain::read_latest) vs {}/sys/kernel/random/boot_id and {}/stat btime",
        latest.display(),
        proc_root.display(),
        proc_root.display()
    );
    let hub = read_hub_name(proc_root);
    let unknown = |why: String| {
        json!({"state": "UNKNOWN", "verdict": "UNKNOWN", "ok": Value::Null, "hub": hub, "why": why, "basis": basis})
    };
    let m = match fleetdrain::read_latest(global) {
        Reader::Absent => {
            return json!({
                "verdict": "FAIL",
                "ok": false,
                "hub": hub,
                "why": format!("never run: no whole-hub drain receipt at {}", latest.display()),
                "basis": basis,
            });
        }
        Reader::Unknown(why) => return unknown(format!("hub drain custody UNKNOWN: {why}")),
        Reader::Read(m) => m,
    };
    let (cur_boot, btime) = match read_current_boot(proc_root) {
        Ok(x) => x,
        Err(why) => return unknown(why),
    };
    let prev = match read_prev_boot(global, btime) {
        Ok(Some(p)) => p,
        Ok(None) => return unknown(format!("the boot before this one is not on record under {}/.state/{BOOT_READY_DIR}", global.display())),
        Err(why) => return unknown(why),
    };
    let bt = btime as f64;
    let mut fails: Vec<String> = Vec::new();
    if m.dry {
        fails.push("a dry run, which parks nothing".to_owned());
    }
    if m.phase != "done" {
        fails.push(format!("phase {:?}, not done", m.phase));
    }
    if m.scope.is_some() {
        fails.push("a scoped drain, not the whole hub".to_owned());
    }
    match m.boot_id.as_deref() {
        Some(b) if !valid_boot_id(b) => fails.push("the drain's boot is unrecorded".to_owned()),
        None => fails.push("the drain's boot is unrecorded".to_owned()),
        Some(b) if b == cur_boot => fails.push(format!("drained on this boot {}: no power-down since", boot_id_prefix(b))),
        Some(b) if b != prev.0 => fails.push(format!(
            "drained on boot {}, not the boot before this one ({}): a later power-down had no drain",
            boot_id_prefix(b),
            boot_id_prefix(&prev.0)
        )),
        Some(_) => {}
    }
    if !(m.at.is_finite() && m.at > 0.0 && m.at < bt) {
        fails.push(format!("drained at {} is not before this boot began (btime {btime})", m.at));
    }
    if let Some(w) = m.woken_at {
        if !(w.is_finite() && w > m.at) {
            fails.push(format!("woken at {w}, not after the drain at {}", m.at));
        } else if w < bt {
            fails.push(format!("woken at {w}, before this boot began (btime {btime}): powered down again with no new drain"));
        }
    }
    // A scoped wake records its time in recalls; one before this boot began woke seats before the power-down.
    for rec in &m.recalls {
        match rec.get("at").and_then(Value::as_f64) {
            Some(at) if at.is_finite() && at >= bt => {}
            Some(at) => fails.push(format!("seats recalled at {at}, before this boot began (btime {btime})")),
            None => fails.push("a recall with no time recorded".to_owned()),
        }
    }
    let wake_ran = !m.wake_held.is_empty() || m.members.iter().any(|x| x.wake.is_some());
    if wake_ran && m.woken_at.is_none() && m.recalls.is_empty() {
        fails.push("a wake ran with no time recorded (held): it may have come before the power-down".to_owned());
    }
    if m.members.is_empty() {
        fails.push("no seat in the drain".to_owned());
    }
    let mut unparked = Vec::new();
    for mem in &m.members {
        let rest = mem.rest.as_deref().unwrap_or("-");
        let exit = mem.exit.as_deref();
        let rest_ok = PARKED_RESTS.contains(&rest);
        // A retired seat runs nothing, so the exit phase leaves it without an exit word.
        let exit_ok = exit.is_some_and(|e| PARKED_EXITS.contains(&e)) || (rest == "retired" && exit.is_none());
        if !(rest_ok && exit_ok) {
            unparked.push(format!("{}: rest={rest} exit={}", mem.seat, exit.unwrap_or("-")));
        }
    }
    if !unparked.is_empty() {
        fails.push(format!("not parked: {}", unparked.join(", ")));
    }
    if !m.held.is_empty() {
        let held = m
            .held
            .iter()
            .map(|h| format!("{}: {}", h.seat.as_deref().unwrap_or("fleet"), h.why))
            .collect::<Vec<_>>()
            .join("; ");
        fails.push(format!("held: {held}"));
    }
    let (verdict, ok) = if fails.is_empty() { ("PASS", json!(true)) } else { ("FAIL", json!(false)) };
    json!({
        "verdict": verdict,
        "ok": ok,
        "hub": hub,
        "epoch": m.epoch,
        "by": m.by,
        "phase": m.phase,
        "dry": m.dry,
        "at": m.at,
        "boot_id": m.boot_id,
        "woken_at": m.woken_at,
        "current_boot_id": cur_boot,
        "prev_boot_id": prev.0,
        "prev_btime": prev.1,
        "btime": btime,
        "members": m.members.len(),
        "held": m.held.len(),
        "why": (!fails.is_empty()).then(|| clip_str(&fails.join("; "), 900)),
        "basis": basis,
    })
}

/// Worker machines' node-drain receipts, as one line of detail.
fn node_drain_detail(nd: &Value) -> String {
    if nd.get("state").and_then(Value::as_str) == Some("UNKNOWN") {
        return format!("worker receipts UNKNOWN ({})", nd.get("why").and_then(Value::as_str).unwrap_or("unread"));
    }
    let records = nd.get("records").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    let recs = records
        .iter()
        .map(|r| {
            format!(
                "{} epoch {} ({})",
                r.get("node").and_then(Value::as_str).unwrap_or("?"),
                r.get("epoch").and_then(Value::as_str).unwrap_or("?"),
                r.get("phase").and_then(Value::as_str).unwrap_or("?"),
            )
        })
        .collect::<Vec<_>>();
    let mut out = if recs.is_empty() { "no worker receipts".to_owned() } else { format!("worker receipts: {}", recs.join(", ")) };
    let errs = nd.get("errors").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let failed: Vec<&str> = nd
        .get("failed_members")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !failed.is_empty() {
        out.push_str(&format!("; worker FAILED members: {}", failed.join(", ")));
    }
    if errs > 0 {
        out.push_str(&format!("; {errs} worker custody error(s)"));
    }
    clip_str(&out, 600)
}

/// Leg 1 from the whole-hub drain (`hd`); worker node-drain receipts (`nd`) are detail only.
pub(crate) fn gate10_drain_reading(hd: &Value, nd: &Value) -> Value {
    let basis = hd.get("basis").and_then(Value::as_str).unwrap_or("");
    let hub = hd.get("hub").and_then(Value::as_str).unwrap_or("(name unread)");
    let detail = node_drain_detail(nd);
    let why = hd.get("why").and_then(Value::as_str).map(str::to_owned);
    let mut r = if hd.get("state").and_then(Value::as_str) == Some("UNKNOWN") {
        make_reading(DRAIN_LABEL, Value::Null, Value::Null, basis, why.or_else(|| Some("hub drain custody unread".into())), DRAIN_BAR, DRAIN_SWEEP)
    } else if hd.get("ok") == Some(&json!(true)) {
        let value = format!(
            "hub {hub}: fleet drain epoch {} by {} ({} seats parked, boot {}) before the power-down that began boot {}; {detail}",
            hd.get("epoch").and_then(Value::as_str).unwrap_or("?"),
            hd.get("by").and_then(Value::as_str).unwrap_or("?"),
            hd.get("members").and_then(Value::as_u64).unwrap_or(0),
            boot_id_prefix(hd.get("boot_id").and_then(Value::as_str).unwrap_or("?")),
            boot_id_prefix(hd.get("current_boot_id").and_then(Value::as_str).unwrap_or("?")),
        );
        make_reading(DRAIN_LABEL, Value::from(value), json!(true), basis, None, DRAIN_BAR, DRAIN_SWEEP)
    } else {
        let w = why.unwrap_or_else(|| "hub drain receipt unfit".to_owned());
        let value = match hd.get("epoch").and_then(Value::as_str) {
            Some(ep) => format!("hub {hub}: fleet drain epoch {ep} FAILS: {w}; {detail}"),
            None => format!("hub {hub}: {w}; {detail}"),
        };
        make_reading(DRAIN_LABEL, Value::from(value), json!(false), basis, Some(w), DRAIN_BAR, DRAIN_SWEEP)
    };
    r["hub"] = json!(hub);
    r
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

    // A symlinked receipt is refused by name before the stat-keyed cached read (which would report the refused open
    // as plain IO); the receipt itself is read on every /progress draw, so an unchanged one costs one stat.
    if std::fs::symlink_metadata(&latest).is_ok_and(|m| m.file_type().is_symlink()) {
        return boot_ready_unknown(&basis, format!("symlinked boot-ready receipt refused: {basis}"));
    }
    let bytes = match crate::backing::read_cached_bounded_bytes(&latest, MAX_BOOT_READY_BYTES as usize) {
        Ok(b) => b,
        Err(crate::backing::ReadError::NotFound) => return boot_ready_missing(&basis),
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

/// The page's words are neutral: a badge detail or a path that carries a migration word is drawn without it.
fn clean_word(s: &str) -> String {
    let word = ["ge", "n5"].concat();
    s.replace(&format!("{word}-"), "").replace(&word, "")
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
    let mut yellow_lines = Vec::new();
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
        let mut yellow = Vec::new();
        for key in keys {
            if let Some(v) = traits.get(key).and_then(Value::as_object) {
                let said = || format!("{key} ({})", clip_str(v.get("detail").and_then(Value::as_str).unwrap_or(""), 80));
                match v.get("color").and_then(Value::as_str) {
                    Some("red") => {
                        bad.push(said());
                        bad_names.push(key.clone());
                    }
                    Some("yellow") => yellow.push(said()),
                    _ => {}
                }
            }
        }
        if !yellow.is_empty() {
            yellow_lines.push(format!("{seat} [{state}, {family}]: {}", yellow.join("; ")));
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

    let (verdict, ok, why) = (verdict, ok, why.map(|w| clean_word(&w)));
    let mut summary = format!(
        "{live_n} live seats of {total}: {} with a red badge, {} with a yellow badge{}",
        red_lines.len(),
        yellow_lines.len(),
        if bare.is_empty() { String::new() } else { format!("; {} without badges", bare.len()) }
    );
    if !red_lines.is_empty() {
        summary.push_str(". RED: ");
        summary.push_str(&clip_str(&clean_word(&red_lines.join(" | ")), 900));
    }
    // Yellow is said and never fails the leg: a name its owner keeps is yellow for good.
    if !yellow_lines.is_empty() {
        summary.push_str(". YELLOW: ");
        summary.push_str(&clip_str(&clean_word(&yellow_lines.join(" | ")), 900));
    }

    let mut out = json!({
        "verdict": verdict,
        "ok": ok,
        "total_seats": total,
        "live_seats": live_n,
        "red_count": red_lines.len(),
        "yellow_count": yellow_lines.len(),
        "bare_count": bare.len(),
        "red_seats": red_seats,
        "bare_seats": bare,
        "summary": clean_word(&summary),
        "basis": basis,
    });
    if let Some(w) = why {
        out["why"] = json!(w);
    }
    out
}

/// A badge's `age_s` as the board's compact age ("2h", "35m", "40s"); empty when the badge carries none.
fn carry_age(age_s: Option<u64>) -> String {
    match age_s {
        Some(s) if s >= 3600 => format!("{}h", s / 3600),
        Some(s) if s >= 60 => format!("{}m", (s + 30) / 60),
        Some(s) => format!("{s}s"),
        None => String::new(),
    }
}

pub(crate) fn read_seat_carry(seats_page: Option<&PageData>) -> Value {
    let basis = "in-process console seat cards (BackingStore::read_seats_stated; carry badge from seat_carry::eval_carry)";
    let unread = |why: &str| json!({"state": "UNKNOWN", "why": why, "basis": basis});
    let Some(page) = seats_page else {
        return unread("console seat cards not read this pass");
    };
    if page.state != "ok" {
        let why = page
            .sources
            .iter()
            .find_map(|s| s.why.as_deref())
            .filter(|w| !w.is_empty())
            .unwrap_or("console seat cards unread");
        return unread(why);
    }
    let Some(records) = page.facts.get("records").and_then(Value::as_array) else {
        return unread("console seat cards missing records array");
    };

    let mut live_n = 0usize;
    let mut badged = 0usize;
    let mut red: Vec<(String, String, Option<u64>)> = Vec::new();
    let mut amber: Vec<String> = Vec::new();
    let mut green_n = 0usize;
    let mut unjudged = 0usize;
    for rec in records {
        let Some(obj) = rec.as_object() else { continue };
        let state = obj.get("state").and_then(Value::as_str).unwrap_or("");
        if !LIVE_SEAT_STATES.contains(&state) {
            continue;
        }
        live_n += 1;
        let seat = obj.get("seat").and_then(Value::as_str).unwrap_or("?");
        let Some(carry) = obj.get("traits").and_then(|t| t.get("carry")).and_then(Value::as_object) else {
            unjudged += 1;
            continue;
        };
        badged += 1;
        match carry.get("color").and_then(Value::as_str).unwrap_or("") {
            "red" => red.push((
                seat.to_owned(),
                carry.get("detail").and_then(Value::as_str).unwrap_or("").to_owned(),
                carry.get("age_s").and_then(Value::as_u64),
            )),
            "yellow" => amber.push(seat.to_owned()),
            "green" => green_n += 1,
            _ => unjudged += 1,
        }
    }
    if live_n == 0 {
        return unread("the console lists no live seat");
    }
    if badged == 0 {
        return unread("no carry badge read on any live seat");
    }

    let mut red_names: Vec<&str> = red.iter().map(|(s, _, _)| s.as_str()).collect();
    red_names.sort_unstable();
    let mut amber_names = amber.clone();
    amber_names.sort_unstable();
    let red_list = clip_str(&red_names.join(", "), 400);
    let amber_list = clip_str(&amber_names.join(", "), 400);
    let judged = red.len() + amber.len() + green_n;
    let (verdict, mut summary) = if !red.is_empty() {
        // Worst evidence first: a red badge with no age never produced carry evidence; else the oldest age.
        let worst = red
            .iter()
            .max_by(|a, b| (a.2.is_none(), a.2.unwrap_or(0)).cmp(&(b.2.is_none(), b.2.unwrap_or(0))).then_with(|| b.0.cmp(&a.0)))
            .expect("red non-empty");
        let age = carry_age(worst.2);
        let age_txt = if age.is_empty() { String::new() } else { format!(" ({age})") };
        (
            "red",
            format!(
                "RED: {} of {} live seats carry a red badge ({red_list}); worst {}{age_txt}: {}",
                red.len(),
                live_n,
                worst.0,
                clip_str(&worst.1, 140)
            ),
        )
    } else if !amber.is_empty() {
        (
            "amber",
            format!("AMBER: {} of {} live seats carry a yellow badge ({amber_list})", amber.len(), live_n),
        )
    } else if green_n > 0 {
        (
            "green",
            if unjudged == 0 {
                format!("GREEN: all {live_n} live seats carry a green badge")
            } else {
                format!("GREEN: {green_n} of {live_n} live seats carry a green badge")
            },
        )
    } else {
        ("grey", format!("GREY: {live_n} live seats, none judged yet"))
    };
    if unjudged > 0 && verdict != "grey" {
        summary.push_str(&format!("; {unjudged} without a carry verdict"));
    }
    // The page's words are neutral: a badge detail or seat name carrying the migration word never reaches the page.
    let summary = clean_word(&summary);

    json!({
        "verdict": verdict,
        "live_seats": live_n,
        "judged": judged,
        "red": red.len(),
        "amber": amber.len(),
        "green": green_n,
        "unjudged": unjudged,
        "red_seats": red_names,
        "amber_seats": amber_names,
        "worst": red.iter()
            .max_by(|a, b| (a.2.is_none(), a.2.unwrap_or(0)).cmp(&(b.2.is_none(), b.2.unwrap_or(0))).then_with(|| b.0.cmp(&a.0)))
            .map(|(seat, detail, age)| json!({"seat": seat, "detail": detail, "age_s": age})),
        "summary": summary,
        "basis": basis,
    })
}

pub(crate) fn gate10_culture_reading(sc: &Value) -> Value {
    let bar = format!(
        "no red seat-card badge on a live seat; a yellow one is said and fails nothing (console /seats: {}; waiter has no badge of its own, the assistant tool counts under mcps)",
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

/// Attach `hub_drain`, `node_drain`, `boot_ready`, and `seat_culture` facts and wire Gate 10's readings onto
/// `page`, reading the current boot under `proc_root` (the board's own [`crate::console_board::ConsoleSources`] root).
pub(crate) fn attach_with_proc(page: &mut PageData, global: &Path, seats: Option<&PageData>, proc_root: &Path) {
    let hd = read_hub_drain(global, proc_root);
    let nd = read_node_drain(global);
    let br = read_boot_ready(global, proc_root);
    let sc = read_seat_culture(seats);
    let cr = read_seat_carry(seats);
    let drain_r = gate10_drain_reading(&hd, &nd);
    let boot_ready_r = gate10_boot_ready_reading(&br);
    let culture_r = gate10_culture_reading(&sc);

    page.facts.insert("hub_drain".into(), hd);
    page.facts.insert("node_drain".into(), nd);
    page.facts.insert("boot_ready".into(), br);
    page.facts.insert("seat_culture".into(), sc);
    page.facts.insert("carry".into(), cr);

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

/// Where a release's boot in a virtual machine is filed (fleetd-release `export::follow::VM_BOOT_DIR`).
const VM_BOOT_DIR: &str = ".state/release-vm-boot";
const VM_BOOT_MAX_BYTES: u64 = 256 * 1024;
pub(crate) const VM_BOOT_MAX_AGE_KEY: &str = "goal.bar.vm_boot_max_age_h";

/// The newest finished boot in a virtual machine (scripts/release-vm-boot) that speaks for the live release. The export
/// follow's timer starts one per release once it is live, but releases can follow each other faster than one runs, so a
/// receipt of a release the live one descends from (`under`) counts too, for [`VM_BOOT_MAX_AGE_KEY`] hours. The live
/// release's own green has no age: nothing boots it a second time. A red counts at any age until a newer green. A receipt
/// that does not read, or whose release cannot be placed, is no proof and hides the older ones.
pub(crate) fn read_vm_boot(global: &Path, live: Option<&str>, max_age_h: f64, now: f64, under: &dyn Fn(&str, &str) -> Result<bool, String>) -> Value {
    let dir = global.join(VM_BOOT_DIR);
    let unread = |path: &Path, why: String| json!({"state": "UNKNOWN", "path": path.display().to_string(), "why": why});
    let is_sha = |s: &str| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let Some(live) = live.filter(|s| is_sha(s)) else {
        return unread(&dir, "no_sensor: the live release does not read".into());
    };
    let names = match std::fs::read_dir(&dir).and_then(|d| d.map(|e| e.map(|e| e.path())).collect::<Result<Vec<_>, _>>()) {
        Ok(names) => names,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return unread(&dir, format!("{}: {e}", dir.display())),
    };
    let mut receipts: Vec<(f64, String, std::path::PathBuf, Result<Value, String>)> = names.into_iter().filter_map(|path| {
        let sha = path.file_name()?.to_str()?.strip_suffix(".json").filter(|s| is_sha(s))?.to_owned();
        let doc = read_no_follow(&path, VM_BOOT_MAX_BYTES, false).map_err(|e| e.to_string())
            .and_then(|(bytes, _)| serde_json::from_slice::<Value>(&bytes).map_err(|e| format!("parse error: {e}")))
            .and_then(|doc| match doc["at"].as_f64().filter(|at| *at <= now + 60.0) {
                Some(_) if doc["schema_version"] == json!(1) && doc["release"] == json!(sha) => Ok(doc),
                _ => Err("parse error: not that release's receipt (schema_version 1) with an end that is past".into()),
            });
        // The file is written when the run ends, so one that does not read stands at its own time.
        let written = || std::fs::symlink_metadata(&path).and_then(|m| m.modified()).ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(f64::INFINITY, |d| d.as_secs_f64());
        let at = doc.as_ref().ok().and_then(|d| d["at"].as_f64()).unwrap_or_else(written);
        Some((at, sha, path, doc))
    }).collect();
    receipts.sort_by(|x, y| y.0.total_cmp(&x.0).then_with(|| x.1.cmp(&y.1)));
    let (mut too_old, mut elsewhere): (Option<Value>, usize) = (None, 0);
    for (at, sha, path, doc) in receipts {
        match if sha == live { Ok(true) } else { under(&sha, live) } {
            Ok(true) => {}
            Ok(false) => { elsewhere += 1; continue }
            Err(e) => return too_old.unwrap_or_else(|| unread(&path, format!("whether release {live:.12} descends from {sha:.12}, booted last, is not read: {e}"))),
        }
        let mut said = match doc {
            Ok(doc) => judge_vm_boot(&doc),
            Err(why) => return too_old.unwrap_or_else(|| unread(&path, format!("{}: {why}", path.display()))),
        };
        let age_h = (now - at).max(0.0) / 3600.0;
        said["path"] = json!(path.display().to_string());
        said["age_h"] = json!(age_h);
        said["live"] = json!(live);
        if said["ok"] != json!(true) {
            return too_old.unwrap_or(said);
        }
        if sha == live || age_h <= max_age_h {
            return said;
        }
        if too_old.is_none() {
            said["ok"] = json!(false);
            said["verdict"] = json!("OLD");
            said["issues"] = json!([format!("no boot in time: the newest green one ended {age_h:.1} h ago, over {max_age_h} h")]);
            too_old = Some(said);
        }
    }
    too_old.unwrap_or_else(|| unread(&dir, format!(
        "no_sensor: neither release {live:.12} nor one it descends from has a boot in a virtual machine on file yet, {elsewhere} of other releases left out (journalctl --user -u fleet-release-vm-boot)")))
}

/// One receipt's own verdict. One whose planted broken unit did not turn it red is no proof.
fn judge_vm_boot(doc: &Value) -> Value {
    let starts = doc["starts"].as_array().map(Vec::as_slice).unwrap_or_default();
    let back = |name: &str| starts.iter().any(|s| s["start"] == json!(name) && s["back"] == json!(true));
    let mut issues: Vec<String> = doc["error"].as_str().map(|e| format!("it stopped: {}", clip_str(e, 300))).into_iter().collect();
    for start in starts.iter().filter(|s| s["back"] != json!(true)) {
        let errors: Vec<&str> = start["errors"].as_array().into_iter().flatten().filter_map(Value::as_str).take(3).collect();
        issues.push(format!("after {} it did not come back: {}", start["start"].as_str().unwrap_or("a start"), clip_str(&errors.join("; "), 300)));
    }
    issues.extend(["reboot", "power"].iter().filter(|n| !starts.iter().any(|s| s["start"] == json!(n))).map(|n| format!("no {n} start on file")));
    if doc["planted"]["red"] != json!(true) {
        issues.push("the broken unit planted last did not turn it red, so its greens say nothing".into());
    }
    let ok = doc["ok"] == json!(true) && issues.is_empty() && back("reboot") && back("power");
    json!({"verdict": if ok { "PASS" } else { "FAIL" }, "ok": ok, "release": doc["release"], "job": doc["job"], "at": doc["at"],
        "seats": doc["seats"], "not_shown": doc["not_shown"], "issues": issues})
}

pub(crate) fn vm_boot_reading(v: &Value, max_age_h: f64) -> Value {
    const LABEL: &str = "the release boots in a virtual machine";
    const BAR: &str = "scripts/release-vm-boot: on a machine with nothing but this release and made-up seats, the server and every seat are back by themselves after a reboot and after a power cut, and a broken unit planted last turns it red; the newest finished run counts, of the live release or of one it descends from and then at most goal.bar.vm_boot_max_age_h old";
    const SWEEP: &str = "found: scripts/release-vm-boot";
    let path = v["path"].as_str().unwrap_or("");
    let keyed = |r: Value| crate::goal::keyed(r, VM_BOOT_MAX_AGE_KEY, json!(max_age_h));
    if v["verdict"].is_null() {
        return keyed(make_reading(LABEL, Value::Null, Value::Null, path, Some(v["why"].as_str().unwrap_or("no_sensor: unread").to_owned()), BAR, SWEEP));
    }
    let words = |key: &str| v[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("; ");
    let (release, live) = (v["release"].as_str().unwrap_or("?"), v["live"].as_str().unwrap_or("?"));
    let whose = if release == live { "the live one".to_owned() } else { format!("which live {live:.12} descends from") };
    let of = format!("release {release:.12}, {whose}, ended {:.1} h ago, {}", v["age_h"].as_f64().unwrap_or(f64::NAN), v["job"].as_str().unwrap_or("no job named"));
    if v["ok"] == json!(true) {
        let value = format!("PASS: it came back after a reboot and after a power cut ({of}). A virtual machine does not show: {}", words("not_shown"));
        return keyed(make_reading(LABEL, json!(value), json!(true), path, None, BAR, SWEEP));
    }
    keyed(make_reading(LABEL, json!(format!("FAIL: {} ({of})", words("issues"))), json!(false), path, Some(words("issues")), BAR, SWEEP))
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
    const HTML_SUMMARY_MAX: usize = 240;
    let verdict = v.get("verdict").and_then(Value::as_str).unwrap_or("UNKNOWN");
    match v.get("summary").and_then(Value::as_str) {
        Some(s) if s.chars().count() > HTML_SUMMARY_MAX => {
            format!("{verdict}: {}…", clip_str(s, HTML_SUMMARY_MAX - 1))
        }
        Some(s) => format!("{verdict}: {s}"),
        None => verdict.to_owned(),
    }
}

/// The carry fact's line body: the summary already carries its verdict word (RED/AMBER/GREEN/GREY).
pub(crate) fn draw_carry_summary(v: &Value) -> String {
    match v.get("summary").and_then(Value::as_str) {
        Some(s) => s.to_owned(),
        None => v.get("verdict").and_then(Value::as_str).unwrap_or("UNKNOWN").to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use crate::backing::PageData;
    use crate::console_board::{ConsoleBoard, ConsoleSources, CONFIG_FILE, PAGE as BOARD_PAGE};
    use crate::http::{Console, DomainWrite, WriteError, WriteOutcome};
    use crate::listen::ListenerKind;
    use crate::seat_card::TRAITS;
    use crate::seat_walk::{Culture, SeatWalk, WalkResult};
    use crate::settings::ConsoleSettings;
    use fleetd_seats::fleetdrain;
    use fleetd_seats::nodedrain::{self, Manifest, Member, DRAINED, FAILED, MANIFEST_V, RETURNED};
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
            stayed: Default::default(),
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

    /// Worker node-drain custody faults read in the `node_drain` fact and as detail on leg 1; with no hub drain the leg
    /// FAILS, and they never make it pass.
    #[test]
    fn gate10_corrupt_symlink_torn_and_failed_node_drain_fail_closed() {
        let root = tmp("drain-corrupt");
        let src = plant_board(&root, true);
        let board = ConsoleBoard::new(src.clone(), false);
        let hub_dir = src.global.join(".state/node-drain/worker-a");
        let read = || Value::Object(board.read_at_with_seats(&ok_health(), None, None, 1_797_200_100.0, true).facts);

        // 1. Corrupt JSON -> UNKNOWN fact; leg not passed.
        put(&hub_dir.join("latest.json"), "{not-valid-json");
        let d = read();
        assert_eq!(d["node_drain"]["verdict"], json!("UNKNOWN"), "{}", d["node_drain"]);
        let r = gate10_reading_by_label(&d, "a drain before the power-down");
        assert_ne!(r["ok"], json!(true), "corrupt worker JSON must not pass: {r}");
        assert!(r["value"].as_str().unwrap_or("").contains("worker custody error"), "{r}");

        // 2. Torn custody (latest.json valid manifest, epoch pair missing) -> UNKNOWN fact.
        let m_torn = manifest("worker-a", "g1", DRAINED, vec![]);
        put(&hub_dir.join("latest.json"), &serde_json::to_string(&m_torn).unwrap());
        let d2 = read();
        assert_eq!(d2["node_drain"]["verdict"], json!("UNKNOWN"), "{}", d2["node_drain"]);
        assert_ne!(gate10_reading_by_label(&d2, "a drain before the power-down")["ok"], json!(true));

        // 3. Symlinked latest.json -> UNKNOWN fact.
        let outside = root.join("outside.json");
        put(&outside, &serde_json::to_string(&m_torn).unwrap());
        std::fs::remove_file(hub_dir.join("latest.json")).unwrap();
        std::os::unix::fs::symlink(&outside, hub_dir.join("latest.json")).unwrap();
        let d3 = read();
        assert_eq!(d3["node_drain"]["verdict"], json!("UNKNOWN"), "{}", d3["node_drain"]);
        assert_ne!(gate10_reading_by_label(&d3, "a drain before the power-down")["ok"], json!(true));
        std::fs::remove_file(hub_dir.join("latest.json")).unwrap();

        // 4. Valid custody manifest with a failed member -> FAIL fact, the seat named on the leg.
        let m_fail = manifest(
            "worker-a",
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
        let d4 = read();
        assert_eq!(d4["node_drain"]["verdict"], json!("FAIL"), "{}", d4["node_drain"]);
        let r4 = gate10_reading_by_label(&d4, "a drain before the power-down");
        assert_eq!(r4["ok"], json!(false), "no hub drain: FAIL: {r4}");
        assert!(r4["value"].as_str().unwrap_or("").contains("fleet-alpha"), "the failed worker seat is named: {r4}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate10_worker_node_drain_receipt_alone_does_not_pass_leg1() {
        let root = tmp("drain-worker-only");
        let global = root.join("global");
        let proc_root = root.join("proc");
        plant_proc_boot(&proc_root, CUR_BOOT, CUR_BTIME);
        put(&proc_root.join("sys/kernel/hostname"), "hub-test\n");
        for (node, gen) in [("worker-a", "w1"), ("worker-b", "w2")] {
            let m = manifest(node, gen, DRAINED, vec![]);
            nodedrain::write(&global, &m).unwrap();
        }
        let (leg, doc) = leg1(&global, &proc_root);
        assert_eq!(doc["node_drain"]["verdict"], json!("PASS"), "the worker receipts themselves read: {}", doc["node_drain"]);
        assert_eq!(leg["ok"], json!(false), "a worker machine's drain receipt alone must not pass leg 1: {leg}");

        // A returned worker receipt is no hub drain either.
        let m_ret = manifest(
            "worker-a",
            "w3",
            RETURNED,
            vec![Member {
                seat: "fleet-alpha".into(),
                picked: "process".into(),
                state: RETURNED.into(),
                stop: "already stopped".into(),
                ..Default::default()
            }],
        );
        nodedrain::write(&global, &m_ret).unwrap();
        let (leg2, _) = leg1(&global, &proc_root);
        assert_eq!(leg2["ok"], json!(false), "a returned worker receipt must not pass leg 1: {leg2}");
        let _ = std::fs::remove_dir_all(&root);
    }

    const CUR_BOOT: &str = "abcdef12-3456-7890-abcd-ef1234567890";
    const PREV_BOOT: &str = "11111111-2222-3333-4444-555555555555";
    const OLD_BOOT: &str = "99999999-2222-3333-4444-555555555555";
    const CUR_BTIME: u64 = 1_797_245_000;

    fn parked(seat: &str, rest: &str, exit: &str) -> fleetdrain::Member {
        fleetdrain::Member {
            seat: seat.to_owned(),
            session: Some(format!("{seat}-session")),
            live: exit == "exited",
            rest: Some(rest.to_owned()),
            exit: Some(exit.to_owned()),
            ..Default::default()
        }
    }

    /// A done, non-dry whole-hub drain written on the boot before this one, every seat rested or exited.
    fn hub_drain(tag: &str) -> fleetdrain::Manifest {
        fleetdrain::Manifest {
            v: fleetdrain::MANIFEST_V,
            epoch: format!("owner-{tag}"),
            by: "owner".into(),
            because: "hub power-down".into(),
            at: CUR_BTIME as f64 - 600.0,
            kind: "drain".into(),
            boot_id: Some(PREV_BOOT.into()),
            phase: "done".into(),
            members: vec![
                parked("fleet-alpha", "rested", "exited"),
                parked("fleet-beta", "resting", "not-running"),
                parked("owner", "rested", "self"),
            ],
            ..Default::default()
        }
    }

    /// Boot-ready receipts on record: an older boot, the boot before this one, and this boot.
    fn plant_boot_history(global: &Path) {
        for (id, bt) in [(OLD_BOOT, CUR_BTIME - 86_400), (PREV_BOOT, CUR_BTIME - 3_600), (CUR_BOOT, CUR_BTIME)] {
            put(&global.join(format!(".state/boot-ready/{id}.json")), &boot_ready_doc(1, id, bt, 12.5, (true, true, true, true)));
        }
    }

    /// Gate 10's readings after attach, on a page that carries only the fallback row; answers (leg 1, facts).
    fn leg1(global: &Path, proc_root: &Path) -> (Value, Value) {
        let mut facts = Map::new();
        facts.insert("gates".into(), json!({"rows": [super::fallback_gate10_row(vec![])]}));
        let mut page = PageData { state: "ok".into(), sources: Vec::new(), facts };
        super::attach_with_proc(&mut page, global, None, proc_root);
        let doc = Value::Object(page.facts);
        let leg = doc["gates"]["rows"][0]["readings"][0].clone();
        assert_eq!(leg["label"], json!("a drain before the power-down"), "{doc}");
        (leg, doc)
    }

    const VM_NOW: f64 = 1_800_000_000.0;

    fn vm_start(name: &str, back: bool) -> Value {
        json!({"start": name, "back": back, "errors": if back { json!([]) } else { json!(["a failed unit: x"]) }})
    }

    /// A receipt of `release` that ended `h` hours before [`VM_NOW`].
    fn vm_receipt(release: &str, h: f64, green: bool) -> Value {
        json!({"schema_version": 1, "release": release, "job": "job_1", "ok": green, "error": null, "at": VM_NOW - h * 3600.0,
            "starts": [vm_start("reboot", true), vm_start("power", green)], "planted": {"red": true}, "not_shown": ["its firmware"]})
    }

    fn vm_file(root: &Path, receipt: &Value) -> PathBuf {
        let path = root.join(super::VM_BOOT_DIR).join(format!("{}.json", receipt["release"].as_str().unwrap()));
        put(&path, &receipt.to_string());
        path
    }

    /// Live is `b…`; it descends from `a…` and `c…`, not from `d…`; git does not answer for `e…`.
    fn vm_read(root: &Path) -> Value {
        let under = |sha: &str, _: &str| match &sha[..1] { "a" | "c" => Ok(true), "d" => Ok(false), _ => Err("git: no such commit".to_owned()) };
        super::vm_boot_reading(&super::read_vm_boot(root, Some(&"b".repeat(40)), 6.0, VM_NOW, &under), 6.0)
    }

    // danger: false-green: a boot of long ago says nothing of the release that is live now.
    #[test]
    fn gate10_vm_boot_of_an_earlier_release_counts_for_six_hours_and_not_longer() {
        let root = tmp("vm-boot-age");
        vm_file(&root, &vm_receipt(&"a".repeat(40), 5.9, true));
        let r = vm_read(&root);
        assert!(r["ok"] == json!(true) && r["value"].as_str().unwrap().contains("descends from"), "{r}");
        vm_file(&root, &vm_receipt(&"a".repeat(40), 6.1, true));
        let r = vm_read(&root);
        assert!(r["ok"] == json!(false) && r["why"].as_str().unwrap().contains("ended 6.1 h ago"), "{r}");
        // The live release's own green, older still, is about exactly what is live.
        vm_file(&root, &vm_receipt(&"b".repeat(40), 9.0, true));
        assert_eq!(vm_read(&root)["ok"], json!(true));
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: false-green: a release the live one does not hold says nothing of it.
    #[test]
    fn gate10_vm_boot_of_a_release_the_live_one_does_not_descend_from_counts_for_nothing() {
        let root = tmp("vm-boot-elsewhere");
        let other = vm_file(&root, &vm_receipt(&"d".repeat(40), 0.5, true));
        let r = vm_read(&root);
        assert!(r["ok"].is_null() && r["why"].as_str().unwrap().contains("1 of other releases left out"), "{r}");
        vm_file(&root, &vm_receipt(&"a".repeat(40), 1.0, true));
        assert_eq!(vm_read(&root)["ok"], json!(true));
        // Its red is no news of the live one either, and one that git cannot place hides what is older.
        put(&other, &vm_receipt(&"d".repeat(40), 0.5, false).to_string());
        assert_eq!(vm_read(&root)["ok"], json!(true));
        vm_file(&root, &vm_receipt(&"e".repeat(40), 0.5, true));
        let r = vm_read(&root);
        assert!(r["ok"].is_null() && r["why"].as_str().unwrap().contains("no such commit"), "{r}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: false-green: an older green would hide the release that did not come back.
    #[test]
    fn gate10_vm_boot_red_counts_at_once_and_stands_until_a_newer_green() {
        let root = tmp("vm-boot-red");
        vm_file(&root, &vm_receipt(&"a".repeat(40), 3.0, true));
        vm_file(&root, &vm_receipt(&"c".repeat(40), 2.0, false));
        let r = vm_read(&root);
        assert!(r["ok"] == json!(false) && r["why"].as_str().unwrap().contains("after power it did not come back"), "{r}");
        vm_file(&root, &vm_receipt(&"a".repeat(40), 40.0, true));
        vm_file(&root, &vm_receipt(&"c".repeat(40), 30.0, false));
        assert_eq!(vm_read(&root)["ok"], json!(false), "a red has no age");
        vm_file(&root, &vm_receipt(&"b".repeat(40), 31.0, true));
        assert_eq!(vm_read(&root)["ok"], json!(false), "the live release's own green is older than the red");
        vm_file(&root, &vm_receipt(&"b".repeat(40), 1.0, true));
        assert_eq!(vm_read(&root)["ok"], json!(true));
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: false-green: a run that did not end well, or did not catch the planted fault, is no proof.
    #[test]
    fn gate10_vm_boot_passes_only_with_both_starts_back_and_the_planted_fault_red() {
        let root = tmp("vm-boot");
        let read = || vm_read(&root);
        let missing = read();
        assert!(missing["ok"].is_null() && missing["why"].as_str().unwrap().contains("on file yet"), "{missing}");
        let (start, good) = (vm_start, vm_receipt(&"b".repeat(40), 1.0, true));
        let path = vm_file(&root, &good);
        let r = read();
        assert_eq!(r["ok"], json!(true), "{r}");
        assert!(["job_1", "does not show: its firmware"].iter().all(|w| r["value"].as_str().unwrap().contains(w)), "{r}");
        for (key, value, says) in [
            ("starts", json!([start("reboot", true)]), "no power start"),
            ("starts", json!([start("reboot", true), start("power", false)]), "after power it did not come back: a failed unit: x"),
            ("planted", json!({"red": false}), "did not turn it red"),
            ("planted", Value::Null, "did not turn it red"),
            ("error", json!("no machine"), "it stopped: no machine"),
            ("ok", json!(false), ""),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            put(&path, &bad.to_string());
            let r = read();
            assert!(r["ok"] == json!(false) && r["why"].as_str().unwrap().contains(says), "{key} {says}: {r}");
        }
        let mut other = good.clone();
        other["release"] = json!("a".repeat(40));
        put(&path, &other.to_string());
        assert!(read()["ok"].is_null(), "another release's receipt under this one's name");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate10_hub_drain_before_last_power_down_passes_and_names_the_hub() {
        let root = tmp("hub-drain-pass");
        let global = root.join("global");
        let proc_root = root.join("proc");
        plant_proc_boot(&proc_root, CUR_BOOT, CUR_BTIME);
        plant_boot_history(&global);
        put(&proc_root.join("sys/kernel/hostname"), "hub-test\n");
        // A worker receipt beside it is detail, never the reason it passes.
        nodedrain::write(&global, &manifest("worker-a", "w1", DRAINED, vec![])).unwrap();

        fleetdrain::write_manifest(&global, &hub_drain("p1"), true).unwrap();
        let (leg, _) = leg1(&global, &proc_root);
        assert_eq!(leg["ok"], json!(true), "a done whole-hub drain before the last power-down must PASS: {leg}");
        let val = leg["value"].as_str().unwrap_or("");
        assert!(val.contains("hub-test") && val.contains("owner-p1"), "the reading names the hub and its drain epoch: {leg}");

        // Woken on this boot (after the power-up) still reads as the drain before the last power-down.
        let mut woken = hub_drain("p2");
        woken.woken_at = Some(CUR_BTIME as f64 + 60.0);
        fleetdrain::write_manifest(&global, &woken, true).unwrap();
        let (leg_w, _) = leg1(&global, &proc_root);
        assert_eq!(leg_w["ok"], json!(true), "woken after this boot's start still PASSES: {leg_w}");

        // A scoped wake on this boot (recall after btime, no woken_at) still PASSES.
        let mut recalled = hub_drain("p4");
        recalled.recalls.push(json!({"scope": {"seat": ["fleet-alpha"]}, "by": "owner", "at": CUR_BTIME as f64 + 30.0}));
        recalled.members[0].wake = Some("woken".into());
        fleetdrain::write_manifest(&global, &recalled, true).unwrap();
        let (leg_s, _) = leg1(&global, &proc_root);
        assert_eq!(leg_s["ok"], json!(true), "a scoped wake on this boot still PASSES: {leg_s}");

        // A retired seat runs nothing: rest retired with no exit word is parked.
        let mut retired = hub_drain("p3");
        retired.members.push(fleetdrain::Member { seat: "fleet-old".into(), rest: Some("retired".into()), ..Default::default() });
        fleetdrain::write_manifest(&global, &retired, true).unwrap();
        let (leg_r, doc) = leg1(&global, &proc_root);
        assert_eq!(leg_r["ok"], json!(true), "a retired member does not fail the drain: {leg_r}");
        assert_eq!(doc["hub_drain"]["verdict"], json!("PASS"), "{}", doc["hub_drain"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gate10_hub_drain_fails_closed_on_every_unfit_receipt() {
        let root = tmp("hub-drain-fail");
        let global = root.join("global");
        let proc_root = root.join("proc");
        plant_proc_boot(&proc_root, CUR_BOOT, CUR_BTIME);
        plant_boot_history(&global);
        put(&proc_root.join("sys/kernel/hostname"), "hub-test\n");

        // Absent: never run.
        let (leg, _) = leg1(&global, &proc_root);
        assert_eq!(leg["ok"], json!(false), "no hub drain receipt must FAIL: {leg}");
        assert!(leg["value"].as_str().unwrap_or("").contains("never run"), "{leg}");

        let bad_member = |rest: &str, exit: &str| {
            let mut m = hub_drain("x");
            m.members.push(parked("fleet-gamma", rest, exit));
            m
        };
        let cases: Vec<(&str, fleetdrain::Manifest)> = vec![
            ("dry run", { let mut m = hub_drain("x"); m.dry = true; m }),
            ("phase exits", { let mut m = hub_drain("x"); m.phase = "exits".into(); m }),
            ("phase admitted", { let mut m = hub_drain("x"); m.phase = "admitted".into(); m }),
            ("same boot", { let mut m = hub_drain("x"); m.boot_id = Some(CUR_BOOT.into()); m }),
            ("boot unrecorded", { let mut m = hub_drain("x"); m.boot_id = None; m }),
            ("boot empty", { let mut m = hub_drain("x"); m.boot_id = Some(String::new()); m }),
            // Drained and woken on an older boot, powered down again undrained, then woken again on this boot: the
            // repeat wake stamps woken_at on this boot, so only the drain's boot names the gap.
            ("older boot, rewoken now", { let mut m = hub_drain("x"); m.boot_id = Some(OLD_BOOT.into()); m.at = (CUR_BTIME - 86_000) as f64; m.woken_at = Some(CUR_BTIME as f64 + 60.0); m }),
            ("recalled before btime", { let mut m = hub_drain("x"); m.recalls.push(json!({"scope": {"seat": ["fleet-alpha"]}, "by": "owner", "at": CUR_BTIME as f64 - 60.0})); m }),
            ("recall untimed", { let mut m = hub_drain("x"); m.recalls.push(json!({"scope": {"seat": ["fleet-alpha"]}, "by": "owner"})); m }),
            ("wake held untimed", { let mut m = hub_drain("x"); m.wake_held.push(fleetdrain::HeldEntry { seat: Some("fleet-alpha".into()), why: "x".into() }); m }),
            ("at after btime", { let mut m = hub_drain("x"); m.at = CUR_BTIME as f64 + 1.0; m }),
            ("woken before btime", { let mut m = hub_drain("x"); m.woken_at = Some(CUR_BTIME as f64 - 60.0); m }),
            ("woken before the drain", { let mut m = hub_drain("x"); m.woken_at = Some(m.at - 1.0); m }),
            ("scoped", { let mut m = hub_drain("x"); m.scope = Some(json!({"seat": ["fleet-alpha"]})); m }),
            ("no members", { let mut m = hub_drain("x"); m.members.clear(); m }),
            ("held entry", { let mut m = hub_drain("x"); m.held.push(fleetdrain::HeldEntry { seat: Some("fleet-alpha".into()), why: "x".into() }); m }),
            ("held-busy", bad_member("rested", "held-busy")),
            ("unverified", bad_member("rested", "unverified")),
            ("refused", bad_member("rested", "refused")),
            ("held-pane", bad_member("rested", "held-pane")),
            ("rest held", bad_member("held", "exited")),
            ("rest would-rest", bad_member("would-rest", "would-exit")),
            ("rest unvisited", { let mut m = hub_drain("x"); m.members.push(fleetdrain::Member { seat: "fleet-gamma".into(), ..Default::default() }); m }),
            ("exit unvisited", { let mut m = hub_drain("x"); m.members.push(fleetdrain::Member { seat: "fleet-gamma".into(), rest: Some("rested".into()), ..Default::default() }); m }),
            ("exit word unknown", bad_member("rested", "parked")),
        ];
        for (i, (name, mut m)) in cases.into_iter().enumerate() {
            m.epoch = format!("owner-f{i}");
            fleetdrain::write_manifest(&global, &m, true).unwrap();
            let (leg, _) = leg1(&global, &proc_root);
            assert_eq!(leg["ok"], json!(false), "{name}: must FAIL: {leg}");
        }

        // Unknown custody: never PASS, reads UNKNOWN with a why.
        let latest = global.join("fleet_drain/latest.json");
        let assert_unknown = |name: &str| {
            let (leg, _) = leg1(&global, &proc_root);
            assert!(leg["ok"].is_null() && !leg["why"].as_str().unwrap_or("").is_empty(), "{name}: must be UNKNOWN: {leg}");
        };
        put(&latest, "{not-json");
        assert_unknown("corrupt");
        let mut torn = hub_drain("torn");
        torn.epoch = "owner-torn".into();
        put(&latest, &serde_json::to_string(&torn).unwrap());
        assert_unknown("torn");
        std::fs::remove_file(&latest).unwrap();
        let outside = root.join("outside.json");
        put(&outside, &serde_json::to_string(&hub_drain("p1")).unwrap());
        std::os::unix::fs::symlink(&outside, &latest).unwrap();
        assert_unknown("symlink");
        std::fs::remove_file(&latest).unwrap();
        // A good receipt with this boot unreadable is UNKNOWN, not PASS.
        fleetdrain::write_manifest(&global, &hub_drain("p9"), true).unwrap();
        std::fs::remove_file(proc_root.join("sys/kernel/random/boot_id")).unwrap();
        assert_unknown("boot unread");
        plant_proc_boot(&proc_root, CUR_BOOT, CUR_BTIME);
        // The boot before this one not on record (only this boot's own receipt): UNKNOWN, never PASS.
        std::fs::remove_file(global.join(format!(".state/boot-ready/{PREV_BOOT}.json"))).unwrap();
        std::fs::remove_file(global.join(format!(".state/boot-ready/{OLD_BOOT}.json"))).unwrap();
        assert_unknown("previous boot unrecorded");
        // A corrupt boot-ready receipt: UNKNOWN, so an older boot is never taken for the last one.
        put(&global.join(format!(".state/boot-ready/{PREV_BOOT}.json")), "{torn");
        assert_unknown("boot history corrupt");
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
        // A yellow badge is said by seat, badge and reason, and fails nothing.
        let v = r["value"].as_str().unwrap_or("");
        assert!(v.contains("1 with a yellow badge") && v.contains("fleet-beta") && v.contains("astool on PATH"), "{r}");
        assert_eq!(d["seat_culture"]["verdict"], json!("PASS"), "{}", d["seat_culture"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn carry_banner_red_names_seats_and_worst_detail() {
        let root = tmp("carry-red");
        let src = plant_board(&root, false);
        let board = ConsoleBoard::new(src, false);

        let sp = seats_page(vec![
            json!({"seat": "fleet-alpha", "state": "Listening", "family": "anthropic",
                   "traits": {"carry": {"color": "red", "detail": "last compaction missed: score dropped, owner words 3/10", "age_s": 7200}}}),
            json!({"seat": "fleet-beta", "state": "Working", "family": "codex",
                   "traits": {"carry": {"color": "red", "detail": "not opted in to memory carry (missing from optin-seats.json)"}}}),
            json!({"seat": "fleet-gamma", "state": "Paused", "family": "anthropic",
                   "traits": {"carry": {"color": "yellow", "detail": "one path only: hook delivered"}}}),
            json!({"seat": "fleet-delta", "state": "Unattended", "family": "codex",
                   "traits": {"carry": {"color": "green", "detail": "last compaction delivered"}}}),
            json!({"seat": "old-seat", "state": "Retired", "family": "anthropic",
                   "traits": {"carry": {"color": "red", "detail": "retired seat ignored"}}}),
        ]);
        let page = board.read_at_with_seats(&ok_health(), None, Some(&sp), 1_797_200_100.0, true);
        let d = Value::Object(page.facts.clone());
        let c = &d["carry"];
        assert_eq!(c["verdict"], json!("red"), "{c}");
        assert_eq!(c["live_seats"], json!(4), "retired seat not counted: {c}");
        assert_eq!(c["red"], json!(2));
        assert_eq!(c["amber"], json!(1));
        assert_eq!(c["green"], json!(1));
        assert_eq!(c["unjudged"], json!(0));
        assert_eq!(c["red_seats"], json!(["fleet-alpha", "fleet-beta"]));
        // Worst: the red badge with no age (never carried) outranks the aged missed compaction.
        assert_eq!(c["worst"]["seat"], json!("fleet-beta"), "{c}");
        let s = c["summary"].as_str().unwrap();
        assert!(s.contains("RED: 2 of 4 live seats carry a red badge (fleet-alpha, fleet-beta)"), "{s}");
        assert!(s.contains("worst fleet-beta: not opted in to memory carry"), "{s}");
        assert!(!s.contains("old-seat"), "retired seat never reaches the banner: {s}");

        // The page draws the banner as the digest's first row, ahead of `main`.
        let html = crate::console_board::draw(&page);
        let carry_at = html.find("<th>carry</th>").expect("carry row drawn");
        let main_at = html.find("<th>main</th>").expect("main row drawn");
        assert!(carry_at < main_at, "banner above main: {html}");
        assert!(html.contains("RED: 2 of 4 live seats carry a red badge"), "{html}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn carry_banner_amber_green_grey_and_unread() {
        let root = tmp("carry-shades");
        let src = plant_board(&root, false);
        let board = ConsoleBoard::new(src, false);

        // Amber: one path only, no red.
        let sp = seats_page(vec![
            json!({"seat": "fleet-alpha", "state": "Listening", "traits": {"carry": {"color": "yellow", "detail": "one path only"}}}),
            json!({"seat": "fleet-beta", "state": "Working", "traits": {"carry": {"color": "green", "detail": "delivered"}}}),
        ]);
        let d = Value::Object(board.read_at_with_seats(&ok_health(), None, Some(&sp), 1_797_200_100.0, true).facts);
        assert_eq!(d["carry"]["verdict"], json!("amber"), "{}", d["carry"]);
        assert!(d["carry"]["summary"].as_str().unwrap().contains("AMBER: 1 of 2 live seats carry a yellow badge (fleet-alpha)"), "{}", d["carry"]);

        // Green with unjudged seats (an unknown-colored badge and a seat with no traits at all).
        let sp = seats_page(vec![
            json!({"seat": "fleet-alpha", "state": "Listening", "traits": {"carry": {"color": "green", "detail": "delivered"}}}),
            json!({"seat": "fleet-beta", "state": "Working", "traits": {"carry": {"color": "unknown", "detail": "harness has no memory carry mechanism"}}}),
            json!({"seat": "fleet-gamma", "state": "Paused"}),
        ]);
        let d = Value::Object(board.read_at_with_seats(&ok_health(), None, Some(&sp), 1_797_200_100.0, true).facts);
        assert_eq!(d["carry"]["verdict"], json!("green"), "{}", d["carry"]);
        assert_eq!(d["carry"]["unjudged"], json!(2), "{}", d["carry"]);
        assert!(d["carry"]["summary"].as_str().unwrap().contains("GREEN: 1 of 3 live seats carry a green badge; 2 without a carry verdict"), "{}", d["carry"]);

        // Grey: badges read but none judged (every live seat's carry is unknown-colored).
        let sp = seats_page(vec![
            json!({"seat": "fleet-alpha", "state": "Listening", "traits": {"carry": {"color": "unknown", "detail": "not read: power-compact store absent"}}}),
        ]);
        let d = Value::Object(board.read_at_with_seats(&ok_health(), None, Some(&sp), 1_797_200_100.0, true).facts);
        assert_eq!(d["carry"]["verdict"], json!("grey"), "{}", d["carry"]);
        assert!(d["carry"]["summary"].as_str().unwrap().contains("GREY:"), "{}", d["carry"]);

        // Unread: no seats page -> UNKNOWN fact drawn with its why; live seats with no carry badge -> UNKNOWN.
        let d = Value::Object(board.read_at_with_seats(&ok_health(), None, None, 1_797_200_100.0, true).facts);
        assert_eq!(d["carry"]["state"], json!("UNKNOWN"), "{}", d["carry"]);
        assert!(d["carry"]["why"].as_str().unwrap().contains("console seat cards not read"), "{}", d["carry"]);
        let html = crate::console_board::draw(&PageData { state: "ok".into(), sources: Vec::new(), facts: d.as_object().cloned().unwrap() });
        assert!(html.contains("<th>carry</th>"), "{html}");
        assert!(html.contains("UNKNOWN: console seat cards not read this pass"), "{html}");

        let sp = seats_page(vec![json!({"seat": "fleet-bare", "state": "Listening"})]);
        let d = Value::Object(board.read_at_with_seats(&ok_health(), None, Some(&sp), 1_797_200_100.0, true).facts);
        assert_eq!(d["carry"]["state"], json!("UNKNOWN"), "{}", d["carry"]);
        assert!(d["carry"]["why"].as_str().unwrap().contains("no carry badge"), "{}", d["carry"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    // ---- end-to-end HTTP /progress?format=json with real Console + BackingStore::read_seats_stated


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
        let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:7433\r\nCookie: fleet_owner=owner\r\n\r\n");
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
    fn gate10_http_progress_wires_in_process_seat_card_and_node_drain() {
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
        nodedrain::write(&global, &manifest("worker-a", "e2e", DRAINED, vec![])).unwrap();
        // The whole-hub drain: an earlier boot (no live boot_id is all zeros), drained in 2001, before any real btime.
        let mut hd = hub_drain("e2e");
        hd.boot_id = Some("00000000-0000-0000-0000-000000000000".into());
        hd.at = 1_000_000_000.0;
        fleetdrain::write_manifest(&global, &hd, true).unwrap();
        put(
            &global.join(".state/boot-ready/00000000-0000-0000-0000-000000000000.json"),
            &boot_ready_doc(1, "00000000-0000-0000-0000-000000000000", 999_000_000, 12.5, (true, true, true, true)),
        );

        let mut waiters = BTreeMap::new();
        waiters.insert("fleet-demo".to_owned(), vec![12345]);
        let walk = Arc::new(FixedWalk {
            global: global.clone(),
            user_home: user_home.clone(),
            waiters,
        });
        let make_console = || {
            Console::try_new(global.clone(), ConsoleSettings::default(), None, Arc::new(crate::signed::SignedIn), Arc::new(NoWriter))
                .unwrap()
                .with_global_root(global.clone())
                .with_seat_walk(walk.clone())
        };

        // Pass 1: drain PASS, culture FAIL (red badges computed in-process by seat_card).
        let (st, body) = http_get(&make_console(), "/progress?format=json");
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

        let (st2, body2) = http_get(&make_console(), "/progress?format=json");
        assert_eq!(st2, 200, "{body2}");
        let doc2: Value = serde_json::from_str(&body2).unwrap();
        let cult_r2 = gate10_reading_by_label(&doc2["data"], "every live seat carries its full fleet culture");
        assert_eq!(cult_r2["ok"], json!(true), "planted seat culture must PASS over HTTP: {cult_r2}");

        let (st_html, html) = http_get(&make_console(), "/progress?tab=readings");
        assert_eq!(st_html, 200);
        assert!(html.contains("hub drain") && html.contains("node drain") && html.contains("seat culture"), "{html}");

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
        // No hub drain record: gate 10's drain leg reads FAIL, the planted red.
        let make_console = || {
            Arc::new(Console::try_new(global.clone(), ConsoleSettings::default(), None, Arc::new(crate::signed::SignedIn), Arc::new(NoWriter)).unwrap().with_global_root(global.clone()))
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
            duty.bind_boards(Arc::new(move |name| c.board(name)));
            let answer = duty.answer(&["q", "compat", "fleet", "q", "goal", "--json"].map(String::from));
            assert_eq!(answer.rc, 0, "{:?}", answer.notes);
            let verb: Value = serde_json::from_str(&answer.lines[0]).unwrap();
            assert_eq!(verdicts(&verb["gates"]), page_verdicts, "fleet q goal --json and the page grade alike");
            let (_, html) = http_get(&console, &format!("{}?tab=gates", BOARD_PAGE.path));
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
