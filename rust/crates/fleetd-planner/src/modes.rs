//! A mode is a hard reserve (RESERVED), a standing override word (`capacity.mode_words`), UNKNOWN (the pool did not read),
//! EMPTY (its meter reads nothing left), or the first `capacity.mode_table` row one of whose conditions holds. Its lanes
//! are the family's lane budget where a `subagent_cap.family_lanes` word governs it, else the window count the mode's pace
//! allows where admission uses it. Two holds keep a mode from flapping: a reading that fails keeps the last known mode for
//! `capacity.mode.unknown_hold_s`, and a new mode waits `capacity.mode.min_hold_s` after the last edge unless the room
//! moved more than `capacity.mode.min_hold_escape_pct`.

use crate::pools::Pool;
use crate::settings::Settings;
use crate::words::{Budget, State};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use fleetd_infra::json::truthy;

const HOUR: f64 = 3600.0;
/// Dry-before-reset allowance: a dry point within this many hours before refill is spent into.
pub(crate) const MODE_SHORT_WALL_H: f64 = 1.5;
/// Minimum dwell seconds between mode / lane steps.
pub(crate) const MODE_MIN_DWELL_S: f64 = 3600.0;
/// Maximum lanes a family's mode count moves per dwell, up or down, from the last row's count.
pub(crate) const LANE_STEP_MAX: i64 = 2;
/// Percent of a pool's capacity its dated reset walk may strand at its soonest refill before lifting lanes.
pub(crate) const REFILL_WASTE_PCT: f64 = 10.0;
/// Hours before a pool's soonest refill inside which stranded room lifts lanes toward spending it.
pub(crate) const REFILL_WASTE_WITHIN_H: f64 = 24.0;
const MODE_BAND_TOL_PCT: f64 = 5.0;
const MODE_MIN_HOLD_S: f64 = 1800.0;
const MODE_MIN_HOLD_ESCAPE_PCT: f64 = 10.0;
const MODE_OVERSPEND_SHARE: f64 = 1.25;
const MODE_UNKNOWN_HOLD_S: f64 = 600.0;
const MODE_FLOOR_HOLD_S: f64 = 3600.0;
const LAND_MARGIN_PCT: &[&str] = &["codex=5"];
const USAGE_MULTIPLIER_LEAD_H: f64 = 24.0;
const BUILTIN: [&str; 4] = ["WALLED", "UNKNOWN", "EMPTY", "RESERVED"];
pub(crate) const LOUD: [&str; 3] = ["WALLED", "EMPTY", "RESERVED"];
const WHOLE_BURN: &str = "measured as the pool's whole burn";
/// Vendor plan constant setting (`<family>=<N>[:basis=<slug>]`).
pub const PLAN_KEY: &str = "subagent_cap.family_plan_lanes";

/// (N, basis) of `family`'s vendor plan constant (`<family>=<N>[:basis=<slug>]`), or None.
pub fn plan_lanes(family: &str, s: &Settings) -> Option<(u64, String)> {
    for word in s.words(PLAN_KEY) {
        let Some((fam, rest)) = word.split_once('=') else { continue };
        let mut parts = rest.split(':');
        let head = parts.next().unwrap_or("");
        let Ok(n) = head.parse::<u64>() else { continue };
        if fam != family || !head.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let basis = parts.find_map(|c| c.strip_prefix("basis=")).filter(|b| !b.is_empty());
        return Some((n, format!("{n} in {PLAN_KEY}{}", basis.map_or_else(String::new, |b| format!(" ({b})")))));
    }
    None
}

/// One `capacity.mode_table` row: `NAME:when=COND|COND:pace=breakeven|until|zero:share=X:reserve=N:quiet:says=TEXT`.
#[derive(Clone, Debug)]
pub struct Row {
    pub name: String,
    pub when: Vec<String>,
    pub pace: String,
    pub share: f64,
    pub reserve: Option<f64>,
    pub quiet: bool,
    pub says: Option<String>,
    /// The model tier the family's lead seats run in this mode (`lead_model=MODEL`), said on the mode's line.
    pub lead_model: Option<String>,
}

/// Shipped burn mode table; formerly `capacity.mode_table`.
const MODE_TABLE_DEFAULT: &[&str] = &[
    "burn:when=override:pace=until:says=spend the pool to empty by the override's end, reserve included",
    "runahead:when=override:reserve=0:share=1.5:lead_model=fable:says=spend reset-backed surplus that would expire, above even pace, leads on the premium tier, until the override ends or its catch-up is recorded met (family=auto)",
    "expiring:when=resets_expire_unspent>=10:reserve=0:share=1.5:says=spend held weekly resets that would lapse unspent at this pace: each member's week before its reset expires, the owner pressing each reset once its member's week reads full",
    "coast:when=lands_near_zero<=5:reserve=0:lead_model=opus:says=even pace to the reset, leads back on the base tier",
    "sip:when=dry_before_reset|at_reserve|floor<=10|overspend:share=0.8:says=rebuild room: run under break-even",
    "middle:when=always:quiet:says=spend to the reserve by the reset",
];

pub fn table(_s: &Settings) -> Vec<Row> {
    parse_table(MODE_TABLE_DEFAULT.iter().copied())
}

pub(crate) fn parse_table<'a>(words: impl IntoIterator<Item = &'a str>) -> Vec<Row> {
    words
        .into_iter()
        .filter_map(|word| {
            let (name, rest) = word.split_once(':').unwrap_or((word, ""));
            let name = name.trim().to_lowercase();
            let (head, says) = rest.split_once("says=").unwrap_or((rest, ""));
            if name.is_empty() || name == "auto" || BUILTIN.contains(&name.to_uppercase().as_str()) {
                return None;
            }
            let mut row = Row { name: name.to_uppercase(), when: vec![], pace: "breakeven".into(), share: 1.0, reserve: None,
                                quiet: false, says: Some(says.trim().to_owned()).filter(|s| !s.is_empty()), lead_model: None };
            for field in head.split(':').map(str::trim).filter(|f| !f.is_empty()) {
                match field.split_once('=') {
                    Some(("when", v)) => row.when = v.split('|').map(str::trim).filter(|c| !c.is_empty()).map(str::to_owned).collect(),
                    Some(("pace", v)) if ["breakeven", "until", "zero"].contains(&v) => row.pace = v.into(),
                    Some(("share", v)) => row.share = v.trim().parse().ok()?,
                    Some(("reserve", v)) => row.reserve = Some(v.trim().parse().ok()?),
                    Some(("lead_model", v)) if !v.trim().is_empty() => row.lead_model = Some(v.trim().to_owned()),
                    None if field == "quiet" => row.quiet = true,
                    _ => return None,
                }
            }
            (!row.when.is_empty()).then_some(row)
        })
        .collect()
}

pub(crate) fn row_of<'a>(rows: &'a [Row], mode: &str) -> Option<&'a Row> {
    rows.iter().find(|r| r.name == mode.to_uppercase())
}

pub fn family_word(word: &str, s: &Settings) -> String {
    s.words("capacity.provider_families")
        .iter()
        .filter_map(|w| w.split_once('=').map(|(p, f)| (p.trim(), f.trim())))
        .rfind(|(p, f)| *p == word && !p.is_empty() && !f.is_empty())
        .map_or_else(|| word.to_owned(), |(_, f)| f.to_owned())
}

pub fn hard_reserve(family: &str, s: &Settings) -> Option<f64> {
    family_pct("capacity.hard_reserve", family, s)
}

pub fn land_margin(family: &str, s: &Settings) -> Option<f64> {
    let want = family_word(family, s);
    LAND_MARGIN_PCT.iter().find_map(|w| {
        let (head, v) = w.split_once('=')?;
        (family_word(head.trim(), s) == want).then(|| v.trim().parse::<f64>().ok()).flatten().filter(|p| (0.0..=100.0).contains(p))
    })
}

/// The first `family=PCT` word of `key` naming `family` (through `capacity.provider_families`) whose percent reads in 0..=100.
fn family_pct(key: &str, family: &str, s: &Settings) -> Option<f64> {
    let want = family_word(family, s);
    s.words(key).iter().find_map(|w| {
        let (head, v) = w.split_once('=')?;
        (family_word(head.trim(), s) == want).then(|| v.trim().parse::<f64>().ok()).flatten().filter(|p| (0.0..=100.0).contains(p))
    })
}

pub use fleetd_infra::time::span_hours as hours;

pub(crate) fn stamp(t: f64) -> String {
    crate::clock::utc_stamp(t)
}

/// `dry_before_reset UNKNOWN (the room is a floor: 2 accounts past their reset, unread)`: a low-room condition a floor's room
/// cannot prove (the pool line names the accounts).
fn floor_unknown(cond: &str, p: &Pool) -> String {
    let n = p.past_reset_unread.len();
    format!("{cond} UNKNOWN (the room is a floor: {n} account{} past their reset, unread)", if n == 1 { "" } else { "s" })
}

/// Python's `%g`-free `%.0f` of a percentage.
fn pct0(x: f64) -> String {
    format!("{x:.0}")
}

/// Weekly promises missing a member or its size raise a `promise` event. A refill already in the walk does not.
const PROMISE_UNMATCHED: &str = "owner promise unmatched: ";
const PROMISE_UNSIZED: &str = "owner promise unsized: ";

/// Only these owner declarations owe a reporting event. Held or earned resets
/// can also count zero, but they do not exercise the owner-promise branch.
pub fn owes_promise_event(note: &str) -> bool {
    note.starts_with(PROMISE_UNMATCHED) || note.starts_with(PROMISE_UNSIZED)
}

/// Whether `p` has the member a promise names: by name, label, opaque key or login (`member_key`).
fn promise_member(p: &Pool, account: &str) -> bool {
    let named = member_key(p, account);
    p.members.iter().any(|m| m == account || member_key(p, m) == named)
}

/// The member a promise naming a pool rather than a member stands for: of the pools named so (by quota group or name) and
/// answering to no member of that name, the member whose dated refill is nearest the promise's date, inside (now, `until` +
/// `tolerance`]; None when no member's refill falls there (the promise then stays unmatched, said so).
fn pool_member(all: &[&Pool], named: &str, until: f64, tolerance: f64, now: f64) -> Option<String> {
    if all.iter().any(|r| promise_member(r, named)) {
        return None;
    }
    all.iter().copied().filter(|r| names_pool(r, named))
        .flat_map(|r| r.members.iter().filter_map(move |m| member_refill(r, m).filter(|at| *at > now && *at <= until + tolerance)
            .map(|at| (m.clone(), at))))
        .min_by(|a, b| (a.1 - until).abs().total_cmp(&(b.1 - until).abs()))
        .map(|(m, _)| m)
}

/// Whether `named` is this pool's name or its quota group (a promise naming a pool, not a member).
fn names_pool(r: &Pool, named: &str) -> bool {
    r.name.eq_ignore_ascii_case(named.trim())
        || r.room.get("quota_group").and_then(Value::as_str).is_some_and(|g| g.trim().eq_ignore_ascii_case(named.trim()))
}

/// A refill that already happened inside a pool-named promise's life: the member it was, when it refilled (its dated reset
/// stamp, or the stamp of the week its reading now carries less the pool's window), and when that member's own reading was
/// taken. `proven` only when that reading was taken at or after the refill and already carries the next week's stamp; a
/// reading older than the refill (stale, or none) proves nothing and the refill stays owed, never PAID.
struct PastRefill {
    member: String,
    at: f64,
    read: Option<f64>,
    proven: bool,
}

/// Each member's (label, weekly reset stamp, when that reading was taken): the account rows, else a one-login pool's
/// weekly meter, else the reset walk of a pool folded from several.
fn member_meters(p: &Pool, now: f64) -> Vec<(String, f64, Option<f64>)> {
    let rows: Vec<_> = p.room.get("account_rows").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|a| Some((a["label"].as_str().filter(|l| !l.is_empty())?.to_owned(), num(&a["reset_at"])?, num(&a["observed_at"]))))
        .collect();
    if !rows.is_empty() {
        return rows;
    }
    if let (Some(m), Some(member)) = (p.room.get("weekly_meter"), p.members.first()) {
        return num(&m["reset"]).map(|r| (member.clone(), r, num(&m["at"]))).into_iter().collect();
    }
    // A pool folded from its members' weekly meters (weekly_budget) reads them all at its oldest sample.
    let read = p.age_s.map(|a| now - a);
    p.room.get("reset_walk").and_then(|w| w["accounts"].as_array()).into_iter().flatten()
        .filter_map(|a| Some((a["label"].as_str().filter(|l| !l.is_empty())?.to_owned(), num(&a["reset_at"])?, read)))
        .collect()
}

/// The member a pool-named promise reaches whose refill is already past (`pool_member` only resolves future ones): of the
/// pools named so, the member whose refill fell inside [`until` - `tolerance`, now], nearest the promise's date. The
/// promise's own `until` is the window; the member is only ever the named pool's own, never another's rise.
fn past_refill(all: &[&Pool], named: &str, until: f64, tolerance: f64, now: f64) -> Option<PastRefill> {
    if all.iter().any(|r| promise_member(r, named)) {
        return None;
    }
    all.iter().copied().filter(|r| names_pool(r, named)).flat_map(|r| {
        let window = r.room.get("window_min").and_then(num).filter(|m| *m > 0.0).map_or(WEEK_S, |m| m * 60.0);
        member_meters(r, now).into_iter().filter_map(move |(member, reset, read)| {
            // The stamp itself passed with no reading since: the refill is owed its proof.
            let owed = (reset <= now && read.is_none_or(|t| t < reset)).then_some(reset);
            // A reading taken after the refill already carries the next week's stamp.
            let shown = (reset > now).then_some(reset - window).filter(|at| read.is_some_and(|t| t >= *at));
            let (at, proven) = shown.map(|at| (at, true)).or(owed.map(|at| (at, false)))?;
            (at <= now && at >= until - tolerance).then_some(PastRefill { member, at, read, proven })
        })
    }).min_by(|a, b| (a.at - until).abs().total_cmp(&(b.at - until).abs()))
}

/// A week, the window a pool names none for.
const WEEK_S: f64 = 604_800.0;

/// The dated refill a pool's reset walk holds for the member a promise names (its label, its key, or its login, through
/// `member_key` and `member_labels`), or None.
fn member_refill(p: &Pool, member: &str) -> Option<f64> {
    let key = member_key(p, member);
    let labels = p.room.get("member_labels").and_then(Value::as_object);
    p.room.get("reset_walk")?["accounts"].as_array()?.iter().find(|a| {
        let label = a["label"].as_str().unwrap_or_default();
        label == member || label == key || labels.and_then(|l| l.get(label)).and_then(Value::as_str) == Some(key.as_str())
    }).and_then(|a| num(&a["reset_at"]))
}

/// A promised weekly reset's pool points: one account's week.
const WEEKLY_RESET_POINTS: f64 = 100.0;

/// The mode-table condition that holds while held weekly resets would lapse with room unspent at the pool's pace:
/// `resets_expire_unspent>=N`, N pool points (`Ctx::lapse`).
const LAPSE_COND: &str = "resets_expire_unspent>=";

/// What the held resets expiring by `at` leave unspent at the measured pace (`Ctx::lapse`).
#[derive(Clone, Debug, PartialEq)]
struct Lapse {
    unspent: f64,
    /// Pool points to spend before `at` so no reset expiring by then is lost.
    need: f64,
    /// What the measured pace spends before `at`.
    spent: f64,
    at: f64,
    burn: f64,
    /// Every counted held reset's points, and whose expire by `at`.
    held: f64,
    whose: Vec<String>,
}

impl Lapse {
    /// The mode row's why: the resets, the room they need spent, the pace's share of it, and the owner's button.
    fn said(&self, min: f64) -> String {
        let n = self.whose.len();
        format!("{n} held weekly reset{} ({}) expire{} by {}: {}% to spend before then (the room, {}% of it held resets, less the last press's week), {}% at the {:.2}%/h pace, so {}% would go unspent (>= {}); press each reset once its member's week reads full",
                if n == 1 { "" } else { "s" }, self.whose.join(", "), if n == 1 { "s" } else { "" }, stamp(self.at),
                pct0(self.need), pct0(self.held), pct0(self.spent), self.burn, pct0(self.unspent), pct0(min))
    }
}

pub(crate) fn reset_declarations(words: &[String]) -> BTreeMap<String, (i64, f64)> {
    let mut pairs = BTreeMap::new();
    for word in words {
        if let Some((k, v)) = word.split_once('=').filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty()) {
            pairs.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    pairs.into_iter().filter_map(|(key, value)| {
        let (target, kind) = key.rsplit_once(':')?;
        let (count, expiry) = value.split_once('@')?;
        let until = if expiry.len() == 20 && expiry.ends_with("T24:00:00Z") {
            fleetd_infra::time::parse_ts_epoch(expiry)?
        } else {
            fleetd_infra::time::UtcTimestamp::parse_utc_seconds(expiry)?.as_unix_f64()
        };
        let ok = !target.is_empty() && matches!(kind, "weekly" | "fable") && !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit());
        ok.then(|| Some((key.clone(), (count.parse().ok()?, until)))).flatten()
    }).collect()
}

/// One member's promised-reset weight from the pool's published `unit_basis` (publisher/kernel.rs sized()): its size
/// index, the pool's largest member size, and whether the size is the measured-median ESTIMATE an unmeasured member
/// counts at. None when the pool never sized its members or does not name this one.
///
/// The account a promise names is either the opaque member key `unit_basis.sizes` is keyed by, or the member's login
/// (an email): the producer publishes `member_logins` (login_digest -> key) beside `unit_basis` (kernel.rs pool_pace),
/// keyed by credhomes::login_digest so the private login itself is never published; either spelling resolves to the
/// same size.
fn member_weight(p: &Pool, member: &str) -> Option<(f64, f64, bool)> {
    let basis = p.room.get("unit_basis")?;
    let resolved = member_key(p, member);
    let (mut size, mut largest) = (None, 0.0f64);
    for pair in basis["sizes"].as_array().into_iter().flatten() {
        let (Some(k), Some(v)) = (pair[0].as_str(), pair[1].as_f64()) else { continue };
        largest = largest.max(v);
        if k == resolved.as_str() {
            size = Some(v);
        }
    }
    let estimated = basis["estimated"].as_array().is_some_and(|e| e.iter().any(|k| k.as_str() == Some(resolved.as_str())));
    size.filter(|s| *s > 0.0).map(|s| (s, largest, estimated)).filter(|(_, l, _)| *l > 0.0)
}

/// The member key `unit_basis.sizes` and `member_policy` are keyed by for an account a promise names: the opaque key
/// itself, else the key its published label maps to (`member_labels`, kernel.rs pool_pace: label -> key, the pool's
/// `members` are those labels, pools.rs from_room), else the member its login digest maps to (`member_logins`), else the
/// name as written.
fn member_key(p: &Pool, member: &str) -> String {
    let keyed = |m: &str| p.room.get("unit_basis").is_some_and(|b| b["sizes"].as_array().is_some_and(|s| s.iter().any(|pair| pair[0].as_str() == Some(m))));
    if keyed(member) {
        return member.to_owned();
    }
    let by_label = p.room.get("member_labels").and_then(Value::as_object).and_then(|m| m.get(member)).and_then(Value::as_str);
    if let Some(k) = by_label.filter(|k| !k.is_empty()) {
        return k.to_owned();
    }
    let digest = crate::credhomes::login_digest(member);
    p.room.get("member_logins").and_then(Value::as_object)
        .and_then(|m| m.get(&digest).or_else(|| m.get(member)))
        .and_then(Value::as_str).unwrap_or(member).to_owned()
}

/// The plan class one `member_policy` entry proves: its `class`, trimmed and lowercased, None when it is blank or UNKNOWN.
fn policy_class(pol: &Value) -> Option<String> {
    pol["class"].as_str().map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty() && c != "unknown" && c != "?")
}

/// The plan a pool member holds (`member_policy`, kernel.rs pool_pace: member KEY -> its effective plan, so the lookup
/// goes through member_key()), when proven: the policy's class. None when the pool names no plan for it or it is UNKNOWN.
/// A pool of ONE named plan (its `plans`) holds that plan for every member it lists; and a pool is one plan's pool when
/// every member it names proves that same plan, so an unpolicied member of it reads that plan too (a plan is a property
/// of the account, not of its measurement). A many-plan pool never proves one plan for all its members.
fn member_plan(p: &Pool, member: &str) -> Option<String> {
    let policies = p.room.get("member_policy").and_then(Value::as_object);
    let named = |m: &str| policies.and_then(|map| map.get(m)).and_then(policy_class);
    let one_plan = || {
        // Every member the pool lists proves one plan, and at least one proves it: an UNKNOWN member does not.
        let proven: Vec<String> = p.members.iter().filter_map(|m| named(&member_key(p, m))).collect();
        let first = proven.first()?.clone();
        proven.iter().all(|c| *c == first).then_some(first)
    };
    let class = named(&member_key(p, member)).or_else(|| {
        // The pool's one named plan is every listed member's only when no other member proves a different one: a
        // stale `plans` word beside a policied member is not one plan's pool.
        let plans = p.room.get("plans").and_then(Value::as_array).filter(|plans| plans.len() == 1)?;
        let word = plans[0].as_str().map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty() && c != "?" && c != "unknown")?;
        p.members.iter().map(|m| named(&member_key(p, m)))
            .all(|x| x.is_none_or(|c| c == word)).then_some(word)
    }).or_else(one_plan)?;
    (!class.is_empty() && class != "unknown" && class != "?").then_some(class)
}

/// One member's weekly reset as a share of its pool's largest member's week (WEEKLY_RESET_POINTS x size / largest), for an
/// owner-promised reset naming it and an earned reset it holds alike.
struct Share {
    size: f64,
    largest: f64,
    /// The size is sized()'s measured-median ESTIMATE, not a tokens-per-percent measurement.
    estimated: bool,
    /// (plan, sibling): the member has no size of its own and counts its same-plan sibling's.
    by_plan: Option<(String, String)>,
}

/// The pool among `all` (the judged pool first, then its family siblings) that names `account`, and its share: its
/// own size index over the pool's largest, from the published `unit_basis` (publisher/kernel.rs sized(): a measured
/// tokens-per-percent weight, an unmeasured member at the measured median, said estimated). An account the pool
/// names but never measured is not a zero: it counts what its plan's measured sibling counts, the same size share
/// (a nearly-spent sibling's week is not a flat 100), and only a sibling of the member's OWN plan sizes it. None
/// when no size proves it.
fn member_share<'a>(all: &[&'a Pool], account: &str) -> (Option<&'a Pool>, Option<Share>) {
    let me: Option<&Pool> = all.iter().copied().find(|r| promise_member(r, account));
    let own = all.iter().find_map(|r| member_weight(r, account))
        .map(|(size, largest, estimated)| Share { size, largest, estimated, by_plan: None });
    let share = own.or_else(|| {
        let mine = me?;
        let plan = member_plan(mine, account)?;
        mine.members.iter()
            .filter(|m| m.as_str() != account && member_plan(mine, m).as_deref() == Some(plan.as_str()))
            .find_map(|sib| member_weight(mine, sib).map(|(size, largest, estimated)| Share {
                size, largest, estimated, by_plan: Some((plan.clone(), sib.clone())) }))
    });
    (me, share)
}

/// The family's own auto-reset counts itself: the published earned weekly resets (publisher/kernel.rs
/// earned_weekly_resets) are credits a pooled account holds that the pass will spend on an empty week beyond the reuse
/// floor, promised room with no capacity.promised_resets row that leaves the count by itself once spent. Each counts
/// its holder's share of the pool's largest week (`earned_weekly_resets_by_member`, member key -> credits), sized as an
/// owner-promised reset naming that member is (member_share); a holder no size proves counts 0, said UNKNOWN. A record
/// that names no holders, only the bare `earned_weekly_resets` count, counts each a whole week, said.
fn earned_resets(p: &Pool, rooms: &[&Pool]) -> (f64, Option<String>) {
    let plural = |n: i64| if n == 1 { "" } else { "s" };
    let Some(by) = p.room.get("earned_weekly_resets_by_member").and_then(Value::as_object) else {
        let count = p.room.get("earned_weekly_resets").and_then(Value::as_i64).unwrap_or(0).max(0);
        let points = WEEKLY_RESET_POINTS * count as f64;
        return (points, (count > 0).then(|| format!("{count} earned weekly reset{} the auto-reset applies by itself, holders \
                                                     unpublished: a whole week each (+{}%)", plural(count), pct0(points))));
    };
    let all: Vec<&Pool> = std::iter::once(p).chain(rooms.iter().copied()).collect();
    let (mut points, mut total, mut held) = (0.0, 0, Vec::new());
    for (member, n) in by.iter().filter_map(|(m, n)| Some((m, n.as_i64().filter(|n| *n > 0)?))) {
        total += n;
        held.push(match member_share(&all, member).1 {
            Some(share) => {
                let got = WEEKLY_RESET_POINTS * share.size / share.largest * n as f64;
                points += got;
                let how = match (&share.by_plan, share.estimated) {
                    (Some((plan, sibling)), _) => format!(", equal by plan: {plan}, {sibling}'s size"),
                    (None, true) => ", estimated at the measured median".to_owned(),
                    (None, false) => String::new(),
                };
                format!("{n} by {member}{how} +{}%", pct0(got))
            }
            None => format!("{n} by {member}, its size UNKNOWN, counted 0"),
        });
    }
    (points, (total > 0).then(|| format!("{total} earned weekly reset{} the auto-reset applies by itself, held {} (+{}%)",
                                         plural(total), held.join("; "), pct0(points))))
}

fn aged_draw(p: &Pool, now: f64) -> (f64, Option<String>) {
    let room = &p.room;
    let none = (0.0, None);
    let Some(base) = room.get("fold").map(|f| &f["base"]).filter(|b| b.is_object()) else { return none };
    let (Some(at), Some(burn)) = (num(&base["at"]), room.get("burn_pct_h").and_then(num)) else { return none };
    if burn <= 0.0 || now <= at {
        return none;
    }
    for row in room.get("account_rows").and_then(Value::as_array).into_iter().flatten() {
        let Some(floor) = row.get("aged").filter(|a| a.is_object()).and_then(|a| num(&a["used_floor_pct"])) else { continue };
        let keyed = row["member_key"].as_str().is_some_and(|k| !k.is_empty()) && row["member_key"] == base["key"];
        if !keyed && row["label"] != base["label"] {
            continue;
        }
        let size = num(&row["size"]).filter(|s| *s != 0.0).unwrap_or(1.0);
        let h = (now - at) / HOUR;
        let drawn = ((100.0 - floor).max(0.0) * size).min(burn * h);
        let label = row["label"].as_str().map_or_else(|| row["label"].to_string(), str::to_owned);
        return (drawn, Some(format!("base-load {label} read {} ago, drawn at the pool's {burn:.2}%/h since: ~{}%", hours(h), pct0(drawn))));
    }
    none
}

fn num(v: &Value) -> Option<f64> {
    crate::rooms::num(v)
}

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

/// What a usage multiplier's end takes away from a pool, planned before it (`Ctx::multiplier_drop`).
#[derive(Default)]
struct LimitDrop {
    /// Pool points by fold member key (`publisher::fold::refill_walk`'s key).
    debits: BTreeMap<String, f64>,
    points: f64,
    said: Vec<String>,
    /// A drop stands on a pool whose members are not folded: its walk is unread.
    unwalked: bool,
}

/// Python truth of a JSON value.
fn walled_count(room: &serde_json::Map<String, Value>) -> i64 {
    room.get("account_rows").and_then(Value::as_array).into_iter().flatten()
        .filter(|a| num(&a["left_pct"]).is_some_and(|l| l <= 0.0) || num(&a["weekly_used_pct"]).is_some_and(|u| u >= 100.0))
        .count() as i64
}

#[derive(Clone)]
struct Seen {
    pool: Pool,
    points: f64,
    notes: Vec<String>,
    drawn: f64,
    drawn_why: Option<String>,
}

pub struct Spender<'a> {
    pub name: &'a str,
    pub family: Option<&'a str>,
    pub project: Option<&'a str>,
    pub running: Option<i64>,
    pub refused: Option<&'a str>,
}

#[derive(Clone, Debug, Default)]
pub struct RosterSeat {
    pub name: String,
    pub family: Option<String>,
    pub project: Option<String>,
    pub parked: bool,
    pub down: bool,
    pub gone: bool,
    pub antigravity_group: Option<String>,
    pub account: Option<String>,
    /// The model the seat's record runs (`model`, else `upstream_model`): which meter of a model-split account it draws
    /// ([`meter_draws`]).
    pub model: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spends_parts(seat_family: Option<&str>, seat_project: Option<&str>, family: &str, members: &[String],
                project: Option<&str>, not_projects: &[String], s: &Settings, possible: bool) -> bool {
    if let Some(f) = seat_family.filter(|f| !f.is_empty()) {
        let mine = family_word(f, s);
        if !std::iter::once(family).chain(members.iter().map(String::as_str)).any(|m| family_word(m, s) == mine) {
            return false;
        }
    } else if !possible {
        return false;
    }
    let seat_project = seat_project.filter(|p| !p.is_empty());
    if possible && seat_project.is_none() {
        return true;
    }
    match project {
        Some(p) => seat_project == Some(p),
        None => !seat_project.is_some_and(|p| not_projects.iter().any(|n| n == p)),
    }
}

fn spends(seat: &Spender, family: &str, members: &[String], project: Option<&str>, not_projects: &[String], s: &Settings) -> bool {
    spends_parts(seat.family, seat.project, family, members, project, not_projects, s, false)
}

static EVALUATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    static THREAD_EVALUATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}


/// How many times this thread has evaluated the burn modes.
pub fn thread_evaluations() -> u64 {
    THREAD_EVALUATIONS.with(std::cell::Cell::get)
}

pub(crate) fn pool_accounts(s: &Settings) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for word in s.words("capacity.pool_accounts") {
        if let Some((name, account)) = word.rsplit_once('=') {
            let (name, account) = (name.trim(), account.trim());
            if !name.is_empty() && !account.is_empty() {
                out.insert(name.to_owned(), account.to_owned());
            }
        }
    }
    out
}

fn pool_account<'a>(pool: &'a Pool, accounts: &'a BTreeMap<String, String>) -> Option<&'a str> {
    pool.room.get("account").and_then(Value::as_str).filter(|a| !a.is_empty()).or_else(|| accounts.get(&pool.name).map(String::as_str))
}

pub(crate) fn draws(seat: &RosterSeat, pool: &Pool, accounts: &BTreeMap<String, String>) -> Option<bool> {
    let named = pool.room.get("drawn_by").and_then(Value::as_array).filter(|a| !a.is_empty());
    if named.is_some_and(|a| a.iter().any(|v| v.as_str() == Some(seat.name.as_str()))) {
        return Some(true);
    }
    if let Some(told) = meter_draws(seat, pool) {
        return Some(told);
    }
    if named.is_some() {
        return Some(false);
    }
    if let (Some(group), Some(bucket)) = (
        seat.antigravity_group.as_deref().filter(|g| !g.is_empty()),
        pool.room.get("quota_group").and_then(Value::as_str).filter(|b| !b.is_empty()),
    ) {
        if !group.eq_ignore_ascii_case(bucket) {
            return Some(false);
        }
    }
    // The room's own account (an agy account pool, crate::agymeter), else the one capacity.pool_accounts names.
    let account = pool_account(pool, accounts)?;
    let seat_acct = seat.account.as_deref().filter(|a| !a.is_empty())?;
    Some(seat_acct == account || pool.members.iter().any(|m| m == seat_acct))
}

/// The meter a seat draws on an account split by model (one Devin account, two meters): a pool that names its
/// `meter` (the meter catalog's pool word, `free` or `paid`) and the free words in force (`meter_models`, from
/// `evenpace.devin_free_families`) is the free meter for a seat whose family or model is one of those words, and
/// the paid meter for any other seat of the family whose model is read. None when the pool names no meter, the
/// seat's record names no family, or its model is unread and its family is no free word: the reader's own
/// `drawn_by` decides then. The seat's record names the model it runs, so a seat under a name the reader's
/// credential directories do not carry still lands on the meter it spends.
fn meter_draws(seat: &RosterSeat, pool: &Pool) -> Option<bool> {
    let meter = pool.room.get("meter").and_then(Value::as_str)?;
    let words = pool.room.get("meter_models").and_then(Value::as_array)?;
    seat.family.as_deref().filter(|f| !f.trim().is_empty())?;
    let model = seat.model.as_deref().filter(|m| !m.trim().is_empty());
    let free = words.iter().filter_map(Value::as_str)
        .any(|w| seat.family.as_deref() == Some(w.trim()) || crate::moneyread::free_model_is(model, w));
    if !free && model.is_none() {
        return None;
    }
    Some(free == (meter == FREE_METER))
}

/// The meter catalog's pool word for a free meter (meters.json `"pool": "free"`).
pub const FREE_METER: &str = "free";

const FREE_WALL_WINDOW_S: f64 = 24.0 * HOUR;

const FREE_WORKED_WINDOW_S: f64 = HOUR;
/// Main-seat burn window (seconds): shortest measured fold pace window judged for main-seat pacing.
pub(crate) const MAIN_PACE_WINDOW_S: f64 = 7200.0;
const MAIN_OVER_RATIO: f64 = 1.25;
const MAIN_MIN_REST_S: f64 = 900.0;
const MIN_WINDOW_H: f64 = 0.5;
pub(crate) const DEFAULT_BURN_PCT_PER_LANE_H: f64 = 0.4;

