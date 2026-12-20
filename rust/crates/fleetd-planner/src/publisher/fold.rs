
use super::kernel::{self, HOUR};
use super::{n, round, text};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct FoldCfg {
    pub windows: Vec<(String, u64)>,
    pub dry_window: String,
    pub fresh_s: f64,
    pub tol_s: f64,
    pub drop_pct: f64,
    pub assume_stale: bool,
    pub assume_max_age_s: f64,
    pub week_s: f64,
    pub min_refill_pct: f64,
}

pub fn windows_s(words: &[String]) -> Vec<(String, u64)> {
    words.iter().filter_map(|w| {
        let s = w.trim().to_lowercase();
        let (digits, scale) = if let Some(d) = s.strip_suffix('h') {
            (d, 3600u64)
        } else {
            let d = s.strip_suffix('d')?;
            (d, 86_400u64)
        };
        let count: u64 = digits.parse().ok().filter(|c| *c > 0 && digits.bytes().all(|b| b.is_ascii_digit()))?;
        Some((s, count.checked_mul(scale)?))
    }).collect()
}

pub fn named_window(word: &str) -> (String, u64) {
    windows_s(&[word.to_owned()]).pop().unwrap_or(("24h".into(), 86400))
}

type Point = (f64, f64, Option<f64>);

fn same(a: Option<f64>, b: Option<f64>, tol: f64) -> bool {
    match (a, b) { (Some(a), Some(b)) => (a - b).abs() <= tol, (a, b) => a.is_none() && b.is_none() }
}

fn sorted(series: &[Point]) -> Vec<Point> {
    let mut pts: Vec<Point> = series.iter().filter(|p| p.0.is_finite() && p.1.is_finite()).cloned().collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.unwrap_or(f64::NEG_INFINITY).total_cmp(&b.2.unwrap_or(f64::NEG_INFINITY))));
    pts
}

pub fn window_pace(series: &[Point], now: f64, word: &str, window_s: u64, tol: f64, drop: f64) -> Value {
    let pts = sorted(series);
    let start = now - window_s as f64;
    let mut out = json!({"window": word, "seconds": window_s, "pct_per_h": null, "spent": null, "covered_h": null,
                         "last_at": null, "floor": false, "why": null});
    let before: Vec<Point> = pts.iter().filter(|p| p.0 <= start).cloned().collect();
    let inside: Vec<Point> = pts.iter().filter(|p| start < p.0 && p.0 <= now).cloned().collect();
    if inside.is_empty() && before.is_empty() {
        out["why"] = json!("no reading");
        return out;
    }
    let seq: Vec<Point> = before.last().cloned().into_iter().chain(inside).collect();
    if seq.len() < 2 {
        out["last_at"] = json!(seq[seq.len() - 1].0);
        if before.is_empty() {
            out["why"] = json!("one reading in the window");
        } else {
            for (k, v) in [("pct_per_h", json!(0.0)), ("spent", json!(0.0)), ("covered_h", json!(0.0)), ("floor", json!(true)),
                           ("why", json!("no reading inside the window (last read before it)"))] { out[k] = v; }
        }
        return out;
    }
    let (mut spent, mut floor, mut level, mut tail) = (0.0, before.is_empty(), seq[0].1, false);
    for pair in seq.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let sliding = matches!((a.2, b.2), (Some(ar), Some(br)) if br > ar && ar > b.0 && ((br - ar) - (b.0 - a.0)).abs() <= tol)
            && b.1 >= level - drop;
        let inc = if (!same(a.2, b.2, tol) && !sliding) || b.1 < level - drop {
            let dated = a.2.filter(|r| !same(a.2, b.2, tol) && a.0 < *r && *r <= b.0);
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
    let from = if before.is_empty() { seq[0].0 } else { start };
    let mut floor_why = Vec::new();
    if before.is_empty() {
        floor_why.push(format!("readings start {}h into it", crate::rooms::g(round((seq[0].0 - start) / HOUR, 2))));
    }
    if tail {
        floor_why.push("the spend around a reset it took is unread".to_owned());
    }
    for (k, v) in [("pct_per_h", json!(round(spent / (window_s as f64 / HOUR), 3))), ("spent", json!(round(spent, 2))),
                   ("covered_h", json!(round((seq[seq.len() - 1].0 - from) / HOUR, 2))), ("last_at", json!(seq[seq.len() - 1].0)),
                   ("floor", json!(floor)), ("floor_why", json!(floor_why))] {
        out[k] = v;
    }
    out
}

fn taken(pts: &[Point], now: f64, week_s: f64, tol: f64, drop: f64) -> Vec<Value> {
    let (mut out, mut level) = (Vec::new(), None::<f64>);
    for pair in pts.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        let lv = level.map_or(a.1, |l| l.max(a.1));
        level = Some(lv);
        if a.2.is_some_and(|r| !same(a.2, b.2, tol) && r <= b.0) {
            out.push(json!({"at": a.2, "kind": "observed"}));
            level = None;
        } else if same(a.2, b.2, tol) && b.1 < lv - drop {
            out.push(json!({"at": b.0, "kind": "applied"}));
            level = None;
        }
    }
    if let Some(r) = pts.last().and_then(|p| p.2).filter(|r| *r <= now) {
        out.push(json!({"at": r + week_s * ((now - r) / week_s).floor(), "kind": "implied"}));
    }
    out
}

