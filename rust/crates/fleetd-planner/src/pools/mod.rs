
use fleetd_infra::filecache::FileStamp;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const HOUR: f64 = 3600.0;
const KNOWN_STATES: [&str; 4] = ["AHEAD", "BEHIND", "ON PACE", "SPENT"];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Forecast {
    pub break_even: Option<f64>,
    pub dry_at: Option<f64>,
    pub through: Option<f64>,
    pub known: bool,
    pub why: Option<String>,
    pub adjustment_unread: bool,
}

/// One pool as the record states it, with its age.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pool {
    pub name: String,
    pub family: String,
    /// The provider a bucket pool belongs to (the pane host's Antigravity buckets), which keys its mode.
    pub provider: Option<String>,
    pub scope: Option<String>,
    pub homed: bool,
    pub project: Option<String>,
    pub members: Vec<String>,
    pub state: String,
    pub quota_known: bool,
    /// What is left, in percent of one account, or None: UNKNOWN, and `says` says why.
    pub remaining_pct: Option<f64>,
    pub capacity_pct: Option<f64>,
    pub credit_pct: Option<f64>,
    /// The measured burn and the window it was measured over.
    pub burn_pct_h: Option<f64>,
    pub burn_window: Option<String>,
    pub reset_h: Option<f64>,
    pub pace_reset_h: Option<f64>,
    /// The producer read the pool SPENT (its wall).
    pub spent: bool,
    pub forecast: Forecast,
    /// When the pool's reading was taken (its `ts`), and the age of its newest account observation.
    pub measured_at: Option<f64>,
    pub age_s: Option<f64>,
    /// Why the board prints the pool UNKNOWN (the record's own reason, or its staleness).
    pub why: Option<String>,
    pub past_reset_unread: Vec<(String, Option<f64>)>,
    /// A folded room whose accounts it read hold `.0` percent beside members unread since an earlier read (`.1`, each with why: a stale pane-host reading, never a never-read account).
    pub floor_read: Option<(f64, Vec<String>)>,
    pub unread: Vec<(String, Option<String>)>,
    pub says: Option<String>,
    pub room: serde_json::Map<String, Value>,
    /// The held weekly resets the modes count in this pool's room, each (pool points, expiry, whose): set only on the pool
    /// as the mode conditions read it (`modes` `seen`), never on the published one. The owner presses a held reset on a
    /// member whose week is spent; one still held at its expiry is lost with the room it would have opened
    /// (`resets_expire_unspent>=N`).
    pub held_expiring: Vec<(f64, f64, String)>,
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite())
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

impl Pool {
    pub fn to_json(&self) -> Value {
        json!({"name": self.name, "family": self.family, "state": self.state, "remaining_pct": self.board_pct(),
               "age_s": self.age_s, "why": self.why, "floor": self.floor().is_some(),
               "past_reset_unread": self.past_reset_unread.iter().map(|(l, _)| l).collect::<Vec<_>>()})
    }

    /// Why the room is a floor (members past their reset, unread, counted as zero supply), or None when it is the pool's.
    pub fn floor(&self) -> Option<String> {
        let n = self.past_reset_unread.len();
        (n > 0).then(|| {
            let said: Vec<String> = self.past_reset_unread.iter()
                .map(|(l, at)| format!("{l} reset {}", at.map_or("UNKNOWN".into(), crate::clock::utc_stamp)))
                .collect();
            format!("{n} account{} past their reset, unread: {}; each counted as zero supply, so the room is a floor",
                    if n == 1 { "" } else { "s" }, said.join(", "))
        })
    }

    /// `; unread: e… (no 168h window read)`: the members no reading covers, or nothing when the record lists none.
    fn unread_said(&self) -> String {
        if self.unread.is_empty() {
            return String::new();
        }
        let said: Vec<String> = self.unread.iter()
            .map(|(l, why)| why.as_ref().map_or_else(|| l.clone(), |w| format!("{l} ({w})")))
            .collect();
        format!("; unread: {}", said.join(", "))
    }

    /// The board's figure: the room, unless the board has a reason to print UNKNOWN.
    fn board_pct(&self) -> Option<f64> {
        self.why.is_none().then_some(self.remaining_pct).flatten()
    }

    pub fn line(&self) -> String {
        match self.board_pct() {
            Some(left) => format!(
                "  pool {} ({}): {}{left}% left{}, {}, read {}",
                self.name,
                self.family,
                if self.floor().is_some() { "at least " } else { "" },
                self.floor().map_or(String::new(), |f| format!(" ({f})")),
                self.state,
                self.age_s.map_or("at an UNKNOWN time (no observation time)".into(), |a| format!("{} ago", span(a)))
            ),
            None => {
                let partial = (!self.quota_known && self.says.is_none()).then(|| crate::rooms::floor_of(&self.room)).flatten();
                if let Some((pct, unread)) = partial {
                    format!("  pool {} ({}): at least {pct}% left (floor from the accounts read); unread: {unread}", self.name, self.family)
                } else {
                    format!("  pool {} ({}): UNKNOWN ({}){}", self.name, self.family,
                        self.why.as_deref().unwrap_or("no reason given"), self.unread_said())
                }
            },
        }
    }

    /// One record pool at `now`; `stale` is the record's own staleness, which unreads every pool, and `reader` the usage
    /// reader's own state, which an UNKNOWN Claude pool's row names (crate::rooms::ReaderSays).
    pub(crate) fn of(p: &Value, now: f64, stale: Option<&String>, reader: Option<&crate::rooms::ReaderSays>) -> Pool {
        Pool { room: crate::rooms::room(p, now, stale.map(String::as_str), reader), ..Pool::figures(p, now, stale, reader) }
    }

