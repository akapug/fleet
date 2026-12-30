//! One vendor caller for the automatic pass and the owner door's button: `decide` is a pure function
//! of the budget reading, the credit balance and the attempt history; `consume` never retries and an
//! unresolved outcome keeps its idempotency key (`open_key`) so the next pass asks with the same key.

use fleetd_infra::curlcfg::curl_quote;
use serde_json::{json, Map, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub const LIST_PATH: &str = "/rate-limit-reset-credits";
pub const CONSUME_PATH: &str = "/rate-limit-reset-credits/consume";
pub const TIMEOUT_S: f64 = 15.0;
pub const MAX_BODY_BYTES: usize = 256 * 1024;
pub const LEDGER_NAME: &str = "codex-reset-attempts.jsonl";

pub const AUTORESET: &str = "autoreset";
pub const MANUAL: &str = "manual";
pub const RESET_SOURCES: [&str; 3] = [MANUAL, AUTORESET, "import"];

pub const OUTCOME_RESET: &str = "reset";
pub const OUTCOME_NOTHING: &str = "nothing_to_reset";
pub const OUTCOME_NO_CREDIT: &str = "no_credit";
pub const OUTCOME_ALREADY: &str = "already_redeemed";
pub const OUTCOME_UNAUTHORIZED: &str = "unauthorized";
pub const OUTCOME_RATE_LIMITED: &str = "rate-limited";
pub const OUTCOME_REFUSED: &str = "refused";
pub const OUTCOME_MALFORMED: &str = "malformed";
pub const OUTCOME_UNKNOWN: &str = "UNKNOWN";
pub const OUTCOME_PENDING: &str = "pending";
pub const OUTCOME_UNKNOWN_CODE: &str = "unknown-code";

pub const VENDOR_CODES: [&str; 4] = [OUTCOME_RESET, OUTCOME_NOTHING, OUTCOME_NO_CREDIT, OUTCOME_ALREADY];
pub const SPENT_OUTCOMES: [&str; 2] = [OUTCOME_RESET, OUTCOME_ALREADY];
pub const UNRESOLVED_OUTCOMES: [&str; 4] =
    [OUTCOME_UNKNOWN, OUTCOME_PENDING, OUTCOME_MALFORMED, OUTCOME_UNKNOWN_CODE];
pub const COOLDOWN_EXEMPT_OUTCOMES: [&str; 1] = [OUTCOME_UNAUTHORIZED];

pub const WEEKLY_MIN_SECONDS: i64 = 6 * 86400;
pub const WEEKLY_EXHAUSTED_PCT: f64 = 100.0;
pub const WEEKLY_NEAR_WALL_PCT: f64 = 90.0;
pub const COOLING_MATCH_TOLERANCE_S: f64 = 900.0;
pub const CONSUME_COOLDOWN_S: f64 = 7200.0;
pub const REFUSAL_FLOOR_S: f64 = 900.0;
pub const REFUSAL_RUN_MAX: i64 = 4;
pub const GATE_MAX_AGE_S: f64 = 3600.0;

pub const RATE_LIMIT_REACHED: &str = "rate_limit_reached";
pub const CREDITS_DEPLETED_TYPES: [&str; 2] = ["workspace_member_credits_depleted", "workspace_owner_credits_depleted"];
pub const WALL_MEASURED: &str = "measured";
pub const WALL_OBSERVED: &str = "observed";

pub const CONSUME: &str = "CONSUME";
pub const NO_ACT: &str = "NO-ACT";
pub const NEED_CREDITS: &str = "NEED-CREDITS";

pub const R_NO_READING: &str = "no-reading";
pub const R_STALE_READING: &str = "stale-reading";
pub const R_UNKNOWN_READING: &str = "unknown-reading";
pub const R_NO_WEEKLY: &str = "no-weekly-window";
pub const R_NOT_EXHAUSTED: &str = "weekly-not-exhausted";
pub const R_NATURAL_RESET_NEAR: &str = "natural-reset-near";
pub const R_LEDGER_UNKNOWN: &str = "ledger-unknown";
pub const R_COOLDOWN: &str = "cooldown";
pub const R_CREDITS_UNREAD: &str = "credits-unread";
pub const R_JOURNAL_UNWRITABLE: &str = "journal-unwritable";
pub const R_NO_CREDIT: &str = "no-credit";
pub const R_READY: &str = "ready";
pub const R_REACHED_UNRECOGNISED: &str = "wall-reason-unrecognised";
pub const R_REACHED_UNKNOWN: &str = "wall-reason-unknown";
pub const R_NO_CREDENTIAL: &str = "no-pooled-credential";
pub const R_LEDGER_LOCKED: &str = "ledger-locked";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub action: &'static str,
    pub reason: &'static str,
    pub detail: String,
    pub reuse_key: Option<String>,
}

impl Decision {
    fn new(action: &'static str, reason: &'static str, detail: impl Into<String>, reuse_key: Option<String>) -> Self {
        Self { action, reason, detail: detail.into(), reuse_key }
    }
}

/// One balance listing from the vendor or its failure status.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Credits {
    pub status: &'static str,
    pub available: Option<i64>,
    pub spendable: Option<i64>,
    pub note: Option<String>,
}

impl Credits {
    fn failed(status: &'static str, note: impl Into<String>) -> Self {
        Self { status, available: None, spendable: None, note: Some(note.into()) }
    }
}

