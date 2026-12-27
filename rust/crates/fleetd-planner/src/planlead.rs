
use crate::rooms::g;
use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const PASS_ID: &str = "timer:kernel:tick:plan-lead-tick";
pub const PASS_DOC: &str = "the lead's hourly row: up to runnext.tick_pairs (free seat, waiting row) pairs, the seats' helper places, each pool's room and pace, and the custody proposals awaiting apply, told per project group — runnext.tick_seat or the plan project's lead for its own group, each other project's lead for its own; a lead is also told of an always-on seat that has had free places and no row for runnext.starved_after_s; with neither a pair nor such a seat it says nothing";

pub type Pull = Arc<dyn Fn(usize) -> Value + Send + Sync>;
pub type Digest = Arc<dyn Fn() -> Value + Send + Sync>;
pub type LeadOf = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
/// Duty 8's held rows the tick matches (the board's own `select` over `capacity.held_statuses`).
pub type Rows = crate::board::TaskReader;
/// The seats' room rows (`reading::shared_read`'s `seats_room`): each fresh free-slots memo's running helpers, free
/// places, cap and duty 2's liveness word — what the seats really run, at `now`.
pub type Seats = Arc<dyn Fn(f64) -> Value + Send + Sync>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cited {
    pub at: String,
    pub present: BTreeSet<String>,
}
/// One read of the measured checkout's trunk for every path this fire's offered rows cite, or why it did not read.
pub type Trunk = Arc<dyn Fn(&[String]) -> Result<Cited, String> + Send + Sync>;

pub type Carried = Arc<dyn Fn(&str) -> Result<BTreeSet<String>, String> + Send + Sync>;

/// What one seat's carried-row read answered: the rows its living helpers carry, or why the list did not read.
pub enum CarriedRead {
    Rows(BTreeSet<String>),
    Unread(String),
}

pub type CarriedMap = BTreeMap<String, CarriedRead>;

/// The other duties' reads and the delivery the row uses.
#[derive(Clone, Default)]
pub struct Reads {
    pub pull: Option<Pull>,
    pub digest: Option<Digest>,
    pub lead_of: Option<LeadOf>,
    pub tell: Option<crate::agentcost::Tell>,
    pub rows: Option<Rows>,
    pub seats: Option<Seats>,
    /// The measured checkout's trunk, read for the paths offered rows cite; unbound, no row is judged stale.
    pub trunk: Option<Trunk>,
    /// Lane-fill's reading of one seat, and the handoff door: what moves a ready row to a seat with room (crate::rowmove).
    pub fill: Option<fleetd_tasks::resident::lanefill::Read>,
    pub hand: Option<crate::rowmove::Hand>,
    pub makers: Option<crate::board::MakerReader>,
    pub lands: Option<crate::board::LandsReader>,
    pub carried: Option<Carried>,
}

/// One seat's room row as `seats_room.seats` carries it (crate::reading `seat_row`): the fresh free-slots memo's own
/// report — its running helpers, the places it has free (cap − running), its cap, and duty 2's liveness word.
#[derive(Clone, Debug, Default)]
pub struct SeatRoom {
    pub name: String,
    pub project: Option<String>,
    /// Free helper places: the seat's own memo's, which the tick bounds as the board does; None when the memo's cap did not
    /// read — an uncapped seat's free places are unread, never a guessed count.
    pub room: Option<i64>,
    pub running: Option<i64>,
    /// How many of `running` only wait for a machine; None where the memo does not say.
    pub parked: Option<i64>,
    /// The seat's effective cap as the memo wrote it (None: uncapped).
    pub cap: Option<i64>,
    /// Duty 2's verdict as `live_of` judged it: Some(true) only for a seat that can take work.
    pub live: Option<bool>,
    /// The seat's family as its memo wrote it (None: unread); `runnext.tier_fill` matches it against the teammate families.
    pub family: Option<String>,
    /// Its role takes no offers (`seats.role_traits` `offers:off`, the one resolver): it is never paired (a lead's own place
    /// count always reads free), and its places still count.
    pub no_offers: bool,
    pub posture: crate::board::LoadPosture,
}

/// `seats_room`'s seats as [`SeatRoom`]s, or why the read did not answer ok. `traits` is [`fleetd_seats::duty::role_trait_rows`].
fn seat_rooms(doc: &Value, traits: &[String]) -> Result<Vec<SeatRoom>, String> {
    use fleetd_infra::role_traits::{Traits, OFFERS};
    if doc["state"] != "ok" {
        return Err(doc["why"].as_str().filter(|w| !w.is_empty())
            .map_or_else(|| "the seat rooms did not read".to_owned(), str::to_owned));
    }
    Ok(doc["seats"].as_array().into_iter().flatten().filter_map(|r| {
        let name = r["name"].as_str()?;
        let t = Traits::new(traits, name, r["role"].as_str());
        Some(SeatRoom {
            name: name.to_owned(),
            project: r["project"].as_str().filter(|p| !p.is_empty()).map(str::to_owned),
            room: r["room"].as_i64(),
            running: r["running"].as_i64(),
            parked: r["parked"].as_i64(),
            cap: r["cap"].as_i64(),
            live: r["live"].as_bool(),
            family: r["family"].as_str().filter(|f| !f.is_empty()).map(str::to_owned),
            no_offers: !t.on(OFFERS),
            posture: crate::board::posture_of(&t),
        })
    }).collect())
}

/// One pair the tick names: the free seat, the waiting row, and why this seat.
#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub seat: String,
    pub project: Option<String>,
    pub id: String,
    pub title: String,
    pub why: String,
    /// The repo paths the row cites ([`cited_paths`]), empty when it cites none or `runnext.stale_target_check` is off.
    pub cites: Vec<String>,
}

/// What one fire pairs: the (seat, row) picks up to the bound and the overloaded holders the row names for hand-off —
/// each as (the seat's project, the line) so the hand-off lands in that project's own row. The helpers line is per
/// group and computed at compose time over that group's own seats.
#[derive(Default)]
pub struct Match {
    pub pairs: Vec<Pair>,
    pub handoffs: Vec<(Option<String>, String)>,
    pub dropped_looks: Vec<String>,
}

pub struct Group {
    pub project: Option<String>,
    pub row: String,
    /// The row ids this group's pairs name: kept as offered once its DM goes out.
    pub ids: Vec<String>,
    pub key_tag: String,
}

pub(crate) fn owner(row: &Value) -> Option<&str> {
    row.as_object().and_then(|m| {
        let o = fleetd_tasks::record::owner_of(m);
        (!o.is_empty()).then_some(o)
    })
}

/// The status a row is offered by: `record::work_status`, as the board's ready test and the placement door read it.
/// A native record's clock (`active`, `late`) folds to `in_progress` but is no seat at work.
pub(crate) fn work_status(row: &Value) -> Option<&str> {
    row.as_object().and_then(fleetd_tasks::record::work_status)
}

pub(crate) fn row_id(row: &Value) -> &str {
    row["id"].as_str().unwrap_or_default().trim()
}

fn row_title(row: &Value, work_default: &str) -> String {
    let prefix = fleetd_infra::intent::prefix(row, work_default);
    let title = row["title"].as_str().unwrap_or_default().chars().take(60).collect::<String>();
    format!("{prefix}{title}")
}

fn num(v: Option<i64>) -> String {
    v.map_or("unread".to_owned(), |n| n.to_string())
}

/// `<root>/.state/planlead.json`: `{"last_sent": <epoch seconds>, "offered": {<row id>: <epoch seconds>}}`, the kept
/// memory of the lead row's last send and of when each row was last offered in a row that went out.
fn last_sent_path(root: &Path) -> PathBuf {
    root.join(".state").join("planlead.json")
}

/// What the tick keeps across restarts.
#[derive(Default)]
struct Kept {
    last_sent: Option<f64>,
    /// When each row was last offered in a row that went out: not offered again inside `runnext.pair_repeat_s`.
    offered: BTreeMap<String, f64>,
    /// Since when each always-on seat has had free places and no row to take.
    starved: BTreeMap<String, f64>,
    /// When a lead was last told of each such seat: not again inside `runnext.starved_again_s`.
    asked: BTreeMap<String, f64>,
    /// The rows this tick moved to a seat with room, and when a lead last heard how many.
    moved: crate::rowmove::Moves,
    moved_told: f64,
    /// Donor rows the last mover look left with their holder because they waited on settle time or a live lane.
    move_waited: Vec<crate::rowmove::Waited>,
    closes_told: BTreeMap<String, String>,
}

fn read_state(root: &Path) -> Kept {
    let Some(doc) = fleetd_infra::fs::read_regular(&last_sent_path(root)).ok()
        .and_then(|bytes| fleetd_infra::json::decode::<Value>(&bytes).ok()) else { return Kept::default() };
    let times = |key: &str| -> BTreeMap<String, f64> {
        doc.get(key).and_then(Value::as_object).into_iter().flatten()
            .filter_map(|(id, at)| Some((id.clone(), at.as_f64().filter(|v| v.is_finite())?)))
            .collect()
    };
    Kept { last_sent: doc.get("last_sent").and_then(Value::as_f64).filter(|v| v.is_finite()),
           offered: times("offered"), starved: times("starved"), asked: times("asked"),
           moved: crate::rowmove::read_moves(&doc), moved_told: doc["moved_told"].as_f64().unwrap_or_default(),
           move_waited: crate::rowmove::read_waited(&doc),
           closes_told: doc.get("closes_told").and_then(Value::as_object).into_iter().flatten()
               .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect() }
}

