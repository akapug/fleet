
use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::time::age_hm;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
pub(crate) use fleetd_infra::json::truthy_opt as truthy;

/// Duty 2's pane host rate-limit read, bound by the front: `(timeout, refresh)` -> the host's `account list` result.
pub type RateLimits = Arc<dyn Fn(Option<f64>, bool) -> Result<Value, String> + Send + Sync>;

pub const RECORD_V: u64 = 1;
pub const SOURCE: &str = "pane host account list";
/// The rateLimits keys that are configuration, not a provider's reading.
const NOT_PROVIDERS: [&str; 11] = ["minimaxCookieConfigured", "minimaxApiKeyConfigured", "zcodePlanApiKeyConfigured",
    "opencodeGoApiKeyConfigured", "grokAuthConfigured", "cursorAuthConfigured", "claudeTarget", "codexTarget",
    "inactiveClaudeAccounts", "inactiveCodexAccounts", "antigravityAccounts"];
/// The window keys a provider entry carries, with the label each falls back to.
const WINDOW_KEYS: [(&str, &str); 3] = [("session", "5h"), ("weekly", "7d"), ("monthly", "30d")];
pub const REFRESH: &str = "refresh usage in the pane host on the live account home; fleet creds shows the next resident reading";
/// The pane-event dependency in the host's words and in this reader's own sentence: not a rate limit, not a retry.
const PANE_EVENT: [&str; 4] = ["updates the next time claude runs", "updates next time claude runs",
    "updates the next time claude", "updates only when claude runs in its pane"];
pub const RATE_LIMIT_WORDS: [&str; 3] = ["rate limited", "rate-limited", "http_429"];
/// The words the pane host says when an account's sign-in itself has ended (Orca 1.4.322: "Sign in again to use this
/// account."). Every other failed read says nothing about the sign-in.
const SIGN_IN_ENDED_WORDS: [&str; 1] = ["sign in again"];
/// How far apart two logins' reset instants of one window may be and still be ONE meter's.
const ONE_METER_S: f64 = 300.0;
pub const LONGTAIL_FAMILIES: [&str; 1] = ["antigravity"];
const HISTORY_V: u64 = 1;
const READ_STATUS: &str = "ok";
/// The bound the record and the history's tail are read under.
const RECORD_MAX_BYTES: u64 = 4 << 20;
const TAIL_BYTES: u64 = 16384;

/// The pass's line in duty 5's book.
pub const PASS_DOC: &str = "the longtail usage reader's pass: the pane host's rate-limit state (duty 2 PaneHost::rate_limits) \
                            written as the longtail usage record and its paced history";

pub(crate) fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

/// Python's `str(value or "")` for the error words a predicate reads.
fn words(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(other) if truthy(Some(other)) => other.to_string(),
        _ => String::new(),
    }
}

pub(crate) fn epoch_ts(at: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_else(|| "?".into())
}

pub fn mask_identity(value: &str) -> String {
    let email_like = value.split_whitespace().any(|w| {
        w.split_once('@').is_some_and(|(l, d)| !l.is_empty() && !d.contains('@') && d.rsplit_once('.').is_some_and(|(h, t)| {
            !h.is_empty() && t.chars().take_while(char::is_ascii_alphabetic).count() >= 2
        }))
    });
    if !email_like {
        return value.to_owned();
    }
    let (local, domain) = value.split_once('@').unwrap_or((value, ""));
    let head: String = local.chars().take(1).collect();
    format!("{}…@{domain}", if head.is_empty() { "?" } else { &head })
}

/// Orca's `resetsAt`/`updatedAt` are epoch milliseconds; a seconds value is taken as given.
fn epoch_ms(v: Option<&Value>) -> Option<f64> {
    num(v).map(|at| if at > 1e11 { at / 1000.0 } else { at })
}

fn window_label(minutes: Option<f64>, fallback: &str) -> String {
    match minutes {
        None => fallback.to_owned(),
        Some(m) if m % 1440.0 == 0.0 => format!("{}d", (m / 1440.0).floor() as i64),
        Some(m) if m % 60.0 == 0.0 => format!("{}h", (m / 60.0).floor() as i64),
        Some(m) => format!("{}m", m as i64),
    }
}

fn window(entry: Option<&Value>, fallback: &str) -> Option<Value> {
    let entry = entry?.as_object()?;
    let used = num(entry.get("usedPercent"))?;
    let minutes = num(entry.get("windowMinutes"));
    Some(json!({"label": window_label(minutes, fallback), "used_pct": used, "window_min": minutes,
                "reset_at": epoch_ms(entry.get("resetsAt")), "reset_text": entry.get("resetDescription").cloned().unwrap_or(Value::Null)}))
}

/// One provider's reading: {provider, status, error, updated_at, retry_at, windows, buckets, session_unopened}. Pure.
fn provider(name: &str, entry: &Map<String, Value>) -> Value {
    let windows: Vec<Value> = WINDOW_KEYS.iter().filter_map(|(k, label)| window(entry.get(*k), label)).collect();
    let mut buckets = Vec::new();
    for b in entry.get("buckets").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
        let Some(used) = num(b.get("usedPercent")) else { continue };
        let minutes = num(b.get("windowMinutes"));
        let group = [b.get("group"), b.get("name")].into_iter().find(|v| truthy(*v)).map_or("?".to_owned(), |v| words(v));
        let fallback = if truthy(b.get("windowName")) { words(b.get("windowName")) } else { "window".to_owned() };
        buckets.push(json!({"group": group, "label": window_label(minutes, &fallback), "used_pct": used, "window_min": minutes,
                            "reset_at": epoch_ms(b.get("resetsAt")), "reset_text": b.get("resetDescription").cloned().unwrap_or(Value::Null)}));
    }
    let meta = entry.get("usageMetadata").filter(|m| m.is_object());
    let status = entry.get("status").cloned().unwrap_or(Value::Null);
    json!({"provider": name, "status": status, "error": entry.get("error").cloned().unwrap_or(Value::Null),
           "updated_at": epoch_ms(entry.get("updatedAt")), "retry_at": epoch_ms(meta.and_then(|m| m.get("retryAtMs"))),
           "windows": windows, "buckets": buckets,
           "session_unopened": entry.contains_key("session") && entry["session"].is_null() && status == json!("ok")})
}

fn reads(r: &Value) -> bool {
    r["windows"].as_array().is_some_and(|w| !w.is_empty()) && !truthy(r.get("error"))
        && !matches!(r["status"].as_str(), Some("error" | "unavailable"))
}

fn updated(r: &Value) -> f64 {
    num(r.get("updated_at")).unwrap_or(f64::NEG_INFINITY)
}

