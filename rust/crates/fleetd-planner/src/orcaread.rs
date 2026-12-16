//! The longtail usage reader (gen3 fleetd/orcaread.py): the per-provider readings the pane host already tracks, written
//! as one record the capacity readers read, on duty 5's clock as `timer:pass:longtail-usage`.
//!
//! WHAT THIS PORT OWNS. The writer: one read of the pane host's rate-limit state (duty 2's `PaneHost::rate_limits`, bound
//! by the front as [`RateLimits`]), its shape (`parse`: one reading per provider, one per account keyed by the masked
//! address its home's own files name, a login whose home still names another plan held out), the refresh pacing (a
//! Claude retry instant ahead holds the host's usage refresh; otherwise at most one refresh per the widest account
//! spacing), the record (`<state root>/.state/<orcaread.record_name>`, mode 0600) and the history the pace producer reads
//! (`orcaread.history_name`, one row per bucket group of each paced provider per new host observation). And the one
//! reader the native usage reader joins accounts through: `account_readings`/`reading_of`/`unproven_why`. And the
//! record's readers `fleet creds` prints (gen3 `pools`, `held_out`, `summary`): one pool per family the host reports,
//! UNKNOWN with its reason where it did not read, the logins counted under no account, and the reader's own clause.
//!
//! THE RULES (gen3's). Never a percentage that was not read: an unread reading is UNKNOWN with its reason. Nothing is
//! written into the host's config and no credential value is read: the host's answer carries none.
//!
//! OWED HERE, named so it is a plan and not a stub: gen3 capacity's `_orca_rooms` (the pools as the capacity board's
//! rooms, merged with the vendor meter and the stated readings) waits on the capacity-pass port; creds reads them now.

use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::time::age_hm;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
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
/// The words a rate-limit answer is spelled with (gen3 usageread `RATE_LIMIT_WORDS`).
pub const RATE_LIMIT_WORDS: [&str; 3] = ["rate limited", "rate-limited", "http_429"];
/// How far apart two logins' reset instants of one window may be and still be ONE meter's.
const ONE_METER_S: f64 = 300.0;
/// The providers the pace producer paces from this reader's history (gen3 burnread `LONGTAIL_FAMILIES`).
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

/// `YYYY-MM-DDTHH:MM:SSZ` of an epoch (gen3 `pk.epoch_ts`).
pub(crate) fn epoch_ts(at: f64) -> String {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(at.floor() as i64, 0).map(|t| t.format_utc_seconds()).unwrap_or_else(|| "?".into())
}

/// An address rendered as an identity rather than as an address (gen3 accountsread `mask_identity`).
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

/// The host's `account list` answer -> {families, accounts, why, held_out} (gen3 `parse`). Pure.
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
        // Each arm is gen3's: an ambiguous address keeps the reading's own `active`; every other merge sets it.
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

/// Hold one proven observation beside, not inside, the latest attempt's gauges (gen3 `_keep_sample`).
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

/// One host read -> the record (gen3 `read_once`).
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

// -- the refresh pacing (gen3 _rate_limited, retry_holds, refresh_plan, refresh_state) ---------------------------------------
pub fn pane_event(error: Option<&Value>) -> bool {
    error.is_some_and(|e| pane_event_words(&words(Some(e))))
}

/// [`pane_event`] on the reason's own words, for a caller that already holds the text.
pub fn pane_event_words(why: &str) -> bool {
    let text = why.to_lowercase();
    PANE_EVENT.iter().any(|p| text.contains(p))
}

/// A refusal reason is a rate limit the reader must back off on (gen3 usageread `pane_event_is_rate_limit`).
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

// -- the history the pace producer reads (gen3 groups_of, history_rows, append_history) -------------------------------------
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