fn write_state(root: &Path, kept: &Kept) {
    let path = last_sent_path(root);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let doc = json!({"v": 1, "last_sent": kept.last_sent, "offered": kept.offered, "starved": kept.starved, "asked": kept.asked,
                     "moved": crate::rowmove::moves_doc(&kept.moved), "moved_told": kept.moved_told,
                     "move_waited": crate::rowmove::waited_doc(&kept.move_waited),
                     "closes_told": kept.closes_told});
    let _ = fleetd_infra::fs::replace_atomic(&path, doc.to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
}

#[allow(clippy::too_many_arguments)] // the seats, the two reads, the settings, the judge, the clock, the recent set, the lineage and the carried read: one argument each
pub fn match_pairs(seats: &[SeatRoom], held: Option<&[Value]>, queued: Option<&[Value]>, s: &Settings, clear: &crate::rowmove::Clear, n: usize, now: f64,
                   recent: &BTreeSet<String>, seat_aliases: &BTreeMap<String, String>, carried: &CarriedMap) -> Match {
    match_pairs_with_looks(seats, held, queued, &[], s, clear, n, now, recent, seat_aliases, carried)
}

#[allow(clippy::too_many_arguments)]
pub fn match_pairs_with_looks(
    seats: &[SeatRoom],
    held: Option<&[Value]>,
    queued: Option<&[Value]>,
    look_owed: &[Value],
    s: &Settings,
    clear: &crate::rowmove::Clear,
    n: usize,
    now: f64,
    recent: &BTreeSet<String>,
    seat_aliases: &BTreeMap<String, String>,
    carried: &CarriedMap,
) -> Match {
    let th = crate::board::thresholds(s);
    let priorities = s.words("tasks.priorities");
    let work_default = s.text("tasks.work_default");
    let cite_suffixes = s.words("runnext.stale_target_suffixes");
    let cite_max = if s.flag("runnext.stale_target_check") {
        s.number("runnext.stale_target_max_paths").unwrap_or_default().max(0.0) as usize
    } else {
        0
    };
    let offerable = |row: &Value| !row_id(row).is_empty()
        && !recent.contains(row_id(row))
        && row.as_object().is_none_or(|m| fleetd_tasks::resident::offer::is_waiting(m, now).is_none())
        && clear.why_not_offer(row, now).is_none();
    let carried_of = |seat: &str| -> Option<&BTreeSet<String>> {
        match carried.get(seat) {
            Some(CarriedRead::Rows(rows)) => Some(rows),
            _ => None,
        }
    };
    // Unread only when the seat's carried read answered Err: an absent seat means the read is unbound (the map is
    // empty), which offers rows as before — never treat "no entry" as "unread" and close the seat off.
    let seat_unread = |seat: &str| carried.get(seat).is_some_and(|r| matches!(r, CarriedRead::Unread(_)));
    let seat_names: BTreeSet<&str> = seats.iter().map(|s| s.name.as_str()).collect();
    let seat_projects: BTreeSet<&str> = seats.iter().filter_map(|s| s.project.as_deref()).collect();
    let mut held_count: BTreeMap<&str, i64> = BTreeMap::new();
    let mut owned_ids = BTreeSet::new();
    let mut waiting = Vec::new();
    for row in held.unwrap_or_default() {
        let Some(who) = owner(row) else { continue };
        *held_count.entry(who).or_default() += 1;
        owned_ids.insert(row_id(row));
        if seat_names.contains(who)
            && offerable(row)
            && !fleetd_tasks::resident::idleassigned::answered(row, &who.to_lowercase(), seat_aliases)
            && !carried_of(who).is_some_and(|rows| rows.contains(row_id(row))) {
            waiting.push(row);
        }
    }
    waiting.sort_by_cached_key(|r| offer_key(r, &priorities));
    // A pull and the held fold are separate reads. Never re-offer a held id as unclaimed.
    let task_statuses = s.words("runnext.task_statuses");
    let projects = s.words("runnext.projects");
    let in_scope = |row: &Value| work_status(row).is_some_and(|st| task_statuses.iter().any(|t| t == st))
        && (projects.is_empty() || row["project"].as_str().is_some_and(|p| projects.iter().any(|w| w == p)));
    let mut offers: Vec<&Value> = queued.unwrap_or_default().iter().filter(|r| {
        owner(r).is_none()
            && r["project"].as_str().is_some_and(|p| seat_projects.contains(p))
            && !owned_ids.contains(row_id(r))
            && in_scope(r)
            && offerable(r)
            && !carried.values().any(|read| match read {
                CarriedRead::Rows(rows) => rows.contains(row_id(r)),
                CarriedRead::Unread(_) => true,
            })
    }).collect();
    offers.sort_by_cached_key(|r| offer_key(r, &priorities));
    // The board can say both "start" and "hand off". Its headline alone loses the latter.
    const PER_SEAT: usize = 2;
    let mut out = Match::default();
    let mut donors = BTreeMap::new();
    let mut could_start = BTreeSet::new();
    let mut pass: Option<crate::board::StartablePass<'_>> = None;
    let mut spare = BTreeMap::new();
    let mut free = Vec::new();
    for seat in seats {
        let places = if seat.live == Some(true) && !seat.no_offers && !seat_unread(&seat.name)
            && clear.seat_held_why(&seat.name, now).is_none() {
            seat.room.unwrap_or_default().clamp(0, PER_SEAT as i64)
        } else { 0 };
        if places > 0 { free.push(seat); }
        let held_n = held.map(|_| held_count.get(seat.name.as_str()).copied().unwrap_or(0));
        // Raw custody first: the startable rows are some of the held ones, so a seat with no raw excess has none.
        let mut excess = crate::board::handoff_rows(seat.running, seat.room, held_n, None, &th, seat.cap.is_none(), seat.posture);
        let mut could = 0i64;
        if let (true, Some(project)) = (excess > 0, seat.project.as_deref()) {
            let pass = pass.get_or_insert_with(|| {
                let rows = held.unwrap_or_default().iter().filter_map(|row| row.as_object());
                crate::board::StartablePass::new(clear.root(), fleetd_tasks::finished::Finished::of(
                    clear.root(), rows, now, std::time::Duration::from_secs(30), None))
            });
            let project = pass.canonical(project);
            for row in held.unwrap_or_default() {
                let Some(map) = row.as_object().filter(|_| owner(row) == Some(seat.name.as_str())) else { continue };
                if !carried_of(&seat.name).is_some_and(|rows| rows.contains(row_id(row)))
                    && pass.may_begin(map, &seat.name, &project, seat.family.as_deref(), s, now)
                {
                    could_start.insert(row_id(row));
                    could += 1;
                }
            }
            excess = crate::board::handoff_rows(seat.running, seat.room, held_n, Some(could), &th, seat.cap.is_none(), seat.posture);
        }
        if excess > 0 {
            donors.insert(seat.name.as_str(), (seat, places, excess, could));
        } else if let (_, _, Some(room)) = crate::board::load_verdict(seat.running, seat.room, held_n, &th, seat.cap.is_none(), seat.cap, seat.posture) {
            spare.insert(seat.name.as_str(), room);
        }
    }
    // Reserve each donor's own ranked picks before a wider peer gets first choice. Offer no
    // more than the excess, even if several peers have room. Only same-project rows can move.
    let transfers: Vec<_> = waiting.iter().copied().filter(|row| {
        let Some((seat, keep, left, _)) = owner(row).and_then(|who| donors.get_mut(who)) else { return false };
        let Some(project) = seat.project.as_deref() else { return false };
        if crate::rowmove::row_project(row) != Some(project) || !could_start.contains(row_id(row)) { return false; }
        if *keep > 0 { *keep -= 1; return false; }
        if *left == 0 || !in_scope(row) || clear.why_not(row, now, None).is_some() || clear.ran(seats, row_id(row)).is_some() { return false; }
        *left -= 1;
        true
    }).collect();
    // Work moves down the tier list: with `runnext.tier_fill` on, a free always-on seat (a family of
    // `capacity.teammate_families`) is paired before a frontier seat, whatever their rooms.
    let tier = teammate_families(s);
    let tier_first = |seat: &SeatRoom| s.flag("runnext.tier_fill") && always_on(&tier, seat);
    free.sort_by(|a, b| tier_first(b).cmp(&tier_first(a)).then_with(|| b.room.cmp(&a.room)).then_with(|| a.name.cmp(&b.name)));
    for r in look_owed {
        if let Some(line) = r.as_object().and_then(|m| fleetd_tasks::close_proposal::look_drop_line(m, now)) {
            out.dropped_looks.push(line);
        }
    }
    let mut look_queue: Vec<&Value> = look_owed
        .iter()
        .filter(|r| {
            let id = row_id(r);
            !id.is_empty()
                && !recent.contains(id)
                && r.as_object().is_some_and(|m| {
                    fleetd_tasks::close_proposal::provisional_look_owed_at(m, now)
                        && fleetd_tasks::close_proposal::look_event_ready_with_aliases(m, Some(seat_aliases))
                })
                && !carried.values().any(|read| match read {
                    CarriedRead::Rows(rows) => rows.contains(id),
                    CarriedRead::Unread(_) => true,
                })
        })
        .collect();
    look_queue.sort_by(|a, b| {
        let ta = a.as_object().map_or(0.0, fleetd_tasks::close_proposal::look_ready_at);
        let tb = b.as_object().map_or(0.0, fleetd_tasks::close_proposal::look_ready_at);
        ta.total_cmp(&tb).then_with(|| row_id(a).cmp(row_id(b)))
    });
    let mut left = n;
    let mut used_rows: BTreeSet<String> = BTreeSet::new();
    let mut per_seat: BTreeMap<&str, usize> = BTreeMap::new();
    let mut named = BTreeSet::new();
    let finished = std::cell::OnceCell::new();
    while left > 0 {
        let mut any = false;
        for seat in &free {
            if left == 0 {
                break;
            }
            let got = per_seat.entry(seat.name.as_str()).or_default();
            if *got >= PER_SEAT || *got as i64 >= seat.room.unwrap_or(0).max(0) {
                continue;
            }
            let h = held_count.get(seat.name.as_str()).copied().unwrap_or(0);
            let places = seat.room.unwrap_or_default();
            let fits = |row: &&Value| crate::rowmove::row_project(row) == seat.project.as_deref() && !used_rows.contains(row_id(row));
            let is_urgent = |r: &Value| {
                r.get("priority")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|p| p.eq_ignore_ascii_case("P0") || p.eq_ignore_ascii_case("P1"))
            };
            let own = waiting.iter().copied().filter(fits).find(|r| {
                owner(r) == Some(seat.name.as_str())
                    && clear
                        .tier_brief_stop_own(
                            r,
                            seat.family.as_deref(),
                            now,
                            finished.get_or_init(|| {
                                fleetd_tasks::finished::Finished::of(
                                    clear.root(),
                                    waiting.iter().filter_map(|row| row.as_object()),
                                    now,
                                    std::time::Duration::from_secs(30),
                                    None,
                                )
                            }),
                        )
                        .is_none()
            });
            let look_first = if own.is_some_and(is_urgent) {
                None
            } else {
                seat.family.as_deref().and_then(|sf| {
                    look_queue.iter().copied().filter(fits).find(|r| {
                        let look = r.get("closed").and_then(|c| c.get("look"));
                        let closer = look
                            .and_then(|l| l.get("by"))
                            .and_then(Value::as_str)
                            .or_else(|| r.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str))
                            .unwrap_or("");
                        let closer_fam = look.and_then(|l| l.get("family")).and_then(Value::as_str).unwrap_or("");
                        !closer_fam.is_empty()
                            && !fleetd_infra::seatfamily::same_eyes(sf, closer_fam)
                            && (closer.is_empty()
                                || !fleetd_bones::seat_passes::lifecycle::same_seat(closer, &seat.name, seat_aliases))
                    })
                })
            };
            let (row, why) = if let Some(row) = own.filter(|r| is_urgent(r)) {
                (row, format!("its held row ({h} held, {} running, {places} helpers free)", num(seat.running)))
            } else if let Some(row) = look_first {
                let closer = row
                    .get("closed")
                    .and_then(|c| c.get("look"))
                    .and_then(|l| l.get("by"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("closed").and_then(|c| c.get("by")).and_then(Value::as_str))
                    .unwrap_or("another seat");
                let ev = row.as_object().and_then(fleetd_tasks::close_proposal::look_event);
                let why = match ev {
                    Some(ev) => format!("ended, look owed by {closer}, event came: {ev} (oldest first, another family look)"),
                    None => format!("ended, look owed by {closer} (oldest first, another family look)"),
                };
                (row, why)
            } else if let Some(row) = own {
                (row, format!("its held row ({h} held, {} running, {places} helpers free)", num(seat.running)))
            } else if let Some(project) = seat.project.as_deref() {
                let room = spare.entry(seat.name.as_str()).or_default();
                if let Some(row) = offers.iter().copied().filter(fits).find(|r| clear.tier_brief_stop_move(r, seat.family.as_deref()).is_none()) {
                    *room -= 1;
                    (row, format!("unclaimed {project} row, ready ({places} helpers free)"))
                } else if *room > 0 {
                    let Some(row) = transfers.iter().copied().filter(fits).find(|r| clear.tier_brief_stop_move(r, seat.family.as_deref()).is_none()) else { continue };
                    let Some(from) = owner(row) else { continue };
                    let (donor, _, _, could) = donors[from];
                    if named.insert(from) {
                        out.handoffs.push((donor.project.clone(), format!("{from} holds {} rows ({} running, {} free, {could} could start now)",
                            held_count[from], num(donor.running), num(donor.room))));
                    }
                    *room -= 1;
                    (row, format!("handoff from {from}; {} has {places} helper {} free", seat.name, if places == 1 { "place" } else { "places" }))
                } else {
                    continue;
                }
            } else {
                continue;
            };
            let id = row_id(row).to_owned();
            used_rows.insert(id.clone());
            let cites = cited_paths(row, &cite_suffixes, cite_max);
            out.pairs.push(Pair { seat: seat.name.clone(), project: seat.project.clone(), id, title: row_title(row, &work_default), why, cites });
            *got += 1;
            left -= 1;
            any = true;
        }
        if !any {
            break;
        }
    }
    out
}

fn teammate_families(s: &Settings) -> Vec<String> {
    s.words("capacity.teammate_families").iter().map(|f| f.to_lowercase()).collect()
}

/// Whether the seat is of an always-on family (its memo's family word, else its name).
fn always_on(tier: &[String], seat: &SeatRoom) -> bool {
    let family = seat.family.as_deref().unwrap_or(&seat.name).to_lowercase();
    tier.iter().any(|t| family.contains(t.as_str()))
}