/// The one reading of an account TWO of the host's logins name: a login that reads is never displaced by one that does
/// not; two that read are one meter when every window of a day or more they share resets at the same instant (the newer
/// observation stands); two that read different meters leave the address UNKNOWN naming both. Pure.
fn one_meter(prior: &Value, reading: &Value) -> Value {
    if reads(prior) != reads(reading) {
        return if reads(prior) { prior.clone() } else { reading.clone() };
    }
    let newest = if updated(reading) > updated(prior) { reading } else { prior };
    if !reads(prior) {
        let dead = |r: &Value| r.get("error").is_some_and(|e| sign_in_ended(&words(Some(e))));
        if dead(prior) != dead(reading) {
            return if dead(prior) { reading.clone() } else { prior.clone() };
        }
        return newest.clone();
    }
    let theirs: BTreeMap<String, Option<f64>> = prior["windows"].as_array().into_iter().flatten()
        .map(|w| (words(w.get("label")), num(w.get("reset_at")))).collect();
    for w in reading["windows"].as_array().into_iter().flatten() {
        let (a, b) = (theirs.get(&words(w.get("label"))).copied().flatten(), num(w.get("reset_at")));
        let span = num(w.get("window_min")).unwrap_or(0.0) * 60.0;
        let (Some(a), Some(b)) = (a, b) else { continue };
        if span < 86400.0 {
            continue;
        }
        let apart = (a - b).abs() % span;
        if apart.min(span - apart) > ONE_METER_S {
            let mut out = newest.clone();
            out["identity_key"] = Value::Null;
            out["windows"] = json!([]);
            out["error"] = json!(format!("two logins of this address read different meters (their {} windows reset {} and {}), so \
                neither is this account's reading; {REFRESH}", words(w.get("label")), epoch_ts(a.min(b)), epoch_ts(a.max(b))));
            return out;
        }
    }
    newest.clone()
}

fn login_of(row: &Value) -> Map<String, Value> {
    row.get("login").and_then(Value::as_object).cloned().unwrap_or_default()
}

fn account_rows<'a>(result: &'a Value, provider: &str) -> impl Iterator<Item = &'a Value> {
    result.get(provider).and_then(|p| p.get("accounts")).and_then(Value::as_array).into_iter().flatten().filter(|r| r.is_object())
}

/// (address, stale why): the address one host account id names, its home's own identity before the host's label; a home
/// whose identity and login files name different plans names no account yet.
fn address_of(result: &Value, provider: &str, account_id: &Value) -> (Option<String>, Option<String>) {
    if !truthy(Some(account_id)) {
        return (None, None);
    }
    if let Some(row) = account_rows(result, provider).find(|r| r.get("id") == Some(account_id)) {
        let login = login_of(row);
        let text = |v: Option<&Value>| v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        if truthy(login.get("stale")) {
            let who = text(login.get("email")).or_else(|| text(row.get("email"))).unwrap_or_else(|| "?".into());
            return (None, Some(format!("its home still names {} on a {} plan while its login is a {} plan: the home has not been \
                rewritten since that login, so this is not that account's reading", mask_identity(&who),
                text(login.get("plan")).unwrap_or_else(|| "?".into()), text(login.get("tokenPlan")).unwrap_or_else(|| "?".into()))));
        }
        return (text(login.get("email")).or_else(|| text(row.get("email"))), None);
    }
    (None, None)
}

fn expiry(v: Option<&Value>) -> Option<f64> {
    num(v).and_then(fleetd_seats::host::ratelimits::expiry_epoch_s)
}

/// The epoch seconds one host account's own home says its access token expires at (the adapter's `expires_at` FIELD).
fn login_expiry(result: &Value, provider: &str, account_id: &Value) -> Value {
    if !truthy(Some(account_id)) {
        return Value::Null;
    }
    account_rows(result, provider).find(|r| r.get("id") == Some(account_id))
        .and_then(|row| expiry(login_of(row).get("expires_at"))).map_or(Value::Null, Value::from)
}

fn id_words(account_id: &Value) -> String {
    account_id.as_str().map_or_else(|| account_id.to_string(), str::to_owned)
}

pub fn parse(answer: &Value) -> Value {
    let Some(result) = answer.get("result").filter(|r| r.is_object()) else {
        return json!({"families": {}, "accounts": {}, "why": "pane host account list carried no result block"});
    };
    let Some(limits) = result.get("rateLimits").and_then(Value::as_object) else {
        return json!({"families": {}, "accounts": {}, "why": "pane host account list carried no rateLimits block"});
    };
    let mut families = Map::new();
    for (name, entry) in limits {
        if let (false, Some(entry)) = (NOT_PROVIDERS.contains(&name.as_str()), entry.as_object()) {
            families.insert(name.clone(), provider(name, entry));
        }
    }
    let mut accounts: Map<String, Value> = Map::new();
    let mut held_out: BTreeMap<(String, String), Value> = BTreeMap::new();
    let mut keep = |provider_name: &str, account_id: &Value, reading: Value| {
        let (address, stale) = address_of(result, provider_name, account_id);
        let login = id_words(account_id);
        if let Some(why) = stale {
            let slot = (provider_name.to_owned(), login.clone());
            if held_out.get(&slot).is_none_or(|prior| updated(&reading) > updated(prior)) {
                let mut r = reading;
                r["provider"] = json!(provider_name);
                r["login"] = json!(login.chars().take(8).collect::<String>());
                r["why"] = json!(why);
                r["expires_at"] = login_expiry(result, provider_name, account_id);
                held_out.insert(slot, r);
            }
            return;
        }
        let Some(address) = address else { return };
        let key = format!("{provider_name}:{}", mask_identity(&address));
        let identity = json!(crate::autoswitch::rule::measured_key(&address));
        let prior = accounts.get(&key).cloned();
        let active = prior.as_ref().is_some_and(|p| truthy(p.get("active"))) || truthy(reading.get("active"));
        let mut logins: Vec<String> = prior.as_ref().and_then(|p| p["logins"].as_array()).into_iter().flatten()
            .filter_map(Value::as_str).map(str::to_owned).collect();
        logins.push(login.clone());
        logins.sort();
        logins.dedup();
        let mut set_active = prior.is_some();
        let mut next = match &prior {
            Some(p) if p.get("identity_key").is_none_or(Value::is_null) => p.clone(),
            Some(p) if p.get("identity_key") != Some(&identity) => {
                set_active = false;
                let mut r = reading.clone();
                r["error"] = json!(format!("masked account identity ambiguous; {REFRESH}"));
                r["identity_key"] = Value::Null;
                r
            }
            Some(p) if p["logins"].as_array().is_some_and(|l| l.contains(&json!(login))) => {
                let (mut latest, older) = if updated(&reading) > updated(p) { (reading.clone(), p.clone()) } else { (p.clone(), reading.clone()) };
                latest["identity_key"] = identity.clone();
                if logins.len() == 1 {
                    latest["active"] = json!(active);
                    latest["logins"] = json!(logins);
                    if let Some(m) = latest.as_object_mut() {
                        keep_sample(m, &older, None);
                    }
                }
                latest
            }
            Some(p) => {
                let merged = one_meter(p, &reading);
                let unproven = merged.get("identity_key").is_some_and(Value::is_null);
                let mut r = merged;
                r["identity_key"] = if unproven { Value::Null } else { identity.clone() };
                r
            }
            None => {
                let mut r = reading.clone();
                r["identity_key"] = identity.clone();
                r
            }
        };
        if set_active {
            next["active"] = json!(active);
        }
        next["logins"] = json!(logins);
        next["expires_at"] = login_expiry(result, provider_name, account_id);
        accounts.insert(key, next);
    };
    for (list, provider_name) in [("inactiveCodexAccounts", "codex"), ("inactiveClaudeAccounts", "claude")] {
        for row in limits.get(list).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object) {
            if let (Some(r), true) = (row.get("rateLimits").and_then(Value::as_object), truthy(row.get("accountId"))) {
                keep(provider_name, &row["accountId"], provider(provider_name, r));
            }
        }
    }
    for provider_name in ["codex", "claude"] {
        let active_id = result.get(provider_name).and_then(|p| p.get("activeAccountId")).filter(|v| truthy(Some(v))).cloned();
        if let (Some(active), Some(id)) = (limits.get(provider_name).and_then(Value::as_object), active_id) {
            let mut r = provider(provider_name, active);
            r["active"] = json!(true);
            keep(provider_name, &id, r);
        }
    }
    json!({"families": families, "accounts": accounts, "why": null, "held_out": held_out.into_values().collect::<Vec<_>>()})
}