pub const AGY_UNBOUND_WHY: &str =
    "Antigravity ceiling UNKNOWN: no one pool the seat is proven to draw (its model group, account or a pool naming it)";

pub fn agy_pool<'a>(seat: &RosterSeat, seat_pool: Option<&str>, agy: &[&'a Pool], matched: Option<&'a Pool>,
                    accounts: &BTreeMap<String, String>) -> Option<&'a Pool> {
    let matched = matched.filter(|m| !agy.iter().any(|r| std::ptr::eq(*r, *m)));
    let drawn: Vec<&'a Pool> = agy.iter().copied().filter(|r| draws(seat, r, accounts) == Some(true)).collect();
    if drawn.len() == 1 { return Some(drawn[0]); }
    if !drawn.is_empty() { return None; }
    if let Some(m) = matched {
        let declared = seat_pool.is_some_and(|sp| m.room.get("pool_id").and_then(Value::as_str) == Some(sp) || m.name == sp);
        if declared || draws(seat, m, accounts) == Some(true) { return Some(m); }
    }
    let possible: Vec<&'a Pool> = agy.iter().copied().filter(|r| draws(seat, r, accounts) != Some(false)).collect();
    (possible.len() == 1).then(|| possible[0])
}

pub fn agy_seat_bound_pool<'a>(seat: &RosterSeat, seat_pool: Option<&str>, pools: &'a [Pool], s: &Settings) -> Result<&'a Pool, &'static str> {
    let accounts = pool_accounts(s);
    let agy: Vec<&'a Pool> = seat.antigravity_group.as_deref().filter(|g| !g.is_empty()).map_or_else(Vec::new, |grp| {
        pools.iter().filter(|p| {
            p.family == "antigravity"
                && p.room.get("quota_group").and_then(Value::as_str).is_some_and(|b| b.eq_ignore_ascii_case(grp))
                && (!p.homed || p.project.as_deref() == seat.project.as_deref())
        }).collect()
    });
    let seat_fam = seat.family.as_deref().map(|f| family_word(f, s));
    let matched = pools.iter().find(|p| {
        seat_pool.is_some_and(|sp| p.room.get("pool_id").and_then(Value::as_str) == Some(sp) || p.name == sp)
            || p.room.get("drawn_by").and_then(Value::as_array).is_some_and(|a| a.iter().any(|v| v.as_str() == Some(seat.name.as_str())))
            || (p.room.get("quota_group").and_then(Value::as_str).is_none_or(|g| g.is_empty())
                && seat_fam.as_deref().is_some_and(|sf| family_word(&p.family, s) == sf))
    });
    if let Some(bound) = agy_pool(seat, seat_pool, &agy, matched, &accounts) {
        return Ok(bound);
    }
    // When the seat's model group is unset but its account is known (e.g. live Orca ambient account or pinned
    // HOME=), bind directly only if that account uniquely selects one Antigravity pool (or one primary non-detail
    // pool), never guessing across multiple quota groups.
    if seat.antigravity_group.as_deref().is_none_or(str::is_empty)
        && seat.account.as_deref().is_some_and(|a| !a.is_empty())
    {
        let by_acct: Vec<&'a Pool> = pools
            .iter()
            .filter(|p| {
                p.family == "antigravity"
                    && (!p.homed || p.project.as_deref() == seat.project.as_deref())
                    && draws(seat, p, &accounts) == Some(true)
            })
            .collect();
        if by_acct.len() == 1 {
            return Ok(by_acct[0]);
        }
        let primary: Vec<&'a Pool> = by_acct
            .into_iter()
            .filter(|p| {
                matches!(p.scope.as_deref(), None | Some("shared"))
                    || (p.homed && p.project.as_deref() == seat.project.as_deref())
            })
            .collect();
        if primary.len() == 1 {
            return Ok(primary[0]);
        }
    }
    Err(AGY_UNBOUND_WHY)
}

pub fn agy_pool_takeability_ok(pool: &Pool) -> bool {
    pool.room.get("quota_group").and_then(Value::as_str).is_none_or(|g| g.is_empty())
        || pool.room.get("takeability_known") == Some(&Value::Bool(true))
}

fn meter_still(p: &Pool, _s: &Settings) -> bool {
    const UNSPENT_STILL_WINDOW_S: f64 = 7200.0;
    let Some(pace) = pace_window(p, UNSPENT_STILL_WINDOW_S) else { return false };
    let empty = |k: &str| pace.get(k).is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty));
    measured(pace) && num(&pace["spent"]) == Some(0.0) && empty("short") && empty("idle") && empty("stale_base")
}

/// The pool's own fold pace over its shortest window of at least `min_s` seconds, or None (no fold, no such window).
fn pace_window(p: &Pool, min_s: f64) -> Option<&Value> {
    let paces = p.room.get("fold").and_then(|f| f.get("pace")).and_then(Value::as_array);
    paces.into_iter().flatten().filter(|x| num(&x["seconds"]).unwrap_or(0.0) >= min_s)
        .min_by(|a, b| num(&a["seconds"]).unwrap_or(0.0).total_cmp(&num(&b["seconds"]).unwrap_or(0.0)))
}

/// A fold pace window that MEASURED its figure: no doubt named, not a floor.
fn measured(pace: &Value) -> bool {
    pace["why"].is_null() && pace["floor"] == Value::Bool(false)
}

/// Whether `seat` could draw `pool` for the spent-pools binding: `draws`, except that a seat bound to no account beside a pool read under one is UNKNOWN, never that pool's spender.
fn could_draw(seat: &RosterSeat, pool: &Pool, accounts: &BTreeMap<String, String>) -> Option<bool> {
    let unbound = seat.account.as_deref().is_none_or(str::is_empty) && pool_account(pool, accounts).is_some();
    match draws(seat, pool, accounts) {
        None if unbound => None,
        None => Some(true),
        told => told,
    }
}

/// The spent-pools binding: (binding pool index, unspent pool names, the seats bound to no account set aside as UNKNOWN).
fn spent_pools(pools: &[&Pool], roster: Option<&[&RosterSeat]>, working: &[&str], s: &Settings) -> (usize, Vec<String>, Vec<String>) {
    if pools.len() < 2 {
        return (0, Vec::new(), Vec::new());
    }
    let Some(roster) = roster else { return (0, Vec::new(), Vec::new()) };
    let accounts = pool_accounts(s);
    let could: Vec<&&RosterSeat> = roster.iter().filter(|x| !x.parked && !x.down && !x.gone).collect();
    let mut unknown: BTreeSet<&str> = BTreeSet::new();
    let drawn: Vec<usize> = (0..pools.len())
        .filter(|&i| could.iter().any(|seat| match could_draw(seat, pools[i], &accounts) {
            Some(true) => working.contains(&seat.name.as_str()) || !meter_still(pools[i], s),
            Some(false) => false,
            None => {
                unknown.insert(&seat.name);
                false
            }
        }))
        .collect();
    let drawn = if drawn.is_empty() {
        (0..pools.len()).filter(|&i| could.iter().any(|seat| could_draw(seat, pools[i], &accounts) == Some(true))).collect()
    } else {
        drawn
    };
    if drawn.is_empty() {
        return (0, Vec::new(), Vec::new());
    }
    let unspent = pools.iter().enumerate().filter(|(i, _)| !drawn.contains(i)).map(|(_, p)| p.name.clone()).collect();
    (drawn[0], unspent, unknown.into_iter().map(str::to_owned).collect())
}

const UNSPENT_WHY: &str = ", unspent: every seat that could draw it is parked, down, on another pool or idle while its meter stood still";

/// What an unspent pool's note adds for the seats bound to no account (`spent_pools`' third answer).
fn unbound_said(unknown: &[String]) -> String {
    if unknown.is_empty() {
        return String::new();
    }
    let shown: Vec<&str> = unknown.iter().take(4).map(String::as_str).collect();
    let more = if unknown.len() > 4 { format!(" and {} more", unknown.len() - 4) } else { String::new() };
    format!("; {} seat{} bound to no account read UNKNOWN, never its spender{} ({}{more})", unknown.len(),
            if unknown.len() == 1 { "" } else { "s" }, if unknown.len() == 1 { "" } else { "s" }, shown.join(", "))
}

/// Room `p`'s sibling ACCOUNT pools add (crate::agymeter `account_pools` stamps `account` and `quota_group`):
/// `immediate` is room drawable now (added to `seen.pool.remaining_pct`); `refill` is future sibling refills before
/// `p.forecast.through` that currently drawable room bridges to without running dry beforehand (never added to
/// `seen.pool.remaining_pct` as room today); `forecast` is the conservative dated refill walk over `[now, through]`
/// when `p.forecast` is known with a future horizon, so trace sibling slivers never wipe `dry_before_reset`/`overspend`/
/// `window_lanes` and bridgeable refills lift horizon pacing without defeating `at_reserve`/`floor<=`.
#[derive(Default)]
struct Siblings {
    immediate: f64,
    refill: f64,
    notes: Vec<String>,
    forecast: Option<crate::pools::Forecast>,
}

fn sibling_accounts(p: &Pool, rooms: &[&Pool], now: f64, drawn: f64, short_wall_s: f64) -> Siblings {
    let account = |q: &Pool| q.room.get("account").and_then(Value::as_str).map(str::to_owned);
    let group = |q: &Pool| q.room.get("quota_group").and_then(Value::as_str).map(str::to_lowercase);
    let (Some(mine), Some(quota)) = (account(p), group(p)) else { return Siblings::default() };
    let Some(p_left) = p.remaining_pct.filter(|_| p.quota_known && p.why.is_none()) else {
        return Siblings::default();
    };
    let through = p.forecast.through.filter(|t| p.forecast.known && *t > now);
    let (mut immediate, mut notes) = (0.0, Vec::new());
    let mut future: Vec<(f64, f64, String, String)> = Vec::new();
    for q in rooms.iter().filter(|q| q.name != p.name && group(q).as_deref() == Some(quota.as_str())) {
        let Some(acct) = account(q).filter(|a| *a != mine) else { continue };
        let Some(left) = q.remaining_pct.filter(|_| q.quota_known && q.why.is_none()) else { continue };
        if left > 0.0 {
            immediate += left;
            notes.push(format!("{acct}'s {}% left on {}, a sibling account the family's seats switch onto", pct0(left), q.name));
        }
        let reset = q.reset_h.filter(|h| *h > 0.0 && h.is_finite()).map(|h| now + h * HOUR);
        if let (Some(reset), Some(through)) = (reset, through) {
            let refill = q.capacity_pct.unwrap_or(100.0) - left;
            if reset <= through && refill > 0.0 {
                future.push((reset, refill, acct, q.name.clone()));
            }
        }
    }
    if immediate == 0.0 && future.is_empty() {
        return Siblings::default();
    }
    future.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.3.cmp(&b.3)));
    let Some(through) = through else {
        return Siblings { immediate, refill: 0.0, notes, forecast: None };
    };
    let p_room = p_left + p.credit_pct.unwrap_or_default();
    let burn = p.burn_pct_h.filter(|b| *b > 0.0 && b.is_finite()).or_else(|| {
        let dry = p.forecast.dry_at.filter(|d| *d > now)?;
        (p_room > 0.0).then(|| p_room * HOUR / (dry - now))
    });
    let p_base = match (p.forecast.dry_at, burn) {
        (Some(d), Some(b)) => p_room.min(b * (d - now).max(0.0) / HOUR),
        (Some(d), None) if d <= now => 0.0,
        _ => p_room,
    };
    let start_room = (p_base - drawn).max(0.0) + immediate;
    let (mut t, mut level, mut cum_supply, mut min_even) = (now, start_room, start_room, f64::INFINITY);
    let (mut refill_total, mut dry_at) = (0.0, None);
    let mut reached = false;
    for (reset, refill, acct, name) in future {
        if start_room <= 0.0 {
            break;
        }
        if let Some(b) = burn {
            let spent = b * (reset - t) / HOUR;
            if !reached && level + 1e-9 < spent {
                let dry = t + level * HOUR / b;
                if reset - dry > short_wall_s {
                    dry_at = Some(dry);
                    break;
                }
                notes.push(format!("runs dry {} before {acct}'s refill on {name}, inside the {} short-wall allowance \
                                    (capacity.mode.short_wall_h)", hours((reset - dry) / HOUR), hours(short_wall_s / HOUR)));
            }
            level = (level - spent).max(0.0) + refill;
        } else if !reached && p.forecast.dry_at.is_some_and(|d| d < reset && reset - d > short_wall_s) {
            dry_at = p.forecast.dry_at;
            break;
        }
        reached = true;
        min_even = min_even.min(cum_supply * HOUR / (reset - now));
        cum_supply += refill;
        t = reset;
        refill_total += refill;
        notes.push(format!("{acct} refills {}% on {name} in {}, before this pool's last refill", pct0(refill),
                           hours((reset - now) / HOUR)));
    }
    if immediate == 0.0 && refill_total == 0.0 {
        return Siblings::default();
    }
    if dry_at.is_none() && !reached {
        if let Some(b) = burn {
            let spent = b * (through - t) / HOUR;
            if level + 1e-9 < spent {
                dry_at = Some(t + level * HOUR / b);
            }
        } else if refill_total == 0.0 {
            dry_at = p.forecast.dry_at;
        }
    }
    let h_total = (through - now) / HOUR;
    let added = immediate + refill_total;
    let break_even = p.forecast.break_even.map(|even| min_even.min(even + added / h_total));
    let forecast = Some(crate::pools::Forecast {
        break_even,
        dry_at,
        through: Some(through),
        known: true,
        why: None,
        adjustment_unread: false,
    });
    Siblings { immediate, refill: refill_total, notes, forecast }
}

/// Measured linear burn model `burn(L) = base_pct_h + slope_pct_h * L` from paired
/// `(window_avg_lanes, window_burn_pct_h)` observations across the pool's history.
#[derive(Clone, Copy, Debug, PartialEq)]
struct MarginalBurn {
    base_pct_h: f64,
    slope_pct_h: f64,
    windows: usize,
    min_lanes: f64,
    max_lanes: f64,
}

const MARGINAL_MIN_WINDOWS: usize = 4;
const MARGINAL_MIN_LANE_SPREAD: f64 = 1.0;
const MARGINAL_MIN_CORR: f64 = 0.15;

/// Fit `burn(L) = base + slope * L` from paired `(avg_lanes, burn_pct_h)` windows.
/// Returns `None` unless at least 4 windows span >= 1 lane with positive correlation (`r >= 0.15`)
/// and positive marginal slope, so flat or noisy series never fabricate a slope.
fn fit_marginal_burn(points: &[(f64, f64)]) -> Option<MarginalBurn> {
    if points.len() < MARGINAL_MIN_WINDOWS {
        return None;
    }
    let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
    let (mut sx, mut sy) = (0.0, 0.0);
    for &(x, y) in points {
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return None;
        }
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        sx += x;
        sy += y;
    }
    if max_x - min_x < MARGINAL_MIN_LANE_SPREAD {
        return None;
    }
    let n = points.len() as f64;
    let (mx, my) = (sx / n, sy / n);
    let (mut sxx, mut syy, mut sxy) = (0.0, 0.0, 0.0);
    for &(x, y) in points {
        let (dx, dy) = (x - mx, y - my);
        sxx += dx * dx;
        syy += dy * dy;
        sxy += dx * dy;
    }
    if sxx <= 0.0 || syy <= 0.0 || sxy <= 0.0 {
        return None;
    }
    let corr = sxy / (sxx * syy).sqrt();
    if !corr.is_finite() || corr < MARGINAL_MIN_CORR {
        return None;
    }
    let mut slope = sxy / sxx;
    let mut base = my - slope * mx;
    if base < 0.0 {
        base = 0.0;
        let sxx0: f64 = points.iter().map(|(x, _)| x * x).sum();
        if sxx0 <= 0.0 {
            return None;
        }
        slope = points.iter().map(|(x, y)| x * y).sum::<f64>() / sxx0;
    }
    if !(slope > 0.0 && slope.is_finite() && base.is_finite()) {
        return None;
    }
    Some(MarginalBurn { base_pct_h: base, slope_pct_h: slope, windows: points.len(), min_lanes: min_x, max_lanes: max_x })
}

/// Pair sliding `MAIN_PACE_WINDOW_S` windows of each login's weekly meter history with
/// `lane-capacity.jsonl` subagent counts to separate fixed main-session baseline from marginal per-lane burn.
fn weekly_marginal_burn(rooms: &[&Pool], lane_samples: &[(f64, f64)], s: &Settings, now: f64) -> Option<MarginalBurn> {
    if lane_samples.len() < 2 {
        return None;
    }
    let win_s = MAIN_PACE_WINDOW_S;
    let step_s = (win_s / 2.0).max(1800.0);
    let jump = 5.0 / 100.0;
    type RoomHistory = (Vec<(f64, f64)>, Vec<f64>);
    let mut histories: Vec<RoomHistory> = Vec::with_capacity(rooms.len());
    let mut earliest = f64::NEG_INFINITY;
    for p in rooms {
        let arr = p.room.get("weekly_meter")?.get("history")?.as_array()?;
        let mut pts: Vec<(f64, f64)> = arr
            .iter()
            .filter_map(|v| Some((v.get(0)?.as_f64()?, v.get(1)?.as_f64()?)))
            .filter(|(t, rem)| t.is_finite() && *t <= now && (0.0..=1.0).contains(rem))
            .collect();
        pts.sort_by(|a, b| a.0.total_cmp(&b.0));
        if pts.len() < 2 {
            return None;
        }
        earliest = earliest.max(pts[0].0);
        let acct = p.room.get("account").and_then(Value::as_str);
        let fam = p.provider.as_deref().unwrap_or(&p.family);
        let mut breaks = multiplier_ends(s, fam, acct, acct, None);
        for member in &p.members {
            breaks.extend(multiplier_ends(s, fam, Some(member), Some(member), None));
        }
        if let Some(digests) = p.room.get("login_digests").and_then(Value::as_array) {
            for d in digests.iter().filter_map(Value::as_str) {
                breaks.extend(multiplier_ends(s, fam, acct, acct, Some(d)));
            }
        }
        breaks.sort_by(f64::total_cmp);
        breaks.dedup();
        histories.push((pts, breaks));
    }
    let mut lanes: Vec<(f64, f64)> = lane_samples
        .iter()
        .copied()
        .filter(|(t, l)| t.is_finite() && *t <= now && l.is_finite() && *l >= 0.0)
        .collect();
    lanes.sort_by(|a, b| a.0.total_cmp(&b.0));
    if lanes.len() < 2 {
        return None;
    }
    earliest = earliest.max(lanes[0].0);
    let mut pairs: Vec<(f64, f64)> = Vec::new();
    let mut t = earliest + win_s;
    while t <= now + 1e-6 {
        let start = t - win_s;
        let mut total_burn = 0.0;
        let mut ok = true;
        for (pts, breaks) in &histories {
            let inside: Vec<&(f64, f64)> = pts.iter().filter(|(ts, _)| *ts >= start && *ts <= t).collect();
            let span = match (inside.first(), inside.last()) {
                (Some(a), Some(b)) if inside.len() >= 2 => b.0 - a.0,
                _ => { ok = false; break; }
            };
            if span < win_s / 2.0 {
                ok = false;
                break;
            }
            if crate::publisher::fold::straddles_break(inside[0].0, inside[inside.len() - 1].0, breaks) {
                ok = false;
                break;
            }
            if inside.windows(2).any(|w| w[1].1 > w[0].1 && w[1].1 >= w[0].1 + jump) {
                ok = false;
                break;
            }
            let drop = (inside[0].1 - inside[inside.len() - 1].1) * 100.0;
            if drop < -(jump * 100.0) {
                ok = false;
                break;
            }
            total_burn += drop.max(0.0) / (span / HOUR);
        }
        if ok {
            let lwin: Vec<&(f64, f64)> = lanes.iter().filter(|(ts, _)| *ts >= start && *ts <= t).collect();
            let lspan = match (lwin.first(), lwin.last()) {
                (Some(a), Some(b)) if lwin.len() >= 2 => b.0 - a.0,
                _ => 0.0,
            };
            if lspan >= win_s / 2.0 {
                let avg_lanes = lwin.iter().map(|(_, l)| *l).sum::<f64>() / lwin.len() as f64;
                pairs.push((avg_lanes, total_burn));
            }
        }
        t += step_s;
    }
    fit_marginal_burn(&pairs)
}

fn marginal_burn(p: &Pool) -> Option<MarginalBurn> {
    let m = p.room.get("marginal_burn")?;
    Some(MarginalBurn {
        base_pct_h: num(&m["base_pct_h"])?,
        slope_pct_h: num(&m["slope_pct_h"])?,
        windows: m["windows"].as_u64()? as usize,
        min_lanes: num(&m["min_lanes"])?,
        max_lanes: num(&m["max_lanes"])?,
    })
}

/// Time-weighted mean running child lanes measured over a pool's burn window from `.state/lane-capacity.jsonl`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct WindowLanes {
    avg: f64,
    samples: usize,
}

/// Merge per-`(base_family, project)` lane samples matching a mode family's scope (`project` when homed,
/// else excluding `not_projects`) into one time-sorted `(ts, child_subagents)` series.
fn family_lane_series(
    lane_samples: Option<&crate::reading::FamilyLaneSamples>,
    base: &str,
    project: Option<&str>,
    not_projects: &[String],
) -> Vec<(f64, f64)> {
    let Some(map) = lane_samples else { return Vec::new() };
    if let Some(proj) = project {
        return map.get(&(base.to_owned(), proj.to_owned())).cloned().unwrap_or_default();
    }
    let matching: Vec<&Vec<(f64, f64)>> = map
        .iter()
        .filter(|((fam, proj), _)| fam == base && !not_projects.iter().any(|n| n == proj))
        .map(|(_, pts)| pts)
        .collect();
    match matching.as_slice() {
        [] => Vec::new(),
        [one] => (*one).clone(),
        many => {
            let mut all: Vec<(f64, f64)> = many
                .iter()
                .flat_map(|pts| pts.iter().copied())
                .filter(|(t, l)| t.is_finite() && l.is_finite() && *l >= 0.0)
                .collect();
            all.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut merged: Vec<(f64, f64)> = Vec::with_capacity(all.len());
            for (t, l) in all {
                if let Some(last) = merged.last_mut().filter(|(lt, _)| (*lt - t).abs() <= 1e-6) {
                    last.1 += l;
                } else {
                    merged.push((t, l));
                }
            }
            merged
        }
    }
}

fn parse_window_s(word: &str) -> Option<f64> {
    let w = word.trim();
    let (num_part, mult) = w
        .strip_suffix('h')
        .map(|v| (v, HOUR))
        .or_else(|| w.strip_suffix('m').map(|v| (v, 60.0)))
        .or_else(|| w.strip_suffix('d').map(|v| (v, 24.0 * HOUR)))
        .or_else(|| w.strip_suffix('s').map(|v| (v, 1.0)))?;
    let n: f64 = num_part.parse().ok()?;
    (n.is_finite() && n > 0.0).then_some(n * mult)
}

/// Lane cost needs one observation: rate, duration and label from the same window. A window cut at a refill covers only
/// the hours since (`measured_s`), so the lanes are averaged over those.
fn lane_burn(p: &Pool) -> Option<(f64, f64, String)> {
    let burn = p.burn_pct_h?;
    let pace = |word: &str| p.room.get("fold")?.get("pace")?.as_array()?.iter().find(|entry| entry["window"] == word);
    let seconds = |entry: &Value| num(&entry["measured_s"]).or_else(|| num(&entry["seconds"])).filter(|sec| *sec > 0.0 && sec.is_finite());
    if let Some(w) = p.burn_window.as_deref().filter(|w| !w.trim().is_empty()) {
        if let Some(sec) = pace(w).and_then(seconds).or_else(|| parse_window_s(w)) {
            return Some((burn, sec, w.to_owned()));
        }
    }
    let sec = MAIN_PACE_WINDOW_S;
    let label = if (sec % HOUR).abs() < 1e-6 {
        format!("{}h", (sec / HOUR).round() as i64)
    } else {
        format!("{}m", (sec / 60.0).round() as i64)
    };
    Some((burn, sec, label))
}

/// Time-weighted mean running child lanes over `[end - win_s, end]`, requiring >= 2 samples spanning half the window.
fn window_avg_lanes(samples: &[(f64, f64)], end: f64, win_s: f64) -> Option<WindowLanes> {
    if !(win_s > 0.0 && win_s.is_finite() && end.is_finite()) || samples.len() < 2 {
        return None;
    }
    let start = end - win_s;
    let mut inside: Vec<(f64, f64)> = samples
        .iter()
        .copied()
        .filter(|(t, l)| t.is_finite() && l.is_finite() && *l >= 0.0 && *t >= start && *t <= end)
        .collect();
    if inside.len() < 2 {
        return None;
    }
    inside.sort_by(|a, b| a.0.total_cmp(&b.0));
    let span = inside.last()?.0 - inside.first()?.0;
    if span < win_s / 2.0 || span <= 0.0 {
        return None;
    }
    let mut area = 0.0;
    for w in inside.windows(2) {
        let dt = w[1].0 - w[0].0;
        if dt > 0.0 {
            area += 0.5 * (w[0].1 + w[1].1) * dt;
        }
    }
    let avg = area / span;
    (avg.is_finite() && avg >= 0.0).then_some(WindowLanes { avg, samples: inside.len() })
}

/// A free meter's measured share of an hour: the minutes of the last `win_s` its walls left the seat to work, and the
/// instants its walls began (`H:MM` UTC). See [`free_meter_share`].
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct FreeShare {
    /// Minutes of the window not under a wall, clamped to the window.
    pub worked_min: i64,
    /// The window the minutes are measured over, in seconds.
    pub win_s: f64,
    /// Each wall's start, `HH:MM` UTC, oldest first.
    pub walls: Vec<String>,
    /// Each wall's own start as an epoch second, oldest first — the instants [`free_lanes`] counts, beside the words the
    /// board prints.
    pub walls_at: Vec<f64>,
}

impl FreeShare {
    /// The board's words: what a free limit really gives, beside the place count.
    pub fn said(&self) -> String {
        let walls = if self.walls.is_empty() { "none".to_owned() } else { self.walls.join(", ") };
        format!("  worked {} of the last {} minutes, walls at {walls}", self.worked_min, (self.win_s / 60.0).round() as i64)
    }
}

/// What a free meter really gives, in minutes of work an hour, from the seat rest records — THE RECORD THAT KEEPS PAST
/// ONES: the wall door (`fleetd_seats::walldoor`) marks a seat's rest there and ends it there, so a seat's walls stand in
/// its own record and no second wall store is read.
///
/// A free limit is a wall that is up or down, never a share of anything (`fleetd_console::capacity_page`: "Its meter is a
/// wall that is up or down (Devin's free limit), not a share of anything: no speed can be read off it"), so a place count
/// alone overstates it: a seat reading "3 places" believes it has three lanes of work an hour. The measured share is the
/// minutes of the window no wall held. A wall still standing counts to `now` (its end is not known yet).
///
/// A record that will not read is None — UNKNOWN, never a wall and never a clean hour. `dir` is the rest folder itself
/// (`fleetd_seats::lifecycle::rest_dir_at`), not the root it lies under.
pub fn free_meter_share(dir: &std::path::Path, seats: &[String], end: f64, worked_s: f64, wall_s: f64) -> Option<FreeShare> {
    if !(worked_s > 0.0 && worked_s.is_finite() && wall_s.is_finite() && wall_s >= worked_s && end.is_finite()) { return None; }
    let wall_start = end - wall_s;
    let worked_start = end - worked_s;
    // Each wall the record names over the wall window: a wall that began before it still stands on the line, clamped to
    // the window; a wall that let go before the worked window leaves no minute of it out of the count below.
    let mut spans: Vec<(f64, f64)> = Vec::new();
    for seat in seats {
        match fleetd_seats::wake::read::rest_record_in(dir, seat) {
            fleetd_seats::wake::Reader::Read(rec) => {
                // Only the wall door's own derived rest is the meter's wall: an owner's pause is a hand's act.
                if rec.by != fleetd_seats::walldoor::BY || rec.role.as_deref() != Some(fleetd_seats::walldoor::ROLE) { continue; }
                if !rec.at.is_finite() || rec.at > end { continue; }
                let ended = rec.ended.as_ref().map(|e| e.at).filter(|t| t.is_finite()).unwrap_or(end);
                if ended <= wall_start { continue; }
                spans.push((rec.at.max(wall_start), ended.min(end)));
            }
            // A seat with no rest record at all has never been walled: that is a clean seat, not an unread one. Only a
            // record that EXISTS and will not read leaves the share UNKNOWN.
            fleetd_seats::wake::Reader::Absent => continue,
            _ => return None,
        }
    }
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    // What the worked window holds: each wall's span OVERLAPPING it, clamped to `[worked_start, end]` and merged where
    // they touch. A wall wholly outside the worked window stands on the line but walled no minute of the hour.
    let mut walled = 0.0;
    let mut held: Option<(f64, f64)> = None;
    for &(from, to) in spans.iter().filter(|&&(from, to)| to > worked_start && from < end) {
        let (from, to) = (from.max(worked_start), to.min(end));
        held = match held {
            Some((a, b)) if from <= b => Some((a, b.max(to))),
            Some((a, b)) => { walled += b - a; Some((from.max(a), to.max(from))) }
            None => Some((from, to)),
        };
    }
    if let Some((a, b)) = held { walled += b - a; }
    let worked = (worked_s - walled.max(0.0)).clamp(0.0, worked_s);
    // Each wall's own start, `HH:MM` UTC, oldest first, over the wall window: a wall that began before the window still
    // says when it began.
    let walls = spans.iter()
        .map(|(from, _)| stamp(*from).get(11..16).unwrap_or_default().to_owned())
        .collect();
    let walls_at = spans.iter().map(|(from, _)| *from).collect();
    Some(FreeShare { worked_min: (worked / 60.0).round() as i64, win_s: worked_s, walls, walls_at })
}

/// ONE MECHANISM, not two counters: a wall of the last hour takes a lane, and as each wall ages past the hour it leaves
/// the window and its lane comes back. That is the whole rule, and it is what "rises by one after a full hour without"
/// names — the wall that walled the count an hour ago is the one that lets it back. Two counters (a lane taken per wall,
/// a lane given back per clear hour) would give a wall two hours old two lanes back, above the plan constant it started
/// from. None when no count was stated to move.
pub fn free_lanes_step(share: &FreeShare, lanes: i64, now: f64) -> Option<i64> {
    // A wall of the last hour takes a lane; as each ages past the hour it leaves the window and the lane comes back.
    let walls = share.walls_at.iter()
        .filter(|t| now - **t <= HOUR)
        .count() as i64;
    Some((lanes - walls).max(0))
}

/// Whether `p`'s pane-host `fold` is a fresh reading of the SAME account/weekly meter as `weekly_meter`:
/// - `fold.readings_at >= read` (not older than the agy meter's sample),
/// - its reset time (when present on `fold.next_reset.at` or `p.reset_h`) agrees with `weekly_meter.reset`
///   within `evenpace.reset_tolerance_s` plus elapsed rolling time `(readings_at - read)`, and
/// - its remaining level (`fold.room.pct`, else `p.remaining_pct`) agrees with `weekly_meter.left`
///   (never jumping up to another account's room or diverging past plausible ongoing burn).
fn fold_matches_weekly_meter(p: &Pool, remaining: f64, reset: f64, read: f64, now: f64) -> bool {
    let Some(fold) = p.room.get("fold") else { return false };
    let Some(readings_at) = num(&fold["readings_at"]) else { return false };
    if readings_at < read {
        return false;
    }
    let dt_s = (readings_at - read).max(0.0);
    let reset_tol = crate::publisher::RESET_TOLERANCE_S.max(60.0) + dt_s;
    let fold_reset = fold
        .get("next_reset")
        .and_then(|r| num(&r["at"]))
        .or_else(|| p.reset_h.map(|h| now + h * HOUR));
    if let Some(fr) = fold_reset {
        if (fr - reset).abs() > reset_tol {
            return false;
        }
    }
    let fold_left = fold
        .get("room")
        .and_then(|r| num(&r["pct"]))
        .or(p.remaining_pct);
    let Some(fl) = fold_left else { return false };
    let step_pct = (crate::agymeter::AGY_SAME_ACCOUNT_FRACTION * 100.0).clamp(2.0, 5.0);
    let max_drop_pct = step_pct + 15.0 * (dt_s / HOUR);
    fl <= remaining + step_pct && fl >= remaining - max_drop_pct
}

