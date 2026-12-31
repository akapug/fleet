use super::modes::*;

/// Room `p`'s sibling ACCOUNT pools add (crate::agymeter `account_pools` stamps `account` and `quota_group`):
/// `immediate` is room drawable now (added to `seen.pool.remaining_pct`); `refill` is future sibling refills before
/// `p.forecast.through` that currently drawable room bridges to without running dry beforehand (never added to
/// `seen.pool.remaining_pct` as room today); `forecast` is the conservative dated refill walk over `[now, through]`
/// when `p.forecast` is known with a future horizon, so trace sibling slivers never wipe `dry_before_reset`/`overspend`/
/// `window_lanes` and bridgeable refills lift horizon pacing without defeating `at_reserve`/`floor<=`.
#[derive(Default)]
pub(super) struct Siblings {
    pub(super) immediate: f64,
    pub(super) refill: f64,
    pub(super) notes: Vec<String>,
    pub(super) forecast: Option<crate::pools::Forecast>,
}

pub(super) fn sibling_accounts(p: &Pool, rooms: &[&Pool], now: f64, drawn: f64, short_wall_s: f64) -> Siblings {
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
pub(super) struct MarginalBurn {
    pub(super) base_pct_h: f64,
    pub(super) slope_pct_h: f64,
    pub(super) windows: usize,
    pub(super) min_lanes: f64,
    pub(super) max_lanes: f64,
}

pub(super) const MARGINAL_MIN_WINDOWS: usize = 4;
pub(super) const MARGINAL_MIN_LANE_SPREAD: f64 = 1.0;
pub(super) const MARGINAL_MIN_CORR: f64 = 0.15;

/// Fit `burn(L) = base + slope * L` from paired `(avg_lanes, burn_pct_h)` windows.
/// Returns `None` unless at least 4 windows span >= 1 lane with positive correlation (`r >= 0.15`)
/// and positive marginal slope, so flat or noisy series never fabricate a slope.
pub(super) fn fit_marginal_burn(points: &[(f64, f64)]) -> Option<MarginalBurn> {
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
pub(super) fn weekly_marginal_burn(rooms: &[&Pool], lane_samples: &[(f64, f64)], s: &Settings, now: f64) -> Option<MarginalBurn> {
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

pub(super) fn marginal_burn(p: &Pool) -> Option<MarginalBurn> {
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
pub(super) struct WindowLanes {
    pub(super) avg: f64,
    pub(super) samples: usize,
}

/// Merge per-`(base_family, project)` lane samples matching a mode family's scope (`project` when homed,
/// else excluding `not_projects`) into one time-sorted `(ts, child_subagents)` series.
pub(super) fn family_lane_series(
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

pub(super) fn parse_window_s(word: &str) -> Option<f64> {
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
pub(super) fn lane_burn(p: &Pool) -> Option<(f64, f64, String)> {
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
pub(super) fn window_avg_lanes(samples: &[(f64, f64)], end: f64, win_s: f64) -> Option<WindowLanes> {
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