fn keep_sample(reading: &mut Map<String, Value>, older: &Value, collected: Option<f64>) {
    let this = Value::Object(reading.clone());
    if reading_why(Some(&this), Some(0.0), 0.0, None).is_none() {
        return;
    }
    let mut sample = older.get("last_good").cloned().unwrap_or(Value::Null);
    if reading_why(Some(older), Some(0.0), 0.0, None).is_none() {
        sample = json!({"updated_at": older.get("updated_at"), "provider": older.get("provider"),
                        "windows": older.get("windows"), "buckets": older.get("buckets")});
    }
    let at = num(sample.get("updated_at"));
    let attempt = num(reading.get("updated_at"));
    let held = num(reading.get("last_good").and_then(|l| l.get("updated_at")));
    if let (Some(at), Some(attempt)) = (at, attempt) {
        if 0.0 <= at && at <= attempt && collected.is_none_or(|c| at <= c) && held.is_none_or(|h| h < at) {
            reading.insert("last_good".into(), sample);
        }
    }
}

pub fn read_once(answer: Result<Value, String>, now: f64) -> Value {
    match answer {
        Err(err) => json!({"v": RECORD_V, "at": now, "families": {}, "accounts": {},
            "why": format!("pane host rate-limit state unreadable ({})", if err.is_empty() { "no answer" } else { &err })}),
        Ok(result) => {
            let got = parse(&json!({"result": result}));
            json!({"v": RECORD_V, "at": now, "families": got["families"], "accounts": got["accounts"], "why": got["why"],
                   "held_out": got.get("held_out").cloned().unwrap_or_else(|| json!([]))})
        }
    }
}

pub fn pane_event(error: Option<&Value>) -> bool {
    error.is_some_and(|e| pane_event_words(&words(Some(e))))
}

/// [`pane_event`] on the reason's own words, for a caller that already holds the text.
pub fn pane_event_words(why: &str) -> bool {
    let text = why.to_lowercase();
    PANE_EVENT.iter().any(|p| text.contains(p))
}

/// The host's reason says the account's sign-in has ended, not only that a read failed.
pub fn sign_in_ended(why: &str) -> bool {
    let text = why.to_lowercase();
    SIGN_IN_ENDED_WORDS.iter().any(|w| text.contains(w))
}

/// Maximum age in seconds of a pane-host usage reading before it counts as stale.
pub const MAX_AGE_S: f64 = 1200.0;

/// The reader's own staleness reason (the host reading carried no error, only aged past [`MAX_AGE_S`]).
pub fn reading_stale(why: Option<&Value>) -> bool {
    why.is_some_and(|w| words(Some(w)).starts_with("pane host reading stale"))
}

pub fn is_rate_limit(why: &str) -> bool {
    let text = why.to_lowercase();
    RATE_LIMIT_WORDS.iter().any(|w| text.contains(w))
}

fn rate_limited(reading: &Value) -> bool {
    let error = reading.get("error");
    if pane_event(error) {
        return false;
    }
    num(reading.get("retry_at")).is_some() || (truthy(error) && is_rate_limit(&words(error)))
}

/// [(who, retry instant)]: each Claude reading whose host-stated retry instant is still ahead, the soonest first. Pure.
pub fn retry_holds(rec: &Value, now: f64) -> Vec<(String, f64)> {
    let mut named: Vec<(String, Option<&Value>)> = rec["accounts"].as_object().into_iter().flatten()
        .filter(|(k, _)| k.starts_with("claude:")).map(|(k, r)| (k.clone(), Some(r))).collect();
    named.push(("claude".into(), rec["families"].get("claude")));
    for r in rec["held_out"].as_array().into_iter().flatten().filter(|r| r.is_object() && r["provider"] == json!("claude")) {
        named.push((format!("claude login {}", words(r.get("login"))), Some(r)));
    }
    let mut out: Vec<(String, f64)> = named.into_iter()
        .filter_map(|(who, r)| r.filter(|r| r.is_object()).and_then(|r| num(r.get("retry_at"))).map(|at| (who, at)))
        .filter(|(_, at)| *at > now).collect();
    out.sort_by(|a, b| a.1.total_cmp(&b.1));
    out
}

/// (refresh, why not): whether this tick asks the host to refresh its stale accounts. Pure.
pub fn refresh_plan(previous: &Value, now: f64, min_s: f64) -> (bool, Option<String>) {
    let state = previous.get("refresh").filter(|r| truthy(Some(r))).cloned().unwrap_or_else(|| json!({}));
    let mut holds = retry_holds(previous, now);
    if let Some([who, at]) = state.get("hold").and_then(Value::as_array).map(Vec::as_slice) {
        if holds.is_empty() && num(Some(at)).unwrap_or(0.0) > now {
            holds = vec![(words(Some(who)), num(Some(at)).unwrap_or(0.0))];
        }
    }
    if let Some((who, at)) = holds.last() {
        return (false, Some(format!("refresh held until {}: the host says {who} is rate limited until then", epoch_ts(*at))));
    }
    let asked = num(state.get("asked_at"));
    let gap = state["spacing"].as_object().into_iter().flatten().filter_map(|(_, v)| num(Some(v))).fold(min_s, f64::max);
    if let Some(asked) = asked.filter(|a| (0.0..gap).contains(&(now - a))) {
        return (false, Some(format!("refresh spaced: last asked {} ago, next at {}", age_hm(now - asked), epoch_ts(asked + gap))));
    }
    (true, None)
}

