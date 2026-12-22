//! INCREMENTAL PACE FOLD: the pace series folds `capacity.native_history` incrementally by byte offset inside `Pass`
//! (`HistoryFold`), seeding at most `HISTORY_TAIL_BYTES` once on cold start (or rotation/truncation/window widening)
//! and reading only newly appended bytes thereafter, retaining points inside the widest configured pace window plus
//! each `(account, label)`'s latest anchor point before the cutoff.

use crate::orcaread::{self, epoch_ts, num, truthy};
use fleetd_bones::bnw::Tell;
use fleetd_bones::stack_pass::{broken_reading, LayerRow, LayerState, StackItem};
use fleetd_infra::time::{age_hm, pk_span};
use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_seats::host::ratelimits::identity;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Duty 2's kept Claude config copies, bound by the front: the user home -> each copy a pane host keeps.
pub type KeptCopies = Arc<dyn Fn(&Path) -> Vec<PathBuf> + Send + Sync>;

/// One keepalive start: the client's argv, its whole environment, the scratch config it runs in, and its bound.
#[derive(Clone, Debug)]
pub struct Start {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    pub timeout_s: f64,
}

/// How a start ended: its exit code (a signal as its negative, as Python's returncode) and its stderr, or its bound passed.
#[derive(Clone, Debug)]
pub enum Ended {
    Code(i32, String),
    TimedOut,
}

pub type Run = Arc<dyn Fn(&Start) -> Result<Ended, String> + Send + Sync>;

/// Duty 2's live census rows ({seat: [process row]}), bound by the front; None when this pass's census did not read
/// (its proc listing or a harness environ unread), so no account is called unused on an unread census.
pub type SeatRows = Arc<dyn Fn() -> Option<BTreeMap<String, Vec<Value>>> + Send + Sync>;

pub const RECORD_V: u64 = 1;
pub const NATIVE: &str = "anthropic";
const READ_STATUSES: [&str; 2] = ["allowed", "blocked"];
/// The organization refusal: an owner decision, never a lapsed token a keepalive would renew.
const ORG_REFUSED: [&str; 2] = ["oauth_not_allowed_for_organization", "not allowed for organization"];

/// The client's own sign-in-expiry warning: a login ending is the owner's renewal to make, never a keepalive failure the fleet can fix.
fn signin_end_words(text: &str) -> bool {
    let t = text.to_lowercase();
    t.contains("this sign-in") && t.contains("end")
}
/// The native history's tail the pace series is read from: past a week of one host's readings.
const HISTORY_TAIL_BYTES: u64 = 8 << 20;
const HOUR: f64 = 3600.0;

pub const PASS_DOC: &str = "the native usage reader's pass: each Claude account this host holds, adapted from the longtail \
                            usage record into the usage reader's record and the native usage history";

fn expand(user_home: &Path, spelled: &str) -> PathBuf {
    let p = match spelled.strip_prefix('~') {
        Some(rest) => PathBuf::from(format!("{}{rest}", user_home.display())),
        None => PathBuf::from(spelled),
    };
    std::fs::canonicalize(&p).unwrap_or(p)
}

pub fn record_path(s: &Settings, user_home: &Path) -> PathBuf {
    expand(user_home, &s.text("planner.usage_record"))
}

pub fn history_path(s: &Settings, user_home: &Path) -> PathBuf {
    expand(user_home, &s.text("capacity.native_history"))
}

pub fn plan_tier(oa: &Map<String, Value>) -> Option<&'static str> {
    let text = |k: &str| oa.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let org = text("organizationType");
    let rl = Some(text("organizationRateLimitTier")).filter(|s| !s.is_empty()).unwrap_or_else(|| text("userRateLimitTier"));
    if org == "claude_team" || text("seatTier").starts_with("team") {
        Some("Team")
    } else if rl.contains("max_20x") {
        Some("Max 20x")
    } else if rl.contains("max_5x") {
        Some("Max 5x")
    } else if org == "claude_max" {
        Some("Max")
    } else if org == "claude_pro" || rl.contains("pro") {
        Some("Pro")
    } else if org == "claude_enterprise" {
        Some("Enterprise")
    } else {
        None
    }
}

/// One account this host holds: its plan tier and the config copies naming it.
#[derive(Clone, Debug, Default)]
pub struct Held {
    pub tier: Option<String>,
    pub copies: Vec<PathBuf>,
}

fn dev_ino(p: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()))
}

