
use super::kernel::{self, HOUR};
use super::{n, round, text};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct FoldCfg {
    pub windows: Vec<(String, u64)>,
    pub dry_window: String,
    /// The recent window (`capacity.pace.recent_window_s`, one of `windows`) whose pace `pace_basis` reads instead of the
    /// dry window's when the two differ by more than `recent_ratio` either way; None reads the dry window alone.
    pub recent: Option<(String, u64)>,
    pub recent_ratio: f64,
    pub fresh_s: f64,
    pub tol_s: f64,
    pub drop_pct: f64,
    pub assume_stale: bool,
    pub assume_max_age_s: f64,
    pub week_s: f64,
    pub min_refill_pct: f64,
}

impl FoldCfg {
    /// The hours of a new week that must be measured before its pace is read: the recent window.
    fn settled_s(&self) -> f64 {
        self.recent.as_ref().map_or(0.0, |r| r.1 as f64)
    }
}

/// The same for the readers that hold the settings alone.
pub(crate) fn settled_s(s: &crate::settings::Settings) -> f64 {
    s.number("capacity.pace.recent_window_s").unwrap_or(0.0).max(0.0)
}

/// Add one window to the pace windows, shortest first, unless it is there.
pub fn add_window(windows: &mut Vec<(String, u64)>, window: &(String, u64)) {
    if !windows.iter().any(|w| w.0 == window.0) {
        windows.push(window.clone());
        windows.sort_by_key(|w| w.1);
    }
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

pub(crate) type Point = (f64, f64, Option<f64>);

fn same(a: Option<f64>, b: Option<f64>, tol: f64) -> bool {
    match (a, b) { (Some(a), Some(b)) => (a - b).abs() <= tol, (a, b) => a.is_none() && b.is_none() }
}

pub(crate) fn sorted(series: &[Point]) -> Vec<Point> {
    let mut pts: Vec<Point> = series.iter().filter(|p| p.0.is_finite() && p.1.is_finite()).cloned().collect();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.unwrap_or(f64::NEG_INFINITY).total_cmp(&b.2.unwrap_or(f64::NEG_INFINITY))));
    pts
}

/// Whether `[a, b]` straddles any discontinuity timestamp in `breaks` (`a <= t <= b`). Inclusive on both endpoints so
/// a reading landing right on a multiplier end is skipped regardless of which side of the instant the provider flipped.
pub(crate) fn straddles_break(a: f64, b: f64, breaks: &[f64]) -> bool {
    breaks.iter().any(|&t| t.is_finite() && a <= t && t <= b)
}

/// Why a pace is null after a refill: the forecast then reads unread, and the mode is its middle.
pub const UNREAD_SINCE_REFILL: &str = "unread since the refill: too few hours of the new week measured";