/// The record's `refresh` block after one read: {asked_at, spacing, counted, hold, why}. Pure.
pub fn refresh_state(prior: &Value, rec: &Value, now: f64, asked: bool, why: Option<String>, min_s: f64, max_s: f64) -> Value {
    let nums = |key: &str| -> BTreeMap<String, f64> {
        prior.get(key).and_then(Value::as_object).into_iter().flatten().filter_map(|(k, v)| num(Some(v)).map(|n| (k.clone(), n))).collect()
    };
    let (mut spacing, mut counted) = (nums("spacing"), nums("counted"));
    let accounts = rec["accounts"].as_object().cloned().unwrap_or_default();
    if !accounts.is_empty() {
        spacing.retain(|k, _| accounts.contains_key(k));
        counted.retain(|k, _| accounts.contains_key(k));
    }
    for (key, reading) in &accounts {
        let at = num(reading.get("updated_at"));
        let newer = at.filter(|at| *at > counted.get(key).copied().unwrap_or(f64::NEG_INFINITY));
        if reads(reading) || (newer.is_some() && pane_event(reading.get("error"))) {
            // A new pane-inactive answer says refreshing cannot help this account. Its old spacing
            // must not pace the other accounts; a transient host failure says nothing about recovery.
            spacing.remove(key);
            counted.remove(key);
        } else if let Some(at) = newer.filter(|_| rate_limited(reading)) {
            let next = (max_s).min(min_s.max(spacing.get(key).copied().unwrap_or(min_s)) * 2.0);
            spacing.insert(key.clone(), next);
            counted.insert(key.clone(), at);
        }
    }
    let mut hold = retry_holds(rec, now).last().map_or(Value::Null, |(who, at)| json!([who, at]));
    if let Some(kept) = prior.get("hold").filter(|k| k.as_array().is_some_and(|a| a.len() == 2)) {
        if accounts.is_empty() && num(kept.get(1)).unwrap_or(0.0) > now {
            hold = kept.clone();
        }
    }
    json!({"asked_at": if asked { Some(now) } else { num(prior.get("asked_at")) }, "spacing": spacing, "counted": counted,
           "hold": hold, "why": why})
}

/// {group: [meter]} of one provider reading: its bucket groups, else the provider itself with its windows. Pure.
pub fn groups_of(reading: &Value) -> BTreeMap<String, Vec<Value>> {
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for b in reading["buckets"].as_array().into_iter().flatten() {
        out.entry(words(b.get("group"))).or_default().push(b.clone());
    }
    if out.is_empty() && truthy(reading.get("windows")) {
        let name = reading.get("provider").map_or_else(|| "None".into(), |p| words(Some(p)));
        out.insert(name, reading["windows"].as_array().cloned().unwrap_or_default());
    }
    out
}

/// One history row per bucket group of each paced provider whose reading read, stamped with the host's own observation
/// instant. Pure.
pub fn history_rows(rec: &Value, providers: &[&str]) -> Vec<Value> {
    let mut rows = Vec::new();
    for p in providers {
        let reading = rec["families"].get(*p).cloned().unwrap_or(Value::Null);
        let at = num(reading.get("updated_at"));
        let Some(at) = at.filter(|_| truthy(Some(&reading)) && !truthy(reading.get("error"))
            && !matches!(reading["status"].as_str(), Some("error" | "unavailable"))) else { continue };
        for (group, meters) in groups_of(&reading) {
            let gauges: Vec<Value> = meters.iter().filter_map(|m| num(m.get("used_pct")).map(|u| json!({"label": m.get("label"),
                "utilization": u / 100.0, "reset": m.get("reset_at"), "window_min": m.get("window_min")}))).collect();
            if !gauges.is_empty() {
                rows.push(json!({"v": HISTORY_V, "provider": p, "account": group, "probed_at": epoch_ts(at), "status": READ_STATUS,
                                 "source": SOURCE, "gauges": gauges}));
            }
        }
    }
    rows
}

/// {(provider, account): its newest probed_at} from the history's tail, or {} when it does not read.
fn last_stamps(path: &Path) -> BTreeMap<(String, String), Value> {
    let Ok((bytes, _)) = fleetd_infra::fs::read_no_follow(path, TAIL_BYTES, true) else { return BTreeMap::new() };
    String::from_utf8_lossy(&bytes).lines().filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|r| r.is_object() && truthy(r.get("account")))
        .map(|r| ((words(r.get("provider")), words(r.get("account"))), r.get("probed_at").cloned().unwrap_or(Value::Null))).collect()
}