    /// One longtail pool at `now`: a vendor meter's (`vendor_pool`) or the stated ledger's (crate::stated::pools).
    pub(crate) fn longtail(p: &Value, now: f64, stale: Option<&String>, reader: Option<&crate::rooms::ReaderSays>) -> Pool {
        let mut pool = Pool::of(p, now, stale, reader);        if let Some(left) = num(&p["left_pct"]).filter(|_| pool.says.is_none() && pool.state != "UNKNOWN") {
            let reset_h = num(&p["reset_at"]).map(|at| ((at - now) / HOUR).max(0.0));
            (pool.remaining_pct, pool.quota_known, pool.why, pool.age_s, pool.reset_h) = (Some(left), true, None, num(&p["age_s"]), reset_h);
            pool.room.extend([("left_pct", json!(left)), ("quota_known", json!(true)), ("reset_h", json!(reset_h))].map(|(k, v)| (k.to_owned(), v)));
        }
        pool
    }

    /// The pool's own figures, the ones the modes and the door judge.
    fn figures(p: &Value, now: f64, stale: Option<&String>, reader: Option<&crate::rooms::ReaderSays>) -> Pool {
        let state = p["state"].as_str().unwrap_or("UNKNOWN").to_owned();
        let observed = p["account_details"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| num(&a["observed_at"]))
            .reduce(f64::max);
        let reset = |at: Option<f64>| at.map(|at| ((at - now) / HOUR).max(0.0));
        let mut pool = Pool {
            name: text(&p["name"]).unwrap_or_else(|| "UNKNOWN".into()),
            family: text(&p["family"]).unwrap_or_else(|| "UNKNOWN".into()),
            provider: text(&p["provider"]),
            scope: text(&p["scope"]),
            homed: p["homed"] == Value::Bool(true),
            project: text(&p["project"]),
            members: p["members"].as_array().into_iter().flatten().filter_map(text).collect(),
            quota_known: KNOWN_STATES.contains(&state.as_str()) || p["quota_known"] == Value::Bool(true),
            remaining_pct: num(&p["remaining_pct"]),
            capacity_pct: num(&p["capacity_pct"]),
            credit_pct: num(&p["credit_pct"]),
            burn_pct_h: num(&p["actual_pct_per_h"]),
            reset_h: reset(num(&p["next_reset_at"])),
            pace_reset_h: std::iter::once(&p["next_reset_at"])
                .chain(p["constraints"].as_array().into_iter().flatten().map(|c| &c["next_reset_at"]))
                .filter_map(num)
                .filter(|at| *at > now)
                .reduce(f64::min)
                .map(|at| (at - now) / HOUR),
            measured_at: num(&p["ts"]),
            age_s: observed.map(|t| now - t),
            why: stale.cloned().or_else(|| {
                (p["quota_known"] != Value::Bool(true) || num(&p["remaining_pct"]).is_none()).then(|| {
                    text(&p["why"]).unwrap_or_else(|| "quota UNKNOWN: the record names no reading".into())
                })
            }),
            unread: p["unread"].as_array().into_iter().flatten()
                .filter_map(|u| text(u).map(|l| (l, None)).or_else(|| text(&u["label"]).map(|l| (l, text(&u["why"])))))
                .collect(),
            state,
            ..Pool::default()
        };
        let expired = p.get("expired").is_some_and(|e| !e.is_null() && *e != Value::Bool(false))
            .then(|| text(&p["why"]).unwrap_or_else(|| "reading expired".into()));
        if let Some(why) = stale.or(expired.as_ref()) {
            pool.quota_known = false;
            pool.remaining_pct = None;
            pool.says = Some(why.clone());
            if expired.is_some() { pool.why = Some(why.clone()); }
            return pool;
        }
        // The wall is the producer's state, whichever shape carries the pool's figures (a folded pool too).
        pool.spent = pool.state == "SPENT";
        pool.past_reset_unread = p["assumed"].as_array().into_iter().flatten()
            .filter(|a| a["kind"] == "zero")
            .map(|a| (text(&a["label"]).unwrap_or_else(|| "UNKNOWN".into()), num(&a["reset_at"])))
            .collect();
        let forecast = |walk: &Value, dry_key: &str| Forecast {
            break_even: num(&walk["break_even_pct_per_h"]),
            dry_at: num(&walk[dry_key]),
            through: num(&walk["through"]),
            known: walk["known"] == Value::Bool(true),
            why: text(&walk["why"]),
            adjustment_unread: false,
        };
        let fold = &p["fold"];
        if fold.is_object() && (fold["dry"].is_object() || fold["room"].is_object()) {
            let dry = &fold["dry"];
            pool.forecast = forecast(dry, "at");
            pool.burn_window = text(&dry["window"]);
            pool.burn_pct_h = num(&dry["pct_per_h"]).filter(|_| crate::rooms::unmoved(fold, pool.burn_window.as_deref()).is_none());
            let room = &fold["room"];
            let unread = room["unread"].as_array().is_some_and(|u| !u.is_empty());
            if let (Some(pct), false) = (num(&room["pct"]), unread) {
                pool.remaining_pct = Some(pct);
                pool.capacity_pct = num(&room["of_pct"]);
                pool.quota_known = true;
            } else if let Some(pct) = num(&room["pct"]).filter(|_| !pool.quota_known) {
                pool.floor_read = stale_unread(fold, room).map(|who| (pct, who));
            }
            if let Some(at) = num(&fold["next_reset"]["at"]) {
                pool.reset_h = reset(Some(at));
            }
            return pool;
        }
        pool.forecast = if p["reset_walk"].is_object() {
            forecast(&p["reset_walk"], "dry_at")
        } else {
            single_meter_forecast(&pool, p, now).unwrap_or_else(|| {
                Forecast { why: Some("dated single-meter or whole-pool forecast unread".into()), ..Forecast::default() }
            })
        };
        if pool.state == "UNKNOWN" {
            let headroom = p["quota_known"] == Value::Bool(true)
                && p["takeability_known"] == Value::Bool(true)
                && pool.remaining_pct.is_some();
            if !headroom {
                let why = text(&p["why"]).unwrap_or_else(|| "pool unread".into());
                let mut says = format!("no reading ({why})");
                if p.get("quota_known").is_some() {
                    let said = |k: &str| if p[k] == Value::Bool(true) { "known" } else { "UNKNOWN" };
                    says.push_str(&format!("; quota {}; takeability {}", said("quota_known"), said("takeability_known")));
                }
                says.push_str(&crate::rooms::reader_clause(p["family"].as_str().unwrap_or_default(), reader));
                pool.remaining_pct = None;
                pool.says = Some(says);
            }
        }
        pool
    }
}

