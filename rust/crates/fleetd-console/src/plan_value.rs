
use crate::estate_readers::mask_identity;
use crate::render::esc;
use serde_json::{json, Value};
use std::fmt::Write as _;

/// How far apart two weekly resets may be and still be one account's meter.
const ONE_METER_S: f64 = 300.0;
/// Minimum span for projecting full use, not for reporting dollars: the meter reads whole percents.
const LEAST_PCT: f64 = 5.0;
const WEEKS_A_MONTH: f64 = 52.0 / 12.0;

fn num(v: &Value, key: &str) -> Option<f64> { v.get(key).and_then(Value::as_f64).filter(|n| n.is_finite()) }

/// The month's price the record holds for the account under this masked address; none where its rows hold two.
fn price(rows: &[Value], account: &str) -> Option<f64> {
    let mut held: Vec<f64> = rows.iter()
        .filter(|r| r["vendor"] == "anthropic")
        .filter(|r| r["measured_as"].as_str().is_some_and(|m| mask_identity(m.split('#').next().unwrap_or(m)) == account))
        .filter_map(|r| num(r, "price_month").or_else(|| r["price_month"].as_str()?.trim().parse().ok()))
        .filter(|p| *p > 0.0).collect();
    held.dedup();
    match held[..] { [one] => Some(one), _ => None }
}

/// One row for each Claude account of the pool forecast: counted `usd` plus a projection given a price and enough meter movement, or `missing`.
pub(crate) fn value(forecast: &Value, rows: &[Value], readings: &[Value], now: f64) -> Value {
    let accounts: Vec<(String, Option<f64>)> = forecast["pools"].as_array().into_iter().flatten()
        .filter(|p| p["family"] == "anthropic")
        .flat_map(|p| p["account_details"].as_array().into_iter().flatten())
        .filter_map(|a| {
            let week = a["meters"].as_array().into_iter().flatten().find(|m| m["kind"] == "7d")
                .filter(|m| num(m, "used_pct").is_some())
                .and_then(|m| num(m, "reset_at").filter(|r| *r > now));
            Some((mask_identity(a["label"].as_str()?), week))
        }).collect();
    let out: Vec<Value> = accounts.iter().map(|(account, week)| {
        let mut row = json!({"account": account, "family": "anthropic"});
        let Some(reset) = *week else { row["missing"] = json!("meter"); return row };
        let same = |at: f64| (at - reset).abs() <= ONE_METER_S;
        if accounts.iter().filter(|(_, w)| w.is_some_and(same)).count() > 1 {
            row["missing"] = json!("apart");
            return row;
        }
        let (mut usd, mut from, mut to) = (0.0, f64::MAX, 0.0f64);
        for w in readings.iter().flat_map(|r| r["weeks"].as_array().into_iter().flatten()) {
            if let (Some(true), Some(d), Some(f), Some(t)) = (num(w, "reset_at").map(same), num(w, "usd"), num(w, "from_pct"), num(w, "to_pct")) {
                (usd, from, to) = (usd + d, from.min(f), to.max(t));
            }
        }
        if usd <= 0.0 {
            row["missing"] = json!("dollars");
        } else {
            row["usd"] = json!(usd);
            let span = to - from;
            if span >= LEAST_PCT {
                if let Some(month) = price(rows, account) {
                    let week_usd = usd / span * 100.0;
                    row["projected_week_usd"] = json!(week_usd);
                    row["times"] = json!(week_usd * WEEKS_A_MONTH / month);
                }
            }
        }
        row
    }).collect();
    json!({"accounts": out})
}

