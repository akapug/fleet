
use super::kernel::{self, bound_account, evidence_until, history_points, window};
use super::{bind_plan, measured_key, n, round, text, truthy, Cfg, Facts, Point, NO_ACCOUNT};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

use crate::orcaread;

const CODEX_GATE_MAX_AGE_S: f64 = 3600.0;
pub const WEIGHT_SPAN_S: f64 = 7.0 * 86400.0;
pub const DEVIN_READER: &str = "devin-user-status";
pub const KIMI_READER: &str = "kimi-code-usage";
const MONEY_READ: [&str; 2] = ["ok", "exhausted"];
const DEVIN_FREE: &str = "free-limit";

/// What one adapter answers: its account records, why its family reads no account, and each member's paced series.
pub type Adapted = (Vec<Value>, Option<String>);

pub(crate) fn plan_actionable(row: &Value, now: f64) -> bool {
    let plan = &row["effective_plan"];
    let member = row["plan_member"].as_str().unwrap_or_default();
    let shaped = member.split_once(':').is_some_and(|(head, tail)| {
        let hex = tail.strip_prefix("m-").unwrap_or(tail);
        head.starts_with(|c: char| c.is_ascii_lowercase())
            && head.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
            && (16..=64).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    });
    row["plan_proven"] == true && shaped && matches!(plan["state"].as_str(), Some("baseline" | "active"))
        && n(&plan["confidence_until"]).is_none_or(|e| now < e) && (plan["confidence_until"].is_null() || n(&plan["confidence_until"]).is_some())
}

/// Why an account cannot take a seat, from its used-up windows; "walled" first only when the pool's own week is one.
pub(crate) fn spent_why(wins: &[Value], name: &str, used: &str, week: &Value) -> Option<String> {
    let full: Vec<&Value> = wins.iter().filter(|w| n(&w[used]).is_some_and(|u| u >= 100.0)).collect();
    let said = full.iter().map(|w| format!("{} window used up{}", text(&w[name]),
        n(&w["reset_at"]).map_or_else(String::new, |r| format!(" until {}", super::epoch_ts(r))))).collect::<Vec<_>>().join(", ");
    (!full.is_empty()).then(|| if full.iter().any(|w| w[name] == *week) { format!("walled: {said}") } else { said })
}

pub(crate) fn pool_member(cfg: &Cfg, row: &Value) -> Option<bool> {
    let effective = &row["effective_plan"];
    match effective["state"].as_str() {
        Some("unknown") => return None,
        Some("excluded") => return Some(false),
        _ => {}
    }
    let plan = if effective["state"] == "active" { effective["class"].as_str() } else { row["plan"].as_str() }
        .map(str::trim).filter(|p| !p.is_empty())?;
    let selected = cfg.account_classes.iter().any(|c| c.trim().to_lowercase() == plan.to_lowercase());
    if selected && row["plan_proven"] == false { None } else { Some(selected) }
}

pub fn window_rate(cfg: &Cfg, points: &[Point], now: f64, breaks: &[f64]) -> (Option<f64>, Option<String>) {
    let got = super::fold::window_pace(
        points, now, &cfg.dry_window.0, cfg.dry_window.1, cfg.reset_tolerance_s, cfg.reset_drop_pct, breaks,
        super::fold::settled_s(&cfg.settings),
    );
    (n(&got["pct_per_h"]), got["why"].as_str().map(str::to_owned))
}

fn arr(v: &Value) -> &[Value] { v.as_array().map_or(&[], Vec::as_slice) }
fn paced_rate(cfg: &Cfg, pts: &[Point], now: f64, ok: bool, stale: &str, breaks: &[f64]) -> (Option<f64>, Option<String>) {
    if ok { window_rate(cfg, pts, now, breaks) } else { (None, Some(stale.into())) }
}

fn codex_points(history: &[(f64, Value)], label: &Value) -> Vec<Point> {
    history.iter().filter_map(|(ts, entry)| {
        let w = arr(&entry["windows"]).iter().find(|w| w["label"] == *label)?;
        Some((*ts, n(&w["used_percent"])?, n(&w["reset_at"])))
    }).collect()
}

fn codex_epoch(history: Vec<(f64, Value)>, policy: &Value) -> Vec<(f64, Value)> {
    if policy["state"] != "active" { return history; }
    history.into_iter().filter(|(at, row)| row["plan_epoch"] == policy["epoch"] && n(&policy["effective_from"]).is_none_or(|f| *at >= f)).collect()
}

