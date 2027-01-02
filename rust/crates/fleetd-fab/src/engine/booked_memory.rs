
use super::*;

/// The node record's key for the memory programs outside fab hold there, {cgroup path: bytes}, of the same answer as its
/// free memory.
pub(crate) const OUTSIDE_MEM_KEY: &str = "outside_mem";
/// The node record's key for what a program outside fab can take, of the same answer as `memory_available_bytes`.
pub(crate) const OUTSIDE_FREE_KEY: &str = "outside_free";
/// The record's key for the units a booking's programs outside fab run in.
pub(super) const UNITS_KEY: &str = "units";
const MAX_UNITS: usize = 16;

/// The memory of one or more bookings on a node.
#[derive(Debug, Clone, Default)]
pub(super) struct BookedMemory { pub(super) gb: u64, held: u64, outside: u64, owners: Vec<String> }

impl BookedMemory {
    /// The bytes of it that nothing holds yet: they come off the node's free memory. With no such reading all of it does.
    /// The part that waits for programs outside fab (`outside`) comes first off what those can take beyond fab's room.
    pub(super) fn unheld(&self, node: &NodeRecord) -> u64 {
        let whole = self.gb.saturating_mul(crate::BYTES_PER_GIB);
        if node.memory_available_bytes == 0 { return whole; }
        let beyond = node.extra.get(OUTSIDE_FREE_KEY).and_then(Value::as_u64).unwrap_or(0).saturating_sub(node.memory_available_bytes);
        whole.saturating_sub(self.held).saturating_sub(self.outside.min(beyond))
    }

    /// Whose they are; None without one.
    pub(super) fn owner(&self) -> Option<String> { (!self.owners.is_empty()).then(|| self.owners.join(", ")) }
}

/// Whether one of two cgroup paths is the other or lies in it.
fn overlap(a: &str, b: &str) -> bool {
    let (long, short) = if a.len() < b.len() { (b, a) } else { (a, b) };
    long.strip_prefix(short).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The bytes `booking`'s units hold on `node`. `counted`: the cgroups already taken for a booking there, so no program's
/// memory stands for two. A unit that holds little, is gone, or whose bare name two cgroups have is not counted.
fn outside<'n>(node: &'n NodeRecord, booking: &NodeBooking, counted: &mut Vec<&'n str>) -> u64 {
    let (Some(held), Some(units)) = (node.extra.get(OUTSIDE_MEM_KEY).and_then(Value::as_object), booking.extra.get(UNITS_KEY).and_then(Value::as_array)) else { return 0 };
    let mut sum = 0u64;
    for unit in units.iter().filter_map(Value::as_str) {
        let mut named = held.iter().filter(|(path, _)| path.strip_suffix(unit).is_some_and(|up| up.is_empty() || !unit.starts_with('/') && up.ends_with('/')));
        let (Some((path, bytes)), None) = (named.next(), named.next()) else { continue };
        if counted.iter().any(|c| overlap(c, path)) { continue; }
        counted.push(path);
        sum = sum.saturating_add(bytes.as_u64().unwrap_or(0));
    }
    sum
}

/// The units `--unit` names: systemd's own reading of a name (`x` is x.service), or a cgroup's whole path.
pub(super) fn asked_units(params: &Value) -> Result<Vec<String>, FabError> {
    let Some(asked) = params.get(UNITS_KEY).filter(|v| !v.is_null()) else { return Ok(Vec::new()) };
    let bad = || FabError::bad_request("--unit takes the systemd units the run's programs are in: NAME.service, NAME.slice, NAME.scope or a cgroup's /path, with commas between");
    asked.as_array().ok_or_else(bad)?.iter().map(|unit| {
        let unit = unit.as_str().map(|u| u.trim().trim_end_matches('/')).filter(|u| !u.is_empty() && u.len() <= 400 && !u.chars().any(|c| c.is_whitespace() || c.is_control())).ok_or_else(bad)?;
        if unit.starts_with('/') { return Ok(unit.to_owned()); }
        if unit.contains('/') { return Err(bad()); }
        Ok(if [".service", ".slice", ".scope"].iter().any(|kind| unit.ends_with(kind)) { unit.to_owned() } else { format!("{unit}.service") })
    }).collect()
}

/// `asked` added to the units a booking has, the latest named kept.
pub(super) fn add_units(booking: &mut BTreeMap<String, Value>, asked: Vec<String>) {
    if asked.is_empty() { return; }
    let mut units: Vec<String> = booking.get(UNITS_KEY).and_then(Value::as_array).into_iter().flatten()
        .filter_map(Value::as_str).filter(|u| !asked.iter().any(|a| a == u)).map(str::to_owned).collect();
    units.extend(asked);
    units.drain(..units.len().saturating_sub(MAX_UNITS));
    booking.insert(UNITS_KEY.to_owned(), json!(units));
}

impl JobEngine {
    /// The memory of `bookings` on `node`. `jobs`: what their holders' fab jobs hold counts as held too (a reader that
    /// already gives those jobs' memory back passes false).
    pub(super) fn booked_memory<'b>(&self, snap: &StoreSnapshot, node: &NodeRecord, bookings: impl IntoIterator<Item = &'b NodeBooking>, jobs: bool) -> BookedMemory {
        let (mut all, mut counted) = (BookedMemory::default(), Vec::new());
        for booking in bookings {
            let Some(gb) = booking.booked_mem_gb() else { continue };
            let held = outside(node, booking, &mut counted).saturating_add(if jobs { self.holder_resident_bytes(snap, booking) } else { 0 });
            all.gb = all.gb.saturating_add(gb);
            let (whole, named) = (gb.saturating_mul(crate::BYTES_PER_GIB), booking.extra.get(UNITS_KEY).and_then(Value::as_array).is_some_and(|u| !u.is_empty()));
            all.held = all.held.saturating_add(held.min(whole));
            if named { all.outside = all.outside.saturating_add(whole.saturating_sub(held)); }
            all.owners.push(booking.owner.clone());
        }
        all
    }

    /// What the fab jobs that draw on `booking` hold, as each one's last lookup read it (`observed_memory_bytes`).
    fn holder_resident_bytes(&self, snap: &StoreSnapshot, booking: &NodeBooking) -> u64 {
        let g = self.config.fleet_global_dir();
        snap.jobs.values()
            .filter(|j| j.state.is_live() && j.assigned_host.as_deref() == Some(booking.host.as_str()) && job_draws_booking_in(g, booking, j))
            .filter_map(|j| j.extra.get("observed_memory_bytes").and_then(Value::as_u64))
            .fold(0u64, u64::saturating_add)
    }
}