/// One consume answer: the vendor outcome (never the raw code), whether it is spent and settled, the key.
#[derive(Clone, Debug, PartialEq)]
pub struct ConsumeResult {
    pub outcome: &'static str,
    pub spent: Option<bool>,
    pub settled: bool,
    pub redeem_request_id: String,
    pub http_status: Option<u16>,
    pub note: Option<String>,
}

impl ConsumeResult {
    fn new(outcome: &'static str, key: &str, http_status: Option<u16>, note: impl Into<Option<String>>) -> Self {
        let spent = if UNRESOLVED_OUTCOMES.contains(&outcome) { None } else { Some(SPENT_OUTCOMES.contains(&outcome)) };
        Self {
            outcome,
            spent,
            settled: outcome != OUTCOME_UNKNOWN && outcome != OUTCOME_PENDING,
            redeem_request_id: key.to_owned(),
            http_status,
            note: note.into(),
        }
    }
}

/// A transport send: `(url, token, account_id, POST body or None) -> Result<(status, body), error text>`.
pub type Send<'a> = dyn Fn(&str, &str, Option<&str>, Option<&[u8]>) -> Result<(u16, Vec<u8>), String> + 'a;

fn int_non_neg(v: Option<&Value>) -> Option<i64> {
    v.and_then(Value::as_i64).filter(|n| *n >= 0)
}

fn pct(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

fn epoch(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

/// The account-wide WEEKLY window of a codexbudget row, or None.
pub fn weekly_window(reading: &Value) -> Option<&Value> {
    reading.get("windows")?.as_array()?.iter().find(|w| {
        w.get("seconds").and_then(Value::as_i64).is_some_and(|s| s >= WEEKLY_MIN_SECONDS)
    })
}

/// Whether a 429 already observed for this credential is about this account's weekly window and no other.
pub fn cooling_names_weekly(reading: &Value, cooling_reset_at: Option<f64>, now: f64, tolerance_s: f64) -> bool {
    let Some(at) = cooling_reset_at.filter(|a| *a > now) else { return false };
    let Some(weekly) = epoch(weekly_window(reading).and_then(|w| w.get("reset_at"))) else { return false };
    if (at - weekly).abs() > tolerance_s {
        return false;
    }
    for w in reading.get("windows").and_then(Value::as_array).into_iter().flatten() {
        let Some(seconds) = w.get("seconds").and_then(Value::as_i64) else { return false };
        if seconds >= WEEKLY_MIN_SECONDS {
            continue;
        }
        if let Some(other) = epoch(w.get("reset_at")) {
            if (at - other).abs() <= tolerance_s {
                return false;
            }
        }
    }
    true
}

/// How this account's weekly window is known to be spent, or None.
pub fn weekly_wall(reading: &Value, cooling_reset_at: Option<f64>, now: f64, near_wall_pct: f64, tolerance_s: f64) -> Option<&'static str> {
    let used = pct(weekly_window(reading).and_then(|w| w.get("used_percent")))?;
    if used >= WEEKLY_EXHAUSTED_PCT {
        return Some(WALL_MEASURED);
    }
    if used >= near_wall_pct && cooling_names_weekly(reading, cooling_reset_at, now, tolerance_s) {
        return Some(WALL_OBSERVED);
    }
    None
}

/// A fresh idempotency key (minted outside `decide`).
pub fn mint_key(nonce: &[u8; 16]) -> String {
    let h = nonce[6] & 0x0f;
    let v = nonce[8] & 0x3f;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        nonce[0], nonce[1], nonce[2], nonce[3], nonce[4], nonce[5], h, nonce[7], 0x80 | v, nonce[9],
        nonce[10], nonce[11], nonce[12], nonce[13], nonce[14], nonce[15]
    )
}

/// This credential's attempts, oldest first, selected by member digest (rows are `{id, ts, member, members, redeem_request_id, outcome, ...}`).
pub fn attempts_for<'a>(rows: &'a [Value], member: &str) -> Vec<&'a Value> {
    rows.iter().filter(|r| {
        let m = r.get("member").and_then(Value::as_str).unwrap_or("");
        let ms = r.get("members").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).any(|s| s == member)).unwrap_or(false);
        m == member || ms
    }).collect()
}

/// The attempts a cool-down may be taken on: the LAST WORD about each idempotency key.
pub fn cooldown_attempts<'a>(rows: &[&'a Value]) -> Vec<&'a Value> {
    let mut last: std::collections::BTreeMap<String, usize> = Default::default();
    for (i, r) in rows.iter().enumerate() {
        last.insert(r.get("redeem_request_id").and_then(Value::as_str).unwrap_or("").to_owned(), i);
    }
    rows.iter().enumerate().filter(|(i, r)| {
        last.get(r.get("redeem_request_id").and_then(Value::as_str).unwrap_or("")) == Some(i)
    }).map(|(_, r)| *r).collect()
}

pub fn refusal_run(rows: &[&Value], key: &str) -> i64 {
    let mut run = 0;
    for r in rows {
        if r.get("redeem_request_id").and_then(Value::as_str).unwrap_or("") != key {
            continue;
        }
        let outcome = r.get("outcome").and_then(Value::as_str).unwrap_or("");
        if outcome == OUTCOME_PENDING {
            continue;
        }
        run = if COOLDOWN_EXEMPT_OUTCOMES.contains(&outcome) { run + 1 } else { 0 };
    }
    run
}

