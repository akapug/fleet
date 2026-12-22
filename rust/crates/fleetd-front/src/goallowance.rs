//! The seat's proxy sees every response, and Go responses carry `usage.opencode.allowance`: the dollars the request
//! counted toward the plan's monthly limit. The proxy writes that block to its usage queue as `allowance_details`, the
//! `proxyusage` meter curates it onto the ledger row as `allowance` (`{counted, billing_source}`), and this module folds
//! the ledger's rows per key and model.
//!
//! The three windows are the vendor's own rules: the 5-hour limit is 20% of the monthly allowance and its window starts
//! when the first request uses the allowance; the weekly limit is 50% and resets Monday 00:00 UTC; the monthly allowance
//! resets when a new paid period starts, which no response carries, so it reads UNKNOWN naming why rather than a guess.
//! A response without the field is UNKNOWN, never zero.

use serde_json::Value;
use std::collections::BTreeMap;

/// The vendor's window rules, as the docs state them: a share of the monthly allowance and the window it is measured over.
pub const FIVE_H_S: f64 = 5.0 * 3600.0;
pub const FIVE_H_SHARE: f64 = 0.20;
pub const WEEKLY_SHARE: f64 = 0.50;
/// The fold key of a row that names no `source` (no credential label reached the ledger): its own group, never folded
/// into a named key's windows.
pub const UNKEYED: &str = "(no key)";

fn num(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|n| n.is_finite())
}

/// `(counted, billing_source)` from the proxy's own `allowance_details` queue field, or `(None, why)`.
///
/// The proxy reads `usage.opencode` off each upstream response and writes it to the usage queue as
/// `allowance_details`; this is the field a real opencode-go queue record carries.
pub fn parse_details(block: &Value) -> (Option<f64>, String) {
    let Some(obj) = block.as_object() else {
        return (None, "the record carries no allowance_details object".to_owned());
    };
    let Some(counted) = num(obj.get("allowance")) else {
        return (None, "the record's allowance_details carries no allowance".to_owned());
    };
    let source = obj.get("billing_source").and_then(Value::as_str).unwrap_or_default().to_owned();
    (Some(counted), source)
}

/// The ledger row's allowance record for one curated record: `{counted, billing_source}`, or None when the record carries no allowance block.
pub fn allowance_of(record: &Value) -> Option<Value> {
    let obj = record.as_object()?;
    if let Some(block) = obj.get("allowance_details") {
        let (counted, source) = parse_details(block);
        let counted = counted?;
        return Some(serde_json::json!({"counted": counted, "billing_source": source}));
    }
    let kept = obj.get("allowance")?.as_object()?;
    let counted = num(kept.get("counted"))?;
    Some(serde_json::json!({"counted": counted, "billing_source": kept.get("billing_source").cloned().unwrap_or(Value::Null)}))
}

/// The Monday 00:00 UTC the vendor's weekly window resets on, at or before `now`.
pub fn week_start(now: f64) -> f64 {
    let days = (now / 86400.0).floor();
    (days - (days + 3.0) % 7.0) * 86400.0 // 1970-01-01 was Thursday, so Monday has (days + 3) % 7 == 0
}

/// One folded row and the windows it falls in.
#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub used: f64,
    pub limit: Option<f64>,
    pub share: Option<f64>,
    pub resets_at: Option<f64>,
    pub why: Option<String>,
}

/// `{five_h, weekly, monthly}` for `rows` (`[(at, counted)]`) against the model's `monthly_limit` where one is known.
///
/// A window with no counted row reads used 0 and a share of 0 when the limit is known, and UNKNOWN with its reason when
/// the limit is not: a share needs a denominator. The monthly window's reset is the vendor's paid period, which no
/// response carries, so it is UNKNOWN with that reason; its `used` is the sum of the rows the ledger holds.
pub fn windows(rows: &[(f64, f64)], now: f64, monthly_limit: Option<f64>) -> BTreeMap<&'static str, Window> {
    let limit = monthly_limit.filter(|l| l.is_finite());
    let counted: Vec<(f64, f64)> = rows.iter().copied().filter(|(at, c)| at.is_finite() && c.is_finite()).collect();
    let since_week = week_start(now);
    let five: Vec<(f64, f64)> = counted.iter().copied().filter(|(at, _)| (0.0..FIVE_H_S).contains(&(now - at))).collect();
    let week: Vec<(f64, f64)> = counted.iter().copied().filter(|(at, _)| *at >= since_week).collect();
    let mut out = BTreeMap::new();
    for (name, mine, share, resets) in [
        ("five_h", &five, FIVE_H_SHARE, five.iter().map(|(at, _)| *at).fold(None, |m: Option<f64>, at| Some(m.map_or(at, |m| m.min(at)))).map(|m| m + FIVE_H_S)),
        ("weekly", &week, WEEKLY_SHARE, Some(since_week + 7.0 * 86400.0)),
        ("monthly", &counted, 1.0, None),
    ] {
        let used = (mine.iter().map(|(_, c)| *c).sum::<f64>() * 1e6).round() / 1e6;
        let window_limit = limit.map(|l| (l * share * 1e6).round() / 1e6);
        let got_share = window_limit.filter(|l| *l != 0.0).map(|l| (used / l * 1e4).round() / 1e4);
        let why = if limit.is_none() {
            Some("no published monthly limit for this model (the go limits record)".to_owned())
        } else if name == "monthly" {
            Some("the monthly allowance resets on the paid period, which no response carries".to_owned())
        } else {
            None
        };
        out.insert(name, Window { used, limit: window_limit, share: got_share, resets_at: resets, why });
    }
    out
}