pub fn codex(cfg: &Cfg, facts: &mut Facts, now: f64) -> Adapted {
    let Some(data) = facts.codex.as_ref() else { return (vec![], Some("Codex watch-pass facts absent".into())) };
    let (reading, rows, orca) = (&data.reading, &data.rows, &data.orca);
    let mut by_member: BTreeMap<String, Vec<(f64, Value)>> = BTreeMap::new();
    for line in &data.lines {
        for row in arr(&line["accounts"]).iter().filter(|r| truthy(&r["member"])) {
            by_member.entry(text(&row["member"])).or_default().push((n(&line["ts"]).unwrap_or(0.0), row.clone()));
        }
    }
    let bound: BTreeMap<String, &Value> = rows.iter().filter_map(|r| super::pool_member_key(r).0.map(|k| (k, r))).collect();
    let scale = arr(&reading["accounts"]).iter().filter(|a| pool_member(cfg, a) == Some(true)).filter_map(|a| n(&a["tokens_per_pct"]).filter(|t| *t > 0.0)).reduce(f64::max);
    let credits_doc = &reading["fleet"]["credits"];
    let mut per: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for item in arr(&credits_doc["per"]).iter().filter(|i| truthy(&i["account"])) { per.entry(text(&item["account"])).or_default().push(item); }
    let words = |k: &str| arr(&credits_doc[k]).iter().map(text).collect::<Vec<_>>();
    let (unread_credit, bonus_unread) = ([words("unread"), words("bonus_unread")].concat(), words("bonus_unread"));
    let mut out = Vec::new();
    for rec in arr(&reading["accounts"]) {
        let (key, label) = (text(&rec["member"]), text(&rec["account"]));
        let null = Value::Null;
        let raw = bound.get(&key).copied().unwrap_or(&null);
        let login_digest = rec["login_digest"].as_str().filter(|l| !l.is_empty()).map(str::to_owned)
            .or_else(|| raw["email"].as_str().map(crate::credhomes::login_digest));
        let breaks = crate::modes::multiplier_ends(&cfg.settings, "codex", Some(&key), Some(&label), login_digest.as_deref());
        let history = codex_epoch(by_member.get(&key).cloned().unwrap_or_default(), &rec["effective_plan"]);
        let (last_ts, points) = (history.last().map(|h| h.0), codex_points(&history, &rec["window"]));
        let mut end = evidence_until(cfg, &points, now, last_ts, CODEX_GATE_MAX_AGE_S);
        let (mut rate, mut why) = paced_rate(cfg, &points, now, end.is_some_and(|e| e > now), "Codex reading stale or absent", &breaks);
        facts.series.insert(key.clone(), points);
        let pane = rec["source"] == "pane host";
        let selected = if pane { Some(true) } else { pool_member(cfg, rec) };
        let state = raw["state"].as_str().unwrap_or_default();
        let pool = if selected != Some(false) { "codex pool".to_owned() } else { format!("codex {} {label}", rec["plan"].as_str().filter(|p| !p.is_empty()).unwrap_or("?")) };
        let credits: Map<String, Value> = [("reset credits", "credits_held"), ("bonus credits", "bonus_held")].iter().filter_map(|(k, f)| n(&rec[*f]).map(|v| (k.to_string(), json!(v)))).collect();
        let weight = if selected == Some(false) { Some(1.0) } else { scale.zip(n(&rec["tokens_per_pct"])).map(|(s, t)| t / s) };
        let live = orca.get(&format!("codex:{label}")).cloned().unwrap_or(Value::Null);
        let want = if pane { Some(key.clone()) } else { raw["email"].as_str().map(measured_key) };
        let live = if live["identity_key"].is_string() && live["identity_key"].as_str().map(str::to_owned) == want { live } else { json!({}) };
        // The budget pass is up to 30 minutes old: a window it saw used up, read live since with a later reset, has rolled over.
        let full: Vec<&Value> = arr(&raw["windows"]).iter().filter(|x| n(&x["used_percent"]).is_some_and(|u| u >= 100.0)).collect();
        let rolled = state == "exhausted" && !full.is_empty() && live["quota_read_issue"].is_null()
            && arr(&live["windows"]).iter().all(|l| n(&l["used_pct"]).is_some_and(|u| u < 100.0))
            && full.iter().all(|x| arr(&live["windows"]).iter().any(|l| l["label"] == x["label"] && n(&l["reset_at"]) > n(&x["reset_at"])));
        let usable = if plan_actionable(raw, now) && (matches!(state, "ok" | "near") || rolled) { Some(true) }
                     else if matches!(state, "exhausted" | "auth-failed" | "disabled") { Some(false) } else { None };
        let reason = match state {
            _ if usable != Some(false) => None,
            "auth-failed" => Some("its login is refused: a person must sign in".to_owned()),
            "disabled" => Some("disabled in the proxy's pool".to_owned()),
            _ => spent_why(arr(&raw["windows"]), "label", "used_percent", &rec["window"])
                .or_else(|| raw["reached_type"].as_str().map(|r| format!("the vendor refuses it: {r}"))),
        };
        let w = arr(&live["windows"]).iter().find(|w| w["label"] == rec["window"]).cloned();
        let mut rec = rec.clone();
        if let Some(w) = &w { rec["used_pct"] = w["used_pct"].clone(); rec["reset_at"] = w["reset_at"].clone(); }
        end = match (end, n(&live["observed_at"]), &w) { (Some(e), Some(l), Some(_)) => Some(e.min(l + cfg.max_age_s)), _ => None };
        if w.is_none() {
            (rate, why) = (None, Some(live["why"].as_str().map(str::to_owned).unwrap_or_else(|| "live pane-host window unread; refresh usage on the live account home".into())));
        }
        let mut primary = window(&rec["window"], n(&rec["used_pct"]), n(&rec["reset_at"]), rate, why);
        primary["aged"] = json!(w.is_none());
        let mut wins = vec![primary];
        for lw in arr(&live["windows"]).iter().filter(|lw| lw["label"] != rec["window"]) {
            let samples = codex_points(&history, &lw["label"]);
            let until = evidence_until(cfg, &samples, now, last_ts, CODEX_GATE_MAX_AGE_S);
            let (slope, unread) = paced_rate(cfg, &samples, now, until.is_some_and(|u| u > now), "Codex constrained-window reading stale or absent", &breaks);
            if let (Some(u), Some(e)) = (until, end) { end = Some(e.min(u)); }
            wins.push(window(&lw["label"], n(&lw["used_pct"]), n(&lw["reset_at"]), slope, unread));
        }
        let entries = per.get(&label).cloned().unwrap_or_default();
        let worth: f64 = entries.iter().filter_map(|p| n(&p["value_tokens"])).sum();
        let mut acct = bound_account(&rec, &label, &key, wins, &pool, usable, plan_actionable(&rec, now), reason, Value::Object(credits), vec![], weight, selected, end);
        // Only the normalized baseline uses this calibration, not an authored weight or a detail pool's fixed unit.
        if selected != Some(false) && weight.is_some() && rec["effective_plan"]["state"] == "baseline" && rec["weight_source"] == "carried" {
            acct["weight_source"] = json!("carried");
            acct["weight_carried_age_s"] = rec["weight_carried_age_s"].clone();
        }
        if pane { acct["size_why"] = rec["size_why"].clone(); }
        // The owner names a promised reset by the account's login (its email); only its one-way digest is carried —
        // the runway account's login_digest, else the bound row's email digested here — and the pool publishes
        // member_logins (digest -> key) beside the opaque member key. The raw login never leaves the producer.
        if let Some(d) = login_digest { acct["login_digest"] = json!(d); }
        acct["credit_pct"] = json!(scale.filter(|_| worth != 0.0).map_or(0.0, |s| worth / s));
        acct["credit_unread"] = json!(unread_credit.contains(&label) || entries.iter().any(|p| n(&p["value_tokens"]).is_none()) || (worth != 0.0 && scale.is_none()));
        acct["balance_unread"] = json!(bonus_unread.contains(&label));
        acct["observed_at"] = if !arr(&live["windows"]).is_empty() { live["observed_at"].clone() } else { json!(last_ts) };
        acct["source"] = live["source"].clone();
        acct["quota_read_issue"] = live["quota_read_issue"].clone();
        acct["current"] = json!(live.as_object().is_some_and(|l| !l.is_empty()) && live["active"] == true);
        acct["refill_eligible"] = json!(usable == Some(false) && state == "exhausted" && plan_actionable(&rec, now));
        out.push(acct);
    }
    (out, data.error.clone())
}