/// The idempotency key whose question is still OPEN (vendor never answered), or None to mint one.
pub fn open_key(rows: &[Value]) -> Option<String> {
    let last = rows.last()?;
    let key = last.get("redeem_request_id").and_then(Value::as_str).filter(|k| !k.is_empty())?.to_owned();
    let mine: Vec<&Value> = rows.iter().filter(|r| r.get("redeem_request_id").and_then(Value::as_str) == Some(key.as_str())).collect();
    if mine.iter().any(|r| VENDOR_CODES.contains(&r.get("outcome").and_then(Value::as_str).unwrap_or(""))) {
        return None;
    }
    if !mine.iter().any(|r| UNRESOLVED_OUTCOMES.contains(&r.get("outcome").and_then(Value::as_str).unwrap_or(""))) {
        return None;
    }
    Some(key)
}

/// Cross-Pro stagger: another Pro member's recent recorded reset holds this member (None = allowed).
pub fn autoreset_stagger(member: &str, plans: &Map<String, Value>, attempts: Option<&[Value]>, now: f64, min_gap_s: f64) -> Option<String> {
    if !plans.contains_key(member) {
        return Some("complete-plans-and-attempt-history-required".into());
    }
    let attempts = attempts?;
    let mut peers: std::collections::BTreeSet<String> = Default::default();
    for (k, v) in plans {
        let Some(plan) = v.as_str().filter(|p| !p.trim().is_empty()) else { return Some("member-plan-unreadable".into()) };
        if k != member && plan.eq_ignore_ascii_case("pro") {
            peers.insert(k.clone());
        }
    }
    if !plans.get(member).and_then(Value::as_str).is_some_and(|p| p.eq_ignore_ascii_case("pro")) || peers.is_empty() {
        return None;
    }
    for a in attempts {
        let outcome = a.get("outcome").and_then(Value::as_str).unwrap_or("");
        if !SPENT_OUTCOMES.contains(&outcome) {
            continue;
        }
        let member_hit = a.get("member").and_then(Value::as_str).is_some_and(|m| peers.contains(m))
            || a.get("members").and_then(Value::as_array).map(|ms| ms.iter().filter_map(Value::as_str).any(|m| peers.contains(m))).unwrap_or(false);
        if !member_hit {
            continue;
        }
        let Some(at) = epoch(a.get("ts")) else { return Some("other-pro-refill-time-unreadable".into()) };
        if at > now {
            return Some("other-pro-refill-time-unreadable".into());
        }
        if now - at < min_gap_s {
            return Some("other-pro-refill-stagger".into());
        }
    }
    None
}

/// One attempt ledger row (written BEFORE the vendor call as `pending`, then settled with the outcome).
#[allow(clippy::too_many_arguments)]
pub fn attempt_row(members: &[String], key: &str, outcome: &str, source: &str, reused: bool, note: Option<&str>, now: f64, label: Option<&str>) -> Option<Value> {
    if key.is_empty() || members.is_empty() || !RESET_SOURCES.contains(&source) {
        return None;
    }
    let mut row = json!({
        "id": key, "v": 1, "ts": now, "member": members[0], "members": members,
        "account": label.unwrap_or(members[0].as_str()), "redeem_request_id": key,
        "outcome": outcome, "source": source, "reused_key": reused,
    });
    if let Some(n) = note.filter(|n| !n.is_empty()) {
        row["note"] = json!(n);
    }
    Some(row)
}