fn single_meter_forecast(pool: &Pool, p: &Value, now: f64) -> Option<Forecast> {
    single_meter_credit(pool, p, now, 0.0)
}

pub(crate) fn single_meter_credit(pool: &Pool, p: &Value, now: f64, extra_credit: f64) -> Option<Forecast> {
    let accounts = p.get("accounts").or_else(|| pool.room.get("accounts"));
    let accounts_ok = match accounts {
        None | Some(Value::Null) => true,
        Some(v) => v.as_f64() == Some(1.0),
    };
    let (left, reset_h) = (pool.remaining_pct?, pool.reset_h?);
    if !pool.quota_known || !accounts_ok || pool.capacity_pct != Some(100.0) || !(0.0..=100.0).contains(&left) || reset_h <= 0.0 {
        return None;
    }
    let meter = json!({"key": "meter", "label": pool.name, "left_pct": left, "size": 1.0,
                       "next_reset_at": now + reset_h * HOUR, "credit_pct": pool.credit_pct.unwrap_or(0.0) + extra_credit});
    let rate = pool.burn_pct_h;
    let walk = crate::publisher::fold::refill_walk(&[&meter], rate.unwrap_or(0.0), now, reset_h, 0.0, &std::collections::BTreeMap::new());
    let fc = Forecast {
        break_even: num(&walk["break_even_pct_per_h"]), dry_at: num(&walk["dry_at"]), through: num(&walk["through"]),
        known: walk["known"] == Value::Bool(true), why: text(&walk["why"]), adjustment_unread: false,
    };
    Some(if rate.is_none() { Forecast { dry_at: None, known: false, why: Some("pace unread".into()), ..fc } } else { fc })
}

fn stale_unread(fold: &Value, room: &Value) -> Option<Vec<String>> {
    let labels: Vec<&str> = room["unread"].as_array()?.iter().filter_map(Value::as_str).collect();
    let rows = fold["accounts"].as_array()?;
    labels.iter().map(|l| {
        let row = rows.iter().find(|r| r["label"].as_str() == Some(*l))?;
        num(&row["read_at"])?;
        Some(match text(&row["why"]) { Some(why) => format!("{l} ({why})"), None => (*l).to_owned() })
    }).collect::<Option<Vec<String>>>().filter(|v| !v.is_empty())
}

pub use fleetd_infra::time::state_age as span;

const BURST_OF: [(&str, &str); 1] = [("antigravity", "gemini models")];
const BURST_MIN: f64 = 300.0;
const PACED_ON_KEYS: [&str; 14] = ["left_pct", "reset_h", "capacity_pct", "burn_pct_h", "burn_window", "burn_note", "burn_floor",
    "pace_why", "pace_reset_h", "pace_reset_kind", "break_even_pct_h", "forecast", "measured_at", "fresh_until"];

pub(crate) fn burst_paced(mut pools: Vec<Pool>, s: &crate::settings::Settings, now: f64) -> Vec<Pool> {
    for i in 0..pools.len() {
        let Some(group) = pools[i].room.get("burst_of").and_then(Value::as_str).filter(|g| !g.is_empty()).map(str::to_owned) else { continue };
        let weeks: Vec<_> = pools.iter().filter(|w| !w.homed && w.scope.as_deref() == Some("shared")
            && w.room.get("quota_group").and_then(Value::as_str).is_some_and(|g| g.eq_ignore_ascii_case(&group))).collect();
        let multiple = weeks.len() > 1;
        let weekly = match weeks.as_slice() {
            [one] => Some((*one).clone()),
            _ => crate::modes::weekly_budget(&weeks, s, now),
        };
        let p = &mut pools[i];
        if multiple {
            // The account pools already supply the decision. Keep the five-hour reading as a view, not a vote.
            p.room.insert("weekly_view".into(), json!(true));
        }
        let said = |k: &str, p: &Pool| p.room.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        let window_min = p.room.get("window_min").and_then(num).filter(|m| *m != 0.0);
        let window = window_min.map_or_else(|| "window unnamed".to_owned(), |m| format!("{}h", m / 60.0));
        let source = said("source", p).unwrap_or_else(|| "unnamed source".into());
        let burst = match p.remaining_pct.filter(|_| p.why.is_none()) {
            None => format!("burst {window} UNKNOWN ({})", said("says", p).or_else(|| p.why.clone()).unwrap_or_else(|| "unread".into())),
            Some(left) => format!("burst {window} {}% left{} ({source})", (left * 10.0).round() / 10.0,
                                  p.reset_h.map_or_else(String::new, |h| format!(", resets in {}", span(h * HOUR)))),
        };
        p.room.insert("burst".into(), json!({"window_min": window_min, "left_pct": p.remaining_pct, "reset_h": p.reset_h, "source": source}));
        let read = weekly.as_ref().filter(|w| w.quota_known && w.remaining_pct.is_some() && w.why.is_none());
        let Some(w) = read else {
            let why = match &weekly {
                None if multiple => format!("the {group} accounts lack a complete weekly reading"),
                None => format!("no {group} pool on the board"),
                Some(w) => format!("the {} is unread ({})", w.name,
                                   said("says", w).or_else(|| w.says.clone()).or_else(|| w.why.clone()).unwrap_or_else(|| "no reading".into())),
            };
            (p.quota_known, p.remaining_pct, p.reset_h, p.pace_reset_h, p.capacity_pct, p.state) = (false, None, None, None, None, "UNKNOWN".into());
            p.why = Some(format!("weekly UNKNOWN: {why}; a burst reading never sets the weekly pace"));
            let says = format!("weekly UNKNOWN ({why}; a burst reading never sets the weekly pace); {burst}");
            for (k, v) in [("quota_known", json!(false)), ("left_pct", Value::Null), ("reset_h", Value::Null), ("capacity_pct", Value::Null),
                           ("paced_on", Value::Null), ("pace_why", json!(format!("weekly UNKNOWN: {why}; a burst reading never sets the weekly pace"))),
                           ("says", json!(says.clone()))] {
                p.room.insert(k.into(), v);
            }
            p.says = Some(says);
            continue;
        };
        for k in PACED_ON_KEYS {
            p.room.insert(k.into(), w.room.get(k).cloned().unwrap_or(Value::Null));
        }
        (p.remaining_pct, p.capacity_pct, p.burn_pct_h, p.burn_window) = (w.remaining_pct, w.capacity_pct, w.burn_pct_h, w.burn_window.clone());
        (p.reset_h, p.pace_reset_h, p.forecast, p.measured_at, p.age_s) = (w.reset_h, w.pace_reset_h, w.forecast.clone(), w.measured_at, w.age_s);
        (p.quota_known, p.why, p.says, p.state) = (true, None, None, w.state.clone());
        let pace = w.burn_pct_h.map_or_else(String::new, |b| format!("; pace {b:.2}%/h over the last {} (the weekly's)",
                                                                     w.burn_window.as_deref().unwrap_or("its window")));
        let says = format!("window 7d (paced on the weekly: {}, {}); {burst}{pace}", w.name, said("source", w).unwrap_or_else(|| "unnamed source".into()));
        for (k, v) in [("left_pct", json!(w.remaining_pct)), ("quota_known", json!(true)), ("paced_on", json!(w.name)), ("says", json!(says))] {
            p.room.insert(k.into(), v);
        }
    }
    pools
}

