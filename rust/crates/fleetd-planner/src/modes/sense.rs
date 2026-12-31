use super::modes::*;

/// Python truth of a JSON value.
pub(super) fn walled_count(room: &serde_json::Map<String, Value>) -> i64 {
    room.get("account_rows").and_then(Value::as_array).into_iter().flatten()
        .filter(|a| num(&a["left_pct"]).is_some_and(|l| l <= 0.0) || num(&a["weekly_used_pct"]).is_some_and(|u| u >= 100.0))
        .count() as i64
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
pub(super) fn legacy_pin(prev: &Value, label: &str, old: &Value, was: f64, (reset, at): (f64, f64), window: f64) -> Option<Value> {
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
pub(super) fn account_count(p: &Pool) -> Option<usize> {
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
pub(super) fn account_lefts(room: &Map<String, Value>) -> Vec<(String, f64)> {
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

pub(super) fn meter_dated(p: &Pool, label: &str, reset: f64, read: Option<f64>, tol: f64) -> bool {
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

pub(super) fn reset_moves(p: &Pool, prev: Option<&Value>, now: f64, tol: f64) -> Vec<(String, f64, f64)> {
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
pub(super) fn refilled_members(p: &Pool, prev: Option<&Value>, tol: f64, now: f64, reset_tol: f64) -> Vec<String> {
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
