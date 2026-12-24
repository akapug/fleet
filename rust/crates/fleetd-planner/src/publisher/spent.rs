//! The declared resets an account has already taken: the owner's count lowered by what that account's readings show.

use super::{fold, n, text, Cfg};
use serde_json::{json, Value};
use std::path::Path;

/// A declared weekly reset an account has since taken is spent: the owner's count is lowered by the early resets seen in
/// that member's readings (`fold::taken` "applied": use fell, the week's end stayed; a family word counts any member's)
/// after the word was last written in the settings ledger. A sighting is carried in the record, so it stands after the
/// reading that showed it leaves the held history. Without readings or a ledger date the count stands, said UNKNOWN.
pub(super) fn spend_used_resets(root: &Path, cfg: &Cfg, family: &str, resets: &mut Value, accounts: &[fold::Account], prior: Option<&Value>, now: f64) {
    let Some(entries) = resets["accounts"].as_array_mut() else { return };
    let fcfg = cfg.fold_cfg(cfg.window_h(family));
    let mut ledger = None;
    for e in entries.iter_mut() {
        let Some(count) = e["count"].as_i64().filter(|c| *c > 0 && e["basis"] == "owner" && e["kind"] == "weekly") else { continue };
        let member = e.get("key").is_some().then(|| text(&e["key"]));
        let word = member.as_ref().map_or_else(|| format!("{family}:weekly"), |m| format!("{family}:{m}:weekly"));
        let ours: Vec<Vec<fold::Point>> = accounts.iter().filter(|a| member.as_ref().is_none_or(|m| *m == a.key))
            .map(|a| fold::sorted(&a.series)).collect();
        let mut seen: Vec<f64> = prior.and_then(|p| p["accounts"].as_array()).into_iter().flatten()
            .filter(|o| o["key"] == e["key"] && o["kind"] == e["kind"])
            .flat_map(|o| o["used"].as_array().into_iter().flatten().filter_map(n))
            .collect();
        seen.extend(ours.iter().flat_map(|pts| fold::taken(pts, now, fcfg.week_s, fcfg.tol_s, fcfg.drop_pct))
            .filter(|t| t["kind"] == "applied").filter_map(|t| n(&t["at"])));
        if seen.is_empty() {
            if ours.iter().all(|pts| pts.len() < 2) { e["used_unknown"] = json!("no usage history read"); e["declared"] = json!(count); }
            continue;
        }
        let rows = ledger.get_or_insert_with(|| crate::settings::ledger_rows(root, "capacity.banked_resets"));
        let Some(declared_at) = rows.as_ref().ok().zip(cfg.banked_resets.get(&word)).and_then(|(rows, now_held)| written_at(rows, &word, *now_held))
        else {
            e["used_unknown"] = json!("the settings ledger does not date the declaration");
            e["declared"] = json!(count);
            continue;
        };
        seen.retain(|at| *at > declared_at);
        seen.sort_by(f64::total_cmp);
        seen.dedup_by(|a, b| (*a - *b).abs() <= fcfg.tol_s);
        if seen.is_empty() { continue; }
        e["declared"] = json!(count);
        e["count"] = json!((count - seen.len() as i64).max(0));
        e["used"] = json!(seen);
    }
    let weekly: i64 = entries.iter().filter(|e| e["kind"] == "weekly").filter_map(|e| e["count"].as_i64()).sum();
    resets["count"] = json!(weekly);
}

/// When the standing declaration `word` = (count, expiry) was last written: the newest ledger row that brought it in. A row
/// that rewrites the list around an unchanged word does not re-date it.
fn written_at(rows: &[Value], word: &str, held: (i64, f64)) -> Option<f64> {
    let has = |list: &Value| {
        let words: Vec<String> = list.as_array().into_iter().flatten().map(text).collect();
        crate::modes::reset_declarations(&words).get(word) == Some(&held)
    };
    rows.iter().rev().find(|row| has(&row["change"][1]) && !has(&row["change"][0]))
        .and_then(|row| fleetd_infra::time::parse_ts_epoch(row["ts"].as_str()?))
}
