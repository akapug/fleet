//! `fleet burn`: each quota pool's pace and each family's burn flag, read from the records the pace producer and the
//! posting pass keep (gen3 fleetd/burnverbs.py, fleetd/burnread.py, fleetd/burnroster.py; carried forward from gen3's own
//! Rust port, rust/crates/fleetd-bin/src/cli_burn.rs at 4e1f0c5, whose output is gen3's line for line).
//!
//! ```text
//! fleet burn [--json] [--fleet]       the pools, the lane plan, every family's flag, its accounts, the paces and the seats
//! fleet burn why <family> [--json]    one family's flag, its axes and why
//! fleet burn runway [--json] [--window <hours>]   the codex pool line and the per-account codex pace
//! fleet burn horizon                  the owner's Claude pool horizon
//! fleet burn roster [--json] [--offer]            the capacity roster: which seats can take work, which are walled
//! fleet burn certify <seat> --until <iso|duration> [evidence...] | --revoke [note...]
//! ```
//!
//! SOURCES, each read once per call beneath the state root's `.state/` (gen3 `<fleet global>/.state`), none re-measured:
//! - `even-pace.json` (setting `evenpace.snapshot_name`): the common capacity record, every pool's pace and forecast
//!   (`read.rs`, gen3 burnread.cached/line). Its rows past their own transitions read UNKNOWN alone.
//! - `burn-flags.json`: the posting pass's fold of every family's flag (`flags.rs`, gen3 burnread.cached_flags/compose).
//! - `codex-runway.json`, `codex-pool-budget.json`, `claude-pace5h.json`, `pace-horizon.json`,
//!   `capacity-roster.json`, the freeze records (`proxy.freeze_record_dir`): `runway.rs`, `lines.rs`.
//! - `orcaread.record_name`: if the Codex runway valuation is absent or stale, the text report counts fresh,
//!   identity-bound passive quota observations, not evidence of which logins are routed to the pool or what it can take.
//! - the native usage history (`capacity.native_history`, a growing JSONL file): folded by byte cursor in the resident
//!   (`NativeFold`, gen3 burnfold.py), so a call reads only the bytes appended since the last one, never the whole file.
//! - `burn-certifications.json` beneath the state root: the longtail certifications `certify` writes (`roster.rs`).
//!
//! A record past its bound, absent or malformed is UNKNOWN or NOT MEASURED with its reason, never a guess.
//!
//! Retired, as gen3's front retired them: `spend`, `declare`, `reset-seen`, `certify-local`, `calibrate` and `horizon
//! anthropic <instant>|--clear` (gen3 routes.json `retired`, the burn port's "not in fleet 0.1 yet" rows, which gen3's client
//! answered natively as `<spelling>: retired; <successor>`, exit 2, client/cmd/fleet/route.go `retiredAnswer`); they answer
//! the same line here, and nothing runs.
//! The homed own-cred note (gen3 `homed_config`) reads the caller's environment, which this front does not carry: as in
//! gen3 when that environment did not read, no note is printed.

mod accounts;
mod flags;
mod lines;
mod read;
mod roster;
mod runway;

use accounts::*;
use flags::*;
use lines::*;
use read::*;
use runway::*;

use crate::settings::Settings;
use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::ledger_resume::LedgerCursor;
use fleetd_infra::pyjson::PyJson as Py;
use fleetd_infra::text::repr as py_repr;
use fleetd_infra::time::{age_dh, age_m_dh, span_hours, Zone};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// burnverbs.py `USAGE`.
const USAGE: &str = concat!(
    "usage: fleet burn [--json] [--fleet] | burn why <family> [--json] | burn runway [--json] [--window <hours>] | burn horizon | burn roster [--json] [--offer] | burn certify <seat> --until <iso|duration> [evidence...] | burn certify <seat> --revoke [note...]\n",
    "       spend, declare, reset-seen, certify-local, calibrate and horizon anthropic <instant>|--clear run on the old release",
);
const HORIZON_USAGE: &str = "fleet burn horizon [anthropic <utc-iso> [--max-rate PCT] [reason...] | anthropic --clear]";
const SUBS: [&str; 11] = [
    "why", "declare", "runway", "certify-local", "calibrate", "horizon", "spend", "roster", "certify", "pace", "reset-seen",
];
const PACE: &str = "the bare `fleet burn` prints every pool's line and its per-account table, this seat's pool among them";
/// gen3 routes.json `retired`: the burn spellings its front answered by name and ran nothing for, with their one successor.
const RETIRED: [&str; 5] = ["spend", "declare", "reset-seen", "certify-local", "calibrate"];
const RETIRED_SUCCESSOR: &str = "no known successor in this release; legacy behavior remains unavailable";
const NATIVE_FAMILY: &str = "anthropic";
const CODEX_FAMILY: &str = "codex";
const ADAPTER_FAMILIES: [&str; 5] = ["anthropic", "codex", "devin", "kimi", "antigravity"];
const RESET_WINDOWS: [&str; 5] = ["5h", "daily", "weekly", "monthly", "prepaid"];
const CODEX_WINDOW_H: f64 = 6.0;
const CALIBRATE_MIN_N: i64 = 8;
const FOLD_VERSION: i64 = 1;
const CACHE_VERSION: i64 = 5;
const HOUR: f64 = 3600.0;