pub fn vendor_pool(provider: &str, now: f64, slot: &Value, age: Option<f64>, max_age: f64, stale: Option<&str>) -> Value {
    let empty_map = serde_json::Map::new();
    let accounts = slot.get("accounts").and_then(Value::as_object).unwrap_or(&empty_map);
    let mut why = text(&slot["why"]).or_else(|| stale.filter(|s| !s.is_empty()).map(str::to_owned));
    if let Some(a) = age.filter(|a| *a > max_age && why.is_none()) {
        why = Some(format!("vendor meter reading stale (read {} ago, bound {}s)", span(a), max_age as i64));
    }
    let mut live: Vec<(&String, &Value, f64)> = accounts.iter()
        .filter_map(|(k, a)| { let l = num(&a["left_pct"])?; Some((k, a, num(&a["used_pct"]).unwrap_or(100.0 - l))) })
        .collect();
    live.sort_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.0.cmp(b.0)));
    let mut unread: Vec<String> = accounts.iter().filter(|(_, a)| num(&a["left_pct"]).is_none()).map(|(k, _)| k.clone()).collect();
    unread.sort();
    if why.is_none() && !accounts.is_empty() && live.is_empty() {
        let mut rs: Vec<String> = accounts.values().filter_map(|a| text(&a["why"])).collect();
        rs.sort();
        rs.dedup();
        if !rs.is_empty() { why = Some(rs.into_iter().take(3).collect::<Vec<_>>().join("; ")); }
    }
    let best = live.first().copied();
    if why.is_none() && best.is_some_and(|(_, b, _)| num(&b["left_pct"]).is_some_and(|l| l <= 0.0)) && !unread.is_empty() {
        why = Some(format!("every account that read is spent; {} unread (could still serve)", unread.into_iter().take(3).collect::<Vec<_>>().join(", ")));
    }
    let mut windows = Vec::new();
    for (k, a) in accounts {
        for w in a.get("windows").and_then(Value::as_array).into_iter().flatten() {
            if let Some(mut obj) = w.as_object().cloned() {
                obj.insert("account".into(), json!(k));
                windows.push(Value::Object(obj));
            }
        }
    }
    let used = best.filter(|_| why.is_none()).map(|(_, _, u)| u);
    let reset = best.and_then(|(_, b, _)| num(&b["reset_at"]));
    let mut window_min = best.and_then(|(_, b, _)| b.get("window_min")).cloned().unwrap_or(Value::Null);
    let burst_of = BURST_OF.iter().find(|(p, _)| *p == provider).map(|(_, g)| *g);
    if burst_of.is_some() && window_min.is_null() && reset.is_some_and(|r| (0.0..=BURST_MIN * 60.0).contains(&(r - (now - age.unwrap_or(0.0))))) {
        window_min = json!(BURST_MIN);
    }
    let pool_word = text(&slot["pool"]).unwrap_or_else(|| provider.to_owned());
    let name = format!("{pool_word} pool");
    let mut members: Vec<String> = accounts.keys().cloned().collect();
    members.sort();
    let mut doc = json!({"name": name, "family": pool_word, "scope": "shared", "pool_id": name, "accounts": accounts.len().max(1),
           "ts": now, "state": if used.is_none() { "UNKNOWN" } else { "READ" }, "used_pct": used,
           "left_pct": used.map(|u| ((100.0 - u) * 10.0).round() / 10.0), "capacity_pct": 100.0,
           "window_min": window_min, "burst_of": burst_of,
           "reset_at": best.and_then(|(_, b, _)| b.get("reset_at")).cloned().unwrap_or(Value::Null),
           "source": "vendor meter", "vendor_provider": provider, "age_s": age, "windows": windows,
           "fresh_until": age.map(|a| now - a + max_age),
           "members": members, "accounts_detail": Value::Object(accounts.clone()),
           "best_account": best.map(|(k, _, _)| k), "why": why});
    if let Some((_, b, _)) = best.filter(|_| why.is_none()) {
        (doc["burn_pct_h"], doc["burn_window"]) = (b["burn_pct_h"].clone(), b["burn_window"].clone());
    }
    if let Some(fams) = slot.get("families").filter(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
        doc["families"] = fams.clone();
    }
    if let Some(drawn) = slot.get("drawn_by").filter(|v| v.as_array().is_some_and(|a| !a.is_empty())) {
        doc["drawn_by"] = drawn.clone();
    }
    doc
}