/// Why this seat can neither take work nor answer an ask for it: a wall park, a rest (an answers-only one too),
/// a standing freeze, an archive, a retirement/desired-down flag, or an unreadable record of any of them.
fn held_off(root: &Path, s: &Settings, register: &BTreeMap<String, crate::capacity::Seat>, seat: &str, now: f64) -> bool {
    match register.get(seat) {
        Some(entry) if entry.gone.is_some() => return true,
        Some(entry) => match entry.record.as_ref().and_then(Value::as_object) {
            Some(obj) if fleetd_seats::wake::rest::down_of(obj).is_some() => return true,
            Some(_) => {}
            None => return true,
        },
        None => {}
    }
    let freeze = s.text("proxy.freeze_record_dir");
    let freeze_dir = if freeze.trim().is_empty() { fleetd_seats::lifecycle::FREEZE_RECORD_DIR } else { freeze.as_str() };
    let records = fleetd_seats::walldoor::Records {
        freeze_dir: Some(freeze_dir),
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
struct PlaceBounds {
    published: BTreeMap<String, (u64, String)>,
    cuts: Result<BTreeMap<String, (u64, f64, &'static str)>, String>,
    meter_path: PathBuf,
    meter_seats: BTreeSet<String>,
    local_declared: Vec<String>,
}

impl PlaceBounds {
    fn load(root: &Path, s: &Settings, now: f64) -> PlaceBounds {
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
fn bound_room(room: i64, lanes: i64, seat: &SeatRoom, parked_x: f64) -> i64 {
    if lanes <= 0 {
        return 0;
    }
    crate::ceilings::free_of(Some(lanes), seat.running, seat.parked, parked_x).map_or(0, |free| room.min(free))
}

/// The seat's free helper places: its memo's, bounded as the board's own count is by its published measured ceiling
/// (`seat-facts.json`; a seat's own word lets the spawn door go past it, and the board still counts no free place), any standing pace cut / pre-wall drain (`autoswitch.json`), and for a seat on a
/// measured local engine no more than the meter's ceiling leaves (none while that meter does not read). A seat whose helpers
/// mostly wait for a machine has none ([`crate::board::finish_first`]).
fn places(root: &Path, s: &Settings, seat: &SeatRoom, bounds: &PlaceBounds, now: f64) -> i64 {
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
struct Starved {
    seat: String,
    project: String,
    places: i64,
    since: f64,
}

pub use fleetd_tasks::commitproof::{cited_paths, strings_of};

/// Which of `paths` a trunk listing (`git ls-tree -r --name-only -z`, NUL or newline separated) holds: a file at that
/// path, or at that path under a directory (a row may cite a path from inside its crate, `fleetd-front/src/x.rs`).
pub fn present_in(listing: &str, paths: &[String]) -> BTreeSet<String> {
    let tails: Vec<(String, &String)> = paths.iter().map(|p| (format!("/{p}"), p)).collect();
    let mut found = BTreeSet::new();
    for name in listing.split(['\0', '\n']).filter(|n| !n.is_empty()) {
        for (tail, path) in &tails {
            if name == path.as_str() || name.ends_with(tail.as_str()) {
                found.insert((*path).clone());
            }
        }
    }
    found
}

/// One trunk read for every cited path: `trunk_ref`'s commit, then its whole tree's file list, through `git` (argv
/// after `git`, -> stdout, or why it failed). A trunk that names no commit or lists no file is an error (UNKNOWN), never
/// a tree where every cited path is absent.
pub fn read_trunk(git: &dyn Fn(&[&str]) -> Result<String, String>, trunk_ref: &str, paths: &[String]) -> Result<Cited, String> {
    let spec = format!("{trunk_ref}^{{commit}}");
    let sha = git(&["rev-parse", "--verify", "--quiet", &spec])?;
    let sha = sha.trim();
    if sha.len() < 12 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{trunk_ref} names no commit"));
    }
    let listing = git(&["ls-tree", "-r", "--name-only", "-z", sha])?;
    if listing.trim_matches(['\0', '\n']).is_empty() {
        return Err(format!("{trunk_ref} at {} lists no file", &sha[..12]));
    }
    let name = trunk_ref.strip_prefix("refs/remotes/").or_else(|| trunk_ref.strip_prefix("refs/heads/")).unwrap_or(trunk_ref);
    Ok(Cited { at: format!("{name} {}", &sha[..12]), present: present_in(&listing, paths) })
}

/// The helpers line one group of seats proves: free places and running helpers across the group's live seats, as
/// their memos prove them — None when no live seat of the group has a proven free place (the row then says the
/// places are unread, the same words an unread memo read gets).
fn helpers_line(group: &[&SeatRoom]) -> Option<String> {
    let live: Vec<&&SeatRoom> = group.iter().filter(|seat| seat.live == Some(true)).collect();
    let free_places: i64 = live.iter().filter_map(|seat| seat.room.filter(|r| *r > 0)).sum();
    let live_free = live.iter().filter(|seat| seat.room.is_some_and(|r| r > 0)).count();
    if live_free == 0 {
        return None;
    }
    let running: i64 = live.iter().filter_map(|seat| seat.running).sum();
    let running_unread = live.iter().filter(|seat| seat.running.is_none()).count();
    Some(format!("{free_places} helper places free on {live_free} {} ({running} running{})",
        if live_free == 1 { "seat" } else { "seats" },
        if running_unread > 0 { format!(", running unread on {running_unread}") } else { String::new() }))
}

pub fn tail(rooms: &Result<Vec<Map<String, Value>>, String>, digest: &Value) -> String {
    let pools = match rooms {
        Err(why) => format!("UNKNOWN ({why})"),
        Ok(rooms) if rooms.is_empty() => "no pool".to_owned(),
        Ok(rooms) => rooms.iter().map(|r| {
            let word = |k: &str| r.get(k).and_then(Value::as_str).filter(|w| !w.is_empty());
            let label = word("name").or_else(|| word("pool_id")).or_else(|| word("family")).unwrap_or("?");
            let left = r.get("left_pct").and_then(Value::as_f64).filter(|_| r.get("quota_known") == Some(&Value::Bool(true)));
            let room = match (left, crate::rooms::floor_of(r)) {
                (Some(l), _) => format!("{}%", g(l)),
                (None, Some((pct, unread))) => format!("at least {pct}% (unread: {unread})"),
                (None, None) => match word("unread_said").map(|u| format!("unread: {u}")).or_else(|| word("why").map(str::to_owned)) {
                    Some(why) => format!("UNKNOWN ({why})"),
                    None => "UNKNOWN".to_owned(),
                },
            };
            let burn = r.get("burn_pct_h").and_then(Value::as_f64);
            format!("{label} room {room}, pace {}", burn.map_or("UNKNOWN".to_owned(), |b| format!("{b:.2}%/h")))
        }).collect::<Vec<_>>().join("; "),
    };
    let tail = if digest["state"] == "OK" {
        let proposed = digest["items"].as_array().into_iter().flatten().filter(|r| r["state"] == "proposed").count();
        format!(" Custody proposals awaiting apply: {proposed}.")
    } else {
        String::new()
    };
    format!(" Pool headroom: {pools}.{tail}")
}

pub(crate) type OfferKey = (i64, u64);

const SECS_PER_HOUR: f64 = 3600.0;

pub(crate) fn offer_key(row: &Value, priorities: &[String]) -> OfferKey {
    let rank = row.as_object().map_or(priorities.len() as i64, |m| {
        let no_labels = fleetd_tasks::settings::Rank { labels: Vec::new(), unranked_labels: Vec::new(), p0_unstated_rank: String::new() };
        fleetd_tasks::record::rank_key(m, priorities, &no_labels).0
    });
    // Seconds since the epoch: a finite, non-negative due orders by value; anything else is no due.
    let due = row["due"].as_f64().filter(|d| d.is_finite() && *d >= 0.0).map_or(u64::MAX, |d| d as u64);
    (rank, due)
}

/// One row whose close proposal waits for an answer.
struct CloseAsk {
    /// Whether the proposal holds the row off its seat's lists now; past its `hold_until` it is only still unanswered.
    held: bool,
    project: Option<String>,
    id: String,
    at: f64,
}

/// Every held row whose owner proposed its close and nobody answered, oldest proposal first. One past its `hold_until` is
/// back on the seat's list and still named here: the lead's answer is what ends it.
fn close_asks(held: &[Value], root: &Path, seat_aliases: &BTreeMap<String, String>) -> Vec<CloseAsk> {
    let mut proj_cache: std::collections::HashMap<String, Option<String>> = std::collections::HashMap::new();
    let mut out: Vec<CloseAsk> = held.iter().filter_map(|row| {
        let who = owner(row)?;
        let project = row["project"].as_str().map(str::trim).filter(|p| !p.is_empty());
        row.get("close_proposal").filter(|p| p.is_object())?;
        let project_key = project.and_then(|p| {
            proj_cache
                .entry(p.to_owned())
                .or_insert_with(|| fleetd_tasks::custodyserve::project_key(root, Some(p)))
                .clone()
        });
        let mut waits = |row: &Value| row.as_object().is_some_and(|row| {
            fleetd_bones::seat_passes::awaiting_close_confirmation(row, who, seat_aliases, |p| {
                Some(p) == project
                    || project_key.as_ref().is_some_and(|want| {
                        proj_cache
                            .entry(p.to_owned())
                            .or_insert_with(|| fleetd_tasks::custodyserve::project_key(root, Some(p)))
                            .as_ref()
                            == Some(want)
                    })
            })
        });
        let mut unbounded = row.clone();
        unbounded["close_proposal"]["hold_until"] = json!(f64::MAX);
        waits(&unbounded).then(|| CloseAsk {
            held: waits(row),
            project: project.map(str::to_owned),
            id: row_id(row).to_owned(),
            at: row["close_proposal"]["at"].as_f64().unwrap_or_default(),
        })
    }).collect();
    out.sort_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.id.cmp(&b.id)));
    out
}

/// One project group's lines while a fire composes it: its pair lines, its hand-off lines, the row ids its pairs name,
/// and how many of its rows moved to a seat with room since its lead last heard.
#[derive(Default)]
struct GroupLines {
    pairs: Vec<String>,
    hands: Vec<String>,
    idle: Vec<String>,
    briefs: Vec<String>,
    ids: Vec<String>,
    /// How many of its rows moved to a seat with room since its lead last heard.
    moved: usize,
}

fn closes_rows(
    asks: &[CloseAsk],
    key: &impl Fn(Option<&str>) -> Option<String>,
    told: &BTreeMap<String, String>,
    at: f64,
    after_s: f64,
) -> Vec<(Option<String>, String, String)> {
    let mut groups: BTreeMap<Option<String>, Vec<&CloseAsk>> = BTreeMap::new();
    for a in asks {
        groups.entry(key(a.project.as_deref())).or_default().push(a);
    }
    let mut out = Vec::new();
    for (project, group) in groups {
        // asks arrive oldest proposal first; the group's oldest is its head's `at` floor.
        let Some(oldest) = group.iter().map(|a| a.at).reduce(f64::min) else { continue };
        if at - oldest <= after_s {
            continue;
        }
        let ids: Vec<&str> = group.iter().map(|a| a.id.as_str()).collect();
        let sig = fleetd_infra::crypto::sha256_hex(ids.join("\n").as_bytes())[..16].to_owned();
        let gkey = project.clone().unwrap_or_default();
        if told.get(&gkey).is_some_and(|s| *s == sig) {
            continue;
        }
        let stamp = fleetd_infra::time::epoch_ts(oldest.floor() as i64);
        let hhmm = stamp.get(11..16).unwrap_or(&stamp);
        out.push((project, format!("{} closes wait for your word, the oldest since {hhmm}: {}", ids.len(), ids.join(", ")),
                  format!("{CLOSES_ID}{gkey}:{sig}")));
    }
    out
}

/// How a told group's ids mark a starved seat, apart from row ids.
const STARVED_ID: &str = "starved:";
/// How they mark a moved row the group's line counted.
const MOVED_ID: &str = "moved:";
const CLOSES_ID: &str = "closes:";
const FINISHED_ROW_MIN: usize = 5;
/// How they mark a row named on the "needs a brief" list.
const BRIEF_ID: &str = "brief:";

/// Loaded seat rooms, seat register, and (when no row moved) open task rows shared between `move_rows` and `compose`.
type MoveReuse = (Vec<SeatRoom>, BTreeMap<String, crate::capacity::Seat>, Option<Vec<Value>>);

pub fn dry_moves(root: &Path, now: f64, fill: fleetd_tasks::resident::lanefill::Read) -> Result<Vec<String>, String> {
    let s = Settings::load(root).map_err(|why| format!("the settings did not read: {why}"))?;
    let facts = crate::usagefold::fresh_seat_facts(root, now);
    if facts.is_empty() {
        return Err("no seat facts inside their own age: nothing to judge".to_owned());
    }
    let free = |f: &Value| (f["lanes_cap"].as_i64().unwrap_or_default() - f["lanes_used"].as_i64().unwrap_or_default()).max(0);
    let mut takers: Vec<String> = facts.iter()
        .filter_map(|(name, f)| Some(format!("{name} {}", crate::rowmove::measured_free(f, &s, now)?)))
        .collect();
    takers.sort();
    let seats: Vec<Value> = facts.iter().map(|(name, f)| json!({
        "name": name, "project": f["project"], "role": f["role"], "family": f["family"], "room": free(f), "cap": f["lanes_cap"],
        "running": f["helpers"]["alive"], "parked": f["helpers"]["waiting"],
        "live": matches!(f["live"].as_str(), Some("Working" | "Listening")),
    })).collect();
    let doc = json!({"state": "ok", "seats": seats});
    let tasks = fleetd_tasks::Tasks::open(root);
    let statuses = s.words("capacity.held_statuses");
    let rows = tasks.select(|pick| pick(&|r| crate::board::open_status(r, &statuses)))?;
    let moves: Arc<Mutex<Vec<String>>> = Arc::default();
    let told = Arc::clone(&moves);
    let hand: crate::rowmove::Hand = Arc::new(move |row: &Value, to: &str, _: &str| {
        let from = owner(row).unwrap_or("nobody");
        told.lock().map_err(|_| "the list is poisoned")?.push(format!("{} {from} -> {to}: {}", row_id(row), row_title(row, "")));
        Ok(())
    });
    let tick = Tick::new(root, Reads { seats: Some(Arc::new(move |_| doc.clone())), ..Reads::default() });
    let (seats, register) = tick.rooms(&s, now)?;
    let mut kept = tick.kept.moved.clone();
    let doors = crate::rowmove::Doors { root, fill: &fill, hand: &hand };
    let look = crate::rowmove::look_at(&doors, &s, &seats, &rows, &mut kept, now, Some(&register), None, true);
    let mut out = vec![format!("worker or not, a free place by the measured value: {}", takers.join(", "))];
    out.extend(look.waited.iter().filter(|w| w.id.is_empty()).map(|w| format!("{}: {}", w.from, w.why)));
    let moved = moves.lock().map_err(|_| "the list is poisoned")?;
    out.push(format!("would move {} of {} open rows:", moved.len(), rows.len()));
    out.extend(moved.iter().cloned());
    Ok(out)
}

pub struct Tick {
    root: PathBuf,
    reads: Reads,
    start: Option<f64>,
    sent: bool,
    kept: Kept,
    skipped_unset_said: bool,
    quiet: bool,
    quiet_why: Option<String>,
    move_unheard: Vec<String>,
    pub move_waited: Vec<crate::rowmove::Waited>,
    pub last_cases: (u64, u64),
    pub last: Option<(bool, String)>,
}

impl Tick {
    pub fn new(root: &Path, reads: Reads) -> Tick {
        // The saved timestamp guards against duplicate sends in poll. It is not a fire on
        // this mount: keep the first-wait minute cadence until both waits have elapsed.
        let kept = read_state(root);
        let move_waited = kept.move_waited.clone();
        Tick { root: root.to_path_buf(), reads, start: None, sent: false, kept,
               skipped_unset_said: false, quiet: false, quiet_why: None, move_unheard: Vec::new(), move_waited, last_cases: (0, 0), last: None }
    }

    pub fn every_s(&self, s: &Settings) -> f64 {
        if self.sent || self.skipped_unset_said || self.quiet {
            s.number("runnext.tick_s").unwrap_or(3600.0).max(60.0)
        } else {
            60.0
        }
    }

    pub fn poll(&mut self, s: &Settings, at: f64) -> Option<bool> {
        // The list's helper counts have a longer budget than the spawn door's, whose 0.7 s stands inside a 2 s hook: a
        // cold read of 800 transcripts took 2 s on a loaded hub and left that seat unread, so never offered.
        crate::census::with_count_budget(s.number("runnext.count_budget_s").unwrap_or(10.0), || {
            fleetd_tasks::resident::lanefill::with_pass_scope(|| self.fire(s, at))
        })
    }

    fn fire(&mut self, s: &Settings, at: f64) -> Option<bool> {
        let start = *self.start.get_or_insert(at);
        let project = s.text("runnext.plan_project");
        let tick_seat = s.text("runnext.tick_seat");
        let (due, last) = if s.number("runnext.tick_s").unwrap_or(3600.0) <= 0.0 {
            (false, (false, "runnext.tick_s is 0: the tick is off".to_owned()))
        } else if project.trim().is_empty() && tick_seat.trim().is_empty() {
            let why = "runnext.plan_project and runnext.tick_seat are unset; skipping plan-lead tick".to_owned();
            if !self.skipped_unset_said {
                self.skipped_unset_said = true;
                eprintln!("planlead: {why}");
            }
            (false, (false, why))
        } else if at - start < s.number("runnext.tick_first_s").unwrap_or(600.0) {
            self.skipped_unset_said = false;
            (false, (false, "before runnext.tick_first_s".to_owned()))
        } else if let Some(last) = self.kept.last_sent.filter(|last| at - *last < s.number("runnext.tick_s").unwrap_or(3600.0).max(60.0)) {
            self.skipped_unset_said = false;
            (false, (false, format!("last row sent at {}; next at tick_s after it", last as i64)))
        } else {
            self.skipped_unset_said = false;
            let repeat_s = s.number("runnext.pair_repeat_s").unwrap_or(43_200.0).max(0.0);
            self.kept.offered.retain(|_, when| repeat_s > 0.0 && at - *when < repeat_s);
            let recent: BTreeSet<String> = self.kept.offered.keys().cloned().collect();
            let waited_before = self.kept.move_waited.clone();
            let (move_look, reused) = self.move_rows(s, at);
            self.check_tier_brief_floor(s, at);
            if !move_look.moved.is_empty() || self.kept.move_waited != waited_before {
                write_state(&self.root, &self.kept);
            }
            let starved_before = self.kept.starved.clone();
            let mut wrote = false;
            let mut polled = match self.compose(s, at, &recent, reused) {
                Ok(rows) => {
                    self.sent = true;
                    self.quiet = false;
                    self.quiet_why = None;
                    let (told, sent) = self.send(s, &rows, at);
                    if sent.0 {
                        self.kept.last_sent = Some(at);
                        for id in told {
                            if let Some(row) = id.strip_prefix(MOVED_ID) {
                                self.kept.moved_told = at;
                                if let Some(m) = self.kept.moved.get_mut(row) {
                                    m.told = true;
                                }
                            } else if let Some(seat) = id.strip_prefix(STARVED_ID) {
                                self.kept.asked.insert(seat.to_owned(), at);
                            } else if let Some(rest) = id.strip_prefix(CLOSES_ID) {
                                // `closes:<group key>:<list signature>`: the lead heard this list.
                                if let Some((gkey, sig)) = rest.rsplit_once(':') {
                                    self.kept.closes_told.insert(gkey.to_owned(), sig.to_owned());
                                }
                            } else if repeat_s > 0.0 {
                                self.kept.offered.insert(id, at);
                            }
                        }
                        write_state(&self.root, &self.kept);
                        wrote = true;
                    }
                    (true, sent)
                }
                Err(why) => {
                    self.quiet = true;
                    if self.quiet_why.as_deref() != Some(why.as_str()) {
                        eprintln!("planlead: {why}; the lead's row stays quiet");
                        self.quiet_why = Some(why.clone());
                    }
                    (false, (false, format!("{why}; the lead's row stays quiet")))
                }
            };
            if !self.move_waited.is_empty() {
                let waited: Vec<String> = self.move_waited.iter()
                    .map(|w| format!("{} stays with {}: {}", w.id, w.from, w.why))
                    .collect();
                polled.1.1.push_str(&format!("; waited: {}", waited.join("; ")));
            }
            // A quiet fire still keeps since when each seat has been starved.
            if !wrote && self.kept.starved != starved_before {
                write_state(&self.root, &self.kept);
            }
            polled
        };
        let sent = last.0;
        self.last = Some(last);
        due.then_some(sent)
    }

    fn poll_event(&mut self, s: &Settings, at: f64, freed: &std::collections::BTreeSet<String>) -> Option<bool> {
        let start = *self.start.get_or_insert(at);
        let project = s.text("runnext.plan_project");
        let tick_seat = s.text("runnext.tick_seat");
        if s.number("runnext.tick_s").unwrap_or(3600.0) <= 0.0 {
            return None;
        }
        if project.trim().is_empty() && tick_seat.trim().is_empty() {
            return None;
        }
        if at - start < s.number("runnext.tick_first_s").unwrap_or(600.0) {
            return None;
        }

        // Judge only the freed rows, not all rows.
        let repeat_s = s.number("runnext.pair_repeat_s").unwrap_or(43_200.0).max(0.0);
        self.kept.offered.retain(|_, when| repeat_s > 0.0 && at - *when < repeat_s);
        let recent: BTreeSet<String> = self.kept.offered.keys().cloned().collect();
        let waited_before = self.kept.move_waited.clone();

        // Read all rows but filter to only the freed ones for the move judgment.
        let (move_look, reused) = self.move_rows_filtered(s, at, freed);
        self.check_tier_brief_floor(s, at);
        if !move_look.moved.is_empty() || self.kept.move_waited != waited_before {
            write_state(&self.root, &self.kept);
        }

        let starved_before = self.kept.starved.clone();
        let mut wrote = false;
        let polled = match self.compose(s, at, &recent, reused) {
            Ok(rows) => {
                self.sent = true;
                self.quiet = false;
                self.quiet_why = None;
                let (told, sent) = self.send(s, &rows, at);
                if sent.0 {
                    // Do NOT set kept.last_sent: the clock for all other rows stays where it stood.
                    for id in told {
                        if let Some(row) = id.strip_prefix(MOVED_ID) {
                            self.kept.moved_told = at;
                            if let Some(m) = self.kept.moved.get_mut(row) {
                                m.told = true;
                            }
                        } else if let Some(seat) = id.strip_prefix(STARVED_ID) {
                            self.kept.asked.insert(seat.to_owned(), at);
                        } else if let Some(rest) = id.strip_prefix(CLOSES_ID) {
                            if let Some((gkey, sig)) = rest.rsplit_once(':') {
                                self.kept.closes_told.insert(gkey.to_owned(), sig.to_owned());
                            }
                        } else if repeat_s > 0.0 {
                            self.kept.offered.insert(id, at);
                        }
                    }
                    write_state(&self.root, &self.kept);
                    wrote = true;
                }
                Some(sent.0)
            }
            Err(why) => {
                self.quiet = true;
                if self.quiet_why.as_deref() != Some(why.as_str()) {
                    eprintln!("planlead: {why}; the lead's row stays quiet");
                    self.quiet_why = Some(why.clone());
                }
                Some(false)
            }
        };

        if !self.move_waited.is_empty() {
            let waited: Vec<String> = self.move_waited.iter()
                .map(|w| format!("{} stays with {}: {}", w.id, w.from, w.why))
                .collect();
            // Note: we don't append to polled.1.1 here since we're not using the last field for events.
            let _ = &waited;
        }

        if !wrote && self.kept.starved != starved_before {
            write_state(&self.root, &self.kept);
        }

        polled
    }

    /// The seats with the free helper places the board counts, and the seat register: each seat's memo under its measured ceiling,
    /// 0 for one that is walled, resting or stopped. The pairs, the free seats, the hand-offs and the move all read this number.
    fn rooms(&self, s: &Settings, at: f64) -> Result<(Vec<SeatRoom>, BTreeMap<String, crate::capacity::Seat>), String> {
        let doc = match &self.reads.seats {
            Some(f) => {
                let (doc, spent) = fleetd_bones::clock::Spent::of(|| f(at));
                if let Some(bytes) = spent.read {
                    fleetd_bones::clock::note_read("seat_rooms", bytes);
                }
                doc
            }
            None => json!({"state": "UNKNOWN", "why": "no seat read is bound"}),
        };
        let mut seats = seat_rooms(&doc, &fleetd_seats::duty::role_trait_rows(&self.root))?;
        let (register, spent) = fleetd_bones::clock::Spent::of(|| crate::capacity::read_register_with_front(&self.root, s));
        if let Some(bytes) = spent.read {
            fleetd_bones::clock::note_read("seat_register", bytes);
        }
        let register = register.map_err(|why| format!("the seat register did not read: {why}"))?;
        let (bounds, spent) = fleetd_bones::clock::Spent::of(|| PlaceBounds::load(&self.root, s, at));
        if let Some(bytes) = spent.read {
            fleetd_bones::clock::note_read("place_bounds", bytes);
        }
        for seat in seats.iter_mut() {
            if register
                .get(&seat.name)
                .and_then(|r| r.record.as_ref())
                .and_then(Value::as_object)
                .is_some_and(fleetd_seats::record::is_test_seat)
            {
                seat.no_offers = true;
            }
            if seat.room.is_some() {
                let free = if held_off(&self.root, s, &register, &seat.name, at) { 0 } else { places(&self.root, s, seat, &bounds, at) };
                seat.room = Some(free);
            }
        }
        Ok((seats, register))
    }

    fn carried_map(&self, seats: &[SeatRoom], _at: f64) -> CarriedMap {
        let mut out = CarriedMap::new();
        let Some(carried) = &self.reads.carried else { return out };
        fleetd_tasks::resident::lanefill::with_pass_scope(|| {
            for seat in seats {
                let read = match carried(&seat.name) {
                    Ok(rows) => CarriedRead::Rows(rows),
                    Err(why) => CarriedRead::Unread(why),
                };
                out.insert(seat.name.clone(), read);
            }
        });
        out
    }

    /// Hand ready rows to a seat with room and none of its own ([`crate::rowmove`]); nothing is read while `runnext.move_seats` names no seat.
    fn move_rows(
        &mut self,
        s: &Settings,
        at: f64,
    ) -> (crate::rowmove::Look, Option<MoveReuse>) {
        if s.words("runnext.move_seats").is_empty() && s.words(crate::lend::LEND_PROJECTS_KEY).is_empty() {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            return (crate::rowmove::Look::default(), None);
        }
        let (Some(read), Some(fill), Some(hand)) = (&self.reads.rows, &self.reads.fill, &self.reads.hand) else {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            return (crate::rowmove::Look::default(), None);
        };
        let statuses = s.words("capacity.held_statuses");
        let (Ok((seats, register)), Ok(rows)) = (self.rooms(s, at), read(&|pick| pick(&|r| crate::board::open_status(r, &statuses)))) else {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            return (crate::rowmove::Look::default(), None);
        };
        let unheard: Vec<String> = s.words("runnext.move_seats").into_iter()
            .filter(|w| w != crate::rowmove::MEASURED_WORD && !seats.iter().any(|x| x.name == *w) && !register.contains_key(w))
            .collect();
        if unheard != self.move_unheard {
            if !unheard.is_empty() {
                eprintln!("planlead: runnext.move_seats names nobody: {} (it reads bare seat names; `fleet seat list` has them)", unheard.join(", "));
            }
            self.move_unheard = unheard;
        }
        let doors = crate::rowmove::Doors { root: &self.root, fill, hand };
        let look = crate::rowmove::look_report_with(
            &doors,
            s,
            &seats,
            &rows,
            &mut self.kept.moved,
            at,
            Some(&register),
            self.reads.lead_of.as_ref(),
        );
        self.move_waited = look.waited.clone();
        self.kept.move_waited = look.waited.clone();
        self.last_cases = ((look.moved.len() + look.refused.len()) as u64, look.moved.len() as u64);
        let reused_rows = look.moved.is_empty().then_some(rows);
        (look, Some((seats, register, reused_rows)))
    }

    fn move_rows_filtered(
        &mut self,
        s: &Settings,
        at: f64,
        freed: &std::collections::BTreeSet<String>,
    ) -> (crate::rowmove::Look, Option<MoveReuse>) {
        if s.words("runnext.move_seats").is_empty() && s.words(crate::lend::LEND_PROJECTS_KEY).is_empty() {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            return (crate::rowmove::Look::default(), None);
        }
        let (Some(read), Some(fill), Some(hand)) = (&self.reads.rows, &self.reads.fill, &self.reads.hand) else {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            return (crate::rowmove::Look::default(), None);
        };
        let statuses = s.words("capacity.held_statuses");
        let (Ok((seats, register)), Ok(all_rows)) = (self.rooms(s, at), read(&|pick| pick(&|r| crate::board::open_status(r, &statuses)))) else {
            self.move_unheard.clear();
            self.move_waited.clear();
            self.kept.move_waited.clear();
            return (crate::rowmove::Look::default(), None);
        };

        // Filter to only the freed rows.
        let rows: Vec<Value> = all_rows.iter()
            .filter(|r| r.get("id").and_then(|v| v.as_str()).is_some_and(|id| freed.contains(id)))
            .cloned()
            .collect();

        let unheard: Vec<String> = s.words("runnext.move_seats").into_iter()
            .filter(|w| w != crate::rowmove::MEASURED_WORD && !seats.iter().any(|x| x.name == *w) && !register.contains_key(w))
            .collect();
        if unheard != self.move_unheard {
            if !unheard.is_empty() {
                eprintln!("planlead: runnext.move_seats names nobody: {} (it reads bare seat names; `fleet seat list` has them)", unheard.join(", "));
            }
            self.move_unheard = unheard;
        }
        let doors = crate::rowmove::Doors { root: &self.root, fill, hand };
        let look = crate::rowmove::look_report_with(
            &doors,
            s,
            &seats,
            &rows,
            &mut self.kept.moved,
            at,
            Some(&register),
            self.reads.lead_of.as_ref(),
        );
        self.move_waited = look.waited.clone();
        self.kept.move_waited = look.waited.clone();
        self.last_cases = ((look.moved.len() + look.refused.len()) as u64, look.moved.len() as u64);
        let reused_rows = look.moved.is_empty().then_some(all_rows);
        (look, Some((seats, register, reused_rows)))
    }

    fn check_tier_brief_floor(&self, s: &Settings, at: f64) {
        let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
        if tier_words.is_empty() {
            return;
        }
        let min_pct = s.number(fleetd_tasks::brief::MIN_PCT_KEY)
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| (n as u64).min(100))
            .unwrap_or(fleetd_tasks::brief::DEFAULT_MIN_PCT);
        if min_pct == 0 {
            return;
        }
        let lands = self.reads.lands.as_ref().map(|f| fleetd_bones::clock::note_spent("lands", || f())).and_then(|f| f.ok());
        let sum = fleetd_tasks::brief::daily_summary(&self.root, at, min_pct, lands.as_deref());
        if !sum.below_floor || fleetd_tasks::brief::alarm_already_sent(&self.root, &sum.day) {
            return;
        }
        let keeper = fleetd_seats::realms::keeper_of(&self.root, None, &[fleetd_seats::here!()])
            .or_else(|| self.recipient(s, None).ok());
        let line = format!(
            "[ACT] tier 2/3 brief share fell under {min_pct}% on {}: {} of {} code jobs owing a brief ({}%) had one ({} had a draft test; {} begun owed none). Read `fleet capacity board` for the 'needs a brief' list.",
            sum.day, sum.with_brief, sum.owing, sum.brief_pct.unwrap_or(0), sum.with_draft_test, sum.owing_none
        );
        match (keeper, self.reads.tell.as_ref()) {
            (Some(keeper), Some(tell)) => match tell(&keeper, &line, &format!("tier-brief-floor@{}", sum.day)) {
                Ok(()) => {
                    let _ = fleetd_tasks::brief::mark_alarm_sent(&self.root, &sum.day, at);
                }
                Err(e) => eprintln!("planlead: {line}; the DM to {keeper} was refused: {e}"),
            },
            _ => eprintln!("planlead: {line}; no keeper or delivery to tell"),
        }
    }

    /// One fire's rows — one per project group — or why it stays quiet: the tick names work only as a (free seat,
    /// waiting row) pair — until it can name one it says nothing. Reads that did not answer are named in each row's
    /// Unread clause when a pair is still nameable, and in the quiet why when none is.
    fn compose(
        &mut self,
        s: &Settings,
        at: f64,
        recent: &BTreeSet<String>,
        reused: Option<MoveReuse>,
    ) -> Result<Vec<Group>, String> {
        let mut unread: Vec<String> = Vec::new();
        let (reused_rooms, reused_rows) = match reused {
            Some((seats, register, rows)) => (Some((seats, register)), rows),
            None => (None, None),
        };
        let (seats, register) = match reused_rooms {
            Some((seats, register)) => (Some(seats), Some(register)),
            None => self.rooms(s, at).map_err(|why| unread.push(format!("seat rooms UNKNOWN ({why})"))).ok().unzip(),
        };
        if !self.move_unheard.is_empty() {
            unread.push(format!("runnext.move_seats names nobody: {} (it reads bare seat names)", self.move_unheard.join(", ")));
        }
        let statuses = s.words("capacity.held_statuses");
        let held = match reused_rows {
            Some(rows) => Some(rows),
            None => self.reads.rows.as_ref()
                .map(|read| {
                    let (got, spent) = fleetd_bones::clock::Spent::of(|| read(&|pick| pick(&|r| crate::board::open_status(r, &statuses))));
                    if let Some(bytes) = spent.read {
                        fleetd_bones::clock::note_read("held_rows", bytes);
                    }
                    got
                })
                .unwrap_or_else(|| Err("duty 8's task fold is not bound".to_owned()))
                .map_err(|why| unread.push(format!("held rows UNKNOWN ({why})"))).ok(),
        };
        let pull = match &self.reads.pull {
            Some(p) => {
                let (got, spent) = fleetd_bones::clock::Spent::of(|| p(usize::MAX));
                if let Some(bytes) = spent.read {
                    fleetd_bones::clock::note_read("pull", bytes);
                }
                got
            }
            None => json!({"state": "UNKNOWN", "why": "no task fold is bound (duty 8's pull)"}),
        };
        let queued = if pull["state"] == "ok" {
            Some(pull["items"].as_array().cloned().unwrap_or_default())
        } else {
            unread.push(format!("queued rows UNKNOWN ({})", pull["why"].as_str().unwrap_or("no reason given")));
            None
        };
        let quiet = |unread: &[String]| {
            let mut parts = unread.to_vec();
            parts.push("no free seat and waiting row pair to name".to_owned());
            parts.join("; ")
        };
        let n = s.number("runnext.tick_pairs").unwrap_or(5.0).max(0.0) as usize;
        let seat_aliases = fleetd_seats::record::current_names(&self.root);
        let asks = close_asks(held.as_deref().unwrap_or_default(), &self.root, &seat_aliases);
        let plan_project = s.text("runnext.plan_project");
        let key = |project: Option<&str>| -> Option<String> {
            project.map(str::trim).filter(|p| !p.is_empty() && *p != plan_project.trim()).map(str::to_owned)
        };
        let finished = held.as_deref().map(|rows| {
            fleetd_tasks::finished::Finished::of(&self.root,
                rows.iter().filter_map(Value::as_object), at, std::time::Duration::from_secs(30), None)
        });
        let fin: Vec<(String, Option<String>, f64)> = match (held.as_deref(), finished.as_ref()) {
            (Some(rows), Some(finished)) => rows.iter().filter_map(|row| {
                let since = row.as_object().and_then(|m| finished.since(m))?;
                Some((row_id(row).to_owned(), key(row["project"].as_str()), since))
            }).collect(),
            _ => Vec::new(),
        };
        let mut fin_groups: BTreeMap<Option<String>, (usize, f64)> = BTreeMap::new();
        for (_, g, since) in &fin {
            let e = fin_groups.entry(g.clone()).or_insert((0, f64::INFINITY));
            e.0 += 1;
            e.1 = e.1.min(*since);
        }
        let fin_due = fin_groups.values().any(|(n, _)| *n >= FINISHED_ROW_MIN);
        let mut skip = recent.clone();
        skip.extend(asks.iter().filter(|a| a.held).map(|a| a.id.clone()));
        skip.extend(fin.iter().map(|(id, _, _)| id.clone()));
        let seats = seats.unwrap_or_default();
        // Nothing is offered while the judge of a clear row does not read.
        let clear = crate::rowmove::Clear::of(&self.root, s).map_err(|why| unread.push(format!("which rows are clear UNKNOWN ({why})"))).ok();
        // A finished row is no row the seat can take.
        let mut closing: BTreeSet<String> = asks.iter().filter(|a| a.held).map(|a| a.id.clone()).collect();
        closing.extend(fin.iter().map(|(id, _, _)| id.clone()));
        let carried = self.carried_map(&seats, at);
        for (seat, read) in &carried {
            if let CarriedRead::Unread(why) = read {
                unread.push(format!("{seat}'s carried rows unread ({why})"));
            }
        }
        let idle = match (held.as_deref(), queued.as_deref(), &register, &clear) {
            (Some(held), Some(queued), Some(register), Some(clear)) => self.idle_lines(s, at, (&seats, register), clear, held, queued, &closing, &seat_aliases, &carried),
            _ => Vec::new(),
        };
        let look_owed = self.reads.rows.as_ref()
            .and_then(|read| read(&|pick| pick(&fleetd_tasks::close_proposal::provisional_look_owed)).ok())
            .unwrap_or_default();
        let m = clear.as_ref().map_or_else(Match::default, |clear| {
            match_pairs_with_looks(&seats, held.as_deref(), queued.as_deref(), &look_owed, s, clear, n, at, &skip, &seat_aliases, &carried)
        });
        let briefs = match (held.as_deref(), finished.as_ref()) {
            (Some(rows), Some(finished)) => self.needs_brief_lines(s, at, &seats, register.as_ref(), rows, recent, finished),
            _ => Vec::new(),
        };
        let asks = if s.number("runnext.tick_close_asks").unwrap_or(5.0).max(0.0) as usize == 0 { Vec::new() } else { asks };
        let closes = closes_rows(&asks, &key, &self.kept.closes_told, at,
                                 s.number("runnext.closes_row_after_s").unwrap_or(7200.0).max(0.0));
        if m.pairs.is_empty() && closes.is_empty() && idle.is_empty() && briefs.is_empty() && !fin_due {
            return Err(quiet(&unread));
        }
        let says = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, at));
        let (rooms, pools_spent) = fleetd_bones::clock::Spent::of(|| {
            crate::pools::read_pools(&s.path(&self.root, "planner.pace_record"), at,
                                     s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64,
                                     s.number("vendorread.max_age_s").unwrap_or(2400.0), Some(&says))
        });
        if let Some(bytes) = pools_spent.read {
            fleetd_bones::clock::note_read("pools", bytes);
        }
        let rooms = rooms.map(|pools| crate::offboard::drop_pools(pools, s).0.into_iter().map(|p| {
                // The pool's own reason for an UNKNOWN room (crate::pools `Pool::why`), which the digest names.
                let mut room = p.room;
                if let Some(why) = p.why {
                    room.entry("why").or_insert(Value::String(why));
                }
                room
            }).collect());
        let digest = match &self.reads.digest {
            Some(d) => fleetd_bones::clock::note_spent("digest", || d()),
            None => json!({"state": "UNKNOWN", "why": "actuator receipts are not bound"}),
        };
        let stale = self.stale_targets(s, &m.pairs);
        let mut groups: BTreeMap<Option<String>, GroupLines> = BTreeMap::new();
        for p in &m.pairs {
            let group = groups.entry(key(p.project.as_deref())).or_default();
            let flag = match stale.get(&p.id) {
                Some(Ok(f)) => format!(" - {f}"),
                _ => String::new(),
            };
            group.pairs.push(format!("{} <- {} {} ({}){flag}", p.seat, p.id, p.title, p.why));
            group.ids.push(p.id.clone());
        }
        for (seat, project, line) in idle {
            let group = groups.entry(key(Some(&project))).or_default();
            group.idle.push(line);
            group.ids.push(format!("{STARVED_ID}{seat}"));
        }
        for (id, project, line) in briefs {
            let group = groups.entry(key(project.as_deref())).or_default();
            if group.briefs.len() < 5 {
                group.briefs.push(line);
            }
            group.ids.push(format!("{BRIEF_ID}{id}"));
        }
        for (project, line) in &m.handoffs {
            groups.entry(key(project.as_deref())).or_default().hands.push(line.clone());
        }
        // How many rows this tick moved, in a row that goes out anyway and at most once an hour.
        if at - self.kept.moved_told >= SECS_PER_HOUR {
            for (id, m) in self.kept.moved.iter().filter(|(_, m)| !m.told) {
                if let Some(group) = groups.get_mut(&key(Some(&m.project))) {
                    group.moved += 1;
                    group.ids.push(format!("{MOVED_ID}{id}"));
                }
            }
        }
        for (g, (n, _)) in &fin_groups {
            if *n >= FINISHED_ROW_MIN {
                groups.entry(g.clone()).or_default();
            }
        }
        let group_seats = |project: &Option<String>| -> Vec<&SeatRoom> {
            seats.iter().filter(|seat| key(seat.project.as_deref()).as_deref() == project.as_deref()).collect()
        };
        let pool_tail = tail(&rooms, &digest);
        let rows_out: Vec<Group> = groups.into_iter().map(|(project, GroupLines { pairs, hands, idle, briefs, ids, moved })| {
            // A single trunk read can fail for several offers. Only their leads need the reason, once per DM.
            let trunk_error = ids.iter().find_map(|id| stale.get(id)?.as_ref().err());
            let reasons: Vec<_> = unread.iter().chain(trunk_error).map(String::as_str).collect();
            let unknown = if reasons.is_empty() { String::new() } else { format!(" Unread: {}.", reasons.join("; ")) };
            let helpers = helpers_line(&group_seats(&project)).unwrap_or_else(|| "helper places unread".to_owned());
            let pairs = if pairs.is_empty() { String::new() } else { format!(" {}.", pairs.join("; ")) };
            let hand = if hands.is_empty() { String::new() } else { format!(" Hand off: {}.", hands.join("; ")) };
            let (fin_n, fin_since) = fin_groups.get(&project).copied().unwrap_or((0, f64::INFINITY));
            let fin = if fin_n >= FINISHED_ROW_MIN {
                let age = ((at - fin_since) / SECS_PER_HOUR).max(0.0);
                format!("{fin_n} finished, wait for the lead (oldest {age:.0} h). ")
            } else {
                String::new()
            };
            let moved = if moved == 0 { String::new() } else { format!(" Rows moved to a seat with room: {moved}.") };
            let briefs_clause = if briefs.is_empty() { String::new() } else {
                format!(" Needs a brief ({}): {}.", briefs.len(), briefs.join("; "))
            };
            let only_idle = pairs.is_empty() && hand.is_empty();
            let idle = if idle.is_empty() { String::new() } else {
                format!(" Free helper places and no row to take: {}. Name 2 or 3 rows for it; test cuts, reads and sweeps fit it.", idle.join("; "))
            };
            let row = if only_idle && (!idle.is_empty() || !briefs_clause.is_empty()) {
                format!("[ACT] run next:{fin}{idle}{briefs_clause}{moved}{unknown}")
            } else {
                format!("[ACT] run next (hourly):{fin}{pairs} {helpers}.{hand}{idle}{briefs_clause}{moved}{unknown} Read `fleet plan`.{pool_tail}")
            };
            Group { project, row, ids, key_tag: String::new() }
        }).chain(closes.into_iter().map(|(project, row, marker)| Group {
            project, row, ids: vec![marker], key_tag: "closes".to_owned(),
        })).collect();
        Ok(rows_out)
    }

    #[allow(clippy::too_many_arguments)]
    fn needs_brief_lines(
        &self,
        s: &Settings,
        at: f64,
        seats: &[SeatRoom],
        register: Option<&BTreeMap<String, crate::capacity::Seat>>,
        held: &[Value],
        recent: &BTreeSet<String>,
        finished: &fleetd_tasks::finished::Finished,
    ) -> Vec<(String, Option<String>, String)> {
        let tier_words = s.words(fleetd_tasks::brief::TIER_BRIEFS_KEY);
        if tier_words.is_empty() {
            return Vec::new();
        }
        let grace_h = s.number(fleetd_tasks::brief::GRACE_H_KEY).unwrap_or(fleetd_tasks::brief::DEFAULT_GRACE_H);
        let mut fams: BTreeMap<String, String> = BTreeMap::new();
        for seat in seats {
            if let Some(fam) = seat.family.as_deref() {
                fams.insert(seat.name.to_ascii_lowercase(), fam.to_owned());
            }
        }
        if let Some(reg) = register {
            for (name, seat) in reg {
                if let Ok(fam) = seat.family.as_deref() {
                    fams.entry(name.to_ascii_lowercase()).or_insert_with(|| fam.to_owned());
                }
            }
        }
        struct BriefNeed<'a> {
            map: &'a Map<String, Value>,
            owner: &'a str,
            age_s: f64,
            missing: Vec<&'static str>,
            self_brief_ignored: bool,
        }
        let mut brief_cache = fleetd_tasks::brief::PassCache::from_families(
            fams.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        );
        let mut candidates: Vec<BriefNeed<'_>> = Vec::new();
        let mut ids: Vec<String> = Vec::new();
        for row in held {
            let Some(map) = row.as_object() else { continue };
            if map.get("kind").and_then(Value::as_str).is_some_and(|k| !k.is_empty() && k != "task") {
                continue;
            }
            let Some(who) = owner(row) else { continue };
            let Some(fam) = fams.get(&who.to_ascii_lowercase()) else { continue };
            if seats.iter().any(|seat| seat.name.eq_ignore_ascii_case(who) && seat.live != Some(true)) {
                continue;
            }
            if fleetd_tasks::brief::policy_for_family(Some(fam), &tier_words) != fleetd_tasks::brief::Policy::Brief {
                continue;
            }
            let id = row_id(row);
            if id.is_empty() || recent.contains(&format!("{BRIEF_ID}{id}")) {
                continue;
            }
            let (check, verdict) = fleetd_tasks::brief::gate_row_cached(
                &self.root,
                map,
                Some(fam),
                &tier_words,
                grace_h,
                at,
                finished,
                &mut brief_cache,
            );
            let (missing, age_s) = match verdict {
                fleetd_tasks::brief::GateVerdict::Allow => continue,
                fleetd_tasks::brief::GateVerdict::Stop { missing, age_s }
                | fleetd_tasks::brief::GateVerdict::Grace { missing, age_s, .. } => (missing, age_s),
            };
            ids.push(id.to_owned());
            candidates.push(BriefNeed { map, owner: who, age_s, missing, self_brief_ignored: check.self_brief_ignored });
        }
        if candidates.is_empty() {
            return Vec::new();
        }
        let makers = self.reads.makers.as_ref().map(|f| fleetd_bones::clock::note_spent("makers", || f(&ids))).unwrap_or_default();
        candidates.sort_by(|a, b| b.age_s.total_cmp(&a.age_s));
        candidates
            .into_iter()
            .map(|BriefNeed { map, owner: who, age_s, missing, self_brief_ignored }| {
                let id = map.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                let project = crate::rowmove::row_project(&Value::Object(map.clone())).map(str::to_owned);
                let lead = project
                    .as_deref()
                    .and_then(|p| self.reads.lead_of.as_ref().and_then(|f| f(p).ok()));
                let maker = makers.get(&id).map(String::as_str).or_else(|| {
                    (map.get("ev").and_then(Value::as_str) == Some("add"))
                        .then(|| map.get("by").and_then(Value::as_str))
                        .flatten()
                });
                let maker_fam = maker.and_then(|m| fams.get(&m.to_ascii_lowercase())).map(String::as_str);
                let owed = fleetd_tasks::brief::owed_by(maker, lead.as_deref(), maker_fam, &tier_words, who);
                let age = fleetd_tasks::brief::format_age(age_s);
                let self_note = if self_brief_ignored {
                    " (self-written brief lines ignored until a stronger seat answers)"
                } else {
                    ""
                };
                let line = format!("{id} ({who}, owed by {owed}, {age}; missing: {}){self_note}", missing.join(", "));
                (id, project, line)
            })
            .collect()
    }

    /// (seat, its project, the line) for each always-on seat whose lead is due to be told it has free places and no row
    /// of its project to take. It keeps since when each has been so.
    #[allow(clippy::too_many_arguments)] // the clock, the seats and their register, the judge, the two reads, what to leave out and the lineage
    fn idle_lines(&mut self, s: &Settings, at: f64, (seats, register): (&[SeatRoom], &BTreeMap<String, crate::capacity::Seat>),
                  clear: &crate::rowmove::Clear, held: &[Value], queued: &[Value],
                  closing: &BTreeSet<String>, aliases: &BTreeMap<String, String>, carried: &CarriedMap) -> Vec<(String, String, String)> {
        let after = s.number("runnext.starved_after_s").unwrap_or(3600.0);
        if after <= 0.0 {
            self.kept.starved.clear();
            return Vec::new();
        }
        let again = s.number("runnext.starved_again_s").unwrap_or(21_600.0);
        self.kept.asked.retain(|_, when| at - *when < again);
        let tier = teammate_families(s);
        let projects = s.words("runnext.projects");
        // No row of its own: the seat alone, against every row, is paired with nothing (no peer's hand-off counted).
        let idle: Vec<&SeatRoom> = seats.iter().filter(|seat| {
            let project = seat.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
            seat.live == Some(true) && seat.room.unwrap_or_default() > 0
                && project.is_some_and(|p| projects.is_empty() || projects.iter().any(|w| w == p))
                && !project.is_some_and(|p| fleetd_tasks::health::quiet(&self.root, p, at))
                && always_on(&tier, seat) && !seat.no_offers
                && match_pairs(std::slice::from_ref(*seat), Some(held), Some(queued), s, clear, 1, at, closing, aliases, carried).pairs.is_empty()
        }).collect();
        if idle.is_empty() {
            self.kept.starved.clear();
            return Vec::new();
        }
        let plan = s.text("runnext.plan_project");
        let mut now_starved = BTreeMap::new();
        let mut due = Vec::new();
        for seat in idle {
            let since = self.kept.starved.get(&seat.name).copied().unwrap_or(at);
            now_starved.insert(seat.name.clone(), since);
            let Some(project) = seat.project.as_deref().map(str::trim).filter(|p| !p.is_empty()) else { continue };
            if at - since < after || self.kept.asked.contains_key(&seat.name) {
                continue;
            }
            let group = Some(project).filter(|p| *p != plan.trim());
            let lead_nonlive = |lead: &str| seats.iter().any(|x| x.name == lead && x.live == Some(false));
            if self.recipient(s, group).is_ok_and(|lead| lead != seat.name && !lead_nonlive(&lead) && !held_off(&self.root, s, register, &lead, at)) {
                due.push(Starved { seat: seat.name.clone(), project: project.to_owned(), places: seat.room.unwrap_or_default(), since });
            }
        }
        self.kept.starved = now_starved;
        if due.is_empty() {
            return Vec::new();
        }
        let finished = self.last_finished(&due);
        due.into_iter().map(|d| {
            let since = fleetd_infra::time::UtcTimestamp::from_unix_parts(d.since as i64, 0)
                .map_or_else(|| "unread".to_owned(), |t| t.format_utc_seconds());
            let last = finished.get(&d.seat).map_or_else(String::new, |(_, row)| format!("; last finished {row}"));
            let line = format!("{} has {} helper places free and no ready row of {} since {since} ({:.0} min){last}",
                               d.seat, d.places, d.project, (at - d.since) / 60.0);
            (d.seat, d.project, line)
        }).collect()
    }

    /// Each due seat's latest closed row, as (closed at, "id title"); empty when the rows do not read.
    fn last_finished(&self, due: &[Starved]) -> BTreeMap<String, (f64, String)> {
        let mine = |row: &Map<String, Value>| {
            fleetd_tasks::record::work_status(row) == Some("closed")
                && due.iter().any(|d| d.seat == fleetd_tasks::record::owner_of(row))
        };
        let rows = self.reads.rows.as_ref().and_then(|read| read(&|pick| pick(&mine)).ok()).unwrap_or_default();
        let mut out: BTreeMap<String, (f64, String)> = BTreeMap::new();
        for row in &rows {
            let (Some(who), Some(at)) = (owner(row), row["closed"]["at"].as_f64()) else { continue };
            if out.get(who).is_none_or(|(best, _)| *best < at) {
                let title: String = row["title"].as_str().unwrap_or_default().chars().take(60).collect();
                out.insert(who.to_owned(), (at, format!("{} {title}", row_id(row))));
            }
        }
        out
    }

    /// Who is told a group's row: for None (the plan project's group) `runnext.tick_seat`, else the plan project's
    /// authored lead; for Some(p) p's lead.
    fn recipient(&self, s: &Settings, group: Option<&str>) -> Result<String, String> {
        let lead_of = self.reads.lead_of.as_ref();
        match group {
            Some(p) => lead_of.ok_or_else(|| format!("{p} dropped: no project registry, so no lead to tell"))?(p)
                .map_err(|w| format!("{p} dropped: {w}")),
            None => match s.text("runnext.tick_seat") {
                seat if !seat.is_empty() => Ok(seat),
                _ => {
                    let plan = s.text("runnext.plan_project");
                    lead_of.ok_or_else(|| format!("no project registry, so no lead of {plan} to tell"))?(&plan)
                        .map_err(|w| format!("no lead ({w}) and no home-room fallback post is available in fleet 0.1 yet"))
                }
            },
        }
    }

    /// Row id to stale flag or read error, only for citations in `runnext.plan_project` and
    /// `runnext.stale_target_projects`. Other projects name paths in their own repositories.
    fn stale_targets(&self, s: &Settings, pairs: &[Pair]) -> BTreeMap<String, Result<String, String>> {
        let plan = s.text("runnext.plan_project");
        let projects = s.words("runnext.stale_target_projects");
        let read: Vec<&Pair> = pairs.iter().filter(|p| !p.cites.is_empty() && p.project.as_deref().is_some_and(|project| {
            (!plan.trim().is_empty() && project == plan.trim()) || projects.iter().any(|w| w == project)
        })).collect();
        if read.is_empty() {
            return BTreeMap::new();
        }
        let paths: Vec<String> = read.iter().flat_map(|p| p.cites.iter().cloned()).collect::<BTreeSet<_>>().into_iter().collect();
        let cited = match self.reads.trunk.as_ref().map(|t| fleetd_bones::clock::note_spent("trunk", || t(&paths)))
            .unwrap_or_else(|| Err("no trunk read is bound".to_owned())) {
            Ok(cited) => cited,
            Err(why) => return read.into_iter().map(|p| (p.id.clone(), Err(format!("cited paths UNKNOWN ({why})")))).collect(),
        };
        read.into_iter().filter_map(|p| {
            let absent = p.cites.iter().filter(|c| !cited.present.contains(*c)).count();
            let noun = if p.cites.len() == 1 { "cited path" } else { "cited paths" };
            (absent > 0).then(|| (p.id.clone(), Ok(format!("stale target: {absent} of {} {noun} absent at {}", p.cites.len(), cited.at))))
        }).collect()
    }

    fn send(&self, s: &Settings, groups: &[Group], at: f64) -> (Vec<String>, (bool, String)) {
        let mut said: Vec<String> = Vec::new();
        let mut sent_any = false;
        let mut told: Vec<String> = Vec::new();
        for group in groups {
            let seat = match self.recipient(s, group.project.as_deref()) {
                Ok(seat) => seat,
                Err(why) => {
                    said.push(why);
                    continue;
                }
            };
            let mut key = match &group.project {
                Some(p) => format!("plan-lead-tick@{}:{p}", at as i64),
                None => format!("plan-lead-tick@{}", at as i64),
            };
            if !group.key_tag.is_empty() {
                key = format!("{key}#{}", group.key_tag);
            }
            match self.reads.tell.as_ref().map_or_else(|| Err("no delivery is bound".to_owned()), |t| t(&seat, &group.row, &key)) {
                Ok(()) => {
                    sent_any = true;
                    told.extend(group.ids.iter().cloned());
                    said.push(format!("told {seat}"));
                }
                Err(e) => said.push(format!("the DM to {seat} was refused: {e}")),
            }
        }
        (told, (sent_any, said.join("; ")))
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let (s, settings_spent) = fleetd_bones::clock::Spent::of(|| Settings::load(&self.root));
        if let Some(bytes) = settings_spent.read {
            ctx.note_read("settings_load", bytes);
        }
        let s = match s {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(Duration::from_secs(60));
                return Outcome::Failed(why);
            }
        };
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());

        self.last_cases = (0, 0);
        let woken = ctx.trigger.starts_with("event:");
        if woken {
            let freed: std::collections::BTreeSet<String> = ctx.events().iter().map(|e| e.key.clone()).collect();
            let polled = fleetd_tasks::resident::lanefill::with_pass_scope(|| self.poll_event(&s, now, &freed));
            ctx.cases(self.last_cases.0, self.last_cases.1);
            let every = self.every_s(&s);
            let clamped = if every.is_finite() { every.clamp(60.0, 86_400.0) } else { 3600.0 };
            ctx.wake_in(fleetd_infra::time::safe_duration_secs(clamped));
            return match polled {
                Some(true) => Outcome::Changed,
                Some(false) => Outcome::Unchanged,
                None => Outcome::Unchanged,
            };
        }

        let polled = self.poll(&s, now);
        ctx.cases(self.last_cases.0, self.last_cases.1);
        let every = self.every_s(&s);
        let clamped = if every.is_finite() { every.clamp(60.0, 86_400.0) } else { 3600.0 };
        ctx.wake_in(fleetd_infra::time::safe_duration_secs(clamped));
        match (polled, &self.last) {
            (Some(true), _) => Outcome::Changed,
            (Some(false), Some((_, why))) => Outcome::Failed(why.clone()),
            _ => Outcome::Unchanged,
        }
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    #[test]
    fn unset_plan_project_skips_cleanly_once_and_set_project_sends() {
        let dir = std::env::temp_dir().join(format!("g5-planlead-unset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Default settings: runnext.plan_project="" and runnext.tick_seat=""
        std::fs::write(dir.join(crate::settings::OVERRIDES), json!({"runnext.tick_first_s": 0}).to_string()).unwrap();
        let s = Settings::load(&dir).unwrap();
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let told_c = told.clone();
        let mut tick = Tick::new(&dir, Reads {
            lead_of: Some(Arc::new(|proj| Ok(format!("{proj}-lead")))),
            tell: Some(Arc::new(move |seat, _row, _key| {
                told_c.lock().unwrap().push(seat.to_owned());
                Ok(())
            })),
            // One live seat with a free place holding one open row, so a pair is nameable once the pass is configured.
            seats: Some(Arc::new(|_| json!({"state": "ok", "seats": [
                {"name": "seat-free", "project": "alpha", "room": 2, "running": 1, "cap": 3, "live": true}]}))),
            rows: Some(Arc::new(|select: &fleetd_tasks::Select<'_>| {
                Ok(select(&|keep: &fleetd_tasks::Keep<'_>| {
                    [json!({"id": "task/1", "owner": "seat-free", "status": "open", "title": "held", "project": "alpha"})]
                        .into_iter().filter(|r| r.as_object().is_some_and(keep)).collect()
                }))
            })),
            ..Reads::default()
        });
        assert_eq!(tick.poll(&s, 1000.0), None, "unset plan_project must skip cleanly (not fail)");
        assert!(tick.skipped_unset_said);
        assert!(tick.last.as_ref().unwrap().1.contains("runnext.plan_project"));
        assert_eq!(tick.every_s(&s), 3600.0, "unset skip backs off to hourly tick_s");
        assert_eq!(tick.poll(&s, 4600.0), None);
        assert!(told.lock().unwrap().is_empty());

        // Configured plan_project sends to the project's lead and clears the skip latch.
        std::fs::write(
            dir.join(crate::settings::OVERRIDES),
            json!({"runnext.tick_first_s": 0, "runnext.plan_project": "alpha"}).to_string(),
        )
        .unwrap();
        let s2 = Settings::load(&dir).unwrap();
        assert_eq!(tick.poll(&s2, 8200.0), Some(true));
        assert!(!tick.skipped_unset_said);
        assert_eq!(told.lock().unwrap().as_slice(), &["alpha-lead"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Whether `row` names `seat` as a whole word (seat names are [A-Za-z0-9_-] runs), not as part of a path or hash.
    fn names_seat(row: &str, seat: &str) -> bool {
        row.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_')).any(|t| t == seat)
    }

    #[test]
    fn runnext_offers_go_to_each_projects_own_lead() {
        // The dir name holds "b1" on purpose: a row quotes its capacity record's path, so a substring check for a seat
        // name reads that path as the seat. Seats match as tokens.
        let dir = std::env::temp_dir().join(format!("g5-planlead-proj-xb1x-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::settings::OVERRIDES),
            json!({"runnext.tick_first_s": 0, "runnext.tick_s": 3600, "runnext.plan_project": "alpha"}).to_string()).unwrap();
        let s = Settings::load(&dir).unwrap();
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let fail_beta = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reads = |told: &std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
                     fail_beta: &std::sync::Arc<std::sync::atomic::AtomicBool>| -> Reads {
            let told = told.clone();
            let fail_beta = fail_beta.clone();
            Reads {
                lead_of: Some(Arc::new(move |project: &str| match project {
                    "alpha" => Ok("alpha-lead".to_owned()),
                    "beta" if !fail_beta.load(std::sync::atomic::Ordering::Relaxed) => Ok("beta-lead".to_owned()),
                    _ => Err(format!("project {project} has no authored team")),
                })),
                tell: Some(Arc::new(move |seat: &str, row: &str, _key: &str| {
                    told.lock().unwrap().push((seat.to_owned(), row.to_owned()));
                    Ok(())
                })),
                // One free live seat per project, each holding one ready open row.
                seats: Some(Arc::new(|_| json!({"state": "ok", "seats": [
                    {"name": "a1", "project": "alpha", "room": 2, "running": 1, "cap": 3, "live": true},
                    {"name": "b1", "project": "beta", "room": 2, "running": 0, "cap": 2, "live": true}]}))),
                rows: Some(Arc::new(|select: &fleetd_tasks::Select<'_>| {
                    Ok(select(&|keep: &fleetd_tasks::Keep<'_>| {
                        [json!({"id": "task/1", "owner": "a1", "status": "open", "title": "alpha held", "project": "alpha"}),
                         json!({"id": "task/2", "owner": "b1", "status": "open", "title": "beta held", "project": "beta"})]
                            .into_iter().filter(|r| r.as_object().is_some_and(keep)).collect()
                    }))
                })),
                ..Reads::default()
            }
        };
        let mut tick = Tick::new(&dir, reads(&told, &fail_beta));
        assert_eq!(tick.poll(&s, 1000.0), Some(true));
        {
            let dms = told.lock().unwrap();
            let alpha = dms.iter().find(|(to, _)| to == "alpha-lead").expect("alpha-lead is told");
            assert!(alpha.1.contains("a1 <- task/1"), "alpha's row names a1: {}", alpha.1);
            assert!(!names_seat(&alpha.1, "b1"), "alpha's row never names beta's seat: {}", alpha.1);
            let beta = dms.iter().find(|(to, _)| to == "beta-lead").expect("beta-lead is told its own project's row");
            assert!(beta.1.contains("b1 <- task/2"), "beta's row names b1: {}", beta.1);
            assert!(!names_seat(&beta.1, "a1"), "beta's row never names alpha's seat: {}", beta.1);
        }
        // beta's lead unresolvable: its group is dropped from every row, its why in `last`, never folded into alpha's.
        fail_beta.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = std::fs::remove_file(dir.join(".state/planlead.json"));
        let mut tick = Tick::new(&dir, reads(&told, &fail_beta));
        let before = told.lock().unwrap().len();
        assert_eq!(tick.poll(&s, 2000.0), Some(true), "alpha's group still goes out");
        {
            let dms = told.lock().unwrap();
            assert!(dms[before..].iter().all(|(_, row)| !names_seat(row, "b1")),
                "no DM names beta's seat once its lead is unread: {:?}", &dms[before..]);
            let alpha = dms[before..].iter().find(|(to, _)| to == "alpha-lead").expect("alpha-lead still told");
            assert!(alpha.1.contains("a1 <- task/1"), "{}", alpha.1);
        }
        let last = tick.last.as_ref().unwrap().1.clone();
        assert!(last.contains("beta") && last.contains("no authored team"), "the drop's why is in last: {last}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tier_fill_skips_unbriefed_and_floor_alarm_pages_once() {
        let dir = std::env::temp_dir().join(format!("g5-15046-lead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::load(&dir).unwrap();
        let clear = crate::rowmove::Clear::of(&dir, &s).unwrap();
        let now = 1_800_000_000.0;
        let _ = fleetd_tasks::brief::live_since(&dir, now - 10.0);
        let qwen = SeatRoom {
            name: "worker-q".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("qwen4".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let unbriefed = json!({
            "id": "task/9201", "kind": "task", "state": "open", "project": "project-a",
            "title": "Unbriefed job", "next": "fix it", "criteria": ["done"], "refs": ["rust/crates/foo/src/a.rs"],
            "created": now, "due": now + 3600.0
        });
        let briefed = json!({
            "id": "task/9202", "kind": "task", "state": "open", "project": "project-a",
            "title": "Briefed job for parser", "next": "patch parser", "criteria": ["done"], "refs": ["rust/crates/foo/src/a.rs:10"],
            "created": now, "due": now + 7200.0,
            "comments": [{"by": "lead-a", "text": "wrong: hangs\ncause: rust/crates/foo/src/a.rs:10\nkeep: keep error codes\ntest: fab test --crate foo\nask: if format differs"}]
        });
        let m = match_pairs(&[qwen], None, Some(&[unbriefed, briefed]), &s, &clear, 2, now + 5.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m.pairs.len(), 1);
        assert_eq!(m.pairs[0].id, "task/9202", "unbriefed task/9201 skipped on tier 2 qwen4");

        let no_brief = fleetd_tasks::brief::BriefCheck {
            read_only: false, has_wrong: false, has_cause_file_line: false, has_input_path: false,
            has_must_not_change: false, has_test_or_cmd: false, has_when_to_ask: false, has_draft_test: false,
            has_same_shape: false, self_brief_ignored: false,
        };
        fleetd_tasks::brief::record_code_start(&dir, now, "worker-q", "qwen4", "project-a", "task/9201", &no_brief, true).unwrap();
        let told = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
        let told_c = Arc::clone(&told);
        let tick = Tick::new(&dir, Reads {
            lead_of: Some(Arc::new(|_| Ok("lead-a".into()))),
            tell: Some(Arc::new(move |to, line, _| {
                told_c.lock().unwrap().push((to.to_owned(), line.to_owned()));
                Ok(())
            })),
            ..Reads::default()
        });
        tick.check_tier_brief_floor(&s, now + 10.0);
        tick.check_tier_brief_floor(&s, now + 20.0);
        let dms = told.lock().unwrap();
        assert_eq!(dms.len(), 1, "below-80% floor alarm fires once per day: {dms:?}");
        assert!(dms[0].1.contains("under 80%"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_next_surfaces_oldest_look_owed_first_for_another_family() {
        let dir = std::env::temp_dir().join(format!("g5-15459-look-next-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let s = Settings::load(&dir).unwrap();
        let clear = crate::rowmove::Clear::of(&dir, &s).unwrap();
        let now = 1_800_000_000.0;
        let same_fam = SeatRoom {
            name: "peer-gem".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("gemini".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let other_fam = SeatRoom {
            name: "rev-codex".into(), project: Some("project-a".into()),
            room: Some(2), running: Some(0), parked: None, cap: Some(2),
            live: Some(true), family: Some("codex".into()), no_offers: false, posture: crate::board::LoadPosture::open(),
        };
        let mk_owed = |id: &str, at: f64| json!({
            "id": id, "kind": "task", "state": "done", "project": "project-a", "title": id,
            "closed": {"look": {"state": "ended, look owed", "by": "seat-gem", "family": "gemini", "at": at, "due_by": at + 86_400.0}}
        });
        let open_row = json!({"id": "task/9300", "kind": "task", "state": "open", "owner": "rev-codex", "project": "project-a", "title": "open", "created": now, "due": now + 3600.0});
        let looks = [mk_owed("task/9302", now - 100.0), mk_owed("task/9301", now - 500.0)];
        let m_same = match_pairs_with_looks(&[same_fam], Some(&[]), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_same.pairs.is_empty(), "same-family seat must not be paired for look owed: {:?}", m_same.pairs);
        let m_other = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m_other.pairs[0].id, "task/9301", "oldest look-owed row must come first for another family: {:?}", m_other.pairs);
        assert!(m_other.pairs[0].why.contains("ended, look owed by seat-gem"), "must name closer from slimmed look.by: {:?}", m_other.pairs[0].why);
        let p1 = json!({"id": "task/9309", "kind": "task", "state": "open", "owner": "rev-codex", "project": "project-a", "priority": "P1", "title": "urgent", "created": now, "due": now + 3600.0});
        let m_p1 = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&p1)), Some(&[]), &looks, &s, &clear, 2, now, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!((m_p1.pairs[0].id.as_str(), m_p1.pairs[1].id.as_str()), ("task/9309", "task/9301"), "P1 held must precede owed looks: {:?}", m_p1.pairs);
        let ev = "waits for next real account switch";
        let ev_row = json!({"id": "task/9310", "kind": "task", "state": "done", "project": "project-a", "title": "switch",
            "closed": {"by": "seat-gem", "at": now, "look": {"state": "ended, look owed", "by": "seat-gem", "family": "gemini", "at": now, "due_by": now + 30.0 * 86_400.0, "look_event": ev}}});
        // Event-waiting row must NEVER be paired or starve own P2 work before "EVENT CAME: ..." or closer SEEN:.
        let m_29 = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), std::slice::from_ref(&ev_row), &s, &clear, 2, now + 29.0 * 86_400.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_29.pairs.len() == 1 && m_29.pairs[0].id == "task/9300" && m_29.dropped_looks.is_empty(), "{:?}", m_29.pairs);
        let mut ev_came = ev_row.clone();
        ev_came["comments"] = json!([{"by": "seat-gem", "at": now + 100.0, "text": "note\nevent came: switched to acct2"}]);
        let m_came = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), std::slice::from_ref(&ev_came), &s, &clear, 2, now + 200.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_came.pairs[0].id == "task/9310" && m_came.pairs[0].why.contains(ev), "{:?}", m_came.pairs);
        let mut ev_seen = ev_row.clone();
        ev_seen["comments"] = json!([{"by": "seat-gem", "at": now + 100.0, "text": "SEEN: I ran `fleet q switch`, it said \"wall rest ended\""}]);
        let m_seen = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(std::slice::from_ref(&open_row)), Some(&[]), std::slice::from_ref(&ev_seen), &s, &clear, 2, now + 200.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert_eq!(m_seen.pairs[0].id, "task/9310", "ending agent SEEN unlocks look pairing: {:?}", m_seen.pairs);
        let m_30 = match_pairs_with_looks(std::slice::from_ref(&other_fam), Some(&[]), Some(&[]), std::slice::from_ref(&ev_row), &s, &clear, 2, now + 30.0 * 86_400.0, &BTreeSet::new(), &BTreeMap::new(), &Default::default());
        assert!(m_30.pairs.is_empty() && m_30.dropped_looks.len() == 1 && m_30.dropped_looks[0].contains(ev), "{:?}", m_30.dropped_looks);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