/// The bound one read of a record is held to (setting `burn.record_max_bytes`), set from the settings at each call.
static RECORD_MAX_BYTES: AtomicU64 = AtomicU64::new(16 << 20);

/// The verb's answer before it becomes the duty's `CliAnswer`.
struct Answer {
    lines: Vec<String>,
    notes: Vec<String>,
    rc: i32,
}

enum Read {
    Answer(Answer),
    /// A spelling gen3's routes.json retired: its retired line, and nothing ran.
    Retired(String),
}

impl Read {
    fn into_cli(self) -> CliAnswer {
        match self {
            Read::Answer(a) => CliAnswer { lines: a.lines, notes: a.notes, rc: a.rc },
            Read::Retired(spelling) => CliAnswer::refuse(2, format!("{spelling}: retired; {RETIRED_SUCCESSOR}")),
        }
    }
}

fn s(text: &str) -> Py {
    Py::Str(text.to_owned())
}

fn key(text: &str) -> String {
    text.to_owned()
}

fn py_dict(pairs: Vec<(&str, Py)>) -> Py {
    Py::Object(pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
}

fn py_int(n: i64) -> Py {
    Py::Int(n.to_string())
}

fn py_num(v: Option<&Py>) -> Option<f64> {
    match v {
        Some(Py::Int(n)) => n.parse::<f64>().ok().filter(|v| v.is_finite()),
        Some(Py::Float(n)) if n.is_finite() => Some(*n),
        _ => None,
    }
}

fn py_str(v: Option<&Py>) -> Option<String> {
    match v {
        Some(Py::Str(text)) => Some(text.clone()),
        _ => None,
    }
}

/// `d[name] = value` on an object's pairs: in place when the key is there, else at the end.
fn set_field(pairs: &mut Vec<(String, Py)>, name: &str, value: Py) {
    let k = key(name);
    if let Some(slot) = pairs.iter_mut().find(|(existing, _)| *existing == k) {
        slot.1 = value;
    } else {
        pairs.push((k, value));
    }
}

/// Python truthiness of a record's value (gen3 seatread::truthy): fleetd-infra's one copy.
use fleetd_infra::pyjson::truthy_opt as truthy;

/// `json.loads`, Err where Python raises.
fn py_loads(text: &str) -> Result<Py, ()> {
    fleetd_infra::pyjson::loads(text).ok_or(())
}

/// A value with every object's keys sorted, as `json.dumps(sort_keys=True)` writes it.
fn sorted(v: &Py) -> Py {
    match v {
        Py::Object(pairs) => {
            let mut out: Vec<(String, Py)> = pairs.iter().map(|(k, v)| (k.clone(), sorted(v))).collect();
            out.sort_by(|a, b| a.0.cmp(&b.0));
            Py::Object(out)
        }
        Py::Array(items) => Py::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// `json.dumps(v, indent=1, sort_keys=True)`.
fn dumps_sorted(v: &Py) -> String {
    fleetd_infra::pyjson::dumps_indented(&sorted(v), 1)
}

// `pk.parse_ts_epoch`: a date, `YYYY-MM-DDTHH:MM[:SS]`, optional `Z`, ISO `T24:00`; anything else None.
use fleetd_infra::time::parse_ts_epoch as parse_pk_ts_epoch;

/// A record's text, read no-follow under the record bound; an absent file is `NotFound`.
fn read_text(path: impl AsRef<Path>) -> std::io::Result<String> {
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path.as_ref(), RECORD_MAX_BYTES.load(Ordering::Relaxed), false)?;
    String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn read_state_json(state_dir: &Path, name: &str) -> Option<Py> {
    #[cfg(test)]
    tests::STATE_READS.with(|reads| reads.borrow_mut().push(name.to_owned()));
    // fail-open-allow: gen3 pk.open_regular + json.load: an absent, unreadable or malformed record is no record
    let text = read_text(state_dir.join(name)).ok()?;
    py_loads(&text).ok()
}

/// `~/x` beneath the fleet user's home, made real where it resolves.
fn expand_tilde(spelled: &str) -> PathBuf {
    let path = crate::meters::expand(spelled);
    std::fs::canonicalize(&path).unwrap_or(path)
}

/// `burnread.py _span(text)` for systemd cadence strings like `5min`, `1h 30min`, `300s`.
fn parse_span(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    let mut total = 0.0;
    let mut count = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let num_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        if i == num_start {
            return None;
        }
        let val: f64 = trimmed[num_start..i].parse().ok()?;
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let mult = match &trimmed[unit_start..i] {
            "y" => 31557600.0,
            "month" => 2629800.0,
            "w" => 604800.0,
            "d" => 86400.0,
            "h" => 3600.0,
            "min" => 60.0,
            "s" => 1.0,
            "ms" => 1e-3,
            "us" => 1e-6,
            _ => return None,
        };
        total += val * mult;
        count += 1;
    }
    if count > 0 && total.is_finite() { Some(total) } else { None }
}

/// The settings one call reads, each a named default in crate::settings (gen3 fleetd/defaults.d).
struct BurnCfg {
    max_age_s: i64,
    snapshot_name: String,
    freeze_record_dir: String,
    cgroup_root: String,
    overdue_grace_s: f64,
    bonus_tokens_per_credit: f64,
    clock_zone: Zone,
    dry_window: String,
    baseline_capacity_weight: f64,
    account_classes: Vec<String>,
    wall_min_hours: f64,
    republish_lag_s: f64,
    walled_until_max_s: f64,
    freeze_on_wall: bool,
    codex_pacing_exemption_until: Option<String>,
    native_history: String,
    claude_homes: String,
}

fn setting_str(s: &Settings, name: &str) -> Option<String> {
    s.get(name).as_str().map(str::to_owned)
}

fn setting_f64(s: &Settings, name: &str) -> Option<f64> {
    s.get(name).as_f64().filter(|n| n.is_finite())
}

fn setting_bool(s: &Settings, name: &str) -> Option<bool> {
    s.get(name).as_bool()
}

fn setting_strings(s: &Settings, name: &str) -> Option<Vec<String>> {
    match s.get(name) {
        Value::Array(items) => Some(items.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
        _ => None,
    }
}

impl BurnCfg {
    /// The settings this verb reads, or the first key that does not read as its type.
    fn load(settings: &Settings) -> Result<Self, String> {
        let need = |v: Option<String>, k: &str| v.ok_or_else(|| format!("setting {k} does not read"));
        let num = |k: &str| setting_f64(settings, k).ok_or_else(|| format!("setting {k} does not read"));
        let flag = |k: &str| setting_bool(settings, k).ok_or_else(|| format!("setting {k} does not read"));
        let pass_unit = need(setting_str(settings, "burn.pass_unit"), "burn.pass_unit")?;
        let cadence = setting_strings(settings, "timerhealth.cadence").unwrap_or_default();
        let interval_s = num("proxywatch.interval_s")? as i64;
        let margin_s = num("proxywatch.cache_fresh_margin_s")? as i64;
        let mut period_s = interval_s;
        for word in &cadence {
            if let Some((raw_stem, raw_span)) = word.split_once('=') {
                let stem = raw_stem.trim().strip_suffix(".timer").unwrap_or(raw_stem.trim());
                if stem == pass_unit {
                    if let Some(got) = parse_span(raw_span) {
                        if got > 0.0 {
                            period_s = got as i64;
                            break;
                        }
                    }
                }
            }
        }
        let raw_bonus = num("codexpace.bonus_tokens_per_credit")?;
        let republish_lag_s = match (setting_f64(settings, "evenpace.refresh_slack_s"), setting_f64(settings, "paceloop.poll_s")) {
            (Some(a), Some(b)) => (a + b).max(0.0),
            _ => 0.0,
        };
        let zone_name = setting_str(settings, "clock.zone").unwrap_or_else(|| "UTC".to_owned());
        let zone_dir = setting_str(settings, "clock.zoneinfo_dir").unwrap_or_default();
        let clock_zone = Zone::load(Path::new(&zone_dir), &zone_name).unwrap_or_else(|_| Zone::utc());
        Ok(Self {
            max_age_s: period_s.saturating_mul(2).saturating_add(margin_s),
            snapshot_name: need(setting_str(settings, "evenpace.snapshot_name"), "evenpace.snapshot_name")?,
            freeze_record_dir: need(setting_str(settings, "proxy.freeze_record_dir"), "proxy.freeze_record_dir")?,
            cgroup_root: need(setting_str(settings, "seat_availability.cgroup_root"), "seat_availability.cgroup_root")?,
            overdue_grace_s: num("seat_availability.overdue_grace_s")?,
            bonus_tokens_per_credit: if raw_bonus > 0.0 { raw_bonus } else { 0.0 },
            clock_zone,
            dry_window: need(setting_str(settings, "poolfold.dry_window"), "poolfold.dry_window")?,
            baseline_capacity_weight: num("claudepace.baseline_capacity_weight")?,
            account_classes: setting_strings(settings, "capacity_pool.account_classes")
                .ok_or("setting capacity_pool.account_classes does not read")?,
            wall_min_hours: num("capacity_pool.wall_min_hours")?,
            republish_lag_s,
            walled_until_max_s: num("burnflags.walled_until_max_s")?,
            freeze_on_wall: flag("proxy.freeze_on_wall")?,
            codex_pacing_exemption_until: setting_str(settings, "seat.codex_pacing_exemption_until"),
            native_history: need(setting_str(settings, "capacity.native_history"), "capacity.native_history")?,
            claude_homes: need(setting_str(settings, "quota.claude_homes"), "quota.claude_homes")?,
        })
    }

    fn pool_policy(&self) -> Py {
        let wall_min = if self.wall_min_hours.fract() == 0.0 && self.wall_min_hours.abs() < 1e15 {
            py_int(self.wall_min_hours as i64)
        } else {
            Py::Float(self.wall_min_hours)
        };
        py_dict(vec![
            ("v", py_int(1)),
            ("account_classes", Py::Array(self.account_classes.iter().map(|c| s(c)).collect())),
            ("wall_min_hours", wall_min),
        ])
    }
}

/// days since 1970-01-01 -> (year, month 1..12, day 1..31), fleetd_infra::time's calendar.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let (y, m, d) = fleetd_infra::time::civil_from_days(z);
    (y, m as u32, d as u32)
}

fn weekday_abbr(days_since_epoch: i64) -> &'static str {
    // 1970-01-01 was Thursday (index 4 where Sun=0).
    const NAMES: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let idx = (days_since_epoch + 4).rem_euclid(7) as usize;
    NAMES[idx]
}

fn split_epoch(epoch_s: i64) -> (i64, i64, u32, u32, u32, u32, u32) {
    let days = epoch_s.div_euclid(86400);
    let rem = epoch_s.rem_euclid(86400) as u32;
    let (y, m, d) = civil_from_days(days);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    (days, y, m, d, hh, mm, ss)
}

fn fmt_utc_ymd_hm(at: f64) -> String {
    let (_, y, m, d, hh, mm, _) = split_epoch(at.floor() as i64);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}Z")
}

