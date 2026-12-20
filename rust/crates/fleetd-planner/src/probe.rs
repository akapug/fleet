//! A rule HOLDS when any matching row trips it, is CLEAR when every candidate row read and none trips, and is UNKNOWN when
//! any candidate yields no metric or its source did not read: an UNKNOWN never writes, never clears (a reading that did
//! not read is never a measured clear). Per target, a holding rule writes its cap word (the lowest numeric cap of the
//! rules that hold, `premise=capacity-rule-<rule>`, valid to the owner's day `capacity.rule_word_days` ahead) unless a
//! word the probe did not write stands; every rule clear restores the owning rule's `restore` (or removes the word);
//! with no malformed rule, a probe-owned word no rule governs any longer is removed.
//!
//! A rule that follows seats (`target=native-seats`) writes a CEILING instead (`subagent_cap.ceiling`, capacity.rs): it
//! carries the instant of the reset it was judged by and ends then by itself, at its readers. An UNKNOWN lifts it, so a
//! window that is over, a stale account and a seat moved to an account that does not read hold nothing. A census that did
//! not read, or a seat not running, keeps it until that reset. Each write goes through
//! `fleet capacity set`'s own door (capverbs.rs) and one line to the fleet intent log (`home.intent_log_file`).
//!
//! A rule over proxy seats (`target=proxy-seats`, `source=proxy`, `cap=step`) writes a ceiling too: every seat whose proxy
//! answered a request in the last `capacity.refusal_window_min`, judged by its own count of rate refusals there (the 429s
//! that refused its per-minute, model or key rate; never an overload, a usage or quota wall, or fleet's own key gate). A
//! holding rule bounds the seat one `capacity.refusal_step_lanes` under its door's cap before any ceiling, never under one
//! lane, so a second pass steps from the same base: one step, never a ratchet. Under the rule's count a refusal still in
//! the window keeps the ceiling it wrote, so a lull between two bursts of one episode never lets go; a window with no
//! refusal lifts it: the quiet window is the step back up. A seat that went quiet is a measured 0 of 0 only if the ledger
//! read. An unread ledger neither lifts nor restates the ceiling: it expires a window after the last valid pass.

#[cfg(test)]
mod read_budget;
#[cfg(test)]
mod refusal_replay;

use crate::capverbs;
use crate::settings::Settings;
use crate::{Caller, Verb};
use fleetd_bones::clock::{Body, Ctx, Outcome};
use fleetd_infra::duty::CliAnswer;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const PASS_ID: &str = "timer:pass:capacity-probe";
pub const PASS_DOC: &str = "the capacity probe: the cap rule table over the cached readings, every capacity.probe_interval_s";
pub const NATIVE_SEATS: &str = "native-seats";
/// The group target over every seat whose proxy answered in the refusal window, each judged by its own rate refusals.
pub(crate) const PROXY_SEATS: &str = "proxy-seats";
const PREMISE: &str = "capacity-rule-";
const NATIVE_FAMILY: &str = "anthropic";
const NATIVE_WINDOW: &str = "7d";
const READ_STATUSES: [&str; 2] = ["allowed", "blocked"];
const WHO: &str = "fleetd capacity probe";

fn num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite() && !v.is_boolean())
}

fn owned(premise: Option<&str>) -> bool {
    premise.is_some_and(|p| p.starts_with(PREMISE))
}

/// Only the latest raw observation per label survives a tick. Freshness, identity grouping and
/// reset decisions depend on this tick's time and settings, so never cache the verdicts.
#[derive(Default)]
struct NativeHistory {
    path: PathBuf,
    stamp: Option<fleetd_infra::tail::StatKey>,
    slot: Option<(fleetd_infra::ledger_resume::LedgerCursor, BTreeMap<String, Value>)>,
}

fn observe(best: &mut BTreeMap<String, Value>, bytes: &[u8]) {
    let Ok(row) = fleetd_infra::json::decode::<Value>(bytes) else { return };
    let Some(acct) = row["account"].as_str().filter(|a| !a.is_empty()) else { return };
    if row["provider"] != NATIVE_FAMILY { return; }
    let at = row["probed_at"].as_str().unwrap_or_default();
    if best.get(acct).is_none_or(|held| at > held["probed_at"].as_str().unwrap_or_default()) {
        best.insert(acct.to_owned(), row);
    }
}

impl NativeHistory {
    fn rows(&mut self, path: &Path, now: f64, fresh_s: f64) -> Vec<Value> {
        // The producer appends whole lines. Also catch same-length rewrites inside the cursor's
        // head and tail windows. The fold itself opens no-follow even on an unchanged tick.
        let stamp = fleetd_infra::tail::stat_key(path).ok().flatten();
        if self.path != path || !self.stamp.zip(stamp).is_some_and(|(old, new)| old == new || new.size > old.size) {
            self.slot = None;
        }
        self.path = path.to_owned();
        self.stamp = stamp;
        let tail = fleetd_infra::ledger_resume::fold_bounded(path, &mut self.slot, 64 << 20, BTreeMap::new,
            |best, _, line| observe(best, line.as_bytes()));
        let (Ok(tail), Some((_, best))) = (tail, &self.slot) else { return Vec::new() };
        if tail.is_empty() { return native_rows(best, now, fresh_s); }
        // A parseable last row counts even without a newline, but it can still change on append.
        let mut view = best.clone();
        observe(&mut view, &tail);
        native_rows(&view, now, fresh_s)
    }
}

fn native_rows(best: &BTreeMap<String, Value>, now: f64, fresh_s: f64) -> Vec<Value> {
    let mut one: BTreeMap<String, ((bool, f64), Value)> = BTreeMap::new();
    for (acct, row) in best {
        let probed = row["probed_at"].as_str().and_then(crate::stated::parse_ts_epoch);
        let status = row["status"].as_str().unwrap_or_default();
        let gauge = row["gauges"].as_array().and_then(|g| g.iter().find(|g| g["label"] == NATIVE_WINDOW));
        let util = gauge.and_then(|g| num(&g["utilization"]));
        let state = if !probed.is_some_and(|p| now - p <= fresh_s) {
            "stale".to_owned()
        } else if !READ_STATUSES.iter().any(|s| status.starts_with(s)) {
            status.split(' ').next().filter(|w| !w.is_empty()).unwrap_or("unreadable").to_owned()
        } else if util.is_none() {
            "no-window".to_owned()
        } else {
            "ok".to_owned()
        };
        let pct = util.filter(|_| state == "ok").map(|u| (u * 1000.0).round() / 10.0);
        // The 5h window and both resets, for the burn-to-reset mode (burnreset.rs) and the
        // window_5h_pct rule metric (metric() gates it on a fresh, readable row).
        let five = row["gauges"].as_array().and_then(|g| g.iter().find(|g| g["label"] == "5h"));
        let five_pct = five.and_then(|g| num(&g["utilization"])).map(|u| (u * 1000.0).round() / 10.0);
        let five_reset = five.and_then(|g| num(&g["reset"]));
        let label = acct.clone();
        let ident = row["answers_as"].as_str().or(row["email"].as_str()).map(str::to_owned)
            .unwrap_or_else(|| label.split('#').next().unwrap_or_default().to_owned());
        let ident = if ident.contains('@') { ident.trim().to_lowercase() } else { ident };
        let rank = (state == "ok" || state == "no-window", probed.unwrap_or(0.0));
        let out = json!({"state": state, "longest_pct": pct, "account": ident, "label": label, "read_at": probed,
                         "five_h_pct": five_pct, "five_h_reset": five_reset, "five_h_over": five_reset.is_some_and(|at| at <= now),
                         "week_reset": gauge.and_then(|g| num(&g["reset"]))});
        if one.get(&ident).is_none_or(|held| rank > held.0) {
            one.insert(ident, (rank, out));
        }
    }
    one.into_values().map(|(_, row)| row).collect()
}

/// The proxy source's window, in minutes (`capacity.refusal_window_min`).
fn refusal_window_min(s: &Settings) -> i64 {
    s.number("capacity.refusal_window_min").filter(|n| n.is_finite() && *n >= 1.0).unwrap_or(30.0) as i64
}

