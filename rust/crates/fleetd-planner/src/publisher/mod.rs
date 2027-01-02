//! The Claude family (`claude`) is read from the native usage history the body folds (`history::Native`), the home census,
//! the pane host's live readings and the switch's saved evidence; `~` in its path settings is the fleet user's home
//! (`user_home`). Not read here yet (docs/divergences-pending.md `capacity:publisher-unported-facts`): Devin's paid meters
//! past the week.

pub mod adapters;
mod cache;
pub mod claude;
pub mod fold;
pub mod history;
mod holds;
pub mod kernel;
mod spent;

pub(crate) use cache::FactsFileCache;

use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Input, Outcome};
use fleetd_infra::crypto::{hex_encode, sha256, sha256_hex};
use fleetd_infra::fs::HeldDirectory;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) use fleetd_infra::{json::truthy, time::age_dh};
pub(crate) use crate::rooms::{num as n, when};

pub type Point = (f64, f64, Option<f64>);
const FAMILIES: [&str; 5] = ["anthropic", "codex", "devin", "kimi", "antigravity"];
/// Even-pace band half-width around break-even (fraction of break-even rate).
pub const BAND: f64 = 0.15;
/// Weekly quota window length in hours across all metered families.
pub const WINDOW_H: f64 = 168.0;
/// Antigravity quota groups treated as shared family allowance.
pub const ANTIGRAVITY_SHARED_GROUPS: [&str; 1] = ["Gemini Models"];
/// Default pool drain ordering when drawing multiple accounts.
pub const DRAIN_ORDER: &str = "earliest_reset";
/// Seconds within which two reset timestamps are treated as the same reset.
pub const RESET_TOLERANCE_S: f64 = 300.0;
/// Minimum percentage-point drop in utilization that signals a quota reset.
pub const RESET_DROP_PCT: f64 = 2.0;
/// Maximum bisection iterations when solving break-even pace.
pub const SOLVE_ITERATIONS: u32 = 40;
/// Whether wall evidence holds through the stated reset timestamp.
pub const WALL_EVIDENCE_UNTIL_RESET: bool = true;
/// Target reserve percentage kept at the end of a weekly pace horizon.
pub const RESERVE_PCT: f64 = 25.0;
/// Percentage of weekly allowance assumed carried at a reset boundary.
pub const CARRY_PCT: f64 = 50.0;
/// Maximum forecast horizon in hours (one full weekly window).
pub const HORIZON_MAX_H: f64 = 168.0;
/// Deadband hysteresis width for clearing an over-pace / under-pace state.
pub const HYSTERESIS_CLEAR_BAND: f64 = 0.05;
/// Whether stale readings at a weekly wall count as labelled walled assumptions.
pub const ASSUME_STALE: bool = true;
/// Maximum age (seconds, 14 days) for a stale reading to count as a walled assumption.
pub const ASSUME_STALE_MAX_AGE_S: f64 = 1_209_600.0;
/// Whether an unread member past its reset counts as zero supply rather than poisoning the pool.
pub const ASSUME_ZERO_SUPPLY: bool = true;
/// Slack (seconds) past `valid_until` before the pace producer forces a refresh.
pub const REFRESH_SLACK_S: f64 = 30.0;
/// Filename of the published common capacity snapshot under `<global>/.state/`.
pub const SNAPSHOT_NAME: &str = "even-pace.json";
const HOMED_VIEW: bool = true;
const CACHE_VERSION: u64 = 5;
const CODEX_POLICY: &str = "eligibility-policy.json";
const CODEX_STATE: &str = "state.json";
const SPLIT_AUTHORITY_WHY: &str = "no single shared family spend authority; isolated pools remain per-seat";
const STAMP_KEYS: [&str; 10] = [
    "poolfold.dry_window", "switchrule.excluded_homes", "switchrule.fallback_order",
    "switchrule.reading_stale_pct",
    "switchrule.week_room_pct", "switchrule.week_wall_pct", "capacity.banked_resets",
    "capacity.homed_pools", "capacity.observed_readings", "capacity_pool.account_classes"];

/// Least age (seconds) of the held common capacity record before a changed fact re-produces it.
const PACELOOP_MIN_GAP_S: f64 = 300.0;

fn paceloop_min_gap_s(root: &Path) -> f64 {
    let mut scoped = BTreeMap::new();
    fleetd_infra::scoped_env::apply(root, &mut scoped);
    scoped
        .get("FLEETD_TEST_PACELOOP_MIN_GAP_S")
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(PACELOOP_MIN_GAP_S)
}

// -- shared helpers -------------------------------------------------------------------------------------------------------

/// A JSON string's text, else the empty string.
pub fn text(v: &Value) -> String {
    v.as_str().map_or_else(String::new, str::to_owned)
}

/// The value when it is an object, else an empty one.
pub fn obj(v: &Value) -> Value {
    if v.is_object() { v.clone() } else { json!({}) }
}

/// Python's `round(x, digits)`, to the figure the record prints.
pub fn round(x: f64, digits: i32) -> f64 {
    let scale = 10f64.powi(digits);
    let r = (x * scale).round() / scale;
    if r.is_finite() { r } else { x }
}

pub fn ts_epoch(v: &Value) -> Option<f64> {
    crate::stated::parse_ts_epoch(v.as_str()?)
}

pub fn epoch_ts(t: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(t.floor() as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_default()
}

/// The UTC day of `t`, `YYYY-MM-DD`.
pub fn day(t: f64) -> String {
    epoch_ts(t)[..10].to_owned()
}

pub fn measured_key(name: &str) -> String {
    format!("m-{}", &sha256_hex(name.trim().to_lowercase().as_bytes())[..16])
}

pub fn pool_member_key(row: &Value) -> (Option<String>, bool) {
    let digest = |raw: String| hex_encode(&sha256(&[raw.as_bytes()]))[..16].to_owned();
    let (account, user) = (row["account_id"].as_str().filter(|a| !a.is_empty()), row["user_id"].as_str().filter(|u| !u.is_empty()));
    match (account, user) {
        (Some(a), _) if row["plan"] == "pro" => (Some(digest(format!("account\u{0}{a}\u{0}user\u{0}"))), true),
        (Some(a), Some(u)) => (Some(digest(format!("account\u{0}{a}\u{0}user\u{0}{u}"))), true),
        _ => {
            let files: Vec<String> = row["files"].as_array().into_iter().flatten().map(text).collect();
            let handle = row["file"].as_str().map(str::to_owned).filter(|f| !f.is_empty()).unwrap_or_else(|| {
                let mut f = files;
                f.sort();
                f.join("|")
            });
            if handle.is_empty() { (None, false) } else { (Some(digest(format!("file\u{0}{handle}"))), false) }
        }
    }
}

pub fn bind_plan(row: &Value, member: Value, proven: bool, policies: &Result<(), String>, _now: f64, baseline: Value) -> Value {
    let mut out = obj(row);
    let effective = match policies {
        Ok(()) => {
            let mut b = obj(&baseline);
            for (k, v) in [("state", json!("baseline")), ("why", json!("no member policy; named baseline")), ("epoch", Value::Null),
                           ("effective_from", Value::Null), ("effective_until", Value::Null)] { b[k] = v; }
            b
        }
        Err(_) => json!({"state": "unknown", "why": "plan policy inventory unreadable", "epoch": null, "capacity_weight": null,
                         "seats": null, "effective_from": null, "effective_until": null, "class": null}),
    };
    out["plan_member"] = member;
    out["plan_proven"] = json!(proven);
    out["effective_plan"] = effective;
    out
}


pub const NO_ACCOUNT: &str =
    "no live seat declares an account of this family (the reader ran and named none): a retired source, no pool";

pub fn unknown_pool(family: &str, why: &Value, ts: &Value) -> Value {
    let word = if family == "anthropic" { "claude" } else { family };
    let name = format!("{word} pool");
    json!({"family": family, "name": name, "scope": kernel::SHARED, "pool_id": name, "accounts": 0, "ts": ts, "state": "UNKNOWN",
           "why": why, "even_pct_per_h": null, "actual_pct_per_h": null, "unread": [], "usability_unread": [], "keys": [],
           "families": [], "draw": [], "draw_first": null, "authority_until": null, "evidence_until": null, "banked": [],
           "measured_keys": [], "order": [], "credits_unread": []})
}

pub(crate) fn policy(root: &Path, s: &Settings) -> Result<Value, String> {
    policy_with_cache(root, s, None)
}

/// Minimum original-account window length in hours that earns a baseload capacity WALL alert.
pub(crate) const WALL_MIN_HOURS: u64 = 168;

fn policy_with_cache(root: &Path, s: &Settings, cache: Option<&std::sync::Mutex<FactsFileCache>>) -> Result<Value, String> {
    let base = json!({"v": 1, "account_classes": s.get("capacity_pool.account_classes"),
                      "wall_min_hours": WALL_MIN_HOURS});
    let path = s.path(root, "planner.accounts_file");
    let max = s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64;
    let unknown = |why: String| format!("common cache pool authority UNKNOWN: the account inventory {why}");
    let doc = match cache::read_json_for_policy(cache, &path, max) {
        Ok(Some(doc)) => doc,
        Ok(None) => return Ok(base),
        Err(why) => return Err(unknown(why)),
    };
    let Some(rows) = doc["accounts"].as_object() else { return Err(unknown("names no accounts map".into())) };
    if rows.values().any(|r| !r.is_object() || r.get("plan_policy").is_some()) {
        return Err(unknown("declares plan policies, whose plan revision fleet 0.1 does not derive yet".into()));
    }
    Ok(base)
}

fn span_s(text: &str) -> Option<f64> {
    const UNITS: [(&str, f64); 9] = [("y", 31_557_600.0), ("month", 2_629_800.0), ("w", 604_800.0), ("d", 86_400.0),
        ("h", 3600.0), ("min", 60.0), ("ms", 1e-3), ("s", 1.0), ("us", 1e-6)];
    let mut rest = text.trim();
    let mut total = None;
    while !rest.is_empty() {
        rest = rest.trim_start();
        let digits = rest.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(rest.len());
        let n: f64 = rest[..digits].parse().ok().filter(|_| rest.as_bytes().first().is_some_and(u8::is_ascii_digit))?;
        let (unit, scale) = UNITS.iter().find(|(u, _)| rest[digits..].starts_with(u))?;
        total = Some(total.unwrap_or(0.0) + n * scale);
        rest = &rest[digits + unit.len()..];
    }
    total
}

/// Margin (seconds) added to two missed posting periods for cache freshness.
pub(crate) const CACHE_FRESH_MARGIN_S: f64 = 600.0;
/// Freshness window (seconds) for pool fold readings.
pub(crate) const POOLFOLD_FRESH_S: f64 = 1200.0;
/// Retention window (seconds) for pace fold history windows.
const PACEFOLD_RETAIN_S: f64 = 691_200.0;
/// Poll/retry interval (seconds) for the pace producer pass.
pub(crate) const PACELOOP_POLL_S: f64 = 60.0;

pub fn max_age_s(s: &Settings) -> f64 {
    let unit = "fleet-proxywatch";
    let worded = s.words("timerhealth.cadence").iter().find_map(|w| {
        let (stem, span) = w.split_once('=')?;
        let stem = stem.trim();
        (stem.strip_suffix(".timer").unwrap_or(stem) == unit).then(|| span_s(span.trim())).flatten().filter(|s| *s > 0.0)
    });
    let period = worded.map_or(crate::settings::PROXYWATCH_INTERVAL_S, f64::trunc);
    2.0 * period + CACHE_FRESH_MARGIN_S
}

/// Python's `==` over JSON: numbers equal by value (`168 == 168.0`), everything else structurally.
pub(crate) fn same_json(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same_json(x, y)),
        (Value::Object(x), Value::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same_json(v, w))),
        _ => a == b,
    }
}

