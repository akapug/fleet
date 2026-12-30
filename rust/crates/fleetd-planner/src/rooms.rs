
use crate::modes::hours;
use fleetd_infra::time::{age_dh, age_hm};
use serde_json::{json, Map, Value};

const HOUR: f64 = 3600.0;
const DAY_S: f64 = 86400.0;
const KNOWN: [&str; 4] = ["AHEAD", "BEHIND", "ON PACE", "SPENT"];

pub fn num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite() && !v.is_boolean())
}

fn text(v: &Value) -> Option<&str> {
    v.as_str()
}

/// Python's `%g`: six significant digits, trailing zeros dropped, an exponent past 1e6 or under 1e-4.
pub fn g(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    if !x.is_finite() {
        return format!("{x}");
    }
    let sci = format!("{x:.5e}");
    let exp: i32 = sci.split('e').nth(1).and_then(|e| e.parse().ok()).unwrap_or(0);
    let strip = |s: String| -> String {
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_owned()
        } else {
            s
        }
    };
    if !(-4..6).contains(&exp) {
        let mantissa = strip(sci.split('e').next().unwrap_or_default().to_owned());
        return format!("{mantissa}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs());
    }
    strip(format!("{x:.*}", (5 - exp).max(0) as usize))
}

/// Python's `round(x)` as an integer (half to even).
pub fn round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

pub fn when(at: f64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let t = at.floor() as i64;
    let day = t.div_euclid(86400);
    let secs = t.rem_euclid(86400);
    format!("{} {:02}:{:02}Z", DAYS[day.rem_euclid(7) as usize], secs / 3600, secs % 3600 / 60)
}

fn plural(n: i64) -> &'static str {
    if n == 1 { "" } else { "s" }
}

// -- the room ---------------------------------------------------------------------------------------------------------------

pub struct ReaderSays<'a> {
    ask: Box<dyn Fn() -> String + 'a>,
    said: std::cell::OnceCell<String>,
}

impl<'a> ReaderSays<'a> {
    pub fn new(ask: impl Fn() -> String + 'a) -> Self {
        Self { ask: Box::new(ask), said: std::cell::OnceCell::new() }
    }

    fn says(&self) -> String {
        self.said.get_or_init(|| (self.ask)()).clone()
    }
}

pub fn reader_clause(family: &str, reader: Option<&ReaderSays>) -> String {
    if family != "anthropic" {
        return String::new();
    }
    match reader {
        Some(reader) => format!("; {}", reader.says()),
        None => "; usage reader state unread (no usage reader is bound to this room)".to_owned(),
    }
}

pub fn room(p: &Value, now: f64, expired: Option<&str>, reader: Option<&ReaderSays>) -> Map<String, Value> {
    if let Some(why) = expired {
        return unread_room(p, why, now);
    }
    let mut out = base(p, now, reader);
    if let Some((binds, said)) = meters_of(p, now) {
        let said = if out.get("fold").is_some_and(Value::is_object) {
            said[said.find("binds: ").unwrap_or(0)..].to_owned()
        } else {
            said
        };
        let says = match out.get("says").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            Some(s) => format!("{s}; {said}"),
            None => said,
        };
        out.insert("says".into(), json!(says));
        out.insert("binds".into(), json!(binds));
    }
    if let Some(group) = p.get("quota_group").filter(|g| !g.is_null()) {
        out.insert("quota_group".into(), group.clone());
    }
    if let Some(account) = p.get("account").filter(|a| a.is_string()) {
        out.insert("account".into(), account.clone());
    }
    if let Some(drawn) = p.get("drawn_by").filter(|d| d.is_array()) {
        out.insert("drawn_by".into(), drawn.clone());
    }
    if let Some(until) = p.get("walled_until").filter(|u| u.is_number()) {
        out.insert("walled_until".into(), until.clone());
    }
    if let Some(meter) = p.get("meter").filter(|m| m.is_string()) {
        out.insert("meter".into(), meter.clone());
        out.insert("meter_models".into(), p.get("meter_models").cloned().unwrap_or_else(|| json!([])));
    }
    if let Some(best) = p.get("best_account").filter(|b| b.is_string()) {
        out.insert("best_account".into(), best.clone());
    }
    if let Some(note) = p.get("same_account_note").filter(|n| n.is_string()) {
        out.insert("same_account_note".into(), note.clone());
    }
    // The member weight basis (sized(): key -> size, measured vs estimated), which the modes' promised-reset weighting
    // reads; absent on a pool the producer never sized.
    if p["unit_basis"].is_object() {
        out.insert("unit_basis".into(), p["unit_basis"].clone());
    }
    // The login -> member-key map promised-reset weighting resolves owner-named accounts through (kernel.rs pool_pace).
    if p["member_logins"].is_object() {
        out.insert("member_logins".into(), p["member_logins"].clone());
    }
    // The dated reset walk (kernel.rs `forecast`): what each account still holds when it refills at the measured pace, the
    // waste the modes read (modes.rs soonest_waste, refill_waste). The weekly account meters' pool carries the same walk
    // (modes.rs weekly_budget); without it every record pool's waste read None and only that one pool's was ever said.
    if p["reset_walk"].is_object() {
        out.insert("reset_walk".into(), p["reset_walk"].clone());
    }
    out.insert("account_rows".into(), Value::Array(account_rows(p, now)));
    out.insert("accounts".into(), p.get("accounts").filter(|a| a.is_i64() || a.is_u64()).cloned().unwrap_or(Value::Null));
    for k in ["failover_order", "failover_basis"] {
        out.insert(k.into(), p.get(k).cloned().unwrap_or(Value::Null));
    }
    if p["failover_projection"].is_object() {
        out.insert("failover_projection".into(), p["failover_projection"].clone());
    }
    let resets = &p["limit_resets"];
    let count = resets["fable_count"].as_i64();
    let basis_ok = matches!(resets["basis"].as_str(), Some("provider" | "owner" | "mixed"));
    if out.get("fold").is_none_or(Value::is_null) && p["state"] != "UNKNOWN" && count.is_some_and(|c| c > 0) && basis_ok {
        let says = out.get("says").and_then(Value::as_str).unwrap_or_default().to_owned();
        out.insert("says".into(), json!(format!(
            "{says}; {} Fable-only resets available (contingent; not a full-week refill; the owner's act)", count.unwrap_or(0))));
    }
    out
}

fn unread_room(p: &Value, why: &str, now: f64) -> Map<String, Value> {
    let mut out = Map::new();
    for k in ["name", "family", "scope", "pool_id", "homed", "project", "quota_group", "account", "drawn_by", "best_account"] {
        if let Some(v) = p.get(k) {
            out.insert(k.into(), v.clone());
        }
    }
    for k in ["left_pct", "capacity_pct", "credit_pct", "burn_pct_h", "reset_h", "act"] {
        out.insert(k.into(), Value::Null);
    }
    out.insert("quota_known".into(), json!(false));
    out.insert("account_rows".into(), json!([]));
    let last = if p["fold"].is_object() {
        Some(historical_text(&p["fold"], now)).filter(|t| !t.is_empty())
    } else {
        let known = KNOWN.contains(&p["state"].as_str().unwrap_or_default()) || p["quota_known"] == true;
        num(&p["remaining_pct"]).filter(|_| known).map(|left| {
            let of = num(&p["capacity_pct"]).map_or_else(String::new, |c| format!(" of {}%", round(c)));
            let read = num(&p["ts"]).map_or_else(String::new, |t| format!(", read {} ago", age_hm(now - t)));
            format!("recorded {}% left{of}{read}", round(left))
        })
    };
    match last {
        Some(last) => {
            out.insert("says".into(), json!(format!("{why}; historical, not current: {last}")));
            out.insert("aged".into(), json!(last));
        }
        None => {
            out.insert("says".into(), json!(why));
        }
    }
    out
}