fn fmt_utc_day(at: Option<f64>) -> String {
    let Some(at) = at else {
        return "?".to_string();
    };
    let (days, _, _, _, hh, mm, _) = split_epoch(at.floor() as i64);
    format!("{} {hh:02}:{mm:02}Z", weekday_abbr(days))
}

fn fmt_utc_hm(at: Option<f64>) -> String {
    let Some(at) = at else {
        return "?".to_string();
    };
    let (_, _, _, _, hh, mm, _) = split_epoch(at.floor() as i64);
    format!("{hh:02}:{mm:02}Z")
}

use fleetd_infra::time::epoch_ts_f64 as fmt_epoch_ts;

/// An epoch on the owner's clock: '07:12 PDT' on the owner's today, else 'Wed 10-14 21:59 PDT' (gen3 pk.owner_clock).
fn owner_clock(zone: &Zone, at: f64, now: f64) -> String {
    let at_s = at.floor() as i64;
    let now_s = now.floor() as i64;
    let abbr_at = zone.abbr_at(at_s);
    let (days_at, _, m_at, d_at, hh_at, mm_at, _) = split_epoch(at_s + zone.offset_at(at_s));
    let (days_now, _, _, _, _, _, _) = split_epoch(now_s + zone.offset_at(now_s));
    if days_at == days_now {
        format!("{hh_at:02}:{mm_at:02} {abbr_at}")
    } else {
        format!("{} {m_at:02}-{d_at:02} {hh_at:02}:{mm_at:02} {abbr_at}", weekday_abbr(days_at))
    }
}

