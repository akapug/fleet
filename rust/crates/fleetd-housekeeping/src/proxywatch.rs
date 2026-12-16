//! Gen5 port of Gen3 `fleetd/proxyaddr.py` and `cli_proxywatch.rs` (`fleet proxywatch addr`):
//! reads `<fleet_global>/.state/proxyaddr.json`, scans `<seats_dir>/<seat>/config.yaml` for
//! upstream timeout bounds (`--configs`), and restarts a unit-backed seat proxy (`--restart SEAT`).

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use fleetd_infra::argv::asks_help;
use fleetd_infra::json::truthy_opt as is_truthy;
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::seat_name::valid_registered_name as valid_name;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::settings::Settings;
use crate::CommandOutput;

pub const STATE_NAME: &str = "proxyaddr.json";
pub const MANAGE_CAP: &str = "seats.manage";
pub const PASS: &str = "PASS";
pub const FAIL: &str = "FAIL";
pub const UNKNOWN: &str = "UNKNOWN";

pub const USAGE: &str = concat!(
    "usage: fleet proxywatch addr [--json] [--configs]\n",
    "       fleet proxywatch addr --restart SEAT\n",
    "What the address watcher did: each local address that left this node, the seat proxies ",
    "that held a socket on it, and what each restart answered. --configs also reads each seat proxy's own ",
    "config.yaml and names the ones whose upstream socket is unbounded. --restart SEAT restarts one seat's proxy ",
    "now, through the same act the watcher uses. Help reads nothing and restarts nothing.",
);

/// Settings for `proxywatch addr`, defaulting to Gen3 `fleetd/defaults.d/proxy-address.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyAddrSettings {
    pub units: Vec<String>,
    pub processes: Vec<String>,
    pub upstream_idle_conn_timeout: String,
    pub upstream_tls_handshake_timeout_s: i64,
}

impl Default for ProxyAddrSettings {
    fn default() -> Self { Self::from_settings(&Settings::default()) }
}

impl ProxyAddrSettings {
    /// gen3 fleetd/proxyaddr.py's setting reads (catalog proxy-address.json).
    pub fn from_settings(s: &Settings) -> Self {
        Self {
            units: s.words("proxyaddr.units"),
            processes: s.words("proxyaddr.processes"),
            upstream_idle_conn_timeout: s.text("proxyaddr.upstream_idle_conn_timeout"),
            upstream_tls_handshake_timeout_s: s.int("proxyaddr.upstream_tls_handshake_timeout_s"),
        }
    }
}

/// Attested caller identity for `--restart SEAT` authorization.
#[derive(Debug, Clone, Default)]
pub struct Caller {
    pub name: String,
    pub capabilities: BTreeSet<String>,
}

impl Caller {
    pub fn has_capability(&self, cap: &str) -> bool { self.capabilities.contains(cap) }
}

/// Per-seat `config.yaml` timeout audit row from `--configs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConfigRow {
    pub seat: String,
    pub config: String,
    pub idle_conn_timeout_s: Option<i64>,
    pub tls_handshake_timeout_s: Option<i64>,
    pub bounded: bool,
    /// Why the config did not read (UNKNOWN), when it did not; absent on a proven read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fault: Option<String>,
}

/// Exit code for a verdict: PASS=0, FAIL=1, UNKNOWN=3.
pub fn verdict_rc(verdict: &str) -> i32 {
    match verdict { PASS => 0, FAIL => 1, _ => 3 }
}