/// The money snapshot's readings of one reader, keyed by account (the no-credential placeholder is none).
fn money_records<'a>(snap: &'a Value, reader: &str) -> BTreeMap<String, &'a Value> {
    arr(&snap["readings"]).iter().filter(|r| r["reader"] == reader && !matches!(r["account"].as_str(), None | Some("" | "00000000")))
        .map(|r| (text(&r["account"]), r)).collect()
}

fn fresh(cfg: &Cfg, rec: &Value, now: f64) -> bool { n(&rec["measured_at"]).is_some_and(|m| (0.0..=cfg.max_age_s).contains(&(now - m))) }

fn week_of<'a>(rec: &'a Value, label: &str) -> &'a Value {
    static NULL: Value = Value::Null;
    let wins: Vec<&Value> = arr(&rec["windows"]).iter().filter(|w| w["label"] == label).collect();
    if wins.len() == 1 { wins[0] } else { &NULL }
}

pub fn kimi(cfg: &Cfg, facts: &mut Facts, now: f64) -> Adapted {
    let Some(snap) = facts.money.clone() else { return (vec![], Some("Kimi watch-pass facts absent".into())) };
    let (points, recs) = (history_points(&facts.money_rows, "7d", KIMI_READER, &MONEY_READ), money_records(&snap, KIMI_READER));
    if recs.is_empty() { return (vec![], Some(NO_ACCOUNT.into())); }
    let mut out = Vec::new();
    for (key, rec) in recs {
        let (w, ok) = (week_of(rec, "7d"), fresh(cfg, rec, now));
        let row = bind_plan(rec, Value::Null, false, &facts.policies, now, json!({"class": rec["plan"]}));
        let history = points.get(&key).cloned().unwrap_or_default();
        facts.series.insert(key.clone(), history.clone());
        let label = format!("kimi {key}");
        let breaks = crate::modes::multiplier_ends(&cfg.settings, "kimi", Some(&key), Some(&label), None);
        let (rate, mut why) = paced_rate(cfg, &history, now, ok, "Kimi reading stale or absent", &breaks);
        let status = rec["status"].as_str().unwrap_or_default();
        let usable = match (ok, status) { (true, "ok") => Some(true), (true, "exhausted") => Some(false), _ => None };
        let unread = (ok && !MONEY_READ.contains(&status)).then(|| format!("kimi usage unread: {} ({status})", kimi_unread(&rec["error"])));
        if unread.is_some() && rate.is_none() { why = unread.clone(); }
        let mut acct = bound_account(&row, &format!("kimi {key}"), &key, vec![window(&json!("7d"), ok.then(|| n(&w["used_percent"])).flatten(), n(&w["reset_at"]), rate, why)],
            "kimi pool", usable, plan_actionable(&row, now), unread, json!({}), arr(&rec["families"]).to_vec(), None, Some(true),
            evidence_until(cfg, &history, now, n(&rec["measured_at"]), cfg.max_age_s));
        acct["refill_eligible"] = json!(false);
        out.push(acct);
    }
    (out, None)
}

