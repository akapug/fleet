//! ```text
//! fleet burn [--json] [--fleet]       the pools (the capacity board's own lines), the colours the owner declared, the accounts, the freezes and the codex runway
//! fleet burn runway [--json] [--window <hours>]   the codex pool line and the per-account codex pace
//! fleet burn roster [--json] [--offer]            the capacity roster: which seats can take work, which are walled
//! fleet burn certify <seat> --until <iso|duration> [evidence...] | --revoke [note...]
//! ```
//!
//! A record past its bound, absent or malformed is UNKNOWN or NOT MEASURED with its reason, never a guess.

mod accounts;
mod lines;
mod roster;
mod runway;
#[cfg(test)]
mod read;

use accounts::*;
pub(crate) use lines::{declared_lines, DECLARED};
use lines::*;
use runway::*;

use crate::settings::Settings;
use crate::Verb;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::ledger_resume::LedgerCursor;
use fleetd_infra::pyjson::PyJson as Py;
use fleetd_infra::text::repr as py_repr;
use fleetd_infra::time::{age_m_dh, Zone};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// burnverbs.py `USAGE`. The first line is the usage alone, byte for byte, as other tests and scenarios read it; the
/// sentences below say what the call does and show one that can be typed, each checked against [`serve_read`]: every
/// form reads the records beneath the state root (SOURCES above) and prints how fast each account's allowance is used and
/// which agents still have room; every form is reading only, but `certify` writes its certification to
/// burn-certifications.json (roster.rs). The page is the tail of the refusals ending in code 2 (unknown subcommand); no
/// flag, code or behaviour changes.
const USAGE: &str = concat!(
    "usage: fleet burn [--json] [--fleet] | burn runway [--json] [--window <hours>] | burn roster [--json] [--offer] | burn certify <seat> --until <iso|duration> [evidence...] | burn certify <seat> --revoke [note...]\n",
    "       spend, declare, reset-seen, certify-local, calibrate, why and horizon run on the old release\n",
    "How fast each account's allowance is used, and which agents still have room: each pool's line is the capacity board's own. Reading only, but certify writes.\n",
    "example: fleet burn runway",
);
const SUBS: [&str; 11] = [
    "why", "declare", "runway", "certify-local", "calibrate", "horizon", "spend", "roster", "certify", "pace", "reset-seen",
];
const PACE: &str = "the bare `fleet burn` prints every pool's line and its per-account table, this seat's pool among them";
const RETIRED: [&str; 7] = ["spend", "declare", "reset-seen", "certify-local", "calibrate", "why", "horizon"];
const RETIRED_SUCCESSOR: &str = "no known successor in this release; legacy behavior remains unavailable";
const NATIVE_FAMILY: &str = "anthropic";
const CODEX_FAMILY: &str = "codex";
const CODEX_WINDOW_H: f64 = 6.0;
const CALIBRATE_MIN_N: i64 = 8;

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