fn fmt_local(zone: &Zone, at: Option<f64>) -> String {
    let Some(at) = at else {
        return "unknown".to_string();
    };
    let at_s = at.floor() as i64;
    let abbr = zone.abbr_at(at_s);
    let (days, _, m, d, hh, mm, _) = split_epoch(at_s + zone.offset_at(at_s));
    format!("{} {m:02}-{d:02} {hh:02}:{mm:02} {abbr}", weekday_abbr(days))
}


pub(crate) fn fmt_hours(h: Option<f64>) -> String {
    match h {
        None => "?".to_string(),
        Some(v) if v < 10.0 => format!("{v:.1}h"),
        Some(v) => format!("{v:.0}h"),
    }
}

fn fmt_tokens(n: Option<f64>) -> String {
    match n {
        None => "?".to_string(),
        Some(v) if v >= 1e9 => format!("{:.1}B", v / 1e9),
        Some(v) if v >= 1e6 => format!("{:.0}M", v / 1e6),
        Some(v) => format!("{:.0}k", v / 1e3),
    }
}

fn fmt_when(at: Option<f64>, now: f64) -> String {
    let Some(at) = at.filter(|v| *v != 0.0) else {
        return "unknown when".to_string();
    };
    let secs = at - now;
    if secs <= 0.0 {
        return "now".to_string();
    }
    if secs < 3600.0 {
        return format!("in {}m", (secs / 60.0).floor() as i64);
    }
    if secs < 86400.0 {
        return format!("in {:.1}h", secs / 3600.0);
    }
    let total = secs.floor() as i64;
    format!("in {}d {:02}h", total / 86400, (total % 86400) / 3600)
}