/// Parse duration string like `30s`, `2m`, `1h`, `90` into seconds.
pub fn parse_duration_s(text: &str) -> Option<i64> {
    let s = text.trim();
    if s.is_empty() { return None; }
    let (digits, scale) = match s.as_bytes().last().copied() {
        Some(b's') => (&s[..s.len() - 1], 1i64),
        Some(b'm') => (&s[..s.len() - 1], 60i64),
        Some(b'h') => (&s[..s.len() - 1], 3600i64),
        _ => (s, 1i64),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
    digits.parse::<i64>().ok().and_then(|n| n.checked_mul(scale))
}

/// Read `idle-conn-timeout` and `tls-handshake-timeout-seconds` from a seat proxy's `config.yaml` as plain text.
/// `(idle, tls, fault)`: a missing file is `(None, None, None)`; a file that does not read carries its reason in
/// `fault`, never a silent `(None, None)` that downstream reads as "unbounded".
pub fn config_timeouts(path: &Path) -> (Option<i64>, Option<i64>, Option<String>) {
    // A config laid as a final link reads its regular target, as gen3's shared files do; a link to no regular
    // file carries its reason like any unreadable config.
    let target = match fleetd_infra::fs::shared_target(path) {
        Ok(t) => t,
        Err(e) => return (None, None, Some(format!("{e}"))),
    };
    let text = match fleetd_infra::fs::read_regular(&target) {
        Ok(b) => match String::from_utf8(b) {
            Ok(t) => t,
            Err(e) => return (None, None, Some(format!("{e}"))),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (None, None, None),
        Err(e) => return (None, None, Some(format!("{e}"))),
    };
    let (mut idle_s, mut tls_s) = (None, None);
    for line in text.lines() {
        if idle_s.is_none() && (line.starts_with(' ') || line.starts_with('\t')) {
            if let Some(rest) = line.trim_start().strip_prefix("idle-conn-timeout:") {
                idle_s = parse_duration_s(rest.trim().trim_matches('"'));
            }
        }
        if tls_s.is_none() {
            if let Some(rest) = line.strip_prefix("tls-handshake-timeout-seconds:") {
                tls_s = rest.trim().parse::<i64>().ok();
            }
        }
    }
    (idle_s, tls_s, None)
}

/// Scan `<seats_dir>/<seat>/config.yaml` for upstream timeout bounds.
pub fn scan_configs(seats_dir: &Path, settings: &ProxyAddrSettings) -> Vec<ConfigRow> {
    let (want_idle, want_tls) = (parse_duration_s(&settings.upstream_idle_conn_timeout), settings.upstream_tls_handshake_timeout_s);
    let Ok(rd) = fs::read_dir(seats_dir) else { return Vec::new(); };
    let mut names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
    names.sort();
    names.into_iter().filter_map(|seat| {
        let path = seats_dir.join(&seat).join("config.yaml");
        if !path.is_file() { return None; }
        let (idle, tls, fault) = config_timeouts(&path);
        let bounded = fault.is_none()
            && matches!((idle, want_idle, tls), (Some(i), Some(wi), Some(t)) if i <= wi && t > 0 && want_tls > 0);
        Some(ConfigRow { seat, config: path.display().to_string(), idle_conn_timeout_s: idle, tls_handshake_timeout_s: tls, bounded, fault })
    }).collect()
}

/// Strict JSON read of `<fleet_global>/.state/proxyaddr.json` (rejects duplicate keys, symlinks to missing, dirs).
pub fn read_state(fleet_global: &Path) -> (Option<Value>, Option<String>) {
    let path = fleet_global.join(".state").join(STATE_NAME);
    let read_fault = |why: &str| (None, Some(format!("the proxy-address record does not read ({why})")));
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return (None, Some("no proxy-address record yet (the watcher has not started, or no address has left this node)".into()));
        }
        Err(e) => return read_fault(io_exc_name(&e)),
    };
    let target = if meta.file_type().is_symlink() {
        match fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return read_fault("FileNotFoundError"),
            Err(e) => return read_fault(io_exc_name(&e)),
        }
    } else { meta };
    if target.is_dir() { return read_fault("IsADirectoryError"); }
    if !target.is_file() { return read_fault("NotRegularFile"); }
    // fail-open-allow: regular-file check above guards symlinks/dirs; io error returns read_fault (gen3 parity)
    let bytes = match fs::read(&path) { Ok(b) => b, Err(e) => return read_fault(io_exc_name(&e)) };
    let Ok(text) = String::from_utf8(bytes) else { return read_fault("UnicodeDecodeError"); };
    match parse_json_no_dup_keys(&text) {
        Err(JsonStrictErr::DuplicateKey) => read_fault("ValueError"),
        Err(JsonStrictErr::Syntax) => read_fault("JSONDecodeError"),
        Ok(v) if !v.is_object() => (None, Some("the proxy-address record is not an object".into())),
        Ok(v) => (Some(v), None),
    }
}