/// The lines, one an account; nothing where the forecast names no Claude account.
pub(crate) fn draw(doc: &Value) -> String {
    let mut lines = String::new();
    for row in doc["accounts"].as_array().into_iter().flatten() {
        let said = match (row["missing"].as_str(), num(row, "usd")) {
            (None, Some(usd)) => {
                let projection = num(row, "projected_week_usd").zip(num(row, "times"));
                let projection = projection.map_or_else(String::new, |(week, n)| {
                    let n = if n < 10.0 { format!("{n:.1}") } else { format!("{n:.0}") };
                    format!(". Projected at full use: ${week:.0} per week, or about {n} times the plan price on a monthly basis")
                });
                format!("counted this week: ${usd:.0} at API prices{projection}")
            }
            (Some("meter"), _) => "no figure: its weekly limit was not read".into(),
            (Some("apart"), _) => "no figure: another account's week renews at the same time, so their dollars cannot be told apart".into(),
            _ => "no figure: no agent here has counted dollars against its week".into(),
        };
        let _ = write!(lines, "<p><b>{}</b> {said}</p>", crate::pages_ops_supply::break_identities(row["account"].as_str().unwrap_or("?")));
    }
    if lines.is_empty() {
        return lines;
    }
    format!(r#"<h2>Claude plans <small>{}</small></h2>{lines}"#, esc("what Claude Code counted on agents here"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_accounts_and_one_without_a_price() {
        let account = |label: &str, used: f64, reset: f64| json!({"label": label, "meters": [{"kind": "7d", "used_pct": used, "reset_at": reset}]});
        let forecast = json!({"pools": [
            {"family": "anthropic", "account_details": [account("a\u{2026}@example.invalid", 50.0, 500_000.0), account("b\u{2026}@example.invalid", 20.0, 900_000.0),
                account("c\u{2026}@example.invalid", 9.0, 700_000.0), account("d\u{2026}@example.invalid", 9.0, 5_000.0)]},
            {"family": "codex", "account_details": [account("e\u{2026}@example.invalid", 9.0, 800_000.0)]}]});
        let rows = [json!({"vendor": "anthropic", "measured_as": "ann@example.invalid", "price_month": "200"}),
            json!({"vendor": "anthropic", "measured_as": "ann@example.invalid#second"}),
            json!({"vendor": "anthropic", "measured_as": "cat@example.invalid", "price_month": 200}),
            json!({"vendor": "codex", "measured_as": "bob@example.invalid", "price_month": "200"})];
        let week = |reset: f64, usd: f64, from: f64, to: f64| json!({"reset_at": reset, "usd": usd, "from_pct": from, "to_pct": to});
        // Two seats of the first account: 1000 and 600 dollars between 10% and 42%, 50 a point.
        let readings = [json!({"weeks": [week(500_000.0, 1000.0, 10.0, 30.0)]}),
            json!({"weeks": [week(500_100.0, 600.0, 20.0, 42.0), week(900_000.0, 300.0, 10.0, 20.0), week(700_000.0, 4.0, 7.0, 9.0)]})];
        let doc = value(&forecast, &rows, &readings, 10_000.0);
        let page = draw(&doc);
        let said = |who: &str| page.split("<p>").find(|l| l.replace("<wbr>", "").contains(who)).unwrap_or_default().to_owned();
        assert!(said("a\u{2026}@example.invalid").contains("counted this week: $1600 at API prices. Projected at full use: $5000 per week, or about 108 times the plan price on a monthly basis"), "{page}");
        let first = &doc["accounts"][0];
        assert_eq!(num(first, "projected_week_usd"), Some(5000.0));
        assert!((num(first, "times").unwrap() - 5000.0 * 52.0 / 12.0 / 200.0).abs() < 1e-9);
        assert!(said("b\u{2026}@example.invalid").contains("counted this week: $300 at API prices</p>"), "{page}");
        assert!(said("c\u{2026}@example.invalid").contains("$4 at API prices</p>"), "{page}");
        assert!(said("d\u{2026}@example.invalid").contains("its weekly limit was not read"), "{page}");
        assert!(!page.contains("e\u{2026}"), "{page}");
        let shared = json!({"pools": [{"family": "anthropic", "account_details": [
            account("a@example.invalid", 50.0, 500_000.0), account("b@example.invalid", 50.0, 500_100.0)]}]});
        assert!(!draw(&value(&shared, &rows, &readings, 10_000.0)).contains('$'));
        assert!(!draw(&value(&forecast, &rows, &[], 10_000.0)).contains('$'));
        assert!(draw(&value(&json!({}), &rows, &readings, 10_000.0)).is_empty());
    }
}
