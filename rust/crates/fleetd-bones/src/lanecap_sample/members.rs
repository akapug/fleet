//! Project use is a partition of the board's lane-minutes, never an additional meter.
//! Old rows, guests, mixed turns and workers without a mark stay in the unnamed remainder.

use super::{helpers_of, HalfHour, LEDGER, MEMBER_LABEL};
use fleetd_infra::time::Zone;
use fleetd_infra::outside::Member;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Seat -> linked people and their [turn starts, helper starts, running lane samples].
pub type BySeat = BTreeMap<String, Vec<(Member, [u64; 3])>>;

fn add(into: &mut BySeat, seat: &str, who: Member, counts: [u64; 3]) {
    let people = into.entry(seat.to_owned()).or_default();
    if let Some((person, sum)) = people.iter_mut().find(|(m, _)| m.key() == who.key()) {
        *person = who;
        for (n, add) in sum.iter_mut().zip(counts) { *n = n.saturating_add(add); }
    } else {
        people.push((who, counts));
    }
}

// Old nonempty maps also came from partial scans. Presence alone cannot certify those records.
pub(super) const COMPLETE: &str = "member_scan_complete";

pub(super) fn sample(state: &Path, row: &Value) -> Option<Value> {
    use std::os::unix::fs::PermissionsExt;
    let now = row["at"].as_f64()?;
    let seats = row["seats"].as_array()?;
    if !state.join("outside").is_dir() || state.metadata().ok()?.permissions().mode() & 0o077 != 0 {
        return None;
    }
    // Under the ring lock: a restart or another sampler cannot recount the previous interval.
    let since = match fleetd_infra::fs::read_no_follow(&state.join(LEDGER), 256 << 10, true) {
        Ok((bytes, _)) => {
            // Never silently step past a damaged latest row and count its starts twice.
            let last = bytes.strip_suffix(b"\n")?.rsplit(|b| *b == b'\n').next()?;
            serde_json::from_slice::<Value>(last).ok()?["at"].as_f64().filter(|at| *at <= now)?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => now - 60.0,
        Err(_) => return None,
    };
    let names: Vec<_> = seats.iter().filter_map(|e| e[0].as_str()).collect();
    let (mut work, mut complete) = fleetd_infra::outside::member_work(state.parent()?, &names, since, now);
    complete &= row.get("unknown").is_none_or(|v| v.as_array().is_some_and(Vec::is_empty));
    let mut members = BySeat::new();
    for entry in seats {
        let (Some(seat), Some(running_count), Some(helpers)) = (entry[0].as_str(), entry[3].as_i64(), helpers_of(entry)) else {
            complete = false;
            continue;
        };
        let Some(w) = work.remove(&seat.to_lowercase()) else { complete = false; continue };
        complete &= running_count >= helpers && !entry[5].as_str().is_some_and(|s| s.starts_with("turn ?"));
        let mut running = Vec::new();
        if running_count > helpers { running.extend(w.working); }
        // More marks than working helpers: the board cannot tell which are waiting.
        if w.helping.len() as i64 <= helpers { running.extend(w.helping); } else { complete = false; }
        for (i, names) in [w.turns, w.helpers, running].into_iter().enumerate() {
            for who in names {
                let mut counts = [0; 3];
                counts[i] = 1;
                add(&mut members, seat, who, counts);
            }
        }
    }
    if !complete && members.is_empty() { return None; }
    let mut out = row.clone();
    out[MEMBER_LABEL] = json!(members);
    if complete { out[COMPLETE] = Value::Bool(true); }
    Some(out)
}

/// Validate while folding: a bad tuple must neither erase its good neighbours nor certify zero.
pub(super) fn fold(into: &mut BySeat, seat: &str, raw: Option<&Value>, running: i64) -> bool {
    let Some(raw) = raw else { return true };
    let Some(raw) = raw.as_array() else { return false };
    let mut valid = true;
    let mut left = running.max(0) as u64;
    for value in raw {
        let Ok((who, counts)) = serde_json::from_value::<(Member, [u64; 3])>(value.clone()) else { valid = false; continue };
        if [&who.home, &who.project, &who.id].iter().any(|s| s.trim().is_empty()) || counts[2] > left {
            valid = false;
            continue;
        }
        left -= counts[2];
        add(into, seat, who, counts);
    }
    valid
}

#[derive(Default, Debug, PartialEq)]
pub struct Use {
    pub turns: u64,
    pub helpers: u64,
    pub minutes: u64,
    pub claude_minutes: u64,
}

impl Use {
    fn add(&mut self, [turns, helpers, minutes]: [u64; 3], family: &str) {
        self.turns = self.turns.saturating_add(turns);
        self.helpers = self.helpers.saturating_add(helpers);
        self.minutes = self.minutes.saturating_add(minutes);
        if matches!(family.split('@').next(), Some("anthropic" | "claude")) {
            self.claude_minutes = self.claude_minutes.saturating_add(minutes);
        }
    }

    pub fn hours(&self) -> f64 { self.minutes as f64 / 60.0 }

    /// An estimate only; never apply this price to another family or to API calls.
    pub fn claude_week_pct(&self) -> f64 { self.claude_minutes as f64 / 60.0 * 0.138 }
}

/// Today, then the seven calendar days ending today. None is the unnamed remainder, not an owner claim.
pub type ProjectUse = BTreeMap<Option<(String, String, String)>, (String, [Use; 2])>;

/// Supply only a verified grant. A linked admin sees just that home and project, never
/// another linked project using the same local workers or the unattributed remainder.
#[derive(Clone, Copy)]
pub enum Scope<'a> {
    LocalOwner,
    LinkedAdmin { home: &'a str, project: &'a str },
    LinkedMember { home: &'a str, project: &'a str, id: &'a str },
}

impl Scope<'_> {
    fn sees(self, who: &Member) -> bool {
        match self {
            Self::LocalOwner => true,
            Self::LinkedAdmin { home, project } => home == who.home && project == who.project,
            Self::LinkedMember { home, project, id } => (home, project, id) == who.key(),
        }
    }
}