enum JsonStrictErr { DuplicateKey, Syntax }

fn parse_json_no_dup_keys(text: &str) -> Result<Value, JsonStrictErr> {
    struct UniqueValue(Value);
    impl<'de> serde::Deserialize<'de> for UniqueValue {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = UniqueValue;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("any valid JSON value with unique object keys") }
                fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> { Ok(UniqueValue(Value::Bool(v))) }
                fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> { Ok(UniqueValue(json!(v))) }
                fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> { Ok(UniqueValue(json!(v))) }
                fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> { Ok(UniqueValue(json!(v))) }
                fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> { Ok(UniqueValue(Value::String(v.to_string()))) }
                fn visit_string<E>(self, v: String) -> Result<Self::Value, E> { Ok(UniqueValue(Value::String(v))) }
                fn visit_none<E>(self) -> Result<Self::Value, E> { Ok(UniqueValue(Value::Null)) }
                fn visit_unit<E>(self) -> Result<Self::Value, E> { Ok(UniqueValue(Value::Null)) }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                    let mut out = Vec::new();
                    while let Some(el) = seq.next_element::<UniqueValue>()? { out.push(el.0); }
                    Ok(UniqueValue(Value::Array(out)))
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut out = Map::new();
                    while let Some((k, v)) = map.next_entry::<String, UniqueValue>()? {
                        if out.contains_key(&k) { return Err(serde::de::Error::custom("DUPLICATE_KEY")); }
                        out.insert(k, v.0);
                    }
                    Ok(UniqueValue(Value::Object(out)))
                }
            }
            d.deserialize_any(V)
        }
    }
    serde_json::from_str::<UniqueValue>(text).map(|u| u.0)
        .map_err(|e| if e.to_string().contains("DUPLICATE_KEY") { JsonStrictErr::DuplicateKey } else { JsonStrictErr::Syntax })
}

fn io_exc_name(e: &io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::NotFound => "FileNotFoundError",
        io::ErrorKind::PermissionDenied => "PermissionError",
        io::ErrorKind::IsADirectory => "IsADirectoryError",
        io::ErrorKind::NotADirectory => "NotADirectoryError",
        _ => "OSError",
    }
}

fn format_hms_utc(epoch_s: i64) -> String {
    let ts = UtcTimestamp::from_unix_parts(epoch_s, 0)
        .map(UtcTimestamp::format_utc_seconds)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".into());
    ts.split_once('T').map_or_else(|| "00:00:00Z".into(), |(_, hms)| hms.to_string())
}

fn str_field<'a>(v: &'a Value, k: &str) -> Option<&'a str> { v.get(k).and_then(Value::as_str) }