#[allow(clippy::too_many_arguments)]
pub fn window_pace(
    series: &[Point],
    now: f64,
    word: &str,
    window_s: u64,
    tol: f64,
    drop: f64,
    breaks: &[f64],
    settled_s: f64,
) -> Value {
    let pts = sorted(series);
    let mut start = now - window_s as f64;
    let mut out = json!({"window": word, "seconds": window_s, "pct_per_h": null, "spent": null, "covered_h": null,
                         "last_at": null, "floor": false, "why": null});
    let before: Vec<Point> = pts.iter().filter(|p| p.0 <= start).cloned().collect();
    let inside: Vec<Point> = pts.iter().filter(|p| start < p.0 && p.0 <= now).cloned().collect();
    if inside.is_empty() && before.is_empty() {
        out["why"] = json!("no reading");
        return out;
    }
    let mut seq: Vec<Point> = before.last().cloned().into_iter().chain(inside).collect();
    let refill = seq.windows(2).enumerate().rev().find_map(|(i, w)| {
        let (a, b) = (w[0], w[1]);
        let dated = a.2.filter(|r| !same(a.2, b.2, tol) && a.0 < *r && *r <= b.0);
        let new_week = b.2.is_some_and(|r| r - b.0 > 24.0 * HOUR) && (dated.is_some() || b.1 < a.1 - drop);
        new_week.then(|| (i + 1, dated.map_or((b.0, b.1, b.2), |at| (at, 0.0, b.2))))
    }).filter(|(_, from)| from.0 > start);
    if let Some((first, from)) = refill {
        seq.splice(..first, [from]);
        start = from.0;
        let measured = seq[seq.len() - 1].0 - start;
        out["since_refill_h"] = json!(round(measured / HOUR, 2));
        if measured <= 0.0 || measured < settled_s {
            out["last_at"] = json!(seq[seq.len() - 1].0);
            out["why"] = json!(UNREAD_SINCE_REFILL);
            return out;
        }
    }
    let anchored = refill.is_some() || !before.is_empty();
    if seq.len() < 2 {
        out["last_at"] = json!(seq[seq.len() - 1].0);
        if !anchored {
            out["why"] = json!("one reading in the window");
        } else {
            for (k, v) in [("pct_per_h", json!(0.0)), ("spent", json!(0.0)), ("covered_h", json!(0.0)), ("floor", json!(true)),
                           ("why", json!("no reading inside the window (last read before it)"))] { out[k] = v; }
        }
        return out;
    }
    let (mut spent, mut floor, mut level, mut tail) = (0.0, !anchored, seq[0].1, false);
    let (mut skipped_any, mut skipped_s, mut measured_pairs) = (false, 0.0, 0usize);
    for pair in seq.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if straddles_break(a.0, b.0, breaks) {
            skipped_any = true;
            skipped_s += (b.0.min(now) - a.0.max(start)).max(0.0);
            level = b.1;
            continue;
        }
        measured_pairs += 1;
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
    let from = if anchored { start } else { seq[0].0 };
    let effective_s = (now - start - skipped_s).max(0.0);
    if skipped_any && (measured_pairs == 0 || effective_s <= 0.0) {
        out["last_at"] = json!(seq[seq.len() - 1].0);
        out["covered_h"] = json!(0.0);
        out["why"] = json!("readings only straddle a usage multiplier end");
        return out;
    }
    let mut floor_why = Vec::new();
    if !anchored {
        floor_why.push(format!("readings start {}h into it", crate::rooms::g(round((seq[0].0 - start) / HOUR, 2))));
    }
    if tail {
        floor_why.push("the spend around a reset it took is unread".to_owned());
    }
    let covered_s = ((seq[seq.len() - 1].0 - from) - skipped_s).max(0.0);
    for (k, v) in [("pct_per_h", json!(round(spent / (effective_s / HOUR), 3))), ("spent", json!(round(spent, 2))),
                   ("covered_h", json!(round(covered_s / HOUR, 2))), ("last_at", json!(seq[seq.len() - 1].0)),
                   ("floor", json!(floor)), ("floor_why", json!(floor_why))] {
        out[k] = v;
    }
    if refill.is_some() {
        out["measured_s"] = json!(effective_s);
    }
    if skipped_s > 0.0 {
        out["multiplier_skipped_h"] = json!(round(skipped_s / HOUR, 2));
    }
    out
}

