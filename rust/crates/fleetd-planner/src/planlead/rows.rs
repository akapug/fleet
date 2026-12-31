use super::planlead::*;

pub(crate) type OfferKey = (i64, u64);

pub(super) const SECS_PER_HOUR: f64 = 3600.0;

pub(crate) fn offer_key(row: &Value) -> OfferKey {
    let rank = row.as_object().map_or(fleetd_infra::intent::PRIORITIES.len() as i64, |m| fleetd_tasks::record::rank_key(m, &[]).0);
    // Seconds since the epoch: a finite, non-negative due orders by value; anything else is no due.
    let due = row["due"].as_f64().filter(|d| d.is_finite() && *d >= 0.0).map_or(u64::MAX, |d| d as u64);
    (rank, due)
}

/// One row whose close proposal waits for an answer.
pub(super) struct CloseAsk {
    pub(super) id: String,
    pub(super) at: Option<f64>,
}

pub(super) fn close_asks(held: &[Value], root: &Path, seat_aliases: &BTreeMap<String, String>) -> Vec<CloseAsk> {
    let mut proj_cache: std::collections::HashMap<String, Option<String>> = std::collections::HashMap::new();
    let mut out: Vec<CloseAsk> = held.iter().filter_map(|row| {
        let map = row.as_object()?;
        if fleetd_tasks::record::closed(map) {
            return None;
        }
        let proposal = map.get("close_proposal").filter(|p| p.is_object())?;
        let project = map.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
        let prop_proj = proposal.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty());
        if let (Some(rp), Some(pp)) = (project, prop_proj) {
            if rp != pp {
                let rkey = proj_cache
                    .entry(rp.to_owned())
                    .or_insert_with(|| fleetd_tasks::custodyserve::project_key(root, Some(rp)))
                    .clone();
                let pkey = proj_cache
                    .entry(pp.to_owned())
                    .or_insert_with(|| fleetd_tasks::custodyserve::project_key(root, Some(pp)))
                    .clone();
                if rkey.is_none() || rkey != pkey {
                    return None;
                }
            }
        }
        if !fleetd_tasks::close_proposal::proposal_unanswered(map, Some(root), seat_aliases) {
            return None;
        }
        Some(CloseAsk {
            id: row_id(row).to_owned(),
            at: proposal.get("at").and_then(Value::as_f64).filter(|t| t.is_finite()),
        })
    }).collect();
    out.sort_by(|a, b| a.at.unwrap_or_default().total_cmp(&b.at.unwrap_or_default()).then_with(|| a.id.cmp(&b.id)));
    out
}

/// One project group's lines while a fire composes it: its pair lines, its hand-off lines, the row ids its pairs name,
/// and how many of its rows moved to a seat with room since its lead last heard.
#[derive(Default)]
pub(super) struct GroupLines {
    pub(super) pairs: Vec<String>,
    pub(super) hands: Vec<String>,
    pub(super) idle: Vec<String>,
    pub(super) briefs: Vec<String>,
    pub(super) escalated_looks: Vec<String>,
    pub(super) ids: Vec<String>,
    /// How many of its rows moved to a seat with room since its lead last heard.
    pub(super) moved: usize,
}

/// How a told group's ids mark a starved seat, apart from row ids.
pub(super) const STARVED_ID: &str = "starved:";
/// How they mark a row that went out for a lead's group or for one who owes briefs: its clock starts.
pub(super) const ROW_ID: &str = "row:";
/// How the kept places clock marks a seat that holds a ready row.
pub(super) const READY: &str = "ready:";
/// How they mark a moved row the group's line counted.
pub(super) const MOVED_ID: &str = "moved:";
pub(super) const FINISHED_ROW_MIN: usize = 5;
/// The finished rows that count names, oldest first.
pub(super) const FINISHED_ROW_NAMES: usize = 10;
pub(super) fn no_work_now(row: &Map<String, Value>, now: f64) -> bool {
    fleetd_tasks::resident::offer::is_waiting(row, now).is_some() || fleetd_tasks::resident::liveseen::awaits_look(row, now)
}

pub(super) fn live_freed_look(row: &Value, owner: &str, seat_aliases: &BTreeMap<String, String>) -> bool {
    let Some(freed) = row.get("after_freed").and_then(Value::as_f64).filter(|t| t.is_finite()) else { return false };
    let Some(items) = row.get("after").and_then(Value::as_array) else { return false };
    if items.is_empty() || !items.iter().all(|i| i.as_str().is_some_and(|s| s.starts_with("live:"))) {
        return false;
    }
    fleetd_tasks::resident::idleassigned::answered_before(row, &owner.to_lowercase(), seat_aliases, freed)
        && !fleetd_tasks::resident::idleassigned::acted_after(row, freed)
}

/// How they mark a row named on the "needs a brief" list.
pub(super) const BRIEF_ID: &str = "brief:";
pub(super) const LOOK_SENT_ID: &str = "look_sent:";
/// How they mark a look-owed row escalated once to the project lead after unanswered tries (`look_escalated:<row_id>`).
pub(super) const LOOK_ESCALATED_ID: &str = "look_escalated:";