pub fn accounts(s: &Settings, user_home: &Path, kept: &[PathBuf]) -> BTreeMap<String, Held> {
    let mut seen_ino = std::collections::BTreeSet::new();
    let mut homes = Vec::new();
    let root = expand(user_home, &s.text("quota.claude_homes"));
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&root).into_iter().flatten().filter_map(|e| e.ok())
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.')).map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    for d in dirs {
        let real = std::fs::canonicalize(&d).unwrap_or(d);
        if let Some(id) = dev_ino(&real).filter(|id| seen_ino.insert(*id)) {
            let _ = id;
            homes.push(real);
        }
    }
    let default = expand(user_home, "~/.claude");
    if dev_ino(&default).is_some_and(|id| !seen_ino.contains(&id))
        && !matches!(std::fs::metadata(default.join(".credentials.json")), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        homes.push(default);
    }
    let mut out: BTreeMap<String, Held> = BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    for config in homes.into_iter().chain(kept.iter().cloned()) {
        let real = std::fs::canonicalize(&config).unwrap_or(config);
        if !real.is_dir() || !seen.insert(real.clone()) {
            continue;
        }
        let Some((email, block)) = identity(&real) else { continue };
        let held = out.entry(email).or_default();
        held.copies.push(real);
        if held.tier.is_none() {
            held.tier = plan_tier(&block).map(str::to_owned);
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
pub struct Refused {
    pub why: String,
    pub rate_limited_until: Option<f64>,
    pub active: Option<bool>,
    pub expires_at: Option<f64>,
}

pub fn fetch(readings: &Map<String, Value>, email: Option<&str>) -> Result<Value, Refused> {
    let refused = |why: String| Refused { why, ..Refused::default() };
    let Some(email) = email else { return Err(refused(format!("account identity unavailable; {}", orcaread::REFRESH))) };
    let Some(got) = orcaread::reading_of(readings, "claude", &crate::autoswitch::rule::measured_key(email)) else {
        return Err(refused(orcaread::unproven_why(readings, "claude", &orcaread::mask_identity(email))));
    };
    if truthy(got.get("why")) {
        return Err(Refused { why: got["why"].as_str().unwrap_or_default().to_owned(), rate_limited_until: num(got.get("retry_at")),
                             active: Some(got.get("active") == Some(&json!(true))), expires_at: num(got.get("expires_at")) });
    }
    let limits: Vec<Value> = got["windows"].as_array().into_iter().flatten().filter_map(|w| {
        let (kind, group) = match w["label"].as_str()? { "5h" => ("session", "session"), "7d" => ("weekly_all", "weekly"), _ => return None };
        let resets = num(w.get("reset_at")).filter(|r| *r != 0.0).map(epoch_ts);
        Some(json!({"kind": kind, "group": group, "percent": w.get("used_pct"), "resets_at": resets}))
    }).collect();
    Ok(json!({"limits": limits, "source_at": got.get("observed_at"), "source": orcaread::SOURCE,
              "active": got.get("active") == Some(&json!(true)), "expires_at": num(got.get("expires_at"))}))
}

fn epoch_of_str(text: &str) -> Option<f64> {
    if text.is_ascii() && text.len() >= 19 {
        return fleetd_infra::time::UtcTimestamp::parse_iso_utc(&text[..19]).map(|t| t.as_unix_f64().floor());
    }
    let head: String = text.chars().take(19).collect();
    fleetd_infra::time::UtcTimestamp::parse_iso_utc(&head).map(|t| t.as_unix_f64().floor())
}

fn epoch_of(iso: Option<&Value>) -> Option<f64> {
    epoch_of_str(iso?.as_str()?)
}

fn round4(x: f64) -> f64 {
    format!("{x:.4}").parse().unwrap_or(x)
}

fn gauge(label: &str, kind: &str, percent: Option<&Value>, reset: Option<f64>) -> Value {
    json!({"label": label, "kind": kind, "utilization": num(percent).map(|p| round4(p / 100.0)), "reset": reset, "limit": null,
           "remaining": null})
}

pub fn gauges(data: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let mut shares: BTreeMap<i64, (Option<f64>, Option<f64>)> = BTreeMap::new();
    for row in data["weekly_scoped_shares"].as_array().into_iter().flatten() {
        if let Some(i) = row.get("limit_index").filter(|v| v.is_i64() || v.is_u64()).and_then(Value::as_i64) {
            shares.insert(i, (num(row.get("used_percent_of_weekly")), num(row.get("allowance_percent_of_weekly"))));
        }
    }
    for (index, lim) in data["limits"].as_array().into_iter().flatten().enumerate() {
        let Some(lim) = lim.as_object() else { continue };
        let text = |k: &str| lim.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
        let (kind, group) = (text("kind"), text("group"));
        let (pct, reset) = (lim.get("percent"), epoch_of(lim.get("resets_at")));
        if kind == "session" || group == "session" {
            out.push(gauge("5h", "session", pct, reset));
        } else if kind == "weekly_all" {
            out.push(gauge("7d", "period", pct, reset));
        } else if kind == "weekly_scoped" {
            let scope = lim.get("scope").cloned().unwrap_or(Value::Null);
            let model = scope.get("model").and_then(|m| m.get("display_name")).filter(|v| truthy(Some(v))).and_then(Value::as_str);
            if !truthy(pct) && !truthy(lim.get("is_active")) && !(model.is_some() && num(pct).is_some()) {
                continue;
            }
            let name = model.map(str::to_owned).or_else(|| scope.get("surface").filter(|v| truthy(Some(v))).and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_else(|| "scoped".into());
            let mut g = gauge(&format!("7d-{}", name.to_lowercase()), "period", pct, reset);
            if let Some((used, allow)) = shares.get(&(index as i64)) {
                g["week_used_pct"] = json!(used);
                g["week_allowance_pct"] = json!(allow);
            }
            out.push(g);
        } else {
            let label = if kind.is_empty() { "unknown".to_owned() } else { kind };
            let k = if group == "weekly" { "period".to_owned() } else if group.is_empty() { "window".to_owned() } else { group };
            out.push(gauge(&label, &k, pct, reset));
        }
    }
    if out.is_empty() {
        for (key, label, kind) in [("five_hour", "5h", "session"), ("seven_day", "7d", "period")] {
            if let Some(w) = data.get(key).filter(|w| w.is_object()) {
                out.push(gauge(label, kind, w.get("utilization"), epoch_of(w.get("resets_at"))));
            }
        }
        for (key, w) in data.as_object().into_iter().flatten() {
            if let (Some(rest), true) = (key.strip_prefix("seven_day_"), w.get("utilization").is_some()) {
                out.push(gauge(&format!("7d-{}", rest.replace('_', "-")), "period", w.get("utilization"), epoch_of(w.get("resets_at"))));
            }
        }
    }
    let extra = &data["extra_usage"];
    if truthy(extra.get("is_enabled")) && num(extra.get("utilization")).is_some() {
        out.push(gauge("overage", "overage", extra.get("utilization"), None));
    }
    out
}

fn util(g: &Value) -> Option<f64> {
    num(g.get("utilization"))
}

pub fn read_state(gs: &[Value]) -> String {
    let measured: Vec<f64> = gs.iter().filter(|g| g["kind"] != json!("overage")).filter_map(util).collect();
    if measured.iter().any(|u| *u >= 0.999) {
        "blocked".into()
    } else if !measured.is_empty() {
        "allowed".into()
    } else {
        "unread (no plan gauge carried a utilization)".into()
    }
}

pub fn primary(gs: &[Value]) -> Option<&Value> {
    let session = gs.iter().find(|g| g["kind"] == json!("session") && !g["label"].as_str().unwrap_or_default().contains('-'));
    if session.is_some() || gs.is_empty() {
        return session;
    }
    gs.iter().find(|g| util(g).is_none())
        .or_else(|| gs.iter().fold(None::<&Value>, |b, g| if b.is_none_or(|b| util(g) > util(b)) { Some(g) } else { b }))
}

const COUNT_KEYS: [&str; 6] = ["count", "available", "available_count", "remaining", "quantity", "total"];
const EXPIRY_KEYS: [&str; 5] = ["expires_at", "expiry", "expires", "valid_until", "until"];
const SPENT_KEYS: [&str; 3] = ["used", "redeemed", "consumed"];

fn whole(v: Option<&Value>) -> Option<i64> {
    v.filter(|v| v.is_i64() || v.is_u64()).and_then(Value::as_i64).filter(|n| *n >= 0)
}

fn expiry(value: &Value) -> Option<f64> {
    EXPIRY_KEYS.iter().find_map(|k| match value.get(*k) {
        Some(Value::String(_)) => epoch_of(value.get(*k)),
        other => num(other),
    })
}

fn count(value: &Value) -> (Option<i64>, Option<f64>, bool) {
    if let Some(n) = whole(Some(value)) {
        return (Some(n), None, true);
    }
    if let Some(items) = value.as_array() {
        let items: Vec<&Value> = items.iter().filter(|v| !SPENT_KEYS.iter().any(|k| v.get(*k) == Some(&json!(true)))).collect();
        let ends: Vec<f64> = items.iter().filter(|v| v.is_object()).filter_map(|v| expiry(v)).collect();
        return (Some(items.len() as i64), ends.iter().copied().reduce(f64::min), true);
    }
    if value.is_object() {
        if let Some(n) = COUNT_KEYS.iter().find_map(|k| whole(value.get(*k))) {
            return (Some(n), expiry(value), true);
        }
        if let Some(list) = ["items", "resets", "available_resets"].iter().find_map(|k| value.get(*k).filter(|v| v.is_array())) {
            return count(list);
        }
    }
    (None, None, false)
}

pub fn banked(data: &Value, words: &[String], skip: &[String]) -> Value {
    let mut out = json!({"count": null, "expires_at": null, "fable_count": null, "fable_expires_at": null, "field": null,
                         "why": "the usage answer carries no banked-reset field"});
    let words: Vec<String> = words.iter().filter(|w| !w.is_empty()).map(|w| w.to_lowercase()).collect();
    let skip: Vec<String> = skip.iter().map(|s| s.to_lowercase()).collect();
    let mut found: Vec<(String, Value, Option<String>)> = data.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), v.clone(), None)).collect();
    for lim in data["limits"].as_array().into_iter().flatten().filter_map(Value::as_object) {
        let model = lim.get("scope").and_then(|s| s.get("model")).filter(|m| m.is_object()).and_then(|m| m.get("display_name"))
            .and_then(Value::as_str).map(str::to_owned);
        found.extend(lim.iter().map(|(k, v)| (format!("limits.{k}"), v.clone(), model.clone())));
    }
    let mut unread = Vec::new();
    let mut fields: Vec<String> = Vec::new();
    for (key, value, model) in found {
        let leaf = key.rsplit('.').next().unwrap_or_default().to_lowercase();
        if value.is_null() || skip.contains(&leaf) || !words.iter().any(|w| leaf.contains(w.as_str())) {
            continue;
        }
        let (n, until, ok) = count(&value);
        if !ok {
            unread.push(key);
            continue;
        }
        let named = value.get("scope").and_then(|s| s.get("model")).and_then(|m| m.get("display_name")).and_then(Value::as_str).map(str::to_owned);
        let fable = leaf.contains("fable") || named.or(model).unwrap_or_default().to_lowercase() == "fable";
        let (c, e) = if fable { ("fable_count", "fable_expires_at") } else { ("count", "expires_at") };
        if out[c].is_null() {
            out[c] = json!(n);
            out[e] = json!(until);
            fields.push(key);
        }
    }
    if !fields.is_empty() {
        out["field"] = json!(fields.join(","));
        out["why"] = Value::Null;
    } else if !unread.is_empty() {
        out["why"] = json!(format!("field {} present, its shape unread", unread.iter().take(3).cloned().collect::<Vec<_>>().join(",")));
    }
    out
}

/// [(word, seconds)] of window words (`1h`, `24h`, `2d`); a word that does not read is skipped.
pub fn windows_s(words: &[String]) -> Vec<(String, f64)> {
    words.iter().filter_map(|w| {
        let s = w.trim().to_lowercase();
        let unit = s.chars().last()?;
        let n = &s[..s.len() - unit.len_utf8()];
        let n: u64 = n.parse().ok().filter(|v| *v > 0 && n.chars().all(|c| c.is_ascii_digit()))?;
        let unit = match unit { 'h' => 3600.0, 'd' => 86400.0, _ => return None };
        Some((s.clone(), n as f64 * unit))
    }).collect()
}

fn same(a: Option<f64>, b: Option<f64>, tol: f64) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() <= tol,
        (a, b) => a.is_none() && b.is_none(),
    }
}

fn round_to(x: f64, places: i32) -> f64 {
    format!("{x:.*}", places as usize).parse().unwrap_or(x)
}