/// The account meters remain separate for ownership and walls. For planning, replace a complete
/// set of distinct logins in one weekly bucket with ONE input, before ranking or seat attribution.
/// Never mix a pane's old burn with a meter window, or add a missing reading as zero.
pub(crate) fn weekly_budget(rooms: &[&Pool], _s: &Settings, now: f64) -> Option<Pool> {
    if rooms.len() < 2 { return None; }
    let group = rooms[0].room.get("quota_group")?.as_str()?.trim();
    if group.is_empty() { return None; }
    let week_h = crate::agymeter::WEEK_MIN / 60.0;
    let window = MAIN_PACE_WINDOW_S;
    let long = 86_400.0_f64;
    // The joint week's long pace, what a main seat's full stop rests on (`MainPace::stop`): every login's, or none.
    let mut day: Option<(&str, f64, f64)> = None;
    let mut day_read = 0;
    let mut sizes = BTreeMap::new();
    let mut rows = Vec::new();
    let mut members = BTreeSet::new();
    let (mut left, mut burn, mut even_used, mut at) = (0.0, 0.0, 0.0, now);
    let mut common = None;
    let mut logins: Vec<(&str, f64, f64, bool)> = Vec::new();
    let mut five_windows: Vec<Value> = Vec::new();
    let mut member_logins = Map::new();
    for p in rooms {
        let name = p.room.get("account")?.as_str()?;
        for d in p.room.get("login_digests").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            member_logins.insert(d.to_owned(), json!(name));
        }
        let meter = p.room.get("weekly_meter")?;
        if !p.quota_known || p.floor().is_some() || p.why.is_some() || p.homed
            || !p.room.get("quota_group")?.as_str()?.eq_ignore_ascii_case(group)
            || sizes.insert(name.to_owned(), 1.0).is_some() || !p.members.iter().all(|m| members.insert(m.clone())) {
            return None;
        }
        let remaining = num(&meter["left"])?;
        let reset = num(&meter["reset"]).filter(|t| *t > now)?;
        let read = num(&meter["at"])?;
        // The login's own quota meter (its pool's fold, the pace the board prints) when it read no earlier than the agy
        // meter's sample AND agrees with this account's weekly meter (reset & level): both meter the one weekly, and the
        // agy meter's net over the window steps by 1%, so a draw under about 1%/h reads 0 there. An older or
        // foreign-account pane reading is never this pace; the agy meter's own window is.
        let fresh = fold_matches_weekly_meter(p, remaining, reset, read, now);
        let pace = match pace_window(p, window).filter(|f| fresh && measured(f)) {
            Some(own) => own,
            None => meter["pace"].as_array()?.iter().find(|v| num(&v["seconds"]).is_some_and(|t| t >= window))?,
        };
        let long_pace = pace_window(p, long).filter(|f| fresh && measured(f)).or_else(|| {
            meter["pace"].as_array()?.iter().find(|v| num(&v["seconds"]).is_some_and(|t| t >= long)).filter(|v| measured(v))
        });
        if let Some((w, sec, rate)) = long_pace.and_then(|v| Some((v["window"].as_str()?, num(&v["seconds"])?, num(&v["pct_per_h"])?))) {
            if day.is_none_or(|d| d.1 == sec) {
                day = Some((w, sec, day.map_or(0.0, |d| d.2) + rate));
                day_read += 1;
            }
        }
        let key = (pace["window"].as_str()?, num(&pace["seconds"])?);
        if !measured(pace) || common.replace(key).is_some_and(|k| k != key) { return None; }
        burn += num(&pace["pct_per_h"])?;
        left += remaining;
        at = at.min(read);
        // An untouched login restates a rolling full week at every read. Count its room now, not a second allocation on a
        // date the meter has never committed to. Judged at the READ: by now every live sample is minutes old, and its
        // reset that much nearer than a week.
        let dated = remaining < 100.0 || reset - read < week_h * HOUR;
        if dated { even_used += 100.0 * (1.0 - ((reset - now) / (week_h * HOUR)).min(1.0)); }
        if let Some(five) = p.room.get("five_hour").and_then(num).filter(|f| (0.0..=1.0).contains(f)) {
            let five_reset = p.room.get("five_resets_at").and_then(num).filter(|t| *t > now);
            five_windows.push(json!({
                "account": name,
                "left_pct": (five * 1000.0).round() / 10.0,
                "reset_at": five_reset,
                "weekly_left_pct": remaining,
            }));
        }
        logins.push((name, remaining, reset, dated));
    }
    let (word, seconds) = common?;
    // With every login untouched, the nearest of those weeks is the horizon: each lasts at least that long.
    let soonest = |dated: bool| logins.iter().filter(|l| l.3 == dated).min_by(|a, b| a.2.total_cmp(&b.2)).map(|l| (l.2, l.0));
    let (reset, who) = soonest(true).or_else(|| soonest(false))?;
    for (name, remaining, refill, dated) in &logins {
        let on = (*dated || *name == who).then_some(*refill);
        let bucket = crate::publisher::kernel::window(&json!("weekly"), Some(100.0 - remaining), on, None, None);
        rows.push((json!({"key":name, "label":name}), bucket));
    }
    let walk = crate::publisher::kernel::forecast(&rows, &sizes, Some(burn), now, week_h, 0.0, 0.0, None, None, &[], &[]);
    let mut pool = crate::pools::from_room(&json!({
        "name": format!("{group} weekly"), "family": "antigravity", "scope": "shared", "members": members,
        "quota_group": group, "source": "weekly account meters", "window_min": crate::agymeter::WEEK_MIN,
        "left_pct": left, "capacity_pct": 100.0 * rows.len() as f64, "reset_at": reset, "age_s": now - at,
        "burn_pct_h": burn, "fold": {"pace": [{"window": word, "seconds": seconds, "pct_per_h": burn, "floor": false}]}
    }), now)?;
    pool.burn_window = Some(word.to_owned());
    if let Some((w, sec, rate)) = day.filter(|d| day_read == rooms.len() && d.1 > seconds) {
        if let Some(paces) = pool.room.get_mut("fold").and_then(|f| f["pace"].as_array_mut()) {
            paces.push(json!({"window": w, "seconds": sec, "pct_per_h": rate, "floor": false}));
        }
    }
    pool.room.insert("weekly_even_used".into(), json!(even_used));
    pool.room.insert("refills_first".into(), json!(who));
    // Its dry point counts to the next refill only (below): a burn with none before it is no overspend either.
    pool.room.insert("dry_to_next_refill".into(), json!(true));
    // Each login is a member of one week's size, keyed by its name; a promise naming its login joins it by digest
    // (member_logins, as the publisher's pools carry it), and the walk's own refills are each member's dated refill.
    let names: Vec<&str> = logins.iter().map(|l| l.0).collect();
    pool.room.insert("unit_basis".into(), json!({"window_h": week_h, "sizes": names.iter().map(|n| json!([n, 1.0])).collect::<Vec<_>>(),
                                                 "measured": names, "estimated": []}));
    pool.room.insert("member_logins".into(), Value::Object(member_logins));
    if !five_windows.is_empty() {
        pool.room.insert("five_hour_windows".into(), Value::Array(five_windows));
    }
    pool.room.insert("reset_walk".into(), walk.clone());
    let short_wall = MODE_SHORT_WALL_H * HOUR;
    pool.forecast = crate::pools::Forecast {
        known: true, through: Some(num(&walk["through"])?),
        dry_at: num(&walk["dry_at"]).filter(|dry| *dry < reset && reset - *dry > short_wall),
        break_even: Some(num(&walk["break_even_pct_per_h"])?), ..Default::default()
    };
    Some(pool)
}

/// Drawable accounts' five-hour windows preserved on a joint weekly pool (`weekly_budget`), for `Mode::why`.
fn five_hour_note(room: &Map<String, Value>, now: f64) -> Option<String> {
    let parts: Vec<String> = room.get("five_hour_windows")?.as_array()?.iter().filter_map(|w| {
        if num(&w["weekly_left_pct"]).is_none_or(|l| l <= 0.0) {
            return None;
        }
        let acct = w["account"].as_str()?;
        let left = num(&w["left_pct"])?;
        match num(&w["reset_at"]).filter(|t| *t > now) {
            Some(at) => Some(format!("{acct} {}% left (resets in {})", pct0(left), hours((at - now) / HOUR))),
            None => Some(format!("{acct} {}% left", pct0(left))),
        }
    }).collect();
    (!parts.is_empty()).then(|| format!("5h {}", parts.join(", ")))
}

/// The next refill of any account of `p`'s family that refills something: `p`'s own reset, or a sibling account pool's
/// (`sibling_accounts`' siblings: the same quota group, another account), whichever comes first: (at, whose).
fn next_refill(p: &Pool, rooms: &[&Pool], now: f64) -> Option<(f64, String)> {
    let account = |q: &Pool| q.room.get("account").and_then(Value::as_str).map(str::to_owned);
    let group = |q: &Pool| q.room.get("quota_group").and_then(Value::as_str).map(str::to_lowercase);
    let refills = |q: &Pool| q.remaining_pct.is_none_or(|l| l < q.capacity_pct.unwrap_or(100.0));
    let at = |q: &Pool| q.reset_h.or(q.pace_reset_h).filter(|h| *h > 0.0 && h.is_finite()).map(|h| now + h * HOUR);
    let mine = account(p);
    if let Some(who) = p.room.get("refills_first").and_then(Value::as_str) {
        return Some((at(p)?, who.to_owned()));
    }
    let own = at(p).filter(|_| refills(p)).map(|t| (t, mine.clone().unwrap_or_else(|| p.name.clone())));
    let siblings = rooms.iter().filter(|q| q.name != p.name && mine.is_some() && group(q).is_some() && group(q) == group(p))
        .filter_map(|q| Some((at(q).filter(|_| refills(q))?, account(q).filter(|a| Some(a) != mine.as_ref())?)));
    own.into_iter().chain(siblings).min_by(|a, b| a.0.total_cmp(&b.0))
}

/// What the pool's dated reset walk strands at its soonest refill (publisher/kernel.rs `forecast`: each account's
/// `strand_pct`, the room it still holds when it resets, at the walk's measured pace): (points of the pool, when, whose).
/// None when the walk dated no refill or ran with no measured pace.
pub fn soonest_waste(p: &Pool) -> Option<(f64, f64, String)> {
    let walk = p.room.get("reset_walk")?;
    walk["accounts"].as_array()?.iter()
        .filter_map(|a| Some((num(&a["reset_at"])?, num(&a["strand_pct"])? * num(&a["size"]).unwrap_or(1.0), a["label"].as_str()?.to_owned())))
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(at, pct, who)| (pct, at, who))
}

/// The weekly room of `q`'s accounts that only their 5-hour limit holds shut: not drawable now, so not in the
/// pool's room, and not used either. Read where the pool's room is its fold's (every sized account read), so both
/// are one sum.
fn shut_for_hours(q: &Pool) -> f64 {
    let Some(fold) = q.room.get("fold").filter(|f| f["room"]["unread"].as_array().is_none_or(Vec::is_empty)) else { return 0.0 };
    fold["accounts"].as_array().into_iter().flatten()
        .filter(|a| !crate::publisher::fold::drawable(a) && a["unsized"] != true && a["excluded"].is_null()
            && a["meters"].as_array().into_iter().flatten().any(|m| m["kind"] == "5h" && num(&m["used_pct"]).is_some_and(|u| u >= 100.0)))
        .map(|a| num(&a["size"]).unwrap_or(1.0) * num(&a["left_pct"]).unwrap_or(0.0))
        .sum()
}

/// Cumulative actual use vs cumulative even-pace use across `p` and its distinct sibling account pools in `rooms`: returns `(Some(used_pct), Some(even_used_pct))`, or `(None, None)` when `p`'s own level or reset instant did not read.
fn cumulative_even_pace(p: &Pool, rooms: &[&Pool]) -> (Option<f64>, Option<f64>) {
    let account = |q: &Pool| q.room.get("account").and_then(Value::as_str).map(str::to_owned);
    let group = |q: &Pool| q.room.get("quota_group").and_then(Value::as_str).map(str::to_lowercase);
    let one = |q: &Pool| -> Option<(f64, f64)> {
        if !q.quota_known || q.why.is_some() {
            return None;
        }
        let left = q.remaining_pct?;
        let reset_h = q.reset_h.or(q.pace_reset_h).filter(|h| h.is_finite() && *h >= 0.0)?;
        let cap = q.capacity_pct.filter(|c| c.is_finite() && *c > 0.0).unwrap_or(100.0);
        let win_h = q.room.get("window_min").and_then(num).filter(|m| *m > 0.0).map(|m| m / 60.0).unwrap_or(168.0);
        let used = (cap - left - shut_for_hours(q)).max(0.0);
        let even_used = q.room.get("weekly_even_used").and_then(num).unwrap_or_else(|| cap * (1.0 - (reset_h.min(win_h) / win_h)));
        Some((used, even_used))
    };
    let Some((mut used, mut even_used)) = one(p) else {
        return (None, None);
    };
    let (mine, quota) = (account(p), group(p));
    if let (Some(mine), Some(quota)) = (mine, quota) {
        let mut seen_accounts = BTreeSet::new();
        seen_accounts.insert(mine);
        for m in &p.members {
            seen_accounts.insert(m.clone());
        }
        for q in rooms.iter().filter(|q| q.name != p.name && group(q).as_deref() == Some(quota.as_str())) {
            let Some(acct) = account(q) else { continue };
            if seen_accounts.contains(&acct) || q.members.iter().any(|m| seen_accounts.contains(m)) {
                continue;
            }
            if let Some((u, e)) = one(q) {
                used += u;
                even_used += e;
                seen_accounts.insert(acct);
                for m in &q.members {
                    seen_accounts.insert(m.clone());
                }
            }
        }
    }
    (Some(used), Some(even_used))
}

/// One family's mode, as the spawn line and the board read it.
#[derive(Clone, Debug, PartialEq)]
pub struct Mode {
    pub family: String,
    pub pool: String,
    /// Account meters that share one overspend judgement, including an unread week.
    pub weekly_group: Option<String>,
    pub unspent: Vec<String>,
    pub mode: String,
    pub why: String,
    pub auto: bool,
    pub lanes: Option<i64>,
    pub lanes_why: String,
    pub used: Option<i64>,
    pub members: Vec<String>,
    pub project: Option<String>,
    pub not_projects: Vec<String>,
    pub held: bool,
    pub pending: Option<String>,
    /// When the mode began (the ledger's `since`, else now) and when it was judged.
    pub since: f64,
    pub at: f64,
    /// The binding pool's room as read, the promised resets and aged base-load draw the conditions judged beside it.
    pub read_pct: Option<f64>,
    pub promised_pct: f64,
    pub promised_notes: Vec<String>,
    /// Every debit the conditions judged the pool under (the base load's aged draw, a usage multiplier's planned drop), and
    /// what each was (`Seen::drawn_why`).
    pub aged_drawn_pct: f64,
    pub aged_drawn_why: Option<String>,
    pub events: Vec<(String, String)>,
    pub applied: Map<String, Value>,
    /// Snapshot of the binding pool's sensor state (`sense_state`).
    pub state: Value,
    pub lead_model: Option<String>,
    pub until: Option<f64>,
    pub pools: Vec<String>,
    pub states: Map<String, Value>,
    pub basis: String,
    pub pace: Option<f64>,
    pub window_lanes: Option<i64>,
    pub per_lane: Option<f64>,
    /// A free meter's measured share of the last hour ([`free_meter_share`]): what a free limit really gives, in minutes of
    /// work, beside the place count. None on a paid pool, or when the wall record did not read.
    pub free_share: Option<FreeShare>,
    pub reading: Option<f64>,
    pub source: Option<String>,
    pub read_at: Option<f64>,
    pub burn_pct_h: Option<f64>,
    pub capacity_pct: Option<f64>,
    pub dry_at: Option<f64>,
    pub dry_known: bool,
    pub reset_at: Option<f64>,
    pub by_pool: BTreeMap<String, PoolView>,
    /// The family roster's seats whose own record names no family, so no meter of a several-pool family is proven theirs:
    /// listed as UNKNOWN on their own line ([`Mode::pool_lines`]), never on a meter and never bound by the binding pool's
    /// verdict. Empty whenever `by_pool` is.
    pub unproven: Vec<String>,
    /// Each judged pool's main-seat pace (`MainPace`): what the switch pass rests a lone main seat on.
    pub paces: Vec<MainPace>,
    /// Set on the row one seat reads (`seat_mode_row`): the pool view it was taken from, so the family's split clause never
    /// speaks for a pool's own view.
    pub pool_view: Option<String>,
    /// When the reading first said `pending` (the dwell's clock, capacity.mode_min_dwell_s), and when `lanes` last moved
    /// (the lane step's clock, `LANE_STEP_MAX`): both ride the ledger row, so a restart and every reader hold the
    /// same clocks.
    pub pending_since: Option<f64>,
    pub lanes_since: Option<f64>,
    /// Which way the readings ask the lanes to move (1 up, -1 down) and since when: a step waits for a second reading at
    /// least a dwell after the first one asking the same way. On the ledger row like the two clocks above.
    pub lanes_asking: Option<i64>,
    pub lanes_asking_since: Option<f64>,
    /// What the binding pool's dated walk strands at its soonest refill: (points of the pool, when, whose refill). The
    /// other end from `dry_at`: a pool paced too slow wastes this at that refill, as one paced too fast walls; near that
    /// refill it lifts the lanes toward spending it (`refill_waste`).
    pub waste: Option<(f64, f64, String)>,
    /// What the pool's accounts lost held against what we ran on them (`crate::looptest`); None with the setting off.
    pub loop_test: Option<crate::looptest::LoopTest>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct PoolView {
    pub pool: String,
    pub mode: String,
    pub why: String,
    pub lanes: Option<i64>,
    pub lanes_why: String,
    pub window_lanes: Option<i64>,
    /// Evidence for the board's ceiling, independent of any family budget overriding `lanes`.
    pub window_basis: String,
    pub read_at: Option<f64>,
    /// The seats proven to draw this pool alone.
    pub seats: Vec<String>,
    pub binds: Vec<String>,
    /// The pool's `capacity.pool_accounts` account, None when unnamed.
    pub account: Option<String>,
    /// The meter this pool is on an account split by model (`free` or `paid`, the meter catalog's pool word), None
    /// when the pool names none: the family line's `meters:` clause says it in place of the pool's name.
    pub meter: Option<String>,
    pub read_pct: Option<f64>,
    pub burn_pct_h: Option<f64>,
    pub capacity_pct: Option<f64>,
    pub dry_at: Option<f64>,
    pub dry_known: bool,
    pub reset_at: Option<f64>,
}

impl PoolView {
    fn to_json(&self) -> Value {
        json!({"pool": self.pool, "mode": self.mode, "why": self.why, "lanes": self.lanes, "lanes_why": self.lanes_why,
               "window_lanes": self.window_lanes, "seats": self.seats, "binds": self.binds, "account": self.account, "meter": self.meter,
               "read_pct": self.read_pct, "burn_pct_h": self.burn_pct_h, "capacity_pct": self.capacity_pct,
               "dry_at": self.dry_at, "dry_known": self.dry_known, "reset_at": self.reset_at})
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct MainPace {
    pub pool: String,
    /// The pool's account (`pool_account`), None when unnamed.
    pub account: Option<String>,
    /// All configured account names grouped into this login pool (e.g. `["acct1", "acct2"]` when deduped).
    pub members: Vec<String>,
    /// The pool's own mode as judged on its own reading.
    pub mode: String,
    /// The working seats proven to draw this pool, and the working seats whose draw cannot be told (UNKNOWN).
    pub seats: Vec<String>,
    pub unknown: Vec<String>,
    /// The pool's burn over its shortest measured fold pace window of at least `MAIN_PACE_WINDOW_S`: (window, %/h, s).
    pub burn: Option<(String, f64, f64)>,
    /// The pool's pace over the long window (its shortest measured fold pace of at least `pace.main_stop_window_s`), the only
    /// figure a full stop rests on: (window, %/h, s). None when not measured or only a floor.
    pub day: Option<(String, f64, f64)>,
    /// The room drawable now (its own and its sibling accounts' immediate room, plus credit).
    pub room_pct: Option<f64>,
    /// Cumulative use across the pool and its distinct sibling logins at `now` (one login counted once).
    pub used_pct: Option<f64>,
    /// Cumulative even-pace use expected at `now` across the same distinct logins (`sum(cap * (1 - reset_h / window_h))`).
    pub even_used_pct: Option<f64>,
    /// The next refill of any account of the family: (at, whose).
    pub refill: Option<(f64, String)>,
    /// Why the burn or the refill did not read.
    pub why: Option<String>,
    /// The child lanes each proven seat runs now (its slots memo), where the count read. The pace cuts from a seat's
    /// authorized lanes; this stands in for a seat with no cap, and proves when a cut would lower nothing (`verdict`).
    pub running: BTreeMap<String, i64>,
    /// Whether the pool's own forecast read (a future horizon): a pool whose forecast is unread has no SIP to read, so the
    /// measured pace decides alone (a meter-read account's pool, crate::agymeter).
    pub forecast_known: bool,
    /// Each working seat's share of the pool's draw, as the switch pass read it from its family's per-seat record
    /// (crate::autoswitch::pace `draw_shares`); empty, or naming not every seat of `seats`, splits the burn evenly (`split`).
    pub shares: BTreeMap<String, f64>,
    /// The seats of this pool the pace itself put to rest, and those back from such a rest for less than the burn's window,
    /// as the switch pass reads them (crate::autoswitch::pace `paced_rests`): they share the target with the working seats.
    /// A seat down for another reason (a wall, a person's rest, gone) is never here.
    pub paced: BTreeMap<String, PacedRest>,
}

/// A pace rest as the switch pass recorded it.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PacedRest {
    /// The seat's own burn it was rested for, %/h.
    pub burn: f64,
    /// When the rest began, and when it ends or ended.
    pub at: f64,
    pub until: f64,
}

/// What `MainPace::verdict` says of one seat.
#[derive(Clone, Debug, PartialEq)]
pub enum Verdict {
    /// Rest the seat until `until` (epoch), saying why with the numbers.
    Rest { until: f64, why: String },
    /// Cut the seat's child lanes to `lanes` and let it work: the burn is past the pace, but it reaches the refill at the
    /// floor lanes, or the pool's long window bears no full stop out (`MainPace::stop`), so a rest is not owed (see
    /// `MainPace::verdict`).
    Trim { lanes: i64, why: String },
    /// The seat may work on, and why.
    Within(String),
    /// Nothing is proven: no rest is written and none is lifted on it.
    Unknown(String),
}

/// A seat's standing owner burst word (`pace.main_burst` `seat=burst:until=YYYYMMDDTHHMMZ[:because=WORDS]`): (until,
/// because) while it stands; a malformed or past word allows nothing.
pub fn main_burst(seat: &str, s: &Settings, now: f64) -> Option<(f64, Option<String>)> {
    s.words("pace.main_burst").iter().find_map(|word| {
        let (head, rest) = word.split_once('=')?;
        let mut parts = rest.split(':');
        if head.trim() != seat || !parts.next().unwrap_or_default().trim().eq_ignore_ascii_case("burst") {
            return None;
        }
        let clauses: BTreeMap<&str, &str> = parts.filter_map(|p| p.split_once('=')).collect();
        let until = clauses.get("until").and_then(|u| minute_epoch(u)).filter(|u| *u > now)?;
        Some((until, clauses.get("because").map(|b| b.replace('_', " ")).filter(|b| !b.is_empty())))
    })
}

impl MainPace {
    /// The pace that reaches the next refill: the room drawable now spread over the hours to it, or None.
    pub fn target(&self, now: f64) -> Option<f64> {
        let (room, (at, _)) = (self.room_pct?, self.refill.as_ref()?);
        (*at > now).then(|| room.max(0.0) / ((at - now) / HOUR))
    }

    /// Each sharer's draw of the pool's burn `b` (every working seat, and every seat of `paced`, whose burn before its rest
    /// is in the same window): `b` times its share (`shares`, scaled to sum to one) when every working seat's share reads and
    /// they sum above zero, else `b` split evenly, a paced seat for the part of the window it did not sleep; and how it was
    /// split.
    fn draws(&self, b: f64, now: f64) -> (Vec<(&str, f64)>, &'static str) {
        let resting = self.paced.keys().filter(|x| !self.seats.contains(x));
        let names: Vec<&str> = self.seats.iter().chain(resting).map(String::as_str).collect();
        let awake: Vec<f64> = names.iter().map(|x| self.awake(x, now)).collect();
        let read: Option<Vec<f64>> = names.iter().zip(&awake).map(|(x, awake)| match self.shares.get(*x) {
            _ if *awake <= 0.0 => Some(0.0),
            Some(v) => Some(*v).filter(|v| v.is_finite() && *v >= 0.0),
            None => self.paced.contains_key(*x).then_some(0.0),
        }).collect();
        let (weights, how) = match read.filter(|w| !self.shares.is_empty() && w.iter().sum::<f64>() > 0.0) {
            Some(w) => (w, "by each seat's own measured draw"),
            None if awake.iter().sum::<f64>() > 0.0 => (awake, "evenly, no per-seat draw read for every seat"),
            None => (vec![1.0; names.len()], "evenly, no per-seat draw read for every seat"),
        };
        let total: f64 = weights.iter().sum();
        (names.into_iter().zip(weights.into_iter().map(|w| w / total * b)).collect(), how)
    }

    /// The part of the burn's window a seat was not in its pace rest (1 with no pace rest in it).
    fn awake(&self, seat: &str, now: f64) -> f64 {
        let (Some(r), Some((_, _, w))) = (self.paced.get(seat), &self.burn) else { return 1.0 };
        let slept = r.until.min(now) - r.at.max(now - w);
        if *w > 0.0 { 1.0 - (slept / w).clamp(0.0, 1.0) } else { 1.0 }
    }

    /// What another sharer will ask of the target: a working seat what it draws (`drawn`); a seat back from its pace rest at
    /// least the burn it was rested for; one still resting that burn over the part of the time to the refill it will be
    /// awake, so a seat that rests to the refill asks nothing and leaves its part to the others.
    fn asks(&self, seat: &str, drawn: f64, now: f64) -> f64 {
        match (self.paced.get(seat), &self.refill) {
            (None, _) => drawn,
            (Some(r), Some((at, _))) if r.until > now && *at > now => r.burn * ((at - r.until) / (at - now)).clamp(0.0, 1.0),
            (Some(r), _) => r.burn.max(drawn),
        }
    }

    /// The part of the `target` pace offered to `seat`, which draws `own`, max-min fair among the pool's sharers (`draws`), and
    /// how many they are with it: in rising order of what each asks (`asks`), each is offered the target left over the sharers
    /// left; one asking less than its offer keeps only what it asks and leaves the rest to the heavier ones.
    fn offer(&self, seat: &str, own: f64, target: f64, b: f64, now: f64) -> (f64, usize) {
        let mut asks: Vec<(&str, f64)> = self.draws(b, now).0.into_iter().filter(|(x, _)| *x != seat)
            .map(|(x, d)| (x, self.asks(x, d, now))).chain([(seat, own)]).collect();
        asks.sort_by(|x, y| x.1.total_cmp(&y.1).then(x.0.cmp(y.0)));
        let (n, mut left) = (asks.len(), target);
        for (i, (name, d)) in asks.into_iter().enumerate() {
            let fair = left / (n - i) as f64;
            if name == seat {
                return (fair, n);
            }
            left -= d.min(fair);
        }
        (target, n)
    }

    /// The seat's part of the pool's burn `b` and of the `target` pace, and the words saying how. A seat alone on the pool
    /// (or one no longer among its seats) has the whole of both. Several sharers split the target max-min fair (`offer`). So a
    /// light seat is never braked for a heavy one's burn, and what it leaves unspent goes to the seats that would spend it,
    /// never stranded at the refill. A seat resting for pace keeps its part: its silence pays back what it overspent, and is
    /// not room for the seats still working.
    fn split(&self, seat: &str, b: f64, target: f64, now: f64) -> (f64, f64, String) {
        let (draws, how) = self.draws(b, now);
        let Some(d) = draws.iter().find(|(x, _)| *x == seat).map(|(_, d)| *d).filter(|_| draws.len() > 1 && self.seats.iter().any(|x| x == seat)) else {
            return (b, target, String::new());
        };
        let (fair, n) = self.offer(seat, d, target, b, now);
        let resting = match self.paced.iter().filter(|(x, r)| *x != seat && r.until > now).count() {
            0 => String::new(),
            k => format!(", {k} of them resting for pace"),
        };
        (d, fair, format!(" share (of the pool's {target:.2}%/h, split max-min fair over {n} seats drawing {b:.2}%/h{resting}, \
split {how})"))
    }

    /// The seat's part of the pool's burn as `split` reads it now, None when the burn did not read.
    pub fn seat_burn(&self, seat: &str, now: f64) -> Option<f64> {
        let (_, b, _) = self.burn.as_ref()?;
        Some(self.draws(*b, now).0.into_iter().find(|(x, _)| *x == seat).map_or(*b, |(_, d)| d))
    }

    /// The part of the target pace a seat resting on the burn `own` is offered now (`offer`), judged as if it returned; with
    /// the pool's burn unread, an even part of the sharers with it.
    fn seat_target(&self, seat: &str, own: f64, now: f64) -> Option<f64> {
        let target = self.target(now)?;
        Some(match &self.burn {
            Some((_, b, _)) => self.offer(seat, own, target, *b, now).0,
            None => target / (self.draws(0.0, now).0.iter().filter(|(x, _)| *x != seat).count() + 1) as f64,
        })
    }

    /// The rest the burn `b` over `window_s` is owed against `target`: the hours it takes the overspend at the target pace
    /// to pay back, within `MAIN_MIN_REST_S`..`pace.main_max_rest_s`, never past the refill.
    fn rest_s(&self, b: f64, window_s: f64, target: f64, _s: &Settings, now: f64) -> f64 {
        let (low, high) = (MAIN_MIN_REST_S, 10_800.0);
        let owed = if target > 0.0 { (b - target).max(0.0) * window_s / target } else { high };
        let to_refill = self.refill.as_ref().map_or(f64::INFINITY, |(at, _)| at - now);
        owed.clamp(low.min(high), high).min(to_refill.max(0.0))
    }

    fn stop(&self, _s: &Settings, now: f64) -> Result<(), String> {
        if LOUD.contains(&self.mode.as_str()) {
            return Ok(());
        }
        let ratio = 1.5_f64;
        let hours_long = 86_400.0 / HOUR;
        let (Some((window, d, _)), Some(target)) = (&self.day, self.target(now)) else {
            return Err(format!("{}'s pace over {} is not measured, or is only a floor", self.pool, hours(hours_long)));
        };
        if *d > target * ratio {
            return Ok(());
        }
        Err(format!("{}'s own pace over {window} is {d:.2}%/h, not past {ratio}x the {target:.2}%/h that reaches the refill", self.pool))
    }

    /// The verdict for `seat` at `now`: see the type's doc. `authorized` is the seat's lanes as authorized with no pace
    /// cut applied (its own word or its share, read unbound by the caller), or None when they did not read. Past
    /// `MAIN_OVER_RATIO` times the target, the first answer is a lane cut, not a rest: the burn `b` was drawn at about
    /// the authorized width `W`, so the lanes that draw the `target` rate are `floor(W * target / b)`. A cut of at
    /// least the floor `F` (`SEAT_FLOOR_LANES`) is the answer (`Trim`); the seat is rested (`rest_s`) when even the
    /// floor walls before the refill, the cut being under `F`, or when the child lanes it runs (`running`) are already
    /// at or under the cut, so the cut lowers nothing: its burn is its main session's. Judged from `W` and never from
    /// the cut in force, so the same burn judged twice cuts to the same count. The assumption: the seat ran about `W`
    /// lanes in the window (a seat running fewer is cut less than its burn asks, and judged again after the window).
    /// Lanes that did not read prove nothing: UNKNOWN, never a rest. A seat that shares its pool with other working
    /// seats is judged the same way on its part of the burn and of the target (`split`). A switch that is off, an owner
    /// burst word, another mode, or a reading that does not prove the burn or the refill never rests it.
    pub fn verdict(&self, seat: &str, s: &Settings, now: f64, authorized: Option<i64>) -> Verdict {
        if !s.flag("pace.main_rest_enabled") {
            return Verdict::Within("main-seat pacing is off (pace.main_rest_enabled)".into());
        }
        if let Some((until, because)) = main_burst(seat, s, now) {
            return Verdict::Within(format!("the owner allows {seat} a burst until {} (pace.main_burst{})", stamp(until),
                                           because.map_or_else(String::new, |b| format!(": {b}"))));
        }
        if self.mode != "SIP" && self.forecast_known {
            return Verdict::Within(format!("{} reads {}, not SIP", self.pool, self.mode));
        }
        if !self.unknown.is_empty() {
            return Verdict::Unknown(format!("working seats whose pool cannot be told ({}): whose burn it is is UNKNOWN", self.unknown.join(", ")));
        }
        match self.seats.as_slice() {
            [one] if one == seat => {}
            [] => return Verdict::Unknown(format!("no working seat is proven to draw {}", self.pool)),
            many if many.iter().any(|x| x == seat) => {}
            _ => return Verdict::Unknown(format!("{seat} is not proven to draw {}", self.pool)),
        }
        let why = self.why.clone().unwrap_or_else(|| "no reading".into());
        let Some((window, b, window_s)) = self.burn.clone() else { return Verdict::Unknown(format!("its burn did not read ({why})")) };
        let (Some(used), Some(even_used)) = (self.used_pct, self.even_used_pct) else {
            return Verdict::Unknown(format!("cumulative even-pace position did not read ({why})"));
        };
        if used <= even_used {
            return Verdict::Within(format!(
                "{seat} is behind the even-pace line on {} ({used:.1}% used vs {even_used:.1}% elapsed): no pace rest despite {window} burn ({b:.2}%/h)",
                self.pool
            ));
        }
        let (Some(target), Some((at, who))) = (self.target(now), self.refill.as_ref()) else {
            return Verdict::Unknown(format!("the next refill or the room did not read ({why})"));
        };
        let (b, target, split) = self.split(seat, b, target, now);
        let ratio = MAIN_OVER_RATIO;
        let room = self.room_pct.unwrap_or_default();
        let reach = format!("{target:.2}%/h{split} reaches {who}'s refill at {} (in {}) from {}% left", stamp(*at), hours((at - now) / HOUR), pct0(room));
        if b <= target * ratio {
            return Verdict::Within(format!("{seat} burns {b:.2}%/h over {window} on {}: within {ratio}x the {reach}", self.pool));
        }
        let Some(lanes) = authorized else {
            return Verdict::Unknown(format!("{seat} burns {b:.2}%/h, past {ratio}x the {reach}, but its authorized lanes did not read: no cut and no rest"));
        };
        let floor = crate::ceilings::seat_floor_lanes(s);
        let cut = (lanes as f64 * target / b).floor() as i64;
        let idle = self.running.get(seat).copied().filter(|r| cut >= floor && *r <= cut.min(lanes));
        if cut >= floor && idle.is_none() {
            let cut = cut.min(lanes);
            return Verdict::Trim { lanes: cut, why: format!(
                "main seat {seat} burns {b:.2}%/h over {window} on {} at {lanes} authorized lanes, past {ratio}x the {reach}: its lanes are cut to {cut} \
(the {target:.2}%/h target over the burn, at the {floor}-lane floor or above)", self.pool) };
        }
        if let Err(held) = self.stop(s, now) {
            let n = floor.min(lanes);
            return Verdict::Trim { lanes: n, why: format!(
                "main seat {seat} burns {b:.2}%/h over {window} on {} at {lanes} authorized lanes, past {ratio}x the {reach}, but {held}: \
no full stop, it works on, steadily, with {n} place{} (pace.main_stop_window_s, pace.main_stop_ratio)",
                self.pool, if n == 1 { "" } else { "s" }) };
        }
        let until = now + self.rest_s(b, window_s, target, s, now);
        let mode = if self.mode == "SIP" { "in SIP".to_owned() } else { format!("(its forecast unread, mode {})", self.mode) };
        let main = idle.map_or_else(String::new, |r| format!(", and the {r} child lane{} it runs {} at or under a cut to {}, so a cut lowers \
nothing: the burn is its main session's", if r == 1 { "" } else { "s" }, if r == 1 { "is" } else { "are" }, cut.min(lanes)));
        Verdict::Rest { until, why: format!("main seat {seat} burns {b:.2}%/h over {window} on {} {mode}, past {ratio}x the {reach}{main}: \
until {} it has no lanes and answers asks only: a row put to it that names a commit or asks a question is typed into its pane within minutes (the owner lifts it per seat with pace.main_burst)", self.pool, stamp(until)) }
    }

