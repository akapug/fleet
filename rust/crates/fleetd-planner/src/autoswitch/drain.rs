
use super::{rule, Pass};
use crate::modes::MainPace;
use serde_json::json;

/// The state key the drains are recorded under: `{seat: {at, until, why, pool}}`.
pub const KEY: &str = "prewall_drain";
/// How many minutes before a forecast or lined-up cut the seat drains; 0 is off.
pub const WINDOW_KEY: &str = "autoswitch.prewall_drain_min";
/// Whether the spawn door refuses a draining seat's new helpers (on by default); off, the seat is only told.
pub const REFUSE_KEY: &str = "autoswitch.prewall_drain_refuse";

/// What the seat's own process draws where the pass reads it (an agy seat's account): its room in points of one account
/// above the floor, the account, and when it refills.
pub struct Own<'a> {
    pub account: &'a str,
    pub room_pct: f64,
    pub refill: Option<f64>,
}

/// Why a seat drains: when its cut lands, the words, and the judged pool name when one drove the forecast.
pub struct Cause {
    pub at: f64,
    pub why: String,
    pub pool: Option<String>,
}

/// The forecast cut: the room the seat draws (its own account's, else its pool's drawable room) over the pool's total
/// burn runs dry inside `window_s`, before that room refills. None when the burn or the room did not read: an UNKNOWN
/// forecast drains nothing.
pub fn forecast(mp: &MainPace, own: Option<&Own>, window_s: f64, now: f64) -> Option<Cause> {
    let burn = mp.burn.as_ref().map(|(_, b, _)| *b).filter(|b| b.is_finite() && *b > 0.0)?;
    let (what, room, refill) = match own {
        Some(o) => (format!("account {}", o.account), o.room_pct, o.refill),
        None => (mp.pool.clone(), mp.room_pct?, mp.refill.as_ref().map(|(at, _)| *at)),
    };
    let dry = now + room.max(0.0) / burn * 3600.0;
    if dry - now > window_s || refill.is_some_and(|r| r <= dry) {
        return None;
    }
    Some(Cause {
        at: dry,
        why: format!("{what} runs dry at {} ({:.1}% left at {burn:.2}%/h, {:.0} min from now){}", rule::short(Some(dry)),
            room.max(0.0), (dry - now) / 60.0, refill.map_or_else(String::new, |r| format!(", before its refill at {}", rule::short(Some(r))))),
        pool: Some(mp.pool.clone()),
    })
}

/// One judgment of `seat`'s drain, its lines `{word} {seat} drain`: a cause with no held episode opens one and tells the
/// seat and its lead once; a held episode stays one continuous episode, refreshing `until` while the cause holds without
/// re-notifying; no cause ends a held episode. Window 0 ends any and opens none.
pub fn judge(p: &mut Pass, word: &str, seat: &str, cause: Option<Cause>) -> Vec<String> {
    let window_s = p.num(WINDOW_KEY).max(0.0) * 60.0;
    let held = p.get(KEY)[seat].clone();
    let Some(cause) = cause.filter(|_| window_s > 0.0) else {
        if held.is_null() {
            return Vec::new();
        }
        if !p.dry {
            p.set_entry(KEY, seat, serde_json::Value::Null);
        }
        let why = if window_s > 0.0 { "the cut is no longer due inside the window" } else { "the drain is off (autoswitch.prewall_drain_min 0)" };
        return vec![format!("{word} {seat} drain: ended: {why}{}", if p.dry { " (WOULD)" } else { "" })];
    };
    let fresh_until = cause.at.max(p.now) + window_s;
    if !held.is_null() {
        let prev = held["until"].as_f64().unwrap_or(0.0);
        let until = prev.max(fresh_until);
        if !p.dry {
            let mut entry = held.as_object().cloned().unwrap_or_default();
            entry.insert("until".into(), json!(until));
            if let Some(pool) = &cause.pool {
                entry.insert("pool".into(), json!(pool));
            }
            p.set_entry(KEY, seat, serde_json::Value::Object(entry));
        }
        let shown = if p.dry { held["until"].as_f64() } else { Some(until) };
        return vec![format!("{word} {seat} drain: draining until {} (recorded: {})", rule::short(shown), held["why"].as_str().unwrap_or_default())];
    }
    let until = fresh_until;
    if p.dry {
        return vec![format!("{word} {seat} drain: {}: WOULD drain it until {}", cause.why, rule::short(Some(until)))];
    }
    let mut entry = serde_json::Map::from_iter([
        ("at".into(), json!(p.now)),
        ("until".into(), json!(until)),
        ("why".into(), json!(cause.why)),
    ]);
    if let Some(pool) = &cause.pool {
        entry.insert("pool".into(), json!(pool));
    }
    p.set_entry(KEY, seat, serde_json::Value::Object(entry));
    let door = if p.s.flag(REFUSE_KEY) {
        format!("Start no new helpers: the spawn door refuses {seat} new ones until {} or until the pass reads room again (autoswitch.prewall_drain_refuse)", rule::short(Some(until)))
    } else {
        "Go on starting helpers until the refusal: what is left would expire unused (autoswitch.prewall_drain_refuse off)".to_owned()
    };
    let text = format!("fleet-autoswitch: [fleet state] pre-wall drain for {seat}: {}, inside autoswitch.prewall_drain_min {}. Have every \
running helper commit and push what it holds now, before the cut stops this process and them. {door}.", cause.why, rule::g(window_s / 60.0));
    let told = p.notify(word, seat, &text, "drain");
    vec![format!("{word} {seat} drain: {}: draining until {} ({told})", cause.why, rule::short(Some(until)))]
}
