use super::modes::*;

/// Weekly promises missing a member or its size raise a `promise` event. A refill already in the walk does not.
pub(super) const PROMISE_UNMATCHED: &str = "owner promise unmatched: ";
pub(super) const PROMISE_UNSIZED: &str = "owner promise unsized: ";

/// Only these owner declarations owe a reporting event. Held or earned resets
/// can also count zero, but they do not exercise the owner-promise branch.
pub fn owes_promise_event(note: &str) -> bool {
    note.starts_with(PROMISE_UNMATCHED) || note.starts_with(PROMISE_UNSIZED)
}

/// Whether `p` has the member a promise names: by name, label, opaque key or login (`member_key`).
pub(super) fn promise_member(p: &Pool, account: &str) -> bool {
    let named = member_key(p, account);
    p.members.iter().any(|m| m == account || member_key(p, m) == named)
}

/// The member a promise naming a pool rather than a member stands for: of the pools named so (by quota group or name) and
/// answering to no member of that name, the member whose dated refill is nearest the promise's date, inside (now, `until` +
/// `tolerance`]; None when no member's refill falls there (the promise then stays unmatched, said so).
pub(super) fn pool_member(all: &[&Pool], named: &str, until: f64, tolerance: f64, now: f64) -> Option<String> {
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
pub(super) fn names_pool(r: &Pool, named: &str) -> bool {
    r.name.eq_ignore_ascii_case(named.trim())
        || r.room.get("quota_group").and_then(Value::as_str).is_some_and(|g| g.trim().eq_ignore_ascii_case(named.trim()))
}

/// A refill that already happened inside a pool-named promise's life: the member it was, when it refilled (its dated reset
/// stamp, or the stamp of the week its reading now carries less the pool's window), and when that member's own reading was
/// taken. `proven` only when that reading was taken at or after the refill and already carries the next week's stamp; a
/// reading older than the refill (stale, or none) proves nothing and the refill stays owed, never PAID.
pub(super) struct PastRefill {
    pub(super) member: String,
    pub(super) at: f64,
    pub(super) read: Option<f64>,
    pub(super) proven: bool,
}

/// Each member's (label, weekly reset stamp, when that reading was taken): the account rows, else a one-login pool's
/// weekly meter, else the reset walk of a pool folded from several.
pub(super) fn member_meters(p: &Pool, now: f64) -> Vec<(String, f64, Option<f64>)> {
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
pub(super) fn past_refill(all: &[&Pool], named: &str, until: f64, tolerance: f64, now: f64) -> Option<PastRefill> {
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
pub(super) const WEEK_S: f64 = 604_800.0;

/// The dated refill a pool's reset walk holds for the member a promise names (its label, its key, or its login, through
/// `member_key` and `member_labels`), or None.
pub(super) fn member_refill(p: &Pool, member: &str) -> Option<f64> {
    let key = member_key(p, member);
    let labels = p.room.get("member_labels").and_then(Value::as_object);
    p.room.get("reset_walk")?["accounts"].as_array()?.iter().find(|a| {
        let label = a["label"].as_str().unwrap_or_default();
        label == member || label == key || labels.and_then(|l| l.get(label)).and_then(Value::as_str) == Some(key.as_str())
    }).and_then(|a| num(&a["reset_at"]))
}

/// A promised weekly reset's pool points: one account's week.
pub(super) const WEEKLY_RESET_POINTS: f64 = 100.0;

/// The mode-table condition that holds while held weekly resets would lapse with room unspent at the pool's pace:
/// `resets_expire_unspent>=N`, N pool points (`Ctx::lapse`).
pub(super) const LAPSE_COND: &str = "resets_expire_unspent>=";

/// What the held resets expiring by `at` leave unspent at the measured pace (`Ctx::lapse`).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Lapse {
    pub(super) unspent: f64,
    /// Pool points to spend before `at` so no reset expiring by then is lost.
    pub(super) need: f64,
    /// What the measured pace spends before `at`.
    pub(super) spent: f64,
    pub(super) at: f64,
    pub(super) burn: f64,
    /// Every counted held reset's points, and whose expire by `at`.
    pub(super) held: f64,
    pub(super) whose: Vec<String>,
}

impl Lapse {
    /// The mode row's why: the resets, the room they need spent, the pace's share of it, and the owner's button.
    pub(super) fn said(&self, min: f64) -> String {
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
pub(super) fn member_weight(p: &Pool, member: &str) -> Option<(f64, f64, bool)> {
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
pub(super) fn member_key(p: &Pool, member: &str) -> String {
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
pub(super) fn policy_class(pol: &Value) -> Option<String> {
    pol["class"].as_str().map(|c| c.trim().to_lowercase()).filter(|c| !c.is_empty() && c != "unknown" && c != "?")
}

/// The plan a pool member holds (`member_policy`, kernel.rs pool_pace: member KEY -> its effective plan, so the lookup
/// goes through member_key()), when proven: the policy's class. None when the pool names no plan for it or it is UNKNOWN.
/// A pool of ONE named plan (its `plans`) holds that plan for every member it lists; and a pool is one plan's pool when
/// every member it names proves that same plan, so an unpolicied member of it reads that plan too (a plan is a property
/// of the account, not of its measurement). A many-plan pool never proves one plan for all its members.
pub(super) fn member_plan(p: &Pool, member: &str) -> Option<String> {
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
pub(super) struct Share {
    pub(super) size: f64,
    pub(super) largest: f64,
    /// The size is sized()'s measured-median ESTIMATE, not a tokens-per-percent measurement.
    pub(super) estimated: bool,
    /// (plan, sibling): the member has no size of its own and counts its same-plan sibling's.
    pub(super) by_plan: Option<(String, String)>,
}

/// The pool among `all` (the judged pool first, then its family siblings) that names `account`, and its share: its
/// own size index over the pool's largest, from the published `unit_basis` (publisher/kernel.rs sized(): a measured
/// tokens-per-percent weight, an unmeasured member at the measured median, said estimated). An account the pool
/// names but never measured is not a zero: it counts what its plan's measured sibling counts, the same size share
/// (a nearly-spent sibling's week is not a flat 100), and only a sibling of the member's OWN plan sizes it. None
/// when no size proves it.
pub(super) fn member_share<'a>(all: &[&'a Pool], account: &str) -> (Option<&'a Pool>, Option<Share>) {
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
pub(super) fn earned_resets(p: &Pool, rooms: &[&Pool]) -> (f64, Option<String>) {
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

pub(super) fn aged_draw(p: &Pool, now: f64) -> (f64, Option<String>) {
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

pub(super) fn num(v: &Value) -> Option<f64> {
    crate::rooms::num(v)
}