fn kimi_unread(error: &Value) -> String {
    match error.as_str().unwrap_or_default() {
        "no-usage-data" => "the vendor's usage reply for this coding key is empty: it reports no quota".into(),
        "schema" => "the vendor's usage reply is not the shape the official kimi client reads".into(),
        "quota-unavailable" => "the vendor's usage reply names no quota window with a reset ahead".into(),
        "auth" => "the vendor refused the coding key's usage read (401/403)".into(),
        "rate" => "the vendor rate-limited the usage read (429)".into(),
        "network" => "the usage endpoint did not answer".into(),
        other => format!("the reader says {}", if other.is_empty() { "nothing" } else { other }),
    }
}

fn devin_free(cfg: &Cfg, rec: &Value, now: f64) -> (Vec<String>, Vec<String>) {
    let strings = |v: &Value| arr(v).iter().filter_map(|s| s.as_str().map(str::to_owned)).collect::<Vec<_>>();
    if rec.get("free_families").is_some() || rec.get("free_seats").is_some() { return (strings(&rec["free_families"]), strings(&rec["free_seats"])); }
    let words = devin_free_words(cfg, now);
    (strings(&rec["families"]).into_iter().filter(|f| words.contains(f)).collect(), vec![])
}

/// The words of `evenpace.devin_free_families` in force today (`word`, or `word=YYYY-MM-DD` through that UTC day), the
/// dates stripped: the families and models that spend Devin's free meter. Each Devin pool carries them (`meter_models`),
/// so a seat lands on the meter its own model spends (crate::modes `meter_draws`).
fn devin_free_words(cfg: &Cfg, now: f64) -> Vec<String> {
    let day = super::day(now);
    cfg.devin_free_families.iter().filter_map(|w| {
        let (name, until) = w.split_once('=').unwrap_or((w, ""));
        (until.trim().is_empty() || day.as_str() <= until.trim()).then(|| name.trim().to_owned())
    }).filter(|n| !n.is_empty()).collect()
}

