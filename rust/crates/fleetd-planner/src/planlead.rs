
use crate::rooms::g;
use crate::settings::Settings;
use fleetd_bones::clock::{Body, Ctx, Outcome};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub const PASS_ID: &str = "timer:kernel:tick:plan-lead-tick";
pub const PASS_DOC: &str = "the lead's hourly row: up to runnext.tick_pairs (free seat, waiting row) pairs, the seats' helper places, each pool's room and pace, and the custody proposals awaiting apply, told per project group — runnext.tick_seat or the plan project's lead for its own group, each other project's lead for its own; until it can name a pair it says nothing";

pub type Pull = Arc<dyn Fn(usize) -> Value + Send + Sync>;
pub type Digest = Arc<dyn Fn() -> Value + Send + Sync>;
pub type LeadOf = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
/// Duty 8's held rows the tick matches (the board's own `select` over `capacity.held_statuses`).
pub type Rows = crate::board::TaskReader;
/// The seats' room rows (`reading::shared_read`'s `seats_room`): each fresh free-slots memo's running helpers, free
/// places, cap and duty 2's liveness word — what the seats really run, at `now`.
pub type Seats = Arc<dyn Fn(f64) -> Value + Send + Sync>;

/// The other duties' reads and the delivery the row uses.
#[derive(Clone, Default)]
pub struct Reads {
    pub pull: Option<Pull>,
    pub digest: Option<Digest>,
    pub lead_of: Option<LeadOf>,
    pub tell: Option<crate::agentcost::Tell>,
    pub rows: Option<Rows>,
    pub seats: Option<Seats>,
}

/// One seat's room row as `seats_room.seats` carries it (crate::reading `seat_row`): the fresh free-slots memo's own
/// report — its running helpers, the places it has free (cap − running), its cap, and duty 2's liveness word.
#[derive(Clone, Debug, Default)]
pub struct SeatRoom {
    pub name: String,
    pub project: Option<String>,
    /// Free helper places the seat's own memo proves (cap − running); None when the memo's cap did not read — an
    /// uncapped seat's free places are unread, never a guessed count.
    pub room: Option<i64>,
    pub running: Option<i64>,
    /// The seat's effective cap as the memo wrote it (None: uncapped).
    pub cap: Option<i64>,
    /// Duty 2's verdict as `live_of` judged it: Some(true) only for a seat that can take work.
    pub live: Option<bool>,
}