/// Format human-readable lines and verdict matching `proxyaddr.py` `lines(doc, why, config_rows)`.
pub fn render_lines(doc: Option<&Value>, why: Option<&str>, config_rows: Option<&[ConfigRow]>) -> (Vec<String>, &'static str) {
    let Some(Value::Object(map)) = doc else {
        return (vec![format!("proxyaddr UNKNOWN: {}", why.unwrap_or(""))], UNKNOWN);
    };
    let watching = is_truthy(map.get("watching"));
    let touched_len = map.get("touched").and_then(Value::as_array).map_or(0, Vec::len);
    let last = map.get("last").and_then(Value::as_array).cloned().unwrap_or_default();
    let has_failed = last.iter().any(|r| r.get("rows").and_then(Value::as_array).is_some_and(|rows| rows.iter().any(|x| is_truthy(x.get("rc")))));
    let verdict = if has_failed { FAIL } else if !watching || is_truthy(map.get("error")) { UNKNOWN } else { PASS };
    let removals = map.get("removals").and_then(Value::as_i64).unwrap_or(0);
    let mut out = vec![format!(
        "proxyaddr {verdict}: {removals} address removal(s) touched {touched_len} seat(s){}",
        if watching { "" } else { " (the watcher is not running)" }
    )];
    for removal in &last[last.len().saturating_sub(5)..] {
        let at_s = removal.get("at").and_then(Value::as_f64).unwrap_or(0.0).trunc() as i64;
        let (family, addr) = (str_field(removal, "family").unwrap_or("None"), str_field(removal, "address").unwrap_or("None"));
        let seats_list: Vec<&str> = removal.get("seats").and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        let summary = if !seats_list.is_empty() {
            seats_list.join(", ")
        } else {
            str_field(removal, "why").filter(|w| !w.is_empty()).unwrap_or("no seat").to_string()
        };
        out.push(format!("  {} {family} {addr}: {summary}", format_hms_utc(at_s)));
        for row in removal.get("rows").and_then(Value::as_array).into_iter().flatten() {
            let (seat, action) = (str_field(row, "seat").unwrap_or("None"), str_field(row, "action").unwrap_or("None"));
            let suffix = if is_truthy(row.get("rc")) {
                let err = str_field(row, "err").filter(|e| !e.is_empty()).map(String::from)
                    .unwrap_or_else(|| format!("rc {}", row.get("rc").map_or_else(|| "1".into(), Value::to_string)));
                format!(": {err}")
            } else { String::new() };
            out.push(format!("    {seat} {action}{suffix}"));
        }
    }
    if let Some(err) = map.get("error").filter(|v| is_truthy(Some(v))) {
        let err_s = err.as_str().map_or_else(|| err.to_string(), String::from);
        out.push(format!("  watcher error: {err_s}"));
    }
    let opt_s = |v: Option<i64>| v.map_or_else(|| "None".into(), |n| n.to_string());
    for row in config_rows.into_iter().flatten() {
        if let Some(why) = &row.fault {
            out.push(format!("  UNKNOWN: {} {} does not read ({why})", row.seat, row.config));
        } else if !row.bounded {
            out.push(format!(
                "  unbounded: {} idle-conn-timeout={} tls-handshake-timeout-seconds={}",
                row.seat, opt_s(row.idle_conn_timeout_s), opt_s(row.tls_handshake_timeout_s)
            ));
        }
    }
    (out, verdict)
}

fn valid_service_unit(unit: &str) -> bool {
    !unit.is_empty() && !unit.starts_with('-') && unit.ends_with(".service") && !unit.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

/// Real `systemctl --user show -p LoadState -- <unit>` check (bounded at 10 s).
pub fn systemctl_unit_loaded(unit: &str) -> bool {
    if !valid_service_unit(unit) { return false; }
    let mut cmd = Command::new("systemctl");
    cmd.args(["--user", "show", "-p", "LoadState", "--", unit]);
    fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(10))
        .is_ok_and(|out| out.ok() && String::from_utf8_lossy(&out.out).contains("LoadState=loaded"))
}

/// Real `systemctl --user restart -- <unit>` (never clears cooldowns).
pub fn systemctl_restart_unit(unit: &str) -> (i32, String) {
    if !valid_service_unit(unit) {
        let label = if unit.is_empty() { "no unit" } else { unit };
        return (1, format!("not a service unit ({label}): a transient scope has no restart"));
    }
    // Bounded as gen3's `_run` (30 s): the address watcher holds its turn across this act, so a manager that never
    // answers must not hold it forever.
    let mut cmd = Command::new("systemctl");
    cmd.args(["--user", "restart", "--", unit]);
    let out = match fleetd_infra::child::bounded(&mut cmd, None, std::time::Duration::from_secs(30)) {
        Ok(out) if out.finished() => out,
        Ok(_) => return (1, "TimeoutExpired".into()),
        Err(_) => return (1, "OSError".into()),
    };
    let err_full = String::from_utf8_lossy(&out.err);
    let tail: String = err_full.trim().chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
    (out.code().unwrap_or(1), tail)
}

