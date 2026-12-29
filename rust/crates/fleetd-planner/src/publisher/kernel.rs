
use super::{n, obj, round, text, Cfg};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const HOUR: f64 = 3600.0;
pub const SHARED: &str = "shared";
pub const DETAIL: &str = "detail";
pub const UNKNOWN: &str = "UNKNOWN";
pub const RATE_BASIS: &str = "pool spend over the last {}";
const WALLED: &str = "walled";
const ZERO: &str = "zero";
const AGED: &str = "aged";
const REFILLED: &str = "refilled";

pub type Row = (Value, Value);

pub fn label_hours(kind: &Value) -> Option<f64> {
    let t = kind.as_str()?.trim();
    if t == "free-limit" {
        return Some(1.0);
    }
    if !t.is_ascii() {
        return None;
    }
    let (digits, unit) = t.split_at(t.len().checked_sub(1)?);
    let scale = match unit { "h" => 3600.0, "d" => 86400.0, "m" => 60.0, "w" => 604_800.0, _ => return None };
    let count: u64 = digits.parse().ok().filter(|_| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))?;
    (count > 0).then(|| count as f64 * scale / HOUR)
}

/// One quota window; a proved banked refill is supply, not measured burn.
/// The words for a member whose record carries no reason: its reader's fault, never a finding.
pub(crate) const NO_REASON: &str = "no reason recorded by its reader";

pub fn window(kind: &Value, used: Option<f64>, reset: Option<f64>, rate: Option<f64>, why: Option<String>) -> Value {
    json!({"kind": kind, "used_pct": used, "reset_at": reset, "pct_per_h": rate, "why": why, "banked": null})
}