/// Should fleet spend a credit on this account right now, and why?
#[allow(clippy::too_many_arguments)]
pub fn decide(
    reading: Option<&Value>,
    reading_age_s: Option<f64>,
    credits: Option<&Credits>,
    account_attempts: Option<&[Value]>,
    now: f64,
    credential_error: Option<&str>,
    cooling_reset_at: Option<f64>,
    max_age_s: f64,
    cooldown_s: f64,
    refusal_floor_s: f64,
    refusal_run_max: i64,
    reset_floor_s: f64,
) -> Decision {
    let Some(reading) = reading.filter(|r| r.is_object() && !r.as_object().is_some_and(|o| o.is_empty())) else {
        return Decision::new(NO_ACT, R_NO_READING, "no budget reading for this account", None);
    };
    let Some(age) = reading_age_s.filter(|a| a.is_finite() && *a >= 0.0) else {
        return Decision::new(NO_ACT, R_STALE_READING, "the budget reading has no valid nonnegative age", None);
    };
    if age > max_age_s {
        return Decision::new(NO_ACT, R_STALE_READING, format!("the budget reading is {}m old, past the {:.0}m bound — a reading fleet cannot trust is not a measurement of zero", (age / 60.0).round(), max_age_s / 60.0), None);
    }
    let state = reading.get("state").and_then(Value::as_str).unwrap_or("unknown");
    if state == "unknown" || reading.get("longest_pct").is_none() {
        return Decision::new(NO_ACT, R_UNKNOWN_READING, format!("this account's budget could not be read ({})", reading.get("status").and_then(Value::as_str).unwrap_or("unknown")), None);
    }
    let Some(weekly) = weekly_window(reading) else {
        return Decision::new(NO_ACT, R_NO_WEEKLY, "this account reports no account-wide weekly window", None);
    };
    let Some(used) = pct(weekly.get("used_percent")) else {
        return Decision::new(NO_ACT, R_UNKNOWN_READING, "the weekly window carries no numeric percentage", None);
    };
    if weekly_wall(reading, cooling_reset_at, now, WEEKLY_NEAR_WALL_PCT, COOLING_MATCH_TOLERANCE_S).is_none() {
        let extra = if cooling_reset_at.is_some() { ", and the 429 on record for this credential does not name this weekly window" } else { "" };
        return Decision::new(NO_ACT, R_NOT_EXHAUSTED, format!("the weekly window is {:.0}% used, not spent{}", used, extra), None);
    }
    let reached = reading.get("reached_type").and_then(Value::as_str);
    if let Some(r) = reached.filter(|r| *r != RATE_LIMIT_REACHED && !CREDITS_DEPLETED_TYPES.contains(r)) {
        return Decision::new(NO_ACT, R_REACHED_UNRECOGNISED, format!("the vendor calls this wall {r:?}, which this fleet does not recognise — re-diff the reached types before spending a credit against it"), None);
    }
    if reached.is_none() {
        return Decision::new(NO_ACT, R_REACHED_UNKNOWN, "the weekly window is spent and the vendor names no reason for it; a 429 says this credential is walled and never says whether a reset credit would lift it", None);
    }
    let left = weekly.get("reset_after_seconds").and_then(Value::as_f64).map(|l| (l - age.max(0.0)).max(0.0));
    if let Some(l) = left.filter(|l| *l <= reset_floor_s) {
        return Decision::new(NO_ACT, R_NATURAL_RESET_NEAR, format!("the weekly window resets naturally in {}m, inside the {}m floor — a credit would buy that much and no more", (l / 60.0).floor(), (reset_floor_s / 60.0).floor()), None);
    }
    if let Some(err) = credential_error.filter(|e| !e.is_empty()) {
        return Decision::new(NO_ACT, R_NO_CREDENTIAL, format!("no single pooled credential serves this reading ({err}), so neither its balance nor its wall can be acted on"), None);
    }
    let Some(attempts) = account_attempts else {
        return Decision::new(NO_ACT, R_LEDGER_UNKNOWN, "the attempt ledger could not be read, so fleet cannot prove this wall has not already been acted on", None);
    };
    let rows: Vec<&Value> = attempts.iter().collect();
    let mut recent: Vec<(&Value, f64, &'static str)> = Vec::new();
    for r in cooldown_attempts(&rows) {
        let age_a = now - r.get("ts").and_then(Value::as_f64).unwrap_or(0.0);
        if age_a > cooldown_s {
            continue;
        }
        let outcome = r.get("outcome").and_then(Value::as_str).unwrap_or("");
        if !COOLDOWN_EXEMPT_OUTCOMES.contains(&outcome) {
            recent.push((r, cooldown_s, "cool-down"));
        } else if refusal_run(&rows, r.get("redeem_request_id").and_then(Value::as_str).unwrap_or("")) >= refusal_run_max && age_a >= refusal_floor_s {
            recent.push((r, cooldown_s, "cool-down a standing refusal falls back to"));
        } else if age_a < refusal_floor_s {
            recent.push((r, refusal_floor_s, "floor one pass keeps under a refused credential"));
        }
    }
    if let Some((last, window_s, window)) = recent.last() {
        let age_m = ((now - last.get("ts").and_then(Value::as_f64).unwrap_or(0.0)) / 60.0).floor();
        return Decision::new(NO_ACT, R_COOLDOWN, format!("an attempt {age_m:.0}m ago ended {}, inside the {:.0}m {window}", last.get("outcome").and_then(Value::as_str).unwrap_or("?"), window_s / 60.0), None);
    }
    let reuse = open_key(attempts);
    let Some(c) = credits else {
        return Decision::new(NEED_CREDITS, R_READY, "the weekly window is spent and nothing local refuses — read the credit balance", reuse);
    };
    if c.status != "listed" {
        return Decision::new(NO_ACT, R_CREDITS_UNREAD, format!("the credit balance could not be read ({})", c.status), reuse);
    }
    if c.spendable.unwrap_or(0) <= 0 {
        return Decision::new(NO_ACT, R_NO_CREDIT, format!("the weekly window is spent and this account has no spendable reset credit ({} available by count, {} spendable)", c.available.map_or("None".into(), |n| n.to_string()), c.spendable.map_or("None".into(), |n| n.to_string())), reuse);
    }
    let wall = weekly_wall(reading, cooling_reset_at, now, WEEKLY_NEAR_WALL_PCT, COOLING_MATCH_TOLERANCE_S).unwrap_or(WALL_MEASURED);
    let wall_s = if wall == WALL_MEASURED { format!("measured at {:.0}% used", used) } else { format!("{:.0}% used and refused 429 for this window", used) };
    Decision::new(CONSUME, R_READY, format!("the weekly window is spent ({wall_s}), {} credit(s) spendable", c.spendable.unwrap_or(0)), reuse)
}

fn valid_url_base(base: &str) -> Option<String> {
    let b = base.trim().trim_end_matches('/');
    if !(b.starts_with("https://") || b.starts_with("http://")) || b.bytes().any(|c| c <= 0x20 || c == 0x7f) {
        return None;
    }
    Some(b.to_owned())
}

/// `codexresetcore.list_credits`: READ-ONLY, never raises, one get with the credential's bearer.
pub fn list_credits(send: &Send<'_>, url_base: Option<&str>, token: &str, account_id: Option<&str>, timeout_s: f64) -> Credits {
    let Some(base) = url_base.and_then(valid_url_base) else {
        return Credits::failed("no-base-url", "no vendor base url was supplied, so the listing was refused before it was built");
    };
    if token.is_empty() {
        return Credits::failed("no-credential", "the pooled record carries no access token");
    }
    let url = format!("{base}{LIST_PATH}");
    match send(&url, token, account_id.filter(|a| !a.is_empty()), None) {
        Err(e) => Credits::failed("unreachable", format!("the reset-credit listing did not complete ({})", redact(&e, token, account_id))),
        Ok((code, raw)) => {
            if (300..400).contains(&code) {
                return Credits::failed("refused_redirect", format!("the reset-credit listing answered http_{code}, a redirect this path never follows"));
            }
            if code == 401 || code == 403 {
                return Credits::failed("unauthorized", format!("the reset-credit listing answered http_{code}: the credential was refused"));
            }
            if code == 429 {
                return Credits::failed("rate-limited", "the reset-credit listing answered http_429");
            }
            if !(200..300).contains(&code) {
                return Credits::failed("http-error", format!("the reset-credit listing answered http_{code}"));
            }
            let Some(data) = vendor_doc(&raw) else {
                return Credits::failed("malformed", format!("the reset-credit listing answered http_{code} with a body fleet could not read"));
            };
            let Some(available) = int_non_neg(data.get("available_count")) else {
                return Credits::failed("malformed", "the reset-credit listing carries no numeric available_count");
            };
            let usable = data.get("credits").and_then(Value::as_array).map(|cs| cs.iter().filter(|c| {
                let st = c.get("status").and_then(Value::as_str);
                let sup = c.get("is_supported_by_plan").and_then(Value::as_bool);
                matches!(st, None | Some("available")) && sup != Some(false)
            }).count() as i64).unwrap_or(available);
            let spendable = min_opt(available, usable);
            let _ = timeout_s;
            Credits { status: "listed", available: Some(available), spendable: Some(spendable), note: None }
        }
    }
}

fn min_opt(a: i64, b: i64) -> i64 { a.min(b) }

fn vendor_doc(raw: &[u8]) -> Option<Value> {
    if raw.len() > MAX_BODY_BYTES {
        return None;
    }
    let v: Value = serde_json::from_slice(raw).ok()?;
    if v.is_object() { Some(v) } else { None }
}

/// `codexresetcore.consume`: redeem ONE reset credit. Never raises, NEVER RETRIES.
pub fn consume(send: &Send<'_>, url_base: Option<&str>, token: &str, account_id: Option<&str>, redeem_request_id: &str, timeout_s: f64) -> ConsumeResult {
    let key = redeem_request_id.trim();
    let Some(base) = url_base.and_then(valid_url_base) else {
        return ConsumeResult::new(OUTCOME_REFUSED, key, None, Some("no vendor base url was supplied; a consume never defaults to the live endpoint".into()));
    };
    if key.is_empty() {
        return ConsumeResult::new(OUTCOME_REFUSED, key, None, Some("a consume without an idempotency key is refused here, never sent: an unkeyed retry is how one wall spends two credits".into()));
    }
    if token.is_empty() {
        return ConsumeResult::new(OUTCOME_UNAUTHORIZED, key, None, Some("the credential carries no access token; no credit was spent".into()));
    }
    let url = format!("{base}{CONSUME_PATH}");
    let payload = json!({"redeem_request_id": key}).to_string();
    let _ = timeout_s;
    match send(&url, token, account_id.filter(|a| !a.is_empty()), Some(payload.as_bytes())) {
        Err(e) => ConsumeResult::new(OUTCOME_UNKNOWN, key, None, Some(redact(&format!("the consume did not complete ({}) — the request may have reached the vendor", e), token, account_id))),
        Ok((code, raw)) => {
            if (300..400).contains(&code) {
                return ConsumeResult::new(OUTCOME_UNKNOWN, key, Some(code), Some(format!("the consume answered http_{code}, a redirect this path never follows — the credit may or may not have been spent")));
            }
            if code == 401 || code == 403 {
                return ConsumeResult::new(OUTCOME_UNAUTHORIZED, key, Some(code), Some("the credential was refused; no credit was spent".into()));
            }
            if code == 429 {
                return ConsumeResult::new(OUTCOME_RATE_LIMITED, key, Some(code), Some("the vendor asked for a back-off; no credit was spent".into()));
            }
            if (400..500).contains(&code) {
                return ConsumeResult::new(OUTCOME_REFUSED, key, Some(code), Some(format!("the consume was refused http_{code}")));
            }
            if !(200..300).contains(&code) {
                return ConsumeResult::new(OUTCOME_UNKNOWN, key, Some(code), Some(format!("the consume answered http_{code} — the credit may or may not have been spent")));
            }
            let Some(data) = vendor_doc(&raw) else {
                return ConsumeResult::new(OUTCOME_MALFORMED, key, Some(code), Some(format!("the consume answered http_{code} with a body fleet could not read")));
            };
            let vendor = data.get("code").and_then(Value::as_str).unwrap_or("");
            if let Some(known) = VENDOR_CODES.iter().find(|c| **c == vendor) {
                return ConsumeResult::new(known, key, Some(code), None);
            }
            ConsumeResult::new(OUTCOME_UNKNOWN_CODE, key, Some(code), Some("the consume answered a code this fleet does not know — re-diff the upstream client".into()))
        }
    }
}

fn redact(text: &str, token: &str, account_id: Option<&str>) -> String {
    let mut out = text.to_owned();
    for s in [Some(token), account_id].into_iter().flatten() {
        if s.len() >= 8 {
            out = out.replace(s, "<redacted>");
        }
    }
    out
}

/// Production send through `curl` with the URL and headers on stdin config (never argv).
pub fn curl_send(url: &str, token: &str, account_id: Option<&str>, body: Option<&[u8]>) -> Result<(u16, Vec<u8>), String> {
    if url.bytes().any(|b| b <= 0x20 || b == 0x7f) || token.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("invalid url or token".into());
    }
    let mut cfg = Vec::new();
    cfg.extend_from_slice(b"url = "); curl_quote(&mut cfg, url.as_bytes()); cfg.push(b'\n');
    let mut auth = b"Authorization: Bearer ".to_vec();
    auth.extend_from_slice(token.as_bytes());
    cfg.extend_from_slice(b"header = "); curl_quote(&mut cfg, &auth); cfg.push(b'\n');
    if let Some(a) = account_id.filter(|a| !a.is_empty()) {
        let mut h = b"chatgpt-account-id: ".to_vec();
        h.extend_from_slice(a.as_bytes());
        cfg.extend_from_slice(b"header = "); curl_quote(&mut cfg, &h); cfg.push(b'\n');
    }
    if let Some(b) = body {
        cfg.extend_from_slice(b"header = \"Content-Type: application/json\"\ndata = ");
        curl_quote(&mut cfg, b);
        cfg.push(b'\n');
    }
    let mut cmd = std::process::Command::new("curl");
    cmd.args(["-q", "--silent", "--show-error", "--globoff", "--noproxy", "*", "--proto", "=http,https", "--proto-redir", "=http,https", "--max-redirs", "0", "--max-time", "15", "--write-out", "\n%{http_code}", "--config", "-"]);
    let timeout = std::time::Duration::from_secs(20);
    let got = fleetd_infra::child::capped(&mut cmd, Some(&cfg), timeout, MAX_BODY_BYTES + 4096).map_err(|e| e.to_string())?;
    if !got.finished() || !got.ok() {
        return Err("curl did not finish successfully".into());
    }
    let Some(split) = got.out.iter().rposition(|&b| b == b'\n') else { return Err("curl printed no status".into()) };
    let Ok(code) = String::from_utf8_lossy(&got.out[split + 1..]).trim().parse::<u16>() else { return Err("curl status unreadable".into()) };
    if code == 0 {
        return Err("curl status 0".into());
    }
    Ok((code, got.out[..split].to_vec()))
}

