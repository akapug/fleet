//! A dispatch row addressed to a hookless seat counts toward its running lanes only while its age
//! (`now - ts`) is strictly under `hookless.row_stale_factor` (default 3) times its own `deadline_s`.
//! At or past that bound, the row is partitioned into `stale` (reported beside the running count,
//! never inside it). A row that cannot be aged — missing/unreadable `ts` or non-positive/unreadable
//! `deadline_s` — stays in `running` and is named in `unaged`, never silently dropped.

#![forbid(unsafe_code)]

use serde_json::Value;
use std::collections::BTreeSet;

const OPEN: [&str; 2] = ["open", "held"];

pub const ROW_STALE_FACTOR: i64 = 3;

/// Result of partitioning a seat's open/held dispatch rows into running, stale, and unaged.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DispatchPartition {
    /// `dispatch:<lane>` keys counted toward running lanes (fresh rows plus unaged rows).
    pub running: BTreeSet<String>,
    /// Open/held dispatch rows whose age is `>= factor * deadline_s`.
    pub stale: Vec<Value>,
    /// Reasons for rows that could not be aged (still counted in `running`).
    pub unaged: Vec<String>,
}

/// Read `"hookless.row_stale_factor"` from bones `Settings` (default 3, clamped `>= 1`).
pub fn row_stale_factor(settings: &crate::settings::Settings) -> i64 {
    settings
        .value("hookless.row_stale_factor")
        .as_i64()
        .filter(|n| *n >= 1)
        .unwrap_or(ROW_STALE_FACTOR)
}

fn parse_deadline_s(val: Option<&Value>) -> Option<i64> {
    match val? {
        Value::Number(n) => n.as_i64().filter(|d| *d > 0),
        Value::String(s) => s.trim().parse::<i64>().ok().filter(|d| *d > 0),
        _ => None,
    }
}

/// `(age_s, deadline_s)` for a dispatch row that can be aged, else `Err(why)`.
fn row_age(row: &serde_json::Map<String, Value>, now: f64) -> Result<(f64, i64), &'static str> {
    let then = row
        .get("ts")
        .and_then(super::parse_ts_epoch)
        .ok_or("a dispatch row has no readable stamp")?;
    let deadline =
        parse_deadline_s(row.get("deadline_s")).ok_or("a dispatch row has no usable deadline")?;
    Ok((now - then, deadline))
}

pub fn dispatch_rows(rows: &[Value], seat: &str, now: f64, factor: i64) -> DispatchPartition {
    let factor = if factor >= 1 { factor } else { ROW_STALE_FACTOR };
    let want = seat.to_lowercase();
    let mut out = DispatchPartition::default();
    for row in rows {
        let Some(obj) = row.as_object() else { continue };
        let status = obj.get("status").and_then(Value::as_str).unwrap_or("open");
        if !OPEN.contains(&status) {
            continue;
        }
        let recipient = obj.get("recipient").and_then(Value::as_str).unwrap_or("");
        if recipient.to_lowercase() != want {
            continue;
        }
        let lane = obj
            .get("lane")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| obj.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()));
        let Some(lane) = lane else { continue };
        match row_age(obj, now) {
            Err(why) => {
                out.unaged.push(why.to_owned());
                out.running.insert(format!("dispatch:{lane}"));
            }
            Ok((age, deadline)) if age >= (factor as f64) * (deadline as f64) => {
                out.stale.push(row.clone());
            }
            Ok(_) => {
                out.running.insert(format!("dispatch:{lane}"));
            }
        }
    }
    out
}