pub fn same_reset(cfg: &Cfg, a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => (a - b).abs() <= cfg.reset_tolerance_s,
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// Readings since the last reset or restart.
pub fn segment(cfg: &Cfg, points: &[(f64, f64, Option<f64>)]) -> Vec<(f64, f64, Option<f64>)> {
    let mut out: Vec<(f64, f64, Option<f64>)> = Vec::new();
    for p in points {
        if let Some(last) = out.last() {
            let moved = p.2.is_some() && last.2.is_some() && !same_reset(cfg, p.2, last.2);
            if moved || p.1 < last.1 - cfg.reset_drop_pct {
                out.clear();
            }
        }
        out.push(*p);
    }
    out
}

pub fn window_of(m: &Value, hours: f64) -> Option<&Value> {
    m["windows"].as_array()?.iter().find(|w| label_hours(&w["kind"]) == Some(hours))
}

/// The window an account's own pool is judged on when no member has the family's: the single window the vendor names
/// (a free plan's 30 days), when every member names that same sole window. A shared pool sums one window only, and a
/// vendor naming two or more windows without the family's is never guessed from `windows[0]`.
pub fn named_window(scope: &str, members: &[Value], family_h: f64) -> Option<f64> {
    if scope == SHARED || members.iter().any(|m| window_of(m, family_h).is_some()) {
        return None;
    }
    let mut named = members.iter().map(|m| {
        let ws = m["windows"].as_array().filter(|ws| ws.len() == 1)?;
        label_hours(&ws[0]["kind"])
    });
    let first = named.next()??;
    named.all(|h| h == Some(first)).then_some(first)
}

fn state(m: &Value) -> &str {
    m["effective_plan"]["state"].as_str().unwrap_or_default()
}

pub fn sizes(members: &[Value], weights: &BTreeMap<String, f64>) -> (BTreeMap<String, f64>, Option<String>) {
    let (out, refused, _) = sized(members, weights);
    (out, refused)
}

/// `sizes` and the keys whose size is ESTIMATED.
pub fn sized(members: &[Value], weights: &BTreeMap<String, f64>) -> (BTreeMap<String, f64>, Option<String>, Vec<String>) {
    let plan = |m: &Value| m["plan"].as_str().filter(|p| !p.is_empty()).map(str::to_lowercase);
    let named: BTreeSet<String> = members.iter().filter_map(plan).collect();
    let mixed = named.len() > 1;
    let top = weights.values().cloned().fold(f64::NAN, f64::max);
    let (mut out, mut pending) = (BTreeMap::new(), Vec::new());
    for m in members {
        let (p, st) = (plan(m), state(m));
        let mut size = n(&m["capacity_weight"]);
        if (mixed || p.is_none() && !named.is_empty()) && st == "baseline" && !crate::codexbudget::own_weight(m) {
            size = None;
        }
        if size.is_none() && (st == "active" || p.is_none() && !named.is_empty()) {
            continue;
        }
        let size = size.or_else(|| match (mixed, p.as_ref().and_then(|p| weights.get(p))) {
            (true, Some(w)) => Some(w / top),
            (true, None) => None,
            (false, _) => Some(1.0),
        });
        match size.filter(|s| *s > 0.0) {
            Some(s) => { out.insert(text(&m["key"]), s); }
            None if size.is_none() && p.is_some() => pending.push(text(&m["key"])),
            None => {}
        }
    }
    let mut measured: Vec<f64> = members.iter().filter(|m| crate::codexbudget::own_weight(m))
        .filter_map(|m| out.get(&key(m)).copied()).collect();
    measured.sort_by(f64::total_cmp);
    let median = match measured.len() {
        0 => None,
        k if k % 2 == 1 => Some(measured[k / 2]),
        k => Some((measured[k / 2 - 1] + measured[k / 2]) / 2.0),
    };
    let estimated = match median {
        Some(m) => { for k in &pending { out.insert(k.clone(), m); } pending }
        None => Vec::new(),
    };
    if out.is_empty() {
        let why = if members.iter().any(|m| state(m) == "active") {
            "effective member capacity weight UNKNOWN"
        } else {
            "mixed plan sizes unproven; declare every size or bind effective member weights"
        };
        return (out, Some(why.into()), estimated);
    }
    (out, None, estimated)
}

pub fn unsized_why(m: &Value) -> String {
    if let Some(why) = m["size_why"].as_str().filter(|w| !w.is_empty()) {
        return why.into();
    }
    if state(m) == "active" {
        return "effective member capacity weight UNKNOWN".into();
    }
    format!("size unproven: plan {} has no declared or measured size beside the pool's other plans",
            m["plan"].as_str().filter(|p| !p.is_empty()).unwrap_or("UNKNOWN"))
}

fn room(w: &Value) -> f64 {
    if w["banked"].is_null() || w["banked"] == false { (100.0 - n(&w["used_pct"]).unwrap_or(0.0)).max(0.0) } else { 100.0 }
}

fn key(m: &Value) -> String {
    text(&m["key"])
}

pub(crate) fn drain_order(cfg: &Cfg, rows: &[Row], sizes: &BTreeMap<String, f64>) -> Vec<Row> {
    let reset = |r: &Row| (n(&r.1["reset_at"]).is_none(), n(&r.1["reset_at"]).unwrap_or(0.0), text(&r.0["label"]));
    let mut keys = rows.to_vec();
    if cfg.drain_order == "most_headroom" {
        keys.sort_by(|a, b| {
            let (ha, hb) = (-sizes[&key(&a.0)] * room(&a.1), -sizes[&key(&b.0)] * room(&b.1));
            ha.total_cmp(&hb).then_with(|| cmp3(&reset(a), &reset(b)))
        });
    } else {
        keys.sort_by(|a, b| cmp3(&reset(a), &reset(b)));
    }
    let mut pinned: Vec<Row> = Vec::new();
    for want in &cfg.drain_pin {
        for r in &keys {
            if !pinned.iter().any(|p| key(&p.0) == key(&r.0)) && (key(&r.0) == *want || text(&r.0["label"]) == *want) {
                pinned.push(r.clone());
            }
        }
    }
    let rest: Vec<Row> = keys.into_iter().filter(|r| !pinned.iter().any(|p| key(&p.0) == key(&r.0))).collect();
    pinned.into_iter().chain(rest).collect()
}

fn cmp3(a: &(bool, f64, String), b: &(bool, f64, String)) -> std::cmp::Ordering {
    a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then_with(|| a.2.cmp(&b.2))
}

fn confidence(m: &Value) -> Option<f64> {
    n(&m["effective_plan"]["confidence_until"])
}

fn runout(rows: &[Row], sizes: &BTreeMap<String, f64>, rate: f64, now: f64, until: f64, reserve: f64) -> Option<f64> {
    let mut room_of: BTreeMap<String, f64> = rows.iter()
        .map(|(m, w)| (key(m), sizes[&key(m)] * room(w) + n(&m["credit_pct"]).unwrap_or(0.0))).collect();
    let (mut events, mut deadlines) = (Vec::new(), BTreeMap::new());
    for (m, w) in rows {
        let (end, reset) = (confidence(m), n(&w["reset_at"]));
        let deadline = [reset, end, Some(until)].into_iter().flatten().fold(f64::INFINITY, f64::min);
        deadlines.insert(key(m), deadline);
        if let Some(r) = reset.filter(|r| now < *r && *r <= until) {
            events.push((r, key(m), end.is_none_or(|e| r < e)));
        }
        if let Some(e) = end.filter(|e| now < *e && *e <= until) {
            events.push((e, key(m), false));
        }
    }
    let mut times: Vec<f64> = events.iter().map(|e| e.0).chain([until]).collect();
    times.sort_by(f64::total_cmp);
    times.dedup();
    let mut at = now;
    for t in times {
        let mut need = rate * (t - at) / HOUR;
        let available = (room_of.values().sum::<f64>() - reserve).max(0.0);
        if rate > 0.0 && need > available {
            return Some(at + available / rate * HOUR);
        }
        let mut order: Vec<String> = room_of.keys().cloned().collect();
        order.sort_by(|a, b| deadlines[a].total_cmp(&deadlines[b]).then_with(|| a.cmp(b)));
        for k in order {
            let take = need.min(room_of[&k]);
            *room_of.get_mut(&k).unwrap() -= take;
            need -= take;
        }
        for (when, k, refill) in &events {
            if *when == t {
                room_of.insert(k.clone(), if *refill { 100.0 * sizes[k] } else { 0.0 });
                deadlines.insert(k.clone(), until);
            }
        }
        at = t;
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn forecast(rows: &[Row], sizes: &BTreeMap<String, f64>, rate: Option<f64>, now: f64, hours: f64, reserve: f64,
                credit: f64, why: Option<String>, first: Option<&str>, stranded: &[Value], gaps: &[String]) -> Value {
    let reset_of = |w: &Value| n(&w["reset_at"]).filter(|r| *r > now);
    let (mut seen, mut duplicates, mut ordered) = (BTreeSet::new(), Vec::new(), Vec::new());
    for r in rows {
        if !seen.insert(key(&r.0)) {
            duplicates.push(r.0["label"].clone());
            continue;
        }
        ordered.push(r.clone());
    }
    ordered.sort_by(|a, b| {
        let (x, y) = (reset_of(&a.1), reset_of(&b.1));
        x.is_none().cmp(&y.is_none()).then(x.unwrap_or(0.0).total_cmp(&y.unwrap_or(0.0)))
            .then_with(|| text(&a.0["label"]).cmp(&text(&b.0["label"])))
    });
    let mut accounts: Vec<Value> = ordered.iter().map(|(m, w)| {
        let used = if w["banked"].is_null() { w["used_pct"].clone() } else { json!(0.0) };
        json!({"label": m["label"], "used_pct": used, "reset_at": reset_of(w), "strand_pct": null,
               "size": round(sizes[&key(m)], 4)})
    }).collect();
    let steps: Vec<Value> = accounts.iter().filter(|a| a["reset_at"].is_number())
        .map(|a| json!({"at": a["reset_at"], "label": a["label"], "add_pct": round(100.0 * n(&a["size"]).unwrap_or(0.0), 2)}))
        .collect();
    let last = steps.iter().filter_map(|s| n(&s["at"])).reduce(f64::max);
    let mut why = why;
    if last.is_some_and(|l| ordered.iter().any(|(m, _)| confidence(m).is_some_and(|e| e <= l))) {
        why = why.or(Some("planning authority ends before the reset walk completes".into()));
    }
    if !gaps.is_empty() {
        why = why.or(Some(format!("unobserved: {}", gaps.join(", "))));
    }
    let mut out = json!({"accounts": [], "steps": steps, "strand_total_pct": null, "dry": "unknown", "dry_at": null,
        "dry_until": null, "dry_label": null, "through": last, "break_even_pct_per_h": null, "reserve_breach_at": null,
        "mode": if first.is_some() { "serial" } else { "pooled" }, "stranded": stranded, "gaps": gaps,
        "duplicates": duplicates, "known": rate.is_some() && why.is_none() && gaps.is_empty()});
    let Some(rate) = rate.filter(|_| why.is_none()) else {
        out["accounts"] = json!(accounts);
        out["known"] = json!(false);
        out["why"] = json!(why);
        return out;
    };
    let size: BTreeMap<String, f64> = ordered.iter().map(|(m, _)| (key(m), sizes[&key(m)])).collect();
    let label: BTreeMap<String, String> = ordered.iter().map(|(m, _)| (key(m), text(&m["label"]))).collect();
    let room0: BTreeMap<String, f64> = ordered.iter().map(|(m, w)| (key(m), size[&key(m)] * room(w))).collect();
    let deadline0: BTreeMap<String, f64> =
        ordered.iter().map(|(m, w)| (key(m), reset_of(w).unwrap_or(f64::INFINITY))).collect();
    // A row under somebody's word (publisher/holds.rs): drawn by nobody before its `from`, and after every other account
    // until its `last_until`. A row naming neither is drawn by its reset alone.
    let ruled: BTreeMap<String, (f64, f64)> = ordered.iter()
        .map(|(m, _)| (key(m), (n(&m["from"]).unwrap_or(0.0), n(&m["last_until"]).unwrap_or(0.0)))).collect();
    let mut at_steps: Vec<f64> = steps.iter().filter_map(|s| n(&s["at"])).collect();
    at_steps.extend(ruled.values().flat_map(|r| [r.0, r.1]).filter(|t| *t > now && last.is_some_and(|l| *t < l)));
    at_steps.sort_by(f64::total_cmp);
    at_steps.dedup();
    let walk = |r: f64, full: bool| {
        let (mut room_of, mut deadline) = (room0.clone(), deadline0.clone());
        let (mut credit_left, mut at, mut total) = (credit.max(0.0), now, 0.0);
        let (mut dry, mut breach, mut strand) = (None::<(f64, f64, String)>, None::<f64>, BTreeMap::new());
        for &t in &at_steps {
            let mut need = r * (t - at) / HOUR;
            let left = room_of.iter().filter(|(k, _)| ruled[*k].0 <= at).fold(0.0, |sum, (_, v)| sum + v) + credit_left;
            if r > 0.0 && need > left && dry.is_none() {
                let mut names: Vec<&String> = room_of.keys().filter(|k| deadline[*k] == t).map(|k| &label[k]).collect();
                names.sort();
                dry = Some((at + left / r * HOUR, t, names.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
                if !full {
                    return (dry, breach, strand, total);
                }
            }
            if r > 0.0 && left - need < reserve && breach.is_none() {
                breach = Some(at + (left - reserve).max(0.0) / r * HOUR);
            }
            let mut order: Vec<String> = room_of.keys().filter(|k| ruled[*k].0 <= at).cloned().collect();
            order.sort_by(|a, b| (Some(a.as_str()) != first).cmp(&(Some(b.as_str()) != first))
                .then((at < ruled[a].1).cmp(&(at < ruled[b].1)))
                .then(deadline[a].total_cmp(&deadline[b])).then_with(|| a.cmp(b)));
            for k in order {
                let take = need.min(room_of[&k]);
                *room_of.get_mut(&k).unwrap() -= take;
                need -= take;
            }
            credit_left = (credit_left - need).max(0.0);
            for k in room_of.keys().cloned().collect::<Vec<_>>() {
                if deadline[&k] == t {
                    strand.insert(k.clone(), room_of[&k]);
                    total += room_of[&k];
                    room_of.insert(k.clone(), 100.0 * size[&k]);
                    deadline.insert(k, t + hours * HOUR);
                }
            }
            at = t;
        }
        (dry, breach, strand, total)
    };
    let (dry, breach, strand, total) = walk(rate, true);
    for (a, (m, _)) in accounts.iter_mut().zip(&ordered) {
        if let Some(left) = strand.get(&key(m)) {
            let s = size[&key(m)];
            a["strand_pct"] = json!(if s != 0.0 { round(left / s, 1) } else { 0.0 });
        }
    }
    out["accounts"] = json!(accounts);
    out["dry_at"] = json!(dry.as_ref().map(|d| d.0));
    out["dry_until"] = json!(dry.as_ref().map(|d| d.1));
    out["dry_label"] = json!(dry.as_ref().map(|d| d.2.clone()));
    out["reserve_breach_at"] = json!(breach);
    out["strand_total_pct"] = json!(round(total, 1));
    out["dry"] = json!(if dry.is_some() { "at" } else if last.is_some() { "none" } else { "unknown" });
    let Some(last) = last else {
        out["known"] = json!(false);
        out["why"] = json!(no_horizon(&ordered));
        return out;
    };
    let added: f64 = steps.iter().filter_map(|s| n(&s["add_pct"])).sum();
    let (mut lo, mut hi) = (0.0, (room0.values().sum::<f64>() + credit.max(0.0) + added) / ((last - now) / HOUR).max(1e-9));
    for _ in 0..48 {
        let mid = (lo + hi) / 2.0;
        if walk(mid, false).0.is_none() { lo = mid } else { hi = mid }
    }
    out["break_even_pct_per_h"] = json!(round(lo, 3));
    out["why"] = Value::Null;
    out
}

/// Why the reset walk has no horizon: no member's reading dates a reset. A member whose meter's catalog row dates
/// its reset by a rule, never a time (`reset_rule`: Devin's free limit, dated only by the refusal line), says that
/// its reading's `reset_at` is null and which rule would date it, in place of the bare unknown.
fn no_horizon(rows: &[Row]) -> String {
    let ruled: Vec<String> = rows.iter().filter_map(|(m, _)| m["reset_rule"].as_str().filter(|r| !r.is_empty())
        .map(|rule| format!("{} reads reset_at null, and its meter dates a reset only by its rule: {rule}", text(&m["label"]))))
        .collect();
    if ruled.is_empty() {
        return "no member's reset time read: the walk has no horizon".into();
    }
    format!("no member's reset time read ({}): the walk has no horizon", ruled.join("; "))
}

fn sustainable(cfg: &Cfg, rows: &[Row], sizes: &BTreeMap<String, f64>, now: f64, at: f64, reserve: f64) -> (f64, f64) {
    let (mut lo, mut hi) = (0.0, sizes.values().sum::<f64>() * 200.0 / ((at - now) / HOUR));
    for _ in 0..cfg.solve_iterations {
        let mid = (lo + hi) / 2.0;
        if runout(rows, sizes, mid, now, at, reserve).is_none() { lo = mid } else { hi = mid }
    }
    (lo, hi)
}

fn constraint_forecasts(members: &[Value], sizes: &BTreeMap<String, f64>, now: f64, through: f64, hours: f64) -> Vec<Value> {
    let windows = |m: &Value| m["windows"].as_array().cloned().unwrap_or_default();
    let mut kinds: Vec<String> = members.iter().flat_map(windows)
        .filter(|w| label_hours(&w["kind"]).is_some_and(|h| h != hours)).map(|w| text(&w["kind"])).collect();
    kinds.sort();
    kinds.dedup();
    let plans: BTreeSet<String> = members.iter().map(|m| m["plan"].as_str().unwrap_or_default().to_lowercase()).collect();
    let one_size = members.iter().map(|m| sizes[&key(m)].to_bits()).collect::<BTreeSet<_>>().len() == 1;
    let basis = if members.len() == 1 {
        Some("single-member scalar cancels")
    } else if plans.len() == 1 && !plans.contains("") && members.iter().all(|m| state(m) == "baseline") && one_size {
        Some("equal named-baseline members")
    } else {
        None
    };
    let unit: BTreeMap<String, f64> = members.iter().map(|m| (key(m), 1.0)).collect();
    kinds.iter().map(|kind| {
        let rows: Vec<(Value, Option<Value>)> = members.iter()
            .map(|m| (m.clone(), windows(m).into_iter().find(|w| w["kind"] == kind.as_str()))).collect();
        let resets: Vec<f64> = rows.iter().filter_map(|(_, w)| w.as_ref().and_then(|w| n(&w["reset_at"]))).filter(|r| *r > now).collect();
        let span = label_hours(&json!(kind)).unwrap_or(0.0) * HOUR;
        let end = through.min(now + span).min(resets.iter().cloned().reduce(f64::max).unwrap_or(through));
        let mut unknown: Vec<Value> = rows.iter().filter(|(_, w)| match w {
            None => true,
            Some(w) => !n(&w["used_pct"]).is_some_and(|u| (0.0..=100.0).contains(&u))
                || !n(&w["pct_per_h"]).is_some_and(|r| r >= 0.0)
                || (w["unopened"] != true && !n(&w["reset_at"]).is_some_and(|r| r > now)),
        }).map(|(m, _)| m["label"].clone()).collect();
        if basis.is_none() {
            unknown = members.iter().map(|m| m["label"].clone()).collect();
        }
        let rate = unknown.is_empty().then(|| rows.iter().filter_map(|(_, w)| w.as_ref().and_then(|w| n(&w["pct_per_h"]))).sum::<f64>());
        let pairs: Vec<Row> = rows.iter().filter_map(|(m, w)| w.clone().map(|w| {
            let mut m = m.clone();
            m["credit_pct"] = json!(0.0);
            (m, w)
        })).collect();
        json!({"kind": kind, "unknown": unknown, "actual_pct_per_h": rate, "capacity_basis": basis,
               "next_reset_at": resets.iter().cloned().reduce(f64::min),
               "runout_at": rate.and_then(|r| runout(&pairs, &unit, r, now, end, 0.0)), "known_through": end})
    }).collect()
}

fn member_evidence_until(cfg: &Cfg, m: &Value, hours: f64, now: f64) -> Value {
    let Some(end) = n(&m["evidence_until"]) else { return m["evidence_until"].clone() };
    let hold = window_of(m, hours).and_then(|w| {
        let (used, reset) = (n(&w["used_pct"])?, n(&w["reset_at"])?);
        (used >= 100.0 && reset > now && cfg.wall_evidence_until_reset).then_some(reset)
    });
    json!(hold.map_or(end, |h| end.max(h)))
}

fn aged_reading(w: &Value, at: Option<f64>, now: f64, refilled: Option<f64>) -> Option<Value> {
    let (used, reset) = (n(&w["used_pct"]), n(&w["reset_at"]));
    let at = at.filter(|a| *a <= now)?;
    let age = (now - at).max(0.0);
    if refilled.is_some_and(|r| r <= now) || reset.is_some_and(|r| r <= now) {
        let at_reset = refilled.filter(|r| *r <= now).or(reset);
        return Some(json!({"state": REFILLED, "used_floor_pct": null, "reset_at": at_reset, "observed_at": at, "age_s": age}));
    }
    Some(json!({"state": AGED, "used_floor_pct": used?, "reset_at": reset, "observed_at": at, "age_s": age}))
}

fn fresh_of(m: &Value, now: f64) -> bool {
    m.get("evidence_until").is_none() || n(&m["evidence_until"]).is_some_and(|u| now < u)
}

fn account_details(members: &[Value], hours: f64, now: f64) -> Vec<Value> {
    members.iter().map(|m| {
        let null = Value::Null;
        let w = window_of(m, hours).unwrap_or(&null);
        let issue = &m["quota_read_issue"];
        let fresh = fresh_of(m, now);
        let pick = |v: &Value| if fresh { v.clone() } else { Value::Null };
        let reset_at = |w: &Value| if issue.is_null() { n(&w["reset_at"]) } else { None };
        let observed = n(&m["observed_at"]);
        let aged = if !issue.is_null() {
            // Keep the recorded reading for display, without inferring a refill even if its reset passed.
            observed.filter(|at| *at <= now).zip(n(&w["used_pct"])).map(|(at, used)| json!({
                "state": "last_good", "used_pct": used, "reset_at": n(&w["reset_at"]), "observed_at": at, "age_s": now - at}))
        } else if fresh { None } else { aged_reading(w, observed, now, n(&m["refilled_at"])) };
        let meters: Vec<Value> = m["windows"].as_array().into_iter().flatten().filter(|x| x.is_object()).map(|x| json!({
            "kind": x["kind"], "used_pct": pick(&json!(n(&x["used_pct"]))), "reset_at": reset_at(x),
            "pct_per_h": pick(&json!(n(&x["pct_per_h"]))), "why": x["why"], "primary": label_hours(&x["kind"]) == Some(hours)})).collect();
        let mut detail = json!({"label": m["label"], "member_key": m["key"], "weekly_used_pct": pick(&json!(n(&w["used_pct"]))), "aged": aged,
               "reset_at": reset_at(w), "burn_pct_h": pick(&json!(n(&w["pct_per_h"]))), "takeable": pick(&m["usable"]),
               "why": if m["unusable_why"].is_string() { m["unusable_why"].clone() } else if fresh { Value::Null }
                      else { json!("account evidence stale; refresh usage in the pane host") },
               "observed_at": n(&m["observed_at"]), "evidence_until": n(&m["evidence_until"]),
               "source": m["source"].as_str().unwrap_or("resident quota history"), "current": m["current"] == true,
               "switch_eligible": pick(&m["switch_eligible"]),
               "switch_why": if fresh { m["switch_why"].clone() } else { json!("quota-only: routing candidate evidence stale") },
               "meters": meters});
        if !issue.is_null() { detail["quota_read_issue"] = issue.clone(); }
        detail
    }).collect()
}

fn wall_only(why: &Value, used: &Value) -> bool {
    let t = why.as_str().unwrap_or_default();
    t.starts_with("weekly_all") || t.starts_with("walled") || t.is_empty() && n(used).unwrap_or(0.0) >= 100.0
}

fn takeability(m: &Value, seen: &Value) -> (Value, Value, &'static str) {
    if m["usable"].is_boolean() {
        return (m["usable"].clone(), m["unusable_why"].clone(), "read now");
    }
    if m["last_usable"].is_boolean() {
        return (m["last_usable"].clone(), m["last_unusable_why"].clone(), "its last read");
    }
    if seen["usable"].is_boolean() {
        return (seen["usable"].clone(), seen["why"].clone(), "carried from an earlier pass");
    }
    (Value::Null, Value::Null, "read now")
}

fn assumed_member(cfg: &Cfg, m: &Value, w: &Value, now: f64, seen: &Value) -> Result<(Value, Value, Value), String> {
    let base = format!("reading aged ({})", w["why"].as_str().unwrap_or("no live window"));
    if !cfg.assume_stale || m["assumable"] != true {
        return Err(base);
    }
    let Some(aged) = aged_reading(w, n(&m["observed_at"]), now, n(&m["refilled_at"])) else { return Err(base) };
    let age_s = n(&aged["age_s"]).unwrap_or(0.0);
    let age = format!("read {} ago", crate::modes::hours(age_s / HOUR));
    if aged["state"] == REFILLED {
        return Err(format!("{base}; its reset passed and it is unread since ({age}): UNKNOWN until it is read again"));
    }
    if age_s > cfg.assume_stale_max_age_s {
        return Err(format!("{base}; {age}, older than evenpace.assume_stale_max_age_s ({}): not assumed",
                           crate::modes::hours(cfg.assume_stale_max_age_s / HOUR)));
    }
    let observed = n(&aged["observed_at"]).unwrap_or(0.0);
    if m["current"] == true || m["drawn"] == true || n(&seen["current_at"]).is_some_and(|s| s >= observed) {
        return Err(format!("{base}; drawn since its reading, unread ({age}): UNKNOWN"));
    }
    let (usable, why, source) = takeability(m, seen);
    let walled = usable == false && wall_only(&why, &w["used_pct"]);
    let ahead = n(&aged["reset_at"]).is_some_and(|r| r > now);
    let owner = m["source"].as_str().unwrap_or_default().starts_with("owner-observed") && usable == true && ahead;
    if !(walled && ahead) && !owner {
        return Err(format!("{base}; {age}, a level not read since: UNKNOWN until it is read again"));
    }
    let kind = if walled { WALLED } else { AGED };
    let used = if walled { json!(100.0) } else { aged["used_floor_pct"].clone() };
    let label = if walled { "assumed: walled until its recorded reset" } else { "assumed: the owner's reading, a floor at its instant" };
    let mut primary = w.clone();
    for (k, v) in [("used_pct", used.clone()), ("reset_at", aged["reset_at"].clone()), ("pct_per_h", json!(0.0)),
                   ("why", json!(label)), ("banked", Value::Null), ("assumed", json!(kind))] {
        primary[k] = v;
    }
    let mut member = m.clone();
    member["windows"] = json!(m["windows"].as_array().into_iter().flatten().map(|x| if x == w { primary.clone() } else {
        let mut x = x.clone();
        x["pct_per_h"] = json!(0.0);
        x
    }).collect::<Vec<_>>());
    member["usable"] = json!(!walled);
    member["unusable_why"] = if walled { json!(label) } else { Value::Null };
    member["assumed"] = json!(kind);
    let record = json!({"label": m["label"], "key": m["key"], "kind": kind, "rests_on": observed, "observed_at": observed,
        "age_s": age_s, "used_pct": used, "reset_at": aged["reset_at"], "takeable": !walled, "takeable_from": source,
        "walled_before": walled, "why": label});
    Ok((member, primary, record))
}

fn lifted(cfg: &Cfg, m: &Value, w: &Value, now: f64, seen: &Value) -> Option<Value> {
    if !cfg.assume_stale || m["assumable"] != true {
        return None;
    }
    let aged = aged_reading(w, n(&m["observed_at"]), now, n(&m["refilled_at"])).filter(|a| a["state"] == REFILLED)?;
    let (usable, why, _) = takeability(m, seen);
    if usable != true && !(usable == false && wall_only(&why, &w["used_pct"])) {
        return None;
    }
    let reset = n(&aged["reset_at"]).unwrap_or(0.0);
    Some(json!({"label": m["label"], "key": m["key"], "reset_at": aged["reset_at"], "observed_at": aged["observed_at"],
                "age_s": aged["age_s"], "why": format!("wall lifted at its reset {}: available; level UNKNOWN until it is read \
                again (read {} ago)", super::epoch_ts(reset), crate::modes::hours(n(&aged["age_s"]).unwrap_or(0.0) / HOUR))}))
}

fn carries_base(members: &[Value], hours: f64, now: f64) -> bool {
    members.iter().any(|m| window_of(m, hours).is_some_and(|w| w["aged"] != true
        && n(&w["used_pct"]).is_some_and(|u| (0.0..=100.0).contains(&u))
        && n(&w["reset_at"]).is_none_or(|r| r > now) && m["usable"] == true))
}

fn member_seen(members: &[Value], seen: &Map<String, Value>, assumed: &[Value], now: f64) -> Map<String, Value> {
    let guessed: BTreeSet<String> = assumed.iter().map(|a| text(&a["key"])).collect();
    let mut out = Map::new();
    for m in members {
        let old = seen.get(&key(m)).and_then(Value::as_object).cloned().unwrap_or_default();
        let mut rec: Map<String, Value> = old.into_iter().filter(|(k, _)| ["current_at", "usable", "why", "at"].contains(&k.as_str())).collect();
        if m["current"] == true {
            rec.insert("current_at".into(), json!(now));
        }
        let fresh = m.get("evidence_until").is_none() || n(&m["evidence_until"]).is_some_and(|u| u > now);
        if fresh && !guessed.contains(&key(m)) && m["usable"].is_boolean() {
            rec.insert("usable".into(), m["usable"].clone());
            rec.insert("why".into(), m["unusable_why"].clone());
            rec.insert("at".into(), json!(now));
        }
        if !rec.is_empty() {
            out.insert(key(m), Value::Object(rec));
        }
    }
    out
}


fn undrawn(members: &[Value], rows: &[Row], takeable: &[Row], sizes: &BTreeMap<String, f64>, out: &Value) -> Vec<Value> {
    let drawn: BTreeSet<String> = out["draw"].as_array().into_iter().flatten().map(|d| text(&d["label"])).collect();
    let mut unread: BTreeMap<String, Value> = BTreeMap::new();
    for u in out["unread"].as_array().into_iter().flatten() {
        unread.entry(text(&u["label"])).or_insert(u["why"].clone());
    }
    members.iter().filter(|m| !drawn.contains(&text(&m["label"]))).map(|m| {
        let w = rows.iter().find(|r| key(&r.0) == key(m)).map(|r| r.1.clone()).unwrap_or(Value::Null);
        let (used, reset) = (n(&w["used_pct"]), n(&w["reset_at"]));
        let (share, why) = if takeable.iter().any(|r| key(&r.0) == key(m)) {
            let why = if !w["banked"].is_null() { "banked reset: a whole week of room, no reset clock yet" }
                      else if reset.is_none() { "no reset time read" }
                      else { "its reset has passed; the next reading starts its new week" };
            (json!(round(sizes[&key(m)] * room(&w), 2)), json!(why))
        } else if used.is_none() {
            let why = unread.get(&text(&m["label"])).cloned().filter(|v| !v.is_null()).unwrap_or_else(|| if w.is_null() {
                json!(format!("no {}h window read", out["window_h"]))
            } else {
                json!("quota level unread")
            });
            (Value::Null, why)
        } else {
            let why = if m["unusable_why"].is_string() { m["unusable_why"].clone() }
                else if m["usable"].is_null() { json!("takeability UNKNOWN") }
                else if used.unwrap_or(0.0) >= 100.0 { json!("walled until its reset") } else { json!(NO_REASON) };
            (Value::Null, why)
        };
        json!({"label": m["label"], "why": why, "pool_pct": share})
    }).collect()
}

fn scheduled_refill(m: &Value, w: &Value, now: f64) -> bool {
    let walled = m["assumed"] == WALLED;
    let policy = &m["effective_plan"];
    (policy["confidence_until"].is_null() || n(&policy["confidence_until"]).is_some_and(|e| e > now))
        && (m["refill_eligible"] == true || walled) && m["usable"] == false && m["authority"] == true
        && m["selected"] == true && matches!(policy["state"].as_str(), Some("baseline" | "active"))
        && n(&w["used_pct"]) == Some(100.0) && n(&w["reset_at"]).is_some_and(|r| r > now)
        && (walled || n(&m["evidence_until"]).is_some_and(|e| e > now))
}

/// The weekly resets the pool's own auto-reset will spend, counted as promised room without a
/// `capacity.promised_resets` row: a selected pooled codex account holding an earned reset credit
/// (`credits_held`, the vendor's available count) whose natural weekly reset is further than
/// `codex.autoreset.min_days_left` away, counted only while `codex.autoreset.enabled`. The pass
/// spends at most one credit a pass and only on an empty week, so this is contingent supply like a
/// promise, never measured quota; once the credit is spent the next reading drops the count by itself.
/// By holder (member key -> credits): the modes size each credit by its holder's share of the pool's
/// largest week (modes.rs earned_resets), so a small team account's credit is never a whole week.
const AUTORESET_MIN_DAYS_LEFT: f64 = 3.0;

fn earned_weekly_resets(cfg: &Cfg, family: &str, members: &[Value], hours: f64, now: f64) -> BTreeMap<String, i64> {
    if family != "codex" || !cfg.settings.flag("codex.autoreset.enabled") {
        return BTreeMap::new();
    }
    let floor_s = AUTORESET_MIN_DAYS_LEFT * 86400.0;
    members.iter()
        .filter(|m| m["selected"] == true
            && n(&m["credits"]["reset credits"]).unwrap_or(0.0) > 0.0
            && window_of(m, hours).and_then(|w| n(&w["reset_at"])).is_some_and(|r| r > now + floor_s))
        .map(|m| (key(m), n(&m["credits"]["reset credits"]).unwrap_or(0.0).round() as i64))
        .filter(|(_, c)| *c > 0)
        .fold(BTreeMap::new(), |mut by, (k, c)| {
            *by.entry(k).or_insert(0) += c;
            by
        })
}

fn limit_resets(cfg: &Cfg, family: &str, members: &[Value], now: f64, owner: Option<&Value>, scope: &str) -> Value {
    let (mut accounts, mut totals) = (Vec::new(), Map::new());
    let usable: Vec<&Value> = members.iter().filter(|m| m["usable"] == true).collect();
    let excluded: BTreeSet<String> = if scope == SHARED {
        cfg.settings.words("switchrule.excluded_homes").iter()
            .map(|e| super::measured_key(e.split('#').next().unwrap_or_default())).collect()
    } else { BTreeSet::new() };
    let holders: Vec<&Value> = members.iter()
        .filter(|m| m["usable"] == true || (m["usable"] == false && (m["assumed"] == WALLED || wall_only(&m["unusable_why"], &Value::Null))))
        .filter(|m| !excluded.contains(&key(m)))
        .collect();
    for (kind, field) in [("weekly", "count"), ("fable", "fable_count")] {
        let mut readings = Vec::new();
        for m in &holders {
            let rec = &m["limit_resets"];
            let (count, at) = (rec[field].as_i64().filter(|c| *c >= 0 && rec[field].is_u64()), n(&rec["observed_at"]));
            match (rec["basis"] == "provider", count, at) {
                (true, Some(c), Some(at)) if (0.0..=cfg.max_age_s).contains(&(now - at)) => readings.push(json!({
                    "key": m["key"], "kind": kind, "count": c, "basis": "provider", "valid_until": at + cfg.max_age_s})),
                _ => {
                    if let Some(d) = cfg.banked_resets.get(&format!("{family}:{}:{kind}", key(m))).filter(|d| now < d.1) {
                        readings.push(json!({"count": d.0, "valid_until": d.1, "key": m["key"], "kind": kind, "basis": "owner"}));
                    }
                }
            }
        }
        if let Some(d) = owner.and_then(|o| o.get(kind)).and_then(|d| Some((d["count"].as_i64()?, n(&d["valid_until"])?))) {
            if readings.is_empty() && !usable.is_empty() && now < d.1 {
                readings.push(json!({"count": d.0, "valid_until": d.1, "kind": kind, "basis": "owner"}));
            }
        }
        totals.insert(field.into(), json!(readings.iter().filter_map(|r| r["count"].as_i64()).sum::<i64>()));
        accounts.extend(readings);
    }
    let bases: BTreeSet<String> = accounts.iter().map(|a| text(&a["basis"])).collect();
    totals.insert("basis".into(), match bases.len() { 0 => Value::Null, 1 => json!(bases.iter().next()), _ => json!("mixed") });
    totals.insert("accounts".into(), json!(accounts));
    Value::Object(totals)
}

/// What `pool_pace` reads beside its members.
pub struct PoolArgs<'a> {
    pub name: String,
    pub family: &'a str,
    pub hours: f64,
    pub why: Option<String>,
    pub horizon: Option<&'a Value>,
    pub prior: Option<&'a Value>,
    pub scope: &'a str,
    pub pool_id: String,
    pub owner_resets: Option<Value>,
}

pub fn pool_pace(cfg: &Cfg, a: PoolArgs, members: &[Value], now: f64) -> Value {
    let hours = a.hours;
    let mut members: Vec<Value> = members.iter()
        .filter(|m| (m["selected"] != false || a.scope == DETAIL) && state(m) != "excluded")
        .cloned().map(|mut m| {
            // An explicit bad read overrides a historical wall, even if its recorded reset is still ahead.
            if !m["quota_read_issue"].is_null() {
                m["evidence_until"] = Value::Null;
                m["usable"] = Value::Null;
                m["unusable_why"] = m["quota_read_issue"]["why"].clone();
            } else if m.get("evidence_until").is_some() {
                m["evidence_until"] = member_evidence_until(cfg, &m, hours, now);
            }
            m
        })
        .collect();
    let stamped: Vec<f64> = members.iter().filter_map(|m| n(&m["evidence_until"])).collect();
    let mut ends: Vec<f64> = stamped.iter().cloned().filter(|t| *t > now).collect();
    if ends.is_empty() { ends = stamped }
    let resets = limit_resets(cfg, a.family, &members, now, a.owner_resets.as_ref(), a.scope);
    ends.extend(resets["accounts"].as_array().into_iter().flatten().filter_map(|r| n(&r["valid_until"])));
    let mut plans: Vec<String> = members.iter().map(|m| m["plan"].as_str().filter(|p| !p.is_empty()).unwrap_or("?").to_owned()).collect();
    plans.sort();
    plans.dedup();
    let labels: Vec<Value> = members.iter().map(|m| m["label"].clone()).collect();
    let (failover, basis) = crate::autoswitch::evidence::failover(members.iter().filter_map(Value::as_object));
    let seen = a.prior.map(|p| p["member_seen"].clone()).filter(Value::is_object).unwrap_or_else(|| json!({}));
    let mut out = json!({"name": a.name, "family": a.family, "scope": a.scope, "pool_id": a.pool_id, "accounts": members.len(),
        "window_h": hours, "band": cfg.band, "plans": plans, "members": labels, "even_pct_per_h": null,
        "actual_pct_per_h": null, "unread": [], "unsized": [], "ratio": null, "state": UNKNOWN, "normalised": false,
        "remaining_pct": null, "quota_known": false, "takeability_known": false, "runway_h": null, "next_reset_at": null,
        "next_reset_h": null, "next_reset_label": null, "wall": null, "wall_by_h": null, "draw": [], "draw_first": null,
        "undrawn": [], "credits": {}, "stranded": [], "usability_unread": [], "why": a.why, "ts": now, "horizon_at": null,
        "horizon_from": null, "runout_at": null, "runout_known_through": null, "shortage_at": null, "shortage_kind": null,
        "constraints": [], "advisory_state": UNKNOWN, "expiry_pct_per_h": null, "expiry_ratio": null,
        "runway_basis": "whole-pool forecast: current room and every member's dated refill (pacecore.forecast)",
        "target_pct_per_h": null, "target_ratio": null, "deciding_axis": null, "authority_until": null, "order": [],
        "reserve_on": null, "reserve_held_pct": null, "supply_pct": null, "credit_pct": null, "credits_unread": [],
        "credits_balance_unread": [], "drain_at": null, "drain_to": null, "drain_need_pct_per_h": null, "drain_dry_at": null,
        "leg_ratio": null, "evidence_until": ends.iter().cloned().fold(now + cfg.max_age_s, f64::min),
        "reserve_pct": cfg.reserve_pct, "burn_span_h": cfg.dry_window.1 as f64 / HOUR,
        "rate_basis": RATE_BASIS.replace("{}", &cfg.dry_window.0), "banked": [], "measured_keys": [], "limit_resets": resets,
        "earned_weekly_resets": 0, "earned_weekly_resets_by_member": {},
        "member_policy": members.iter().map(|m| (key(m), m["effective_plan"].clone())).collect::<Map<_, _>>(),
        "account_details": account_details(&members, hours, now),
        "failover_order": failover, "failover_basis": basis,
        "member_labels": members.iter().filter(|m| m["label"].is_string() && labels.iter().filter(|l| **l == m["label"]).count() == 1)
            .map(|m| (text(&m["label"]), m["key"].clone())).collect::<Map<_, _>>(),
        "assumed": [], "lifted": [], "includes_assumed": false, "member_seen": seen});
    // After display projection, no forecast, constraint, assumption or refill can see the old windows.
    for m in &mut members {
        if !m["quota_read_issue"].is_null() { m["windows"] = json!([]); }
    }
    if a.why.is_some() || members.is_empty() {
        if a.why.is_none() { out["why"] = json!("no account in this pool"); }
        return out;
    }
    let unread_authority: Vec<String> = members.iter().filter(|m| m["authority"] != true).map(|m| format!("{}: {}", text(&m["label"]),
        if m["selected"].is_null() { "shared-supply selection UNKNOWN".to_owned() } else {
            m["effective_plan"]["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("canonical member unproven").to_owned() })).collect();
    if !unread_authority.is_empty() {
        out["why"] = json!(format!("planning authority UNKNOWN: {}", unread_authority.join("; ")));
        return out;
    }
    let (sizes, refused, estimated) = sized(&members, &cfg.plan_weights);
    if let Some(why) = refused {
        out["why"] = json!(why);
        return out;
    }
    out["estimated"] = json!(members.iter().filter(|m| estimated.contains(&key(m))).map(|m| json!({"label": m["label"],
        "key": m["key"], "size": sizes.get(&key(m)),
        "why": "estimated: no tokens-per-percent measured for this account; its room counts at the median size of the pool's measured accounts"}))
        .collect::<Vec<_>>());
    out["unsized"] = json!(members.iter().filter(|m| !sizes.contains_key(&key(m))).map(|m| {
        let null = Value::Null;
        let w = window_of(m, hours).unwrap_or(&null);
        json!({"label": m["label"], "key": m["key"], "used_pct": n(&w["used_pct"]), "reset_at": n(&w["reset_at"]).filter(|r| *r > now),
               "pct_per_h": n(&w["pct_per_h"]), "why": unsized_why(m)})
    }).collect::<Vec<_>>());
    members.retain(|m| sizes.contains_key(&key(m)));
    let earned = earned_weekly_resets(cfg, a.family, &members, hours, now);
    out["earned_weekly_resets"] = json!(earned.values().sum::<i64>());
    out["earned_weekly_resets_by_member"] = json!(earned);
    let count = members.len();
    out["normalised"] = json!(sizes.values().any(|w| *w != 1.0));
    // Measured means the member's own calibration, not a median estimate. Identify older measurements by age.
    let mut weight_measured: Vec<String> = members.iter().filter(|m| crate::codexbudget::own_weight(m)).map(key).collect();
    let carried: Map<_, _> = members.iter().filter(|m| m["weight_source"] == "carried")
        .map(|m| (key(m), m["weight_carried_age_s"].clone())).collect();
    weight_measured.sort();
    out["unit_basis"] = json!({"window_h": hours, "sizes": sizes.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
        "measured": weight_measured, "estimated": estimated});
    if !carried.is_empty() { out["unit_basis"]["carried_age_s"] = Value::Object(carried); }
    // login digest -> member key: capacity.promised_resets names the account by its login (an email), hashed by
    // credhomes::login_digest; unit_basis keys are the opaque member keys, and the raw login is never published.
    out["member_logins"] = json!(members.iter().filter_map(|m| m["login_digest"].as_str().filter(|l| !l.is_empty())
        .map(|l| (l.to_owned(), json!(key(m))))).collect::<Map<_, _>>());
    let zero_ok = carries_base(&members, hours, now) && cfg.assume_zero_supply;
    let seen_map = seen.as_object().cloned().unwrap_or_default();
    let (mut rows, mut resolved, mut assumed, mut lifted_rows, mut unread, mut measured) =
        (Vec::<Row>::new(), Vec::<Value>::new(), Vec::new(), Vec::new(), Vec::new(), Vec::<String>::new());
    let mut credits = Map::new();
    let add_credits = |m: &Value, credits: &mut Map<String, Value>| {
        for (kind, c) in m["credits"].as_object().into_iter().flatten() {
            if let Some(c) = n(c).filter(|c| *c != 0.0) {
                let had = n(credits.get(kind).unwrap_or(&Value::Null)).unwrap_or(0.0);
                credits.insert(kind.clone(), json!(had + c));
            }
        }
    };
    for m in &members {
        let (mut m, null) = (m.clone(), Value::Null);
        let Some(w0) = window_of(&m, hours).cloned() else {
            let kinds: Vec<String> = m["windows"].as_array().into_iter().flatten().map(|x| text(&x["kind"])).collect();
            let why = m["quota_read_issue"]["why"].as_str().map(str::to_owned).unwrap_or_else(|| {
                if a.scope != SHARED && m.get("pace_hours").is_none() && kinds.len() > 1 {
                    "not read: two windows".to_owned()
                } else {
                    format!("no {}h window read (has: {})", crate::rooms::g(hours),
                            if kinds.is_empty() { "none".into() } else { kinds.join(", ") })
                }
            });
            unread.push(json!({"label": m["label"], "why": why}));
            rows.push((m.clone(), null));
            resolved.push(m);
            continue;
        };
        let mut w = w0;
        if hours != cfg.window_h(a.family) && n(&w["used_pct"]).is_none() && m.get("pace_hours").is_none() {
            let why = w["why"].as_str().filter(|s| !s.is_empty()).unwrap_or("the vendor's window carries no value");
            unread.push(json!({"label": m["label"], "why": format!("not read: {why}")}));
            rows.push((m.clone(), w));
            resolved.push(m);
            continue;
        }
        if w["aged"] == true {
            let carried = seen_map.get(&key(&m)).cloned().unwrap_or(Value::Null);
            match assumed_member(cfg, &m, &w, now, &carried) {
                Ok((got, aw, record)) => { assumed.push(record); m = got; w = aw; }
                Err(mut refused) => {
                    if let Some(lift) = lifted(cfg, &m, &w, now, &carried) {
                        m["usable"] = json!(true);
                        m["unusable_why"] = Value::Null;
                        m["wall_lifted"] = json!(true);
                        refused = text(&lift["why"]);
                        let zero = zero_ok.then(|| json!({"label": lift["label"], "key": lift["key"], "kind": ZERO,
                            "rests_on": lift["observed_at"], "observed_at": lift["observed_at"], "age_s": lift["age_s"],
                            "used_pct": null, "reset_at": lift["reset_at"], "takeable": true, "takeable_from": "wall lifted at its reset",
                            "walled_before": false, "why": "assumed: zero current supply (wall lifted at its reset, level unread); \
                            the pool counts its fresh members"}));
                        lifted_rows.push(lift);
                        if let Some(z) = zero { assumed.push(z); } else { unread.push(json!({"label": m["label"], "why": refused})); }
                    } else {
                        unread.push(json!({"label": m["label"], "why": refused}));
                    }
                    w["used_pct"] = Value::Null;
                    w["banked"] = Value::Null;
                    add_credits(&m, &mut credits);
                    rows.push((m.clone(), w));
                    resolved.push(m);
                    continue;
                }
            }
        }
        resolved.push(m.clone());
        if !w["banked"].is_null() {
            unread.push(json!({"label": m["label"], "why": "banked reset provenance UNKNOWN"}));
            w["banked"] = Value::Null;
            w["used_pct"] = Value::Null;
        }
        if n(&w["used_pct"]).unwrap_or(0.0) >= 100.0 {
            w["pct_per_h"] = json!(0.0);
            w["why"] = json!("walled");
        }
        let (used, reset) = (n(&w["used_pct"]), n(&w["reset_at"]));
        if !used.is_some_and(|u| (0.0..=100.0).contains(&u)) || reset.is_some_and(|r| r <= now) {
            unread.push(json!({"label": m["label"], "why": "quota level absent/invalid or reset passed"}));
        }
        if n(&w["pct_per_h"]).is_none() {
            unread.push(json!({"label": m["label"], "why": w["why"].as_str().filter(|s| !s.is_empty()).unwrap_or("no measured slope")}));
        } else if m.get("assumed").is_none_or(|a| !super::truthy(a)) {
            measured.push(key(&m));
        }
        add_credits(&m, &mut credits);
        rows.push((m, w));
    }
    out["credits"] = Value::Object(credits);
    if unread.is_empty() && !measured.is_empty() {
        out["actual_pct_per_h"] = json!(round(rows.iter().filter(|(m, _)| measured.contains(&key(m)))
            .map(|(m, w)| sizes[&key(m)] * n(&w["pct_per_h"]).unwrap_or(0.0)).sum(), 3));
    }
    out["member_seen"] = Value::Object(member_seen(&members, &seen_map, &assumed, now));
    let members = resolved;
    let assumed_keys: BTreeSet<String> = assumed.iter().map(|x| text(&x["key"])).collect();
    if !assumed_keys.is_empty() {
        out["includes_assumed"] = json!(true);
        out["runway_basis"] = json!(format!("{}; {}, each labelled in `assumed`", text(&out["runway_basis"]), crate::rooms::assumed_words(&assumed.iter().collect::<Vec<_>>())));
        for d in out["account_details"].as_array_mut().into_iter().flatten() {
            if let Some(r) = assumed.iter().find(|r| r["key"] == d["member_key"]) {
                d["assumed"] = r.clone();
                d["takeable"] = r["takeable"].clone();
                d["why"] = r["why"].clone();
            }
        }
        let ahead = assumed.iter().filter_map(|x| n(&x["reset_at"])).filter(|r| *r > now);
        out["evidence_until"] = json!(ahead.fold(n(&out["evidence_until"]).unwrap_or(f64::INFINITY), f64::min));
    }
    for d in out["account_details"].as_array_mut().into_iter().flatten() {
        if let Some(r) = lifted_rows.iter().find(|r| r["key"] == d["member_key"]) {
            d["takeable"] = json!(true);
            d["why"] = r["why"].clone();
            d["wall_lifted"] = json!(true);
        }
    }
    out["assumed"] = json!(assumed);
    out["lifted"] = json!(lifted_rows);
    out["measured_keys"] = json!(measured);
    let used: Vec<Row> = rows.iter().filter(|(_, w)| n(&w["used_pct"]).is_some()).cloned().collect();
    out["stranded"] = json!(used.iter().filter(|(m, w)| m["usable"] == false && n(&w["used_pct"]).unwrap_or(0.0) < 100.0)
        .map(|(m, w)| json!({"label": m["label"], "room_pct": round(room(w), 1),
                             "why": m["unusable_why"].as_str().filter(|s| !s.is_empty()).unwrap_or(NO_REASON)})).collect::<Vec<_>>());
    out["usability_unread"] = json!(members.iter().filter(|m| m["usable"].is_null()).map(|m| m["label"].clone()).collect::<Vec<_>>());
    let zero_keys: BTreeSet<String> = assumed.iter().filter(|x| x["kind"] == ZERO).map(|x| text(&x["key"])).collect();
    let fresh = members.iter().all(|m| assumed_keys.contains(&key(m)) || m.get("evidence_until").is_none()
        || n(&m["evidence_until"]).is_some_and(|e| e > now));
    let quota_ok = fresh && used.len() + zero_keys.len() == count && used.iter().all(|(_, w)|
        n(&w["used_pct"]).is_some_and(|u| (0.0..=100.0).contains(&u)) && n(&w["reset_at"]).is_none_or(|r| r > now));
    let take_ok = fresh && members.iter().all(|m| !m["usable"].is_null());
    out["quota_known"] = json!(quota_ok);
    out["takeability_known"] = json!(take_ok);
    let takeable: Vec<Row> = used.iter().filter(|(m, _)| m["usable"] == true).cloned().collect();
    let refilling: Vec<Row> = used.iter().filter(|(m, w)| scheduled_refill(m, w, now))
        .map(|(m, w)| { let mut m = m.clone(); m["credit_pct"] = json!(0.0); (m, w.clone()) }).collect();
    let supplying: Vec<Row> = takeable.iter().chain(&refilling).cloned().collect();
    let even = round(supplying.iter().map(|(m, _)| sizes[&key(m)]).sum::<f64>() * 100.0 / hours, 3);
    out["even_pct_per_h"] = json!(even);
    let rate = n(&out["actual_pct_per_h"]);
    if let Some(r) = rate {
        out["ratio"] = json!((even != 0.0).then(|| round(r / even, 2)));
    }
    let order = drain_order(cfg, &takeable, &sizes);
    out["order"] = json!(order.iter().map(|(m, _)| m["label"].clone()).collect::<Vec<_>>());
    out["reserve_on"] = json!(order.last().map(|(m, _)| m["label"].clone()));
    let reserve_held = order.last().map_or(0.0, |(m, w)| cfg.reserve_pct.min(sizes[&key(m)] * room(w)));
    out["reserve_held_pct"] = json!(round(reserve_held, 1));
    let credit_pct: f64 = takeable.iter().map(|(m, _)| n(&m["credit_pct"]).unwrap_or(0.0)).sum();
    out["credit_pct"] = json!(Some(round(credit_pct, 2)).filter(|c| *c != 0.0));
    let credits_unread: Vec<Value> = takeable.iter().filter(|(m, _)| m["credit_unread"] == true).map(|(m, _)| m["label"].clone()).collect();
    out["credits_balance_unread"] = json!(members.iter().filter(|m| m["balance_unread"] == true).map(|m| m["label"].clone()).collect::<Vec<_>>());
    let floor_only = !credits_unread.is_empty();
    out["credits_unread"] = json!(credits_unread);
    let mut left = None;
    if quota_ok && take_ok {
        let l = round(takeable.iter().map(|(m, w)| sizes[&key(m)] * room(w)).sum(), 2);
        left = Some(l);
        out["remaining_pct"] = json!(l);
        out["supply_pct"] = json!(round(l + credit_pct, 2));
        if l + credit_pct <= 0.0 && !floor_only { out["state"] = json!("SPENT"); }
    }
    let mut ahead: Vec<(f64, String)> = supplying.iter().filter_map(|(m, w)| n(&w["reset_at"]).filter(|r| *r > now).map(|r| (r, text(&m["label"])))).collect();
    ahead.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if let Some((at, label)) = ahead.first() {
        for (k, v) in [("next_reset_at", json!(at)), ("next_reset_label", json!(label)), ("next_reset_h", json!(round((at - now) / HOUR, 2))),
                       ("drain_at", json!(at)), ("drain_to", json!(label))] { out[k] = v; }
    }
    let supply = left.map(|l| l + credit_pct);
    let mut basis = text(&out["runway_basis"]);
    if floor_only {
        let k = out["credits_unread"].as_array().map_or(0, Vec::len);
        basis.push_str(&format!("; {k} credit source{} unread: supply is a floor, not a shortage", if k == 1 { "" } else { "s" }));
    } else if credit_pct != 0.0 {
        basis.push_str("; valued extra-usage credits join supply");
    }
    out["runway_basis"] = json!(basis);
    let walk_why = if floor_only { Some("extra-usage credit valuation UNKNOWN".to_owned()) } else if supply.is_none() { Some("current supply unread".into()) } else { None };
    let stranded: Vec<Value> = used.iter().filter(|(m, _)| !supplying.iter().any(|s| key(&s.0) == key(m))).map(|(m, w)| json!({
        "label": m["label"], "reset_at": n(&w["reset_at"]),
        "why": m["unusable_why"].as_str().filter(|s| !s.is_empty()).map(str::to_owned).unwrap_or_else(||
            if n(&w["used_pct"]).unwrap_or(0.0) >= 100.0 { "walled; no authorized dated refill".into() } else { NO_REASON.into() })})).collect();
    let gaps: Vec<String> = members.iter().filter(|m| !zero_keys.contains(&key(m))
        && (m["usable"].is_null() || !used.iter().any(|u| key(&u.0) == key(m)))).map(|m| text(&m["label"])).collect();
    let cur = takeable.iter().find(|(m, _)| m["current"] == true).map(|(m, _)| key(m));
    let walk = forecast(&supplying, &sizes, rate, now, hours, reserve_held, credit_pct, walk_why, cur.as_deref(), &stranded, &gaps);
    if walk["known"] == true && rate.is_some() {
        let (dry_at, dry_until) = (n(&walk["dry_at"]), n(&walk["dry_until"]));
        out["runway_h"] = json!(dry_at.map(|d| round((d - now).max(0.0) / HOUR, 2)));
        out["wall"] = json!(if dry_at.is_some() { "WALL" } else { "OK" });
        out["wall_by_h"] = json!(dry_at.zip(dry_until).map(|(d, u)| round((u - d.max(now)) / HOUR, 2)));
    }
    out["reset_walk"] = walk;
    out["capacity_pct"] = json!(round(takeable.iter().map(|(m, _)| sizes[&key(m)]).sum::<f64>() * 100.0, 1));
    let mut draw: Vec<Value> = takeable.iter().filter_map(|(m, w)| {
        let reset = n(&w["reset_at"]).filter(|r| *r > now)?;
        let (h, r) = ((reset - now) / HOUR, (100.0 - n(&w["used_pct"]).unwrap_or(0.0)).max(0.0));
        let s = sizes[&key(m)];
        Some(json!({"label": m["label"], "remaining_pct": r, "reset_at": w["reset_at"], "hours_to_reset": round(h, 2),
                    "use_pct_per_h": round(r / h.max(1e-6), 3), "weighted": round(s * r / h.max(1e-6), 3),
                    "size": round(s, 4), "pool_pct": round(s * r, 2)}))
    }).collect();
    draw.sort_by(|a, b| n(&b["weighted"]).unwrap_or(0.0).total_cmp(&n(&a["weighted"]).unwrap_or(0.0)));
    out["draw_first"] = json!(draw.iter().find(|d| n(&d["remaining_pct"]).unwrap_or(0.0) > 0.0).map(|d| d["label"].clone()));
    out["draw"] = json!(draw);
    out["unread"] = json!(unread);
    out["undrawn"] = json!(undrawn(&members, &rows, &takeable, &sizes, &out));
    let mut leg_ceiling = None;
    if let Some((cm, cw)) = takeable.iter().find(|(m, _)| m["current"] == true) {
        let left_cur = sizes[&key(cm)] * room(cw);
        if let Some(r) = rate.filter(|r| *r != 0.0) { out["drain_dry_at"] = json!(now + left_cur / r * HOUR); }
        if let Some(at) = n(&out["drain_at"]).filter(|a| *a != 0.0) {
            let need = left_cur / ((at - now) / HOUR).max(1e-6);
            out["drain_need_pct_per_h"] = json!(round(need, 3));
            if let Some(r) = rate.filter(|r| need > 0.0 && *r != 0.0) {
                out["leg_ratio"] = json!(round(r / need, 2));
                let reserve_key = order.last().map(|(m, _)| key(m));
                let relief = takeable.iter().any(|(m, _)| (if m["rotation_exit"].is_null() { m["usable"] == true } else { super::truthy(&m["rotation_exit"]) })
                    && key(m) != key(cm) && Some(key(m)) != reserve_key);
                if !relief { leg_ceiling = Some(need); }
            }
        }
    }
    let end = now + (hours * HOUR).min(cfg.horizon_max_h * HOUR);
    let unread_any = !out["unread"].as_array().is_none_or(Vec::is_empty) || !out["usability_unread"].as_array().is_none_or(Vec::is_empty);
    if unread_any {
        out["constraints"] = json!(constraint_forecasts(&takeable.iter().map(|r| r.0.clone()).collect::<Vec<_>>(), &sizes, now,
                                                        now + hours.min(cfg.horizon_max_h) * HOUR, hours));
        let missing: Vec<&str> = [(!quota_ok, "quota UNKNOWN"), (!take_ok, "takeability UNKNOWN"), (rate.is_none(), "current burn UNKNOWN")]
            .into_iter().filter(|x| x.0).map(|x| x.1).collect();
        out["state"] = json!(UNKNOWN);
        out["why"] = json!(missing.join("; "));
        out["ratio"] = Value::Null;
        return out;
    }
    if supplying.is_empty() {
        out["state"] = json!(UNKNOWN);
        out["why"] = json!("no known takeable account or authorized scheduled refill; room is stranded");
        return out;
    }
    let bounds: Vec<f64> = members.iter().filter_map(confidence).collect();
    let bound = bounds.iter().cloned().reduce(f64::min);
    out["authority_until"] = json!(bound);
    if bound.is_some_and(|b| b <= now) {
        out["state"] = json!(UNKNOWN);
        out["why"] = json!("planning authority expired");
        return out;
    }
    let horizon = a.horizon.cloned().unwrap_or(Value::Null);
    if super::truthy(&horizon["error"]) {
        out["state"] = json!(UNKNOWN);
        out["why"] = json!(format!("owner horizon UNKNOWN: {}", text(&horizon["error"])));
        return out;
    }
    let owner = n(&horizon["at"]).filter(|o| *o > now);
    let mut resets: Vec<f64> = supplying.iter().filter_map(|(_, w)| n(&w["reset_at"])).filter(|r| *r > now).collect();
    resets.sort_by(f64::total_cmp);
    let useful = supplying.iter().filter(|(_, w)| n(&w["reset_at"]).is_some_and(|r| r > now)
        && n(&w["used_pct"]).unwrap_or(0.0) >= cfg.carry_pct).filter_map(|(_, w)| n(&w["reset_at"])).reduce(f64::min);
    let (mut at, mut source) = match (owner, useful, resets.first()) {
        (Some(o), _, _) => (o, "owner"),
        (None, Some(u), _) => (u, "reset"),
        (None, None, Some(r)) => (*r, "reset"),
        _ => (end, "window"),
    };
    if at > end { (at, source) = (end, "forecast-limit"); }
    if let Some(b) = bound.filter(|b| *b < at) { (at, source) = (b, "plan-confidence"); }
    out["horizon_at"] = json!(at);
    out["horizon_from"] = json!(source);
    let (Some(rate), Some(supply)) = (rate, supply) else {
        out["state"] = json!(UNKNOWN);
        out["why"] = json!("current burn or supply unread");
        return out;
    };
    let mut through = if resets.is_empty() && owner.is_none() { end } else {
        end.min(resets.iter().cloned().chain(owner).fold(f64::NEG_INFINITY, f64::max))
    };
    if let Some(b) = bound { through = through.min(b); }
    if !floor_only { out["runout_at"] = json!(runout(&supplying, &sizes, rate, now, through, 0.0)); }
    out["runout_known_through"] = json!(through);
    let constraints = constraint_forecasts(&takeable.iter().map(|r| r.0.clone()).collect::<Vec<_>>(), &sizes, now,
                                           bound.map_or(end, |b| end.min(b)), hours);
    let runout_at = n(&out["runout_at"]);
    let shortage = constraints.iter().filter_map(|c| n(&c["runout_at"])).chain(runout_at).reduce(f64::min);
    out["shortage_at"] = json!(shortage);
    out["shortage_kind"] = if runout_at.is_some() && runout_at == shortage { supplying[0].1["kind"].clone() } else {
        constraints.iter().find(|c| n(&c["runout_at"]).is_some() && n(&c["runout_at"]) == shortage).map_or(Value::Null, |c| c["kind"].clone())
    };
    let deadlines = constraints.iter().filter_map(|c| n(&c["next_reset_at"]));
    out["evidence_until"] = json!(deadlines.fold(n(&out["evidence_until"]).unwrap_or(f64::INFINITY), f64::min));
    let unknown_constraint = constraints.iter().any(|c| !c["unknown"].as_array().is_none_or(Vec::is_empty));
    out["constraints"] = json!(constraints);
    let safe = if floor_only { None } else {
        let mut horizons: Vec<(f64, &str)> = vec![(at, source)];
        for r in resets.iter().filter(|r| **r <= end) {
            let until = bound.map_or(*r, |b| r.min(b));
            if !horizons.iter().any(|h| h.0 == until) { horizons.push((until, if until < *r { "plan-confidence" } else { "reset" })); }
        }
        let solved: Vec<(f64, f64, f64, &str)> = horizons.iter().map(|(t, o)| {
            let (lo, hi) = sustainable(cfg, &supplying, &sizes, now, *t, reserve_held);
            (lo, hi, *t, *o)
        }).collect();
        let safe = solved.iter().map(|s| s.0).fold(f64::INFINITY, f64::min);
        let upper = solved.iter().map(|s| s.1).fold(f64::INFINITY, f64::min);
        if let Some(pick) = solved.iter().filter(|s| s.0 <= upper).min_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.3.cmp(b.3))) {
            out["horizon_at"] = json!(pick.2);
            out["horizon_from"] = json!(pick.3);
        }
        Some(safe)
    };
    let target = n(&horizon["max_pct_per_hour"]);
    out["owner_target_pct_per_h"] = json!(target);
    out["sustainable_pct_per_h"] = json!(safe.map(|s| round(s, 3)));
    let ceiling = std::iter::once(even).chain(safe).chain([target, leg_ceiling].into_iter().flatten().filter(|x| *x > 0.0))
        .fold(f64::INFINITY, f64::min);
    out["target_pct_per_h"] = json!(ceiling);
    let ratio = (ceiling > 0.0).then(|| rate / ceiling);
    out["target_ratio"] = json!(ratio.map(|r| round(r, 3)));
    out["deciding_axis"] = json!(if target == Some(ceiling) { "owner-target" } else if leg_ceiling == Some(ceiling) { "drain-leg" }
        else if safe.is_some_and(|s| s < even) { "horizon-reserve" } else { "even-pace" });
    let (mut expiring, mut floor) = (0.0, 0.0f64);
    let mut by_reset = takeable.clone();
    by_reset.sort_by(|a, b| n(&a.1["reset_at"]).unwrap_or(f64::INFINITY).total_cmp(&n(&b.1["reset_at"]).unwrap_or(f64::INFINITY)));
    for (m, w) in &by_reset {
        let Some(r) = n(&w["reset_at"]) else { continue };
        expiring += sizes[&key(m)] * (100.0 - n(&w["used_pct"]).unwrap_or(0.0)).max(0.0);
        floor = floor.max(expiring / ((r - now) / HOUR));
    }
    out["expiry_pct_per_h"] = json!(floor);
    out["expiry_ratio"] = json!((floor > 0.0).then(|| rate / floor));
    let prior = a.prior.cloned().unwrap_or(Value::Null);
    let held = prior["state"].as_str();
    let advice = prior.get("advisory_state").and_then(Value::as_str).or(held);
    let (band, clear) = (cfg.band, cfg.hysteresis_clear_band);
    let r = ratio.unwrap_or(f64::INFINITY);
    out["advisory_state"] = json!(if ceiling <= 0.0 || r > 1.0 + band || advice == Some("AHEAD") && r > 1.0 + clear { "AHEAD" }
        else if r < 1.0 - band || advice == Some("BEHIND") && r < 1.0 - clear { "BEHIND" } else { "ON PACE" });
    let mut st = if shortage.is_some() { "AHEAD" }
        else if floor > 0.0 && (rate < floor * (1.0 - band) || held == Some("BEHIND") && rate < floor * (1.0 - clear)) { "BEHIND" }
        else { "ON PACE" };
    if target.is_some_and(|t| 0.0 <= rate && rate <= t) && st != "AHEAD" {
        st = "ON PACE";
        out["deciding_axis"] = json!("owner-target");
    }
    if !floor_only && supply <= 0.0 { st = "SPENT"; }
    out["state"] = json!(st);
    if unknown_constraint && shortage.is_none() {
        out["state"] = json!(UNKNOWN);
        out["why"] = json!("constrained-window burn, quota or same-kind capacity UNKNOWN");
    }
    let lapsed: Vec<String> = members.iter().filter(|m| !assumed_keys.contains(&key(m)) && m.get("evidence_until").is_some()
        && !n(&m["evidence_until"]).is_some_and(|e| e > now)).map(|m| {
        let label = m["label"].as_str().map(str::to_owned).unwrap_or_else(|| key(m));
        match n(&m["evidence_until"]) { None => format!("{label} (absent)"), Some(e) => format!("{label} (ended {} ago)", crate::modes::hours((now - e) / HOUR)) }
    }).collect();
    if !lapsed.is_empty() {
        out["state"] = json!(UNKNOWN);
        out["why"] = json!(format!("original account evidence expired or absent: {}", lapsed.join(", ")));
    }
    out
}


pub fn group(family: &str, accounts: Vec<Value>, cfg: &Cfg) -> BTreeMap<(String, String), Vec<Value>> {
    let mut out: BTreeMap<(String, String), Vec<Value>> = BTreeMap::new();
    for mut a in accounts {
        if let Some((pool, project)) = cfg.homed_pools.get(&(family.to_owned(), key(&a))) {
            a["home_project"] = json!(project);
            out.entry((DETAIL.into(), pool.clone())).or_default().push(a);
            continue;
        }
        let selected = a.get("selected").is_none_or(|s| *s == true);
        let name = selected.then(|| cfg.pool_overrides.get(&key(&a)).or_else(|| cfg.pool_overrides.get(&text(&a["label"]))).cloned())
            .flatten().unwrap_or_else(|| text(&a["pool"]));
        let (scope, id) = if a["selected"] == false { (DETAIL, key(&a)) } else { (SHARED, name) };
        out.entry((scope.into(), id)).or_default().push(a);
    }
    out
}

pub fn history_points(rows: &[Value], label: &str, provider: &str, statuses: &[&str]) -> BTreeMap<String, Vec<(f64, f64, Option<f64>)>> {
    let mut out: BTreeMap<String, Vec<(f64, f64, Option<f64>)>> = BTreeMap::new();
    for row in rows {
        let account = text(&row["account"]);
        let status = row["status"].as_str().unwrap_or_default();
        if account.is_empty() || row["provider"].as_str().unwrap_or("anthropic") != provider || !statuses.iter().any(|s| status.starts_with(s)) {
            continue;
        }
        let Some(gauge) = row["gauges"].as_array().and_then(|g| g.iter().find(|g| g["label"] == label)) else { continue };
        let used = n(&gauge["utilization"]).map(|u| round(u * 100.0, 1));
        if let (Some(at), Some(used)) = (super::ts_epoch(&row["probed_at"]), used) {
            out.entry(account).or_default().push((at, used, n(&gauge["reset"])));
        }
    }
    for points in out.values_mut() {
        points.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    }
    out
}

pub fn evidence_until(cfg: &Cfg, points: &[(f64, f64, Option<f64>)], now: f64, measured: Option<f64>, max_age: f64) -> Option<f64> {
    let measured = measured.filter(|m| (0.0..=now).contains(m))?;
    let mut sorted = points.to_vec();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let span = cfg.dry_window.1 as f64;
    let end = segment(cfg, &sorted).iter().filter(|p| now - span <= p.0 && p.0 <= now).map(|p| p.0 + span)
        .fold(measured + max_age, f64::min);
    Some(end.next_up())
}

#[allow(clippy::too_many_arguments)]
pub fn bound_account(rec: &Value, label: &str, key: &str, wins: Vec<Value>, pool: &str, usable: Option<bool>, actionable: bool,
                     reason: Option<String>, credits: Value, families: Vec<Value>, weight: Option<f64>, selected: Option<bool>,
                     evidence_until: Option<f64>) -> Value {
    // Every reader's member that cannot take a seat says why, here if its reader did not.
    let reason = reason.or_else(|| (usable == Some(false)).then(|| {
        let week = wins.first().map_or(Value::Null, |w| w["kind"].clone());
        super::adapters::spent_why(&wins, "kind", "used_pct", &week).unwrap_or_else(|| "its reader says it cannot serve".into())
    }));
    let policy = obj(&rec["effective_plan"]);
    let active = policy["state"] == "active";
    let capacity_weight = if weight.is_some() && policy["state"] == "baseline" { json!(weight) } else { policy["capacity_weight"].clone() };
    json!({"label": label, "key": key, "plan": policy["class"], "windows": wins, "credits": credits, "pool": pool,
           "families": families, "usable": usable, "unusable_why": reason, "effective_plan": policy,
           "authority": actionable && selected.is_some(), "capacity_weight": capacity_weight, "selected": selected,
           "evidence_until": evidence_until, "limit_resets": rec["limit_resets"],
           "weight_source": if active { "authored" } else if weight.is_some() { "measured" } else { "named-baseline" }})
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn label_hours_handles_multibyte_utf8_without_panicking() {
        assert_eq!(label_hours(&json!("5é")), None);
        assert_eq!(label_hours(&json!("€")), None);
        assert_eq!(label_hours(&json!("24—")), None);
        assert_eq!(label_hours(&json!("5h")), Some(5.0));
        assert_eq!(label_hours(&json!("free-limit")), Some(1.0));
    }

    /// A member walled by its week holds its reset (the owner presses it there); one unusable for another reason holds
    /// none.
    #[test]
    fn a_member_walled_by_its_week_keeps_its_held_reset() {
        let now = 1_797_938_340.0;
        let until = 1_798_185_540.0;
        let mut cfg = Cfg::of(&crate::settings::Settings::empty());
        for k in ["m-open", "m-walled", "m-assumed", "m-gone"] {
            cfg.banked_resets.insert(format!("anthropic:{k}:weekly"), (1, until));
        }
        let members = vec![
            json!({"key": "m-open", "usable": true}),
            json!({"key": "m-walled", "usable": false, "unusable_why": "weekly_all 100%"}),
            json!({"key": "m-assumed", "usable": false, "unusable_why": "assumed: walled until its recorded reset", "assumed": WALLED}),
            json!({"key": "m-gone", "usable": false, "unusable_why": "last proven unswitchable: its host copy has no live refresh chain"}),
        ];
        let got = limit_resets(&cfg, "anthropic", &members, now, None, SHARED);
        let held: Vec<&str> = got["accounts"].as_array().unwrap().iter().filter(|a| a["kind"] == "weekly")
            .map(|a| a["key"].as_str().unwrap()).collect();
        assert_eq!(held, ["m-open", "m-walled", "m-assumed"], "{got}");
        assert_eq!(got["count"], 3, "{got}");
        // No seat of the shared pool switches to an account switchrule.excluded_homes names: its reset is no room there,
        // and stays its own (a homed pool's) where the scope is not shared.
        let home = super::super::measured_key("home@example.org");
        let mut doc = Map::new();
        doc.insert("switchrule.excluded_homes".to_owned(), json!(["home@example.org"]));
        let mut cfg = Cfg::of(&crate::settings::Settings::from_doc(doc));
        cfg.banked_resets.insert(format!("anthropic:{home}:weekly"), (1, until));
        let members = vec![json!({"key": home, "usable": true})];
        assert_eq!(limit_resets(&cfg, "anthropic", &members, now, None, SHARED)["count"], 0);
        assert_eq!(limit_resets(&cfg, "anthropic", &members, now, None, DETAIL)["count"], 1);
    }

    #[test]
    fn earned_weekly_resets_counts_only_enabled_codex_credits_beyond_the_floor() {
        let now = 1_800_000_000.0;
        let member = |key: &str, credits: f64, reset_at: f64, selected: bool| json!({
            "key": key, "selected": selected, "credits": {"reset credits": credits},
            "windows": [{"kind": "7d", "reset_at": reset_at}]});
        let members = vec![
            member("m-held", 1.0, now + 5.0 * 86400.0, true),  // earned, beyond the 3-day floor
            member("m-soon", 2.0, now + 2.0 * 86400.0, true),  // earned but inside the floor
            member("m-out", 1.0, now + 5.0 * 86400.0, false),  // not a pooled member
            member("m-none", 0.0, now + 5.0 * 86400.0, true),  // no credit held
            json!({"selected": true, "credits": {"reset credits": 1.0},
                   "windows": [{"kind": "5h", "reset_at": now + 5.0 * 86400.0}]}), // no weekly window
        ];
        let off = Cfg::of(&crate::settings::Settings::empty());
        assert!(earned_weekly_resets(&off, "codex", &members, 168.0, now).is_empty(), "disabled reads nothing");
        let mut doc = Map::new();
        doc.insert("codex.autoreset.enabled".to_owned(), json!(true));
        let on = Cfg::of(&crate::settings::Settings::from_doc(doc));
        assert_eq!(earned_weekly_resets(&on, "codex", &members, 168.0, now), BTreeMap::from([("m-held".to_owned(), 1)]),
                   "only the eligible credit counts, by its holder");
        assert!(earned_weekly_resets(&on, "anthropic", &members, 168.0, now).is_empty(), "codex only");
    }

    #[test]
    fn codex_adapter_preserves_carried_weight_and_age() {
        use crate::publisher::{adapters, CodexFacts, Facts};
        let mut cfg = Cfg::of(&crate::settings::Settings::empty());
        cfg.account_classes = vec!["team".into(), "pro".into()];
        let row = |key: &str, plan: &str, tokens: f64| json!({
            "member": key, "account": key, "plan": plan, "plan_proven": true,
            "plan_member": format!("codex:{key}"), "effective_plan": {"state": "baseline", "class": plan},
            "tokens_per_pct": tokens, "weight_source": "carried", "weight_carried_age_s": 7200.0});
        let old = row("aaaaaaaaaaaaaaaa", "team", 25.0);
        let mut fresh = row("bbbbbbbbbbbbbbbb", "pro", 100.0);
        fresh["weight_source"] = json!("measured");
        fresh.as_object_mut().unwrap().remove("weight_carried_age_s");
        let mut authored = row("cccccccccccccccc", "pro", 50.0);
        authored["effective_plan"] = json!({"state": "active", "class": "pro", "capacity_weight": 0.75});
        let mut facts = Facts {
            codex: Some(CodexFacts { reading: json!({"accounts": [old, fresh, authored]}), rows: vec![],
                lines: vec![], orca: BTreeMap::new(), error: None }),
            policies: Ok(()), policy: json!({}), money: None, money_rows: vec![], orca: None, longtail_rows: vec![],
            series: BTreeMap::new(), stated: vec![], devin_meters: vec![], claude: None, agy: None,
        };
        let now = 1_000_000.0;
        let (members, why) = adapters::codex(&cfg, &mut facts, now);
        assert_eq!(members[0]["weight_source"], "carried");
        assert_eq!(members[0]["weight_carried_age_s"], 7200.0);
        assert_eq!(members[1]["weight_source"], "measured");
        assert_eq!(members[2]["weight_source"], "authored");
        assert!(members[1..].iter().all(|m| m.get("weight_carried_age_s").is_none()));
        let args = PoolArgs { name: "codex pool".into(), family: "codex", hours: 168.0, why,
            horizon: None, prior: None, scope: SHARED, pool_id: "codex pool".into(), owner_resets: None };
        let pool = pool_pace(&cfg, args, &members, now);
        let basis = &pool["unit_basis"];
        assert_eq!(basis["sizes"], json!([["aaaaaaaaaaaaaaaa", 0.25], ["bbbbbbbbbbbbbbbb", 1.0], ["cccccccccccccccc", 0.75]]));
        assert_eq!(basis["measured"], json!(["aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb"]));
        assert_eq!(basis["estimated"], json!([]));
        assert_eq!(basis["carried_age_s"], json!({"aaaaaaaaaaaaaaaa": 7200.0}));
        let week = |used: f64, reset: f64| json!([{"label": "5h", "used_percent": used, "reset_at": reset}]);
        let key = crate::publisher::pool_member_key(&json!({"file": "d.json"})).0.unwrap();
        let mut out = row(&key, "pro", 100.0);
        out["file"] = json!("d.json");
        out["state"] = json!("exhausted");
        out["windows"] = week(100.0, now + 60.0);
        out["email"] = json!("d@example.com");
        let data = facts.codex.as_mut().unwrap();
        data.reading = json!({"accounts": [out.clone()]});
        data.rows = vec![out];
        let (members, _) = adapters::codex(&cfg, &mut facts, now);
        assert_eq!(members[0]["usable"], false);
        assert!(members[0]["unusable_why"].as_str().is_some_and(|w| w.starts_with("5h window used up until")), "{}", members[0]["unusable_why"]);
        facts.codex.as_mut().unwrap().orca.insert(format!("codex:{key}"), json!({"identity_key": crate::publisher::measured_key("d@example.com"),
            "windows": [{"label": "5h", "used_pct": 0.0, "reset_at": now + 18_000.0}]}));
        assert_eq!(adapters::codex(&cfg, &mut facts, now).0[0]["usable"], true);
    }

    /// demo-expert privacy finding on the promised-reset weighting: member_logins keys are the login's
    /// one-way digest (credhomes::login_digest), never the login itself — account emails are private.
    #[test]
    fn member_logins_publish_only_login_digests_never_the_login() {
        use crate::settings::Settings;
        let cfg = Cfg::of(&Settings::empty());
        let member = |key: &str, label: &str, login: &str, weight: f64| json!({
            "key": key, "label": label, "login_digest": crate::credhomes::login_digest(login),
            "plan": "pro", "effective_plan": {"state": "ok"}, "authority": true, "selected": true,
            "capacity_weight": weight, "weight_source": "measured", "windows": [], "usable": true});
        let members = vec![
            member("0123456789abcdef", "account one", "cto@example.com", 1.0),
            member("fedcba9876543210", "account two", "dev@example.com", 0.2),
        ];
        let args = PoolArgs { name: "codex pool".into(), family: "codex", hours: 168.0, why: None,
            horizon: None, prior: None, scope: SHARED, pool_id: "codex pool".into(), owner_resets: None };
        let out = pool_pace(&cfg, args, &members, 1_000_000.0);
        let logins = out["member_logins"].as_object().expect("member_logins published");
        assert_eq!(logins.len(), 2);
        assert_eq!(logins[&crate::credhomes::login_digest("cto@example.com")], "0123456789abcdef");
        assert_eq!(logins[&crate::credhomes::login_digest("dev@example.com")], "fedcba9876543210");
        let rendered = out.to_string();
        assert!(!rendered.contains('@'), "a raw login leaked into the pool record: {rendered}");
        assert!(!rendered.contains("example.com"), "a raw login leaked into the pool record: {rendered}");
    }

    #[test]
    fn two_unnamed_windows_do_not_pick_first_and_surface_unread_reason() {
        use crate::settings::Settings;
        let now = 1_000_000.0;
        let cfg = Cfg::of(&Settings::empty());
        let mk = |wins: Value| vec![json!({
            "key": "0123456789abcdef", "label": "acct-two", "plan": "free",
            "effective_plan": {"state": "baseline"}, "authority": true, "selected": true,
            "capacity_weight": 1.0, "weight_source": "measured", "usable": true, "windows": wins
        })];

        // Two windows, neither matching family_h (168h): named_window must return None, never windows[0] (5h).
        let two = mk(json!([
            {"kind": "5h", "used_pct": 10.0, "reset_at": now + 3600.0, "pct_per_h": 1.0},
            {"kind": "30d", "used_pct": 20.0, "reset_at": now + 30.0 * 86400.0, "pct_per_h": 0.1},
        ]));
        assert_eq!(named_window(DETAIL, &two, 168.0), None, "must not silently pick windows[0] when two+ windows exist");
        let hours = named_window(DETAIL, &two, 168.0).unwrap_or(168.0);
        let args = PoolArgs { name: "acct-two pool".into(), family: "codex", hours, why: None,
            horizon: None, prior: None, scope: DETAIL, pool_id: "acct-two pool".into(), owner_resets: None };
        let out = pool_pace(&cfg, args, &two, now);
        assert_eq!(out["state"], UNKNOWN, "ambiguous two windows must remain UNKNOWN: {out}");
        assert_eq!(out["unread"], json!([{"label": "acct-two", "why": "not read: two windows"}]), "{out}");

        // Control: a single non-family window (e.g. free plan 30d) is still named cleanly.
        let one = mk(json!([{"kind": "30d", "used_pct": 20.0, "reset_at": now + 30.0 * 86400.0, "pct_per_h": 0.1}]));
        assert_eq!(named_window(DETAIL, &one, 168.0), Some(720.0));

        // Control: two windows where one matches family_h still resolves on family_h.
        let with_family = mk(json!([
            {"kind": "5h", "used_pct": 10.0, "reset_at": now + 3600.0, "pct_per_h": 1.0},
            {"kind": "7d", "used_pct": 25.0, "reset_at": now + 5.0 * 86400.0, "pct_per_h": 0.5},
        ]));
        assert_eq!(named_window(DETAIL, &with_family, 168.0), None);
        let args = PoolArgs { name: "acct-two pool".into(), family: "codex", hours: 168.0, why: None,
            horizon: None, prior: None, scope: DETAIL, pool_id: "acct-two pool".into(), owner_resets: None };
        let ok = pool_pace(&cfg, args, &with_family, now);
        assert_eq!(ok["unread"], json!([]), "family window present must read cleanly: {ok}");
    }
}