/// THE pace a forecast reads, one estimate for the board's "lasts", the pool's dry walk and the modes (`pools.rs` reads `dry`): over `dry_window`, unless the recent window's measured pace departs from it by more than `recent_ratio` either way (a burst or a lull the long window still averages away), then over the recent window.
pub fn pace_basis<'a>(paces: &'a [Value], cfg: &FoldCfg, within: impl Fn(f64) -> bool) -> (Option<&'a Value>, Option<String>) {
    let find = |w: &str| paces.iter().find(|p| p["window"] == w);
    let long = find(&cfg.dry_window);
    let Some((word, _)) = cfg.recent.as_ref().filter(|(w, _)| *w != cfg.dry_window) else { return (long, None) };
    let Some(lr) = long.and_then(|p| n(&p["pct_per_h"])) else { return (long, None) };
    let recent = find(word);
    let Some((p, rr)) = recent.and_then(|p| Some((p, n(&p["pct_per_h"])?))).filter(|(p, _)| p["why"].is_null() && p["floor"] != true) else {
        let why = recent.and_then(|p| p["why"].as_str().filter(|w| !w.is_empty()).map(str::to_owned)
            .or_else(|| p["floor_why"].as_array().filter(|w| !w.is_empty())
                .map(|w| w.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")))
            .or_else(|| (p["floor"] == true).then(|| "a floor".to_owned())))
            .unwrap_or_else(|| "no reading".into());
        return (long, Some(format!("its {word} pace unread: {why}")));
    };
    let k = cfg.recent_ratio.max(1.0);
    let departs = if lr <= 0.0 { rr > 0.0 } else { rr / lr > k || rr / lr < 1.0 / k };
    if !departs {
        return (long, None);
    }
    if rr > lr && !within(rr) {
        return (long, Some(format!("its {word} pace {rr:.2}%/h")));
    }
    let times = if lr > 0.0 { format!("{}x ", crate::rooms::g(round(rr / lr, 1))) } else { String::new() };
    (Some(p), Some(format!("{times}its {} pace {lr:.2}%/h", cfg.dry_window)))
}

pub(crate) fn taken(pts: &[Point], now: f64, week_s: f64, tol: f64, drop: f64) -> Vec<Value> {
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
    /// Bracketed paste corrections excluded from pace only, never from reset accounting or the trail.
    pub corrected_pastes: Vec<f64>,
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
    /// End timestamps of matching `capacity.usage_multipliers` words: steps straddling one are artificial xN jumps.
    pub multiplier_ends: Vec<f64>,
}

impl Account {
    fn pace_points(&self, mut pts: Vec<Point>) -> Vec<Point> {
        if !self.corrected_pastes.is_empty() {
            pts.retain(|p| self.corrected_pastes.binary_search_by(|at| at.total_cmp(&p.0)).is_err());
        }
        pts
    }
}

fn drawn_word(base: bool, drawn: &Value) -> &'static str {
    if base || *drawn == true { "drawn" } else if *drawn == false { "idle" } else { "its draw unread" }
}

pub(super) fn account(a: &Account, now: f64, cfg: &FoldCfg, base_key: Option<&str>) -> Value {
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
    row["trail"] = crate::looptest::trail(&pts, now);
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
    let pts = a.pace_points(pts);
    let paces: Vec<Value> = cfg.windows.iter()
        .map(|(w, s)| window_pace(&pts, now, w, *s, cfg.tol_s, cfg.drop_pct, &a.multiplier_ends, cfg.settled_s()))
        .collect();
    if cfg.recent.is_some() {
        let day_s = named_window(&cfg.dry_window).1 as f64;
        let (basis, note) = pace_basis(&paces, cfg, |rate| {
            let left_s = (100.0 - used).max(0.0) / rate * HOUR;
            left_s <= day_s && reset.is_none_or(|r| now + left_s < r)
        });
        row["basis"] = json!({"window": basis.map_or(Value::Null, |p| p["window"].clone()), "note": note});
    }
    row["pace"] = json!(paces);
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

/// Whether a row's room counts in its pool's sum and walk.
pub(crate) fn drawable(r: &Value) -> bool {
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
            "why": ([&r["excluded"], &r["why"]].into_iter().find(|w| super::truthy(w)).cloned().unwrap_or(json!(super::kernel::NO_REASON)))})).collect::<Vec<_>>(),
        "unread": unread,
        "lifted": summed.iter().filter(|r| r["lifted"] == true && r["takeable"] != false).map(|r| r["label"].clone()).collect::<Vec<_>>()});
    let read: Vec<&&Value> = summed.iter().filter(|r| r["read_at"].is_number()).collect();
    let pace: Vec<Value> = cfg.windows.iter().map(|(word, secs)| {
        let (mut spent, mut short, mut idle, mut stale_base, mut measured) = (0.0, Vec::new(), Vec::new(), Vec::new(), 0);
        // How many hours the sum rests on: the whole window, unless every account that measured it was filled inside it.
        let (mut since, mut refilled) = (0.0_f64, false);
        for r in &read {
            let p = r["pace"].as_array().and_then(|ps| ps.iter().find(|p| p["window"] == word.as_str()));
            let Some(p) = p.filter(|p| p["pct_per_h"].is_number()) else {
                let why = p.map(|p| p["why"].clone()).filter(super::truthy).unwrap_or(json!("unread"));
                refilled |= why == UNREAD_SINCE_REFILL;
                short.push(json!({"label": r["label"], "covered_h": null, "why": why}));
                continue;
            };
            since = since.max(n(&p["measured_s"]).unwrap_or(*secs as f64));
            // A rate measured over less than the window (a multiplier's end, a refill) holds for the whole of it.
            let acct_spent = if p["measured_s"].is_number() || n(&p["multiplier_skipped_h"]).is_some_and(|h| h > 0.0) {
                n(&p["pct_per_h"]).unwrap_or(0.0) * (*secs as f64 / HOUR)
            } else {
                n(&p["spent"]).unwrap_or(0.0)
            };
            spent += size(r) * acct_spent;
            measured += 1;
            if n(&p["covered_h"]) == Some(0.0) {
                if r["base"] == true { stale_base.push(r["label"].clone()) } else { idle.push(r["label"].clone()) }
            } else if p["floor"] == true {
                short.push(json!({"label": r["label"], "covered_h": p["covered_h"], "why": null, "floor_why": p["floor_why"]}));
            } else if r["base"] == true && n(&r["read_at"]).is_some_and(|t| now - t > cfg.fresh_s) {
                stale_base.push(r["label"].clone());
            }
        }
        // Beside an account too newly filled to read, others that drew nothing say nothing of the new week.
        if measured == 0 || (refilled && spent == 0.0) {
            let why = if refilled { UNREAD_SINCE_REFILL } else { "no account's readings measure it" };
            return json!({"window": word, "seconds": secs, "pct_per_h": null, "floor": false, "short": short, "idle": [],
                          "stale_base": [], "why": why});
        }
        let floor = !short.is_empty() || !stale_base.is_empty() || !room["unread"].as_array().is_none_or(Vec::is_empty);
        json!({"window": word, "seconds": secs, "pct_per_h": round(spent / (*secs as f64 / HOUR), 3), "spent": round(spent, 2),
               "floor": floor, "short": short, "idle": idle, "stale_base": stale_base, "why": null, "measured_s": since})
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
        // A declared reset seen taken (or one whose use cannot be told) is said once, whatever is left of its count.
        let label = rows.iter().find(|r| r["key"] == h["key"]).map_or_else(|| json!("the pool"), |r| r["label"].clone());
        for (field, said) in [("used", "used"), ("used_unknown", "used_unknown")] {
            if h[field].is_null() { continue; }
            if reserve[said].is_null() { reserve[said] = json!([]); }
            if let Some(all) = reserve[said].as_array_mut() {
                all.push(json!({"label": label, "held": h["declared"], (field): h[field]}));
            }
        }
        let Some(count) = h["count"].as_i64().filter(|c| *c > 0 && h["count"].is_i64()) else { continue };
        let until = n(&h["valid_until"]);
        if until.is_some_and(|u| u <= now) { continue; }
        let kind = if h["kind"] == "fable" { "fable" } else { "weekly" };
        reserve[kind] = json!(reserve[kind].as_i64().unwrap_or(0) + count);
        reserve["basis"] = if reserve["basis"].is_null() || reserve["basis"] == h["basis"] { h["basis"].clone() } else { json!("mixed") };
        reserve["valid_until"] = match (n(&reserve["valid_until"]), until) { (None, u) | (u, None) => json!(u), (Some(a), Some(b)) => json!(a.min(b)) };
    }
    // A walk that cannot date a dry point (unread, or no refill dated) says nothing against the recent pace.
    let (rate, note) = pace_basis(&pace, cfg, |rate| {
        let walk = refill_walk(&draw, rate, now, cfg.week_s / HOUR, 0.0, &BTreeMap::new());
        let dry_in = n(&walk["dry_at"]).map(|at| at - now);
        walk["known"] != true || walk["through"].is_null() || dry_in.is_some_and(|s| s <= named_window(&cfg.dry_window).1 as f64)
    });
    let mut dry = dry(&draw, rate, now, cfg, &reserve, !room["unread"].as_array().is_none_or(Vec::is_empty));
    if let Some(w) = rate.map(|r| r["window"].clone()).filter(Value::is_string) {
        dry["window"] = w;
    }
    if let Some(note) = note {
        dry["basis_note"] = json!(note);
    }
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
            let walk = refill_walk(draw, 0.0, now, window_h, 0.0, &BTreeMap::new());
            out["through"] = walk["through"].clone();
            out["break_even_pct_per_h"] = walk["break_even_pct_per_h"].clone();
            out["quota_only"] = json!(true);
        }
        out["why"] = json!(match rate.map(|r| &r["why"]) {
            Some(why) if *why == UNREAD_SINCE_REFILL => UNREAD_SINCE_REFILL.to_owned(),
            _ => format!("no pace over the last {}", cfg.dry_window),
        });
        return out;
    };
    out["pct_per_h"] = json!(r);
    out["floor"] = rate.map_or(json!(false), |x| x["floor"].clone());
    out["window_h"] = json!(window_h);
    let walk = refill_walk(draw, r, now, window_h, 0.0, &BTreeMap::new());
    for (k, w) in [("known", "known"), ("at", "dry_at"), ("until", "dry_until"), ("label", "dry_label"), ("through", "through"),
                   ("why", "why"), ("break_even_pct_per_h", "break_even_pct_per_h")] {
        out[k] = walk.get(w).cloned().unwrap_or(Value::Null);
    }
    out["known"] = json!(walk["known"] == true);
    let weekly = reserve["weekly"].as_i64().unwrap_or(0);
    if weekly != 0 && out["known"] == true {
        let held = refill_walk(draw, r, now, window_h, 100.0 * weekly as f64, &BTreeMap::new());
        out["reserve_at"] = held["dry_at"].clone();
        out["reserve_known"] = json!(held["known"] == true);
    }
    out
}

