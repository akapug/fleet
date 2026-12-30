//! Which rows a seat's living helpers work right now, and who owns the rows a seat helps with.

use super::{pass_headless, pass_spawn_takes, ACTIVE_PASS_READS};
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub fn seat_living_helper_rows(
    global: &Path,
    state_root: &Path,
    seat: &str,
    now: f64,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
) -> Result<BTreeSet<String>, String> {
    seat_living_helper_rows_with_headless(global, state_root, seat, now, claude_census, None)
}

fn seat_living_helper_rows_with_headless(
    global: &Path,
    state_root: &Path,
    seat: &str,
    now: f64,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
    headless: Option<&fleetd_seats::duty::HeadlessSnapshot>,
) -> Result<BTreeSet<String>, String> {
    let mut rows = match headless {
        Some(snap) => snap.helper_rows(seat),
        None => pass_headless(global, state_root)?.helper_rows(seat),
    };
    let has_census = claude_census.is_some() || crate::lane_census::bound_claude_census(global).is_some();
    let in_app_key = (
        global.to_path_buf(),
        state_root.to_path_buf(),
        seat.to_ascii_lowercase(),
        has_census,
    );
    let cached = ACTIVE_PASS_READS.with(|slot| {
        let guard = slot.borrow();
        let reads = guard.as_ref()?;
        reads.living_in_app.get(&in_app_key).cloned().or_else(|| {
            // If an earlier caller in the same pass scope already read this seat with an explicit census
            // (e.g. plan-lead-tick's carried_map), reuse that result instead of cold-scanning without census.
            (!has_census)
                .then(|| {
                    let census_key = (
                        in_app_key.0.clone(),
                        in_app_key.1.clone(),
                        in_app_key.2.clone(),
                        true,
                    );
                    reads.living_in_app.get(&census_key).cloned()
                })
                .flatten()
        })
    });
    let in_app = match cached {
        Some(res) => res?,
        None => {
            let res = if state_root != global.join("fleetd-front") && state_root.join("seats").is_dir() {
                crate::lane_census::living_in_app_helper_rows_in(
                    global,
                    Some(state_root),
                    seat,
                    now,
                    claude_census,
                    &fleetd_seats::lifecycle::RealStat::at(Path::new("/proc")),
                )
            } else {
                crate::lane_census::living_in_app_helper_rows(global, seat, now, claude_census)
            };
            ACTIVE_PASS_READS.with(|slot| {
                if let Some(reads) = slot.borrow_mut().as_mut() {
                    reads.living_in_app.insert(in_app_key, res.clone());
                }
            });
            res?
        }
    };
    rows.extend(in_app.into_iter().map(|r| fleetd_infra::helperplaces::split_row_key(&r).0.to_owned()));
    Ok(rows)
}

pub fn active_helper_owners_for_seat(
    global: &Path,
    seat: &str,
    now: f64,
    running: Option<&crate::lane_census::Running<'_>>,
) -> Result<BTreeMap<String, String>, String> {
    active_helper_owners_for_seat_in(global, &global.join("fleetd-front"), seat, now, running)
}

/// [`active_helper_owners_for_seat`] with an explicit front `state_root` (used by `fleetd-front` when its state
/// root is configured outside `<global>/fleetd-front`).
pub fn active_helper_owners_for_seat_in(
    global: &Path,
    state_root: &Path,
    seat: &str,
    now: f64,
    running: Option<&crate::lane_census::Running<'_>>,
) -> Result<BTreeMap<String, String>, String> {
    active_helper_owners_for_seat_with_census(global, state_root, seat, now, running, None)
}

/// [`active_helper_owners_for_seat_in`] with an optional planner-backed Claude [`SubagentCensus`] so
/// `helperdoor::living_brief` skips already-ended subagents without `finished: true` and AGY sessions
/// already walked by `lane_census::running_helper_rows` are not walked a second time.
pub fn active_helper_owners_for_seat_with_census(
    global: &Path,
    state_root: &Path,
    seat: &str,
    now: f64,
    running: Option<&crate::lane_census::Running<'_>>,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
) -> Result<BTreeMap<String, String>, String> {
    active_helper_owners_for_row_in(global, state_root, seat, None, now, running, claude_census)
}