fn fmt_ago(secs: Option<i64>) -> String {
    let Some(secs) = secs else {
        return "at an unknown time".to_string();
    };
    if secs < 90 {
        return "just now".to_string();
    }
    if secs < 5400 {
        return format!("{}m ago", secs / 60);
    }
    if secs < 2 * 86400 {
        return format!("{}h ago", ((secs as f64) / 3600.0).round() as i64);
    }
    format!("{}d ago", secs / 86400)
}


fn fmt_g(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}


/// The native usage history's fold (gen3 fleetd/burnfold.py): each account's freshest `anthropic` row by `probed_at`, and
/// each read home's newest identity. Held by the duty across calls; a call folds only the bytes appended since the last.
#[derive(Default)]
pub struct NativeFold {
    path: PathBuf,
    slot: Option<(LedgerCursor, NativeState)>,
}

#[derive(Default)]
struct NativeState {
    /// {account label: the freshest row}
    best: BTreeMap<String, Py>,
    /// {home realpath: (newest probed_at epoch, the address it answered as, or None)}
    homes: BTreeMap<String, (f64, Option<String>)>,
    /// {read_home as spelled: its realpath}, so a home is resolved once, not once per row.
    real: BTreeMap<String, String>,
}

impl NativeState {
    /// gen3 burnfold._apply: one history line.
    fn apply(&mut self, line: &str) {
        let Ok(row @ Py::Object(_)) = py_loads(line.trim()) else {
            return;
        };
        if py_str(row.get("provider")).as_deref() != Some(NATIVE_FAMILY) {
            return;
        }
        let Some(acct) = py_str(row.get("account")).filter(|v| !v.is_empty()) else {
            return;
        };
        let probed = py_str(row.get("probed_at")).unwrap_or_default();
        let at = parse_pk_ts_epoch(&probed);
        let read_home = py_str(row.get("read_home")).filter(|v| !v.is_empty());
        let answer = py_str(row.get("answers_as")).filter(|a| a.contains('@')).map(|a| a.trim().to_lowercase());
        let newer = self.best.get(&acct).is_none_or(|held| probed > py_str(held.get("probed_at")).unwrap_or_default());
        if newer {
            self.best.insert(acct, row);
        }
        let (Some(path), Some(at)) = (read_home, at) else {
            return;
        };
        let real = self
            .real
            .entry(path.clone())
            .or_insert_with(|| std::fs::canonicalize(&path).map_or(path, |p| p.display().to_string()))
            .clone();
        match self.homes.get(&real) {
            Some((prev, prev_answer)) if at == *prev && answer != *prev_answer => {
                self.homes.insert(real, (at, None));
            }
            Some((prev, _)) if at <= *prev => {}
            _ => {
                self.homes.insert(real, (at, answer));
            }
        }
    }
}

impl NativeFold {
    /// Fold what was appended to `path` since the last call (the whole file on the first call, or after the file was
    /// replaced); Err names why it did not read.
    fn read(&mut self, path: &Path) -> Result<&NativeState, String> {
        if self.path != path {
            *self = NativeFold { path: path.to_path_buf(), slot: None };
        }
        fleetd_infra::ledger_resume::fold(path, &mut self.slot, NativeState::default, |state, _at, line| state.apply(line))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        self.slot.as_ref().map(|(_, state)| state).ok_or_else(|| format!("{}: no fold", path.display()))
    }
}

/// `fleet burn ...` for the duty: `words` are the verb's words after `burn`.
pub fn serve(call: &Verb, args: &[String], fold: &Mutex<NativeFold>) -> CliAnswer {
    serve_read(call, args, fold).into_cli()
}