fn is_vendor_slot(p: &Value) -> bool {
    p.get("accounts").is_some_and(Value::is_object)
        && (p.get("source").and_then(Value::as_str) == Some("vendor meter")
            || (p.get("provider").and_then(Value::as_str).is_some()
                && p.get("name").is_none()
                && p.get("state").is_none()
                && p.get("fold").is_none()
                && p.get("remaining_pct").is_none()
                && p.get("quota_known").is_none()))
}

/// The pools the common capacity record holds, or why it did not read: read through the base crate's no-follow,
/// bounded read (`max_bytes`, planner.pace_record_max_bytes). `reader` is the usage reader's own state
/// (crate::usageread::reader_says), which an UNKNOWN Claude pool's row names and which nothing else here reads: None where
/// the caller binds none, and the row then says so rather than inventing one.
pub fn read_pools(path: &Path, now: f64, max_bytes: u64, vendor_max_age: f64, reader: Option<&crate::rooms::ReaderSays>)
                 -> Result<Vec<Pool>, String> {
    read_publication(path, now, max_bytes, vendor_max_age, reader).map(|(pools, _)| pools)
}

/// Keep the record's freshness even for an empty list: a stale list cannot prove a family unmetered on the board.
const PUB_CACHE_CAP: usize = 16;
type PubCacheEntry = (PathBuf, u64, FileStamp, Arc<Value>);

fn read_publication_doc(path: &Path, max_bytes: u64) -> Result<Arc<Value>, String> {
    static CACHE: OnceLock<Mutex<Vec<PubCacheEntry>>> = OnceLock::new();
    let unread = |e: &dyn std::fmt::Display| format!("the capacity record {} did not read ({e})", path.display());
    let before = fleetd_infra::filecache::settled_file(path);
    let cache = CACHE.get_or_init(Default::default);
    if let Some((stamp, true)) = before {
        if stamp.len <= max_bytes {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = held.iter().position(|(p, lim, s, _)| p == path && *lim == max_bytes && *s == stamp) {
                let doc = Arc::clone(&held[pos].3);
                fleetd_infra::filecache::touch(&mut held, pos);
                return Ok(doc);
            }
        }
    }
    let read_res = fleetd_infra::fs::read_no_follow(path, max_bytes, false)
        .map_err(|e| unread(&e))
        .and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).map_err(|e| unread(&e)));
    match read_res {
        Ok(val) => {
            let doc = Arc::new(val);
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            held.retain(|(p, _, _, _)| p != path);
            if let Some((stamp, true)) = before {
                if fleetd_infra::filecache::settled_file(path).is_some_and(|(after, settled)| settled && after == stamp) {
                    while held.len() >= PUB_CACHE_CAP {
                        held.remove(0);
                    }
                    held.push((path.to_path_buf(), max_bytes, stamp, Arc::clone(&doc)));
                }
            }
            Ok(doc)
        }
        Err(why) => {
            let mut held = cache.lock().unwrap_or_else(|e| e.into_inner());
            held.retain(|(p, _, _, _)| p != path);
            Err(why)
        }
    }
}

pub(crate) fn read_publication(path: &Path, now: f64, max_bytes: u64, vendor_max_age: f64, reader: Option<&crate::rooms::ReaderSays>)
                 -> Result<(Vec<Pool>, Result<f64, String>), String> {
    let doc = read_publication_doc(path, max_bytes)?;
    let fresh_until = match (num(&doc["ts"]), num(&doc["fresh_until"])) {
        (Some(_), Some(fresh)) if now <= fresh => Ok(fresh),
        (Some(ts), _) => Err(format!("the capacity record is {} old, past its fresh_until", span(now - ts))),
        _ => Err("the capacity record names no ts or fresh_until".into()),
    };
    let stale = fresh_until.as_ref().err();
    let pools = doc["pools"].as_array().ok_or("the capacity record holds no pools list")?;
    let rows = pools
        .iter()
        .map(|p| {
            if is_vendor_slot(p) {
                let prov = p.get("provider").and_then(Value::as_str).unwrap_or("vendor");
                let vp = vendor_pool(prov, now, p, num(&p["age_s"]), vendor_max_age, stale.map(String::as_str));
                Pool::longtail(&vp, now, stale, reader)
            } else {
                Pool::of(p, now, stale, reader)
            }
        })
        .collect();
    Ok((rows, fresh_until))
}

pub(crate) fn vendor_pools(record: Option<&Value>, read_why: Option<String>, now: f64, max_age: f64) -> (Vec<Value>, Option<String>) {
    let Some(record) = record else {
        return (Vec::new(), Some(read_why.unwrap_or_else(|| "vendor meter record absent (the reader has not run)".into())));
    };
    let age = num(&record["at"]).map(|at| (now - at).max(0.0));
    let stale = age.filter(|a| *a > max_age).map(|a| format!("vendor meter reading stale (read {} ago, bound {}s)", span(a), max_age as i64));
    let mut providers: Vec<&String> = record["providers"].as_object().map(|p| p.keys().collect()).unwrap_or_default();
    providers.sort();
    let out = providers.into_iter()
        .map(|provider| vendor_pool(provider, now, &record["providers"][provider.as_str()], age, max_age, stale.as_deref()))
        .collect();
    (out, read_why)
}

