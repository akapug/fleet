use super::modes::*;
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
pub(super) const MODE_BAND_TOL_PCT: f64 = 5.0;
pub(super) const MODE_MIN_HOLD_S: f64 = 1800.0;
pub(super) const MODE_MIN_HOLD_ESCAPE_PCT: f64 = 10.0;
pub(super) const MODE_OVERSPEND_SHARE: f64 = 1.25;
pub(super) const MODE_UNKNOWN_HOLD_S: f64 = 600.0;
pub(super) const MODE_FLOOR_HOLD_S: f64 = 3600.0;
pub(super) const WHOLE_BURN: &str = "measured as the pool's whole burn";

pub(crate) fn stamp(t: f64) -> String {
    crate::clock::utc_stamp(t)
}

/// `dry_before_reset UNKNOWN (the room is a floor: 2 accounts past their reset, unread)`: a low-room condition a floor's room
/// cannot prove (the pool line names the accounts).
pub(super) fn floor_unknown(cond: &str, p: &Pool) -> String {
    let n = p.past_reset_unread.len();
    format!("{cond} UNKNOWN (the room is a floor: {n} account{} past their reset, unread)", if n == 1 { "" } else { "s" })
}

/// Python's `%g`-free `%.0f` of a percentage.
pub(super) fn pct0(x: f64) -> String {
    format!("{x:.0}")
}

/// What a usage multiplier's end takes away from a pool, planned before it (`Ctx::multiplier_drop`).
#[derive(Default)]
pub(super) struct LimitDrop {
    /// Pool points by fold member key (`publisher::fold::refill_walk`'s key).
    pub(super) debits: BTreeMap<String, f64>,
    pub(super) points: f64,
    pub(super) said: Vec<String>,
    /// A drop stands on a pool whose members are not folded: its walk is unread.
    pub(super) unwalked: bool,
}

#[derive(Clone)]
pub(super) struct Seen {
    pub(super) pool: Pool,
    pub(super) points: f64,
    pub(super) notes: Vec<String>,
    pub(super) drawn: f64,
    pub(super) drawn_why: Option<String>,
}

/// One judged pool as `pool_views` reads it: the pool, its seen reading, and its events.
pub(super) type JudgedPool<'a> = (&'a Pool, &'a Pool, Vec<(String, String)>);

/// What one judgement reads.
pub(super) struct Ctx<'a> {
    pub(super) s: &'a Settings,
    pub(super) rows: Vec<Row>,
    pub(super) now: f64,
}