/// Append JSON lines to a ledger file, no-follow, creating it 0600.
pub(crate) fn append_lines(path: &Path, rows: &[Value], sort: bool) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if rows.is_empty() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let text: String = rows.iter().map(|r| format!("{}\n", if sort { crate::orcaread::sorted(r) } else { r.to_string() })).collect();
    let mut f = fleetd_infra::fs::open_no_follow(path, std::fs::OpenOptions::new().append(true).create(true).mode(0o600), false)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(text.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

pub(crate) fn sorted(v: &Value) -> String {
    v.to_string()
}

/// Write a record atomically, mode 0600, its folder made first.
pub(crate) fn write_record(path: &Path, rec: &Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    fleetd_infra::fs::replace_atomic(path, sorted(rec).as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Read a versioned JSON record for a write path: `NotFound` is `Ok(None)`; unreadable/corrupt/invalid records are `Err`
/// so callers never wipe existing state on I/O or decode failure.
pub(crate) fn try_load_versioned(path: &Path, v: u64, key: &str) -> Result<Option<Value>, String> {
    let bytes = match fleetd_infra::filecache::read_bounded(path, RECORD_MAX_BYTES) {
        Ok(got) => got,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    if i64::try_from(v).is_ok_and(|n| fleetd_infra::json::py_eq_int(doc.get("v"), n)) && doc[key].is_object() {
        Ok(Some(doc))
    } else {
        Err(format!("{}: invalid or corrupt v{v} record", path.display()))
    }
}

pub(crate) fn load_versioned(path: &Path, v: u64, key: &str) -> Option<Value> {
    try_load_versioned(path, v, key).ok().flatten()
}

/// File name of the longtail usage record under `<state root>/.state`.
pub(crate) const RECORD_NAME: &str = "longtail-usage.json";

pub fn record_path(root: &Path, _s: &Settings) -> PathBuf {
    root.join(".state").join(RECORD_NAME)
}

pub fn history_path(root: &Path, _s: &Settings) -> PathBuf {
    root.join(".state").join("longtail-usage-history.jsonl")
}

/// The record at `root`, or None.
pub fn load(root: &Path, s: &Settings) -> Option<Value> {
    load_versioned(&record_path(root, s), RECORD_V, "families")
}

/// The older of the host observation and collection clocks, never this poll's timestamp alone.
pub fn reading_age(reading: Option<&Value>, collected: Option<f64>, now: f64) -> Option<f64> {
    let updated = num(reading.and_then(|r| r.get("updated_at")))?;
    let collected = collected?;
    ((0.0..=now).contains(&updated) && (0.0..=now).contains(&collected)).then(|| now - updated.min(collected))
}

fn pane_event_why(reading: &Value, age: Option<f64>) -> String {
    match num(reading.get("updated_at")) {
        None => "pane host: this account has no reading because its usage updates only when Claude runs in its pane; no retry \
                 or backoff produces one, and it reports again only once that pane runs".into(),
        Some(asked) => format!("pane host: this account has no reading because its usage updates only when Claude runs in its \
            pane; the host last asked {} ({} ago) and got that answer, so no retry or backoff produces one and it reports again \
            only once that pane runs", epoch_ts(asked), age_hm(age.unwrap_or(0.0))),
    }
}

/// The reason a provider's reading is not a reading, or None when it is one. Pure.
pub fn reading_why(reading: Option<&Value>, age: Option<f64>, max_age: f64, now: Option<f64>) -> Option<String> {
    if let Some(r) = reading.filter(|r| truthy(r.get("error"))) {
        if pane_event(r.get("error")) {
            return Some(pane_event_why(r, age));
        }
        if let (Some(now), Some(at)) = (now, expiry(r.get("expires_at"))) {
            if now >= at {
                return Some(format!("pane host: token lapsed (its access token expired {} ago, from the home's expiresAt); the \
                    usage endpoint answers 429 then 401 until the client refreshes it, so the reader runs one keepalive in the \
                    account's own home; {REFRESH}", age_hm(now - at)));
            }
        }
        let old = age.map_or(String::new(), |a| format!(" (answer {} old)", age_hm(a)));
        return Some(format!("pane host: {}{old}; {REFRESH}", words(r.get("error"))));
    }
    let Some(age) = age.filter(|a| a.is_finite()) else { return Some(format!("pane host observation clock unavailable or invalid; {REFRESH}")) };
    if !max_age.is_finite() || age > max_age {
        return Some(format!("pane host reading stale (read {} ago, bound {}s); {REFRESH}", age_hm(age), max_age as i64));
    }
    let Some(r) = reading else { return Some("pane host carries no reading for this family".into()) };
    if matches!(r["status"].as_str(), Some("error" | "unavailable")) {
        return Some(format!("pane host status {}; {REFRESH}", words(r.get("status"))));
    }
    if !truthy(r.get("windows")) && !truthy(r.get("buckets")) {
        let status = if truthy(r.get("status")) { words(r.get("status")) } else { "?".into() };
        return Some(format!("pane host carried no window (status {status})"));
    }
    None
}

/// Display only: the observation and recorded resets of a held sample.
fn sample_why(sample: &Value, age: f64) -> String {
    let mut meters = Vec::new();
    for (group, rows) in groups_of(sample) {
        for row in rows {
            let mut text = format!("{}{} {}% used", if truthy(sample.get("buckets")) { format!("{group} ") } else { String::new() },
                words(row.get("label")), crate::orcaread::pct_g(num(row.get("used_pct")).unwrap_or(0.0)));
            if let Some(reset) = num(row.get("reset_at")) {
                text += &format!(" (recorded reset {})", epoch_ts(reset));
            }
            meters.push(text);
        }
    }
    format!("stale sample from {} ({} ago; display only): {}", epoch_ts(num(sample.get("updated_at")).unwrap_or(0.0)), age_hm(age),
        meters.join(", "))
}

/// Python's `%g` for a percent.
pub(crate) fn pct_g(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e6 { format!("{}", v as i64) } else { format!("{v}") }
}

/// {`<provider>:<masked address>`: reading} of each account, plus one per bucket group of a bucket provider. An account
/// past its age limit takes its status-line reading from `lines` (crate::statusreading). Pure.
pub fn account_readings(rec: Option<&Value>, lines: &[Value], s: &Settings, now: f64) -> Map<String, Value> {
    let Some(rec) = rec else { return Map::new() };
    let max_age = MAX_AGE_S;
    let mut readings = rec["accounts"].as_object().cloned().unwrap_or_default();
    for (p, reading) in rec["families"].as_object().into_iter().flatten() {
        if !truthy(reading.get("buckets")) {
            continue;
        }
        let family = crate::modes::family_word(p, s);
        for (group, rows) in groups_of(reading) {
            let mut r = reading.clone();
            r["windows"] = json!(rows);
            r["buckets"] = json!([]);
            readings.insert(format!("{family}:{}", group.to_lowercase()), r);
        }
    }
    let collected = num(rec.get("at"));
    let lined = crate::statusreading::place(lines, rec, max_age, now).best;
    let mut out = Map::new();
    for (address, mut reading) in readings {
        let mut age = reading_age(Some(&reading), collected, now);
        let mut source = SOURCE;
        // Past its age limit the account's status line stands in; a sign-in the host says ended, an unproven/ambiguous
        // identity, or an unavailable/skewed clock (age == None) stays the host's own word.
        let past = truthy(reading.get("identity_key"))
            && age.is_some_and(|a| a > max_age)
            && !reading.get("error").is_some_and(|e| sign_in_ended(&words(Some(e))));
        if let Some((at, stood)) = lined.get(address.as_str()).filter(|_| past)
            .and_then(|line| num(line.get("at")).zip(crate::statusreading::stand_in(line, &reading, now))) {
            (age, source, reading) = (Some(now - at), crate::statusreading::SOURCE, stood);
        }
        let mut why = reading_why(Some(&reading), age, max_age, Some(now));
        let error = reading.get("error");
        let limited = truthy(error) && !pane_event(error) && is_rate_limit(&words(error));
        if limited && age.is_some() && truthy(reading.get("identity_key")) && reading["logins"].as_array().is_some_and(|l| l.len() == 1) {
            let sample = reading.get("last_good");
            if let (Some(sa), Some(a)) = (reading_age(sample, collected, now), age) {
                if a <= sa {
                    why = why.map(|w| format!("{w}; {}", sample_why(sample.unwrap_or(&Value::Null), sa)));
                }
            }
        }
        let windows = reading["windows"].as_array().cloned().unwrap_or_default();
        let best = if limited { None } else {
            windows.iter().filter(|w| num(w.get("used_pct")).is_some())
                .fold(None::<&Value>, |b, w| if b.is_none_or(|b| num(w.get("used_pct")) > num(b.get("used_pct"))) { Some(w) } else { b })
        };
        let used = best.filter(|_| why.is_none()).and_then(|b| num(b.get("used_pct")));
        out.insert(address, json!({"used_pct": used, "left_pct": used.map(|u| ((100.0 - u) * 10.0).round() / 10.0),
            "window_min": best.and_then(|b| b.get("window_min")), "reset_at": best.and_then(|b| b.get("reset_at")),
            "source": source, "age_s": age, "why": why, "observed_at": num(reading.get("updated_at")),
            "retry_at": num(reading.get("retry_at")), "identity_key": reading.get("identity_key"),
            "expires_at": expiry(reading.get("expires_at")), "windows": if why.is_some() { vec![] } else { windows },
            "active": reading.get("active") == Some(&json!(true)),
            "session_unopened": why.is_none() && reading.get("session_unopened") == Some(&json!(true))}));
    }
    out
}

/// Choose the best pane-host reading among duplicates of the same identity: a live reading with windows beats a
/// non-dead reading (idle/stale/transient), which beats a dead copy whose sign-in ended ("Sign in again"); ties
/// break on newest observation timestamp, then `active`.
pub fn best_reading<'a>(iter: impl IntoIterator<Item = &'a Value>) -> Option<&'a Value> {
    let rank = |r: &Value| -> (u8, f64, bool) {
        let has_wins = r["windows"].as_array().is_some_and(|w| !w.is_empty());
        let ok = has_wins && !truthy(r.get("why")) && !truthy(r.get("error"));
        let dead = r.get("why").or_else(|| r.get("error")).is_some_and(|w| sign_in_ended(&words(Some(w))));
        let tier = if ok { 3 } else if has_wins { 2 } else if !dead { 1 } else { 0 };
        let at = num(r.get("observed_at")).or_else(|| num(r.get("updated_at"))).unwrap_or(f64::NEG_INFINITY);
        let active = r.get("active") == Some(&json!(true));
        (tier, at, active)
    };
    iter.into_iter().max_by(|a, b| {
        let (ta, oa, aa) = rank(a);
        let (tb, ob, ab) = rank(b);
        ta.cmp(&tb).then(oa.total_cmp(&ob)).then(aa.cmp(&ab))
    })
}

/// THE ONE IDENTITY GATE: the reading of the account whose opaque identity key is `identity`, or None.
pub fn reading_of<'a>(readings: &'a Map<String, Value>, provider: &str, identity: &str) -> Option<&'a Value> {
    let prefix = format!("{provider}:");
    best_reading(readings.iter().filter(|(k, r)| k.starts_with(&prefix) && r.get("identity_key") == Some(&json!(identity))).map(|(_, r)| r))
}