pub fn window_pace(series: &[(f64, f64, Option<f64>)], now: f64, word: &str, window_s: f64, tol_s: f64, drop_pct: f64) -> Value {
    let mut pts = series.to_vec();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let start = now - window_s;
    let out = json!({"window": word, "seconds": window_s as i64, "pct_per_h": null, "spent": null, "covered_h": null,
                     "last_at": null, "floor": false, "why": null});
    let with = |mut o: Value, extra: Value| {
        for (k, v) in extra.as_object().into_iter().flatten() {
            o[k] = v.clone();
        }
        o
    };
    let before: Vec<_> = pts.iter().filter(|p| p.0 <= start).collect();
    let inside: Vec<_> = pts.iter().filter(|p| start < p.0 && p.0 <= now).collect();
    if inside.is_empty() && before.is_empty() {
        return with(out, json!({"why": "no reading"}));
    }
    let seq: Vec<&(f64, f64, Option<f64>)> = before.last().copied().into_iter().chain(inside).collect();
    if seq.len() < 2 {
        if let Some(b) = before.last() {
            return with(out, json!({"pct_per_h": 0.0, "spent": 0.0, "covered_h": 0.0, "last_at": b.0, "floor": true,
                                    "why": "no reading inside the window (last read before it)"}));
        }
        return with(out, json!({"last_at": seq.last().map(|p| p.0), "why": "one reading in the window"}));
    }
    let (mut spent, mut floor, mut level, mut tail) = (0.0, before.is_empty(), seq[0].1, false);
    for pair in seq.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let sliding = matches!((a.2, b.2), (Some(ar), Some(br)) if br > ar && ar > b.0 && ((br - ar) - (b.0 - a.0)).abs() <= tol_s)
            && b.1 >= level - drop_pct;
        let inc = if (!same(a.2, b.2, tol_s) && !sliding) || b.1 < level - drop_pct {
            let dated = a.2.filter(|r| !same(a.2, b.2, tol_s) && a.0 < *r && *r <= b.0);
            let mut inc = if dated.is_some() { b.1 } else { 0.0 };
            if let Some(d) = dated.filter(|d| *d < start) {
                inc *= (b.0 - start) / (b.0 - d).max(1e-9);
            }
            if dated.is_none_or(|d| d >= start && level < 100.0) {
                floor = true;
                tail = true;
            }
            level = b.1;
            inc
        } else {
            let mut inc = (b.1 - level).max(0.0);
            if a.0 < start && start < b.0 {
                inc *= (b.0 - start) / (b.0 - a.0);
            }
            level = level.max(b.1);
            inc
        };
        spent += inc;
    }
    let covered_from = if before.is_empty() { seq[0].0 } else { start };
    let mut floor_why = Vec::new();
    if before.is_empty() {
        floor_why.push(format!("readings start {}h into it", orcaread::pct_g(round_to((seq[0].0 - start) / HOUR, 2))));
    }
    if tail {
        floor_why.push("the spend around a reset it took is unread".to_owned());
    }
    with(out, json!({"pct_per_h": round_to(spent / (window_s / HOUR), 3), "spent": round_to(spent, 2),
                     "covered_h": round_to((seq[seq.len() - 1].0 - covered_from) / HOUR, 2), "last_at": seq[seq.len() - 1].0,
                     "floor": floor, "floor_why": floor_why}))
}

// -- incremental native history fold for pace() ------------------------------------------------------------------------------
fn de_opt_str<'de, D>(de: D) -> Result<Option<std::borrow::Cow<'de, str>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Vis;
    impl<'de> serde::de::Visitor<'de> for Vis {
        type Value = Option<std::borrow::Cow<'de, str>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("optional string")
        }
        fn visit_borrowed_str<E: serde::de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
            Ok(Some(std::borrow::Cow::Borrowed(v)))
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(std::borrow::Cow::Owned(v.to_owned())))
        }
        fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(Some(std::borrow::Cow::Owned(v)))
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok(None) }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok(None) }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok(None) }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> { Ok(None) }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> { Ok(None) }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> { Ok(None) }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    de.deserialize_any(Vis)
}

fn de_opt_f64<'de, D>(de: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Vis;
    impl<'de> serde::de::Visitor<'de> for Vis {
        type Value = Option<f64>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("optional finite number")
        }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Ok(v.is_finite().then_some(v))
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v as f64))
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v as f64))
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok(None) }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok(None) }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok(None) }
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> { Ok(None) }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?.is_some() {}
            Ok(None)
        }
    }
    de.deserialize_any(Vis)
}

#[derive(serde::Deserialize)]
struct HistoryGauge<'a> {
    #[serde(default, borrow, deserialize_with = "de_opt_str")]
    label: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    utilization: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    reset: Option<f64>,
}

fn de_gauges<'de, D>(de: D) -> Result<Vec<HistoryGauge<'de>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum MaybeGauge<'a> {
        #[serde(borrow)]
        Gauge(HistoryGauge<'a>),
        Other(serde::de::IgnoredAny),
    }
    struct Vis;
    impl<'de> serde::de::Visitor<'de> for Vis {
        type Value = Vec<HistoryGauge<'de>>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("optional gauges array")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<MaybeGauge<'de>>()? {
                if let MaybeGauge::Gauge(g) = item {
                    out.push(g);
                }
            }
            Ok(out)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok(Vec::new()) }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> { Ok(Vec::new()) }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> { Ok(Vec::new()) }
        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> { Ok(Vec::new()) }
        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> { Ok(Vec::new()) }
        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> { Ok(Vec::new()) }
        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> { Ok(Vec::new()) }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?.is_some() {}
            Ok(Vec::new())
        }
    }
    de.deserialize_any(Vis)
}

#[derive(serde::Deserialize)]
struct HistoryRow<'a> {
    #[serde(default, borrow, deserialize_with = "de_opt_str")]
    account: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "de_opt_str")]
    probed_at: Option<std::borrow::Cow<'a, str>>,
    #[serde(default, borrow, deserialize_with = "de_gauges")]
    gauges: Vec<HistoryGauge<'a>>,
}

type HistoryStamp = (u64, u64, u64, i128, i128);

fn history_stamp(m: &std::fs::Metadata) -> HistoryStamp {
    use std::os::unix::fs::MetadataExt;
    let mtime_ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
    let ctime_ns = i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec());
    (m.dev(), m.ino(), m.len(), mtime_ns, ctime_ns)
}

fn pt_ge(a: (f64, f64, Option<f64>), b: (f64, f64, Option<f64>)) -> bool {
    a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)) != std::cmp::Ordering::Less
}

#[derive(Default)]
struct SeriesWindow {
    before: Option<(f64, f64, Option<f64>)>,
    points: VecDeque<(f64, f64, Option<f64>)>,
}

impl SeriesWindow {
    fn push(&mut self, pt: (f64, f64, Option<f64>), pruned_at: Option<f64>) {
        if pruned_at.is_some_and(|cut| pt.0 <= cut) {
            if self.before.is_none_or(|b| pt_ge(pt, b)) {
                self.before = Some(pt);
            }
        } else {
            self.points.push_back(pt);
        }
    }

    fn prune(&mut self, cutoff: f64) -> bool {
        let mut pruned = false;
        let mut kept = VecDeque::with_capacity(self.points.len());
        for pt in self.points.drain(..) {
            if pt.0 <= cutoff {
                if self.before.is_none_or(|b| pt_ge(pt, b)) {
                    self.before = Some(pt);
                }
                pruned = true;
            } else {
                kept.push_back(pt);
            }
        }
        self.points = kept;
        pruned
    }
}

/// Incremental fold of `capacity.native_history` owned by [`Pass`]: seeds at most `HISTORY_TAIL_BYTES` once on cold
/// start (or rotation/truncation/widening) and reads only appended bytes thereafter, retaining points inside the
/// widest configured pace window plus the latest anchor point before the cutoff per `(account, label)`.
#[derive(Default)]
struct HistoryFold {
    path: Option<PathBuf>,
    stamp: Option<HistoryStamp>,
    offset: u64,
    partial: Vec<u8>,
    newest: Option<f64>,
    pruned_at: Option<f64>,
    retain_s: f64,
    series: BTreeMap<(String, String), SeriesWindow>,
}

impl HistoryFold {
    fn clear(&mut self) {
        *self = HistoryFold::default();
    }

