//! The common capacity record's pools (gen3 `<state>/even-pace.json`, fleetd/pacefacts.py), read once per resident round,
//! each as the room every capacity reader prints and the burn modes judge (gen3 fleetd/capacity.py `room_to_reset`): the
//! pool's room, its pace, its next reset and its whole-pool forecast, each None where the record does not state it.
//!
//! A folded pool (gen3 fleetd/poolfold.py, the shape the live producer writes) reads its figures from its fold alone: the
//! room (`fold.room`), the dry walk's pace and forecast (`fold.dry`), the next reset (`fold.next_reset`). Any other pool
//! reads its own fields and its reset walk. A pool with neither fold nor walk that proves one dated, full-sized meter gets
//! gen3's single-meter forecast (`single_meter_forecast`); a pool that does not reads its forecast unread, so a dated mode
//! condition is UNKNOWN for it.

use serde_json::{json, Value};
use std::path::Path;

const HOUR: f64 = 3600.0;
/// The states the producer measured (gen3 pacecore AHEAD, BEHIND, ON PACE, SPENT): their quota is known.
const KNOWN_STATES: [&str; 4] = ["AHEAD", "BEHIND", "ON PACE", "SPENT"];

/// A pool's whole-pool forecast (gen3 `_forecast_fields`): the break-even pace, when it runs dry and its horizon.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Forecast {
    pub break_even: Option<f64>,
    pub dry_at: Option<f64>,
    pub through: Option<f64>,
    pub known: bool,
    pub why: Option<String>,
    /// A promise or an aged draw moved the room and no dated walk replays it (gen3 `adjustment_unread`): no pace is read
    /// from this forecast.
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
    /// Hours to the earliest upcoming reset of any of its quota axes (gen3 `_pace_horizon`), what a wall names.
    pub pace_reset_h: Option<f64>,
    /// The producer read the pool SPENT (its wall).
    pub spent: bool,
    pub forecast: Forecast,
    /// When the pool's reading was taken (its `ts`), and the age of its newest account observation.
    pub measured_at: Option<f64>,
    pub age_s: Option<f64>,
    /// Why the board prints the pool UNKNOWN (the record's own reason, or its staleness).
    pub why: Option<String>,
    /// The members whose weekly reset passed with no reading since, each (label, reset_at): the producer counts each as ZERO
    /// current supply (gen3 pacecore `_zero_record`, `evenpace.assume_zero_supply`, owner 12-01) so the pool is not poisoned
    /// to UNKNOWN. Their levels are UNKNOWN, so where any is listed `remaining_pct` and the forecast are a FLOOR: they can
    /// prove room, never its absence (row fa06114b: 6% "left" and SIP beside two accounts holding a fresh week).
    pub past_reset_unread: Vec<(String, Option<f64>)>,
    /// A folded room whose accounts it read hold `.0` percent beside members unread since an earlier read (`.1`, each with
    /// why: a stale pane-host reading, never a never-read account). The quota stays UNKNOWN (row a729e892), but the hold
    /// can keep the family's last full-read mode (`capacity.mode.floor_hold_s`). A failed read's display-only history
    /// does not qualify for this hold.
    pub floor_read: Option<(f64, Vec<String>)>,
    /// The members no reading covers, each (label, why), as the record's `unread` lists them (gen3 pacecore `out["unread"]`):
    /// any one leaves the pool's quota UNKNOWN (gen3 `quota_ok`), never empty and never full, so the UNKNOWN line names
    /// them rather than only "quota UNKNOWN" (row a729e892).
    pub unread: Vec<(String, Option<String>)>,
    /// What the room says when its quota did not read (gen3 `says` for an unread pool).
    pub says: Option<String>,
    /// The pool as gen3's readers see it (`room_to_reset`, crate::rooms): its accounts, fold, failover and binding meter,
    /// what the board's pool lines print and the mode sensors compare.
    pub room: serde_json::Map<String, Value>,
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

    /// One longtail pool at `now`: a vendor meter's (`vendor_pool`) or the stated ledger's (crate::stated::pools). Those
    /// carry the room's own key, `left_pct` (gen3 vendorread `_pool`, usagestated `pools`), never the record's
    /// `remaining_pct`, and read as gen3 fleetd/capacity.py `_orca_rooms` reads one: its level is its `left_pct` unless
    /// it reads UNKNOWN, and a level is a known quota. An expired or stale one reads as `of` reads it: unread.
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
        // Gen3 stale record or burnread._expired (ead82e900f8e): unread/UNKNOWN, never its last number.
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
                // The same clause the room's row carries (gen3 renders this reason once, in `room_to_reset`): the held
                // mode's text reads it here, and an UNKNOWN Claude pool names the usage reader in both.
                says.push_str(&crate::rooms::reader_clause(p["family"].as_str().unwrap_or_default(), reader));
                pool.remaining_pct = None;
                pool.says = Some(says);
            }
        }
        pool
    }
}