fn base(p: &Value, now: f64, reader: Option<&ReaderSays>) -> Map<String, Value> {
    let state = p["state"].as_str().unwrap_or_default();
    let known = KNOWN.contains(&state);
    let mut out = Map::new();
    for k in ["name", "family", "scope", "pool_id", "project"] {
        out.insert(k.into(), p.get(k).cloned().unwrap_or(Value::Null));
    }
    out.insert("homed".into(), json!(p["homed"] == true));
    out.insert("quota_known".into(), json!(known || p["quota_known"] == true));
    out.insert("takeability_known".into(), json!(known || p["takeability_known"] == true));
    // The weekly resets the pool's own auto-reset will spend (published only while it is enabled and eligible):
    // contingent promised room the mode counts without a capacity.promised_resets row. An expired room drops it.
    out.insert("earned_weekly_resets".into(), p.get("earned_weekly_resets").cloned().unwrap_or(Value::Null));
    // The resets the pool holds in reserve, per member (kernel.rs limit_resets), which the mode counts at each member's share
    // while capacity.mode_counts_held_resets (modes.rs declared).
    if p["limit_resets"].is_object() {
        out.insert("limit_resets".into(), p["limit_resets"].clone());
    }
    // Who holds each (member key -> credits), so the mode sizes each by its holder's share (modes.rs earned_resets).
    if p["earned_weekly_resets_by_member"].is_object() {
        out.insert("earned_weekly_resets_by_member".into(), p["earned_weekly_resets_by_member"].clone());
    }
    out.insert("left_pct".into(), json!(num(&p["remaining_pct"])));
    out.insert("capacity_pct".into(), json!(num(&p["capacity_pct"])));
    out.insert("credit_pct".into(), json!(num(&p["credit_pct"])));
    let burn = num(&p["actual_pct_per_h"]);
    out.insert("burn_pct_h".into(), json!(burn));
    out.insert("act".into(), Value::Null);
    let assumed: Vec<&Value> = p["assumed"].as_array().into_iter().flatten().filter(|a| a.is_object()).collect();
    if !assumed.is_empty() {
        out.insert("assumed_words".into(), json!(assumed_words(&assumed)));
    }
    out.insert("reset_h".into(), json!(num(&p["next_reset_at"]).map(|at| ((at - now) / HOUR).max(0.0))));
    let (pace_reset_h, pace_why, even) = pace_horizon(p, now);
    out.insert("pace_reset_h".into(), json!(pace_reset_h));
    out.insert("pace_why".into(), json!(pace_why));
    let fold = &p["fold"];
    if fold.is_object() {
        let word = fold["dry"]["window"].as_str();
        let unmoved = unmoved(fold, word);
        let rate = num(&fold["dry"]["pct_per_h"]).filter(|_| unmoved.is_none());
        let mut says = fold_text(fold, now);
        if let Some(words) = out.get("assumed_words").and_then(Value::as_str) {
            if !says.contains(words) && assumed.iter().any(|a| a["kind"] == "zero") {
                says = format!("{says}; {words}");
            }
        }
        out.insert("fold".into(), fold.clone());
        // The accounts somebody's word holds, and what that loses at their resets (publisher/holds.rs).
        if let Some(walk) = p.get("order_walk") {
            if let Some(words) = walk["says"].as_str().filter(|w| !w.is_empty()) {
                says = format!("{says}; {words}");
            }
            out.insert("order_walk".into(), walk.clone());
        }
        out.insert("says".into(), json!(says));
        out.insert("burn_pct_h".into(), json!(rate));
        let room = &fold["room"];
        if let (Some(pct), true) = (num(&room["pct"]), room["unread"].as_array().is_none_or(Vec::is_empty)) {
            out.insert("left_pct".into(), json!(pct));
            out.insert("capacity_pct".into(), json!(num(&room["of_pct"])));
            out.insert("quota_known".into(), json!(true));
        }
        if let Some(at) = num(&fold["next_reset"]["at"]) {
            out.insert("reset_h".into(), json!(((at - now) / HOUR).max(0.0)));
        }
        // The members the sum leaves out, each with why, and the display-only floor the members read prove (`partial_floor`):
        // the words every reader of this room says (creds' pool line, the run-next digest), never recomputed by each.
        if room["unread"].as_array().is_some_and(|u| !u.is_empty()) {
            out.insert("unread_said".into(), json!(unread_said(fold)));
            if let Some((pct, _)) = partial_floor(fold) {
                out.insert("floor_pct".into(), json!(pct));
            }
        }
        return out;
    }
    if state == "UNKNOWN" {
        let why = text(&p["why"]).filter(|w| !w.is_empty()).unwrap_or("pool unread");
        let headroom = p["quota_known"] == true && p["takeability_known"] == true && num(&p["remaining_pct"]).is_some();
        let mut says = if headroom {
            let pace = burn.map_or("UNKNOWN".into(), |b| format!("{b:.2}%/h"));
            format!("pace {pace}; forecast UNKNOWN ({why}); quota known; takeability known")
        } else {
            out.insert("left_pct".into(), Value::Null);
            let mut said = format!("no reading ({why})");
            if p.get("quota_known").is_some() {
                let k = |key: &str| if p[key] == true { "known" } else { "UNKNOWN" };
                said.push_str(&format!("; quota {}; takeability {}", k("quota_known"), k("takeability_known")));
            }
            if p["takeability_known"] != true {
                out.insert("takeability_why".into(), json!(why));
            }
            said
        };
        if burn.is_none() {
            out.insert("pace_why".into(), json!(why));
        }
        let missing = missing_inputs(p);
        if !missing.is_empty() {
            says.push_str(&format!("; missing: {missing}"));
            if out.get("takeability_why").is_none_or(Value::is_null) && p["takeability_known"] != true {
                out.insert("takeability_why".into(), json!(missing));
            }
        }
        says.push_str(&reader_clause(p["family"].as_str().unwrap_or_default(), reader));
        out.insert("says".into(), json!(says));
        return out;
    }
    let resets = &p["limit_resets"];
    let reset_note = match (resets["count"].as_i64(), resets["basis"].as_str()) {
        (Some(c), Some(b @ ("provider" | "owner" | "mixed"))) if c > 0 => {
            Some(format!("{c} weekly reset{} in reserve ({b}), the owner's to use", plural(c)))
        }
        _ => None,
    };
    if state == "SPENT" {
        let h = pace_reset_h.map_or_else(|| "?".into(), hours);
        let mut says = format!("spent; next reset {h}; pacing UNKNOWN ({})", pace_why.as_deref().unwrap_or("None"));
        if let Some(note) = &reset_note {
            says.push_str(&format!("; {note}; the owner may apply a reset"));
        }
        out.insert("act".into(), json!("spent"));
        out.insert("says".into(), json!(says));
        return out;
    }
    if reset_note.is_some() {
        out.insert("act".into(), json!("steady"));
    }
    let pct = |v: Option<f64>| v.map_or_else(|| "UNKNOWN".into(), |x| format!("{x:.2}%/h"));
    let walk = &p["reset_walk"];
    let forecast_even = if walk.is_object() { num(&walk["break_even_pct_per_h"]) } else { even };
    let mut says = format!("pace {}", pct(burn));
    if let Some(span) = num(&p["burn_span_h"]) {
        says.push_str(&format!(" measured over the last {}h", g(span)));
    }
    says.push_str(&format!("; break-even through the last reset {}", pct(forecast_even)));
    if let Some(held) = num(&p["reserve_held_pct"]) {
        says.push_str(&format!(" (reserve {held:.1}% withheld from lane planning; break-even before reserve)"));
    }
    let steps: Vec<&Value> = walk["steps"].as_array().into_iter().flatten().filter(|s| num(&s["at"]).is_some_and(|a| a > now)).collect();
    if steps.len() > 1 {
        let said: Vec<String> = steps.iter().map(|s| format!("+{}% {} in {}", num(&s["add_pct"]).map_or("None".into(), g),
            s["label"].as_str().unwrap_or("None"), hours((num(&s["at"]).unwrap_or(now) - now) / HOUR))).collect();
        says.push_str(&format!("; resets ahead {}", said.join(", ")));
    }
    if walk["known"] != true {
        says.push_str(&format!("; hours to dry UNKNOWN ({})", walk["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("reset walk unread")));
    } else {
        match num(&walk["dry_at"]) {
            None => says.push_str("; no dry time through the last reset"),
            Some(dry) => {
                says.push_str(&format!("; whole pool dry in {}", hours((dry - now).max(0.0) / HOUR)));
                if let Some(until) = num(&walk["dry_until"]) {
                    says.push_str(&format!(", {} before {}'s reset", hours((until - dry.max(now)).max(0.0) / HOUR),
                        walk["dry_label"].as_str().filter(|l| !l.is_empty()).unwrap_or("the next account")));
                }
            }
        }
    }
    for s in walk["stranded"].as_array().into_iter().flatten().filter(|s| s.is_object()) {
        says.push_str(&format!("; stranded: {} ({})", s["label"].as_str().unwrap_or("None"), s["why"].as_str().unwrap_or("None")));
    }
    if let Some(note) = &reset_note {
        says.push_str(&format!("; {note}"));
    }
    out.insert("says".into(), json!(says));
    out
}

pub(crate) fn assumed_words(assumed: &[&Value]) -> String {
    let rows: Vec<&&Value> = assumed.iter().filter(|a| num(&a["age_s"]).is_some()).collect();
    let mut parts = Vec::new();
    for (kind, one, many) in [
        ("aged", "account at the owner's reading (read ", "accounts at the owner's reading (read "),
        ("walled", "walled account assumed at 100% until its reset (read ", "walled accounts assumed at 100% until its reset (read "),
        ("zero", "account assumed at zero supply (read ", "accounts assumed at zero supply (read "),
    ] {
        let got: Vec<String> = rows.iter().filter(|a| a["kind"] == kind).map(|a| hours(num(&a["age_s"]).unwrap_or(0.0) / HOUR)).collect();
        if !got.is_empty() {
            parts.push(format!("{} {}{} ago)", got.len(), if got.len() == 1 { one } else { many }, got.join(", ")));
        }
    }
    if parts.is_empty() { String::new() } else { format!("incl. {}", parts.join(" and ")) }
}

fn pace_horizon(p: &Value, now: f64) -> (Option<f64>, Option<String>, Option<f64>) {
    let mut resets: Vec<f64> = std::iter::once(num(&p["next_reset_at"]))
        .chain(p["constraints"].as_array().into_iter().flatten().filter(|c| c.is_object()).map(|c| num(&c["next_reset_at"])))
        .flatten()
        .filter(|at| *at > now)
        .collect();
    resets.sort_by(f64::total_cmp);
    let h = resets.first().map(|at| (at - now) / HOUR);
    let (supply, burn) = (num(&p["supply_pct"]), num(&p["actual_pct_per_h"]));
    let state = p["state"].as_str().unwrap_or_default();
    let why = if state == "UNKNOWN" {
        Some(text(&p["why"]).filter(|w| !w.is_empty()).unwrap_or("pool unread").to_owned())
    } else if state == "SPENT" || supply.is_some_and(|s| s <= 0.0) {
        Some("pool exhausted".into())
    } else if supply.is_none() {
        Some("current supply unread".into())
    } else if burn.is_none_or(|b| b < 0.0) {
        Some("current burn unread".into())
    } else if h.is_none() {
        Some("next reset unread".into())
    } else if p["constraints"].as_array().into_iter().flatten().any(|c| c["unknown"].as_bool() == Some(true)) {
        Some("window forecast unread".into())
    } else {
        None
    };
    let even = if why.is_none() { supply.zip(h).map(|(s, h)| s / h) } else { None };
    (h, why, even)
}

fn missing_inputs(p: &Value) -> String {
    let mut said: Vec<String> = Vec::new();
    let mut parts = Vec::new();
    for u in p["unread"].as_array().into_iter().flatten().filter(|u| u.is_object()) {
        let label = u["label"].as_str().map_or_else(|| "None".to_owned(), str::to_owned);
        if !said.contains(&label) {
            parts.push(format!("{label}: {}", u["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("unread")));
            said.push(label);
        }
    }
    for label in p["usability_unread"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if !said.iter().any(|s| s == label) {
            said.push(label.to_owned());
            parts.push(format!("{label}: takeability UNKNOWN"));
        }
    }
    parts.join("; ")
}

fn meters_of(p: &Value, now: f64) -> Option<(String, String)> {
    let rows: Vec<&Value> = p["account_details"].as_array().into_iter().flatten()
        .filter(|a| a["meters"].as_array().is_some_and(|m| m.len() > 1)).collect();
    let [row] = rows[..] else { return None };
    let mut meters: Vec<Map<String, Value>> = row["meters"].as_array()?.iter().filter_map(|m| m.as_object().cloned()).collect();
    for c in p["constraints"].as_array().into_iter().flatten() {
        if let Some(m) = meters.iter_mut().find(|m| m.get("kind") == c.get("kind") && c.get("kind").is_some()) {
            m.insert("runout_at".into(), json!(num(&c["runout_at"])));
        }
    }
    let kind = |m: &Map<String, Value>| m.get("kind").and_then(Value::as_str).unwrap_or_default().to_owned();
    let field = |m: &Map<String, Value>, k: &str| m.get(k).and_then(num);
    let primary = meters.iter().position(|m| m.get("primary") == Some(&json!(true))).unwrap_or(0);
    let walled: Vec<&Map<String, Value>> = meters.iter().filter(|m| field(m, "used_pct").unwrap_or(0.0) >= 100.0).collect();
    let unread: Vec<String> = meters.iter().filter(|m| field(m, "pct_per_h").is_none()).map(kind).collect();
    let stamp = crate::clock::utc_stamp;
    let (bind, why) = if !walled.is_empty() {
        let bind = walled.iter().min_by(|a, b| (-field(a, "reset_at").unwrap_or(0.0)).total_cmp(&-field(b, "reset_at").unwrap_or(0.0)))?;
        (kind(bind), field(bind, "reset_at").map_or("walled, reset unread".into(), |r| format!("walled until {}", stamp(r))))
    } else if let (Some(at), Some(k)) = (num(&p["shortage_at"]), p["shortage_kind"].as_str().filter(|k| meters.iter().any(|m| kind(m) == *k))) {
        (k.to_owned(), format!("runs out first, at {}, before its reset", stamp(at)))
    } else {
        let tail = if unread.is_empty() { "no meter runs out before its reset at its measured pace".to_owned() } else {
            format!("run-out UNKNOWN for {} (pace unmeasured)", unread.join(", "))
        };
        (kind(&meters[primary]), format!("the window the pool paces; {tail}"))
    };
    let one = |m: &Map<String, Value>| {
        let used = field(m, "used_pct").map_or("UNKNOWN".into(), |u| format!("{}%", g(u)));
        let at = field(m, "reset_at");
        let pace = field(m, "pct_per_h").map_or("pace UNKNOWN".into(), |r| format!("pace {r:.2}%/h"));
        format!("{} {used} used, resets {} (in {}), {pace}", kind(m), at.map_or("UNKNOWN".into(), stamp),
                at.map_or("?".into(), |a| hours((a - now).max(0.0) / HOUR)))
    };
    let said: Vec<String> = meters.iter().map(one).collect();
    Some((bind.clone(), format!("meters: {}; binds: {bind} ({why})", said.join("; "))))
}

fn account_rows(p: &Value, now: f64) -> Vec<Value> {
    let reset_h = |at: Option<f64>| at.map(|a| ((a - now) / HOUR).max(0.0));
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    for d in p["draw"].as_array().into_iter().flatten().filter(|d| d.is_object()) {
        rows.push(json!({"label": d["label"].as_str().unwrap_or("?"), "left_pct": num(&d["remaining_pct"]), "size": num(&d["size"]),
                         "pool_pct": num(&d["pool_pct"]), "reset_h": reset_h(num(&d["reset_at"])),
                         "use_pct_per_h": num(&d["use_pct_per_h"]), "why": null}).as_object().cloned().unwrap_or_default());
    }
    for u in p["undrawn"].as_array().into_iter().flatten().filter(|u| u.is_object()) {
        rows.push(json!({"label": u["label"].as_str().unwrap_or("?"), "left_pct": null, "size": null, "pool_pct": num(&u["pool_pct"]),
                         "reset_h": null, "use_pct_per_h": null, "why": u["why"].as_str().unwrap_or("not drawn")})
            .as_object().cloned().unwrap_or_default());
    }
    for label in p["members"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        if !rows.iter().any(|r| r["label"] == label) {
            rows.push(json!({"label": label, "left_pct": null, "size": null, "pool_pct": null, "reset_h": null, "use_pct_per_h": null,
                             "why": "counted by the pool's head; this publication lists no row for it"}).as_object().cloned().unwrap_or_default());
        }
    }
    let mut plans: Vec<&str> = p["plans"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    plans.sort_unstable();
    plans.dedup();
    if plans.len() <= 1 {
        for r in rows.iter_mut().filter(|r| r["pool_pct"].is_null() && !r["left_pct"].is_null()) {
            let left = r["left_pct"].clone();
            r.insert("pool_pct".into(), left);
        }
    }
    let details: Vec<&Value> = p["account_details"].as_array().into_iter().flatten().filter(|a| a.is_object()).collect();
    for row in &mut rows {
        let label = row["label"].clone();
        let mine: Vec<&&Value> = details.iter().filter(|a| a["label"] == label).collect();
        let [a] = mine[..] else { continue };
        let why = a["why"].as_str().filter(|w| !w.is_empty()).map(Value::from).unwrap_or_else(|| row["why"].clone());
        for (k, v) in a.as_object().into_iter().flatten() {
            row.insert(k.clone(), v.clone());
        }
        row.insert("reset_h".into(), json!(reset_h(num(&a["reset_at"]))));
        row.insert("age_s".into(), json!(num(&a["observed_at"]).map(|t| (now - t).max(0.0))));
        row.insert("why".into(), why);
    }
    rows.into_iter().map(Value::Object).collect()
}

// -- the pool line ----------------------------------------------------------------------------------------------------------

fn account_text(a: &Value) -> String {
    let value = |n: Option<f64>, suffix: &str| n.map_or_else(|| "UNKNOWN".into(), |n| format!("{}{suffix}", g(n)));
    let notes: String = ["why", "switch_why"].iter().filter_map(|k| a[*k].as_str().filter(|w| !w.is_empty()))
        .map(|w| format!(" ({w})")).collect::<Vec<_>>().join("; ");
    let label = a["label"].as_str().unwrap_or("?");
    let takeable = match a["takeable"].as_bool() { Some(true) => "yes", Some(false) => "no", None => "UNKNOWN" };
    let reset = num(&a["reset_h"]).map_or_else(|| "?".into(), hours);
    let aged = a["aged"].as_object().filter(|_| a["weekly_used_pct"].is_null());
    if let Some(aged) = aged {
        let age_s = aged.get("age_s").and_then(num).unwrap_or(0.0);
        match aged.get("state").and_then(Value::as_str) {
            Some("refilled") => return format!("{label} refilled at {}, unread since (last read {} ago): UNKNOWN{notes}",
                                               when(aged.get("reset_at").and_then(num).unwrap_or(0.0)), age_hm(age_s)),
            Some("aged") => return format!("{label} week ≥{}% used, read {} ago, reset {reset}, takeable {takeable}{notes}",
                                           g(aged.get("used_floor_pct").and_then(num).unwrap_or(0.0)), age_hm(age_s)),
            _ => {}
        }
    }
    format!("{label} week {} used, reset {reset}, burn {}, takeable {takeable}, read {} ago{notes}",
            value(num(&a["weekly_used_pct"]), "%"), value(num(&a["burn_pct_h"]), "%/h"),
            num(&a["age_s"]).map_or_else(|| "UNKNOWN".into(), age_hm))
}

fn failover_projection_text(proj: &Value) -> String {
    if proj["known"] != true {
        return format!("failover order UNKNOWN (no eligible target proven; routing candidate evidence unavailable; projection: {})",
                       proj["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("unread"));
    }
    let order: Vec<&Value> = proj["order"].as_array().into_iter().flatten().collect();
    let proven = order.iter().any(|o| o["note"].as_str().is_none_or(str::is_empty));
    let said: Vec<String> = order.iter().map(|o| {
        let label = o["label"].as_str().unwrap_or("None");
        let kind = o["kind"].as_str().unwrap_or("None");
        match o["note"].as_str().filter(|n| !n.is_empty()) {
            None => format!("{label} ({kind}; switch last proven {} ago)", hours(num(&o["proven_age_s"]).unwrap_or(0.0) / HOUR)),
            Some("switch never proven") => format!("{label} ({kind}{})", if proven { "; switch never proven, probed at the switch" } else { "" }),
            Some(note) => format!("{label} ({kind}; {note})"),
        }
    }).collect();
    let head = if proven || order.is_empty() { "failover projected (proven at the switch): " } else {
        "failover projected (switch not yet proven for any; probed at the switch): "
    };
    let mut out = head.to_owned() + &match said.split_first() {
        Some((first, rest)) => format!("next {first}{}", rest.iter().map(|x| format!(", then {x}")).collect::<String>()),
        None => "none eligible".into(),
    };
    let never: Vec<String> = proj["never"].as_array().into_iter().flatten()
        .filter(|x| !order.iter().any(|o| o["label"] == **x)).map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_owned)).collect();
    if !never.is_empty() {
        out.push_str(&format!("; never proven: {}", never.join(", ")));
    }
    if let Some(gone) = proj["out"].as_array().filter(|o| !o.is_empty()) {
        let said: Vec<String> = gone.iter().map(|o| format!("{} ({})", o["label"].as_str().unwrap_or("None"), o["why"].as_str().unwrap_or("None"))).collect();
        out.push_str(&format!("; not targets: {}", said.join(", ")));
    }
    out
}

fn head(r: &Map<String, Value>) -> String {
    let get = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
    let name = get("name").as_str().filter(|n| !n.is_empty()).or(get("family").as_str()).unwrap_or("pool UNKNOWN").to_owned();
    let says = get("says");
    if get("fold").get("room").is_some() {
        return format!("{name} {}", says.as_str().unwrap_or("None"));
    }
    if !get("aged").is_null() && get("aged") != false {
        return format!("{name} aged, not admissible headroom: {}", says.as_str().unwrap_or("None"));
    }
    let mut says = says.as_str().filter(|s| !s.is_empty()).unwrap_or("pace UNKNOWN (no pace reading)").to_owned();
    if num(&get("burn_pct_h")).is_none() && !says.contains("pace UNKNOWN") {
        says.push_str(&format!("; pace UNKNOWN ({})", get("pace_why").as_str().filter(|w| !w.is_empty()).unwrap_or("no measured slope")));
    }
    if get("takeability_known") == false && !says.contains("takeability UNKNOWN") {
        says.push_str(&format!("; takeability UNKNOWN ({})",
                               get("takeability_why").as_str().filter(|w| !w.is_empty()).unwrap_or("no account takeability read")));
    }
    let Some(left) = num(&get("left_pct")) else {
        return format!("{name} headroom UNKNOWN; {says}");
    };
    if get("act") == "spent" {
        return format!("{name} {says}");
    }
    let mut credit = num(&get("credit_pct")).filter(|c| *c != 0.0).map_or_else(String::new, |c| format!(" +{}% credit", round(c)));
    if let Some(words) = get("assumed_words").as_str().filter(|w| !w.is_empty()) {
        credit.push_str(&format!(" ({words})"));
    }
    let capacity = num(&get("capacity_pct")).map_or_else(String::new, |c| format!(" of {}%", round(c)));
    let reset = num(&get("pace_reset_h")).or(if r.contains_key("pace_reset_h") { None } else { num(&get("reset_h")) });
    format!("{name} {}%{capacity} left{credit}, next reset {}: {says}", round(left), reset.map_or_else(|| "UNKNOWN".into(), hours))
}

pub fn pool_text(r: &Map<String, Value>) -> String {
    let mut out = head(r);
    let rows: Vec<&Value> = r.get("account_rows").and_then(Value::as_array).into_iter().flatten().collect();
    let folded = r.get("fold").and_then(|f| f.get("room")).is_some();
    if !rows.is_empty() && !folded {
        out.push_str("; accounts: ");
        out.push_str(&rows.iter().map(|a| account_text(a)).collect::<Vec<_>>().join("; "));
    }
    if let Some(note) = r.get("same_account_note").and_then(Value::as_str).filter(|n| !n.is_empty()) {
        if !out.contains(note) {
            out.push_str(&format!("; {note}"));
        }
    }
    let basis = r.get("failover_basis").filter(|b| !b.is_null() && **b != false && b.as_str() != Some(""));
    if basis.is_some() {
        let order: Vec<&str> = r.get("failover_order").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        out.push_str("; failover order: ");
        out.push_str(&if order.is_empty() { "none eligible".to_owned() } else { order.join(" -> ") });
    } else if let (false, Some(proj)) = (rows.is_empty(), r.get("failover_projection").filter(|p| p.is_object())) {
        out.push_str("; ");
        out.push_str(&failover_projection_text(proj));
    } else if !rows.is_empty() {
        out.push_str("; failover order UNKNOWN (no eligible target proven; routing candidate evidence unavailable)");
    }
    out
}

pub fn pool_lines(pools: &[&crate::pools::Pool], unread: usize, s: &crate::settings::Settings, now: f64, sense: impl Fn(&crate::pools::Pool) -> Vec<(String, String)>)
                  -> Vec<String> {
    let mut out = Vec::new();
    let mut grouped: std::collections::BTreeMap<String, Vec<&crate::pools::Pool>> = std::collections::BTreeMap::new();
    let draw = |p: &crate::pools::Pool, prefix: String, indent: &str, out: &mut Vec<String>| {
        out.push(prefix + &pool_text(&p.room));
        out.extend(sense(p).into_iter().map(|(kind, why)| format!("{indent}{}: {why}", kind.to_uppercase())));
    };
    for p in pools {
        if p.room.get("quota_group").is_some_and(|g| !g.is_null()) {
            grouped.entry(p.provider.clone().unwrap_or_else(|| p.family.clone())).or_default().push(p);
        } else {
            draw(p, "  pool ".into(), "    ", &mut out);
        }
    }
    for (family, meters) in grouped {
        out.push(format!("  {family} quota meters:"));
        out.extend(group_lines(&meters, s, now));
        for p in meters {
            let group = p.room.get("quota_group").and_then(Value::as_str).unwrap_or_default();
            draw(p, format!("    {group}: "), "      ", &mut out);
        }
    }
    if unread > 0 {
        out.push(format!("  {unread} detail pool{} unread", plural(unread as i64)));
    }
    out
}

/// One line per model group read in more than one account (the agy meter's one pool per account, crate::agymeter):
/// the group as one family, each account's room and reset side by side.
fn group_lines(meters: &[&crate::pools::Pool], s: &crate::settings::Settings, now: f64) -> Vec<String> {
    let rank = |p: &crate::pools::Pool| (
        p.scope.as_deref() != Some("detail"),
        p.quota_known && p.remaining_pct.is_some(),
        p.why.is_none(),
    );
    let mut groups: std::collections::BTreeMap<&str, Vec<&crate::pools::Pool>> = std::collections::BTreeMap::new();
    for p in meters {
        let Some(g) = p.room.get("quota_group").and_then(Value::as_str) else { continue };
        let entry = groups.entry(g).or_default();
        if let Some(acct) = p.room.get("account").and_then(Value::as_str).filter(|a| !a.is_empty()) {
            if let Some(slot) = entry.iter_mut().find(|q| {
                q.room
                    .get("account")
                    .and_then(Value::as_str)
                    .is_some_and(|a| a.eq_ignore_ascii_case(acct))
            }) {
                if rank(p) > rank(slot) {
                    *slot = p;
                }
                continue;
            }
        }
        entry.push(p);
    }
    groups.into_iter().filter(|(_, ps)| ps.len() > 1).map(|(group, ps)| {
        let said: Vec<String> = ps.iter().map(|p| {
            let who = p.room.get("account").and_then(Value::as_str).map_or_else(|| p.name.clone(), str::to_owned);
            let left = match p.remaining_pct.filter(|_| p.quota_known) {
                Some(l) => format!("{}% left", g(l)),
                None => format!("UNKNOWN ({})", p.why.as_deref().or(p.says.as_deref()).unwrap_or("unread")),
            };
            let note = p.room.get("last_good_note").and_then(Value::as_str).map_or_else(String::new, |s| format!(" ({s})"));
            let reset = p.reset_h.map_or_else(|| "reset UNKNOWN".to_owned(), |h| format!("resets in {}", age_dh(h * 3600.0)));
            let five = p.remaining_pct.filter(|l| *l > 0.0)
                .and_then(|_| p.room.get("five_hour").and_then(num).filter(|f| (0.0..=1.0).contains(f)))
                .map_or_else(String::new, |f| {
                    let pct = (f * 1000.0).round() / 10.0;
                    match p.room.get("five_resets_at").and_then(num).filter(|t| *t > now) {
                        Some(at) => format!(" (5h {}% left, resets in {})", g(pct), age_hm(at - now)),
                        None => format!(" (5h {}% left)", g(pct)),
                    }
                });
            format!("{who} {left}{note}, {reset}{five}")
        }).collect();
        let read: Vec<f64> = ps.iter().filter(|p| p.quota_known).filter_map(|p| p.remaining_pct).collect();
        let whole = if read.len() == ps.len() {
            format!("; together {}% of {}%{}", g(read.iter().sum::<f64>()), ps.len() * 100, budget_text(&ps, s, now))
        } else {
            format!("; together UNKNOWN ({} of {} accounts read)", read.len(), ps.len())
        };
        format!("    {group}, one family of {} accounts: {}{whole}", ps.len(), said.join("; "))
    }).collect()
}

/// The accounts as one budget, from the number their mode is judged on (`modes::weekly_budget`): what each refill brings
/// and when, what they burn together an hour, and whether all are empty before the soonest refill.
fn budget_text(ps: &[&crate::pools::Pool], s: &crate::settings::Settings, now: f64) -> String {
    let who = |p: &crate::pools::Pool| p.room.get("account").and_then(Value::as_str).map_or_else(|| p.name.clone(), str::to_owned);
    let mut refills: Vec<(f64, f64, String)> = ps.iter()
        .filter_map(|p| Some((p.reset_h?, 100.0 - p.remaining_pct.filter(|l| *l < 100.0)?, who(p))))
        .collect();
    refills.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut out = String::new();
    if !refills.is_empty() {
        let each: Vec<String> = refills.iter().map(|(h, add, name)| format!("+{}% in {} ({name})", g(*add), age_dh(h * 3600.0))).collect();
        out.push_str(&format!("; then {}", each.join(", ")));
    }
    let Some(whole) = crate::modes::weekly_budget(ps, s, now) else { return out + "; burn UNKNOWN" };
    let Some(burn) = whole.burn_pct_h else { return out + "; burn UNKNOWN" };
    out.push_str(&format!("; burn {burn:.2}%/h"));
    match whole.forecast.dry_at {
        Some(at) => out.push_str(&format!("; {} empty at {}", if ps.len() == 2 { "both" } else { "all" }, crate::clock::utc_stamp(at))),
        None => {
            if let Some((h, _, name)) = refills.first() {
                out.push_str(&format!("; lasts to the refill of {name} in {}", age_dh(h * 3600.0)));
            }
        }
    }
    out
}


pub(crate) fn unmoved(fig: &Value, word: Option<&str>) -> Option<i64> {
    let word = word?;
    let pace = fig["pace"].as_array()?.iter().find(|p| p["window"] == word)?;
    if num(&pace["pct_per_h"]) != Some(0.0) {
        return None;
    }
    fig["ledger"][word]["requests"].as_i64().filter(|n| *n > 0 && fig["ledger"][word]["requests"].is_i64())
}

fn pace_text(p: &Value, ledger: &Value) -> String {
    let window = p["window"].as_str().unwrap_or("None");
    let Some(rate) = num(&p["pct_per_h"]) else {
        return format!("UNKNOWN over the last {window} ({})", p["why"].as_str().unwrap_or("None"));
    };
    if let Some(n) = ledger["requests"].as_i64().filter(|n| rate == 0.0 && *n != 0) {
        return format!("UNKNOWN over the last {window} (no account's gauge moved while the proxy-usage ledger counted {n} request{})", plural(n));
    }
    let mut out = format!("{rate:.2}%/h over the last {window}");
    if p["floor"].as_bool() == Some(true) {
        let mut notes: Vec<String> = p["short"].as_array().into_iter().flatten().map(|x| {
            let label = x["label"].as_str().unwrap_or("None");
            if let Some(why) = x["why"].as_str().filter(|w| !w.is_empty()) {
                format!("{label}: unread in it ({why})")
            } else {
                let floors: Vec<&str> = x["floor_why"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                if floors.is_empty() {
                    format!("{label}: its readings cover {}h", num(&x["covered_h"]).map_or("None".into(), g))
                } else {
                    format!("{label}: {}", floors.join(", "))
                }
            }
        }).collect();
        notes.extend(p["stale_base"].as_array().into_iter().flatten().filter_map(Value::as_str)
            .map(|x| format!("{x} carries the base load, unread since its last reading")));
        out.push_str(&if notes.is_empty() { " (a floor)".to_owned() } else { format!(" (a floor: {})", notes.join("; ")) });
    }
    if let Some(idle) = p["idle"].as_array().filter(|i| !i.is_empty()) {
        let names: Vec<&str> = idle.iter().filter_map(Value::as_str).collect();
        let who = if names.len() <= 2 { names.join(", ") } else { format!("{} accounts", names.len()) };
        out.push_str(&format!(" ({who} unread in it, counted idle: not the base load)"));
    }
    out
}

fn in_(at: f64, now: f64) -> String {
    if at > now { format!("in {}", age_dh(at - now)) } else { "passed".into() }
}

fn meter_text(m: &Value, row: &Value, now: f64) -> Option<String> {
    let (at, used) = (num(&m["reset_at"]), num(&m["used_pct"]));
    let kind = m["kind"].as_str().unwrap_or("None");
    if let Some(at) = at.filter(|a| *a <= now) {
        return Some(format!("{kind} refilled {}, unread since", when(at)));
    }
    if at.is_none() && used.is_none() {
        return None;
    }
    let floor = if row["bound"] == "upper" || m["aged"] == true { "≥" } else { "" };
    let read = num(&m["read_at"]);
    let age_said = match (read, num(&row["read_at"])) {
        (Some(r), None) => format!(", read {} ago", age_dh(now - r)),
        (Some(r), Some(rr)) if rr - r > 60.0 => format!(", read {} ago", age_dh(now - r)),
        _ => String::new(),
    };
    if at.is_none() && used.is_none_or(|u| u == 0.0) {
        return Some(format!("{kind} {floor}0% used{age_said}"));
    }
    let reset = at.map_or_else(|| "reset UNKNOWN".into(), |a| format!("resets {}, {}", when(a), in_(a, now)));
    let Some(used) = used else { return Some(format!("{kind} UNKNOWN, {reset}{age_said}")) };
    if used >= 100.0 {
        return Some(format!("{kind} walled until {}{age_said}", at.map_or_else(|| "UNKNOWN".into(), |a| format!("{}, {}", when(a), in_(a, now)))));
    }
    Some(format!("{kind} {floor}{}% used, {reset}{age_said}", g(used)))
}

/// An account row's reset when its reading dates none: its meter's catalog rule (`reset undated: hourly window, dated by
/// ...`), else `reset UNKNOWN`.
fn undated(r: &Value) -> String {
    r["reset_rule"].as_str().map_or_else(|| "reset UNKNOWN".into(), |rule| format!("reset undated: {rule}"))
}

fn lasts_text(r: &Value, fig: &Value, now: f64) -> String {
    // The member's own pace basis (fold::pace_basis: its recent pace when a lull, or a burst that empties it within the dry
    // window, departs from the dry window's), else the pool's dry window for a fold that named none.
    let word = r["basis"]["window"].as_str().or_else(|| fig["dry"]["window"].as_str()).map(str::to_owned).or_else(|| {
        r["pace"].as_array().and_then(|p| p.last()).and_then(|p| p["window"].as_str()).map(str::to_owned)
    }).unwrap_or_else(|| "24h".into());
    let p = r["pace"].as_array().into_iter().flatten().find(|x| x["window"] == word.as_str());
    let Some(rate) = p.and_then(|p| num(&p["pct_per_h"])) else {
        let why = p.and_then(|p| p["why"].as_str()).filter(|w| !w.is_empty()).unwrap_or("no reading");
        return format!("lasts UNKNOWN (its {word} pace unmeasured: {why})");
    };
    let p = p.expect("a pace with a rate");
    if num(&p["covered_h"]) == Some(0.0) {
        return format!("lasts UNKNOWN (no reading inside the last {word})");
    }
    let floor = p["floor"] == true || r["bound"] == "upper";
    if rate <= 0.0 {
        if let Some(n) = unmoved(fig, Some(&word)) {
            return format!("lasts UNKNOWN (no account's gauge moved over the last {word} while the proxy-usage ledger counted {n} request{})", plural(n));
        }
    }
    let note = r["basis"]["note"].as_str().filter(|n| !n.is_empty()).map_or_else(String::new, |n| format!("; {n}"));
    let said = format!("at its {word} pace ({rate:.2}%/h{}{note})", if p["floor"] == true { ", a floor" } else { "" });
    let reset = num(&r["next_reset_at"]);
    if reset.is_none() && rate <= 0.0 {
        return format!("lasts UNKNOWN ({}; not drawn {said})", undated(r));
    }
    let left = num(&r["left_pct"]).unwrap_or(0.0);
    if rate <= 0.0 || reset.is_some_and(|reset| now + left / rate * HOUR >= reset) {
        return format!("lasts past its reset {said}{}", if floor { ", unless it draws faster" } else { "" });
    }
    format!("lasts {}{} {said}", if floor { "at most " } else { "" }, age_dh(left / rate * HOUR))
}

fn size(r: &Value) -> f64 {
    num(&r["size"]).unwrap_or(1.0)
}

fn drawable(r: &Value) -> bool {
    r["excluded"].is_null() && r["takeable"] != false && matches!(r["state"].as_str(), Some("fresh" | "aged"))
}

fn row_text(r: &Value, fig: &Value, now: f64, sized: bool) -> String {
    let head = format!("{}{}", r["label"].as_str().unwrap_or("?"), if r["base"] == true { " [base load]" } else { "" });
    let state = r["state"].as_str().unwrap_or("unread");
    if state == "unread" {
        return format!("{head} UNKNOWN ({})", r["why"].as_str().filter(|w| !w.is_empty()).unwrap_or("never read"));
    }
    let mut age_said = num(&r["read_at"]).map_or_else(|| "never read".into(), |at| {
        if r["source"] == crate::statusreading::SOURCE { crate::statusreading::said(now - at) } else { format!("read {} ago", age_dh(now - at)) }
    });
    if r["stated"].is_object() {
        age_said = format!("stated ({} by {}), {age_said}", r["stated"]["source"].as_str().unwrap_or("?"), r["stated"]["by"].as_str().unwrap_or("?"));
    }
    if r["source"].as_str().is_some_and(|s| s.starts_with("owner-observed")) {
        age_said.push_str(" by the owner (capacity.observed_readings)");
    }
    let nxt = num(&r["next_reset_at"]);
    let mut facts = Vec::new();
    let lead;
    if state == "walled" {
        lead = format!("{head} walled until {}", nxt.map_or_else(|| "UNKNOWN".into(), when));
        facts.push(nxt.map_or_else(|| "reset UNKNOWN".into(), |n| in_(n, now)));
        facts.push(age_said);
    } else {
        let upper = r["bound"] == "upper";
        lead = format!("{head} {}{}% left", if upper { "≤" } else { "" }, num(&r["left_pct"]).map_or("None".into(), g));
        facts.push(format!("{}{}% used, {}", if upper { "≥" } else { "" }, num(&r["used_pct"]).map_or("None".into(), g),
                           nxt.map_or_else(|| undated(r), |n| format!("resets {}, {}", when(n), in_(n, now)))));
        facts.extend(r["meters"].as_array().into_iter().flatten().filter_map(|m| meter_text(m, r, now)));
        if r["excluded"].is_null() && r["takeable"] != false {
            facts.push(lasts_text(r, fig, now));
        }
        facts.push(age_said);
    }
    if r["unsized"] == true {
        facts.push(format!("not in the pool's sum: {}", r["size_why"].as_str().unwrap_or("size UNKNOWN")));
    }
    let left = num(&r["left_pct"]).unwrap_or(0.0);
    if sized && state != "walled" && left != 0.0 && drawable(r) {
        let worth = (size(r) * left * 10.0).round_ties_even() / 10.0;
        facts.push(format!("worth {}{}% of the pool", if r["bound"] == "upper" { "≤" } else { "" }, g(worth)));
    }
    if let Some(ex) = r["excluded"].as_str() {
        facts.push(format!("out: {ex}"));
    } else if r["takeable"] == false && state != "walled" {
        facts.push(format!("out: {}", r["why"].as_str().filter(|w| !w.is_empty()).unwrap_or(crate::publisher::kernel::NO_REASON)));
    }
    let recent: Vec<String> = r["taken"].as_array().into_iter().flatten()
        .filter(|t| t["kind"] != "implied" && num(&t["at"]).is_some_and(|at| now - at <= DAY_S))
        .map(|t| format!("{}, {}", when(num(&t["at"]).unwrap_or(0.0)), t["kind"].as_str().unwrap_or("None"))).collect();
    if !recent.is_empty() {
        facts.push(format!("reset taken {}", recent.join(", ")));
    }
    format!("{lead} ({})", facts.join("; "))
}

fn accounts_text(fig: &Value, now: f64) -> String {
    let mut rows: Vec<&Value> = fig["accounts"].as_array().into_iter().flatten().collect();
    let mut sizes: Vec<u64> = rows.iter().filter(|r| r["unsized"] != true).map(|r| size(r).to_bits()).collect();
    sizes.sort_unstable();
    sizes.dedup();
    let sized = sizes.len() > 1;
    let rank = |r: &Value| -> (u8, f64) {
        let state = r["state"].as_str().unwrap_or("unread");
        if r["unsized"] == true {
            (3, 0.0)
        } else if state == "unread" || !r["excluded"].is_null() || (r["takeable"] == false && state != "walled") {
            (2, 0.0)
        } else if state == "walled" {
            (1, num(&r["next_reset_at"]).unwrap_or(f64::INFINITY))
        } else {
            (0, 0.0)
        }
    };
    rows.sort_by(|a, b| { let (x, y) = (rank(a), rank(b)); x.0.cmp(&y.0).then(x.1.total_cmp(&y.1)) });
    let said: Vec<String> = rows.iter().map(|r| row_text(r, fig, now, sized)).collect();
    if said.is_empty() { "no account".into() } else { said.join(", ") }
}

/// Display only: the existing weighted room is a floor if it has no upper-bound contributors and each
/// unread member was read before. A failed answer's last_read_at is not the fold's read_at or mode evidence.
pub(crate) fn partial_floor(fig: &Value) -> Option<(f64, Vec<&Value>)> {
    let room = &fig["room"];
    let pct = num(&room["pct"]).filter(|_| room["upper"].as_array().is_none_or(Vec::is_empty))?;
    let unread = room["unread"].as_array().filter(|u| !u.is_empty())?;
    let accounts = fig["accounts"].as_array()?;
    let rows = unread.iter().map(|label| {
        let row = accounts.iter().find(|r| r["label"] == *label)?;
        num(&row["last_read_at"]).or_else(|| num(&row["read_at"]))?;
        Some(row)
    }).collect::<Option<Vec<_>>>()?;
    Some((pct, rows))
}

/// `h… (why), c…`: each member the fold room leaves out of its sum, with why its account row says it is unread.
fn unread_said(fig: &Value) -> String {
    let rows = fig["accounts"].as_array();
    fig["room"]["unread"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|label| {
        let why = rows.and_then(|r| r.iter().find(|r| r["label"] == label)).and_then(|r| r["why"].as_str()).filter(|w| !w.is_empty());
        why.map_or_else(|| label.to_owned(), |why| format!("{label} ({why})"))
    }).collect::<Vec<_>>().join(", ")
}

/// A room's display-only floor and the unread members it leaves out (set by `room` from `partial_floor`): what creds and the
/// run-next digest both say as "at least N%" with the unread named. Never a quota reading: it admits nothing.
pub fn floor_of(room: &Map<String, Value>) -> Option<(f64, &str)> {
    let pct = room.get("floor_pct").and_then(num)?;
    Some((pct, room.get("unread_said").and_then(Value::as_str).unwrap_or("UNKNOWN")))
}

pub fn fold_text(fig: &Value, now: f64) -> String {
    if !fig.is_object() {
        return "pool fold UNKNOWN (no fold published)".into();
    }
    let room = &fig["room"];
    let mut parts = Vec::new();
    let unread: Vec<&str> = room["unread"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let pct = if unread.is_empty() { num(&room["pct"]) } else { partial_floor(fig).map(|(pct, _)| pct) };
    match pct {
        None => parts.push(format!("room UNKNOWN: {}", accounts_text(fig, now))),
        Some(pct) => {
            let upper: Vec<&str> = room["upper"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            let credit = num(&room["credit_pct"]).filter(|c| *c != 0.0).map_or_else(String::new, |c| format!(" + {}% credit", round(c)));
            let partial = if unread.is_empty() { String::new() } else {
                let n = fig["accounts"].as_array().map_or(0, Vec::len);
                format!(" in the {} of {n} accounts read ({} UNKNOWN, not in the sum)", n.saturating_sub(unread.len()), unread.join(", "))
            };
            let shown = if unread.is_empty() { round(pct).to_string() } else { pct.to_string() };
            parts.push(format!("{}{}{}% usable of {}%{credit}{partial}: {}", if upper.is_empty() { "" } else { "≤" },
                               if unread.is_empty() { "" } else { "at least " }, shown,
                               num(&room["of_pct"]).map_or("None".into(), |o| round(o).to_string()), accounts_text(fig, now)));
            if !upper.is_empty() {
                parts.push(format!("room an upper bound: {} aged or drawn since", upper.join(", ")));
            }
            if let Some(unproven) = room["unsized"].as_array().filter(|u| !u.is_empty()) {
                let names: Vec<&str> = unproven.iter().filter_map(Value::as_str).collect();
                parts.push(format!("sizes unproven: {} counted as one account each", names.join(", ")));
            }
        }
    }
    if let Some(beside) = room["beside"].as_array().filter(|b| !b.is_empty()) {
        let said: Vec<String> = beside.iter().map(|b| format!("{} {}", b["label"].as_str().unwrap_or("None"),
            num(&b["used_pct"]).map_or("UNKNOWN".into(), |u| format!("{}% used", g(u))))).collect();
        parts.push(format!("beside the sum, size UNKNOWN: {}", said.join(", ")));
    }
    let paces: Vec<String> = fig["pace"].as_array().into_iter().flatten()
        .map(|p| pace_text(p, &fig["ledger"][p["window"].as_str().unwrap_or_default()])).collect();
    parts.push(if paces.is_empty() { "pace UNKNOWN (no window set)".into() } else { format!("pace {}", paces.join(", ")) });
    let rule = fig["accounts"].as_array().into_iter().flatten().find_map(|r| r["reset_rule"].as_str());
    match fig["next_reset"].as_object() {
        None if rule.is_some() => parts.push(format!("next pool reset undated: {}", rule.unwrap_or_default())),
        None => parts.push("next pool reset UNKNOWN (no account at least the refill floor used resets ahead)".into()),
        Some(nxt) => {
            let at = nxt.get("at").and_then(num).unwrap_or(now);
            let refills: Vec<String> = nxt.get("refills").and_then(Value::as_array).into_iter().flatten().map(|x| format!("{} {}{}%",
                x["label"].as_str().unwrap_or("None"), if x["floor"] == true { "≥" } else { "" }, num(&x["used_pct"]).map_or("None".into(), g))).collect();
            parts.push(format!("next pool reset in {} ({}: {} refill)", age_dh(at - now), when(at), refills.join(", ")));
        }
    }
    if let Some(sus) = fig["sustainable"].as_object() {
        let n = |k: &str| sus.get(k).and_then(num);
        let credit = n("credit_pct").filter(|c| *c != 0.0).map_or_else(String::new, |c| format!(" + {}% credit", round(c)));
        parts.push(format!("sustainable {:.2}%/h = {}% left{credit} / {}", n("pct_per_h").unwrap_or(0.0), round(n("room_pct").unwrap_or(0.0)),
                           age_dh(n("until").unwrap_or(0.0) - num(&fig["at"]).unwrap_or(0.0))));
    }
    let (dry, reserve) = (&fig["dry"], &fig["reserve"]);
    let window = dry["window"].as_str().unwrap_or("None");
    if num(&dry["pct_per_h"]).is_none() {
        parts.push(format!("dry UNKNOWN ({})", dry["why"].as_str().unwrap_or("None")));
    } else if dry["known"] != true {
        parts.push(format!("at the {window} pace dry UNKNOWN ({})", dry["why"].as_str().unwrap_or("None")));
    } else {
        let said: Vec<&str> = [(dry["floor"] == true).then_some("a floor, so dry is at the latest"), dry["basis_note"].as_str()]
            .into_iter().flatten().filter(|s| !s.is_empty()).collect();
        let lead = format!("at the {window} pace{}", if said.is_empty() { String::new() } else { format!(" ({})", said.join("; ")) });
        let said = match num(&dry["at"]) {
            None => num(&dry["through"]).map_or_else(|| "no dry time".into(), |t| format!("no dry time through the last reset {}", when(t))),
            Some(at) => {
                let until = num(&dry["until"]).map_or_else(String::new, |u| format!(", {} before {}'s reset", age_dh(u - at), dry["label"].as_str().unwrap_or("None")));
                format!("whole pool dry {}{until}", if at > now { format!("in {}", age_dh(at - now)) } else { "now".into() })
            }
        };
        parts.push(format!("{lead} {said}"));
    }
    if let Some(even) = num(&dry["break_even_pct_per_h"]) {
        parts.push(format!("break-even {even:.2}%/h"));
    }
    let (weekly, fable) = (reserve["weekly"].as_i64().unwrap_or(0), reserve["fable"].as_i64().unwrap_or(0));
    if weekly != 0 || fable != 0 {
        let until = num(&reserve["valid_until"]).map_or_else(String::new, |u| format!(", until {}", when(u)));
        let mut said = format!("reserve {weekly} weekly reset{} held ({}{until})", plural(weekly), reserve["basis"].as_str().unwrap_or("None"));
        if weekly != 0 && dry["known"] == true {
            said.push_str(&format!(": {} with them", num(&dry["reserve_at"])
                .map_or_else(|| "no dry time through the last reset".into(), |r| format!("dry in {}", age_dh(r - now)))));
        }
        if fable != 0 {
            said.push_str(&format!("; {fable} Fable-only (contingent, not counted)"));
        }
        parts.push(said);
    } else if reserve["used"].is_null() {
        parts.push("reserve: no held reset stated (the owner declares them in capacity.banked_resets)".into());
    }
    for u in reserve["used"].as_array().into_iter().flatten() {
        let at: Vec<String> = u["used"].as_array().into_iter().flatten().filter_map(num).map(when).collect();
        parts.push(format!("{}: {} held, used {}", u["label"].as_str().unwrap_or("None"), u["held"], at.join(" and ")));
    }
    for u in reserve["used_unknown"].as_array().into_iter().flatten() {
        parts.push(format!("{}: whether its held reset was used is UNKNOWN ({})", u["label"].as_str().unwrap_or("None"),
                           u["used_unknown"].as_str().unwrap_or("None")));
    }
    match fig["base"].as_object() {
        None => parts.push("base load: no account observed carrying it".into()),
        Some(b) => {
            let at = b.get("at").and_then(num).map_or_else(String::new, |a| format!(", {} ago", age_dh(now - a)));
            parts.push(format!("base load on {} ({}{at}{})", b.get("label").and_then(Value::as_str).unwrap_or("None"),
                               b.get("source").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("observed"),
                               if b.get("carried") == Some(&json!(true)) { ", carried from an earlier fold" } else { "" }));
        }
    }
    if let Some(at) = num(&fig["at"]).filter(|at| now - at > 60.0) {
        parts.push(format!("folded {} ago", age_dh(now - at)));
    }
    parts.join("; ")
}

fn historical_text(fig: &Value, now: f64) -> String {
    let room = &fig["room"];
    let mut parts: Vec<String> = num(&room["pct"]).map(|left| format!("recorded {}% left{}", round(left),
        num(&room["of_pct"]).map_or_else(String::new, |o| format!(" of {}%", round(o))))).into_iter().collect();
    if let Some(at) = num(&fig["at"]) {
        parts.push(format!("folded {} ago", age_dh(now - at)));
    }
    for row in fig["accounts"].as_array().into_iter().flatten() {
        let Some(read) = num(&row["read_at"]) else { continue };
        let mut detail = vec![format!("read {} ago", age_dh(now - read))];
        if let Some(used) = num(&row["used_pct"]) {
            detail.push(format!("recorded {}% used", g(used)));
        }
        if let Some(reset) = num(&row["reset_at"]) {
            detail.push(format!("recorded reset {}", when(reset)));
        }
        parts.push(format!("{} ({})", row["label"].as_str().filter(|l| !l.is_empty()).unwrap_or("account"), detail.join(", ")));
    }
    parts.join("; ")
}