    /// Why a standing pace rest or lane cut ends whatever the burn: an owner burst word, the switch turned off, or the pool
    /// now behind its even-pace line.
    pub fn released(&self, seat: &str, s: &Settings, now: f64) -> Option<String> {
        if let Some((until, _)) = main_burst(seat, s, now) {
            return Some(format!("the owner allows {seat} a burst until {} (pace.main_burst)", stamp(until)));
        }
        if !s.flag("pace.main_rest_enabled") {
            return Some("main-seat pacing is off (pace.main_rest_enabled)".into());
        }
        if let (Some(used), Some(even_used)) = (self.used_pct, self.even_used_pct) {
            if used <= even_used {
                return Some(format!("{} is now behind the even-pace line ({used:.1}% used vs {even_used:.1}% elapsed)", self.pool));
            }
        }
        None
    }

    /// Why a pace rest written at `at` on burn `b` over `window_s` may end now, or None: an owner burst word, a long window
    /// that bears no full stop out (`stop`, on a pass that read the pool's burn), or a target
    /// that moved (an account refilled, room arrived) so that the rest the same burn is owed has already run. A resting
    /// seat's own burn is never the reason (it reads zero while it rests).
    pub fn lift(&self, seat: &str, at: f64, b: f64, window_s: f64, s: &Settings, now: f64) -> Option<String> {
        if let Some(why) = self.released(seat, s, now) {
            return Some(why);
        }
        if self.burn.is_some() && self.unknown.is_empty() && self.target(now).is_some() {
            if let Err(held) = self.stop(s, now) {
                return Some(format!("no full stop is owed: {held}"));
            }
        }
        let target = self.seat_target(seat, b, now)?;
        let whole = self.target(now).filter(|w| *w > target).map_or_else(String::new, |w| format!(" (its part of the pool's {w:.2}%/h)"));
        let ratio = MAIN_OVER_RATIO;
        let owed = if b <= target * ratio { 0.0 } else { self.rest_s(b, window_s, target, s, now) };
        (at + owed <= now).then(|| format!("{target:.2}%/h{whole} now reaches {}'s refill: the {b:.2}%/h it burned is paid back",
                                           self.refill.as_ref().map_or("the next", |r| r.1.as_str())))
    }

    fn to_json(&self) -> Value {
        json!({"pool": self.pool, "account": self.account, "members": self.members, "mode": self.mode, "seats": self.seats, "unknown": self.unknown,
               "burn": self.burn.as_ref().map(|(w, b, sec)| json!({"window": w, "pct_per_h": b, "seconds": sec})),
               "day": self.day.as_ref().map(|(w, b, sec)| json!({"window": w, "pct_per_h": b, "seconds": sec})),
               "running": self.running, "room_pct": self.room_pct, "used_pct": self.used_pct, "even_used_pct": self.even_used_pct,
               "refill": self.refill.as_ref().map(|(at, who)| json!({"at": at, "who": who})),
               "why": self.why})
    }
}

pub fn seat_mode_row<'a>(row: &'a Mode, seat: Option<&str>) -> std::borrow::Cow<'a, Mode> {
    use std::borrow::Cow;
    let Some(seat) = seat.filter(|s| !s.is_empty()) else { return Cow::Borrowed(row) };
    for (name, view) in &row.by_pool {
        if view.seats.iter().any(|s| s == seat) {
            if *name == row.pool && view.mode == row.mode {
                return Cow::Borrowed(row);
            }
            return Cow::Owned(Mode {
                pool: name.clone(), mode: view.mode.clone(), lanes: view.lanes, lanes_why: view.lanes_why.clone(),
                read_pct: view.read_pct, burn_pct_h: view.burn_pct_h, capacity_pct: view.capacity_pct,
                dry_at: view.dry_at, dry_known: view.dry_known, reset_at: view.reset_at,
                pool_view: Some(name.clone()), held: false, pending: None,
                why: format!("{} (the pool this seat draws; the family's line: {} {} on {})", view.why, row.family, row.mode, row.pool),
                ..row.clone()
            });
        }
    }
    Cow::Borrowed(row)
}

impl Mode {
    pub fn line(&self) -> String {
        let lanes = self.lanes.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string());
        let stated = if self.lanes_why.is_empty() { String::new() } else { format!(" ({})", self.lanes_why) };
        let used = self.used.map_or_else(|| "?".to_owned(), |n| n.to_string());
        let last = self.events.last().map_or("none", |e| e.0.as_str());
        let mut room = String::new();
        if self.promised_pct != 0.0 || !self.promised_notes.is_empty() || self.aged_drawn_pct != 0.0 || self.aged_drawn_why.is_some() {
            let read = self.read_pct.map_or_else(|| "UNKNOWN".to_owned(), |r| format!("{}%", pct0(r)));
            let mut parts = vec![format!("{read} read")];
            if self.aged_drawn_pct != 0.0 || self.aged_drawn_why.is_some() {
                parts.push(format!("- {}", self.aged_drawn_why.as_deref().unwrap_or("None")));
            }
            parts.extend(self.promised_notes.iter().map(|n| format!("+ {n}")));
            let left = self.read_pct.map_or_else(|| "UNKNOWN".to_owned(),
                                                 |r| format!("{}%", pct0((r - self.aged_drawn_pct + self.promised_pct).max(0.0))));
            room = format!("  room {left} ({})", parts.join(" "));
        }
        let lead = self.lead_model.as_deref().map_or_else(String::new, |m| format!("  lead model {m}"));
        let free = self.free_share.as_ref().map_or_else(String::new, FreeShare::said);
        format!("  mode {:<10} {:<7} {} since {}{}  why: {}{room}{}  lanes {lanes}/{used}{stated}{lead}{free}  last: {last}{}",
                self.family, self.mode, if self.auto { "auto" } else { "override" }, stamp(self.since), self.meters_clause(),
                self.why, self.ends(), self.split_clause())
    }

    /// The family's meters side by side on its own line, when its pools are judged apart (`by_pool`): one account with
    /// two meters reads `meters: paid WALLED until <reset> | free MIDDLE 100% left`, never the walled one's verdict for
    /// the whole account. Each meter says its catalog pool word (`meter`), else its pool's name. '' for one pool.
    pub fn meters_clause(&self) -> String {
        if self.by_pool.len() < 2 {
            return String::new();
        }
        let said: Vec<String> = self.by_pool.values().map(|v| {
            let label = v.meter.as_deref().unwrap_or(&v.pool);
            let state = match (v.mode.as_str(), v.reset_at) {
                ("WALLED" | "EMPTY", Some(at)) => format!(" until {}", stamp(at)),
                _ => v.read_pct.map_or_else(|| " room UNKNOWN".to_owned(), |l| format!(" {}% left", pct0(l.max(0.0) + 0.0))),
            };
            format!("{label} {}{state}", v.mode)
        }).collect();
        format!("  meters: {}", said.join(" | "))
    }

    /// Every line the family prints: its own line, then one per meter of a several-pool family ([`Mode::pool_lines`]). The
    /// board and `fleet creds` both render this, so a meter shown on one shows on the other.
    pub fn lines(&self) -> Vec<String> {
        std::iter::once(self.line()).chain(self.pool_lines()).chain(self.loop_line()).collect()
    }

    /// The loop test's line where its verdict holds the family's size, or would: silent on a closed loop, and on a family
    /// with no size to hold.
    fn loop_line(&self) -> Option<String> {
        let t = self.loop_test.as_ref().filter(|t| t.verdict != "closed")?;
        (self.lanes.is_some() && self.mode != "UNKNOWN" && !LOUD.contains(&self.mode.as_str()))
            .then(|| format!("    loop {} {}", self.family, t.said()))
    }

    /// One line per meter of a several-pool family (`by_pool`), each with its own verdict, lanes and the seats proven to
    /// draw it: one account with two meters (Devin's paid week and its free limit) reads as two verdicts, never one fold.
    /// The seats whose record names no family (`unproven`) follow on one line of their own, UNKNOWN. Empty for one pool,
    /// the switch off, or an unread roster.
    pub fn pool_lines(&self) -> Vec<String> {
        if self.by_pool.len() < 2 {
            return Vec::new();
        }
        let mut out: Vec<String> = self.by_pool.values().map(|v| {
            let lanes = v.lanes.map_or_else(|| "UNKNOWN".to_owned(), |n| n.to_string());
            let seats = if v.seats.is_empty() { "none proven to draw it".to_owned() } else { v.seats.join(", ") };
            format!("    mode {} [{}] {}  why: {}  lanes {lanes}  seats: {seats}", self.family, v.pool, v.mode, v.why)
        }).collect();
        if !self.unproven.is_empty() {
            out.push(format!("    mode {} meter UNKNOWN for {}: no family on its record, so no meter is proven its own",
                             self.family, self.unproven.join(", ")));
        }
        out
    }

    /// Both ends of the pace, side by side, when the binding pool walks a dated refill: the wall (where its room runs dry
    /// at its pace) and the waste (what the soonest refill strands). '' when the walk strands nothing it can date.
    pub fn ends(&self) -> String {
        let Some((pct, at, who)) = &self.waste else { return String::new() };
        let wall = match (self.dry_known, self.dry_at) {
            (false, _) => "wall UNKNOWN".to_owned(),
            (true, Some(d)) if d > self.at => format!("wall: dry in {}", hours((d - self.at) / HOUR)),
            (true, _) => "wall: none before the walk's last refill".to_owned(),
        };
        format!("  ends: {wall}; waste: {}% at {who}'s refill in {}", pct0(*pct), hours(((at - self.at) / HOUR).max(0.0)))
    }

    pub fn split_clause(&self) -> String {
        if self.pool_view.is_some() {
            return String::new();
        }
        let Some(view) = self.by_pool.get(&self.pool) else { return String::new() };
        let others: BTreeSet<&str> = self.by_pool.iter().filter(|(n, _)| **n != self.pool)
            .flat_map(|(_, v)| v.seats.iter().map(String::as_str)).collect();
        if view.binds.is_empty() || others.is_empty() {
            return String::new();
        }
        let left = view.read_pct.map_or_else(|| "UNKNOWN".to_owned(), |l| format!("{}%", pct0(l)));
        let lanes = self.lanes.map_or_else(|| "lanes UNKNOWN".to_owned(), |n| format!("lanes {n}"));
        let (place, inner) = match &view.account {
            Some(a) => (format!("account {a}"), format!("{} {}", self.pool, self.mode)),
            None => (format!("pool {}", self.pool), self.mode.clone()),
        };
        format!("; the seats on {place} ({inner}, {left} left) only: {lanes} for {}", view.binds.join(", "))
    }

    pub fn to_json(&self) -> Value {
        let mut row = json!({"family": self.family, "pool": self.pool, "unspent": self.unspent, "mode": self.mode, "why": self.why,
               "auto": self.auto, "lanes": self.lanes, "lanes_why": self.lanes_why, "used": self.used,
               "members": self.members, "project": self.project, "not_projects": self.not_projects,
               "held": self.held.then_some(true), "pending_mode": self.pending, "since": self.since, "at": self.at,
               "read_pct": self.read_pct, "promised_pct": self.promised_pct, "promised_notes": self.promised_notes,
               "aged_drawn_pct": self.aged_drawn_pct, "aged_drawn_why": self.aged_drawn_why, "lead_model": self.lead_model,
               "events": self.events.iter().map(|(k, w)| json!({"kind": k, "why": w})).collect::<Vec<_>>(),
               "loop_test": self.loop_test,
               "by_pool": self.by_pool.iter().map(|(n, v)| (n.clone(), v.to_json())).collect::<Map<String, Value>>(),
               "free_share": self.free_share.as_ref().map(|f| json!({"worked_min": f.worked_min, "win_s": f.win_s, "walls": f.walls, "walls_at": f.walls_at})),
               "unproven": self.unproven,
               "main_pace": self.paces.iter().map(MainPace::to_json).collect::<Vec<_>>(), "pool_view": self.pool_view,
               "pending_since": self.pending_since, "lanes_since": self.lanes_since,
               "lanes_asking": self.lanes_asking, "lanes_asking_since": self.lanes_asking_since,
               "waste": self.waste.as_ref().map(|(pct, at, who)| json!({"pct": pct, "at": at, "who": who}))});
        if self.family == "antigravity" {
            row["pace_pct_h"] = json!(self.pace);
            row["burn_pct_h"] = json!(self.burn_pct_h);
            row["capacity_pct"] = json!(self.capacity_pct);
        }
        row
    }
}

/// One judged pool as `pool_views` reads it: the pool, its seen reading, and its events.
type JudgedPool<'a> = (&'a Pool, &'a Pool, Vec<(String, String)>);

/// What one judgement reads.
struct Ctx<'a> {
    s: &'a Settings,
    rows: Vec<Row>,
    now: f64,
}