    fn ingest_line(&mut self, line: &[u8]) {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            return;
        }
        let Ok(row) = serde_json::from_slice::<HistoryRow<'_>>(line) else {
            return;
        };
        let (Some(account), Some(probed_at)) = (row.account.as_deref(), row.probed_at.as_deref()) else {
            return;
        };
        let Some(at) = epoch_of_str(probed_at) else {
            return;
        };
        self.newest = Some(self.newest.map_or(at, |n| n.max(at)));
        let pruned_at = self.pruned_at;
        for g in row.gauges {
            let Some(u) = g.utilization else { continue };
            let label = g.label.as_deref().unwrap_or_default();
            let key = (account.to_owned(), label.to_owned());
            self.series.entry(key).or_default().push((at, u * 100.0, g.reset), pruned_at);
        }
    }

    fn sync(&mut self, history: &Path, need_start: f64, max_window_s: f64) {
        use std::io::{BufRead, Read, Seek, SeekFrom};
        let meta = match std::fs::symlink_metadata(history) {
            Ok(m) if m.is_file() => m,
            _ => {
                self.clear();
                return;
            }
        };
        let fast_stamp = history_stamp(&meta);
        if self.path.as_deref() == Some(history)
            && self.stamp == Some(fast_stamp)
            && self.pruned_at.is_none_or(|cut| cut <= need_start)
        {
            return;
        }
        let mut file = match fleetd_infra::fs::open_no_follow(history, std::fs::OpenOptions::new().read(true), true) {
            Ok(f) => f,
            Err(_) => {
                self.clear();
                return;
            }
        };
        let meta = match file.metadata() {
            Ok(m) if m.is_file() => m,
            _ => {
                self.clear();
                return;
            }
        };
        let stamp = history_stamp(&meta);
        let size = stamp.2;
        let reset = self.path.as_deref() != Some(history)
            || self.stamp.is_none_or(|old| {
                (old.0, old.1) != (stamp.0, stamp.1)
                    || size < self.offset
                    || (size == self.offset && old != stamp)
                    || size.saturating_sub(self.offset) > HISTORY_TAIL_BYTES
            })
            || self.pruned_at.is_some_and(|cut| need_start < cut);

        let start = if reset {
            self.clear();
            self.path = Some(history.to_path_buf());
            self.retain_s = max_window_s.max(86400.0) + HOUR;
            size.saturating_sub(HISTORY_TAIL_BYTES)
        } else {
            self.retain_s = self.retain_s.max(max_window_s.max(86400.0) + HOUR);
            self.offset
        };

        let to_read = size.saturating_sub(start);
        if to_read > 0 {
            if file.seek(SeekFrom::Start(start)).is_err() {
                self.clear();
                return;
            }
            let mut reader = std::io::BufReader::with_capacity(64 << 10, file.by_ref().take(to_read));
            let mut buf = std::mem::take(&mut self.partial);
            loop {
                let prev_len = buf.len();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        if buf.ends_with(b"\n") {
                            let line_end = buf.len() - 1;
                            self.ingest_line(&buf[..line_end]);
                            buf.clear();
                        } else {
                            if buf.len() as u64 > HISTORY_TAIL_BYTES {
                                buf.clear();
                            }
                            break;
                        }
                    }
                    Err(_) => {
                        buf.truncate(prev_len);
                        self.clear();
                        return;
                    }
                }
            }
            self.partial = buf;
            if size >= fleetd_infra::fs::COLD_FADVISE_BYTES {
                fleetd_infra::fs::fadvise_dontneed_range(&file, start, to_read);
            }
        }

        self.offset = size;
        self.stamp = Some(stamp);

        if let Some(newest) = self.newest {
            let cutoff = (newest - self.retain_s).min(need_start);
            let mut any_pruned = false;
            for sw in self.series.values_mut() {
                any_pruned |= sw.prune(cutoff);
            }
            if any_pruned {
                self.pruned_at = Some(self.pruned_at.map_or(cutoff, |old| old.max(cutoff)));
            }
        }
    }

    fn points_before(&self, email: &str, label: &str, now: f64) -> Vec<(f64, f64, Option<f64>)> {
        let mut pts = Vec::new();
        if let Some(sw) = self.series.get(&(email.to_owned(), label.to_owned())) {
            if let Some(b) = sw.before.filter(|b| b.0 < now) {
                pts.push(b);
            }
            pts.extend(sw.points.iter().copied().filter(|p| p.0 < now));
        }
        // Include a valid complete JSON line sitting in `partial` (file missing trailing newline), matching `.lines()`.
        if !self.partial.is_empty() {
            let line = self.partial.strip_suffix(b"\r").unwrap_or(&self.partial);
            if let Ok(row) = serde_json::from_slice::<HistoryRow<'_>>(line) {
                if row.account.as_deref() == Some(email) {
                    if let Some(at) = row.probed_at.as_deref().and_then(epoch_of_str).filter(|at| *at < now) {
                        for g in row.gauges {
                            if g.label.as_deref().unwrap_or_default() == label {
                                if let Some(u) = g.utilization {
                                    pts.push((at, u * 100.0, g.reset));
                                }
                            }
                        }
                    }
                }
            }
        }
        pts
    }
}

pub struct Pass {
    root: PathBuf,
    user_home: Option<PathBuf>,
    kept: KeptCopies,
    actives: BTreeMap<String, Option<bool>>,
    /// The epoch each account's last keepalive was due, seeded from stored `keepalive_at` across restarts.
    keepalives: BTreeMap<String, f64>,
    /// Incremental fold of `capacity.native_history` for [`Self::pace`].
    history_fold: HistoryFold,
    seat_rows: Option<SeatRows>,
    /// Duty 14's owner push, for an unused account's missed keepalive (held for the digest); None posts nothing.
    push: Option<crate::Push>,
    run: Run,
    tell: Tell,
}

impl Pass {
    pub fn new(root: &Path, user_home: Option<&Path>, kept: KeptCopies, run: Run, tell: Tell) -> Pass {
        Pass { root: root.to_path_buf(), user_home: user_home.map(Path::to_path_buf), kept, actives: BTreeMap::new(),
               keepalives: BTreeMap::new(), history_fold: HistoryFold::default(), seat_rows: None, push: None, run, tell }
    }

    /// Bind duty 2's census rows: the stale-read alarm then reads an account no seat runs on as unused.
    pub fn with_seat_rows(mut self, rows: SeatRows) -> Pass {
        self.seat_rows = Some(rows);
        self
    }

    /// Bind duty 14's owner push: an unused account whose keepalive did not run is listed once in the owner's digest.
    pub fn with_push(mut self, push: crate::Push) -> Pass {
        self.push = Some(push);
        self
    }

    /// Read the due accounts at `now`: the record written.
    pub fn tick(&mut self, now: f64) -> Result<Value, String> {
        let s = Settings::load(&self.root)?;
        self.tick_with(&s, now)
    }

    fn tick_with(&mut self, s: &Settings, now: f64) -> Result<Value, String> {
        let home = self.user_home.clone().ok_or("no user home (HOME unset): the accounts this host holds are not read")?;
        let path = record_path(s, &home);
        let mut rec = orcaread::try_load_versioned(&path, RECORD_V, "accounts")?
            .unwrap_or_else(|| json!({"v": RECORD_V, "accounts": {}}));
        let mut held = rec["accounts"].as_object().cloned().unwrap_or_default();
        for (email, entry) in &held {
            if let Some(at) = num(entry.get("keepalive_at")) {
                self.keepalives.entry(email.clone()).or_insert(at);
            }
        }
        let kept = (self.kept)(&home);
        let found = accounts(s, &home, &kept);
        let interval = s.number("usageread.interval_s").unwrap_or(600.0);
        let mut due: Vec<(f64, String)> = found.keys().filter_map(|email| {
            let old = held.get(email).cloned().unwrap_or_else(|| json!({}));
            let attempt = num(old.get("attempt_at"));
            if num(old.get("until")).is_some_and(|u| u > now) {
                return None;
            }
            (attempt.is_none_or(|a| now - a >= interval) || !self.actives.contains_key(email)).then(|| (attempt.unwrap_or(-1.0), email.clone()))
        }).collect();
        due.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let readings = orcaread::account_readings(orcaread::load(&self.root, s).as_ref(), s, now);
        let history = history_path(s, &home);
        let mut rows = Vec::new();
        for (_, email) in due.into_iter().take(s.number("usageread.max_per_tick").unwrap_or(2.0).max(0.0) as usize) {
            let old = held.get(&email).cloned().unwrap_or_else(|| json!({}));
            let (row, entry) = self.read(s, &readings, &history, &email, &found[&email], &kept, &old, now);
            held.insert(email, entry);
            rows.extend(row);
        }
        for (email, entry) in held.iter_mut() {
            if !found.contains_key(email) {
                entry["why"] = json!("no copy of this login on the host now");
                entry["copies"] = json!(0);
            }
        }
        orcaread::append_lines(&history, &rows, false)?;
        rec["tick_at"] = json!(now);
        rec["census_why"] = Value::Null;
        rec["interval_s"] = json!(interval);
        rec["accounts"] = Value::Object(held);
        orcaread::write_record(&path, &rec)?;
        self.watch(s, &rec, now)?;
        Ok(rec)
    }

