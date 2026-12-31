use super::modes::*;

/// The meter catalog's pool word for a free meter (meters.json `"pool": "free"`).
pub const FREE_METER: &str = "free";

pub(super) const FREE_WALL_WINDOW_S: f64 = 24.0 * HOUR;

pub(super) const FREE_WORKED_WINDOW_S: f64 = HOUR;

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
pub(super) fn fold_matches_weekly_meter(p: &Pool, remaining: f64, reset: f64, read: f64, now: f64) -> bool {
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
