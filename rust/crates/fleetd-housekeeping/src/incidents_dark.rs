//! Exact port of Gen3 `fleetd/declared_dark.py` and `rust/crates/fleetd-bin/src/cli_incidents.rs:231-503`.
//!
//! File path: `<fleet_global>/<incidents.dark_file>` (default `<fleet_global>/declared-dark.json`),
//! written atomically with mode `0600`.
//!
//! Exact on-disk schema:
//! `{"v": 1, "records": [{"id": "<6-hex>", "units": [...sorted], "incidents": [...sorted], "until": i64, "because": str, "by": str, "at": i64}]}`

use crate::CommandOutput;
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::fs::{replace_atomic, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Schema version (`v: 1`).
pub const DARK_V: i64 = 1;

/// Wildcard selector covering every unit or incident.
pub const DARK_EVERYTHING: &str = "*";

/// Default file name under `<fleet_global>` (`incidents.dark_file`).
pub const DEFAULT_DARK_FILE: &str = "declared-dark.json";

/// Default maximum span in seconds (`incidents.dark_max_s`, 48h).
pub const DEFAULT_DARK_MAX_S: i64 = 172_800;

/// Maximum readable size for `declared-dark.json` (256 KiB).
pub const DARK_MAX_BYTES: usize = 256 * 1024;

/// Drydock log verbs that add a unit to the dark set.
pub const DRYDOCK_ADD: [&str; 3] = ["timer-stopped", "scope-frozen", "service-stopped"];

/// Drydock log verbs that remove a unit from the dark set.
pub const DRYDOCK_REMOVE: [&str; 3] = ["scope-thawed", "timer-started", "service-started"];

/// Usage text for `fleet incidents dark`.
/// gen3 fleetd/incidents.py USAGE: seats/ops.py incident_verb answers any help word under `fleet incidents`, `dark` included,
/// with the whole verb's usage.
pub const INCIDENTS_USAGE: &str = "usage: fleet incidents [status] [--json] | dark [--units U,...] [--incidents I,...] [--from-drydock LOG] [--all] --until SPAN --because TEXT | dark --clear [ID]   (the resident owner's last pass; `dark` writes the declared-dark file)";

/// Resolve `<fleet_global>/<incidents.dark_file>` (default `declared-dark.json`).
pub fn dark_file_path(fleet_global: &Path, dark_file_setting: Option<&str>) -> PathBuf {
    let name = dark_file_setting
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_DARK_FILE);
    fleet_global.join(name)
}

/// Exact Gen3 declared-dark record schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DarkRecord {
    pub id: String,
    pub units: Vec<String>,
    pub incidents: Vec<String>,
    pub until: i64,
    pub because: String,
    pub by: String,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DarkDoc {
    v: i64,
    records: Vec<DarkRecord>,
}

const DUP_KEY_ERR: &str = "__fleet_duplicate_json_key__";

struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniqueVisitor;

        impl<'de> Visitor<'de> for UniqueVisitor {
            type Value = UniqueValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any valid JSON value without duplicate object keys")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Bool(v)))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(v.into())))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(v.into())))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(v)
                    .map(|n| UniqueValue(Value::Number(n)))
                    .ok_or_else(|| de::Error::custom("non-finite float"))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(v.to_string())))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::String(v)))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut items = Vec::new();
                while let Some(el) = seq.next_element::<UniqueValue>()? {
                    items.push(el.0);
                }
                Ok(UniqueValue(Value::Array(items)))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut obj = Map::new();
                while let Some((k, v)) = map.next_entry::<String, UniqueValue>()? {
                    if obj.contains_key(&k) {
                        return Err(de::Error::custom(DUP_KEY_ERR));
                    }
                    obj.insert(k, v.0);
                }
                Ok(UniqueValue(Value::Object(obj)))
            }
        }

        deserializer.deserialize_any(UniqueVisitor)
    }
}

fn parse_unique_json(raw: &str) -> Result<Value, String> {
    let parsed: UniqueValue = serde_json::from_str(raw).map_err(|e| {
        if e.to_string().contains(DUP_KEY_ERR) {
            "duplicate JSON key".to_string()
        } else {
            e.to_string()
        }
    })?;
    Ok(parsed.0)
}

fn json_num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite())
}

fn random_hex_6() -> String {
    match random_bytes::<3>() {
        Ok(b) => hex_encode(&b),
        Err(_) => {
            let pid = std::process::id();
            format!(
                "{:02x}{:02x}{:02x}",
                (pid & 0xff) as u8,
                ((pid >> 8) & 0xff) as u8,
                ((pid >> 16) & 0xff) as u8
            )
        }
    }
}