/// The forecast of a pool that proves one dated, full-sized meter (gen3 capacity.py `_single_meter_forecast` over
/// poolfold.single_meter_forecast): its own refill walk, its level and pace over the window to its reset. None when the
/// record is not one account's whole 100% meter with a known quota, a level in range and a reset ahead: the caller reads
/// the forecast unread.
fn single_meter_forecast(pool: &Pool, p: &Value, now: f64) -> Option<Forecast> {
    let accounts_ok = match p.get("accounts") {
        None | Some(Value::Null) => true,
        Some(v) => v.as_f64() == Some(1.0),
    };
    let (left, reset_h) = (pool.remaining_pct?, pool.reset_h?);
    if !pool.quota_known || !accounts_ok || pool.capacity_pct != Some(100.0) || !(0.0..=100.0).contains(&left) || reset_h <= 0.0 {
        return None;
    }
    let meter = json!({"key": "meter", "label": pool.name, "left_pct": left, "size": 1.0,
                       "next_reset_at": now + reset_h * HOUR, "credit_pct": pool.credit_pct.unwrap_or(0.0)});
    let rate = pool.burn_pct_h;
    let walk = crate::publisher::fold::refill_walk(&[&meter], rate.unwrap_or(0.0), now, reset_h, 0.0);
    let fc = Forecast {
        break_even: num(&walk["break_even_pct_per_h"]), dry_at: num(&walk["dry_at"]), through: num(&walk["through"]),
        known: walk["known"] == Value::Bool(true), why: text(&walk["why"]), adjustment_unread: false,
    };
    Some(if rate.is_none() { Forecast { dry_at: None, known: false, why: Some("pace unread".into()), ..fc } } else { fc })
}

/// The fold room's unread members, each with why, when every one of them was read before (its account row carries a
/// `read_at`: a pane-host reading gone stale, an idle account unread since): None when any was never read (row a729e892:
/// a never-read account leaves the room UNKNOWN, with no floor to hold on).
fn stale_unread(fold: &Value, room: &Value) -> Option<Vec<String>> {
    let labels: Vec<&str> = room["unread"].as_array()?.iter().filter_map(Value::as_str).collect();
    let rows = fold["accounts"].as_array()?;
    labels.iter().map(|l| {
        let row = rows.iter().find(|r| r["label"].as_str() == Some(*l))?;
        num(&row["read_at"])?;
        Some(match text(&row["why"]) { Some(why) => format!("{l} ({why})"), None => (*l).to_owned() })
    }).collect::<Option<Vec<String>>>().filter(|v| !v.is_empty())
}

/// `95s`, `4m`, `3h12m`: the planner's span word, fleetd_infra's `state_age` (gen3 `state._age`).
pub use fleetd_infra::time::state_age as span;

/// The providers whose vendor meter is a BURST limit of another quota, and the model group whose weekly paces it (gen3
/// vendorread.py:88 `PROVIDERS["antigravity"]["burst_of"]`): the Gemini bucket's `resetTime` is its five-hour refill
/// while the week has room, and the WEEKLY meter of the same quota is the `gemini models` group pool.
const BURST_OF: [(&str, &str); 1] = [("antigravity", "gemini models")];
/// gen3 vendorread BURST_MIN: the Gemini bucket's own refill window, in minutes, while the week has room (owner 11-26).
const BURST_MIN: f64 = 300.0;
/// What a burst room takes from the weekly room it is paced on (gen3 capacity.py `PACED_ON_KEYS`).
const PACED_ON_KEYS: [&str; 14] = ["left_pct", "reset_h", "capacity_pct", "burn_pct_h", "burn_window", "burn_note", "burn_floor",
    "pace_why", "pace_reset_h", "pace_reset_kind", "break_even_pct_h", "forecast", "measured_at", "fresh_until"];