#[derive(Clone, Debug, Default)]
pub struct Account {
    pub key: String,
    pub label: String,
    pub series: Vec<Point>,
    pub source: Value,
    pub takeable: Value,
    pub why: Value,
    pub size: Option<f64>,
    pub size_why: Value,
    pub credit_pct: Option<f64>,
    pub aged: bool,
    pub drawn: Value,
    pub own_history: bool,
    pub quota_read_issue: Value,
    pub meters: Vec<Value>,
    /// {read_at, source, by} when stated readings (crate::stated) joined the series.
    pub stated: Option<Value>,
    /// The reset rule the member's meter states when its reading dates none (crate::meters `MeterRow::reset_rule`).
    pub reset_rule: Value,
}

fn drawn_word(base: bool, drawn: &Value) -> &'static str {
    if base || *drawn == true { "drawn" } else if *drawn == false { "idle" } else { "its draw unread" }
}

fn account(a: &Account, now: f64, cfg: &FoldCfg, base_key: Option<&str>) -> Value {
    let pts = sorted(&a.series);
    let base = base_key == Some(a.key.as_str());
    let meters: Vec<Value> = a.meters.iter().filter(|m| m["kind"].is_string()).map(|m| {
        let read_at = n(&m["read_at"]);
        json!({"kind": text(&m["kind"]), "used_pct": n(&m["used_pct"]), "reset_at": n(&m["reset_at"]), "read_at": read_at,
               "aged": m["aged"] == true || read_at.is_some_and(|r| now - r > cfg.fresh_s)})
    }).collect();
    let mut row = json!({"key": a.key, "label": a.label, "source": a.source, "state": "unread", "used_pct": null,
        "left_pct": null, "bound": null, "reset_at": null, "next_reset_at": null, "read_at": null, "takeable": a.takeable,
        "why": a.why, "taken": [], "base": base, "pace": [],
        "size": a.size.filter(|s| *s > 0.0), "size_why": a.size_why, "credit_pct": a.credit_pct.unwrap_or(0.0).max(0.0),
        "meters": meters});
    if a.reset_rule.is_string() {
        row["reset_rule"] = a.reset_rule.clone();
    }
    if !a.quota_read_issue.is_null() {
        row["quota_read_issue"] = a.quota_read_issue.clone();
        row["why"] = a.quota_read_issue["why"].clone();
        // Witness an earlier quota read for display without setting read_at, which feeds pace and the mode hold.
        if let Some(&(at, _, _)) = pts.iter().rev().find(|p| p.0 <= now) {
            row["last_read_at"] = json!(at);
        }
        row["takeable"] = Value::Null;
        row["meters"] = json!([]);
        return row;
    }
    row["taken"] = json!(taken(&pts, now, cfg.week_s, cfg.tol_s, cfg.drop_pct));
    let Some(&(at, used, reset)) = pts.last() else {
        if !super::truthy(&row["why"]) { row["why"] = json!("never read"); }
        return row;
    };
    row["read_at"] = json!(at);
    row["reset_at"] = json!(reset);
    row["used_pct"] = json!(used);
    if let Some(said) = a.stated.as_ref().filter(|s| n(&s["read_at"]) == Some(at)) {
        // The newest reading is a STATED one (crate::stated): labelled wherever the row shows.
        row["stated"] = json!({"source": said["source"], "by": said["by"]});
    }
    row["pace"] = json!(cfg.windows.iter().map(|(w, s)| window_pace(&pts, now, w, *s, cfg.tol_s, cfg.drop_pct)).collect::<Vec<_>>());
    if let Some(r) = reset.filter(|r| *r <= now) {
        let last = row["taken"].as_array().and_then(|t| t.last()).and_then(|t| n(&t["at"])).unwrap_or(r);
        let wall = a.why.as_str().is_some_and(|w| w.starts_with("weekly_all") || w.starts_with("walled"));
        row["state"] = json!("unread");
        row["used_pct"] = Value::Null;
        row["reset_at"] = Value::Null;
        row["lifted"] = json!(true);
        row["takeable"] = json!(!(a.takeable == false && !wall));
        row["why"] = json!(format!("wall lifted at its reset {}: available, level UNKNOWN; {} since, last read {} ago",
                                   super::when(last), drawn_word(base, &a.drawn), super::age_dh(now - at)));
        return row;
    }
    row["next_reset_at"] = json!(reset);
    let aged = now - at > cfg.fresh_s || a.aged;
    if used >= 100.0 {
        row["state"] = json!("walled");
        row["left_pct"] = json!(0.0);
        row["bound"] = json!("exact");
    } else if aged && a.own_history && !a.source.as_str().unwrap_or_default().starts_with("owner-observed") {
        row["state"] = json!("unread");
        row["why"] = json!(format!("{} since, last read {} ago", drawn_word(base, &a.drawn), super::age_dh(now - at)));
    } else {
        row["state"] = json!(if aged { "aged" } else { "fresh" });
        row["left_pct"] = json!(round((100.0 - used).max(0.0), 2));
        row["bound"] = json!(if aged { "upper" } else { "exact" });
        if aged && !cfg.assume_stale {
            row["excluded"] = json!("evenpace.assume_stale is off: a stale reading is not counted");
        } else if aged && now - at > cfg.assume_max_age_s {
            row["excluded"] = json!(format!("read {} ago, past evenpace.assume_stale_max_age_s", super::age_dh(now - at)));
        }
    }
    row
}