impl Ctx<'_> {
    fn hard_reserve(&self, family: &str) -> Option<f64> {
        hard_reserve(family, self.s)
    }

    /// A standing override for the family (`capacity.mode_words` `family=MODE|auto:until=YYYYMMDDTHHMMZ[:because=WORDS]`):
    /// its first word that stands. One that lapsed or does not read is passed over, never the end of the search.
    fn word(&self, family: &str) -> Option<(String, f64, Option<String>)> {
        for word in self.s.words("capacity.mode_words") {
            let Some((head, rest)) = word.split_once('=') else { continue };
            if family_word(head.trim(), self.s) != family_word(family, self.s) {
                continue;
            }
            let mut parts = rest.split(':');
            let mode = parts.next().unwrap_or_default().trim().to_uppercase();
            let clauses: BTreeMap<&str, &str> = parts.filter_map(|p| p.split_once('=')).collect();
            let Some(until) = clauses.get("until").and_then(|u| minute_epoch(u)).filter(|u| self.now < *u) else { continue };
            if mode == "AUTO" {
                return None;
            }
            if row_of(&self.rows, &mode).is_none() {
                continue;
            }
            return Some((mode, until, clauses.get("because").map(|b| b.replace('_', " ")).filter(|b| !b.is_empty())));
        }
        None
    }

    fn reserve(&self, p: &Pool, family: &str) -> Option<(bool, String)> {
        const HARD_RESERVE_MARGIN_PCT: f64 = 5.0;
        let reserve = self.hard_reserve(family)?;
        let left = p.remaining_pct.filter(|_| p.quota_known)?;
        let margin = HARD_RESERVE_MARGIN_PCT;
        (left <= reserve + margin).then(|| {
            let plus = format!(" plus the {}% margin one meter interval can burn", pct0(margin));
            (true, format!("{left:.1}% left is at or under its {}% hard reserve{plus} (capacity.hard_reserve): zero lanes and \
                            no new requests until a reading shows room", pct0(reserve)))
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn mode_of(&self, p: &Pool, seen: &Pool, family: &str, over: Option<&str>, refused: &[(String, String)], spending: usize)
               -> (String, String, bool, Option<f64>) {
        if let Some((_, why)) = self.reserve(p, family) {
            return ("RESERVED".into(), why, true, None);
        }
        if let Some((mode, until, because)) = self.word(family) {
            let said = because.map_or_else(String::new, |b| format!(": {b}"));
            return (mode, format!("override until {}{said}", stamp(until)), false, Some(until));
        }
        let Some(left) = p.remaining_pct.filter(|_| p.quota_known) else {
            let why = p.says.as_deref().or(p.why.as_deref()).unwrap_or("no reading");
            // The pool line prints the read accounts' room beside the unread ones: the mode says the same reading.
            let said = match &p.floor_read {
                Some((pct, who)) => format!("pool did not read in full: {}% in the accounts it read, {} unread since their last read \
                                            ({why}); declared words stand", pct0(*pct), who.join(", ")),
                None => format!("pool did not read ({why}); declared words stand"),
            };
            return ("UNKNOWN".into(), said, true, None);
        };
        let credit = p.credit_pct.unwrap_or_default();
        let meter = format!("{}% left + {}% credit", pct0(left), pct0(credit));
        // A floor (members past their reset, unread) reading nothing is no reading of nothing left.
        let empty = left + credit <= 0.0 && p.floor().is_none();
        // The reader's own dated wall (a paid meter at 100% before its reset, Devin's free-limit refusal line), read before
        // any WALLED returns so a refused seat's verdict keeps the date too.
        let dated = p.room.get("walled_until").and_then(Value::as_f64).filter(|u| *u > self.now);
        if !refused.is_empty() && (empty || (spending > 0 && refused.len() >= spending)) {
            let mut said: Vec<String> = refused.iter().take(3).map(|(seat, why)| format!("{seat}: {why}")).collect();
            if refused.len() > 3 {
                said.push(format!("and {} more", refused.len() - 3));
            }
            let until = dated.map_or_else(String::new, |u| format!(" and walls it until {}", stamp(u)));
            return ("WALLED".into(), format!("{} seat{} refused ({}); its meter reads {meter}{until}", refused.len(),
                                             if refused.len() == 1 { "" } else { "s" }, said.join("; ")), true, None);
        }
        if empty {
            if let Some(until) = dated {
                return ("WALLED".into(), format!("its meter walls it until {} ({meter}): the reader's own dated wall", stamp(until)),
                        true, None);
            }
            return ("EMPTY".into(), format!("its meter reads nothing left ({meter}) and no seat has been refused: a reading, \
                                             not a wall"), true, None);
        }
        let (mode, why) = self.by_reading(seen, credit, over);
        (mode, why, true, None)
    }

    /// The table's mode for a pool that reads, with no word over it: (mode, why).
    fn by_reading(&self, seen: &Pool, credit: f64, over: Option<&str>) -> (String, String) {
        let fc = &seen.forecast;
        let unread = if !fc.known {
            Some(format!("forecast unread: {}", fc.why.as_deref().unwrap_or("not known")))
        } else if fc.through.is_none_or(|t| t <= self.now) {
            Some("forecast has no future horizon".to_owned())
        } else {
            None
        };
        let room = seen.remaining_pct.unwrap_or_default() + credit;
        let mut unknown: Vec<String> = Vec::new();
        for row in &self.rows {
            for cond in row.when.iter().filter(|c| *c != "override") {
                let (holds, why) = self.condition(cond, seen, room, unread.as_deref(), over);
                if holds.is_none() && !unknown.contains(&why.clone().unwrap_or_default()) {
                    unknown.push(why.clone().unwrap_or_default());
                }
                if holds == Some(true) {
                    let why = why.or_else(|| row.says.clone()).unwrap_or_else(|| format!("table row {}", row.name));
                    return (row.name.clone(), std::iter::once(why).chain(unknown).collect::<Vec<_>>().join("; "));
                }
            }
        }
        let head = "no capacity.mode_table row holds for this reading".to_owned();
        ("UNKNOWN".into(), std::iter::once(head).chain(unknown).collect::<Vec<_>>().join("; "))
    }

    /// The resets the modes count as promised room, by declaration key (`family[:account]:weekly|fable`): (count, until,
    /// held). The owner's `capacity.promised_resets`, and while `capacity.mode_counts_held_resets` the weekly resets
    /// `pools` hold in reserve (the published `limit_resets` accounts: owner-declared capacity.banked_resets or the
    /// provider's own count, kernel.rs limit_resets), keyed `family:member-key:weekly` so a windfall settles them as it
    /// settles a promise. A promise naming the same member covers its held reset: that member's held one is not counted
    /// again. Fable-only held resets stay the reserve's note (contingent, not counted).
    fn declared(&self, pools: &[&Pool]) -> BTreeMap<String, (i64, f64, bool)> {
        let promised = reset_declarations(&self.s.words("capacity.promised_resets"));
        let mut out: BTreeMap<String, (i64, f64, bool)> = promised.iter().map(|(k, (c, u))| (k.clone(), (*c, *u, false))).collect();
        for p in pools {
            for a in p.room.get("limit_resets").and_then(|r| r["accounts"].as_array()).into_iter().flatten() {
                let Some(count) = a["count"].as_i64().filter(|c| *c > 0 && a["kind"] == "weekly") else { continue };
                let until = num(&a["valid_until"]).unwrap_or(f64::INFINITY);
                let member = a["key"].as_str().filter(|k| !k.is_empty());
                let key = member.map_or_else(|| format!("{}:weekly", p.family), |m| format!("{}:{m}:weekly", p.family));
                let covered = member.is_some_and(|m| promised.keys().any(|k| {
                    let target = k.rsplit_once(':').map_or("", |t| t.0);
                    k.ends_with(":weekly") && target.split_once(':').is_some_and(|(_, b)| member_key(p, b) == member_key(p, m))
                }));
                if !covered {
                    out.entry(key).or_insert((count, until, true));
                }
            }
        }
        out
    }

    fn promised(&self, family: &str, applied: &Value, p: &Pool, rooms: &[&Pool]) -> (f64, Vec<String>, Vec<(f64, f64, String)>) {
        let (mut points, mut notes, mut expiring) = (0.0, Vec::new(), Vec::new());
        for (key, (count, until, held)) in self.declared(&[p]) {
            let (target, kind) = key.rsplit_once(':').unwrap_or((&key, ""));
            let (fam, account) = target.split_once(':').map_or((target, None), |(f, a)| (f, Some(a).filter(|a| !a.is_empty())));
            if family_word(fam, self.s) != family_word(family, self.s) || self.now >= until {
                continue;
            }
            let n = count - applied[&key].as_i64().unwrap_or(0);
            if n <= 0 {
                continue;
            }
            let s = if n == 1 { "" } else { "s" };
            let by = if held { "held by owner" } else { "promised by owner" };
            if kind == "weekly" {
                match account {
                    None => {
                        points += WEEKLY_RESET_POINTS * n as f64;
                        notes.push(format!("{n} weekly reset{s} {by}, not yet applied (+{}%)", pct0(WEEKLY_RESET_POINTS * n as f64)));
                    }
                    Some(named) => {
                        // The judged pool first, then its family siblings: a promise names one member of one pool.
                        let all: Vec<&Pool> = std::iter::once(p).chain(rooms.iter().copied()).collect();
                        let tolerance = MODE_SHORT_WALL_H * HOUR;
                        // A promise naming a pool (its quota group or its name) rather than a member is the member whose dated refill it
                        // reaches, said so.
                        let resolved = pool_member(&all, named, until, tolerance, self.now);
                        // A refill already past while the promise lives on is no unmatched promise: PAID when that member's
                        // own reading shows it, owed its proof when the reading predates it. Either way no week is added
                        // (the dated walk counted that refill), and the promise's own date is the window.
                        if resolved.is_none() && !held {
                            if let Some(past) = past_refill(&all, named, until, tolerance, self.now) {
                                let PastRefill { member, at, read, proven } = past;
                                notes.push(if proven {
                                    format!("{n} weekly reset{s} promised by owner for {named} (its member {member}): PAID, its refill at {} \
                                             shows in the member's own reading, counted 0 more", stamp(at))
                                } else {
                                    format!("{n} weekly reset{s} promised by owner for {named} (its member {member}): its refill at {} \
                                             passed and the member's reading ({}) does not show it yet, PAID unproven, counted 0",
                                            stamp(at), read.map_or_else(|| "none".to_owned(), stamp))
                                });
                                continue;
                            }
                        }
                        let account = resolved.as_deref().unwrap_or(named);
                        let who = resolved.as_ref().map_or_else(|| named.to_owned(), |m| format!("{named} (its member {m}, whose refill it reaches)"));
                        let (me, share) = member_share(&all, account);
                        // A promise dated at the member's own dated refill is that refill: the walk already counts it, and a
                        // second week on top would pace the pool to room that never comes (too high, and it walls early).
                        // A held reset's date is its expiry, not when it lands: it is never its member's own refill.
                        let own = me.filter(|_| !held).and_then(|r| member_refill(r, account))
                            .filter(|at| *at > self.now && *at <= until + tolerance);
                        if let Some(at) = own {
                            notes.push(format!("{n} weekly reset{s} promised by owner for {who}: its own refill at {} is in the \
                                                dated walk already, counted 0 more", stamp(at)));
                            continue;
                        }
                        // A held reset says so where a promise says "promised by owner" (the notes below are the promise's).
                        let said = notes.len();
                        match share {
                            Some(Share { size, largest, by_plan: None, estimated }) => {
                                let each = WEEKLY_RESET_POINTS * size / largest;
                                points += each * n as f64;
                                if held {
                                    expiring.push((each * n as f64, until, who.clone()));
                                }
                                let est = if estimated { " (estimated: no tokens-per-percent measured; the measured median)" } else { "" };
                                notes.push(format!("{n} weekly reset{s} promised by owner for {who}{est}, not yet applied (+{}%)",
                                                   pct0(each * n as f64)));
                            }
                            Some(Share { size, largest, by_plan: Some((plan, sibling)), .. }) => {
                                let each = WEEKLY_RESET_POINTS * size / largest;
                                points += each * n as f64;
                                if held {
                                    expiring.push((each * n as f64, until, who.clone()));
                                }
                                notes.push(format!("{n} weekly reset{s} promised by owner for {who} (equal by plan: {plan}, \
                                                    no measurement of its own; {sibling} is that plan's size, +{}%), not yet applied (+{}%)",
                                                   pct0(each), pct0(each * n as f64)));
                            }
                            // A promise no live member answers to is the owner's word gone astray, said in red on
                            // the board and in fleet creds (a `promise` event), never a quiet zero.
                            None if held => notes.push(format!("{n} weekly reset{s} {by} for {who}: its size is UNKNOWN \
                                                    (no measurement or measured same-plan sibling), counted 0")),
                            None if me.is_none() => notes.push(format!("{PROMISE_UNMATCHED}{account}: {n} weekly reset{s} \
                                                    promised, but no member of the family's pools is named so; its size is UNKNOWN, counted 0")),
                            None => notes.push(format!("{PROMISE_UNSIZED}{account}: {n} weekly reset{s} promised, but its size is UNKNOWN \
                                                    (no measurement or measured same-plan sibling), counted 0")),
                        }
                        if held {
                            for note in &mut notes[said..] {
                                *note = note.replacen("promised by owner", by, 1);
                            }
                        }
                    }
                }
            } else {
                notes.push(format!("{n} Fable reset{s} promised: refund UNKNOWN (50% of a week once the account's Fable share is \
                                    spent; no reader measures that share), counted 0"));
            }
        }
        (points, notes, expiring)
    }

    fn seen(&self, p: &Pool, family: &str, applied: &Value, rooms: &[&Pool]) -> Seen {
        let (mut promised, mut notes, expiring) = self.promised(family, applied, p, rooms);
        let (earned, earned_note) = earned_resets(p, rooms);
        promised += earned;
        notes.extend(earned_note);
        let (drawn, drawn_why) = aged_draw(p, self.now);
        let sib = sibling_accounts(p, rooms, self.now, drawn, MODE_SHORT_WALL_H * HOUR);
        notes.extend(sib.notes);
        let points = promised + sib.immediate + sib.refill;
        // An UNKNOWN pool (its quota did not read) carries no planned drop: fresh fold accounts beside an unread quota prove
        // no room, so no number is debited or said (UNKNOWN stays UNKNOWN).
        let drop = if p.quota_known { self.multiplier_drop(p, family) } else { LimitDrop::default() };
        let debit = drawn + drop.points;
        let mut pool = p.clone();
        pool.held_expiring = expiring;
        if (promised != 0.0 || debit != 0.0 || drop.unwalked) && p.remaining_pct.is_some() {
            pool.remaining_pct = p.remaining_pct.map(|l| (l - debit).max(0.0) + promised + sib.immediate);
            let own_fold = p.room.get("fold").filter(|f| f.is_object())
                .filter(|f| match (crate::rooms::num(&f["room"]["pct"]), p.remaining_pct) {
                    (Some(a), Some(b)) => (a - b).abs() <= 1e-9,
                    _ => false,
                });
            let (fc, walk) = own_fold.map_or_else(
                || {
                    let fc = crate::pools::single_meter_credit(p, &Value::Null, self.now, promised)
                        .filter(|_| debit == 0.0 && !drop.unwalked)
                        .unwrap_or_else(|| crate::pools::Forecast {
                            adjustment_unread: true, why: Some("dated refill inputs for quota adjustments unread".into()),
                            ..crate::pools::Forecast::default() });
                    (fc, None)
                },
                |fig| {
                    // The aged draw is the base member's; with no base named its debit matches no member, so the walk
                    // reads unread, as before.
                    let mut debits = drop.debits.clone();
                    if drawn != 0.0 {
                        let base = fig["base"]["key"].as_str().unwrap_or_default().to_owned();
                        *debits.entry(base).or_default() += drawn;
                    }
                    crate::publisher::fold::adjusted_forecast(fig, self.now, p.burn_pct_h, promised, &debits)
                });
            pool.forecast = fc;
            if let Some(walk) = walk {
                // Keep the replayed walk separate from the published `reset_walk` so `account_need_floor` reads
                // post-debit account levels without synthesizing `soonest_waste` / `Mode::ends` on a fold-only pool.
                pool.room.insert("adjusted_reset_walk".into(), walk);
            }
        } else if (sib.immediate != 0.0 || sib.refill != 0.0) && p.remaining_pct.is_some() {
            pool.remaining_pct = p.remaining_pct.map(|l| l + sib.immediate);
            if let Some(fc) = sib.forecast {
                pool.forecast = fc;
            }
        }
        let said: Vec<String> = drawn_why.into_iter().chain(drop.said).collect();
        Seen { pool, points, notes, drawn: debit, drawn_why: (!said.is_empty()).then(|| said.join("; ")) }
    }

    /// The room a usage multiplier's end takes away (`capacity.usage_multipliers`), planned from
    /// `capacity.usage_multiplier_lead_h` before it. The meter reads the limit in force, so at x`N` a member with `left`% of
    /// the boosted limit has used `100 - left` boosted points, N times that of the unboosted limit: after the end it keeps
    /// `left - 100 (1 - 1/N)` boosted points, never under 0. Each live word of the family debits that from every member it
    /// names (the first word naming a member wins) and the pool's room counts (`fold::drawable`), unless its own refill comes
    /// first: a member that refills before the end spends its current room before it, and its refill is the walk's. Before
    /// the lead the boosted reading paces the pool, said; past its end a word is ignored by itself; a refused word is said
    /// on every pool.
    fn multiplier_drop(&self, p: &Pool, family: &str) -> LimitDrop {
        let lead = USAGE_MULTIPLIER_LEAD_H * HOUR;
        let mut out = LimitDrop::default();
        let mut live = Vec::new();
        for word in usage_multipliers(self.s) {
            match word {
                Err((word, why)) => out.said.push(format!("capacity.usage_multipliers word {word} refused ({why}): no boost \
                                                           and no drop counted")),
                Ok(m) if self.now < m.end && family_word(&m.family, self.s) == family_word(family, self.s) => live.push(m),
                Ok(_) => {}
            }
        }
        let accounts = p.room.get("fold").and_then(|f| f["accounts"].as_array());
        for m in &live {
            let boost = format!("x{} until {}", m.factor, stamp(m.end));
            if self.now < m.end - lead {
                out.said.push(format!("{boost}: the meter reads the boosted limit; its drop is planned from {} \
                                       (capacity.usage_multiplier_lead_h)", stamp(m.end - lead)));
                continue;
            }
            let cut = 100.0 * (1.0 - 1.0 / m.factor);
            let Some(accounts) = accounts else {
                let refills_first = p.reset_h.is_some_and(|h| self.now + h * HOUR <= m.end);
                match p.remaining_pct.filter(|_| p.members.len() <= 1 && m.member.is_none() && !refills_first) {
                    Some(left) => {
                        let points = cut.min(left.max(0.0));
                        out.points += points;
                        out.unwalked = true;
                        out.said.push(format!("{boost}: -{}% planned for the unboosted limit after it (one meter, no fold: \
                                               its walk is unread)", pct0(points)));
                    }
                    None if refills_first => out.said.push(format!("{boost}: the pool refills before the end; its room is kept")),
                    None => {
                        out.unwalked = true;
                        out.said.push(format!("{boost}: its members are not folded, so the drop is UNKNOWN and the walk unread"));
                    }
                }
                continue;
            };
            let (mut points, mut kept) = (0.0, Vec::new());
            for a in accounts.iter().filter(|a| crate::publisher::fold::drawable(a)) {
                let label = a["label"].as_str().unwrap_or_default();
                let key = a["key"].as_str().filter(|k| !k.is_empty()).unwrap_or(label).to_owned();
                let named = m.member.as_deref().is_none_or(|want| {
                    want == key || want == label || member_key(p, want) == key || crate::publisher::measured_key(want) == key
                });
                let Some(left) = num(&a["left_pct"]).filter(|_| named && !out.debits.contains_key(&key)) else { continue };
                if let Some(at) = num(&a["next_reset_at"]).filter(|at| *at <= m.end) {
                    kept.push(format!("{label} refills at {} first", stamp(at)));
                    continue;
                }
                let debit = cut.min(left.max(0.0)) * num(&a["size"]).unwrap_or(1.0);
                out.debits.insert(key, debit);
                points += debit;
            }
            out.points += points;
            let kept = if kept.is_empty() { String::new() } else { format!("; kept: {}", kept.join(", ")) };
            out.said.push(format!("{boost}: -{}% planned for the unboosted limit after it ({}% of each member's boosted meter \
                                   goes at the end){kept}", pct0(points), pct0(cut)));
        }
        out
    }

    fn condition(&self, cond: &str, p: &Pool, room: f64, unread: Option<&str>, over: Option<&str>) -> (Option<bool>, Option<String>) {
        let (holds, why) = self.condition_read(cond, p, room, unread, over);
        if p.floor().is_some() && cond != "always" && (holds == Some(true) || cond == "overspend") {
            return (None, Some(floor_unknown(cond.split("<=").next().unwrap_or(cond), p)));
        }
        (holds, why)
    }

    fn condition_read(&self, cond: &str, p: &Pool, room: f64, unread: Option<&str>, over: Option<&str>) -> (Option<bool>, Option<String>) {
        // `p` is the pool as the conditions read it (`seen`): its forecast and burn.
        let fc = &p.forecast;
        let (dry, through, now) = (fc.dry_at, fc.through.unwrap_or_default(), self.now);
        let dated = cond == "dry_before_reset" || cond.starts_with("lands_near_zero");
        if let (true, Some(why)) = (dated, unread) {
            return (None, Some(format!("{} UNKNOWN ({why})", cond.split("<=").next().unwrap_or(cond))));
        }
        let number = |prefix: &str| cond.strip_prefix(prefix).and_then(|n| n.parse::<f64>().ok());
        match cond {
            "always" => (Some(true), None),
            // A dry point at most MODE_SHORT_WALL_H before the refill is spent into, not rationed against. A joint week is
            // spent to its next refill (`refill_pace`), so there a dry point is one only for a burn past that pace.
            "dry_before_reset" => match dry.filter(|d| *d < through && through - *d > MODE_SHORT_WALL_H * HOUR) {
                Some(d) => match self.refill_pace(p) {
                    None => (Some(true), Some(format!("whole pool dry in {} at its pace, {} before the forecast's last refill",
                                                      hours((d - now) / HOUR), hours((through - d) / HOUR)))),
                    Some(next) => (Some(over.is_some()), over.map(|_| format!("whole pool dry in {} at its pace; {}",
                                                                                hours((d - now) / HOUR), next.1))),
                },
                None => (Some(false), None),
            },
            "at_reserve" => {
                let reserve = crate::publisher::RESERVE_PCT;
                if room <= reserve {
                    (Some(true), Some(format!("at the reserve ({}% of room, reserve {}%)", pct0(room), pct0(reserve))))
                } else {
                    (Some(false), None)
                }
            }
            "overspend" => (Some(over.is_some()), over.map(str::to_owned)),
            _ if cond.starts_with("floor<=") => match number("floor<=") {
                Some(floor) if room <= floor => (Some(true), Some(format!("at or under {}% of room ({}% left + credit)", pct0(floor), pct0(room)))),
                _ => (Some(false), None),
            },
            _ if cond.starts_with(LAPSE_COND) => match (number(LAPSE_COND), self.lapse(p, room)) {
                (Some(min), Some(Ok(l))) if l.unspent >= min => (Some(true), Some(l.said(min))),
                (Some(_), Some(Err(why))) => (None, Some(format!("resets_expire_unspent UNKNOWN ({why})"))),
                _ => (Some(false), None),
            },
            _ if cond.starts_with("lands_near_zero<=") => {
                let (Some(near), Some(burn), Some(even)) = (number("lands_near_zero<="), p.burn_pct_h, fc.break_even) else {
                    return (Some(false), None);
                };
                if burn <= 0.0 {
                    return (Some(false), None);
                }
                if dry.is_some_and(|d| d < through) {
                    // On a floor the dry walk is a floor's: where the pool lands is UNKNOWN, not "runs dry".
                    return if p.floor().is_some() { (None, Some(floor_unknown("lands_near_zero", p))) } else { (Some(false), None) };
                }
                let h = (through - now) / HOUR;
                let lands = (even - burn) * h;
                if lands > 0.0 && lands <= near {
                    (Some(true), Some(format!("lands at {lands:.1}% at the forecast's last refill in {} at its {burn:.2}%/h pace \
                                               (within {} points of zero)", hours(h), pct0(near))))
                } else {
                    (Some(false), None)
                }
            }
            _ => (Some(false), None),
        }
    }

    fn lapse(&self, p: &Pool, room: f64) -> Option<Result<Lapse, String>> {
        let live: Vec<&(f64, f64, String)> = p.held_expiring.iter().filter(|e| e.1 > self.now && e.0 > 0.0).collect();
        if live.is_empty() {
            return None;
        }
        let Some(burn) = p.burn_pct_h.filter(|b| b.is_finite() && *b >= 0.0) else {
            return Some(Err("the pool's pace did not read".into()));
        };
        let mut worst: Option<Lapse> = None;
        for at in live.iter().map(|e| e.1) {
            let by: Vec<&&(f64, f64, String)> = live.iter().filter(|e| e.1 <= at).collect();
            let later: f64 = live.iter().filter(|e| e.1 > at).map(|e| e.0).sum();
            let last = by.iter().map(|e| e.0).fold(0.0, f64::max);
            let need = (room - later - last).max(0.0);
            let spent = burn * (at - self.now) / HOUR;
            let held = by.iter().map(|e| e.0).sum();
            let l = Lapse { unspent: need - spent, need, spent, at, burn, held, whose: by.iter().map(|e| e.2.clone()).collect() };
            if worst.as_ref().is_none_or(|w| l.unspent > w.unspent) {
                worst = Some(l);
            }
        }
        worst.map(Ok)
    }

    fn reading_events(&self, p: &Pool, prev: Option<&Value>) -> Vec<(String, String)> {
        let (room, now) = (&p.room, self.now);
        let f = |k: &str| room.get(k).and_then(num);
        let name = room.get("name").and_then(Value::as_str).filter(|n| !n.is_empty())
            .or_else(|| room.get("pool_id").and_then(Value::as_str)).unwrap_or("None").to_owned();
        // Read as `sense_state` recorded the last reading: an account pool carries these on itself, not in its room.
        let read = sense_state(p, now);
        let (left, cap, credit) = (num(&read["left_pct"]), num(&read["capacity_pct"]), f("credit_pct").unwrap_or(0.0));
        let known = read["quota_known"] == true;
        let walled = walled_count(room);
        let prev = prev.filter(|v| v.as_object().is_some_and(|o| !o.is_empty()));
        let mut out: Vec<(String, String)> = Vec::new();
        let mut say = |kind: &str, why: String| out.push((kind.to_owned(), why));
        let p_known = prev.is_some_and(|v| v["quota_known"] == true);
        if p_known && !known {
            let at = prev.and_then(|v| num(&v["at"])).unwrap_or(now);
            let says = ["says", "pace_why"].iter().find_map(|k| room.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()));
            say("restriction", format!("{name}: its meter read at {} and does not now ({})", stamp(at), says.unwrap_or("no reading")));
        }
        if let Some(before) = prev.filter(|_| known).and_then(|v| v["walled"].as_i64().filter(|_| v["walled"].is_i64())) {
            if walled > before {
                say("restriction", format!("{name}: {walled} members walled, {before} before"));
            }
        }
        if let Some(l) = left.filter(|l| known && l + credit <= 0.0) {
            say("restriction", format!("{name}: nothing drawable ({}% left + {}% credit)", pct0(l), pct0(credit)));
        }
        let tol = MODE_BAND_TOL_PCT;
        if let (Some(v), true, Some(left)) = (prev, known, left) {
            let p_left = num(&v[if p_known { "left_pct" } else { "seen_left" }]);
            let p_cap = num(&v[if p_known { "capacity_pct" } else { "seen_capacity" }]);
            let p_count = v[if p_known { "account_count" } else { "seen_account_count" }].as_u64();
            let count = read["account_count"].as_u64();
            let p_at = num(&v["at"]);
            let no_reset = num(&v["reset_at"]).is_none_or(|r| now < r);
            let best = room.get("best_account").filter(|b| truthy(b));
            let p_best = Some(&v["best_account"]).filter(|b| truthy(b));
            if let (Some(p_left), Some(p_at)) = (p_left, p_at.filter(|t| now > *t)) {
                let (rise, burn) = (left - p_left, f("burn_pct_h"));
                let cap_changed = matches!((cap, p_cap), (Some(c), Some(pc)) if (c - pc).abs() > tol);
                let count_changed = matches!((count, p_count), (Some(c), Some(pc)) if c != pc);
                let p_accts = v[if p_known { "accounts" } else { "seen_accounts" }].as_object();
                let c_accts = read["accounts"].as_object();
                let set_swapped = match (p_accts, c_accts) {
                    (Some(pa), Some(ca)) if !pa.is_empty() && !ca.is_empty() => {
                        pa.keys().any(|k| !ca.contains_key(k)) && ca.keys().any(|k| !pa.contains_key(k))
                    }
                    _ => false,
                };
                let membership_changed = count_changed || cap_changed || set_swapped;
                if let Some((b, pb)) = best.zip(p_best).filter(|(b, pb)| b != pb) {
                    let w = |x: &Value| x.as_str().map_or_else(|| x.to_string(), str::to_owned);
                    say("account", format!("{name}: best account {} -> {}, {}% left (was {}%)", w(pb), w(b), pct0(left), pct0(p_left)));
                } else if no_reset && membership_changed {
                    // An account added, removed, swapped or resized is no refill: only an account present in both
                    // readings whose own week rose past `tol` counts as a refill.
                    if let (Some(pa), Some(ca)) = (p_accts, c_accts) {
                        let risen: Vec<String> = ca.iter().filter_map(|(label, cur)| {
                            let (c, p) = (num(cur)?, num(pa.get(label)?)?);
                            (c - p > tol).then(|| format!("{label} {}% left (was {}%)", pct0(c), pct0(p)))
                        }).collect();
                        if !risen.is_empty() {
                            say("windfall", format!("{name}: {} refilled with no dated reset passed", risen.join(", ")));
                        }
                    }
                } else if no_reset && rise > tol {
                    say("windfall", format!("{name}: {}% left (was {}%) with no dated reset passed", pct0(left), pct0(p_left)));
                } else if !membership_changed {
                    if let Some(burn) = burn.filter(|_| p_known) {
                        let expect = p_left - burn * (now - p_at) / HOUR;
                        if (left - expect).abs() > tol && rise <= tol {
                            say("band", format!("{name}: {}% left where its last reading and pace predict {}%", pct0(left), pct0(expect)));
                        }
                    }
                }
                let moved = reset_moves(p, Some(v), now, crate::publisher::RESET_TOLERANCE_S);
                if !moved.is_empty() {
                    let said: Vec<String> = moved.iter().map(|(label, was, at)|
                        format!("{label}'s week began anew: next refill was {}, is {}", stamp(*was), stamp(*at))).collect();
                    say("windfall", format!("{name}: {}", said.join("; ")));
                }
            }
        }
        out
    }

    fn overspend(&self, p: &Pool) -> Option<String> {
        // A floor's break-even is a floor too: a pace past it proves no overspend.
        // A joint week with no dry point before its next refill (`weekly_budget`) is judged again when it gets there.
        if p.floor().is_some() || (p.room.contains_key("dry_to_next_refill") && p.forecast.dry_at.is_none()) {
            return None;
        }
        let (left, burn, even) = (p.remaining_pct?, p.burn_pct_h?, p.forecast.break_even?);
        let credit = p.credit_pct.unwrap_or_default();
        let (even, what) = match self.refill_pace(p) {
            Some((next, why)) if next > even => (next, format!("pace ({why})")),
            _ => (even, "lane-policy break-even".into()),
        };
        (p.quota_known && left + credit > 0.0 && even > 0.0 && burn > MODE_OVERSPEND_SHARE * even).then(|| {
            format!("{}: pace {burn:.2}%/h over {} is {:.1}x its {what} {even:.2}%/h", p.name,
                    p.burn_window.as_deref().unwrap_or("its window"), burn / even)
        })
    }

    fn refill_pace(&self, p: &Pool) -> Option<(f64, String)> {
        if !p.room.contains_key("dry_to_next_refill") {
            return None;
        }
        let who = p.room.get("refills_first").and_then(Value::as_str)?;
        let h = p.reset_h.filter(|h| *h > 0.0)?.max(1.0 / 60.0);
        let hard = self.hard_reserve(&p.family).map_or(0.0, |r| r + 5.0);
        let left = (p.remaining_pct? + p.credit_pct.unwrap_or_default() - hard).max(0.0);
        let first = self.now + h * HOUR;
        let brings: f64 = p.room.get("reset_walk")?["accounts"].as_array()?.iter()
            .filter(|a| num(&a["reset_at"]).is_some_and(|t| t <= first + 60.0))
            .map(|a| 100.0 * num(&a["size"]).unwrap_or(1.0)).sum();
        if brings <= 0.0 {
            return None;
        }
        let by_refill = left / h;
        let why = format!("{}% to spend until {who} refills in {}", pct0(left), hours(h));
        Some((by_refill, why))
    }

    fn allowed(&self, p: &Pool, mode: &str, until: Option<f64>) -> (Option<f64>, String) {
        match mode {
            "WALLED" => return (Some(0.0), "its seats' requests are refused".into()),
            "EMPTY" => return (Some(0.0), "its meter reads nothing left; no pace rule admits more than its one lane".into()),
            "RESERVED" => return (Some(0.0), "at its hard reserve: nothing is drawn".into()),
            _ => {}
        }
        let Some(row) = row_of(&self.rows, mode) else {
            return (None, format!("no capacity.mode_table row {mode}"));
        };
        if row.pace == "zero" {
            return (Some(0.0), row.says.clone().unwrap_or_else(|| format!("mode {} admits no lane", row.name)));
        }
        if p.forecast.adjustment_unread {
            return (None, p.forecast.why.clone().unwrap_or_else(|| "adjusted forecast unread".into()));
        }
        let (left, credit) = (p.remaining_pct, p.credit_pct.unwrap_or_default());
        if row.pace == "until" {
            return match (until, left) {
                (Some(u), Some(l)) if u > self.now => {
                    let (rate, why) = ((l + credit) / ((u - self.now) / HOUR).max(1.0 / 60.0), format!("spend to empty by {}", stamp(u)));
                    // A word to spend is never slower than no word: with a far end the readings' own pace goes first. Nothing
                    // left stays nothing, whatever refills later.
                    let normal = self.by_reading(p, credit, self.overspend(p).as_deref()).0;
                    match self.allowed(p, &normal, None).0.filter(|n| l + credit > 0.0 && *n > rate) {
                        Some(n) => (Some(n), format!("{why}, and never slower than {normal} ({n:.2}%/h over {rate:.2}%/h)")),
                        None => (Some(rate), why),
                    }
                }
                _ => (None, format!("{} with no standing end", row.name)),
            };
        }
        if let Some(floor) = p.floor() {
            return (None, format!("the whole-pool forecast is a floor ({floor})"));
        }
        let fc = &p.forecast;
        let (Some(left), Some(mut even), Some(through)) = (left, fc.break_even, fc.through.filter(|t| *t > self.now)) else {
            return (None, "no whole-pool forecast with a future horizon".into());
        };
        let horizon = ((through - self.now) / HOUR).max(MIN_WINDOW_H);
        // A family that names a landing margin lands every row paced at or under break-even on that margin at the reset
        // (`land_margin`); a row past break-even (run-ahead's share 1.5) still spends past it, on its own reserve.
        let land = land_margin(&p.family, self.s).filter(|_| row.share <= 1.0);
        let mut reserve = land.or(row.reserve).unwrap_or(crate::publisher::RESERVE_PCT);
        let mut hard_floor = None;
        if let Some(hard) = self.hard_reserve(&p.family) {
            let hard = hard + 5.0;
            hard_floor = Some(hard);
            reserve = reserve.max(hard);
            even = even.min((left + credit - hard).max(0.0) / horizon + reserve / horizon);
        }
        let mut rate = (even - reserve / horizon).max(0.0);
        let refills_first = p.reset_h.filter(|_| p.room.contains_key("refills_first"));
        if let Some(hours) = refills_first {
            rate = rate.min((left + credit).max(0.0) / hours);
        }
        // A row entered on lapsing resets (`resets_expire_unspent`) spends at least what they need before the soonest
        // lapse (`lapse`): the walk's break-even spreads their room to the last refill, past the instant it is lost. That
        // floor keeps the hard reserve (it never plans the pool under it by the lapse) and the first refill's cap, and it
        // holds in every branch below, the landing margin's included, whatever the row's share.
        let lapse_floor = row.when.iter().any(|c| c.starts_with(LAPSE_COND)).then(|| self.lapse(p, left + credit)).flatten()
            .and_then(Result::ok)
            .map(|l| {
                let spendable = hard_floor.map_or(l.need, |hard| l.need.min((left + credit - hard).max(0.0)));
                let mut need = spendable.max(0.0) / ((l.at - self.now) / HOUR).max(1.0 / 60.0);
                if let Some(hours) = refills_first {
                    need = need.min((left + credit).max(0.0) / hours);
                }
                (need, format!("spend the {}% the held resets need before {} lapses", pct0(spendable), stamp(l.at)))
            });
        let spendable_cap = hard_floor.map_or((left + credit).max(0.0), |hard| (left + credit - hard).max(0.0));
        let first_refill_cap = refills_first.map(|hours| (left + credit).max(0.0) / hours);
        let account_floor = self.account_need_floor(p, spendable_cap, first_refill_cap);
        let floor = [lapse_floor, account_floor, self.refill_pace(p)].into_iter().flatten().reduce(|a, b| if a.0 >= b.0 { a } else { b });
        if let Some((need, why)) = floor.as_ref().filter(|(need, _)| land.is_some() && *need > rate) {
            return (Some(*need), why.clone());
        }
        if land.is_some() {
            return (Some(rate), format!("whole-pool forecast: lane-policy break-even {even:.2}%/h, landing {}% left at the reset \
                                         over {}h (capacity.mode.land_margin_pct)", pct0(reserve), pct0(horizon)));
        }
        let pace = rate * row.share;
        if let Some((need, why)) = floor.filter(|(need, _)| *need > pace) {
            return (Some(need), why);
        }
        let share = if row.share == 1.0 { String::new() } else { format!("{}% of the ", pct0(100.0 * row.share)) };
        (Some(pace), format!("{share}whole-pool forecast: lane-policy break-even {even:.2}%/h less the {}% reserve over {}h",
                             pct0(reserve), pct0(horizon)))
    }

    fn account_need_floor(&self, p: &Pool, spendable_cap: f64, first_refill_cap: Option<f64>) -> Option<(f64, String)> {
        let accounts: Vec<(String, f64, f64)> = if let Some(arr) = p.room.get("adjusted_reset_walk")
            .or_else(|| p.room.get("reset_walk"))
            .and_then(|w| w["accounts"].as_array()).filter(|a| !a.is_empty())
        {
            if arr.len() < 2 {
                return None;
            }
            arr.iter().filter_map(|a| {
                let label = a["label"].as_str().filter(|l| !l.is_empty())?.to_owned();
                let used = num(&a["used_pct"])?;
                let reset = num(&a["reset_at"]).filter(|t| *t > self.now)?;
                let size = num(&a["size"]).filter(|s| *s > 0.0).unwrap_or(1.0);
                let left = (100.0 - used).max(0.0) * size;
                (left > 0.0).then_some((label, left, reset))
            }).collect()
        } else {
            let arr = p.room.get("fold").and_then(|f| f["accounts"].as_array())?;
            let draw: Vec<&Value> = arr.iter().filter(|a| crate::publisher::fold::drawable(a)).collect();
            if draw.len() < 2 {
                return None;
            }
            draw.into_iter().filter_map(|a| {
                let label = a["label"].as_str().filter(|l| !l.is_empty())?.to_owned();
                let left = num(&a["left_pct"]).filter(|l| *l > 0.0)?;
                let reset = num(&a["next_reset_at"]).filter(|t| *t > self.now)?;
                let size = num(&a["size"]).filter(|s| *s > 0.0).unwrap_or(1.0);
                Some((label, left * size, reset))
            }).collect()
        };
        let mut best: Option<(f64, f64, String, f64, f64)> = None;
        for (label, acct_left, reset) in accounts {
            let spendable = acct_left.min(spendable_cap);
            if spendable <= 0.0 {
                continue;
            }
            let h = ((reset - self.now) / HOUR).max(1.0 / 60.0);
            let mut need = spendable / h;
            if let Some(cap_rate) = first_refill_cap {
                need = need.min(cap_rate);
            }
            if need <= 0.0 || !need.is_finite() {
                continue;
            }
            let better = best.as_ref().is_none_or(|b| {
                need > b.0 + 1e-12 || ((need - b.0).abs() <= 1e-12 && (reset < b.1 || (reset == b.1 && label < b.2)))
            });
            if better {
                best = Some((need, reset, label, spendable, h));
            }
        }
        best.map(|(need, _, label, spendable, h)| {
            (need, format!("account floor: {label} needs {need:.2}%/h ({}% left over {} to its reset)", pct0(spendable), hours(h)))
        })
    }

    fn per_lane(&self, p: &Pool, running: Option<i64>, spenders: i64, samples: &[(f64, f64)]) -> (f64, String) {
        if let Some(mb) = marginal_burn(p) {
            return (
                mb.slope_pct_h,
                format!(
                    "measured over {} windows (marginal {:.3}%/h/lane, base {:.2}%/h, lanes {:.1}..{:.1})",
                    mb.windows, mb.slope_pct_h, mb.base_pct_h, mb.min_lanes, mb.max_lanes
                ),
            );
        }
        if let Some((b, seconds, win)) = lane_burn(p).filter(|(b, _, _)| *b > 0.0) {
            let end = p.measured_at.or_else(|| p.age_s.map(|a| self.now - a)).unwrap_or(self.now).min(self.now);
            if let Some(wl) = window_avg_lanes(samples, end, seconds).filter(|wl| wl.avg >= 1.0) {
                return (
                    b / wl.avg,
                    format!("measured over {:.1} avg running over {win} ({} samples)", wl.avg, wl.samples),
                );
            }
            match running {
                Some(r) if r > 0 => return (b / r as f64, format!("measured over {r} running")),
                None | Some(0) if spenders > 0 => {
                    let child = if running == Some(0) { "no child lane running" } else { "child lanes uncounted" };
                    return (b / spenders as f64, format!("measured over {spenders} working main session{} ({child}; the count is \
                                                          now's fresh memos, the burn its window's)", if spenders == 1 { "" } else { "s" }));
                }
                None | Some(0) => {
                    let over = p.burn_window.as_ref().map_or("over its window".into(), |_| format!("over the last {win}"));
                    let child = if running == Some(0) { "no child lane running" } else { "child lanes uncounted" };
                    return (b, format!("{WHOLE_BURN} ({over}, {child}): one lane held to all of it"));
                }
                _ => {}
            }
        }
        for word in self.s.words("lane_plan.burn_per_lane") {
            let Some((name, rest)) = word.split_once('=') else { continue };
            if [p.name.as_str(), p.family.as_str()].contains(&name.trim()) {
                let (rate, why) = rest.split_once(':').unwrap_or((rest, ""));
                let Ok(rate) = rate.parse::<f64>() else { break };
                let why = Some(why.trim()).filter(|w| !w.is_empty()).unwrap_or("named by lane_plan.burn_per_lane");
                return (rate, format!("word: {why}"));
            }
        }
        (DEFAULT_BURN_PCT_PER_LANE_H, "default (no lane burn measured)".into())
    }

    fn window_lanes(&self, p: &Pool, mode: &str, until: Option<f64>, spenders: i64, (rate, basis): (f64, String))
                    -> (Option<i64>, String, String, Option<String>) {
        let hard = self.hard_reserve(&p.family).is_some();
        match mode {
            "RESERVED" => return (Some(0), basis, "at its hard reserve (capacity.hard_reserve): no lane, and its seats park".into(), None),
            "EMPTY" if !hard => return (Some(1), basis, "its meter reads nothing left and no seat is refused: one lane, a seat \
                                                         finds out by working".into(), None),
            _ => {}
        }
        let stated = basis.starts_with("measured") || basis.starts_with("word:");
        let missing = (!stated).then(|| match p.burn_pct_h {
            None => "missing: the pool's burn rate (its pace did not read)".to_owned(),
            Some(b) => format!("missing: a burn to divide (the pool's measured burn is {b:.2}%/h over the last {}: nothing drew \
                                it, so only a lane_plan.burn_per_lane word states one lane's rate)", p.burn_window.as_deref().unwrap_or("its window")),
        });
        let (pace, why) = self.allowed(p, mode, until);
        if let (None, Some(_), false) = (pace, p.floor(), hard) {
            let lifted: Vec<&str> = p.past_reset_unread.iter().map(|(l, _)| l.as_str()).collect();
            return (Some(1), basis, format!("wall lifted on {} at its reset, level UNKNOWN: one lane, a seat finds out by working",
                                            lifted.join(", ")), missing);
        }
        let Some(pace) = pace else { return (None, basis, why, missing) };
        if rate <= 0.0 || !(pace / rate).is_finite() {
            return (None, basis, "no pace per lane".into(), missing);
        }
        let mut lanes = (pace / rate).floor().max(0.0) as i64;
        let mut why = why;
        if let Some(mb) = marginal_burn(p) {
            let headroom = (pace - mb.base_pct_h).max(0.0);
            lanes = (headroom / mb.slope_pct_h).floor().max(0.0) as i64;
            why = format!("{why}; {headroom:.2}%/h past {:.2}%/h base at {:.3}%/h marginal per lane", mb.base_pct_h, mb.slope_pct_h);
        } else if basis.contains("working main session") {
            let spent = lanes;
            lanes = (lanes - spenders).max(0);
            why = format!("{why}; {spent} spenders at {rate:.2}%/h each, less the {spenders} working main session{}",
                          if spenders == 1 { "" } else { "s" });
        } else if basis.starts_with(WHOLE_BURN) {
            if pace <= rate {
                return (Some(0), basis, format!("{why}; the pool's current draw already spends {rate:.2}%/h of the {pace:.2}%/h \
                                                 allowed: no lane"), None);
            }
            lanes = ((pace - rate) / rate).floor().max(0.0) as i64;
            why = format!("{why}; {:.2}%/h left past the pool's current {rate:.2}%/h, one lane per {rate:.2}%/h", pace - rate);
        }
        if lanes == 0 && pace > 0.0 && !hard {
            lanes = 1;
            why = format!("{why}; one lane: a positive pace under one lane's rate ({pace:.2}%/h of {rate:.2}%/h)");
        }
        (Some(lanes), basis, why, missing)
    }

    #[allow(clippy::too_many_arguments)]
    fn pool_views(&self, family: &str, judged: &[JudgedPool], spenders: &[&Spender],
                  roster: &[&RosterSeat], members: &[String], budgets: &BTreeMap<String, Budget>,
                  binding: (&str, &str, Option<i64>)) -> (BTreeMap<String, PoolView>, Vec<String>) {
        let accounts = pool_accounts(self.s);
        let mut pool_of: BTreeMap<&str, &str> = BTreeMap::new();
        let mut names: Vec<&str> = Vec::new();
        for seat in roster.iter().filter(|x| !x.name.is_empty()) {
            names.push(&seat.name);
            let drawn: Vec<&str> = judged.iter().filter(|j| draws(seat, j.0, &accounts) == Some(true)).map(|j| j.0.name.as_str()).collect();
            if let [one] = drawn.as_slice() {
                pool_of.insert(&seat.name, *one);
            } else if drawn.is_empty() {
                if let Some(grp) = seat.antigravity_group.as_deref().filter(|g| !g.is_empty()) {
                    let matching: Vec<&str> = judged
                        .iter()
                        .filter(|j| {
                            j.0.room
                                .get("quota_group")
                                .and_then(Value::as_str)
                                .is_some_and(|g| g.eq_ignore_ascii_case(grp))
                                && draws(seat, j.0, &accounts) != Some(false)
                        })
                        .map(|j| j.0.name.as_str())
                        .collect();
                    if let [one] = matching.as_slice() {
                        pool_of.insert(&seat.name, *one);
                    }
                }
            }
        }
        // A seat drawn by no one pool is bound by the binding pool's verdict only when its record names its family; one whose
        // record names none is UNKNOWN on its own line, never put on the first pool by elimination.
        let unread_family: BTreeSet<&str> = roster.iter().filter(|x| x.family.as_deref().is_none_or(|f| f.trim().is_empty()))
            .map(|x| x.name.as_str()).collect();
        let (unproven, unassigned): (BTreeSet<&str>, BTreeSet<&str>) = names.iter().copied().filter(|n| !pool_of.contains_key(n))
            .partition(|n| unread_family.contains(n));
        let (bound_pool, fam_mode, fam_lanes) = binding;
        let mut out = BTreeMap::new();
        for (p, seen, _events) in judged {
            let mine: Vec<&&Spender> = spenders.iter().filter(|x| pool_of.get(x.name) == Some(&p.name.as_str())).collect();
            let counts: Vec<i64> = mine.iter().filter_map(|x| x.running).collect();
            let used = (!counts.is_empty()).then(|| counts.iter().copied().fold(0i64, i64::saturating_add));
            let refused: Vec<(String, String)> = mine.iter().filter_map(|x| x.refused.map(|r| (x.name.to_owned(), r.to_owned()))).collect();
            let over = self.overspend(seen);
            let (mode, why, _auto, until) = self.mode_of(p, seen, family, over.as_deref(), &refused, mine.len());
            let (window, basis, lwhy, missing) = if mode == "UNKNOWN" { (None, String::new(), why.clone(), None) } else {
                self.window_lanes(seen, &mode, until, mine.len() as i64, self.per_lane(seen, used, mine.len() as i64, &[]))
            };
            let age = p.measured_at.map(|t| self.now - t);
            let (lanes, lanes_why) = self.stated(family, members, &mode, (window, &basis, &lwhy, missing.as_deref()), budgets, age);
            let (lanes, lanes_why) = self.plan_filled(p, &mode, lanes, lanes_why);
            let seats: Vec<String> = pool_of.iter().filter(|(_, q)| **q == p.name).map(|(n, _)| (*n).to_owned()).collect();
            let binds: Vec<String> = if p.name == bound_pool {
                let mut b: BTreeSet<&str> = unassigned.clone();
                if mode == fam_mode && lanes == fam_lanes {
                    b.extend(seats.iter().map(String::as_str));
                }
                b.into_iter().map(str::to_owned).collect()
            } else {
                seats.clone()
            };
            out.insert(p.name.clone(), PoolView { pool: p.name.clone(), mode, why, lanes, lanes_why, window_lanes: window, seats, binds,
                                                  window_basis: basis, read_at: p.measured_at.or(p.age_s.map(|a| self.now - a)),
                                                  account: pool_account(p, &accounts).map(str::to_owned), read_pct: p.remaining_pct,
                                                  meter: p.room.get("meter").and_then(Value::as_str).map(str::to_owned),
                                                  burn_pct_h: p.burn_pct_h, capacity_pct: p.capacity_pct,
                                                  dry_at: seen.forecast.dry_at, dry_known: seen.forecast.known,
                                                  reset_at: p.reset_h.or(p.pace_reset_h).map(|h| self.now + h * HOUR)
                                                      .or_else(|| p.room.get("walled_until").and_then(Value::as_f64)) });
        }
        (out, unproven.into_iter().map(str::to_owned).collect())
    }

    /// Each judged pool's main-seat pace (`MainPace`): `judged` is (pool, its mode, its seen reading) in judging order,
    /// `mine` the family's working seats, `roster` who draws what. One pool: every working seat draws it.
    fn main_paces(&self, rooms: &[&Pool], judged: &[(&Pool, &str, &Pool)], mine: &[&Spender], roster: Option<&[&RosterSeat]>) -> Vec<MainPace> {
        let accounts = pool_accounts(self.s);
        let window = MAIN_PACE_WINDOW_S;
        let long = 86_400.0_f64;
        let read = |x: &Value| Some((x["window"].as_str()?.to_owned(), num(&x["pct_per_h"])?, num(&x["seconds"])?));
        judged.iter().map(|(p, mode, seen)| {
            let (mut seats, mut unknown) = (Vec::new(), Vec::new());
            for x in mine {
                let told = if judged.len() == 1 { Some(true) } else {
                    roster.and_then(|r| r.iter().find(|r| r.name == x.name)).and_then(|r| draws(r, p, &accounts))
                };
                match told {
                    Some(true) => seats.push(x.name.to_owned()),
                    Some(false) => {}
                    None => unknown.push(x.name.to_owned()),
                }
            }
            let pace = pace_window(p, window);
            let burn = pace.filter(|x| measured(x)).and_then(read);
            let day = pace_window(p, long).filter(|x| measured(x)).and_then(read);
            let why = match pace {
                None => Some(format!("no fold pace window of at least {}s", window as i64)),
                Some(x) if !measured(x) => Some(format!("its {} pace is not measured ({})", x["window"].as_str().unwrap_or("?"),
                                                         x["why"].as_str().unwrap_or("a floor"))),
                Some(_) => None,
            };
            let room = seen.remaining_pct.filter(|_| p.quota_known && p.floor().is_none()).map(|l| l + seen.credit_pct.unwrap_or_default());
            let (used_pct, even_used_pct) = cumulative_even_pace(p, rooms);
            let running = seats.iter().filter_map(|n| Some((n.clone(), mine.iter().find(|x| x.name == n)?.running?))).collect();
            MainPace { pool: p.name.clone(), account: pool_account(p, &accounts).map(str::to_owned), members: p.members.clone(),
                       mode: (*mode).to_owned(), seats, unknown, burn, day, running, room_pct: room, used_pct, even_used_pct,
                       refill: next_refill(p, rooms, self.now), why, shares: BTreeMap::new(), paced: BTreeMap::new(),
                       forecast_known: seen.forecast.known && seen.forecast.through.is_some_and(|t| t > self.now) }
        }).collect()
    }

    /// A free meter's lanes when its pace states none: the vendor plan constant (`subagent_cap.family_plan_lanes`)
    /// keyed by one of the meter's free words (`meter_models`, `swe-2-flash=7`: Devin's free model runs 7 concurrent
    /// subagents). A rate-limited meter at full room has no burn to divide and no dated reset to walk to, so its pace
    /// names no count, while its plan states one. A count the pace or a family budget stated, a wall, a reserve and an
    /// unread mode stand as they are.
    fn plan_filled(&self, p: &Pool, mode: &str, lanes: Option<i64>, why: String) -> (Option<i64>, String) {
        if lanes.is_some() || LOUD.contains(&mode) || mode == "UNKNOWN" || p.room.get("meter").and_then(Value::as_str) != Some(FREE_METER) {
            return (lanes, why);
        }
        let words = p.room.get("meter_models").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        match words.into_iter().find_map(|w| plan_lanes(w.trim(), self.s)) {
            Some((n, said)) => (i64::try_from(n).ok(), format!("plan constant {said}, the free meter's ({why})")),
            None => (lanes, why),
        }
    }

    fn step_lanes(&self, row: &mut Mode, last: &Value, jump: Option<&str>) {
        let (step, dwell) = (LANE_STEP_MAX as f64, MODE_MIN_DWELL_S);
        let had = last["lanes"].as_i64();
        let since = last["lanes_since"].as_f64().or_else(|| last["since"].as_f64());
        // A pool reading <= 0% left with 0 window lanes is at its wall/empty even under a standing mode override word:
        // drop to 0 immediately on the first reading, never hold prior lanes waiting for a second reading.
        let at_zero_wall = row.reading.is_some_and(|r| r <= 0.0) && row.window_lanes == Some(0);
        if at_zero_wall && !row.lanes_why.starts_with("family budget") {
            row.lanes = Some(0);
        }
        let exempt = LOUD.contains(&row.mode.as_str()) || row.mode == "UNKNOWN"
            || at_zero_wall
            || row.lanes_why.starts_with("family budget")
            // A mode word moves the lanes at once where it moved the mode; while it stands, its lanes step as any other's.
            || (!row.auto && last["mode"].as_str() != Some(row.mode.as_str()));
        // The size moves only on a reading that agrees with what we ran (crate::looptest), once its setting is on.
        let stopped = row.loop_test.as_ref().filter(|t| t.stops()).map(|t| t.said());
        if let (false, Some(had)) = (exempt, had) {
            let jump = jump.filter(|_| row.lanes.is_some_and(|n| n > had));
            match row.lanes {
                Some(n) if n != had && stopped.is_some() => {
                    row.lanes_why = format!("{had} held, not {n}: {}; {}", stopped.unwrap_or_default(), row.lanes_why);
                    row.lanes = Some(had);
                }
                None => {
                    row.lanes_why = format!("{had} held: the reading names no count ({}); lane step cap {LANE_STEP_MAX}", row.lanes_why);
                    row.lanes = Some(had);
                }
                Some(n) if n == had => {}
                Some(n) => match jump.filter(|_| (n - had).unsigned_abs() as f64 > step) {
                    Some(why) => row.events.push(("lane_jump".to_owned(), format!("lanes {had} -> {n} in one step: {why}"))),
                    None => {
                        let way = (n - had).signum();
                        let asked = last["lanes_asking_since"].as_f64().filter(|_| last["lanes_asking"].as_i64() == Some(way))
                            .unwrap_or(self.now);
                        (row.lanes_asking, row.lanes_asking_since) = (Some(way), Some(asked));
                        let second = if jump.is_some() { f64::NEG_INFINITY } else { asked + dwell };
                        let until = since.map_or(second, |t| second.max(t + dwell));
                        if self.now < until {
                            row.lanes_why = format!("{had} held until {}, then a step toward {n} (lane step cap {}, \
                                                     dwell {}s); {}", stamp(until), pct0(step), dwell as i64,
                                                    row.lanes_why);
                            row.lanes = Some(had);
                        } else {
                            let s = LANE_STEP_MAX;
                            let to = had + (n - had).clamp(-s, s);
                            if to != n {
                                row.lanes_why = format!("{had} -> {to}, a step toward {n} (lane step cap {s}); {}", row.lanes_why);
                            } else {
                                (row.lanes_asking, row.lanes_asking_since) = (None, None);
                            }
                            row.lanes = Some(to);
                        }
                    }
                },
            }
        }
        row.lanes_since = if row.lanes.is_some() && row.lanes == had { since } else { Some(self.now) };
    }

    fn refill_waste(&self, row: &Mode, seen: &Pool) -> Option<(i64, String)> {
        if LOUD.contains(&row.mode.as_str()) || row.mode == "UNKNOWN" || row.lanes_why.starts_with("family budget") {
            return None;
        }
        let (pct, at, who) = row.waste.as_ref()?;
        let (share, within) = (REFILL_WASTE_PCT, REFILL_WASTE_WITHIN_H);
        let cap = row.capacity_pct.filter(|c| *c > 0.0).unwrap_or(100.0);
        let to_refill = (at - self.now) / HOUR;
        if to_refill <= 0.0 || to_refill > within || 100.0 * pct / cap <= share {
            return None;
        }
        let max_age = 1800.0_f64;
        if row.read_at.is_none_or(|t| self.now - t > max_age) || !seen.quota_known || seen.floor().is_some() {
            return None;
        }
        // A long wall before the horizon outranks the waste; a brief one right before the refill is spent into.
        let short_wall = MODE_SHORT_WALL_H * HOUR;
        let fc = &seen.forecast;
        if fc.dry_at.is_some_and(|d| fc.through.is_none_or(|t| d < t && t - d > short_wall)) {
            return None;
        }
        let pace = row.paces.iter().find(|x| x.pool == row.pool)?;
        let (used, even) = (pace.used_pct?, pace.even_used_pct?);
        let rate = row.per_lane.filter(|r| *r > 0.0)?;
        if used >= even {
            return None;
        }
        let more = (pct / to_refill / rate).ceil().max(1.0) as i64;
        Some((more, format!("its walk strands {}% of {}% at {who}'s refill in {}, past capacity.mode.refill_waste_pct {} \
                             inside capacity.mode.refill_waste_within_h {}; {}% used where the reset-aware even pace has used \
                             {}%: {more} more lane{} at {rate:.2}%/h each spend it by the refill", pct0(*pct), pct0(cap),
                            hours(to_refill), pct0(share), pct0(within), pct0(used), pct0(even), if more == 1 { "" } else { "s" })))
    }

    fn stated(&self, family: &str, members: &[String], mode: &str, lanes: (Option<i64>, &str, &str, Option<&str>),
              budgets: &BTreeMap<String, Budget>, age_s: Option<f64>) -> (Option<i64>, String) {
        let words: Vec<String> = std::iter::once(family.split('@').next().unwrap_or(family))
            .chain(members.iter().map(String::as_str))
            .map(|f| family_word(f, self.s))
            .collect();
        let found: Vec<&Budget> = budgets
            .values()
            .filter(|b| b.state == State::Active && b.budget.is_some() && words.contains(&family_word(&b.family, self.s)))
            .collect();
        let (n, basis, why, missing) = lanes;
        match found.as_slice() {
            [b] => {
                let n = b.budget.unwrap_or_default();
                return (Some(n as i64), format!("family budget {}={n} in subagent_cap.family_lanes", b.family));
            }
            [_, _, ..] => {
                let names: Vec<&str> = found.iter().map(|b| b.family.as_str()).collect();
                return (None, format!("family budgets {} each govern part of it; no one number", names.join(", ")));
            }
            [] => {}
        }
        if mode == "UNKNOWN" {
            let why = Some(why).filter(|w| !w.is_empty()).unwrap_or("its reading did not read");
            return (None, format!("no family budget; missing: the pool's mode ({why})"));
        }
        let Some(n) = n else {
            if why.starts_with("no family budget") {
                return (None, why.to_owned());
            }
            let said: Vec<&str> = [Some(why).filter(|w| !w.is_empty()).or(Some("no lane count")), missing].into_iter().flatten().collect();
            return (None, format!("no family budget; missing: {}", said.join("; ")));
        };
        if LOUD.contains(&mode) || basis.starts_with("measured") || basis.starts_with("word:") {
            let aged = age_s.map_or_else(String::new, |a| format!("; reading {}m old", (a.max(0.0) as i64) / 60));
            return (Some(n), format!("{mode} pace: {basis}{aged}"));
        }
        (None, format!("no family budget, and the pace per lane is unmeasured ({}), so admission sets no number from this mode",
                       missing.unwrap_or("no measured burn per lane")))
    }
}

pub(crate) fn minute_epoch(u: &str) -> Option<f64> {
    fleetd_infra::time::basic_instant(u)
}

pub fn sense_state(p: &Pool, now: f64) -> Value {
    let room = &p.room;
    let reset_h = room.get("reset_h").and_then(num).or(p.reset_h);
    json!({
        "left_pct": room.get("left_pct").and_then(num).or(p.remaining_pct),
        "capacity_pct": room.get("capacity_pct").and_then(num).or(p.capacity_pct),
        "quota_known": room.get("quota_known") == Some(&Value::Bool(true)) || p.quota_known,
        "walled": walled_count(room),
        "at": now,
        "best_account": room.get("best_account").cloned().unwrap_or(Value::Null),
        "reset_at": reset_h.map(|h| now + h * HOUR),
        "accounts": account_lefts(room).into_iter().map(|(label, left)| (label, json!(left))).collect::<Map<String, Value>>(),
        // Each member's weekly reset stamp and the time that reading was taken, so a later reading can tell a week that
        // began anew from a date that passed, and a rolling date from a real early refill by its old read time.
        "account_resets": member_meters(p, now).into_iter()
            .map(|(label, reset, read)| (label, json!({"reset": reset, "at": read})))
            .collect::<Map<String, Value>>(),
        "account_count": account_count(p),
    })
}

/// [`sense_state`], keeping the last room read (`seen_left`), capacity, account count, account readings and reset over passes that do not read, so a refill that lands while a meter is silent is still seen without confusing an account count change for a refill.
pub fn carried_state(p: &Pool, prev: Option<&Value>, now: f64) -> Value {
    let mut state = sense_state(p, now);
    if state["quota_known"] != true || state["left_pct"].is_null() {
        if let Some(prev) = prev {
            let known = prev["quota_known"] == true;
            state["seen_left"] = prev[if known { "left_pct" } else { "seen_left" }].clone();
            state["seen_capacity"] = prev[if known { "capacity_pct" } else { "seen_capacity" }].clone();
            state["seen_account_count"] = prev[if known { "account_count" } else { "seen_account_count" }].clone();
            state["seen_accounts"] = prev[if known { "accounts" } else { "seen_accounts" }].clone();
            state["reset_at"] = prev["reset_at"].clone();
            state["account_resets"] = prev["account_resets"].clone();
        }
    }
    // A week that began anew before its date while the account is untouched is held back (no windfall told), but the
    // saved state must keep the OLD date beside the new one, so the next look still sees the move and tells it once the
    // account shows use. A date that has been rolling is not a week beginning anew: a rolling stamp is read + a window,
    // so it advances with every read and pinning the old date would make the login's first use page a refill that never
    // happened. A rolling date is recognised by its OLD stamp having been a restatement of the previous read too — a
    // real early refill onto a committed date has an old stamp far from the previous read plus a window, and is pinned.
    if let Some(prev) = prev {
        let tol = crate::publisher::RESET_TOLERANCE_S;
        let window = p.room.get("window_min").and_then(num).filter(|m| *m > 0.0).map_or(WEEK_S, |m| m * 60.0);
        let state_known = state["quota_known"] == true && !state["left_pct"].is_null();
        if let Some(before) = prev["account_resets"].as_object() {
            if let Some(resets) = state["account_resets"].as_object_mut() {
                for (label, reset, read) in member_meters(p, now) {
                    // A stored date is a bare number on the ledger written before this change, and an object carrying
                    // its read time after it; read both, so a week that began anew just after the upgrade is still told.
                    let Some(old) = before.get(label.as_str()) else { continue };
                    let was = num(old.get("reset").unwrap_or(old));
                    let old_read = old.get("at").and_then(num);
                    let Some(was) = was else { continue };
                    // A dated sample always uses its own read, never a later pass through a silent meter.
                    let was_rolling = old_read.is_some_and(|r| (was - (r + window)).abs() <= tol);
                    if reset - was > HOUR && was > now && !meter_dated(p, &label, reset, read, tol) && !was_rolling {
                        if !state_known { continue; }
                        let pin = match (old_read, read) {
                            (None, Some(at)) if (reset - (at + window)).abs() <= tol => {
                                let Some(held) = legacy_pin(prev, &label, old, was, (reset, at), window) else { continue };
                                held
                            }
                            _ => json!({"reset": was, "at": old_read}),
                        };
                        resets.insert(label, pin);
                    }
                }
            }
        }
    }
    state
}

/// An unused full-window sample after a legacy reset without a read time. None keeps the fresh sample.
/// A pass bounds the old sample from above; it never supplies a missing observation time.
fn legacy_pin(prev: &Value, label: &str, old: &Value, was: f64, (reset, at): (f64, f64), window: f64) -> Option<Value> {
    let tol = crate::publisher::RESET_TOLERANCE_S;
    let accounts = if prev["quota_known"] == true { "accounts" } else { "seen_accounts" };
    let mut pin = json!({"reset": was, "at": null});
    if num(&prev[accounts][label]) != Some(100.0) { return Some(pin) }
    // Even at the latest possible read a full window remained: the old unused stamp could not pass meter_dated.
    if old.is_number() && num(&prev["at"]).is_some_and(|pass| (was - (pass + window)).abs() <= tol) {
        return None;
    }
    // A later pass cannot date a stale sample. Retain the ambiguous pin until two distinct unused readings
    // advance together, not two looks at the same reading. A fixed new date still pages on use.
    if let Some(first) = old.get("unused") {
        if let Some((t, date)) = num(&first["at"]).zip(num(&first["reset"])) {
            if at - t > tol && reset - date > tol && ((reset - date) - (at - t)).abs() <= tol {
                return None;
            }
        }
        pin["unused"] = first.clone();
    } else {
        pin["unused"] = json!({"at": at, "reset": reset});
    }
    Some(pin)
}

/// How many accounts the pool counts in this reading (drawable fold accounts, else reset_walk accounts, else members,
/// else the room's integer count).
fn account_count(p: &Pool) -> Option<usize> {
    if let Some(arr) = p.room.get("fold").and_then(|f| f["accounts"].as_array()).filter(|a| !a.is_empty()) {
        return Some(arr.iter().filter(|a| crate::publisher::fold::drawable(a)).count());
    }
    if let Some(arr) = p.room.get("reset_walk").and_then(|w| w["accounts"].as_array()).filter(|a| !a.is_empty()) {
        return Some(arr.len());
    }
    if !p.members.is_empty() {
        return Some(p.members.len());
    }
    p.room.get("accounts").and_then(Value::as_u64).map(|n| n as usize)
}

/// Each account row's own week left, by its label (the pool's `members` are those labels): what a later reading compares
/// to say which account refilled. Includes walled (0%) accounts and falls back to drawable fold accounts.
fn account_lefts(room: &Map<String, Value>) -> Vec<(String, f64)> {
    let rows: Vec<(String, f64)> = room.get("account_rows").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|a| {
            let label = a["label"].as_str().filter(|l| !l.is_empty())?.to_owned();
            let left = num(&a["left_pct"]).or_else(|| num(&a["weekly_used_pct"]).map(|u| (100.0 - u).max(0.0)))?;
            Some((label, left))
        })
        .collect();
    if !rows.is_empty() {
        return rows;
    }
    room.get("fold").and_then(|f| f["accounts"].as_array()).into_iter().flatten()
        .filter(|a| crate::publisher::fold::drawable(a))
        .filter_map(|a| Some((a["label"].as_str().filter(|l| !l.is_empty())?.to_owned(), num(&a["left_pct"])?)))
        .collect()
}