/// `{key: {model: windows}}` for every key and model `rows` name, `limits` being `{model: monthly_limit}`.
///
/// The vendor's windows are PER KEY: each key is its own workspace with its own monthly allowance and reset, so a fold
/// that summed keys would divide one key's spend by a limit that is not its own. A row with no `source` folds under
/// [`UNKEYED`], never silently into a named key's windows.
pub fn fold(rows: &[Value], now: f64, limits: &BTreeMap<String, f64>) -> BTreeMap<String, BTreeMap<String, BTreeMap<&'static str, Window>>> {
    let mut by: BTreeMap<(String, String), Vec<(f64, f64)>> = BTreeMap::new();
    for r in rows {
        let Some(model) = r.get("model").and_then(Value::as_str) else { continue };
        let key = r.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or(UNKEYED);
        let (Some(at), Some(counted)) = (r.get("at").and_then(Value::as_f64), r.get("counted").and_then(Value::as_f64)) else { continue };
        by.entry((key.to_owned(), model.to_owned())).or_default().push((at, counted));
    }
    let mut out: BTreeMap<String, BTreeMap<String, BTreeMap<&'static str, Window>>> = BTreeMap::new();
    for ((key, model), mine) in by {
        let got = windows(&mine, now, limits.get(&model).copied());
        out.entry(key).or_default().insert(model, got);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_proxys_allowance_details_is_read_into_the_ledgers_allowance_block() {
        let record = json!({"model": "glm-5.3", "allowance_details": {"allowance": 0.0123, "list_cost": 0.03, "billing_source": "go"}});
        assert_eq!(allowance_of(&record), Some(json!({"counted": 0.0123, "billing_source": "go"})));
    }

    #[test]
    fn a_record_without_the_field_is_unknown_never_a_zero() {
        assert_eq!(allowance_of(&json!({"model": "glm-5.3", "cost_details": {"cost": 0}})), None);
        assert_eq!(allowance_of(&json!({"allowance_details": {"list_cost": 1.0}})), None);
        assert_eq!(allowance_of(&json!({"allowance_details": {"allowance": true}})), None);
    }

    #[test]
    fn the_window_shares_follow_the_vendors_rules() {
        let now = 1_763_500_000.0; // a Wednesday
        let rows = [(now - 60.0, 0.5)];
        let got = windows(&rows, now, Some(10.0));
        assert!((got["five_h"].limit.unwrap() - 2.0).abs() < 1e-9);
        assert!((got["weekly"].limit.unwrap() - 5.0).abs() < 1e-9);
        assert_eq!(got["monthly"].limit, Some(10.0));
        assert!((got["five_h"].share.unwrap() - 0.25).abs() < 1e-9);
        assert!(got["monthly"].why.as_deref().unwrap_or("").contains("paid period"));
        assert_eq!(windows(&rows, now, None)["five_h"].share, None, "a share needs a denominator");
    }

    #[test]
    fn the_fold_is_per_key_and_an_unkeyed_row_never_joins_a_named_key() {
        let now = 1_763_500_000.0;
        let rows = [json!({"model": "m", "at": now - 10.0, "counted": 1.0, "source": "a@x"}),
                    json!({"model": "m", "at": now - 10.0, "counted": 2.0}),
                    json!({"model": "m", "at": now - 10.0, "counted": 4.0, "source": "a@x"})];
        let got = fold(&rows, now, &BTreeMap::new());
        assert_eq!(got["a@x"]["m"]["five_h"].used, 5.0);
        assert_eq!(got[UNKEYED]["m"]["five_h"].used, 2.0);
    }
}