pub(super) fn py_eq(a: &Py, b: &Py) -> bool {
    match (a, b) {
        (Py::Null, Py::Null) => true,
        (Py::Bool(x), Py::Bool(y)) => x == y,
        (Py::Int(_), Py::Int(_))
        | (Py::Float(_), Py::Float(_))
        | (Py::Int(_), Py::Float(_))
        | (Py::Float(_), Py::Int(_)) => py_num(Some(a)) == py_num(Some(b)),
        (Py::Str(x), Py::Str(y)) => x == y,
        (Py::Array(x), Py::Array(y)) => x.len() == y.len() && x.iter().zip(y.iter()).all(|(l, r)| py_eq(l, r)),
        (Py::Object(x), Py::Object(y)) => {
            if x.len() != y.len() {
                return false;
            }
            x.iter().all(|(k, v)| {
                y.iter()
                    .find(|(yk, _)| yk == k)
                    .is_some_and(|(_, yv)| py_eq(v, yv))
            })
        }
        _ => false,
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

// `pk.parse_ts_epoch`: a date, `YYYY-MM-DDTHH:MM[:SS]`, optional `Z`, ISO `T24:00`; anything else None.
use fleetd_infra::time::parse_ts_epoch as parse_pk_ts_epoch;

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

/// A record's text, read no-follow under the record bound (stat-cached when settled); an absent file is `NotFound`.
fn read_text(path: impl AsRef<Path>) -> std::io::Result<String> {
    let bytes = fleetd_infra::filecache::read_bounded(path.as_ref(), RECORD_MAX_BYTES.load(Ordering::Relaxed))?;
    String::from_utf8(bytes.to_vec()).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn read_state_json(state_dir: &Path, name: &str) -> Option<Py> {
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

struct BurnCfg {
    max_age_s: i64,
    freeze_record_dir: String,
    cgroup_root: String,
    overdue_grace_s: f64,
    bonus_tokens_per_credit: f64,
    clock_zone: Zone,
    account_classes: Vec<String>,
    wall_min_hours: f64,
    native_history: String,
    claude_homes: String,
}

fn setting_str(s: &Settings, name: &str) -> Option<String> {
    s.get(name).as_str().map(str::to_owned)
}

fn setting_f64(s: &Settings, name: &str) -> Option<f64> {
    s.get(name).as_f64().filter(|n| n.is_finite())
}

fn setting_strings(s: &Settings, name: &str) -> Option<Vec<String>> {
    match s.get(name) {
        Value::Array(items) => Some(items.iter().filter_map(Value::as_str).map(str::to_owned).collect()),
        _ => None,
    }
}

const OVERDUE_GRACE_S: f64 = 300.0;

impl BurnCfg {
    /// The settings this verb reads, or the first key that does not read as its type.
    fn load(settings: &Settings) -> Result<Self, String> {
        let need = |v: Option<String>, k: &str| v.ok_or_else(|| format!("setting {k} does not read"));
        let num = |k: &str| setting_f64(settings, k).ok_or_else(|| format!("setting {k} does not read"));
        let pass_unit = "fleet-proxywatch";
        let cadence = setting_strings(settings, "timerhealth.cadence").unwrap_or_default();
        let interval_s = crate::settings::PROXYWATCH_INTERVAL_S as i64;
        let margin_s = crate::publisher::CACHE_FRESH_MARGIN_S as i64;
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
        let zone_name = setting_str(settings, "clock.zone").unwrap_or_else(|| "UTC".to_owned());
        let zone_dir = setting_str(settings, "clock.zoneinfo_dir").unwrap_or_default();
        let clock_zone = Zone::load(Path::new(&zone_dir), &zone_name).unwrap_or_else(|_| Zone::utc());
        Ok(Self {
            max_age_s: period_s.saturating_mul(2).saturating_add(margin_s),
            freeze_record_dir: fleetd_seats::lifecycle::FREEZE_RECORD_DIR.to_owned(),
            cgroup_root: need(setting_str(settings, "seat_availability.cgroup_root"), "seat_availability.cgroup_root")?,
            overdue_grace_s: OVERDUE_GRACE_S,
            bonus_tokens_per_credit: if raw_bonus > 0.0 { raw_bonus } else { 0.0 },
            clock_zone,
            account_classes: setting_strings(settings, "capacity_pool.account_classes")
                .ok_or("setting capacity_pool.account_classes does not read")?,
            wall_min_hours: crate::publisher::WALL_MIN_HOURS as f64,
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

use fleetd_infra::time::epoch_ts_f64 as fmt_epoch_ts;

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


fn fmt_g(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}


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

struct BoardPiece {
    /// The piece's pool lines, each shown, lined pool with its head and the board's fold's one line.
    lines: Vec<String>,
    /// Every pool the board shows (`crate::board::shown`), in the record's order: the piece's lines name them in this order.
    shown: Vec<crate::pools::Pool>,
    /// Whether anything is known: one pool shown at least has a headroom the board's head draws as a percent
    /// (crate::rooms `head`: a number under `left_pct`, and the pool not aged).
    known: bool,
}

fn board_piece(call: &Verb, root: &Path, now: f64) -> Result<BoardPiece, String> {
    let (inputs, shared) = crate::capacity::Inputs::load_for_modetell(root, now);
    let mut room = crate::reading::Room::load_with_shared(root, &inputs.settings, now, shared);
    let s = inputs.settings.as_ref().map_err(|why| why.clone())?;
    // A chat roster that does not read refuses the board whole (board.rs `board`: "the seat roster did not read"), so no
    // board answer stands for these lines to differ from; the burn asks the census about no rostered seat then.
    let rostered = crate::reading::roster_rows(&crate::reading::chat_dir(call.sources.chat_dir.as_deref(), root), crate::reading::roster_max(s))
        .unwrap_or_default();
    if let Some(gone) = crate::board::proven_gone_of(call.sources.program.as_ref(), &inputs, &room, rostered.keys().cloned(), s) {
        room.gone = gone;
    }
    let pools = room.pools.as_deref().unwrap_or_default();
    // No mode judged, no sensor said: the piece folds and lines the pools as the board does and names no mode line.
    let no_modes = BTreeMap::new();
    let piece = crate::board::pool_piece(pools, &no_modes, inputs.register.as_ref().ok(), &room.gone, false, s, now, |_| Vec::new());
    match &room.pools {
        Ok(_) => {
            let aged = |p: &crate::pools::Pool| p.room.get("aged").is_some_and(|a| !a.is_null() && a != &Value::Bool(false));
            let known = piece.shown.iter().any(|p| !aged(p) && p.room.get("left_pct").and_then(Value::as_f64).is_some_and(|v| v.is_finite()));
            Ok(BoardPiece { lines: piece.lines, shown: piece.shown.iter().copied().cloned().collect(), known })
        }
        Err(why) => Err(why.clone()),
    }
}

fn board_pool_lines(call: &Verb, root: &Path, now: f64) -> Result<(Vec<String>, bool), String> {
    let piece = board_piece(call, root, now)?;
    Ok((piece.lines, piece.known))
}

fn family_pool_line(call: &Verb, root: &Path, family: &str, now: f64) -> Result<String, String> {
    let piece = board_piece(call, root, now)?;
    // A shared pool of the family first, else any pool of the family the board shows, exactly as before; only a pool the
    // board shows (`crate::board::shown`) reaches this line, so a pool the board folds does not name one here.
    let chosen = piece.shown.iter()
        .find(|p| p.family == family && p.scope.as_deref() == Some(crate::board::SHARED))
        .or_else(|| piece.shown.iter().find(|p| p.family == family));
    chosen
        .map(|p| {
            // The board's own line for this pool: it begins `  pool <name> ` (crate::rooms `pool_lines`). The board folds a
            // pool whose reading did not read into its one `retired/stale pools` line, so the pool has no line of its own;
            // the runway then says the board's fold line, whose words name the pool and its why, never an empty line (keep:
            // "a record that does not read is still said as unread").
            piece.lines.iter()
                .find(|l| l.starts_with(&format!("  pool {} ", p.name)))
                .cloned()
                .or_else(|| piece.lines.iter().find(|l| l.starts_with("  retired/stale pools: ")).cloned())
                .unwrap_or_default()
        })
        .ok_or_else(|| format!("no shared {family} pool in the capacity record (it names {})", match piece.shown.len() {
            0 => "no pool".to_string(),
            1 => "one pool".to_string(),
            n => format!("{n} pools"),
        }))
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
        if RETIRED.contains(&sub) {
            return Read::Retired(format!("fleet burn {sub}"));
        }
    }
    let settings = match Settings::load(call.state_root) {
        Ok(s) => s,
        Err(why) => return Read::Answer(Answer { lines: Vec::new(), notes: vec![format!("fleet burn: UNKNOWN: {why}")], rc: 1 }),
    };
    RECORD_MAX_BYTES.store(
        settings
            .spec()
            .int(&fleetd_infra::settings_spec::planner::BURN_RECORD_MAX_BYTES) as u64,
        Ordering::Relaxed,
    );
    let state_dir = call.state_root.join(".state");
    if sub == Some("certify") {
        return roster::serve_certify(call, &args[1..], now);
    }
    if sub == Some("roster") {
        return roster::serve_roster(call, &settings, &args[1..], now);
    }
    let cfg = match BurnCfg::load(&settings) {
        Ok(c) => c,
        Err(why) => return Read::Answer(Answer { lines: Vec::new(), notes: vec![format!("fleet burn: UNKNOWN: {why}")], rc: 1 }),
    };
    if sub == Some("runway") {
        return serve_runway(call, &state_dir, &cfg, &args[1..], now);
    }
    // The bare verb: `--json` and `--fleet` (the caller's own pool among the lines, as every pool is) are its only flags.
    let as_json = args.iter().any(|a| a == "--json");
    let pools = board_pool_lines(call, call.state_root, now);
    let declared = declared_lines(call.state_root, &settings, now);
    // Exit 0 only when something is known; 3 when no pool read or none shown has a reading (the answer's lines are the
    // board's either way).
    let (pool_lines, known) = pools.unwrap_or_else(|why| (vec![format!("  pools UNKNOWN: {why}")], false));
    let rc = if known { 0 } else { 3 };
    if as_json {
        let mut pairs = vec![(key("pool_lines"), Py::Array(pool_lines.iter().map(|l| s(l)).collect()))];
        if !declared.is_empty() {
            pairs.push((key("declared"), Py::Array(declared.iter().map(|l| s(l.trim_start())).collect())));
        }
        let text = dumps_sorted(&Py::Object(pairs));
        return Read::Answer(Answer { lines: text.lines().map(String::from).collect(), notes: Vec::new(), rc });
    }
    let mut lines = pool_lines;
    lines.extend(declared);
    let blocks = {
        let mut held = fold.lock().unwrap_or_else(|p| p.into_inner());
        let path = expand_tilde(&cfg.native_history);
        account_blocks(call.state_root, &state_dir, &cfg, held.read(&path), now)
    };
    lines.extend(account_lines(&blocks));
    lines.extend(freeze_lines(&state_dir, &cfg, now));
    lines.push(codex_runway_line(call.state_root, &state_dir, &cfg, &settings, now));
    Read::Answer(Answer { lines, notes: Vec::new(), rc })
}

fn refuse(text: &str) -> Read {
    Read::Answer(Answer { lines: Vec::new(), notes: text.split('\n').map(String::from).collect(), rc: 2 })
}


/// Whether `fleet burn`'s reader admits one published pool row.
#[cfg(test)]
pub(crate) fn reader_admits(pool: &serde_json::Value, ts: f64) -> bool {
    fleetd_infra::pyjson::loads(&pool.to_string()).is_some_and(|p| read::valid_pool(&p, ts, &read::POOL_STATES))
}

#[cfg(test)]
mod tests {
    use super::PathBuf;

    pub(super) fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("burn-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

#[cfg(test)]
mod burn_help {
    use super::*;

    /// The help keeps its first line, says in a sentence what the call does and shows one that can be typed.
    #[test]
    fn help_of_burn_says_what_it_reads() {
        for (page, first, example) in [
            (USAGE, "usage: fleet burn [--json] [--fleet] | burn runway [--json] [--window <hours>] | burn roster [--json] [--offer] | burn certify <seat> --until <iso|duration> [evidence...] | burn certify <seat> --revoke [note...]", "example: fleet burn "),
        ] {
            assert_eq!(page.lines().next(), Some(first));
            assert!(page.lines().any(|l| l.trim_start().starts_with(example)), "no line {example:?} in: {page}");
            assert!(page.lines().skip(1).any(|l| l.trim_end().ends_with('.') && l.split_whitespace().count() > 6), "no sentence in: {page}");
        }
    }
}