/// Pace the vendor's burst window on the same weekly budget as the mode, not whichever account was listed first.
/// Keep the burst window named beside it (gen3 capacity.py `_burst_rooms`). A five-hour reading
/// never sets the weekly pace (owner 11-26 via meta a7444cb7136c): with no weekly read the pool is UNKNOWN naming why,
/// its burst still shown. Paced on a read weekly its quota IS known, whether or not its own burst read (the AGY meter
/// fleet may not ask, owner policy 2026-12-02), and its room, reset, burn and forecast
/// are the weekly's (row 16b00c047d01, 11-27).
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
                // gen3 says "the %s pool" over a name that already ends in "pool"; this says it once.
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

/// One provider's vendor meter pool (gen3 `vendorread._pool`, 1528412be719): reads the BEST usable account's headroom
/// (never the median), names `best_account`, keeps every account's own reading in `accounts_detail`, and reads UNKNOWN
/// (never EMPTY) when every readable account is spent beside an unreadable one.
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
    // gen3 vendorread `_pool`: a burst bucket whose refill falls inside five hours of its reading is the 5h window.
    if burst_of.is_some() && window_min.is_null() && reset.is_some_and(|r| (0.0..=BURST_MIN * 60.0).contains(&(r - (now - age.unwrap_or(0.0))))) {
        window_min = json!(BURST_MIN);
    }
    let pool_word = text(&slot["pool"]).unwrap_or_else(|| provider.to_owned());
    let name = format!("{pool_word} pool");
    let mut members: Vec<String> = accounts.keys().cloned().collect();
    members.sort();
    json!({"name": name, "family": pool_word, "scope": "shared", "pool_id": name, "accounts": accounts.len().max(1),
           "ts": now, "state": if used.is_none() { "UNKNOWN" } else { "READ" }, "used_pct": used,
           "left_pct": used.map(|u| ((100.0 - u) * 10.0).round() / 10.0), "capacity_pct": 100.0,
           "window_min": window_min, "burst_of": burst_of,
           "reset_at": best.and_then(|(_, b, _)| b.get("reset_at")).cloned().unwrap_or(Value::Null),
           "source": "vendor meter", "age_s": age, "windows": windows, "fresh_until": age.map(|a| now - a + max_age),
           "members": members, "accounts_detail": Value::Object(accounts.clone()),
           "best_account": best.map(|(k, _, _)| k), "why": why})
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
pub(crate) fn read_publication(path: &Path, now: f64, max_bytes: u64, vendor_max_age: f64, reader: Option<&crate::rooms::ReaderSays>)
                 -> Result<(Vec<Pool>, Option<String>), String> {
    let unread = |e: &dyn std::fmt::Display| format!("the capacity record {} did not read ({e})", path.display());
    let (bytes, _) = fleetd_infra::fs::read_no_follow(path, max_bytes, false).map_err(|e| unread(&e))?;
    let doc: Value = fleetd_infra::json::decode(&bytes).map_err(|e| unread(&e))?;
    let stale = match (num(&doc["ts"]), num(&doc["fresh_until"])) {
        (Some(_), Some(fresh)) if now <= fresh => None,
        (Some(ts), _) => Some(format!("the capacity record is {} old, past its fresh_until", span(now - ts))),
        _ => Some("the capacity record names no ts or fresh_until".into()),
    };
    let pools = doc["pools"].as_array().ok_or("the capacity record holds no pools list")?;
    let rows = pools
        .iter()
        .map(|p| {
            if is_vendor_slot(p) {
                let prov = p.get("provider").and_then(Value::as_str).unwrap_or("vendor");
                let vp = vendor_pool(prov, now, p, num(&p["age_s"]), vendor_max_age, stale.as_deref());
                Pool::longtail(&vp, now, stale.as_ref(), reader)
            } else {
                Pool::of(p, now, stale.as_ref(), reader)
            }
        })
        .collect();
    Ok((rows, stale))
}