fn size(r: &Value) -> f64 {
    n(&r["size"]).unwrap_or(1.0)
}

fn drawable(r: &Value) -> bool {
    r["state"] != "unread" && !super::truthy(&r["excluded"]) && r["unsized"] != true && (r["takeable"] != false || r["state"] == "walled")
}

pub fn fold(accounts: &[Account], now: f64, cfg: &FoldCfg, base: Option<Value>, prior_base: &Value, held: &[Value], ledger: Value) -> Value {
    let mut base_fact = base.filter(|b| super::truthy(&b["key"])).map(|mut b| { b["carried"] = json!(false); b })
        .or_else(|| super::truthy(&prior_base["key"]).then(|| { let mut b = prior_base.clone(); b["carried"] = json!(true); b }));
    if base_fact.as_ref().is_some_and(|b| !accounts.iter().any(|a| b["key"] == a.key.as_str())) {
        base_fact = None;
    }
    let base_key = base_fact.as_ref().map(|b| text(&b["key"]));
    let mut rows: Vec<Value> = accounts.iter().map(|a| account(a, now, cfg, base_key.as_deref())).collect();
    if rows.iter().any(|r| r["size"].is_number()) {
        for r in &mut rows { r["unsized"] = json!(r["size"].is_null()); }
    }
    if let Some(b) = base_fact.as_mut() {
        b["label"] = rows.iter().find(|r| r["key"] == b["key"]).map_or(Value::Null, |r| r["label"].clone());
    }
    let summed: Vec<&Value> = rows.iter().filter(|r| r["unsized"] != true).collect();
    let draw: Vec<&Value> = rows.iter().filter(|r| drawable(r)).collect();
    let unread: Vec<Value> = summed.iter().filter(|r| r["state"] == "unread").map(|r| r["label"].clone()).collect();
    let credit = round(draw.iter().map(|r| n(&r["credit_pct"]).unwrap_or(0.0)).sum(), 2);
    let room = json!({
        "pct": (!draw.is_empty()).then(|| round(draw.iter().map(|r| size(r) * n(&r["left_pct"]).unwrap_or(0.0)).sum(), 2)),
        "of_pct": round(summed.iter().map(|r| 100.0 * size(r)).sum(), 2), "credit_pct": credit,
        "unsized": if summed.len() > 1 { summed.iter().filter(|r| r["size"].is_null()).map(|r| r["label"].clone()).collect() } else { vec![] },
        "beside": rows.iter().filter(|r| r["unsized"] == true).map(|r| json!({"label": r["label"], "used_pct": r["used_pct"],
            "reset_at": r["next_reset_at"], "read_at": r["read_at"],
            "why": if super::truthy(&r["size_why"]) { r["size_why"].clone() } else { json!("size UNKNOWN") }})).collect::<Vec<_>>(),
        "upper": draw.iter().filter(|r| r["bound"] == "upper").map(|r| r["label"].clone()).collect::<Vec<_>>(),
        "out": rows.iter().filter(|r| r["state"] != "unread" && !drawable(r) && r["unsized"] != true).map(|r| json!({"label": r["label"],
            "why": ([&r["excluded"], &r["why"]].into_iter().find(|w| super::truthy(w)).cloned().unwrap_or(json!("cannot take a seat")))})).collect::<Vec<_>>(),
        "unread": unread,
        "lifted": summed.iter().filter(|r| r["lifted"] == true && r["takeable"] != false).map(|r| r["label"].clone()).collect::<Vec<_>>()});
    let read: Vec<&&Value> = summed.iter().filter(|r| r["read_at"].is_number()).collect();
    let pace: Vec<Value> = cfg.windows.iter().map(|(word, secs)| {
        let (mut spent, mut short, mut idle, mut stale_base, mut measured) = (0.0, Vec::new(), Vec::new(), Vec::new(), 0);
        for r in &read {
            let p = r["pace"].as_array().and_then(|ps| ps.iter().find(|p| p["window"] == word.as_str()));
            let Some(p) = p.filter(|p| p["pct_per_h"].is_number()) else {
                let why = p.map(|p| p["why"].clone()).filter(super::truthy).unwrap_or(json!("unread"));
                short.push(json!({"label": r["label"], "covered_h": null, "why": why}));
                continue;
            };
            spent += size(r) * n(&p["spent"]).unwrap_or(0.0);
            measured += 1;
            if n(&p["covered_h"]) == Some(0.0) {
                if r["base"] == true { stale_base.push(r["label"].clone()) } else { idle.push(r["label"].clone()) }
            } else if p["floor"] == true {
                short.push(json!({"label": r["label"], "covered_h": p["covered_h"], "why": null, "floor_why": p["floor_why"]}));
            } else if r["base"] == true && n(&r["read_at"]).is_some_and(|t| now - t > cfg.fresh_s) {
                stale_base.push(r["label"].clone());
            }
        }
        if measured == 0 {
            return json!({"window": word, "seconds": secs, "pct_per_h": null, "floor": false, "short": short, "idle": [],
                          "stale_base": [], "why": "no account's readings measure it"});
        }
        let floor = !short.is_empty() || !stale_base.is_empty() || !room["unread"].as_array().is_none_or(Vec::is_empty);
        json!({"window": word, "seconds": secs, "pct_per_h": round(spent / (*secs as f64 / HOUR), 3), "spent": round(spent, 2),
               "floor": floor, "short": short, "idle": idle, "stale_base": stale_base, "why": null})
    }).collect();
    let ahead: Vec<(f64, &&Value)> = draw.iter().filter_map(|r| n(&r["next_reset_at"]).filter(|t| *t > now
        && n(&r["used_pct"]).unwrap_or(0.0) >= cfg.min_refill_pct).map(|t| (t, r))).collect();
    let next = ahead.iter().map(|a| a.0).reduce(f64::min).map(|at| json!({"at": at, "refills": ahead.iter().filter(|(t, _)| t - at <= 60.0)
        .map(|(_, r)| json!({"label": r["label"], "used_pct": r["used_pct"], "floor": r["bound"] == "upper"})).collect::<Vec<_>>()}));
    let sustainable = match (&next, n(&room["pct"])) {
        (Some(nx), Some(pct)) => json!({"pct_per_h": (pct + credit) / ((n(&nx["at"]).unwrap_or(now) - now) / HOUR).max(1e-6),
                                        "room_pct": pct, "credit_pct": credit, "until": nx["at"]}),
        _ => Value::Null,
    };
    let mut reserve = json!({"weekly": 0, "fable": 0, "basis": null, "valid_until": null});
    for h in held {
        let Some(count) = h["count"].as_i64().filter(|c| *c > 0 && h["count"].is_i64()) else { continue };
        let until = n(&h["valid_until"]);
        if until.is_some_and(|u| u <= now) { continue; }
        let kind = if h["kind"] == "fable" { "fable" } else { "weekly" };
        reserve[kind] = json!(reserve[kind].as_i64().unwrap_or(0) + count);
        reserve["basis"] = if reserve["basis"].is_null() || reserve["basis"] == h["basis"] { h["basis"].clone() } else { json!("mixed") };
        reserve["valid_until"] = match (n(&reserve["valid_until"]), until) { (None, u) | (u, None) => json!(u), (Some(a), Some(b)) => json!(a.min(b)) };
    }
    let rate = pace.iter().find(|p| p["window"] == cfg.dry_window.as_str());
    let dry = dry(&draw, rate, now, cfg, &reserve, !room["unread"].as_array().is_none_or(Vec::is_empty));
    json!({"at": now, "accounts": rows, "base": base_fact, "room": room, "pace": pace, "next_reset": next, "sustainable": sustainable,
           "dry": dry, "reserve": reserve, "ledger": ledger,
           "readings_at": accounts.iter().flat_map(|a| a.series.iter().map(|p| p.0)).reduce(f64::max)})
}