/// A value's JSON with its keys sorted (gen3 writes `sort_keys=True`); serde_json's map is ordered by key already.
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
    let (bytes, _) = match fleetd_infra::fs::read_no_follow(path, RECORD_MAX_BYTES, false) {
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

/// A record of version `v` whose `key` is an object, or None (gen3 `load_record`: anything else reads as absent).
pub(crate) fn load_versioned(path: &Path, v: u64, key: &str) -> Option<Value> {
    try_load_versioned(path, v, key).ok().flatten()
}

fn safe_state_name<'a>(raw: &'a str, fallback: &'a str) -> &'a str {
    if raw.is_empty() || raw.contains(['/', '\\', '\0']) {
        return fallback;
    }
    let mut comps = Path::new(raw).components();
    if matches!((comps.next(), comps.next()), (Some(std::path::Component::Normal(_)), None)) {
        raw
    } else {
        fallback
    }
}

pub fn record_path(root: &Path, s: &Settings) -> PathBuf {
    let name = s.text("orcaread.record_name");
    root.join(".state").join(safe_state_name(&name, "longtail-usage.json"))
}

pub fn history_path(root: &Path, s: &Settings) -> PathBuf {
    let name = s.text("orcaread.history_name");
    root.join(".state").join(safe_state_name(&name, "longtail-usage-history.jsonl"))
}

/// The record at `root`, or None.
pub fn load(root: &Path, s: &Settings) -> Option<Value> {
    load_versioned(&record_path(root, s), RECORD_V, "families")
}

// -- the readers (gen3 _reading_age, _reading_why, account_readings, reading_of, unproven_why) --------------------------------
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

/// {`<provider>:<masked address>`: reading} of each account, plus one per bucket group of a bucket provider. Pure.
pub fn account_readings(rec: Option<&Value>, s: &Settings, now: f64) -> Map<String, Value> {
    let Some(rec) = rec else { return Map::new() };
    let max_age = s.number("orcaread.max_age_s").unwrap_or(1200.0);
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
    let mut out = Map::new();
    for (address, reading) in readings {
        let age = reading_age(Some(&reading), collected, now);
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
            "source": SOURCE, "age_s": age, "why": why, "observed_at": num(reading.get("updated_at")),
            "retry_at": num(reading.get("retry_at")), "identity_key": reading.get("identity_key"),
            "expires_at": expiry(reading.get("expires_at")), "windows": if why.is_some() { vec![] } else { windows },
            "active": reading.get("active") == Some(&json!(true)),
            "session_unopened": why.is_none() && reading.get("session_unopened") == Some(&json!(true))}));
    }
    out
}

/// THE ONE IDENTITY GATE: the reading of the account whose opaque identity key is `identity`, or None.
pub fn reading_of<'a>(readings: &'a Map<String, Value>, provider: &str, identity: &str) -> Option<&'a Value> {
    readings.iter().find(|(k, r)| k.starts_with(&format!("{provider}:")) && r.get("identity_key") == Some(&json!(identity))).map(|(_, r)| r)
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

// -- the pools (gen3 _merged, _pool, pools, held_out, summary) -------------------------------------------------------------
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