/// A room another reader shaped (the pane host, the vendor meter, or the stated ledger) read back as a `Pool`, so it
/// merges by name and judges in the burn modes beside the published pools. Its figures come off the room's own keys
/// (`left_pct`, `reset_at`, the `state`/`quota_known` it carries); its `room` starts empty and each key the board prints
/// is rebuilt here, carrying `accounts_detail`/`best_account`/`window_min` so the account-switch and windfall sensors still
/// compare across readings.
pub(crate) fn from_room(room: &Value, now: f64) -> Option<Pool> {
    let name = text(&room["name"])?;
    let left = num(&room["left_pct"]);
    // An expired room (a stated reading past the 43200s stand-in bound) reads UNKNOWN whatever level it carries:
    // `reading.rs` stamps `expired` and its `why`, and `figures`' stand-in bound must hold through the assembler too.
    let expired = room.get("expired").is_some_and(|e| !e.is_null() && *e != Value::Bool(false));
    let unread = expired || room["state"].as_str() == Some("UNKNOWN") || left.is_none();
    let age = num(&room["age_s"]);
    let reset_at = num(&room["reset_at"]);
    let reset = |at: Option<f64>| at.map(|at| ((at - now) / HOUR).max(0.0));
    let bare = text(&room["source"]).unwrap_or_else(|| "vendor meter".to_owned());
    let src = age.map_or_else(|| bare.clone(), |a| format!("{bare}, read {} ago", fleetd_infra::time::age_hm(a)));
    let mut why = text(&room["why"]).filter(|w| !w.is_empty());
    let mut pool = Pool {
        name: name.clone(),
        family: text(&room["family"]).unwrap_or_else(|| "UNKNOWN".into()),
        provider: text(&room["provider"]),
        scope: text(&room["scope"]),
        members: room["members"].as_array().into_iter().flatten().filter_map(text).collect(),
        state: if unread { "UNKNOWN".into() } else { "READ".into() },
        quota_known: !unread,
        remaining_pct: left.filter(|_| !unread),
        capacity_pct: num(&room["capacity_pct"]),
        burn_pct_h: num(&room["burn_pct_h"]),
        reset_h: reset(reset_at),
        pace_reset_h: reset(reset_at),
        measured_at: age.map(|a| now - a),
        age_s: age,
        why: why.clone(),
        ..Pool::default()
    };
    let (says, pace_why, take_why) = if unread {
        let said = why.take().unwrap_or_else(|| "unread".into());
        (format!("no reading ({said}; {src})"), said.clone(), format!("no per-account takeability read ({said})"))
    } else {
        let window = num(&room["window_min"]).filter(|m| *m != 0.0).map_or_else(|| "?".into(), |m| format!("{}h", m / 60.0));
        let pace = pool.burn_pct_h.map_or_else(|| "no measured pace from the pane host reader".to_owned(), |b| format!("{b:.2}%/h"));
        (format!("window {window}; {src}; pace {pace}"), "the pane host measured no pace".into(), "no per-account takeability read (pane host names none)".into())
    };
    let take = room["takeability_known"] == Value::Bool(true);
    for (k, v) in [
        ("name", json!(name)), ("family", json!(pool.family)), ("provider", json!(pool.provider)),
        ("scope", json!(pool.scope)), ("members", json!(pool.members)), ("drawn_by", room["drawn_by"].clone()),
        ("stated", room["stated"].clone()), ("left_pct", json!(pool.remaining_pct)),
        ("capacity_pct", json!(pool.capacity_pct)), ("credit_pct", Value::Null), ("burn_pct_h", Value::Null),
        ("reset_h", json!(pool.reset_h)), ("pace_reset_h", json!(pool.pace_reset_h)), ("pace_why", json!(pace_why)),
        ("quota_known", json!(pool.quota_known)), ("takeability_known", json!(take)), ("takeability_why", json!(take_why)),
        ("act", Value::Null), ("says", json!(says)), ("source", json!(bare)), ("age_s", json!(age)),
        ("fresh_until", room["fresh_until"].clone()), ("best_account", room["best_account"].clone()),
        ("window_min", room["window_min"].clone()), ("accounts_detail", room["accounts_detail"].clone()),
    ] { pool.room.insert(k.to_owned(), v); }
    // The model group a bucket room is in, the account it is read under (the agy account pools, crate::agymeter),
    // and the vendor-meter family/provider coverage (`families`, `vendor_provider`) carried only where the room states them.
    for k in ["quota_group", "account", "burst_of", "fold", "families", "vendor_provider"] {
        if let Some(v) = room.get(k).filter(|v| !v.is_null()) { pool.room.insert(k.to_owned(), v.clone()); }
    }
    // A vendor meter that measured its pace walks to its reset like any one-meter pool.
    if pool.burn_pct_h.is_some() && room["vendor_provider"].is_string() {
        pool.burn_window = text(&room["burn_window"]);
        if let Some(forecast) = single_meter_forecast(&pool, room, now) { pool.forecast = forecast; }
        pool.room.extend([("burn_pct_h", json!(pool.burn_pct_h)), ("burn_window", json!(pool.burn_window)), ("pace_why", Value::Null)]
            .map(|(k, v)| (k.to_owned(), v)));
    }
    Some(pool)
}

/// The publisher's pools plus the pane-host layer (vendor merged over the pane host, stated read by the same function), merged to ONE room per name: a later external room REPLACES an earlier room of the same name in place, and the rooms only a later layer names are appended name-sorted.
pub(crate) fn assemble(
    published: Result<Vec<Pool>, String>, pane: (Vec<Value>, Option<String>), vendor: (Vec<Value>, Option<String>),
    stated: Vec<Value>, now: f64,
) -> Result<(Vec<Pool>, Vec<String>), String> {
    let mut why: Vec<String> = [pane.1, vendor.1].into_iter().flatten().filter(|w| !w.is_empty()).collect();
    let external = merge_layers(pane.0, vendor.0, stated, now);
    match published {
        Ok(published) => Ok((merge_builtin(published, external, &mut why), why)),
        Err(w) if external.is_empty() => {
            why.push(format!("published: {w}"));
            Err(why.join("; "))
        }
        Err(w) => {
            why.push(format!("published: {w}"));
            Ok((external, why))
        }
    }
}

/// Built-in rooms with the external ones merged in by name: a READ external room REPLACES a built-in of the same name in
/// place; an external that did not read never displaces a built-in reading (its reason rides `why`), and an external
/// naming nothing built-in is appended name-sorted.
fn merge_builtin(builtin: Vec<Pool>, external: Vec<Pool>, why: &mut Vec<String>) -> Vec<Pool> {
    let mut by_name: std::collections::BTreeMap<String, Pool> = std::collections::BTreeMap::new();
    for p in external { by_name.insert(p.name.clone(), p); }
    let mut out: Vec<Pool> = Vec::with_capacity(builtin.len() + by_name.len());
    for p in builtin {
        match by_name.remove(&p.name) {
            Some(e) if e.state != "UNKNOWN" => out.push(e),
            Some(e) => {
                if let Some(w) = e.why.clone() { why.push(format!("vendor meter left {} standing: {w}", e.name)); }
                out.push(p);
            }
            None => out.push(p),
        }
    }
    out.extend(by_name.into_values()); // BTreeMap iterates name-sorted
    out
}