fn dry(draw: &[&Value], rate: Option<&Value>, now: f64, cfg: &FoldCfg, reserve: &Value, quota_unread: bool) -> Value {
    let mut out = json!({"window": cfg.dry_window, "pct_per_h": null, "floor": false, "known": false, "at": null, "until": null,
                         "label": null, "through": null, "break_even_pct_per_h": null, "reserve_at": null, "why": null});
    let window_h = cfg.week_s / HOUR;
    let Some(r) = rate.and_then(|r| n(&r["pct_per_h"])) else {
        if !draw.is_empty() && !quota_unread && draw.iter().all(|r| r["next_reset_at"].is_number()) {
            let walk = refill_walk(draw, 0.0, now, window_h, 0.0, None, 0.0);
            out["through"] = walk["through"].clone();
            out["break_even_pct_per_h"] = walk["break_even_pct_per_h"].clone();
            out["quota_only"] = json!(true);
        }
        out["why"] = json!(format!("no pace over the last {}", cfg.dry_window));
        return out;
    };
    out["pct_per_h"] = json!(r);
    out["floor"] = rate.map_or(json!(false), |x| x["floor"].clone());
    out["window_h"] = json!(window_h);
    let walk = refill_walk(draw, r, now, window_h, 0.0, None, 0.0);
    for (k, w) in [("known", "known"), ("at", "dry_at"), ("until", "dry_until"), ("label", "dry_label"), ("through", "through"),
                   ("why", "why"), ("break_even_pct_per_h", "break_even_pct_per_h")] {
        out[k] = walk.get(w).cloned().unwrap_or(Value::Null);
    }
    out["known"] = json!(walk["known"] == true);
    let weekly = reserve["weekly"].as_i64().unwrap_or(0);
    if weekly != 0 && out["known"] == true {
        let held = refill_walk(draw, r, now, window_h, 100.0 * weekly as f64, None, 0.0);
        out["reserve_at"] = held["dry_at"].clone();
        out["reserve_known"] = json!(held["known"] == true);
    }
    out
}