pub(crate) fn refill_walk(draw: &[&Value], rate: f64, now: f64, window_h: f64, extra_credit: f64,
                         debits: &BTreeMap<String, f64>) -> Value {
    let mut sizes = BTreeMap::new();
    let rows: Vec<kernel::Row> = draw.iter().map(|r| {
        let key = Some(text(&r["key"])).filter(|k| !k.is_empty()).unwrap_or_else(|| text(&r["label"]));
        let sz = size(r);
        sizes.insert(key.clone(), sz);
        let mut left = n(&r["left_pct"]).unwrap_or(0.0);
        if let Some(debit) = debits.get(&key).filter(|d| **d != 0.0 && sz > 0.0) {
            left = (left - debit / sz).max(0.0);
        }
        // The member's catalog reset rule rides along, so a walk no reading dates names the rule (kernel `no_horizon`).
        (json!({"key": key, "label": r["label"], "reset_rule": r["reset_rule"]}),
         json!({"used_pct": 100.0 - left, "reset_at": r["next_reset_at"], "banked": null}))
    }).collect();
    let credit = draw.iter().map(|r| n(&r["credit_pct"]).unwrap_or(0.0)).sum::<f64>() + extra_credit;
    kernel::forecast(&rows, &sizes, Some(rate), now, window_h, 0.0, credit, None, None, &[], &[])
}

