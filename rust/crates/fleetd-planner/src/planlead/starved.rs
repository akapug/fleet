use super::planlead::*;

pub(super) const TEAMMATE_FAMILIES: [&str; 3] = ["savant", "qwen4", "devin"];

pub(super) fn teammate_families() -> Vec<String> {
    TEAMMATE_FAMILIES.iter().map(|f| (*f).to_owned()).collect()
}

/// Whether the seat is of an always-on family (its memo's family word, else its name).
pub(super) fn always_on(tier: &[String], seat: &SeatRoom) -> bool {
    let family = seat.family.as_deref().unwrap_or(&seat.name).to_lowercase();
    tier.iter().any(|t| family.contains(t.as_str()))
}

/// Why this seat can neither take work nor answer an ask for it: a wall park, a rest (an answers-only one too),
/// a standing freeze, an archive, a retirement/desired-down flag, or an unreadable record of any of them.
pub(super) fn held_off(root: &Path, _s: &Settings, register: &BTreeMap<String, crate::capacity::Seat>, seat: &str, now: f64) -> bool {
    match register.get(seat) {
        Some(entry) if entry.gone.is_some() => return true,
        Some(entry) => match entry.record.as_ref().and_then(Value::as_object) {
            Some(obj) if fleetd_seats::wake::rest::down_of(obj).is_some() => return true,
            Some(_) => {}
            None => return true,
        },
        None => {}
    }
    let records = fleetd_seats::walldoor::Records {
        freeze_dir: Some(fleetd_seats::lifecycle::FREEZE_RECORD_DIR),
        ..fleetd_seats::walldoor::Records::global(root)
    };
    if !matches!(
        fleetd_seats::walldoor::wall_state(&records, seat, now),
        Ok(fleetd_seats::walldoor::WallState::Closed | fleetd_seats::walldoor::WallState::Due { .. })
    ) {
        return true;
    }
    !matches!(fleetd_seats::record::archive_live(root, seat), Ok((None, None)))
}

/// Bounds on a seat's free helper places loaded once per idle sweep: the board's published measured ceilings
/// (`seat-facts.json`), any standing pace cuts / pre-wall drains (`autoswitch.json`), and the seats named in
/// `local-engine-meter.json`.
pub(super) struct PlaceBounds {
    published: BTreeMap<String, (u64, String)>,
    pub(super) cuts: Result<BTreeMap<String, (u64, f64, &'static str)>, String>,
    pub(super) meter_path: PathBuf,
    pub(super) meter_seats: BTreeSet<String>,
    pub(super) local_declared: Vec<String>,
}

impl PlaceBounds {
    pub(super) fn load(root: &Path, s: &Settings, now: f64) -> PlaceBounds {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let meter_path = crate::localmeter::meter_path(&home, s);
        let meter_seats: BTreeSet<String> = fleetd_infra::fs::read_no_follow(&meter_path, 1 << 20, false)
            .ok()
            .and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).ok())
            .and_then(|doc| doc.get("engines")?.as_array().cloned())
            .into_iter()
            .flatten()
            .filter_map(|r| r.get("seat").and_then(Value::as_str).map(str::to_owned))
            .collect();
        PlaceBounds {
            published: crate::usagefold::published_ceilings(root, now),
            cuts: crate::autoswitch::lane_cuts_with(root, s, now),
            meter_path,
            meter_seats,
            local_declared: s.words("capacity.local_meter_seats"),
        }
    }
}

/// Clamp `room` by an effective lane ceiling `lanes` with the board's own count ([`crate::ceilings::free_of`]): 0 admits none,
/// an unread `running` proves none under a bound.
pub(super) fn bound_room(room: i64, lanes: i64, seat: &SeatRoom, parked_x: f64) -> i64 {
    if lanes <= 0 {
        return 0;
    }
    crate::ceilings::free_of(Some(lanes), seat.running, seat.parked, parked_x).map_or(0, |free| room.min(free))
}

/// The seat's free helper places: its memo's, bounded as the board's own count is by its published measured ceiling
/// (`seat-facts.json`; a seat's own word lets the spawn door go past it, and the board still counts no free place), any standing pace cut / pre-wall drain (`autoswitch.json`), and for a seat on a
/// measured local engine no more than the meter's ceiling leaves (none while that meter does not read). A seat whose helpers
/// mostly wait for a machine has none ([`crate::board::finish_first`]).
pub(super) fn places(root: &Path, s: &Settings, seat: &SeatRoom, bounds: &PlaceBounds, now: f64) -> i64 {
    if crate::board::finish_first(seat.running, seat.parked, s).is_some() {
        return 0;
    }
    let parked_x = crate::ceilings::parked_x(s, Some(&seat.name), seat.family.as_deref());
    let mut room = seat.room.unwrap_or_default().max(0);
    if let Some((lanes, _)) = bounds.published.get(&seat.name) {
        room = bound_room(room, i64::try_from(*lanes).unwrap_or(i64::MAX), seat, parked_x);
    }
    match &bounds.cuts {
        Err(_) => return 0,
        Ok(cuts) => {
            if let Some((lanes, _, _)) = cuts.get(&seat.name) {
                room = bound_room(room, i64::try_from(*lanes).unwrap_or(i64::MAX), seat, parked_x);
            }
        }
    }
    if room == 0 {
        return 0;
    }
    let ceiling = crate::localmeter::read_prev(root, &seat.name);
    let metered = ceiling.is_some()
        || bounds.local_declared.contains(&seat.name)
        || bounds.meter_seats.contains(&seat.name);
    if !metered {
        return room;
    }
    if crate::localmeter::read_meter(&bounds.meter_path, &seat.name, now, s).is_err() {
        return 0;
    }
    ceiling.map_or(room, |(lanes, _)| bound_room(room, lanes, seat, parked_x))
}

/// One always-on seat its project's lead is due to be told of.
pub(super) struct Starved {
    pub(super) seat: String,
    pub(super) project: String,
    pub(super) places: i64,
    pub(super) since: f64,
}