/// Parse `--until` span (`+8h`, `90m`, `2d`, `3600s`) or ISO-8601 UTC time via `UtcTimestamp`.
pub fn until_of(text: &str, now: f64) -> Result<f64, String> {
    let trimmed = text.trim();
    if !trimmed.is_empty() {
        let body = trimmed.strip_prefix('+').unwrap_or(trimmed);
        if let Some(unit_ch) = body.chars().last() {
            let mult = match unit_ch {
                's' => Some(1.0),
                'm' => Some(60.0),
                'h' => Some(3600.0),
                'd' => Some(86400.0),
                _ => None,
            };
            if let Some(m) = mult {
                let digits = body[..body.len() - unit_ch.len_utf8()].trim();
                if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                    if let Ok(n) = digits.parse::<u64>() {
                        return Ok(now + (n as f64) * m);
                    }
                }
            }
        }
        if let Some(ts) = UtcTimestamp::parse_iso_utc(trimmed) {
            return Ok(ts.as_unix_f64());
        }
    }
    Err(format!(
        "--until '{trimmed}' is neither a span (+8h, 90m, 2d) nor an ISO time"
    ))
}

/// Parse a drydock log: `timer-stopped|scope-frozen|service-stopped` adds a unit,
/// `scope-thawed|timer-started|service-started` removes it.
pub fn from_drydock(log_path: &Path) -> Result<Vec<String>, String> {
    let bytes = fleetd_infra::fs::read_regular(log_path)
        .map_err(|e| format!("{} did not read: {e}", log_path.display()))?;
    let content = String::from_utf8(bytes)
        .map_err(|e| format!("{} did not read: {e}", log_path.display()))?;
    let mut units: Vec<String> = Vec::new();
    for line in content.lines() {
        if line.starts_with('#') {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        if words.len() < 2 {
            continue;
        }
        if DRYDOCK_ADD.contains(&words[0]) && !units.iter().any(|u| u == words[1]) {
            units.push(words[1].to_string());
        } else if DRYDOCK_REMOVE.contains(&words[0]) {
            units.retain(|u| u != words[1]);
        }
    }
    Ok(units)
}

/// Read every validated record (including expired ones). Missing file returns `Err("FileNotFoundError")`.
/// Refuses symlinks and non-regular files (exact parity with Gen3 `fleetd/declared_dark.py` over `healthfiles.read_text`).
pub fn dark_records(target: &Path) -> Result<Vec<DarkRecord>, String> {
    let mut f = match fleetd_infra::fs::open_no_follow(target, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err("FileNotFoundError".into());
        }
        Err(e) => return Err(e.to_string()),
    };
    let meta = f.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("health input is not regular".into());
    }
    let mut buf = Vec::new();
    Read::by_ref(&mut f)
        .take((DARK_MAX_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > DARK_MAX_BYTES {
        return Err("declared-dark document too large".into());
    }
    let raw = String::from_utf8(buf).map_err(|e| e.to_string())?;
    let parsed = parse_unique_json(&raw)?;
    let Some(obj) = parsed.as_object() else {
        return Err("invalid declared-dark document".into());
    };
    if obj.get("v").and_then(Value::as_i64) != Some(DARK_V) {
        return Err("invalid declared-dark document".into());
    }
    let Some(rows) = obj.get("records").and_then(Value::as_array) else {
        return Err("invalid declared-dark document".into());
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(m) = row.as_object() else {
            return Err("invalid declared-dark expiry".into());
        };
        let Some(until_f) = m.get("until").and_then(json_num) else {
            return Err("invalid declared-dark expiry".into());
        };
        let mut units = Vec::new();
        let mut incidents = Vec::new();
        for (key, dst) in [("units", &mut units), ("incidents", &mut incidents)] {
            let Some(arr) = m.get(key).and_then(Value::as_array) else {
                return Err("invalid declared-dark selectors".into());
            };
            for item in arr {
                let Some(s) = item.as_str().filter(|s| !s.is_empty()) else {
                    return Err("invalid declared-dark selectors".into());
                };
                dst.push(s.to_string());
            }
        }
        out.push(DarkRecord {
            id: m
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            units,
            incidents,
            until: until_f as i64,
            because: m
                .get("because")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            by: m
                .get("by")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            at: m
                .get("at")
                .and_then(json_num)
                .map(|v| v as i64)
                .unwrap_or(0),
        });
    }
    Ok(out)
}

/// Live records (`until > now`); missing file is empty, malformed/unreadable is `Err`.
pub fn dark_live(target: &Path, now: f64) -> Result<Vec<DarkRecord>, String> {
    match dark_records(target) {
        Ok(rows) => Ok(rows
            .into_iter()
            .filter(|r| (r.until as f64) > now)
            .collect()),
        Err(ref e) if e == "FileNotFoundError" => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Check whether any live record covers `unit` or `incident`.
pub fn dark_covers<'a>(
    rows: &'a [DarkRecord],
    unit: Option<&str>,
    incident: Option<&str>,
    now: f64,
) -> Option<&'a DarkRecord> {
    for rec in rows {
        if (rec.until as f64) <= now {
            continue;
        }
        let all_units = rec.units.iter().any(|u| u == DARK_EVERYTHING);
        if let Some(u) = unit {
            if all_units || rec.units.iter().any(|x| x == u) {
                return Some(rec);
            }
        }
        if let Some(inc) = incident {
            if all_units || rec.incidents.iter().any(|x| x == inc) {
                return Some(rec);
            }
        }
    }
    None
}

fn dark_write(target: &Path, records: Vec<DarkRecord>) -> Result<(), String> {
    let doc = DarkDoc { v: DARK_V, records };
    let mut raw = serde_json::to_string(&doc).map_err(|e| e.to_string())?;
    raw.push('\n');
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    replace_atomic(target, raw.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| e.to_string())
}

/// Append one declared-dark record, dropping expired records on the same atomic `0600` write.
#[allow(clippy::too_many_arguments)]
pub fn dark_declare(
    units: &[String],
    incidents: &[String],
    until: f64,
    because: &str,
    by: &str,
    now: f64,
    target: &Path,
    max_span: i64,
) -> Result<DarkRecord, String> {
    if units.is_empty() && incidents.is_empty() {
        return Err("name what goes dark: --units, --incidents, --from-drydock or --all".into());
    }
    if because.trim().is_empty() {
        return Err("say why with --because".into());
    }
    if until <= now {
        return Err("--until is not in the future".into());
    }
    let span = until - now;
    if span > max_span as f64 {
        return Err(format!(
            "--until is {}s ahead; incidents.dark_max_s allows {max_span}s",
            span as i64
        ));
    }
    let sorted_units: Vec<String> = units
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let sorted_incidents: Vec<String> = incidents
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let rec = DarkRecord {
        id: random_hex_6(),
        units: sorted_units,
        incidents: sorted_incidents,
        until: until as i64,
        because: because.trim().to_string(),
        by: by.to_string(),
        at: now as i64,
    };
    let mut keep = dark_live(target, now)?;
    keep.push(rec.clone());
    dark_write(target, keep)?;
    Ok(rec)
}

/// Clear one record by `id` (or all records when `None`), dropping expired records on write.
pub fn dark_clear(rec_id: Option<&str>, now: f64, target: &Path) -> Result<usize, String> {
    let every = dark_live(target, now)?;
    let before = every.len();
    let keep: Vec<DarkRecord> = every
        .into_iter()
        .filter(|r| rec_id.is_some_and(|want| r.id != want))
        .collect();
    let removed = before.saturating_sub(keep.len());
    dark_write(target, keep)?;
    Ok(removed)
}

fn fmt_utc_ymdhm(secs: i64) -> String {
    if let Some(ts) = UtcTimestamp::from_unix_parts(secs, 0) {
        let full = ts.format_utc_seconds(); // YYYY-MM-DDTHH:MM:SSZ
        if full.len() >= 16 {
            return format!("{}Z", &full[..16]);
        }
    }
    format!("{secs}")
}

/// Format one declared-dark record as Gen3's exact one-line summary.
pub fn dark_describe(rec: &DarkRecord, now: f64) -> String {
    let left = ((rec.until as f64 - now) as i64).max(0);
    let by = if rec.by.is_empty() { "?" } else { &rec.by };
    let mut items: Vec<&str> = Vec::with_capacity(rec.units.len() + rec.incidents.len());
    items.extend(rec.units.iter().map(String::as_str));
    items.extend(rec.incidents.iter().map(String::as_str));
    let what = items.join(", ");
    let what_disp = if what.len() < 160 {
        what
    } else {
        format!("{} units/incidents", items.len())
    };
    format!(
        "dark {} until {} ({}h{:02}m left) by {by}: {} [{what_disp}]",
        rec.id,
        fmt_utc_ymdhm(rec.until),
        left / 3600,
        (left % 3600) / 60,
        rec.because
    )
}

fn opt<'a>(args: &'a [&'a str], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| *a == flag)
        .and_then(|i| args.get(i + 1).copied())
}

fn csv(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

use fleetd_infra::argv::asks_help;

/// Serve `fleet incidents dark` with exact Gen3 CLI flags, outputs, and exit codes.
pub fn serve_dark(
    args: &[&str],
    target: &Path,
    max_span: i64,
    by: &str,
    now: f64,
) -> CommandOutput {
    if asks_help(args) {
        return CommandOutput::ok(INCIDENTS_USAGE, json!({ "usage": INCIDENTS_USAGE }));
    }

    if args.contains(&"--clear") {
        let rec_id = opt(args, "--clear").filter(|s| !s.is_empty() && !s.starts_with("--"));
        return match dark_clear(rec_id, now, target) {
            Ok(n) => {
                let line = format!("fleet incidents dark: {n} record(s) cleared");
                CommandOutput::ok(line, json!({ "cleared": n, "id": rec_id }))
            }
            Err(why) => CommandOutput::err(
                1,
                format!("fleet incidents dark: {why}"),
                json!({ "error": why }),
            ),
        };
    }

    if !args.iter().any(|a| a.starts_with("--")) {
        return match dark_live(target, now) {
            Ok(rows) if rows.is_empty() => CommandOutput::ok(
                "fleet incidents dark: nothing is declared dark",
                json!({ "records": [], "count": 0 }),
            ),
            Ok(rows) => {
                let lines: Vec<String> = rows.iter().map(|r| dark_describe(r, now)).collect();
                let count = rows.len();
                CommandOutput::ok(
                    lines.join("\n"),
                    json!({ "records": rows, "count": count }),
                )
            }
            Err(why) => CommandOutput::err(
                1,
                format!("fleet incidents dark: {why}"),
                json!({ "error": why }),
            ),
        };
    }

    let mut units = csv(opt(args, "--units"));
    if let Some(drydock_path) = opt(args, "--from-drydock").filter(|s| !s.is_empty()) {
        match from_drydock(Path::new(drydock_path)) {
            Ok(got) => units.extend(got),
            Err(why) => {
                return CommandOutput::err(
                    1,
                    format!("fleet incidents dark: {why}"),
                    json!({ "error": why }),
                );
            }
        }
    }
    if args.contains(&"--all") {
        units.push(DARK_EVERYTHING.to_string());
    }
    let until = match until_of(opt(args, "--until").unwrap_or(""), now) {
        Ok(u) => u,
        Err(why) => {
            return CommandOutput::err(
                2,
                format!("fleet incidents dark: {why}"),
                json!({ "error": why }),
            );
        }
    };
    let incidents = csv(opt(args, "--incidents"));
    let because = opt(args, "--because").unwrap_or("");
    match dark_declare(&units, &incidents, until, because, by, now, target, max_span) {
        Ok(rec) => {
            let line = dark_describe(&rec, now);
            CommandOutput::ok(line, json!({ "record": rec }))
        }
        Err(why) => CommandOutput::err(
            2,
            format!("fleet incidents dark: {why}"),
            json!({ "error": why }),
        ),
    }
}

/// `fleet incidents [status] [--json]` (gen3 fleetd/incidents.py:674-702 `serve`, reached through seats/ops.py
/// incident_verb): the resident incident owner's published snapshot. Gen3 mounts that owner only when `incidents.enabled`
/// is on (compose.py:1577-1594); this front mounts none, so the answer is gen3's own for an owner that is not running.
pub fn serve_status(args: &[&str], enabled: bool) -> CommandOutput {
    if asks_help(args) {
        return CommandOutput::ok(INCIDENTS_USAGE, json!({ "usage": INCIDENTS_USAGE }));
    }
    let (verb, rest) = match args.split_first() {
        Some((first, rest)) if !first.starts_with('-') => (*first, rest),
        _ => ("status", args),
    };
    if verb != "status" || rest.iter().any(|a| *a != "--json") {
        let why = format!(
            "fleet incidents {}: not served; the standalone incident watch is retired and fleetd's resident owner probes on its own schedule",
            args.join(" ")
        );
        return CommandOutput::err(2, format!("{why}\n{INCIDENTS_USAGE}"), json!({ "error": why }));
    }
    let state = if enabled { "true, but it did not mount" } else { "false" };
    let why = format!("fleet incidents: the resident incident owner is not running here (incidents.enabled is {state}); nothing is judged");
    CommandOutput::err(1, why.clone(), json!({ "error": why }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fail_open_cure_from_drydock_refuses_symlink_log() {
        let suffix = hex_encode(&random_bytes::<8>().unwrap());
        let dir = std::env::temp_dir().join(format!("fleetd-hk-drydock-sym-{suffix}"));
        fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.log");
        fs::write(&real, "service-stopped demo.service\n").unwrap();
        assert_eq!(from_drydock(&real).expect("regular log reads"), vec!["demo.service".to_string()]);

        let link = dir.join("link.log");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = from_drydock(&link).expect_err("symlinked drydock log must fail closed");
        assert!(err.contains("did not read"), "unexpected error: {err}");
        let _ = fs::remove_dir_all(&dir);
    }
}