fn serve_read(call: &Verb, args: &[String], fold: &Mutex<NativeFold>) -> Read {
    let sub = args.first().filter(|a| !a.starts_with('-')).map(String::as_str);
    let help = |a: &String| a == "-h" || a == "--help";
    let known = sub.is_some_and(|s| SUBS.contains(&s));
    if (sub.is_none() && args.iter().any(help)) || (known && args.get(1).is_some_and(help)) {
        return Read::Answer(Answer { lines: USAGE.split('\n').map(String::from).collect(), notes: Vec::new(), rc: 0 });
    }
    let now = call.now;
    if let Some(sub) = sub {
        if !known {
            return refuse(&format!("fleet burn: unknown subcommand {}\n{USAGE}", py_repr(sub)));
        }
        if sub == "pace" {
            return refuse(&format!("fleet burn pace is folded into one spelling: {PACE}"));
        }
        if sub == "horizon" && args.len() > 1 && (args[1] != NATIVE_FAMILY || args.len() < 3) {
            return refuse(&format!(
                "fleet burn horizon: only {NATIVE_FAMILY} has a pool horizon (codex paces to its next Pro reset: `fleet burn runway`)\nusage: {HORIZON_USAGE}"
            ));
        }
        if RETIRED.contains(&sub) {
            return Read::Retired(format!("fleet burn {sub}"));
        }
        if sub == "horizon" && args.len() > 1 {
            return Read::Retired(format!("fleet burn horizon {NATIVE_FAMILY}"));
        }
    }
    let settings = match Settings::load(call.state_root) {
        Ok(s) => s,
        Err(why) => return Read::Answer(Answer { lines: Vec::new(), notes: vec![format!("fleet burn: UNKNOWN: {why}")], rc: 1 }),
    };
    if let Some(max) = settings.number("burn.record_max_bytes").filter(|n| *n >= 1.0) {
        RECORD_MAX_BYTES.store(max as u64, Ordering::Relaxed);
    }
    let cfg = BurnCfg::load(&settings);
    let state_dir = call.state_root.join(".state");
    if sub == Some("certify") {
        return roster::serve_certify(call, &args[1..], now);
    }
    if sub == Some("roster") {
        return roster::serve_roster(call, &settings, &state_dir, cfg.as_ref().ok(), &args[1..], now);
    }
    let cfg = match cfg {
        Ok(c) => c,
        Err(why) => return Read::Answer(Answer { lines: Vec::new(), notes: vec![format!("fleet burn: UNKNOWN: {why}")], rc: 1 }),
    };
    if sub == Some("horizon") {
        return serve_horizon(&state_dir, now);
    }
    if sub == Some("runway") {
        return serve_runway(call.state_root, &state_dir, &cfg, &args[1..], now);
    }
    let notes = Vec::new();
    let as_json = args.iter().any(|a| a == "--json");
    let rest: Vec<&String> = args.iter().filter(|a| *a != "--json" && *a != "--fleet").collect();
    // Each producer may replace its file mid-call; use one generation of each record per answer.
    let raw_flags = read_state_json(&state_dir, "burn-flags.json");
    let pace_cache = std::cell::OnceCell::new();
    let pace = || pace_cache.get_or_init(|| pools_doc(&state_dir, &cfg, now));
    let (snap, age) = cached_flags_snap(raw_flags.as_ref(), &cfg, &pace, now);

    if sub == Some("why") {
        if rest.len() != 2 {
            return refuse(USAGE);
        }
        let family = rest[1];
        let known_fams = known_families(raw_flags.as_ref());
        if !known_fams.iter().any(|k| k == family) {
            return refuse(&format!("fleet burn why: unknown family {} (known: {})", py_repr(family), known_fams.join(", ")));
        }
        let flag = snap.as_ref().and_then(|s| s.get("families")).and_then(|f| f.get(family));
        let rc = if flag.is_some() { 0 } else { 3 };
        let lines = if as_json {
            dumps_sorted(&flag.cloned().unwrap_or(Py::Null)).lines().map(String::from).collect()
        } else {
            render_why(&cfg, flag, now)
        };
        return Read::Answer(Answer { lines, notes, rc });
    }

    let resets = resets_doc(&state_dir, &cfg, now);
    let head = burn_head(pace(), now);
    let rc = if snap.is_some() { 0 } else { 3 };
    if as_json {
        let mut pairs = match snap {
            Some(Py::Object(p)) => p,
            _ => Vec::new(),
        };
        pairs.push((key("even_pace"), Py::Array(head.into_iter().map(|l| s(&l)).collect())));
        if matches!(resets.get("families"), Some(Py::Object(f)) if !f.is_empty()) {
            pairs.push((key("resets"), resets));
        }
        let text = dumps_sorted(&Py::Object(pairs));
        return Read::Answer(Answer { lines: text.lines().map(String::from).collect(), notes, rc });
    }

    let mut lines = head;
    let (blocks, names) = {
        let mut held = fold.lock().unwrap_or_else(|p| p.into_inner());
        let path = expand_tilde(&cfg.native_history);
        account_blocks(call.state_root, &state_dir, &cfg, held.read(&path), now)
    };
    let unread_why = || snapshot_why(&state_dir, raw_flags.as_ref(), &cfg, now);
    lines.extend(render_flags(unread_why, &cfg, snap.as_ref(), &blocks, &names, now));
    lines.extend(reset_lines(&resets));
    lines.extend(freeze_lines(&state_dir, &cfg, now));
    if let (Some(_), Some(age_s)) = (&snap, age) {
        lines.push(format!("  reading age {}s (bound {}s)", age_s as i64, cfg.max_age_s));
    }
    lines.push(codex_burn_line(call.state_root, &state_dir, &cfg, &settings, pace(), now));
    lines.extend(claude_lines(&state_dir, &cfg, pace(), now));
    lines.extend(roster_lines(&state_dir, now));
    Read::Answer(Answer { lines, notes, rc })
}

