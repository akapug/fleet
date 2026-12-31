use super::modes::*;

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
pub(super) fn five_hour_note(room: &Map<String, Value>, now: f64) -> Option<String> {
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
pub(super) fn next_refill(p: &Pool, rooms: &[&Pool], now: f64) -> Option<(f64, String)> {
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
pub(super) fn shut_for_hours(q: &Pool) -> f64 {
    let Some(fold) = q.room.get("fold").filter(|f| f["room"]["unread"].as_array().is_none_or(Vec::is_empty)) else { return 0.0 };
    fold["accounts"].as_array().into_iter().flatten()
        .filter(|a| !crate::publisher::fold::drawable(a) && a["unsized"] != true && a["excluded"].is_null()
            && a["meters"].as_array().into_iter().flatten().any(|m| m["kind"] == "5h" && num(&m["used_pct"]).is_some_and(|u| u >= 100.0)))
        .map(|a| num(&a["size"]).unwrap_or(1.0) * num(&a["left_pct"]).unwrap_or(0.0))
        .sum()
}

/// Cumulative actual use vs cumulative even-pace use across `p` and its distinct sibling account pools in `rooms`: returns `(Some(used_pct), Some(even_used_pct))`, or `(None, None)` when `p`'s own level or reset instant did not read.
pub(super) fn cumulative_even_pace(p: &Pool, rooms: &[&Pool]) -> (Option<f64>, Option<f64>) {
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