impl Ctx<'_> {
    pub(super) fn hard_reserve(&self, family: &str) -> Option<f64> {
        hard_reserve(family, self.s)
    }

    /// A standing override for the family (`capacity.mode_words` `family=MODE|auto:until=YYYYMMDDTHHMMZ[:because=WORDS]`):
    /// its first word that stands. One that lapsed or does not read is passed over, never the end of the search.
    pub(super) fn word(&self, family: &str) -> Option<(String, f64, Option<String>)> {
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

    pub(super) fn reserve(&self, p: &Pool, family: &str) -> Option<(bool, String)> {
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
    pub(super) fn mode_of(&self, p: &Pool, seen: &Pool, family: &str, over: Option<&str>, refused: &[(String, String)], spending: usize)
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
    pub(super) fn by_reading(&self, seen: &Pool, credit: f64, over: Option<&str>) -> (String, String) {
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
    pub(super) fn declared(&self, pools: &[&Pool]) -> BTreeMap<String, (i64, f64, bool)> {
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

    pub(super) fn promised(&self, family: &str, applied: &Value, p: &Pool, rooms: &[&Pool]) -> (f64, Vec<String>, Vec<(f64, f64, String)>) {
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

    pub(super) fn seen(&self, p: &Pool, family: &str, applied: &Value, rooms: &[&Pool]) -> Seen {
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
        // A boost that ends before the last refill is the horizon instead (`to_boost_end`): that room is all to be used by
        // the end, so its drop is not counted a second time.
        let boost = self.boost_end(p, family);
        let drop = if p.quota_known { self.multiplier_drop(p, family, boost.is_some()) } else { LimitDrop::default() };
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
        let horizon = boost.filter(|_| !pool.forecast.adjustment_unread).map(|b| self.to_boost_end(&mut pool, b));
        let said: Vec<String> = drawn_why.into_iter().chain(drop.said).chain(horizon).collect();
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
    pub(super) fn multiplier_drop(&self, p: &Pool, family: &str, to_end: bool) -> LimitDrop {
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
            if to_end && m.member.is_none() {
                continue;
            }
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

    pub(super) fn condition(&self, cond: &str, p: &Pool, room: f64, unread: Option<&str>, over: Option<&str>) -> (Option<bool>, Option<String>) {
        let (holds, why) = self.condition_read(cond, p, room, unread, over);
        if p.floor().is_some() && cond != "always" && (holds == Some(true) || cond == "overspend") {
            return (None, Some(floor_unknown(cond.split("<=").next().unwrap_or(cond), p)));
        }
        (holds, why)
    }

    pub(super) fn condition_read(&self, cond: &str, p: &Pool, room: f64, unread: Option<&str>, over: Option<&str>) -> (Option<bool>, Option<String>) {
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
                    None => {
                        let (mark, line) = match p.room.get("boost_end") {
                            Some(b) => (b["mark"].as_str().unwrap_or_default(), format!("; {}", b["line"].as_str().unwrap_or_default())),
                            None => ("the forecast's last refill", String::new()),
                        };
                        (Some(true), Some(format!("whole pool dry in {} at its pace, {} before {mark}{line}", hours((d - now) / HOUR),
                                                  hours((through - d) / HOUR))))
                    }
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
                    let mark = p.room.get("boost_end").and_then(|b| b["mark"].as_str()).unwrap_or("the forecast's last refill");
                    (Some(true), Some(format!("lands at {lands:.1}% at {mark} in {} at its {burn:.2}%/h pace (within {} points \
                                               of zero)", hours(h), pct0(near))))
                } else {
                    (Some(false), None)
                }
            }
            _ => (Some(false), None),
        }
    }

    pub(super) fn lapse(&self, p: &Pool, room: f64) -> Option<Result<Lapse, String>> {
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

    pub(super) fn reading_events(&self, p: &Pool, prev: Option<&Value>) -> Vec<(String, String)> {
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

    pub(super) fn overspend(&self, p: &Pool) -> Option<String> {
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

    pub(super) fn refill_pace(&self, p: &Pool) -> Option<(f64, String)> {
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

    pub(super) fn allowed(&self, p: &Pool, mode: &str, until: Option<f64>) -> (Option<f64>, String) {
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
        // To the end of a boost no soft reserve, row share or first refill's cap slows the pool: what is left then counts
        // 1/N. Only a floor above the horizon's pace passes it.
        if let Some(line) = p.room.get("boost_end").and_then(|b| b["line"].as_str()) {
            let (pace, why) = floor.filter(|(need, _)| *need > even).unwrap_or_else(|| (even, line.to_owned()));
            return (Some(pace), why);
        }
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

    pub(super) fn account_need_floor(&self, p: &Pool, spendable_cap: f64, first_refill_cap: Option<f64>) -> Option<(f64, String)> {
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

    pub(super) fn per_lane(&self, p: &Pool, running: Option<i64>, spenders: i64, samples: &[(f64, f64)], leads: &[(f64, f64)])
                -> (f64, String, f64) {
        if let Some((b, seconds, win)) = lane_burn(p).filter(|(b, _, _)| *b > 0.0 && marginal_burn(p).is_none()) {
            let end = p.measured_at.or_else(|| p.age_s.map(|a| self.now - a)).unwrap_or(self.now).min(self.now);
            let helpers = window_avg_lanes(samples, end, seconds).filter(|wl| wl.avg >= 1.0);
            if let Some((wl, lead)) = helpers.zip(window_avg_lanes(leads, end, seconds).filter(|l| l.avg > 0.0)) {
                // Each lead session and each helper takes an equal share of the measured burn.
                return (b / (wl.avg + lead.avg), format!("measured over {:.1} helpers beside {:.1} lead sessions at work over {win} \
                                                          ({} samples)", wl.avg, lead.avg, wl.samples), lead.avg);
            }
        }
        let (rate, basis) = self.per_lane_of_all(p, running, spenders, samples);
        (rate, basis, 0.0)
    }

    fn per_lane_of_all(&self, p: &Pool, running: Option<i64>, spenders: i64, samples: &[(f64, f64)]) -> (f64, String) {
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

    pub(super) fn window_lanes(&self, p: &Pool, mode: &str, until: Option<f64>, spenders: i64, (rate, basis, lead): (f64, String, f64))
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
        } else if lead > 0.0 {
            let agents = pace / rate;
            lanes = (agents - lead).floor().max(0.0) as i64;
            why = format!("{why}; {agents:.1} at work at {rate:.3}%/h each, less the {lead:.1} lead sessions");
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
    pub(super) fn pool_views(&self, family: &str, judged: &[JudgedPool], spenders: &[&Spender],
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
                self.window_lanes(seen, &mode, until, mine.len() as i64, self.per_lane(seen, used, mine.len() as i64, &[], &[]))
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
            out.insert(p.name.clone(), PoolView { pool: p.name.clone(), mode, why, lanes, lanes_why, used, window_lanes: window, seats, binds,
                                                  window_basis: basis, read_at: p.measured_at.or(p.age_s.map(|a| self.now - a)),
                                                  account: pool_account(p, &accounts).map(str::to_owned), read_pct: p.remaining_pct.filter(|_| p.quota_known),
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
    pub(super) fn main_paces(&self, rooms: &[&Pool], judged: &[(&Pool, &str, &Pool)], mine: &[&Spender], roster: Option<&[&RosterSeat]>) -> Vec<MainPace> {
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
    pub(super) fn plan_filled(&self, p: &Pool, mode: &str, lanes: Option<i64>, why: String) -> (Option<i64>, String) {
        if lanes.is_some() || LOUD.contains(&mode) || mode == "UNKNOWN" || p.room.get("meter").and_then(Value::as_str) != Some(FREE_METER) {
            return (lanes, why);
        }
        let words = p.room.get("meter_models").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
        match words.into_iter().find_map(|w| plan_lanes(w.trim(), self.s)) {
            Some((n, said)) => (i64::try_from(n).ok(), format!("plan constant {said}, the free meter's ({why})")),
            None => (lanes, why),
        }
    }

    pub(super) fn step_lanes(&self, row: &mut Mode, last: &Value, jump: Option<&str>) {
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

    pub(super) fn refill_waste(&self, row: &Mode, seen: &Pool) -> Option<(i64, String)> {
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

    pub(super) fn stated(&self, family: &str, members: &[String], mode: &str, lanes: (Option<i64>, &str, &str, Option<&str>),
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

pub(super) fn settle_windfalls(cx: &Ctx, family: &str, rooms: &[&Pool], last_states: &[Option<&Value>], readings: &[Vec<(String, String)>],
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

/// A free meter's measured share of the hour for a family's pools, or None: a pool whose meter is paid has a speed and
/// needs no wall reading, and a seat whose rest record did not read leaves the share UNKNOWN (never a clean hour).
///
/// The seats whose walls count are the pool's own — `declared_seats` the board names on the line, else the pool's
/// members, else the family's spenders (`mine`). Reading only `mine` read no wall at all on the live free devin meter:
/// its room names `demogc` in `declared_seats` while the memos carry no spender under that name, so the
/// walls listed "none" though the record held one.
pub(super) fn free_share_of(rooms: &[&Pool], mine: &[&Spender], root: &std::path::Path, _s: &Settings, now: f64) -> Option<FreeShare> {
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
pub(super) fn loop_scope(root: &std::path::Path, project: Option<&str>, not_projects: &[String], seats: &[Spender], roster: Option<&[RosterSeat]>) -> crate::looptest::Scope {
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
        // Antigravity measures its lead sessions by itself: the base of its slope, or none where the lanes never changed.
        let lead_samples = if base == "antigravity" { Vec::new() } else {
            family_lane_series(lane_samples, &crate::reading::lead_key(base), project.as_deref(), &not_projects)
        };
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
                    let cost = cx.per_lane(&seen.pool, used, spenders, &fam_samples, &lead_samples);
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
                    view.used = row.used;
                    view.window_lanes = row.window_lanes;
                    view.window_basis.clone_from(&row.basis);
                    view.read_at = row.read_at;
                    view.read_pct = row.read_pct;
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