/// The ceiling a holding proxy-seats rule writes over `seat`: one `capacity.refusal_step_lanes` under the door's cap
/// before any ceiling, never under one lane. A width at one lane has nothing to step (the look reads clear); an uncapped
/// or unread width names no count to step from (UNKNOWN, which writes nothing and lifts the rule's ceiling).
fn step_down(inputs: &crate::capacity::Inputs, s: &Settings, seat: &str) -> Result<i64, (&'static str, String)> {
    use crate::capacity::Limit;
    let step = s.number("capacity.refusal_step_lanes").filter(|n| n.is_finite()).unwrap_or(1.0).max(1.0) as u64;
    let unread = |what: String| Err(("unknown", format!("its width {what}: no count to step down from")));
    match inputs.cap_before_ceilings(seat) {
        Ok(Limit::Lanes(n)) if n > 1 => Ok(n.saturating_sub(step).max(1) as i64),
        Ok(Limit::Lanes(n)) => Err(("clear", format!("its width {n} is at the floor of one lane: nothing to step down"))),
        Ok(Limit::Uncapped) => unread("reads uncapped".into()),
        Ok(Limit::Unknown) => unread("reads UNKNOWN".into()),
        Err(raised) => unread(format!("does not read ({})", raised.text)),
    }
}

/// One source's rows, or why it did not read (an UNKNOWN for every rule on it).
fn source(name: &str, s: &Settings, now: f64, history: &mut NativeHistory, root: &Path) -> Result<Vec<Value>, String> {
    match name {
        "proxy" => {
            let window = refusal_window_min(s);
            crate::proxy429::refusals(root, now, window).map(|seats| seats.into_iter()
                .map(|(seat, (refusals, requests))| json!({"seat": seat, "refusals": refusals, "requests": requests, "window_min": window}))
                .collect())
        }
        "native" => {
            let path = crate::meters::expand(&s.text("capacity.native_history"));
            Ok(history.rows(&path, now, s.number("capacity.native_fresh_s").unwrap_or(4200.0)))
        }
        "codex-pool" => Err("the codex pool budget is not judged in fleet 0.1 yet: its rows require rechecking against the native Codex pool \
                             policy, which is not read here yet".into()),
        other => Err(format!("{other} is no source")),
    }
}

fn metric(source: &str, metric: &str, row: &Value) -> Option<f64> {
    match (source, metric) {
        ("codex-pool", "bonus_credits") => num(&row["reset_credits"]["bonus"]),
        ("codex-pool", "reset_credits") => num(&row["reset_credits"]["available"]),
        ("proxy", "refusals") => num(&row["refusals"]),
        (_, "longest_pct") => num(&row["longest_pct"]),
        (_, "window_5h_pct") => num(&row["five_h_pct"])
            .filter(|_| matches!(row["state"].as_str(), Some("ok" | "no-window")) && row["five_h_over"] != true),
        _ => None,
    }
}

fn identities(source: &str, row: &Value) -> Vec<String> {
    if source == "proxy" {
        return vec![row["seat"].as_str().unwrap_or_default().to_lowercase()];
    }
    if source == "codex-pool" {
        return vec![row["email"].as_str().unwrap_or_default().to_lowercase()];
    }
    let first = row["account"].as_str().unwrap_or_default().to_lowercase();
    let label = row["label"].as_str().unwrap_or_default().split('#').next().unwrap_or_default().to_lowercase();
    let mut out = vec![first.clone()];
    if !label.is_empty() && label != first { out.push(label); }
    out
}

fn shown(source: &str, row: &Value) -> String {
    if source == "proxy" {
        return format!("{} ({} requests in {} min)", row["seat"].as_str().unwrap_or("?"), row["requests"], row["window_min"]);
    }
    let pick = if source == "codex-pool" { ["email", "account_id"] } else { ["account", "label"] };
    pick.iter().find_map(|k| row[*k].as_str().filter(|v| !v.is_empty())).unwrap_or("?").to_owned()
}

fn holds(m: f64, op: &str, v: f64) -> bool {
    match op { "lt" => m < v, "lte" => m <= v, "gt" => m > v, "gte" => m >= v, _ => m == v }
}

fn worst<'a>(pairs: &[(f64, &'a Value)], op: &str, v: f64) -> (f64, &'a Value) {
    let key = |p: &(f64, &Value)| match op { "lt" | "lte" => p.0, "gt" | "gte" => -p.0, _ => (p.0 - v).abs() };
    *pairs.iter().min_by(|a, b| key(a).total_cmp(&key(b))).expect("non-empty")
}

fn g(v: f64) -> String {
    crate::stated::g(v)
}

fn evaluate(rule: &Value, rows: &[Value]) -> (&'static str, Option<f64>, String) {
    let text = |k: &str| rule[k].as_str().unwrap_or_default().to_owned();
    let (src, met, op, value) = (text("source"), text("metric"), text("op"), rule["value"].as_f64().unwrap_or_default());
    let want = rule["account"].as_str().map(str::to_lowercase);
    let cand: Vec<&Value> = rows.iter().filter(|r| want.as_ref().is_none_or(|w| identities(&src, r).contains(w))).collect();
    let (mut read, mut unread) = (Vec::new(), Vec::new());
    for r in &cand {
        match metric(&src, &met, r) { Some(v) => read.push((v, *r)), None => unread.push(*r) }
    }
    let who = rule["account"].as_str().map_or_else(|| format!("any {src} row"), str::to_owned);
    if read.is_empty() {
        return ("unknown", None, format!("no {met} reading on {who}"));
    }
    let sign = capverbs::op_sign(&op);
    let hits: Vec<_> = read.iter().copied().filter(|(v, _)| holds(*v, &op, value)).collect();
    if !hits.is_empty() {
        let (v, row) = worst(&hits, &op, value);
        let s = if read.len() == 1 { "" } else { "s" };
        return ("holds", Some(v), format!("{} {met} {} {sign} {} (worst of {} row{s})", shown(&src, row), g(v), g(value), read.len()));
    }
    if let Some(first) = unread.first() {
        return ("unknown", None, format!("{} of {} candidate rows yield no {met} ({} unread)", unread.len(), cand.len(), shown(&src, first)));
    }
    let (v, row) = worst(&read, &op, value);
    ("clear", Some(v), format!("worst {met} {} on {} did not reach {sign} {}", g(v), shown(&src, row), g(value)))
}

/// When the window a holding rule was judged by resets: the soonest of its account's rows, None when none names one ahead.
fn window_reset(rule: &Value, rows: &[Value], now: f64) -> Option<f64> {
    let key = if rule["metric"] == "window_5h_pct" { "five_h_reset" } else { "week_reset" };
    let account = rule["account"].as_str()?.to_lowercase();
    let src = rule["source"].as_str().unwrap_or_default();
    rows.iter().filter(|r| identities(src, r).contains(&account)).filter_map(|r| num(&r[key])).filter(|at| *at > now).min_by(f64::total_cmp)
}

fn until_day(verb: &Verb, s: &Settings) -> String {
    let days = s.number("capacity.rule_word_days").unwrap_or(0.0).max(0.0) as i64;
    let zone = (Path::new(&s.text("clock.zoneinfo_dir")).to_path_buf(), s.text("clock.zone"));
    let today = crate::clock::Clock::new(verb.now, &zone.0, &zone.1);
    if days == 0 {
        return today.today();
    }
    // The owner-zone noon of the day `days` after today, so a DST hour never moves it across midnight.
    let end = today.day_end(&today.today()).unwrap_or(verb.now);
    crate::clock::Clock::new(end + 1.0 + (days - 1) as f64 * 86_400.0 + 43_200.0, &zone.0, &zone.1).today()
}

/// One line to the fleet intent log per ruling the probe moved; a log that will not write is said, never raised.
fn intent(root: &Path, s: &Settings, line: &str, now: f64) -> Option<String> {
    use std::io::Write;
    let path = root.join(crate::meters::expand(&s.text("home.intent_log_file")));
    let row = format!("{} {WHO}: {}\n", crate::clock::utc_stamp(now), line.replace(['\r', '\n'], " "));
    let wrote = path.parent().map_or(Ok(()), fleetd_infra::fs::create_private_dirs).and_then(|()| {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        let mut f = fleetd_infra::fs::open_no_follow(&path, &mut opts, true)?;
        if !f.metadata()?.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        f.write_all(row.as_bytes())
    });
    wrote.err().map(|e| format!("intent log write failed: {e}"))
}