/// Why the account the masked `label` names has no reading `reading_of` gives.
pub fn unproven_why(readings: &Map<String, Value>, provider: &str, label: &str) -> String {
    match readings.get(&format!("{provider}:{label}")) {
        Some(got) if got.is_object() && got.get("identity_key").is_none_or(Value::is_null) => {
            let why = if truthy(got.get("why")) { words(got.get("why")) } else { "no identity".into() };
            format!("pane host account identity unproven ({why}); {REFRESH}")
        }
        _ => format!("pane host has no account reading; {REFRESH}"),
    }
}

/// {provider: group} from `orcaread.merged_families`' `a=b` words: a and b are one pool, named for the pair.
fn merged(words: &[String]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for word in words {
        if let Some((l, r)) = word.split_once('=').map(|(l, r)| (l.trim(), r.trim())).filter(|(l, r)| !l.is_empty() && !r.is_empty()) {
            let group = format!("{l}+{r}");
            out.insert(l.to_owned(), group.clone());
            out.insert(r.to_owned(), group);
        }
    }
    out
}

/// The meter with the highest used percent, the first on a tie (Python's `max`).
fn binding<'a>(rows: impl IntoIterator<Item = &'a Value>) -> Option<&'a Value> {
    rows.into_iter().fold(None::<&Value>, |b, w| if b.is_none_or(|b| num(w.get("used_pct")) > num(b.get("used_pct"))) { Some(w) } else { b })
}

/// The binding window or bucket a pool states, when it states its own (a bucket pool).
struct Bind {
    window: Value,
    reset: Value,
    used: Option<f64>,
}

/// One pool in the capacity room's shape, carrying its source and its age. A stale or failed reading is never dressed as
/// a live percentage, and a percent is never printed beside another window's reset.
#[allow(clippy::too_many_arguments)]
fn pool(name: &str, family: &str, now: f64, windows: Vec<Value>, age: Option<f64>, why: Option<String>, members: Vec<String>,
        bind: Option<Bind>) -> Value {
    let best = binding(&windows).cloned();
    let pick = |own: Option<&Value>, key: &str| own.filter(|v| !v.is_null()).cloned()
        .unwrap_or_else(|| best.as_ref().map_or(Value::Null, |b| b[key].clone()));
    let used = bind.as_ref().and_then(|b| b.used).or_else(|| best.as_ref().and_then(|b| num(b.get("used_pct")))).filter(|_| why.is_none());
    json!({"name": name, "family": family, "scope": "shared", "pool_id": name, "accounts": 1, "ts": now,
           "state": if used.is_none() { "UNKNOWN" } else { "READ" }, "used_pct": used,
           "left_pct": used.map(|u| ((100.0 - u) * 10.0).round() / 10.0), "capacity_pct": 100.0,
           "window_min": pick(bind.as_ref().map(|b| &b.window), "window_min"), "reset_at": pick(bind.as_ref().map(|b| &b.reset), "reset_at"),
           "source": SOURCE, "age_s": age, "windows": windows, "members": members, "why": why})
}

fn windows_of(reading: Option<&Value>) -> Vec<Value> {
    reading.and_then(|r| r["windows"].as_array()).cloned().unwrap_or_default()
}