/// Append one attempt ledger row (`<root>/.state/codex-reset-attempts.jsonl` under `root`), creating dirs.
pub fn append_attempt(state_dir: &Path, row: &Value) -> Result<(), String> {
    if let Some(parent) = state_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        fleetd_infra::fs::create_private_dirs(parent).map_err(|e| e.to_string())?;
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true).mode(0o600);
    let mut f = fleetd_infra::fs::open_no_follow(state_dir, &mut opts, true).map_err(|e| e.to_string())?;
    if !f.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("attempt ledger is not a regular file".into());
    }
    let mut line = serde_json::to_vec(row).map_err(|e| e.to_string())?;
    line.push(b'\n');
    f.write_all(&line).map_err(|e| e.to_string())
}

/// Read the attempt ledger: Ok(rows) or None when it exists but does not read.
pub fn read_attempts(ledger: &Path) -> Option<Vec<Value>> {
    let raw = match fleetd_infra::fs::read_regular(ledger) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let text = String::from_utf8_lossy(&raw);
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str::<Value>(line) {
            Ok(v) if v.is_object() => out.push(v),
            _ => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn weekly_row(pct: f64, reset_after: f64, reached: Option<&str>) -> Value {
        let mut r = json!({
            "state": "exhausted", "status": "blocked", "longest_pct": pct,
            "windows": [
                {"label": "7d", "seconds": 604800, "used_percent": pct, "reset_after_seconds": reset_after, "reset_at": 1797895273},
                {"label": "5h", "seconds": 18000, "used_percent": 10.0, "reset_after_seconds": 600, "reset_at": 1797423451},
            ]
        });
        if let Some(t) = reached {
            r["reached_type"] = json!(t);
        }
        r
    }

    #[test]
    fn decides_consume_only_at_full_week_with_days_left_and_credit() {
        let row = weekly_row(100.0, 5.0 * 86400.0, Some(RATE_LIMIT_REACHED));
        let credits = Credits { status: "listed", available: Some(1), spendable: Some(1), note: None };
        let d = decide(Some(&row), Some(60.0), Some(&credits), Some(&[]), 1_797_000_000.0, None, None,
                       GATE_MAX_AGE_S, CONSUME_COOLDOWN_S, REFUSAL_FLOOR_S, REFUSAL_RUN_MAX, 3.0 * 86400.0);
        assert_eq!((d.action, d.reason), (CONSUME, R_READY), "{d:?}");
    }

    #[test]
    fn refuses_unknown_reading_a_5h_wall_and_near_natural_reset() {
        let credits = Credits { status: "listed", available: Some(1), spendable: Some(1), note: None };
        let unknown = json!({"state": "unknown", "status": "unreadable", "longest_pct": null, "windows": []});
        let d = decide(Some(&unknown), Some(60.0), Some(&credits), Some(&[]), 1_797_000_000.0, None, None,
                       GATE_MAX_AGE_S, CONSUME_COOLDOWN_S, REFUSAL_FLOOR_S, REFUSAL_RUN_MAX, 3.0 * 86400.0);
        assert_eq!((d.action, d.reason), (NO_ACT, R_UNKNOWN_READING), "{d:?}");
        // A spent 5h window with a healthy weekly one is not a reason to spend a weekly reset.
        let five_h = json!({"state": "exhausted", "longest_pct": 100.0, "reached_type": RATE_LIMIT_REACHED,
            "windows": [{"seconds": 18000, "used_percent": 100.0, "reset_after_seconds": 600, "reset_at": 1797423451}]});
        let d = decide(Some(&five_h), Some(60.0), Some(&credits), Some(&[]), 1_797_000_000.0, None, None,
                       GATE_MAX_AGE_S, CONSUME_COOLDOWN_S, REFUSAL_FLOOR_S, REFUSAL_RUN_MAX, 3.0 * 86400.0);
        assert_eq!((d.action, d.reason), (NO_ACT, R_NO_WEEKLY), "{d:?}");
        // Spent with less than the 3-day floor left refuses.
        let near = weekly_row(100.0, 2.0 * 86400.0, Some(RATE_LIMIT_REACHED));
        let d = decide(Some(&near), Some(60.0), Some(&credits), Some(&[]), 1_797_000_000.0, None, None,
                       GATE_MAX_AGE_S, CONSUME_COOLDOWN_S, REFUSAL_FLOOR_S, REFUSAL_RUN_MAX, 3.0 * 86400.0);
        assert_eq!((d.action, d.reason), (NO_ACT, R_NATURAL_RESET_NEAR), "{d:?}");
    }

    #[test]
    fn an_open_key_is_reused_after_an_unknown_outcome() {
        let row = weekly_row(100.0, 5.0 * 86400.0, Some(RATE_LIMIT_REACHED));
        let credits = Credits { status: "listed", available: Some(1), spendable: Some(1), note: None };
        let attempts = vec![json!({"id": "k1", "ts": 1_796_990_000.0, "member": "m1", "members": ["m1"], "redeem_request_id": "k1", "outcome": OUTCOME_UNKNOWN, "source": AUTORESET})];
        let d = decide(Some(&row), Some(60.0), Some(&credits), Some(&attempts), 1_797_000_000.0, None, None,
                       GATE_MAX_AGE_S, CONSUME_COOLDOWN_S, REFUSAL_FLOOR_S, REFUSAL_RUN_MAX, 3.0 * 86400.0);
        assert_eq!((d.action, d.reason), (CONSUME, R_READY), "{d:?}");
        assert_eq!(d.reuse_key.as_deref(), Some("k1"));
        let open = open_key(&attempts);
        assert_eq!(open.as_deref(), Some("k1"));
    }

    #[test]
    fn a_vendor_reset_answer_is_the_only_success_and_a_redirect_is_unknown() {
        let answer: Vec<u8> = br#"{"code":"reset"}"#.to_vec();
        let send = |_u: &str, _t: &str, _a: Option<&str>, _b: Option<&[u8]>| Ok((200u16, answer.clone()));
        let r = consume(&send, Some("https://x.invalid"), "tok-12345678", Some("acct"), "k1", 5.0);
        assert_eq!(r.outcome, OUTCOME_RESET);
        assert_eq!(r.spent, Some(true));
        let redir = |_u: &str, _t: &str, _a: Option<&str>, _b: Option<&[u8]>| Ok((302u16, b"".to_vec()));
        let r = consume(&redir, Some("https://x.invalid"), "tok-12345678", Some("acct"), "k1", 5.0);
        assert_eq!((r.outcome, r.spent), (OUTCOME_UNKNOWN, None));
        let refused = |_u: &str, _t: &str, _a: Option<&str>, _b: Option<&[u8]>| Ok((400u16, b"{}".to_vec()));
        let r = consume(&refused, Some("https://x.invalid"), "tok-12345678", Some("acct"), "k1", 5.0);
        assert_eq!((r.outcome, r.spent), (OUTCOME_REFUSED, Some(false)));
        let r = consume(&refused, Some("https://x.invalid"), "tok-12345678", Some("acct"), "", 5.0);
        assert_eq!(r.outcome, OUTCOME_REFUSED);

        let (addr, rx, server) = crate::loopback::serve_once(r#"{"code":"reset"}"#);
        let body: &[u8] = b"say \"hi\" \\ \n \r \t end";
        let url = format!("http://{addr}/rate-limit-reset-credits/consume");
        let (code, got) = curl_send(&url, "tok-invented-00000000", Some("acct-invented"), Some(body)).unwrap();
        assert_eq!((code, got.as_slice()), (200, br#"{"code":"reset"}"#.as_slice()));
        server.join().unwrap();
        let (_, wire) = rx.recv().unwrap();
        assert_eq!(wire, body, "the body must reach the wire byte for byte");
    }

    #[test]
    fn a_stale_or_unknown_reading_is_never_a_spent_credit() {
        let row = weekly_row(100.0, 5.0 * 86400.0, Some(RATE_LIMIT_REACHED));
        let credits = Credits { status: "listed", available: Some(1), spendable: Some(1), note: None };
        let d = decide(Some(&row), Some(3700.0), Some(&credits), Some(&[]), 1_797_000_000.0, None, None,
                       GATE_MAX_AGE_S, CONSUME_COOLDOWN_S, REFUSAL_FLOOR_S, REFUSAL_RUN_MAX, 3.0 * 86400.0);
        assert_eq!((d.action, d.reason), (NO_ACT, R_STALE_READING), "{d:?}");
        let unknown = json!({"state": "unknown", "status": "unreadable", "longest_pct": null, "windows": []});
        let d = decide(Some(&unknown), Some(60.0), Some(&credits), Some(&[]), 1_797_000_000.0, None, None,
                       GATE_MAX_AGE_S, CONSUME_COOLDOWN_S, REFUSAL_FLOOR_S, REFUSAL_RUN_MAX, 3.0 * 86400.0);
        assert_eq!((d.action, d.reason), (NO_ACT, R_UNKNOWN_READING), "{d:?}");
    }

    #[test]
    fn list_credits_reads_available_and_spendable() {
        let body: Vec<u8> = br#"{"available_count":3,"credits":[{"status":"available","is_supported_by_plan":true},{"status":"available","is_supported_by_plan":true},{"status":"available","is_supported_by_plan":false}]}"#.to_vec();
        let send = |_u: &str, _t: &str, _a: Option<&str>, _b: Option<&[u8]>| Ok((200u16, body.clone()));
        let c = list_credits(&send, Some("https://x.invalid"), "tok-12345678", Some("acct"), 5.0);
        assert_eq!((c.status, c.available, c.spendable), ("listed", Some(3), Some(2)));
        let unauth = |_u: &str, _t: &str, _a: Option<&str>, _b: Option<&[u8]>| Ok((401u16, b"".to_vec()));
        assert_eq!(list_credits(&unauth, Some("https://x.invalid"), "tok-12345678", None, 5.0).status, "unauthorized");
    }

    #[test]
    fn append_attempt_refuses_symlinks_non_regular_files_and_sets_private_modes() {
        use fleetd_infra::crypto::{hex_encode, random_bytes};
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::path::PathBuf;
        use std::process::Command;
        use std::sync::mpsc;
        use std::thread;

        struct Scratch(PathBuf);
        impl Scratch {
            fn new() -> Self {
                let suffix = hex_encode(&random_bytes::<16>().unwrap());
                let dir = std::env::temp_dir().join(format!("fleet-infra-codexreset-{suffix}"));
                std::fs::create_dir(&dir).unwrap();
                Self(dir)
            }
        }
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let scratch = Scratch::new();
        let row = json!({"id": "k1", "outcome": OUTCOME_PENDING});

        // Existing symlink must be refused (ELOOP) and target left untouched.
        let target = scratch.0.join("target.jsonl");
        let link = scratch.0.join("link.jsonl");
        std::fs::write(&target, b"untouched\n").unwrap();
        symlink(&target, &link).unwrap();
        assert!(append_attempt(&link, &row).is_err(), "append_attempt must refuse symlink");
        assert_eq!(std::fs::read(&target).unwrap(), b"untouched\n");

        // Dangling symlink must be refused and must not create its target.
        let absent = scratch.0.join("absent.jsonl");
        let dangling = scratch.0.join("dangling.jsonl");
        symlink(&absent, &dangling).unwrap();
        assert!(append_attempt(&dangling, &row).is_err(), "append_attempt must refuse dangling symlink");
        assert!(!absent.exists(), "dangling symlink target must not be created");

        // Non-regular files (FIFO without blocking, /dev/null, directory) must be refused.
        let fifo = scratch.0.join("fifo");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let (tx, rx) = mpsc::channel();
        let fifo_arg = fifo.clone();
        let row_arg = row.clone();
        let handle = thread::spawn(move || {
            let _ = tx.send(append_attempt(&fifo_arg, &row_arg));
        });
        let got = rx
            // The event is the answer arriving; `crate::testwait::patience` is that one limit, never a guess at 2 s.
            .recv_timeout(crate::testwait::patience())
            .expect("append_attempt must not block on a FIFO");
        let _ = handle.join();
        assert!(got.is_err(), "append_attempt must refuse FIFO");
        assert!(append_attempt(Path::new("/dev/null"), &row).is_err(), "append_attempt must refuse /dev/null");
        assert!(append_attempt(&scratch.0, &row).is_err(), "append_attempt must refuse directory");

        // Regular file in a newly created parent directory gets private modes (0o700 dir, 0o600 file).
        let nested_dir = scratch.0.join("private_state");
        let ledger = nested_dir.join(LEDGER_NAME);
        append_attempt(&ledger, &row).unwrap();
        assert_eq!(
            std::fs::metadata(&nested_dir).unwrap().permissions().mode() & 0o077,
            0,
            "parent dir must be private (0o700)"
        );
        assert_eq!(
            std::fs::metadata(&ledger).unwrap().permissions().mode() & 0o077,
            0,
            "attempt ledger must be private (0o600)"
        );
        assert_eq!(read_attempts(&ledger), Some(vec![row]));
    }
}