fn meter_dated(p: &Pool, label: &str, reset: f64, read: Option<f64>, tol: f64) -> bool {
    let rows = ["account_rows", "reset_walk", "fold"].iter().flat_map(|k| {
        p.room.get(*k).and_then(|r| r["accounts"].as_array().or_else(|| r.as_array())).into_iter().flatten()
    });
    let drew = rows.filter(|a| a["label"].as_str() == Some(label)).any(|a| {
        num(&a["used_pct"]).is_some_and(|u| u > 0.0)
            || num(&a["left_pct"]).or_else(|| num(&a["weekly_used_pct"]).map(|u| 100.0 - u)).is_some_and(|l| l < 100.0)
    });
    let window = p.room.get("window_min").and_then(num).filter(|m| *m > 0.0).map_or(WEEK_S, |m| m * 60.0);
    drew || read.is_none_or(|r| reset - r < window - tol)
}

fn reset_moves(p: &Pool, prev: Option<&Value>, now: f64, tol: f64) -> Vec<(String, f64, f64)> {
    let Some(before) = prev.and_then(|v| v["account_resets"].as_object()) else { return Vec::new() };
    member_meters(p, now).into_iter().filter_map(|(label, at, read)| {
        // A stored date is a bare number before the upgrade that gave it a read time, and an object after it.
        let was = match before.get(label.as_str()) {
            Some(Value::Object(old)) => old.get("reset").and_then(num)?,
            Some(v) => num(v)?,
            None => return None,
        };
        (at - was > HOUR && was > now && meter_dated(p, &label, at, read, tol)).then_some((label, was, at))
    }).collect()
}

/// The members whose own week this reading shows refilled since the last one (`prev`, a `sense_state`): each account row
/// whose left rose past `tol` over its last reading, or whose weekly reset moved as [`reset_moves`] says — a week that
/// began anew refilled its member though the room barely rose. A pool of one member names that member, the pool's
/// windfall being its own. None when no account reading attributes the refill.
fn refilled_members(p: &Pool, prev: Option<&Value>, tol: f64, now: f64, reset_tol: f64) -> Vec<String> {
    let before = prev.and_then(|v| {
        let key = if v["quota_known"] == true { "accounts" } else { "seen_accounts" };
        v[key].as_object()
    });
    let mut rose: Vec<String> = account_lefts(&p.room).into_iter()
        .filter(|(label, left)| before.and_then(|b| b.get(label)).and_then(num).is_some_and(|was| left - was > tol))
        .map(|(label, _)| label)
        .collect();
    for (label, _, _) in reset_moves(p, prev, now, reset_tol) {
        if !rose.contains(&label) {
            rose.push(label);
        }
    }
    if rose.is_empty() && p.members.len() == 1 {
        return p.members.clone();
    }
    rose
}

fn settle_windfalls(cx: &Ctx, family: &str, rooms: &[&Pool], last_states: &[Option<&Value>], readings: &[Vec<(String, String)>],
                    done: &mut Map<String, Value>) {
    let (s, now) = (cx.s, cx.now);
    let windfall = |i: &usize| readings[*i].iter().any(|(k, _)| k == "windfall");
    let pools: Vec<usize> = (0..rooms.len()).filter(windfall).collect();
    if pools.is_empty() {
        return;
    }
    let tolerance = MODE_SHORT_WALL_H * HOUR;
    let band = MODE_BAND_TOL_PCT;
    let declared = cx.declared(rooms);
    let target = |key: &str| key.rsplit_once(':').map_or("", |t| t.0).to_owned();
    let account = |key: &str| target(key).split_once(':').map(|t| t.1.to_owned()).filter(|a| !a.is_empty());
    let open = |key: &str, count: i64, until: f64, done: &Map<String, Value>| {
        family_word(target(key).split(':').next().unwrap_or_default(), s) == family && now < until
            && done.get(key).and_then(Value::as_i64).unwrap_or(0) < count
    };
    let bump = |key: &str, done: &mut Map<String, Value>| {
        let had = done.get(key).and_then(Value::as_i64).unwrap_or(0);
        done.insert(key.to_owned(), json!(had + 1));
    };
    let mut settled = false;
    for i in pools {
        let p = rooms[i];
        for member in refilled_members(p, last_states[i], band, now, crate::publisher::RESET_TOLERANCE_S) {
            let named = declared.iter().find(|(key, (count, until, _))| open(key, *count, *until, done) && account(key).is_some_and(|a| {
                let a = pool_member(rooms, &a, *until, tolerance, now)
                    .or_else(|| past_refill(rooms, &a, *until, tolerance, now).map(|p| p.member)).unwrap_or(a);
                member_key(p, &a) == member_key(p, &member)
            }));
            if let Some((key, _)) = named {
                bump(&key.clone(), done);
                settled = true;
            }
        }
    }
    if !settled {
        let unnamed = declared.iter().find(|(key, (count, until, _))| account(key).is_none() && open(key, *count, *until, done));
        if let Some((key, _)) = unnamed {
            bump(&key.clone(), done);
        }
    }
}

pub fn sense_with_prev(p: &Pool, prev: Option<&Value>, s: &Settings, now: f64) -> Vec<(String, String)> {
    let cx = Ctx { s, rows: table(s), now };
    let mut out = cx.reading_events(p, prev);
    out.extend(cx.overspend(p).map(|w| ("overspend".to_owned(), w)));
    out
}

/// The room the family's mode counts beside `p`'s own reading, for the pool line (crate::board): the break-even on
/// the promised-adjusted forecast and that forecast's overspend, or None when `m` counts no promised room.
pub fn counted(p: &Pool, m: &Mode, pools: &[Pool], s: &Settings, now: f64) -> Option<(Option<f64>, Option<String>)> {
    if m.promised_pct == 0.0 || !m.pools.contains(&p.name) {
        return None;
    }
    let cx = Ctx { s, rows: table(s), now };
    let rooms: Vec<&Pool> = pools.iter().filter(|q| family_word(&q.family, s) == family_word(&p.family, s)).collect();
    let seen = cx.seen(p, &m.family, &Value::Object(m.applied.clone()), &rooms);
    Some((seen.pool.forecast.break_even, cx.overspend(&seen.pool)))
}

pub fn sense(p: &Pool, s: &Settings, now: f64) -> Vec<(String, String)> {
    sense_with_prev(p, None, s, now)
}

/// Whether any mode family groups more than one pool (so `_spent_pools` may exclude unspent pools).
pub fn has_multi_pool(pools: &[Pool], s: &Settings) -> bool {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for p in pools {
        if p.room.contains_key("weekly_view") { continue; }
        let home = p.homed.then_some(p.project.as_deref()).flatten();
        if !matches!(p.scope.as_deref(), None | Some("shared")) && home.is_none() {
            continue;
        }
        let mut family = family_word(p.provider.as_deref().unwrap_or(&p.family), s);
        if let Some(project) = home {
            family = format!("{family}@{project}");
        }
        let n = counts.entry(family).or_default();
        *n += 1;
        if *n >= 2 {
            return true;
        }
    }
    false
}

pub fn modes(root: &std::path::Path, pools: &[Pool], seats: &[Spender], prev: Result<&BTreeMap<String, Value>, &str>,
             budgets: &BTreeMap<String, Budget>, s: &Settings, now: f64) -> BTreeMap<String, Mode> {
    modes_with_roster(root, pools, seats, None, prev, budgets, s, now)
}