pub fn pools(rec: Option<&Value>, s: &Settings, now: f64) -> (Vec<Value>, Option<String>) {
    let Some(rec) = rec else { return (Vec::new(), Some("pane host usage record absent (the reader has not run)".into())) };
    let max_age = MAX_AGE_S;
    let merged = merged(&["grok=cursor".to_owned()]);
    let skip: Vec<String> = ["claude", "codex"]
        .into_iter()
        .chain(LONGTAIL_FAMILIES.iter().copied())
        .chain(["muse", "minimax", "zcode", "kimi"])
        .map(str::to_owned)
        .collect();
    let collected = num(rec.get("at"));
    let (mut out, mut seen) = (Vec::new(), BTreeMap::<String, Vec<(String, Value)>>::new());
    for (provider, reading) in rec["families"].as_object().into_iter().flatten() {
        if skip.contains(provider) {
            continue;
        }
        let age = reading_age(Some(reading), collected, now);
        if let Some(group) = merged.get(provider) {
            seen.entry(group.clone()).or_default().push((provider.clone(), reading.clone()));
            continue;
        }
        let why = reading_why(Some(reading), age, max_age, Some(now));
        let family = crate::modes::family_word(provider, s);
        if truthy(reading.get("buckets")) {
            for (group, rows) in groups_of(reading) {
                let Some(bind) = binding(&rows).cloned() else { continue };
                let why = why.clone().or_else(|| num(bind.get("used_pct")).is_none().then(|| "no reading in this bucket".to_owned()));
                let used = num(bind.get("used_pct")).filter(|_| why.is_none());
                let name = group.to_lowercase();
                let mut p = pool(&format!("{name} pool"), &name, now, Vec::new(), age, why, Vec::new(),
                                 Some(Bind { window: bind["window_min"].clone(), reset: bind["reset_at"].clone(), used }));
                p["buckets"] = json!(rows);
                p["provider"] = json!(family);
                out.push(p);
            }
            continue;
        }
        out.push(pool(&format!("{family} pool"), &family, now, windows_of(Some(reading)), age, why, Vec::new(), None));
    }
    for (group, readings) in seen {
        let (mut best, mut best_why, mut age) = (None::<&Value>, None::<String>, None);
        let max_used = |r: &Value| r["windows"].as_array().into_iter().flatten().filter_map(|w| num(w.get("used_pct"))).reduce(f64::max);
        for (_, reading) in &readings {
            age = reading_age(Some(reading), collected, now);
            match reading_why(Some(reading), age, max_age, Some(now)) {
                None if best.is_none_or(|b| max_used(reading) > max_used(b)) => best = Some(reading),
                None => {}
                Some(why) => { best_why.get_or_insert(why); }
            }
        }
        let why = if best.is_some() { None } else { Some(best_why.unwrap_or_else(|| "pane host carries no reading for this family".into())) };
        let age = best.map_or(age, |b| reading_age(Some(b), collected, now));
        let mut p = pool(&format!("{group} pool"), &group, now, windows_of(best), age, why, readings.iter().map(|(p, _)| p.clone()).collect(), None);
        let members: Map<String, Value> = readings.iter().map(|(provider, r)| {
            let why = reading_why(Some(r), reading_age(Some(r), collected, now), max_age, Some(now));
            (provider.clone(), json!({"used_pct": if why.is_some() { None } else { max_used(r) }, "why": why}))
        }).collect();
        p["member_readings"] = Value::Object(members);
        out.push(p);
    }
    for p in &mut out {
        if let Some(age) = num(p.get("age_s")) {
            p["fresh_until"] = json!(now - age + max_age);
        }
    }
    (out, rec.get("why").and_then(Value::as_str).map(str::to_owned))
}

pub fn spent_reset(rec: Option<&Value>, _s: &Settings, provider: &str, window: &str, now: f64) -> Result<f64, String> {
    let rec = rec.ok_or("pane host usage record absent (the reader has not run)")?;
    const OTHERS: &[&str] = &["claude", "codex", "muse", "minimax", "zcode", "kimi"];
    if LONGTAIL_FAMILIES.contains(&provider) || OTHERS.contains(&provider) {
        return Err(format!("{provider} has no one login on this host, so its reading names no seat's pool"));
    }
    let label = match window { "daily" => "1d", "weekly" => "7d", "monthly" => "30d", other => other };
    let max_age = MAX_AGE_S;
    let read = |member: &str| -> Result<&Value, String> {
        let reading = rec["families"].get(member).ok_or_else(|| format!("pane host carries no reading for {member}"))?;
        match reading_why(Some(reading), reading_age(Some(reading), num(rec.get("at")), now), max_age, Some(now)) {
            Some(why) => Err(why),
            None => Ok(reading),
        }
    };
    let merged = merged(&["grok=cursor".to_owned()]);
    let partner = merged.get(provider).and_then(|group| merged.iter().find(|(name, g)| *g == group && name.as_str() != provider));
    let reading = read(provider).or_else(|why| partner.and_then(|(name, _)| read(name).ok()).ok_or(why))?;
    let meter = reading["windows"].as_array().into_iter().flatten().find(|w| w["label"] == label)
        .ok_or_else(|| format!("pane host names no {window} window for {provider}"))?;
    let used = num(meter.get("used_pct")).ok_or_else(|| format!("{provider}'s {window} use did not read"))?;
    if used < 100.0 {
        return Err(format!("{provider}'s {window} window reads {used:.0}% used"));
    }
    let reset = num(meter.get("reset_at")).ok_or_else(|| format!("{provider}'s spent {window} window names no reset"))?;
    if reset > now { Ok(reset) } else { Err(format!("{provider}'s {window} reset has passed ({})", epoch_ts(reset))) }
}

pub fn held_out(rec: Option<&Value>, now: f64) -> Vec<Value> {
    let Some(rec) = rec else { return Vec::new() };
    rec["held_out"].as_array().into_iter().flatten().filter(|r| r.is_object()).map(|r| {
        json!({"login": r.get("login"), "provider": r.get("provider"), "why": r.get("why"), "windows": windows_of(Some(r)),
               "error": r.get("error"), "age_s": reading_age(Some(r), num(rec.get("at")), now)})
    }).collect()
}

pub fn summary(s: &Settings, rec: Option<&Value>, now: f64) -> String {
    if let Some(key) = s.meter_off("orcaread.enabled") {
        return format!("pane host usage reader off ({key})");
    }
    let Some(rec) = rec else { return format!("pane host usage reader has not run (no {RECORD_NAME})") };
    let at = num(rec.get("at")).map_or_else(|| "never".into(), |at| age_hm(now - at));
    let mut said = format!("pane host usage reader: read {at} ago");
    if truthy(rec.get("why")) {
        said += &format!(" ({})", words(rec.get("why")));
    }
    let held = words(rec.get("refresh").and_then(|r| r.get("why")));
    if held.starts_with("refresh held") {
        said += &format!("; {held}");
    }
    said
}

pub struct Pass {
    root: PathBuf,
    rates: RateLimits,
}

/// `{provider:masked -> Some(identity_key)}` for managed inactive accounts still listed in `result[provider]["accounts"]`
/// (excluding `activeAccountId`, stale homes, and ambiguous masked addresses).
fn listed_inactive(result: &Value) -> BTreeMap<String, Option<String>> {
    let mut active_keys = BTreeSet::new();
    let mut listed: BTreeMap<String, Option<String>> = BTreeMap::new();
    for provider_name in ["codex", "claude"] {
        let active_id = result.get(provider_name).and_then(|p| p.get("activeAccountId")).filter(|v| truthy(Some(v)));
        for row in account_rows(result, provider_name) {
            let Some(id) = row.get("id").filter(|v| truthy(Some(v))) else { continue };
            let (Some(address), None) = address_of(result, provider_name, id) else { continue };
            let key = format!("{provider_name}:{}", mask_identity(&address));
            if active_id == Some(id) {
                active_keys.insert(key);
                continue;
            }
            let identity = crate::autoswitch::rule::measured_key(&address);
            listed.entry(key)
                .and_modify(|slot| if slot.as_deref() != Some(identity.as_str()) { *slot = None; })
                .or_insert(Some(identity));
        }
    }
    for key in active_keys {
        listed.remove(&key);
    }
    listed
}

impl Pass {
    pub fn new(root: &Path, rates: RateLimits) -> Pass {
        Pass { root: root.to_path_buf(), rates }
    }