pub fn devin(cfg: &Cfg, facts: &mut Facts, now: f64) -> Adapted {
    let Some(snap) = facts.money.clone() else { return (vec![], Some("Devin watch-pass facts absent".into())) };
    let (week, free_points) = (history_points(&facts.money_rows, "7d", DEVIN_READER, &MONEY_READ), history_points(&facts.money_rows, DEVIN_FREE, DEVIN_READER, &MONEY_READ));
    let paid_rows: Vec<&crate::meters::MeterRow> = facts.devin_meters.iter().filter(|r| r.pool == "paid").collect();
    let free_rows: Vec<&crate::meters::MeterRow> = facts.devin_meters.iter().filter(|r| r.pool == "free").collect();
    let paid_points: BTreeMap<String, BTreeMap<String, Vec<Point>>> = paid_rows.iter().filter(|r| r.field != "7d")
        .map(|r| (r.field.clone(), history_points(&facts.money_rows, &r.field, DEVIN_READER, &MONEY_READ))).collect();
    let mut out = Vec::new();
    for (key, rec) in money_records(&snap, DEVIN_READER) {
        let (w, ok) = (week_of(rec, "7d"), fresh(cfg, rec, now));
        let paid_meters = crate::meters::money_record_meters(rec, &paid_rows, now, cfg.max_age_s, None);
        let can = crate::meters::can_work(&paid_meters, now);
        let (paid_wall, proven) = ((ok && can["paid"]["can"] == false).then(|| text(&can["paid"]["why"])), rec["plan_proven"] == true);
        let paid_until = paid_wall.as_ref().and_then(|_| n(&can["paid"]["until"])).filter(|u| *u > now);
        let row = bind_plan(rec, rec["plan_member"].clone(), proven, &facts.policies, now, json!({"class": rec["plan"]}));
        let policy = row["effective_plan"].clone();
        let mut history = week.get(&key).cloned().unwrap_or_default();
        if policy["state"] == "active" {
            let epoch: Vec<Value> = facts.money_rows.iter().filter(|r| r["account"] == key.as_str() && r["plan_epoch"] == policy["epoch"]).cloned().collect();
            history = history_points(&epoch, "7d", DEVIN_READER, &MONEY_READ).remove(&key).unwrap_or_default();
            history.retain(|p| n(&policy["effective_from"]).is_none_or(|f| p.0 >= f));
        }
        facts.series.insert(key.clone(), history.clone());
        let label = format!("devin {key}");
        let breaks = crate::modes::multiplier_ends(&cfg.settings, "devin", Some(&key), Some(&label), None);
        let (rate, why) = paced_rate(cfg, &history, now, ok, "Devin reading stale or absent", &breaks);
        let (free_fams, free_seats) = devin_free(cfg, rec, now);
        // One account split by model: each meter's pool names its catalog pool word and the free words in force, so a seat
        // reads the meter its model spends even under a name the reader's credential directories do not carry.
        let (split, meter_models) = (!free_fams.is_empty() || !free_seats.is_empty(), devin_free_words(cfg, now));
        let paid_seats: Vec<String> = arr(&rec["seats"]).iter().filter_map(Value::as_str)
            .filter(|s| !free_seats.iter().any(|f| f == s)).map(str::to_owned).collect();
        let free_drawn = free_seats.clone();
        let paid: Vec<Value> = arr(&rec["families"]).iter().filter(|f| !free_fams.contains(&text(f))).cloned().collect();
        let status = rec["status"].as_str().unwrap_or_default();
        let (mut usable, mut reason) = (match (ok, status) { (true, "ok") if proven => Some(true), (true, "exhausted") => Some(false), _ => None }, None);
        if let Some(wall) = paid_wall { (usable, reason) = (Some(false), Some(format!("walled: {wall}"))); }
        else if paid_meters.iter().any(|m| m["awaiting_probe"] == true) {
            let said: Vec<String> = paid_meters.iter().filter(|m| m["awaiting_probe"] == true).map(|m| format!("the {} meter {}", text(&m["name"]), text(&m["why"]))).collect();
            (usable, reason) = (None, Some(said.join("; ")));
        }
        let name = match rec["plan"].as_str() {
            Some(p) if !p.is_empty() && policy["class"] == p => format!("devin pool, Devin's status API reads plan {p}"),
            _ => format!("devin {} pool", policy["class"].as_str().or(rec["account"].as_str()).unwrap_or("?").to_lowercase()),
        };
        let actionable = plan_actionable(&row, now);
        if !paid.is_empty() || (free_fams.is_empty() && free_seats.is_empty()) {
            let wins = paid_meters.iter().map(|m| {
                let field = text(&m["field"]);
                if field == "7d" { return window(&json!("7d"), ok.then(|| n(&w["used_percent"])).flatten(), n(&w["reset_at"]), rate, why.clone()); }
                let mpoints = paid_points.get(&field).and_then(|p| p.get(&key)).cloned().unwrap_or_default();
                let (mrate, mwhy) = paced_rate(cfg, &mpoints, now, ok, "Devin reading stale or absent", &breaks);
                window(&json!(field), ok.then(|| n(&m["used_pct"])).flatten(), n(&m["reset_at"]), mrate, if m["state"] == "READ" { mwhy } else { m["why"].as_str().map(str::to_owned) })
            }).collect();
            let mut acct = bound_account(&row, &format!("devin {key}"), &key, wins, &name, usable, actionable, reason, json!({}), paid, None, Some(true),
                evidence_until(cfg, &history, now, n(&rec["measured_at"]), cfg.max_age_s));
            acct["observed_at"] = rec["measured_at"].clone();
            acct["refill_eligible"] = json!(ok && proven && status == "exhausted");
            if !paid_seats.is_empty() { acct["drawn_by"] = json!(paid_seats); }
            if split { acct["meter"] = json!("paid"); acct["meter_models"] = json!(meter_models); }
            // A paid meter at 100% with its reset ahead walls the account until that reset: the reader's wall, dated.
            if let Some(until) = paid_until { acct["walled_until"] = json!(until); }
            out.push(acct);
        }
        if !free_fams.is_empty() || !free_seats.is_empty() {
            let (fpoints, fkey) = (free_points.get(&key).cloned().unwrap_or_default(), format!("{key}:{DEVIN_FREE}"));
            facts.series.insert(fkey.clone(), fpoints.clone());
            let (frate, fwhy) = paced_rate(cfg, &fpoints, now, ok, "Devin reading stale or absent", &breaks);
            // Read through the catalog like the paid meters: past its stated reset a 100% is UNKNOWN until the next probe,
            // never a wall that names no time.
            let free_meter = crate::meters::money_record_meters(rec, &free_rows, now, cfg.max_age_s, None).pop().unwrap_or(Value::Null);
            let (fused, freset) = (ok.then(|| n(&free_meter["used_pct"])).flatten(), n(&free_meter["reset_at"]).filter(|r| *r > now));
            let fusable = fused.map(|u| u < 100.0);
            let fwall = if free_meter["awaiting_probe"] == true { Some(format!("the free-limit meter {}", text(&free_meter["why"]))) } else {
                (fusable == Some(false)).then(|| freset.map_or_else(|| "the free-limit meter is walled".into(), |r| format!("the free-limit meter is walled until {}", super::epoch_ts(r))))
            };
            let mut families: Vec<String> = free_fams.into_iter().chain(free_seats).collect();
            families.sort(); families.dedup();
            let mut acct = bound_account(&row, &format!("devin {key} {DEVIN_FREE}"), &fkey, vec![window(&json!(DEVIN_FREE), fused, freset, frate, fwhy.or(fwall.clone()))],
                &format!("{name} (free-limit meter)"), fusable, actionable, fwall, json!({}), families.into_iter().map(Value::from).collect(), None, Some(true),
                evidence_until(cfg, &fpoints, now, n(&rec["measured_at"]), cfg.max_age_s));
            acct["observed_at"] = rec["measured_at"].clone();
            acct["pace_hours"] = json!(1.0); acct["refill_eligible"] = json!(false);
            if !free_drawn.is_empty() { acct["drawn_by"] = json!(free_drawn); }
            acct["meter"] = json!(crate::modes::FREE_METER);
            acct["meter_models"] = json!(meter_models);
            // Devin's status answer dates no free-limit reset; the meter catalog's row states the rule that dates it, said in
            // place of UNKNOWN.
            if freset.is_none() {
                if let Some(row) = facts.devin_meters.iter().find(|r| r.field == DEVIN_FREE) { acct["reset_rule"] = json!(row.reset_rule()); }
            }
            // The free-limit meter is Devin's own refusal line with its stated reset: a wall until then, never a low reading.
            if let (Some(false), Some(until)) = (fusable, freset) { acct["walled_until"] = json!(until); }
            out.push(acct);
        }
    }
    (out, None)
}