/// ([pool], why): one pool per family the host reports (gen3 `pools`). A family with no readable reading is a pool in
/// state UNKNOWN carrying its reason, never 0 and never omitted. A bucket provider is one pool per bucket group; a
/// provider in `orcaread.skip_providers` or paced from this reader's history (LONGTAIL_FAMILIES) is left to its own
/// producer; one in `orcaread.retired_providers` has no pool at all; a `orcaread.merged_families` pair is one pool
/// whose percent is its binding member's own. `why` is the record's own reason, or that it is absent. Pure.
pub fn pools(rec: Option<&Value>, s: &Settings, now: f64) -> (Vec<Value>, Option<String>) {
    let Some(rec) = rec else { return (Vec::new(), Some("pane host usage record absent (the reader has not run)".into())) };
    let max_age = s.number("orcaread.max_age_s").unwrap_or(1200.0);
    let merged = merged(&s.words("orcaread.merged_families"));
    let mut skip = s.words("orcaread.skip_providers");
    skip.extend(LONGTAIL_FAMILIES.iter().map(|p| p.to_string()));
    skip.extend(s.words("orcaread.retired_providers"));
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

/// The reset the pool `provider`'s one login draws names for its spent `window` (`5h`, `daily`, `weekly`, `monthly`), or why
/// the reading names none (the wall door's read, task/13834). The provider's own reading answers; the one its pool is merged
/// with (`orcaread.merged_families`) only where its own is no reading. A provider [`pools`] leaves to another producer has no
/// one login here, so its family reading proves nothing about a seat. Pure.
pub fn spent_reset(rec: Option<&Value>, s: &Settings, provider: &str, window: &str, now: f64) -> Result<f64, String> {
    let rec = rec.ok_or("pane host usage record absent (the reader has not run)")?;
    let others = [s.words("orcaread.skip_providers"), s.words("orcaread.retired_providers")].concat();
    if LONGTAIL_FAMILIES.contains(&provider) || others.iter().any(|p| p == provider) {
        return Err(format!("{provider} has no one login on this host, so its reading names no seat's pool"));
    }
    let label = match window { "daily" => "1d", "weekly" => "7d", "monthly" => "30d", other => other };
    let max_age = s.number("orcaread.max_age_s").unwrap_or(1200.0);
    let read = |member: &str| -> Result<&Value, String> {
        let reading = rec["families"].get(member).ok_or_else(|| format!("pane host carries no reading for {member}"))?;
        match reading_why(Some(reading), reading_age(Some(reading), num(rec.get("at")), now), max_age, Some(now)) {
            Some(why) => Err(why),
            None => Ok(reading),
        }
    };
    let merged = merged(&s.words("orcaread.merged_families"));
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

/// [{login, provider, why, windows, error, age_s}]: each host login whose reading is counted under NO account, with the
/// reason (its home does not yet say whose it is), so `fleet creds` never loses a reading silently (gen3 `held_out`).
pub fn held_out(rec: Option<&Value>, now: f64) -> Vec<Value> {
    let Some(rec) = rec else { return Vec::new() };
    rec["held_out"].as_array().into_iter().flatten().filter(|r| r.is_object()).map(|r| {
        json!({"login": r.get("login"), "provider": r.get("provider"), "why": r.get("why"), "windows": windows_of(Some(r)),
               "error": r.get("error"), "age_s": reading_age(Some(r), num(rec.get("at")), now)})
    }).collect()
}

/// One clause: the reader's state, so a pool never reads UNKNOWN in silence (gen3 `summary`).
pub fn summary(s: &Settings, rec: Option<&Value>, now: f64) -> String {
    if !s.flag("orcaread.enabled") {
        return "pane host usage reader off (orcaread.enabled)".into();
    }
    let Some(rec) = rec else { return format!("pane host usage reader has not run (no {})", s.text("orcaread.record_name")) };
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

// -- the pass (gen3 Owner.tick on duty 5's clock) ----------------------------------------------------------------------------
/// The one writer of the longtail usage record (gen3 `Owner`). Read-only against the host.
pub struct Pass {
    root: PathBuf,
    rates: RateLimits,
}

impl Pass {
    pub fn new(root: &Path, rates: RateLimits) -> Pass {
        Pass { root: root.to_path_buf(), rates }
    }

    /// One tick at `now`: the record written (gen3 `Owner.tick`).
    pub fn tick(&self, now: f64) -> Result<Value, String> {
        let s = Settings::load(&self.root)?;
        let path = record_path(&self.root, &s);
        let previous = try_load_versioned(&path, RECORD_V, "families")?.unwrap_or_else(|| json!({}));
        let min_s = s.number("orcaread.refresh_min_s").unwrap_or(900.0);
        let (refresh, why) = refresh_plan(&previous, now, min_s);
        let mut rec = read_once((self.rates)(s.number("orcaread.timeout_s"), refresh), now);
        rec["refresh"] = refresh_state(previous.get("refresh").unwrap_or(&Value::Null), &rec, now, refresh, why, min_s,
                                       s.number("orcaread.refresh_max_s").unwrap_or(3600.0));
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
        let poll = s.number("orcaread.poll_s").unwrap_or(300.0);
        let poll = if poll.is_finite() { poll.clamp(1.0, 86_400.0) } else { 300.0 };
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(poll));
        if !s.flag("orcaread.enabled") {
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
        let dir = std::env::temp_dir().join(format!("gen5-audit18-orcaread-{}", std::process::id()));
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