pub(crate) fn adjusted_forecast(fig: &Value, now: f64, rate: Option<f64>, promised: f64, debits: &BTreeMap<String, f64>)
                                -> (crate::pools::Forecast, Option<Value>) {
    use crate::pools::Forecast;
    let dry = &fig["dry"];
    let through = n(&dry["through"]);
    // Older fold records did not carry window length: their known horizon already bounds the one-refill walk.
    let window_h = n(&dry["window_h"]).or_else(|| {
        let (at, through) = (n(&fig["at"])?, through?);
        Some((through - at) / HOUR)
    }).unwrap_or(0.0);
    let drawable: Vec<&Value> = fig["accounts"].as_array().into_iter().flatten().filter(|r| drawable(r)).collect();
    let unread = rate.is_none() || dry["known"] != true || drawable.is_empty() || window_h <= 0.0
        || drawable.iter().any(|r| n(&r["next_reset_at"]).is_some_and(|at| at <= now))
        || debits.iter().any(|(k, d)| *d != 0.0 && !drawable.iter().any(|r| r["key"].as_str() == Some(k.as_str())));
    if unread {
        return (Forecast { through, why: Some("current refill inputs for quota adjustments unread".into()),
                           adjustment_unread: true, ..Forecast::default() }, None);
    }
    let walk = refill_walk(&drawable, rate.unwrap_or_default(), now, window_h, promised, debits);
    let fc = Forecast {
        break_even: n(&walk["break_even_pct_per_h"]),
        dry_at: n(&walk["dry_at"]),
        through: n(&walk["through"]),
        known: walk["known"] == Value::Bool(true),
        why: walk["why"].as_str().filter(|w| !w.is_empty()).map(str::to_owned),
        adjustment_unread: walk["known"] != Value::Bool(true),
    };
    (fc, Some(walk))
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

#[cfg(test)]
mod recent_pace_tests {
    use super::*;

    const NOW: f64 = 1_798_000_000.0;

    fn cfg() -> FoldCfg {
        FoldCfg { windows: vec![("1h".into(), 3600), ("2h".into(), 7200), ("24h".into(), 86_400)], dry_window: "24h".into(),
                  recent: Some(("2h".into(), 7200)), recent_ratio: 2.0, fresh_s: 900.0, tol_s: 3600.0, drop_pct: 5.0,
                  assume_stale: true, assume_max_age_s: 86_400.0, week_s: 168.0 * HOUR, min_refill_pct: 0.0 }
    }

    fn member(series: Vec<Point>) -> Account {
        Account { key: "k-a".into(), label: "member-a".into(), series, source: json!("native"), takeable: json!(true),
                  why: Value::Null, size: Some(1.0), size_why: Value::Null, credit_pct: None, aged: false, drawn: json!(true),
                  own_history: true, quota_read_issue: Value::Null, meters: vec![], stated: None, reset_rule: Value::Null,
                  multiplier_ends: vec![], corrected_pastes: vec![] }
    }

    /// Used percent every 15 min over the last 30 h of a week that reset 9.35 h ago: `old(h)` and `used(h)` give the
    /// old and the new week's level h hours before now.
    fn series_of(old: impl Fn(f64) -> f64, used: impl Fn(f64) -> f64) -> Vec<Point> {
        let (reset_old, reset_new) = (NOW - 9.35 * HOUR, NOW + (6.0 * 24.0 + 14.0) * HOUR);
        (0..=120).rev().map(|i| {
            let h = i as f64 * 0.25;
            let at = NOW - h * HOUR;
            if at < reset_old { (at, old(h), Some(reset_old)) } else { (at, used(h), Some(reset_new)) }
        }).collect()
    }

    /// A slow old week, flat at 90% used before its reset.
    fn series(used: impl Fn(f64) -> f64) -> Vec<Point> {
        series_of(|_| 90.0, used)
    }

    fn lasts(fig: &Value) -> String {
        let text = crate::rooms::fold_text(fig, NOW);
        let from = text.find("lasts ").unwrap_or_else(|| panic!("no lasts in {text}"));
        let tail = &text[from..];
        tail[..tail.find(')').map_or(tail.len(), |i| i + 1)].to_owned()
    }

    /// Hours in an `age_dh` span word ("11h05m", "3d04h").
    fn hours(said: &str) -> f64 {
        let word = said.trim_start_matches("lasts ").trim_start_matches("at most ").split(' ').next().unwrap();
        let (mut h, mut acc) = (0.0, String::new());
        for c in word.chars() {
            match c {
                'd' => { h += acc.parse::<f64>().unwrap() * 24.0; acc.clear(); }
                'h' => { h += acc.parse::<f64>().unwrap(); acc.clear(); }
                'm' => { h += acc.parse::<f64>().unwrap() / 60.0; acc.clear(); }
                c => acc.push(c),
            }
        }
        h
    }

    fn burst(h: f64) -> f64 {
        if h >= 3.5 { 0.0 } else if h >= 0.6 { 20.0 * (3.5 - h) / 2.9 } else { 20.0 + 4.0 * (0.6 - h) / 0.6 }
    }

    // danger: stuck: seats stop at a wall the board called three days away.
    #[test]
    fn a_burst_after_a_slow_day_lasts_at_its_recent_pace_and_says_both() {
        // The tooth: the 24h pace alone (the board before this) read the same member as lasting days.
        // One week throughout: its quiet hours are the new week's own.
        let week: Vec<Point> = series(burst).into_iter().map(|p| (p.0, if p.0 < NOW - 9.35 * HOUR { 0.0 } else { p.1 }, Some(NOW + 158.0 * HOUR))).collect();
        let before = fold(&[member(week.clone())], NOW, &FoldCfg { recent: None, ..cfg() }, None, &Value::Null, &[], json!({}));
        let old = lasts(&before);
        assert!(old.contains("at its 24h pace") && hours(&old) > 48.0, "the 24h pace lags the burst: {old}");
        let fig = fold(&[member(week)], NOW, &cfg(), None, &Value::Null, &[], json!({}));
        let said = lasts(&fig);
        assert!(said.contains("at its 2h pace") && said.contains("24h pace"), "the recent pace and the 24h beside it: {said}");
        assert!(hours(&said) < 12.0, "76% at ~6.9%/h lasts about 11 h, not 3 days: {said}");
        assert_eq!(fig["dry"]["window"], "2h", "the pool's dry walk reads the same pace: {}", fig["dry"]);
        let line = crate::rooms::fold_text(&fig, NOW);
        assert!(line.contains("at the 2h pace") && line.contains("its 24h pace"), "{line}");
    }

    // Dec 28: an early weekly refill, then four ticks and two quiet hours. The short
    // wall stops a sibling taking seats, not its past spend counting toward demand.
    #[test]
    fn weekly_refill_replaces_only_the_old_members_projection() {
        let old = NOW + 135.0 * HOUR;
        let next = NOW + 161.0 * HOUR;
        let big = member(vec![(NOW - 24.0 * HOUR, 4.54, Some(old)), (NOW - 7.5 * HOUR, 29.0, Some(old)),
            (NOW - 7.0 * HOUR, 0.0, Some(next)), (NOW - 6.0 * HOUR, 1.0, Some(next)),
            (NOW - 5.0 * HOUR, 2.0, Some(next)), (NOW - 4.0 * HOUR, 3.0, Some(next)),
            (NOW - 3.0 * HOUR, 4.0, Some(next)), (NOW - 2.0 * HOUR, 4.0, Some(next)), (NOW, 4.0, Some(next))]);
        let small = Account { key: "b".into(), label: "b".into(), size: Some(0.1), takeable: json!(false),
            ..member(vec![(NOW - 24.0 * HOUR, 0.0, Some(old)), (NOW - 2.0 * HOUR, 24.0, Some(old)), (NOW, 24.0, Some(old))]) };
        let config = FoldCfg { tol_s: super::super::RESET_TOLERANCE_S, drop_pct: super::super::RESET_DROP_PCT, ..cfg() };
        let run = |a| fold(&[a, small.clone()], NOW, &config, None, &Value::Null, &[], json!({}));
        let fig = run(big.clone());
        // The refilled member counts its four points over the seven hours since; the sibling its whole day.
        assert_eq!(fig["accounts"][0]["pace"][2]["spent"], 4.0);
        assert_eq!(fig["pace"][2]["pct_per_h"], 0.671, "4/7 + 2.4/24: {}", fig["pace"]);
        // Two quiet hours since read as any lull does.
        assert_eq!((fig["dry"]["window"].as_str(), fig["dry"]["pct_per_h"].as_f64()), (Some("2h"), Some(0.0)));
        let mut scheduled = big.clone();
        for p in &mut scheduled.series[..2] { p.2 = Some(NOW - 7.0 * HOUR); }
        assert_eq!(run(scheduled)["pace"][2]["pct_per_h"], 0.671);
        let mut burst = big.clone();
        burst.series.last_mut().unwrap().1 = 14.0;
        assert_eq!(run(burst)["dry"]["pct_per_h"], 5.0);
        // Filled a second time, just now: that member is unread again, the sibling's hours still count, as a floor.
        let mut twice = big.clone();
        twice.series.insert(twice.series.len() - 1, (NOW - 14.0, 96.0, Some(next)));
        let again = run(twice.clone());
        assert_eq!((again["dry"]["pct_per_h"].as_f64(), again["dry"]["floor"].as_bool()), (Some(0.1), Some(true)), "{}", again["dry"]);
        // Beside a sibling that drew nothing, no pace is read: nothing is known of the new week.
        let mut idle = small.clone();
        idle.series[1].1 = 0.0;
        idle.series[2].1 = 0.0;
        let unread = fold(&[twice, idle], NOW, &config, None, &Value::Null, &[], json!({}));
        assert_eq!((unread["dry"]["known"].as_bool(), unread["dry"]["why"].as_str()), (Some(false), Some(UNREAD_SINCE_REFILL)), "{}", unread["dry"]);
        // A dip of the meter's rounding is no refill.
        let mut dip = big;
        dip.series.insert(dip.series.len() - 1, (NOW - 14.0, 3.0, Some(next)));
        assert_eq!(run(dip)["pace"][2]["pct_per_h"], 0.671);
        // Nothing read at all is nothing, not a refill.
        assert_eq!(run(member(vec![]))["accounts"][0]["state"], "unread");
    }

    #[test]
    fn a_steady_day_keeps_its_24h_pace_and_says_nothing_more() {
        // 1 point an hour all along, across the reset: the 2h pace is the 24h pace.
        let fig = fold(&[member(series_of(|h| 95.0 - (h - 9.35), |h| 9.35 - h))], NOW, &cfg(), None, &Value::Null, &[], json!({}));
        let said = lasts(&fig);
        assert!(said.contains("at its 24h pace (") && !said.contains("2h"), "{said}");
        assert_eq!(fig["dry"]["window"], "24h");
    }

    #[test]
    fn too_few_recent_readings_keep_the_24h_pace_and_say_why() {
        // Last read 2.5 h ago (fresh by this fold's bound): no reading inside the 2h window.
        let mut pts = series(burst);
        pts.retain(|p| p.0 <= NOW - 2.5 * HOUR);
        let fig = fold(&[member(pts)], NOW, &FoldCfg { fresh_s: 86_400.0, ..cfg() }, None, &Value::Null, &[], json!({}));
        let said = lasts(&fig);
        assert!(said.contains("at its 24h pace") && said.contains("its 2h pace unread: no reading inside the window"), "{said}");
    }

    #[test]
    fn a_busy_morning_that_outlasts_a_day_is_dated_by_the_24h_pace() {
        // 56% left, refill in 63 h, 0.29/h over 24 h, 0.99/h over the last 2 h: at 0.99 it lasts 56.6 h, past one dry_window.
        let used = |h: f64| if h <= 2.0 { 44.0 - 0.99 * h } else { 42.02 - (h - 2.0) * (4.98 / 22.0) };
        let pts = (0..=120).rev().map(|i| { let h = i as f64 * 0.25; (NOW - h * HOUR, used(h), Some(NOW + 63.0 * HOUR)) }).collect();
        let fig = fold(&[member(pts)], NOW, &cfg(), None, &Value::Null, &[], json!({}));
        assert_eq!(fig["dry"]["window"], "24h", "{}", fig["dry"]);
        assert!(fig["dry"]["at"].is_null(), "no dry point before the refill: {}", fig["dry"]);
        let said = lasts(&fig);
        assert!(said.starts_with("lasts past its reset at its 24h pace (0.29%/h") && said.contains("its 2h pace 0.99%/h"), "{said}");
        let line = crate::rooms::fold_text(&fig, NOW);
        assert!(line.contains("at the 24h pace (its 2h pace 0.99%/h)"), "{line}");
    }

    #[test]
    fn a_lull_after_a_busy_day_lasts_at_its_recent_pace() {
        // 2 points an hour until 2.5 h ago, still since.
        let fig = fold(&[member(series(|h| 2.0 * (9.35 - h.max(2.5))))], NOW, &cfg(), None, &Value::Null, &[], json!({}));
        let said = lasts(&fig);
        assert!(said.contains("at its 2h pace (0.00%/h"), "{said}");
    }
}