fn quota_read_issue(why: &Value, age_s: Option<f64>) -> Value {
    why.as_str().map_or(Value::Null, |why| json!({"why": why, "age_s": age_s}))
}

/// Use the same latest-answer and display-only last-good interpretation as the usage reader.
pub fn orca_readings(cfg: &Cfg, rec: &Value, lines: &[Value], now: f64) -> BTreeMap<String, Value> {
    let asked = 3600.0_f64.max(cfg.orca_max_age_s);
    orcaread::account_readings(Some(rec), lines, &cfg.settings, now).into_iter().map(|(address, mut reading)| {
        let age = n(&reading["age_s"]);
        // An idle pane's event dependency is not a failed read while the host is still asking.
        let pane_idle = reading["active"] == false && orcaread::pane_event(reading.get("why"))
            && age.is_some_and(|s| s <= asked);
        if !pane_idle { reading["quota_read_issue"] = quota_read_issue(&reading["why"], age); }
        (address, reading)
    }).collect()
}

pub fn longtail(cfg: &Cfg, facts: &mut Facts, now: f64, provider: &str) -> Adapted {
    let Some(rec) = facts.orca.clone() else { return (vec![], Some("pane host usage record absent (the reader has not run)".into())) };
    let reading = &rec["families"][provider];
    // The pane host answered and lists none of this provider: nothing is set up, unless a pool of it stood before
    // (`none_set_up` in the caller), so no reason is given here.
    if !reading.is_object() { return (vec![], None); }
    let age = orcaread::reading_age(Some(reading), n(&rec["at"]), now);
    let stale = orcaread::reading_why(Some(reading), age, cfg.orca_max_age_s, Some(now));
    let (observed, hours, mut out) = (n(&reading["updated_at"]), cfg.window_h(provider), Vec::new());
    for (group, meters) in orcaread::groups_of(reading) {
        let lower = group.to_lowercase();
        let (key, mut wins, mut walled) = (measured_key(&format!("{provider}:{lower}")), Vec::new(), Vec::new());
        let breaks = crate::modes::multiplier_ends(&cfg.settings, provider, Some(&key), Some(&lower), None);
        for m in &meters {
            let mut points = history_points(&facts.longtail_rows, &text(&m["label"]), provider, &["ok"]).remove(&group).unwrap_or_default();
            if let (None, Some(o), Some(u)) = (&stale, observed, n(&m["used_pct"])) {
                if points.last().is_none_or(|p| o > p.0) { points.push((o, u, n(&m["reset_at"]))); }
            }
            let (rate, why) = if stale.is_none() { window_rate(cfg, &points, now, &breaks) } else { (None, stale.clone()) };
            let used = stale.is_none().then(|| n(&m["used_pct"])).flatten();
            wins.push(window(&m["label"], used, n(&m["reset_at"]), rate, why));
            if kernel::label_hours(&m["label"]) == Some(hours) { facts.series.insert(key.clone(), points); }
            if used.is_some_and(|u| u >= 100.0) { walled.push(m.clone()); }
        }
        let reason = (!walled.is_empty()).then(|| {
            let room: Vec<String> = meters.iter().filter(|m| !walled.contains(m))
                .map(|m| format!("{} {}% left", text(&m["label"]), crate::rooms::g((100.0 - n(&m["used_pct"]).unwrap_or(0.0)).max(0.0)))).collect();
            let resets: Vec<String> = walled.iter().map(|m| n(&m["reset_at"]).map_or("UNKNOWN".into(), super::epoch_ts)).collect();
            format!("the {} meter is walled until {}{}", walled.iter().map(|m| text(&m["label"])).collect::<Vec<_>>().join(", "),
                    resets.join(", "), if room.is_empty() { String::new() } else { format!("; {}", room.join(", ")) })
        });
        let usable = (stale.is_none() && reading["status"] == "ok").then_some(walled.is_empty());
        let row = bind_plan(&json!({"plan": null}), json!(format!("{provider}:{key}")), true, &facts.policies, now, json!({"class": null}));
        let (shared, series) = (cfg.shared_groups(provider).iter().any(|g| g.to_lowercase() == lower), facts.series.get(&key).cloned().unwrap_or_default());
        let mut acct = bound_account(&row, &lower, &key, wins, &format!("{lower} pool"), usable, plan_actionable(&row, now),
            reason.or(stale.clone()), json!({}), vec![], None, Some(shared), evidence_until(cfg, &series, now, observed, cfg.orca_max_age_s));
        acct["observed_at"] = json!(observed); acct["source"] = json!(orcaread::SOURCE); acct["provider"] = json!(provider);
        acct["quota_read_issue"] = quota_read_issue(&json!(stale), age);
        if !arr(&reading["buckets"]).is_empty() { acct["quota_group"] = json!(lower); }
        out.push(acct);
    }
    if provider == "antigravity" {
        out.extend(agy_accounts(cfg, facts, now, false));
    }
    (out, None)
}