/// Partition a seat's open/held dispatch queue using `settings`'s `"hookless.row_stale_factor"`.
pub fn stale_dispatch_queue(
    rows: &[Value],
    seat: &str,
    now: f64,
    settings: &crate::settings::Settings,
) -> DispatchPartition {
    dispatch_rows(rows, seat, now, row_stale_factor(settings))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use serde_json::{json, Map};

    fn settings_with_factor(factor: i64) -> Settings {
        let mut map = Map::new();
        map.insert("hookless.row_stale_factor".into(), json!(factor));
        Settings::from_values(map).expect("valid hookless.row_stale_factor")
    }

    #[test]
    fn exact_boundary_is_stale_at_factor_3_and_running_at_factor_4() {
        let now = 1_700_003_000.0;
        // deadline_s = 1000, age = 3000 => exactly 3 * deadline_s.
        let rows = vec![
            json!({
                "id": "d-edge",
                "lane": "lane-edge",
                "recipient": "hookless-seat",
                "status": "open",
                "ts": now - 3000.0,
                "deadline_s": 1000,
            }),
            json!({
                "id": "d-fresh",
                "lane": "lane-fresh",
                "recipient": "HOOKLESS-SEAT",
                "status": "held",
                "ts": now - 2999.0,
                "deadline_s": 1000,
            }),
            json!({
                "id": "d-closed",
                "lane": "lane-closed",
                "recipient": "hookless-seat",
                "status": "done",
                "ts": now - 10_000.0,
                "deadline_s": 100,
            }),
            json!({
                "id": "d-other",
                "lane": "lane-other",
                "recipient": "other-seat",
                "status": "open",
                "ts": now - 10_000.0,
                "deadline_s": 100,
            }),
        ];

        // Default settings => factor = 3: boundary row is stale, fresh row is running.
        let default_s = Settings::defaults();
        assert_eq!(row_stale_factor(&default_s), 3);
        let at3 = stale_dispatch_queue(&rows, "hookless-seat", now, &default_s);
        assert_eq!(at3.running, BTreeSet::from(["dispatch:lane-fresh".to_owned()]));
        assert_eq!(at3.stale.len(), 1);
        assert_eq!(at3.stale[0]["lane"], json!("lane-edge"));
        assert!(at3.unaged.is_empty());

        // Factor = 4: 3000 < 4000, so the boundary row is still running.
        let s4 = settings_with_factor(4);
        assert_eq!(row_stale_factor(&s4), 4);
        let at4 = stale_dispatch_queue(&rows, "hookless-seat", now, &s4);
        assert_eq!(
            at4.running,
            BTreeSet::from(["dispatch:lane-edge".to_owned(), "dispatch:lane-fresh".to_owned()])
        );
        assert!(at4.stale.is_empty());
        assert!(at4.unaged.is_empty());
    }

    #[test]
    fn unaged_rows_stay_in_running_and_are_named_in_unaged() {
        let now = 1_700_005_000.0;
        let rows = vec![
            json!({
                "id": "d-no-ts",
                "lane": "lane-no-ts",
                "recipient": "devin-a",
                "status": "open",
                "deadline_s": 600,
            }),
            json!({
                "id": "d-zero-dl",
                "lane": "lane-zero-dl",
                "recipient": "devin-a",
                "status": "open",
                "ts": now - 100.0,
                "deadline_s": 0,
            }),
            json!({
                "id": "d-bool-dl",
                "lane": "lane-bool-dl",
                "recipient": "devin-a",
                "status": "open",
                "ts": now - 100.0,
                "deadline_s": true,
            }),
        ];
        let got = dispatch_rows(&rows, "devin-a", now, 3);
        assert_eq!(
            got.running,
            BTreeSet::from([
                "dispatch:lane-no-ts".to_owned(),
                "dispatch:lane-zero-dl".to_owned(),
                "dispatch:lane-bool-dl".to_owned(),
            ])
        );
        assert!(got.stale.is_empty());
        assert_eq!(got.unaged.len(), 3);
        assert_eq!(got.unaged[0], "a dispatch row has no readable stamp");
        assert_eq!(got.unaged[1], "a dispatch row has no usable deadline");
        assert_eq!(got.unaged[2], "a dispatch row has no usable deadline");
    }

    #[test]
    fn settings_rejects_out_of_range_hookless_row_stale_factor() {
        let mut bad0 = Map::new();
        bad0.insert("hookless.row_stale_factor".into(), json!(0));
        assert!(Settings::from_values(bad0).is_err());

        let mut bad101 = Map::new();
        bad101.insert("hookless.row_stale_factor".into(), json!(101));
        assert!(Settings::from_values(bad101).is_err());
    }
}