    #[allow(clippy::too_many_arguments)]
    fn read(&mut self, s: &Settings, readings: &Map<String, Value>, history: &Path, email: &str, found: &Held, kept: &[PathBuf],
            old: &Value, now: f64) -> (Option<Value>, Value) {
        let mut entry = old.clone();
        for (k, v) in [("attempt_at", json!(now)), ("tier", json!(found.tier)), ("copies", json!(found.copies.len())),
                       ("until", Value::Null), ("wall_at", Value::Null), ("wall_why", Value::Null), ("token_until", Value::Null)] {
            entry[k] = v;
        }
        let config_email = found.copies.first().and_then(|c| identity(c)).map(|(e, _)| e);
        let data = match fetch(readings, config_email.as_deref()) {
            Ok(data) => data,
            Err(exc) => {
                entry["why"] = json!(exc.why);
                self.actives.insert(email.to_owned(), exc.active);
                if orcaread::is_rate_limit(&exc.why) {
                    if let Some(until) = exc.rate_limited_until {
                        entry["until"] = json!(until);
                        entry["wall_at"] = json!(until);
                        entry["wall_why"] = json!("pane host supplied a retry instant; it is a retry bound, not a claimed quota reset");
                    } else {
                        let wait = s.number("usageread.cooldown_default_s").unwrap_or(900.0);
                        entry["until"] = json!(now + s.number("usageread.cooldown_max_s").unwrap_or(3600.0).min(s.number("usageread.interval_s").unwrap_or(600.0).max(wait)));
                        entry["wall_why"] = json!("the usage reader reported rate limiting with no readable Retry-After, so its reset instant is UNKNOWN");
                    }
                }
                if let Some(exp) = exc.expires_at {
                    self.keepalive(s, email, &mut entry, Some(&exc.why), exp, &homes(kept, &found.copies), now);
                }
                return (None, entry);
            }
        };
        self.actives.insert(email.to_owned(), data["active"].as_bool());
        let gs = gauges(&data);
        if gs.is_empty() {
            let keys: Vec<String> = data.as_object().into_iter().flatten().map(|(k, _)| k.clone()).take(8).collect();
            entry["why"] = json!(format!("shape-changed (no window in the answer; keys: {})", keys.join(",")));
            return (None, entry);
        }
        let has_source = data.get("source_at").is_some();
        let observed = if has_source { num(data.get("source_at")) } else { Some(now) };
        let Some(observed) = observed.filter(|o| (0.0..=now).contains(o)) else {
            entry["why"] = json!("pane host observation clock invalid; refresh usage in the pane host");
            return (None, entry);
        };
        if has_source && num(old.get("ok_at")).is_some_and(|ok| observed <= ok) {
            entry["why"] = Value::Null;
            return (None, entry);
        }
        let status = read_state(&gs);
        let head = primary(&gs).map(|g| g["label"].clone()).unwrap_or(Value::Null);
        let source = data.get("source").filter(|v| truthy(Some(v))).cloned().unwrap_or_else(|| json!("injected usage reading"));
        let mut row = json!({"provider": NATIVE, "account": email, "probed_at": epoch_ts(observed), "status": status, "primary": head,
                             "gauges": gs, "source_at": observed, "tier": found.tier, "email": email, "source": source});
        let resets = banked(&data, &s.words("usageread.reset_field_words"), &s.words("usageread.reset_field_skip"));
        for (field, from) in [("limit_resets_available", "count"), ("fable_resets_available", "fable_count")] {
            if resets[from].is_i64() || resets[from].is_u64() {
                row[field] = resets[from].clone();
            }
        }
        let read = READ_STATUSES.contains(&status.as_str());
        entry["why"] = if read { Value::Null } else { json!(status) };
        entry["ok_at"] = if read { json!(observed) } else { old.get("ok_at").cloned().unwrap_or(Value::Null) };
        entry["status"] = json!(status);
        entry["source"] = data.get("source").cloned().unwrap_or(Value::Null);
        entry["resets"] = resets;
        entry["pace"] = self.pace(s, history, email, &gs, observed);
        entry["gauges"] = json!(gs);
        if let Some(m) = entry.as_object_mut() {
            m.remove("host");
        }
        if let Some(exp) = num(data.get("expires_at")).filter(|_| data["active"] != json!(true)) {
            self.keepalive(s, email, &mut entry, None, exp, &homes(kept, &found.copies), now);
        }
        (Some(row), entry)
    }