// -- the settings one production reads ------------------------------------------------------------------------------------

pub struct Cfg {
    pub settings: Settings,
    pub band: f64,
    window_h: BTreeMap<String, f64>,
    pub plan_weights: BTreeMap<String, f64>,
    pub pool_overrides: BTreeMap<String, String>,
    pub homed_pools: BTreeMap<(String, String), (String, String)>,
    pub drain_order: String,
    pub drain_pin: Vec<String>,
    pub reset_tolerance_s: f64,
    pub reset_drop_pct: f64,
    pub solve_iterations: u32,
    pub wall_evidence_until_reset: bool,
    pub reserve_pct: f64,
    pub carry_pct: f64,
    pub horizon_max_h: f64,
    pub hysteresis_clear_band: f64,
    pub max_age_s: f64,
    pub banked_resets: BTreeMap<String, (i64, f64)>,
    pub assume_stale: bool,
    pub assume_stale_max_age_s: f64,
    pub assume_zero_supply: bool,
    pub dry_window: (String, u64),
    pub account_classes: Vec<String>,
    pub orca_max_age_s: f64,
    pub devin_free_families: Vec<String>,
    pub bonus_calibration: f64,
}

fn pairs(words: &[String]) -> BTreeMap<String, String> {
    words.iter().filter_map(|w| w.split_once('=')).filter(|(l, r)| !l.trim().is_empty() && !r.trim().is_empty())
        .map(|(l, r)| (l.trim().to_owned(), r.trim().to_owned())).collect()
}

impl Cfg {
    pub fn of(s: &Settings) -> Cfg {
        let num = |k: &str| s.number(k).unwrap_or_default();
        let window_h = FAMILIES.iter().map(|f| (f.to_string(), WINDOW_H)).collect();
        let mut homed_pools = BTreeMap::new();
        for (pool, spec) in pairs(&s.words("capacity.homed_pools")) {
            let parts: Vec<&str> = spec.split(':').map(str::trim).collect();
            let project = parts.iter().skip(2).find_map(|p| p.strip_prefix("project="));
            let (Some(project), true) = (project, parts.len() >= 3 && !parts[0].is_empty() && !parts[1].is_empty()) else { continue };
            for account in parts[1].split('+').map(str::trim).filter(|a| !a.is_empty()) {
                let key = if account.starts_with("m-") { account.to_owned() } else { measured_key(account) };
                homed_pools.insert((parts[0].to_owned(), key), (pool.clone(), project.to_owned()));
            }
        }
        let bonus = num("codexpace.bonus_tokens_per_credit");
        Cfg {
            band: BAND,
            window_h,
            plan_weights: BTreeMap::new(),
            pool_overrides: BTreeMap::new(),
            homed_pools,
            drain_order: DRAIN_ORDER.to_owned(),
            drain_pin: Vec::new(),
            reset_tolerance_s: RESET_TOLERANCE_S,
            reset_drop_pct: RESET_DROP_PCT,
            solve_iterations: SOLVE_ITERATIONS,
            wall_evidence_until_reset: WALL_EVIDENCE_UNTIL_RESET,
            reserve_pct: RESERVE_PCT,
            carry_pct: CARRY_PCT,
            horizon_max_h: HORIZON_MAX_H,
            hysteresis_clear_band: HYSTERESIS_CLEAR_BAND,
            max_age_s: max_age_s(s),
            banked_resets: crate::modes::reset_declarations(&s.words("capacity.banked_resets")),
            assume_stale: ASSUME_STALE,
            assume_stale_max_age_s: ASSUME_STALE_MAX_AGE_S,
            assume_zero_supply: ASSUME_ZERO_SUPPLY,
            dry_window: fold::named_window(&s.text("poolfold.dry_window")),
            account_classes: s.words("capacity_pool.account_classes"),
            orca_max_age_s: crate::orcaread::MAX_AGE_S,
            devin_free_families: s.words("evenpace.devin_free_families"),
            bonus_calibration: if bonus > 0.0 { bonus } else { 0.0 },
            settings: s.clone(),
        }
    }

    pub fn window_h(&self, family: &str) -> f64 {
        self.window_h.get(family).copied().unwrap_or(WINDOW_H)
    }

    pub fn shared_groups(&self, provider: &str) -> Vec<String> {
        if provider == "antigravity" {
            ANTIGRAVITY_SHARED_GROUPS.iter().map(|g| (*g).to_owned()).collect()
        } else {
            Vec::new()
        }
    }

    fn fold_cfg(&self, week_h: f64) -> fold::FoldCfg {
        let s = &self.settings;
        let mut windows = fold::windows_s(&s.words("usageread.pace_windows"));
        let dry = s.text("poolfold.dry_window").trim().to_lowercase();
        let got = fold::windows_s(std::slice::from_ref(&dry));
        got.iter().for_each(|w| fold::add_window(&mut windows, w));
        let dry_window = if got.is_empty() { windows.last().map_or("24h".into(), |w| w.0.clone()) } else { dry };
        // The recent window fold::pace_basis weighs against the dry one, read as whole hours and added to the pace windows
        // like the dry window; 0 turns it off.
        let recent = s.number("capacity.pace.recent_window_s").filter(|w| *w > 0.0)
            .map(|w| fold::named_window(&format!("{}h", (w / kernel::HOUR).round().max(1.0))));
        recent.iter().for_each(|w| fold::add_window(&mut windows, w));
        fold::FoldCfg {
            dry_window,
            recent,
            recent_ratio: 2.0,
            windows,
            fresh_s: POOLFOLD_FRESH_S,
            tol_s: self.reset_tolerance_s,
            drop_pct: self.reset_drop_pct,
            assume_stale: self.assume_stale,
            assume_max_age_s: self.assume_stale_max_age_s,
            week_s: week_h * kernel::HOUR,
            min_refill_pct: 5.0,
        }
    }
}

// -- the facts ------------------------------------------------------------------------------------------------------------

pub struct CodexFacts {
    pub reading: Value,
    pub rows: Vec<Value>,
    pub lines: Vec<Value>,
    pub orca: BTreeMap<String, Value>,
    pub error: Option<String>,
}

pub struct Facts {
    pub policies: Result<(), String>,
    pub policy: Value,
    pub codex: Option<CodexFacts>,
    pub money: Option<Value>,
    pub money_rows: Vec<Value>,
    pub orca: Option<Value>,
    pub longtail_rows: Vec<Value>,
    pub series: BTreeMap<String, Vec<Point>>,
    /// The stated readings (crate::stated's ledger) a pool fold joins.
    pub stated: Vec<crate::stated::Reading>,
    pub devin_meters: Vec<crate::meters::MeterRow>,
    pub claude: Option<claude::ClaudeFacts>,
    /// The agy account meter's record (crate::agymeter): each agy account's own weekly reading, so every account of the
    /// antigravity family is published, not only the one the pane host is logged into.
    pub agy: Option<Value>,
}

struct Reader<'a> {
    root: &'a Path,
    state: PathBuf,
    max: u64,
    cache: &'a std::sync::Mutex<FactsFileCache>,
}

impl Reader<'_> {
    /// One record beneath the state dir: Ok(None) when absent, Err when it does not read.
    fn doc(&self, name: &str) -> Result<Option<Value>, String> {
        self.at(&self.state.join(name))
    }

    fn at(&self, path: &Path) -> Result<Option<Value>, String> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).read_json(path, self.max)
    }

    /// The native Codex store's private policy/state records, strictly decoded under the same byte bound.
    fn private_doc(&self, dir: &HeldDirectory, name: &str) -> Result<Option<Value>, String> {
        let unread = || format!("could not read native Codex {name}");
        let file = match dir.open_read(name.as_ref()) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(unread()),
        };
        let meta = file.metadata().map_err(|_| unread())?;
        if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 || meta.len() > self.max {
            return Err(unread());
        }
        let mut bytes = Vec::new();
        file.take(self.max.saturating_add(1)).read_to_end(&mut bytes).map_err(|_| unread())?;
        if bytes.len() as u64 > self.max {
            return Err(unread());
        }
        fleetd_infra::json::decode_strict(&bytes).map(Some).map_err(|_| unread())
    }
}

/// The withdrawn (account, user) pairs, the policy's revision and when it was updated.
type Withdrawn = (Vec<(String, String)>, u64, f64);

