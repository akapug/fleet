use super::modes::*;
use crate::modes_judge::Ctx;
pub(super) const USAGE_MULTIPLIER_LEAD_H: f64 = 24.0;
const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// One `capacity.usage_multipliers` word, `family[:member]:x<N>@<UTC end>`: a provider promo multiplies the family's (or one
/// member's) limit by `factor` until `end`, and the meter reads the limit in force (the boosted one) until then.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Multiplier {
    pub family: String,
    pub member: Option<String>,
    pub factor: f64,
    pub end: f64,
}

/// The words in order, each a multiplier or its named refusal (the word, why): a malformed word boosts nothing and plans no
/// drop, and says so, never a silent x1. A word past its end is left to its reader, which ignores it.
pub(crate) fn usage_multipliers(s: &Settings) -> Vec<Result<Multiplier, (String, String)>> {
    s.words("capacity.usage_multipliers").iter().map(|w| w.trim()).filter(|w| !w.is_empty() && *w != "none").map(|word| {
        let refuse = |why: &str| Err((word.to_owned(), why.to_owned()));
        let Some((head, end)) = word.rsplit_once('@') else {
            return refuse("no @<UTC end>: a boost with no end never plans its drop");
        };
        let Some(end) = fleetd_infra::time::UtcTimestamp::parse_utc_seconds(end.trim()) else {
            return refuse("its end is not a UTC instant YYYY-MM-DDTHH:MM:SSZ");
        };
        let Some((target, factor)) = head.rsplit_once(':') else { return refuse("no :x<N> multiplier") };
        let Some(factor) = factor.trim().strip_prefix('x').and_then(|f| f.parse::<f64>().ok()).filter(|f| f.is_finite()) else {
            return refuse("its multiplier is not x<N>");
        };
        if factor <= 1.0 {
            return refuse("x<N> must be above x1: a cut is no boost");
        }
        let (family, member) = target.split_once(':').map_or((target.trim(), None), |(f, m)| (f.trim(), Some(m.trim())));
        if family.is_empty() || member.is_some_and(str::is_empty) {
            return refuse("no family (family[:member])");
        }
        Ok(Multiplier { family: family.to_owned(), member: member.map(str::to_owned), factor, end: end.as_unix_f64() })
    }).collect()
}

/// The UTC end instants of every valid `capacity.usage_multipliers` word whose family matches `family` (through
/// `capacity.provider_families`) and whose optional member matches this account (`key`, `label`, or `login_digest`,
/// including `measured_key` and `login_digest` forms of the word's member). Expired words are kept so any burn window
/// whose span still straddles an ended promo's timestamp skips the artificial xN meter jump there.
pub(crate) fn multiplier_ends(
    s: &Settings,
    family: &str,
    key: Option<&str>,
    label: Option<&str>,
    login_digest: Option<&str>,
) -> Vec<f64> {
    let want_family = family_word(family, s);
    let mut ends: Vec<f64> = usage_multipliers(s)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|m| family_word(&m.family, s) == want_family)
        .filter(|m| {
            m.member.as_deref().is_none_or(|want| {
                key.is_some_and(|k| k == want || k == crate::publisher::measured_key(want))
                    || label.is_some_and(|l| l == want || l.ends_with(&format!(" {want}")))
                    || login_digest.is_some_and(|d| d == want || d == crate::credhomes::login_digest(want))
            })
        })
        .map(|m| m.end)
        .collect();
    ends.sort_by(f64::total_cmp);
    ends.dedup();
    ends
}

/// `Sun 4:00 PM` on the owner's clock (`clock.zone`); the UTC stamp, saying so itself, when that zone does not load.
fn owner_day_clock(s: &Settings, at: f64) -> String {
    let or = |key: &str, shipped: &str| Some(s.text(key)).filter(|v| !v.is_empty()).unwrap_or_else(|| shipped.to_owned());
    let (dir, name) = (or("clock.zoneinfo_dir", "/usr/share/zoneinfo"), or("clock.zone", "America/Los_Angeles"));
    fleetd_infra::time::Zone::load(std::path::Path::new(&dir), &name).map_or_else(|_| stamp(at), |zone| {
        let t = at as i64;
        let (y, m, d) = zone.date_at(t);
        // Day 0 of the Unix calendar was a Thursday.
        let day = (fleetd_infra::time::days_from_civil(y, m, d) + 4).rem_euclid(7) as usize;
        format!("{} {}", WEEKDAYS[day], zone.clock_12h(t))
    })
}