    /// {label: [window pace]} for each period meter of this reading, over the native history's earlier rows.
    fn pace(&mut self, s: &Settings, history: &Path, email: &str, gs: &[Value], now: f64) -> Value {
        let windows = windows_s(&s.words("usageread.pace_windows"));
        let drop = s.number("evenpace.reset_drop_pct").unwrap_or(2.0);
        let period_gauges: Vec<&Value> = gs.iter().filter(|g| g["kind"] == json!("period")).collect();
        if !windows.is_empty() && !period_gauges.is_empty() {
            let max_window_s = windows.iter().map(|(_, secs)| *secs).fold(0.0_f64, f64::max);
            self.history_fold.sync(history, now - max_window_s, max_window_s);
        }
        let mut out = Map::new();
        for g in period_gauges {
            let label = g["label"].as_str().unwrap_or_default().to_owned();
            let mut pts = if windows.is_empty() {
                Vec::new()
            } else {
                self.history_fold.points_before(email, &label, now)
            };
            if let Some(u) = util(g) {
                pts.push((now, u * 100.0, num(g.get("reset"))));
            }
            let paces: Vec<Value> = windows.iter().map(|(w, secs)| {
                let mut p = window_pace(&pts, now, w, *secs, 3600.0, drop);
                p["used_pts"] = p["spent"].clone();
                p["span_h"] = p["covered_h"].clone();
                p
            }).collect();
            out.insert(label, json!(paces));
        }
        Value::Object(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn keepalive(&mut self, s: &Settings, email: &str, entry: &mut Value, why: Option<&str>, expires_at: f64, homes: &[PathBuf], now: f64) {
        let min_s = s.number("usageread.keepalive_min_s").unwrap_or(1800.0);
        let client = s.text("usageread.keepalive_client").trim().to_owned();
        let org = why.is_some_and(|w| ORG_REFUSED.iter().any(|o| w.to_lowercase().contains(o)));
        if client.is_empty() || org || now < expires_at - min_s {
            return;
        }
        if let Some(at) = num(entry.get("keepalive_at")) {
            self.keepalives.entry(email.to_owned()).or_insert(at);
        }
        if self.keepalives.get(email).is_some_and(|last| (0.0..min_s).contains(&(now - last))) {
            return;
        }
        self.keepalives.insert(email.to_owned(), now);
        let timeout = s.number("usageread.keepalive_timeout_s").unwrap_or(90.0).floor();
        // The same instant at the millisecond the login file states, never bit-equal seconds: `expiresAt` ms / 1000 drifts
        // an ulp from a seconds value the host carried.
        let home = homes.iter().find(|d| {
            let at = fleetd_seats::host::ratelimits::account_login(d).and_then(|l| num(l.get("expires_at")));
            at.is_some_and(|at| (at - expires_at).abs() < 0.0005)
        });
        let (ran, said) = match home {
            None => (false, Some("no home holds the login the host read".to_owned())),
            Some(home) => match self.start(&client, home, timeout) {
                Ok(()) => {
                    // A start that answers rc=0 renews what a sign-in-end warning held ended: the owner re-logged in.
                    entry["login_ends"] = Value::Null;
                    (true, None)
                }
                Err(why) => {
                    if signin_end_words(&why) {
                        entry["login_ends"] = json!(why);
                    }
                    (false, Some(why))
                }
            },
        };
        entry["host"] = json!({"windows": [], "buckets": [], "observed_at": null, "retry_at": null, "expires_at": expires_at,
                               "identity_key": null, "active": null, "why": why});
        entry["keepalive_at"] = json!(now);
        entry["keepalive_why"] = json!(said.unwrap_or_else(|| format!("ran `{client} -p` in the account home; the access token refreshes there")));
        entry["keepalive_ran"] = json!(ran);
    }

    fn start(&self, client: &str, home: &Path, timeout: f64) -> Result<(), String> {
        let program = which(client).ok_or_else(|| format!("no `{client}` on PATH"))?;
        let scratch = Scratch::seeded(&self.root.join(".state"), home)?;
        let mut env: Vec<(String, String)> = std::env::vars().filter(|(k, _)| {
            !["CLAUDE", "ANTHROPIC_", "DISABLE_"].iter().any(|p| k.starts_with(p)) && !HOST_ENV_DROPPED.contains(&k.as_str())
        }).collect();
        env.extend([("CLAUDE_CONFIG_DIR".to_owned(), scratch.0.to_string_lossy().into_owned()),
                    ("CLAUDE_SECURESTORAGE_CONFIG_DIR".to_owned(), home.to_string_lossy().into_owned()),
                    ("DISABLE_AUTOUPDATER".to_owned(), "1".to_owned())]);
        let argv = [program.to_string_lossy().as_ref(), "-p", "ok", "--model", "haiku"].map(str::to_owned).to_vec();
        match (self.run)(&Start { argv, env, cwd: scratch.0.clone(), timeout_s: timeout }) {
            Ok(Ended::Code(0, _)) => Ok(()),
            Ok(Ended::Code(rc, err)) => {
                let first = err.trim().lines().next().map(|l| format!(": {}", l.chars().take(160).collect::<String>())).unwrap_or_default();
                Err(format!("the keepalive start answered rc={rc}{first}"))
            }
            Ok(Ended::TimedOut) => Err(format!("the keepalive start timed out after {}s", timeout as i64)),
            Err(why) => Err(format!("the keepalive start did not run ({why})")),
        }
    }

    fn watch(&self, s: &Settings, rec: &Value, now: f64) -> Result<(), String> {
        let seated = if needs_seated(s, rec, &self.actives, now) {
            self.seat_rows.as_ref().and_then(|rows| rows()).and_then(|rows| seated_accounts(&rows))
        } else {
            None
        };
        let item = reads_item(s, Some(rec), &self.actives, seated.as_ref(), now);
        let path = self.root.join(".state").join(ALARM_NAME);
        let held = orcaread::try_load_versioned(&path, ALARM_V, "item")?;
        let was = held.as_ref().and_then(|h| h["digested"].as_object().cloned()).unwrap_or_default();
        let digested = Value::Object(self.digest_unused(s, rec, in_use(s, Some(rec), seated.as_ref()).as_ref(), was, now));
        let mut episode = held.as_ref().map_or(Value::Null, |h| h["episode"].clone());
        if item["state"] != json!("broken") {
            episode = Value::Null;
        } else {
            let onset = num(episode.get("onset")).unwrap_or(now.floor());
            if !episode.is_object() {
                episode = json!({"onset": onset, "paged": false, "seat": null, "why": null});
            }
            if episode["paged"] != json!(true) && now >= onset + s.number("stack.wake_min").unwrap_or(10.0) * 60.0 {
                match wake_seat(s) {
                    None => episode["why"] = json!("no seat to wake: stack.lead_seat, seats.integrator_seat and \
                        tasks.trunk_keeper.escalation_seat are empty"),
                    Some(seat) => {
                        let row = LayerRow { layer: "hub".into(), title: "hub env".into(), state: LayerState::Broken, read_at: None, owner: String::new(),
                            items: vec![StackItem::new(words(&item["name"]), LayerState::Broken, words(&item["reading"]), words(&item["bar"]))] };
                        let text = format!("@{seat} layer 1 hub has been broken {}: {}. Everything above it rests on it: put a fixer \
                            on it before new work starts there (a spawn brief states `LAYER: hub` to serve it). fleet q stack",
                            pk_span(now - onset), broken_reading(&row, None));
                        match (self.tell)(&seat, &text, &format!("bones/stack/hub/usage-reads/{}", onset as i64)) {
                            Ok(()) => episode = json!({"onset": onset, "paged": true, "seat": seat, "why": null}),
                            Err(why) => episode["why"] = json!(format!("the wake to {seat} was not delivered: {why}")),
                        }
                    }
                }
            }
        }
        if held.as_ref().is_some_and(|h| h["item"] == item && h["episode"] == episode && h["digested"] == digested) {
            return Ok(());
        }
        orcaread::write_record(&path, &json!({"v": ALARM_V, "at": now, "item": item, "episode": episode, "digested": digested}))
    }

    /// The owner's digest for an UNUSED account whose keepalive did not run: renewing that login is the owner's call,
    /// so it is listed once, as a `notice` (a kind `notify.phone_kinds` holds for the digest, `fleet q pushes`), and
    /// never pages. `was` is {address: the last good reading the account was listed at}; one read since, or no longer
    /// held, is forgotten, so its next miss is listed again. A push not taken is tried on the next tick.
    fn digest_unused(&self, s: &Settings, rec: &Value, in_use: Option<&BTreeSet<String>>, mut was: Map<String, Value>,
                     now: f64) -> Map<String, Value> {
        let accounts = rec["accounts"].as_object();
        was.retain(|email, at| accounts.and_then(|a| a.get(email)).is_some_and(|e| e["ok_at"] == *at));
        let Some(push) = &self.push else { return was };
        let bound = s.number("usageread.stale_alarm_s").unwrap_or(2700.0);
        for (email, row) in judged(Some(rec), now, bound, &self.actives, in_use, None) {
            let entry = &rec["accounts"][&email];
            if row["state"] != json!(UNUSED) || was.contains_key(&email) || keepalive_missed(entry).is_empty() {
                continue;
            }
            let body = format!("{}. Nothing pages for it: no seat runs on it and it is outside the pool (fleet creds).", words(&row["says"]));
            if push(&body, DIGEST_KIND, DIGEST_SOURCE, "unused Claude login") {
                was.insert(email, entry["ok_at"].clone());
            }
        }
        was
    }
}

/// The record file the stale-read alarm keeps its item and its episode in, beside the longtail record.
const ALARM_NAME: &str = "usage-reads-alarm.json";
const ALARM_V: u64 = 1;
/// The push kind an unused account's missed keepalive is listed under: not in `notify.phone_kinds`, so held for the digest.
const DIGEST_KIND: &str = "notice";
const DIGEST_SOURCE: &str = "usageread";
const HOST_ENV_DROPPED: [&str; 3] = ["DO_NOT_TRACK", "FLEET_CHAT_NAME", "FLEET_RESTORE_LAUNCH"];
const SEED_KEYS: [&str; 2] = ["oauthAccount", "userID"];
/// The bound one Claude config is read under: it grows with its project history.
const CONFIG_MAX_BYTES: u64 = 64 << 20;

fn words(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}

/// The keepalive's candidate homes: the pane host's own kept copies first (a tie between two copies stating one expiry
/// is broken toward the profile the host reads), then the census's, each once.
fn homes(kept: &[PathBuf], copies: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = std::collections::BTreeSet::new();
    kept.iter().chain(copies).filter(|d| seen.insert(std::fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf()))).cloned().collect()
}

/// `which(1)`: an executable file at an absolute `client`, else the first on PATH (Python's shutil.which).
fn which(client: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runnable = |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if client.contains('/') {
        return Some(PathBuf::from(client)).filter(|p| runnable(p));
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(client)).find(|p| runnable(p))
}

struct Scratch(PathBuf);

impl Scratch {
    /// A fresh dir under `state` holding `.claude.json` seeded with `home`'s identity block and user id only, or why
    /// not: a home whose config names no account starts nothing.
    fn seeded(state: &Path, home: &Path) -> Result<Scratch, String> {
        let doc: Option<Value> = match fleetd_infra::fs::read_no_follow(&home.join(".claude.json"), CONFIG_MAX_BYTES, false) {
            Ok((bytes, _)) => serde_json::from_slice(&bytes).ok(),
            Err(_) => None,
        };
        let seed: Map<String, Value> = SEED_KEYS.iter().filter_map(|k| Some((k.to_string(), doc.as_ref()?.get(*k)?.clone()))).collect();
        if !seed.contains_key("oauthAccount") {
            return Err(".claude.json names no account".into());
        }
        use std::os::unix::fs::DirBuilderExt;
        std::fs::create_dir_all(state).map_err(|e| format!("the keepalive start did not run ({e})"))?;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = state.join(format!("precompute-fetch-{}-{nanos:x}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| format!("the keepalive start did not run ({e})"))?;
        let scratch = Scratch(dir);
        orcaread::write_record(&scratch.0.join(".claude.json"), &Value::Object(seed)).map_err(|e| format!("the keepalive start did not run ({e})"))?;
        Ok(scratch)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The front's [`Run`]: the client as one bounded child in its own session, killed with its group at the bound.
pub fn run_bounded(start: &Start) -> Result<Ended, String> {
    use std::os::unix::process::ExitStatusExt;
    let (program, args) = start.argv.split_first().ok_or("no argv")?;
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).env_clear().envs(start.env.iter().map(|(k, v)| (k, v))).current_dir(&start.cwd);
    let got = fleetd_infra::child::capped(&mut cmd, None, fleetd_infra::time::safe_duration_secs(start.timeout_s.max(0.0)), 64 << 10)
        .map_err(|e| e.to_string())?;
    match got.status {
        None => Ok(Ended::TimedOut),
        Some(status) => Ok(Ended::Code(status.code().or_else(|| status.signal().map(|g| -g)).unwrap_or(-1), got.err_text())),
    }
}

fn wake_seat(s: &Settings) -> Option<String> {
    ["stack.lead_seat", "seats.integrator_seat", "tasks.trunk_keeper.escalation_seat"].iter()
        .map(|k| s.text(k).trim().to_owned()).find(|seat| !seat.is_empty())
}

pub const FRESH: &str = "fresh";
pub const IDLE: &str = "idle";
pub const WALLED: &str = "walled";
pub const STALE: &str = "stale";
pub const UNUSED: &str = "unused";
/// The alarm's environment fact: what the pane host itself last answered for each account it would not read.
pub const HOST_ENV: &str = "pane host";


/// What a stale account's line adds when its last keepalive did not run: "; its keepalive did not run: <why>", else
/// "". A keepalive older than the account's last good reading is history, not the cause: a read keeps the old
/// entry's `keepalive_*` fields (only `host` is dropped), so an account read fine after a failed keepalive would
/// otherwise blame that miss for a later, unrelated stale read.
fn keepalive_missed(entry: &Value) -> String {
    let after_last_read = match (num(entry.get("keepalive_at")), num(entry.get("ok_at"))) {
        (Some(at), Some(ok)) => at > ok,
        (Some(_), None) => true,
        (None, _) => false,
    };
    match (entry.get("keepalive_ran"), entry.get("keepalive_why").and_then(Value::as_str).map(str::trim)) {
        (Some(Value::Bool(false)), Some(why)) if after_last_read && !why.is_empty() => format!("; its keepalive did not run: {why}"),
        _ => String::new(),
    }
}

// -- what the reader says (the planner's UNKNOWN reason, and `fleet creds`) ----------------------------------------------

pub const RECORD_NAME: &str = "usage-reader.json";

fn load_record(path: &Path) -> Result<Option<Value>, String> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("the usage reader's record did not read ({e})")),
    };
    let doc: Value = fleetd_infra::json::decode(&bytes)
        .map_err(|e| format!("the usage reader's record did not read ({e})"))?;
    if !fleetd_infra::json::py_eq_int(doc.get("v"), RECORD_V as i64) || !doc["accounts"].is_object() {
        return Err("the usage reader's record is not its v1 shape".into());
    }
    Ok(Some(doc))
}

pub fn summary(path: &Path, now: f64, enabled: bool) -> String {
    if !enabled {
        return "usage reader off (usageread.enabled)".into();
    }
    let rec = match load_record(path) {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or(RECORD_NAME);
            return format!("usage reader has not run (no {name})");
        }
        Err(why) => return why,
    };
    let held = rec["accounts"].as_object().cloned().unwrap_or_default();
    if held.is_empty() {
        return match rec["census_why"].as_str().map(str::trim).filter(|w| !w.is_empty()) {
            Some(census) => format!("usage reader: {census}"),
            None => "usage reader found no Claude login on this host".into(),
        };
    }
    let last = held.values().filter_map(|e| num(e.get("ok_at"))).reduce(f64::max);
    let mut out = match last {
        Some(at) => format!("usage reader: last good reading {} ago", age_hm(now - at)),
        None => "usage reader: last good reading never".into(),
    };
    let mut failing: BTreeMap<String, usize> = BTreeMap::new();
    for e in held.values() {
        if let Some(why) = e["why"].as_str().map(str::trim).filter(|w| !w.is_empty()) {
            *failing.entry(why.to_owned()).or_default() += 1;
        }
    }
    if !failing.is_empty() {
        let said: Vec<String> = failing.iter().map(|(why, n)| format!("{why}: {n}")).collect();
        out.push_str(&format!("; {} of {} failing ({})", failing.values().sum::<usize>(), held.len(), said.join("; ")));
    }
    out
}