#[allow(clippy::too_many_arguments)]
pub fn modes_with_roster(root: &std::path::Path, pools: &[Pool], seats: &[Spender], roster: Option<&[RosterSeat]>,
                         prev: Result<&BTreeMap<String, Value>, &str>, budgets: &BTreeMap<String, Budget>,
                         s: &Settings, now: f64) -> BTreeMap<String, Mode> {
    modes_with_lanes(root, pools, seats, roster, prev, budgets, None, s, now)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn modes_with_lanes(root: &std::path::Path, pools: &[Pool], seats: &[Spender], roster: Option<&[RosterSeat]>,
                               prev: Result<&BTreeMap<String, Value>, &str>, budgets: &BTreeMap<String, Budget>,
                               lane_samples: Option<&crate::reading::FamilyLaneSamples>,
                               s: &Settings, now: f64) -> BTreeMap<String, Mode> {
    EVALUATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let next = thread_evaluations() + 1;
    THREAD_EVALUATIONS.with(|n| n.set(next));
    judge_with_lanes(root, pools, seats, roster, prev, budgets, lane_samples, s, now, None)
}

/// The measured room baseline held at the last mode edge (`hold_room`), or `None` when absent or synthetic.
/// Legacy ledger rows written on `UNKNOWN` defaulted an absent room to `0.0`; rejecting any `hold_room` on `UNKNOWN`
/// prevents a fictional `0% -> X%` numeric escape on recovery after reload.
pub(crate) fn edge_hold_room(row: &Value) -> Option<f64> {
    if row["mode"].as_str() == Some("UNKNOWN") {
        return None;
    }
    row["hold_room"].as_f64()
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn judge(root: &std::path::Path, pools: &[Pool], seats: &[Spender], roster: Option<&[RosterSeat]>,
         prev: Result<&BTreeMap<String, Value>, &str>, budgets: &BTreeMap<String, Budget>,
         s: &Settings, now: f64, unread: Option<&mut BTreeMap<String, f64>>) -> BTreeMap<String, Mode> {
    judge_with_lanes(root, pools, seats, roster, prev, budgets, None, s, now, unread)
}

/// A free meter's measured share of the hour for a family's pools, or None: a pool whose meter is paid has a speed and
/// needs no wall reading, and a seat whose rest record did not read leaves the share UNKNOWN (never a clean hour).
///
/// The seats whose walls count are the pool's own — `declared_seats` the board names on the line, else the pool's
/// members, else the family's spenders (`mine`). Reading only `mine` read no wall at all on the live free devin meter:
/// its room names `demodc` in `declared_seats` while the memos carry no spender under that name, so the
/// walls listed "none" though the record held one.
fn free_share_of(rooms: &[&Pool], mine: &[&Spender], root: &std::path::Path, _s: &Settings, now: f64) -> Option<FreeShare> {
    let mut free = rooms.iter().filter(|p| p.room.get("meter").and_then(Value::as_str) == Some(FREE_METER)).peekable();
    // Every family is judged on every tick: one with no free meter reads nothing.
    free.peek()?;
    let dir = fleetd_seats::lifecycle::rest_dir(root);
    free.find_map(|p| {
        let seats: Vec<String> = p.room.get("declared_seats").and_then(Value::as_array).map_or_else(
            || p.members.clone(),
            |a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>())
            .into_iter().chain(mine.iter().map(|x| x.name.to_owned())).collect::<BTreeSet<_>>().into_iter().collect();
        free_meter_share(&dir, &seats, now, FREE_WORKED_WINDOW_S, FREE_WALL_WINDOW_S)
    })
}

/// Whose tokens a family's pool pays for (`looptest::Scope`): a homed pool its project's and its seats', the shared pool
/// everybody's but the homed projects'.
fn loop_scope(root: &std::path::Path, project: Option<&str>, not_projects: &[String], seats: &[Spender], roster: Option<&[RosterSeat]>) -> crate::looptest::Scope {
    let projects: Vec<String> = project.map_or_else(|| not_projects.to_vec(), |own| vec![own.to_owned()]);
    let homed = |p: Option<&str>| p.is_some_and(|p| projects.iter().any(|n| n == p));
    let seats = seats.iter().filter(|x| homed(x.project)).map(|x| x.name.to_owned())
        .chain(roster.into_iter().flatten().filter(|x| homed(x.project.as_deref())).map(|x| x.name.clone())).collect();
    let paths = if projects.is_empty() { Default::default() } else { crate::looptest::project_paths(root) };
    crate::looptest::Scope { projects, seats, paths, homed: project.is_some() }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn judge_with_lanes(root: &std::path::Path, pools: &[Pool], seats: &[Spender], roster: Option<&[RosterSeat]>,
                               prev: Result<&BTreeMap<String, Value>, &str>, budgets: &BTreeMap<String, Budget>,
                               lane_samples: Option<&crate::reading::FamilyLaneSamples>,
                               s: &Settings, now: f64, mut unread: Option<&mut BTreeMap<String, f64>>) -> BTreeMap<String, Mode> {
    let cx = Ctx { s, rows: table(s), now };
    let mut by_family: BTreeMap<String, Vec<&Pool>> = BTreeMap::new();
    let mut homed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for p in pools {
        if p.room.contains_key("weekly_view") { continue; }
        let home = p.homed.then_some(p.project.as_deref()).flatten();
        if !matches!(p.scope.as_deref(), None | Some("shared")) && home.is_none() {
            continue;
        }
        let mut family = family_word(p.provider.as_deref().unwrap_or(&p.family), s);
        if let Some(project) = home {
            homed.entry(family.clone()).or_default().push(project.to_owned());
            family = format!("{family}@{project}");
        }
        by_family.entry(family).or_default().push(p);
    }
    let mut out = BTreeMap::new();
    for (family, rooms) in &by_family {
        let project = rooms[0].homed.then(|| rooms[0].project.clone()).flatten();
        let base = family.split('@').next().unwrap_or(family);
        let mut not_projects = if project.is_some() { vec![] } else { homed.get(base).cloned().unwrap_or_default() };
        not_projects.sort();
        not_projects.dedup();
        let fam_samples = family_lane_series(lane_samples, base, project.as_deref(), &not_projects);
        let mut weekly = if base == "antigravity" { weekly_budget(rooms, s, now) } else { None };
        if let Some(pool) = weekly.as_mut().filter(|_| !fam_samples.is_empty()) {
            if let Some(mb) = weekly_marginal_burn(rooms, &fam_samples, s, now) {
                pool.room.insert("marginal_burn".into(), json!({
                    "base_pct_h": mb.base_pct_h,
                    "slope_pct_h": mb.slope_pct_h,
                    "windows": mb.windows,
                    "min_lanes": mb.min_lanes,
                    "max_lanes": mb.max_lanes,
                }));
            }
        }
        let weekly_group = rooms[0].room.get("quota_group").and_then(Value::as_str).filter(|group| {
            base == "antigravity" && rooms.len() > 1 && !group.is_empty() && rooms.iter().all(|p| {
                !p.homed && p.room.contains_key("account") && p.room.get("quota_group").and_then(Value::as_str)
                    .is_some_and(|g| g.eq_ignore_ascii_case(group))
            })
        });
        let incomplete_week = weekly_group.is_some() && weekly.is_none();
        let accounts = rooms;
        let shared = weekly.as_ref().map(|pool| [pool]);
        let rooms = shared.as_ref().map_or(rooms.as_slice(), |p| p.as_slice());
        let mut members: Vec<String> = rooms.iter().flat_map(|r| r.members.clone()).collect();
        members.sort();
        members.dedup();
        let all_mine: Vec<&Spender> = seats.iter().filter(|x| spends(x, base, &members, project.as_deref(), &not_projects, s)).collect();
        let primary_groups: BTreeSet<String> = accounts
            .iter()
            .filter_map(|p| p.room.get("quota_group").and_then(Value::as_str).filter(|g| !g.is_empty()).map(str::to_lowercase))
            .collect();
        let all_primary_grouped = !primary_groups.is_empty()
            && accounts.iter().all(|p| p.room.get("quota_group").and_then(Value::as_str).is_some_and(|g| !g.is_empty()));
        let mine: Vec<&Spender> = if base == "antigravity" && all_primary_grouped {
            all_mine
                .iter()
                .copied()
                .filter(|x| {
                    !roster.is_some_and(|r| {
                        r.iter().any(|rs| {
                            rs.name == x.name
                                && rs
                                    .antigravity_group
                                    .as_deref()
                                    .filter(|g| !g.is_empty())
                                    .is_some_and(|g| !primary_groups.contains(&g.to_lowercase()))
                        })
                    })
                })
                .collect()
        } else {
            all_mine.clone()
        };
        let counts: Vec<i64> = mine.iter().filter_map(|x| x.running).collect();
        let used = (!counts.is_empty()).then(|| counts.iter().copied().fold(0i64, i64::saturating_add));
        let spenders = mine.len() as i64;
        let refused: Vec<(String, String)> = mine.iter().filter_map(|x| x.refused.map(|r| (x.name.to_owned(), r.to_owned()))).collect();
        let free_share = free_share_of(rooms, &mine, root, s, now);
        let last_row = prev.ok().and_then(|p| p.get(family)).cloned().unwrap_or(Value::Null);
        let last_states: Vec<Option<&Value>> = rooms.iter().map(|p| {
            last_row["states"].get(&p.name).filter(|v| truthy(v))
                .or_else(|| (rooms.len() == 1 && last_row["pool"].as_str().is_none_or(|n| n == p.name)).then_some(&last_row["state"]))
        }).collect();
        let readings: Vec<Vec<(String, String)>> = rooms.iter().zip(&last_states).map(|(p, state)| cx.reading_events(p, *state)).collect();
        let mut done = last_row["applied"].as_object().cloned().unwrap_or_default();
        settle_windfalls(&cx, family, rooms, &last_states, &readings, &mut done);
        let done_map = done.clone();
        let done = Value::Object(done);
        let mut judged: Vec<_> = rooms
            .iter()
            .zip(readings)
            .map(|(p, mut events)| {
                let seen = cx.seen(p, family, &done, rooms);
                // A sibling's pane burn cannot prove an overspend of an unread week.
                let over = if incomplete_week { None } else { cx.overspend(&seen.pool) };
                events.extend(over.clone().map(|w| ("overspend".to_owned(), w)));
                let (mode, why, auto, until) = cx.mode_of(p, &seen.pool, family, over.as_deref(), &refused, mine.len());
                let (lanes, per_lane) = if mode == "UNKNOWN" {
                    ((None, String::new(), why.clone(), None), None)
                } else {
                    let cost = cx.per_lane(&seen.pool, used, spenders, &fam_samples);
                    let rate = (cost.0 > 0.0).then_some(cost.0);
                    (cx.window_lanes(&seen.pool, &mode, until, spenders, cost), rate)
                };
                let pace = if mode == "UNKNOWN" { None } else { cx.allowed(&seen.pool, &mode, until).0 };
                let rank = match mode.as_str() { "WALLED" => (0, 0.0), "UNKNOWN" => (9, 0.0), _ => (1, pace.unwrap_or(f64::INFINITY)) };
                (rank, p, mode, why, auto, lanes, seen, events, until, pace, per_lane)
            })
            .collect();
        judged.sort_by(|a, b| a.0 .0.cmp(&b.0 .0).then(a.0 .1.total_cmp(&b.0 .1)).then(a.1.name.cmp(&b.1.name)));
        let fam_roster: Option<Vec<&RosterSeat>> = roster.map(|r| {
            r.iter()
                .filter(|x| spends_parts(x.family.as_deref(), x.project.as_deref(), base, &members, project.as_deref(), &not_projects, s, true))
                .collect()
        });
        let jpools: Vec<&Pool> = judged.iter().map(|j| *j.1).collect();
        let working: Vec<&str> = mine.iter().map(|x| x.name).collect();
        let (bound_idx, mut unspent, unbound) = spent_pools(&jpools, fam_roster.as_deref(), &working, s);
        // When the joint week goes unread, normal ranking prefers a healthy sibling. Its rate and
        // lane count cannot stand in for the whole week, even when both logins have working seats.
        let missing_week = if incomplete_week && !LOUD.contains(&judged[bound_idx].2.as_str()) {
            judged.iter().position(|j| j.2 == "UNKNOWN" && !j.1.quota_known)
        } else { None };
        let bound_idx = missing_week.unwrap_or(bound_idx);
        if missing_week.is_some() { unspent.retain(|n| n != &jpools[bound_idx].name); }
        let paced: Vec<(&Pool, &str, &Pool)> = judged.iter().map(|j| (*j.1, j.2.as_str(), &j.6.pool)).collect();
        let paces = cx.main_paces(rooms, &paced, &mine, fam_roster.as_deref());
        let mut events: Vec<(String, String)> = judged.iter().flat_map(|j| j.7.clone()).collect();
        let held = |name: &str| last_row["states"].get(name).filter(|v| truthy(v));
        let mut states: Map<String, Value> = judged.iter()
            .map(|j| (j.1.name.clone(), carried_state(j.1, held(&j.1.name), now))).collect();
        let pool_names: Vec<String> = judged.iter().map(|j| j.1.name.clone()).collect();
        // A refill is each account's own, whether or not the accounts read as one week this pass: the joint pool's rise is
        // those accounts' said again.
        if weekly.is_some() {
            events.retain(|e| e.0 != "windfall");
            for p in accounts {
                events.extend(cx.reading_events(p, held(&p.name)).into_iter().filter(|e| e.0 == "windfall"));
                states.insert(p.name.clone(), carried_state(p, held(&p.name), now));
            }
        }
        let (_, room, mode, mut why, auto, lanes, seen, _, until, pace, per_lane) = judged[bound_idx].clone();
        // Each pool judges the same family declarations. Report the notes we actually publish, once per promise.
        events.extend(seen.notes.iter()
            .filter(|n| owes_promise_event(n))
            .map(|n| ("promise".to_owned(), n.clone())));
        if judged.len() > 1 {
            let rest: Vec<String> = judged.iter().enumerate().filter(|(i, _)| *i != bound_idx).map(|(_, j)| {
                let note = if unspent.iter().any(|u| u == &j.1.name) { format!("{UNSPENT_WHY}{}", unbound_said(&unbound)) } else { String::new() };
                format!("{} {}{note}", j.1.name, j.2)
            }).collect();
            why = format!("{why} ({} binds, of {} pools: {})", room.name, judged.len(), rest.join(", "));
        }
        if weekly.is_some() {
            if let (Some(rate), Some(burn), Some(left), Some(cap)) = (pace, room.burn_pct_h, room.remaining_pct, room.capacity_pct) {
                why.push_str(&format!("; weekly {left:.1}% of {cap:.0}% left, burn {burn:.2}%/h, allowed {rate:.2}%/h"));
                if let Some((_, from)) = cx.refill_pace(&seen.pool).filter(|next| next.0 + 1e-9 >= rate) {
                    why.push_str(&format!(" ({from})"));
                }
                if let Some(five) = five_hour_note(&room.room, now) {
                    why.push_str(&format!("; {five}"));
                }
            }
        }
        let age = room.measured_at.map(|t| now - t);
        let (n, basis, lwhy, missing) = &lanes;
        let (stated, stated_why) = cx.stated(family, &members, &mode, (*n, basis, lwhy, missing.as_deref()), budgets, age);
        let (stated, stated_why) = cx.plan_filled(room, &mode, stated, stated_why);
        let stated = match (free_share.as_ref(), stated) {
            (Some(share), Some(n)) if room.room.get("meter").and_then(Value::as_str) == Some(FREE_METER) =>
                free_lanes_step(share, n, now),
            _ => stated,
        };
        let since = match last_row["since"].as_f64() {
            Some(t) if last_row["mode"].as_str() == Some(mode.as_str()) => t,
            _ => now,
        };
        let mut extra_views_owned: Vec<(&Pool, Seen)> = Vec::new();
        if base == "antigravity" && missing_week.is_none() {
            if let Some(roster) = fam_roster.as_deref() {
                let detail_pools: Vec<Pool> = pools
                    .iter()
                    .filter(|p| {
                        !p.homed
                            && !p.room.contains_key("weekly_view")
                            && p.scope.as_deref() == Some("detail")
                            && family_word(p.provider.as_deref().unwrap_or(&p.family), s) == "antigravity"
                            && p.room
                                .get("quota_group")
                                .and_then(Value::as_str)
                                .is_some_and(|g| !g.is_empty() && !primary_groups.contains(&g.to_lowercase()))
                    })
                    .cloned()
                    .collect();
                if !detail_pools.is_empty() {
                    let mut seen_names: BTreeSet<String> = judged.iter().map(|j| j.1.name.clone()).collect();
                    for seat in roster {
                        let Some(grp) = seat.antigravity_group.as_deref().filter(|g| !g.is_empty()) else { continue };
                        if primary_groups.contains(&grp.to_lowercase()) {
                            continue;
                        }
                        if let Ok(bound) = agy_seat_bound_pool(seat, None, &detail_pools, s) {
                            if seen_names.insert(bound.name.clone()) {
                                if let Some(orig) = pools.iter().find(|p| p.name == bound.name) {
                                    let peers: Vec<&Pool> = pools
                                        .iter()
                                        .filter(|p| {
                                            !p.homed
                                                && p.room
                                                    .get("quota_group")
                                                    .and_then(Value::as_str)
                                                    .is_some_and(|g| g.eq_ignore_ascii_case(grp))
                                        })
                                        .collect();
                                    let ep_seen = cx.seen(orig, family, &done, &peers);
                                    extra_views_owned.push((orig, ep_seen));
                                }
                            }
                        }
                    }
                }
            }
        }
        let has_extra_views = !extra_views_owned.is_empty();
        let (by_pool, unproven) = if missing_week.is_some() || (judged.len() + extra_views_owned.len()) < 2 {
            Default::default()
        } else {
            match fam_roster.as_deref() {
                None => Default::default(),
                Some(roster) => {
                    let mut views: Vec<JudgedPool> = judged.iter().map(|j| (*j.1, &j.6.pool, j.7.clone())).collect();
                    for (ep, ep_seen) in &extra_views_owned {
                        views.push((*ep, &ep_seen.pool, Vec::new()));
                    }
                    let binding = (room.name.as_str(), mode.as_str(), stated);
                    cx.pool_views(family, &views, &all_mine, roster, &members, budgets, binding)
                }
            }
        };
        let sync_primary_view = |row: &mut Mode| {
            if judged.len() == 1 && has_extra_views {
                if let Some(view) = row.by_pool.get_mut(&row.pool) {
                    view.mode.clone_from(&row.mode);
                    view.why.clone_from(&row.why);
                    view.lanes = row.lanes;
                    view.lanes_why.clone_from(&row.lanes_why);
                    view.window_lanes = row.window_lanes;
                    view.window_basis.clone_from(&row.basis);
                    view.read_at = row.read_at;
                }
            }
        };
        let read_pct = room.remaining_pct.filter(|_| room.quota_known);
        let reading = read_pct.map(|left| left + room.credit_pct.unwrap_or_default());
        let row = Mode { family: family.clone(), pool: room.name.clone(), weekly_group: weekly_group.map(str::to_owned),
                         unspent, mode: mode.clone(), why, auto, lanes: stated,
                         lanes_why: stated_why, used, members: members.clone(), project: project.clone(),
                         not_projects: not_projects.clone(), held: false, pending: None, since, at: now,
                         read_pct, promised_pct: seen.points, promised_notes: seen.notes,
                         aged_drawn_pct: seen.drawn, aged_drawn_why: seen.drawn_why, events,
                         applied: done_map, state: sense_state(room, now),
                         lead_model: row_of(&cx.rows, &mode).and_then(|r| r.lead_model.clone()),
                         until, pools: pool_names, states, basis: basis.clone(), pace, window_lanes: *n, per_lane,
                         reading,
                         source: Some(match room.room.get("source").and_then(Value::as_str) {
                             Some(src) => format!("{} ({src})", room.name),
                             None => room.name.clone(),
                         }).filter(|t| !t.is_empty()),
                         read_at: room.measured_at.or(room.age_s.map(|a| now - a)),
                         burn_pct_h: room.burn_pct_h, capacity_pct: room.capacity_pct,
                         dry_at: seen.pool.forecast.dry_at, dry_known: seen.pool.forecast.known,
                         reset_at: room.reset_h.or(room.pace_reset_h).map(|h| now + h * HOUR), by_pool, unproven, paces, pool_view: None,
                         pending_since: None, lanes_since: None, lanes_asking: None, lanes_asking_since: None,
                         free_share,
                         waste: soonest_waste(&seen.pool),
                         loop_test: crate::looptest::of(root, base, accounts, &loop_scope(root, project.as_deref(), &not_projects, seats, roster),
                                                            &fam_samples, &last_row["loop_test"], s, now) };
        let waste = cx.refill_waste(&row, &seen.pool);
        let last = match prev {
            Ok(prev) => prev.get(family).cloned().unwrap_or(Value::Null),
            Err(why) if row.mode != "RESERVED" => {
                let why = format!("its hold is UNKNOWN: the modes ledger {why}; unheld it reads {} ({})", row.mode, row.why);
                let mut unknown = Mode { mode: "UNKNOWN".into(), lanes: None, lanes_why: why.clone(), why, ..row };
                sync_primary_view(&mut unknown);
                out.insert(family.clone(), unknown);
                continue;
            }
            Err(_) => Value::Null,
        };
        let last_mode = last["mode"].as_str();
        // The account meter already held its last good sample up to the freshness bound. Neither
        // ledger timer may extend a spending decision past it. Keep wall, empty and reserve holds.
        if base == "antigravity" && mode == "UNKNOWN" && !room.quota_known && room.room.contains_key("account")
            && last_mode.is_some_and(|m| !LOUD.contains(&m)) {
            let mut row = row;
            sync_primary_view(&mut row);
            out.insert(family.clone(), row);
            continue;
        }
        let held_lanes = |m: &str| {
            let basis = last["basis"].as_str().unwrap_or_default();
            let why = last["lanes_why"].as_str().unwrap_or_default();
            cx.stated(family, &members, m, (last["lanes"].as_i64(), basis, why, None), budgets, None)
        };
        // A held row is on the ledger too (its dwell's clock): its why is the reading that set the mode, without the hold.
        let last_why = last["why"].as_str().map_or("None", |w| w.split("; held: ").next().unwrap_or(w));
        let hold = MODE_UNKNOWN_HOLD_S;
        // A reading that fails is not yet a change of mode: within capacity.mode.unknown_hold_s of the family's first unread
        // reading it keeps its last known mode (a reader with no unread clock holds from now); past it UNKNOWN is the edge.
        let first = if mode == "UNKNOWN" && auto { unread.as_deref_mut().map_or(Some(now), |u| Some(*u.entry(family.clone()).or_insert(now))) } else {
            if let Some(u) = unread.as_deref_mut() {
                u.remove(family);
            }
            None
        };
        let reserve_held = mode == "UNKNOWN" && auto && last_mode == Some("RESERVED") && cx.hard_reserve(family).is_some();
        // A FLOOR HOLDS LONGER: one account's pane-host reading went stale past its bound, the producer read the quota
        // UNKNOWN, and past the hold above the family read UNKNOWN while its pool line printed the read accounts' room. A
        // pool whose unread members were all read before (`Pool::floor_read`) is a reading in part: the last full-read
        // mode holds for `capacity.mode.floor_hold_s`, its lanes the last row's (never more than that reading gave), and
        // says the floor. A never-read member holds no longer.
        let floor_hold = MODE_FLOOR_HOLD_S;
        let floor = room.floor_read.as_ref().filter(|_| mode == "UNKNOWN" && auto && floor_hold > hold);
        if let Some(first) = first.filter(|f| reserve_held || now - f < hold || (floor.is_some() && now - f < floor_hold)) {
            let mut held = match last_mode.filter(|m| *m != "UNKNOWN") {
                Some(m) => {
                    let (lanes, lanes_why) = held_lanes(m);
                    Mode { mode: m.to_owned(), auto: last["auto"].as_bool().unwrap_or(true), lanes, lanes_why, held: true,
                           since: last["since"].as_f64().unwrap_or(now),
                           why: match floor.filter(|_| !reserve_held) {
                               Some((pct, who)) => format!("{last_why}; held: its reading is a floor, {}% in the accounts it read and {} \
                                                            unread, {}s of {}s ({})", pct0(*pct), who.join(", "),
                                                           (now - first) as i64, floor_hold as i64, row.why),
                               None => format!("{last_why}; held: its reading unread {}s of {}s{} ({})", (now - first) as i64, hold as i64,
                                               if reserve_held { ", and a hard reserve never lifts on an unread meter" } else { "" }, row.why),
                           }, ..row }
                }
                None => Mode { held: true, ..row },
            };
            sync_primary_view(&mut held);
            out.insert(family.clone(), held);
            continue;
        }
        let (min_hold, escape) = (MODE_MIN_HOLD_S, MODE_MIN_HOLD_ESCAPE_PCT);
        let dwell = MODE_MIN_DWELL_S;
        let hold_room = edge_hold_room(&last);
        let involves_unknown = last_mode == Some("UNKNOWN") || mode == "UNKNOWN";
        let escaped = (!involves_unknown).then_some(())
            .and_then(|_| hold_room.zip(reading))
            .filter(|(h, r)| escape > 0.0 && (r - h).abs() > escape)
            .map(|(h, r)| format!("the room moved {}% -> {}% since the last edge, past capacity.mode.min_hold_escape_pct {}", pct0(h), pct0(r), pct0(escape)));
        // A refill lets the mode recompute at once, but never accelerates a lane cut.
        let refill = row.events.iter().find(|e| e.0 == "windfall").map(|e| format!("a refill: {}", e.1));
        let escaped = escaped.or_else(|| refill.clone().filter(|_| !involves_unknown));
        // Only lane increases can skip the step on a refill: the room ROSE past the escape since the last row (a reset, a
        // refill). A room that drained since the last mode edge is the pace the step bounds, never a jump.
        let refilled = match (last["read_pct"].as_f64().filter(|_| last_mode != Some("UNKNOWN")), read_pct) {
            (Some(was), Some(left)) if escape > 0.0 && left - was > escape => Some(format!(
                "the room rose {}% -> {}% since the last row (a refill or a reset), past capacity.mode.min_hold_escape_pct {}",
                pct0(was), pct0(left), pct0(escape))),
            _ => None,
        }.or(refill);
        // Room a status line brings back is no refill: with one counted in the pool, a rise takes the ordinary step.
        let lined = accounts.iter().any(|p| p.room.get("fold").and_then(|f| f["accounts"].as_array()).into_iter().flatten()
            .any(|a| a["source"] == crate::statusreading::SOURCE));
        let refilled = refilled.filter(|_| !lined);
        let since = last["since"].as_f64();
        let mut row = row;
        if let (Some(m), Some(since)) = (last_mode, since) {
            // A move waits on two clocks: capacity.mode.min_hold_s after the last edge, and the dwell: the reading must have
            // said the new mode at every pass for capacity.mode_min_dwell_s (its `pending_since`, on the ledger row), so a
            // pace that swings across a threshold hour to hour moves the mode at most once a dwell. A wall, an empty pool and
            // a reserve never wait the dwell, nor does leaving one, nor a move to or from UNKNOWN (its own holds,
            // capacity.mode.unknown_hold_s, floor_hold_s and the hard-reserve hold, already time it — never
            // capacity.mode.min_hold_s or a fictional drain to 0%); leaving WALLED when this pass finds no refusal skips
            // capacity.mode.min_hold_s too (a wall's end is a dated fact, not a borderline reading); a room that jumped (a
            // refill, a reset) waits neither clock, said. An explicit override word (`capacity.mode_words`, `auto == false`)
            // is an operator decision, not a reading swing, so entering or leaving one skips both hold clocks; pure automatic
            // transitions keep both.
            let word_edge = !auto || last["auto"].as_bool() == Some(false);
            if m != mode && escaped.is_none() && !word_edge {
                let from = last["pending_since"].as_f64().filter(|_| last["pending_mode"].as_str() == Some(mode.as_str())).unwrap_or(now);
                let hold_until = if mode == "RESERVED" || involves_unknown || (m == "WALLED" && refused.is_empty()) {
                    f64::NEG_INFINITY
                } else {
                    since + min_hold
                };
                let dwells = [m, mode.as_str()].iter().all(|x| !LOUD.contains(x) && *x != "UNKNOWN");
                let dwell_until = if dwells { from + dwell } else { f64::NEG_INFINITY };
                let until = hold_until.max(dwell_until);
                if now < until {
                    let (lanes, lanes_why) = held_lanes(m);
                    let why = format!("{last_why}; held: {m} stays until at least {}; pending {mode}", stamp(until));
                    let mut held = Mode { mode: m.to_owned(), auto: last["auto"].as_bool().unwrap_or(auto), lanes,
                                          lanes_why, held: true, pending: Some(mode), pending_since: Some(from), why,
                                          since, lanes_since: last["lanes_since"].as_f64(),
                                          lanes_asking: last["lanes_asking"].as_i64(),
                                          lanes_asking_since: last["lanes_asking_since"].as_f64(), ..row };
                    sync_primary_view(&mut held);
                    out.insert(family.clone(), held);
                    continue;
                }
            }
            if let Some(why) = escaped.as_deref().filter(|_| m != mode && !word_edge) {
                row.events.push(("escape".to_owned(), format!("{m} -> {mode} without the dwell: {why}")));
            }
        }
        // Room the walk strands at a near refill lifts the count the step walks toward, by the lanes that room pays for.
        if let (Some((more, why)), Some(n)) = (waste, row.lanes) {
            row.lanes = Some(n.saturating_add(more));
            row.lanes_why = format!("{n} + {more} for the room its refill would strand ({why}); {}", row.lanes_why);
            row.events.push(("waste".to_owned(), why));
        }
        cx.step_lanes(&mut row, &last, refilled.as_deref());
        sync_primary_view(&mut row);
        out.insert(family.clone(), row);
    }
    out
}

pub fn clause(modes: &BTreeMap<String, Mode>, family: &str, project: Option<&str>, seat: Option<&str>, s: &Settings) -> Option<String> {
    let want = family_word(family, s);
    let rows = table(s);
    let who = seat;
    let seat = Spender { name: "", family: Some(&want), project, running: None, refused: None };
    modes.iter().find_map(|(fam, row)| {
        let row = seat_mode_row(row, who);
        let loud = LOUD.contains(&row.mode.as_str()) || row_of(&rows, &row.mode).is_some_and(|r| !r.quiet);
        let base = fam.split('@').next().unwrap_or(fam);
        (loud && spends(&seat, base, &row.members, row.project.as_deref(), &row.not_projects, s)).then(|| {
            let lanes = row.lanes.map_or_else(String::new, |n| format!(" {n} lanes"));
            format!("{want} {}{lanes} ({})", row.mode, row.why)
        })
    })
}

/// The mode rows of the pools `seat` of the family `want` ([`family_word`]) draws, each as that seat reads it.
fn drawn<'m>(modes: &'m BTreeMap<String, Mode>, want: &str, project: Option<&str>, seat: &str, s: &Settings) -> Vec<std::borrow::Cow<'m, Mode>> {
    let spender = Spender { name: "", family: Some(want), project, running: None, refused: None };
    modes.iter().map(|(fam, row)| (fam, seat_mode_row(row, Some(seat))))
        .filter(|(fam, row)| spends(&spender, fam.split('@').next().unwrap_or(fam), &row.members, row.project.as_deref(), &row.not_projects, s))
        .map(|(_, row)| row).collect()
}

/// The mode `seat` runs in now, the most constrained of the pools it draws, and why the pool is out of quota when that mode is one that spends nothing (WALLED, EMPTY, RESERVED).
pub fn seat_mode(modes: &BTreeMap<String, Mode>, family: &str, project: Option<&str>, seat: &str, s: &Settings) -> Option<(String, Option<String>)> {
    let table = table(s);
    let rank = |row: &Mode| match row.mode.as_str() {
        m if LOUD.contains(&m) => 0,
        "UNKNOWN" => 1,
        m if row_of(&table, m).is_some_and(|r| r.share < 1.0 || r.pace == "zero") => 2,
        _ => 3,
    };
    let row = drawn(modes, &family_word(family, s), project, seat, s).into_iter().min_by_key(|row| rank(row))?;
    let spent = LOUD.contains(&row.mode.as_str()).then(|| format!("{} is {} ({})", row.family, row.mode, row.why));
    Some((row.mode.clone(), spent))
}

/// Why `seat`'s family has no quota for work nobody asked for: the pool it draws is WALLED, EMPTY or RESERVED, or in a table
/// mode that runs under break-even (the shipped `sip`: `share` under 1, or `pace=zero`). None: a mode that spends to the
/// reset, or no mode row at all (no meter reads the family, so nothing paid is drawn). Err: its mode reads UNKNOWN. The
/// answer is the mode row itself: a routine review pick says its mode alone ("SIP").
pub fn rationed(modes: &BTreeMap<String, Mode>, family: &str, project: Option<&str>, seat: &str, s: &Settings) -> Result<Option<Mode>, String> {
    let want = family_word(family, s);
    let rows = table(s);
    let mut unread = None;
    for row in drawn(modes, &want, project, seat, s) {
        if LOUD.contains(&row.mode.as_str()) || row_of(&rows, &row.mode).is_some_and(|r| r.share < 1.0 || r.pace == "zero") {
            return Ok(Some(row.into_owned()));
        }
        if row.mode == "UNKNOWN" {
            unread = Some(format!("{want}'s mode is UNKNOWN ({})", row.why));
        }
    }
    unread.map_or(Ok(None), Err)
}

#[allow(clippy::too_many_arguments)]
pub fn family_budget(family: &str, project: Option<&str>, seat_name: Option<&str>, in_budget: impl Fn(&Budget) -> bool,
                     budgets: &BTreeMap<String, Budget>, modes: &BTreeMap<String, Mode>, s: &Settings) -> (Option<i64>, String) {
    let (n, why, _) = family_width(family, project, seat_name, in_budget, budgets, modes, s);
    (n, why)
}

#[allow(clippy::too_many_arguments)]
pub fn family_width(family: &str, project: Option<&str>, seat_name: Option<&str>, in_budget: impl Fn(&Budget) -> bool,
                    budgets: &BTreeMap<String, Budget>, modes: &BTreeMap<String, Mode>, s: &Settings)
                    -> (Option<i64>, String, Option<String>) {
    let want = family_word(family, s);
    for (name, b) in budgets {
        if let (State::Active, Some(n)) = (b.state, b.budget) {
            if in_budget(b) || family_word(name, s) == want {
                return (Some(n as i64), format!("family budget {name}={n} in subagent_cap.family_lanes"), None);
            }
        }
    }
    let seat = Spender { name: "", family: Some(&want), project, running: None, refused: None };
    for (fam, row) in modes {
        let row = seat_mode_row(row, seat_name);
        if spends(&seat, fam.split('@').next().unwrap_or(fam), &row.members, row.project.as_deref(), &row.not_projects, s) {
            let over = spend_override(fam, &row);
            return match row.lanes {
                None => (None, format!("mode {fam} {} states no lane count ({})", row.mode, row.lanes_why), over),
                Some(n) => (Some(n), format!("mode {fam} {}: {n} child lanes for the family ({})", row.mode, row.lanes_why), over),
            };
        }
    }
    (None, format!("no family budget names the seat and no pool of {want} read"), None)
}

pub fn spend_override(fam: &str, row: &Mode) -> Option<String> {
    let until = row.until.filter(|u| !row.auto && *u > row.at)?;
    if !matches!(row.mode.as_str(), "BURN" | "RUNAHEAD") {
        return None;
    }
    let pace = match (row.dry_known, row.dry_at) {
        (true, Some(d)) if d > row.at && d < until => return None,
        (true, _) => "its pace reads no dry time before then",
        (false, _) => "its dry time UNKNOWN, so no meter says dry",
    };
    Some(format!("{fam} {} override until {}, {pace}", row.mode, stamp(until)))
}



#[cfg(test)]
mod reserve_unread_holds {
    use super::*;

    const NOW: f64 = 1_796_562_235.0;

    fn zai(room: Value) -> Pool {
        let mut p = json!({"name": "zai pool", "pool_id": "zai pool", "family": "zai", "scope": "shared", "capacity_pct": 100.0});
        for (k, v) in room.as_object().unwrap() {
            p[k] = v.clone();
        }
        Pool::of(&p, NOW, None, None)
    }

    fn judged(pool: Pool, unread_since: Option<f64>) -> Mode {
        let s = Settings::empty();
        let mut prev = BTreeMap::new();
        prev.insert("zai".to_owned(), json!({"mode": "RESERVED", "since": NOW - 84_425.0, "auto": true, "lanes": 0,
                                             "why": "18.6% left is at or under its 15% hard reserve plus the 5% margin"}));
        let mut unread: BTreeMap<String, f64> = unread_since.map(|t| ("zai".to_owned(), t)).into_iter().collect();
        let seats = [Spender { name: "demo-glm", family: Some("zai"), project: Some("fleet-main"), running: Some(0),
                               refused: None }];
        let out = judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, Some(&mut unread));
        out.get("zai").cloned().expect("zai judged")
    }

    #[test]
    fn an_unread_meter_after_a_reserved_row_keeps_the_reserve_past_the_unknown_hold() {
        let hold = MODE_UNKNOWN_HOLD_S;
        let unread = zai(json!({"state": "UNKNOWN", "quota_known": false, "why": "vendor meter (URLError)"}));
        // Unread for twice the hold: the generic hold has run out, and the reserve still stands.
        let m = judged(unread, Some(NOW - 2.0 * hold));
        assert_eq!(m.mode, "RESERVED", "an unread pool lifted the hard reserve: {m:?}");
        assert_eq!(m.lanes, Some(0), "{m:?}");
        assert!(m.held, "a held reserve writes no ledger row: {m:?}");
    }

    #[test]
    fn a_fresh_reading_with_room_lifts_the_reserve() {
        let room = zai(json!({"state": "AHEAD", "quota_known": true, "remaining_pct": 60.0, "next_reset_at": NOW + 37.0 * 3600.0}));
        let m = judged(room, None);
        assert_ne!(m.mode, "RESERVED", "{m:?}");
        assert_ne!(m.mode, "UNKNOWN", "{m:?}");
        // And a fresh reading still under the line keeps it RESERVED by the reading itself.
        let low = zai(json!({"state": "AHEAD", "quota_known": true, "remaining_pct": 15.4, "next_reset_at": NOW + 37.0 * 3600.0}));
        assert_eq!(judged(low, None).mode, "RESERVED");
        let s = Settings::empty();
        let full = zai(json!({"state": "AHEAD", "quota_known": true, "remaining_pct": 100.0, "next_reset_at": NOW + 37.0 * 3600.0}));
        for (was, refused, want_mode, want_held) in [
            ("WALLED", None, "MIDDLE", false),
            ("SIP", None, "SIP", true),
            ("EMPTY", None, "EMPTY", true),
            ("WALLED", Some("429"), "WALLED", true),
        ] {
            let prev = BTreeMap::from([("zai".to_owned(), json!({
                "mode": was, "since": NOW - 13.0 * 60.0, "auto": true, "lanes": 0,
                "read_pct": 100.0, "hold_room": 100.0, "why": "prior edge"
            }))]);
            let seats = [
                Spender { name: "demo-glm", family: Some("zai"), project: Some("fleet-main"), running: Some(0), refused },
                Spender { name: "demo-glm-2", family: Some("zai"), project: Some("fleet-main"), running: Some(0), refused: None },
            ];
            let out = judge(std::path::Path::new(""), std::slice::from_ref(&full), &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, None);
            let got = out.get("zai").expect("zai judged");
            assert_eq!((got.mode.as_str(), got.held), (want_mode, want_held), "was={was} refused={refused:?}: {got:?}");
        }
    }

    #[test]
    fn wave3_used_sum_saturates_without_i64_overflow() {
        let s = Settings::empty();
        let pool = zai(json!({"state": "AHEAD", "quota_known": true, "remaining_pct": 60.0, "next_reset_at": NOW + 37.0 * 3600.0}));
        let seats = [
            Spender { name: "seat-1", family: Some("zai"), project: Some("p"), running: Some(i64::MAX), refused: None },
            Spender { name: "seat-2", family: Some("zai"), project: Some("p"), running: Some(2), refused: None },
        ];
        let prev = BTreeMap::new();
        let out = judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, None);
        let m = out.get("zai").expect("zai judged");
        assert_eq!(m.used, Some(i64::MAX));
    }
}


#[cfg(test)]
mod floor_holds {
    use super::*;

    const NOW: f64 = 1_796_562_235.0;

    fn claude(read_before: bool) -> Pool {
        let unread_row = if read_before {
            json!({"label": "c\u{2026}@example.com", "state": "unread", "read_at": NOW - 2280.0, "why": "idle since, last read 38m ago"})
        } else {
            json!({"label": "c\u{2026}@example.com", "state": "unread", "why": "never read"})
        };
        let p = json!({"name": "claude max pool", "pool_id": "claude max pool", "family": "anthropic", "scope": "shared",
            "state": "UNKNOWN", "quota_known": false, "takeability_known": false, "capacity_pct": 400.0, "ts": NOW - 60.0,
            "why": "quota UNKNOWN; takeability UNKNOWN; current burn UNKNOWN",
            "fold": {"room": {"pct": 51.0, "of_pct": 400.0, "unread": ["c\u{2026}@example.com"], "lifted": [], "credit_pct": 0.0},
                     "accounts": [{"label": "h\u{2026}@example.com", "state": "fresh", "read_at": NOW - 960.0, "left_pct": 51.0}, unread_row],
                     "dry": {"at": NOW + 65_000.0, "break_even_pct_per_h": 1.44, "known": true, "pct_per_h": 2.79, "window": "24h",
                             "through": NOW + 127_000.0, "floor": true},
                     "next_reset": {"at": NOW + 127_000.0}, "pace": [], "ledger": {}}});
        Pool::of(&p, NOW, None, None)
    }

    fn judged(pool: Pool, unread_since: f64) -> Mode {
        judged_under(pool, unread_since, Settings::empty())
    }