fn codex_policy(r: &Reader) -> Result<Withdrawn, String> {
    let dir = match HeldDirectory::open(&r.root.join("codex")) {
        Ok(dir) => dir,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((vec![], 0, 0.0)),
        Err(_) => return Err("could not open native Codex store".into()),
    };
    let Some(doc) = r.private_doc(&dir, CODEX_POLICY)? else {
        if let Some(state) = r.private_doc(&dir, CODEX_STATE)? {
            // The member and attempt records are not eligibility inputs; recognize the Store.empty()/validate envelope.
            if state["version"].as_u64() != Some(1) || !state["members"].is_object() || !state["attempts"].is_array()
                || !state["imports"].as_object().is_some_and(|imports| {
                    imports.iter().all(|(k, v)| matches!(k.as_str(), "pool" | "attempts") && v.as_bool() == Some(true))
                })
            {
                return Err("unknown native Codex store shape".into());
            }
            match state.get("pool_decisions") {
                None => {}
                Some(Value::Array(rows)) if rows.is_empty() => {}
                Some(Value::Array(_)) => return Err("Codex eligibility policy is missing for active pool decisions".into()),
                Some(_) => return Err("invalid native Codex pool decisions".into()),
            }
        }
        return Ok((vec![], 0, 0.0));
    };

    let shape = "invalid Codex eligibility policy shape";
    if doc.as_object().is_none_or(|obj| obj.len() != 4) || doc["v"].as_u64() != Some(1) {
        return Err(shape.into());
    }
    let revision = doc["revision"].as_u64().ok_or(shape)?;
    let updated = doc["updated_at"].as_f64().filter(|n| n.is_finite() && *n >= 0.0).ok_or(shape)?;
    let rows = doc["withdrawn"].as_array().ok_or(shape)?;
    let mut seen = BTreeSet::new();
    for row in rows {
        let entry = "invalid Codex eligibility policy entry";
        // Python str.strip() also strips the four C0 file/group/record/unit separators.
        let valid_id = |s: &&str| !s.is_empty() && *s == s.trim_matches(fleetd_infra::shell::is_py_space);
        let account = row["account_id"].as_str().filter(valid_id).ok_or(entry)?;
        let user = row["user_id"].as_str().filter(valid_id).ok_or(entry)?;
        if row.as_object().is_none_or(|obj| obj.len() != 2) {
            return Err(entry.into());
        }
        if !seen.insert((account, user)) {
            return Err("duplicate Codex eligibility policy entry".into());
        }
    }
    Ok((seen.into_iter().map(|(account, user)| (account.to_owned(), user.to_owned())).collect(), revision, updated))
}

fn withheld(policy: &[(String, String)], row: &Value) -> bool {
    let (account, user) = (row["account_id"].as_str().unwrap_or_default(), row["user_id"].as_str().unwrap_or_default());
    if account != account.trim() || user != user.trim() {
        return true;
    }
    if policy.is_empty() {
        return false;
    }
    if account.is_empty() {
        return true;
    }
    let users: Vec<&str> = policy.iter().filter(|(a, _)| a == account).map(|(_, u)| u.as_str()).collect();
    !users.is_empty() && (user.is_empty() || users.contains(&user))
}

pub struct Histories {
    /// `.state/codex-budget-history.jsonl`: the Codex posting pass's account windows.
    pub codex: history::Window,
    /// `<root>/money-history.jsonl`: the Devin and Kimi readers' rows.
    pub money: history::Window,
    /// `.state/<orcaread.history_name>`: the pane host's history rows.
    pub longtail: history::Window,
    pub native: history::Native,
    /// The proxy-usage ledger's request instants.
    pub requests: history::Requests,
    /// Bounded stat-keyed cache of extracted `.claude.json` / `oauth-account.json` identity blocks.
    pub(crate) identities: std::sync::Mutex<claude::IdentityCache>,
    /// Bounded stat-keyed cache of settled fact files (`accounts.json`, `usage-stated.jsonl`, etc.).
    pub(crate) file_cache: std::sync::Mutex<FactsFileCache>,
}

fn slim(row: &Value) -> Value {
    let mut out = Map::new();
    for k in ["account", "provider", "status", "probed_at", "tier", "answers_as", "email", "plan_epoch", "source"] {
        if let Some(v) = row.get(k) { out.insert(k.into(), v.clone()); }
    }
    for k in ["limit_resets_available", "fable_resets_available"] {
        if let Some(v) = row.get(k).filter(|v| v.as_u64().is_some()) { out.insert(k.into(), v.clone()); }
    }
    match &row["gauges"] {
        Value::Array(gauges) => {
            let cut = gauges.iter().map(|g| match g.as_object() {
                Some(g) => Value::Object(["label", "utilization", "reset"].iter().filter_map(|k| Some((k.to_string(), g.get(*k)?.clone()))).collect()),
                None => g.clone(),
            }).collect();
            out.insert("gauges".into(), Value::Array(cut));
        }
        Value::Null if row.get("gauges").is_none() => {}
        other => { out.insert("gauges".into(), other.clone()); }
    }
    // Kept for the window's days: without the room the inserts grew.
    Value::Object(out.into_iter().collect())
}

fn money_pick(row: &Value) -> Option<(f64, String)> {
    let provider = row["provider"].as_str()?;
    ([adapters::DEVIN_READER, adapters::KIMI_READER].contains(&provider) && truthy(&row["account"]))
        .then(|| Some((ts_epoch(&row["probed_at"])?, format!("{provider}:{}", text(&row["account"]))))).flatten()
}

fn longtail_pick(row: &Value) -> Option<(f64, String)> {
    (row["v"] == 1 && row["provider"] == "antigravity" && truthy(&row["account"]))
        .then(|| Some((ts_epoch(&row["probed_at"])?, text(&row["account"])))).flatten()
}

fn longtail_cut(row: &Value) -> Value {
    Value::Object(["provider", "account", "probed_at", "status", "gauges"].iter().filter_map(|k| Some((k.to_string(), row.get(*k)?.clone()))).collect())
}

fn native_pick(row: &Value) -> Option<(f64, String)> {
    (row["provider"] == "anthropic" && truthy(&row["account"]) && row["source"] != crate::statusreading::SOURCE)
        .then(|| ts_epoch(&row["probed_at"]).map(|t| (t, String::new()))).flatten()
}

fn codex_pick(row: &Value) -> Option<(f64, String)> {
    (row["v"] == 1).then(|| n(&row["ts"]).map(|t| (t, String::new()))).flatten()
}

fn codex_cut(row: &Value) -> Value {
    let accounts: Vec<Value> = row["accounts"].as_array().into_iter().flatten().map(|a| match a.as_object() {
        Some(a) => {
            let mut one: Map<String, Value> = ["member", "plan_epoch"].iter().filter_map(|k| Some((k.to_string(), a.get(*k)?.clone()))).collect();
            if let Some(ws) = a.get("windows").and_then(Value::as_array) {
                one.insert("windows".into(), Value::Array(ws.iter().map(|w| match w.as_object() {
                    Some(w) => Value::Object(["label", "used_percent", "reset_at"].iter().filter_map(|k| Some((k.to_string(), w.get(*k)?.clone()))).collect()),
                    None => w.clone(),
                }).collect()));
            }
            Value::Object(one)
        }
        None => a.clone(),
    }).collect();
    json!({"v": row["v"], "ts": row["ts"], "accounts": accounts})
}

fn has_needle_or_unicode(line: &[u8], needles: &[&[u8]]) -> bool {
    if line.windows(2).any(|w| w == b"\\u") {
        return true;
    }
    needles.iter().any(|needle| line.windows(needle.len()).any(|w| w == *needle))
}

fn money_prefilter(line: &[u8]) -> bool {
    has_needle_or_unicode(line, &[b"devin", b"kimi"])
}

fn longtail_prefilter(line: &[u8]) -> bool {
    has_needle_or_unicode(line, &[b"antigravity"])
}

fn native_prefilter(line: &[u8]) -> bool {
    has_needle_or_unicode(line, &[b"anthropic"])
}

impl Histories {
    /// Empty windows, each keeping `PACEFOLD_RETAIN_S` (at least the week and the switch's older band) before its newest row.
    pub fn new(_s: &Settings) -> Histories {
        let week_and_band = 7.0 * 86400.0 + 86400.0;
        let retain = PACEFOLD_RETAIN_S.max(week_and_band).max(adapters::WEIGHT_SPAN_S);
        Histories {
            codex: history::Window::new(codex_pick, codex_cut, retain),
            money: history::Window::new(money_pick, slim, retain).with_prefilter(money_prefilter),
            longtail: history::Window::new(longtail_pick, longtail_cut, retain).with_prefilter(longtail_prefilter),
            native: history::Native::new(native_pick, slim, retain).with_prefilter(native_prefilter),
            requests: history::Requests::default(),
            identities: std::sync::Mutex::new(claude::IdentityCache::default()),
            file_cache: std::sync::Mutex::new(FactsFileCache::default()),
        }
    }

    /// Persist and resume `requests`'s proxy-usage cursor at `path` across process restarts.
    pub fn with_requests_checkpoint(mut self, path: PathBuf) -> Histories {
        self.requests = self.requests.with_checkpoint(path);
        self
    }

    /// The histories as the clock's `Ledger` inputs, beneath `root` (the native usage history under `user`'s home).
    pub fn paths(root: &Path, s: &Settings, user: &Path) -> [PathBuf; 4] {
        let state = root.join(".state");
        [state.join("codex-budget-history.jsonl"), root.join("money-history.jsonl"), state.join("longtail-usage-history.jsonl"),
         claude::expand(&s.text("capacity.native_history"), user)]
    }

    /// Fold one run's appended lines into the window each path names.
    fn feed(&mut self, root: &Path, s: &Settings, user: &Path, deltas: &[(PathBuf, fleetd_infra::tail::Delta)]) {
        let [codex, money, longtail, native] = Histories::paths(root, s, user);
        for (path, delta) in deltas {
            if *path == native {
                self.native.feed(delta);
                continue;
            }
            let window = if *path == codex { &mut self.codex } else if *path == money { &mut self.money }
                         else if *path == longtail { &mut self.longtail } else { continue };
            window.feed(delta);
        }
    }
}