/// Whether an assembled external room carries a live, non-expired quota reading.
fn room_is_read(r: &Value) -> bool {
    let expired = r.get("expired").is_some_and(|e| !e.is_null() && *e != Value::Bool(false));
    !expired && r["state"].as_str() != Some("UNKNOWN") && num(&r["left_pct"]).is_some()
}

fn merge_layers(pane: Vec<Value>, vendor: Vec<Value>, stated: Vec<Value>, now: f64) -> Vec<Pool> {
    let mut base = pane;
    for (layer, is_stated) in [(vendor, false), (stated, true)] {
        let mut later: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
        for r in layer { if let Some(n) = text(&r["name"]) { later.insert(n, r); } }
        let mut merged: Vec<Value> = Vec::with_capacity(base.len() + later.len());
        for r in base {
            match text(&r["name"]).and_then(|n| later.remove(&n)) {
                Some(v) => {
                    let base_ok = room_is_read(&r);
                    let later_ok = room_is_read(&v);
                    if is_stated {
                        if !base_ok && later_ok { merged.push(v); } else { merged.push(r); }
                    } else if base_ok && !later_ok {
                        merged.push(r);
                    } else {
                        merged.push(v);
                    }
                }
                None => merged.push(r),
            }
        }
        merged.extend(later.into_values()); // BTreeMap iterates name-sorted
        base = merged;
    }
    base.iter().filter_map(|r| from_room(r, now)).collect()
}

/// What the switched Claude home's pool says beside `account`, refused at `since` ([`fleetd_seats::walldoor::PoolLook`]):
/// the publisher's rule (`the pool is walled until the soonest of them lifts`) over the same record's accounts, asked for a
/// seat instead of the pool. An account that cannot take a seat for another reason than a wall is none of its accounts. A
/// stale record, or an account with no counted reading while no other has room, is `Err`: UNKNOWN, never "all walled".
pub fn claude_wall_look(root: &Path, account: &str, since: f64, now: f64) -> Result<fleetd_seats::walldoor::PoolLook, String> {
    let s = crate::settings::Settings::load(root)?;
    let doc = crate::autoswitch::read_json(&s.path(root, "planner.pace_record"), s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64)
        .map_err(|why| format!("the pace record: {why}"))?;
    wall_look_of(&doc, account, since, now)
}