/// CLI entrypoint matching Gen3 `proxyaddr.py` `serve` with injectable unit loader and restarter.
pub fn serve_addr_cli<L, R>(
    args: &[&str],
    fleet_global: &Path,
    settings: &ProxyAddrSettings,
    seats_dir: Option<&Path>,
    caller: Option<&Caller>,
    unit_loaded: L,
    restart_unit: R,
) -> CommandOutput
where
    L: Fn(&str) -> bool,
    R: Fn(&str) -> (i32, String),
{
    if asks_help(args) { return CommandOutput::ok(USAGE, json!({ "usage": USAGE })); }
    let (mut positionals, mut as_json, mut with_configs, mut restart_seat, mut i) = (Vec::new(), false, false, None, 0);
    while i < args.len() {
        match args[i] {
            "--restart" => {
                let Some(&seat) = args.get(i + 1) else {
                    return CommandOutput::err(2, "fleet proxywatch addr: --restart wants one seat", json!({ "error": "missing_seat" }));
                };
                restart_seat = Some(seat);
                i += 2;
            }
            "--json" => { as_json = true; i += 1; }
            "--configs" => { with_configs = true; i += 1; }
            w if w.starts_with('-') => return CommandOutput::err(2, format!("fleet proxywatch addr: unknown flag {w}"), json!({ "error": "unknown_flag", "flag": w })),
            w => { positionals.push(w); i += 1; }
        }
    }
    if !positionals.is_empty() {
        return CommandOutput::err(2, "fleet proxywatch addr: takes no positional words", json!({ "error": "unexpected_positional" }));
    }
    if let Some(seat) = restart_seat {
        if !valid_name(seat) {
            return CommandOutput::err(
                2,
                "fleet proxywatch addr: --restart wants one valid seat name",
                json!({ "error": "invalid_seat", "seat": seat }),
            );
        }
        if !caller.is_some_and(|c| c.name == seat || c.has_capability(MANAGE_CAP)) {
            return CommandOutput::err(2, format!("fleet proxywatch addr: may not act on {seat}: caller holds no {MANAGE_CAP}"), json!({ "error": "unauthorized", "seat": seat }));
        }
        let loaded_unit = settings.units.iter()
            .filter(|t| t.matches("%s").count() == 1 && t.ends_with(".service") && !t.starts_with('-'))
            .map(|t| t.replacen("%s", seat, 1))
            .find(|c| valid_service_unit(c) && unit_loaded(c));
        let Some(unit) = loaded_unit else {
            let candidates: Vec<String> = settings.units.iter().filter(|t| t.contains("%s")).map(|t| t.replacen("%s", seat, 1)).collect();
            let listed = if candidates.is_empty() { "no unit template".into() } else { candidates.join(", ") };
            return CommandOutput::err(1, format!("fleet proxywatch addr: {seat} has no unit-backed proxy ({listed}); nothing restarted"), json!({ "error": "no_unit", "seat": seat }));
        };
        let (rc, err) = restart_unit(&unit);
        if rc != 0 {
            return CommandOutput::err(1, format!("fleet proxywatch addr: restarting {unit} failed: {err}"), json!({ "error": "restart_failed", "unit": unit, "rc": rc, "detail": err }));
        }
        return CommandOutput::ok(format!("fleet proxywatch addr: restarted {unit}"), json!({ "unit": unit, "restarted": true }));
    }
    let (doc, why) = read_state(fleet_global);
    let config_rows = if with_configs { seats_dir.map(|dir| scan_configs(dir, settings)) } else { None };
    let (lines, verdict) = render_lines(doc.as_ref(), why.as_deref(), config_rows.as_deref());
    let payload = json!({ "verdict": verdict, "state": doc, "configs": config_rows });
    let stdout = if as_json { serde_json::to_string(&payload).unwrap_or_default() } else { lines.join("\n") };
    CommandOutput { rc: verdict_rc(verdict), stdout, stderr: String::new(), payload }
}

/// Convenience helper for `<fleet_global>/seats` default seats directory.
pub fn default_seats_dir(fleet_global: &Path) -> PathBuf { fleet_global.join("seats") }