/// Every agy account but the ambient one (the pane host reads that one) from the agy account meter's record (crate::agymeter, `autoswitch.agy_accounts`), each as its own pool `<group> pool <account>`, the name the meter's pools carry.
pub fn agy_accounts(cfg: &Cfg, facts: &Facts, now: f64, ambient: bool) -> Vec<Value> {
    let Some(doc) = facts.agy.as_ref() else { return vec![] };
    let (Some(rows), Some(at)) = (doc["accounts"].as_array(), n(&doc["at"])) else { return vec![] };
    let max_age = 1200.0;
    let stale = (now - at > max_age).then(|| format!("agy usage record {} old ({}s)",
                                                     super::age_dh(now - at), max_age as i64));
    let groups = crate::agymeter::logins(&cfg.settings, doc);
    let leads: std::collections::BTreeSet<&str> = groups.iter().filter_map(|g| g.first().map(String::as_str)).collect();
    rows.iter().filter(|r| ambient || r["ambient"] != true).filter_map(|r| {
        let acct = r["name"].as_str().filter(|a| !a.is_empty())?;
        if !leads.is_empty() && !leads.contains(acct) {
            return None;
        }
        let group = r["group"].as_str().filter(|g| !g.is_empty())?.to_lowercase();
        let (label, key) = (format!("{group} {acct}"), measured_key(&format!("antigravity:{group}:{acct}")));
        let remaining = n(&r["remaining"]).filter(|f| (0.0..=1.0).contains(f));
        let why = stale.clone().or_else(|| remaining.is_none().then(|| {
            r["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("not read by the last pass").to_owned()
        }));
        let used = remaining.filter(|_| why.is_none()).map(|f| round(100.0 * (1.0 - f), 1));
        let read = crate::agymeter::read_at(r, doc).unwrap_or(at);
        // A reading past its bound keeps its level for the fold to age by its read time, and says why it is old.
        let why = why.or_else(|| crate::agymeter::row_old(r, doc, now, max_age));
        let wins = vec![window(&json!("7d"), used, n(&r["resets_at"]), None, why.clone())];
        let row = bind_plan(&json!({"plan": null}), json!(format!("antigravity:{key}")), true, &facts.policies, now, json!({"class": null}));
        let usable = why.is_none().then(|| used.is_some_and(|u| u < 100.0));
        // A detail pool, never a second shared one: the family's shared pool (and so its census, burn/read.rs pools_doc)
        // stays the one the pane host reads, and the board's reading replaces this one with the meter's own (agymeter).
        let mut a = bound_account(&row, &label, &key, wins, &format!("{group} pool {acct}"), usable, plan_actionable(&row, now),
                                  why, json!({}), vec![], None, Some(false), Some(read + max_age));
        a["observed_at"] = json!(read);
        a["source"] = json!(r["source"].as_str().map_or_else(|| if doc["source"] == "orca" { format!("orca account list ({acct})") }
                                                                  else { format!("agy usage --json ({acct})") }, str::to_owned));
        a["provider"] = json!("antigravity");
        a["quota_group"] = json!(group);
        a["account"] = json!(acct);
        Some(a)
    }).collect()
}