pub fn reader_says(s: &Settings, now: f64) -> String {
    summary(&crate::meters::expand(&s.text("planner.usage_record")), now, s.flag("usageread.enabled"))
}

///   fresh   read within `bound_s`
///   idle    the pane host's proven reading says its usage updates only when Claude runs in its pane and names it not
///   active: nothing draws it, so nothing fresh exists to read
///   walled  last read at its weekly wall with that reset still ahead: 100% until then, whatever its age
///   stale   anything else past `bound_s`: a refused, rate-limited, unproven or never-made read. THIS is the alarm.
///   unused  what would be stale, on an account `seated` (the casefolded addresses in use: a seat runs on it, or
///   [`pool_accounts`] names it, as [`reads_item`] passes them) does not name: nothing draws it, so its unread
///   reading starves no seat. `seated` None (the census unread, or
///   `usageread.alarm_unused_accounts` on) reads no account unused: an unread mapping never silences a stale one.
pub fn stale_accounts(rec: Option<&Value>, now: f64, bound_s: f64, actives: &BTreeMap<String, Option<bool>>,
                      seated: Option<&BTreeSet<String>>, retire: Option<(&BTreeSet<String>, f64)>) -> Vec<Value> {
    judged(rec, now, bound_s, actives, seated, retire).into_iter().map(|(_, row)| row).collect()
}

/// The record's held accounts: an object entry with copies, in the record's own order. [`judged`] and
/// [`judged_in_use`] both walk this one list, so a row and its address stay aligned.
fn held_entries(rec: Option<&Value>) -> Vec<(&String, &Value)> {
    rec.and_then(|r| r["accounts"].as_object()).into_iter().flatten()
        .filter(|(_, entry)| entry.is_object() && truthy(entry.get("copies"))).collect()
}

/// [`stale_accounts`]' rows, each beside the record's own address for it (the row names only its masked label).
fn judged(rec: Option<&Value>, now: f64, bound_s: f64, actives: &BTreeMap<String, Option<bool>>,
          seated: Option<&BTreeSet<String>>, retire: Option<(&BTreeSet<String>, f64)>) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for (email, entry) in held_entries(rec) {
        let age = num(entry.get("ok_at")).map(|ok| (now - ok).max(0.0));
        let label = orcaread::mask_identity(email);
        let last = age.map_or_else(|| "never read".to_owned(), |a| format!("last read {} ago", pk_span(a)));
        let week = entry["gauges"].as_array().into_iter().flatten().find(|g| g["label"] == json!("7d"));
        let reset = week.and_then(|w| num(w.get("reset")));
        let (state, says) = if let Some(a) = age.filter(|a| *a <= bound_s) {
            (FRESH, format!("{label} read {} ago", pk_span(a)))
        } else if age.is_some() && week.and_then(util).unwrap_or(0.0) >= 0.999 && reset.is_some_and(|r| r > now) {
            (WALLED, format!("{label} walled until {}, {last}", epoch_ts(reset.unwrap_or_default())))
        } else if orcaread::pane_event(entry.get("why")) && actives.get(email) == Some(&Some(false)) {
            (IDLE, format!("{label} idle, {last}"))
        } else {
            let why = entry.get("why").filter(|w| truthy(Some(w))).map_or_else(|| "no reading since".to_owned(), words);
            // The seat set alone decides retirement. `seated` here is the alarm's in-use set, and `in_use` adds every
            // pool account to it (below): a pooled account with no seat is "seated" there, which is exactly what kept
            // it paging forever.
            let retired = retire.is_some_and(|(seats, retired_s)| {
                !seats.contains(&email.to_lowercase()) && age.is_some_and(|a| a > retired_s)
            });
            let seatless = retire.is_some_and(|(seats, _)| !seats.contains(&email.to_lowercase()));
            if seated.is_some_and(|on| !on.contains(&email.to_lowercase())) {
                (UNUSED, format!("{label} unused (no seat runs on it, outside the pool), {last}: {why}{}", keepalive_missed(entry)))
            } else if retired {
                (UNUSED, format!("{label} unused (no seat runs on it, retired past accounts.unused_retired_days), {last}: {why}{}", keepalive_missed(entry)))
            } else if seatless && truthy(entry.get("login_ends")) {
                (UNUSED, format!("{label} unused (no seat runs on it, its sign-in ends: renewing the login is the owner's call), {last}: {why}"))
            } else {
                (STALE, format!("{label} STALE, {last}: {why}{}", keepalive_missed(entry)))
            }
        };
        out.push((email.clone(), json!({"label": label, "state": state, "age_s": age, "says": says})));
    }
    out
}

pub fn host_words(rec: Option<&Value>) -> Option<Vec<String>> {
    let rec = rec?;
    Some(rec["accounts"].as_object().into_iter().flatten().filter(|(_, e)| e.is_object() && truthy(e.get("copies"))).filter_map(|(email, e)| {
        let why = e.get("why");
        let word = if orcaread::pane_event(why) { "waits on its pane" } else if orcaread::is_rate_limit(&why.map(words).unwrap_or_default()) {
            "rate-limited"
        } else {
            return None;
        };
        Some(format!("{} {word}", orcaread::mask_identity(email)))
    }).collect())
}