impl Facts {
    pub fn acquire(root: &Path, user: &Path, s: &Settings, cfg: &Cfg, now: f64, held: &Histories) -> Facts {
        let r = Reader { root, state: root.join(".state"), max: s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64,
                         cache: &held.file_cache };
        let (policies, policy) = match policy_with_cache(root, s, Some(&held.file_cache)) {
            Ok(p) => (Ok(()), p),
            Err(why) => (Err(why), json!({"v": 1, "account_classes": s.get("capacity_pool.account_classes"),
                                          "wall_min_hours": WALL_MIN_HOURS})),
        };
        let orca = r.doc(crate::orcaread::RECORD_NAME).ok().flatten().filter(|d| d["v"] == 1 && d["families"].is_object());
        let money = r.at(&s.path(root, "planner.money_record")).ok().flatten();
        let money_ok = money.as_ref().is_some_and(|d| d["v"] == 1 && d["readings"].is_array());
        let devin_meters = crate::meters::catalog(root, s).map(|c| c.declared(Some("devin"), Some("money"), Some(adapters::DEVIN_READER))
            .into_iter().cloned().collect()).unwrap_or_default();
        let stated = held.file_cache.lock().unwrap_or_else(|e| e.into_inner()).load_stated(&crate::stated::path(root));
        let mut facts = Facts { codex: None, money: money.filter(|_| money_ok), money_rows: held.money.rows(),
                                longtail_rows: held.longtail.rows(), orca, series: BTreeMap::new(), policies, policy, devin_meters,
                                stated, claude: None,
                                agy: crate::agymeter::load(root, s).ok().flatten() };
        facts.codex = facts.codex_facts(&r, cfg, now, &held.codex);
        facts.claude = Some(claude::ClaudeFacts::acquire(root, user, s, cfg, now, &held.native, facts.orca.as_ref(), &facts.policies, &held.identities, &held.file_cache));
        facts
    }

    fn codex_facts(&self, r: &Reader, cfg: &Cfg, now: f64, history: &history::Window) -> Option<CodexFacts> {
        let reading = r.doc("codex-runway.json").ok()??;
        let ts = n(&reading["ts"])?;
        let age = now - ts;
        if reading["v"] != 1 || !(0.0..=cfg.max_age_s).contains(&age) || !same_json(&reading["pool_policy"], &self.policy)
            || n(&reading["bonus_tokens_per_credit"]) != Some(cfg.bonus_calibration) {
            return None;
        }
        let (withdrawn, revision, updated) = r.cache.lock().unwrap_or_else(|e| e.into_inner()).read_codex_policy(r.root, || codex_policy(r)).ok()?;
        if revision > 0 && updated >= ts {
            return None;
        }
        let budget = r.doc("codex-pool-budget.json").ok()??;
        let rows = budget["rows"].as_array()?;
        if !(0.0..=3600.0).contains(&(now - n(&budget["ts"]).unwrap_or(0.0))) {
            return None;
        }
        let rows: Vec<Value> = rows.iter().filter(|row| !row.is_object() || !withheld(&withdrawn, row)).map(|row| {
            let row = if row.is_object() { row.clone() } else { json!({"state": "unknown", "note": "malformed budget row"}) };
            let (member, proven) = pool_member_key(&row);
            let plan = row["plan"].as_str().map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned);
            bind_plan(&row, member.map_or(Value::Null, |m| json!(format!("codex:{m}"))), proven, &self.policies, now, json!({"class": plan}))
        }).collect();
        let mut lines: Vec<Value> = history.kept().filter(|(t, _)| now - adapters::WEIGHT_SPAN_S <= *t && *t <= now + 1.0)
            .map(|(_, row)| row.clone()).collect();
        lines.sort_by(|a, b| n(&a["ts"]).unwrap_or(0.0).total_cmp(&n(&b["ts"]).unwrap_or(0.0)));
        let error = None;
        let orca = self.orca.as_ref().map(|o| adapters::orca_readings(cfg, o, &[], now)).unwrap_or_default();
        Some(CodexFacts { reading, rows, lines, orca, error })
    }
}

// -- the production -------------------------------------------------------------------------------------------------------

pub fn configuration(s: &Settings) -> String {
    let mut doc: Map<String, Value> = STAMP_KEYS.iter().map(|k| (k.to_string(), s.get(k))).collect();
    for (k, v) in [
        ("evenpace.anthropic_window_h", json!(WINDOW_H as i64)),
        ("evenpace.band", json!(BAND)),
        ("evenpace.carry_pct", json!(CARRY_PCT as i64)),
        ("evenpace.codex_window_h", json!(WINDOW_H as i64)),
        ("evenpace.devin_window_h", json!(WINDOW_H as i64)),
        ("evenpace.drain_order", json!(DRAIN_ORDER)),
        ("evenpace.drain_pin", json!([])),
        ("evenpace.homed_view", json!(HOMED_VIEW)),
        ("evenpace.horizon_max_h", json!(HORIZON_MAX_H as i64)),
        ("evenpace.hysteresis_clear_band", json!(HYSTERESIS_CLEAR_BAND)),
        ("evenpace.plan_weights", json!([])),
        ("evenpace.pool_overrides", json!([])),
        ("evenpace.refresh_slack_s", json!(REFRESH_SLACK_S as i64)),
        ("evenpace.reserve_pct", json!(RESERVE_PCT as i64)),
        ("evenpace.reset_drop_pct", json!(RESET_DROP_PCT as i64)),
        ("evenpace.reset_tolerance_s", json!(RESET_TOLERANCE_S as i64)),
        ("evenpace.snapshot_name", json!(SNAPSHOT_NAME)),
        ("evenpace.solve_iterations", json!(SOLVE_ITERATIONS)),
        ("evenpace.wall_evidence_until_reset", json!(WALL_EVIDENCE_UNTIL_RESET)),
        ("switchrule.hard_wall_pct", json!(100)),
        ("switchrule.notice_round_s", json!(3600)),
        ("switchrule.reading_max_age_s", json!(86400)),
        ("switchrule.reset_assumed_pct", json!(0)),
        ("switchrule.session_room_pct", json!(70)),
    ] {
        doc.insert(k.to_string(), v);
    }
    sha256_hex(fleetd_infra::pyjson::dumps_value(&Value::Object(doc), None, true).as_bytes())
}

type Counts = BTreeMap<u64, BTreeMap<String, usize>>;

struct RequestCounts<'a> {
    index: &'a mut history::Requests,
    path: PathBuf,
    got: Option<Result<Counts, String>>,
}

impl RequestCounts<'_> {
    fn read(&mut self, windows: &[(String, u64)], now: f64) -> &Result<Counts, String> {
        if self.got.is_none() {
            let spans: Vec<u64> = windows.iter().map(|w| w.1).collect();
            self.got = Some(self.index.windows(&self.path, now, &spans));
        }
        self.got.as_ref().expect("read above")
    }
}

fn ledger_requests(counts: &mut RequestCounts, s: &Settings, family: &str, windows: &[(String, u64)], now: f64) -> Value {
    if windows.is_empty() {
        return Value::Null;
    }
    let word = crate::modes::family_word(family, s);
    match counts.read(windows, now) {
        Err(why) => windows.iter().map(|(w, _)| (w.clone(), json!({"requests": null, "why": why}))).collect::<Map<_, _>>().into(),
        Ok(by_span) => windows.iter().map(|(w, secs)| {
            let row = match by_span.get(secs) {
                Some(by) => json!({"requests": by.iter().filter(|(p, _)| crate::modes::family_word(p, s) == word).map(|(_, n)| n).sum::<usize>(),
                                   "why": null}),
                None => json!({"requests": null, "why": "pace request window changed during production"}),
            };
            (w.clone(), row)
        }).collect::<Map<_, _>>().into(),
    }
}

fn stated_points<'a>(rows: &'a [crate::stated::Reading], family: &str, member: &Value, hours: f64) -> Vec<&'a crate::stated::Reading> {
    let (key, label) = (text(&member["key"]), text(&member["label"]));
    let word = crate::stated::family_word(family);
    let label_of = |window: &str| match window { "5h" => "5h", "daily" => "1d", "weekly" => "7d", "monthly" => "30d", _ => "" };
    let mut out: Vec<&crate::stated::Reading> = rows.iter().filter(|r| {
        let acct = r.account.as_str();
        r.family == word && (acct == key || acct == label || label.ends_with(&format!(" {acct}")) || key == measured_key(acct))
            && kernel::label_hours(&json!(label_of(&r.window))) == Some(hours)
    }).collect();
    out.sort_by(|a, b| a.read_at.total_cmp(&b.read_at));
    out
}

/// A console's remaining percentage pasted as used, then corrected. The ledger
/// has no correction id: only skip a complementary pair for pace when adjacent
/// native samples independently confirm the correction and rule out a reset.
fn corrected_pastes(said: &[&crate::stated::Reading], native: &[Point], breaks: &[f64], cfg: &fold::FoldCfg, now: f64) -> Vec<f64> {
    let mut skip = Vec::new();
    if said.len() < 2 || cfg.week_s != WINDOW_H * kernel::HOUR { return skip; }
    // A countdown rounded to whole hours can differ from the native deadline
    // by up to an hour. Require both samples within that same precision bound.
    let pts = fold::sorted(native);
    for (i, pair) in said.windows(2).enumerate() {
        let (a, b) = (pair[0], pair[1]);
        let Some(reset) = a.resets_at else { continue };
        if a.source != "owner-paste" || b.source != a.source || a.account != b.account
            || a.by.as_deref().is_none_or(|by| by.trim().is_empty()) || b.by != a.by || b.resets_at != Some(reset)
            || b.read_at <= a.read_at || b.read_at - a.read_at > cfg.tol_s || a.used_pct + b.used_pct != 100.0 {
            continue;
        }
        let j = pts.partition_point(|p| p.0 < a.read_at);
        if j == 0 || j == pts.len() { continue; }
        let (before, after) = (pts[j - 1], pts[j]);
        let Some(deadline) = before.2 else { continue };
        if after.0 <= b.read_at || after.0 > now || after.0 - before.0 > kernel::HOUR
            || i > 0 && said[i - 1].read_at >= before.0 || said.get(i + 2).is_some_and(|r| r.read_at <= after.0)
            || after.2 != before.2 || deadline <= after.0 || reset <= after.0 || (deadline - reset).abs() > kernel::HOUR
            || fold::straddles_break(before.0, after.0, breaks) { continue; }
        if before.1 == b.used_pct && after.1 >= before.1 && after.1 - before.1 <= cfg.drop_pct && a.used_pct > after.1 + cfg.drop_pct {
            skip.extend([a.read_at, b.read_at]);
        }
    }
    skip
}