pub fn active_helper_owners_for_row_in(
    global: &Path,
    state_root: &Path,
    seat: &str,
    row_owner: Option<&str>,
    now: f64,
    running: Option<&crate::lane_census::Running<'_>>,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
) -> Result<BTreeMap<String, String>, String> {
    fleetd_bones::clock::note_spent("helper_owners", || {
        active_helper_owners_for_row_read(global, state_root, seat, row_owner, now, running, claude_census)
    })
}

fn active_helper_owners_for_row_read(
    global: &Path,
    state_root: &Path,
    seat: &str,
    row_owner: Option<&str>,
    now: f64,
    running: Option<&crate::lane_census::Running<'_>>,
    claude_census: Option<&fleetd_seats::helperdoor::SubagentCensus>,
) -> Result<BTreeMap<String, String>, String> {
    let headless = pass_headless(global, state_root)?;
    let mut owners = headless.helper_owners(None);
    let v = super::values_arc(global);
    let memo_s = v.get("stopguard.slots_memo_s").and_then(Value::as_f64).filter(|n| n.is_finite() && *n > 0.0).unwrap_or(300.0);
    let max_bytes = v.get("planner.slots_memo_max_bytes").and_then(Value::as_f64).filter(|n| n.is_finite() && *n >= 1.0).unwrap_or(65536.0) as u64;
    let knobs = crate::lane_census::Knobs::of(&v).ok();
    let mut add_in_agent = |target_seat: &str| -> Result<(), String> {
        let memo_path = crate::lane_census::slots_memo_path(global, &v, target_seat);
        let mut agy_covered = false;
        if let Ok(Some(session)) = crate::lane_census::session_from_memo(&memo_path, target_seat, now, memo_s, max_bytes) {
            if let Some(knobs) = knobs.as_ref() {
                for (row, who) in crate::lane_census::running_helper_rows(Some(&session), target_seat, now, knobs, running)? {
                    let base = fleetd_infra::helperplaces::split_row_key(&row).0.to_owned();
                    owners.entry(base).or_insert(who);
                }
                let tpath = session.get("transcript_path").and_then(Value::as_str).unwrap_or("");
                if !tpath.is_empty() && tpath.contains(".gemini") {
                    agy_covered = true;
                }
            }
        }
        if agy_covered {
            // `running_helper_rows` already walked the AGY parent (depth < 4) using the fresh memo;
            // enrich with headless helper cwd/cmdline rows without re-walking AGY transcripts.
            for row in headless.helper_rows(target_seat) {
                owners.entry(row).or_insert_with(|| format!("headless helper of {target_seat}"));
            }
        } else {
            // Fail-closed in-app check for live hook-bearing seats with stale/missing slots memos (`seat_living_helper_rows`).
            for row in seat_living_helper_rows_with_headless(global, state_root, target_seat, now, claude_census, Some(&headless))? {
                owners.entry(row).or_insert_with(|| format!("in-agent helper of {target_seat}"));
            }
        }
        Ok(())
    };
    add_in_agent(seat)?;
    if let Some(owner) = row_owner.map(str::trim).filter(|o| !o.is_empty() && !o.eq_ignore_ascii_case(seat)) {
        add_in_agent(owner)?;
    }
    let ttl = fleetd_infra::spawnreserve::RESERVATION_TTL_S;
    let hooks_root = global.join(".state/hooks");
    if let Some(takes) = pass_spawn_takes(&hooks_root, ttl, now) {
        for take in takes.iter() {
            for row in &take.rows {
                let base = fleetd_infra::helperplaces::split_row_key(row).0.to_owned();
                owners.entry(base).or_insert_with(|| take.owner_words());
            }
        }
    }
    Ok(owners)
}