/// (when it refills, its size) of each account the pool lists: the replayed walk's, else the published one's, else the
/// fold's drawable rows.
fn account_refills(p: &Pool) -> Vec<(f64, f64)> {
    let size = |a: &Value| num(&a["size"]).filter(|s| *s > 0.0).unwrap_or(1.0);
    let walk = p.room.get("adjusted_reset_walk").or_else(|| p.room.get("reset_walk"))
        .and_then(|w| w["accounts"].as_array()).filter(|a| !a.is_empty());
    match walk {
        Some(rows) => rows.iter().filter_map(|a| Some((num(&a["reset_at"])?, size(a)))).collect(),
        None => p.room.get("fold").and_then(|f| f["accounts"].as_array()).into_iter().flatten()
            .filter(|a| crate::publisher::fold::drawable(a))
            .filter_map(|a| Some((num(&a["next_reset_at"])?, size(a)))).collect(),
    }
}

impl Ctx<'_> {
    /// (end, factor) of the family's soonest live boost, when it ends before the forecast's last refill: the horizon the
    /// pool is then judged to. A word naming one member boosts that member's points only, so it moves no horizon. None on
    /// a pool whose room, forecast or accounts do not read.
    pub(super) fn boost_end(&self, p: &Pool, family: &str) -> Option<(f64, f64)> {
        let through = p.forecast.through.filter(|_| p.forecast.known && !p.forecast.adjustment_unread)?;
        if !p.quota_known || p.remaining_pct.is_none() || p.floor().is_some() || account_refills(p).is_empty() {
            return None;
        }
        usage_multipliers(self.s).into_iter().filter_map(Result::ok)
            .filter(|m| m.member.is_none() && family_word(&m.family, self.s) == family_word(family, self.s))
            .filter(|m| self.now < m.end && m.end < through)
            .map(|m| (m.end, m.factor))
            .min_by(|a, b| a.0.total_cmp(&b.0))
    }

    /// Judge `pool` to the end of its boost: a point used before it does N times the work of one saved past it, so the
    /// room now and the refills that come before the end are to be used by the end, whole but for a hard reserve, and with
    /// no empty stretch on the way: the pace now is the smallest, over each of those refills and the end, of what is there
    /// before it over the hours to it. The forecast it leaves runs to the step that sets that pace, or to the first one a
    /// burn past it runs dry before; returns its words.
    pub(super) fn to_boost_end(&self, pool: &mut Pool, (end, factor): (f64, f64)) -> String {
        let mut refills: Vec<(f64, f64)> = account_refills(pool).into_iter().filter(|(at, _)| *at > self.now && *at < end)
            .map(|(at, size)| (at, 100.0 * size)).collect();
        refills.sort_by(|a, b| a.0.total_cmp(&b.0));
        let hard = self.hard_reserve(&pool.family).map_or(0.0, |r| r + 5.0);
        let room = pool.remaining_pct.unwrap_or_default() + pool.credit_pct.unwrap_or_default() - hard;
        let hours = |at: f64| ((at - self.now) / HOUR).max(1.0 / 60.0);
        // (when, what may be used before it): each refill's instant, then the end.
        let (mut steps, mut there) = (Vec::new(), room);
        for (at, add) in refills {
            steps.push((at, there.max(0.0)));
            there += add;
        }
        steps.push((end, there.max(0.0)));
        // The step that allows the least from (`from`, `used` by then) on.
        let tightest = |from: f64, used: f64| steps.iter().filter(|(at, _)| *at > from)
            .map(|(at, supply)| ((supply - used).max(0.0) / ((at - from).max(60.0) / HOUR), *at, *supply))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        let Some((pace, binds, _)) = tightest(self.now, 0.0) else { return String::new() };
        // The walk's own dry point is kept when it comes before the step's.
        let dry = pool.burn_pct_h.filter(|b| *b > 0.0).and_then(|b| {
            steps.iter().find(|(at, supply)| supply / b < hours(*at) - MODE_SHORT_WALL_H)
                .map(|(at, supply)| (*at, pool.forecast.dry_at.filter(|d| d < at).unwrap_or(self.now + supply / b * HOUR)))
        });
        let through = dry.map_or(binds, |d| d.0);
        pool.forecast.dry_at = dry.map(|d| d.1);
        pool.forecast.through = Some(through);
        pool.forecast.break_even = Some(pace);
        let named = |at: f64| if at < end { format!("the refill {}", owner_day_clock(self.s, at)) } else { format!("the end of x{factor}") };
        let then = match tightest(binds, pace * hours(binds)) {
            Some((next, ..)) => format!("{pace:.1}%/h until {}, then {next:.1}%/h", named(binds)),
            None => format!("{pace:.1}%/h allowed"),
        };
        let line = format!("to be used by {}, the end of x{factor}: {then}", owner_day_clock(self.s, end));
        pool.room.insert("boost_end".into(), json!({"mark": named(through), "line": line}));
        line
    }
}