#[allow(clippy::too_many_arguments)]
fn fold_pool(root: &Path, counts: &mut RequestCounts, cfg: &Cfg, family: &str, p: &mut Value, members: &[Value], kept_out: &[Value], facts: &Facts, prior: Option<&Value>, now: f64) {
    let hours = n(&p["window_h"]).unwrap_or_else(|| cfg.window_h(family));
    let fcfg = cfg.fold_cfg(hours);
    let named: Vec<String> = p["members"].as_array().into_iter().flatten().map(text).collect();
    let ours: Vec<Value> = members.iter().filter(|m| named.contains(&text(&m["label"]))).cloned().collect();
    let (sizes, _) = kernel::sizes(&ours, &cfg.plan_weights);
    let (all_sizes, _) = kernel::sizes(&ours.iter().chain(kept_out).cloned().collect::<Vec<_>>(), &cfg.plan_weights);
    let account = |m: &Value, sizes: &BTreeMap<String, f64>| {
        let key = text(&m["key"]);
        let mut series = facts.series.get(&key).cloned().unwrap_or_default();
        let w = kernel::window_of(m, hours).cloned().unwrap_or(Value::Null);
        if let (Some(at), Some(used)) = (n(&m["observed_at"]), n(&w["used_pct"])) {
            if series.last().is_none_or(|l| at > l.0) { series.push((at, used, n(&w["reset_at"]))); }
        }
        // The STATED readings of this member's window (crate::stated): a reading a person stated joins the series, so the
        // fold's newest point is the newest reading of either kind.
        let said = stated_points(&facts.stated, family, m, hours);
        let multiplier_ends = crate::modes::multiplier_ends(
            &cfg.settings, family, Some(&key), m["label"].as_str(), m["login_digest"].as_str(),
        );
        let corrected_pastes = corrected_pastes(&said, &series, &multiplier_ends, &fcfg, now);
        let stated = said.last().map(|r| json!({"read_at": r.read_at, "source": r.source, "by": r.by}));
        if !said.is_empty() {
            series.extend(said.iter().map(|r| (r.read_at, r.used_pct, r.resets_at)));
            series.sort_by(|a, b| a.0.total_cmp(&b.0));
        }
        let newest_said = stated.as_ref().is_some_and(|s| series.last().map(|p| p.0) == n(&s["read_at"]));
        let takeable = if m["usable"].is_null() { m["last_usable"].clone() } else { m["usable"].clone() };
        let why = [&m["unusable_why"], &m["last_unusable_why"], &w["why"]].into_iter().find(|v| truthy(v)).cloned().unwrap_or(Value::Null);
        fold::Account {
            stated,
            quota_read_issue: if newest_said { Value::Null } else { m["quota_read_issue"].clone() },
            reset_rule: m["reset_rule"].clone(),
            size: sizes.get(&key).copied(),
            size_why: if sizes.contains_key(&key) { Value::Null } else { json!(kernel::unsized_why(m)) },
            credit_pct: n(&m["credit_pct"]),
            aged: w["aged"] == true && !newest_said,
            drawn: m["drawn"].clone(),
            own_history: m["assumable"] == true,
            meters: m["windows"].as_array().into_iter().flatten().filter(|x| x.is_object() && **x != w && x["kind"] != w["kind"])
                .map(|x| { let mut x = x.clone(); x["read_at"] = json!(n(&m["observed_at"])); x }).collect(),
            multiplier_ends, corrected_pastes,
            label: text(&m["label"]), source: m["source"].clone(), takeable, why, series, key,
        }
    };
    let accounts: Vec<fold::Account> = ours.iter().map(|m| account(m, &sizes)).collect();
    let keys: Vec<&str> = accounts.iter().map(|a| a.key.as_str()).collect();
    let live: Vec<&Value> = ours.iter().filter(|m| m["current"] == true && keys.contains(&m["key"].as_str().unwrap_or_default())).collect();
    let claude_base = (family == "anthropic").then(|| facts.claude.as_ref().and_then(|c| claude::base(c, &keys))).flatten();
    let base = claude_base.or_else(|| (live.len() == 1).then(|| json!({"key": live[0]["key"], "at": n(&live[0]["observed_at"]), "source": "the pane host's active account"})));
    let prior_base = prior.map(|x| x["fold"]["base"].clone()).unwrap_or(Value::Null);
    spent::spend_used_resets(root, cfg, family, &mut p["limit_resets"], &accounts, prior.map(|x| &x["limit_resets"]), now);
    let held = p["limit_resets"]["accounts"].as_array().cloned().unwrap_or_default();
    let ledger = ledger_requests(counts, &cfg.settings, family, &fcfg.windows, now);
    let fig = fold::fold(&accounts, now, &fcfg, base, &prior_base, &held, ledger);
    if let Some(rate) = n(&fig["dry"]["pct_per_h"]) {
        let word = text(&fig["dry"]["window"]);
        p["actual_pct_per_h"] = json!(rate);
        if let Some((_, secs)) = fcfg.windows.iter().find(|w| w.0 == word) {
            p["burn_span_h"] = json!(*secs as f64 / kernel::HOUR);
            p["rate_basis"] = json!(kernel::RATE_BASIS.replace("{}", &word));
        }
    }
    let held_rows: Vec<Value> = kept_out.iter().map(|m| fold::account(&account(m, &all_sizes), now, &fcfg, None)).collect();
    let pool_rows = fig["accounts"].as_array().cloned().unwrap_or_default();
    let name = text(&p["name"]);
    if let Some(walk) = holds::walk(cfg, &name, &pool_rows, &held_rows, n(&fig["dry"]["pct_per_h"]), now, hours) {
        p["order_walk"] = walk;
    }
    p["fold"] = fig;
}

/// Whether an account of these pools was ever read: one is counted now, or was before it was lost. The UNKNOWN row a
/// reader that had not run yet left behind counts none, and is no account.
fn stood<'a>(mut pools: impl Iterator<Item = &'a Value>) -> bool {
    pools.any(|p| n(&p["accounts"]).is_some_and(|count| count > 0.0) || p["lost"] == true)
}

/// Whether a family with no pool has nothing set up: its reader ran and said no reason, no account is kept out by a hold,
/// and the record held no pool of it before. Where a pool stood, the account is lost and the pool stays, UNKNOWN.
fn none_set_up(why: Option<&str>, held: bool, stood: bool) -> bool {
    why.is_none() && !held && !stood
}

/// The setting that rests the reader of `family`'s record, where that record is not there: a reader that is off leaves
/// none, and that is no failed read. The pane host's reader also rests where no seat stands in Orca.
fn reader_rests(root: &Path, s: &Settings, facts: &Facts, family: &str) -> Option<&'static str> {
    match family {
        "anthropic" | "codex" => None,
        "devin" | "kimi" => s.meter_off("moneyread.enabled").filter(|_| facts.money.is_none()),
        _ if facts.orca.is_some() => None,
        _ => s.meter_off("orcaread.enabled").or_else(|| (!fleetd_bones::panehost::orca_used(root)).then_some("seats.pane_host")),
    }
}