/// The casefolded addresses some seat's Claude process runs on, from duty 2's census rows (the parse `fleet creds`' seats
/// column reads, creds.rs `account_seats`); None when the rows name no seat or a Claude row's home names no login, so a
/// mapping that did not read whole never calls an account unused (fail closed). A login-less row whose token provider is
/// another one (a proxy seat's Claude process) leaves the map whole: it spends no Claude account.
pub fn seated_accounts(rows: &BTreeMap<String, Vec<Value>>) -> Option<BTreeSet<String>> {
    let (seats, unnamed) = crate::creds::account_seats(rows);
    (!rows.is_empty() && unnamed == 0).then(|| seats.into_keys().collect())
}

/// The held accounts the fleet uses with no seat on them: each one `capacity.homed_pools` homes to a project, and each switch pool account, its plan starting with `switchrule.pool_plan` and `switchrule.excluded_homes` not naming it (the two settings publisher/claude.rs `rec["pool"]` reads).
pub fn pool_accounts(s: &Settings, rec: Option<&Value>) -> BTreeSet<String> {
    let homed = crate::publisher::Cfg::of(s).homed_pools;
    let excluded: BTreeSet<String> = s.words("switchrule.excluded_homes").iter().map(|e| e.trim().to_lowercase()).collect();
    let plan = s.text("switchrule.pool_plan");
    rec.and_then(|r| r["accounts"].as_object()).into_iter().flatten().filter(|(_, e)| e.is_object() && truthy(e.get("copies")))
        .map(|(email, e)| (email.trim().to_lowercase(), e["tier"].as_str().filter(|t| !t.is_empty())))
        .filter(|(name, tier)| homed.contains_key(&(NATIVE.to_owned(), crate::publisher::measured_key(name)))
            || (!excluded.contains(name) && tier.is_none_or(|t| t.starts_with(&plan))))
        .map(|(name, _)| name).collect()
}

/// The judged rows for one record, each beside its account: [`judged`] under [`in_use`]'s seat-plus-pool set and the
/// retirement binding. The health sweep ([`reads_item`]) and `fleet creds` both read exactly this, so neither holds a
/// second rule.
pub(crate) fn judged_in_use(s: &Settings, rec: Option<&Value>, actives: &BTreeMap<String, Option<bool>>,
                            seated: Option<&BTreeSet<String>>, now: f64) -> Vec<(String, Value)> {
    let bound = s.number("usageread.stale_alarm_s").unwrap_or(2700.0);
    let retired_s = s.number("accounts.unused_retired_days").unwrap_or(14.0).max(0.0) * 86_400.0;
    let retire = if s.flag("usageread.alarm_unused_accounts") { None } else { seated.map(|seats| (seats, retired_s)) };
    let seats = in_use(s, rec, seated);
    let rows = stale_accounts(rec, now, bound, actives, seats.as_ref(), retire);
    held_entries(rec).into_iter().map(|(email, _)| email.clone()).zip(rows).collect()
}

pub fn reads_item(s: &Settings, rec: Option<&Value>, actives: &BTreeMap<String, Option<bool>>, seated: Option<&BTreeSet<String>>,
                  now: f64) -> Value {
    let bound = s.number("usageread.stale_alarm_s").unwrap_or(2700.0);
    let rows: Vec<Value> = judged_in_use(s, rec, actives, seated, now).into_iter().map(|(_, row)| row).collect();
    let said: Vec<&str> = rows.iter().filter(|r| r["state"] != json!(FRESH)).filter_map(|r| r["says"].as_str()).collect();
    json!({"name": "claude account reads", "state": if rows.iter().any(|r| r["state"] == json!(STALE)) { "broken" } else { "ok" },
           "reading": if said.is_empty() { "every account read within the bar".to_owned() } else { said.join("; ") },
           "bar": format!("every account read within {}, or idle", pk_span(bound)), "env": {HOST_ENV: host_words(rec)}})
}

/// The casefolded accounts in use (a seat runs on one, or [`pool_accounts`] names it), or None: the census unread, or
/// `usageread.alarm_unused_accounts` on, judges every held account.
fn in_use(s: &Settings, rec: Option<&Value>, seated: Option<&BTreeSet<String>>) -> Option<BTreeSet<String>> {
    seated.filter(|_| !s.flag("usageread.alarm_unused_accounts")).map(|on| on | &pool_accounts(s, rec))
}

/// Whether any held account outside the pool is past `usageread.stale_alarm_s` (and neither walled nor idle),
/// so duty 2's live census rows can distinguish `unused` from `stale` without walking `/proc` when all accounts
/// are fresh, walled, idle, or already in the pool.
fn needs_seated(s: &Settings, rec: &Value, actives: &BTreeMap<String, Option<bool>>, now: f64) -> bool {
    if s.flag("usageread.alarm_unused_accounts") {
        return false;
    }
    let bound = s.number("usageread.stale_alarm_s").unwrap_or(2700.0);
    // A pool account past the retirement age needs the census too: with no seat proved on it, it reads unused.
    let retired_s = s.number("accounts.unused_retired_days").unwrap_or(14.0).max(0.0) * 86_400.0;
    let pool = pool_accounts(s, Some(rec));
    for (email, entry) in rec["accounts"].as_object().into_iter().flatten() {
        if !entry.is_object() || !truthy(entry.get("copies")) {
            continue;
        }
        let age = num(entry.get("ok_at")).map(|ok| (now - ok).max(0.0));
        if age.is_some_and(|a| a <= bound) {
            continue;
        }
        let week = entry["gauges"].as_array().into_iter().flatten().find(|g| g["label"] == json!("7d"));
        let reset = week.and_then(|w| num(w.get("reset")));
        if age.is_some() && week.and_then(util).unwrap_or(0.0) >= 0.999 && reset.is_some_and(|r| r > now) {
            continue;
        }
        if orcaread::pane_event(entry.get("why")) && actives.get(email) == Some(&Some(false)) {
            continue;
        }
        if age.is_some_and(|a| a > retired_s) || !pool.contains(&email.to_lowercase()) {
            return true;
        }
    }
    false
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let loaded = Settings::load(&self.root);
        let s = loaded.as_ref().ok();
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(
            s.and_then(|s| s.number("usageread.poll_s")).unwrap_or(60.0).max(1.0),
        ));
        if s.is_some_and(|s| !s.flag("usageread.enabled")) {
            return Outcome::Unchanged;
        }
        let res = match loaded {
            Ok(s) => self.tick_with(&s, now),
            Err(why) => Err(why),
        };
        match res {
            Ok(_) => Outcome::Changed,
            Err(why) => Outcome::Failed(why),
        }
    }
}

#[cfg(test)]
mod audit18_fail_open_state_tests {
    use super::*;

    #[test]
    fn audit18_usageread_tick_refuses_corrupt_record_overwrite() {
        let dir = std::env::temp_dir().join(format!("fleet-audit18-usageread-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Settings::empty();
        let path = record_path(&s, &dir);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        std::fs::write(&path, "{corrupt-usageread").unwrap();

        let mut pass = Pass::new(
            &dir,
            Some(&dir),
            std::sync::Arc::new(|_| Vec::new()),
            std::sync::Arc::new(|_| Err("unused".into())),
            std::sync::Arc::new(|_, _, _| Ok(())),
        );
        let res = pass.tick(1_700_000_000.0);
        let after = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(res.is_err(), "usageread::Pass::tick must refuse to overwrite corrupt usage record");
        assert_eq!(after, "{corrupt-usageread", "corrupt usage record must remain intact");
    }

    #[test]
    fn audit18_usageread_watch_refuses_corrupt_alarm_overwrite() {
        let dir = std::env::temp_dir().join(format!("fleet-audit18-usageread-alarm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".state")).unwrap();
        let alarm_path = dir.join(".state").join(ALARM_NAME);
        std::fs::write(&alarm_path, "{corrupt-usage-alarm").unwrap();

        let mut pass = Pass::new(
            &dir,
            Some(&dir),
            std::sync::Arc::new(|_| Vec::new()),
            std::sync::Arc::new(|_| Err("unused".into())),
            std::sync::Arc::new(|_, _, _| Ok(())),
        );
        let res = pass.tick(1_700_000_000.0);
        let after = std::fs::read_to_string(&alarm_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(res.is_err(), "usageread::Pass::watch must refuse to overwrite corrupt alarm file");
        assert_eq!(after, "{corrupt-usage-alarm", "corrupt usage-reads-alarm.json must remain intact");
    }
}

#[cfg(test)]
mod summary_words {
    #[test]
    fn a_record_of_another_version_is_not_a_reader_that_never_ran() {
        let dir = std::env::temp_dir().join(format!("fleet-usage-summary-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(super::RECORD_NAME);
        std::fs::write(&path, serde_json::to_string(&serde_json::json!({"v": 2, "accounts": {}})).unwrap()).unwrap();
        let said = super::summary(&path, 1_800_000_000.0, true);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(said, "the usage reader's record is not its v1 shape");
    }
}