/// Whether a census seat spends the Claude family: its register family reads claude or anthropic, or the family is
/// unread (the census placed it on the account, and an unread family is no reason to skip it). A codex seat is not:
/// its work spends the codex pool, whatever Claude login its home carries.
fn draws_claude(inputs: &crate::capacity::Inputs, seat: &str) -> bool {
    let Ok(register) = &inputs.register else { return true };
    match register.get(seat).map(|s| &s.family) {
        Some(Ok(f)) => matches!(f.to_ascii_lowercase().as_str(), "claude" | "anthropic"),
        _ => true,
    }
}

pub(crate) fn probe(verb: &Verb, dry: bool, doors: &crate::burnreset::Doors) -> Value {
    let inputs = crate::capacity::Inputs::load(verb.state_root, verb.now);
    probe_with_inputs(verb, dry, doors, &mut NativeHistory::default(), &inputs)
}

fn load_census<'a>(
    slot: &'a mut Option<Option<BTreeMap<String, Vec<Value>>>>,
    verb: &Verb,
) -> Option<&'a BTreeMap<String, Vec<Value>>> {
    slot.get_or_insert_with(|| verb.sources.rows.as_ref().map(|rows| rows())).as_ref()
}

fn probe_with_inputs(
    verb: &Verb,
    dry: bool,
    doors: &crate::burnreset::Doors,
    history: &mut NativeHistory,
    inputs: &crate::capacity::Inputs,
) -> Value {
    let mut out = json!({"at": verb.now, "dry": dry, "malformed": [], "evaluations": [], "applied": [], "held": [], "unknown": [],
                         "unchanged": [], "orphans": [], "writes": [], "errors": []});
    let push = |out: &mut Value, k: &str, v: Value| out[k].as_array_mut().expect("list").push(v);
    let s = match &inputs.settings {
        Ok(s) => s.clone(),
        Err(why) => { push(&mut out, "errors", json!(format!("the settings did not read ({why}): nothing judged"))); return out; }
    };
    let mut good = Vec::new();
    for w in s.words("capacity.rules") {
        match capverbs::parse_rule(&w) {
            Ok(r) => good.push(r),
            Err(why) => push(&mut out, "malformed", json!({"word": w, "why": why})),
        }
    }
    // Duty 2's census rows, read lazily at most once: only target=native-seats, account=own, or an active orphan ceiling needs it.
    let mut census: Option<Option<BTreeMap<String, Vec<Value>>>> = None;
    let mut cache: BTreeMap<String, Result<Vec<Value>, String>> = BTreeMap::new();
    // (rule, verdict, detail) by target; a rule that follows seats writes ceilings, in a group of its own.
    let mut by_target: BTreeMap<String, Vec<(Value, &'static str, String)>> = BTreeMap::new();
    let mut by_seat: BTreeMap<String, Vec<(Value, &'static str, String)>> = BTreeMap::new();
    for rule in &good {
        let target = rule["target"].as_str().unwrap_or_default().to_owned();
        // Every (target, account) look this rule makes. A group target is one look per seat; account=own resolves a
        // single seat's account. Both read the same mapping `fleet creds` prints (creds::account_seats).
        let mut looks: Vec<Value> = Vec::new();
        let follows = target == NATIVE_SEATS || rule["account"].as_str() == Some("own");
        if target == PROXY_SEATS {
            let src = rule["source"].as_str().unwrap_or_default().to_owned();
            let premise = format!("{PREMISE}{}", rule["name"].as_str().unwrap_or_default());
            let rows = cache.entry(src.clone()).or_insert_with(|| source(&src, &s, verb.now, history, verb.state_root));
            // Every seat the window's ledger names, and every seat this rule's ceiling stands on: a seat gone quiet reads a
            // measured 0 of 0 (the ledger read), so its ceiling is judged and lifted, never left behind.
            let mut seats: std::collections::BTreeSet<String> = inputs.ceilings.iter()
                .filter(|(_, w)| w.premise.as_deref() == Some(premise.as_str())).map(|(n, _)| n.clone()).collect();
            if let Ok(rows) = rows {
                let seen: std::collections::BTreeSet<String> = rows.iter().filter_map(|r| r["seat"].as_str().map(str::to_owned)).collect();
                for seat in seats.difference(&seen) {
                    rows.push(json!({"seat": seat, "refusals": 0, "requests": 0, "window_min": refusal_window_min(&s)}));
                }
                seats.extend(seen);
            }
            looks.extend(seats.into_iter().map(|seat| {
                let mut r = rule.clone();
                r["target"] = json!(seat);
                r["account"] = json!(seat);
                r
            }));
            if looks.is_empty() {
                let (verdict, detail) = match rows {
                    Ok(_) => ("clear", "no seat's proxy answered a request in the window"),
                    Err(why) => ("unknown", why.as_str()),
                };
                push(&mut out, "evaluations", json!({"rule": rule["name"], "target": target, "verdict": verdict, "measured": null,
                    "detail": detail}));
                continue;
            }
        } else if follows {
            let Some(rows) = load_census(&mut census, verb) else {
                push(&mut out, "evaluations", json!({"rule": rule["name"], "target": target, "verdict": "unknown", "measured": null,
                    "detail": "the seat census is not bound here: no seat is followed"}));
                continue;
            };
            let (by_account, _) = crate::creds::account_seats(rows);
            if target == NATIVE_SEATS {
                for (account, seats) in &by_account {
                    for seat in seats.iter().filter(|seat| draws_claude(inputs, seat)) {
                        let mut r = rule.clone();
                        r["target"] = json!(seat);
                        r["account"] = json!(account);
                        looks.push(r);
                    }
                }
            } else {
                match by_account.iter().find(|(_, seats)| seats.contains(&target)) {
                    Some((account, _)) => {
                        let mut r = rule.clone();
                        r["account"] = json!(account);
                        looks.push(r);
                    }
                    None => {
                        push(&mut out, "evaluations", json!({"rule": rule["name"], "target": target, "verdict": "unknown", "measured": null,
                            "detail": format!("no Claude account names a seat {target}")}));
                        continue;
                    }
                }
            }
            if looks.is_empty() {
                push(&mut out, "evaluations", json!({"rule": rule["name"], "target": target, "verdict": "unknown", "measured": null,
                    "detail": "no seat is on a Claude account"}));
                continue;
            }
        } else {
            looks.push(rule.clone());
        }
        for mut r in looks {
            let src = r["source"].as_str().unwrap_or_default().to_owned();
            let rows = cache.entry(src.clone()).or_insert_with(|| source(&src, &s, verb.now, history, verb.state_root));
            let (mut verdict, measured, mut detail) = match &*rows {
                Ok(rows) => evaluate(&r, rows),
                Err(why) => ("unknown", None, why.clone()),
            };
            let native = target == NATIVE_SEATS;
            let ceiling = native || target == PROXY_SEATS;
            let reset = rows.as_ref().ok().filter(|_| native && verdict == "holds").and_then(|rows| window_reset(&r, rows, verb.now));
            if native && verdict == "holds" && reset.is_none() {
                (verdict, detail) = ("unknown", format!("{detail}, and its window names no reset ahead"));
            }
            // The quiet window steps a seat back up: under the rule's count, a refusal still in the window keeps the ceiling
            // this rule wrote, so a lull inside one episode never lets go between two bursts.
            if ceiling && !native && verdict == "clear" && measured.is_some_and(|n| n > 0.0) {
                let premise = format!("{PREMISE}{}", r["name"].as_str().unwrap_or_default());
                let stands = inputs.ceilings.get(r["target"].as_str().unwrap_or_default())
                    .is_some_and(|w| w.premise.as_deref() == Some(premise.as_str()) && w.state != crate::words::State::Expired);
                if stands {
                    (verdict, detail) = ("holds", format!("{detail}; its ceiling stands until the window holds no refusal"));
                }
            }
            if native {
                r["until"] = json!(reset.map(crate::clock::instant));
            } else if ceiling && verdict == "holds" {
                match step_down(inputs, &s, r["target"].as_str().unwrap_or_default()) {
                    Ok(cap) => {
                        // It ends a window from this pass by itself, and a pass restates it once half of that is gone.
                        let window_s = refusal_window_min(&s) as f64 * 60.0;
                        r["cap"] = json!(cap);
                        r["until"] = json!(crate::clock::instant(verb.now + window_s));
                        r["restate_s"] = json!(window_s / 2.0);
                    }
                    Err((said, why)) => (verdict, detail) = (said, format!("{detail}, but {why}")),
                }
            }
            push(&mut out, "evaluations", json!({"rule": r["name"], "target": r["target"], "verdict": verdict, "measured": measured, "detail": detail}));
            let on = r["target"].as_str().unwrap_or_default().to_owned();
            if ceiling {
                by_seat.entry(on).or_default().push((r, verdict, detail));
            } else {
                by_target.entry(on).or_default().push((r, verdict, detail));
            }
        }
    }
    let until = until_day(verb, &s);
    // One write through `capacity set`'s own door, so the caller's authority is checked as for any word: a cap word in
    // subagent_cap.by_family, or (`ceiling`) one in subagent_cap.ceiling, which never edits the person's standing word.
    let put = |out: &mut Value, ceiling: bool, target: &str, cap: &Value, because: String, until: Option<&str>, premise: Option<&str>, rule: Option<&str>| {
        let cap_word = cap.as_i64().map_or_else(|| "default".to_owned(), |c| c.to_string());
        let kind = if ceiling { "ceiling" } else { "cap" };
        let mut entry = json!({"target": target, "cap": cap, "premise": premise, "rule": rule, "because": because});
        if ceiling { entry["ceiling"] = json!(true); }
        if dry {
            entry["dry"] = json!(true);
            push(out, "applied", entry);
            return;
        }
        let mut args = vec![target.to_owned(), cap_word.clone(), "--because".into(), because.clone()];
        if ceiling { args.push("--ceiling".into()); }
        if let Some(u) = until { args.extend(["--until".to_owned(), u.to_owned()]); }
        if let Some(p) = premise { args.extend(["--premise".to_owned(), p.to_owned()]); }
        let answer = capverbs::set(verb, &args);
        entry["rc"] = json!(answer.rc);
        push(out, "applied", entry);
        for line in answer.lines.iter().chain(&answer.notes) {
            push(out, "writes", json!(format!("  {line}")));
        }
        if answer.rc != 0 {
            let what = if ceiling { format!("ceiling {cap_word}") } else { cap_word };
            push(out, "errors", json!(format!("{target} -> {what} refused (rc {})", answer.rc)));
            return;
        }
        let moved = match (cap.is_string(), ceiling) {
            (true, true) => "ceiling removed".to_owned(),
            (true, false) => "word removed".to_owned(),
            _ => format!("{kind} {cap_word}"),
        };
        if let Some(why) = intent(verb.state_root, &s, &format!("fleet capacity probe {}: {target} -> {moved} ({because})", rule.unwrap_or("rule")), verb.now) {
            push(out, "errors", json!(why));
        }
    };
    let write = |out: &mut Value, target: &str, cap: &Value, because: String, until: Option<&str>, premise: Option<&str>, rule: Option<&str>| {
        put(out, false, target, cap, because, until, premise, rule);
    };
    let name = |r: &Value| r["name"].as_str().unwrap_or_default().to_owned();
    let follows = |premise: Option<&str>, kind: &str| {
        let owner = premise.and_then(|p| p.strip_prefix(PREMISE));
        good.iter().any(|r| r["target"] == kind && r["name"].as_str() == owner)
    };
    let mut running = |target: &str| load_census(&mut census, verb).and_then(|rows| rows.get(target)).is_some_and(|procs| !procs.is_empty());
    for (target, group) in &by_seat {
        let held = inputs.ceilings.get(target);
        let pick = group.iter().filter(|e| e.1 == "holds" && e.0["cap"].is_i64()).min_by_key(|e| e.0["cap"].as_i64());
        // The two sources share one ceiling word. A look by the other source must not lift or loosen a
        // still-live ceiling whose own ledger or census is missing. A stricter measured cap still wins.
        if let Some(h) = held.filter(|h| h.state != crate::words::State::Expired) {
            let premise = h.premise.as_deref();
            let unseen = (follows(premise, PROXY_SEATS) && cache.get("proxy").is_some_and(Result::is_err))
                || (follows(premise, NATIVE_SEATS) && !group.iter().any(|e| e.0["source"] == "native") && !running(target));
            if unseen && pick.is_none_or(|e| e.0["cap"].as_i64() >= h.cap) {
                push(&mut out, "held", json!({"target": target, "word": h.word, "detail": "no fresh source for this ceiling; keeping its original expiry"}));
                continue;
            }
        }
        if let Some(h) = held.filter(|h| !owned(h.premise.as_deref()) && h.state != crate::words::State::Expired) {
            push(&mut out, "held", json!({"target": target, "word": h.word, "detail": format!(
                "a ceiling not written by the probe stands ({})", h.premise.as_deref().unwrap_or("no premise"))}));
        } else if let Some((rule, _, detail)) = pick {
            let (cap, premise) = (&rule["cap"], format!("{PREMISE}{}", name(rule)));
            let until = rule["until"].as_str();
            let restate = rule["restate_s"].as_f64();
            if held.is_some_and(|h| h.cap == cap.as_i64() && h.premise.as_deref() == Some(premise.as_str())
                && (h.valid_until.as_deref() == until || restate.is_some_and(|half| h.ends.is_some_and(|end| end - verb.now >= half)))) {
                push(&mut out, "unchanged", json!({"target": target, "detail": format!("the ceiling word {} already reads {cap}", held.map(|h| h.word.as_str()).unwrap_or_default())}));
            } else {
                put(&mut out, true, target, cap, format!("capacity rule {}: {detail}", name(rule)), until, Some(&premise), Some(&name(rule)));
            }
        } else {
            // No window read now holds this seat: an owned ceiling goes, whether the reading cleared or did not read.
            let unread: Vec<_> = group.iter().filter(|e| e.1 == "unknown").map(|e| e.2.clone()).collect();
            let said: Vec<_> = group.iter().map(|e| e.2.clone()).collect();
            if !unread.is_empty() {
                push(&mut out, "unknown", json!({"target": target, "detail": unread.join("; ")}));
            }
            if held.is_some() {
                let why = match (unread.is_empty(), group[0].0["source"] == "proxy") {
                    (true, _) => "the reading cleared",
                    (false, true) => "lifted, a reading that does not read holds no seat",
                    (false, false) => "lifted, an account that does not read holds no seat",
                };
                let rule = name(&group[0].0);
                put(&mut out, true, target, &json!("default"), format!("capacity rule {rule}: {why} ({})", said.join("; ")), None, None, Some(&rule));
            } else if unread.is_empty() {
                push(&mut out, "unchanged", json!({"target": target, "detail": "clear; no ceiling word stands"}));
            }
        }
    }
    for (target, group) in &by_target {
        let held = inputs.words.get(target);
        let hold: Vec<_> = group.iter().filter(|e| e.1 == "holds").collect();
        let unk: Vec<_> = group.iter().filter(|e| e.1 == "unknown").collect();
        if !hold.is_empty() {
            let pick = hold.iter().filter(|e| e.0["cap"].is_i64()).min_by_key(|e| e.0["cap"].as_i64()).copied();
            let (desired, pick) = match pick { Some(p) => (p.0["cap"].clone(), p), None => (json!("default"), hold[0]) };
            if let Some(h) = held.filter(|h| !owned(h.premise.as_deref())) {
                push(&mut out, "held", json!({"target": target, "word": h.word, "detail": format!(
                    "a ruling not written by the probe stands ({}); {} left unapplied", h.premise.as_deref().unwrap_or("no premise"), capverbs::plain(&desired))}));
                continue;
            }
            let because = format!("capacity rule {}: {}", name(&pick.0), pick.2);
            if desired.is_string() {
                if held.is_none() {
                    push(&mut out, "unchanged", json!({"target": target, "detail": "no word stands; nothing to remove"}));
                    continue;
                }
                write(&mut out, target, &desired, because, None, None, Some(&name(&pick.0)));
            } else if held.is_some_and(|h| h.state == crate::words::State::Active && h.cap == desired.as_i64() && h.valid_until.as_deref() == Some(until.as_str())) {
                push(&mut out, "unchanged", json!({"target": target, "detail": format!("the probe word {} already reads {}", held.map(|h| h.word.as_str()).unwrap_or_default(), desired)}));
            } else {
                let premise = format!("{PREMISE}{}", name(&pick.0));
                write(&mut out, target, &desired, because, Some(&until), Some(&premise), Some(&name(&pick.0)));
            }
        } else if !unk.is_empty() {
            let detail: Vec<_> = unk.iter().map(|e| e.2.clone()).collect();
            push(&mut out, "unknown", json!({"target": target, "detail": detail.join("; ")}));
        } else if let Some(h) = held.filter(|h| owned(h.premise.as_deref())) {
            let owner = h.premise.as_deref().unwrap_or_default().trim_start_matches(PREMISE).to_owned();
            let ruler = group.iter().find(|e| name(&e.0) == owner).unwrap_or(&group[0]);
            let restore = ruler.0["restore"].clone();
            let clear: Vec<_> = group.iter().map(|e| e.2.clone()).collect();
            if restore.is_i64() && h.state == crate::words::State::Active && h.cap == restore.as_i64() && h.valid_until.as_deref() == Some(until.as_str()) {
                push(&mut out, "unchanged", json!({"target": target, "detail": format!("the restored cap {restore} already stands")}));
            } else {
                let what = if restore.is_string() { "the default precedence".to_owned() } else { format!("cap {restore}") };
                let because = format!("capacity rule {}: the reading cleared ({}) — restoring {what}", name(&ruler.0), clear.join("; "));
                let (u, p) = if restore.is_string() { (None, None) } else { (Some(until.as_str()), h.premise.as_deref()) };
                write(&mut out, target, &restore, because, u, p, Some(&name(&ruler.0)));
            }
        } else {
            push(&mut out, "unchanged", json!({"target": target, "detail": "clear; no probe word stands"}));
        }
    }
    let (burn, burn_writes) = crate::burnreset::judge(verb, dry, inputs, &s, || cache.remove("native").unwrap_or_else(|| source("native", &s, verb.now, history, verb.state_root)), doors);
    for w in burn_writes {
        let u = w.cap.is_i64().then_some(until.as_str());
        write(&mut out, &w.target, &w.cap, w.because, u, w.premise.as_deref(), Some("burn-to-reset"));
    }
    for e in burn["errors"].as_array().into_iter().flatten() {
        push(&mut out, "errors", e.clone());
    }
    out["burn_to_reset"] = burn;
    if out["malformed"].as_array().is_some_and(Vec::is_empty) {
        // A malformed table stands the orphan sweep down: a word whose rule a typo broke must not be freed.
        let orphans: Vec<_> = inputs.words.iter().filter(|(n, w)| !by_target.contains_key(*n) && owned(w.premise.as_deref()))
            .map(|(n, w)| (n.clone(), w.word.clone())).collect();
        for (target, word) in orphans {
            push(&mut out, "orphans", json!({"target": target, "word": word}));
            write(&mut out, &target, &json!("default"), format!("capacity rule table: no rule governs {target} any longer"), None, None, None);
        }
    }
    // A ceiling no look reached: its rule is gone, its window has reset, or its seat runs where no Claude account is read
    // for it. A seat that is down, or a census that did not read, keeps its ceiling until the reset it carries.
    if out["malformed"].as_array().is_some_and(Vec::is_empty) {
        for (target, w) in inputs.ceilings.iter().filter(|(n, w)| owned(w.premise.as_deref()) && !by_seat.contains_key(*n)) {
            // Only the rule its premise names keeps a ceiling: a renamed or deleted rule frees it.
            let premise = w.premise.as_deref();
            let why = if !follows(premise, NATIVE_SEATS) && !follows(premise, PROXY_SEATS) {
                format!("no rule follows {target} any longer")
            } else if w.state == crate::words::State::Expired {
                format!("the window {target} was held by has reset")
            } else if running(target) {
                format!("lifted, no Claude account reads for {target}, which runs now")
            } else {
                continue;
            };
            push(&mut out, "orphans", json!({"target": target, "word": w.word, "ceiling": true}));
            put(&mut out, true, target, &json!("default"), format!("capacity rule table: {why}"), None, None, None);
        }
    }
    out
}

fn lines(got: &Value) -> Vec<String> {
    let list = |k: &str| got[k].as_array().cloned().unwrap_or_default();
    let t = |v: &Value, k: &str| capverbs::plain(&v[k]);
    let n = list("evaluations").len();
    let mut out = vec![format!("fleet capacity probe — {}, {n} rule{} evaluated{}", crate::clock::utc_stamp(got["at"].as_f64().unwrap_or_default()),
                               if n == 1 { "" } else { "s" }, if got["dry"] == true { " (dry — nothing written)" } else { "" })];
    out.extend(list("malformed").iter().map(|w| format!("  MALFORMED rule {:?}: {}", t(w, "word"), t(w, "why"))));
    out.extend(list("evaluations").iter().map(|e| format!("  {} [{} -> {}] {}", t(e, "verdict").to_uppercase(), t(e, "rule"), t(e, "target"), t(e, "detail"))));
    out.extend(list("applied").iter().map(|a| format!("  {}{} -> {} ({})", if a["dry"] == true { "WOULD write " } else { "wrote " }, t(a, "target"),
        match (a["cap"].is_string(), a["ceiling"] == true) {
            (true, true) => "ceiling removed".to_owned(),
            (true, false) => "word removed".to_owned(),
            (false, ceiling) => format!("{} {}", if ceiling { "ceiling" } else { "cap" }, a["cap"]),
        }, t(a, "because"))));
    out.extend(list("held").iter().map(|h| format!("  HELD {}: {}", t(h, "target"), t(h, "detail"))));
    out.extend(list("unknown").iter().map(|u| format!("  UNKNOWN {}: {}", t(u, "target"), t(u, "detail"))));
    out.extend(list("orphans").iter().map(|o| format!("  ORPHAN {}: removed {}", t(o, "target"), t(o, "word"))));
    out.extend(list("unchanged").iter().map(|u| format!("  unchanged {}: {}", t(u, "target"), t(u, "detail"))));
    out.extend(crate::burnreset::lines(&got["burn_to_reset"]));
    out.extend(list("errors").iter().map(|e| format!("  ERROR {}", capverbs::plain(e))));
    out.extend(list("writes").iter().map(capverbs::plain));
    out
}

/// `fleet capacity probe [--dry] [--json]`.
pub(crate) fn serve(verb: &Verb, rest: &[String]) -> CliAnswer {
    if rest.iter().any(|a| a == "--install-timer") {
        return CliAnswer::refuse(2, "fleet capacity probe --install-timer: the probe is fleetd's own tick here, every capacity.probe_interval_s; no unit is written".into());
    }
    if let Some(bad) = rest.iter().find(|a| !["--dry", "--json"].contains(&a.as_str())) {
        return CliAnswer::refuse(2, format!("fleet capacity probe: unknown option {bad} (capacity probe [--dry] [--json])"));
    }
    let got = probe(verb, rest.iter().any(|a| a == "--dry"), &crate::burnreset::Doors::default());
    let rc = if got["errors"].as_array().is_some_and(|e| !e.is_empty()) { 1 } else { 0 };
    if rest.iter().any(|a| a == "--json") {
        return CliAnswer::out(rc, vec![String::from_utf8_lossy(&fleetd_infra::json::encode(&got).unwrap_or_default()).into_owned()]);
    }
    CliAnswer::out(rc, lines(&got))
}

pub struct Pass {
    root: PathBuf,
    history: NativeHistory,
    /// The tell and owner push the burn-to-reset mode delivers its wake rows and notice through.
    doors: crate::burnreset::Doors,
    /// Duty 2's live census rows, so a rule that follows seats reads the account each seat is on now; unbound, no
    /// seat is followed and that rule reads UNKNOWN.
    rows: Option<crate::seatlive::RowsReader>,
}

impl Pass {
    pub(crate) fn new(root: &Path, doors: crate::burnreset::Doors, rows: Option<crate::seatlive::RowsReader>) -> Pass {
        Pass { root: root.to_path_buf(), history: NativeHistory::default(), doors, rows }
    }

    fn every_from(s: &Settings) -> Duration {
        let raw = s.number("capacity.probe_interval_s").unwrap_or(300.0);
        let secs = if raw.is_finite() { raw.clamp(1.0, 86_400.0) } else { 300.0 };
        fleetd_infra::time::safe_duration_secs(secs)
    }

    pub(crate) fn every(root: &Path) -> Duration {
        let s = Settings::load(root).unwrap_or_else(|_| Settings::empty());
        Self::every_from(&s)
    }
}

impl Body for Pass {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let inputs = crate::capacity::Inputs::load(&self.root, now);
        ctx.wake_in(inputs.settings.as_ref().map_or_else(|_| Self::every_from(&Settings::empty()), Self::every_from));
        let sources = crate::board::Sources { rows: self.rows.clone(), ..Default::default() };
        let caller = Caller { principal: "fleetd".into(), seat: None, name: Some(WHO.into()), capabilities: vec!["settings.set".into()] };
        let verb = Verb { state_root: &self.root, caller, stdin: None, now, sources: &sources, deadline: None };
        let got = probe_with_inputs(&verb, false, &self.doors, &mut self.history, &inputs);
        let mut errors: Vec<String> = got["errors"].as_array().into_iter().flatten().map(capverbs::plain).collect();
        let moved = got["applied"].as_array().is_some_and(|a| !a.is_empty());
        if moved {
            ctx.emit("capacity.probe", "capacity-probe", json!({"applied": got["applied"], "errors": errors}));
        }
        // The same clock tells each time-bounded word's owners before and when it ends (capexpiry.rs).
        // Reuse `inputs` when `probe` made no settings write; reload only when `probe` applied a change.
        let expiry = if moved {
            crate::capexpiry::pass(&self.root, now, &self.doors)
        } else {
            crate::capexpiry::pass_with_inputs(&self.root, &inputs, &self.doors)
        };
        let told = match expiry {
            Ok(rec) => {
                errors.extend(rec["errors"].as_array().into_iter().flatten().map(capverbs::plain));
                rec["told"].as_array().cloned().unwrap_or_default()
            }
            Err(why) => {
                errors.push(why);
                Vec::new()
            }
        };
        if !told.is_empty() {
            ctx.emit("capacity.expiry", "capacity-expiry", json!({"told": told}));
        }
        let moved = moved || !told.is_empty();
        match (moved, errors.is_empty()) {
            (_, false) => Outcome::Failed(errors.join("; ")),
            (true, true) => Outcome::Changed,
            (false, true) => Outcome::Unchanged,
        }
    }
}

#[cfg(test)]
mod audit16_tests {
    use super::*;

    #[test]
    fn audit16_intent_refuses_symlink() {
        let dir = std::env::temp_dir().join(format!("g5probe-intent-sym-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let s = Settings::empty();
        let log_path = root.join(crate::meters::expand(&s.text("home.intent_log_file")));
        if let Some(parent) = log_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "keep\n").unwrap();
        std::os::unix::fs::symlink(&victim, &log_path).unwrap();

        let err = intent(&root, &s, "test line", 1000.0);
        let after = std::fs::read_to_string(&victim).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(err.is_some(), "probe::intent must refuse symlink at intent log path");
        assert_eq!(after, "keep\n", "probe::intent must never append through symlink");
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn intent_writes_multiline_text_as_one_record() {
        let dir = std::env::temp_dir().join(format!(
            "g5-w2-probe-crlf-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let s = Settings::empty();

        let err = intent(&root, &s, "first paragraph\r\nsecond paragraph", 1_700_000_000.0);
        assert!(err.is_none(), "intent should write cleanly: {err:?}");
        let log_path = root.join(crate::meters::expand(&s.text("home.intent_log_file")));
        let content = std::fs::read_to_string(&log_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        assert!(!content.contains('\r'), "intent log must not contain carriage returns");
        assert_eq!(content.lines().count(), 1, "intent log must emit a single line");
    }

    #[test]
    fn pass_every_clamps_huge_interval_setting() {
        let dir = std::env::temp_dir().join(format!(
            "g5-w2-probe-every-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = json!({"capacity.probe_interval_s": 1e30});
        std::fs::write(dir.join(crate::settings::OVERRIDES), cfg.to_string()).unwrap();

        let d = Pass::every(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(d <= Duration::from_secs(86_400), "Pass::every must clamp huge interval, got {d:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Caller;
    use std::sync::Arc;

    fn scratch(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("probe-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn home(root: &Path, label: &str, email: &str) -> std::path::PathBuf {
        let dir = root.join(format!("homes/{label}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(".claude.json"), json!({"oauthAccount": {"emailAddress": email}}).to_string()).unwrap();
        dir
    }

    fn history_row(account: &str, five_h: f64, now: f64) -> String {
        let probed = fleetd_infra::time::UtcTimestamp::from_unix_parts(now as i64 - 60, 0).unwrap().format_utc_seconds();
        json!({"provider": "anthropic", "account": account, "probed_at": probed, "status": "allowed",
               "gauges": [{"label": "7d", "utilization": 0.10, "reset": now + 3.0 * 86400.0},
                          {"label": "5h", "utilization": five_h, "reset": now + 3600.0}]}).to_string()
    }

    #[test]
    fn the_5h_ceiling_bounds_a_seat_own_word_and_lets_go_after_the_reset() {
        let root = scratch("ceiling");
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let acct = "shared@example.org";
        let h = home(&root, "seat-a", acct);
        let history = root.join("native-usage-history.jsonl");
        std::fs::write(&history, format!("{}\n", history_row(acct, 0.85, now))).unwrap();
        std::fs::write(root.join("settings.json"), json!({
            "capacity.rules": [format!("name=native-5h-ceiling:target={NATIVE_SEATS}:source=native:metric=window_5h_pct:op=gte:value=80:cap=0:restore=default:account=own")],
            "capacity.native_history": history.to_string_lossy(),
            "subagent_cap.by_family": ["seat-a=3"],
        }).to_string()).unwrap();
        let rows: BTreeMap<String, Vec<Value>> = BTreeMap::from([("seat-a".to_owned(), vec![json!({"cli": "claude", "home": h})])]);
        let sources = crate::board::Sources { rows: Some(Arc::new(move || rows.clone())), ..Default::default() };
        let caller = Caller { principal: "fleetd".into(), seat: None, name: Some("probe-test".into()), capabilities: vec!["settings.set".into()] };
        let verb = Verb { state_root: &root, caller, stdin: None, now, sources: &sources, deadline: None };

        let dry = probe(&verb, true, &crate::burnreset::Doors::default());
        assert!(dry["evaluations"].as_array().unwrap().iter().any(|e| e["target"] == "seat-a" && e["verdict"] == "holds"), "{dry}");
        assert!(dry["applied"].as_array().unwrap().iter().any(|a| a["ceiling"] == true && a["cap"] == 0), "{dry}");

        let live = probe(&verb, false, &crate::burnreset::Doors::default());
        assert_eq!(live["errors"].as_array().unwrap().len(), 0, "{live}");
        let door = crate::capacity::Inputs::load(&root, now).door("seat-a").unwrap();
        assert_eq!(door.cap, crate::capacity::Limit::Lanes(0), "{door:?}");
        let words = crate::capacity::Inputs::load(&root, now).words;
        assert_eq!(words.get("seat-a").and_then(|w| w.standing()), Some(3), "the person's word is untouched");

        // The window resets: the next look clears the ceiling and the word answers again.
        std::fs::write(&history, format!("{}\n", history_row(acct, 0.0, now))).unwrap();
        let cleared = probe(&verb, false, &crate::burnreset::Doors::default());
        assert_eq!(cleared["errors"].as_array().unwrap().len(), 0, "{cleared}");
        let inputs = crate::capacity::Inputs::load(&root, now);
        assert!(inputs.ceilings.is_empty(), "the ceiling is removed: {:?}", inputs.ceilings);
        assert_eq!(inputs.door("seat-a").unwrap().cap, crate::capacity::Limit::Lanes(3));

        // The seat moves to a fresh account while the old one is hot again: the next look follows the seat, so the
        // old account's window never holds it.
        std::fs::write(&history, format!("{}\n", history_row(acct, 0.85, now))).unwrap();
        let moved = home(&root, "seat-a-fresh", "fresh@example.org");
        let rows2: BTreeMap<String, Vec<Value>> = BTreeMap::from([("seat-a".to_owned(), vec![json!({"cli": "claude", "home": moved})])]);
        let sources2 = crate::board::Sources { rows: Some(Arc::new(move || rows2.clone())), ..Default::default() };
        let caller2 = Caller { principal: "fleetd".into(), seat: None, name: Some("probe-test".into()), capabilities: vec!["settings.set".into()] };
        let verb2 = Verb { state_root: &root, caller: caller2, stdin: None, now, sources: &sources2, deadline: None };
        let moved_out = probe(&verb2, false, &crate::burnreset::Doors::default());
        assert_eq!(moved_out["errors"].as_array().unwrap().len(), 0, "{moved_out}");
        assert!(crate::capacity::Inputs::load(&root, now).ceilings.is_empty(), "the ceiling follows the seat off the hot account");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unread_proxy_window_neither_clears_nor_extends_its_step() {
        let root = scratch("proxy-hold");
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let sources = crate::board::Sources::default();
        let run = |at| {
            let caller = Caller { principal: "fleetd".into(), seat: None, name: Some("probe-test".into()), capabilities: vec!["settings.set".into()] };
            let got = probe(&Verb { state_root: &root, caller, stdin: None, now: at, sources: &sources, deadline: None }, false, &crate::burnreset::Doors::default());
            assert_eq!(got["errors"], json!([]), "{got}");
            crate::capacity::Inputs::load(&root, at).ceilings.remove("seat-a")
        };
        std::fs::write(root.join("settings.json"), json!({"subagent_cap.by_family": ["seat-a=5"]}).to_string()).unwrap();
        let ledger = root.join(crate::proxy429::LEDGER);
        let row = json!({"kind":"request", "seat":"seat-a", "at":now, "fail":{"status_code":429,"body":"rate limit exceeded"}});
        std::fs::write(&ledger, format!("{row}\n").repeat(5)).unwrap();
        let first = run(now).unwrap();
        assert_eq!(first.cap, Some(4));
        std::fs::remove_file(&ledger).unwrap();
        let kept = run(now + 1200.0);
        std::fs::write(&ledger, "").unwrap();
        let quiet = run(now + 1201.0);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(kept.map(|w| w.word), Some(first.word), "a missing ledger cannot clear or renew the step");
        assert!(quiet.is_none(), "a readable quiet window releases the step");
    }

    #[test]
    fn a_missing_proxy_ledger_is_not_a_quiet_window() {
        let root = scratch("proxy-missing");
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let sources = crate::board::Sources::default();
        let caller = Caller { principal: "fleetd".into(), seat: None, name: Some("probe-test".into()), capabilities: vec![] };
        let verb = Verb { state_root: &root, caller, stdin: None, now, sources: &sources, deadline: None };
        let look = || {
            let got = probe(&verb, true, &crate::burnreset::Doors::default());
            got["evaluations"].as_array().unwrap().iter().find(|e| e["target"] == PROXY_SEATS).unwrap().clone()
        };
        let missing = look();
        std::fs::write(root.join(crate::proxy429::LEDGER), "").unwrap();
        let quiet = look();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(missing["verdict"], "unknown", "{missing}");
        assert!(missing["detail"].as_str().unwrap().contains(crate::proxy429::LEDGER), "{missing}");
        assert_eq!(quiet["verdict"], "clear", "{quiet}");
    }

    #[test]
    fn a_deleted_seat_rule_sweeps_its_ceiling_but_a_standing_one_keeps_it() {
        let root = scratch("sweep");
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let acct = "shared@example.org";
        let h = home(&root, "seat-a", acct);
        let history = root.join("native-usage-history.jsonl");
        std::fs::write(&history, format!("{}\n", history_row(acct, 0.85, now))).unwrap();
        let rule = format!("name=native-5h-ceiling:target={NATIVE_SEATS}:source=native:metric=window_5h_pct:op=gte:value=80:cap=0:restore=default:account=own");
        std::fs::write(root.join("settings.json"), json!({"capacity.rules": [rule], "capacity.native_history": history.to_string_lossy()}).to_string()).unwrap();
        // Rewrite only the rule table: the probe's own ceiling word in the file must survive between looks.
        let write_rules = |rules: &[String]| {
            let mut doc: Value = serde_json::from_slice(&std::fs::read(root.join("settings.json")).unwrap()).unwrap();
            doc["capacity.rules"] = json!(rules);
            std::fs::write(root.join("settings.json"), doc.to_string()).unwrap();
        };
        let rows: BTreeMap<String, Vec<Value>> = BTreeMap::from([("seat-a".to_owned(), vec![json!({"cli": "claude", "home": h})])]);
        let census = crate::board::Sources { rows: Some(Arc::new(move || rows.clone())), ..Default::default() };
        let caller = || Caller { principal: "fleetd".into(), seat: None, name: Some("probe-test".into()), capabilities: vec!["settings.set".into()] };
        let verb = Verb { state_root: &root, caller: caller(), stdin: None, now, sources: &census, deadline: None };
        let first = probe(&verb, false, &crate::burnreset::Doors::default());
        assert_eq!(first["errors"].as_array().unwrap().len(), 0, "{first}");
        assert!(crate::capacity::Inputs::load(&root, now).ceilings.contains_key("seat-a"), "the hot rule wrote the ceiling");

        // The rule stands, the census does not read: the ceiling stays (the seat may be down, not fresh).
        let unbound = crate::board::Sources::default();
        let verb_none = Verb { state_root: &root, caller: caller(), stdin: None, now, sources: &unbound, deadline: None };
        let kept = probe(&verb_none, false, &crate::burnreset::Doors::default());
        assert_eq!(kept["errors"].as_array().unwrap().len(), 0, "{kept}");
        assert!(crate::capacity::Inputs::load(&root, now).ceilings.contains_key("seat-a"), "an unread census never frees a ceiling");

        // A recent proxy answer under the same seat name says nothing about the missing native census.
        let mut both = Settings::load(&root).unwrap().words("capacity.rules");
        both.push("name=proxy-step:target=proxy-seats:source=proxy:metric=refusals:op=gte:value=5:cap=step".into());
        write_rules(&both);
        let row = json!({"kind": "request", "seat": "seat-a", "at": now, "fail": {"status_code": 200}});
        std::fs::write(root.join(crate::proxy429::LEDGER), format!("{row}\n")).unwrap();
        let mixed = probe(&verb_none, false, &crate::burnreset::Doors::default());
        assert!(mixed["evaluations"].as_array().unwrap().iter().any(|e| e["rule"] == "proxy-step" && e["verdict"] == "clear"), "{mixed}");
        assert_eq!(crate::capacity::Inputs::load(&root, now).ceilings.get("seat-a").and_then(|w| w.cap), Some(0),
                   "a clear proxy reading must not lift a native ceiling on an unread census: {mixed}");

        // The rule is deleted: the next look sweeps its ceiling.
        write_rules(&[]);
        let swept = probe(&verb, false, &crate::burnreset::Doors::default());
        assert_eq!(swept["errors"].as_array().unwrap().len(), 0, "{swept}");
        assert!(!swept["orphans"].as_array().unwrap().is_empty(), "{swept}");
        assert!(crate::capacity::Inputs::load(&root, now).ceilings.is_empty(), "a deleted rule sweeps its ceiling");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// One seat with its own word 3 on an account at 85% of its 5-hour window, and the probe over it.
    struct Hot {
        root: PathBuf,
        history: PathBuf,
        now: f64,
        rows: BTreeMap<String, Vec<Value>>,
    }

    impl Hot {
        fn new(label: &str) -> Hot {
            let root = scratch(label);
            let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64().floor();
            let history = root.join("native-usage-history.jsonl");
            std::fs::write(&history, format!("{}\n", history_row("shared@example.org", 0.85, now))).unwrap();
            std::fs::write(root.join("settings.json"), json!({
                "capacity.rules": [format!("name=native-5h-ceiling:target={NATIVE_SEATS}:source=native:metric=window_5h_pct:op=gte:value=80:cap=0:restore=default:account=own")],
                "capacity.native_history": history.to_string_lossy(),
                "subagent_cap.by_family": ["seat-a=3"],
            }).to_string()).unwrap();
            let mut hot = Hot { root, history, now, rows: BTreeMap::new() };
            hot.on("first", Some("shared@example.org"));
            hot
        }

        /// The seat's process runs on `email`'s home, or on one whose login does not read.
        fn on(&mut self, label: &str, email: Option<&str>) {
            let dir = email.map_or_else(|| self.root.join("homes/unread"), |e| home(&self.root, label, e));
            self.rows = BTreeMap::from([("seat-a".to_owned(), vec![json!({"cli": "claude", "home": dir})])]);
        }

        fn probe(&self, at: f64) -> Value {
            let rows = self.rows.clone();
            let sources = crate::board::Sources { rows: Some(Arc::new(move || rows.clone())), ..Default::default() };
            let caller = Caller { principal: "fleetd".into(), seat: None, name: Some("probe-test".into()), capabilities: vec!["settings.set".into()] };
            let got = probe(&Verb { state_root: &self.root, caller, stdin: None, now: at, sources: &sources, deadline: None }, false, &crate::burnreset::Doors::default());
            assert_eq!(got["errors"], json!([]), "{got}");
            got
        }

        fn cap(&self, at: f64) -> crate::capacity::Limit {
            crate::capacity::Inputs::load(&self.root, at).door("seat-a").unwrap().cap
        }
    }

    impl Drop for Hot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    use crate::capacity::Limit::Lanes;

    #[test]
    fn a_ceiling_ends_at_its_windows_reset_with_no_pass_run() {
        let hot = Hot::new("reset");
        hot.probe(hot.now);
        let reset = hot.now + 3600.0;
        assert_eq!(hot.cap(reset - 1.0), Lanes(0));
        assert_eq!(hot.cap(reset), Lanes(3), "the window has reset: the seat's own word counts again");
        // The resident holds one reading and takes the next when it says so.
        assert_eq!(crate::capacity::Inputs::load(&hot.root, hot.now).next_expiry(), Some(reset));
        // A pass over the same reading, now of a window that is over, holds nothing and takes the word away.
        hot.probe(reset + 60.0);
        assert!(crate::capacity::Inputs::load(&hot.root, hot.now).ceilings.is_empty());
        // A hot window whose reset did not read has no end to carry: no ceiling is written on it.
        let row = history_row("shared@example.org", 0.85, hot.now).replace(&format!("{:?}", hot.now + 3600.0), "null");
        std::fs::write(&hot.history, format!("{row}\n")).unwrap();
        let got = hot.probe(hot.now);
        assert_eq!((hot.cap(hot.now), &got["applied"]), (Lanes(3), &json!([])), "{got}");
    }

    /// An account that does not read lifts the ceiling at the next pass, whose line says so, and never extends it.
    #[test]
    fn an_account_that_does_not_read_lifts_the_ceiling() {
        let said = |got: &Value| lines(got).join("\n");
        let mut hot = Hot::new("switch");
        hot.probe(hot.now);
        assert_eq!(hot.cap(hot.now), Lanes(0));
        hot.on("other", Some("other@example.org"));
        let got = hot.probe(hot.now);
        assert_eq!(hot.cap(hot.now), Lanes(3), "the old account's window holds no seat on another one: {got}");
        assert!(said(&got).contains("other@example.org") && said(&got).contains("lifted"), "{}", said(&got));
        // Back on the hot account, then onto a home whose login does not read.
        hot.on("first", Some("shared@example.org"));
        hot.probe(hot.now);
        assert_eq!(hot.cap(hot.now), Lanes(0));
        hot.on("", None);
        let got = hot.probe(hot.now);
        assert_eq!(hot.cap(hot.now), Lanes(3), "{got}");
        assert!(said(&got).contains("lifted"), "{}", said(&got));
        // The account's own reading turns stale while its window still runs.
        hot.on("first", Some("shared@example.org"));
        let row = history_row("shared@example.org", 0.85, hot.now).replace(&format!("{:?}", hot.now + 3600.0), &format!("{:?}", hot.now + 17_000.0));
        std::fs::write(&hot.history, format!("{row}\n")).unwrap();
        hot.probe(hot.now);
        let late = hot.now + 4_300.0;
        assert_eq!(hot.cap(late), Lanes(0), "its window runs on");
        let got = hot.probe(late);
        assert_eq!(hot.cap(late), Lanes(3), "{got}");
        assert!(said(&got).contains("lifted"), "{}", said(&got));
    }

    /// A pass writes a standing ceiling once, leaves a person's own ceiling alone, and keeps a cap rule on the same seat a
    /// cap word.
    #[test]
    fn the_ceiling_pass_repeats_nothing_and_leaves_other_words_alone() {
        let hot = Hot::new("repeat");
        hot.probe(hot.now);
        let got = hot.probe(hot.now + 30.0);
        assert_eq!(got["applied"], json!([]), "{got}");
        let path = hot.root.join("settings.json");
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        doc["subagent_cap.ceiling"] = json!(["seat-a=1"]);
        doc["subagent_cap.by_family"] = json!([]);
        let rules = doc["capacity.rules"].as_array_mut().unwrap();
        rules.push(json!("name=week:target=seat-a:source=native:metric=longest_pct:op=gte:value=5:cap=2:account=shared@example.org"));
        std::fs::write(&path, doc.to_string()).unwrap();
        hot.probe(hot.now);
        let inputs = crate::capacity::Inputs::load(&hot.root, hot.now);
        assert_eq!(inputs.ceilings["seat-a"].word, "seat-a=1");
        assert_eq!(inputs.words.get("seat-a").and_then(|w| w.cap), Some(2), "{:?}", inputs.words);
    }

    #[test]
    fn an_unread_5h_window_holds_nothing() {
        let root = scratch("unread");
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let acct = "shared@example.org";
        let h = home(&root, "seat-a", acct);
        let history = root.join("native-usage-history.jsonl");
        // no 5h gauge: the row names no 5-hour window
        let probed = fleetd_infra::time::UtcTimestamp::from_unix_parts(now as i64 - 60, 0).unwrap().format_utc_seconds();
        std::fs::write(&history, format!("{}\n", json!({"provider": "anthropic", "account": acct, "probed_at": probed, "status": "allowed",
            "gauges": [{"label": "7d", "utilization": 0.10}]}))).unwrap();
        std::fs::write(root.join("settings.json"), json!({
            "capacity.rules": [format!("name=native-5h-ceiling:target={NATIVE_SEATS}:source=native:metric=window_5h_pct:op=gte:value=80:cap=0:restore=default:account=own")],
            "capacity.native_history": history.to_string_lossy(),
        }).to_string()).unwrap();
        let rows: BTreeMap<String, Vec<Value>> = BTreeMap::from([("seat-a".to_owned(), vec![json!({"cli": "claude", "home": h})])]);
        let sources = crate::board::Sources { rows: Some(Arc::new(move || rows.clone())), ..Default::default() };
        let caller = Caller { principal: "fleetd".into(), seat: None, name: Some("probe-test".into()), capabilities: vec!["settings.set".into()] };
        let verb = Verb { state_root: &root, caller, stdin: None, now, sources: &sources, deadline: None };
        let dry = probe(&verb, true, &crate::burnreset::Doors::default());
        assert!(dry["evaluations"].as_array().unwrap().iter().any(|e| e["target"] == "seat-a" && e["verdict"] == "unknown"), "{dry}");
        assert!(dry["applied"].as_array().unwrap().is_empty(), "nothing is written on an unread window: {dry}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lazy_census_skips_rows_walk_when_no_rule_or_ceiling_follows_seats() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let root = scratch("lazy-census");
        let now = 1_797_300_000.0;
        std::fs::write(root.join("settings.json"), json!({"capacity.rules": []}).to_string()).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let sources = crate::board::Sources {
            rows: Some(Arc::new(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                BTreeMap::new()
            })),
            ..Default::default()
        };
        let caller = Caller { principal: "fleetd".into(), seat: None, name: Some("probe-test".into()), capabilities: vec!["settings.set".into()] };
        let verb = Verb { state_root: &root, caller, stdin: None, now, sources: &sources, deadline: None };
        let got = probe(&verb, false, &crate::burnreset::Doors::default());
        assert_eq!(got["errors"], json!([]), "{got}");
        assert_eq!(calls.load(Ordering::Relaxed), 0, "rows census must not run when no rule or ceiling needs it");
        let _ = std::fs::remove_dir_all(&root);
    }
}
