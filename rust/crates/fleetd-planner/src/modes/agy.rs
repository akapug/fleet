use super::modes::*;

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

pub(super) fn meter_still(p: &Pool, _s: &Settings) -> bool {
    const UNSPENT_STILL_WINDOW_S: f64 = 7200.0;
    let Some(pace) = pace_window(p, UNSPENT_STILL_WINDOW_S) else { return false };
    let empty = |k: &str| pace.get(k).is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty));
    measured(pace) && num(&pace["spent"]) == Some(0.0) && empty("short") && empty("idle") && empty("stale_base")
}

/// The pool's own fold pace over its shortest window of at least `min_s` seconds, or None (no fold, no such window).
pub(super) fn pace_window(p: &Pool, min_s: f64) -> Option<&Value> {
    let paces = p.room.get("fold").and_then(|f| f.get("pace")).and_then(Value::as_array);
    paces.into_iter().flatten().filter(|x| num(&x["seconds"]).unwrap_or(0.0) >= min_s)
        .min_by(|a, b| num(&a["seconds"]).unwrap_or(0.0).total_cmp(&num(&b["seconds"]).unwrap_or(0.0)))
}

/// A fold pace window that MEASURED its figure: no doubt named, not a floor.
pub(super) fn measured(pace: &Value) -> bool {
    pace["why"].is_null() && pace["floor"] == Value::Bool(false)
}

/// Whether `seat` could draw `pool` for the spent-pools binding: `draws`, except that a seat bound to no account beside a pool read under one is UNKNOWN, never that pool's spender.
pub(super) fn could_draw(seat: &RosterSeat, pool: &Pool, accounts: &BTreeMap<String, String>) -> Option<bool> {
    let unbound = seat.account.as_deref().is_none_or(str::is_empty) && pool_account(pool, accounts).is_some();
    match draws(seat, pool, accounts) {
        None if unbound => None,
        None => Some(true),
        told => told,
    }
}

/// The spent-pools binding: (binding pool index, unspent pool names, the seats bound to no account set aside as UNKNOWN).
pub(super) fn spent_pools(pools: &[&Pool], roster: Option<&[&RosterSeat]>, working: &[&str], s: &Settings) -> (usize, Vec<String>, Vec<String>) {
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

pub(super) const UNSPENT_WHY: &str = ", unspent: every seat that could draw it is parked, down, on another pool or idle while its meter stood still";

/// What an unspent pool's note adds for the seats bound to no account (`spent_pools`' third answer).
pub(super) fn unbound_said(unknown: &[String]) -> String {
    if unknown.is_empty() {
        return String::new();
    }
    let shown: Vec<&str> = unknown.iter().take(4).map(String::as_str).collect();
    let more = if unknown.len() > 4 { format!(" and {} more", unknown.len() - 4) } else { String::new() };
    format!("; {} seat{} bound to no account read UNKNOWN, never its spender{} ({}{more})", unknown.len(),
            if unknown.len() == 1 { "" } else { "s" }, if unknown.len() == 1 { "" } else { "s" }, shown.join(", "))
}