    pub fn tick(&self, now: f64) -> Result<Value, String> {
        let s = Settings::load(&self.root)?;
        let path = record_path(&self.root, &s);
        let previous = try_load_versioned(&path, RECORD_V, "families")?.unwrap_or_else(|| json!({}));
        const REFRESH_MIN_S: f64 = 900.0;
        const REFRESH_MAX_S: f64 = 3600.0;
        let min_s = REFRESH_MIN_S;
        let (refresh, why) = refresh_plan(&previous, now, min_s);
        const TIMEOUT_S: f64 = 30.0;
        let answer = (self.rates)(Some(TIMEOUT_S), refresh);
        let listed = answer.as_ref().ok().map(listed_inactive);
        let mut rec = read_once(answer, now);
        if let (Some(listed), Some(prev_accts), Some(accts)) = (
            listed.as_ref(),
            previous.get("accounts").and_then(Value::as_object),
            rec.get_mut("accounts").and_then(Value::as_object_mut),
        ) {
            for (key, older) in prev_accts {
                if accts.contains_key(key) {
                    continue;
                }
                let Some(identity) = older.get("identity_key").and_then(Value::as_str).filter(|id| !id.is_empty()) else {
                    continue;
                };
                if listed.get(key).is_some_and(|id| id.as_deref() == Some(identity)) {
                    let mut kept = older.clone();
                    if let Some(m) = kept.as_object_mut() {
                        m.insert("active".into(), json!(false));
                    }
                    accts.insert(key.clone(), kept);
                }
            }
        }
        rec["refresh"] = refresh_state(previous.get("refresh").unwrap_or(&Value::Null), &rec, now, refresh, why, min_s, REFRESH_MAX_S);
        let collected = num(previous.get("at"));
        if let Some(accounts) = rec["accounts"].as_object_mut() {
            for (key, reading) in accounts.iter_mut() {
                let older = previous.get("accounts").and_then(|a| a.get(key)).filter(|o| o.is_object());
                let Some(reading) = reading.as_object_mut() else { continue };
                let identity = reading.get("identity_key").cloned().unwrap_or(Value::Null);
                let logins = reading.get("logins").cloned().unwrap_or(Value::Null);
                if !truthy(Some(&identity)) || logins.as_array().is_none_or(|l| l.len() != 1) {
                    reading.remove("last_good");
                    continue;
                }
                if let Some(older) = older.filter(|o| o.get("identity_key") == Some(&identity) && o.get("logins") == Some(&logins)) {
                    if collected.is_some_and(|c| c <= now) {
                        keep_sample(reading, older, collected);
                    }
                }
                if reading_age(reading.get("last_good"), Some(now), now).is_none() {
                    reading.remove("last_good");
                }
            }
        }
        write_record(&path, &rec)?;
        let rows = history_rows(&rec, &LONGTAIL_FAMILIES);
        let hist = history_path(&self.root, &s);
        let last = last_stamps(&hist);
        let rows: Vec<Value> = rows.into_iter()
            .filter(|r| last.get(&(words(r.get("provider")), words(r.get("account")))) != r.get("probed_at")).collect();
        append_lines(&hist, &rows, true)?;
        Ok(rec)
    }
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let s = Settings::load(&self.root).unwrap_or_else(|_| Settings::empty());
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(300.0));
        if s.meter_off("orcaread.enabled").is_some() || !fleetd_bones::panehost::orca_used(&self.root) {
            return Outcome::Unchanged;
        }
        match self.tick(now) {
            Ok(_) => Outcome::Changed,
            Err(why) => Outcome::Failed(why),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_versioned_uses_python_equality() {
        let dir = std::env::temp_dir().join(format!("orcaread-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("record.json");
        for v in [json!(1), json!(1.0), json!(true)] {
            std::fs::write(&path, json!({"v": v, "families": {}}).to_string()).unwrap();
            assert!(load_versioned(&path, RECORD_V, "families").is_some(), "v {v} must be accepted");
        }
        for v in [json!("1"), json!(false), json!(2)] {
            std::fs::write(&path, json!({"v": v, "families": {}}).to_string()).unwrap();
            assert!(load_versioned(&path, RECORD_V, "families").is_none(), "v {v} must be rejected");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audit18_orcaread_tick_refuses_corrupt_record_overwrite() {
        let dir = std::env::temp_dir().join(format!("fleet-audit18-orcaread-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let s = Settings::empty();
        let path = record_path(&dir, &s);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{corrupt-orcaread").unwrap();

        let pass = Pass::new(
            &dir,
            std::sync::Arc::new(|_, _| Ok(json!({"accounts": {}, "families": {}}))),
        );
        let res = pass.tick(1_700_000_000.0);
        let after = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(res.is_err(), "orcaread::Pass::tick must refuse to overwrite corrupt record");
        assert_eq!(after, "{corrupt-orcaread", "corrupt orcaread record must remain intact");
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn record_and_history_paths_refuse_traversal_out_of_state_dir() {
        let root = Path::new("/tmp/g5-w3-orcaread-root");
        let state = root.join(".state");
        let mut doc = Map::new();
        doc.insert("orcaread.record_name".into(), json!("../../escape.json"));
        doc.insert("orcaread.history_name".into(), json!("/tmp/escape-history.jsonl"));
        let s = Settings::from_doc(doc);

        assert_eq!(record_path(root, &s).parent(), Some(state.as_path()));
        assert_eq!(history_path(root, &s).parent(), Some(state.as_path()));
    }

    #[test]
    fn reading_why_fails_closed_on_nan_age_or_max_age() {
        let reading = json!({"status": "ok", "windows": [{"label": "7d", "used_pct": 10.0}]});
        assert!(reading_why(Some(&reading), Some(100.0), f64::NAN, Some(1000.0)).is_some());
        assert!(reading_why(Some(&reading), Some(f64::NAN), 600.0, Some(1000.0)).is_some());
    }

    #[test]
    fn pass_run_does_not_panic_on_huge_poll_setting() {
        struct Probe {
            pass: Pass,
            tx: std::sync::mpsc::Sender<bool>,
        }
        impl Body for Probe {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.pass.run(ctx)
                }));
                let ok = res.is_ok();
                let _ = self.tx.send(ok);
                res.unwrap_or_else(|_| Outcome::Failed("panicked".into()))
            }
        }

        let dir = std::env::temp_dir().join(format!("g5-w3-orcaread-poll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = json!({"orcaread.enabled": false, "orcaread.poll_s": 1e30});
        std::fs::write(dir.join(crate::settings::OVERRIDES), cfg.to_string()).unwrap();

        let bones = fleetd_bones::Bones::start(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let rates: RateLimits = Arc::new(|_, _| Err("unused".into()));
        let pass = Pass::new(&dir, rates);
        bones
            .mount(
                "timer:pass:longtail-usage",
                fleetd_bones::clock::Mount {
                    inputs: vec![],
                    due_in: Some(std::time::Duration::ZERO),
                    at_start: false,
                    doc: "hardening w3 orcaread probe".into(),
                    body: Box::new(Probe { pass, tx }),
                },
            )
            .unwrap();
        let ok = rx.recv_timeout(std::time::Duration::from_secs(10)).expect("probe ran");
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ok, "orcaread Pass::run must not panic on huge poll_s");
    }
}