fn wall_look_of(doc: &Value, account: &str, since: f64, now: f64) -> Result<fleetd_seats::walldoor::PoolLook, String> {
    use fleetd_seats::walldoor::PoolLook;
    if num(&doc["ts"]).is_none_or(|at| at > now + 1.0) || num(&doc["fresh_until"]).is_none_or(|until| until < now) {
        return Err("the pace record is stale".into());
    }
    let rows = doc["families"]["anthropic"]["fold"]["accounts"].as_array().filter(|rows| !rows.is_empty()).ok_or("the pace record names no Claude account")?;
    let refused = crate::autoswitch::rule::measured_key(account);
    let label = |row: &Value| row["label"].as_str().unwrap_or("an account").to_owned();
    let (mut room, mut unread, mut soonest) = (None, Vec::new(), f64::INFINITY);
    for row in rows {
        let spent = row["meters"].as_array().into_iter().flatten().filter(|m| num(&m["used_pct"]).is_some_and(|used| used >= 100.0)).map(|m| num(&m["reset_at"]));
        let week = (num(&row["left_pct"]).is_some_and(|left| left <= 0.0)).then(|| num(&row["reset_at"]));
        let walls: Vec<Option<f64>> = spent.chain(week).collect();
        let walled = row["state"] == "walled" || !walls.is_empty();
        let has_room = !walled && row["excluded"].is_null() && row["takeable"] == true && matches!(row["state"].as_str(), Some("fresh" | "aged"));
        if row["key"] == refused.as_str() {
            if has_room && num(&row["read_at"]).is_some_and(|at| at > since) { return Ok(PoolLook::Active(label(row))); }
            continue;
        }
        if walled {
            let lifts = walls.into_iter().flatten().reduce(f64::max).or_else(|| num(&row["reset_at"]));
            match lifts { Some(at) => soonest = soonest.min(at), None => unread.push(label(row)) }
        } else if has_room {
            room.get_or_insert_with(|| label(row));
        } else if row["takeable"] != false {
            unread.push(label(row));
        }
    }
    match room {
        Some(label) => Ok(PoolLook::Room(label)),
        None if !unread.is_empty() => Err(format!("no reading of {}", unread.join(", "))),
        None => Ok(PoolLook::Walled(soonest)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A seat's wall on the switched home is its pool's: another account's room, else the soonest account to lift. An account
    /// with no reading makes it UNKNOWN, never "all walled", and the refused account counts only by a newer reading.
    #[test]
    fn a_pool_seats_wall_is_its_pools() {
        use fleetd_seats::walldoor::PoolLook;
        let (now, since) = (1_798_000_000.0, 1_797_999_000.0);
        let key = crate::autoswitch::rule::measured_key;
        let row = |name: &str, state: &str, take: Value, left: f64, reset: f64| json!({"key": key(name), "label": name, "state": state, "takeable": take,
            "left_pct": left, "reset_at": reset, "read_at": since - 60.0, "excluded": null, "meters": []});
        let doc = |rows: Vec<Value>| json!({"ts": now - 10.0, "fresh_until": now + 600.0, "families": {"anthropic": {"fold": {"accounts": rows}}}});
        let look = |rows: Vec<Value>| wall_look_of(&doc(rows), "a@x", since, now);
        let a = row("a@x", "fresh", json!(true), 40.0, now + 9e5);
        let b = row("b@x", "walled", json!(false), 0.0, now + 7200.0);
        let mut c = row("c@x", "walled", json!(true), 60.0, now + 5e5);
        c["meters"] = json!([{"kind": "5h", "used_pct": 100.0, "reset_at": now + 3600.0}]);
        assert_eq!(look(vec![a.clone(), b.clone(), c.clone()]), Ok(PoolLook::Walled(now + 3600.0)), "the soonest account that can work");
        assert_eq!(look(vec![a.clone(), b.clone(), row("d@x", "fresh", json!(true), 90.0, now + 5e5)]), Ok(PoolLook::Room("d@x".into())));
        assert!(look(vec![a.clone(), b.clone(), row("e@x", "unread", Value::Null, 0.5, now + 5e5)]).is_err(), "an unread account is UNKNOWN");
        assert_eq!(look(vec![a.clone(), b.clone(), row("f@x", "fresh", json!(false), 90.0, now + 5e5)]), Ok(PoolLook::Walled(now + 7200.0)), "an account no seat may take is none of the pool's");
        let mut newer = a.clone();
        newer["read_at"] = json!(since + 60.0);
        assert_eq!(look(vec![newer, b.clone()]), Ok(PoolLook::Active("a@x".into())));
        let mut stale = doc(vec![a, b]);
        stale["fresh_until"] = json!(now - 1.0);
        assert!(wall_look_of(&stale, "a@x", since, now).is_err());
    }

    #[test]
    fn a_folded_spent_pool_is_at_its_wall() {
        let now = 1_796_400_000.0;
        let folded = json!({"name": "codex", "family": "codex", "state": "SPENT", "quota_known": true, "remaining_pct": 0.0,
                            "fold": {"room": {"pct": 0.0, "of_pct": 100.0}, "dry": {"known": true}, "next_reset": {"at": now + 3600.0}}});
        assert!(Pool::of(&folded, now, None, None).spent, "folded");
        let mut walked = folded.clone();
        walked.as_object_mut().unwrap().remove("fold");
        assert!(Pool::of(&walked, now, None, None).spent, "unfolded");
        let mut ahead = folded.clone();
        ahead["state"] = json!("AHEAD");
        assert!(!Pool::of(&ahead, now, None, None).spent, "a folded pool not SPENT has room by its state");
        assert!(!Pool::of(&folded, now, Some(&"stale".to_owned()), None).spent, "a stale record reads no wall: it reads UNKNOWN");
    }

    #[test]
    fn a_single_meter_pool_walks_its_forecast() {
        let now = 1_000_000.0;
        let meter = json!({"name": "acct1", "family": "anthropic", "state": "AHEAD", "quota_known": true, "accounts": 1,
                           "capacity_pct": 100.0, "remaining_pct": 2.0, "next_reset_at": now + 10.0 * HOUR,
                           "actual_pct_per_h": 0.5});
        let fc = Pool::of(&meter, now, None, None).forecast;
        assert_eq!((fc.break_even, fc.dry_at, fc.through, fc.known), (Some(0.2), Some(1_014_400.0), Some(1_036_000.0), true), "{fc:?}");
        let mut credit = meter.clone();
        credit["remaining_pct"] = json!(40.0);
        credit["next_reset_at"] = json!(now + 24.0 * HOUR);
        credit["credit_pct"] = json!(5.0);
        let fc = Pool::of(&credit, now, None, None).forecast;
        assert_eq!((fc.break_even, fc.dry_at, fc.through, fc.known), (Some(1.875), None, Some(1_086_400.0), true), "{fc:?}");
        let unread = Pool::of(&json!({"quota_known": true, "accounts": 1, "capacity_pct": 100.0, "remaining_pct": 2.0,
                                      "next_reset_at": now + 10.0 * HOUR}), now, None, None).forecast;
        assert_eq!((unread.break_even, unread.known, unread.why.as_deref()), (Some(0.2), false, Some("pace unread")), "no measured pace: {unread:?}");
        let no_reset = Pool::of(&json!({"quota_known": true, "accounts": 1, "capacity_pct": 100.0, "remaining_pct": 2.0,
                                       "actual_pct_per_h": 0.5}), now, None, None).forecast;
        assert_eq!(no_reset.why.as_deref(), Some("dated single-meter or whole-pool forecast unread"), "no reset ahead");
        let vendor = from_room(&json!({"name": "zai pool", "family": "zai", "vendor_provider": "zai", "state": "READ", "accounts": 1,
            "capacity_pct": 100.0, "left_pct": 2.0, "reset_at": now + 10.0 * HOUR, "burn_pct_h": 0.5, "burn_window": "1h"}), now).unwrap();
        assert_eq!((vendor.forecast.dry_at, vendor.room["burn_pct_h"].as_f64()), (Some(1_014_400.0), Some(0.5)), "a vendor meter walks too");
    }

    #[test]
    fn a_promised_single_meter_walks_with_the_promise_as_credit() {
        let now = 1_000_000.0;
        let record = json!({"name": "acct1", "family": "anthropic", "state": "AHEAD", "quota_known": true, "accounts": 1,
                            "capacity_pct": 100.0, "remaining_pct": 30.0, "next_reset_at": now + 72.0 * HOUR,
                            "actual_pct_per_h": 0.5});
        let pool = Pool::of(&record, now, None, None);
        let fc = single_meter_credit(&pool, &Value::Null, now, 100.0).unwrap();
        assert_eq!((fc.break_even, fc.dry_at, fc.through, fc.known), (Some(1.806), None, Some(1_259_200.0), true), "{fc:?}");
        let plain = single_meter_credit(&pool, &Value::Null, now, 0.0).unwrap();
        assert_eq!((plain.break_even, plain.dry_at), (Some(0.417), Some(1_216_000.0)), "{plain:?}");
        // The meter gate is the record's account count: an aggregate row proves no single meter, promise or not.
        let multi = Pool::of(&json!({"quota_known": true, "accounts": 4, "capacity_pct": 100.0, "remaining_pct": 30.0,
                                      "next_reset_at": now + 72.0 * HOUR, "actual_pct_per_h": 0.5}), now, None, None);
        assert!(single_meter_credit(&multi, &Value::Null, now, 100.0).is_none(), "an aggregate room has no single-meter walk");
    }
}