// -- the layered merge (gen3 `_orca_rooms`) ---------------------------------------------------------------------------------
/// The vendor meter's record -> one pool per provider (gen3 `vendorread.pools`), or why the record did not read: an absent
/// or unreadable record says the reader has not run. `read_why` is the record's own read failure. A provider reading is a
/// vendor slot (`vendor_pool`, the same one `read_pools` reads from the embedded layer), so the record and a slot read the
/// same headroom.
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
    // An expired room (a stated reading past `usagestated.stand_in_max_age_s`) reads UNKNOWN whatever level it carries:
    // `reading.rs` stamps `expired` and its `why`, and `figures`' stand-in bound must hold through the assembler too.
    let expired = room.get("expired").is_some_and(|e| !e.is_null() && *e != Value::Bool(false));
    let unread = expired || room["state"].as_str() == Some("UNKNOWN") || left.is_none();
    let age = num(&room["age_s"]);
    let reset_at = num(&room["reset_at"]);
    let reset = |at: Option<f64>| at.map(|at| ((at - now) / HOUR).max(0.0));
    // gen3 `capacity.py:2299-2327`: the room names its own source and window; a room that did not read says why, never a
    // percent. The pace sentence keeps gen3's pane-host wording for every orca room (vendor merged in), so it does not
    // follow the room's own `source`.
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
    // The model group a bucket room is in and the account it is read under (the agy account pools, crate::agymeter): what
    // the Antigravity binding and `draws` read, carried only where the room states them.
    for k in ["quota_group", "account", "burst_of", "fold"] {
        if let Some(v) = room.get(k).filter(|v| !v.is_null()) { pool.room.insert(k.to_owned(), v.clone()); }
    }
    Some(pool)
}

/// The publisher's pools plus the pane-host layer (vendor merged over the pane host, stated read by the same function),
/// merged to ONE room per name: a later external room REPLACES an earlier room of the same name in place, and the rooms
/// only a later layer names are appended name-sorted. gen3 read at d71d2b75 concatenates the external layer to native
/// (`fleetd/capacity.py` in `_pools`) after merging the externals among themselves (`_orca_rooms` :2283-2285, then
/// usagestated `merge_rooms`); this keeps the same contract with the built-in layer merged in, so no published room sits
/// duplicated beside a vendor or stated reading of the same name.
/// `Err` only when the published record did not read and the longtail layer is empty too; a failure in one layer then
/// leaves the other standing, naming it in the second return.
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
    out.extend(by_name.into_values()); // BTreeMap iterates name-sorted: the append-sort gen3 does
    out
}

/// The pane-host, vendor and stated rooms merged among themselves by name (replace in place, append the rest
/// name-sorted) and read back as `Pool`s: gen3's `_orca_rooms` (vendor over pane :2283-2285, then stated over that
/// usagestated `merge_rooms`). A later room of the same name REPLACES the earlier one where it stood, so the family keeps
/// exactly one room; the rooms only a later layer names are appended name-sorted.
fn merge_layers(pane: Vec<Value>, vendor: Vec<Value>, stated: Vec<Value>, now: f64) -> Vec<Pool> {
    let mut base = pane;
    for layer in [vendor, stated] {
        let mut later: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
        for r in layer { if let Some(n) = text(&r["name"]) { later.insert(n, r); } }
        let mut merged: Vec<Value> = Vec::with_capacity(base.len() + later.len());
        for r in base {
            match text(&r["name"]).and_then(|n| later.remove(&n)) { Some(v) => merged.push(v), None => merged.push(r) }
        }
        merged.extend(later.into_values()); // BTreeMap iterates name-sorted: the append-sort gen3 does
        base = merged;
    }
    base.iter().filter_map(|r| from_room(r, now)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folded pool the producer read SPENT is at its wall: the fold carries its figures, not its state (neon's read of
    /// 05ae3cd2, blocker 1: the fold branch returned before the wall was read, so every folded SPENT pool read spent false).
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

    /// A pool with neither fold nor walk that proves one dated meter reads gen3's single-meter forecast. Expected values
    /// from a gen3 run (fleet-gen3-archive, `capacity._single_meter_forecast(room, 1e6)`):
    /// `left_pct=2, reset_h=10, burn=0.5` -> break_even 0.2, dry_at 1014400, through 1036000; `left_pct=40, reset_h=24,
    /// burn=0.5, credit=5` -> break_even 1.875, no dry, through 1086400; no rate -> known false, why "pace unread".
    #[test]
    fn a_single_meter_pool_walks_its_forecast_as_gen3_does() {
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
    }
}