pub(crate) fn refill_walk(draw: &[&Value], rate: f64, now: f64, window_h: f64, extra_credit: f64,
                         base_key: Option<&str>, base_draw: f64) -> Value {
    let mut sizes = BTreeMap::new();
    let rows: Vec<kernel::Row> = draw.iter().map(|r| {
        let key = Some(text(&r["key"])).filter(|k| !k.is_empty()).unwrap_or_else(|| text(&r["label"]));
        let sz = size(r);
        sizes.insert(key.clone(), sz);
        let mut left = n(&r["left_pct"]).unwrap_or(0.0);
        if base_draw != 0.0 && base_key.is_some_and(|k| r["key"].as_str() == Some(k)) && sz > 0.0 {
            left = (left - base_draw / sz).max(0.0);
        }
        // The member's catalog reset rule rides along, so a walk no reading dates names the rule (kernel `no_horizon`).
        (json!({"key": key, "label": r["label"], "reset_rule": r["reset_rule"]}),
         json!({"used_pct": 100.0 - left, "reset_at": r["next_reset_at"], "banked": null}))
    }).collect();
    let credit = draw.iter().map(|r| n(&r["credit_pct"]).unwrap_or(0.0)).sum::<f64>() + extra_credit;
    kernel::forecast(&rows, &sizes, Some(rate), now, window_h, 0.0, credit, None, None, &[], &[])
}