fn refuse(text: &str) -> Read {
    Read::Answer(Answer { lines: Vec::new(), notes: text.split('\n').map(String::from).collect(), rc: 2 })
}


#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("burn-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    thread_local! {
        pub(super) static STATE_READS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    #[test]
    fn one_posting_generation_per_burn_answer() {
        let root = temp_dir("posting-generation");
        let state = root.join(".state");
        std::fs::create_dir(&state).unwrap();
        let now = 1_800_000_000.0;
        let flag = |marker: &str| serde_json::json!({
            "fold_version": 1, "ts": now - 1.0, "marker": marker,
            "families": {"anthropic": {"colour": "GREY", "pool_pace": {}}}
        });
        let flags_path = state.join("burn-flags.json");
        std::fs::write(root.join("settings.json"), serde_json::json!({
            "capacity.native_history": root.join("no-native-history.jsonl"),
            "evenpace.snapshot_name": "fixture-pace.json",
        }).to_string()).unwrap();
        std::fs::write(state.join("fixture-pace.json"), "{}").unwrap();
        std::fs::write(state.join("claude-pace5h.json"), serde_json::json!({
            "v": 1, "ts": now - 1.0, "accounts": {},
        }).to_string()).unwrap();
        let sources = crate::board::Sources::default();
        let call = Verb {
            state_root: &root, caller: Default::default(), stdin: None, now,
            sources: &sources, deadline: None,
        };
        let fold = Mutex::new(NativeFold::default());
        let run = |args: &[&str], expected_rc, expected_pace_reads| {
            STATE_READS.with(|reads| reads.borrow_mut().clear());
            let args = args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            let answer = serve(&call, &args, &fold);
            assert_eq!(answer.rc, expected_rc, "{:?}", answer.notes);
            let counts = STATE_READS.with(|reads| {
                let reads = reads.borrow();
                (reads.iter().filter(|s| *s == "burn-flags.json").count(),
                 reads.iter().filter(|s| *s == "fixture-pace.json").count())
            });
            assert_eq!(counts, (1, expected_pace_reads), "flags and common pace reads for {args:?}");
            answer.lines.join("\n")
        };
        std::fs::write(&flags_path, flag("first").to_string()).unwrap();
        let first = run(&["--json"], 0, 1);
        assert_eq!(serde_json::from_str::<Value>(&first).unwrap()["marker"], "first");
        let replacement = state.join("next.json");
        std::fs::write(&replacement, flag("next").to_string()).unwrap();
        std::fs::rename(&replacement, &flags_path).unwrap();
        let next = run(&["--json"], 0, 1);
        assert_eq!(serde_json::from_str::<Value>(&next).unwrap()["marker"], "next");
        run(&["why", "anthropic", "--json"], 0, 1);
        assert!(run(&[], 0, 1).contains("claude pool pace:"));
        std::fs::remove_file(&flags_path).unwrap();
        assert_eq!(run(&["why", "anthropic", "--json"], 3, 0), "null");
        assert!(run(&[], 3, 1).contains("no burn-flags.json under"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn span_parser_handles_systemd_durations() {
        assert_eq!(parse_span("5min"), Some(300.0));
        assert_eq!(parse_span("1h 30min"), Some(5400.0));
        assert_eq!(parse_span("45s"), Some(45.0));
        assert_eq!(parse_span("bogus"), None);
    }

    #[test]
    fn horizon_handles_absent_future_expired_and_malformed() {
        let tmp = temp_dir("horizon");
        let now = 1_800_000_000.0;
        let answer = |r: Read| match r {
            Read::Answer(a) => a,
            Read::Retired(what) => panic!("expected an answer, got retired {what}"),
        };
        let a = answer(serve_horizon(&tmp, now));
        assert_eq!(a.rc, 0);
        assert!(a.lines[0].contains("has no owner horizon"), "{:?}", a.lines);
        let doc = serde_json::json!({"anthropic": {"at": now + 7200.0, "by": "owner", "why": "sprint", "max_pct_per_hour": 2.5}});
        std::fs::write(tmp.join("pace-horizon.json"), doc.to_string()).unwrap();
        let a = answer(serve_horizon(&tmp, now));
        assert_eq!(a.rc, 0);
        assert!(a.lines[0].contains("lasts until") && a.lines[0].contains("pace target 2.5%/h"), "{:?}", a.lines);
        std::fs::write(tmp.join("pace-horizon.json"), serde_json::json!({"anthropic": {"at": now - 60.0}}).to_string()).unwrap();
        let a = answer(serve_horizon(&tmp, now));
        assert_eq!(a.rc, 3);
        assert!(a.lines[0].contains("expired"), "{:?}", a.lines);
        std::fs::write(tmp.join("pace-horizon.json"), "{bad").unwrap();
        let a = answer(serve_horizon(&tmp, now));
        assert_eq!(a.rc, 3);
        assert!(a.lines[0].contains("unreadable/malformed"), "{:?}", a.lines);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn instants_and_account_handles_read_as_gen3_reads_them() {
        let now = 1_800_000_000.0;
        assert!(roster::parse_until_instant("2h", now).is_ok());
        assert!(roster::parse_until_instant("0s", now).is_err());
        assert!(roster::parse_until_instant("48h", now).is_err());
        assert!(roster::parse_until_instant("bogus", now).is_err());
        // pk.parse_ts_epoch: T24:00 is the end of the day; anything but its shapes is None.
        assert_eq!(parse_pk_ts_epoch("2026-12-02T24:00"), Some(1_796_256_000.0));
        assert_eq!(parse_pk_ts_epoch("2026-12-02T24:00:00Z"), Some(1_796_256_000.0));
        assert_eq!(parse_pk_ts_epoch("2026-12-02 12:00:00"), None);
        assert_eq!(parse_pk_ts_epoch("2026-12-02T12:00:00.5Z"), None);
        assert_eq!(parse_pk_ts_epoch("2026-12-02T12:00:00+05:30"), None);
        assert_eq!(parse_pk_ts_epoch("1800000000"), None);
        let k = account_key("Alpha@Example.com").unwrap();
        let mut names = BTreeMap::new();
        names.insert(k.clone(), "alpha@example.com".to_string());
        assert_eq!(substitute_acct_keys(&format!("{k} at 50%"), &names), "alpha@example.com at 50%");
        assert!(truthy(Some(&py_int(2))) && !truthy(Some(&py_int(0))) && !truthy(Some(&Py::Array(Vec::new()))) && !truthy(None));
    }

    /// The resident's fold reads only what was appended since its last call, and folds again from byte 0 when the
    /// history is replaced (gen3 burnfold.py; fleetd_infra::ledger_resume::fold).
    #[test]
    fn the_native_fold_reads_appended_bytes_and_refolds_a_replaced_file() {
        let tmp = temp_dir("fold");
        let path = tmp.join("native-usage-history.jsonl");
        let row = |acct: &str, at: &str| serde_json::json!({"provider": "anthropic", "account": acct, "probed_at": at, "status": "allowed"}).to_string();
        std::fs::write(&path, format!("{}\n{}\n", row("a", "2026-12-07T01:00:00Z"), row("b", "2026-12-07T01:00:00Z"))).unwrap();
        let mut fold = NativeFold::default();
        let probed = |f: &mut NativeFold, acct: &str| {
            f.read(&path).unwrap().best.get(acct).and_then(|r| py_str(r.get("probed_at")))
        };
        assert_eq!(probed(&mut fold, "a").as_deref(), Some("2026-12-07T01:00:00Z"));
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{}", row("a", "2026-12-07T02:00:00Z")).unwrap();
        writeln!(f, "{}", row("a", "2026-12-07T00:30:00Z")).unwrap();
        drop(f);
        assert_eq!(probed(&mut fold, "a").as_deref(), Some("2026-12-07T02:00:00Z"), "the newer appended row wins, an older one does not");
        // Replaced by a shorter file: folded again from byte 0, so b is gone.
        let tmp_path = tmp.join("next.jsonl");
        std::fs::write(&tmp_path, format!("{}\n", row("a", "2026-12-07T03:00:00Z"))).unwrap();
        std::fs::rename(&tmp_path, &path).unwrap();
        assert_eq!(probed(&mut fold, "a").as_deref(), Some("2026-12-07T03:00:00Z"));
        assert!(!fold.read(&path).unwrap().best.contains_key("b"), "a replaced history is folded afresh");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wave3_parse_span_rejects_overflow_and_burncfg_avoids_i64_overflow() {
        let huge = format!("{}s", "9".repeat(320));
        assert_eq!(parse_span(&huge), None, "overflowing span must return None, not Inf");

        let mut doc = serde_json::Map::new();
        doc.insert("proxywatch.interval_s".into(), serde_json::json!(1e20));
        doc.insert("proxywatch.cache_fresh_margin_s".into(), serde_json::json!(60.0));
        let cfg = BurnCfg::load(&Settings::from_doc(doc)).unwrap();
        assert_eq!(cfg.max_age_s, i64::MAX);
    }
}