pub fn produce(root: &Path, user: &Path, s: &Settings, now: f64, prior: Option<&Value>, held: &mut Histories) -> Value {
    let cfg = Cfg::of(s);
    let mut facts = Facts::acquire(root, user, s, &cfg, now, held);
    let mut counts = RequestCounts { index: &mut held.requests, path: root.join("proxy-usage.jsonl"), got: None };
    let old: BTreeMap<(String, String, String), &Value> = prior.and_then(|p| p["pools"].as_array()).into_iter().flatten()
        .map(|p| ((text(&p["family"]), text(&p["scope"]), text(&p["pool_id"])), p)).collect();
    let (mut pools, mut families) = (Vec::<Value>::new(), Map::new());
    for family in FAMILIES {
        let rests = reader_rests(root, s, &facts, family);
        let (accounts, why) = match family {
            _ if rests.is_some() => (if family == "antigravity" { adapters::agy_accounts(&cfg, &facts, now, true) } else { vec![] }, None),
            "anthropic" => claude::accounts(&cfg, &mut facts, now),
            "codex" => adapters::codex(&cfg, &mut facts, now),
            "devin" => adapters::devin(&cfg, &mut facts, now),
            "kimi" => adapters::kimi(&cfg, &mut facts, now),
            _ => adapters::longtail(&cfg, &mut facts, now, family),
        };
        // An account a hold keeps out of the switch pool is in no pool's sum; its shared pool's walk still counts it.
        let (kept_out, accounts): (Vec<Value>, Vec<Value>) = accounts.into_iter().partition(|a| a["held"] == true);
        let grouped = kernel::group(family, accounts, &cfg);
        let own_meter = |members: &Vec<Value>| members.iter().any(|m| n(&m["pace_hours"]).is_some());
        let shared = grouped.iter().filter(|((scope, _), members)| scope == kernel::SHARED && !own_meter(members)).count();
        let mut current: Vec<(Value, bool)> = Vec::new();
        for ((scope, pool_id), members) in &grouped {
            let name = if scope == kernel::SHARED || truthy(&members[0]["home_project"]) { pool_id.clone() } else { text(&members[0]["pool"]) };
            let pace_hours = members.iter().find_map(|m| n(&m["pace_hours"]));
            let identity = (family.to_owned(), scope.clone(), pool_id.clone());
            let owner_resets = (scope == kernel::SHARED && shared == 1 && pace_hours.is_none()).then(|| {
                let get = |kind: &str| cfg.banked_resets.get(&format!("{family}:{kind}")).map_or(Value::Null, |d| json!({"count": d.0, "valid_until": d.1}));
                json!({"weekly": get("weekly"), "fable": get("fable")})
            });
            let horizon = (family == "anthropic").then(|| facts.claude.as_ref().map(|c| c.horizon.clone())).flatten().filter(|h| !h.is_null());
            let hours = pace_hours.or_else(|| kernel::named_window(scope, members, cfg.window_h(family))).unwrap_or_else(|| cfg.window_h(family));
            let args = kernel::PoolArgs { name, family, hours, why: why.clone(),
                horizon: horizon.as_ref(), prior: old.get(&identity).copied(), scope, pool_id: pool_id.clone(), owner_resets };
            let mut p = kernel::pool_pace(&cfg, args, members, now);
            p["keys"] = json!(members.iter().map(|m| m["key"].clone()).collect::<Vec<_>>());
            let mut fams: Vec<String> = members.iter().flat_map(|m| m["families"].as_array().cloned().unwrap_or_default()).map(|f| text(&f)).collect();
            fams.sort();
            fams.dedup();
            p["families"] = json!(fams);
            // The seats each member names as drawing it (the Devin reader's per-meter seats), and the reader's dated wall
            // when every member is walled: the pool is walled until the soonest of them lifts.
            if members.iter().any(|m| m["drawn_by"].is_array()) {
                let mut drawn: Vec<String> = members.iter().flat_map(|m| m["drawn_by"].as_array().cloned().unwrap_or_default()).map(|f| text(&f)).collect();
                drawn.sort();
                drawn.dedup();
                p["drawn_by"] = json!(drawn);
            }
            // The meter of an account split by model (the Devin reader's `meter` and its free words), when every member
            // names the same one: crate::modes `meter_draws` lands each seat on the meter its model spends.
            if let Some(meter) = members[0]["meter"].as_str().filter(|m| members.iter().all(|x| x["meter"].as_str() == Some(m))) {
                p["meter"] = json!(meter);
                p["meter_models"] = members[0]["meter_models"].clone();
            }
            let walls: Vec<f64> = members.iter().filter_map(|m| n(&m["walled_until"])).collect();
            if !walls.is_empty() && walls.len() == members.len() {
                p["walled_until"] = json!(walls.iter().copied().fold(f64::INFINITY, f64::min));
            }
            if family == "antigravity" && members.len() == 1 && truthy(&members[0]["quota_group"]) && p["accounts"] == 1 {
                p["quota_group"] = members[0]["quota_group"].clone();
                p["source"] = members[0]["source"].clone();
                if truthy(&members[0]["account"]) {
                    p["account"] = members[0]["account"].clone();
                }
            }
            let mut projects: Vec<String> = members.iter().filter_map(|m| m["home_project"].as_str().map(str::to_owned)).collect();
            projects.sort();
            if let Some(first) = projects.first() {
                p["homed"] = json!(true);
                p["project"] = json!(first);
            }
            let beside: &[Value] = if scope == kernel::SHARED && shared == 1 && pace_hours.is_none() { &kept_out } else { &[] };
            fold_pool(root, &mut counts, &cfg, family, &mut p, members, beside, &facts, old.get(&identity).copied(), now);
            if let (true, Some(c)) = (family == "anthropic", facts.claude.as_ref()) {
                // Between gauge fires: the switch's own rule over the pool's members and their carried switch answers.
                if let Some(projection) = claude::projected_failover(&cfg, &p, c, now) {
                    claude::projected_switch_why(&mut p, &projection);
                    claude::unreachable_resets(&mut p, &projection);
                    p["failover_projection"] = projection;
                }
            }
            if pace_hours.is_some() { p["own_meter"] = json!(true); }
            current.push((p, pace_hours.is_some()));
        }
        // A reader that ran and named no account, where the record held no pool of the family either, has nothing set up:
        // no pool. Where a pool stood before, the account is lost and the pool stays, UNKNOWN.
        let stood = stood(old.iter().filter(|(k, _)| k.0 == family).map(|(_, p)| *p));
        // Under `proxy.provider` none the pool the proxy feeds is not asked for, so its reader's reason is no fault; a
        // pool that stood before stays UNKNOWN all the same.
        let unasked = family == "codex" && s.text(fleetd_infra::parts::PROXY) == "none";
        if current.is_empty() && (why.as_deref() == Some(NO_ACCOUNT) || none_set_up(why.as_deref().filter(|_| !unasked), !kept_out.is_empty(), stood)) {
            families.insert(family.into(), unknown_pool(family, &json!(NO_ACCOUNT), &json!(now)));
            continue;
        }
        if current.is_empty() {
            let gone = || match rests {
                Some(key) => format!("an account was read before; its reader is off now ({key})"),
                None if stood => "an account was read before and is not listed now".into(),
                None => "no account read".into(),
            };
            let mut pool = unknown_pool(family, &json!(why.unwrap_or_else(gone)), &json!(now));
            // Kept on the row, so the next round still knows an account stood here.
            if stood { pool["lost"] = json!(true); }
            current.push((pool, false));
        }
        let mut main: Vec<&Value> = current.iter().filter(|(p, alt)| p["scope"] == kernel::SHARED && !alt).map(|(p, _)| p).collect();
        if main.is_empty() { main = current.iter().filter(|(p, _)| p["scope"] == kernel::SHARED).map(|(p, _)| p).collect(); }
        let canonical = if main.len() == 1 { main[0].clone() } else { unknown_pool(family, &json!(SPLIT_AUTHORITY_WHY), &json!(now)) };
        families.insert(family.into(), canonical);
        pools.extend(current.into_iter().map(|(p, _)| p));
    }
    let authority = pools.iter().filter_map(|p| n(&p["authority_until"])).reduce(f64::min);
    let valid = pools.iter().flat_map(|p| ["authority_until", "next_reset_at", "horizon_at", "evidence_until"].map(|k| n(&p[k])))
        .flatten().filter(|t| *t > now).reduce(f64::min);
    json!({"v": CACHE_VERSION, "ts": now, "config": configuration(s), "fresh_until": now + cfg.max_age_s, "policy": facts.policy,
           "pools": pools, "families": families, "authority_until": authority, "valid_until": valid})
}

fn prior_from_doc(doc: Value, s: &Settings, now: f64) -> Option<Value> {
    let fresh = n(&doc["ts"]).is_some_and(|t| t <= now) && n(&doc["fresh_until"]).is_some_and(|u| now <= u);
    (doc["v"] == CACHE_VERSION && fresh && doc["config"] == configuration(s).as_str()).then_some(doc)
}

fn prior(path: &Path, s: &Settings, now: f64) -> Option<Value> {
    let max = s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64;
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, max, false).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    prior_from_doc(doc, s, now)
}

/// One production at `now` from the facts beneath `root` (the fleet global dir), its histories read whole, written to
/// `planner.pace_record` in one rename under the writers' lock (`lock_path`): a harness's one act at a fixed clock. The
/// standing producer is the clock's body (`Pass`). -> the record, or why it did not publish.
pub fn publish(root: &Path, now: f64) -> Result<Value, String> {
    publish_from(root, &user_home(), now)
}

/// The fleet user's home (`HOME`): where `~` in a path setting points, and whose `~/.claude` is the default login.
pub fn user_home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

pub fn publish_from(root: &Path, user: &Path, now: f64) -> Result<Value, String> {
    let s = Settings::load(root).map_err(|why| format!("settings unread ({why})"))?;
    let mut histories = Histories::new(&s);
    let deltas: Vec<(PathBuf, fleetd_infra::tail::Delta)> = Histories::paths(root, &s, user).into_iter().filter_map(|p| {
        let delta = fleetd_infra::tail::Tail::new(&p).read(u64::MAX).ok()?;
        Some((p, delta))
    }).collect();
    histories.feed(root, &s, user, &deltas);
    let path = s.path(root, "planner.pace_record");
    let _held = locked(&path, true)?;
    write(root, user, &s, &path, now, &mut histories)
}

pub fn lock_path(record: &Path) -> PathBuf {
    let mut name = record.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    record.with_file_name(name)
}

/// Take the writers' lock: waiting up to 30 s when `wait`, else at once or `busy`.
fn locked(record: &Path, wait: bool) -> Result<fleetd_infra::fs::LockGuard, String> {
    let lock = lock_path(record);
    if let Some(dir) = lock.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let got = if wait {
        fleetd_infra::fs::LockGuard::exclusive_until(&lock, std::time::Instant::now() + Duration::from_secs(30), Duration::from_millis(50))
    } else {
        fleetd_infra::fs::LockGuard::try_exclusive(&lock)
    };
    got.map_err(|e| match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => format!("busy: {} is held", lock.display()),
        _ => format!("{} not taken ({e})", lock.display()),
    })
}

/// One production written to `path` in one rename; the caller holds the writers' lock.
fn write(root: &Path, user: &Path, s: &Settings, path: &Path, now: f64, histories: &mut Histories) -> Result<Value, String> {
    write_with_prior(root, user, s, path, now, prior(path, s, now), histories)
}