pub fn project(halves: &BTreeMap<i64, HalfHour>, project: &str, now: i64, zone: &Zone, scope: Scope<'_>) -> ProjectUse {
    let (y, m, d) = zone.date_at(now);
    let day = fleetd_infra::time::days_from_civil(y, m, d);
    let since = zone.wall_to_utc((day - 6) * 86400);
    let today = zone.wall_to_utc(day * 86400);
    let mut result = ProjectUse::new();
    for (&at, half) in halves.range(since..=now) {
        for (name, seat) in &half.seats {
            if seat.project != project { continue; }
            let mut add = |who: Option<&Member>, counts| {
                let key = who.map(|m| (m.home.clone(), m.project.clone(), m.id.clone()));
                let (name, both) = result.entry(key).or_default();
                if let Some(m) = who { name.clone_from(&m.name); }
                if at >= today { both[0].add(counts, &seat.family); }
                both[1].add(counts, &seat.family);
            };
            let mut left = seat.running.max(0) as u64;
            for (who, counts) in half.members.get(name).into_iter().flatten() {
                left = left.saturating_sub(counts[2]);
                if scope.sees(who) { add(Some(who), *counts); }
            }
            if left > 0 && matches!(scope, Scope::LocalOwner) { add(None, [0, 0, left]); }
        }
    }
    result
}

/// Pure decision for the authenticated turn opener. Never grants access. The caller resolves the
/// person's override and role default from the same project, not from a display label.
#[derive(Debug, PartialEq)]
pub enum Ceiling { NoHold, WaitUntil(i64), Unknown }

pub fn ceiling(owner: bool, person_hours: Option<f64>, role_hours: Option<f64>, today: Option<&Use>, now: i64, zone: &Zone) -> Ceiling {
    let Some(limit) = person_hours.or(role_hours).filter(|_| !owner) else { return Ceiling::NoHold };
    let Some(used) = today.filter(|_| limit.is_finite() && limit >= 0.0) else { return Ceiling::Unknown };
    if used.hours() < limit { return Ceiling::NoHold; }
    let (y, m, d) = zone.date_at(now);
    zone.day_end(y, m, d).map_or(Ceiling::Unknown, Ceiling::WaitUntil)
}