    fn judged_under(pool: Pool, unread_since: f64, s: Settings) -> Mode {
        let mut prev = BTreeMap::new();
        prev.insert("claude".to_owned(), json!({"mode": "SIP", "since": NOW - 5_800.0, "auto": true, "lanes": 15, "basis": "window",
                                                "why": "whole pool dry in 3d08h at its pace, 34.2h before the forecast's last refill"}));
        let mut unread: BTreeMap<String, f64> = [("claude".to_owned(), unread_since)].into_iter().collect();
        let seats = [Spender { name: "cred-steward-seat-next", family: Some("claude"), project: Some("dev"), running: Some(9), refused: None }];
        let out = judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, Some(&mut unread));
        out.get("claude").cloned().expect("claude judged")
    }

    #[test]
    fn a_pool_read_in_part_holds_the_last_full_read_mode_and_says_its_floor() {
        let (hold, floor_hold) = (MODE_UNKNOWN_HOLD_S, MODE_FLOOR_HOLD_S);
        assert!(floor_hold > hold, "the floor holds past the generic hold: {floor_hold} vs {hold}");
        let pool = claude(true);
        assert_eq!(pool.floor_read.as_ref().map(|f| f.0), Some(51.0), "{pool:?}");
        // Unread twice the generic hold (20 min, the live episodes' middle): the last full-read SIP holds.
        let m = judged(pool.clone(), NOW - 2.0 * hold);
        assert_eq!(m.mode, "SIP", "the family read UNKNOWN on a pool its pool line printed: {m:?}");
        assert!(m.held, "{m:?}");
        assert!(m.lanes.is_none_or(|n| n <= 15), "a partial reading grants no more lanes than the full one gave: {m:?}");
        assert!(m.why.contains("held: its reading is a floor, 51% in the accounts it read") && m.why.contains("idle since, last read 38m ago"),
                "the held mode names the reading the pool line prints: {}", m.why);
        // Past the floor hold: UNKNOWN, naming the same floor, never the producer's bare "quota UNKNOWN".
        let m = judged(pool, NOW - 2.0 * floor_hold);
        assert_eq!(m.mode, "UNKNOWN", "{m:?}");
        assert!(m.why.contains("pool did not read in full: 51% in the accounts it read, c\u{2026}@example.com (idle since"), "{}", m.why);
    }

    #[test]
    fn a_never_read_member_holds_no_longer_than_before() {
        let hold = MODE_UNKNOWN_HOLD_S;
        let pool = claude(false);
        assert!(pool.floor_read.is_none(), "a729e892: a never-read member is no floor: {pool:?}");
        let m = judged(pool, NOW - 2.0 * hold);
        assert_eq!(m.mode, "UNKNOWN", "{m:?}");
    }
}

/// The first look after it, with no word standing, read SIP off the burn of the week before.
#[cfg(test)]
mod refill_tests {
    use super::*;
    use crate::publisher::fold::{fold, Account, FoldCfg, Point};

    const NOW: f64 = 1_798_600_000.0;

    /// Five accounts filled `ago` hours back: the old week burned 1.25 points an hour each, the new one `new`.
    fn pool(ago: f64, new: f64) -> Pool {
        let cfg = FoldCfg { windows: vec![("2h".into(), 7200), ("24h".into(), 86_400)], dry_window: "24h".into(),
                            recent: Some(("2h".into(), 7200)), recent_ratio: 2.0, fresh_s: 900.0, tol_s: 3600.0, drop_pct: 2.0,
                            assume_stale: true, assume_max_age_s: 86_400.0, week_s: 168.0 * HOUR, min_refill_pct: 5.0 };
        let accounts: Vec<Account> = [("a", 1.0), ("b", 0.05), ("c", 0.05), ("d", 0.05), ("e", 0.05)].iter().map(|(name, size)| {
            let series: Vec<Point> = (0..=120).rev().map(|i| {
                let h = f64::from(i) * 0.25;
                if h > ago { (NOW - h * HOUR, 40.0 + 1.25 * (30.0 - h), Some(NOW + 50.0 * HOUR)) }
                else { (NOW - h * HOUR, new * (ago - h), Some(NOW + (168.0 - ago) * HOUR)) }
            }).collect();
            Account { key: format!("k-{name}"), label: format!("member-{name}"), series, source: json!("native"),
                      takeable: json!(true), size: Some(*size), own_history: true, drawn: json!(true), ..Default::default() }
        }).collect();
        let fig = fold(&accounts, NOW, &cfg, None, &Value::Null, &[], json!({}));
        let left = fig["room"]["pct"].as_f64().unwrap();
        Pool::of(&json!({"name": "codex pool", "family": "openai", "scope": "shared", "state": "ON PACE", "quota_known": true,
                         "takeability_known": true, "remaining_pct": left, "capacity_pct": 120.0, "ts": NOW - 60.0,
                         "next_reset_at": NOW + (168.0 - ago) * HOUR, "actual_pct_per_h": fig["dry"]["pct_per_h"], "fold": fig}),
                 NOW, None, None)
    }

    fn judged(pool: Pool) -> Mode {
        let seats = [Spender { name: "seat-a", family: Some("codex"), project: Some("dev"), running: Some(2), refused: None }];
        let out = judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&BTreeMap::new()), &BTreeMap::new(), &Settings::empty(), NOW, None);
        out.get("codex").cloned().expect("codex judged")
    }

    // danger: reached-people: a fresh week is rationed for what the week before it spent.
    #[test]
    fn the_hours_before_a_refill_do_not_count_for_the_week_after_it() {
        let m = judged(pool(0.25, 0.0));
        assert_eq!(m.mode, "MIDDLE", "{m:?}");
        assert!(m.why.contains("unread since the refill"), "{}", m.why);
        // Three hours in: only the new week's hours, slow here, so no SIP.
        let slow = pool(3.0, 0.3);
        assert_eq!(slow.burn_pct_h, Some(0.36), "1.2 sizes x 0.3");
        assert_eq!(judged(slow).mode, "MIDDLE");
        // A burst measured inside the new week is still read.
        assert_eq!(judged(pool(3.0, 3.0)).mode, "SIP");
    }
}

#[cfg(test)]
#[path = "modes_reserve_at_walk_end_tests.rs"]
mod reserve_at_walk_end;

#[cfg(test)]
#[path = "modes_land_at_reset_tests.rs"]
mod land_at_reset;

#[cfg(test)]
#[path = "modes_usage_multiplier_tests.rs"]
mod usage_multiplier;

#[cfg(test)]
#[path = "modes_lapse_join_tests.rs"]
mod lapse_join;

/// The lanes a free meter offers move with its walls: one lane back at each wall of the last hour, one lane back for each
/// full hour a wall let go (`free_lanes_step`). RED BEFORE: the offered count came from the mode judge (window_lanes / pace
/// cuts) and the wall record was read for the minutes only.
#[cfg(test)]
mod free_lanes {
    use super::*;

    #[test]
    fn a_wall_of_the_last_hour_takes_a_lane_and_an_hour_without_one_gives_one_back() {
        let now = 1798165121.0;
        let walls = |ats: &[f64]| FreeShare { worked_min: 0, win_s: HOUR, walls: vec![], walls_at: ats.to_vec() };
        // The count fell by one and has not risen back.
        assert_eq!(free_lanes_step(&walls(&[now - HOUR]), 7, now), Some(6));
        // Half an hour ago: still one back, and not two.
        assert_eq!(free_lanes_step(&walls(&[now - 0.5 * HOUR]), 7, now), Some(6));
        // Two hours ago: the wall left the window, so the lane came back.
        assert_eq!(free_lanes_step(&walls(&[now - 2.0 * HOUR]), 7, now), Some(7));
        // Two walls of the last hour: two back. At the floor nothing is left to take.
        let two = walls(&[now - 0.5 * HOUR, now - 20.0 * 60.0]);
        assert_eq!(free_lanes_step(&two, 7, now), Some(5));
        assert_eq!(free_lanes_step(&two, 1, now), Some(0));
        // A clean hour: no walls, the count climbs one lane and no more, never past the plan constant.
        let clean = FreeShare { worked_min: 60, win_s: HOUR, walls: vec![], walls_at: vec![] };
        assert_eq!(free_lanes_step(&clean, 7, now), Some(7));
        assert_eq!(free_lanes_step(&clean, 8, now), Some(8));
    }
}

/// The pace answers a burn past its ratio with a lane cut first, and rests only when the wall lands before the refill even
/// at the floor lanes (`MainPace::verdict`).
#[cfg(test)]
mod pace_trim {
    use super::*;

    const NOW: f64 = 1_797_177_600.0;

    /// A lone main seat in SIP with `room` % left, a refill in `hours`, burning `b` %/h over 2h, ahead of its even-pace line.
    fn pace(room: f64, hours: f64, b: f64) -> MainPace {
        MainPace { pool: "gemini models pool".into(), account: Some("acct1".into()), members: vec!["acct1".into()], mode: "SIP".into(),
                   seats: vec!["main".into()], burn: Some(("2h".into(), b, 7200.0)), day: Some(("24h".into(), b, 86_400.0)), room_pct: Some(room), used_pct: Some(50.0),
                   even_used_pct: Some(10.0), refill: Some((NOW + hours * HOUR, "acct1".into())), forecast_known: true, ..MainPace::default() }
    }

    #[test]
    fn a_burn_past_the_pace_is_cut_in_proportion_to_the_authorized_lanes() {
        // 94% left, refill in 67h: target 1.40%/h. The seat's own word is 10 lanes; 2.26%/h is floor(10 * 1.40 / 2.26) = 6.
        let s = Settings::empty();
        let p = pace(94.0, 67.0, 2.26);
        match p.verdict("main", &s, NOW, Some(10)) {
            Verdict::Trim { lanes, why } => {
                assert_eq!(lanes, 6);
                assert!(why.contains("2.26%/h") && why.contains("10 authorized lanes") && why.contains("cut to 6") && why.contains("1.40%/h"), "{why}");
            }
            other => panic!("expected a trim, got {other:?}"),
        }
        // Judged twice from the same authorization: the same cut, never a cut of the cut.
        assert_eq!(p.verdict("main", &s, NOW, Some(10)), p.verdict("main", &s, NOW, Some(10)));
        // A milder burn keeps more lanes: 1.9%/h on 6 is floor(6 * 1.40 / 1.9) = 4.
        assert!(matches!(pace(94.0, 67.0, 1.9).verdict("main", &s, NOW, Some(6)), Verdict::Trim { lanes: 4, .. }));
    }

    #[test]
    fn a_wall_before_the_refill_even_at_the_floor_rests() {
        let s = Settings::empty();
        // 5% left in 67h is 0.07%/h: floor(10 * 0.07 / 2.26) = 0 is under the 1-lane floor, so even one lane walls first.
        assert!(matches!(pace(5.0, 67.0, 2.26).verdict("main", &s, NOW, Some(10)), Verdict::Rest { .. }));
        // A seat authorized only the floor has nothing to cut.
        assert!(matches!(pace(94.0, 67.0, 2.26).verdict("main", &s, NOW, Some(1)), Verdict::Rest { .. }));
    }

    #[test]
    fn lanes_that_did_not_read_prove_nothing() {
        let s = Settings::empty();
        assert!(matches!(pace(94.0, 67.0, 2.26).verdict("main", &s, NOW, None), Verdict::Unknown(_)));
        // Within the ratio it never needed them.
        assert!(matches!(pace(94.0, 67.0, 1.5).verdict("main", &s, NOW, None), Verdict::Within(_)));
    }

    /// The measured codex case: four always-on main seats draw the codex pool, 43.0% used against an even 22.7%,
    /// 0.92%/h over 2h against the 0.57%/h that reaches the refill 132h away from 74.6% left. SIP trims only child
    /// lanes, and the pace judged no seat on a shared pool: it walled ~71h early.
    fn codex(used: f64, even: f64, room: f64, hours: f64, b: f64) -> MainPace {
        MainPace { pool: "codex pool".into(), members: vec!["a".into(), "b".into()], mode: "SIP".into(),
                   seats: ["codex-a", "codex-b", "codex-c", "codex-d"].map(String::from).to_vec(),
                   burn: Some(("2h".into(), b, 7200.0)), day: Some(("24h".into(), b, 86_400.0)), room_pct: Some(room), used_pct: Some(used), even_used_pct: Some(even),
                   refill: Some((NOW + hours * HOUR, "codex pool".into())), forecast_known: true, ..MainPace::default() }
    }

    // danger: refusal: an agent with 97 percent of its week left is told to stop.
    #[test]
    fn a_full_stop_needs_a_whole_day_far_past_what_lasts() {
        let s = Settings::empty();
        let mut p = codex(24.81, 16.89, 98.19, 145.0, 1.22);
        let target = p.target(NOW).unwrap();
        for (day, said) in [(Some(0.88), "not past 1.5x"), (None, "not measured, or is only a floor")] {
            p.day = day.map(|d| ("24h".into(), d, 86_400.0));
            match p.verdict("codex-a", &s, NOW, Some(1)) {
                Verdict::Trim { lanes: 1, why } => assert!(why.contains(said) && why.contains("works on"), "{why}"),
                other => panic!("day {day:?}: expected the floor lane, got {other:?}"),
            }
            // A rest the old rule wrote on that burn ends.
            assert!(p.lift("codex-a", NOW - HOUR / 2.0, 0.76, 7200.0, &s, NOW).is_some_and(|w| w.contains(said)));
        }
        p.day = Some(("24h".into(), 1.8 * target, 86_400.0));
        assert!(matches!(p.verdict("codex-a", &s, NOW, Some(1)), Verdict::Rest { .. }));
    }

    #[test]
    fn room_a_five_hour_limit_shuts_is_not_used() {
        let row = |left: f64, size: f64, takeable: bool, five: f64| json!({"state": "fresh", "takeable": takeable, "size": size,
            "left_pct": left, "excluded": null, "meters": [{"kind": "5h", "used_pct": five}]});
        let fold = json!({"room": {"pct": 98.0, "of_pct": 110.0, "unread": []},
                          "accounts": [row(98.0, 1.0, true, 0.0), row(20.0, 0.1, false, 100.0)]});
        let mut p = Pool::of(&json!({"name": "codex pool", "pool_id": "codex pool", "family": "codex", "scope": "shared",
            "capacity_pct": 110.0, "state": "AHEAD", "quota_known": true, "remaining_pct": 98.0,
            "next_reset_at": NOW + 84.0 * HOUR}), NOW, None, None);
        p.room.insert("fold".into(), fold);
        // 110 of room, 98 drawable, 2 shut for some hours: 10 used.
        assert_eq!(cumulative_even_pace(&p, &[&p]).0, Some(10.0));
    }

    #[test]
    fn several_main_seats_burning_their_shared_pool_past_its_pace_are_braked() {
        let s = Settings::empty();
        let p = codex(42.97, 22.67, 74.62, 132.0, 0.918);
        for seat in &p.seats {
            match p.verdict(seat, &s, NOW, Some(2)) {
                Verdict::Trim { .. } | Verdict::Rest { .. } => {}
                other => panic!("{seat} draws a pool burning 1.6x its pace with 3 others and is not braked: {other:?}"),
            }
        }
        // The controls: at its even-pace line, and near the refill (10% left in 6h is 1.67%/h), it spends on.
        let even = codex(22.67, 22.67, 74.62, 132.0, 0.918);
        assert!(matches!(even.verdict("codex-a", &s, NOW, Some(2)), Verdict::Within(_)));
        let near = codex(42.97, 22.67, 10.0, 6.0, 0.918);
        assert!(matches!(near.verdict("codex-a", &s, NOW, Some(2)), Verdict::Within(_)));
    }

    #[test]
    fn a_shared_pool_brakes_its_heavy_seats_and_leaves_its_light_ones_their_unspent_share() {
        // Max-min fair: b (0.11) and d (0.14) draw under their even part and work on; a and c split what is left, 0.16%/h
        // each, and draw about twice that.
        let s = Settings::empty();
        let mut p = codex(42.97, 22.67, 74.62, 132.0, 0.918);
        p.shares = [("codex-a", 18.7), ("codex-b", 6.5), ("codex-c", 20.0), ("codex-d", 8.0)].map(|(k, v)| (k.to_owned(), v)).into();
        for light in ["codex-b", "codex-d"] {
            assert!(matches!(p.verdict(light, &s, NOW, Some(2)), Verdict::Within(_)), "{light}: {:?}", p.verdict(light, &s, NOW, Some(2)));
        }
        match p.verdict("codex-c", &s, NOW, Some(4)) {
            Verdict::Trim { lanes, why } => {
                assert_eq!(lanes, 1, "{why}");
                assert!(why.contains("split max-min fair over 4 seats") && why.contains("own measured draw"), "{why}");
            }
            other => panic!("expected a trim, got {other:?}"),
        }
        // At the floor lane there is nothing to cut: it rests, for its own overspend against its own part.
        assert!(matches!(p.verdict("codex-a", &s, NOW, Some(1)), Verdict::Rest { .. }));
        // The parts never exceed the pool's pace.
        let target = p.target(NOW).unwrap();
        let parts: f64 = p.seats.iter().map(|x| p.split(x, 0.918, target, NOW)).map(|(d, t, _)| d.min(t)).sum();
        assert!(parts <= target + 1e-9, "{parts} vs {target}");
    }

    /// A cut that leaves the seat every lane it runs lowers nothing: the seat rests.
    #[test]
    fn a_cut_that_leaves_every_lane_the_seat_runs_rests_it() {
        let s = Settings::empty();
        let mut p = codex(42.97, 22.67, 74.62, 132.0, 0.918);
        p.shares = [("codex-a", 18.7), ("codex-b", 6.5), ("codex-c", 20.0), ("codex-d", 8.0)].map(|(k, v)| (k.to_owned(), v)).into();
        // Unread, as before: the cut from the authorized four.
        assert!(matches!(p.verdict("codex-c", &s, NOW, Some(4)), Verdict::Trim { lanes: 1, .. }));
        // Three running: a cut to 1 is real.
        p.running = [("codex-c".to_owned(), 3)].into();
        assert!(matches!(p.verdict("codex-c", &s, NOW, Some(4)), Verdict::Trim { lanes: 1, .. }));
        // None running, or only the one the cut leaves: the burn is the main session's, and it rests.
        for run in [0, 1] {
            p.running.insert("codex-c".to_owned(), run);
            match p.verdict("codex-c", &s, NOW, Some(4)) {
                Verdict::Rest { why, .. } => assert!(why.contains("a cut lowers nothing") && why.contains(&format!("the {run} child lane")), "{why}"),
                other => panic!("running {run} of a cut to 1, expected a rest, got {other:?}"),
            }
        }
        // A light seat within its part works on whatever it runs.
        p.running.insert("codex-b".to_owned(), 0);
        assert!(matches!(p.verdict("codex-b", &s, NOW, Some(2)), Verdict::Within(_)));
    }

    /// Three seats rested for pace half an hour ago, `seats` working.
    fn rested(seats: &[&str]) -> MainPace {
        let rest = |burn: f64| PacedRest { burn, at: NOW - HOUR / 2.0, until: NOW + 2.0 * HOUR };
        MainPace { seats: seats.iter().map(|x| (*x).to_owned()).collect(),
                   paced: [("codex-a", 0.23), ("codex-b", 0.27), ("codex-c", 0.28)].map(|(x, b)| (x.to_owned(), rest(b))).into(),
                   ..codex(60.4, 43.9, 39.6, 94.3, 0.72) }
    }

    #[test]
    fn seats_resting_for_pace_are_together_offered_no_more_than_the_target() {
        let sum = |p: &MainPace| p.paced.iter().map(|(x, r)| p.seat_target(x, r.burn, NOW).unwrap().min(r.burn)).sum::<f64>();
        let none = rested(&[]);
        let target = none.target(NOW).unwrap();
        assert!(sum(&none) <= target + 1e-9, "{} vs {target}", sum(&none));
        // One working beside two resting: its draw and their parts are the target, no more, and its own burn is not theirs.
        let mut one = rested(&["codex-d"]);
        one.paced.remove("codex-c");
        one.shares = [("codex-a", 23.0), ("codex-b", 27.0), ("codex-d", 9.0)].map(|(k, v)| (k.to_owned(), v)).into();
        let (d, fair, _) = one.split("codex-d", 0.72, target, NOW);
        assert!((d - 0.72 * 9.0 / 59.0).abs() < 1e-9 && d < fair, "{d} of {fair}");
        assert!(sum(&one) + d <= target + 1e-9, "{} + {d} vs {target}", sum(&one));
        // A lone seat is offered the whole target, as before.
        let mut lone = rested(&[]);
        lone.paced.retain(|x, _| x == "codex-a");
        assert!((lone.seat_target("codex-a", 0.23, NOW).unwrap() - target).abs() < 1e-9);
    }

    #[test]
    fn a_seat_resting_to_the_refill_gives_its_part_back_until_it_returns() {
        let mut p = rested(&[]);
        p.paced.remove("codex-c");
        let target = p.target(NOW).unwrap();
        let refill = p.refill.as_ref().unwrap().0;
        p.paced.get_mut("codex-b").unwrap().until = refill;
        assert!((p.seat_target("codex-a", 0.9, NOW).unwrap() - target).abs() < 1e-9, "it draws nothing before the refill");
        // Lifted in this pass: the next seat is judged with it as a working one.
        p.paced.get_mut("codex-b").unwrap().until = NOW;
        assert!((p.seat_target("codex-a", 0.9, NOW).unwrap() - target / 2.0).abs() < 1e-9);
    }
}

/// The width a family's spawn reads (`family_width`): a spend override in force names itself beside the mode's
/// paced lanes, so a reader states over-width and never holds on it while the pace meter does not say dry. RED
/// BEFORE: the reading carried only the pace's number.
#[cfg(test)]
mod spend_override_width {
    use super::*;

    const NOW: f64 = 1_796_562_235.0;

    fn row(word: &str) -> BTreeMap<String, Mode> { rows(&[word]) }

    fn rows(words: &[&str]) -> BTreeMap<String, Mode> {
        let s = Settings::from_doc(serde_json::Map::from_iter([("capacity.mode_words".into(), json!(words))]));
        let p = json!({"name": "zai pool", "pool_id": "zai pool", "family": "zai", "scope": "shared", "capacity_pct": 100.0,
                       "state": "AHEAD", "quota_known": true, "remaining_pct": 80.0, "next_reset_at": NOW + 37.0 * 3600.0});
        let seats = [Spender { name: "demo-glm", family: Some("zai"), project: Some("fleet-main"), running: Some(47), refused: None }];
        judge(std::path::Path::new(""), &[Pool::of(&p, NOW, None, None)], &seats, None, Ok(&BTreeMap::new()), &BTreeMap::new(), &s, NOW, None)
    }

    fn width(modes: &BTreeMap<String, Mode>) -> (Option<i64>, String, Option<String>) {
        family_width("zai", Some("fleet-main"), Some("demo-glm"), |_| false, &BTreeMap::new(), modes, &Settings::empty())
    }

    #[test]
    fn a_burn_override_names_itself_beside_the_paced_lanes() {
        let mut modes = row("zai=burn:until=20261228T0400Z");
        let m = modes.get_mut("zai").expect("zai judged");
        assert_eq!((m.mode.as_str(), m.auto), ("BURN", false), "{m:?}");
        m.dry_known = true;
        m.dry_at = None;
        m.lanes = Some(25);
        let (n, _, over) = width(&modes);
        assert_eq!(n, Some(25), "the paced lanes still read as the budget");
        assert_eq!(over.as_deref(), Some("zai BURN override until 2026-12-28T04:00:00Z, its pace reads no dry time before then"));
        // Dry before the override's end: the pace meter says cut back, so the width holds again.
        modes.get_mut("zai").unwrap().dry_at = Some(NOW + 3600.0);
        assert_eq!(width(&modes).2, None);
    }

    /// danger: refusal: a word the owner set does not hold, because an older word of the same family that ended stands before it.
    #[test]
    fn a_word_that_ended_does_not_hide_the_one_behind_it() {
        for old in ["zai=burn:until=20240101T0000Z", "zai=burn", "zai=nap:until=20261228T0400Z"] {
            let modes = rows(&[old, "zai=sip:until=20261228T0400Z"]);
            assert_eq!((modes["zai"].mode.as_str(), modes["zai"].auto), ("SIP", false), "{old}: {:?}", modes["zai"]);
        }
        assert!(rows(&["zai=burn:until=20240101T0000Z"])["zai"].auto, "a word that ended alone overrides nothing");
    }

    /// danger: refusal: a word to spend faster slows the family down. One reading of four accounts: 151% left, the
    /// fullest refilling in six days, so what is left spread to that end is under half of what the readings give by
    /// themselves.
    #[test]
    fn a_burn_word_is_never_slower_than_the_readings_by_themselves() {
        const AT: f64 = 1_798_415_801.0;
        let account = |label: &str, used: f64, reset: f64| json!({"label": label, "used_pct": used, "reset_at": reset, "size": 1.0});
        let p = json!({"name": "claude max pool", "pool_id": "claude max pool", "family": "anthropic", "scope": "shared", "capacity_pct": 300.0,
                       "state": "ON PACE", "ts": AT, "quota_known": true, "remaining_pct": 151.0, "actual_pct_per_h": 4.623, "burn_span_h": 24.0, "next_reset_at": 1_798_516_800.0,
                       "reset_walk": {"known": true, "break_even_pct_per_h": 2.986, "through": 1_798_959_600.0, "accounts": [
                           account("a", 99.0, 1_798_516_800.0), account("b", 100.0, 1_798_527_600.0), account("c", 50.0, 1_798_635_600.0), account("d", 0.0, 1_798_959_600.0)]}});
        let judged = |word: &str| {
            let s = Settings::from_doc(serde_json::Map::from_iter([("capacity.mode_words".into(), json!([word]))]));
            let seats = [Spender { name: "a", family: Some("claude"), project: Some("m"), running: Some(12), refused: None }];
            let m = judge(std::path::Path::new(""), &[Pool::of(&p, AT, None, None)], &seats, None, Ok(&BTreeMap::new()), &BTreeMap::new(), &s, AT, None).remove("claude").unwrap();
            (m.mode, (m.pace.unwrap() * 100.0).round() / 100.0, m.window_lanes)
        };
        let normal = judged("none");
        assert_eq!(normal, ("SIP".to_owned(), 2.26, Some(5)));
        assert_eq!(judged("claude=burn:until=20270103T0700Z"), ("BURN".to_owned(), normal.1, normal.2), "to the refill of the fullest account");
        assert_eq!(judged("claude=burn:until=20261229T1356Z"), ("BURN".to_owned(), 3.97, Some(10)), "a near end is faster and stays as it was");
        assert_eq!(judged("claude=burn:until=20261227T0000Z"), normal, "a word that ended");
    }

    #[test]
    fn an_auto_or_sip_mode_and_a_typed_budget_name_no_override() {
        assert_eq!(width(&row("zai=sip:until=20261228T0400Z")).2, None, "a SIP word narrows, never widens");
        assert_eq!(width(&row("zai=auto:until=20261228T0400Z")).2, None);
        let budgets = crate::words::budgets(&["zai=3:override=owner".into()], &crate::clock::Clock::utc(NOW));
        let got = family_width("zai", None, None, |_| false, &budgets, &row("zai=burn:until=20261228T0400Z"), &Settings::empty());
        assert_eq!((got.0, got.2.as_deref()), (Some(3), None), "{got:?}");
    }

    #[test]
    fn a_pool_at_zero_under_a_standing_mode_word_drops_to_zero_on_first_reading() {
        let s = Settings::from_doc(serde_json::Map::from_iter([
            ("capacity.mode_words".into(), json!(["codex=burn:until=20261228T0400Z"])),
        ]));
        let prev = BTreeMap::from([("codex".to_owned(), json!({
            "family": "codex", "mode": "BURN", "auto": false, "since": NOW - 7200.0,
            "lanes": 6, "lanes_since": NOW - 7200.0, "read_pct": 20.0, "pool": "codex pool",
            "why": "override until 2026-12-28T04:00:00Z", "basis": "measured over 2 running"
        }))]);
        let seats = [Spender { name: "fleet-demobc-codex", family: Some("codex"), project: Some("fleet-main"), running: Some(2), refused: None }];
        let empty = Pool::of(&json!({
            "name": "codex pool", "pool_id": "codex pool", "family": "codex", "scope": "shared", "capacity_pct": 100.0,
            "state": "WALL", "quota_known": true, "remaining_pct": 0.0, "burn_pct_h": 4.0,
            "next_reset_at": NOW + 37.0 * 3600.0
        }), NOW, None, None);
        let measured = crate::pools::from_room(&json!({
            "name": "codex pool", "family": "codex", "scope": "shared", "capacity_pct": 100.0,
            "left_pct": 0.0, "burn_pct_h": 4.0, "reset_at": NOW + 37.0 * 3600.0
        }), NOW).unwrap();
        for (label, pool) in [("unmeasured burn at 0%", empty), ("measured burn at 0%", measured)] {
            let out = judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, None);
            let m = out.get("codex").expect("codex judged");
            assert_eq!(m.lanes, Some(0), "{label}: 0% pool under standing BURN override held non-zero lanes: {} ({m:?})", m.lanes_why);
            assert_eq!(m.lanes_asking, None, "{label}: 0% wall must not arm a pending step: {m:?}");
        }
    }

    #[test]
    fn completing_a_lane_step_clears_lanes_asking_for_future_single_readings() {
        let s = Settings::empty();
        let cx = Ctx { s: &s, rows: table(&s), now: NOW };
        let last = json!({
            "mode": "MIDDLE", "auto": true, "since": NOW - 7200.0, "lanes": 4, "lanes_since": NOW - 7200.0,
            "lanes_asking": 1, "lanes_asking_since": NOW - 3600.0
        });
        let mut m = row("zai=auto:until=20261228T0400Z").remove("zai").expect("zai judged");
        m.mode = "MIDDLE".into();
        m.auto = true;
        m.lanes = Some(6);
        m.lanes_why = "MIDDLE pace".into();
        cx.step_lanes(&mut m, &last, None);
        assert_eq!(m.lanes, Some(6), "second reading steps 4 -> 6");
        assert_eq!((m.lanes_asking, m.lanes_asking_since), (None, None),
                   "arriving at target must clear lanes_asking so a later single blip cannot skip the two-reading gate");
    }

    #[test]
    fn a_refill_only_escapes_the_lane_step_on_a_rise() {
        let s = Settings::empty();
        let cx = Ctx { s: &s, rows: table(&s), now: NOW };
        let refill = Some("the room rose 73% -> 171% since the last row (a refill or a reset)");
        for (asking, target, expected) in [(1, 11, 58), (1, 57, 58), (-1, 11, 56), (-1, 61, 61)] {
            let last = json!({
                "mode": "BURN", "auto": false, "lanes": 58, "lanes_since": NOW - MODE_MIN_DWELL_S,
                "lanes_asking": asking, "lanes_asking_since": NOW - MODE_MIN_DWELL_S
            });
            let mut m = row("zai=auto:until=20261228T0400Z").remove("zai").expect("zai judged");
            m.mode = "MIDDLE".into();
            m.auto = true;
            m.lanes = Some(target);
            cx.step_lanes(&mut m, &last, refill);
            assert_eq!(m.lanes, Some(expected), "toward {target} after asking {asking}");
            assert_eq!(m.events.iter().any(|e| e.0 == "lane_jump"), target == 61);
        }
    }

    /// danger: money: a status line that brings an account back into the pool must not add every place at once.
    #[test]
    fn room_a_status_line_brings_back_takes_the_lane_step() {
        let s = Settings::empty();
        let prev = BTreeMap::from([("zai".to_owned(), json!({
            "mode": "MIDDLE", "auto": true, "since": NOW - 7200.0, "lanes": 2, "lanes_since": NOW - 7200.0, "read_pct": 20.0,
            "lanes_asking": 1, "lanes_asking_since": NOW - 7200.0
        }))]);
        let seats = [Spender { name: "demo-glm", family: Some("zai"), project: Some("fleet-main"), running: Some(2), refused: None }];
        let lanes = |source: &str| {
            let pool = crate::pools::from_room(&json!({"name": "zai pool", "family": "zai", "scope": "shared", "capacity_pct": 100.0,
                "left_pct": 80.0, "burn_pct_h": 0.05, "reset_at": NOW + 37.0 * 3600.0, "vendor_provider": "zai",
                "fold": {"accounts": [{"label": "a", "source": source}]}}), NOW).expect("a measured pool");
            judge(std::path::Path::new(""), &[pool], &seats, None, Ok(&prev), &BTreeMap::new(), &s, NOW, None).remove("zai").expect("zai judged")
        };
        let host = lanes(crate::orcaread::SOURCE);
        assert!(host.lanes > Some(4) && host.events.iter().any(|e| e.0 == "lane_jump"), "the control skips the step: {host:?}");
        let line = lanes(crate::statusreading::SOURCE);
        assert!(line.lanes <= Some(4) && !line.events.iter().any(|e| e.0 == "lane_jump"), "{line:?}");
    }

    #[test]
    fn plan_lanes_reads_vendor_plan_constant() {
        let s = Settings::from_doc(serde_json::Map::from_iter([(
            PLAN_KEY.into(),
            json!(["devin-swe2f=7:basis=swe-2-flash-free-plan-rate-limited-at-7-concurrent-subagents-measured-11-22"]),
        )]));
        let (n, said) = plan_lanes("devin-swe2f", &s).expect("devin-swe2f plan constant");
        assert_eq!(n, 7);
        assert!(said.starts_with("7 in subagent_cap.family_plan_lanes (swe-2-flash-free-plan"), "{said}");
        assert_eq!(plan_lanes("other", &s), None);
    }
}