/// `seats_room`'s seats as [`SeatRoom`]s, or why the read did not answer ok.
fn seat_rooms(doc: &Value) -> Result<Vec<SeatRoom>, String> {
    if doc["state"] != "ok" {
        return Err(doc["why"].as_str().filter(|w| !w.is_empty())
            .map_or_else(|| "the seat rooms did not read".to_owned(), str::to_owned));
    }
    Ok(doc["seats"].as_array().into_iter().flatten().filter_map(|r| {
        Some(SeatRoom {
            name: r["name"].as_str()?.to_owned(),
            project: r["project"].as_str().filter(|p| !p.is_empty()).map(str::to_owned),
            room: r["room"].as_i64(),
            running: r["running"].as_i64(),
            cap: r["cap"].as_i64(),
            live: r["live"].as_bool(),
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
}

/// What one fire pairs: the (seat, row) picks up to the bound and the overloaded holders the row names for hand-off —
/// each as (the seat's project, the line) so the hand-off lands in that project's own row. The helpers line is per
/// group and computed at compose time over that group's own seats.
#[derive(Default)]
pub struct Match {
    pub pairs: Vec<Pair>,
    pub handoffs: Vec<(Option<String>, String)>,
}

pub struct Group {
    pub project: Option<String>,
    pub row: String,
}

fn owner(row: &Value) -> Option<&str> {
    row.as_object().and_then(|m| {
        let o = fleetd_tasks::record::owner_of(m);
        (!o.is_empty()).then_some(o)
    })
}

fn status(row: &Value) -> Option<&str> {
    row.as_object().and_then(fleetd_tasks::record::status_word)
}

fn row_id(row: &Value) -> String {
    row["id"].as_str().map(str::to_owned).unwrap_or_else(|| "None".to_owned())
}

fn row_title(row: &Value) -> String {
    row["title"].as_str().unwrap_or_default().chars().take(60).collect()
}

fn num(v: Option<i64>) -> String {
    v.map_or("unread".to_owned(), |n| n.to_string())
}

/// `<root>/.state/planlead.json`: `{"last_sent": <epoch seconds>}`, the kept memory of the lead row's last send.
fn last_sent_path(root: &Path) -> PathBuf {
    root.join(".state").join("planlead.json")
}

fn read_last_sent(root: &Path) -> Option<f64> {
    let bytes = fleetd_infra::fs::read_regular(&last_sent_path(root)).ok()?;
    let doc: Value = fleetd_infra::json::decode(&bytes).ok()?;
    doc.get("last_sent").and_then(Value::as_f64).filter(|v| v.is_finite())
}

fn write_last_sent(root: &Path, at: f64) {
    let path = last_sent_path(root);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let doc = json!({"v": 1, "last_sent": at});
    let _ = fleetd_infra::fs::replace_atomic(&path, doc.to_string().as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 });
}

pub fn match_pairs(seats: &[SeatRoom], held: Option<&[Value]>, queued: Option<&[Value]>, s: &Settings, n: usize, now: f64) -> Match {
    let th = crate::board::thresholds(s);
    let priorities = s.words("tasks.priorities");
    let lift_s = s.number("tasks.standdown.principal_lift_max_h").unwrap_or_default() * SECS_PER_HOUR;
    let offerable = |row: &Value| ready(row) && fleetd_tasks::actuator::standdown_hold(row, now, lift_s).is_none();
    let mut held_count: BTreeMap<&str, i64> = BTreeMap::new();
    let mut waiting: BTreeMap<&str, Vec<(OfferKey, String, String)>> = BTreeMap::new();
    if let Some(rows) = held {
        for row in rows {
            let Some(who) = owner(row) else { continue };
            *held_count.entry(who).or_default() += 1;
            if status(row) == Some("open") && offerable(row) {
                waiting.entry(who).or_default().push((offer_key(row, &priorities), row_id(row), row_title(row)));
            }
        }
    }
    // A stable sort: equal rank and due keep board order.
    for rows in waiting.values_mut() {
        rows.sort_by_key(|r| r.0);
    }
    // The unclaimed offers: ready rows nobody owns, of the statuses and projects runnext names (an empty runnext.projects
    // offers every project), by rank, then due, then duty 8's pull order.
    let task_statuses = s.words("runnext.task_statuses");
    let projects = s.words("runnext.projects");
    let mut offers: Vec<&Value> = queued.unwrap_or(&[]).iter().filter(|r| {
        offerable(r)
            && owner(r).is_none()
            && status(r).is_some_and(|st| task_statuses.iter().any(|t| t == st))
            && (projects.is_empty() || r["project"].as_str().is_some_and(|p| projects.iter().any(|w| w == p)))
    }).collect();
    offers.sort_by_cached_key(|r| offer_key(r, &priorities));
    // Each seat's verdict over the board's own thresholds: the same words `fleet capacity board` prints.
    let mut out = Match::default();
    let mut overloaded: Vec<(&SeatRoom, i64)> = Vec::new();
    for seat in seats {
        let held_n = held.map(|_| held_count.get(seat.name.as_str()).copied().unwrap_or(0));
        let (word, _, _) = crate::board::load_verdict(seat.running, seat.room, held_n, &th, seat.cap.is_none(), None);
        if word == "OVERLOADED" {
            overloaded.push((seat, held_n.unwrap_or(0)));
        }
    }
    overloaded.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.name.cmp(&b.0.name)));
    out.handoffs = overloaded.iter().take(n).map(|(seat, h)| {
        (seat.project.clone(), format!("{} holds {h} rows ({} running, {} free)", seat.name, num(seat.running), num(seat.room)))
    }).collect();
    // The pairs: live seats with a proven free place, fullest first, but never a seat runnext.pair_skip_seats names.
    let skip = s.words("runnext.pair_skip_seats");
    let mut free: Vec<&SeatRoom> = seats.iter()
        .filter(|seat| seat.live == Some(true) && seat.room.is_some_and(|r| r > 0))
        .filter(|seat| !skip.contains(&seat.name))
        .collect();
    free.sort_by(|a, b| b.room.cmp(&a.room).then_with(|| a.name.cmp(&b.name)));
    let mut left = n;
    let mut used_rows: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut per_seat: BTreeMap<&str, usize> = BTreeMap::new();
    let mut seat_offer: BTreeMap<&str, usize> = BTreeMap::new();
    while left > 0 {
        let mut any = false;
        for seat in &free {
            if left == 0 {
                break;
            }
            let got = per_seat.entry(seat.name.as_str()).or_default();
            if *got >= 2 || *got as i64 >= seat.room.unwrap_or(0).max(0) {
                continue;
            }
            let h = held_count.get(seat.name.as_str()).copied().unwrap_or(0);
            let mut picked: Option<Pair> = None;
            if let Some(rows) = waiting.get(seat.name.as_str()) {
                let idx = *seat_offer.get(seat.name.as_str()).unwrap_or(&0);
                // Held rows come first for the seat; track index separately below.
                if let Some((_, id, title)) = rows.get(idx) {
                    picked = Some(Pair {
                        seat: seat.name.clone(),
                        project: seat.project.clone(),
                        id: id.clone(),
                        title: title.clone(),
                        why: format!("its held row ({h} held, {} running, {} helpers free)", num(seat.running), seat.room.unwrap_or(0)),
                    });
                }
            }
            if picked.is_none() {
                // unclaimed ready rows of the seat's own project, each row at most once.
                let taken_held: std::collections::BTreeSet<String> = waiting
                    .get(seat.name.as_str())
                    .map(|rows| rows.iter().map(|(_, id, _)| id.clone()).collect())
                    .unwrap_or_default();
                let hit = offers.iter().find(|row| {
                    seat.project.as_deref().is_some_and(|p| row["project"].as_str() == Some(p))
                        && !used_rows.contains(&row_id(row))
                        && !taken_held.contains(row_id(row).as_str())
                });
                if let Some(row) = hit {
                    picked = Some(Pair {
                        seat: seat.name.clone(),
                        project: seat.project.clone(),
                        id: row_id(row),
                        title: row_title(row),
                        why: format!("unclaimed{} row, ready ({} helpers free)",
                                     seat.project.as_deref().map(|p| format!(" {p}")).unwrap_or_default(),
                                     seat.room.unwrap_or(0)),
                    });
                }
            }
            if let Some(p) = picked {
                used_rows.insert(p.id.clone());
                // Advance the seat's own cursor only when the pick was one of its held rows.
                let is_held = waiting.get(seat.name.as_str()).is_some_and(|rows| rows.iter().any(|(_, id, _)| id == &p.id));
                if is_held {
                    *seat_offer.entry(seat.name.as_str()).or_default() += 1;
                }
                *got += 1;
                left -= 1;
                any = true;
                out.pairs.push(p);
            }
        }
        if !any {
            break;
        }
    }
    out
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

type OfferKey = (i64, u64);

/// `tasks.standdown.principal_lift_max_h` is in hours; `standdown_hold` takes seconds.
const SECS_PER_HOUR: f64 = 3600.0;

fn offer_key(row: &Value, priorities: &[String]) -> OfferKey {
    let rank = row.as_object().map_or(priorities.len() as i64, |m| {
        let no_labels = fleetd_tasks::settings::Rank { labels: Vec::new(), unranked_labels: Vec::new(), p0_unstated_rank: String::new() };
        fleetd_tasks::record::rank_key(m, priorities, &no_labels).0
    });
    // Seconds since the epoch: a finite, non-negative due orders by value; anything else is no due.
    let due = row["due"].as_f64().filter(|d| d.is_finite() && *d >= 0.0).map_or(u64::MAX, |d| d as u64);
    (rank, due)
}

fn ready(row: &Value) -> bool {
    let claimed = row.get("refs").and_then(Value::as_array)
        .is_some_and(|refs| refs.iter().filter_map(Value::as_str).any(|r| r.starts_with("claimed:")));
    if claimed {
        return false;
    }
    if matches!(row.get("plan_outbox").and_then(|o| o.get("state")).and_then(Value::as_str), Some("pending" | "accepted")) {
        return false;
    }
    fleetd_tasks::actuator::row_blocker(row).is_none()
}

pub struct Tick {
    root: PathBuf,
    reads: Reads,
    start: Option<f64>,
    sent: bool,
    last_sent: Option<f64>,
    skipped_unset_said: bool,
    quiet: bool,
    quiet_why: Option<String>,
    pub last: Option<(bool, String)>,
}

impl Tick {
    pub fn new(root: &Path, reads: Reads) -> Tick {
        let last_sent = read_last_sent(root);
        Tick { root: root.to_path_buf(), reads, start: None, sent: last_sent.is_some(), last_sent, skipped_unset_said: false,
               quiet: false, quiet_why: None, last: None }
    }

    pub fn every_s(&self, s: &Settings) -> f64 {
        if self.sent || self.skipped_unset_said || self.quiet {
            s.number("runnext.tick_s").unwrap_or(3600.0).max(60.0)
        } else {
            60.0
        }
    }

    pub fn poll(&mut self, s: &Settings, at: f64) -> Option<bool> {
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
        } else if let Some(last) = self.last_sent.filter(|last| at - *last < s.number("runnext.tick_s").unwrap_or(3600.0).max(60.0)) {
            self.skipped_unset_said = false;
            (false, (false, format!("last row sent at {}; next at tick_s after it", last as i64)))
        } else {
            self.skipped_unset_said = false;
            match self.compose(s, at) {
                Ok(rows) => {
                    self.sent = true;
                    self.quiet = false;
                    self.quiet_why = None;
                    let sent = self.send(s, &rows, at);
                    if sent.0 {
                        self.last_sent = Some(at);
                        write_last_sent(&self.root, at);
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
            }
        };
        let sent = last.0;
        self.last = Some(last);
        due.then_some(sent)
    }

    /// One fire's rows — one per project group — or why it stays quiet: the tick names work only as a (free seat,
    /// waiting row) pair — until it can name one it says nothing. Reads that did not answer are named in each row's
    /// Unread clause when a pair is still nameable, and in the quiet why when none is.
    fn compose(&self, s: &Settings, at: f64) -> Result<Vec<Group>, String> {
        let mut unread: Vec<String> = Vec::new();
        let seats_doc = self.reads.seats.as_ref()
            .map_or_else(|| json!({"state": "UNKNOWN", "why": "no seat read is bound"}), |f| f(at));
        let seats = seat_rooms(&seats_doc)
            .map_err(|why| unread.push(format!("seat rooms UNKNOWN ({why})"))).ok();
        let statuses = s.words("capacity.held_statuses");
        let held = self.reads.rows.as_ref()
            .map_or_else(|| Err("duty 8's task fold is not bound".to_owned()),
                         |read| read(&|pick| pick(&|r| crate::board::open_status(r, &statuses))))
            .map_err(|why| unread.push(format!("held rows UNKNOWN ({why})"))).ok();
        let pull = self.reads.pull.as_ref()
            .map_or_else(|| json!({"state": "UNKNOWN", "why": "no task fold is bound (duty 8's pull)"}), |p| p(usize::MAX));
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
        let Some(seats) = seats else { return Err(quiet(&unread)) };
        let n = s.number("runnext.tick_pairs").unwrap_or(5.0).max(0.0) as usize;
        let m = match_pairs(&seats, held.as_deref(), queued.as_deref(), s, n, at);
        if m.pairs.is_empty() {
            return Err(quiet(&unread));
        }
        let says = crate::rooms::ReaderSays::new(|| crate::usageread::reader_says(s, at));
        let rooms = crate::pools::read_pools(&s.path(&self.root, "planner.pace_record"), at,
                                             s.number("planner.pace_record_max_bytes").unwrap_or_default() as u64,
                                             s.number("vendorread.max_age_s").unwrap_or(2400.0), Some(&says))
            .map(|pools| pools.into_iter().map(|p| {
                // The pool's own reason for an UNKNOWN room (crate::pools `Pool::why`), which the digest names.
                let mut room = p.room;
                if let Some(why) = p.why {
                    room.entry("why").or_insert(Value::String(why));
                }
                room
            }).collect());
        let digest = self.reads.digest.as_ref().map_or_else(|| json!({"state": "UNKNOWN", "why": "actuator receipts are not bound"}), |d| d());
        let plan_project = s.text("runnext.plan_project");
        let key = |project: Option<&str>| -> Option<String> {
            project.map(str::trim).filter(|p| !p.is_empty() && *p != plan_project.trim()).map(str::to_owned)
        };
        let mut groups: BTreeMap<Option<String>, (Vec<String>, Vec<String>)> = BTreeMap::new();
        for p in &m.pairs {
            groups.entry(key(p.project.as_deref())).or_default().0
                .push(format!("{} <- {} {} ({})", p.seat, p.id, p.title, p.why));
        }
        for (project, line) in &m.handoffs {
            groups.entry(key(project.as_deref())).or_default().1.push(line.clone());
        }
        let group_seats = |project: &Option<String>| -> Vec<&SeatRoom> {
            seats.iter().filter(|seat| key(seat.project.as_deref()).as_deref() == project.as_deref()).collect()
        };
        let unknown = if unread.is_empty() { String::new() } else { format!(" Unread: {}.", unread.join("; ")) };
        let pool_tail = tail(&rooms, &digest);
        Ok(groups.into_iter().map(|(project, (pairs, hands))| {
            let helpers = helpers_line(&group_seats(&project)).unwrap_or_else(|| "helper places unread".to_owned());
            let pairs = if pairs.is_empty() { String::new() } else { format!(" {}.", pairs.join("; ")) };
            let hand = if hands.is_empty() { String::new() } else { format!(" Hand off: {}.", hands.join("; ")) };
            Group {
                project,
                row: format!("[ACT] run next (hourly):{pairs} {helpers}.{hand}{unknown} Read `fleet plan`.{pool_tail}"),
            }
        }).collect())
    }

    fn send(&self, s: &Settings, groups: &[Group], at: f64) -> (bool, String) {
        let project = s.text("runnext.plan_project");
        let mut said: Vec<String> = Vec::new();
        let mut sent_any = false;
        for group in groups {
            let seat = match &group.project {
                // Today's recipient, unchanged: runnext.tick_seat, else the plan project's authored lead.
                None => {
                    let mut seat = Some(s.text("runnext.tick_seat")).filter(|t| !t.is_empty());
                    let mut why = String::new();
                    if seat.is_none() {
                        let Some(lead_of) = &self.reads.lead_of else {
                            said.push(format!("no project registry, so no lead of {project} to tell"));
                            continue;
                        };
                        match lead_of(&project) {
                            Ok(lead) => seat = Some(lead),
                            Err(w) => why = w,
                        }
                    }
                    let Some(seat) = seat else {
                        said.push(format!("no lead ({why}) and no home-room fallback post is available in fleet 0.1 yet"));
                        continue;
                    };
                    seat
                }
                // Another project's own row goes to that project's lead; a lead nobody names drops the whole group.
                Some(p) => {
                    let Some(lead_of) = &self.reads.lead_of else {
                        said.push(format!("{p} dropped: no project registry, so no lead to tell"));
                        continue;
                    };
                    match lead_of(p) {
                        Ok(lead) => lead,
                        Err(w) => {
                            said.push(format!("{p} dropped: {w}"));
                            continue;
                        }
                    }
                }
            };
            let key = match &group.project {
                Some(p) => format!("plan-lead-tick@{}:{p}", at as i64),
                None => format!("plan-lead-tick@{}", at as i64),
            };
            match self.reads.tell.as_ref().map_or_else(|| Err("no delivery is bound".to_owned()), |t| t(&seat, &group.row, &key)) {
                Ok(()) => {
                    sent_any = true;
                    said.push(format!("told {seat}"));
                }
                Err(e) => said.push(format!("the DM to {seat} was refused: {e}")),
            }
        }
        (sent_any, said.join("; "))
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let s = match Settings::load(&self.root) {
            Ok(s) => s,
            Err(why) => {
                ctx.wake_in(Duration::from_secs(60));
                return Outcome::Failed(why);
            }
        };
        let now = ctx.now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
        let polled = self.poll(&s, now);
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
    fn tick_run_does_not_panic_on_huge_tick_s() {
        struct Probe {
            tick: Tick,
            tx: std::sync::mpsc::Sender<bool>,
        }
        impl Body for Probe {
            fn run(&mut self, ctx: &mut Ctx) -> Outcome {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.tick.run(ctx)
                }));
                let ok = res.is_ok();
                let _ = self.tx.send(ok);
                res.unwrap_or_else(|_| Outcome::Failed("panicked".into()))
            }
        }

        let dir = std::env::temp_dir().join(format!("g5-w3-planlead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = json!({"runnext.tick_first_s": 0, "runnext.tick_s": 1e30});
        std::fs::write(dir.join(crate::settings::OVERRIDES), cfg.to_string()).unwrap();

        let bones = fleetd_bones::Bones::start(&dir).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let tick = Tick::new(&dir, Reads::default());
        bones
            .mount(
                PASS_ID,
                fleetd_bones::clock::Mount {
                    inputs: vec![],
                    due_in: Some(Duration::ZERO),
                    at_start: false,
                    doc: "hardening w3 planlead probe".into(),
                    body: Box::new(Probe { tick, tx }),
                },
            )
            .unwrap();
        let ok = rx.recv_timeout(Duration::from_secs(10)).expect("probe ran");
        bones.stop();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ok, "planlead Tick::run must not panic on huge tick_s");
    }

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
}