pub(crate) fn adjusted_forecast(fig: &Value, now: f64, rate: Option<f64>, promised: f64, base_draw: f64) -> crate::pools::Forecast {
    use crate::pools::Forecast;
    let dry = &fig["dry"];
    let through = n(&dry["through"]);
    // Older fold records did not carry window length: their known horizon already bounds the one-refill walk.
    let window_h = n(&dry["window_h"]).or_else(|| {
        let (at, through) = (n(&fig["at"])?, through?);
        Some((through - at) / HOUR)
    }).unwrap_or(0.0);
    let base_key = fig["base"]["key"].as_str().filter(|k| !k.is_empty());
    let drawable: Vec<&Value> = fig["accounts"].as_array().into_iter().flatten().filter(|r| drawable(r)).collect();
    let unread = rate.is_none() || dry["known"] != true || drawable.is_empty() || window_h <= 0.0
        || drawable.iter().any(|r| n(&r["next_reset_at"]).is_some_and(|at| at <= now))
        || (base_draw != 0.0 && !base_key.is_some_and(|k| drawable.iter().any(|r| r["key"].as_str() == Some(k))));
    if unread {
        return Forecast { through, why: Some("current refill inputs for quota adjustments unread".into()),
                          adjustment_unread: true, ..Forecast::default() };
    }
    let walk = refill_walk(&drawable, rate.unwrap_or_default(), now, window_h, promised, base_key, base_draw);
    Forecast {
        break_even: n(&walk["break_even_pct_per_h"]),
        dry_at: n(&walk["dry_at"]),
        through: n(&walk["through"]),
        known: walk["known"] == Value::Bool(true),
        why: walk["why"].as_str().filter(|w| !w.is_empty()).map(str::to_owned),
        adjustment_unread: walk["known"] != Value::Bool(true),
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn windows_s_and_named_window_handle_utf8_and_overflow() {
        assert!(windows_s(&["24é".to_owned(), "€".to_owned()]).is_empty());
        assert_eq!(named_window("€"), ("24h".to_owned(), 86_400));
        assert!(windows_s(&["10000000000000000h".to_owned(), "1000000000000000d".to_owned()]).is_empty());
        assert_eq!(named_window("10000000000000000h"), ("24h".to_owned(), 86_400));
        assert_eq!(
            windows_s(&["1h".to_owned(), "2d".to_owned()]),
            vec![("1h".to_owned(), 3600), ("2d".to_owned(), 172_800)]
        );
    }
}