// writes: fleet's own
fn write_with_prior(root: &Path, user: &Path, s: &Settings, path: &Path, now: f64, prior_doc: Option<Value>, histories: &mut Histories) -> Result<Value, String> {
    let record = produce(root, user, s, now, prior_doc.as_ref(), histories);
    let bytes = fleetd_infra::json::encode_compact_sorted(&record).map_err(|e| format!("record unencodable: {e}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    fleetd_infra::fs::replace_atomic(path, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 })
        .map_err(|e| format!("record not written ({e})"))?;
    Ok(record)
}


pub const PASS_ID: &str = "timer:pass:pace";
pub const PASS_DOC: &str = "the common capacity record's producer (planner.pace_record): every family's facts paced into one record, \
                            on its inputs' change and its own transitions";

fn records(root: &Path, s: &Settings) -> Vec<PathBuf> {
    let (state, codex) = (root.join(".state"), root.join("codex"));
    let mut out: Vec<PathBuf> = ["codex-runway.json".to_owned(), "codex-pool-budget.json".into(), crate::orcaread::RECORD_NAME.into(),
                                 crate::autoswitch::STATE_FILE.into(), "claude-pace5h.json".into(), "pace-horizon.json".into(),
                                 s.text("autoswitch.agy_usage_record")]
        .iter().filter(|n| !n.is_empty()).map(|n| state.join(n)).collect();
    out.extend([s.path(root, "planner.money_record"), codex.join(CODEX_POLICY), codex.join(CODEX_STATE),
                s.path(root, "planner.accounts_file"), root.join(crate::settings::OVERRIDES), crate::stated::path(root)]);
    out.sort();
    out.dedup();
    out
}

pub struct Pass {
    root: PathBuf,
    /// The fleet user's home, where `~` in a path setting points.
    user: PathBuf,
    histories: Option<Histories>,
    /// An input moved since the last production.
    moved: bool,
    /// Why the last run held off, said once as an event.
    held_why: Option<String>,
    /// Stat-keyed metadata and decoded doc of the last held `even-pace.json`.
    held_meta: cache::HeldPaceCache,
}

impl Pass {
    pub fn new(root: &Path) -> Pass {
        Pass { root: root.to_path_buf(), user: user_home(), histories: None, moved: false, held_why: None, held_meta: cache::HeldPaceCache::default() }
    }

    /// What wakes it: each record a production reads (`File`) and each history it paces from (`Ledger`, whose appended
    /// lines the clock hands it), resolved by the settings at the mount.
    pub fn inputs(root: &Path) -> Vec<Input> {
        let s = Settings::load(root).unwrap_or_else(|_| Settings::empty());
        let mut out: Vec<Input> = records(root, &s).into_iter().map(Input::File).collect();
        out.extend(Histories::paths(root, &s, &user_home()).into_iter().map(Input::Ledger));
        out
    }

    pub fn first(root: &Path) -> Duration {
        const PACELOOP_FIRST_S: f64 = 30.0;
        let first_s = paceloop_min_gap_s(root).min(PACELOOP_FIRST_S);
        safe_secs(first_s, 0.0, 86_400.0, 0.0)
    }

    fn hold_off(&mut self, ctx: &mut Ctx, why: String) -> Outcome {
        if self.held_why.as_deref() != Some(why.as_str()) {
            ctx.emit("pace.held", PASS_ID, json!({"why": why}));
            self.held_why = Some(why);
        }
        Outcome::Unchanged
    }

    fn run_with_settings(&mut self, ctx: &mut Ctx, mut load: impl FnMut(&Path) -> Result<Settings, String>) -> Outcome {
        const RETRY: Duration = Duration::from_secs(1);
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let mut settings = |ctx: &mut Ctx| {
            load(&self.root).map_err(|why| {
                // The clock has consumed a due deadline; a transient read failure may not signal a file change.
                ctx.wake_in(RETRY);
                Outcome::Failed(format!("settings unread ({why})"))
            })
        };
        let s = match settings(ctx) {
            Ok(s) => s,
            Err(outcome) => return outcome,
        };
        // Every run folds what the clock handed it, so the windows stay whole whether or not this run produces.
        self.histories
            .get_or_insert_with(|| {
                Histories::new(&s).with_requests_checkpoint(self.root.join(".state/pace-requests-cursor.bin"))
            })
            .feed(&self.root, &s, &self.user, &ctx.deltas);
        self.moved |= ctx.trigger.starts_with("file:") || ctx.trigger.starts_with("ledger:");
        if s.get("paceloop.enabled") == false {
            return self.hold_off(ctx, "paceloop.enabled is off: the producer writes nothing".into());
        }
        if ctx.more_due() {
            // The clock cut a history's read at its bound and runs this again for the rest: a production now would pace
            // from part of a history.
            return Outcome::Unchanged;
        }
        let path = s.path(&self.root, "planner.pace_record");
        // The writers' lock first, never waited on (the clock thread runs every job): busy, try again in a second.
        let _lock = match locked(&path, false) {
            Ok(guard) => guard,
            Err(why) => {
                ctx.wake_in(RETRY);
                return if why.starts_with("busy") { Outcome::Unchanged } else { Outcome::Failed(why) };
            }
        };
        // The settings again under the lock: a record path moved meanwhile is the next turn's, under its own lock.
        let s = match settings(ctx) {
            Ok(s) => s,
            Err(outcome) => return outcome,
        };
        if s.path(&self.root, "planner.pace_record").as_os_str() != path.as_os_str() {
            ctx.wake_in(RETRY);
            return Outcome::Unchanged;
        }
        if s.get("paceloop.enabled") == false {
            return self.hold_off(ctx, "paceloop.enabled is off: the producer writes nothing".into());
        }
        self.held_why = None;
        let (slack, gap) = (REFRESH_SLACK_S, paceloop_min_gap_s(&self.root));
        let (mut held, mut held_doc) = fleetd_bones::clock::note_spent("held_pace", || self.held_meta.load(&path, &s, now));
        let due = match held {
            None => true,
            Some((ts, until, fresh)) => until.is_some_and(|u| u > ts && now >= u + slack) || fresh.is_some_and(|f| now >= f)
                || (self.moved && now - ts >= gap),
        };
        let mut outcome = Outcome::Unchanged;
        if due {
            let prior_doc = match held_doc.take() {
                Some(doc) => prior_from_doc((*doc).clone(), &s, now),
                None => fleetd_bones::clock::note_spent("prior_pace", || prior(&path, &s, now)),
            };
            let histories = self.histories.as_mut().expect("made above");
            match fleetd_bones::clock::note_spent("produce", || write_with_prior(&self.root, &self.user, &s, &path, now, prior_doc, histories)) {
                Ok(record) => {
                    self.moved = false;
                    let meta = (n(&record["ts"]).unwrap_or(now), n(&record["valid_until"]), n(&record["fresh_until"]));
                    held = Some(meta);
                    self.held_meta.store(&path, now, meta, record);
                    outcome = Outcome::Changed;
                }
                Err(why) => {
                    ctx.wake_in(safe_secs(PACELOOP_POLL_S, 1.0, 86_400.0, 60.0));
                    return Outcome::Failed(why);
                }
            }
        }
        let next = held.and_then(|(ts, until, fresh)| {
            [until.filter(|u| *u > ts).map(|u| u + slack), fresh, self.moved.then_some(ts + gap)].into_iter().flatten().reduce(f64::min)
        });
        if let Some(at) = next {
            ctx.wake_in(safe_secs(at - now, 1.0, 86_400.0 * 365.0, 60.0));
        }
        outcome
    }

    fn run_with_dedup_settings(&mut self, ctx: &mut Ctx, mut load: impl FnMut(&Path) -> Result<Settings, String>) -> Outcome {
        let mut dedup = cache::SettingsDedup::default();
        self.run_with_settings(ctx, |root| dedup.load(root, &mut load))
    }
}

fn safe_secs(secs: f64, min: f64, max: f64, fallback: f64) -> Duration {
    let clamped = if secs.is_finite() { secs.clamp(min, max) } else { fallback };
    fleetd_infra::time::safe_duration_secs(clamped)
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        self.run_with_dedup_settings(ctx, Settings::load)
    }

}

#[cfg(test)]
mod clock_tests {
    //! Deadline-only probes of the standing publisher through the real clock.

    use super::*;
    use fleetd_bones::Bones;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::time::Instant;

    const OLD: &str = ".state/old-pace.json";
    const NEW: &str = ".state/new-pace.json";

    struct Turn {
        trigger: String,
        began: Instant,
        outcome: Outcome,
        records: [bool; 2],
    }

    struct Probe<F> {
        pass: Pass,
        load: F,
        seen: mpsc::Sender<Turn>,
    }

    impl<F: FnMut(&Path) -> Result<Settings, String> + Send> Body for Probe<F> {
        fn run(&mut self, ctx: &mut Ctx) -> Outcome {
            let began = Instant::now();
            let outcome = self.pass.run_with_settings(ctx, &mut self.load);
            let records = [OLD, NEW].map(|name| self.pass.root.join(name).is_file());
            let _ = self.seen.send(Turn {
                trigger: ctx.trigger.clone(),
                began,
                outcome: outcome.clone(),
                records,
            });
            outcome
        }
    }

    fn settings(root: &Path, path: &str) {
        let doc = json!({"planner.pace_record": path});
        fs::write(root.join(crate::settings::OVERRIDES), doc.to_string()).unwrap();
    }

    fn exercise(
        load: impl FnMut(&Path) -> Result<Settings, String> + Send + 'static,
        first: impl FnOnce(Outcome),
        next: &str,
    ) {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let root = std::env::temp_dir().join(format!(
            "g5-pub-clock-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        settings(&root, OLD);
        let bones = Bones::start(&root).unwrap();
        let (seen, rx) = mpsc::channel();
        let pass = Pass::new(&root);
        bones
            .mount(
                PASS_ID,
                fleetd_bones::clock::Mount {
                    // No watched inputs: only a deadline set by the publisher can retry the first turn.
                    inputs: vec![],
                    due_in: Some(Duration::ZERO),
                    at_start: false,
                    doc: "synthetic publisher clock probe".into(),
                    body: Box::new(Probe { pass, load, seen }),
                },
            )
            .unwrap();
        let turn = || {
            rx.recv_timeout(Duration::from_secs(10))
                .expect("publisher deadline did not run")
        };
        let before = turn();
        assert_eq!(before.trigger, "deadline");
        first(before.outcome);
        assert_eq!(
            before.records,
            [false, false],
            "neither record may be written on the rejected turn"
        );
        let after = turn();
        assert_eq!(after.trigger, "deadline");
        assert!(
            after.began.duration_since(before.began) >= Duration::from_secs(1),
            "the retry must not spin"
        );
        assert_eq!(after.outcome, Outcome::Changed);
        assert_eq!(after.records, [next == OLD, next == NEW]);

        let s = Settings::load(&root).unwrap();
        let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs_f64();
        let max = s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64;
        assert!(crate::pools::read_pools(&s.path(&root, "planner.pace_record"), now, max, 2400.0, None).is_ok(), "the record reads");
        bones.stop();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_record_path_change_under_the_lock_writes_neither_path_until_the_next_deadline() {
        let mut loads = 0;
        exercise(
            move |root| {
                loads += 1;
                if loads == 2 {
                    let attempt =
                        fleetd_infra::fs::LockGuard::try_exclusive(&lock_path(&root.join(OLD)));
                    assert!(matches!(attempt, Err(e) if e.kind() == std::io::ErrorKind::WouldBlock));
                    settings(root, NEW);
                }
                Settings::load(root)
            },
            |outcome| assert_eq!(outcome, Outcome::Unchanged),
            NEW,
        );
    }

    #[test]
    fn a_transient_settings_read_error_rearms_the_deadline_at_either_load() {
        for failing_load in [1, 2] {
            let mut loads = 0;
            exercise(
                move |root| {
                    loads += 1;
                    if loads != failing_load {
                        return Settings::load(root);
                    }
                    fs::write(root.join(crate::settings::OVERRIDES), b"{").unwrap();
                    let failed = Settings::load(root);
                    settings(root, OLD);
                    failed
                },
                |outcome| {
                    assert!(
                        matches!(outcome, Outcome::Failed(why) if why.starts_with("settings unread"))
                    )
                },
                OLD,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Dec 28 07:47 UTC: the fifth tick and a corrected used/remaining inversion.
    #[test]
    fn weekly_refill_survives_a_tick_and_a_bounded_paste_correction() {
        let day = 1_798_416_000.0;
        let now = day + 28039.0;
        let old = Some(day + 5.0 * 86400.0 + 80711.0);
        let next = Some(day + 7.0 * 86400.0 + 303.0);
        let native = vec![(now - 86400.0, 6.0, old), (day - 960.0, 29.0, old),
            (day + 862.0, 0.0, next), (day + 10020.0, 1.0, next), (day + 11820.0, 2.0, next),
            (day + 13620.0, 3.0, next), (day + 17220.0, 4.0, next), (day + 26220.0, 4.0, next), (now, 5.0, next)];
        let paste = |at, used| crate::stated::Reading {
            family: "codex".into(), family_said: "codex".into(), account: "a".into(), window: "weekly".into(),
            used_pct: used, resets_at: Some(day + 7.0 * 86400.0 - 1943.0), read_at: day + at,
            source: "owner-paste".into(), by: Some("reader".into()), seats: vec![], note: Some("supersedes previous".into()),
        };
        let settings = Settings::from_doc(Map::new());
        let run = |stated| {
            let facts = Facts { policies: Ok(()), policy: Value::Null, codex: None, money: None, money_rows: vec![],
                orca: None, longtail_rows: vec![], series: BTreeMap::from([("a".into(), native.clone())]), stated,
                devin_meters: vec![], claude: None, agy: None };
            let mut held = Histories::new(&settings);
            let mut counts = RequestCounts { index: &mut held.requests, path: PathBuf::new(), got: Some(Ok(Counts::new())) };
            let mut p = json!({"members":["a"], "state":"AHEAD", "window_h":168});
            let m = json!({"label":"a", "key":"a", "capacity_weight":1, "usable":true});
            fold_pool(Path::new("."), &mut counts, &Cfg::of(&settings), "codex", &mut p, &[m], &[], &facts, None, now);
            p
        };
        let raw = run(vec![]);
        let pair = || vec![paste(26857.0, 96.0), paste(26871.0, 4.0)];
        let corrected = run(pair());
        let burn = |p| crate::pools::Pool::of(p, now, None, None).burn_pct_h;
        assert_eq!((burn(&raw), burn(&corrected)), (Some(0.662), Some(0.662)));
        assert_eq!(corrected["burn_span_h"], json!(24.0));
        assert_eq!(corrected["fold"]["pace"], raw["fold"]["pace"]);
        let pastes = pair();
        let said = pastes.iter().collect::<Vec<_>>();
        let cfg = Cfg::of(&settings).fold_cfg(WINDOW_H);
        assert!(corrected_pastes(&said, &native, &[day + 26860.0], &cfg, now).is_empty());
        assert!(corrected_pastes(&said, &native[..native.len()-1], &[], &cfg, now).is_empty());
        let mut changed = native.clone();
        changed.last_mut().unwrap().2 = Some(now + cfg.week_s);
        assert!(corrected_pastes(&said, &changed, &[], &cfg, now).is_empty());
        let mut ambiguous = pair();
        ambiguous[1].by = Some("other".into());
        assert_ne!(run(ambiguous)["fold"]["pace"], raw["fold"]["pace"]);
    }

    // danger: reached-people: `fleet burn` refuses a just-filled pool as malformed for the first hours of its week.
    #[test]
    fn a_just_filled_pool_is_still_admitted_by_the_reader() {
        let now = 1_798_600_000.0;
        let cfg = Cfg::of(&Settings::from_doc(Map::new()));
        // `filled` accounts of two were refilled a quarter of an hour ago; each burned a point an hour before.
        let run = |filled: usize| {
            let (mut members, mut series) = (Vec::new(), BTreeMap::new());
            for (i, key) in ["a", "b"].into_iter().enumerate() {
                let fresh = i < filled;
                let points: Vec<Point> = (0..=100).rev().map(|q| {
                    let h = f64::from(q) * 0.25;
                    if fresh && h <= 0.25 { (now - h * 3600.0, 0.0, Some(now + 167.0 * 3600.0)) }
                    else { (now - h * 3600.0, 60.0 - h, Some(now + 90.0 * 3600.0)) }
                }).collect();
                let (rate, why) = adapters::window_rate(&cfg, &points, now, &[]);
                let last = points[points.len() - 1];
                let week = kernel::window(&json!("7d"), Some(last.1), last.2, rate, why);
                let rec = json!({"effective_plan": {"state": "baseline"}});
                members.push(kernel::bound_account(&rec, key, key, vec![week], "codex pool", Some(true), true, None, json!({}), vec![],
                                                   Some(1.0), Some(true), Some(now + 3600.0)));
                series.insert(key.to_owned(), points);
            }
            let facts = Facts { policies: Ok(()), policy: Value::Null, codex: None, money: None, money_rows: vec![],
                orca: None, longtail_rows: vec![], series, stated: vec![], devin_meters: vec![], claude: None, agy: None };
            let args = kernel::PoolArgs { name: "codex pool".into(), family: "codex", hours: WINDOW_H, why: None, horizon: None,
                prior: None, scope: kernel::SHARED, pool_id: "codex pool".into(), owner_resets: None };
            let mut p = kernel::pool_pace(&cfg, args, &members, now);
            p["keys"] = json!(["a", "b"]);
            p["families"] = json!([]);
            let mut held = Histories::new(&cfg.settings);
            let mut counts = RequestCounts { index: &mut held.requests, path: PathBuf::new(), got: Some(Ok(Counts::new())) };
            fold_pool(Path::new("."), &mut counts, &cfg, "codex", &mut p, &members, &[], &facts, None, now);
            p
        };
        for filled in [2, 1] {
            let p = run(filled);
            assert!(crate::burn::reader_admits(&p, now), "{filled} filled: {p}");
            // The family row reads UNKNOWN until every account's pace reads, and keeps its 24 h span.
            assert_eq!((&p["state"], &p["why"], &p["burn_span_h"]), (&json!("UNKNOWN"), &json!("current burn UNKNOWN"), &json!(24.0)), "{filled} filled");
            let read = crate::pools::Pool::of(&p, now, None, None);
            assert_eq!((read.remaining_pct.is_some(), read.forecast.known), (true, filled == 1), "{filled} filled: {p}");        }
    }

    // danger: reached-people: an account that was there and is gone reads as never set up, and nobody is told its pool is unread.
    #[test]
    fn only_a_pool_that_never_stood_is_left_out() {
        assert!(none_set_up(None, false, false), "a reader that ran and named nothing");
        assert!(!none_set_up(None, false, true), "a pool that stood stays UNKNOWN");
        assert!(!none_set_up(None, true, false), "an account kept out by a hold");
        assert!(!none_set_up(Some("Codex watch-pass facts absent"), false, false), "a reader that did not run is unread");
        let unread = unknown_pool("codex", &json!("Codex watch-pass facts absent"), &json!(1.0));
        assert!(!stood([&unread].into_iter()), "a row left before the reader ran is no account");
        for was in [json!({"accounts": 2}), json!({"accounts": 0, "lost": true})] {
            assert!(stood([&was].into_iter()), "{was}");
        }
    }

    // danger: reached-people: an account that was read before is told as "none yet" because its reader is off.
    #[test]
    fn a_meter_switched_off_hides_no_account_that_stood() {
        let root = std::env::temp_dir().join(format!("g5-meters-none-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), r#"{"usage.meters": "none"}"#).unwrap();
        let s = Settings::load(&root).unwrap();
        let of = |prior: Option<&Value>| {
            let doc = produce(&root, &root, &s, 1000.0, prior, &mut Histories::new(&s));
            doc["pools"].as_array().unwrap().iter().filter(|p| p["family"] == "antigravity" || p["family"] == "devin").cloned().collect::<Vec<_>>()
        };
        assert!(of(None).is_empty(), "nothing was ever read here, so nothing is missing");
        let was = json!({"pools": [{"family": "antigravity", "scope": "shared", "pool_id": "antigravity pool", "accounts": 1}]});
        let now = of(Some(&was));
        assert_eq!((now.len(), &now[0]["family"], &now[0]["lost"]), (1, &json!("antigravity"), &json!(true)));
        assert!(now[0].to_string().contains("usage.meters"), "it says what is off: {}", now[0]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
